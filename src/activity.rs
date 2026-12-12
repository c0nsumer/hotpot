use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufReader, Read};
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
use geo::{Distance, Euclidean, MapCoords};
use geo_types::{LineString, MultiLineString, Point};
use rayon::iter::{ParallelBridge, ParallelIterator};
use rusqlite::{OptionalExtension, params};
use time::{OffsetDateTime, UtcOffset};
use walkdir::WalkDir;

use crate::activity_type;
use crate::db;
use crate::db::{Config, Database, encode_line};
use crate::dedup::{self, MatchKind, Signature};
use crate::file::gpx::GpxTracks;
use crate::file::tcx::parse_tcx;
use crate::tile::{BBox, LngLat, Tile, WebMercator};
use crate::track_stats::{TrackPoint, TrackStats, time_range};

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
    /// When the first and last points were recorded (Unix seconds), for
    /// sources which say. Unlike `start_time`, which can come from a file's
    /// header or an API, this is always from the points themselves.
    pub point_times: Option<(i64, i64)>,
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
        MediaType::Tcx => Box::new(std::iter::once_with(move || parse_tcx(reader))),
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
        // fitparser indexes past the end of the input when a header says it
        // is longer than what is left of the file, which panics.
        let (rest, obj) = catch_unwind(AssertUnwindSafe(|| fit_stream.deserialize_next(input)))
            .map_err(|_| anyhow!("FIT decoder panicked on malformed file"))??;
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
        point_times: time_range(&track_points),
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

/// Store an activity under the key `name`, replacing whatever that key held.
///
/// This doesn't look for the same activity under another key. Everything
/// which imports goes through [`upsert_unique`], which does.
pub fn upsert(
    conn: &mut rusqlite::Connection,
    name: &str,
    activity: RawActivity,
    config: &db::Config,
) -> Result<i64> {
    let identity = Identity::of(&activity);
    let tx = write_transaction(conn)?;
    let activity_id = upsert_tx(&tx, name, activity, identity, config)?;
    tx.commit()?;

    Ok(activity_id)
}

/// Start a transaction which holds the write lock from its first statement.
///
/// A plain (deferred) transaction which reads before it writes, as the
/// duplicate lookup does, only asks for the write lock at its first write. If
/// another connection has written in the meantime, SQLite fails it there and
/// then with "database is locked", without waiting out the busy timeout. Two
/// uploads at the same moment were enough for that.
fn write_transaction(conn: &mut rusqlite::Connection) -> Result<rusqlite::Transaction<'_>> {
    Ok(conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?)
}

/// What became of an activity given to [`upsert_unique`].
#[derive(Debug, PartialEq, Eq)]
pub enum Upserted {
    /// Stored, with this id.
    Stored(i64),
    /// Stored, in place of the identical activity which was under the key
    /// `displaced`. That key is now recorded as the duplicate.
    Displaced {
        id: i64,
        displaced: String,
        kind: MatchKind,
    },
    /// Not stored: the activity under the key `of` is the same one.
    Duplicate { of: String, kind: MatchKind },
}

/// Store an activity under the key `name`, unless an activity with the same
/// content hash (see [`dedup::content_hash`]) is already stored under another
/// key. In that case nothing is stored, and `name` is recorded in
/// `duplicate_activities`, so that it counts as imported from then on.
///
/// Storing under a key which already holds an activity replaces it, as
/// [`upsert`] does. Rows without a hash (those stored before hashes existed)
/// are never matched.
pub fn upsert_unique(
    conn: &mut rusqlite::Connection,
    name: &str,
    activity: RawActivity,
    config: &db::Config,
) -> Result<Upserted> {
    upsert_unique_with(conn, name, activity, config, |_| false)
}

/// As [`upsert_unique`]. If the content is already stored under another key,
/// and `prefer_new` returns true for that key, the two swap places: the new
/// activity is stored and the old key becomes the duplicate.
fn upsert_unique_with(
    conn: &mut rusqlite::Connection,
    name: &str,
    activity: RawActivity,
    config: &db::Config,
    prefer_new: impl Fn(&str) -> bool,
) -> Result<Upserted> {
    let identity = Identity::of(&activity);
    let tx = write_transaction(conn)?;

    let existing = find_duplicate(&tx, name, &identity, config)?;

    let result = match existing {
        None => Upserted::Stored(upsert_tx(&tx, name, activity, identity, config)?),

        Some((displaced, kind)) if prefer_new(&displaced) => {
            // Whatever was a duplicate of the old key is one of the new.
            tx.execute(
                "UPDATE duplicate_activities SET duplicate_of = ? WHERE duplicate_of = ?",
                params![name, displaced],
            )?;
            delete_tx(&tx, &displaced)?;
            let id = upsert_tx(&tx, name, activity, identity, config)?;
            record_duplicate(&tx, &displaced, name, kind)?;
            Upserted::Displaced {
                id,
                displaced,
                kind,
            }
        }

        Some((of, kind)) => {
            // If this key held something else before, that's gone from the
            // source now, and leaving it would be a stale copy.
            delete_tx(&tx, name)?;
            record_duplicate(&tx, name, &of, kind)?;
            Upserted::Duplicate { of, kind }
        }
    };

    tx.commit()?;
    Ok(result)
}

/// What an activity is recognized by, other than its key.
struct Identity {
    content_hash: Option<String>,
    signature: Option<Signature>,
}

impl Identity {
    fn of(activity: &RawActivity) -> Self {
        Identity {
            // From the points as parsed, so it's the same whatever the
            // trim distance and zoom levels are.
            content_hash: dedup::content_hash(&activity.tracks),
            signature: Signature::of(&activity.tracks, activity.point_times),
        }
    }
}

/// The key of an activity already stored, other than under `name`, which is
/// the same activity as this one: the same points, or, if
/// `Config::near_duplicates` is set, the same recording going by its
/// [`Signature`].
fn find_duplicate(
    tx: &rusqlite::Transaction,
    name: &str,
    identity: &Identity,
    config: &db::Config,
) -> Result<Option<(String, MatchKind)>> {
    if let Some(hash) = &identity.content_hash {
        let same_content: Option<String> = tx
            .prepare_cached(
                "SELECT file FROM activities \
                 WHERE content_hash = ? AND file != ? \
                 ORDER BY id LIMIT 1",
            )?
            .query_row(params![hash, name], |row| row.get(0))
            .optional()?;

        if let Some(key) = same_content {
            return Ok(Some((key, MatchKind::Content)));
        }
    }

    if !config.near_duplicates {
        return Ok(None);
    }
    let Some(signature) = &identity.signature else {
        return Ok(None);
    };

    // Everything which started within a few seconds, oldest first.
    let (from, to) = signature.search_range();
    let mut stmt = tx.prepare_cached(
        "SELECT file, track_signature FROM activities \
         WHERE track_signature >= ? AND track_signature < ? AND file != ? \
         ORDER BY id",
    )?;
    let mut rows = stmt.query(params![from, to, name])?;
    while let Some(row) = rows.next()? {
        let stored: Vec<u8> = row.get(1)?;
        if Signature::decode(&stored).is_some_and(|other| signature.is_near(&other)) {
            return Ok(Some((row.get(0)?, MatchKind::Near)));
        }
    }

    Ok(None)
}

/// Remove the activity under `key`, if there is one. Keys recorded as its
/// duplicates are forgotten, so that they're imported the next time they're
/// seen.
fn delete_tx(tx: &rusqlite::Transaction, key: &str) -> Result<()> {
    tx.execute(
        "DELETE FROM activity_tiles \
         WHERE activity_id IN (SELECT id FROM activities WHERE file = ?)",
        params![key],
    )?;
    tx.execute("DELETE FROM activities WHERE file = ?", params![key])?;
    tx.execute(
        "DELETE FROM duplicate_activities WHERE duplicate_of = ?",
        params![key],
    )?;
    Ok(())
}

/// Remove what is stored for the tracks of the multi-track file `file_key`
/// beyond its first `keep` tracks. A file that is stored again with fewer
/// tracks than it had would otherwise leave its old ones behind.
pub fn delete_tracks_beyond(
    conn: &mut rusqlite::Connection,
    file_key: &str,
    keep: usize,
) -> Result<usize> {
    let tx = write_transaction(conn)?;

    // Track keys are `<file_key>#<n>`. '$' is the character after '#'.
    let first = format!("{file_key}#");
    let end = format!("{file_key}$");

    let mut stale: Vec<String> = vec![];
    for table in ["activities", "duplicate_activities"] {
        let mut stmt = tx.prepare(&format!(
            "SELECT file FROM {table} WHERE file >= ? AND file < ?"
        ))?;
        let keys = stmt.query_map(params![first, end], |row| row.get::<_, String>(0))?;
        for key in keys {
            let key = key?;
            if key[first.len()..].parse::<usize>().is_ok_and(|n| n > keep) {
                stale.push(key);
            }
        }
    }

    for key in &stale {
        delete_tx(&tx, key)?;
        tx.execute(
            "DELETE FROM duplicate_activities WHERE file = ?",
            params![key],
        )?;
    }
    tx.commit()?;

    Ok(stale.len())
}

/// Remove what is stored under each of `keys`: the activity, or the note
/// that it was a duplicate of another. For tracks which a file had when it
/// was last stored, and which have nothing in them now.
pub fn delete_keys(conn: &mut rusqlite::Connection, keys: &[String]) -> Result<()> {
    let tx = write_transaction(conn)?;
    for key in keys {
        delete_tx(&tx, key)?;
        tx.execute(
            "DELETE FROM duplicate_activities WHERE file = ?",
            params![key],
        )?;
    }
    tx.commit()?;

    Ok(())
}

fn record_duplicate(
    tx: &rusqlite::Transaction,
    key: &str,
    duplicate_of: &str,
    kind: MatchKind,
) -> Result<()> {
    tx.prepare_cached(
        "INSERT OR REPLACE INTO duplicate_activities (file, duplicate_of, kind, created_at) \
         VALUES (?, ?, ?, ?)",
    )?
    .execute(params![
        key,
        duplicate_of,
        kind.as_str(),
        OffsetDateTime::now_utc()
    ])?;
    Ok(())
}

fn upsert_tx(
    tx: &rusqlite::Transaction,
    name: &str,
    mut activity: RawActivity,
    identity: Identity,
    config: &db::Config,
) -> Result<i64> {
    let Identity {
        content_hash,
        signature,
    } = identity;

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

    // Keys which were skipped as duplicates of this one were copies of what
    // it held until now. If that's changing, they aren't copies anymore.
    let previous_hash: Option<Option<String>> = tx
        .prepare_cached("SELECT content_hash FROM activities WHERE file = ?")?
        .query_row(params![name], |row| row.get(0))
        .optional()?;
    if previous_hash.is_some_and(|previous| previous != content_hash) {
        tx.execute(
            "DELETE FROM duplicate_activities WHERE duplicate_of = ?",
            params![name],
        )?;
    }

    // And this key is an activity in its own right.
    tx.prepare_cached("DELETE FROM duplicate_activities WHERE file = ?")?
        .execute(params![name])?;

    let activity_id: i64 = tx.query_row(
        "\
        INSERT INTO activities \
            (file, title, start_time, properties, created_at, content_hash, track_signature) \
        VALUES (?, ?, ?, JSONB(?), ?, ?, ?) \
        ON CONFLICT (file) DO UPDATE SET \
            title = excluded.title \
            , start_time = excluded.start_time \
            , properties = excluded.properties \
            , created_at = excluded.created_at \
            , content_hash = excluded.content_hash \
            , track_signature = excluded.track_signature \
        RETURNING id",
        params![
            name,
            activity.title,
            // Stored as TEXT and filtered lexically, so offsets must be uniform.
            utc_start_time(activity.start_time),
            serde_json::to_string(&activity.properties)?,
            OffsetDateTime::now_utc(),
            content_hash,
            // Stored whether or not near-duplicates are being skipped, so
            // that turning it on later doesn't need a re-import.
            signature.map(|s| s.encode()),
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
        let simplified_line = simplify_line(
            &line.map_coords(|c| {
                // For reasons I cannot remember, we store tile activity data
                // with inverted Y coordinates from the pixel data.
                let flip_y = tile_size - c.y;
                (c.x, flip_y).into()
            }),
            4.0,
        );

        let coords = encode_line(&simplified_line)?;
        insert_tile.insert(params![activity_id, tile.z, tile.x, tile.y, coords])?;
    }

    drop(insert_tile);

    Ok(activity_id)
}

/// How many point-to-chord distances [`simplify_line`] may work out for each
/// point of a line before it stops splitting at the farthest point. See there.
const SIMPLIFY_WORK_PER_POINT: usize = 256;

/// Once that's used up, a range longer than this is cut into pieces this long.
const SIMPLIFY_CHUNK: usize = 64;

/// Ramer-Douglas-Peucker simplification, keeping exactly the points that
/// `geo::Simplify` keeps, for any line a recording gives.
///
/// `geo` recurses once per split. A line which splits off one point at a time
/// (a sawtooth of some 8,000 points within one tile is enough) goes deep
/// enough to overflow the stack of the thread it runs on, which aborts the
/// process. This keeps the ranges still to be split on the heap instead.
///
/// Such a line also takes time which grows with the square of its length,
/// since every split looks at all the points left: seconds for a 1MB file,
/// and many minutes for the largest file which can be uploaded. So the work
/// is counted, and a line which has used [`SIMPLIFY_WORK_PER_POINT`] distances
/// per point has what is left of it cut at every [`SIMPLIFY_CHUNK`]th point,
/// with those points kept and each piece simplified as before. That's still
/// within `epsilon` of the line, with more points than it needed, and it
/// bounds the time by the length of the line.
///
/// A recorded track, which splits somewhere in the middle more often than
/// not, uses a small fraction of that. No line of up to
/// `2 * SIMPLIFY_WORK_PER_POINT` points can use it up, whatever its shape.
fn simplify_line(line: &LineString<f64>, epsilon: f64) -> LineString<f64> {
    simplify_line_counted(line, epsilon).0
}

/// As [`simplify_line`], also returning how many distances were worked out.
fn simplify_line_counted(line: &LineString<f64>, epsilon: f64) -> (LineString<f64>, usize) {
    let coords = &line.0;
    if coords.len() <= 2 || epsilon <= 0.0 {
        return (line.clone(), 0);
    }

    let mut keep = vec![false; coords.len()];
    keep[0] = true;
    keep[coords.len() - 1] = true;

    let budget = coords.len().saturating_mul(SIMPLIFY_WORK_PER_POINT);
    let mut work = 0;

    let mut ranges = vec![(0, coords.len() - 1)];
    while let Some((first, last)) = ranges.pop() {
        if last - first < 2 {
            continue;
        }

        if work > budget && last - first > SIMPLIFY_CHUNK {
            let mut from = first;
            while last - from > SIMPLIFY_CHUNK {
                let to = from + SIMPLIFY_CHUNK;
                keep[to] = true;
                ranges.push((from, to));
                from = to;
            }
            ranges.push((from, last));
            continue;
        }
        work += last - first - 1;

        // The point furthest from the line between the ends. Of several
        // equally far, the last one, as `geo` has it.
        let chord = ChordDistance::new(coords[first], coords[last]);
        let mut farthest = (first, 0.0);
        for (i, coord) in coords.iter().enumerate().take(last).skip(first + 1) {
            let distance = chord.to(*coord);
            if distance >= farthest.1 {
                farthest = (i, distance);
            }
        }

        if farthest.1 > epsilon {
            keep[farthest.0] = true;
            ranges.push((first, farthest.0));
            ranges.push((farthest.0, last));
        }
    }

    let simplified = coords
        .iter()
        .zip(keep)
        .filter_map(|(coord, keep)| keep.then_some(*coord))
        .collect();
    (simplified, work)
}

/// The distance from a point to the line segment between two others, for
/// many points and one segment.
///
/// This is `Euclidean.distance(point, &Line::new(start, end))` step for step,
/// so that it gives the same number down to the last bit: which of two
/// nearly equally far points is kept depends on it. What it saves is working
/// out the length of the segment again for every point, which was most of
/// the time simplification took.
struct ChordDistance {
    start: geo_types::Coord<f64>,
    end: geo_types::Coord<f64>,
    dx: f64,
    dy: f64,
    /// `None` if the ends are the same point, or so close or so far apart
    /// that `geo` takes a slower path. Then so does this.
    length: Option<(f64, f64)>,
}

impl ChordDistance {
    fn new(start: geo_types::Coord<f64>, end: geo_types::Coord<f64>) -> Self {
        let (dx, dy) = (end.x - start.x, end.y - start.y);
        let squared = dx * dx + dy * dy;
        let usual = start != end && squared.is_finite() && squared >= f64::MIN_POSITIVE;
        ChordDistance {
            start,
            end,
            dx,
            dy,
            length: usual.then(|| (squared, dx.hypot(dy))),
        }
    }

    #[inline]
    fn to(&self, point: geo_types::Coord<f64>) -> f64 {
        let Some((squared, length)) = self.length else {
            return Euclidean.distance(point, &geo::Line::new(self.start, self.end));
        };

        let (px, py) = (point.x - self.start.x, point.y - self.start.y);
        let r = (px * self.dx + py * self.dy) / squared;
        if r <= 0.0 {
            return (self.start.x - point.x).hypot(self.start.y - point.y);
        }
        if r >= 1.0 {
            return (self.end.x - point.x).hypot(self.end.y - point.y);
        }
        ((py * self.dx - px * self.dy) / squared).abs() * length
    }
}

/// A start time as it's stored: in UTC, or not at all if it can't be written
/// as a four digit year there.
///
/// A time near either end of the range (`9999-12-31T23:59:59-01:00`,
/// `0000-01-01T00:00:00+01:00`) is a valid time in its own offset but not in
/// UTC. `OffsetDateTime::to_offset` panics on the first, and the second is
/// stored but can't be formatted when it's read back.
fn utc_start_time(time: Option<OffsetDateTime>) -> Option<OffsetDateTime> {
    time.and_then(|t| t.checked_to_offset(UtcOffset::UTC))
        .filter(|t| (0..=9999).contains(&t.year()))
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

            -- Keys whose activity wasn't stored, because it's already here
            -- under another key.
            SELECT file FROM duplicate_activities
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

/// What one run of [`import_path`] did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ImportSummary {
    /// Activities stored.
    pub imported: u32,
    /// Files and tracks passed over: already imported, or with nothing to
    /// import.
    pub skipped: u32,
    /// Activities not stored, because the same activity is already stored
    /// under another key. Not included in `skipped`.
    pub duplicates: u32,
    /// Files and tracks which couldn't be read.
    pub failed: u32,
}

pub fn import_path(
    path: &Path,
    db: &Database,
    config: &Config,
    prop_source: &PropertySource,
    options: &ImportOptions,
) -> Result<ImportSummary> {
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
    let duplicates = AtomicU32::new(0);
    let failed = AtomicU32::new(0);

    let (tx, rx) = mpsc::sync_channel::<(String, RawActivity)>(64);

    // Read activity files in parallel, but write to DB sequentially to avoid
    // lock contention.
    std::thread::scope(|scope| {
        let write_thread = scope.spawn(|| -> Result<()> {
            // Files are read in parallel, so identical ones arrive in any
            // order. Of the copies new in this run, keep the one whose key
            // sorts first, so that the outcome is the same every time.
            let mut stored_in_this_run = HashSet::new();

            for (file_key, activity) in rx {
                let prefer_new = |existing: &str| {
                    stored_in_this_run.contains(existing) && file_key.as_str() < existing
                };
                let upserted =
                    upsert_unique_with(&mut conn, &file_key, activity, config, prefer_new)
                        .with_context(|| format!("failed to import {file_key}"))?;

                match upserted {
                    Upserted::Stored(_) => {
                        imported.fetch_add(1, Ordering::Relaxed);
                        stored_in_this_run.insert(file_key);
                    }
                    Upserted::Displaced {
                        displaced, kind, ..
                    } => {
                        tracing::debug!(
                            file = displaced,
                            duplicate_of = file_key,
                            kind = kind.as_str(),
                            "skipping, duplicate of another activity"
                        );
                        duplicates.fetch_add(1, Ordering::Relaxed);
                        stored_in_this_run.remove(&displaced);
                        stored_in_this_run.insert(file_key);
                    }
                    Upserted::Duplicate { of, kind } => {
                        tracing::debug!(
                            file = file_key,
                            duplicate_of = of,
                            kind = kind.as_str(),
                            "skipping, duplicate of another activity"
                        );
                        duplicates.fetch_add(1, Ordering::Relaxed);
                    }
                }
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
        ?duplicates,
        ?failed,
        "finished import from {:?}",
        path
    );

    let duplicates = duplicates.into_inner();
    if duplicates > 0 {
        tracing::info!(
            "{duplicates} activities were not imported, as the same activity is already \
             stored under another name. `hotpot activities --duplicates` lists them"
        );
    }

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
    if let Some(ty) = &options.activity_type
        && duplicates > 0
    {
        tracing::warn!(
            "skipped {duplicates} duplicate activities, so --activity-type {ty:?} was not \
             applied to them. The activities they duplicate keep the type they have"
        );
    }

    Ok(ImportSummary {
        imported: imported.into_inner(),
        skipped: skipped.into_inner(),
        duplicates,
        failed: failed.into_inner(),
    })
}

#[cfg(test)]
mod tests {
    use geo::Simplify;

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
            point_times: None,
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

    #[test]
    fn test_clip_drops_points_without_a_real_longitude() {
        let config = db::Config {
            zoom_levels: vec![8, 16],
            trim_dist: 0.0,
            ..db::Config::default()
        };
        let clean = vec![
            (13.4001, 52.5201),
            (13.4002, 52.5202),
            (13.4003, 52.5203),
            (13.4004, 52.5204),
        ];
        let expected: Vec<_> = test_activity(clean.clone())
            .clip_to_tiles(&config)
            .iter()
            .map(|(tile, line)| (*tile, line.clone()))
            .collect();

        // A GPX file can say `lon="NaN"`. That used to draw a line to x = 0.
        for bad in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            let mut coords = clean.clone();
            coords.insert(2, (bad, 52.5202));

            let clipped: Vec<_> = test_activity(coords)
                .clip_to_tiles(&config)
                .iter()
                .map(|(tile, line)| (*tile, line.clone()))
                .collect();
            assert_eq!(clipped, expected, "longitude {bad}");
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

    #[test]
    fn test_simplify_line_matches_geo() {
        // A small fixed-seed generator, so the lines are the same every run.
        let mut state = 0x2545_f491_4f6c_dd1d_u64;
        let mut next = move |range: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % range
        };

        for case in 0..2000 {
            let len = next(40) as usize;
            // Tile pixel coordinates are whole numbers, which makes ties
            // between equally far points common. Keep those in.
            let spread = [4, 16, 2048][case % 3];
            let line: LineString<f64> = (0..len)
                .map(|_| (next(spread) as f64, next(spread) as f64))
                .collect();

            for epsilon in [0.0, 1.0, 4.0] {
                assert_eq!(
                    simplify_line(&line, epsilon),
                    line.simplify(epsilon),
                    "{line:?} at {epsilon}"
                );
            }
        }
    }

    #[test]
    fn test_fit_header_longer_than_the_file_is_an_error() {
        // The first byte is the length of the header, 12 or 14 in a real
        // file. The last two are the header's checksum, which decides which
        // of two places reads that many bytes.
        for checksum in [[0x91, 0x8a], [0, 0]] {
            let mut file = vec![0xf2, 0x20, 0x54, 0x08, 0, 0, 0, 0];
            file.extend_from_slice(b".FIT");
            file.extend_from_slice(&checksum);

            let result = read(
                std::io::Cursor::new(file),
                MediaType::Fit,
                Compression::None,
            );
            assert!(result.is_err(), "{checksum:?}");
        }
    }

    #[test]
    fn test_chord_distance_is_geo_distance_to_the_bit() {
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        // Whole pixels (where ties come from), fractions, and the far ends
        // of what a float holds.
        let mut coord = |kind: u64| -> geo_types::Coord<f64> {
            let mut one = || match kind % 4 {
                0 => (next() % 8) as f64,
                1 => (next() % 2049) as f64,
                2 => (next() % 1_000_000) as f64 / 977.0 - 500.0,
                _ => [0.0, 1e-200, -1e-170, 1e160, -1e300, f64::MAX, 5e-324][(next() % 7) as usize],
            };
            (one(), one()).into()
        };

        for case in 0..200_000_u64 {
            let (start, end, point) = (coord(case), coord(case / 4), coord(case / 16));
            let ours = ChordDistance::new(start, end).to(point);
            let geos = Euclidean.distance(point, &geo::Line::new(start, end));
            assert_eq!(
                ours.to_bits(),
                geos.to_bits(),
                "{point:?} to {start:?}-{end:?}: {ours} != {geos}"
            );
        }
    }

    #[test]
    fn test_simplify_line_survives_a_long_sawtooth() {
        // Every peak is as far from the line between the ends as every other,
        // so each split takes off a single point. `geo::Simplify` overflows
        // the stack on this.
        let line: LineString<f64> = (0..12_000)
            .map(|i| (f64::from(i) * 0.01, f64::from(i % 2) * 14.0))
            .collect();

        // Left to itself it keeps nearly every point, each being a corner.
        // It runs out of work long before that (see `simplify_line`), and
        // what is left is kept at every `SIMPLIFY_CHUNK`th point at least.
        let simplified = simplify_line(&line, 4.0);
        assert!(simplified.0.len() > line.0.len() / (SIMPLIFY_CHUNK + 1));
        assert!(simplified.0.len() < line.0.len());
    }

    /// A line of `len` points where every split takes off the first point
    /// left: the peaks get closer to the line between the ends as they go.
    fn sawtooth(len: u32) -> LineString<f64> {
        (0..len)
            .map(|i| (f64::from(i) * 0.01, f64::from(i % 2) * 14.0))
            .collect()
    }

    #[test]
    fn test_simplify_line_work_grows_with_the_length_of_the_line() {
        let len = 40_000;
        let line = sawtooth(len as u32);
        let (simplified, work) = simplify_line_counted(&line, 4.0);

        // Splitting off a point at a time would take len * len / 2 distances,
        // 800 million here.
        assert!(
            work <= len * (SIMPLIFY_WORK_PER_POINT + SIMPLIFY_CHUNK),
            "{work} distances for {len} points"
        );

        // It's still a simplification: the same ends, points of the line in
        // their order, and every point left out within epsilon of the part
        // which stands in for it.
        assert_eq!(simplified.0.first(), line.0.first());
        assert_eq!(simplified.0.last(), line.0.last());
        let mut kept = simplified.0.windows(2);
        let mut part = kept.next().unwrap();
        for coord in &line.0 {
            // x only goes up, so it says which part a point belongs to.
            while coord.x > part[1].x {
                part = kept.next().expect("kept points are in line order");
            }
            let distance = Euclidean.distance(*coord, &geo::Line::new(part[0], part[1]));
            assert!(distance <= 4.0, "{coord:?} is {distance} from {part:?}");
        }
        assert!(kept.next().is_none());
    }

    #[test]
    fn test_simplify_line_is_exact_for_a_short_sawtooth() {
        // The worst shape there is, at the longest length which can't run
        // out of work whatever its shape.
        let line = sawtooth(2 * SIMPLIFY_WORK_PER_POINT as u32);
        assert_eq!(simplify_line(&line, 4.0), line.simplify(4.0));
    }

    #[test]
    fn test_upsert_drops_start_time_out_of_range_in_utc() {
        use time::format_description::well_known::Rfc3339;

        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();

        // Each of these is a valid time as written. The first two aren't
        // once they're in UTC: year 10000, and the year before year 0.
        for (key, time, kept) in [
            ("late.gpx", "9999-12-31T23:59:59-01:00", false),
            ("early.gpx", "0000-01-01T00:00:00+01:00", false),
            ("fine.gpx", "2020-06-01T12:00:00+02:00", true),
        ] {
            let mut activity = test_activity(vec![(13.40, 52.52), (13.41, 52.53)]);
            activity.start_time = Some(OffsetDateTime::parse(time, &Rfc3339).unwrap());
            upsert(&mut conn, key, activity, &db::Config::default()).unwrap();

            let stored: Option<OffsetDateTime> = conn
                .query_row(
                    "SELECT start_time FROM activities WHERE file = ?",
                    params![key],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(stored.is_some(), kept, "{time}");
        }

        // And everything stored can be listed.
        let info = db.activity_info(&db::ActivityFilter::default()).unwrap();
        assert_eq!(info.len(), 3);
        for activity in info {
            serde_json::to_string(&activity).unwrap();
        }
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

    // Duplicates

    type Line = Vec<(f64, f64)>;
    type Pairs = Vec<(String, String)>;

    /// A track which no other `seed` gives.
    fn line(seed: u32) -> Line {
        (0..20)
            .map(|i| {
                let i = f64::from(i);
                let seed = f64::from(seed);
                (13.40 + seed * 0.01 + i * 0.0004, 52.52 + i * 0.0003)
            })
            .collect()
    }

    /// A GPX file with one `<trk>` per line.
    fn gpx(tracks: &[&Line]) -> String {
        let mut xml = String::from("<gpx version=\"1.1\">\n");
        for (n, track) in tracks.iter().enumerate() {
            xml.push_str(&format!("<trk><name>Track {}</name><trkseg>\n", n + 1));
            for (i, (lng, lat)) in track.iter().enumerate() {
                xml.push_str(&format!(
                    "<trkpt lat=\"{lat}\" lon=\"{lng}\"><time>2024-03-0{}T10:00:{i:02}Z</time></trkpt>\n",
                    n + 1
                ));
            }
            xml.push_str("</trkseg></trk>\n");
        }
        xml.push_str("</gpx>\n");
        xml
    }

    /// Write a file under `dir`, and give back its key.
    fn write(dir: &Path, name: &str, content: &str) -> String {
        let path = dir.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path.canonicalize().unwrap().to_str().unwrap().to_owned()
    }

    fn import_summary(db: &Database, path: &Path) -> ImportSummary {
        let config = db.load_config().unwrap();
        import_path(
            path,
            db,
            &config,
            &PropertySource::default(),
            &ImportOptions::default(),
        )
        .unwrap()
    }

    fn summary(imported: u32, skipped: u32, duplicates: u32, failed: u32) -> ImportSummary {
        ImportSummary {
            imported,
            skipped,
            duplicates,
            failed,
        }
    }

    /// `(file, duplicate_of)` of every recorded duplicate, ordered by key.
    fn stored_duplicates(db: &Database) -> Vec<(String, String)> {
        let conn = db.connection().unwrap();
        let mut stmt = conn
            .prepare("SELECT file, duplicate_of FROM duplicate_activities ORDER BY file")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn stored_files(db: &Database) -> Vec<String> {
        stored_activities(db).into_iter().map(|a| a.0).collect()
    }

    /// Everything dedup touches, to compare between runs.
    fn snapshot(db: &Database) -> (Pairs, Pairs, i64) {
        let tiles = db
            .connection()
            .unwrap()
            .query_row("SELECT count(*) FROM activity_tiles", [], |r| r.get(0))
            .unwrap();
        (stored_activities(db), stored_duplicates(db), tiles)
    }

    fn pair(a: &str, b: &str) -> (String, String) {
        (a.to_owned(), b.to_owned())
    }

    fn same_content(of: &str) -> Upserted {
        Upserted::Duplicate {
            of: of.to_owned(),
            kind: MatchKind::Content,
        }
    }

    fn unique(conn: &mut rusqlite::Connection, key: &str, track: &Line) -> Upserted {
        upsert_unique(
            conn,
            key,
            test_activity(track.clone()),
            &db::Config::default(),
        )
        .unwrap()
    }

    #[test]
    fn test_upsert_stores_content_hash() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();
        let hash = |conn: &rusqlite::Connection, key: &str| -> Option<String> {
            conn.query_row(
                "SELECT content_hash FROM activities WHERE file = ?",
                params![key],
                |r| r.get(0),
            )
            .unwrap()
        };

        let expected = dedup::content_hash(&test_activity(line(1)).tracks);
        assert!(expected.is_some());

        upsert(
            &mut conn,
            "a",
            test_activity(line(1)),
            &db::Config::default(),
        )
        .unwrap();
        assert_eq!(hash(&conn, "a"), expected);

        // Trimming and other zoom levels change the tiles, not the hash.
        let trimmed = db::Config {
            trim_dist: 200.0,
            zoom_levels: vec![4, 12],
            tile_extent: 1024,
            ..db::Config::default()
        };
        upsert(&mut conn, "b", test_activity(line(1)), &trimmed).unwrap();
        assert_eq!(hash(&conn, "b"), expected);

        // Replacing an activity replaces its hash.
        upsert(
            &mut conn,
            "a",
            test_activity(line(2)),
            &db::Config::default(),
        )
        .unwrap();
        assert_ne!(hash(&conn, "a"), expected);

        // Nothing to hash.
        upsert(
            &mut conn,
            "c",
            test_activity(vec![(13.4, 52.5)]),
            &db::Config::default(),
        )
        .unwrap();
        assert_eq!(hash(&conn, "c"), None);
    }

    #[test]
    fn test_upsert_unique_from_many_connections_at_once() {
        let (_dir, db) = file_db();

        // The same activity under eight names, each from its own connection
        // and all at the same moment, several times over.
        for round in 0..10 {
            let barrier = std::sync::Barrier::new(8);
            let results: Vec<Result<Upserted>> = std::thread::scope(|scope| {
                let writers: Vec<_> = (0..8)
                    .map(|i| {
                        let (db, barrier) = (&db, &barrier);
                        scope.spawn(move || {
                            let mut conn = db.connection()?;
                            barrier.wait();
                            upsert_unique(
                                &mut conn,
                                &format!("upload:{round}-{i}.gpx"),
                                test_activity(line(round)),
                                &db::Config::default(),
                            )
                        })
                    })
                    .collect();
                writers.into_iter().map(|w| w.join().unwrap()).collect()
            });

            let mut stored = 0;
            for result in results {
                match result.expect("no writer should fail") {
                    Upserted::Stored(_) => stored += 1,
                    Upserted::Duplicate { .. } => {}
                    other => panic!("unexpected {other:?}"),
                }
            }
            assert_eq!(stored, 1, "round {round}");
        }

        assert_eq!(stored_files(&db).len(), 10);
        assert_eq!(stored_duplicates(&db).len(), 70);
    }

    #[test]
    fn test_upsert_unique_skips_other_keys_only() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();

        let Upserted::Stored(id) = unique(&mut conn, "upload:a.gpx", &line(1)) else {
            panic!("first copy should be stored");
        };

        // The same key again is replaced in place, as before.
        assert_eq!(
            unique(&mut conn, "upload:a.gpx", &line(1)),
            Upserted::Stored(id)
        );
        assert!(stored_duplicates(&db).is_empty());

        // Another key with the same points is not stored.
        assert_eq!(
            unique(&mut conn, "upload:b.gpx", &line(1)),
            same_content("upload:a.gpx")
        );
        assert_eq!(
            unique(&mut conn, "garmin:1", &line(1)),
            same_content("upload:a.gpx")
        );
        assert_eq!(stored_files(&db), ["upload:a.gpx"]);
        assert_eq!(
            stored_duplicates(&db),
            [
                pair("garmin:1", "upload:a.gpx"),
                pair("upload:b.gpx", "upload:a.gpx")
            ]
        );

        // And again: still one row each.
        unique(&mut conn, "upload:b.gpx", &line(1));
        assert_eq!(stored_duplicates(&db).len(), 2);

        // Different points are a different activity.
        assert!(matches!(
            unique(&mut conn, "upload:c.gpx", &line(2)),
            Upserted::Stored(_)
        ));

        // Both count as imported.
        let known = known_files(&conn).unwrap();
        for key in ["upload:a.gpx", "upload:b.gpx", "upload:c.gpx", "garmin:1"] {
            assert!(known.contains(key), "{key}");
        }
    }

    #[test]
    fn test_upsert_unique_ignores_activities_without_a_hash() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();

        // One point, or one place: nothing to compare, so both are kept.
        let still: Line = vec![(13.4, 52.5); 30];
        assert!(matches!(
            unique(&mut conn, "a", &still),
            Upserted::Stored(_)
        ));
        assert!(matches!(
            unique(&mut conn, "b", &still),
            Upserted::Stored(_)
        ));
        assert!(matches!(
            unique(&mut conn, "c", &vec![]),
            Upserted::Stored(_)
        ));
        assert!(matches!(
            unique(&mut conn, "d", &vec![]),
            Upserted::Stored(_)
        ));
        assert_eq!(stored_files(&db).len(), 4);
        assert!(stored_duplicates(&db).is_empty());
    }

    #[test]
    fn test_upsert_unique_when_a_key_changes_content() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();

        unique(&mut conn, "a", &line(1));
        unique(&mut conn, "b", &line(1));
        unique(&mut conn, "c", &line(1));
        assert_eq!(stored_duplicates(&db), [pair("b", "a"), pair("c", "a")]);

        // `a` is replaced by something else. `b` and `c` aren't copies of it
        // anymore, so they're forgotten, and import the next time.
        assert!(matches!(
            unique(&mut conn, "a", &line(2)),
            Upserted::Stored(_)
        ));
        assert!(stored_duplicates(&db).is_empty());
        assert!(!known_files(&conn).unwrap().contains("b"));

        assert!(matches!(
            unique(&mut conn, "b", &line(1)),
            Upserted::Stored(_)
        ));
        assert_eq!(unique(&mut conn, "c", &line(1)), same_content("b"));

        // A key which was a duplicate, and now has content of its own.
        assert!(matches!(
            unique(&mut conn, "c", &line(3)),
            Upserted::Stored(_)
        ));
        assert_eq!(stored_files(&db), ["a", "b", "c"]);
        assert!(stored_duplicates(&db).is_empty());

        // A stored key whose new content is what another key holds: the old
        // activity goes, along with its tiles, rather than staying as a
        // stale copy.
        unique(&mut conn, "d", &line(3));
        assert_eq!(stored_duplicates(&db), [pair("d", "c")]);
        assert_eq!(unique(&mut conn, "c", &line(2)), same_content("a"));
        assert_eq!(stored_files(&db), ["a", "b"]);
        assert_eq!(stored_duplicates(&db), [pair("c", "a")]);

        let orphans: i64 = conn
            .query_row(
                "SELECT count(*) FROM activity_tiles \
                 WHERE activity_id NOT IN (SELECT id FROM activities)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0);
    }

    #[test]
    fn test_import_same_file_at_two_paths() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let a = write(&root, "2024/ride.gpx", &gpx(&[&line(1)]));
        let b = write(&root, "backup/ride.gpx", &gpx(&[&line(1)]));
        let c = write(&root, "other.gpx", &gpx(&[&line(2)]));

        assert_eq!(import_summary(&db, &root), summary(2, 0, 1, 0));
        assert_eq!(stored_files(&db), [a.clone(), c.clone()]);
        assert_eq!(stored_duplicates(&db), [pair(&b, &a)]);

        // Again, and again: all three are known, and none is read.
        let first = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 3, 0, 0));
            assert_eq!(snapshot(&db), first);
        }

        // Each on its own, too.
        assert_eq!(
            import_summary(&db, &root.join("backup/ride.gpx")),
            summary(0, 1, 0, 0)
        );
        assert_eq!(snapshot(&db), first);
    }

    #[test]
    fn test_import_renamed_copy_in_a_later_run() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let original = write(&root, "ride.gpx", &gpx(&[&line(1)]));
        assert_eq!(import_summary(&db, &root), summary(1, 0, 0, 0));
        let first = stored_activities(&db);

        // The copy sorts first, and the text of the file differs. What's
        // stored already stays, untouched.
        let renamed = gpx(&[&line(1)]).replace("Track 1", "Renamed");
        let copy = write(&root, "a-copy.gpx", &renamed);
        assert_eq!(import_summary(&db, &root), summary(0, 1, 1, 0));
        assert_eq!(stored_activities(&db), first);
        assert_eq!(stored_duplicates(&db), [pair(&copy, &original)]);

        let snap = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 2, 0, 0));
            assert_eq!(snapshot(&db), snap);
        }
    }

    #[test]
    fn test_import_identical_new_files_is_deterministic() {
        // Files are read in parallel and arrive at the writer in any order.
        // Whichever does, the same one is kept.
        for round in 0..10 {
            let (dir, db) = file_db();
            let root = dir.path().join("in");
            let mut keys = vec![];
            for n in 0..12 {
                keys.push(write(
                    &root,
                    &format!("d{}/copy-{n:02}.gpx", n % 3),
                    &gpx(&[&line(1)]),
                ));
            }
            keys.sort();
            let other = write(&root, "zz.gpx", &gpx(&[&line(2)]));

            assert_eq!(import_summary(&db, &root), summary(2, 0, 11, 0), "{round}");
            assert_eq!(stored_files(&db), [keys[0].clone(), other]);

            let expected: Vec<_> = keys[1..].iter().map(|k| pair(k, &keys[0])).collect();
            assert_eq!(stored_duplicates(&db), expected);

            let tiled: i64 = db
                .connection()
                .unwrap()
                .query_row(
                    "SELECT count(DISTINCT activity_id) FROM activity_tiles",
                    [],
                    |r| r.get(0),
                )
                .unwrap();
            assert_eq!(tiled, 2, "no tiles left from displaced copies");
        }
    }

    #[test]
    fn test_import_identical_tracks_in_one_file() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let (a, b) = (line(1), line(2));
        let key = write(&root, "all.gpx", &gpx(&[&a, &b, &a, &a, &b]));

        assert_eq!(import_summary(&db, &root), summary(2, 0, 3, 0));
        assert_eq!(stored_files(&db), [key.clone(), format!("{key}#2")]);
        assert_eq!(
            stored_duplicates(&db),
            [
                pair(&format!("{key}#3"), &key),
                pair(&format!("{key}#4"), &key),
                pair(&format!("{key}#5"), &format!("{key}#2")),
            ]
        );

        let first = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 1, 0, 0));
            assert_eq!(snapshot(&db), first);
        }
    }

    #[test]
    fn test_import_same_track_in_two_multi_track_files() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let (a, b, c, d) = (line(1), line(2), line(3), line(4));
        let one = write(&root, "one.gpx", &gpx(&[&a, &b, &c]));
        let two = write(&root, "two.gpx", &gpx(&[&d, &b, &a]));

        assert_eq!(import_summary(&db, &root), summary(4, 0, 2, 0));
        assert_eq!(
            stored_files(&db),
            [
                one.clone(),
                format!("{one}#2"),
                format!("{one}#3"),
                two.clone()
            ]
        );
        assert_eq!(
            stored_duplicates(&db),
            [
                pair(&format!("{two}#2"), &format!("{one}#2")),
                pair(&format!("{two}#3"), &one),
            ]
        );

        let first = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 2, 0, 0));
            assert_eq!(snapshot(&db), first);
        }
    }

    #[test]
    fn test_reimport_file_whose_first_track_is_a_duplicate() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let (a, b, c) = (line(1), line(2), line(3));

        let single = write(&root, "single.gpx", &gpx(&[&a]));
        assert_eq!(import_summary(&db, &root), summary(1, 0, 0, 0));

        // The first track is what marks a multi-track file as imported, and
        // here it's a duplicate, as is the last.
        let multi = write(&root, "multi.gpx", &gpx(&[&a, &b, &c, &a]));
        assert_eq!(import_summary(&db, &root), summary(2, 1, 2, 0));
        assert_eq!(
            stored_files(&db),
            [format!("{multi}#2"), format!("{multi}#3"), single.clone()]
        );
        assert_eq!(
            stored_duplicates(&db),
            [pair(&multi, &single), pair(&format!("{multi}#4"), &single)]
        );
        assert!(
            known_files(&db.connection().unwrap())
                .unwrap()
                .contains(&multi)
        );

        // The file counts as imported: it's skipped whole, three times over.
        let first = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 2, 0, 0));
            assert_eq!(snapshot(&db), first);
        }

        // Skipped means not read. Were it read, this would import.
        std::fs::write(root.join("multi.gpx"), gpx(&[&line(7), &line(8)])).unwrap();
        assert_eq!(import_summary(&db, &root), summary(0, 2, 0, 0));
        assert_eq!(snapshot(&db), first);
    }

    #[test]
    fn test_interrupted_import_with_duplicate_tracks_resumes() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let (a, b, c) = (line(1), line(2), line(3));
        let single = write(&root, "single.gpx", &gpx(&[&a, &c]));
        let multi = write(&root, "multi.gpx", &gpx(&[&a, &b, &c]));

        import_summary(&db, &root.join("single.gpx"));
        assert_eq!(import_summary(&db, &root), summary(1, 1, 2, 0));
        let first = snapshot(&db);
        assert_eq!(
            stored_duplicates(&db),
            [
                pair(&multi, &single),
                pair(&format!("{multi}#3"), &format!("{single}#2"))
            ]
        );

        // As if the import stopped before the first track, which is always
        // written last, was recorded.
        db.connection()
            .unwrap()
            .execute(
                "DELETE FROM duplicate_activities WHERE file = ?",
                params![multi],
            )
            .unwrap();

        // The file is read again. Its later tracks, the stored one and the
        // duplicate alike, are known and left alone.
        assert_eq!(import_summary(&db, &root), summary(0, 3, 1, 0));
        let second = snapshot(&db);
        assert_eq!(first.0, second.0);
        assert_eq!(first.1, second.1);

        assert_eq!(import_summary(&db, &root), summary(0, 2, 0, 0));
    }

    #[test]
    fn test_activity_type_option_with_duplicates() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        write(&root, "ride.gpx", &gpx(&[&line(1)]));
        import_with(&db, &root, &with_type("cycling"));

        // A duplicate isn't stored, so the type given for this run has
        // nothing to apply to. The activity it duplicates keeps its own.
        let copy = write(&root, "walks/walk.gpx", &gpx(&[&line(1)]));
        write(&root, "walks/new.gpx", &gpx(&[&line(2)]));
        let config = db.load_config().unwrap();
        let result = import_path(
            &root.join("walks"),
            &db,
            &config,
            &PropertySource::default(),
            &with_type("Dog Walking"),
        )
        .unwrap();
        assert_eq!(result, summary(1, 0, 1, 0));

        let props = stored_properties(&db);
        assert_eq!(props.len(), 2);
        assert_eq!(props["ride.gpx"]["activity_type"], "cycling");
        assert_eq!(props["new.gpx"]["activity_type"], "Dog Walking");
        assert_eq!(stored_duplicates(&db)[0].0, copy);

        // Nor on a later run, where it's skipped as already imported.
        import_with(&db, &root, &with_type("hiking"));
        assert_eq!(stored_properties(&db), props);
    }

    #[test]
    fn test_database_without_hashes_does_not_detect_duplicates() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let old_a = write(&root, "old/a.gpx", &gpx(&[&line(1)]));
        let old_b = write(&root, "old/b.gpx", &gpx(&[&line(2)]));
        import_summary(&db, &root);

        // As a database from before hashes: the rows are there, the hashes
        // aren't, and there's no way to work them out.
        db.connection()
            .unwrap()
            .execute("UPDATE activities SET content_hash = NULL", [])
            .unwrap();

        // The same activities under other names are not recognized...
        let new_a = write(&root, "new/a-copy.gpx", &gpx(&[&line(1)]));
        let new_c = write(&root, "new/c.gpx", &gpx(&[&line(3)]));
        assert_eq!(import_summary(&db, &root), summary(2, 2, 0, 0));
        assert_eq!(
            stored_files(&db),
            [new_a.clone(), new_c.clone(), old_a.clone(), old_b.clone()]
        );
        assert!(stored_duplicates(&db).is_empty());

        // ...but what's imported from here on has a hash, and is.
        let newer_a = write(&root, "newer/a.gpx", &gpx(&[&line(1)]));
        let newer_b = write(&root, "newer/b.gpx", &gpx(&[&line(2)]));
        let newer_c = write(&root, "newer/c.gpx", &gpx(&[&line(3)]));
        assert_eq!(import_summary(&db, &root), summary(1, 4, 2, 0));
        assert_eq!(
            stored_duplicates(&db),
            [pair(&newer_a, &new_a), pair(&newer_c, &new_c)]
        );
        assert!(stored_files(&db).contains(&newer_b), "old b has no hash");

        // Importing everything afresh is what deduplicates an old library.
        db.reset_activities().unwrap();
        assert!(stored_duplicates(&db).is_empty());
        assert_eq!(import_summary(&db, &root), summary(3, 0, 4, 0));
        assert_eq!(stored_files(&db), [new_a, new_c, newer_b]);
    }

    #[test]
    fn test_known_files_keeps_garmin_mapping() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();

        let mut via_intervals = test_activity(line(1));
        via_intervals.properties = serde_json::from_value(serde_json::json!({
            "source": "GARMIN_CONNECT",
            "external_id": "555",
        }))
        .unwrap();
        upsert_unique(
            &mut conn,
            "intervals_icu:i1",
            via_intervals,
            &db::Config::default(),
        )
        .unwrap();

        // The same file again, straight from Garmin under an id which the
        // mapping doesn't know: caught by content instead.
        assert_eq!(
            unique(&mut conn, "garmin:777", &line(1)),
            same_content("intervals_icu:i1")
        );

        let known = known_files(&conn).unwrap();
        assert!(known.contains("intervals_icu:i1"));
        assert!(known.contains("garmin:555"), "mapped via external_id");
        assert!(known.contains("garmin:777"), "recorded as a duplicate");
    }

    // Near-duplicates

    const T0: i64 = 1_700_000_000;

    /// A loop of about 4 km, one point a second for ten minutes.
    fn ride(seed: u32) -> Line {
        (0..600)
            .map(|i| {
                let angle = f64::from(i) / 600.0 * std::f64::consts::TAU;
                let lng = 13.4 + f64::from(seed) * 0.1 + 0.009 * angle.cos();
                (lng, 52.5 + 0.0055 * angle.sin())
            })
            .collect()
    }

    /// The same route as a GPS would record it on another pass: each point
    /// a meter or so off.
    fn jitter(line: &Line, seed: u32) -> Line {
        line.iter()
            .enumerate()
            .map(|(i, (x, y))| {
                let n = (i as u32)
                    .wrapping_mul(2_654_435_761)
                    .wrapping_add(seed * 97)
                    % 21;
                (
                    x + (f64::from(n) - 10.0) * 1e-6,
                    y - (f64::from(n) - 10.0) * 1e-6,
                )
            })
            .collect()
    }

    /// The points with the times they were recorded at, `None` for a point
    /// which was dropped.
    fn timed_track(points: &[Option<(f64, f64)>], first_time: i64) -> String {
        let mut xml = String::from("<trk><trkseg>\n");
        for (i, point) in points.iter().enumerate() {
            let Some((lng, lat)) = point else { continue };
            let time = OffsetDateTime::from_unix_timestamp(first_time + i as i64)
                .unwrap()
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap();
            xml.push_str(&format!(
                "<trkpt lat=\"{lat:.8}\" lon=\"{lng:.8}\"><time>{time}</time></trkpt>\n"
            ));
        }
        xml.push_str("</trkseg></trk>\n");
        xml
    }

    fn timed_gpx(line: &Line, first_time: i64) -> String {
        let points: Vec<_> = line.iter().copied().map(Some).collect();
        format!("<gpx>{}</gpx>", timed_track(&points, first_time))
    }

    /// The track as another program would export it: every coordinate a
    /// hair off, a point missing here and there, the times as they were.
    fn exported_track(line: &Line, first_time: i64) -> String {
        let points: Vec<_> = line
            .iter()
            .enumerate()
            .map(|(i, (x, y))| {
                (i == 0 || i % 37 != 0).then_some((x * (1.0 + 4.7e-10), y * (1.0 + 4.7e-10)))
            })
            .collect();
        timed_track(&points, first_time)
    }

    fn exported_gpx(line: &Line, first_time: i64) -> String {
        format!("<gpx>{}</gpx>", exported_track(line, first_time))
    }

    fn near_duplicates_db() -> (tempfile::TempDir, Database) {
        let (dir, db) = file_db();
        let mut config = db.load_config().unwrap();
        config.near_duplicates = true;
        db.save_config(&config).unwrap();
        (dir, db)
    }

    fn duplicate_kinds(db: &Database) -> Vec<String> {
        db.duplicate_info()
            .unwrap()
            .into_iter()
            .map(|d| d.kind)
            .collect()
    }

    #[test]
    fn test_near_duplicates_are_kept_unless_asked() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        write(&root, "ride.gpx", &timed_gpx(&ride(0), T0));
        write(&root, "export.gpx", &exported_gpx(&ride(0), T0));

        assert_eq!(import_summary(&db, &root), summary(2, 0, 0, 0));
        assert!(stored_duplicates(&db).is_empty());

        // Both have a signature all the same, for the day it's turned on.
        let signatures: i64 = db
            .connection()
            .unwrap()
            .query_row("SELECT count(track_signature) FROM activities", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(signatures, 2);
    }

    #[test]
    fn test_import_skips_near_duplicates() {
        let (dir, db) = near_duplicates_db();
        let root = dir.path().join("in");
        let original = write(&root, "fit/ride.gpx", &timed_gpx(&ride(0), T0));
        let other = write(&root, "fit/other.gpx", &timed_gpx(&ride(1), T0 + 5000));
        assert_eq!(import_summary(&db, &root), summary(2, 0, 0, 0));
        let first = stored_activities(&db);

        // The export of one of them, among activities which only look like it.
        let mut reversed = ride(0);
        reversed.reverse();
        reversed.rotate_right(1);

        let export = write(&root, "gpx/export.gpx", &exported_gpx(&ride(0), T0));
        let near_misses = [
            // The same route the next day, and an hour later. (With the very
            // same points they'd be copies, whatever the time.)
            write(
                &root,
                "gpx/next-day.gpx",
                &timed_gpx(&jitter(&ride(0), 1), T0 + 86_400),
            ),
            write(
                &root,
                "gpx/later.gpx",
                &timed_gpx(&jitter(&ride(0), 2), T0 + 3600),
            ),
            // Started three seconds later.
            write(
                &root,
                "gpx/late-start.gpx",
                &timed_gpx(&jitter(&ride(0), 3), T0 + 3),
            ),
            // Trimmed at the start, and at the end.
            write(
                &root,
                "gpx/trimmed-start.gpx",
                &timed_gpx(&ride(0)[60..].to_vec(), T0 + 60),
            ),
            write(
                &root,
                "gpx/trimmed-end.gpx",
                &timed_gpx(&ride(0)[..540].to_vec(), T0),
            ),
            // Another ride from the same place at the same moment.
            write(&root, "gpx/reversed.gpx", &timed_gpx(&reversed, T0)),
            // The same moment, somewhere else.
            write(&root, "gpx/elsewhere.gpx", &timed_gpx(&ride(2), T0)),
        ];

        assert_eq!(import_summary(&db, &root), summary(7, 2, 1, 0));
        assert_eq!(stored_duplicates(&db), [pair(&export, &original)]);
        assert_eq!(duplicate_kinds(&db), ["near"]);

        let files = stored_files(&db);
        assert_eq!(files.len(), 9);
        assert!(files.contains(&other));
        for key in &near_misses {
            assert!(files.contains(key), "{key}");
        }
        for row in &first {
            assert!(stored_activities(&db).contains(row), "untouched");
        }

        let snap = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 10, 0, 0));
            assert_eq!(snapshot(&db), snap);
        }
    }

    #[test]
    fn test_near_duplicates_in_one_run_are_deterministic() {
        for round in 0..5 {
            let (dir, db) = near_duplicates_db();
            let root = dir.path().join("in");
            let export = write(&root, "a-export.gpx", &exported_gpx(&ride(0), T0));
            let original = write(&root, "b-original.gpx", &timed_gpx(&ride(0), T0));
            let copy = write(&root, "c-copy.gpx", &timed_gpx(&ride(0), T0));

            // The key which sorts first is kept, whichever arrived first.
            assert_eq!(import_summary(&db, &root), summary(1, 0, 2, 0), "{round}");
            assert_eq!(stored_files(&db), std::slice::from_ref(&export));
            assert_eq!(
                stored_duplicates(&db),
                [pair(&original, &export), pair(&copy, &export)]
            );
        }
    }

    #[test]
    fn test_near_duplicates_turned_on_later() {
        let (dir, db) = file_db();
        let root = dir.path().join("in");
        let original = write(&root, "ride.gpx", &timed_gpx(&ride(0), T0));
        let export = write(&root, "export.gpx", &exported_gpx(&ride(0), T0));
        assert_eq!(import_summary(&db, &root), summary(2, 0, 0, 0));

        let mut config = db.load_config().unwrap();
        config.near_duplicates = true;
        db.save_config(&config).unwrap();

        // What's stored stays stored. Only new imports are checked, against
        // the oldest match.
        assert_eq!(import_summary(&db, &root), summary(0, 2, 0, 0));
        assert_eq!(stored_files(&db).len(), 2);

        let (first, _) = {
            let conn = db.connection().unwrap();
            conn.query_row(
                "SELECT file, id FROM activities ORDER BY id LIMIT 1",
                [],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
            )
            .unwrap()
        };
        assert!([&original, &export].contains(&&first));

        let mut fewer = ride(0);
        fewer.remove(250);
        let again = write(&root, "export-again.gpx", &exported_gpx(&fewer, T0));
        assert_eq!(import_summary(&db, &root), summary(0, 2, 1, 0));
        assert_eq!(stored_duplicates(&db), [pair(&again, &first)]);

        // And off again: the next one is kept.
        config.near_duplicates = false;
        db.save_config(&config).unwrap();
        fewer.remove(200);
        write(&root, "export-once-more.gpx", &exported_gpx(&fewer, T0));
        assert_eq!(import_summary(&db, &root), summary(1, 3, 0, 0));
    }

    #[test]
    fn test_no_near_duplicates_without_timestamps() {
        let (dir, db) = near_duplicates_db();
        let root = dir.path().join("in");

        // Nothing says these two were recorded at the same time.
        let untimed = |line: &Line| {
            let mut xml = String::from("<gpx><trk><trkseg>");
            for (lng, lat) in line {
                xml.push_str(&format!("<trkpt lat=\"{lat}\" lon=\"{lng}\"></trkpt>"));
            }
            xml.push_str("</trkseg></trk></gpx>");
            xml
        };
        let mut shifted = ride(0);
        shifted[300].0 += 0.00001;

        write(&root, "a.gpx", &untimed(&ride(0)));
        write(&root, "b.gpx", &untimed(&shifted));
        assert_eq!(import_summary(&db, &root), summary(2, 0, 0, 0));

        // An exact copy is still an exact copy.
        write(&root, "c.gpx", &untimed(&ride(0)));
        assert_eq!(import_summary(&db, &root), summary(0, 2, 1, 0));
        assert_eq!(duplicate_kinds(&db), ["content"]);
    }

    #[test]
    fn test_multi_track_export_of_stored_activities() {
        // The case this is for: activities imported one file each, then a
        // single export holding all of them and a few more.
        let (dir, db) = near_duplicates_db();
        let root = dir.path().join("in");
        let mut keys = vec![];
        for n in 0..4 {
            let name = format!("fit/ride-{n}.gpx");
            keys.push(write(
                &root,
                &name,
                &timed_gpx(&ride(n), T0 + i64::from(n) * 5000),
            ));
        }
        assert_eq!(import_summary(&db, &root), summary(4, 0, 0, 0));

        let mut export = String::from("<gpx>");
        for n in 0..6 {
            export.push_str(&exported_track(&ride(n), T0 + i64::from(n) * 5000));
        }
        export.push_str("</gpx>");
        let all = write(&root, "export/all.gpx", &export);

        assert_eq!(import_summary(&db, &root), summary(2, 4, 4, 0));
        assert_eq!(
            stored_duplicates(&db),
            [
                pair(&all, &keys[0]),
                pair(&format!("{all}#2"), &keys[1]),
                pair(&format!("{all}#3"), &keys[2]),
                pair(&format!("{all}#4"), &keys[3]),
            ]
        );
        assert!(stored_files(&db).contains(&format!("{all}#5")));
        assert!(stored_files(&db).contains(&format!("{all}#6")));

        // The first track was a duplicate, and the file still counts as
        // imported.
        let snap = snapshot(&db);
        for _ in 0..3 {
            assert_eq!(import_summary(&db, &root), summary(0, 5, 0, 0));
            assert_eq!(snapshot(&db), snap);
        }
    }

    #[test]
    fn test_upsert_unique_near_duplicate_from_another_source() {
        let db = Database::memory().unwrap();
        let mut conn = db.connection().unwrap();
        let near = db::Config {
            near_duplicates: true,
            ..db::Config::default()
        };

        let timed = |line: Line, times: Option<(i64, i64)>| RawActivity {
            point_times: times,
            ..test_activity(line)
        };
        // The ride as re-exported, less the point at `missing`, so that
        // no two of these are copies of each other.
        let copy = |missing: usize, times: Option<(i64, i64)>| {
            let mut moved = ride(0);
            moved.remove(missing);
            for point in moved.iter_mut() {
                point.0 *= 1.0 + 4.7e-10;
            }
            timed(moved, times)
        };
        let times = Some((T0, T0 + 599));

        let stored = timed(ride(0), times);
        upsert_unique(&mut conn, "garmin:1", stored, &near).unwrap();

        // The same key again is replaced in place, as ever.
        assert!(matches!(
            upsert_unique(&mut conn, "garmin:1", copy(400, times), &near).unwrap(),
            Upserted::Stored(_)
        ));

        // Another key is skipped, if that's turned on.
        let near_of = |of: &str| Upserted::Duplicate {
            of: of.to_owned(),
            kind: MatchKind::Near,
        };
        assert_eq!(
            upsert_unique(&mut conn, "upload:b.gpx", copy(300, times), &near).unwrap(),
            near_of("garmin:1")
        );
        let off = db::Config::default();
        assert!(matches!(
            upsert_unique(&mut conn, "upload:a.gpx", copy(200, times), &off).unwrap(),
            Upserted::Stored(_)
        ));

        // Without times, as from a Strava polyline, there's no telling.
        assert!(matches!(
            upsert_unique(&mut conn, "strava:9", copy(500, None), &near).unwrap(),
            Upserted::Stored(_)
        ));
        assert_eq!(stored_files(&db), ["garmin:1", "strava:9", "upload:a.gpx"]);

        // Two stored activities which are near each other, from when it was
        // off. Importing one of them again finds the other, and leaves that
        // as the only copy.
        assert_eq!(
            upsert_unique(&mut conn, "upload:a.gpx", copy(200, times), &near).unwrap(),
            near_of("garmin:1")
        );
        assert_eq!(stored_files(&db), ["garmin:1", "strava:9"]);
        assert_eq!(
            stored_duplicates(&db),
            [
                pair("upload:a.gpx", "garmin:1"),
                pair("upload:b.gpx", "garmin:1")
            ]
        );
    }
}
