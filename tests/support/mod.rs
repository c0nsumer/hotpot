//! Shared by the tests which need a stand-in for Strava, Garmin, or
//! intervals.icu: a small HTTP server which answers however a test tells it
//! to, and helpers for running the hotpot binary against it.
//!
//! Nothing here talks to anything but 127.0.0.1.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use assert_cmd::cargo_bin;

/// A request the mock received.
#[derive(Clone, Debug)]
pub struct Req {
    pub method: String,
    /// Path and query, as sent.
    pub target: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Req {
    pub fn path(&self) -> &str {
        self.target.split('?').next().unwrap()
    }

    pub fn query(&self, key: &str) -> Option<String> {
        let query = self.target.split_once('?')?.1;
        query
            .split('&')
            .filter_map(|pair| pair.split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.to_string())
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn body_text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// What the mock answers with.
pub enum Reply {
    Full {
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
    },
    /// Bytes written as they are, after which the connection is closed.
    Raw(Vec<u8>),
    /// No answer at all. The connection stays open until the mock is dropped.
    Hang,
    /// A 200 whose body goes on for this many bytes, or until the client
    /// hangs up. No Content-Length is sent.
    Stream(u64),
}

impl Reply {
    pub fn status(status: u16, body: &str) -> Reply {
        Reply::Full {
            status,
            headers: vec![("Content-Type".into(), "text/plain".into())],
            body: body.as_bytes().to_vec(),
        }
    }

    pub fn json(body: impl ToString) -> Reply {
        Reply::Full {
            status: 200,
            headers: vec![("Content-Type".into(), "application/json".into())],
            body: body.to_string().into_bytes(),
        }
    }

    pub fn bytes(body: Vec<u8>) -> Reply {
        Reply::Full {
            status: 200,
            headers: vec![("Content-Type".into(), "application/octet-stream".into())],
            body,
        }
    }

    pub fn with_header(mut self, name: &str, value: &str) -> Reply {
        if let Reply::Full { headers, .. } = &mut self {
            headers.push((name.to_string(), value.to_string()));
        }
        self
    }
}

type Handler = dyn Fn(&Req) -> Reply + Send + Sync;

pub struct Mock {
    pub addr: SocketAddr,
    requests: Arc<Mutex<Vec<Req>>>,
    stop: Arc<AtomicBool>,
}

impl Mock {
    pub fn start(handler: impl Fn(&Req) -> Reply + Send + Sync + 'static) -> Mock {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler: Arc<Handler> = Arc::new(handler);

        {
            let requests = requests.clone();
            let stop = stop.clone();
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    match listener.accept() {
                        Ok((stream, _)) => {
                            let requests = requests.clone();
                            let stop = stop.clone();
                            let handler = handler.clone();
                            std::thread::spawn(move || {
                                let _ = serve_connection(stream, &requests, &stop, &*handler);
                            });
                        }
                        Err(_) => std::thread::sleep(Duration::from_millis(5)),
                    }
                }
            });
        }

        Mock {
            addr,
            requests,
            stop,
        }
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn requests(&self) -> Vec<Req> {
        self.requests.lock().unwrap().clone()
    }

    /// How many requests had this path.
    pub fn count(&self, path: &str) -> usize {
        self.requests().iter().filter(|r| r.path() == path).count()
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn serve_connection(
    stream: TcpStream,
    requests: &Mutex<Vec<Req>>,
    stop: &AtomicBool,
    handler: &Handler,
) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let mut reader = BufReader::new(stream.try_clone()?);
    let mut stream = stream;

    let mut line = String::new();
    reader.read_line(&mut line)?;
    let mut parts = line.split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Ok(());
    };
    let (method, target) = (method.to_string(), target.to_string());

    let mut headers = Vec::new();
    loop {
        let mut line = String::new();
        reader.read_line(&mut line)?;
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_string(), v.trim().to_string()));
        }
    }

    let length = headers
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case("content-length"))
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body)?;

    let req = Req {
        method,
        target,
        headers,
        body,
    };
    requests.lock().unwrap().push(req.clone());

    match handler(&req) {
        Reply::Full {
            status,
            headers,
            body,
        } => {
            let mut head = format!("HTTP/1.1 {status} Mock\r\n");
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str(&format!(
                "Content-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            ));
            stream.write_all(head.as_bytes())?;
            stream.write_all(&body)?;
        }
        Reply::Raw(bytes) => stream.write_all(&bytes)?,
        Reply::Hang => {
            let started = Instant::now();
            while !stop.load(Ordering::Relaxed) && started.elapsed() < Duration::from_secs(120) {
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        Reply::Stream(total) => {
            stream.write_all(
                b"HTTP/1.1 200 Mock\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n",
            )?;
            let chunk = vec![b' '; 64 * 1024];
            let mut sent = 0;
            while sent < total && !stop.load(Ordering::Relaxed) {
                stream.write_all(&chunk)?;
                sent += chunk.len() as u64;
            }
        }
    }

    stream.flush()
}

/// A response from the hotpot server.
#[derive(Debug)]
pub struct Resp {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Resp {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Send one HTTP request. An `Err` is a connection which failed, was closed
/// without a response, or didn't answer within `timeout`.
pub fn http(
    addr: SocketAddr,
    method: &str,
    target: &str,
    headers: &[(&str, &str)],
    body: &[u8],
    timeout: Duration,
) -> Result<Resp, String> {
    let mut stream = TcpStream::connect(addr).map_err(|e| format!("connect: {e}"))?;
    stream.set_read_timeout(Some(timeout)).unwrap();

    let mut head = format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
    for (k, v) in headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    if !body.is_empty() || method == "POST" {
        head.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    head.push_str("\r\n");
    stream
        .write_all(head.as_bytes())
        .and_then(|_| stream.write_all(body))
        .map_err(|e| format!("write: {e}"))?;

    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .map_err(|e| format!("read: {e}"))?;

    let split = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or_else(|| format!("no response ({} bytes)", raw.len()))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut body = raw[split + 4..].to_vec();

    let mut lines = head.lines();
    let status = lines
        .next()
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|s| s.parse().ok())
        .ok_or("bad status line")?;
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();

    let chunked = headers
        .iter()
        .any(|(k, v)| k.eq_ignore_ascii_case("transfer-encoding") && v.contains("chunked"));
    if chunked {
        body = dechunk(&body);
    }

    Ok(Resp {
        status,
        headers,
        body,
    })
}

fn dechunk(mut raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(end) = raw.windows(2).position(|w| w == b"\r\n") {
        let size = usize::from_str_radix(String::from_utf8_lossy(&raw[..end]).trim(), 16).unwrap();
        if size == 0 {
            break;
        }
        out.extend_from_slice(&raw[end + 2..end + 2 + size]);
        raw = &raw[end + 2 + size + 2..];
    }
    out
}

/// An address nothing listens on, for the services a test doesn't expect to
/// be called. A hotpot which calls one anyway gets "connection refused"
/// rather than reaching the real service.
pub const NOWHERE: &str = "http://127.0.0.1:9";

const ENV_KEYS: &[&str] = &[
    "STRAVA_CLIENT_ID",
    "STRAVA_CLIENT_SECRET",
    "STRAVA_WEBHOOK_SECRET",
    "GARMIN_API_KEY",
    "INTERVALS_ICU_API_KEY",
    "HOTPOT_UPLOAD_TOKEN",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "all_proxy",
];

/// The hotpot binary, with every setting for the outside world cleared, and
/// the three services pointed at [`NOWHERE`] until `env` says otherwise.
pub fn hotpot(db: &Path, env: &[(&str, &str)]) -> Command {
    let mut cmd = Command::new(cargo_bin!());
    for key in ENV_KEYS {
        cmd.env_remove(key);
    }
    cmd.env("HOTPOT_STRAVA_URL", NOWHERE)
        .env("HOTPOT_GARMIN_URL", NOWHERE)
        .env("HOTPOT_INTERVALS_ICU_URL", NOWHERE)
        .envs(env.iter().copied())
        .arg("--db")
        .arg(db);
    cmd
}

/// Run a hotpot command to its end, or kill it after `timeout`. The second
/// value says whether it finished by itself.
pub fn run(mut cmd: Command, timeout: Duration) -> (Output, bool) {
    let mut child = cmd
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let started = Instant::now();
    let mut finished = true;
    while child.try_wait().unwrap().is_none() {
        if started.elapsed() > timeout {
            finished = false;
            child.kill().unwrap();
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }

    (child.wait_with_output().unwrap(), finished)
}

/// A running `hotpot serve` (or `strava-auth`), stopped when dropped.
pub struct Server {
    pub addr: SocketAddr,
    child: Child,
    log_path: PathBuf,
}

impl Server {
    /// `command` is the subcommand and its flags, without the address.
    pub fn start(db: &Path, command: &[&str], env: &[(&str, &str)]) -> Result<Server, String> {
        // Ask the OS for a free port, then hand it to the server.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let addr: SocketAddr = format!("127.0.0.1:{port}").parse().unwrap();

        let log_path = db.with_extension(format!("{port}.log"));
        let log = std::fs::File::create(&log_path).unwrap();

        let mut child = hotpot(db, env)
            .args(command)
            .args(["--host", "127.0.0.1", "--port", &port.to_string()])
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap();

        let started = Instant::now();
        loop {
            if TcpStream::connect(addr).is_ok() {
                return Ok(Server {
                    addr,
                    child,
                    log_path,
                });
            }
            if child.try_wait().unwrap().is_some() || started.elapsed() > Duration::from_secs(20) {
                let _ = child.kill();
                let _ = child.wait();
                return Err(std::fs::read_to_string(&log_path).unwrap_or_default());
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    pub fn get(&self, target: &str) -> Resp {
        self.request("GET", target, &[], b"")
    }

    pub fn post(&self, target: &str, headers: &[(&str, &str)], body: &str) -> Resp {
        self.request("POST", target, headers, body.as_bytes())
    }

    pub fn post_json(&self, target: &str, body: impl ToString) -> Resp {
        self.post(
            target,
            &[("Content-Type", "application/json")],
            &body.to_string(),
        )
    }

    pub fn request(
        &self,
        method: &str,
        target: &str,
        headers: &[(&str, &str)],
        body: &[u8],
    ) -> Resp {
        http(
            self.addr,
            method,
            target,
            headers,
            body,
            Duration::from_secs(60),
        )
        .unwrap_or_else(|e| panic!("{method} {target}: {e}\n{}", self.log()))
    }

    /// Everything the server has written to stdout and stderr.
    pub fn log(&self) -> String {
        std::fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    pub fn is_running(&mut self) -> bool {
        self.child.try_wait().unwrap().is_none()
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Create an empty database.
pub fn init_db(db: &Path) {
    let empty = db.with_extension("empty");
    std::fs::create_dir_all(&empty).unwrap();
    let mut cmd = hotpot(db, &[]);
    cmd.arg("import").arg(&empty);
    let (out, _) = run(cmd, Duration::from_secs(60));
    assert!(out.status.success(), "{out:?}");
}

/// Keys of the stored activities, in the order they were stored.
pub fn stored_files(db: &Path) -> Vec<String> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT file FROM activities ORDER BY id")
        .unwrap();
    let rows = stmt.query_map([], |row| row.get(0)).unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// `key => what it's a duplicate of`, for the keys which weren't stored.
pub fn duplicate_files(db: &Path) -> Vec<(String, String)> {
    let conn = rusqlite::Connection::open(db).unwrap();
    let mut stmt = conn
        .prepare("SELECT file, duplicate_of FROM duplicate_activities ORDER BY file")
        .unwrap();
    let rows = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap();
    rows.map(|r| r.unwrap()).collect()
}

/// A GPX file of `points` points heading north-east from `lat`, `lon`, about
/// 70m apart and 10 seconds apart, starting at `start` (an RFC 3339 time on
/// the hour, such as `2026-03-01T10:00:00Z`).
pub fn gpx(lat: f64, lon: f64, points: usize, start: &str) -> String {
    let hour = &start[..14];
    let mut out = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n\
         <gpx version=\"1.1\" creator=\"test\" xmlns=\"http://www.topografix.com/GPX/1/1\">\n\
         <metadata><time>{start}</time></metadata>\n<trk><name>Test</name><type>ride</type><trkseg>\n"
    );
    for i in 0..points {
        let step = i as f64 * 0.0005;
        out.push_str(&format!(
            "<trkpt lat=\"{:.6}\" lon=\"{:.6}\"><ele>10</ele><time>{hour}{:02}:{:02}Z</time></trkpt>\n",
            lat + step,
            lon + step,
            (i * 10 / 60) % 60,
            (i * 10) % 60,
        ));
    }
    out.push_str("</trkseg></trk></gpx>\n");
    out
}

/// A zip archive holding one file, as Garmin serves downloads.
pub fn zip_of(name: &str, content: &[u8]) -> Vec<u8> {
    let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
    writer
        .start_file(name, zip::write::SimpleFileOptions::default())
        .unwrap();
    writer.write_all(content).unwrap();
    writer.finish().unwrap().into_inner()
}

/// Encode points as a Google polyline with 5 decimal places, as Strava does.
pub fn encode_polyline(points: &[(f64, f64)]) -> String {
    fn encode(mut value: i64, out: &mut String) {
        value = if value < 0 { !(value << 1) } else { value << 1 };
        while value >= 0x20 {
            out.push((((value & 0x1f) | 0x20) as u8 + 63) as char);
            value >>= 5;
        }
        out.push((value as u8 + 63) as char);
    }

    let mut out = String::new();
    let (mut prev_lat, mut prev_lon) = (0, 0);
    for &(lat, lon) in points {
        let (lat, lon) = ((lat * 1e5).round() as i64, (lon * 1e5).round() as i64);
        encode(lat - prev_lat, &mut out);
        encode(lon - prev_lon, &mut out);
        (prev_lat, prev_lon) = (lat, lon);
    }
    out
}

/// The `z/x/y` of the tile holding a point.
pub fn tile_at(lat: f64, lon: f64, z: u32) -> String {
    let n = f64::from(1u32 << z);
    let x = ((lon + 180.0) / 360.0 * n).floor();
    let lat = lat.to_radians();
    let y = ((1.0 - (lat.tan() + 1.0 / lat.cos()).ln() / std::f64::consts::PI) / 2.0 * n).floor();
    format!("{z}/{x}/{y}")
}
