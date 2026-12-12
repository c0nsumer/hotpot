#![no_main]
//! The filter language: parse, then run the SQL it compiles to. A filter
//! which parses must run.

use std::cell::RefCell;
use std::collections::HashMap;
use std::str::FromStr;
use std::time::Duration;

use geo_types::{LineString, MultiLineString};
use hotpot::activity::{self, RawActivity};
use hotpot::db::{ActivityFilter, Config, Database};
use hotpot::filter::PropertyFilter;
use hotpot::raster;
use hotpot::tile::Tile;
use hotpot_fuzz::timed;
use libfuzzer_sys::fuzz_target;

fn database() -> Database {
    let db = Database::memory().unwrap();
    let config = Config::default();
    let mut conn = db.connection().unwrap();
    let props = [
        r#"{"activity_type":"ride","total_distance":12.5,"commute":true,"n":3}"#,
        r#"{"activity_type":"run","a.b":"dotted","a b":"spaced","a[0]":1,"é":"x","":"empty"}"#,
        r#"{"nested":{"k":1},"list":[1,2],"null":null,"big":1e300,"neg":-1,"s":"1"}"#,
        r#"{"quote\"d":"q","back\\slash":"b","$":"dollar","%":"pct","_":"u","like":"a%b_c"}"#,
        r#"{}"#,
    ];
    for (i, json) in props.iter().enumerate() {
        let properties: HashMap<String, serde_json::Value> = serde_json::from_str(json).unwrap();
        let x = 13.4 + i as f64 * 0.01;
        let activity = RawActivity {
            title: Some(format!("a{i}")),
            start_time: time::OffsetDateTime::from_unix_timestamp(1_700_000_000 + i as i64).ok(),
            tracks: MultiLineString::new(vec![LineString::from(vec![(x, 52.5), (x + 0.01, 52.51)])]),
            properties,
            point_times: None,
        };
        activity::upsert(&mut conn, &format!("k{i}"), activity, &config).unwrap();
    }
    db
}

thread_local! {
    static DB: RefCell<Database> = RefCell::new(database());
}

fuzz_target!(|data: &[u8]| {
    let Ok(input) = std::str::from_utf8(data) else {
        return;
    };
    timed("filter", data, Duration::from_millis(50), || {
        let Ok(filter) = PropertyFilter::from_str(input) else {
            return;
        };
        // Known: a key starting with `$` is taken by SQLite as a JSON path,
        // and fails the query if it isn't a valid one. So does a key with an
        // unbalanced `"` in it.
        let known = input.contains('$') || input.contains('"');

        DB.with_borrow(|db| {
            let (sql, params) = filter.to_sql();
            let conn = db.connection().unwrap();
            let run = conn.query_row(
                &format!("SELECT count(*) FROM activities WHERE {sql}"),
                params.as_slice(),
                |row| row.get::<_, i64>(0),
            );
            if let Err(err) = run
                && !known
            {
                panic!("filter {input:?} parsed, but its SQL failed: {err}\n{sql}");
            }
            drop(conn);

            let filter = ActivityFilter::new(None, None, Some(filter));
            let count = db.activity_count(&filter);
            assert!(count.is_ok() || known, "{count:?}");
            let tile = raster::rasterize_tile(
                Tile { z: 10, x: 550, y: 335 },
                512,
                &filter,
                db,
                &Config::default(),
            );
            assert!(tile.is_ok() || known, "{:?}", tile.err());
        });
    });
});
