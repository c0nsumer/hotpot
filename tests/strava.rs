//! End-to-end tests of the Strava OAuth routes and webhook, with the hotpot
//! binary talking to a mock of the Strava API on 127.0.0.1.

mod support;

use std::path::Path;

use std::time::Duration;

use serde_json::{Value, json};
use support::*;
use tempfile::tempdir;

const CLIENT_SECRET: &str = "fake-client-secret-c0ffee";
const WEBHOOK_SECRET: &str = "fake-webhook-secret-beef";
const ATHLETE: u64 = 777;

fn strava_env(mock: &Mock) -> Vec<(&'static str, String)> {
    vec![
        ("STRAVA_CLIENT_ID", "12345".to_string()),
        ("STRAVA_CLIENT_SECRET", CLIENT_SECRET.to_string()),
        ("STRAVA_WEBHOOK_SECRET", WEBHOOK_SECRET.to_string()),
        ("HOTPOT_STRAVA_URL", mock.url()),
    ]
}

fn start(db: &Path, command: &[&str], mock: &Mock) -> Server {
    let env = strava_env(mock);
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    Server::start(db, command, &env).unwrap()
}

fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

/// Store a token for [`ATHLETE`], as a finished OAuth exchange would have.
fn seed_token(db: &Path, access_token: &str, expires_at: i64) {
    init_db(db);

    let conn = rusqlite::Connection::open(db).unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO strava_tokens VALUES (?, ?, ?, ?)",
        rusqlite::params![ATHLETE, access_token, "fake-refresh-0", expires_at],
    )
    .unwrap();
}

fn stored_tokens(db: &Path) -> Vec<(u64, String, String, i64)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT athlete_id, access_token, refresh_token, expires_at FROM strava_tokens")
        .unwrap();
    let rows = stmt
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// A short ride through Berlin, as the activity endpoint describes it.
fn activity(id: u64, kind: &str, lat: f64) -> Value {
    let points: Vec<(f64, f64)> = (0..40)
        .map(|i| (lat + f64::from(i) * 0.0005, 13.4 + f64::from(i) * 0.0005))
        .collect();
    json!({
        "id": id,
        "name": format!("Ride {id}"),
        "athlete": { "id": ATHLETE },
        "map": { "id": format!("a{id}"), "polyline": encode_polyline(&points) },
        "start_date": "2026-03-01T10:00:00Z",
        "type": kind,
        "distance": 2800.0,
        "average_speed": 5.0,
        "max_speed": 9.0,
        "total_elevation_gain": 12.0,
    })
}

fn event(object_id: u64) -> Value {
    json!({
        "aspect_type": "create",
        "event_time": 1772359200,
        "object_id": object_id,
        "object_type": "activity",
        "owner_id": ATHLETE,
        "subscription_id": 4242,
        "updates": {},
    })
}

/// A mock which answers the activity endpoint with `reply`, and counts the
/// requests it gets.
fn activity_mock(reply: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Mock {
    Mock::start(move |req| {
        if req.path().starts_with("/api/v3/activities/") {
            reply(req)
        } else {
            Reply::status(404, "not mocked")
        }
    })
}

fn assert_no_secrets(text: &str, what: &str) {
    for secret in [CLIENT_SECRET, WEBHOOK_SECRET, "fake-access", "fake-refresh"] {
        assert!(!text.contains(secret), "{what} contains {secret}:\n{text}");
    }
}

#[test]
fn oauth_exchange_stores_the_token() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let mock = Mock::start(|req| match (req.method.as_str(), req.path()) {
        ("POST", "/oauth/token") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            if body["code"] == "good-code"
                && body["client_secret"] == CLIENT_SECRET
                && body["client_id"] == 12345
                && body["grant_type"] == "authorization_code"
            {
                Reply::json(json!({
                    "token_type": "Bearer",
                    "access_token": "fake-access-1",
                    "refresh_token": "fake-refresh-1",
                    "expires_at": 2000000000,
                    "expires_in": 21600,
                    "athlete": { "id": ATHLETE, "username": "tester" },
                }))
            } else {
                Reply::Full {
                    status: 400,
                    headers: vec![],
                    body: br#"{"message":"Bad Request","errors":[{"resource":"AuthorizationCode","field":"code","code":"invalid"}]}"#.to_vec(),
                }
            }
        }
        _ => Reply::status(404, "not mocked"),
    });
    let server = start(&db, &["strava-auth"], &mock);

    // The first step sends the browser to Strava, to come back here.
    let res = server.get("/strava/auth");
    assert_eq!(res.status, 303);
    let location = res.header("location").unwrap();
    assert!(
        location.starts_with(&format!("{}/oauth/authorize?client_id=12345&", mock.url())),
        "{location}"
    );
    assert!(
        location.ends_with(&format!(
            "&redirect_uri=http://{}/strava/auth/exchange_token",
            server.addr
        )),
        "{location}"
    );
    assert_no_secrets(location, "the redirect");

    // A code Strava refuses stores nothing.
    let res = server.get("/strava/auth/exchange_token?code=bad-code");
    assert_eq!(res.status, 500);
    assert_no_secrets(&res.text(), "the error page");
    assert!(stored_tokens(&db).is_empty());

    let res = server.get("/strava/auth/exchange_token");
    assert_eq!(res.status, 400);

    let res = server.get("/strava/auth/exchange_token?code=good-code&scope=read,activity:read_all");
    assert_eq!(res.status, 200, "{}", res.text());
    assert_eq!(
        stored_tokens(&db),
        [(
            ATHLETE,
            "fake-access-1".to_string(),
            "fake-refresh-1".to_string(),
            2000000000
        )]
    );

    assert!(
        res.text()
            .starts_with("Successfully authenticated with Strava.")
    );

    // Neither the tokens nor the authorization code are logged.
    let log = server.log();
    assert_no_secrets(&log, "the log");
    assert!(!log.contains("good-code"), "{log}");
    assert!(
        log.contains("/strava/auth/exchange_token?[redacted]"),
        "{log}"
    );
}

#[test]
fn webhook_subscription_validation() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    let mock = activity_mock(|_| Reply::status(500, "unused"));
    let server = start(&db, &["serve", "--strava-webhook"], &mock);

    let res = server.get(&format!(
        "/strava/webhook?hub.mode=subscribe&hub.challenge=15f7d1a91c1f40f8a748fd134752feb3&hub.verify_token={WEBHOOK_SECRET}"
    ));
    assert_eq!(res.status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&res.body).unwrap(),
        json!({ "hub.challenge": "15f7d1a91c1f40f8a748fd134752feb3" })
    );
    assert!(
        res.header("content-type")
            .unwrap()
            .starts_with("application/json")
    );

    let res =
        server.get("/strava/webhook?hub.mode=subscribe&hub.challenge=abc&hub.verify_token=wrong");
    assert_eq!(res.status, 401);
    assert_no_secrets(&res.text(), "the refusal");

    let res = server.get(&format!(
        "/strava/webhook?hub.mode=unsubscribe&hub.challenge=abc&hub.verify_token={WEBHOOK_SECRET}"
    ));
    assert_eq!(res.status, 400);

    let res = server.get("/strava/webhook");
    assert_eq!(res.status, 400);
    assert_no_secrets(&res.text(), "the refusal");

    // However the token is spelled, it's accepted, and kept out of the log.
    let res = server.get(&format!(
        "/strava/webhook?hub.mode=subscribe&hub.challenge=abc&hub%2Everify_token={WEBHOOK_SECRET}"
    ));
    assert_eq!(res.status, 200);
    let log = server.log();
    assert!(log.contains("/strava/webhook?[redacted]"), "{log}");
    assert_no_secrets(&log, "the log");

    // The OAuth routes belong to `strava-auth` alone.
    assert_eq!(server.get("/strava/auth").status, 404);
    assert_eq!(server.get("/strava/auth/exchange_token?code=x").status, 404);
}

#[test]
fn webhook_event_stores_the_activity() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    let mock = activity_mock(|req| {
        if req.header("authorization") != Some("Bearer fake-access-0") {
            return Reply::status(401, r#"{"message":"Authorization Error"}"#);
        }
        match req.path() {
            "/api/v3/activities/1001" => Reply::json(activity(1001, "Ride", 52.5)),
            // The same ride, under another id.
            "/api/v3/activities/1002" => Reply::json(activity(1002, "Ride", 52.5)),
            "/api/v3/activities/1003" => Reply::json(activity(1003, "VirtualRide", 48.0)),
            _ => Reply::status(404, r#"{"message":"Record Not Found"}"#),
        }
    });
    let server = start(&db, &["serve", "--strava-webhook"], &mock);
    let tile = format!("/tile/{}", tile_at(52.505, 13.405, 14));
    assert_eq!(server.get(&tile).status, 204);

    let res = server.post_json("/strava/webhook", event(1001));
    assert_eq!((res.status, res.text().as_str()), (200, "added!"));
    assert_eq!(stored_files(&db), ["strava:1001"]);

    let res = server.get(&tile);
    assert_eq!(res.status, 200);
    assert_eq!(&res.body[..4], b"\x89PNG");

    // The same event again replaces the activity with itself.
    let res = server.post_json("/strava/webhook", event(1001));
    assert_eq!((res.status, res.text().as_str()), (200, "added!"));
    assert_eq!(stored_files(&db), ["strava:1001"]);

    let res = server.post_json("/strava/webhook", event(1002));
    assert_eq!((res.status, res.text().as_str()), (200, "duplicate"));
    assert_eq!(stored_files(&db), ["strava:1001"]);
    assert_eq!(
        duplicate_files(&db),
        [("strava:1002".to_string(), "strava:1001".to_string())]
    );

    let res = server.post_json("/strava/webhook", event(1003));
    assert_eq!(res.status, 204);
    assert_eq!(stored_files(&db), ["strava:1001"]);

    // Events which aren't about an activity need no request to Strava.
    let before = mock.requests().len();
    let res = server.post_json(
        "/strava/webhook",
        json!({
            "aspect_type": "update", "object_id": ATHLETE, "object_type": "athlete",
            "owner_id": ATHLETE, "updates": { "authorized": "false" },
        }),
    );
    assert_eq!(res.status, 200);
    assert_eq!(mock.requests().len(), before);

    assert_no_secrets(&server.log(), "the log");
}

#[test]
fn expired_token_is_refreshed() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() - 10);

    let mock = Mock::start(|req| match (req.method.as_str(), req.path()) {
        ("POST", "/api/v3/oauth/token") => {
            let body: Value = serde_json::from_slice(&req.body).unwrap();
            assert_eq!(body["grant_type"], "refresh_token");
            assert_eq!(body["refresh_token"], "fake-refresh-0");
            assert_eq!(body["client_secret"], CLIENT_SECRET);
            Reply::json(json!({
                "token_type": "Bearer",
                "access_token": "fake-access-1",
                "refresh_token": "fake-refresh-1",
                "expires_at": now() + 21600,
                "expires_in": 21600,
            }))
        }
        ("GET", "/api/v3/activities/1001") => {
            if req.header("authorization") == Some("Bearer fake-access-1") {
                Reply::json(activity(1001, "Ride", 52.5))
            } else {
                Reply::status(401, r#"{"message":"Authorization Error"}"#)
            }
        }
        _ => Reply::status(404, "not mocked"),
    });
    let server = start(&db, &["serve", "--strava-webhook"], &mock);

    let res = server.post_json("/strava/webhook", event(1001));
    assert_eq!(
        (res.status, res.text().as_str()),
        (200, "added!"),
        "{}",
        server.log()
    );
    let tokens = stored_tokens(&db);
    assert_eq!(tokens.len(), 1);
    assert_eq!(tokens[0].1, "fake-access-1");
    assert_eq!(tokens[0].2, "fake-refresh-1");

    // The fresh token is used as it is from then on.
    let res = server.post_json("/strava/webhook", event(1001));
    assert_eq!(res.status, 200);
    assert_eq!(mock.count("/api/v3/oauth/token"), 1);
    assert_no_secrets(&server.log(), "the log");
}

#[test]
fn failed_token_refresh_keeps_the_old_token() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() - 10);

    let mock = Mock::start(|req| match (req.method.as_str(), req.path()) {
        ("POST", "/api/v3/oauth/token") => Reply::Full {
            status: 401,
            headers: vec![],
            body: br#"{"message":"Authorization Error","errors":[]}"#.to_vec(),
        },
        _ => Reply::status(404, "not mocked"),
    });
    let server = start(&db, &["serve", "--strava-webhook"], &mock);

    let res = server.post_json("/strava/webhook", event(1001));
    assert_eq!(res.status, 500);
    assert_no_secrets(&res.text(), "the error");
    assert_eq!(stored_tokens(&db)[0].1, "fake-access-0");
    assert_no_secrets(&server.log(), "the log");
}

#[test]
fn strava_routes_need_the_credentials() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    for command in [&["serve", "--strava-webhook"][..], &["strava-auth"]] {
        let err = Server::start(&db, command, &[])
            .err()
            .expect("should not start");
        assert!(
            err.contains("required environment variable not set: STRAVA_CLIENT_ID"),
            "{err}"
        );

        let err = Server::start(
            &db,
            command,
            &[
                ("STRAVA_CLIENT_ID", "not-a-number"),
                ("STRAVA_CLIENT_SECRET", CLIENT_SECRET),
                ("STRAVA_WEBHOOK_SECRET", WEBHOOK_SECRET),
            ],
        )
        .err()
        .expect("should not start");
        assert!(err.contains("expected valid integer"), "{err}");
        assert_no_secrets(&err, "the startup error");
    }

    // Without the flag there are no Strava routes, and no need for them.
    let server = Server::start(&db, &["serve"], &[]).unwrap();
    assert_eq!(server.get("/strava/webhook").status, 404);
    assert_eq!(server.post_json("/strava/webhook", event(1)).status, 404);
}

/// Every broken answer the activity endpoint can give is an error for that
/// one event. The server keeps running, and nothing is stored.
#[test]
fn broken_activity_responses_are_errors() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    let with = |change: fn(&mut Value)| {
        let mut a = activity(1, "Ride", 52.5);
        change(&mut a);
        Reply::json(a)
    };

    let mock = activity_mock(move |req| {
        let id: u64 = req.path().rsplit('/').next().unwrap().parse().unwrap();
        match id {
            1 => Reply::status(401, r#"{"message":"Authorization Error"}"#),
            2 => Reply::status(403, "Forbidden"),
            3 => Reply::status(429, r#"{"message":"Rate Limit Exceeded"}"#)
                .with_header("X-RateLimit-Limit", "100,1000")
                .with_header("X-RateLimit-Usage", "101,500")
                .with_header("Retry-After", "900"),
            4 => Reply::status(500, "<html>oops</html>"),
            5 => Reply::json("{not json"),
            6 => Reply::json("[]"),
            7 => Reply::json("null"),
            8 => Reply::Full { status: 200, headers: vec![], body: vec![] },
            9 => with(|a| a["map"] = Value::Null),
            10 => with(|a| a["map"]["polyline"] = Value::Null),
            11 => with(|a| a["id"] = json!("one")),
            12 => with(|a| a["id"] = json!(-5)),
            13 => with(|a| a["start_date"] = json!("yesterday")),
            14 => with(|a| a["start_date"] = json!(99999999999999u64)),
            15 => with(|a| a["distance"] = json!("far")),
            16 => with(|a| { a.as_object_mut().unwrap().remove("type"); }),
            17 => with(|a| a["map"]["polyline"] = json!("\u{0}\u{1}not a polyline")),
            // A truncated body: fewer bytes than promised, then EOF.
            18 => Reply::Raw(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 5000\r\n\r\n{\"id\": 18, \"name\": \"cut".to_vec(),
            ),
            19 => Reply::Raw(b"HTTP/1.1 200 OK\r\nContent-Le".to_vec()),
            20 => Reply::Raw(b"garbage\r\n\r\n".to_vec()),
            21 => Reply::Raw(Vec::new()),
            // HTML with a JSON content type, and JSON with an HTML one.
            22 => Reply::Full {
                status: 200,
                headers: vec![("Content-Type".into(), "application/json".into())],
                body: b"<html>login</html>".to_vec(),
            },
            // gzip which nobody asked for.
            23 => Reply::Full {
                status: 200,
                headers: vec![
                    ("Content-Type".into(), "application/json".into()),
                    ("Content-Encoding".into(), "gzip".into()),
                ],
                body: vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0],
            },
            24 => with(|a| a["start_date"] = json!("+999999-01-01T00:00:00Z")),
            25 => with(|a| a["gear"] = json!({ "id": 5 })),
            _ => Reply::status(404, r#"{"message":"Record Not Found"}"#),
        }
    });
    let mut server = start(&db, &["serve", "--strava-webhook"], &mock);

    for id in 1..=26 {
        let res = server.post_json("/strava/webhook", event(id));
        assert_eq!(res.status, 500, "activity {id}: {}", res.text());
        assert_no_secrets(&res.text(), "the error");
    }

    assert!(server.is_running());
    assert_eq!(stored_files(&db), [] as [&str; 0]);
    let log = server.log();
    assert!(!log.contains("panicked"), "{log}");
    assert_no_secrets(&log, "the log");

    // And a good one still works afterwards.
    drop(server);
    let mock = activity_mock(|_| Reply::json(activity(30, "Ride", 52.5)));
    let server = start(&db, &["serve", "--strava-webhook"], &mock);
    assert_eq!(server.post_json("/strava/webhook", event(30)).status, 200);
    assert_eq!(stored_files(&db), ["strava:30"]);
}

/// Activities which parse, but whose values make no sense.
#[test]
fn absurd_activity_values() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    let with = |id: u64, change: fn(&mut Value)| {
        let mut a = activity(id, "Ride", 52.5);
        change(&mut a);
        Reply::json(a)
    };

    let mock = activity_mock(move |req| {
        let id: u64 = req.path().rsplit('/').next().unwrap().parse().unwrap();
        match id {
            1 => with(id, |a| a["map"]["polyline"] = json!("")),
            2 => with(id, |a| {
                a["map"]["polyline"] = json!(encode_polyline(&[(52.5, 13.4)]))
            }),
            3 => with(id, |a| a["distance"] = json!(1e308)),
            4 => with(id, |a| a["average_speed"] = json!(-1e308)),
            5 => with(id, |a| a["start_date"] = json!("0001-01-01T00:00:00Z")),
            6 => with(id, |a| a["start_date"] = json!("9999-12-31T23:59:59Z")),
            7 => with(id, |a| a["name"] = json!("<script>alert(1)</script>\u{0}")),
            8 => with(id, |a| a["type"] = json!("")),
            // Points at the poles and on the antimeridian.
            9 => with(id, |a| {
                a["map"]["polyline"] = json!(encode_polyline(&[
                    (90.0, 180.0),
                    (-90.0, -180.0),
                    (89.99999, 179.99999)
                ]))
            }),
            // Far more points than a polyline from Strava has.
            10 => with(id, |a| {
                let points: Vec<(f64, f64)> = (0..100_000)
                    .map(|i| {
                        (
                            10.0 + f64::from(i) * 0.00001,
                            20.0 + f64::from(i % 1000) * 0.00001,
                        )
                    })
                    .collect();
                a["map"]["polyline"] = json!(encode_polyline(&points))
            }),
            11 => with(id, |a| a["id"] = json!(u64::MAX)),
            12 => Reply::json(
                activity(id, "Ride", 52.5)
                    .to_string()
                    .replace("2800.0", "1e400"),
            ),
            _ => Reply::status(404, "{}"),
        }
    });
    let mut server = start(&db, &["serve", "--strava-webhook"], &mock);

    for id in 1..=12 {
        let res = server.post_json("/strava/webhook", event(id));
        assert!(
            res.status == 200 || res.status == 500,
            "activity {id}: {} {}",
            res.status,
            res.text()
        );
        assert!(server.is_running(), "after activity {id}");
    }
    // A distance too large for a float is no number at all.
    assert_eq!(server.post_json("/strava/webhook", event(12)).status, 500);
    assert!(stored_files(&db).contains(&"strava:10".to_string()));
    let log = server.log();
    assert!(!log.contains("panicked"), "{log}");

    // Whatever was stored can be drawn.
    for z in [0, 2, 6, 10] {
        let res = server.get(&format!("/tile/{}", tile_at(52.505, 13.405, z)));
        assert!(res.status == 200 || res.status == 204, "{}", res.status);
    }
    let conn = rusqlite::Connection::open(&db).unwrap();
    let check: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(check, "ok");
}

/// Events which can't be acted on are refused before anything is asked of
/// Strava.
#[test]
fn malformed_events_are_refused() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    let mock = activity_mock(|_| Reply::json(activity(5, "Ride", 52.5)));
    let mut server = start(&db, &["serve", "--strava-webhook"], &mock);

    // An athlete there's no token for.
    let mut other = event(5);
    other["owner_id"] = json!(999);
    let res = server.post_json("/strava/webhook", other);
    assert_eq!(res.status, 500);

    for body in [
        "",
        "{}",
        "[1,2]",
        r#"{"owner_id":-1,"object_id":1,"object_type":"activity"}"#,
        r#"{"owner_id":1e99,"object_id":1,"object_type":"activity"}"#,
        r#"{"owner_id":777,"object_id":"1; DROP TABLE activities","object_type":"activity"}"#,
    ] {
        let res = server.post(
            "/strava/webhook",
            &[("Content-Type", "application/json")],
            body,
        );
        assert!((400..500).contains(&res.status), "{body}: {}", res.status);
    }

    let res = server.post("/strava/webhook", &[], &event(5).to_string());
    assert_eq!(res.status, 415);

    assert_eq!(mock.requests().len(), 0);
    assert!(server.is_running());
    assert_eq!(stored_files(&db), [] as [&str; 0]);
}

/// A redirect to another host doesn't take the athlete's access token along.
#[test]
fn access_token_stays_with_the_host_it_is_for() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    let other = Mock::start(|_| Reply::json(activity(1, "Ride", 52.5)));
    // The same server under another name is another host to the client.
    let other_url = other.url().replace("127.0.0.1", "localhost");
    let mock = Mock::start(move |req| Reply::Full {
        status: 307,
        headers: vec![("Location".into(), format!("{other_url}{}", req.target))],
        body: vec![],
    });
    let server = start(&db, &["serve", "--strava-webhook"], &mock);

    server.post_json("/strava/webhook", event(1));
    assert_eq!(
        mock.requests()[0].header("authorization"),
        Some("Bearer fake-access-0")
    );
    let redirected = other.requests();
    assert_eq!(redirected.len(), 1);
    assert_eq!(redirected[0].header("authorization"), None);
}

/// A Strava which accepts the request and then says nothing doesn't hold the
/// webhook request forever.
#[test]
fn silent_strava_times_out() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    let mock = Mock::start(|_| Reply::Hang);
    let mut env = strava_env(&mock);
    env.push(("HOTPOT_HTTP_TIMEOUT", "1".to_string()));
    let env: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();

    let server = Server::start(&db, &["serve", "--strava-webhook"], &env).unwrap();
    let res = http(
        server.addr,
        "POST",
        "/strava/webhook",
        &[("Content-Type", "application/json")],
        event(1).to_string().as_bytes(),
        Duration::from_secs(20),
    )
    .expect("an answer");
    assert_eq!(res.status, 500);
    drop(server);

    // The same for the token requests.
    let server = Server::start(&db, &["strava-auth"], &env).unwrap();
    let res = http(
        server.addr,
        "GET",
        "/strava/auth/exchange_token?code=good-code",
        &[],
        b"",
        Duration::from_secs(20),
    )
    .expect("an answer");
    assert_eq!(res.status, 500);
    drop(server);

    seed_token(&db, "fake-access-0", now() - 10);
    let server = Server::start(&db, &["serve", "--strava-webhook"], &env).unwrap();
    let res = http(
        server.addr,
        "POST",
        "/strava/webhook",
        &[("Content-Type", "application/json")],
        event(1).to_string().as_bytes(),
        Duration::from_secs(20),
    )
    .expect("an answer");
    assert_eq!(res.status, 500);
    assert_eq!(mock.count("/api/v3/oauth/token"), 1);
}

/// A response body with no end is given up on, rather than read into memory
/// for as long as it lasts.
#[test]
fn oversized_strava_response_is_refused() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    seed_token(&db, "fake-access-0", now() + 3600);

    const SENT: u64 = 400 * 1024 * 1024;
    let mock = Mock::start(|_| Reply::Stream(SENT));
    let mut server = start(&db, &["serve", "--strava-webhook"], &mock);

    let res = server.post_json("/strava/webhook", event(1));
    assert_eq!(res.status, 500);
    assert!(
        server.log().contains("response body is larger than"),
        "{}",
        server.log()
    );

    // The same for the token requests.
    seed_token(&db, "fake-access-0", now() - 10);
    let res = server.post_json("/strava/webhook", event(1));
    assert_eq!(res.status, 500);
    assert!(server.is_running());
    drop(server);

    let server = start(&db, &["strava-auth"], &mock);
    let res = server.get("/strava/auth/exchange_token?code=good-code");
    assert_eq!(res.status, 500);
    assert_eq!(
        server.log().matches("response body is larger than").count(),
        1
    );

    // An error's body is only read as far as the error message needs.
    let mock = Mock::start(|_| Reply::Full {
        status: 500,
        headers: vec![],
        body: vec![b'x'; 8 * 1024 * 1024],
    });
    let server = start(&db, &["strava-auth"], &mock);
    let res = server.get("/strava/auth/exchange_token?code=good-code");
    assert_eq!(res.status, 500);
    assert!(server.log().len() < 16 * 1024, "{}", server.log().len());
}

/// Token responses which aren't what they should be store nothing, and leave
/// a stored token as it was.
#[test]
fn broken_token_responses_store_nothing() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");
    init_db(&db);

    let good = json!({
        "access_token": "fake-access-1",
        "refresh_token": "fake-refresh-1",
        "expires_at": 2000000000,
        "athlete": { "id": ATHLETE },
    });
    let with = move |change: fn(&mut Value)| {
        let mut token = good.clone();
        change(&mut token);
        token
    };
    let broken = vec![
        json!({}),
        json!([]),
        Value::Null,
        with(|t| t["athlete"] = Value::Null),
        with(|t| t["athlete"] = json!({})),
        with(|t| t["athlete"]["id"] = json!("777")),
        with(|t| t["athlete"]["id"] = json!(-1)),
        with(|t| t["athlete"]["id"] = json!(1.5)),
        with(|t| t["access_token"] = Value::Null),
        with(|t| t["access_token"] = json!(12345)),
        with(|t| t["refresh_token"] = json!({})),
        with(|t| t["expires_at"] = json!("tomorrow")),
        with(|t| t["expires_at"] = json!(1e300)),
        with(|t| {
            t.as_object_mut().unwrap().remove("refresh_token");
        }),
    ];
    let count = broken.len();

    let mock = Mock::start(move |req| {
        if req.method != "POST" {
            return Reply::status(404, "not mocked");
        }
        // The authorization code, or the athlete's refresh token, picks the
        // response.
        let body: Value = serde_json::from_slice(&req.body).unwrap();
        let picked = body["code"].as_str().or(body["refresh_token"].as_str());
        let n: usize = picked.unwrap().rsplit('-').next().unwrap().parse().unwrap();
        Reply::json(&broken[n])
    });

    let mut server = start(&db, &["strava-auth"], &mock);
    for n in 0..count {
        let res = server.get(&format!("/strava/auth/exchange_token?code=code-{n}"));
        assert_eq!(res.status, 500, "response {n}");
        assert_no_secrets(&res.text(), "the error page");
    }
    assert!(stored_tokens(&db).is_empty());
    assert!(server.is_running());
    assert_no_secrets(&server.log(), "the log");
    drop(server);

    let mut server = start(&db, &["serve", "--strava-webhook"], &mock);
    // A refresh has no athlete in its response, so those don't matter to it.
    for n in (0..3).chain(8..count) {
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "INSERT OR REPLACE INTO strava_tokens VALUES (?, 'fake-access-0', ?, 0)",
            rusqlite::params![ATHLETE, format!("fake-refresh-{n}")],
        )
        .unwrap();

        let res = server.post_json("/strava/webhook", event(1));
        assert_eq!(res.status, 500, "response {n}");
        assert_eq!(
            stored_tokens(&db),
            [(
                ATHLETE,
                "fake-access-0".to_string(),
                format!("fake-refresh-{n}"),
                0
            )]
        );
    }
    assert!(server.is_running());
    let log = server.log();
    assert!(!log.contains("panicked"), "{log}");
    assert_no_secrets(&log, "the log");
}

/// A token whose expiry is no time at all is refreshed, like an expired one.
#[test]
fn absurd_token_expiry() {
    let dir = tempdir().unwrap();
    let db = dir.path().join("db.sqlite3");

    let mock = Mock::start(|req| match (req.method.as_str(), req.path()) {
        ("POST", "/api/v3/oauth/token") => Reply::json(json!({
            "access_token": "fake-access-1",
            "refresh_token": "fake-refresh-1",
            "expires_at": now() + 3600,
        })),
        ("GET", "/api/v3/activities/1") => Reply::json(activity(1, "Ride", 52.5)),
        _ => Reply::status(404, "not mocked"),
    });
    let mut server = start(&db, &["serve", "--strava-webhook"], &mock);

    for (expires_at, refreshes) in [(i64::MIN, 1), (i64::MIN + 59, 2), (-1, 3), (i64::MAX, 3)] {
        seed_token(&db, "fake-access-0", expires_at);
        let res = http(
            server.addr,
            "POST",
            "/strava/webhook",
            &[("Content-Type", "application/json")],
            event(1).to_string().as_bytes(),
            Duration::from_secs(30),
        )
        .unwrap_or_else(|e| panic!("expires_at {expires_at}: {e}\n{}", server.log()));
        assert_eq!(res.status, 200, "expires_at {expires_at}");
        assert_eq!(mock.count("/api/v3/oauth/token"), refreshes, "{expires_at}");
    }
    assert!(server.is_running());
}
