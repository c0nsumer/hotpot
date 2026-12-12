#![no_main]
//! The read side, given a database it didn't write: config values as they'd
//! be loaded from a hand-edited `config` table, tile rows with arbitrary
//! positions, and arbitrary `coords` blobs. Then what the web server does with
//! it: a tile, a rendered view, and an inspect lookup.

use std::time::Duration;

use hotpot::db::{ActivityFilter, Database};
use hotpot::inspect;
use hotpot::raster;
use hotpot::tile::{LngLat, Tile, WebMercatorViewport, mercator_pixel_scale};
use hotpot_fuzz::{Bytes, timed};
use libfuzzer_sys::fuzz_target;
use rusqlite::params;

thread_local! {
    static DB: Database = Database::memory().unwrap();
}

fuzz_target!(|data: &[u8]| {
    let mut b = Bytes(data);

    DB.with(|db| {
        timed("raster", data, Duration::from_millis(250), || {
            // Config
            let pick = b.u8();
            let levels: Vec<u8> = if pick & 1 != 0 {
                (0..b.u8() % 6).map(|_| b.u8() % 32).collect()
            } else {
                vec![2, 6, 10, 14, 16]
            };
            let extent: u32 = match pick & 6 {
                0 => 2048,
                2 => 1 << (b.u8() % 32),
                _ => b.u32(),
            };
            let masks: Vec<String> = (0..(pick >> 6))
                .map(|_| {
                    let (lat, lng, radius) = (b.f64(), b.f64(), b.f64());
                    if lat.is_finite() && lng.is_finite() && radius.is_finite() {
                        format!(r#"{{"name":"m","lat":{lat:?},"lng":{lng:?},"radius":{radius:?}}}"#)
                    } else {
                        r#"{"name":"m","lat":52.5,"lng":13.4,"radius":1e300}"#.to_owned()
                    }
                })
                .collect();
            {
                let conn = db.connection().unwrap();
                conn.execute_batch(
                    "DELETE FROM activities; DELETE FROM activity_tiles; DELETE FROM config;",
                )
                .unwrap();
                let mut set = conn
                    .prepare_cached("INSERT INTO config (key, value) VALUES (?, ?)")
                    .unwrap();
                set.execute(params!["zoom_levels", format!("{levels:?}")]).unwrap();
                set.execute(params!["tile_extent", extent.to_string()]).unwrap();
                set.execute(params!["activity_masks", format!("[{}]", masks.join(","))])
                    .unwrap();
            }
            let Ok(config) = db.load_config() else {
                return;
            };

            // Tile rows
            {
                let conn = db.connection().unwrap();
                conn.execute(
                    "INSERT INTO activities (id, file, created_at) VALUES (1, 'k', '2026-01-01T00:00:00Z')",
                    [],
                )
                .unwrap();
                let mut insert = conn
                    .prepare_cached(
                        "INSERT INTO activity_tiles (activity_id, z, x, y, coords) VALUES (1, ?, ?, ?, ?)",
                    )
                    .unwrap();
                for _ in 0..(b.u8() % 4) {
                    let z = i64::from(match b.u8() {
                        n if n < 200 => config.zoom_levels[(n as usize) % config.zoom_levels.len()],
                        n => n,
                    });
                    let pos = |b: &mut Bytes| match b.u8() % 8 {
                        0 => i64::from(b.u32()),
                        1 => b.u64() as i64,
                        2 => (1i64 << z.min(40)) - 1,
                        _ => i64::from(b.u8()) % (1i64 << z.min(40)).max(1),
                    };
                    let (x, y) = (pos(&mut b), pos(&mut b));
                    let n = b.u8() as usize;
                    let coords = b.take(n);
                    insert.execute(params![z, x, y, coords]).unwrap();
                }
            }

            // Requests, with the checks the web handlers make first.
            let filter = ActivityFilter::new(None, None, None);
            for _ in 0..3 {
                let tile = Tile { z: b.u8() % 34, x: b.u32() >> (b.u8() % 32), y: b.u32() >> (b.u8() % 32) };
                let width = [256, 512, 1024][(b.u8() % 3) as usize];
                if config.source_level(tile.z).is_some() && tile.is_valid() {
                    if let Ok(Some(raster)) = raster::rasterize_tile(tile, width, &filter, db, &config) {
                        let _ = raster.is_empty();
                    }
                }
            }

            let (w, s, e, n) = (b.f64(), b.f64(), b.f64(), b.f64());
            if let Ok(viewport) = format!("{w},{s},{e},{n}").parse::<WebMercatorViewport>() {
                let (width, height) = (1 + u32::from(b.u16()) % 300, 1 + u32::from(b.u16()) % 300);
                let _ = raster::render_view(
                    viewport,
                    &raster::ORANGE.gradient,
                    width,
                    height,
                    &filter,
                    db,
                    &config,
                );
            }

            let (lng, lat, radius, zoom) = (b.f64(), b.f64(), b.f64(), b.u8() % 23);
            if lng.is_finite()
                && lat.is_finite()
                && let Some(center) = LngLat::new(lng, lat).xy()
            {
                let radius_px = radius * center.meter_scale() * mercator_pixel_scale(zoom, 256);
                if radius > 0.0 && radius.is_finite() && radius_px <= 64.0 {
                    if let Ok(found) = inspect::activities_at(db, &config, &filter, center, radius, zoom) {
                        let _ = serde_json::to_vec(&found);
                    }
                }
            }
        });
    });
});
