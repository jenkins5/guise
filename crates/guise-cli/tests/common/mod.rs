//! Shared helpers for the integration tests: a `guise serve` process, a tiny HTTP client,
//! a `guise mcp` process with a client at its pipes, and the local servers the tests
//! point browsers at. Everything is synchronous and uses
//! the standard library only, so the tests exercise the real binary over its real API.

#![allow(dead_code)]

use std::collections::HashMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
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
    // Head and body go out together. A server may answer from the head alone and close
    // (a request it turns away), and a body that arrives after that resets the
    // connection, which can take the answer with it.
    let mut request = request.into_bytes();
    request.extend_from_slice(body.unwrap_or_default());
    stream.write_all(&request)?;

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
        let child = stoppable(&mut Command::new(GUISE))
            .arg("serve")
            .args(["--bind", "127.0.0.1:0"])
            .args(args)
            .env("TMPDIR", tmp.path())
            .env("TMP", tmp.path()) // what Windows calls it
            .env("NO_COLOR", "1")
            .env_remove("GUISE_API_TOKEN")
            .env_remove("GUISE_PROFILE_ROOT")
            .env_remove("GUISE_PROXY_CA_FILE")
            .env_remove("GUISE_EXIT_LOOKUP_URL")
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

    /// Sends a request with this server's token and headers of the caller's choosing.
    pub fn request_with(
        &self,
        method: &str,
        path: &str,
        extra: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Response {
        let bearer = self.token.as_ref().map(|token| format!("Bearer {token}"));
        let mut headers = extra.to_vec();
        if let Some(bearer) = &bearer {
            headers.push(("Authorization", bearer.as_str()));
        }
        http(
            self.addr,
            method,
            path,
            &headers,
            body,
            Duration::from_secs(90),
        )
        .unwrap_or_else(|err| panic!("{method} {path}: {err}\n{}", self.log()))
    }

    /// Sends a request to the MCP endpoint the way a client of the current protocol
    /// does: what it speaks is said in the body and again in the headers.
    pub fn mcp(&self, method: &str, params: Value) -> Response {
        let params = with_mcp_meta(params);
        let mut headers = vec![
            ("Content-Type", "application/json"),
            ("Accept", "application/json, text/event-stream"),
            ("MCP-Protocol-Version", MCP_VERSION),
            ("Mcp-Method", method),
        ];
        if let Some(name) = params["name"].as_str() {
            headers.push(("Mcp-Name", name));
        }
        let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
        self.request_with("POST", "/mcp", &headers, Some(body.to_string().as_bytes()))
    }

    /// Calls a tool through the MCP endpoint and returns its result.
    pub fn mcp_call(&self, tool: &str, arguments: Value) -> Value {
        let response = self.mcp(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        assert_eq!(response.status, 200, "{tool}: {}", response.text());
        response.json()["result"].clone()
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

    /// `back`, `forward` or `reload`, without saying anything more.
    pub fn go(&self, session: &str, operation: &str) -> Response {
        self.request("POST", &Self::on_page(session, None, operation), None)
    }

    /// Reads the session's page.
    pub fn read(&self, session: &str, query: &str) -> Value {
        let path = format!("/v1/sessions/{session}/content?{query}");
        let response = self.request("GET", &path, None);
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()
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

    /// The path of an operation on one of the session's pages; `None` is the page the
    /// session started with.
    pub fn on_page(session: &str, page: Option<&str>, operation: &str) -> String {
        match page {
            Some(page) => format!("/v1/sessions/{session}/pages/{page}/{operation}"),
            None => format!("/v1/sessions/{session}/{operation}"),
        }
    }

    /// Evaluates an expression in one of the session's pages, or in one of its frames.
    pub fn eval_in(
        &self,
        session: &str,
        page: Option<&str>,
        frame: Option<&str>,
        expression: &str,
    ) -> Value {
        let mut body = json!({ "expression": expression });
        if let Some(frame) = frame {
            body["frame"] = json!(frame);
        }
        let response = self.request("POST", &Self::on_page(session, page, "eval"), Some(&body));
        assert_eq!(response.status, 200, "eval failed: {}", response.text());
        response.json()["value"].clone()
    }

    /// The session's pages.
    pub fn pages(&self, session: &str) -> Vec<Value> {
        let response = self.request("GET", &format!("/v1/sessions/{session}/pages"), None);
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()["pages"]
            .as_array()
            .expect("a list of pages")
            .clone()
    }

    /// The frames of one of the session's pages.
    pub fn frames(&self, session: &str, page: Option<&str>) -> Vec<Value> {
        let response = self.request("GET", &Self::on_page(session, page, "frames"), None);
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()["frames"]
            .as_array()
            .expect("a list of frames")
            .clone()
    }

    /// Acts on an element of the session's first page.
    pub fn element(&self, session: &str, body: Value) -> Response {
        self.request(
            "POST",
            &format!("/v1/sessions/{session}/element"),
            Some(&body),
        )
    }

    /// Acts on an element and expects that to work.
    pub fn on_element(&self, session: &str, body: Value) -> Value {
        let done = self.element(session, body.clone());
        assert_eq!(done.status, 200, "{body}: {}", done.text());
        done.json()
    }

    /// Describes one of the session's pages; `query` starts with a `?` or is empty.
    pub fn snapshot(&self, session: &str, page: Option<&str>, query: &str) -> Value {
        let path = Self::on_page(session, page, "snapshot") + query;
        let taken = self.request("GET", &path, None);
        assert_eq!(taken.status, 200, "{}", taken.text());
        taken.json()
    }

    /// All cookies of the session.
    /// Hands the session a file.
    pub fn hand(&self, session: &str, name: &str, content: &[u8]) -> Response {
        let path = format!("/v1/sessions/{session}/files/{name}");
        self.request_with("PUT", &path, &[], Some(content))
    }

    /// The answer to a request about the session's downloads (`/1`, `/1/file`, ...).
    pub fn download(&self, session: &str, rest: &str) -> Response {
        let path = format!("/v1/sessions/{session}/downloads{rest}");
        self.request("GET", &path, None)
    }

    pub fn cookies(&self, session: &str) -> Vec<Value> {
        let response = self.request("GET", &format!("/v1/sessions/{session}/cookies"), None);
        assert_eq!(response.status, 200, "{}", response.text());
        response.json()["cookies"]
            .as_array()
            .expect("a list of cookies")
            .clone()
    }

    /// Adds cookies to the session.
    pub fn set_cookies(&self, session: &str, cookies: Value) -> Response {
        self.request(
            "POST",
            &format!("/v1/sessions/{session}/cookies"),
            Some(&json!({ "cookies": cookies })),
        )
    }

    /// What `GET /v1/sessions` says about one session.
    pub fn summary(&self, session: &str) -> Value {
        let listed = self.request("GET", "/v1/sessions", None).json();
        listed
            .as_array()
            .expect("a list of sessions")
            .iter()
            .find(|summary| summary["session_id"] == session)
            .cloned()
            .expect("the session is listed")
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

    /// The browsers the server is running.
    #[cfg(unix)]
    pub fn browsers(&self) -> Vec<u32> {
        let server = self.child.as_ref().expect("still running").id();
        let mut running = processes();
        running.retain(|(_, parent, ..)| *parent == server);
        running.into_iter().map(|(pid, ..)| pid).collect()
    }

    /// The processes its browsers run pages in.
    #[cfg(unix)]
    pub fn renderers(&self) -> Vec<u32> {
        let browsers = self.browsers();
        let mut running = processes();
        running.retain(|(_, _, group, command)| {
            browsers.contains(group) && command.contains("--type=renderer")
        });
        running.into_iter().map(|(pid, ..)| pid).collect()
    }

    pub fn close(&self, session: &str) -> Response {
        self.request("DELETE", &format!("/v1/sessions/{session}"), None)
    }

    /// Profile directories of sessions that are still on disk.
    pub fn profile_dirs(&self) -> Vec<PathBuf> {
        profile_dirs_in(self.tmp.path())
    }

    /// Asks the server to shut down the way Ctrl-C does and returns its exit code.
    pub fn stop(&mut self) -> Option<i32> {
        let mut child = self.child.take()?;
        interrupt(&mut child);
        exit_code_within(&mut child, Duration::from_secs(30))
    }
}

/// The profile directories of sessions under a process's `TMPDIR`.
fn profile_dirs_in(tmp: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(tmp)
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

/// Waits for a process to end and returns its exit code; `None` when it had to be killed
/// or was ended by a signal.
fn exit_code_within(child: &mut Child, within: Duration) -> Option<i32> {
    let deadline = Instant::now() + within;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.code(),
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(25));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// The MCP protocol version the tests speak when they speak the current one.
pub const MCP_VERSION: &str = "2026-07-28";

/// Parameters with what a request of the current MCP version says about itself.
pub fn with_mcp_meta(mut params: Value) -> Value {
    params["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": MCP_VERSION,
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    params
}

/// The text of a tool's result, which has to be its only content.
pub fn tool_text(result: &Value) -> String {
    assert_eq!(
        result["content"].as_array().map(Vec::len),
        Some(1),
        "{result}"
    );
    assert_eq!(result["content"][0]["type"], "text", "{result}");
    result["content"][0]["text"]
        .as_str()
        .expect("text")
        .to_string()
}

/// The JSON a tool answered with. A tool that failed fails the test with what it said.
pub fn tool_json(result: &Value) -> Value {
    let text = tool_text(result);
    assert_eq!(result["isError"], false, "the tool failed: {text}");
    serde_json::from_str(&text).unwrap_or_else(|_| panic!("not JSON: {text}"))
}

/// What a tool that failed told the model.
pub fn tool_error(result: &Value) -> String {
    assert_eq!(result["isError"], true, "the tool did not fail: {result}");
    tool_text(result)
}

/// A running `guise mcp` and the client at the other end of its pipes. Dropping it
/// closes the pipes, which ends the process and every browser it started.
pub struct Agent {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    /// Every line of standard output, as it was written.
    lines: Receiver<String>,
    /// The process's `TMPDIR`: the profile directories of its sessions are created here.
    pub tmp: tempfile::TempDir,
    next_id: i64,
}

impl Agent {
    /// Starts a process that is never asked for a session; see [`Server::without_browser`].
    pub fn without_browser(args: &[&str]) -> Agent {
        let mut all = vec!["--browser-path", GUISE];
        all.extend_from_slice(args);
        Self::spawn(&all)
    }

    /// Starts a process for tests that open sessions; see [`Server::with_browser`].
    pub fn with_browser(args: &[&str]) -> Agent {
        let mut all = vec!["--allow-stock-chromium"];
        all.extend_from_slice(args);
        Self::spawn(&all)
    }

    fn spawn(args: &[&str]) -> Agent {
        let tmp = tempfile::tempdir().expect("temporary directory");
        let log = std::fs::File::create(tmp.path().join("guise.log")).expect("log file");
        let mut child = Command::new(GUISE)
            .arg("mcp")
            .args(args)
            .env("TMPDIR", tmp.path())
            .env("TMP", tmp.path()) // what Windows calls it
            .env_remove("GUISE_PROFILE_ROOT")
            .env_remove("GUISE_PROXY_CA_FILE")
            .env_remove("GUISE_EXIT_LOOKUP_URL")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(log)
            .spawn()
            .expect("start guise mcp");
        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("standard output");
        let (written, lines) = channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if written.send(line).is_err() {
                    break;
                }
            }
        });
        Agent {
            child: Some(child),
            stdin,
            lines,
            tmp,
            next_id: 0,
        }
    }

    /// What the process has written to standard error so far: its log.
    pub fn log(&self) -> String {
        std::fs::read_to_string(self.tmp.path().join("guise.log")).unwrap_or_default()
    }

    /// Writes one line to the process as it is.
    pub fn write_line(&mut self, line: &str) {
        let stdin = self.stdin.as_mut().expect("the input is open");
        writeln!(stdin, "{line}").expect("write to guise mcp");
        stdin.flush().expect("write to guise mcp");
    }

    /// The next line the process writes, within the given time. Whatever it writes has
    /// to be a JSON-RPC message: a line that is anything else fails the test.
    pub fn next(&mut self, within: Duration) -> Option<Value> {
        let line = match self.lines.recv_timeout(within) {
            Ok(line) => line,
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => return None,
        };
        let message: Value = serde_json::from_str(&line)
            .unwrap_or_else(|_| panic!("standard output carried something else: {line}"));
        assert_eq!(message["jsonrpc"], "2.0", "{line}");
        Some(message)
    }

    /// Sends a request as it is and returns the id it went out under.
    pub fn send(&mut self, method: &str, params: Value) -> i64 {
        self.next_id += 1;
        let request = json!({
            "jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params,
        });
        self.write_line(&request.to_string());
        self.next_id
    }

    /// Sends a notification, which is not answered.
    pub fn notify(&mut self, method: &str, params: Value) {
        let notification = json!({ "jsonrpc": "2.0", "method": method, "params": params });
        self.write_line(&notification.to_string());
    }

    /// Sends a request as it is and returns its answer.
    pub fn ask_plainly(&mut self, method: &str, params: Value) -> Value {
        let id = self.send(method, params);
        let answer = self
            .next(Duration::from_secs(90))
            .unwrap_or_else(|| panic!("{method} was not answered\n{}", self.log()));
        assert_eq!(answer["id"], id, "{answer}");
        answer
    }

    /// Sends a request of the current protocol version and returns its answer.
    pub fn ask(&mut self, method: &str, params: Value) -> Value {
        self.ask_plainly(method, with_mcp_meta(params))
    }

    /// Calls a tool and returns its result.
    pub fn call(&mut self, tool: &str, arguments: Value) -> Value {
        let answer = self.ask(
            "tools/call",
            json!({ "name": tool, "arguments": arguments }),
        );
        assert!(answer["error"].is_null(), "{tool}: {answer}");
        answer["result"].clone()
    }

    /// Profile directories of sessions that are still on disk.
    pub fn profile_dirs(&self) -> Vec<PathBuf> {
        profile_dirs_in(self.tmp.path())
    }

    /// The id of the process, for sending it a signal.
    pub fn pid(&self) -> u32 {
        self.child.as_ref().expect("still running").id()
    }

    /// Closes the input, which is how a client says it is done, and returns the exit
    /// code of the process.
    pub fn close(&mut self) -> Option<i32> {
        drop(self.stdin.take());
        self.wait()
    }

    /// Waits for the process to end by itself and returns its exit code.
    pub fn wait(&mut self) -> Option<i32> {
        let mut child = self.child.take()?;
        exit_code_within(&mut child, Duration::from_secs(30))
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        self.close();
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

#[cfg(windows)]
fn interrupt(child: &mut Child) {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GenerateConsoleCtrlEvent(event: u32, process_group: u32) -> i32;
    }
    const CTRL_BREAK_EVENT: u32 = 1;
    // Ctrl-C cannot be sent to one process only, or the tests would stop themselves.
    // SAFETY: takes two numbers and touches no memory of this process.
    if unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, child.id()) } == 0 {
        let _ = child.kill();
    }
}

/// Starts `command` so that [`interrupt`] reaches it, and what it starts, alone.
fn stoppable(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
        command.creation_flags(CREATE_NEW_PROCESS_GROUP);
    }
    command
}

/// A program that takes itself for a browser which never gets ready: it answers
/// `--version`, and otherwise notes its process id in the server's `TMPDIR` and sleeps.
#[cfg(unix)]
pub struct StandIn {
    dir: tempfile::TempDir,
}

#[cfg(unix)]
impl StandIn {
    pub fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().expect("temporary directory");
        let script = "#!/bin/sh\n\
                      [ \"$1\" = --version ] && { echo Chromium 148.0.7778.215; exit 0; }\n\
                      echo $$ > \"$TMPDIR/noted\" && mv \"$TMPDIR/noted\" \"$TMPDIR/browser.pid\"\n\
                      exec sleep 300\n";
        let path = dir.path().join("browser");
        std::fs::write(&path, script).expect("write the script");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        Self { dir }
    }

    fn args(&self) -> [String; 3] {
        let path = self.dir.path().join("browser");
        let path = path.to_str().expect("a path in UTF-8").to_string();
        [
            "--allow-stock-chromium".into(),
            "--browser-path".into(),
            path,
        ]
    }

    pub fn serve(&self) -> Server {
        Server::spawn(&self.args().each_ref().map(String::as_str))
    }

    pub fn mcp(&self) -> Agent {
        Agent::spawn(&self.args().each_ref().map(String::as_str))
    }

    /// The process id of the browser that was started last, once there is one.
    pub fn pid(tmp: &Path) -> u32 {
        let noted = tmp.join("browser.pid");
        assert!(
            eventually(Duration::from_secs(20), || noted.exists()),
            "no browser was started"
        );
        let pid = std::fs::read_to_string(noted).expect("read");
        pid.trim().parse().expect("a process id")
    }
}

/// Every process of this machine: its id, its parent's, its group's and its command line.
#[cfg(unix)]
fn processes() -> Vec<(u32, u32, u32, String)> {
    let listed = Command::new("ps")
        .args(["-ax", "-ww", "-o", "pid=,ppid=,pgid=,command="])
        .output()
        .expect("run ps");
    String::from_utf8_lossy(&listed.stdout)
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let mut number = || words.next()?.parse().ok();
            let (pid, parent, group) = (number()?, number()?, number()?);
            Some((pid, parent, group, words.collect::<Vec<_>>().join(" ")))
        })
        .collect()
}

#[cfg(unix)]
pub fn is_running(pid: u32) -> bool {
    processes().iter().any(|(id, ..)| *id == pid)
}

/// Ends a process the way a crash does: with no chance to do anything about it.
#[cfg(unix)]
pub fn kill_at_once(pid: u32) {
    let killed = Command::new("kill")
        .args(["-KILL", &pid.to_string()])
        .status()
        .expect("run kill");
    assert!(killed.success(), "kill {pid}");
}

/// One request a test server received.
#[derive(Debug, Clone)]
pub struct Seen {
    /// The request line, e.g. `GET /headers HTTP/1.1`.
    pub line: String,
    pub headers: HashMap<String, String>,
}

fn read_head(stream: &mut impl Read) -> Option<Seen> {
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

fn respond(stream: &mut impl Write, status: &str, content_type: &str, body: &[u8]) {
    respond_with(stream, status, content_type, "", body);
}

/// Like [`respond`], with more header lines (each ending in `\r\n`).
fn respond_with(
    stream: &mut impl Write,
    status: &str,
    content_type: &str,
    more_headers: &str,
    body: &[u8],
) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\n{more_headers}Content-Length: {}\r\nConnection: close\r\n\r\n",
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
            // Nobody waits for ever on a client that says nothing.
            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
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

/// A page that notes who it is while it loads, before anyone can ask it.
const NOTING_PAGE: &str = r#"<!doctype html><title>/noting</title><body><script>
document.documentElement.dataset.noted = JSON.stringify([
  Intl.DateTimeFormat().resolvedOptions().timeZone, navigator.language, screen.width,
  screen.height, innerWidth, navigator.userAgent, navigator.platform,
  new Date(0).toLocaleString(), navigator.hardwareConcurrency, devicePixelRatio]);
</script>"#;

/// A page with something of everything, much of it hard to get hold of: a button that
/// moves, one that is covered at first, one that comes later, a long way down to another,
/// fields of many kinds, frames in frames, and shadow trees. What was clicked and changed
/// is noted in the `data-log` of the document.
const WORKSHOP_PAGE: &str = r#"<!doctype html><title>Workshop</title>
<h1>Welcome <b>back</b></h1><p>Read <a href="/hello">the terms</a> first.</p>
<label>Email <input id="email" type="email" required value="old@x.y"></label>
<input id="secret" type="password" aria-label="Password">
<textarea id="notes" aria-label="Notes"></textarea>
<div id="rich" contenteditable aria-label="Rich">old text</div>
<input id="fixed" readonly aria-label="Fixed" value="as is">
<input id="day" type="date" aria-label="Day">
<input id="volume" type="range" min="0" max="10" aria-label="Volume">
<label><input id="news" type="checkbox">News</label>
<select id="size" aria-label="Size"><option value="s">Small<option value="m">Medium<option value="l" disabled>Large</select>
<select id="tags" multiple aria-label="Tags"><option>red<option>green<option>blue</select>
<button id="off" disabled>Off</button>
<div id="menu" style="cursor:pointer;width:200px">Open <span>menu</span></div>
<button id="late" style="display:none">Late</button>
<div style="position:relative;width:200px;height:40px"><button id="covered" style="width:200px;height:40px">Covered</button><div id="cover" style="position:absolute;inset:0;background:#ccc">please wait</div></div>
<button id="moving" style="position:relative">Moving</button>
<div id="open"></div><div id="closed"></div>
<iframe name="near" src="/drawer" width="400" height="100"></iframe>
<iframe name="far" src="http://localhost:PORT/chest" width="500" height="250" style="border:3px solid;padding:7px"></iframe>
<div style="height:1800px"></div><button id="low">Low</button>
<iframe name="tall" src="http://localhost:PORT/drawer-deep" width="400" height="1500"></iframe>
<script>
const log = [], note = what => { log.push(what); document.documentElement.dataset.log = JSON.stringify(log); };
addEventListener('click', e => note(`click ${e.composedPath().find(on => on.id)?.id} ${e.isTrusted}`), true);
for (const kind of ['input', 'change']) addEventListener(kind, e => note(`${kind} ${e.target.id} ${e.isTrusted}`), true);
document.getElementById('open').attachShadow({ mode: 'open' }).innerHTML = '<button id="inside">In the open</button>';
document.getElementById('closed').attachShadow({ mode: 'closed' }).innerHTML = '<button id="within">Closed in</button>';
// Begins when it is told to, so that whoever watches does not come late.
addEventListener('begin', () => {
  setTimeout(() => late.style.display = '', 700);
  setTimeout(() => cover.remove(), 700);
  let way = 0;
  const going = setInterval(() => { moving.style.left = (way += 6) + 'px'; if (way > 200) clearInterval(going); }, 20);
});
</script>"#;

/// What is in the frames of the workshop; one of them has it a long way down.
const DRAWER_PAGE: &str = r#"<!doctype html><title>Drawer</title><body style="margin:0"><div style="height:DOWNpx"></div>
<button id="handle">Handle</button> <input id="card" aria-label="Card">
<script>addEventListener('click', e => { if (e.target.id == 'handle') document.documentElement.dataset.pulled = e.isTrusted; });</script>"#;

/// A frame that has another one in it, from the first site again.
const CHEST_PAGE: &str = r#"<!doctype html><title>Chest</title>chest<br><iframe name="nested" src="http://127.0.0.1:PORT/drawer" width="400" height="150"></iframe>"#;

/// A page to get files from and give files to. What the file fields are told is in
/// `dataset.log` of the document they are in.
const DEPOT_PAGE: &str = r#"<!doctype html><title>Depot</title>
<a id="report" href="/report">report</a> <a id="tab" href="/report" target="_blank">in a tab</a>
<a id="big" href="/big">big</a> <a id="endless" href="/endless">endless</a>
<button id="made">made here</button>
<p><input id="one" type="file" aria-label="One">
<label id="styled">Styled <input id="many" type="file" multiple style="display:none"></label>
<button id="fresh">Fresh</button> <button id="later">Later</button> <button id="nothing">Nothing</button>
<input id="stubborn" type="file"> <input id="off" type="file" disabled> <input id="folder" type="file" webkitdirectory>
<div style="position:relative;width:200px;height:30px"><input id="under" type="file" style="width:150px"><div style="position:absolute;inset:0;background:#ccc">Drop here</div></div>
<iframe name="annex" src="http://localhost:PORT/annex" width="400" height="80"></iframe>
<script>NOTING
made.onclick = () => {
  const a = document.createElement('a');
  a.href = URL.createObjectURL(new Blob(['made here'])); a.download = 'made.txt'; a.click();
};
const field = () => { const i = document.createElement('input'); i.type = 'file'; i.id = 'loose'; watch(i); return i; };
fresh.onclick = () => field().click();
later.onclick = () => { const i = field(); setTimeout(() => i.click(), 600); };
stubborn.addEventListener('click', e => e.preventDefault());
document.querySelectorAll('input').forEach(watch);
</script>"#;

/// The frame of the depot, from another site.
const ANNEX_PAGE: &str = r#"<!doctype html><title>Annex</title>
<a id="inner" href="/report">report</a> <input id="there" type="file" aria-label="There">
<script>NOTING
watch(there);
</script>"#;

/// Notes what a file field is told, and what is in the files.
const NOTING_FILES: &str = r#"
const log = [];
const watch = field => { for (const kind of ['click', 'input', 'change', 'cancel']) field.addEventListener(kind, async e => {
  const files = [...field.files];
  const texts = kind == 'change' ? await Promise.all(files.map(f => f.text())) : [];
  log.push([field.id, kind, e.isTrusted, files.map(f => f.name).join(), texts.join()].join(' ').trim());
  document.documentElement.dataset.log = JSON.stringify(log);
}); };"#;

/// A page with frames in it: `/form` from its own site (named `near`), one that is not
/// shown, and `/nest-inner` from another site, which in turn holds `/form` from the first
/// site again (named `deep`). Everything is placed to the pixel, and the page is taller
/// than any window.
const NEST_PAGE: &str = r#"<!doctype html><title>/nest</title><body style="margin:0">
<div style="height:60px">top</div>
<iframe name="near" src="/form" style="display:block;margin-left:40px;border:0;width:360px;height:100px"></iframe>
<iframe name="unseen" src="/hello" style="display:none"></iframe>
<script>
const far = document.createElement('iframe');
far.style = 'display:block;margin-left:30px;border:4px solid gray;width:420px;height:160px';
far.src = 'http://localhost:' + location.port + '/nest-inner';
document.body.appendChild(far);
</script>
<div style="height:2000px"></div>"#;

const NEST_INNER_PAGE: &str = r#"<!doctype html><title>/nest-inner</title><body style="margin:0">
<p style="margin:0;height:25px">inner</p>
<script>
const back = document.createElement('iframe');
back.name = 'deep';
back.style = 'display:block;margin-left:15px;border:0;width:380px;height:100px';
back.src = 'http://127.0.0.1:' + location.port + '/form';
document.body.appendChild(back);
</script>"#;

/// A red pixel.
const PNG: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90, 0x77, 0x53,
    0xDE, 0x00, 0x00, 0x00, 0x0C, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0xF8, 0xCF, 0xC0, 0x00,
    0x00, 0x03, 0x01, 0x01, 0x00, 0xC9, 0xFE, 0x92, 0xEF, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E,
    0x44, 0xAE, 0x42, 0x60, 0x82,
];

/// A page that loads one resource of several kinds, each named after the page, starts
/// a worker that fetches one more, and embeds `/framed` from another site. `PATH`
/// stands for the page's own path. What came of each is left in the `data-` attributes
/// of the document element.
const GALLERY_PAGE: &str = r#"<!doctype html><title>PATH</title>
<link rel="stylesheet" href="PATH.css"><body>
<img id="pic" src="PATH.png">
<script src="PATH.js"></script>
<script>
addEventListener('message', event => { document.documentElement.dataset.framed = event.data; });
const frame = document.createElement('iframe');
frame.src = 'http://localhost:' + location.port + '/framed';
document.body.appendChild(frame);
const note = (what, came) => { document.documentElement.dataset[what] = came; };
fetch('PATH.json').then(r => r.text()).then(t => note('fetched', t), () => note('fetched', 'refused'));
const worker = new Worker('PATH-worker.js');
worker.onmessage = event => note('worker', event.data);
worker.onerror = () => note('worker', 'did not start');
</script>"#;

/// The worker of a gallery: it fetches the file named after it and reports the text.
const GALLERY_WORKER: &str = "fetch(self.location.pathname.replace('.js', '.json'))\
    .then(r => r.text()).then(t => postMessage(t), () => postMessage('refused'));";

/// The page `/gallery` embeds. It tells its parent how wide its picture came out.
const FRAMED_PAGE: &str = r#"<!doctype html><title>/framed</title><body>
<img id="pic" src="/framed.png">
<script>
const pic = document.getElementById('pic');
const tell = () => parent.postMessage(String(pic.naturalWidth), '*');
pic.addEventListener('load', tell); pic.addEventListener('error', tell);
</script>"#;

/// A service worker that answers what it is asked: the value of the expression it is
/// sent, through the port that comes with it.
const ANSWERING_WORKER: &str =
    "onmessage = asked => asked.ports[0].postMessage(new Function('return ' + asked.data)());";

/// Much to read, and much that is not to be: what is hidden, and what is around it.
const LIBRARY_PAGE: &str = r##"<!doctype html><title>Library</title>
<style>.gone { display: none } .unseen { visibility: hidden } .bar a { display: inline-block }
.row { display: flex } .up { white-space: pre-line }</style>
<header><h2>The site</h2><nav class="bar"><a href="/a">Home</a><a href="/b">About</a></nav></header>
<aside>An advertisement</aside>
<main>
<nav><a href="/up">Up</a></nav>
<h1>On   <em>tea</em></h1>
<p>Water &amp; leaves,<br>and <a href="/time?a=1&amp;b=(2)">some <b>time</b></a>, <a href="#more">more</a>.
<span class="gone">hidden</span><span class="unseen">unseen <i style="visibility:visible">seen</i></span></p>
<p></p><script>document.write('<p>Written by a script</p>')</script><noscript>no script</noscript>
<ul><li>Green<ul><li>Sencha</li><li>Matcha</li></ul></li><li><p>Black</p><p>strong</p></li></ul>
<ol start="3"><li>Boil</li><li value="7">Pour</li><li>Wait</li></ol>
<table><caption>Prices</caption><tr><th>Tea</th><th colspan="2">Price</th></tr>
<tr><td rowspan="2"><a href="/s">Sencha</a></td><td>9|5</td><td><del>12</del> 10</td></tr>
<tr><td>8</td><td>x<br>y</td></tr><tr class="gone"><td>none</td></tr></table>
<pre><code class="language-rust">fn pour() {
    // ```
}
</code></pre>
<p>Call <code>pour( )</code> now.</p>
<blockquote><p>Tea is</p><p>good</p></blockquote>
<a href="/card"><div><h3>A card</h3><p>with a text</p></div></a>
<hr><p><img alt="A cup" src="/cup.png"><img src="/framed.png"><a href="/icon" aria-label="Cart"><svg><text>x</text></svg></a></p>
<details><summary>More</summary>folded away</details>
<div style="content-visibility: hidden">not drawn <p>either</p></div>
<div class="row"><span>left</span><span>right</span></div>
<p class="up">one
two</p>
<div id="host"><b slot="in">given</b></div>
<select><option>Hot<option selected>Cold</select><input value="typed"><textarea>drafted</textarea>
<iframe name="inner" src="http://localhost:PORT/hello" width="100" height="40"></iframe>
<table role="presentation"><tr><td>laid</td><td>out</td></tr></table>
</main>
<footer>The end</footer>
<script>host.attachShadow({ mode: 'open' }).innerHTML =
  '<style>p { color: red }</style><p>In the shade: <slot name="in"></slot></p><p id="deep">deep down</p>';</script>"##;

/// A web site for browsers to visit:
///
/// - `/slow?ms=N` answers after `N` milliseconds,
/// - `/missing` answers 404,
/// - `/form` has a text field at (20, 20), 300 by 40 pixels,
/// - `/gallery...` is a page with a picture, a stylesheet, a script and a fetched file
///   (its own path plus `.png`, `.css`, `.js` and `.json`), a worker that fetches one
///   more (`-worker.js` and `-worker.json`) and a frame from another site,
/// - `/noting` notes who the browser is while it loads,
/// - `/answering.js` is a service worker that answers with the value of what it is sent,
/// - `/nest` is a page with frames in it, one inside another and from two sites,
/// - `/depot` is a page with downloads and file fields; `/report` is a small file it links
///   to, `/big` one of 100 MB and `/endless` one that never says its size, both slow,
/// - `/late` is a page with a picture that takes 600 ms to come,
/// - `/library` is a page with much to read in it,
/// - `/turn-...` answers a page the first time, and then what comes after the dash:
///   `nothing` (204), `file` (a download), `error` (503 and no page), `silence` (it
///   hangs up) or `wait` (3 s late),
/// - `/ask` is a form that is sent to `/asked`, which says how it was asked for,
/// - `/where` answers as a lookup service that sees its visitor in Tokyo, and
///   `/where-unsure` as one that knows the address and nothing else,
/// - `/login` sets the cookies `sid` (not readable by scripts) and `visit` (gone when
///   the browser closes), and `/whoami` answers with the cookies it was sent,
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
            let request_cookies = request.headers.get("cookie").cloned();
            let port = stream
                .local_addr()
                .map(|here| here.port().to_string())
                .unwrap_or_default();
            let method = request.line.split(' ').next().unwrap_or("").to_string();
            let came_before = {
                let mut seen = record.lock().unwrap();
                seen.push(request);
                let asked = |seen: &&Seen| seen.line.split(' ').nth(1) == Some(&target);
                seen.iter().filter(asked).count() > 1
            };
            let (path, query) = target.split_once('?').unwrap_or((&target, ""));
            if path == "/slow" {
                let ms = query.strip_prefix("ms=").and_then(|ms| ms.parse().ok());
                std::thread::sleep(Duration::from_millis(ms.unwrap_or(1000)));
            }
            let file = |content_type: &str, body: &[u8]| (content_type.to_string(), body.to_vec());
            let other = match path.rsplit_once('.').map(|(_, extension)| extension) {
                Some("js") if path.ends_with("-worker.js") => {
                    Some(file("text/javascript", GALLERY_WORKER.as_bytes()))
                }
                Some("js") if path == "/answering.js" => {
                    Some(file("text/javascript", ANSWERING_WORKER.as_bytes()))
                }
                Some("png") => Some(file("image/png", PNG)),
                Some("css") => Some(file("text/css", b"body { background: rgb(1, 2, 3); }")),
                Some("js") => Some(file(
                    "text/javascript",
                    b"document.documentElement.dataset.script = 'ran';",
                )),
                Some("json") => Some(file("application/json", b"{\"fetched\": true}")),
                _ => None,
            };
            if let Some((content_type, body)) = other {
                return respond(&mut stream, "200 OK", &content_type, &body);
            }
            match path.strip_prefix("/turn-").filter(|_| came_before) {
                Some("nothing") => {
                    return respond(&mut stream, "204 No Content", "text/html", b"");
                }
                Some("file") => {
                    let named = "Content-Disposition: attachment; filename=turned.txt\r\n";
                    return respond_with(&mut stream, "200 OK", "text/plain", named, b"turned");
                }
                Some("error") => {
                    return respond(&mut stream, "503 Service Unavailable", "text/html", b"");
                }
                Some("silence") => return,
                Some("wait") => std::thread::sleep(Duration::from_secs(3)),
                _ => {}
            }
            if path == "/report" {
                let named = "Content-Disposition: attachment; \
                             filename*=UTF-8''r%C3%A9sum%C3%A9%2F..%2Fx.csv\r\n";
                return respond_with(&mut stream, "200 OK", "text/csv", named, "é,1\n".as_bytes());
            }
            // Comes in pieces of 100 kB, twenty a second, and says its size or not.
            if path == "/big" || path == "/endless" {
                let size = match path {
                    "/big" => "Content-Length: 100000000\r\n",
                    _ => "",
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/zip\r\n\
                     Content-Disposition: attachment; filename=big.zip\r\n{size}Connection: close\r\n\r\n"
                );
                let mut going = stream.write_all(head.as_bytes()).is_ok();
                while going {
                    std::thread::sleep(Duration::from_millis(50));
                    going = stream.write_all(&[b'z'; 100_000]).is_ok();
                }
                return;
            }
            if path == "/where" {
                let tokyo = br#"{"ip":"198.51.100.7","country_code":"JP","timezone":"Asia/Tokyo"}"#;
                return respond(&mut stream, "200 OK", "application/json", tokyo);
            }
            if path == "/where-unsure" {
                let unsure = br#"{"ip":"198.51.100.7","country":"Japan"}"#;
                return respond(&mut stream, "200 OK", "application/json", unsure);
            }
            if path == "/login" {
                let cookies = "Set-Cookie: sid=abc123; Path=/; HttpOnly; SameSite=Lax; Max-Age=3600\r\n\
                               Set-Cookie: visit=first; Path=/\r\n";
                return respond_with(&mut stream, "200 OK", "text/plain", cookies, b"logged in");
            }
            if path == "/whoami" {
                let sent = request_cookies.unwrap_or_default();
                return respond(&mut stream, "200 OK", "text/plain", sent.as_bytes());
            }
            let page = if path == "/form" {
                FORM_PAGE.to_string()
            } else if path.starts_with("/gallery") {
                GALLERY_PAGE.replace("PATH", path)
            } else if path == "/framed" {
                FRAMED_PAGE.to_string()
            } else if path == "/noting" {
                NOTING_PAGE.to_string()
            } else if path == "/workshop" {
                WORKSHOP_PAGE.replace("PORT", &port)
            } else if path == "/depot" {
                DEPOT_PAGE
                    .replace("PORT", &port)
                    .replace("NOTING", NOTING_FILES)
            } else if path == "/library" {
                LIBRARY_PAGE.replace("PORT", &port)
            } else if path == "/late" {
                "<!doctype html><title>Late</title><img src='/slow?ms=600'>".to_string()
            } else if path == "/ask" {
                "<!doctype html><title>Ask</title>\
                 <form method=post action=/asked><input name=q value=tea><button>Ask</button></form>"
                    .to_string()
            } else if path == "/asked" {
                format!("<!doctype html><title>Asked</title><body>{method}")
            } else if path == "/annex" {
                ANNEX_PAGE.replace("NOTING", NOTING_FILES)
            } else if path == "/chest" {
                CHEST_PAGE.replace("PORT", &port)
            } else if path == "/drawer" {
                DRAWER_PAGE.replace("DOWN", "20")
            } else if path == "/drawer-deep" {
                DRAWER_PAGE.replace("DOWN", "1200")
            } else if path == "/nest" {
                NEST_PAGE.to_string()
            } else if path == "/nest-inner" {
                NEST_INNER_PAGE.to_string()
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

    /// How many requests for `path` there have been.
    pub fn count_of(&self, path: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter()
            .filter(|request| request.line.split(' ').nth(1) == Some(path))
            .count()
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
/// remembers what it was sent. `CONNECT` is refused. A request for a path `/where` is
/// answered as a lookup service would that sees its visitor in Berlin: what is reached
/// through this proxy sees another address than what is reached directly.
pub struct FakeProxy {
    pub addr: SocketAddr,
    seen: Arc<Mutex<Vec<Seen>>>,
}

impl FakeProxy {
    pub fn start() -> FakeProxy {
        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let addr = serve(move |mut stream| Self::answer(&mut stream, &record));
        FakeProxy { addr, seen }
    }

    /// The same proxy, spoken to in TLS (an `https://` proxy). Its certificate is for
    /// the address it listens on and comes from an authority made up for the occasion,
    /// whose own certificate is returned as the PEM a `--proxy-ca-file` holds.
    pub fn start_in_tls() -> (FakeProxy, String) {
        use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
        use tokio_rustls::rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
        use tokio_rustls::rustls::{ServerConfig, ServerConnection, StreamOwned};

        let authority_key = KeyPair::generate().expect("a key");
        let mut authority = CertificateParams::default();
        authority
            .distinguished_name
            .push(DnType::CommonName, "guise test authority");
        authority.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let authority_pem = authority
            .self_signed(&authority_key)
            .expect("a certificate")
            .pem();
        let issuer = Issuer::new(authority, authority_key);

        let key = KeyPair::generate().expect("a key");
        let certificate = CertificateParams::new(vec!["127.0.0.1".to_string()])
            .expect("a name")
            .signed_by(&key, &issuer)
            .expect("a certificate");
        let provider = tokio_rustls::rustls::crypto::aws_lc_rs::default_provider();
        let config = ServerConfig::builder_with_provider(Arc::new(provider))
            .with_safe_default_protocol_versions()
            .expect("protocol versions")
            .with_no_client_auth()
            .with_single_cert(
                vec![certificate.der().clone()],
                PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .expect("a certificate that fits its key");
        let config = Arc::new(config);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&seen);
        let addr = serve(move |stream| {
            let Ok(session) = ServerConnection::new(Arc::clone(&config)) else {
                return;
            };
            let mut stream = StreamOwned::new(session, stream);
            Self::answer(&mut stream, &record);
            // The closing message of TLS, and then whatever the client still says:
            // closing on unread bytes would reset the connection and take the answer
            // along.
            stream.conn.send_close_notify();
            let _ = stream.flush();
            let mut rest = [0u8; 1024];
            while matches!(stream.read(&mut rest), Ok(read) if read > 0) {}
        });
        (FakeProxy { addr, seen }, authority_pem)
    }

    fn answer(stream: &mut (impl Read + Write), record: &Mutex<Vec<Seen>>) {
        let Some(request) = read_head(stream) else {
            return;
        };
        let connect = request.line.starts_with("CONNECT ");
        let lookup = request.line.contains("/where ");
        record.lock().unwrap().push(request);
        if connect {
            respond(stream, "502 Bad Gateway", "text/plain", b"");
        } else if lookup {
            let berlin = br#"{"ip":"203.0.113.9","country_code":"DE","timezone":"Europe/Berlin"}"#;
            respond(stream, "200 OK", "application/json", berlin);
        } else {
            let page = b"<!doctype html><title>via proxy</title>via proxy";
            respond(stream, "200 OK", "text/html", page);
        }
    }

    /// How many requests it has been sent.
    pub fn count(&self) -> usize {
        self.seen.lock().unwrap().len()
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
