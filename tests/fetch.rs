//! End-to-end tests of `hotpot fetch` and `POST /fetch/{source}`, with the
//! hotpot binary talking to mocks of the Garmin and intervals.icu APIs on
//! 127.0.0.1.

mod support;

use std::path::Path;
use std::process::Output;
use std::time::Duration;

use serde_json::{Value, json};
use support::*;
use tempfile::tempdir;

const GARMIN_KEY: &str = "fake-garmin-key-1234";
const GARMIN_JWT: &str = "fake-garmin-jwt-5678";
const ICU_KEY: &str = "fake-icu-key-9abc";

const TOKEN_PATH: &str = "/personalapitoken-service/personal-api/personal-api-key/token";
const LIST_PATH: &str = "/activitylist-service/activities/search/activities";
const DOWNLOAD_PATH: &str = "/download-service/files/activity/";

fn assert_no_secrets(text: &str, what: &str) {
    for secret in [
        GARMIN_KEY,
        GARMIN_JWT,
        ICU_KEY,
        "ZmFrZS1pY3U",
        "QVBJX0tFWTpmYWtl",
    ] {
        assert!(!text.contains(secret), "{what} contains {secret}:\n{text}");
    }
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// One entry of Garmin's activity list.
fn garmin_activity(id: u64, type_key: &str) -> Value {
    json!({
        "activityId": id,
        "activityName": format!("Garmin {id}"),
        "activityType": { "typeId": 2, "typeKey": type_key, "parentTypeId": 17 },
        "eventType": { "typeId": 9, "typeKey": "uncategorized" },
        "distance": 3856.78,
        "duration": 830.1,
        "startLatitude": 47.0,
        "startLongitude": 8.5,
        "ownerId": 1,
        "ownerDisplayName": "athlete",
        "calories": 94.0,
        "beginTimestamp": 1772359200000u64 + id * 86_400_000,
        "manufacturer": "GARMIN",
    })
}

/// The file Garmin has for an activity: a short track whose place and time
/// depend on the id, so that no two are the same.
fn track_for(id: u64) -> String {
    gpx(
        10.0 + (id % 600) as f64 * 0.1,
        8.5,
        6,
        &format!("2026-03-{:02}T{:02}:00:00Z", 1 + id % 28, id / 28 % 24),
    )
}

struct Garmin {
    /// The whole activity list. The mock pages through it.
    activities: Vec<Value>,
    /// What the download endpoint answers. `None` is the zipped track.
    download: Box<dyn Fn(u64) -> Option<Reply> + Send + Sync>,
}

fn garmin_mock(garmin: Garmin) -> Mock {
    Mock::start(move |req| {
        if req.path() == TOKEN_PATH {
            return if req.method == "POST"
                && req.header("authorization") == Some(&format!("ApiKey {GARMIN_KEY}"))
            {
                Reply::status(200, &format!("{GARMIN_JWT}\n"))
            } else {
                Reply::status(401, "bad key")
            };
        }

        if req.header("authorization") != Some(&format!("Bearer {GARMIN_JWT}")) {
            return Reply::status(401, "bad token");
        }

        if req.path() == LIST_PATH {
            let start: usize = req.query("start").unwrap().parse().unwrap();
            let limit: usize = req.query("limit").unwrap().parse().unwrap();
            let page: Vec<&Value> = garmin.activities.iter().skip(start).take(limit).collect();
            return Reply::json(json!(page));
        }

        if let Some(id) = req.path().strip_prefix(DOWNLOAD_PATH) {
            let id: u64 = id.parse().unwrap();
            return (garmin.download)(id).unwrap_or_else(|| {
                Reply::bytes(zip_of(
                    &format!("{id}_ACTIVITY.gpx"),
                    track_for(id).as_bytes(),
                ))
            });
        }

        Reply::status(404, "not mocked")
    })
}

fn fetch_garmin(db: &Path, mock: &Mock, args: &[&str]) -> (Output, bool) {
    let url = mock.url();
    let mut cmd = hotpot(
        db,
        &[("GARMIN_API_KEY", GARMIN_KEY), ("HOTPOT_GARMIN_URL", &url)],
    );
    cmd.arg("fetch").args(args).arg("garmin");
    run(cmd, Duration::from_secs(120))
}

fn fetch_icu(db: &Path, mock: &Mock, args: &[&str]) -> (Output, bool) {
    let url = format!("{}/api/v1", mock.url());
    let mut cmd = hotpot(
        db,
        &[
            ("INTERVALS_ICU_API_KEY", ICU_KEY),
            ("HOTPOT_INTERVALS_ICU_URL", &url),
        ],
    );
    cmd.arg("fetch").args(args).arg("intervals-icu");
    run(cmd, Duration::from_secs(120))
}

struct Icu {
    /// `(list entry, metadata)` for each activity.
    activities: Vec<(Value, Value)>,
    /// What the file endpoint answers. `None` is the track as a GPX file.
    file: Box<dyn Fn(&str) -> Option<Reply> + Send + Sync>,
}

/// An activity as intervals.icu lists it, and its metadata. `n` picks the
/// track, as for [`track_for`].
fn icu_activity(id: &str, kind: &str) -> (Value, Value) {
    (
        json!({ "id": id, "source": "UPLOAD", "strava_id": null, "external_id": null }),
        json!({
            "id": id,
            "name": format!("Icu {id}"),
            "type": kind,
            "start_date": "2026-03-01T10:00:00Z",
            "distance": 3055.5,
            "trainer": false,
            "icu_ftp": 275,
        }),
    )
}

fn icu_track_number(id: &str) -> u64 {
    id.trim_start_matches(|c: char| !c.is_ascii_digit())
        .parse()
        .unwrap_or(0)
}

fn icu_mock(icu: Icu) -> Mock {
    Mock::start(move |req| {
        // "API_KEY:fake-icu-key-9abc"
        if req.header("authorization") != Some("Basic QVBJX0tFWTpmYWtlLWljdS1rZXktOWFiYw==") {
            return Reply::status(401, "bad key");
        }
        let Some(path) = req.path().strip_prefix("/api/v1") else {
            return Reply::status(404, "not mocked");
        };

        if path == "/athlete/0/activities" {
            let list: Vec<&Value> = icu.activities.iter().map(|(entry, _)| entry).collect();
            return Reply::json(json!(list));
        }

        if let Some(rest) = path.strip_prefix("/activity/") {
            let (id, is_file) = match rest.strip_suffix("/file") {
                Some(id) => (id, true),
                None => (rest, false),
            };
            let Some((_, meta)) = icu.activities.iter().find(|(entry, _)| entry["id"] == id) else {
                return Reply::status(404, "no such activity");
            };
            if !is_file {
                return Reply::json(meta);
            }
            return (icu.file)(id).unwrap_or_else(|| {
                Reply::bytes(track_for(icu_track_number(id)).into_bytes()).with_header(
                    "Content-Disposition",
                    &format!("attachment; filename=\"{id}.gpx\""),
                )
            });
        }

        Reply::status(404, "not mocked")
    })
}

fn stdout(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

/// The paths of the requests a mock got from `from` on, less the ones for a
/// token.
fn targets(mock: &Mock, from: usize) -> Vec<String> {
    mock.requests()[from..]
        .iter()
        .filter(|r| r.path() != TOKEN_PATH)
        .map(|r| r.target.clone())
        .collect()
}

fn downloads(mock: &Mock) -> Vec<String> {
    mock.requests()
        .iter()
        .filter_map(|r| r.path().strip_prefix(DOWNLOAD_PATH).map(str::to_string))
        .collect()
}

/// The date `days` days ago, as the services are asked for it.
fn days_ago(days: i64) -> String {
    let date = time::OffsetDateTime::now_utc().date() - time::Duration::days(days);
    format!(
        "{:04}-{:02}-{:02}",
        date.year(),
        date.month() as u8,
        date.day()
    )
}

fn integrity_check(db: &Path) {
    let conn = rusqlite::Connection::open(db).unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}

#[test]
fn garmin_fetch_pages_through_the_window() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    // Three pages. Three of the activities have no track to download.
    let mut activities: Vec<Value> = (1..=203).map(|id| garmin_activity(id, "cycling")).collect();
    activities[10] = garmin_activity(11, "virtual_ride");
    activities[11] = garmin_activity(12, "indoor_cycling");
    activities[12]
        .as_object_mut()
        .unwrap()
        .remove("startLatitude");
    let mock = garmin_mock(Garmin {
        activities,
        download: Box::new(|_| None),
    });

    let (out, _) = fetch_garmin(&db, &mock, &[]);
    assert!(out.status.success(), "{}", text(&out));
    assert_eq!(stdout(&out), "Fetched 200 new activities from Garmin");
    assert_no_secrets(&text(&out), "the output");

    let window = days_ago(30);
    let lists: Vec<String> = targets(&mock, 0)
        .into_iter()
        .filter(|t| t.starts_with(LIST_PATH))
        .collect();
    assert_eq!(
        lists,
        [0, 100, 200]
            .map(|start| format!("{LIST_PATH}?startDate={window}&start={start}&limit=100"))
    );

    let stored = stored_files(&db);
    assert_eq!(stored.len(), 200);
    assert_eq!(downloads(&mock).len(), 200);
    for skipped in ["garmin:11", "garmin:12", "garmin:13"] {
        assert!(!stored.contains(&skipped.to_string()));
    }

    // The list entry's name, time, and type are stored with the track.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let (title, start, props): (String, String, String) = conn
        .query_row(
            "SELECT title, start_time, json(properties) FROM activities WHERE file = 'garmin:1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap();
    assert_eq!(title, "Garmin 1");
    assert!(start.starts_with("2026-03-02"), "{start}");
    let props: Value = serde_json::from_str(&props).unwrap();
    assert_eq!(props["activity_type"], "cycling");
    assert_eq!(props["manufacturer"], "GARMIN");
    assert!(props.get("ownerDisplayName").is_none());

    // A second run finds everything already there, and downloads nothing.
    let before = mock.requests().len();
    let (out, _) = fetch_garmin(&db, &mock, &["--lookback", "7"]);
    assert_eq!(stdout(&out), "Fetched 0 new activities from Garmin");
    let window = days_ago(7);
    assert_eq!(
        targets(&mock, before),
        [0, 100, 200]
            .map(|start| format!("{LIST_PATH}?startDate={window}&start={start}&limit=100"))
    );

    // The window never starts before the configured cutoff.
    let cutoff = days_ago(3);
    conn.execute(
        "INSERT OR REPLACE INTO config (key, value) VALUES ('fetch_cutoff', ?)",
        [&cutoff],
    )
    .unwrap();
    let before = mock.requests().len();
    fetch_garmin(&db, &mock, &["--lookback", "3650"]);
    assert_eq!(mock.requests()[before + 1].query("startDate"), Some(cutoff));

    integrity_check(&db);
}

#[test]
fn fetch_lookback_option_is_checked() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    let mock = garmin_mock(Garmin {
        activities: vec![],
        download: Box::new(|_| None),
    });

    for lookback in ["0", "3651", "-1", "4294967295", "many"] {
        let (out, _) = fetch_garmin(&db, &mock, &["--lookback", lookback]);
        assert_eq!(out.status.code(), Some(2), "--lookback {lookback}");
    }
    assert_eq!(mock.requests().len(), 0);
}

/// The same activity reaches hotpot from two services. It's stored once,
/// whichever service is asked first.
#[test]
fn activity_from_two_sources_is_stored_once() {
    let dir = tempdir().unwrap();

    let icu = || {
        // i1 says it came from Garmin's activity 1. i2 is the same recording
        // as Garmin's activity 2, with nothing to say so. i3 is only here.
        let mut from_garmin = icu_activity("i1", "Ride");
        for part in [&mut from_garmin.0, &mut from_garmin.1] {
            part["source"] = json!("GARMIN_CONNECT");
            part["external_id"] = json!("1");
        }
        let mut other = icu_activity("i300", "Run");
        other.1["start_date"] = json!("2026-03-21T10:00:00Z");
        // Activities synced from Strava can't be downloaded, and virtual
        // ones aren't wanted.
        let mut from_strava = icu_activity("i50", "Ride");
        from_strava.0["source"] = json!("STRAVA");
        let mut on_trainer = icu_activity("i61", "Ride");
        on_trainer.1["trainer"] = json!(true);

        icu_mock(Icu {
            activities: vec![
                from_garmin,
                icu_activity("i2", "Ride"),
                other,
                from_strava,
                icu_activity("i60", "VirtualRide"),
                on_trainer,
            ],
            file: Box::new(|_| None),
        })
    };
    let garmin = || {
        garmin_mock(Garmin {
            activities: (1..=4).map(|id| garmin_activity(id, "cycling")).collect(),
            download: Box::new(|_| None),
        })
    };
    let dup = |a: &str, b: &str| (a.to_string(), b.to_string());

    // intervals.icu first.
    let db = dir.path().join("icu_first.sqlite3");
    let (icu_mock, garmin_mock) = (icu(), garmin());

    let (out, _) = fetch_icu(&db, &icu_mock, &[]);
    assert_eq!(stdout(&out), "Fetched 3 new activities from intervals.icu");
    assert_eq!(
        stored_files(&db),
        ["intervals_icu:i1", "intervals_icu:i2", "intervals_icu:i300"]
    );
    let asked: Vec<String> = targets(&icu_mock, 0);
    assert_eq!(
        asked[0],
        format!(
            "/api/v1/athlete/0/activities?oldest={}&fields=id%2Cstrava_id%2Csource%2Cexternal_id",
            days_ago(30)
        )
    );
    assert!(!asked.iter().any(|t| t.contains("i50")), "{asked:?}");
    assert!(
        !asked
            .iter()
            .any(|t| t.contains("i60/file") || t.contains("i61/file"))
    );
    assert_no_secrets(&text(&out), "the output");

    let (out, _) = fetch_garmin(&db, &garmin_mock, &[]);
    assert_eq!(stdout(&out), "Fetched 2 new activities from Garmin");
    assert_eq!(
        stored_files(&db),
        [
            "intervals_icu:i1",
            "intervals_icu:i2",
            "intervals_icu:i300",
            "garmin:3",
            "garmin:4"
        ]
    );
    // Activity 1 is known by its id, and isn't even downloaded. Activity 2
    // is known by its content, once it has been.
    assert_eq!(downloads(&garmin_mock), ["2", "3", "4"]);
    assert_eq!(duplicate_files(&db), [dup("garmin:2", "intervals_icu:i2")]);

    // From then on a duplicate isn't downloaded again.
    let (out, _) = fetch_garmin(&db, &garmin_mock, &[]);
    assert_eq!(stdout(&out), "Fetched 0 new activities from Garmin");
    assert_eq!(downloads(&garmin_mock).len(), 3);
    let before = icu_mock.requests().len();
    let (out, _) = fetch_icu(&db, &icu_mock, &[]);
    assert_eq!(stdout(&out), "Fetched 0 new activities from intervals.icu");
    assert!(
        !targets(&icu_mock, before)
            .iter()
            .any(|t| t.ends_with("/file"))
    );

    // Garmin first.
    let db = dir.path().join("garmin_first.sqlite3");
    let (icu_mock, garmin_mock) = (icu(), garmin());

    let (out, _) = fetch_garmin(&db, &garmin_mock, &[]);
    assert_eq!(stdout(&out), "Fetched 4 new activities from Garmin");
    let (out, _) = fetch_icu(&db, &icu_mock, &[]);
    assert_eq!(stdout(&out), "Fetched 1 new activities from intervals.icu");
    assert_eq!(
        stored_files(&db),
        [
            "garmin:1",
            "garmin:2",
            "garmin:3",
            "garmin:4",
            "intervals_icu:i300"
        ]
    );
    assert_eq!(duplicate_files(&db), [dup("intervals_icu:i2", "garmin:2")]);
    let asked = targets(&icu_mock, 0);
    assert!(
        !asked.iter().any(|t| t.contains("/activity/i1")),
        "{asked:?}"
    );
}

#[test]
fn fetch_without_credentials_fails() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    for (source, variable) in [
        ("garmin", "GARMIN_API_KEY"),
        ("intervals-icu", "INTERVALS_ICU_API_KEY"),
    ] {
        for env in [&[][..], &[(variable, "")]] {
            let mut cmd = hotpot(&db, env);
            cmd.args(["fetch", source]);
            let (out, _) = run(cmd, Duration::from_secs(60));
            assert_eq!(out.status.code(), Some(1));
            assert!(
                text(&out).contains(&format!("{variable} environment variable is not set")),
                "{}",
                text(&out)
            );
        }
    }

    // A key the service refuses.
    let mock = Mock::start(|_| Reply::status(401, "who are you?"));
    let (out, _) = fetch_garmin(&db, &mock, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).contains("did your key expire?"),
        "{}",
        text(&out)
    );
    assert_no_secrets(&text(&out), "the output");
    assert_eq!(mock.requests().len(), 1);

    let (out, _) = fetch_icu(&db, &mock, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("401 Unauthorized"), "{}", text(&out));
    assert_no_secrets(&text(&out), "the output");
}

/// A listing which can't be had is an error, and leaves what's stored alone.
#[test]
fn failed_listing_is_an_error() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let good = garmin_mock(Garmin {
        activities: (1..=3).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(|_| None),
    });
    let (out, _) = fetch_garmin(&db, &good, &[]);
    assert_eq!(stdout(&out), "Fetched 3 new activities from Garmin");

    let page = |n: u64| -> Vec<Value> {
        (1..=n)
            .map(|id| garmin_activity(100 + id, "cycling"))
            .collect()
    };
    let cases: Vec<(&str, Box<dyn Fn(&Req) -> Reply + Send + Sync>)> = vec![
        ("403", Box::new(|_| Reply::status(403, "Forbidden"))),
        (
            "429",
            Box::new(|_| {
                Reply::status(429, "Too Many Requests").with_header("Retry-After", "3600")
            }),
        ),
        ("500", Box::new(|_| Reply::status(500, "<html>oops</html>"))),
        ("invalid JSON", Box::new(|_| Reply::json("[{"))),
        (
            "not a list",
            Box::new(|_| Reply::json(r#"{"error":"nope"}"#)),
        ),
        (
            "HTML",
            Box::new(|_| Reply::status(200, "<html>log in</html>")),
        ),
        ("empty", Box::new(|_| Reply::status(200, ""))),
        (
            "truncated",
            Box::new(|_| {
                Reply::Raw(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 4000\r\n\r\n[{\"activityId\": 1".to_vec(),
                )
            }),
        ),
        ("closed", Box::new(|_| Reply::Raw(Vec::new()))),
        // The second page fails, after a good first one.
        (
            "second page",
            Box::new(move |req| {
                if req.query("start").as_deref() == Some("0") {
                    Reply::json(json!(page(100)))
                } else {
                    Reply::status(500, "oops")
                }
            }),
        ),
    ];

    for (name, list) in cases {
        let mock = Mock::start(move |req| match req.path() {
            TOKEN_PATH => Reply::status(200, GARMIN_JWT),
            LIST_PATH => list(req),
            _ => Reply::status(404, "not mocked"),
        });

        let (out, finished) = fetch_garmin(&db, &mock, &[]);
        assert!(finished, "{name}");
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
        assert_eq!(stdout(&out), "", "{name}");
        assert!(!text(&out).contains("panicked"), "{name}: {}", text(&out));
        assert_no_secrets(&text(&out), name);
        assert_eq!(downloads(&mock).len(), 0, "{name}");

        // intervals.icu's listing, answered the same way.
        if name != "second page" {
            let (out, finished) = fetch_icu(&db, &mock, &[]);
            assert!(finished, "{name}");
            assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
            assert_no_secrets(&text(&out), name);
        }
    }

    assert_eq!(stored_files(&db), ["garmin:1", "garmin:2", "garmin:3"]);
    integrity_check(&db);

    // And the next good run works as ever.
    let (out, _) = fetch_garmin(&db, &good, &[]);
    assert_eq!(stdout(&out), "Fetched 0 new activities from Garmin");
}

/// Odd values in Garmin's list don't keep an activity from being stored.
#[test]
fn garmin_absurd_list_values() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let mut activities: Vec<Value> = (1..=6).map(|id| garmin_activity(id, "cycling")).collect();
    activities[0]["beginTimestamp"] = json!(i64::MAX);
    activities[1]["beginTimestamp"] = json!(i64::MIN);
    activities[2]["beginTimestamp"] = Value::Null;
    activities[3]["activityName"] = Value::Null;
    activities[4]["startLatitude"] = json!(1e300);
    activities[5]["activityType"] = Value::Null;
    let mock = garmin_mock(Garmin {
        activities,
        download: Box::new(|_| None),
    });

    let (out, _) = fetch_garmin(&db, &mock, &[]);
    assert_eq!(
        stdout(&out),
        "Fetched 6 new activities from Garmin",
        "{}",
        text(&out)
    );

    // Without a usable time in the list, the time is the file's.
    let conn = rusqlite::Connection::open(&db).unwrap();
    let start: String = conn
        .query_row(
            "SELECT start_time FROM activities WHERE file = 'garmin:1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(start.starts_with("2026-03-02 00:00:00"), "{start}");
}

#[test]
fn fetch_endpoint_needs_the_flag_the_source_and_the_token() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let garmin = garmin_mock(Garmin {
        activities: (1..=3).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(|_| None),
    });
    let icu = icu_mock(Icu {
        activities: vec![icu_activity("i300", "Run")],
        file: Box::new(|_| None),
    });
    let garmin_url = garmin.url();
    let icu_url = format!("{}/api/v1", icu.url());
    let garmin_env = [
        ("GARMIN_API_KEY", GARMIN_KEY),
        ("HOTPOT_GARMIN_URL", garmin_url.as_str()),
    ];

    // Without `--fetch` there's no such route.
    let server = Server::start(&db, &["serve"], &garmin_env).unwrap();
    assert_eq!(server.post("/fetch/garmin", &[], "").status, 404);
    drop(server);

    // With it, and no upload token set, anyone may ask.
    let server = Server::start(&db, &["serve", "--fetch"], &garmin_env).unwrap();
    assert_eq!(server.get("/fetch/garmin").status, 405);
    for source in [
        "strava",
        "nowhere",
        "intervals.icu",
        "intervals-icu",
        "..%2Fupload",
    ] {
        let res = server.post(&format!("/fetch/{source}"), &[], "");
        assert_eq!(res.status, 404, "{source}");
    }
    for lookback in ["abc", "-1", "4294967296", "1.5"] {
        let res = server.post(&format!("/fetch/garmin?lookback={lookback}"), &[], "");
        assert_eq!(res.status, 400, "{lookback}");
    }
    assert_eq!(garmin.requests().len(), 0);

    let res = server.post("/fetch/garmin?lookback=5", &[], "");
    assert_eq!(
        (res.status, res.text().as_str()),
        (200, "ingested 3 activities")
    );
    assert_eq!(garmin.requests()[1].query("startDate"), Some(days_ago(5)));
    let res = server.post("/fetch/garmin", &[], "");
    assert_eq!(
        (res.status, res.text().as_str()),
        (200, "ingested 0 activities")
    );
    assert_eq!(server.get("/api/activity-count").text(), "3");
    assert_no_secrets(&server.log(), "the log");
    drop(server);

    // With an upload token set, only its holder may.
    let server = Server::start(
        &db,
        &["serve", "--fetch"],
        &[
            ("GARMIN_API_KEY", GARMIN_KEY),
            ("HOTPOT_GARMIN_URL", &garmin_url),
            ("INTERVALS_ICU_API_KEY", ICU_KEY),
            ("HOTPOT_INTERVALS_ICU_URL", &icu_url),
            ("HOTPOT_UPLOAD_TOKEN", "fake-upload-token"),
        ],
    )
    .unwrap();
    let before = garmin.requests().len();
    for (authorization, status) in [
        (None, 401),
        (Some("Bearer wrong"), 401),
        (Some("Bearer fake-upload-token-and-more"), 401),
        (Some("Bearer fake-upload-toke"), 401),
        (Some("Bearer "), 400),
        (Some("Basic ZmFrZS11cGxvYWQtdG9rZW4="), 400),
        (Some("fake-upload-token"), 400),
    ] {
        let headers: Vec<(&str, &str)> = authorization
            .map(|a| ("Authorization", a))
            .into_iter()
            .collect();
        for source in ["garmin", "intervals.icu", "nowhere"] {
            let res = server.post(&format!("/fetch/{source}"), &headers, "");
            assert_eq!(res.status, status, "{authorization:?}");
            assert!(!res.text().contains("fake-upload-token"));
        }
    }
    assert_eq!(garmin.requests().len(), before);
    assert_eq!(icu.requests().len(), 0);

    let token = [("Authorization", "Bearer fake-upload-token")];
    let res = server.post("/fetch/garmin", &token, "");
    assert_eq!(
        (res.status, res.text().as_str()),
        (200, "ingested 0 activities")
    );
    let res = server.post("/fetch/intervals.icu", &token, "");
    assert_eq!(
        (res.status, res.text().as_str()),
        (200, "ingested 1 activities")
    );
    assert_eq!(server.post("/fetch/nowhere", &token, "").status, 404);

    let log = server.log();
    assert!(!log.contains("fake-upload-token"), "{log}");
    assert_no_secrets(&log, "the log");
    drop(server);

    // A source without its key is as good as unknown.
    let server = Server::start(&db, &["serve", "--fetch"], &[]).unwrap();
    for source in ["garmin", "intervals.icu"] {
        let res = server.post(&format!("/fetch/{source}"), &[], "");
        assert_eq!(res.status, 404);
        assert_eq!(
            res.text(),
            format!("unknown or unconfigured source: {source}")
        );
    }
}

/// When a service fails, the endpoint says so, and no more than that.
#[test]
fn fetch_endpoint_reports_a_failed_fetch() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let mock = Mock::start(|_| Reply::status(500, "the service's own words"));
    let url = mock.url();
    let mut server = Server::start(
        &db,
        &["serve", "--fetch"],
        &[
            ("GARMIN_API_KEY", GARMIN_KEY),
            ("HOTPOT_GARMIN_URL", &url),
            ("INTERVALS_ICU_API_KEY", ICU_KEY),
            ("HOTPOT_INTERVALS_ICU_URL", &url),
        ],
    )
    .unwrap();

    for source in ["garmin", "intervals.icu"] {
        let res = server.post(&format!("/fetch/{source}"), &[], "");
        assert_eq!((res.status, res.text().as_str()), (500, "fetch failed"));
    }
    assert!(server.is_running());
    assert_no_secrets(&server.log(), "the log");
}

/// A service which accepts a request and then says nothing doesn't hold a
/// fetch forever.
#[test]
fn silent_service_times_out() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    let timeout = ("HOTPOT_HTTP_TIMEOUT", "1");
    let run_fetch = |env: &[(&str, &str)], source: &str| {
        let mut cmd = hotpot(&db, env);
        cmd.args(["fetch", source]);
        run(cmd, Duration::from_secs(30))
    };

    // Garmin: the token, the list, and one of the downloads.
    for silent in [TOKEN_PATH, LIST_PATH] {
        let mock = Mock::start(move |req| {
            if req.path() == silent {
                Reply::Hang
            } else {
                Reply::status(200, GARMIN_JWT)
            }
        });
        let url = mock.url();
        let env = [
            ("GARMIN_API_KEY", GARMIN_KEY),
            ("HOTPOT_GARMIN_URL", url.as_str()),
            timeout,
        ];

        let (out, finished) = run_fetch(&env, "garmin");
        assert!(finished, "{silent}: {}", text(&out));
        assert_eq!(out.status.code(), Some(1), "{silent}");
        assert_eq!(mock.requests().last().unwrap().path(), silent);
    }

    let garmin = garmin_mock(Garmin {
        activities: (1..=3).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(|id| (id == 2).then_some(Reply::Hang)),
    });
    let url = garmin.url();
    let env = [
        ("GARMIN_API_KEY", GARMIN_KEY),
        ("HOTPOT_GARMIN_URL", url.as_str()),
        timeout,
    ];
    let (out, finished) = run_fetch(&env, "garmin");
    assert!(finished, "{}", text(&out));
    assert_eq!(stored_files(&db), ["garmin:1", "garmin:3"]);

    // intervals.icu: the list, and one of the files.
    let silent = Mock::start(|_| Reply::Hang);
    let url = silent.url();
    let env = [
        ("INTERVALS_ICU_API_KEY", ICU_KEY),
        ("HOTPOT_INTERVALS_ICU_URL", url.as_str()),
        timeout,
    ];
    let (out, finished) = run_fetch(&env, "intervals-icu");
    assert!(finished, "{}", text(&out));
    assert_eq!(out.status.code(), Some(1));

    let icu = icu_mock(Icu {
        activities: vec![icu_activity("i301", "Run"), icu_activity("i302", "Run")],
        file: Box::new(|id| (id == "i301").then_some(Reply::Hang)),
    });
    let url = format!("{}/api/v1", icu.url());
    let env = [
        ("INTERVALS_ICU_API_KEY", ICU_KEY),
        ("HOTPOT_INTERVALS_ICU_URL", url.as_str()),
        timeout,
    ];
    let (out, finished) = run_fetch(&env, "intervals-icu");
    assert!(finished, "{}", text(&out));
    assert_eq!(
        stored_files(&db),
        ["garmin:1", "garmin:3", "intervals_icu:i302"]
    );
}

/// Responses of no reasonable size are given up on, rather than read into
/// memory whole.
#[test]
fn oversized_responses_are_refused() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    const SENT: u64 = 400 * 1024 * 1024;

    // Garmin's token and list.
    for endless in [TOKEN_PATH, LIST_PATH] {
        let mock = Mock::start(move |req| {
            if req.path() == endless {
                Reply::Stream(SENT)
            } else {
                Reply::status(200, GARMIN_JWT)
            }
        });
        let (out, finished) = fetch_garmin(&db, &mock, &[]);
        assert!(finished);
        assert_eq!(out.status.code(), Some(1), "{endless}");
        assert!(
            text(&out).contains("response body is larger than"),
            "{endless}: {}",
            text(&out)
        );
    }

    // A download with no end, and a small archive holding a file of 65MB.
    let bomb = zip_of("3_ACTIVITY.gpx", &vec![b' '; 65 * 1024 * 1024]);
    assert!(bomb.len() < 1024 * 1024);
    let garmin = garmin_mock(Garmin {
        activities: (1..=4).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(move |id| match id {
            2 => Some(Reply::Stream(SENT)),
            3 => Some(Reply::bytes(bomb.clone())),
            _ => None,
        }),
    });
    let (out, finished) = fetch_garmin(&db, &garmin, &[]);
    assert!(finished);
    assert_eq!(stored_files(&db), ["garmin:1", "garmin:4"]);
    let log = text(&out);
    assert!(
        log.contains("activity 2: response body is larger than"),
        "{log}"
    );
    assert!(
        log.contains("activity 3: 3_ACTIVITY.gpx is larger than"),
        "{log}"
    );

    // intervals.icu's list, metadata, and file.
    let endless = Mock::start(|_| Reply::Stream(SENT));
    let (out, finished) = fetch_icu(&db, &endless, &[]);
    assert!(finished);
    assert_eq!(out.status.code(), Some(1));
    assert!(text(&out).contains("response body is larger than"));

    let icu = Mock::start(|req| match req.path() {
        "/api/v1/athlete/0/activities" => Reply::json(json!([{ "id": "i301" }, { "id": "i302" }])),
        "/api/v1/activity/i301" => Reply::Stream(SENT),
        "/api/v1/activity/i302" => Reply::json(icu_activity("i302", "Run").1),
        "/api/v1/activity/i302/file" => Reply::Full {
            status: 200,
            headers: vec![(
                "Content-Disposition".into(),
                "attachment; filename=\"i302.gpx\"".into(),
            )],
            body: vec![b' '; 65 * 1024 * 1024],
        },
        _ => Reply::status(404, "not mocked"),
    });
    let (out, finished) = fetch_icu(&db, &icu, &[]);
    assert!(finished);
    assert_eq!(
        text(&out).matches("response body is larger than").count(),
        2,
        "{}",
        text(&out)
    );
    assert_eq!(stored_files(&db), ["garmin:1", "garmin:4"]);
}

/// A Garmin activity list which repeats itself, or never ends, is read to an
/// end all the same.
#[test]
fn garmin_list_without_an_end() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let list_mock = |list: fn(usize) -> Vec<Value>| {
        Mock::start(move |req| match req.path() {
            TOKEN_PATH => Reply::status(200, GARMIN_JWT),
            LIST_PATH => Reply::json(json!(list(req.query("start").unwrap().parse().unwrap()))),
            path => {
                let id: u64 = path.rsplit('/').next().unwrap().parse().unwrap();
                Reply::bytes(zip_of("a.gpx", track_for(id).as_bytes()))
            }
        })
    };

    // An activity was added while the list was read, so the last one of the
    // first page is the first one of the second.
    let mock = list_mock(|start| match start {
        0 => (1..=100).map(|id| garmin_activity(id, "cycling")).collect(),
        100 => (100..=120)
            .map(|id| garmin_activity(id, "cycling"))
            .collect(),
        _ => panic!("no page at {start}"),
    });
    let (out, _) = fetch_garmin(&db, &mock, &[]);
    assert_eq!(stdout(&out), "Fetched 120 new activities from Garmin");
    let mut downloaded = downloads(&mock);
    downloaded.sort();
    downloaded.dedup();
    assert_eq!(downloaded.len(), 120);
    assert_eq!(downloads(&mock).len(), 120);

    // The same full page, whatever is asked for.
    let mock = list_mock(|_| (1..=100).map(|id| garmin_activity(id, "cycling")).collect());
    let (out, finished) = fetch_garmin(&db, &mock, &[]);
    assert!(finished);
    assert_eq!(stdout(&out), "Fetched 0 new activities from Garmin");
    assert_eq!(mock.count(LIST_PATH), 2);

    // Full pages of new activities, forever.
    let mock = list_mock(|start| {
        (0..100)
            .map(|i| garmin_activity(1000 + (start + i) as u64, "indoor_cycling"))
            .collect()
    });
    let (out, finished) = fetch_garmin(&db, &mock, &[]);
    assert!(finished);
    assert_eq!(out.status.code(), Some(1));
    assert!(
        text(&out).contains("didn't end within 1000 pages"),
        "{}",
        text(&out)
    );
    assert_eq!(mock.count(LIST_PATH), 1000);
    assert_eq!(stored_files(&db).len(), 120);
}

/// `?lookback=` takes what `--lookback` does, and no more. A value of
/// billions of days used to panic the request's task.
#[test]
fn fetch_endpoint_limits_the_lookback() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let garmin = garmin_mock(Garmin {
        activities: vec![],
        download: Box::new(|_| None),
    });
    let icu = icu_mock(Icu {
        activities: vec![],
        file: Box::new(|_| None),
    });
    let garmin_url = garmin.url();
    let icu_url = format!("{}/api/v1", icu.url());
    let mut server = Server::start(
        &db,
        &["serve", "--fetch"],
        &[
            ("GARMIN_API_KEY", GARMIN_KEY),
            ("HOTPOT_GARMIN_URL", &garmin_url),
            ("INTERVALS_ICU_API_KEY", ICU_KEY),
            ("HOTPOT_INTERVALS_ICU_URL", &icu_url),
        ],
    )
    .unwrap();

    for source in ["garmin", "intervals.icu"] {
        for lookback in ["3651", "3000000", "4294967295"] {
            let res = http(
                server.addr,
                "POST",
                &format!("/fetch/{source}?lookback={lookback}"),
                &[],
                b"",
                Duration::from_secs(30),
            )
            .expect("an answer");
            assert_eq!(res.status, 400, "{source} {lookback}");
            assert_eq!(res.text(), "lookback must be at most 3650 days");
        }
    }
    assert_eq!(garmin.requests().len() + icu.requests().len(), 0);

    for source in ["garmin", "intervals.icu"] {
        let res = server.post(&format!("/fetch/{source}?lookback=3650"), &[], "");
        assert_eq!(res.status, 200);
    }
    assert_eq!(
        garmin.requests()[1].query("startDate"),
        Some(days_ago(3650))
    );
    assert_eq!(icu.requests()[0].query("oldest"), Some(days_ago(3650)));

    assert!(server.is_running());
    assert!(!server.log().contains("panicked"), "{}", server.log());
}

/// An activity which can't be had doesn't stop the others, and isn't passed
/// over in silence either: the fetch fails, and the next one tries again.
#[test]
fn garmin_failed_download_fails_the_fetch() {
    let dir = tempdir().unwrap();
    type Download = Box<dyn Fn(u64) -> Option<Reply> + Send + Sync>;
    let third = |reply: fn() -> Reply| -> Download { Box::new(move |id| (id == 3).then(reply)) };

    let cases: Vec<(&str, Download)> = vec![
        ("500", third(|| Reply::status(500, "oops"))),
        ("404", third(|| Reply::status(404, "gone"))),
        (
            "429",
            third(|| Reply::status(429, "slow down").with_header("Retry-After", "60")),
        ),
        (
            "HTML",
            third(|| Reply::bytes(b"<html>hello</html>".to_vec())),
        ),
        ("empty", third(|| Reply::bytes(Vec::new()))),
        (
            "archive without an activity",
            third(|| Reply::bytes(zip_of("readme.txt", b"hi"))),
        ),
        (
            "unreadable FIT",
            third(|| Reply::bytes(zip_of("3_ACTIVITY.fit", b"not a fit file at all"))),
        ),
        (
            "unreadable GPX",
            third(|| Reply::bytes(zip_of("3.gpx", b"<gpx><trk><trkseg><trkpt lat="))),
        ),
        (
            "truncated",
            third(|| {
                Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Length: 90000\r\n\r\nPK\x03\x04".to_vec())
            }),
        ),
        ("closed", third(|| Reply::Raw(Vec::new()))),
    ];

    for (name, download) in cases {
        let db = dir
            .path()
            .join(format!("{}.sqlite3", name.replace(' ', "_")));
        let activities = || (1..=5).map(|id| garmin_activity(id, "cycling")).collect();
        let mock = garmin_mock(Garmin {
            activities: activities(),
            download,
        });

        let (out, _) = fetch_garmin(&db, &mock, &[]);
        assert_eq!(out.status.code(), Some(1), "{name}: {}", text(&out));
        assert_eq!(
            stdout(&out),
            "Fetched 4 new activities from Garmin",
            "{name}"
        );
        assert!(
            text(&out).contains("1 activities from Garmin could not be fetched"),
            "{name}: {}",
            text(&out)
        );
        assert!(!text(&out).contains("panicked"), "{name}: {}", text(&out));
        assert_no_secrets(&text(&out), name);
        assert_eq!(
            stored_files(&db),
            ["garmin:1", "garmin:2", "garmin:4", "garmin:5"],
            "{name}"
        );
        integrity_check(&db);

        // Once Garmin has recovered, the next fetch gets what's missing.
        let mock = garmin_mock(Garmin {
            activities: activities(),
            download: Box::new(|_| None),
        });
        let (out, _) = fetch_garmin(&db, &mock, &[]);
        assert_eq!(out.status.code(), Some(0), "{name}: {}", text(&out));
        assert_eq!(
            stdout(&out),
            "Fetched 1 new activities from Garmin",
            "{name}"
        );
        assert_eq!(downloads(&mock), ["3"], "{name}");
        assert_eq!(stored_files(&db).len(), 5, "{name}");
    }

    // A file with no track in it has nothing to import. That's no failure.
    let db = dir.path().join("no_track.sqlite3");
    let mock = garmin_mock(Garmin {
        activities: (1..=5).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(|id| match id {
            3 => Some(Reply::bytes(zip_of(
                "3.tcx",
                include_bytes!("fixtures/activities/no_track_data.tcx"),
            ))),
            4 => Some(Reply::bytes(zip_of(
                "4.fit",
                include_bytes!("fixtures/activities/virtual/virtual-ride.fit"),
            ))),
            // Only the extension of the name in the archive is used.
            5 => Some(Reply::bytes(zip_of(
                "../../../../tmp/evil.gpx",
                track_for(5).as_bytes(),
            ))),
            _ => None,
        }),
    });
    let (out, _) = fetch_garmin(&db, &mock, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(stdout(&out), "Fetched 3 new activities from Garmin");
    assert_eq!(stored_files(&db), ["garmin:1", "garmin:2", "garmin:5"]);
}

/// One entry of Garmin's list which can't be read costs that activity, and
/// not all the others.
#[test]
fn garmin_unreadable_list_entry_fails_the_fetch() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let mut activities: Vec<Value> = (1..=6).map(|id| garmin_activity(id, "cycling")).collect();
    activities[1]["activityType"] = json!({ "typeKey": null });
    activities[2]["activityId"] = json!("three");
    activities[3] = json!("four");
    activities[4]["beginTimestamp"] = json!("yesterday");
    let mock = garmin_mock(Garmin {
        activities,
        download: Box::new(|_| None),
    });

    let (out, _) = fetch_garmin(&db, &mock, &[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(stdout(&out), "Fetched 2 new activities from Garmin");
    assert!(
        text(&out).contains("4 activities from Garmin could not be fetched"),
        "{}",
        text(&out)
    );
    assert_eq!(stored_files(&db), ["garmin:1", "garmin:6"]);
}

#[test]
fn intervals_icu_failed_activity_fails_the_fetch() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    let named = |name: &str, body: &[u8]| {
        Reply::bytes(body.to_vec()).with_header(
            "Content-Disposition",
            &format!("attachment; filename=\"{name}\""),
        )
    };

    let mut activities: Vec<(Value, Value)> = (301..=316)
        .map(|n| icu_activity(&format!("i{n}"), "Ride"))
        .collect();
    for (_, meta) in activities.iter_mut() {
        let n = icu_track_number(meta["id"].as_str().unwrap());
        meta["start_date"] = json!(format!("2026-03-{:02}T00:00:00Z", 1 + n % 28));
    }
    // Metadata which can't be read.
    activities[8].1["start_date"] = Value::Null;
    activities[9].1["start_date"] = json!("yesterday");
    activities[10].1["name"] = json!(12345);
    activities[11].1 = json!([]);

    let file = move |id: &str| -> Option<Reply> {
        Some(match id {
            "i301" => Reply::status(500, "oops"),
            "i302" => Reply::status(429, "slow down"),
            // No name to tell the file's type by, and names which tell
            // nothing.
            "i303" => Reply::bytes(track_for(303).into_bytes()),
            "i304" => named("../../etc/passwd", track_for(304).as_bytes()),
            "i305" => named("i305.gpx", b"<gpx><trk><trkseg><trkpt lat="),
            "i306" => named("i306.fit", b"not a fit file at all"),
            // Nothing to import: no failure.
            "i307" => named(
                "i307.tcx",
                include_bytes!("fixtures/activities/no_track_data.tcx"),
            ),
            "i308" => named(
                "i308.fit",
                include_bytes!("fixtures/activities/virtual/virtual-ride.fit"),
            ),
            _ => return None,
        })
    };
    let mock = icu_mock(Icu {
        activities: activities.clone(),
        file: Box::new(file),
    });

    let (out, _) = fetch_icu(&db, &mock, &[]);
    assert_eq!(out.status.code(), Some(1), "{}", text(&out));
    assert_eq!(stdout(&out), "Fetched 4 new activities from intervals.icu");
    assert!(
        text(&out).contains("10 activities from intervals.icu could not be fetched"),
        "{}",
        text(&out)
    );
    assert!(!text(&out).contains("panicked"), "{}", text(&out));
    assert_no_secrets(&text(&out), "the output");
    let stored = ["i313", "i314", "i315", "i316"].map(|id| format!("intervals_icu:{id}"));
    assert_eq!(stored_files(&db), stored);
    integrity_check(&db);

    // Once intervals.icu has recovered, the next fetch gets the rest.
    for n in 8..12 {
        activities[n].1 = icu_activity(&format!("i{}", 301 + n), "Ride").1;
        activities[n].1["start_date"] = json!(format!("2026-03-{:02}T00:00:00Z", 2 + n));
    }
    let mock = icu_mock(Icu {
        activities,
        file: Box::new(|_| None),
    });
    let (out, _) = fetch_icu(&db, &mock, &[]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out));
    assert_eq!(stdout(&out), "Fetched 12 new activities from intervals.icu");
    assert_eq!(stored_files(&db).len(), 16);
}

#[test]
fn fetch_endpoint_reports_failed_activities() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let garmin = garmin_mock(Garmin {
        activities: (1..=5).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(|id| (id == 3).then(|| Reply::status(500, "oops"))),
    });
    let url = garmin.url();
    let mut server = Server::start(
        &db,
        &["serve", "--fetch"],
        &[("GARMIN_API_KEY", GARMIN_KEY), ("HOTPOT_GARMIN_URL", &url)],
    )
    .unwrap();

    let res = server.post("/fetch/garmin", &[], "");
    assert_eq!(
        (res.status, res.text().as_str()),
        (500, "ingested 4 activities, 1 failed")
    );
    let res = server.post("/fetch/garmin", &[], "");
    assert_eq!(
        (res.status, res.text().as_str()),
        (500, "ingested 0 activities, 1 failed")
    );
    assert_eq!(server.get("/api/activity-count").text(), "4");
    assert!(server.is_running());
}

/// Fetches asked for at the same time run one after another, so that each
/// activity is downloaded and counted once.
#[test]
fn concurrent_fetches_take_turns() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let garmin = garmin_mock(Garmin {
        activities: (1..=6).map(|id| garmin_activity(id, "cycling")).collect(),
        download: Box::new(|_| {
            std::thread::sleep(Duration::from_millis(150));
            None
        }),
    });
    // The same recordings as Garmin's 1 to 3, and one more.
    let icu = icu_mock(Icu {
        activities: (1..=3)
            .chain([300])
            .map(|n| icu_activity(&format!("i{n}"), "Ride"))
            .collect(),
        file: Box::new(|_| {
            std::thread::sleep(Duration::from_millis(150));
            None
        }),
    });
    let garmin_url = garmin.url();
    let icu_url = format!("{}/api/v1", icu.url());
    let server = Server::start(
        &db,
        &["serve", "--fetch"],
        &[
            ("GARMIN_API_KEY", GARMIN_KEY),
            ("HOTPOT_GARMIN_URL", &garmin_url),
            ("INTERVALS_ICU_API_KEY", ICU_KEY),
            ("HOTPOT_INTERVALS_ICU_URL", &icu_url),
        ],
    )
    .unwrap();

    let addr = server.addr;
    let fetches: Vec<_> = [
        "garmin",
        "garmin",
        "intervals.icu",
        "garmin",
        "intervals.icu",
    ]
    .into_iter()
    .map(|source| {
        std::thread::spawn(move || {
            let res = http(
                addr,
                "POST",
                &format!("/fetch/{source}"),
                &[],
                b"",
                Duration::from_secs(60),
            )
            .unwrap();
            assert_eq!(res.status, 200, "{}", res.text());
            let count: usize = res.text().split(' ').nth(1).unwrap().parse().unwrap();
            count
        })
    })
    .collect();

    // The rest of the server doesn't wait for them.
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(server.get("/api/activity-count").status, 200);

    let ingested: usize = fetches.into_iter().map(|t| t.join().unwrap()).sum();
    assert_eq!(ingested, 7);
    assert_eq!(stored_files(&db).len(), 7);
    assert_eq!(duplicate_files(&db).len(), 3);

    // Nothing was downloaded twice.
    let mut files = downloads(&garmin);
    files.extend(
        icu.requests()
            .iter()
            .filter(|r| r.path().ends_with("/file"))
            .map(|r| r.path().to_string()),
    );
    assert_eq!(files.len(), 10, "{files:?}");
    files.sort();
    files.dedup();
    assert_eq!(files.len(), 10);
}
