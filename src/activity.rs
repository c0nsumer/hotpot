use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufRead, BufReader, Read};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;

use anyhow::{Context, Result, anyhow};
use csv::StringRecord;
use fitparser::de::{DecodeOption, FitObject, FitStreamProcessor};
use fitparser::profile::MesgNum;
use flate2::read::GzDecoder;
use geo::{Distance, Euclidean, MapCoords, Simplify};
use geo_types::{LineString, MultiLineString, Point};
use rayon::iter::{ParallelBridge, ParallelIterator};
use rusqlite::params;
use time::{OffsetDateTime, UtcOffset};
use walkdir::WalkDir;

use crate::activity_type;
use crate::db;
use crate::db::{Config, Database, encode_line};
use crate::file::gpx::GpxTracks;
use crate::tile::{BBox, LngLat, Tile, WebMercator};
use crate::track_stats::{TrackPoint, TrackStats};

struct TileClipper {
    zoom: u8,
    tile_extent: i32,
    current: Option<(Tile, BBox)>,
    has_active_segment: bool,
    lines: Vec<(Tile, LineString<f64>)>,
}

impl TileClipper {
    fn new(zoom: u8, tile_extent: i32) -> Self {
        Self {
            zoom,
            tile_extent,
            lines: Vec::new(),
            current: None,
            has_active_segment: false,
        }
    }

    fn bounding_tile(&self, pt: &WebMercator) -> (Tile, BBox) {
        let tile = pt.tile(self.zoom);
        let bbox = tile.xy_bounds();
        (tile, bbox)
    }

    fn add_line_segment(&mut self, start: WebMercator, end: WebMercator) {
        let (tile, bbox) = match self.current {
            Some(pair) => pair,
            None => {
                let pair = self.bounding_tile(&start);
                self.current = Some(pair);
                pair
            }
        };

        match bbox.clip_line(&start, &end) {
            // [start, end] doesn't intersect with the current tile at all, reposition it.
            None => {
                self.finish_segment();
                self.current = Some(self.bounding_tile(&start));
            }

            // [start, end] is at least partially contained within the current tile.
            Some((a, b)) => {
                let extent = self.tile_extent;
                if !self.has_active_segment {
                    let start = LineString::new(vec![a.to_tile_pixel(&bbox, extent)]);
                    self.lines.push((tile, start));
                    self.has_active_segment = true;
                }

                let (_, line) = self.lines.last_mut().unwrap();
                line.0.push(b.to_tile_pixel(&bbox, extent));

                // If we've modified the end point, we've left the current tile.
                if b != end {
                    self.finish_segment();

                    let (next_tile, next_bbox) = self.bounding_tile(&end);
                    if next_tile != tile {
                        self.current = Some((next_tile, next_bbox));
                        self.add_line_segment(b, end);
                    }
                }
            }
        }
    }

    fn finish_segment(&mut self) {
        self.has_active_segment = false;
        self.current = None;
    }
}

pub struct ClippedTiles(Vec<TileClipper>);

impl ClippedTiles {
    pub fn iter(&self) -> impl Iterator<Item = &(Tile, LineString<f64>)> {
        self.0.iter().flat_map(|clip| &clip.lines)
    }
}

#[derive(Clone)]
pub struct RawActivity {
    pub title: Option<String>,
    pub start_time: Option<OffsetDateTime>,
    pub tracks: MultiLineString,
    pub properties: HashMap<String, serde_json::Value>,
}

/// How far apart two points can be (meters) before we consider them to be a
/// separate line segment.
pub const MAX_POINT_DISTANCE: f64 = 5000.0;

impl RawActivity {
    pub fn clip_to_tiles(
        &self,
        db::Config {
            zoom_levels,
            trim_dist,
            tile_extent,
            ..
        }: &db::Config,
    ) -> ClippedTiles {
        let mut clippers: Vec<_> = zoom_levels
            .iter()
            .map(|z| TileClipper::new(*z, *tile_extent as i32))
            .collect();

        for line in self.tracks.iter() {
            let points: Vec<_> = line
                .points()
                .map(LngLat::from)
                .filter_map(|pt| pt.xy())
                .collect();

            if points.len() < 2 {
                continue;
            }

            let first = &points[0].0;
            let last = &points[points.len() - 1].0;

            let scale = points[0].meter_scale();
            let trim_dist = *trim_dist * scale;
            let max_point_distance = MAX_POINT_DISTANCE * scale;

            // Find points which are >= trim_dist away from start/end
            let start_idx = points
                .iter()
                .enumerate()
                .find(|(_, pt)| Euclidean.distance(pt.0, *first) >= trim_dist)
                .map(|(i, _)| i);

            let end_idx = points
                .iter()
                .rev()
                .enumerate()
                .find(|(_, pt)| Euclidean.distance(pt.0, *last) >= trim_dist)
                .map(|(i, _)| points.len() - 1 - i);

            if let Some((i, j)) = start_idx.zip(end_idx) {
                if i >= j {
                    continue;
                }

                let mut pairs = points[i..=j].windows(2);
                while let Some(&[p0, p1]) = pairs.next() {
                    // Skip over large jumps
                    let len = Euclidean.distance(p0.0, p1.0);
                    if len > max_point_distance {
                        // End lines here so they don't bridge the gap
                        for clip in clippers.iter_mut() {
                            clip.finish_segment();
                        }
                        continue;
                    }

                    for clip in clippers.iter_mut() {
                        clip.add_line_segment(p0, p1);
                    }
                }

                for clip in clippers.iter_mut() {
                    clip.finish_segment();
                }
            }
        }

        ClippedTiles(clippers)
    }
}

#[derive(Debug)]
pub enum MediaType {
    Gpx,
    Fit,
    Tcx,
}

#[derive(Debug)]
pub enum Compression {
    None,
    Gzip,
}

/// Largest activity file we'll read, measured after decompression. Real
/// activity files are a few MB at most, while a few KB of gzip can expand to
/// gigabytes.
///
/// An uncompressed GPX file is exempt. It's parsed as a stream, one track at
/// a time, so its size on disk doesn't decide how much memory it needs, and a
/// multi-track export can legitimately run to gigabytes.
pub const MAX_ACTIVITY_BYTES: u64 = 64 * 1024 * 1024;

/// Fails with an error, rather than reporting EOF, once more than `remaining`
/// bytes have been read. A silent EOF would import a truncated activity.
struct LimitedReader<R> {
    inner: R,
    remaining: u64,
}

impl<R: Read> Read for LimitedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.remaining = self
            .remaining
            .checked_sub(n as u64)
            .ok_or_else(|| std::io::Error::other("activity file too large"))?;
        Ok(n)
    }
}

/// The activities in one file, in file order. Each item is one activity:
/// `Ok(None)` is an activity to skip (no track data, virtual), and `Err` is
/// one which couldn't be read.
///
/// FIT and TCX files yield exactly one item. A GPX file yields one item per
/// `<trk>`, read lazily so that a huge multi-track file is never held in
/// memory at once.
pub type Activities = Box<dyn Iterator<Item = Result<Option<RawActivity>>> + Send>;

/// The `activities.file` key for the activity at `index` (zero-based) within
/// the file identified by `file_key`.
///
/// The first activity uses the file's key as-is, so files with a single
/// activity (nearly all of them) are keyed exactly as they were before
/// multi-track GPX files were supported. Each later activity appends `#` and
/// its one-based position in the file: the second `<trk>` of
/// `/data/all.gpx` is `/data/all.gpx#2`, the third `/data/all.gpx#3`, etc.
/// Positions count every `<trk>`, including skipped and unreadable ones, so a
/// key doesn't shift when an earlier track is fixed.
pub fn track_key(file_key: &str, index: usize) -> String {
    match index {
        0 => file_key.to_owned(),
        n => format!("{file_key}#{}", n + 1),
    }
}

/// Choices made for one run of `hotpot import`.
#[derive(Debug, Default, Clone)]
pub struct ImportOptions {
    /// Import virtual and indoor activities, tagged with the property
    /// `virtual: true`, rather than skipping them.
    pub keep_virtual: bool,
    /// Activity type to give every activity imported in this run.
    pub activity_type: Option<String>,
}

/// Read every activity in a file. See [`Activities`].
///
/// If `keep_virtual` is set, virtual activities are yielded with the
/// property `virtual: true`. If not, they're skipped.
pub fn read_all<R>(rdr: R, kind: MediaType, comp: Compression, keep_virtual: bool) -> Activities
where
    R: Read + Send + 'static,
{
    read_all_limited(rdr, kind, comp, keep_virtual, MAX_ACTIVITY_BYTES)
}

fn read_all_limited<R>(
    rdr: R,
    kind: MediaType,
    comp: Compression,
    keep_virtual: bool,
    max_bytes: u64,
) -> Activities
where
    R: Read + Send + 'static,
{
    let max_bytes = match (&kind, &comp) {
        (MediaType::Gpx, Compression::None) => u64::MAX,
        _ => max_bytes,
    };

    let decompressed: Box<dyn Read + Send> = match comp {
        Compression::None => Box::new(rdr),
        Compression::Gzip => Box::new(GzDecoder::new(rdr)),
    };

    let mut reader = BufReader::new(LimitedReader {
        inner: decompressed,
        remaining: max_bytes,
    });

    match kind {
        MediaType::Gpx => Box::new(GpxTracks::new(reader).keep_virtual(keep_virtual)),
        MediaType::Fit => Box::new(std::iter::once_with(move || {
            parse_fit(&mut reader, keep_virtual)
        })),
        MediaType::Tcx => Box::new(std::iter::once_with(move || parse_tcx(&mut reader))),
    }
}

/// Read the first activity in a file, for sources where a file is known to be
/// a single activity. Virtual activities are skipped.
pub fn read<R>(rdr: R, kind: MediaType, comp: Compression) -> Result<Option<RawActivity>>
where
    R: Read + Send + 'static,
{
    read_all(rdr, kind, comp, false).next().unwrap_or(Ok(None))
}

#[cfg(test)]
fn read_limited<R>(
    rdr: R,
    kind: MediaType,
    comp: Compression,
    max_bytes: u64,
) -> Result<Option<RawActivity>>
where
    R: Read + Send + 'static,
{
    read_all_limited(rdr, kind, comp, false, max_bytes)
        .next()
        .unwrap_or(Ok(None))
}

/// Read every activity in the file at `p`. Unsupported file types have none.
pub fn read_file(p: &Path, keep_virtual: bool) -> Result<Activities> {
    let Some(file_name) = p.file_name().and_then(|f| f.to_str()) else {
        return Err(anyhow!("no file name"));
    };

    let Some((media_type, comp)) = get_file_type(file_name) else {
        // Just skip over unsupported file types.
        return Ok(Box::new(std::iter::empty()));
    };

    let file = File::open(p)?;
    Ok(read_all(file, media_type, comp, keep_virtual))
}

// Not an exhaustive list, but the most obvious of the FIT "sub_sports" which it
// doesn't make sense to include in a heatmap.
const FIT_VIRTUAL_SPORTS: [&str; 4] = [
    "virtual_activity",
    "indoor_cycling",
    "indoor_rowing",
    "indoor_running",
];

fn parse_fit<R: Read>(reader: &mut R, keep_virtual: bool) -> Result<Option<RawActivity>> {
    const SCALE_FACTOR: f64 = (1u64 << 32) as f64 / 360.0;

    let mut fit_stream = FitStreamProcessor::new();
    fit_stream.add_option(DecodeOption::SkipDataCrcValidation);
    fit_stream.add_option(DecodeOption::SkipHeaderCrcValidation);

    let mut buffer = Vec::new();
    reader.read_to_end(&mut buffer)?;
    let mut input = buffer.as_slice();

    let mut properties = HashMap::new();
    let mut start_time = None;
    let mut track_points = vec![];

    while !input.is_empty() {
        let (rest, obj) = fit_stream.deserialize_next(input)?;
        input = rest;

        let msg = match obj {
            FitObject::DataMessage(message) => message,

            // Reset accumulator/definition state between chained FIT files.
            FitObject::Crc(_) => {
                fit_stream.reset();
                continue;
            }

            FitObject::Header(_) | FitObject::DefinitionMessage(_) => continue,
        };

        // fitparser panics (in chrono) on a timestamp field holding a value far
        // outside the representable date range, so contain that here.
        let data = catch_unwind(AssertUnwindSafe(|| fit_stream.decode_message(msg)))
            .map_err(|_| anyhow!("FIT decoder panicked on malformed message"))??;
        match data.kind() {
            // There's one FileId block per file and one or more sessions.
            // Currently not really supporting the concept of multi-session
            // files, so don't try to be clever with parsing.
            MesgNum::FileId | MesgNum::Session => {
                for f in data.into_vec().into_iter() {
                    match f.name() {
                        "sub_sport" => {
                            // Skip over virtual activity types
                            if let fitparser::Value::String(ty) = f.value()
                                && FIT_VIRTUAL_SPORTS.contains(&ty.as_str())
                            {
                                if !keep_virtual {
                                    return Ok(None);
                                }
                                properties.insert(activity_type::VIRTUAL.to_owned(), true.into());
                            }

                            // Together with `sport`, this is what the
                            // activity type is worked out from.
                            properties
                                .insert("sub_sport".to_owned(), serde_json::to_value(f.value())?);
                        }

                        "start_time" => {
                            let fitparser::Value::Timestamp(ts) = f.value() else {
                                continue;
                            };
                            start_time = Some(ts.timestamp());
                        }

                        key if key.starts_with("unknown_field_") => {
                            // Skip anything the fitparser library doesn't know
                            // about.
                        }

                        // Blindly stuff the remaining attributes into properties
                        key => {
                            properties.insert(key.to_owned(), serde_json::to_value(f.value())?);
                        }
                    }
                }
            }
            MesgNum::Record => {
                let mut lat: Option<i64> = None;
                let mut lng: Option<i64> = None;
                let mut elevation: Option<f64> = None;
                let mut timestamp: Option<i64> = None;

                for f in data.into_vec().into_iter() {
                    match f.name() {
                        "position_lat" => lat = f.value().try_into().ok(),
                        "position_long" => lng = f.value().try_into().ok(),
                        // Prefer enhanced_altitude over altitude
                        "altitude" if elevation.is_none() => {
                            elevation = f.into_value().try_into().ok()
                        }
                        "enhanced_altitude" => elevation = f.into_value().try_into().ok(),
                        "timestamp" => {
                            timestamp = f.value().try_into().ok();
                            if timestamp.is_some() && start_time.is_none() {
                                start_time = timestamp;
                            }
                        }
                        _ => {}
                    }
                }

                if let (Some(lat), Some(lng)) = (lat, lng) {
                    let pt = Point::new(lng as f64, lat as f64) / SCALE_FACTOR;
                    track_points.push(TrackPoint {
                        point: pt,
                        elevation,
                        timestamp,
                    });
                }
            }
            _ => {}
        }
    }

    if track_points.is_empty() {
        return Ok(None);
    }

    let stats = TrackStats::from_points(&track_points);
    stats.merge_into(&mut properties);

    let start_time = start_time
        .map(OffsetDateTime::from_unix_timestamp)
        .transpose()
        .context("FIT start time out of range")?;

    let line: Vec<_> = track_points.iter().map(|pt| pt.point).collect();
    Ok(Some(RawActivity {
        properties,
        title: None,
        start_time,
        tracks: MultiLineString::from(line),
    }))
}

// FIXME: this is a mess
fn parse_tcx<R: Read>(reader: &mut BufReader<R>) -> Result<Option<RawActivity>> {
    // For some reason all my TCX files start with a bunch of spaces?
    reader.fill_buf()?;
    while let Some(&b' ') = reader.buffer().first() {
        reader.consume(1);
    }

    let tcx = tcx::read(reader)?;
    let Some(activities) = tcx.activities.map(|it| it.activities) else {
        return Ok(None);
    };

    let Some(activity) = activities.first() else {
        return Ok(None);
    };

    let start_time = activity
        .laps
        .first()
        .and_then(|lap| lap.tracks.first())
        .and_then(|track| track.trackpoints.first())
        .map(|pt| OffsetDateTime::from_unix_timestamp(pt.time.timestamp()))
        .transpose()
        .context("TCX start time out of range")?;

    let mut track_points = vec![];
    let mut lines = vec![];

    for lap in &activity.laps {
        for track in &lap.tracks {
            let mut line = vec![];
            for pt in &track.trackpoints {
                let Some(pos) = pt.position.as_ref() else {
                    continue;
                };

                let point = Point::new(pos.longitude, pos.latitude);
                line.push(point);

                track_points.push(TrackPoint {
                    point,
                    elevation: pt.altitude_meters,
                    timestamp: Some(pt.time.timestamp()),
                });
            }

            if !line.is_empty() {
                lines.push(LineString::from(line));
            }
        }
    }

    if lines.is_empty() {
        return Ok(None);
    }

    let mut properties = HashMap::new();
    if !activity.sport.trim().is_empty() {
        properties.insert(
            activity_type::ACTIVITY_TYPE.to_owned(),
            activity.sport.clone().into(),
        );
    }

    let stats = TrackStats::from_points(&track_points);
    stats.merge_into(&mut properties);

    Ok(Some(RawActivity {
        start_time,
        tracks: MultiLineString::new(lines),
        title: None,
        properties,
    }))
}

/// Allows us to treat `bar.gpx.gz` the same as `bar.gpx`.
pub fn get_file_type(file_name: &str) -> Option<(MediaType, Compression)> {
    let mut exts = file_name.rsplit('.');

    // Devices and exports often write upper case extensions (`ACTIVITY.FIT`).
    let (comp, ext) = match exts.next()? {
        ext if ext.eq_ignore_ascii_case("gz") => (Compression::Gzip, exts.next()?),
        ext => (Compression::None, ext),
    };

    match ext.to_ascii_lowercase().as_str() {
        "gpx" => Some((MediaType::Gpx, comp)),
        "fit" => Some((MediaType::Fit, comp)),
        "tcx" => Some((MediaType::Tcx, comp)),
        _ => None,
    }
}

pub fn upsert(
    conn: &mut rusqlite::Connection,
    name: &str,
    mut activity: RawActivity,
    config: &db::Config,
) -> Result<i64> {
    let tx = conn.transaction()?;

    // Every source spells activity types its own way. This is the one place
    // all of them pass through, so settle on the canonical spelling here.
    activity_type::apply(&mut activity.properties);

    // Round floats in a JSON value to reduce storage precision noise
    for val in activity.properties.values_mut() {
        if let Some(n) = val.as_f64()
            && !val.is_i64()
            && !val.is_u64()
        {
            let mult = 10_000.0;
            *val = ((n * mult).round() / mult).into();
        }
    }

    let activity_id: i64 = tx.query_row(
        "\
        INSERT INTO activities (file, title, start_time, properties, created_at) \
        VALUES (?, ?, ?, JSONB(?), ?) \
        ON CONFLICT (file) DO UPDATE SET \
            title = excluded.title \
            , start_time = excluded.start_time \
            , properties = excluded.properties \
            , created_at = excluded.created_at \
        RETURNING id",
        params![
            name,
            activity.title,
            // Stored as TEXT and filtered lexically, so offsets must be uniform.
            activity.start_time.map(|t| t.to_offset(UtcOffset::UTC)),
            serde_json::to_string(&activity.properties)?,
            OffsetDateTime::now_utc(),
        ],
        |row| row.get(0),
    )?;

    // Clean up any existing tiles if we're replacing an existing activity ID
    tx.execute(
        "DELETE FROM activity_tiles WHERE activity_id = ?",
        params![activity_id],
    )?;

    let mut insert_tile = tx.prepare_cached(
        "\
        INSERT INTO activity_tiles (activity_id, z, x, y, coords) \
        VALUES (?, ?, ?, ?, ?)",
    )?;

    let tile_size = config.tile_extent as f64;
    for (tile, line) in activity.clip_to_tiles(config).iter() {
        // Have to type-dance a bit because geo::Simplify requires f64
        let simplified_line = line
            .map_coords(|c| {
                // For reasons I cannot remember, we store tile activity data
                // with inverted Y coordinates from the pixel data.
                let flip_y = tile_size - c.y;
                (c.x, flip_y).into()
            })
            .simplify(4.0);

        let coords = encode_line(&simplified_line)?;
        insert_tile.insert(params![activity_id, tile.z, tile.x, tile.y, coords])?;
    }

    drop(insert_tile);
    tx.commit()?;

    Ok(activity_id)
}

pub struct PropertySource {
    base_dir: PathBuf,
    path_props: HashMap<PathBuf, HashMap<String, serde_json::Value>>,
}

impl Default for PropertySource {
    fn default() -> Self {
        Self {
            base_dir: PathBuf::new(),
            path_props: HashMap::new(),
        }
    }
}

impl PropertySource {
    pub fn from_csv(csv_path: &Path) -> Result<Self> {
        const JOIN_COL: &str = "filename";

        let base_dir = csv_path.parent().unwrap_or(Path::new("/")).canonicalize()?;

        let mut rdr = csv::Reader::from_path(csv_path)?;
        let mut path_props = HashMap::new();

        // Normalize header naming
        let headers = StringRecord::from_iter(
            rdr.headers()?
                .iter()
                .map(|hdr| hdr.to_lowercase().replace(' ', "_")),
        );
        rdr.set_headers(headers);

        for row in rdr.deserialize() {
            let mut row: HashMap<String, String> = row?;

            // Only keep the non-empty keys
            row.retain(|_k, v| !v.trim().is_empty());

            // TODO: report error if this is missing
            let Some(filename) = row.remove(JOIN_COL) else {
                tracing::warn!(?row, "missing {JOIN_COL} column");
                continue;
            };

            let json_props = row
                .into_iter()
                .map(|(k, v)| {
                    let val =
                        serde_json::Value::from_str(&v).unwrap_or(serde_json::Value::String(v));
                    (k, val)
                })
                .collect();

            path_props.insert(PathBuf::from(filename), json_props);
        }

        Ok(Self {
            base_dir,
            path_props,
        })
    }

    fn file_key(&self, path: &Path) -> Option<String> {
        // When we're importing from a Strava activity export, normalize the
        // file names so that we can de-dupe imports more effectively later (via
        // API or some such).
        if let Some(id) = self.strava_activity_id(path) {
            return Some(format!("strava:{id}"));
        }

        Some(path.to_str()?.to_owned())
    }

    fn lookup_props(&self, path: &Path) -> Option<&HashMap<String, serde_json::Value>> {
        // Convert /../../export/activities/file.gpx => activities/file.gpx
        let basename = path.strip_prefix(&self.base_dir).ok()?;
        self.path_props.get(basename)
    }

    /// Check if metadata structure matches Strava activity export format and
    /// return the `Activity ID` if so.
    fn strava_activity_id(&self, path: &Path) -> Option<String> {
        const STRAVA_ACTIVITY_ID_COL: &str = "activity_id";

        let props = self.lookup_props(path)?;
        match props.get(STRAVA_ACTIVITY_ID_COL)? {
            serde_json::Value::Number(n) => Some(n.to_string()),
            serde_json::Value::String(s) => Some(s.clone()),
            _ => None,
        }
    }

    /// Merge properties from the attribute source into the activity. Returns
    /// whether that included an `activity_type`.
    fn enrich(&self, path: &Path, activity: &mut RawActivity) -> bool {
        let Some(props) = self.lookup_props(path) else {
            // We'll get here if there are activities in the import directory which don't have
            // a corresponding line in the metadata file.
            return false;
        };

        for (k, v) in props {
            activity.properties.insert(k.clone(), v.clone());
        }

        props.contains_key(activity_type::ACTIVITY_TYPE)
    }
}

/// The set of `file` keys already stored, used to skip re-importing activities.
pub fn known_files(conn: &rusqlite::Connection) -> Result<HashSet<String>> {
    let files = conn
        .prepare(
            "\
            SELECT DISTINCT file FROM activities
            UNION

            -- Also try to dedupe Garmin activities imported via intervals.icu
            SELECT DISTINCT 'garmin:' || (properties ->> 'external_id')
            FROM activities
            WHERE file LIKE 'intervals_icu:%'
              AND properties ->> 'source' = 'GARMIN_CONNECT'
            ",
        )?
        .query_map([], |row| row.get(0))?
        .filter_map(|n| n.ok())
        .collect();
    Ok(files)
}

pub fn import_path(
    path: &Path,
    db: &Database,
    config: &Config,
    prop_source: &PropertySource,
    options: &ImportOptions,
) -> Result<()> {
    let mut conn = db.connection()?;

    // Skip any files that are already in the database.
    let known_files = known_files(&conn)?;

    tracing::info!(
        path = ?path,
        count_known_files = known_files.len(),
        "starting activity import"
    );

    let imported = AtomicU32::new(0);
    let skipped = AtomicU32::new(0);
    let already_imported = AtomicU32::new(0);
    let failed = AtomicU32::new(0);

    let (tx, rx) = mpsc::sync_channel::<(String, RawActivity)>(64);

    // Read activity files in parallel, but write to DB sequentially to avoid
    // lock contention.
    std::thread::scope(|scope| {
        let write_thread = scope.spawn(|| -> Result<()> {
            for (file_key, activity) in rx {
                upsert(&mut conn, &file_key, activity, config)
                    .with_context(|| format!("failed to import {file_key}"))?;

                imported.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        });

        let read_result = WalkDir::new(path)
            .into_iter()
            .par_bridge()
            .filter_map(|dir| {
                let dir = dir.ok()?;
                if !dir.file_type().is_file() {
                    return None;
                }

                let path = dir.path();

                let file_key = prop_source.file_key(path)?;
                if !known_files.contains(&file_key) {
                    Some((path.to_owned(), file_key))
                } else {
                    tracing::debug!(?path, "skipping, already imported");
                    skipped.fetch_add(1, Ordering::Relaxed);
                    already_imported.fetch_add(1, Ordering::Relaxed);
                    None
                }
            })
            .try_for_each_with(tx, |tx, (path, file_key)| {
                let activities = match read_file(&path, options.keep_virtual) {
                    Ok(activities) => activities,
                    Err(err) => {
                        tracing::error!(?path, ?err, "failed to read activity");
                        failed.fetch_add(1, Ordering::Relaxed);
                        return Ok(());
                    }
                };

                let send = |tx: &mpsc::SyncSender<_>, key: String, activity: RawActivity| {
                    tx.send((key, activity))
                        .map_err(|_| anyhow!("DB writer finished before activity reader"))
                };

                // The first activity is stored under the plain file key, which
                // is what marks this file as already imported next time. Hold
                // it back until the rest of the file is in, so an interrupted
                // import of a big multi-track file is picked up again.
                let mut first = None;
                let mut count = 0;

                for (index, activity) in activities.enumerate() {
                    count += 1;
                    let key = track_key(&file_key, index);

                    let mut activity = match activity {
                        Ok(Some(activity)) => activity,
                        Ok(None) => {
                            tracing::debug!(?path, track = index + 1, "skipping, no track data");
                            skipped.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                        Err(err) => {
                            tracing::error!(
                                ?path,
                                track = index + 1,
                                ?err,
                                "failed to read activity"
                            );
                            failed.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }
                    };

                    if index > 0 && known_files.contains(&key) {
                        tracing::debug!(?path, track = index + 1, "skipping, already imported");
                        skipped.fetch_add(1, Ordering::Relaxed);
                        already_imported.fetch_add(1, Ordering::Relaxed);
                        continue;
                    }

                    tracing::debug!(?path, track = index + 1, "importing activity");

                    // Merge with activity properties
                    let has_csv_type = prop_source.enrich(&path, &mut activity);

                    // The type given for the whole run overrides what the
                    // file says, but not the CSV, which is about this file.
                    if let Some(ty) = &options.activity_type
                        && !has_csv_type
                    {
                        activity_type::set(&mut activity.properties, ty);
                    }

                    if index == 0 {
                        first = Some(activity);
                    } else {
                        send(tx, key, activity)?;
                    }
                }

                if count == 0 {
                    tracing::debug!(?path, "skipping, no track data");
                    skipped.fetch_add(1, Ordering::Relaxed);
                }

                match first {
                    Some(activity) => send(tx, file_key, activity),
                    None => Ok(()),
                }
            });

        let write_result = write_thread.join().expect("db writer thread panicked");
        write_result.and(read_result)
    })?;

    // Update table statistics post-import
    conn.execute_batch("ANALYZE;")?;

    tracing::info!(
        ?imported,
        ?skipped,
        ?failed,
        "finished import from {:?}",
        path
    );

    // Activities which are already stored aren't read again, so they keep
    // the type they have.
    let already_imported = already_imported.into_inner();
    if let Some(ty) = &options.activity_type
        && already_imported > 0
    {
        tracing::warn!(
            "skipped {already_imported} files or tracks which were already imported, \
             so --activity-type {ty:?} was not applied to them"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_get_file_type_ignores_case() {
        for (name, gzipped) in [
            ("ride.fit", false),
            ("RIDE.FIT", false),
            ("Ride.Gpx", false),
            ("ride.TCX", false),
            ("ride.FIT.gz", true),
            ("RIDE.GPX.GZ", true),
        ] {
            let (_, comp) = get_file_type(name).expect(name);
            assert_eq!(matches!(comp, Compression::Gzip), gzipped, "{name}");
        }

        assert!(matches!(
            get_file_type("RIDE.FIT"),
            Some((MediaType::Fit, Compression::None))
        ));
        assert!(get_file_type("ride.txt").is_none());
        assert!(get_file_type("ride.gz").is_none());
    }

    fn test_activity(coords: Vec<(f64, f64)>) -> RawActivity {
        RawActivity {
            title: None,
            start_time: None,
            properties: HashMap::new(),
            tracks: MultiLineString::from(LineString::from(coords)),
        }
    }

    #[test]
    fn test_clip_splits_lines_at_large_jumps() {
        let config = db::Config {
            zoom_levels: vec![8, 16],
            trim_dist: 0.0,
            ..db::Config::default()
        };

        let activity = test_activity(vec![
            (13.4001, 52.5201),
            (13.4002, 52.5202),
            (13.6001, 52.5201),
            (13.6002, 52.5202),
        ]);

        let clipped = activity.clip_to_tiles(&config);
        for z in config.zoom_levels {
            let lines: Vec<_> = clipped
                .iter()
                .filter(|(tile, _)| tile.z == z)
                .map(|(_, line)| line.0.len())
                .collect();
            assert_eq!(lines, [2, 2], "z{z}");
        }
    }

    /// A minimal FIT file: two `record` messages with a 64 bit timestamp.
    fn fit_with_timestamp(timestamp: i64) -> Vec<u8> {
        // Definition: local type 0, little endian, global message 20 (record),
        // fields as (number, size, base type).
        let mut body = vec![0x40, 0, 0, 20, 0, 3];
        body.extend_from_slice(&[253, 8, 0x8e]); // timestamp, sint64
        body.extend_from_slice(&[0, 4, 0x85]); // position_lat, sint32
        body.extend_from_slice(&[1, 4, 0x85]); // position_long, sint32

        for (lat, lng) in [(626_000_000i32, 159_000_000i32), (626_001_000, 159_001_000)] {
            body.push(0);
            body.extend_from_slice(&timestamp.to_le_bytes());
            body.extend_from_slice(&lat.to_le_bytes());
            body.extend_from_slice(&lng.to_le_bytes());
        }

        let mut file = vec![14, 0x20, 0, 0];
        file.extend_from_slice(&(body.len() as u32).to_le_bytes());
        file.extend_from_slice(b".FIT");
        file.extend_from_slice(&[0, 0]); // header CRC, not validated
        file.extend(body);
        file.extend_from_slice(&[0, 0]); // data CRC, not validated
        file
    }

    fn read_fit(bytes: Vec<u8>) -> Result<Option<RawActivity>> {
        read(
            std::io::Cursor::new(bytes),
            MediaType::Fit,
            Compression::None,
        )
    }

    #[test]
    fn test_fit_out_of_range_timestamp_is_an_error() {
        let activity = read_fit(fit_with_timestamp(1_000_000_000))
            .unwrap()
            .expect("valid file should parse");
        assert_eq!(activity.start_time.unwrap().year(), 2021);
        assert_eq!(activity.tracks.0[0].0.len(), 2);

        // Past year 9999, which `time` can't represent.
        assert!(read_fit(fit_with_timestamp(400_000_000_000)).is_err());
        assert!(read_fit(fit_with_timestamp(-400_000_000_000)).is_err());

        // Far enough out that fitparser itself panics.
        assert!(read_fit(fit_with_timestamp(10_000_000_000_000_000)).is_err());
        assert!(read_fit(fit_with_timestamp(i64::MIN)).is_err());
    }

    #[test]
    fn test_track_key_format() {
        // The first (usually only) activity in a file keeps the file's key.
        assert_eq!(track_key("/data/ride.gpx", 0), "/data/ride.gpx");
        assert_eq!(track_key("upload:ride.gpx", 0), "upload:ride.gpx");
        assert_eq!(track_key("strava:123", 0), "strava:123");

        // Later ones append their one-based position in the file.
        assert_eq!(track_key("/data/all.gpx", 1), "/data/all.gpx#2");
        assert_eq!(track_key("upload:all.gpx.gz", 9), "upload:all.gpx.gz#10");
    }

    const MULTI_TRACK: &str = "tests/fixtures_multitrack/multi_track.gpx";

    #[test]
    fn test_read_all_gzipped_gpx() {
        use std::io::Write;

        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        gz.write_all(&std::fs::read(MULTI_TRACK).unwrap()).unwrap();
        let bytes = std::io::Cursor::new(gz.finish().unwrap());

        let activities: Vec<_> =
            read_all(bytes, MediaType::Gpx, Compression::Gzip, false).collect();
        assert_eq!(activities.len(), 5, "one item per <trk>");

        let readable = activities.iter().filter(|a| matches!(a, Ok(Some(_))));
        assert_eq!(readable.count(), 3);
    }

    #[test]
    fn test_read_returns_first_activity() {
        let file = File::open(MULTI_TRACK).unwrap();
        let activity = read(file, MediaType::Gpx, Compression::None)
            .unwrap()
            .unwrap();
        assert_eq!(activity.title.as_deref(), Some("Morning Loop"));
    }

    /// `(file, created_at)` for every stored activity, ordered by key.
    fn stored_activities(db: &Database) -> Vec<(String, String)> {
        let conn = db.connection().unwrap();
        let mut stmt = conn
            .prepare("SELECT file, created_at FROM activities ORDER BY file")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn import(db: &Database, path: &Path) {
        import_with(db, path, &ImportOptions::default());
    }

    fn import_with(db: &Database, path: &Path, options: &ImportOptions) {
        let config = db.load_config().unwrap();
        import_path(path, db, &config, &PropertySource::default(), options).unwrap();
    }

    #[test]
    fn test_import_multi_track_file() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(&dir.path().join("test.sqlite3")).unwrap();
        let path = Path::new(MULTI_TRACK).canonicalize().unwrap();
        let file_key = path.to_str().unwrap();

        import(&db, &path);

        // Track 3 is unreadable and track 4 is virtual. The rest keep the
        // position they have in the file.
        let files: Vec<_> = stored_activities(&db).into_iter().map(|a| a.0).collect();
        assert_eq!(
            files,
            [
                file_key.to_owned(),
                format!("{file_key}#2"),
                format!("{file_key}#5")
            ]
        );

        let conn = db.connection().unwrap();
        let (title, activity_type, start_time): (String, Option<String>, String) = conn
            .query_row(
                "SELECT title, properties ->> 'activity_type', start_time \
                 FROM activities WHERE file = ?",
                params![format!("{file_key}#2")],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "Spring R&R <fast> ---- Racing");
        assert_eq!(activity_type, None);
        assert!(start_time.starts_with("2021-04-02"), "{start_time}");

        let tiles: i64 = conn
            .query_row(
                "SELECT count(DISTINCT activity_id) FROM activity_tiles",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tiles, 3, "each activity has its own tiles");
    }

    #[test]
    fn test_reimport_multi_track_file_skips() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(&dir.path().join("test.sqlite3")).unwrap();
        let path = Path::new(MULTI_TRACK).canonicalize().unwrap();

        import(&db, &path);
        let first = stored_activities(&db);
        assert_eq!(first.len(), 3);

        // Importing the file again, alone or via its directory, changes nothing.
        import(&db, &path);
        import(&db, path.parent().unwrap());
        assert_eq!(first, stored_activities(&db));
    }

    #[test]
    fn test_interrupted_multi_track_import_resumes() {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(&dir.path().join("test.sqlite3")).unwrap();
        let path = Path::new(MULTI_TRACK).canonicalize().unwrap();
        let file_key = path.to_str().unwrap();

        import(&db, &path);
        let first = stored_activities(&db);

        // The plain file key is written last, so a file which was only partly
        // imported looks like this: later tracks present, the first missing.
        db.connection()
            .unwrap()
            .execute(
                "DELETE FROM activities WHERE file IN (?, ?)",
                params![file_key, format!("{file_key}#5")],
            )
            .unwrap();

        import(&db, &path);
        let second = stored_activities(&db);

        let files = |a: &[(String, String)]| a.iter().map(|a| a.0.clone()).collect::<Vec<_>>();
        assert_eq!(files(&first), files(&second), "missing tracks are back");
        assert_eq!(first[1], second[1], "the track already stored is untouched");
    }

    #[test]
    fn test_upsert_stores_no_empty_lines() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();
        let track = vec![(13.40, 52.52), (13.41, 52.53), (13.42, 52.54)];
        upsert(
            &mut conn,
            "a.gpx",
            test_activity(track),
            &db::Config::default(),
        )
        .unwrap();

        // length < 8 is based on the encoded coordinate format (2x u16 = 8 bytes)
        let (rows, short): (i64, i64) = conn
            .query_row(
                "SELECT count(*), sum(length(coords) < 8) FROM activity_tiles",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert!(rows > 0);
        assert_eq!(short, 0, "{short} of {rows} rows have < 2 points");
    }

    fn tcx_with_time(time: &str) -> Vec<u8> {
        format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<TrainingCenterDatabase xmlns="http://www.garmin.com/xmlschemas/TrainingCenterDatabase/v2">
<Activities><Activity Sport="Biking"><Id>2020-01-01T00:00:00Z</Id>
<Lap StartTime="2020-01-01T00:00:00Z"><TotalTimeSeconds>1</TotalTimeSeconds>
<DistanceMeters>1</DistanceMeters><Calories>1</Calories><Intensity>Active</Intensity>
<TriggerMethod>Manual</TriggerMethod><Track>
<Trackpoint><Time>{time}</Time><Position><LatitudeDegrees>52.52</LatitudeDegrees>
<LongitudeDegrees>13.40</LongitudeDegrees></Position></Trackpoint>
<Trackpoint><Time>{time}</Time><Position><LatitudeDegrees>52.53</LatitudeDegrees>
<LongitudeDegrees>13.41</LongitudeDegrees></Position></Trackpoint>
</Track></Lap></Activity></Activities></TrainingCenterDatabase>"#
        )
        .into_bytes()
    }

    #[test]
    fn test_tcx_out_of_range_timestamp_is_an_error() {
        let read_tcx = |time| {
            read(
                std::io::Cursor::new(tcx_with_time(time)),
                MediaType::Tcx,
                Compression::None,
            )
        };

        let activity = read_tcx("2020-01-01T00:00:00Z").unwrap().unwrap();
        assert_eq!(activity.start_time.unwrap().year(), 2020);

        // In UTC these land in year 10000 and later.
        assert!(read_tcx("9999-12-31T23:59:59-23:00").is_err());
        assert!(read_tcx("+20000-01-01T00:00:00Z").is_err());
    }

    #[test]
    fn test_reupsert_replaces_tiles_in_place() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();
        let config = db::Config::default();

        let track = vec![(13.40, 52.52), (13.41, 52.53), (13.42, 52.54)];
        let count_tiles = |conn: &rusqlite::Connection| -> i64 {
            conn.query_row("SELECT count(*) FROM activity_tiles", [], |r| r.get(0))
                .unwrap()
        };

        let first = upsert(
            &mut conn,
            "upload:a.gpx",
            test_activity(track.clone()),
            &config,
        )
        .expect("first insert");
        let tiles = count_tiles(&conn);

        let second = upsert(
            &mut conn,
            "upload:a.gpx",
            test_activity(track.clone()),
            &config,
        )
        .expect("second insert");

        assert_eq!(first, second, "re-upsert should reuse the activity id");
        assert_eq!(tiles, count_tiles(&conn), "stale tiles should be replaced");
    }

    #[test]
    fn test_read_bounds_decompressed_size() {
        use std::io::Write;

        // 1MB of whitespace (valid ahead of an XML root) in a few KB of gzip.
        let mut gz = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        gz.write_all(&vec![b' '; 1024 * 1024]).unwrap();
        let bomb = gz.finish().unwrap();
        assert!(bomb.len() < 32 * 1024, "{}", bomb.len());

        let read_bomb = |kind| {
            let rdr = std::io::Cursor::new(bomb.clone());
            read_limited(rdr, kind, Compression::Gzip, 64 * 1024)
        };

        let err = read_bomb(MediaType::Fit).err().expect("should be rejected");
        assert!(format!("{err:?}").contains("too large"), "{err:?}");

        // The XML parsers wrap the read error in their own, so only check that
        // they stop.
        assert!(read_bomb(MediaType::Tcx).is_err());
        assert!(read_bomb(MediaType::Gpx).is_err());

        // Files under the limit are unaffected.
        let file = File::open("tests/fixtures/activities/sample.fit").unwrap();
        let limit = file.metadata().unwrap().len();
        let activity = read_limited(file, MediaType::Fit, Compression::None, limit);
        assert!(activity.unwrap().is_some());
    }

    const FIXTURES: &str = "tests/fixtures/activities";

    /// `key => properties` of every stored activity. `key` is the file
    /// key, less everything up to the last `/`.
    fn stored_properties(db: &Database) -> HashMap<String, serde_json::Value> {
        let conn = db.connection().unwrap();
        let mut stmt = conn
            .prepare("SELECT file, json(properties) FROM activities")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .map(|(file, props)| {
                let name = file.rsplit('/').next().unwrap().to_owned();
                (name, serde_json::from_str(&props).unwrap())
            })
            .collect()
    }

    fn file_db() -> (tempfile::TempDir, Database) {
        let dir = tempfile::tempdir().unwrap();
        let db = Database::new(&dir.path().join("test.sqlite3")).unwrap();
        (dir, db)
    }

    fn fixture(name: &str) -> PathBuf {
        Path::new(FIXTURES).join(name).canonicalize().unwrap()
    }

    const NULL: serde_json::Value = serde_json::Value::Null;

    #[test]
    fn test_import_sets_activity_type_for_every_format() {
        let (_dir, db) = file_db();
        import(&db, &fixture(""));

        let props = stored_properties(&db);
        assert_eq!(props.len(), 3, "virtual activities are skipped");

        // FIT: from `sport` and `sub_sport`, which stay as they are.
        let fit = &props["sample.fit"];
        assert_eq!(fit["sport"], "cycling");
        assert_eq!(fit["sub_sport"], "generic");
        assert_eq!(fit["activity_type"], "cycling");
        assert_eq!(fit["source_activity_type"], NULL);
        assert_eq!(fit["virtual"], NULL);

        // TCX: the `Sport` attribute of the <Activity>.
        let tcx = &props["sample.tcx"];
        assert_eq!(tcx["activity_type"], "cycling");
        assert_eq!(tcx["source_activity_type"], "Biking");

        // GPX: <type>.
        let gpx = &props["sample.gpx"];
        assert_eq!(gpx["activity_type"], "cycling");
        assert_eq!(gpx["source_activity_type"], "ride");
    }

    #[test]
    fn test_upsert_normalizes_every_source() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();
        let config = db::Config::default();

        let cases = [
            // (file key, properties as the source gives them, type, original)
            (
                "strava:1",
                serde_json::json!({"activity_type": "Ride", "sport_type": "MountainBikeRide"}),
                Some("mountain_biking"),
                Some("Ride"),
            ),
            (
                "strava:2",
                serde_json::json!({"activity_type": "Run", "sport_type": "Run"}),
                Some("running"),
                Some("Run"),
            ),
            (
                "intervals_icu:1",
                serde_json::json!({"activity_type": "GravelRide", "sport": "cycling"}),
                Some("gravel_cycling"),
                Some("GravelRide"),
            ),
            (
                "garmin:1",
                serde_json::json!({"activity_type": "road_biking", "sport": "cycling"}),
                Some("road_cycling"),
                Some("road_biking"),
            ),
            (
                "garmin:2",
                serde_json::json!({"activity_type": "cycling"}),
                Some("cycling"),
                None,
            ),
            (
                "upload:walk.fit",
                serde_json::json!({"sport": "walking", "sub_sport": "generic"}),
                Some("walking"),
                None,
            ),
            (
                "/data/custom.gpx",
                serde_json::json!({"activity_type": "Dog Walking"}),
                Some("Dog Walking"),
                None,
            ),
            ("/data/untyped.gpx", serde_json::json!({}), None, None),
        ];

        for (key, properties, ..) in &cases {
            let mut activity = test_activity(vec![(13.40, 52.52), (13.41, 52.53)]);
            activity.properties = serde_json::from_value(properties.clone()).unwrap();
            upsert(&mut conn, key, activity, &config).unwrap();
        }

        for (key, _, activity_type, original) in cases {
            let stored: (Option<String>, Option<String>) = conn
                .query_row(
                    "SELECT properties ->> 'activity_type', properties ->> 'source_activity_type' \
                     FROM activities WHERE file = ?",
                    params![key],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .unwrap();
            assert_eq!(
                (stored.0.as_deref(), stored.1.as_deref()),
                (activity_type, original),
                "{key}"
            );
        }
    }

    #[test]
    fn test_keep_virtual() {
        let (_dir, db) = file_db();
        let keep = ImportOptions {
            keep_virtual: true,
            ..ImportOptions::default()
        };

        // Without the flag they're skipped, as ever.
        import(&db, &fixture("virtual"));
        assert!(stored_properties(&db).is_empty());

        // Nothing was stored for them, so a later run with the flag isn't
        // told they're already imported, and picks them up.
        import_with(&db, &fixture("virtual"), &keep);
        let props = stored_properties(&db);
        assert_eq!(props.len(), 2);

        let fit = &props["virtual-ride.fit"];
        assert_eq!(fit["virtual"], true);
        assert_eq!(fit["sub_sport"], "virtual_activity");
        assert_eq!(fit["activity_type"], "cycling");
        assert_eq!(fit["source_activity_type"], NULL);

        let gpx = &props["virtual_ride.gpx"];
        assert_eq!(gpx["virtual"], true);
        assert_eq!(gpx["activity_type"], "cycling");
        assert_eq!(gpx["source_activity_type"], "VirtualRide");

        // And a run without the flag afterwards leaves them where they are.
        import(&db, &fixture("virtual"));
        assert_eq!(stored_properties(&db), props);
    }

    #[test]
    fn test_keep_virtual_leaves_other_activities_untagged() {
        let (_dir, db) = file_db();
        let keep = ImportOptions {
            keep_virtual: true,
            ..ImportOptions::default()
        };
        import_with(&db, &fixture(""), &keep);

        let props = stored_properties(&db);
        assert_eq!(props.len(), 5);
        let tagged = props.values().filter(|p| p["virtual"] == true).count();
        assert_eq!(tagged, 2);
        assert!(props.values().all(|p| p["virtual"] != false));

        let count = |filter: &str| {
            let filter = db::ActivityFilter::new(None, None, Some(filter.parse().unwrap()));
            db.activity_count(&filter).unwrap()
        };
        assert_eq!(count("virtual = true"), 2);
        assert_eq!(count("virtual != true"), 3);
        assert_eq!(count("activity_type = cycling"), 5);
        assert_eq!(count("activity_type = cycling && virtual != true"), 3);
        assert_eq!(count("source_activity_type = VirtualRide"), 1);
    }

    #[test]
    fn test_keep_virtual_in_a_multi_track_file() {
        let path = Path::new(MULTI_TRACK).canonicalize().unwrap();
        let keep = ImportOptions {
            keep_virtual: true,
            ..ImportOptions::default()
        };

        let (_dir, db) = file_db();
        import_with(&db, &path, &keep);
        let props = stored_properties(&db);
        assert_eq!(props.len(), 4, "track 4 is the virtual one");
        assert_eq!(props["multi_track.gpx#4"]["virtual"], true);
        assert_eq!(props["multi_track.gpx#4"]["activity_type"], "cycling");
        assert_eq!(props["multi_track.gpx#5"]["virtual"], NULL);

        // A file whose first track is already stored isn't read again, so
        // here the flag comes too late for its virtual track.
        let (_dir, db) = file_db();
        import(&db, &path);
        import_with(&db, &path, &keep);
        assert_eq!(stored_properties(&db).len(), 3);
    }

    fn with_type(ty: &str) -> ImportOptions {
        ImportOptions {
            activity_type: Some(ty.to_owned()),
            ..ImportOptions::default()
        }
    }

    #[test]
    fn test_activity_type_option_sets_every_format() {
        let (_dir, db) = file_db();
        import_with(&db, &fixture(""), &with_type("racing"));

        let props = stored_properties(&db);
        assert_eq!(props.len(), 3);
        assert!(props.values().all(|p| p["activity_type"] == "racing"));

        // What the file said is kept: the detected type for FIT, and the
        // file's own spelling for the others.
        assert_eq!(props["sample.fit"]["source_activity_type"], "cycling");
        assert_eq!(props["sample.fit"]["sport"], "cycling");
        assert_eq!(props["sample.tcx"]["source_activity_type"], "Biking");
        assert_eq!(props["sample.gpx"]["source_activity_type"], "ride");
    }

    #[test]
    fn test_activity_type_option_sets_every_track() {
        let (_dir, db) = file_db();
        let path = Path::new(MULTI_TRACK).canonicalize().unwrap();
        import_with(&db, &path, &with_type("Dog Walking"));

        let props = stored_properties(&db);
        assert_eq!(props.len(), 3);
        assert!(props.values().all(|p| p["activity_type"] == "Dog Walking"));

        // Track 2 has no <type>, so there's nothing to keep for it.
        assert_eq!(props["multi_track.gpx#2"]["source_activity_type"], NULL);
        assert_ne!(props["multi_track.gpx"]["source_activity_type"], NULL);
    }

    #[test]
    fn test_activity_type_option_is_normalized() {
        let (_dir, db) = file_db();
        import_with(
            &db,
            &fixture("sample.fit"),
            &with_type("Mountain Bike Ride"),
        );
        import_with(&db, &fixture("sample.tcx"), &with_type("Ride"));

        let props = stored_properties(&db);
        assert_eq!(props["sample.fit"]["activity_type"], "mountain_biking");
        assert_eq!(props["sample.fit"]["source_activity_type"], "cycling");

        // The same type as the file's: still the file's spelling that's kept.
        assert_eq!(props["sample.tcx"]["activity_type"], "cycling");
        assert_eq!(props["sample.tcx"]["source_activity_type"], "Biking");
    }

    #[test]
    fn test_activity_type_option_with_keep_virtual() {
        let (_dir, db) = file_db();
        let options = ImportOptions {
            keep_virtual: true,
            activity_type: Some("racing".to_owned()),
        };
        import_with(&db, &fixture("virtual"), &options);

        let props = stored_properties(&db);
        assert_eq!(props.len(), 2);
        for p in props.values() {
            assert_eq!(p["activity_type"], "racing");
            assert_eq!(p["virtual"], true);
        }
        assert_eq!(props["virtual-ride.fit"]["source_activity_type"], "cycling");
        assert_eq!(
            props["virtual_ride.gpx"]["source_activity_type"],
            "VirtualRide"
        );
    }

    #[test]
    fn test_activity_type_option_skips_known_files() {
        let (_dir, db) = file_db();
        import(&db, &fixture(""));
        let before = stored_properties(&db);

        import_with(&db, &fixture(""), &with_type("racing"));
        assert_eq!(stored_properties(&db), before, "no silent re-import");
    }

    #[test]
    fn test_csv_activity_type_wins_over_option() {
        use std::io::Write;

        // The CSV names files relative to itself.
        let dir = tempfile::tempdir().unwrap();
        for name in ["sample.fit", "sample.gpx", "sample.tcx"] {
            std::fs::copy(fixture(name), dir.path().join(name)).unwrap();
        }
        let csv_path = dir.path().join("meta.csv");
        let mut csv = File::create(&csv_path).unwrap();
        writeln!(csv, "filename,Activity Type,gear").unwrap();
        writeln!(csv, "sample.fit,Gravel Ride,bike").unwrap();
        writeln!(csv, "sample.gpx,,bike").unwrap();
        drop(csv);

        let db = Database::new(&dir.path().join("test.sqlite3")).unwrap();
        let config = db.load_config().unwrap();
        let prop_source = PropertySource::from_csv(&csv_path).unwrap();
        let root = dir.path().canonicalize().unwrap();

        import_path(&root, &db, &config, &prop_source, &with_type("racing")).unwrap();
        let props = stored_properties(&db);

        // The CSV row has a type: it wins, and is normalized.
        assert_eq!(props["sample.fit"]["activity_type"], "gravel_cycling");
        assert_eq!(props["sample.fit"]["source_activity_type"], "Gravel Ride");
        assert_eq!(props["sample.fit"]["gear"], "bike");

        // The row's type is blank, or there's no row: the option applies.
        assert_eq!(props["sample.gpx"]["activity_type"], "racing");
        assert_eq!(props["sample.gpx"]["gear"], "bike");
        assert_eq!(props["sample.tcx"]["activity_type"], "racing");
    }

    #[test]
    fn test_csv_activity_type_is_normalized() {
        let (_dir, db) = file_db();
        let config = db.load_config().unwrap();
        let prop_source =
            PropertySource::from_csv(Path::new("tests/fixtures/metadata.csv")).unwrap();
        let root = Path::new("tests/fixtures").canonicalize().unwrap();

        import_path(&root, &db, &config, &prop_source, &ImportOptions::default()).unwrap();
        let props = stored_properties(&db);

        // The CSV has `ride`, `run`, and `workout`.
        assert_eq!(props["sample.gpx"]["activity_type"], "cycling");
        assert_eq!(props["sample.gpx"]["source_activity_type"], "ride");
        assert_eq!(props["sample.tcx"]["activity_type"], "running");
        assert_eq!(props["sample.tcx"]["source_activity_type"], "run");
        assert_eq!(props["sample.fit"]["activity_type"], "workout");
        assert_eq!(props["sample.fit"]["source_activity_type"], NULL);
    }
}
