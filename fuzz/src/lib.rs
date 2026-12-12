//! Helpers shared by the fuzz targets.

use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hotpot::activity::{self, RawActivity};
use hotpot::db::{ActivityFilter, Config, Database};
use hotpot::raster;
use hotpot::tile::Tile;

/// Where slow inputs are kept. Set `HOTPOT_FUZZ_SLOW_DIR` to move it.
fn slow_dir(target: &str) -> PathBuf {
    let base = std::env::var("HOTPOT_FUZZ_SLOW_DIR").unwrap_or_else(|_| "slow".to_owned());
    PathBuf::from(base).join(target)
}

/// Run `f`, and keep the input if it took longer than `limit`. This doesn't
/// stop the fuzzer: a slow input is something to look at afterwards.
pub fn timed<T>(target: &str, data: &[u8], limit: Duration, f: impl FnOnce() -> T) -> T {
    let start = Instant::now();
    let out = f();
    let elapsed = start.elapsed();
    if elapsed > limit {
        let dir = slow_dir(target);
        let _ = std::fs::create_dir_all(&dir);
        // Bounded, so that one slow path can't fill the disk.
        let count = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        if count < 200 {
            let mut h = DefaultHasher::new();
            data.hash(&mut h);
            let name = format!("{:06}ms-{}b-{:016x}", elapsed.as_millis(), data.len(), h.finish());
            if let Ok(mut f) = std::fs::File::create(dir.join(name)) {
                let _ = f.write_all(data);
            }
        }
    }
    out
}

/// libfuzzer-sys aborts from its panic hook, which also fires for a panic that
/// the code under test catches and turns into an error (hotpot does that
/// around fitparser). Print the message instead. A panic which isn't caught
/// still aborts: libfuzzer-sys catches it around the target and aborts there.
pub fn allow_caught_panics() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        std::panic::set_hook(Box::new(|info| eprintln!("panic: {info}")));
    });
}

/// Bytes -> a little reader for hand-rolled structured inputs.
pub struct Bytes<'a>(pub &'a [u8]);

impl<'a> Bytes<'a> {
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
    pub fn u8(&mut self) -> u8 {
        match self.0.split_first() {
            Some((b, rest)) => {
                self.0 = rest;
                *b
            }
            None => 0,
        }
    }
    pub fn take(&mut self, n: usize) -> &'a [u8] {
        let n = n.min(self.0.len());
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        head
    }
    pub fn u16(&mut self) -> u16 {
        u16::from_le_bytes([self.u8(), self.u8()])
    }
    pub fn u32(&mut self) -> u32 {
        u32::from_le_bytes([self.u8(), self.u8(), self.u8(), self.u8()])
    }
    pub fn u64(&mut self) -> u64 {
        (self.u32() as u64) | ((self.u32() as u64) << 32)
    }
    /// A float which is often one of the awkward ones.
    pub fn f64(&mut self) -> f64 {
        const SPECIAL: [f64; 24] = [
            0.0,
            -0.0,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::MAX,
            f64::MIN,
            f64::MIN_POSITIVE,
            5e-324,
            180.0,
            -180.0,
            179.999999,
            -179.999999,
            90.0,
            -90.0,
            89.99999,
            -89.99999,
            85.0511287798066,
            -85.0511287798066,
            85.06,
            360.0,
            -360.0,
            1e-9,
            1e15,
        ];
        match self.u8() {
            0..=23 => SPECIAL[(self.u8() % 24) as usize],
            24..=47 => f64::from_bits(self.u64()),
            48..=120 => (self.u32() as i32) as f64 / 1e7,
            _ => (self.u16() as i16) as f64 / 100.0,
        }
    }
}

/// A database for one fuzz process, emptied before each input so that a
/// crash reproduces from its input alone.
pub struct Store {
    pub db: Database,
    runs: u64,
}

impl Default for Store {
    fn default() -> Self {
        Self::new()
    }
}

impl Store {
    pub fn new() -> Self {
        Store {
            db: Database::memory().expect("memory db"),
            runs: 0,
        }
    }

    /// Call once per input.
    pub fn tick(&mut self) {
        self.runs += 1;
        {
            let conn = self.db.connection().unwrap();
            conn.execute_batch(
                "DELETE FROM activities; DELETE FROM activity_tiles; \
                 DELETE FROM duplicate_activities;",
            )
            .unwrap();
        }
        if self.runs % 4096 == 0 {
            let conn = self.db.connection().unwrap();
            let ok: String = conn
                .query_row("PRAGMA integrity_check", [], |r| r.get(0))
                .unwrap();
            assert_eq!(ok, "ok", "integrity_check");
        }
    }

    /// Store an activity as an import does, then check what was stored and
    /// draw it.
    pub fn store(&self, key: &str, activity: RawActivity, config: &Config) {
        let mut conn = self.db.connection().unwrap();
        let stored = activity::upsert_unique(&mut conn, key, activity, config);
        if let Err(err) = stored {
            panic!("upsert_unique failed: {err:?}");
        }
        self.check(config);
    }

    pub fn check(&self, config: &Config) {
        let conn = self.db.connection().unwrap();

        let orphans: i64 = conn
            .query_row(
                "SELECT count(*) FROM activity_tiles \
                 WHERE activity_id NOT IN (SELECT id FROM activities)",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orphans, 0, "orphan tile rows");

        let mut tiles = vec![];
        {
            let mut stmt = conn
                .prepare("SELECT z, x, y, coords FROM activity_tiles ORDER BY rowid DESC LIMIT 64")
                .unwrap();
            let mut rows = stmt.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let z: i64 = row.get(0).unwrap();
                let x: i64 = row.get(1).unwrap();
                let y: i64 = row.get(2).unwrap();
                let coords: Vec<u8> = row.get(3).unwrap();

                assert!(config.zoom_levels.iter().any(|l| i64::from(*l) == z), "z {z}");
                assert!(x >= 0 && y >= 0 && x < (1 << z) && y < (1 << z), "tile {z}/{x}/{y}");
                assert!(coords.len() % 4 == 0 && coords.len() >= 8, "coords len {}", coords.len());
                for pt in hotpot::db::decode_line(&coords) {
                    assert!(
                        pt.x <= config.tile_extent && pt.y <= config.tile_extent,
                        "coord {pt:?} outside extent {}",
                        config.tile_extent
                    );
                }
                tiles.push(Tile { z: z as u8, x: x as u32, y: y as u32 });
            }
        }
        drop(conn);

        let filter = ActivityFilter::new(None, None, None);
        for tile in tiles.into_iter().take(3) {
            for width in [256u32, 512, 1024] {
                if width > config.tile_extent {
                    continue;
                }
                let raster = raster::rasterize_tile(tile, width, &filter, &self.db, config)
                    .unwrap_or_else(|err| panic!("rasterize {tile:?}: {err:?}"));
                assert!(raster.is_some(), "stored tile {tile:?} has no raster");
            }
            // And as part of a lower zoom tile.
            if tile.z > 0 {
                let parent = Tile { z: tile.z - 1, x: tile.x / 2, y: tile.y / 2 };
                let _ = raster::rasterize_tile(parent, 512.min(config.tile_extent), &filter, &self.db, config)
                    .unwrap_or_else(|err| panic!("rasterize {parent:?}: {err:?}"));
            }
        }
    }
}

pub fn gzip(data: &[u8]) -> Vec<u8> {
    let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    enc.write_all(data).unwrap();
    enc.finish().unwrap()
}
