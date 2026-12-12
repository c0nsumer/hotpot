#![no_main]
//! Requests to the read-only routes of the web server, against a small
//! database. Nothing may answer 500 (other than the known `$` filter keys).

use std::cell::RefCell;
use std::collections::HashMap;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use geo_types::{LineString, MultiLineString};
use hotpot::activity::{self, RawActivity};
use hotpot::db::{Config, Database};
use hotpot_fuzz::timed;
use libfuzzer_sys::fuzz_target;
use tower::ServiceExt;

fn router() -> Router {
    let db = Database::memory().unwrap();
    let config = Config::default();
    {
        let mut conn = db.connection().unwrap();
        for i in 0..4 {
            let x = 13.4 + i as f64 * 0.01;
            let line: Vec<(f64, f64)> = (0..50)
                .map(|j| (x + j as f64 * 0.0005, 52.5 + ((i * j) % 7) as f64 * 0.0004))
                .collect();
            let properties: HashMap<String, serde_json::Value> = serde_json::from_str(
                r#"{"activity_type":"ride","total_distance":12.5,"commute":true,"a b":"c"}"#,
            )
            .unwrap();
            let activity = RawActivity {
                title: Some(format!("a{i}")),
                start_time: time::OffsetDateTime::from_unix_timestamp(1_700_000_000 + i).ok(),
                tracks: MultiLineString::new(vec![LineString::from(line)]),
                properties,
                point_times: None,
            };
            activity::upsert(&mut conn, &format!("k{i}"), activity, &config).unwrap();
        }
    }
    hotpot::web::fuzzing::router(db)
}

thread_local! {
    static ROUTER: RefCell<Router> = RefCell::new(router());
    static RT: tokio::runtime::Runtime = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(1)
        .build()
        .unwrap();
}

const PREFIXES: [&str; 8] = [
    "",
    "/tile/",
    "/tile/10/550/335",
    "/api/activity-count?",
    "/api/property-values?",
    "/render?bounds=13.3,52.4,13.6,52.6&",
    "/render?width=64&height=64&",
    "/api/activities/inspect?",
];

fuzz_target!(|data: &[u8]| {
    let Some((pick, rest)) = data.split_first() else {
        return;
    };
    let Ok(rest) = std::str::from_utf8(rest) else {
        return;
    };
    let uri = format!("{}{}", PREFIXES[(*pick as usize) % PREFIXES.len()], rest);
    let Ok(request) = Request::builder().uri(&uri).body(Body::empty()) else {
        return;
    };

    let status = timed("http", data, Duration::from_millis(500), || {
        ROUTER.with_borrow(|router| {
            RT.with(|rt| {
                rt.block_on(async {
                    let response = router.clone().oneshot(request).await.unwrap();
                    let status = response.status();
                    let _ = axum::body::to_bytes(response.into_body(), usize::MAX).await;
                    status
                })
            })
        })
    });

    let known = uri.contains('$') || uri.contains("%24") || uri.contains('"') || uri.contains("%22");
    assert!(
        status != StatusCode::INTERNAL_SERVER_ERROR || known,
        "500 for {uri:?}"
    );
});
