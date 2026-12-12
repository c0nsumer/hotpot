#![no_main]
//! FIT files, read and stored as an upload is.
//!
//! The first byte picks how the rest is used: as a whole file, or as the data
//! section of a file whose header and trailing CRC are written here (so that a
//! mutation which changes the length still gives a well-formed file), once or
//! as two chained files, plain or gzipped.

use std::cell::RefCell;
use std::io::Cursor;
use std::time::Duration;

use hotpot::activity::{self, Compression, MediaType};
use hotpot::db::Config;
use hotpot_fuzz::{Store, gzip, timed};
use libfuzzer_sys::fuzz_target;

thread_local! {
    static STORE: RefCell<Store> = RefCell::new(Store::new());
}

fn wrap(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(body.len() + 16);
    out.extend_from_slice(&[14, 0x20, 0x54, 0x08]);
    out.extend_from_slice(&(body.len() as u32).to_le_bytes());
    out.extend_from_slice(b".FIT");
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(body);
    out.extend_from_slice(&[0, 0]);
    out
}

fuzz_target!(|data: &[u8]| {
    hotpot_fuzz::allow_caught_panics();
    let Some((mode, body)) = data.split_first() else {
        return;
    };

    let (file, comp) = match mode % 5 {
        0 => (body.to_vec(), Compression::None),
        1 => (wrap(body), Compression::None),
        2 => {
            let (a, b) = body.split_at(body.len() / 2);
            let mut file = wrap(a);
            file.extend(wrap(b));
            (file, Compression::None)
        }
        3 => (gzip(&wrap(body)), Compression::Gzip),
        _ => (body.to_vec(), Compression::Gzip),
    };
    let keep_virtual = mode & 0x80 != 0;

    STORE.with_borrow_mut(|store| {
        store.tick();
        let config = Config::default();
        timed("fit", data, Duration::from_millis(150), || {
            for (i, activity) in
                activity::read_all(Cursor::new(file), MediaType::Fit, comp, keep_virtual).enumerate()
            {
                if let Ok(Some(activity)) = activity {
                    store.store(&activity::track_key("fuzz", i), activity, &config);
                }
            }
        });
    });
});
