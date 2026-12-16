//! Shared helpers for the integration tests: a `guise serve` process, a tiny HTTP client
//! and the local servers the tests point browsers at. Everything is synchronous and uses
//! the standard library only, so the tests exercise the real binary over its real API.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// The binary under test, built by Cargo for this test run.
pub const GUISE: &str = env!("CARGO_BIN_EXE_guise");

/// An HTTP response, read to its end.
pub struct Response {
    pub status: u16,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    /// The body as JSON; `Null` when it is empty or not JSON.
    pub fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap_or(Value::Null)
    }

    /// The `error` text of an API error answer.
    pub fn error(&self) -> String {
        self.json()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }
}

/// Sends one HTTP/1.1 request on a connection of its own and reads the whole answer.
pub fn http(
    addr: SocketAddr,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: Option<&[u8]>,
    timeout: Duration,
) -> std::io::Result<Response> {
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_secs(5))?;
    stream.set_read_timeout(Some(timeout))?;
    let mut request = format!("{method} {path} HTTP/1.1\r\nConnection: close\r\n");
    if !headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("host"))
    {
        request.push_str(&format!("Host: {addr}\r\n"));
    }
    for (name, value) in headers {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    if let Some(body) = body {
        request.push_str(&format!("Content-Length: {}\r\n", body.len()));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    if let Some(body) = body {
        stream.write_all(body)?;
    }

    let mut raw = Vec::new();
    stream.read_to_end(&mut raw)?;
    let split = find(&raw, b"\r\n\r\n")
        .ok_or_else(|| std::io::Error::other("response without a header block"))?;
    let head = String::from_utf8_lossy(&raw[..split]).into_owned();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse().ok())
        .ok_or_else(|| std::io::Error::other("response without a status line"))?;
    let headers: HashMap<String, String> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let mut body = raw[split + 4..].to_vec();
    if headers
        .get("transfer-encoding")
        .is_some_and(|value| value.eq_ignore_ascii_case("chunked"))
    {
        body = unchunk(&body);
    }
    Ok(Response {
        status,
        headers,
        body,
    })
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn unchunk(mut data: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    while let Some(line_end) = find(data, b"\r\n") {
        let size = std::str::from_utf8(&data[..line_end])
            .ok()
            .and_then(|line| usize::from_str_radix(line.split(';').next()?.trim(), 16).ok())
            .unwrap_or(0);
        let start = line_end + 2;
        if size == 0 || data.len() < start + size {
            break;
        }
        out.extend_from_slice(&data[start..start + size]);
        data = &data[(start + size + 2).min(data.len())..];
    }
    out
}

/// A running `guise serve`. Dropping it stops the server and with it every browser it
/// started, also when a test fails half-way.
pub struct Server {
    child: Option<Child>,
    pub addr: SocketAddr,
    /// The server's `TMPDIR`: the profile directories of its sessions are created here.
    pub tmp: tempfile::TempDir,
    token: Option<String>,
}

impl Server {
    /// Starts a server that is never asked for a session. It is given a path that exists
    /// and is executable but is no browser (guise itself, which rejects a browser's
    /// switches and exits), so it starts on machines without one.
    pub fn without_browser(args: &[&str]) -> Server {
        let mut all = vec!["--browser-path", GUISE];
        all.extend_from_slice(args);
        Self::spawn(&all)
    }

    /// Starts a server for tests that open sessions. The browser is the one in
    /// `GUISE_BROWSER_PATH`, or else the first one found installed; stock Chrome is
    /// accepted so that the suite runs wherever any Chromium is present.
    pub fn with_browser(args: &[&str]) -> Server {
        let mut all = vec!["--allow-stock-chromium"];
        all.extend_from_slice(args);
        Self::spawn(&all)
    }

    fn spawn(args: &[&str]) -> Server {
        let tmp = tempfile::tempdir().expect("temporary directory");
        let log = std::fs::File::create(tmp.path().join("guise.log")).expect("log file");
        let token = args
            .iter()
            .position(|arg| *arg == "--api-token")
            .map(|at| args[at + 1].to_string());
        // Port 0: the system picks a free port and the server logs which. Choosing one
        // here first would race with the other tests doing the same.
        let child = Command::new(GUISE)
            .arg("serve")
            .args(["--bind", "127.0.0.1:0"])
            .args(args)
            .env("TMPDIR", tmp.path())
            .env("NO_COLOR", "1")
            .env_remove("GUISE_API_TOKEN")
            .env_remove("GUISE_PROFILE_ROOT")
            .stdin(Stdio::null())
            .stdout(log.try_clone().expect("log handle"))
            .stderr(log)
            .spawn()
            .expect("start guise serve");
        let mut server = Server {
            child: Some(child),
            addr: SocketAddr::from(([127, 0, 0, 1], 0)),
            tmp,
            token,
        };

        let deadline = Instant::now() + Duration::from_secs(20);
        loop {
            if let Some(addr) = listening_address(&server.log()) {
                server.addr = addr;
                let up = http(addr, "GET", "/health", &[], None, Duration::from_secs(2))
                    .is_ok_and(|response| response.status == 200);
                if up {
                    return server;
                }
            }
            assert!(
                Instant::now() < deadline,
                "guise serve did not come up:\n{}",
                server.log()
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Everything the server has logged so far.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("guise.log")).unwrap_or_default()
    }

    /// Sends a request with this server's token, if it has one.
    pub fn request(&self, method: &str, path: &str, body: Option<&Value>) -> Response {
        self.request_within(method, path, body, Duration::from_secs(90))
    }

    pub fn request_within(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: Duration,
    ) -> Response {
        let bearer = self.token.as_ref().map(|token| format!("Bearer {token}"));
        let mut headers = Vec::new();
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer.as_str()));
        }
        let body = body.map(|value| value.to_string().into_bytes());
        if body.is_some() {
            headers.push(("Content-Type", "application/json"));
        }
        http(self.addr, method, path, &headers, body.as_deref(), timeout)
            .unwrap_or_else(|err| panic!("{method} {path}: {err}\n{}", self.log()))
    }

    /// Opens a session and returns its id with the whole answer.
    pub fn open(&self, body: Value) -> (String, Value) {
        let response = self.request("POST", "/v1/sessions", Some(&body));
        assert_eq!(
            response.status,
            201,
            "session was not created: {}\n{}",
            response.text(),
            self.log()
        );
        let created = response.json();
        let id = created["session_id"]
            .as_str()
            .expect("session_id")
            .to_string();
        (id, created)
    }

    pub fn navigate(&self, session: &str, url: &str) -> Response {
        self.navigate_with(session, json!({ "url": url }))
    }

    pub fn navigate_with(&self, session: &str, body: Value) -> Response {
        self.request(
            "POST",
            &format!("/v1/sessions/{session}/navigate"),
            Some(&body),
        )
    }

    /// Evaluates an expression in the session's page and returns its value. A promise is
    /// awaited.
    pub fn eval(&self, session: &str, expression: &str) -> Value {
        let response = self.request(
            "POST",
            &format!("/v1/sessions/{session}/eval"),
            Some(&json!({ "expression": expression })),
        );
        assert_eq!(response.status, 200, "eval failed: {}", response.text());
        response.json()["value"].clone()
    }

    /// The dialogs the session's pages have opened so far.
    pub fn dialogs(&self, session: &str) -> Vec<Value> {
        let response = self.request("GET", &format!("/v1/sessions/{session}/dialogs"), None);
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()["dialogs"]
            .as_array()
            .expect("a list of dialogs")
            .clone()
    }

    pub fn close(&self, session: &str) -> Response {
        self.request("DELETE", &format!("/v1/sessions/{session}"), None)
    }

    /// Profile directories of sessions that are still on disk.
    pub fn profile_dirs(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.tmp.path())
            .map(|entries| {
                entries
                    .flatten()
                    .map(|entry| entry.path())
                    .filter(|path| {
                        path.file_name()
                            .and_then(|name| name.to_str())
                            .is_some_and(|name| name.starts_with("guise-profile-"))
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Asks the server to shut down the way Ctrl-C does and returns its exit code.
    pub fn stop(&mut self) -> Option<i32> {
        let mut child = self.child.take()?;
        interrupt(&mut child);
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.code(),
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        }
    }
}

/// The address in the server's `guise control server listening bind=127.0.0.1:PORT` line.
fn listening_address(log: &str) -> Option<SocketAddr> {
    let line = log
        .lines()
        .find(|line| line.contains("control server listening"))?;
    let bind = line.split("bind=").nth(1)?;
    bind.split_whitespace().next()?.parse().ok()
}

impl Drop for Server {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(unix)]
fn interrupt(child: &mut Child) {
    // SIGINT lets the server close its browsers; killing it outright would orphan them.
    let _ = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
}

#[cfg(not(unix))]
fn interrupt(child: &mut Child) {
    let _ = child.kill();
}

/// One request a test server received.
#[derive(Debug, Clone)]
pub struct Seen {
    /// The request line, e.g. `GET /headers HTTP/1.1`.
    pub line: String,
    pub headers: HashMap<String, String>,
}

fn read_head(stream: &mut TcpStream) -> Option<Seen> {
    stream
        .set_read_timeout(Some(Duration::from_secs(10)))
        .ok()?;
    let mut raw = Vec::new();
    let mut chunk = [0u8; 2048];
    while find(&raw, b"\r\n\r\n").is_none() {
        let read = stream.read(&mut chunk).ok()?;
        if read == 0 || raw.len() > 64 * 1024 {
            return None;
        }
        raw.extend_from_slice(&chunk[..read]);
    }
    let head = String::from_utf8_lossy(&raw).into_owned();
    let mut lines = head.split("\r\n");
    let line = lines.next()?.to_string();
    let headers = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    Some(Seen { line, headers })
}

fn respond(stream: &mut TcpStream, status: &str, content_type: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

/// Accepts connections on a loopback port and hands each to `handle` on its own thread,
/// until the test process exits.
fn serve(handle: impl Fn(TcpStream) + Send + Sync + 'static) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").expect("listen on loopback");
    let addr = listener.local_addr().expect("listening address");
    let handle = Arc::new(handle);
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            let handle = Arc::clone(&handle);
            std::thread::spawn(move || handle(stream));
        }
    });
    addr
}

/// A text field at a known place, and a count of the clicks the page saw.
const FORM_PAGE: &str = r#"<!doctype html><title>/form</title><body style="margin:0">
<input id="q" style="position:fixed;left:20px;top:20px;width:300px;height:40px">
<script>document.documentElement.dataset.clicks = 0;
addEventListener('click', () => document.documentElement.dataset.clicks++);</script>"#;

/// A web site for browsers to visit:
///
/// - `/slow?ms=N` answers after `N` milliseconds,
/// - `/missing` answers 404,
/// - `/form` has a text field at (20, 20), 300 by 40 pixels,
/// - every other path answers a small page titled after the path.
pub struct Origin {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl Origin {
    pub fn start() -> Origin {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let addr = serve(move |mut stream| {
            let Some(request) = read_head(&mut stream) else {
                return;
            };
            let target = request.line.split(' ').nth(1).unwrap_or("/").to_string();
            record.lock().unwrap().push(request);
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            if path == "/slow" {
                let ms = query.strip_prefix("ms=").and_then(|ms| ms.parse().ok());
                std::thread::sleep(Duration::from_millis(ms.unwrap_or(1000)));
            }
            let page = if path == "/form" {
                FORM_PAGE.to_string()
            } else {
                format!("<!doctype html><title>{path}</title><body><p>{path}</p>")
            };
            let status = if path == "/missing" {
                "404 Not Found"
            } else {
                "200 OK"
            };
            respond(
                &mut stream,
                status,
                "text/html; charset=utf-8",
                page.as_bytes(),
            );
        });
        Origin { addr, seen }
    }

    pub fn url(&self, path: &str) -> String {
        format!("http://{}{path}", self.addr)
    }

    /// The same site under another host name, which makes it another site to a browser.
    pub fn url_on_localhost(&self, path: &str) -> String {
        format!("http://localhost:{}{path}", self.addr.port())
    }

    /// Headers of the most recent request for `path`.
    pub fn headers_of(&self, path: &str) -> Option<HashMap<String, String>> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .rev()
            .find(|request| request.line.split(' ').nth(1) == Some(path))
            .map(|request| request.headers.clone())
    }
}

/// A server that reads each request and hangs up without answering. Unlike a port that
/// merely looks free, it cannot be taken by something else while a test runs.
pub fn dead_end() -> SocketAddr {
    serve(|mut stream| {
        // Closing with the request unread would reset the connection instead of ending it.
        let _ = read_head(&mut stream);
    })
}

/// An HTTP proxy that answers every plain request itself with the text `via proxy` and
/// remembers what it was sent. `CONNECT` is refused.
pub struct FakeProxy {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeProxy {
    pub fn start() -> FakeProxy {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let addr = serve(move |mut stream| {
            let Some(request) = read_head(&mut stream) else {
                return;
            };
            let connect = request.line.starts_with("CONNECT ");
            record.lock().unwrap().push(request);
            if connect {
                respond(&mut stream, "502 Bad Gateway", "text/plain", b"");
            } else {
                let page = b"<!doctype html><title>via proxy</title>via proxy";
                respond(&mut stream, "200 OK", "text/html", page);
            }
        });
        FakeProxy { addr, seen }
    }

    /// The most recent request whose request line contains `needle`.
    pub fn request_for(&self, needle: &str) -> Option<Seen> {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .rev()
            .find(|request| request.line.contains(needle))
            .cloned()
    }
}

/// Width and height of a PNG image, or `None` if the bytes are not one.
pub fn png_size(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.len() < 24 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
        return None;
    }
    let field = |at: usize| u32::from_be_bytes(bytes[at..at + 4].try_into().unwrap());
    Some((field(16), field(20)))
}

/// Polls `condition` until it holds or `within` has passed.
pub fn eventually(within: Duration, mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + within;
    loop {
        if condition() {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}
