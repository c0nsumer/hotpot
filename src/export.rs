//! Export the heatmap as a static [PMTiles] v3 archive of PNG raster tiles.
//!
//! Tiles are rendered through the same `raster::rasterize_tile` path the tile
//! server uses, so an exported tile is byte-for-byte what `/tile/{z}/{x}/{y}`
//! would return for the same size, filter, and gradient.
//!
//! [PMTiles]: https://github.com/protomaps/PMTiles/blob/main/spec/v3/spec.md

use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::ops::RangeInclusive;
use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use geo_types::Coord;
use pmtiles::{PmTilesWriter, TileCoord, TileId, TileType};
use rayon::prelude::*;
use rusqlite::ToSql;

use crate::db::{ActivityFilter, Config, Database};
use crate::raster::{self, LinearGradient};
use crate::tile::{LngLat, Tile, WebMercatorViewport};

/// Tile widths the tile server offers (`@small`, default, `@2x`).
pub const TILE_SIZES: [u32; 3] = [256, 512, 1024];

/// Number of tiles rendered in parallel before they're written out. The writer
/// wants tiles in ascending tile ID order, so this also bounds how many encoded
/// tiles are held in memory at once.
const BATCH_SIZE: usize = 512;

const PROGRESS_INTERVAL: Duration = Duration::from_secs(2);

pub struct ExportOptions {
    /// Lowest zoom to export. Defaults to 0.
    pub min_zoom: Option<u8>,
    /// Highest zoom to export. Defaults to the highest stored zoom.
    pub max_zoom: Option<u8>,
    /// Width of each tile in pixels, one of `TILE_SIZES`.
    pub tile_size: u32,
    /// Only export tiles intersecting this area.
    pub bounds: Option<WebMercatorViewport>,
    pub gradient: LinearGradient,
    pub name: String,
    pub description: Option<String>,
    pub attribution: Option<String>,
}

#[derive(Debug, Default)]
pub struct ExportSummary {
    /// Number of tiles written at each zoom level.
    pub tiles_per_zoom: BTreeMap<u8, u64>,
}

impl ExportSummary {
    pub fn tile_count(&self) -> u64 {
        self.tiles_per_zoom.values().sum()
    }
}

/// Inclusive range of tile coordinates at a single zoom level.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct TileRange {
    xmin: u32,
    ymin: u32,
    xmax: u32,
    ymax: u32,
}

impl TileRange {
    fn of(tile: &Tile) -> Self {
        Self {
            xmin: tile.x,
            ymin: tile.y,
            xmax: tile.x,
            ymax: tile.y,
        }
    }

    /// Tiles at `zoom` intersecting the given viewport.
    fn covering(viewport: &WebMercatorViewport, zoom: u8) -> Self {
        let sw = viewport.sw.tile(zoom);
        let ne = viewport.ne.tile(zoom);

        Self {
            xmin: sw.x,
            ymin: ne.y,
            xmax: ne.x,
            ymax: sw.y,
        }
    }

    fn contains(&self, x: u32, y: u32) -> bool {
        (self.xmin..=self.xmax).contains(&x) && (self.ymin..=self.ymax).contains(&y)
    }

    fn extend(&mut self, tile: &Tile) {
        self.xmin = self.xmin.min(tile.x);
        self.ymin = self.ymin.min(tile.y);
        self.xmax = self.xmax.max(tile.x);
        self.ymax = self.ymax.max(tile.y);
    }

    /// The same area expressed in tiles `zoom_steps` levels further in.
    fn zoom_in(&self, zoom_steps: u8) -> Self {
        Self {
            xmin: self.xmin << zoom_steps,
            ymin: self.ymin << zoom_steps,
            xmax: ((self.xmax + 1) << zoom_steps) - 1,
            ymax: ((self.ymax + 1) << zoom_steps) - 1,
        }
    }
}

/// Validate the requested zoom range against the zoom levels stored in the DB.
pub fn zoom_range(
    min_zoom: Option<u8>,
    max_zoom: Option<u8>,
    config: &Config,
) -> Result<RangeInclusive<u8>> {
    let max_stored = *config
        .zoom_levels
        .last()
        .ok_or_else(|| anyhow!("empty list of stored zoom levels"))?;

    let max_zoom = max_zoom.unwrap_or(max_stored);
    let min_zoom = min_zoom.unwrap_or(0);

    // Only downscaling is supported, so there's nothing to render beyond the
    // highest stored zoom level.
    if max_zoom > max_stored {
        bail!("max zoom {max_zoom} is above the highest stored zoom level ({max_stored})");
    }

    if min_zoom > max_zoom {
        bail!("min zoom {min_zoom} is above max zoom {max_zoom}");
    }

    Ok(min_zoom..=max_zoom)
}

/// Find every tile in the zoom range which can contain activity data, sorted
/// by PMTiles tile ID.
///
/// A tile is rasterized from the stored tiles of its source zoom level, so the
/// distinct stored tiles tell us exactly which output tiles to render without
/// walking the whole pyramid.
pub fn candidate_tiles(
    zooms: RangeInclusive<u8>,
    bounds: Option<&WebMercatorViewport>,
    filter: &ActivityFilter,
    db: &Database,
    config: &Config,
) -> Result<Vec<Tile>> {
    let conn = db.connection()?;
    let mut tiles = HashSet::new();

    for &source_zoom in &config.zoom_levels {
        // Output zoom levels rendered from this stored level, with the tile
        // range to keep at each.
        let targets: Vec<(u8, Option<TileRange>)> = zooms
            .clone()
            .filter(|&z| config.source_level(z) == Some(source_zoom))
            .map(|z| (z, bounds.map(|vp| TileRange::covering(vp, z))))
            .collect();

        let Some(&(coarsest_zoom, coarsest_range)) = targets.first() else {
            continue;
        };

        // An output tile on the edge of the bounds is drawn from all of its
        // source tiles, including those outside of the bounds, so query the
        // area covered by the coarsest output tiles.
        let query_range = coarsest_range.map_or(
            TileRange {
                xmin: 0,
                ymin: 0,
                xmax: u32::MAX,
                ymax: u32::MAX,
            },
            |range| range.zoom_in(source_zoom - coarsest_zoom),
        );

        let mut params: Vec<&dyn ToSql> = vec![
            &source_zoom,
            &query_range.xmin,
            &query_range.xmax,
            &query_range.ymin,
            &query_range.ymax,
        ];

        let (expr, join) = if filter.is_empty() {
            (String::from("true"), "")
        } else {
            (
                filter.to_query(&mut params),
                "JOIN activities ON activities.id = activity_tiles.activity_id ",
            )
        };

        let mut stmt = conn.prepare(&format!(
            "\
            SELECT DISTINCT x, y \
            FROM activity_tiles \
            {join}\
            WHERE z = ? \
                AND (x >= ? AND x <= ?) \
                AND (y >= ? AND y <= ?) \
                AND {expr};",
        ))?;

        let mut rows = stmt.query(params.as_slice())?;
        while let Some(row) = rows.next()? {
            let (x, y): (u32, u32) = (row.get(0)?, row.get(1)?);

            for &(zoom, range) in &targets {
                let zoom_steps = source_zoom - zoom;
                let (x, y) = (x >> zoom_steps, y >> zoom_steps);

                if range.is_none_or(|r| r.contains(x, y)) {
                    tiles.insert(Tile { x, y, z: zoom });
                }
            }
        }
    }

    let mut tiles: Vec<(TileId, Tile)> = tiles
        .into_iter()
        .map(|tile| Ok((TileId::from(tile_coord(&tile)?), tile)))
        .collect::<Result<_>>()?;
    tiles.sort_unstable_by_key(|(id, _)| *id);

    Ok(tiles.into_iter().map(|(_, tile)| tile).collect())
}

fn tile_coord(tile: &Tile) -> Result<TileCoord> {
    Ok(TileCoord::new(tile.z, tile.x, tile.y)?)
}

/// Render `tiles` and write them to `out` as a PMTiles archive.
///
/// `tiles` must be sorted by tile ID, as returned by `candidate_tiles`. Tiles
/// which rasterize to nothing (eg: fully masked) are left out of the archive.
pub fn write_archive<W: Read + Write + Seek>(
    mut out: W,
    tiles: &[Tile],
    opts: &ExportOptions,
    filter: &ActivityFilter,
    db: &Database,
    config: &Config,
) -> Result<ExportSummary> {
    let tile_size = opts.tile_size;
    if !TILE_SIZES.contains(&tile_size) {
        bail!("invalid tile size {tile_size}, expected one of {TILE_SIZES:?}");
    }
    if tile_size > config.tile_extent {
        bail!(
            "tile size {tile_size} is larger than the stored tile extent ({})",
            config.tile_extent
        );
    }

    let mut writer = PmTilesWriter::new(TileType::Png)
        .metadata(metadata_json(opts))
        .create(&mut out)?;

    // Tiles written at each zoom, along with the area they cover.
    let mut written: BTreeMap<u8, (u64, TileRange)> = BTreeMap::new();

    let total = tiles.len();
    let mut done = 0;
    let mut last_progress = Instant::now();

    for batch in tiles.chunks(BATCH_SIZE) {
        let rendered: Vec<Option<Vec<u8>>> = batch
            .par_iter()
            .map(|&tile| {
                let raster = raster::rasterize_tile(tile, tile_size, filter, db, config)?;
                Ok(raster
                    .filter(|raster| !raster.is_empty())
                    .map(|raster| raster.encode_png(&opts.gradient)))
            })
            .collect::<Result<_>>()?;

        for (tile, png) in batch.iter().zip(rendered) {
            let Some(png) = png else {
                continue;
            };

            // Identical tiles are deduplicated by the writer.
            writer.add_tile(tile_coord(tile)?, &png)?;

            written
                .entry(tile.z)
                .and_modify(|(count, range)| {
                    *count += 1;
                    range.extend(tile);
                })
                .or_insert_with(|| (1, TileRange::of(tile)));
        }

        done += batch.len();
        if last_progress.elapsed() >= PROGRESS_INTERVAL {
            tracing::info!("rendered {done}/{total} tiles");
            last_progress = Instant::now();
        }
    }

    // Describe the data we actually wrote in the header.
    if let (Some((&min_zoom, _)), Some((&max_zoom, (_, range)))) =
        (written.first_key_value(), written.last_key_value())
    {
        // The highest zoom has the smallest tiles, so the tightest bounds.
        let nw = tile_corner(range.xmin, range.ymin, max_zoom);
        let se = tile_corner(range.xmax + 1, range.ymax + 1, max_zoom);
        let center = LngLat::from_mercator_pixel(
            Coord {
                x: (range.xmin + range.xmax + 1) as f64 / 2.0,
                y: (range.ymin + range.ymax + 1) as f64 / 2.0,
            },
            max_zoom,
            1,
        );

        writer.set_zoom_range(min_zoom, max_zoom);
        writer.set_bounds(nw.0.x(), se.0.y(), se.0.x(), nw.0.y());
        writer.set_center(
            center.0.x(),
            center.0.y(),
            center_zoom(range, max_zoom).max(min_zoom),
        );
    }

    writer.finalize()?;
    fix_leaf_directory_offset(&mut out)?;

    Ok(ExportSummary {
        tiles_per_zoom: written
            .into_iter()
            .map(|(zoom, (count, _))| (zoom, count))
            .collect(),
    })
}

/// Export the heatmap to a PMTiles archive at `path`, replacing any existing
/// file.
///
/// It's an error if there's nothing to export. A failed export leaves no new
/// file behind, and leaves an existing file at `path` alone.
pub fn export_pmtiles(
    path: &Path,
    opts: &ExportOptions,
    filter: &ActivityFilter,
    db: &Database,
    config: &Config,
) -> Result<ExportSummary> {
    let zooms = zoom_range(opts.min_zoom, opts.max_zoom, config)?;
    let tiles = candidate_tiles(zooms, opts.bounds.as_ref(), filter, db, config)?;

    const NOTHING_TO_EXPORT: &str =
        "no activity data to export (check the filter, bounds, and zoom range)";

    if tiles.is_empty() {
        bail!(NOTHING_TO_EXPORT);
    }

    // The archive is renamed into place once it's complete. Find out now,
    // not after every tile is rendered, that this can't work.
    if path.is_dir() {
        bail!("output path is a directory: {}", path.display());
    }

    tracing::info!(?path, tiles = tiles.len(), "starting PMTiles export");

    // Write beside the output and rename when done, so that a failed export
    // leaves an existing archive at `path` as it was. A rename onto a
    // symlink would replace the link, so follow it to the file it names.
    let target = match path.symlink_metadata() {
        Ok(meta) if meta.file_type().is_symlink() => {
            std::fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
        }
        _ => path.to_owned(),
    };
    let partial = partial_path(&target);
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(true)
        .open(&partial)
        .with_context(|| format!("failed to create {partial:?}"))?;

    let result = write_archive(file, &tiles, opts, filter, db, config)
        .and_then(|summary| {
            if summary.tile_count() == 0 {
                bail!(NOTHING_TO_EXPORT);
            }
            Ok(summary)
        })
        .and_then(|summary| {
            std::fs::rename(&partial, &target)
                .with_context(|| format!("failed to write {target:?}"))?;
            Ok(summary)
        });

    // Don't leave a truncated or empty archive behind.
    if result.is_err() {
        let _ = std::fs::remove_file(&partial);
    }

    let summary = result?;
    for (zoom, count) in &summary.tiles_per_zoom {
        tracing::debug!(zoom, tiles = count, "exported zoom level");
    }
    tracing::info!(
        tiles = summary.tile_count(),
        "finished PMTiles export to {:?}",
        path
    );

    Ok(summary)
}

/// Where the archive for `path` is written until it's complete: in the same
/// directory, so the rename into place stays on one filesystem.
fn partial_path(path: &Path) -> std::path::PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{}.partial", std::process::id()));
    path.with_file_name(name)
}

/// Byte offset of the leaf directory offset field within the PMTiles header,
/// which is directly followed by the leaf directory length.
const HEADER_LEAF_OFFSET: u64 = 40;

/// Point the header's leaf directory offset at the end of the archive if there
/// are no leaf directories.
///
/// The writer leaves the offset at zero when everything fits in the root
/// directory. Readers don't mind, since the length is also zero, but
/// `pmtiles verify` rejects a zero offset.
fn fix_leaf_directory_offset<W: Read + Write + Seek>(out: &mut W) -> Result<()> {
    let mut field = [0u8; 8];

    out.seek(SeekFrom::Start(HEADER_LEAF_OFFSET))?;
    out.read_exact(&mut field)?;
    let leaf_offset = u64::from_le_bytes(field);
    out.read_exact(&mut field)?;
    let leaf_length = u64::from_le_bytes(field);

    if leaf_offset == 0 && leaf_length == 0 {
        let end = out.seek(SeekFrom::End(0))?;
        out.seek(SeekFrom::Start(HEADER_LEAF_OFFSET))?;
        out.write_all(&end.to_le_bytes())?;
        out.flush()?;
    }

    Ok(())
}

fn metadata_json(opts: &ExportOptions) -> String {
    let mut metadata = serde_json::Map::new();
    metadata.insert("name".into(), opts.name.clone().into());
    if let Some(description) = &opts.description {
        metadata.insert("description".into(), description.clone().into());
    }
    if let Some(attribution) = &opts.attribution {
        metadata.insert("attribution".into(), attribution.clone().into());
    }
    // The heatmap is mostly transparent, and meant to sit on top of a basemap.
    metadata.insert("type".into(), "overlay".into());
    metadata.insert("format".into(), "png".into());

    serde_json::Value::Object(metadata).to_string()
}

/// Longitude and latitude of the north-west corner of a tile.
fn tile_corner(x: u32, y: u32, zoom: u8) -> LngLat {
    LngLat::from_mercator_pixel(
        Coord {
            x: x as f64,
            y: y as f64,
        },
        zoom,
        1,
    )
}

/// Pick the deepest zoom at which the whole `range` (given in tiles at `zoom`)
/// is still about two tiles across, as a reasonable initial view.
fn center_zoom(range: &TileRange, zoom: u8) -> u8 {
    let mut span = (range.xmax - range.xmin).max(range.ymax - range.ymin) + 1;
    let mut zoom = zoom;

    while span > 2 && zoom > 0 {
        span = span.div_ceil(2);
        zoom -= 1;
    }

    zoom
}

#[cfg(test)]
mod tests {
    use pmtiles::PmTilesReader;
    use rusqlite::params;
    use time::{Date, Month};

    use super::*;
    use crate::db::ActivityMask;
    use crate::raster::PINKISH;

    // Two spots far away from each other, as z16 tiles.
    const SPOT_A: (u32, u32) = (10_000, 24_000);
    const SPOT_B: (u32, u32) = (40_000, 30_000);

    const LINE: [(u16, u16); 3] = [(100, 100), (1000, 400), (1900, 1800)];

    fn options() -> ExportOptions {
        ExportOptions {
            min_zoom: None,
            max_zoom: None,
            tile_size: 256,
            bounds: None,
            gradient: PINKISH.gradient.clone(),
            name: "test".into(),
            description: None,
            attribution: None,
        }
    }

    fn encode(points: &[(u16, u16)]) -> Vec<u8> {
        points
            .iter()
            .flat_map(|(x, y)| [x.to_le_bytes(), y.to_le_bytes()].concat())
            .collect()
    }

    /// Add an activity with the same line in the tile containing the given z16
    /// tile, at every stored zoom level.
    fn add_activity(db: &Database, id: u32, date: &str, (x, y): (u32, u32), line: &[(u16, u16)]) {
        let conn = db.connection().unwrap();
        let config = db.load_config().unwrap();

        conn.execute(
            "INSERT INTO activities (id, file, title, start_time, properties) \
             VALUES (?, ?, 'test', ?, jsonb('{}'))",
            params![id, format!("{id}.gpx"), format!("{date}T12:00:00Z")],
        )
        .unwrap();

        for z in config.zoom_levels {
            let zoom_steps = 16 - z;
            conn.execute(
                "INSERT INTO activity_tiles (activity_id, z, x, y, coords) VALUES (?, ?, ?, ?, ?)",
                params![id, z, x >> zoom_steps, y >> zoom_steps, encode(line)],
            )
            .unwrap();
        }
    }

    fn test_db() -> (Database, Config) {
        let db = Database::memory().unwrap();
        add_activity(&db, 1, "2020-06-01", SPOT_A, &LINE);
        add_activity(&db, 2, "2024-06-01", SPOT_B, &LINE);
        let config = db.load_config().unwrap();
        (db, config)
    }

    fn tile_at((x, y): (u32, u32), z: u8) -> Tile {
        Tile::new(x >> (16 - z), y >> (16 - z), z)
    }

    /// Bounds strictly inside the given tile.
    fn viewport_within(tile: &Tile) -> WebMercatorViewport {
        let nw = tile_corner(tile.x, tile.y, tile.z);
        let se = tile_corner(tile.x + 1, tile.y + 1, tile.z);
        let (w, h) = (se.0.x() - nw.0.x(), nw.0.y() - se.0.y());

        format!(
            "{},{},{},{}",
            nw.0.x() + w * 0.25,
            se.0.y() + h * 0.25,
            se.0.x() - w * 0.25,
            nw.0.y() - h * 0.25,
        )
        .parse()
        .unwrap()
    }

    fn pmtiles_id(tile: &Tile) -> u64 {
        TileId::from(tile_coord(tile).unwrap()).value()
    }

    #[test]
    fn test_zoom_range() {
        let config = Config::default();

        assert_eq!(zoom_range(None, None, &config).unwrap(), 0..=16);
        assert_eq!(zoom_range(Some(3), Some(11), &config).unwrap(), 3..=11);
        assert_eq!(zoom_range(Some(16), Some(16), &config).unwrap(), 16..=16);
        assert_eq!(zoom_range(Some(0), Some(0), &config).unwrap(), 0..=0);

        // Can't upscale beyond what's stored
        assert!(zoom_range(None, Some(17), &config).is_err());
        assert!(zoom_range(Some(17), None, &config).is_err());
        assert!(zoom_range(Some(12), Some(11), &config).is_err());
    }

    #[test]
    fn test_candidate_tiles_cover_every_zoom() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();

        let tiles = candidate_tiles(0..=16, None, &filter, &db, &config).unwrap();

        for z in 0..=16 {
            let at_zoom: HashSet<_> = tiles.iter().filter(|t| t.z == z).copied().collect();
            let expected = HashSet::from([tile_at(SPOT_A, z), tile_at(SPOT_B, z)]);
            assert_eq!(at_zoom, expected, "zoom {z}");
        }

        // Both spots share a tile at the lowest zooms: no duplicates.
        assert_eq!(tiles.iter().filter(|t| t.z == 0).count(), 1);
        assert_eq!(tiles.len(), tiles.iter().collect::<HashSet<_>>().len());

        // Sorted by tile ID, as the writer wants.
        let ids: Vec<_> = tiles.iter().map(pmtiles_id).collect();
        assert!(ids.is_sorted());
    }

    #[test]
    fn test_candidate_tiles_zoom_range() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();

        // In-between zooms only, both rendered from stored zoom 14.
        let tiles = candidate_tiles(11..=12, None, &filter, &db, &config).unwrap();
        let expected = HashSet::from([
            tile_at(SPOT_A, 11),
            tile_at(SPOT_B, 11),
            tile_at(SPOT_A, 12),
            tile_at(SPOT_B, 12),
        ]);
        assert_eq!(tiles.iter().copied().collect::<HashSet<_>>(), expected);

        let tiles = candidate_tiles(0..=0, None, &filter, &db, &config).unwrap();
        assert_eq!(tiles, vec![Tile::new(0, 0, 0)]);
    }

    #[test]
    fn test_candidate_tiles_bounds() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();

        // Bounds within spot A's z16 tile: one tile per zoom.
        let bounds = viewport_within(&tile_at(SPOT_A, 16));
        let tiles = candidate_tiles(0..=16, Some(&bounds), &filter, &db, &config).unwrap();
        let expected: HashSet<_> = (0..=16).map(|z| tile_at(SPOT_A, z)).collect();
        assert_eq!(tiles.iter().copied().collect::<HashSet<_>>(), expected);

        // Bounds over an area without data.
        let bounds = viewport_within(&Tile::new(20_000, 20_000, 16));
        let tiles = candidate_tiles(10..=16, Some(&bounds), &filter, &db, &config).unwrap();
        assert_eq!(tiles, vec![]);
    }

    #[test]
    fn test_candidate_tiles_bounds_keep_edge_tiles() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();

        // The z16 tile next to spot A has no data, but at lower zooms the
        // tile containing the bounds also contains spot A, and should be
        // found even though the data itself is outside of the bounds.
        let neighbor = Tile::new(SPOT_A.0 + 1, SPOT_A.1, 16);
        assert_eq!(tile_at(SPOT_A, 15), tile_at((neighbor.x, neighbor.y), 15));

        let bounds = viewport_within(&neighbor);
        let tiles = candidate_tiles(0..=16, Some(&bounds), &filter, &db, &config).unwrap();
        let expected: HashSet<_> = (0..=15).map(|z| tile_at(SPOT_A, z)).collect();
        assert_eq!(tiles.iter().copied().collect::<HashSet<_>>(), expected);
    }

    #[test]
    fn test_candidate_tiles_filter() {
        let (db, config) = test_db();

        let date = |year| Date::from_calendar_date(year, Month::January, 1).ok();

        // Only the activity at spot B is recent enough.
        let filter = ActivityFilter::new(None, date(2022), None);
        let tiles = candidate_tiles(14..=16, None, &filter, &db, &config).unwrap();
        let expected: HashSet<_> = (14..=16).map(|z| tile_at(SPOT_B, z)).collect();
        assert_eq!(tiles.iter().copied().collect::<HashSet<_>>(), expected);

        let filter = ActivityFilter::new(date(2000), None, None);
        let tiles = candidate_tiles(0..=16, None, &filter, &db, &config).unwrap();
        assert_eq!(tiles, vec![]);

        let filter = ActivityFilter::new(None, None, "sport = cycling".parse().ok());
        let tiles = candidate_tiles(0..=16, None, &filter, &db, &config).unwrap();
        assert_eq!(tiles, vec![]);
    }

    #[test]
    fn test_tile_range_covering() {
        let world: WebMercatorViewport = "-180,-85,180,85".parse().unwrap();
        let range = TileRange::covering(&world, 3);
        assert_eq!(
            range,
            TileRange {
                xmin: 0,
                ymin: 0,
                xmax: 7,
                ymax: 7
            }
        );

        // North-western quadrant
        let nw: WebMercatorViewport = "-170,10,-10,80".parse().unwrap();
        let range = TileRange::covering(&nw, 1);
        assert_eq!(
            range,
            TileRange {
                xmin: 0,
                ymin: 0,
                xmax: 0,
                ymax: 0
            }
        );
        assert_eq!(
            range.zoom_in(2),
            TileRange {
                xmin: 0,
                ymin: 0,
                xmax: 3,
                ymax: 3
            }
        );
    }

    #[test]
    fn test_center_zoom() {
        let range = |xmin, ymin, xmax, ymax| TileRange {
            xmin,
            ymin,
            xmax,
            ymax,
        };

        assert_eq!(center_zoom(&range(5, 5, 5, 5), 16), 16);
        assert_eq!(center_zoom(&range(5, 5, 6, 5), 16), 16);
        assert_eq!(center_zoom(&range(0, 0, 3, 0), 16), 15);
        assert_eq!(center_zoom(&range(0, 0, 0, 65_535), 16), 1);
        assert_eq!(center_zoom(&range(0, 0, 3, 3), 0), 0);
    }

    fn export_to_file(
        db: &Database,
        config: &Config,
        opts: &ExportOptions,
        filter: &ActivityFilter,
    ) -> (tempfile::NamedTempFile, ExportSummary) {
        let zooms = zoom_range(opts.min_zoom, opts.max_zoom, config).unwrap();
        let tiles = candidate_tiles(zooms, opts.bounds.as_ref(), filter, db, config).unwrap();

        let file = tempfile::NamedTempFile::new().unwrap();
        let summary =
            write_archive(file.reopen().unwrap(), &tiles, opts, filter, db, config).unwrap();
        (file, summary)
    }

    #[test]
    fn test_archive_round_trip() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();
        let opts = ExportOptions {
            description: Some("a description".into()),
            ..options()
        };

        let (file, summary) = export_to_file(&db, &config, &opts, &filter);

        // One shared tile at z0 through z1, then one per spot.
        assert_eq!(summary.tiles_per_zoom[&0], 1);
        assert_eq!(summary.tiles_per_zoom[&16], 2);
        assert_eq!(summary.tiles_per_zoom.len(), 17);

        let reader = PmTilesReader::new_with_path(file.path()).unwrap();
        let header = reader.get_header();
        assert_eq!(header.spec_version(), 3);
        assert_eq!(header.tile_type, TileType::Png);
        assert_eq!(header.tile_compression, pmtiles::Compression::None);
        assert_eq!((header.min_zoom, header.max_zoom), (0, 16));
        assert!(header.clustered());
        assert_eq!(
            header.n_addressed_tiles().map(|n| n.get()),
            Some(summary.tile_count())
        );

        // Bounds are the corners of the outermost z16 tiles.
        let nw = tile_corner(SPOT_A.0, SPOT_A.1, 16);
        let se = tile_corner(SPOT_B.0 + 1, SPOT_B.1 + 1, 16);
        // (The header stores coordinates as integers, in 1e-7 degrees.)
        let close = |a: f64, b: f64| (a - b).abs() < 1e-7;
        assert!(close(header.min_longitude, nw.0.x()));
        assert!(close(header.max_latitude, nw.0.y()));
        assert!(close(header.max_longitude, se.0.x()));
        assert!(close(header.min_latitude, se.0.y()));
        assert!(header.min_longitude < header.center_longitude);
        assert!(header.center_longitude < header.max_longitude);
        assert!(header.min_latitude < header.center_latitude);
        assert!(header.center_latitude < header.max_latitude);
        // 30,001 tiles wide at z16 fits in two tiles at z2.
        assert_eq!(header.center_zoom, 2);

        let metadata: serde_json::Value =
            serde_json::from_str(&reader.get_metadata().unwrap()).unwrap();
        assert_eq!(
            metadata,
            serde_json::json!({
                "name": "test",
                "description": "a description",
                "type": "overlay",
                "format": "png",
            })
        );

        // Tiles are exactly what the tile server would render.
        for z in 0..=16 {
            for spot in [SPOT_A, SPOT_B] {
                let tile = tile_at(spot, z);
                let expected = raster::rasterize_tile(tile, 256, &filter, &db, &config)
                    .unwrap()
                    .unwrap()
                    .encode_png(&opts.gradient);
                let actual = reader.get_tile(tile_coord(&tile).unwrap()).unwrap();
                assert_eq!(actual.as_deref(), Some(expected.as_slice()), "{tile:?}");
            }
        }

        let missing = reader.get_tile(TileCoord::new(16, 0, 0).unwrap()).unwrap();
        assert_eq!(missing, None);
    }

    #[test]
    fn test_archive_zoom_range_and_tile_size() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();
        let opts = ExportOptions {
            min_zoom: Some(11),
            max_zoom: Some(15),
            tile_size: 1024,
            bounds: Some(viewport_within(&tile_at(SPOT_B, 16))),
            ..options()
        };

        let (file, summary) = export_to_file(&db, &config, &opts, &filter);
        assert_eq!(summary.tile_count(), 5);

        let reader = PmTilesReader::new_with_path(file.path()).unwrap();
        let header = reader.get_header();
        assert_eq!((header.min_zoom, header.max_zoom), (11, 15));
        assert_eq!(header.center_zoom, 15);

        let tile = tile_at(SPOT_B, 15);
        let png = reader
            .get_tile(tile_coord(&tile).unwrap())
            .unwrap()
            .unwrap();
        let decoder = png::Decoder::new(std::io::Cursor::new(&png));
        let info = decoder.read_info().unwrap();
        assert_eq!((info.info().width, info.info().height), (1024, 1024));

        for z in [10, 16] {
            let tile = tile_coord(&tile_at(SPOT_B, z)).unwrap();
            assert_eq!(reader.get_tile(tile).unwrap(), None);
        }
        let other_spot = tile_coord(&tile_at(SPOT_A, 15)).unwrap();
        assert_eq!(reader.get_tile(other_spot).unwrap(), None);
    }

    #[test]
    fn test_archive_deduplicates_identical_tiles() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();
        let opts = ExportOptions {
            min_zoom: Some(16),
            ..options()
        };

        // Both spots have the same line in their z16 tile.
        let (file, summary) = export_to_file(&db, &config, &opts, &filter);
        assert_eq!(summary.tile_count(), 2);

        let reader = PmTilesReader::new_with_path(file.path()).unwrap();
        let header = reader.get_header();
        assert_eq!(header.n_addressed_tiles().map(|n| n.get()), Some(2));
        assert_eq!(header.n_tile_contents().map(|n| n.get()), Some(1));
    }

    #[test]
    fn test_archive_skips_masked_and_blank_tiles() {
        let db = Database::memory().unwrap();
        add_activity(&db, 1, "2020-06-01", SPOT_A, &LINE);
        // A single point draws nothing.
        add_activity(&db, 2, "2020-06-01", SPOT_B, &LINE[..1]);

        let mut config = db.load_config().unwrap();
        let filter = ActivityFilter::default();
        let opts = ExportOptions {
            min_zoom: Some(14),
            ..options()
        };

        let (_file, summary) = export_to_file(&db, &config, &opts, &filter);
        assert_eq!(
            summary.tiles_per_zoom,
            BTreeMap::from([(14, 1), (15, 1), (16, 1)])
        );

        // Hide everything around spot A.
        let center = tile_corner(SPOT_A.0, SPOT_A.1, 16);
        config.activity_mask.push(ActivityMask {
            name: "spot a".into(),
            lat: center.0.y(),
            lng: center.0.x(),
            radius: 50_000.0,
        });

        let (file, summary) = export_to_file(&db, &config, &opts, &filter);
        assert_eq!(summary.tile_count(), 0);

        // Still a readable archive, even though `export_pmtiles` discards it.
        let reader = PmTilesReader::new_with_path(file.path()).unwrap();
        assert_eq!(reader.get_header().n_addressed_tiles(), None);
    }

    #[test]
    fn test_archive_rejects_bad_tile_size() {
        let (db, config) = test_db();
        let filter = ActivityFilter::default();

        for tile_size in [0, 100, 255, 2048, 4096] {
            let opts = ExportOptions {
                tile_size,
                ..options()
            };
            let out = std::io::Cursor::new(Vec::new());
            assert!(write_archive(out, &[], &opts, &filter, &db, &config).is_err());
        }

        // Stored data is too coarse for the requested size.
        let small_extent = Config {
            tile_extent: 512,
            ..Config::default()
        };
        let opts = ExportOptions {
            tile_size: 1024,
            ..options()
        };
        let out = std::io::Cursor::new(Vec::new());
        assert!(write_archive(out, &[], &opts, &filter, &db, &small_extent).is_err());
    }

    #[test]
    fn test_export_pmtiles_nothing_to_export() {
        let db = Database::memory().unwrap();
        let config = db.load_config().unwrap();
        let filter = ActivityFilter::default();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("empty.pmtiles");

        assert!(export_pmtiles(&path, &options(), &filter, &db, &config).is_err());
        assert!(!path.exists());
    }
}
