#![no_main]
//! Arbitrary tracks (finite or not, jumps, poles, antimeridian, repeats, empty
//! and one-point lines) clipped and stored under an arbitrary usable config,
//! then stored again under the same key and under another key.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use geo_types::{Coord, LineString, MultiLineString};
use hotpot::activity::RawActivity;
use hotpot::db::{ActivityMask, Config};
use hotpot_fuzz::{Bytes, Store, timed};
use libfuzzer_sys::fuzz_target;

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::new());
}

fn config(b: &mut Bytes) -> Config {
    let mut config = Config::default();
    let pick = b.u8();
    if pick & 1 != 0 {
        let n = 1 + b.u8() % 5;
        let mut levels: Vec<u8> = (0..n).map(|_| b.u8() % 21).collect();
        levels.sort();
        levels.dedup();
        config.zoom_levels = levels;
        config.tile_extent = 256 << (b.u8() % 8);
        // What `Config::validate` asks for.
        let max = *config.zoom_levels.iter().max().unwrap();
        while 1u32
            .checked_shl(max.into())
            .and_then(|t| t.checked_mul(config.tile_extent))
            .is_none()
        {
            config.tile_extent /= 2;
        }
    }
    if pick & 2 != 0 {
        config.trim_dist = b.f64();
    }
    if pick & 4 != 0 {
        config.near_duplicates = true;
    }
    if pick & 8 != 0 {
        for i in 0..(b.u8() % 3) {
            config.activity_mask.push(ActivityMask {
                name: format!("m{i}"),
                lat: b.f64(),
                lng: b.f64(),
                radius: b.f64(),
            });
        }
    }
    config
}

fn tracks(b: &mut Bytes) -> MultiLineString {
    let mut lines = vec![];
    let mut line: Vec<Coord> = vec![];
    let mut at = Coord { x: b.f64(), y: b.f64() };
    while !b.is_empty() {
        match b.u8() {
            // New line (possibly leaving an empty or one-point one behind)
            0..=7 => lines.push(LineString::new(std::mem::take(&mut line))),
            // Jump somewhere arbitrary
            8..=23 => {
                at = Coord { x: b.f64(), y: b.f64() };
                line.push(at);
            }
            // Repeat
            24..=31 => line.push(at),
            // Only one axis changes
            32..=39 => {
                at.x = b.f64();
                line.push(at);
            }
            40..=47 => {
                at.y = b.f64();
                line.push(at);
            }
            // A run of small steps in one direction
            48..=63 => {
                let (dx, dy) = (f64::from(b.u8() as i8) * 1e-5, f64::from(b.u8() as i8) * 1e-5);
                for _ in 0..b.u8() {
                    at.x += dx;
                    at.y += dy;
                    line.push(at);
                }
            }
            // A zigzag
            64..=71 => {
                let (dx, dy) = (f64::from(b.u8() as i8) * 1e-4, f64::from(b.u8() as i8) * 1e-6);
                for i in 0..b.u16() % 2048 {
                    at.x += if i % 2 == 0 { dx } else { -dx };
                    at.y += dy;
                    line.push(at);
                }
            }
            // A small step
            n => {
                at.x += f64::from(n as i8) * 1e-5;
                at.y += f64::from(b.u8() as i8) * 1e-5;
                line.push(at);
            }
        }
    }
    lines.push(LineString::new(line));
    MultiLineString::new(lines)
}

fuzz_target!(|data: &[u8]| {
    let mut b = Bytes(data);
    let config = config(&mut b);
    let times = match b.u8() % 4 {
        0 => None,
        _ => Some((b.u64() as i64, b.u64() as i64)),
    };
    let split = (b.u8() as usize * b.0.len()) / 255;
    let first = tracks(&mut Bytes(&b.0[..split]));
    let second = tracks(&mut Bytes(&b.0[split..]));

    let activity = |tracks: &MultiLineString| RawActivity {
        title: None,
        start_time: None,
        tracks: tracks.clone(),
        properties: HashMap::new(),
        point_times: times,
    };

    STORE.with_borrow_mut(|store| {
        store.tick();
        timed("clip", data, Duration::from_millis(150), || {
            store.store("a", activity(&first), &config);
            store.store("b", activity(&second), &config);
            // Replace, and store a copy: no tiles may be left behind.
            store.store("a", activity(&second), &config);
            store.store("c", activity(&first), &config);
        });
    });
});
