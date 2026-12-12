use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use geo::LineString;
use geo_types::Coord;
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::{ToSql, params};
use serde::{Deserialize, Serialize};
use time::{Date, Duration, OffsetDateTime};

use crate::date::YYYY_MM_DD;
use crate::filter::PropertyFilter;

const SCHEMA: &str = "\
CREATE TABLE IF NOT EXISTS config (
      key   TEXT NOT NULL PRIMARY KEY
    , value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS activities (
      id            INTEGER PRIMARY KEY
    , file          TEXT     NOT NULL
    , title         TEXT
    , start_time    TEXT
    , properties    BLOB     NOT NULL DEFAULT '{}'
);

CREATE UNIQUE INDEX IF NOT EXISTS activities_file ON activities (file);

CREATE TABLE IF NOT EXISTS activity_tiles (
      id          INTEGER PRIMARY KEY
    , activity_id INTEGER NOT NULL
    , z           INTEGER NOT NULL
    , x           INTEGER NOT NULL
    , y           INTEGER NOT NULL
    , coords      BLOB    NOT NULL
);

CREATE INDEX IF NOT EXISTS activity_tiles_activity_id ON activity_tiles (activity_id);
CREATE INDEX IF NOT EXISTS activity_tiles_zxy_coords ON activity_tiles (z, x, y, coords);

-- Keys of activities which were not stored, because the same activity was
-- already stored under the key `duplicate_of`. `kind` is how the two were
-- matched (see `dedup::MatchKind`).
CREATE TABLE IF NOT EXISTS duplicate_activities (
      file         TEXT NOT NULL PRIMARY KEY
    , duplicate_of TEXT NOT NULL
    , kind         TEXT NOT NULL DEFAULT 'content'
    , created_at   TEXT
);

CREATE INDEX IF NOT EXISTS duplicate_activities_duplicate_of ON duplicate_activities (duplicate_of);

CREATE TABLE IF NOT EXISTS strava_tokens (
      athlete_id    INTEGER PRIMARY KEY
    , access_token  TEXT    NOT NULL
    , refresh_token TEXT    NOT NULL
    , expires_at    INTEGER NOT NULL
);
";

/// One step in bringing an existing database up to date.
enum Migration {
    /// A batch of SQL statements.
    Sql(&'static str),
    /// For changes which need logic that lives in Rust. Runs in the same
    /// transaction as the SQL ones.
    Func(&'static str, fn(&rusqlite::Connection) -> Result<()>),
}

const MIGRATIONS: [Migration; 6] = [
    // Keep track of when activities are added to the DB separately from when
    // they occurred.
    Migration::Sql("ALTER TABLE activities ADD COLUMN created_at TEXT;"),
    // JSONB requires less parsing, so is significantly faster for unindexed
    // lookups (as with our property filters). Requires sqlite 3.45.0+
    // (2024-01-15)
    Migration::Sql("UPDATE activities SET properties = jsonb(properties);"),
    // Previous index wasn't covering, which required additional lookups for
    // tile data queries.
    Migration::Sql("DROP INDEX IF EXISTS activity_tiles_zxy;"),
    // Activity types used to be stored however each source spelled them, and
    // not at all for FIT files.
    Migration::Func("normalize_activity_types", normalize_activity_types),
    // A hash of each activity's points, to spot the same activity under
    // another key (see `dedup::content_hash`). Rows which were stored before
    // this have none, and can't be given one: the points aren't kept.
    Migration::Sql(
        "ALTER TABLE activities ADD COLUMN content_hash TEXT; \
         CREATE INDEX activities_content_hash ON activities (content_hash);",
    ),
    // A summary of each recording, to spot the same one after another program
    // has re-exported it (see `dedup::Signature`). It starts with the time of
    // the first point, so the index finds what started at the same moment.
    Migration::Sql(
        "ALTER TABLE activities ADD COLUMN track_signature BLOB; \
         CREATE INDEX activities_track_signature ON activities (track_signature);",
    ),
];

/// Give every stored activity its canonical `activity_type`, the same way
/// `activity::upsert` does for new ones (see `activity_type::changes`).
///
/// Changes nothing when run again, so it can be appended to `MIGRATIONS` a
/// second time to pick up spellings added to the table since.
fn normalize_activity_types(conn: &rusqlite::Connection) -> Result<()> {
    use crate::activity_type::{TypeFields, changes};

    // `->>` gives SQL NULL for a missing key and for JSON null alike. Rows
    // with an `activity_type` which isn't a string are left alone.
    let mut select = conn.prepare(
        "        SELECT id
             , properties ->> 'activity_type'
             , iif(json_type(properties, '$.sport_type') = 'text', properties ->> 'sport_type', NULL)
             , iif(json_type(properties, '$.sport') = 'text', properties ->> 'sport', NULL)
             , iif(json_type(properties, '$.sub_sport') = 'text', properties ->> 'sub_sport', NULL)
             , json_type(properties, '$.virtual') = 'true'
        FROM activities
        WHERE CASE
            WHEN NOT json_valid(properties, 6) THEN false
            WHEN json_type(properties) != 'object' THEN false
            ELSE coalesce(json_type(properties, '$.activity_type'), 'text') = 'text'
        END",
    )?;

    // Collect first, so that rows aren't rewritten underneath the scan.
    let mut patches = vec![];
    let mut rows = select.query([])?;
    while let Some(row) = rows.next()? {
        let text = |i| row.get::<_, Option<String>>(i);
        let (activity_type, sport_type, sport, sub_sport) =
            (text(1)?, text(2)?, text(3)?, text(4)?);

        let changes = changes(TypeFields {
            activity_type: activity_type.as_deref(),
            sport_type: sport_type.as_deref(),
            sport: sport.as_deref(),
            sub_sport: sub_sport.as_deref(),
            is_virtual: row.get::<_, Option<bool>>(5)?.unwrap_or(false),
        });
        if changes.is_empty() {
            continue;
        }

        // A JSON merge patch: sets these keys, leaves the rest as they are.
        let patch: serde_json::Map<String, serde_json::Value> = changes
            .into_iter()
            .map(|(key, value)| (key.to_owned(), value))
            .collect();
        patches.push((row.get::<_, i64>(0)?, serde_json::to_string(&patch)?));
    }

    let mut update =
        conn.prepare("UPDATE activities SET properties = jsonb_patch(properties, ?) WHERE id = ?")?;
    for (id, patch) in &patches {
        update.execute(params![patch, id])?;
    }

    let updated = patches.len();
    tracing::info!(updated, "normalized activity types");
    Ok(())
}

pub struct Database {
    pool: r2d2::Pool<SqliteConnectionManager>,
}

impl Database {
    pub fn new(path: &Path) -> Result<Self> {
        let manager = SqliteConnectionManager::file(path).with_init(|conn| {
            conn.pragma_update(None, "synchronous", "OFF")?;
            Ok(())
        });

        Self::from_connection(manager)
    }

    pub fn memory() -> Result<Self> {
        let manager = SqliteConnectionManager::memory();
        Self::from_connection(manager)
    }

    fn from_connection(manager: SqliteConnectionManager) -> Result<Self> {
        // Recent(ish) sqlite features we rely on:
        //   - JSON extraction with `->>` (3.38.0 released 2022)
        //   - JSONB support (3.45.0 released 2024)
        if rusqlite::version_number() < 3_045_000 {
            anyhow::bail!(
                "insufficient sqlite3 version {}, need >= 3.45.0",
                rusqlite::version()
            );
        }

        // Open one connection by hand first. If the pool is asked to open a
        // database that can't be opened, it keeps retrying for 30 seconds
        // before it gives up.
        Self::check_connection(&manager)?;

        let pool = r2d2::Pool::new(manager)?;
        let mut conn = pool.get()?;

        // We support concurrent writes during imports. Ensure DB is in WAL mode
        // to avoid locking errors
        conn.pragma_update(None, "journal_mode", "WAL")?;

        apply_schema(&mut conn)?;

        // Load config to ensure defaults are saved
        let config = Config::load_from(&mut conn)?;
        config.save(&mut conn)?;

        Ok(Database { pool })
    }

    fn check_connection(manager: &SqliteConnectionManager) -> Result<()> {
        use r2d2::ManageConnection;

        let conn = manager.connect()?;
        // Opening is lazy, so read something to find out now whether this is
        // a database at all.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))?;
        Ok(())
    }

    /// Open an existing database, fail if it doesn't exist
    pub fn open(path: &Path) -> Result<Self> {
        if !path.exists() {
            anyhow::bail!("database does not exist: {}", path.display());
        }

        Self::new(path)
    }

    pub fn reset_activities(&self) -> Result<()> {
        let conn = self.connection()?;
        conn.execute_batch(
            "DELETE FROM activities; \
             DELETE FROM activity_tiles; \
             DELETE FROM duplicate_activities; \
             VACUUM;",
        )?;
        tracing::info!("database reset");

        Ok(())
    }

    pub fn load_config(&self) -> Result<Config> {
        let mut conn = self.connection()?;
        Config::load_from(&mut conn)
    }

    pub fn save_config(&self, config: &Config) -> Result<()> {
        let mut conn = self.connection()?;
        config.save(&mut conn)
    }

    pub fn connection(&self) -> Result<r2d2::PooledConnection<SqliteConnectionManager>> {
        let conn = self.pool.get()?;
        Ok(conn)
    }
}

fn apply_schema(conn: &mut rusqlite::Connection) -> Result<()> {
    let tx = conn.transaction()?;
    tx.execute_batch(SCHEMA)?;

    let version: usize = tx.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version < MIGRATIONS.len() {
        for migration in MIGRATIONS.iter().skip(version) {
            match migration {
                Migration::Sql(sql) => {
                    tracing::info!("applying migration: `{}`", sql);
                    tx.execute_batch(sql)?;
                }
                Migration::Func(name, func) => {
                    tracing::info!("applying migration: `{}`", name);
                    func(&tx)?;
                }
            }
        }

        tx.pragma_update(None, "user_version", MIGRATIONS.len())?;
    }

    tx.commit()?;

    // Clean up after a schema change on an existing database.
    if version < MIGRATIONS.len() {
        tracing::info!("running post-migration VACUUM + ANALYZE");
        conn.execute_batch("VACUUM; ANALYZE;")?;
    }

    Ok(())
}

const DEFAULT_TILE_EXTENT: u32 = 2048;
const DEFAULT_ZOOM_LEVELS: [u8; 5] = [2, 6, 10, 14, 16];
const DEFAULT_TRIM_DIST: f64 = 0.0;

/// A circular mask that hides activity data within its radius.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ActivityMask {
    pub name: String,
    pub lat: f64,
    pub lng: f64,
    pub radius: f64,
}

impl std::fmt::Display for ActivityMask {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} - {:.5},{:.5} (radius: {}m)",
            self.name, self.lat, self.lng, self.radius
        )
    }
}

pub struct Config {
    /// Zoom levels that we store activity tiles for.
    pub zoom_levels: Vec<u8>,
    /// Width of the stored tiles, in pixels.
    pub tile_extent: u32,
    /// Distance to trim start/end of activities, in meters.
    pub trim_dist: f64,
    /// Areas to hide activity data.
    pub activity_mask: Vec<ActivityMask>,
    /// Never fetch activities occurring before this date.
    pub fetch_cutoff: Option<Date>,
    /// Also skip an activity which isn't a point for point copy of one
    /// already stored, but is the same recording by `dedup::Signature`.
    pub near_duplicates: bool,
}

/// The longest a fetch can look back, in days.
pub const MAX_FETCH_LOOKBACK_DAYS: u32 = 3650;

impl Config {
    /// Earliest date a fetch should look at: `lookback_days` ago, but never
    /// before `fetch_cutoff`.
    pub fn fetch_window_start(&self, lookback_days: u32) -> Date {
        // More days than this, and the subtraction can leave the range of
        // dates there are, which is a panic.
        let lookback_days = lookback_days.min(MAX_FETCH_LOOKBACK_DAYS);
        let start = OffsetDateTime::now_utc().date() - Duration::days(lookback_days.into());
        self.fetch_cutoff.map_or(start, |cutoff| cutoff.max(start))
    }

    fn load_from(conn: &mut rusqlite::Connection) -> Result<Self> {
        let mut cfg = Config::default();

        let mut stmt = conn.prepare("SELECT key, value FROM config")?;
        let mut rows = stmt.query([])?;

        while let Some(row) = rows.next()? {
            let key: String = row.get(0)?;
            let value: String = row.get(1)?;

            match key.as_str() {
                "zoom_levels" => cfg.zoom_levels = serde_json::from_str(&value)?,
                "tile_extent" => cfg.tile_extent = value.parse()?,
                "trim_dist" => cfg.trim_dist = value.parse()?,
                "activity_masks" => cfg.activity_mask = serde_json::from_str(&value)?,
                "near_duplicates" => cfg.near_duplicates = value.parse()?,
                "fetch_cutoff" => {
                    cfg.fetch_cutoff = Some(Date::parse(&value, YYYY_MM_DD)?);
                }
                key => tracing::warn!("Ignoring unknown config key: {}", key),
            }
        }

        cfg.validate()?;
        Ok(cfg)
    }

    /// Reject values which the renderer can't work with. These come from the
    /// `config` table, which people edit by hand.
    fn validate(&self) -> Result<()> {
        let Some(max_zoom) = self.zoom_levels.iter().max() else {
            anyhow::bail!("config: zoom_levels is empty");
        };

        // Pixel positions at the deepest stored zoom are computed as u32.
        let fits = 1u32
            .checked_shl(u32::from(*max_zoom))
            .and_then(|tiles| tiles.checked_mul(self.tile_extent))
            .is_some();
        if self.tile_extent == 0 || !fits {
            anyhow::bail!(
                "config: tile_extent {} is not usable with zoom level {}",
                self.tile_extent,
                max_zoom
            );
        }

        Ok(())
    }

    fn save(&self, conn: &mut rusqlite::Connection) -> Result<()> {
        let zoom_levels = serde_json::to_string(&self.zoom_levels)?;
        let activity_masks = serde_json::to_string(&self.activity_mask)?;

        let mut stmt = conn.prepare(
            "\
            INSERT OR REPLACE INTO config (key, value) \
            VALUES (?, ?)",
        )?;
        stmt.execute(params!["zoom_levels", &zoom_levels])?;
        stmt.execute(params!["tile_extent", &self.tile_extent])?;
        stmt.execute(params!["trim_dist", &self.trim_dist])?;
        stmt.execute(params!["activity_masks", &activity_masks])?;
        stmt.execute(params!["near_duplicates", self.near_duplicates.to_string()])?;
        if let Some(cutoff) = self.fetch_cutoff {
            stmt.execute(params!["fetch_cutoff", cutoff.format(YYYY_MM_DD)?])?;
        }

        Ok(())
    }

    pub fn source_level(&self, target_zoom: u8) -> Option<u8> {
        for z in &self.zoom_levels {
            if *z >= target_zoom {
                return Some(*z);
            }
        }
        None
    }
}

impl Default for Config {
    fn default() -> Self {
        Config {
            zoom_levels: DEFAULT_ZOOM_LEVELS.to_vec(),
            tile_extent: DEFAULT_TILE_EXTENT,
            trim_dist: DEFAULT_TRIM_DIST,
            activity_mask: vec![],
            fetch_cutoff: None,
            near_duplicates: false,
        }
    }
}

pub fn encode_line(line: &LineString<f64>) -> Result<Vec<u8>> {
    let mut w = Vec::with_capacity(line.0.len() * 2 * size_of::<u16>());
    for pt in line.coords() {
        w.extend_from_slice(&(pt.x as u16).to_le_bytes());
        w.extend_from_slice(&(pt.y as u16).to_le_bytes());
    }
    Ok(w)
}

pub fn decode_line(bytes: &[u8]) -> impl Iterator<Item = Coord<u32>> + '_ {
    bytes
        .as_chunks::<{ size_of::<u16>() * 2 }>()
        .0
        .iter()
        .map(|c| Coord {
            x: u16::from_le_bytes([c[0], c[1]]) as u32,
            y: u16::from_le_bytes([c[2], c[3]]) as u32,
        })
}

#[derive(Serialize)]
pub struct PropertyStats {
    pub count: usize,
    pub types: Vec<String>,
}

/// One distinct value of a property, and how many activities have it.
#[derive(Debug, PartialEq, Serialize)]
pub struct PropertyValue {
    pub value: serde_json::Value,
    pub count: usize,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct PropertyValues {
    pub values: Vec<PropertyValue>,
    /// Set when the property has more distinct values than were returned.
    pub truncated: bool,
}

#[derive(Default)]
pub struct ActivityFilter {
    before: Option<OffsetDateTime>,
    after: Option<OffsetDateTime>,
    props: Option<PropertyFilter>,
}

impl ActivityFilter {
    pub fn new(before: Option<Date>, after: Option<Date>, props: Option<PropertyFilter>) -> Self {
        Self {
            props,
            before: before.map(|date| date.midnight().assume_utc()),
            after: after.map(|date| date.midnight().assume_utc()),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.before.is_none() && self.after.is_none() && self.props.is_none()
    }

    pub fn to_query<'a>(&'a self, params: &mut Vec<&'a dyn ToSql>) -> String {
        let mut clauses = String::from("true");

        if let Some(ref before) = self.before {
            clauses.push_str(" AND start_time < ?");
            params.push(before);
        }

        if let Some(ref after) = self.after {
            clauses.push_str(" AND start_time > ?");
            params.push(after);
        }

        if let Some(ref props) = self.props {
            let (prop_sql, prop_params) = props.to_sql();

            clauses.push_str(" AND ");
            clauses.push_str(&prop_sql);
            params.extend(prop_params);
        }

        clauses
    }
}

#[derive(Debug, serde::Serialize)]
pub struct ActivityInfo {
    file_name: String,
    title: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    start_time: Option<OffsetDateTime>,
    #[serde(with = "time::serde::rfc3339::option")]
    created_at: Option<OffsetDateTime>,
    properties: serde_json::Map<String, serde_json::Value>,
    tile_count: usize,
}

/// A key which was not imported, and the activity it's a copy of.
#[derive(Debug, serde::Serialize)]
pub struct DuplicateInfo {
    pub file_name: String,
    pub duplicate_of: String,
    /// How the two were matched: `content` for the same content hash, `near`
    /// for the same recording with slightly different points.
    pub kind: String,
    #[serde(with = "time::serde::rfc3339::option")]
    pub created_at: Option<OffsetDateTime>,
    /// Title and start time of the activity which was kept.
    pub title: Option<String>,
    #[serde(with = "time::serde::rfc3339::option")]
    pub start_time: Option<OffsetDateTime>,
}

impl Database {
    pub fn activity_count(&self, filter: &ActivityFilter) -> Result<usize, anyhow::Error> {
        let mut params = vec![];

        let count = self.connection()?.query_row(
            &format!(
                "SELECT count(*) FROM activities WHERE {};",
                filter.to_query(&mut params)
            ),
            &params[..],
            |row| row.get(0),
        )?;
        Ok(count)
    }

    pub fn activity_info(
        &self,
        filter: &ActivityFilter,
    ) -> Result<Vec<ActivityInfo>, anyhow::Error> {
        let mut params = vec![];
        let conn = self.connection()?;
        let mut stmt = conn.prepare(&format!(
            "
               SELECT
                   a.file,
                   a.title,
                   a.start_time,
                   JSON(a.properties) as properties,
                   a.created_at,
                   COALESCE(
                      COUNT(DISTINCT format('%d/%d/%d', z, x, y)),
                      0
                   ) as cnt_tiles
                FROM activities a
                LEFT JOIN activity_tiles t ON (a.id = t.activity_id)
                WHERE {}
                GROUP BY 1, 2, 3, 4, 5
                ORDER BY COALESCE(a.created_at, a.start_time, a.id) ASC
            ",
            filter.to_query(&mut params)
        ))?;

        let mut info = vec![];
        let mut rows = stmt.query(&params[..])?;
        while let Some(row) = rows.next()? {
            info.push(ActivityInfo {
                file_name: row.get(0)?,
                title: row.get(1)?,
                start_time: row.get(2)?,
                properties: serde_json::from_str(&row.get::<_, String>(3)?)
                    .context("activity `properties` is not a JSON object")?,
                created_at: row.get(4)?,
                tile_count: row.get(5)?,
            });
        }

        Ok(info)
    }

    /// Every key which was skipped as a duplicate, oldest first.
    pub fn duplicate_info(&self) -> Result<Vec<DuplicateInfo>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT d.file, d.duplicate_of, d.kind, d.created_at, a.title, a.start_time \
             FROM duplicate_activities d \
             LEFT JOIN activities a ON (a.file = d.duplicate_of) \
             ORDER BY d.created_at, d.file",
        )?;

        let info = stmt
            .query_map([], |row| {
                Ok(DuplicateInfo {
                    file_name: row.get(0)?,
                    duplicate_of: row.get(1)?,
                    kind: row.get(2)?,
                    created_at: row.get(3)?,
                    title: row.get(4)?,
                    start_time: row.get(5)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(info)
    }

    pub fn count_properties(&self) -> Result<HashMap<String, PropertyStats>> {
        let conn = self.connection()?;
        let mut stmt = conn.prepare(
            "SELECT
                p.key,
                COUNT(DISTINCT a.id),
                GROUP_CONCAT(DISTINCT
                    CASE p.type
                        WHEN 'text'    THEN 'string'
                        WHEN 'integer' THEN 'number'
                        WHEN 'real'    THEN 'number'
                        WHEN 'true'    THEN 'bool'
                        WHEN 'false'   THEN 'bool'
                    END
                )
            FROM activities a, json_each(a.properties) p
            -- exclude types that aren't currently useful for filtering
            WHERE p.type NOT IN ('null', 'object', 'array')
            GROUP BY 1;",
        )?;

        let mut properties = HashMap::new();

        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let count: usize = row.get(1)?;
            let types_raw: String = row.get(2)?;
            let mut types: Vec<_> = types_raw.split(',').map(String::from).collect();
            types.sort();
            properties.insert(row.get(0)?, PropertyStats { count, types });
        }

        Ok(properties)
    }

    /// The distinct values of one property among the activities matching
    /// `filter`, most common first, and at most `limit` of them.
    pub fn property_values(
        &self,
        key: &str,
        filter: &ActivityFilter,
        limit: usize,
    ) -> Result<PropertyValues> {
        // Ask for one more row than wanted, to know if any were left out.
        let fetch_limit = limit as i64 + 1;
        let mut params: Vec<&dyn ToSql> = vec![&key];
        let clauses = filter.to_query(&mut params);
        params.push(&fetch_limit);

        let conn = self.connection()?;
        let mut stmt = conn.prepare(&format!(
            "SELECT p.atom, p.type, COUNT(*)
            FROM activities a, json_each(a.properties) p
            WHERE p.key = ?
              -- the same types `count_properties` leaves out
              AND p.type NOT IN ('null', 'object', 'array')
              AND {clauses}
            GROUP BY 1, 2
            ORDER BY 3 DESC, 1
            LIMIT ?;"
        ))?;

        let mut values = Vec::new();
        let mut rows = stmt.query(&params[..])?;
        while let Some(row) = rows.next()? {
            let value = match row.get::<_, String>(1)?.as_str() {
                "true" => serde_json::Value::Bool(true),
                "false" => serde_json::Value::Bool(false),
                "integer" => row.get::<_, i64>(0)?.into(),
                "real" => row.get::<_, f64>(0)?.into(),
                _ => row.get::<_, String>(0)?.into(),
            };
            values.push(PropertyValue {
                value,
                count: row.get(2)?,
            });
        }

        let truncated = values.len() > limit;
        values.truncate(limit);

        Ok(PropertyValues { values, truncated })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::*;

    #[test]
    fn test_fetch_window_start_is_limited() {
        let today = OffsetDateTime::now_utc().date();
        let mut config = Config::default();

        assert_eq!(config.fetch_window_start(0), today);
        assert_eq!(config.fetch_window_start(30), today - Duration::days(30));

        // Far enough back to leave the range of dates, without the limit.
        let earliest = today - Duration::days(MAX_FETCH_LOOKBACK_DAYS.into());
        assert_eq!(config.fetch_window_start(u32::MAX), earliest);
        assert_eq!(config.fetch_window_start(3_000_000), earliest);

        config.fetch_cutoff = Some(today - Duration::days(3));
        assert_eq!(
            config.fetch_window_start(u32::MAX),
            today - Duration::days(3)
        );
        assert_eq!(config.fetch_window_start(1), today - Duration::days(1));
    }

    /// Schema version before the `normalize_activity_types` migration.
    const PREVIOUS_VERSION: usize = 3;

    /// Schema version before the `content_hash` migration.
    const HASH_VERSION: usize = 4;

    /// Schema version before the `track_signature` migration.
    const SIGNATURE_VERSION: usize = 5;

    fn insert(conn: &rusqlite::Connection, file: &str, properties: &Value) {
        conn.execute(
            "INSERT INTO activities (file, properties) VALUES (?, jsonb(?))",
            params![file, properties.to_string()],
        )
        .unwrap();
    }

    fn properties(conn: &rusqlite::Connection, file: &str) -> Value {
        let text: String = conn
            .query_row(
                "SELECT json(properties) FROM activities WHERE file = ?",
                params![file],
                |r| r.get(0),
            )
            .unwrap();
        serde_json::from_str(&text).unwrap()
    }

    /// Every row as stored, byte for byte.
    fn dump(conn: &rusqlite::Connection) -> Vec<(String, Vec<u8>)> {
        let mut stmt = conn
            .prepare("SELECT file, CAST(properties AS BLOB) FROM activities ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn version(conn: &rusqlite::Connection) -> usize {
        conn.pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap()
    }

    /// Take a current database back to how an older hotpot left it, at
    /// `version`: undo the later migrations which a second run would trip
    /// over, and wind back `user_version`.
    fn downgrade(conn: &rusqlite::Connection, version: usize) {
        assert!(version < MIGRATIONS.len());
        if version <= SIGNATURE_VERSION {
            conn.execute_batch(
                "DROP INDEX IF EXISTS activities_track_signature; \
                 ALTER TABLE activities DROP COLUMN track_signature;",
            )
            .unwrap();
        }
        if version <= HASH_VERSION {
            conn.execute_batch(
                "DROP INDEX IF EXISTS activities_content_hash; \
                 ALTER TABLE activities DROP COLUMN content_hash;",
            )
            .unwrap();
        }
        conn.pragma_update(None, "user_version", version).unwrap();
    }

    /// A database as an older hotpot left it: at schema `version`, holding
    /// these rows.
    fn database_at(version: usize, rows: &[(&str, Value)]) -> rusqlite::Connection {
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        apply_schema(&mut conn).unwrap();
        for (file, props) in rows {
            insert(&conn, file, props);
        }
        downgrade(&conn, version);
        conn
    }

    fn old_database(rows: &[(&str, Value)]) -> rusqlite::Connection {
        database_at(PREVIOUS_VERSION, rows)
    }

    #[test]
    fn test_migration_order() {
        // Existing entries never move: `user_version` counts them.
        assert!(matches!(
            MIGRATIONS[PREVIOUS_VERSION],
            Migration::Func("normalize_activity_types", _)
        ));
        assert!(matches!(
            MIGRATIONS[HASH_VERSION],
            Migration::Sql(sql) if sql.contains("content_hash")
        ));
        assert!(matches!(
            MIGRATIONS[SIGNATURE_VERSION],
            Migration::Sql(sql) if sql.contains("track_signature")
        ));
        assert_eq!(MIGRATIONS.len(), SIGNATURE_VERSION + 1);
    }

    #[test]
    fn test_migration_normalizes_activity_types() {
        let rows = [
            // (file, before, after)
            // FIT imports: a sport, and no type.
            (
                "fit-cycling",
                json!({"sport": "cycling", "total_distance": 12.5}),
                json!({"sport": "cycling", "total_distance": 12.5, "activity_type": "cycling"}),
            ),
            (
                "fit-walking",
                json!({"sport": "walking", "sport_profile_name": "Walk"}),
                json!({"sport": "walking", "sport_profile_name": "Walk", "activity_type": "walking"}),
            ),
            (
                "fit-mtb",
                json!({"sport": "cycling", "sub_sport": "mountain"}),
                json!({"sport": "cycling", "sub_sport": "mountain", "activity_type": "mountain_biking"}),
            ),
            (
                "fit-generic",
                json!({"sport": "generic"}),
                json!({"sport": "generic"}),
            ),
            (
                "fit-numeric-sport",
                json!({"sport": 2}),
                json!({"sport": 2}),
            ),
            // Old spellings, from each source.
            (
                "strava",
                json!({"activity_type": "Ride", "sport_type": "GravelRide"}),
                json!({
                    "activity_type": "gravel_cycling",
                    "source_activity_type": "Ride",
                    "sport_type": "GravelRide"
                }),
            ),
            (
                "intervals",
                json!({"activity_type": "Run", "sport": "running"}),
                json!({"activity_type": "running", "source_activity_type": "Run", "sport": "running"}),
            ),
            (
                "rubitrack",
                json!({"activity_type": "E-Mountain Biking"}),
                json!({
                    "activity_type": "e_mountain_biking",
                    "source_activity_type": "E-Mountain Biking"
                }),
            ),
            (
                "virtual",
                json!({"activity_type": "indoor_cycling"}),
                json!({
                    "activity_type": "cycling",
                    "source_activity_type": "indoor_cycling",
                    "virtual": true
                }),
            ),
            // Already canonical.
            (
                "garmin",
                json!({"activity_type": "cycling"}),
                json!({"activity_type": "cycling"}),
            ),
            // Unknown custom values.
            (
                "custom",
                json!({"activity_type": "Dog Walking"}),
                json!({"activity_type": "Dog Walking"}),
            ),
            (
                "custom-over-sport",
                json!({"activity_type": "Racing", "sport": "cycling"}),
                json!({"activity_type": "Racing", "sport": "cycling"}),
            ),
            // Neither property, and nothing at all.
            ("neither", json!({"gear": "bike"}), json!({"gear": "bike"})),
            ("empty", json!({}), json!({})),
            // Types which aren't strings are left alone.
            (
                "null-type",
                json!({"activity_type": null, "sport": "cycling"}),
                json!({"activity_type": null, "sport": "cycling"}),
            ),
            (
                "number-type",
                json!({"activity_type": 5, "sport": "cycling"}),
                json!({"activity_type": 5, "sport": "cycling"}),
            ),
            (
                "blank-type",
                json!({"activity_type": "", "sport": "hiking"}),
                json!({"activity_type": "hiking", "sport": "hiking"}),
            ),
            // Awkward text survives the round trip.
            (
                "quotes",
                json!({"activity_type": "it's \"fun\" \\ 🚲", "n'ame": "x"}),
                json!({"activity_type": "it's \"fun\" \\ 🚲", "n'ame": "x"}),
            ),
            (
                "big-numbers",
                json!({"activity_type": "Hike", "id": 9007199254740993u64, "f": 0.1}),
                json!({
                    "activity_type": "hiking",
                    "source_activity_type": "Hike",
                    "id": 9007199254740993u64,
                    "f": 0.1
                }),
            ),
        ];

        let before: Vec<_> = rows.iter().map(|(f, b, _)| (*f, b.clone())).collect();
        let mut conn = old_database(&before);

        apply_schema(&mut conn).unwrap();
        assert_eq!(version(&conn), MIGRATIONS.len());
        for (file, _, after) in &rows {
            assert_eq!(&properties(&conn, file), after, "{file}");
        }

        // Still JSONB, as the import writes it.
        let not_jsonb: i64 = conn
            .query_row(
                "SELECT count(*) FROM activities WHERE typeof(properties) != 'blob'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(not_jsonb, 0);

        // Starting up again changes nothing...
        let migrated = dump(&conn);
        apply_schema(&mut conn).unwrap();
        assert_eq!(dump(&conn), migrated);

        // ...and nor does the migration itself, if it were to run again.
        downgrade(&conn, PREVIOUS_VERSION);
        apply_schema(&mut conn).unwrap();
        assert_eq!(dump(&conn), migrated);
        assert_eq!(version(&conn), MIGRATIONS.len());
    }

    #[test]
    fn test_migration_survives_odd_properties() {
        let mut conn = old_database(&[("ok", json!({"sport": "hiking"}))]);

        // Rows written by hand, or by very old versions: JSON as text, the
        // column default, values which aren't objects, and plain garbage.
        for (file, sql) in [
            ("text", r#"'{"activity_type": "Ride"}'"#),
            ("text-empty", "'{}'"),
            ("array", "jsonb('[1, 2]')"),
            ("string", "jsonb('\"Ride\"')"),
            ("garbage-text", "'not json'"),
            ("garbage-blob", "x'ff00ff'"),
            ("empty-text", "''"),
        ] {
            conn.execute(
                &format!("INSERT INTO activities (file, properties) VALUES (?, {sql})"),
                params![file],
            )
            .unwrap();
        }
        conn.execute("INSERT INTO activities (file) VALUES ('default')", [])
            .unwrap();
        let before = dump(&conn);

        apply_schema(&mut conn).unwrap();
        let after = dump(&conn);

        assert_eq!(properties(&conn, "ok")["activity_type"], "hiking");
        assert_eq!(
            properties(&conn, "text"),
            json!({"activity_type": "cycling", "source_activity_type": "Ride"})
        );
        for (i, (file, props)) in after.iter().enumerate() {
            if !["ok", "text"].contains(&file.as_str()) {
                assert_eq!(props, &before[i].1, "{file} should be untouched");
            }
        }
    }

    #[test]
    fn test_migration_on_file_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");

        {
            let db = Database::new(&path).unwrap();
            let conn = db.connection().unwrap();
            for i in 0..3000 {
                let props = match i % 3 {
                    0 => json!({"sport": "cycling", "n": i}),
                    1 => json!({"activity_type": "Biking", "n": i}),
                    _ => json!({"n": i}),
                };
                insert(&conn, &format!("file-{i}"), &props);
            }
            downgrade(&conn, PREVIOUS_VERSION);
        }

        let count = |db: &Database, filter: &str| {
            let filter = ActivityFilter::new(None, None, Some(filter.parse().unwrap()));
            db.activity_count(&filter).unwrap()
        };

        // Opening it is all it takes, even for a read-only command.
        let db = Database::open(&path).unwrap();
        assert_eq!(version(&db.connection().unwrap()), MIGRATIONS.len());
        assert_eq!(count(&db, "activity_type = cycling"), 2000);
        assert_eq!(
            count(&db, "activity_type in [cycling, mountain_biking]"),
            2000
        );
        assert_eq!(count(&db, "source_activity_type = Biking"), 1000);
        assert_eq!(count(&db, "activity_type = Biking"), 0);
        assert_eq!(count(&db, "has? activity_type"), 2000);
        assert_eq!(count(&db, "!(has? activity_type)"), 1000);

        let migrated = dump(&db.connection().unwrap());
        drop(db);

        let db = Database::open(&path).unwrap();
        assert_eq!(dump(&db.connection().unwrap()), migrated);
    }

    #[test]
    fn test_new_database_is_fully_migrated() {
        let db = Database::memory().unwrap();
        assert_eq!(version(&db.connection().unwrap()), MIGRATIONS.len());
    }

    fn value_counts(values: &PropertyValues) -> Vec<(Value, usize)> {
        values
            .values
            .iter()
            .map(|v| (v.value.clone(), v.count))
            .collect()
    }

    fn columns(conn: &rusqlite::Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM pragma_table_info('activities')")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn has_hash_index(conn: &rusqlite::Connection) -> bool {
        conn.query_row(
            "SELECT count(*) FROM pragma_index_list('activities') \
             WHERE name = 'activities_content_hash'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
            == 1
    }

    fn hashes(conn: &rusqlite::Connection) -> Vec<(String, Option<String>)> {
        let mut stmt = conn
            .prepare("SELECT file, content_hash FROM activities ORDER BY id")
            .unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    #[test]
    fn test_property_values_most_common_first() {
        let db = Database::memory().unwrap();
        let conn = db.connection().unwrap();
        for (i, kind) in [
            "walking", "cycling", "cycling", "hiking", "cycling", "hiking",
        ]
        .iter()
        .enumerate()
        {
            insert(&conn, &format!("a{i}"), &json!({"activity_type": kind}));
        }
        // Activities without the property, or without a usable value for it.
        insert(&conn, "none", &json!({"other": "cycling"}));
        insert(&conn, "null", &json!({"activity_type": null}));
        insert(&conn, "list", &json!({"activity_type": ["cycling"]}));
        conn.execute("INSERT INTO activities (file) VALUES ('bare')", [])
            .unwrap();

        let values = db
            .property_values("activity_type", &ActivityFilter::default(), 100)
            .unwrap();

        assert_eq!(
            value_counts(&values),
            [
                (json!("cycling"), 3),
                (json!("hiking"), 2),
                (json!("walking"), 1)
            ]
        );
        assert!(!values.truncated);

        let missing = db
            .property_values("missing", &ActivityFilter::default(), 100)
            .unwrap();
        assert!(missing.values.is_empty());
        assert!(!missing.truncated);
    }

    #[test]
    fn test_property_values_keeps_value_types() {
        let db = Database::memory().unwrap();
        let conn = db.connection().unwrap();
        insert(&conn, "a", &json!({"k": true}));
        insert(&conn, "b", &json!({"k": 1}));
        insert(&conn, "c", &json!({"k": 1.5}));
        insert(&conn, "d", &json!({"k": "1"}));
        insert(&conn, "e", &json!({"k": false}));
        insert(&conn, "f", &json!({"k": "1"}));

        let values = db
            .property_values("k", &ActivityFilter::default(), 100)
            .unwrap();

        let mut found = value_counts(&values);
        assert_eq!(found.remove(0), (json!("1"), 2));
        for expected in [json!(true), json!(false), json!(1), json!(1.5)] {
            assert!(found.contains(&(expected.clone(), 1)), "{expected}");
        }
        assert_eq!(found.len(), 4);
    }

    #[test]
    fn test_property_values_limit() {
        let db = Database::memory().unwrap();
        let conn = db.connection().unwrap();
        for i in 0..5 {
            for n in 0..=i {
                insert(&conn, &format!("{i}-{n}"), &json!({"k": format!("v{i}")}));
            }
        }

        let all = ActivityFilter::default();

        let values = db.property_values("k", &all, 3).unwrap();
        assert_eq!(
            value_counts(&values),
            [(json!("v4"), 5), (json!("v3"), 4), (json!("v2"), 3)]
        );
        assert!(values.truncated);

        let values = db.property_values("k", &all, 5).unwrap();
        assert_eq!(values.values.len(), 5);
        assert!(!values.truncated);
    }

    #[test]
    fn test_property_values_honors_filter() {
        let db = Database::memory().unwrap();
        let conn = db.connection().unwrap();
        let rows = [
            ("2020-06-01T00:00:00Z", "cycling", 10),
            ("2021-06-01T00:00:00Z", "cycling", 50),
            ("2021-07-01T00:00:00Z", "walking", 5),
            ("2022-06-01T00:00:00Z", "walking", 60),
        ];
        for (i, (start, kind, distance)) in rows.iter().enumerate() {
            conn.execute(
                "INSERT INTO activities (file, start_time, properties) VALUES (?, ?, jsonb(?))",
                params![
                    format!("a{i}"),
                    start,
                    json!({"activity_type": kind, "total_distance": distance}).to_string()
                ],
            )
            .unwrap();
        }

        let date = |s: &str| Date::parse(s, &YYYY_MM_DD).unwrap();

        let filter = ActivityFilter::new(Some(date("2022-01-01")), Some(date("2021-01-01")), None);
        let values = db.property_values("activity_type", &filter, 100).unwrap();
        assert_eq!(
            value_counts(&values),
            [(json!("cycling"), 1), (json!("walking"), 1)]
        );

        let filter = ActivityFilter::new(None, None, "total_distance > 20".parse().ok());
        let values = db.property_values("activity_type", &filter, 100).unwrap();
        assert_eq!(
            value_counts(&values),
            [(json!("cycling"), 1), (json!("walking"), 1)]
        );

        let filter = ActivityFilter::new(
            None,
            Some(date("2021-01-01")),
            "activity_type = walking".parse().ok(),
        );
        let values = db.property_values("activity_type", &filter, 100).unwrap();
        assert_eq!(value_counts(&values), [(json!("walking"), 2)]);
    }

    #[test]
    fn test_property_values_key_is_not_sql() {
        let db = Database::memory().unwrap();
        let conn = db.connection().unwrap();
        let odd_key = "it's \"odd\"; DROP TABLE activities; --";
        insert(&conn, "a", &json!({odd_key: "x", "k": "y"}));

        let all = ActivityFilter::default();

        let values = db.property_values(odd_key, &all, 100).unwrap();
        assert_eq!(value_counts(&values), [(json!("x"), 1)]);

        // Not a path either: `$` and `.` are only characters in a key.
        for key in ["$", "$.k", "k' OR '1'='1", "%"] {
            let values = db.property_values(key, &all, 100).unwrap();
            assert!(values.values.is_empty(), "{key}");
        }

        assert_eq!(db.activity_count(&all).unwrap(), 1);
    }

    #[test]
    fn test_migration_adds_content_hash() {
        let rows = [
            ("/data/a.gpx", json!({"activity_type": "cycling"})),
            ("upload:b.fit", json!({})),
            ("strava:1", json!({"n": 1})),
        ];
        let mut conn = database_at(HASH_VERSION, &rows);
        assert!(!columns(&conn).contains(&"content_hash".to_owned()));
        assert!(!has_hash_index(&conn));
        let before = dump(&conn);

        apply_schema(&mut conn).unwrap();
        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(columns(&conn).contains(&"content_hash".to_owned()));
        assert!(has_hash_index(&conn));

        // The rows are as they were, and have no hash: there's nothing
        // left to work one out from.
        assert_eq!(dump(&conn), before);
        let expected: Vec<_> = rows.iter().map(|(f, _)| (f.to_string(), None)).collect();
        assert_eq!(hashes(&conn), expected);

        // The index covers the column a lookup by hash goes through.
        let found: i64 = conn
            .query_row(
                "SELECT count(*) FROM activities INDEXED BY activities_content_hash \
                 WHERE content_hash = 'x'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(found, 0);

        // Starting up again changes nothing, and doesn't fail on the
        // column already being there.
        conn.execute(
            "UPDATE activities SET content_hash = 'v1:abc' WHERE file = 'strava:1'",
            [],
        )
        .unwrap();
        let migrated = hashes(&conn);
        apply_schema(&mut conn).unwrap();
        apply_schema(&mut conn).unwrap();
        assert_eq!(hashes(&conn), migrated);
        assert_eq!(dump(&conn), before);
        assert_eq!(version(&conn), MIGRATIONS.len());
    }

    #[test]
    fn test_content_hash_migration_from_oldest_version() {
        // Every migration in turn, from a database which has had none.
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO activities (file, properties) VALUES ('a', '{\"sport\": \"hiking\"}')",
            [],
        )
        .unwrap();
        assert_eq!(version(&conn), 0);

        apply_schema(&mut conn).unwrap();
        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(has_hash_index(&conn));
        assert_eq!(hashes(&conn), [("a".to_owned(), None)]);
        assert_eq!(properties(&conn, "a")["activity_type"], "hiking");
    }

    #[test]
    fn test_content_hash_migration_on_file_database() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");

        {
            let db = Database::new(&path).unwrap();
            let conn = db.connection().unwrap();
            for i in 0..100 {
                insert(&conn, &format!("file-{i}"), &json!({"n": i}));
            }
            downgrade(&conn, HASH_VERSION);
        }

        let db = Database::open(&path).unwrap();
        let conn = db.connection().unwrap();
        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(has_hash_index(&conn));
        assert_eq!(hashes(&conn).len(), 100);
        assert!(hashes(&conn).iter().all(|(_, hash)| hash.is_none()));
        drop(conn);
        drop(db);

        let db = Database::open(&path).unwrap();
        assert_eq!(version(&db.connection().unwrap()), MIGRATIONS.len());
    }

    #[test]
    fn test_migration_adds_track_signature() {
        let rows = [("/data/a.gpx", json!({})), ("strava:1", json!({"n": 1}))];
        let mut conn = database_at(SIGNATURE_VERSION, &rows);
        conn.execute("UPDATE activities SET content_hash = 'v1:abc'", [])
            .unwrap();
        assert!(columns(&conn).contains(&"content_hash".to_owned()));
        assert!(!columns(&conn).contains(&"track_signature".to_owned()));
        let before = (dump(&conn), hashes(&conn));

        apply_schema(&mut conn).unwrap();
        assert_eq!(version(&conn), SIGNATURE_VERSION + 1);
        assert_eq!(version(&conn), MIGRATIONS.len());
        assert!(columns(&conn).contains(&"track_signature".to_owned()));
        assert_eq!((dump(&conn), hashes(&conn)), before);

        let signatures = |conn: &rusqlite::Connection| -> i64 {
            conn.query_row(
                "SELECT count(track_signature) FROM activities \
                 INDEXED BY activities_track_signature \
                 WHERE track_signature >= x'00'",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(signatures(&conn), 0, "old rows have none");

        // Starting up again is a no-op.
        conn.execute(
            "UPDATE activities SET track_signature = x'0102' WHERE file = 'strava:1'",
            [],
        )
        .unwrap();
        apply_schema(&mut conn).unwrap();
        apply_schema(&mut conn).unwrap();
        assert_eq!(signatures(&conn), 1);
        assert_eq!((dump(&conn), hashes(&conn)), before);
        assert_eq!(version(&conn), MIGRATIONS.len());
    }

    #[test]
    fn test_near_duplicates_config_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("test.sqlite3");

        let db = Database::new(&path).unwrap();
        let mut config = db.load_config().unwrap();
        assert!(!config.near_duplicates, "off unless asked for");

        config.near_duplicates = true;
        db.save_config(&config).unwrap();
        drop(db);

        let db = Database::open(&path).unwrap();
        assert!(db.load_config().unwrap().near_duplicates);
    }

    #[test]
    fn test_unopenable_database_fails_without_waiting() {
        let dir = tempfile::tempdir().unwrap();

        let not_a_database = dir.path().join("garbage.sqlite3");
        std::fs::write(&not_a_database, vec![0xAB; 8192]).unwrap();

        let paths = [
            dir.path().join("missing").join("test.sqlite3"),
            dir.path().to_path_buf(),
            not_a_database,
        ];
        for path in paths {
            let started = std::time::Instant::now();
            assert!(Database::new(&path).is_err(), "{}", path.display());

            // The connection pool's own timeout is 30 seconds.
            let elapsed = started.elapsed();
            assert!(elapsed.as_secs() < 10, "{}: {elapsed:?}", path.display());
        }
    }

    #[test]
    fn test_unreadable_rows_are_errors() {
        // Each statement leaves a row that some reader can't make sense of.
        // That used to be a panic.
        let damage = [
            "UPDATE activities SET start_time = 'not a date'",
            "UPDATE activities SET start_time = 1600000000",
            "UPDATE activities SET title = x'fffe'",
            "UPDATE activities SET file = x'fffe'",
            "UPDATE activities SET properties = jsonb('[1, 2]')",
            "UPDATE activities SET properties = jsonb('\"text\"')",
            "UPDATE config SET key = x'fffe' WHERE key = 'trim_dist'",
        ];

        for sql in damage {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("test.sqlite3");
            let db = Database::new(&path).unwrap();

            let conn = db.connection().unwrap();
            insert(&conn, "a.gpx", &json!({"activity_type": "cycling"}));
            assert_eq!(
                db.activity_info(&ActivityFilter::default()).unwrap().len(),
                1
            );
            assert_eq!(conn.execute(sql, []).unwrap(), 1, "{sql}");

            let results = [
                db.activity_info(&ActivityFilter::default()).is_err(),
                db.count_properties().is_err(),
                db.load_config().is_err(),
            ];
            assert!(results.contains(&true), "{sql}: {results:?}");
        }
    }

    #[test]
    fn test_unusable_config_is_an_error() {
        let bad = [
            ("zoom_levels", "[]"),
            ("zoom_levels", "[2, 6, 40]"),
            ("zoom_levels", "[2, 6, 22]"),
            ("tile_extent", "0"),
            ("tile_extent", "65536"),
            ("tile_extent", "4294967295"),
        ];
        for (key, value) in bad {
            let mut conn = rusqlite::Connection::open_in_memory().unwrap();
            apply_schema(&mut conn).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO config (key, value) VALUES (?, ?)",
                params![key, value],
            )
            .unwrap();

            assert!(Config::load_from(&mut conn).is_err(), "{key} = {value}");
        }

        let good = [
            ("zoom_levels", "[16]"),
            ("zoom_levels", "[2, 6, 10, 14, 16, 18]"),
            ("tile_extent", "512"),
            ("tile_extent", "4096"),
        ];
        for (key, value) in good {
            let mut conn = rusqlite::Connection::open_in_memory().unwrap();
            apply_schema(&mut conn).unwrap();
            conn.execute(
                "INSERT OR REPLACE INTO config (key, value) VALUES (?, ?)",
                params![key, value],
            )
            .unwrap();

            assert!(Config::load_from(&mut conn).is_ok(), "{key} = {value}");
        }
    }
}
