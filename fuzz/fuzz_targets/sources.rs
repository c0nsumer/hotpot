#![no_main]
//! What comes back from Strava, Garmin, and intervals.icu: the JSON payloads,
//! the polyline, the zip archive, and the file inside it.

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use geo_types::MultiLineString;
use hotpot::activity::RawActivity;
use hotpot::db::Config;
use hotpot_fuzz::{Bytes, Store, timed};
use libfuzzer_sys::fuzz_target;

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::new());
}

fuzz_target!(|data: &[u8]| {
    hotpot_fuzz::allow_caught_panics();
    let mut b = Bytes(data);
    let pick = b.u8();

    STORE.with_borrow_mut(|store| {
        store.tick();
        let config = Config::default();
        timed("sources", data, Duration::from_millis(250), || match pick % 4 {
            0 => {
                let _ = hotpot::strava::fuzzing::store_json(&store.db, &config, b.0);
                store.check(&config);
            }
            1 => {
                let Ok(text) = std::str::from_utf8(b.0) else {
                    return;
                };
                // As `strava::store_activity` decodes it.
                if let Ok(line) = polyline::decode_polyline(text, 5) {
                    let activity = RawActivity {
                        title: None,
                        start_time: None,
                        tracks: MultiLineString::from(line),
                        properties: HashMap::new(),
                        point_times: None,
                    };
                    store.store("strava:1", activity, &config);
                }
            }
            2 => {
                let n = b.u16() as usize;
                let list = b.take(n);
                let _ = hotpot::external::garmin::fuzzing::ingest(&store.db, &config, list, b.0);
                store.check(&config);
            }
            _ => {
                let n = b.u16() as usize;
                let list = b.take(n);
                let n = b.u16() as usize;
                let meta = b.take(n);
                let _ = hotpot::external::intervals_icu::fuzzing::ingest(
                    &store.db, &config, list, meta, b.0,
                );
                store.check(&config);
            }
        });
    });
});
