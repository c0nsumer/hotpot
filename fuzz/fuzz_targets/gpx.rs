#![no_main]
//! GPX files, read and stored as an upload is.
//!
//! The first byte picks how the rest is read: as it is, as a gzip stream, or
//! gzipped here and read back, which must give what reading it plain gives.

use std::cell::RefCell;
use std::io::Cursor;
use std::time::Duration;

use hotpot::activity::{self, Compression, MediaType, RawActivity};
use hotpot::db::Config;
use hotpot_fuzz::{Store, gzip, timed};
use libfuzzer_sys::fuzz_target;

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::new());
}

fn read(file: Vec<u8>, comp: Compression, keep_virtual: bool) -> Vec<Result<Option<RawActivity>, String>> {
    activity::read_all(Cursor::new(file), MediaType::Gpx, comp, keep_virtual)
        .map(|a| a.map_err(|e| format!("{e:#}")))
        .collect()
}

fn describe(activities: &[Result<Option<RawActivity>, String>]) -> String {
    activities
        .iter()
        .map(|a| match a {
            Ok(Some(a)) => format!(
                "{:?} {:?} {:?} {:?} {:?}",
                a.title, a.start_time, a.tracks, a.point_times, {
                    let mut p: Vec<_> = a.properties.iter().collect();
                    p.sort_by(|a, b| a.0.cmp(b.0));
                    p
                }
            ),
            Ok(None) => "none".to_owned(),
            Err(e) => format!("err {e}"),
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fuzz_target!(|data: &[u8]| {
    let Some((mode, body)) = data.split_first() else {
        return;
    };
    let keep_virtual = mode & 0x80 != 0;

    STORE.with_borrow_mut(|store| {
        store.tick();
        let config = Config::default();
        timed("gpx", data, Duration::from_millis(150), || {
            let activities = match mode % 3 {
                0 => read(body.to_vec(), Compression::None, keep_virtual),
                1 => read(body.to_vec(), Compression::Gzip, keep_virtual),
                _ => {
                    let plain = read(body.to_vec(), Compression::None, keep_virtual);
                    let zipped = read(gzip(body), Compression::Gzip, keep_virtual);
                    assert_eq!(describe(&plain), describe(&zipped), "gzip changes the result");
                    plain
                }
            };

            for (i, activity) in activities.into_iter().enumerate() {
                if let Ok(Some(activity)) = activity {
                    store.store(&activity::track_key("fuzz", i), activity, &config);
                }
            }
        });
    });
});
