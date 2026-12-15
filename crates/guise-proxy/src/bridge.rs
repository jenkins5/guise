use std::future::Future;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::{debug, warn};
use url::{Host, Url};

use crate::config::{ProxyMetrics, ProxyPolicy, UpstreamProxy};

#[derive(Debug, Error)]
pub enum ProxyError {
    #[error("failed to bind local proxy listener: {0}")]
    Bind(#[from] std::io::Error),
    #[error("upstream handshake failed: {0}")]
    Handshake(String),
}

/// Lightweight local HTTP/CONNECT proxy that bridges Chromium traffic to
/// direct, authenticated HTTP, or authenticated SOCKS5 upstreams.
///
/// A request the bridge cannot forward is answered with an HTTP error (`400`, `403`,
/// `502` or `504`) whose `Proxy-Status` header says why; the reason is also kept in
/// [`ProxyMetrics`].
pub struct LocalProxyBridge {
    listen_addr: SocketAddr,
    metrics: Arc<ProxyMetrics>,
    shutdown_tx: watch::Sender<bool>,
    accept_task: Option<JoinHandle<()>>,
}

impl LocalProxyBridge {
    /// Starts the local proxy on an OS-allocated loopback port (`127.0.0.1:0`).
    pub async fn start(upstream: UpstreamProxy, policy: ProxyPolicy) -> Result<Self, ProxyError> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let listen_addr = listener.local_addr()?;
        let metrics = Arc::new(ProxyMetrics::default());
        let (shutdown_tx, mut shutdown_rx) = watch::channel(false);

        let upstream = Arc::new(upstream);
        let policy = Arc::new(policy);
        let task_metrics = Arc::clone(&metrics);

        let accept_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = shutdown_rx.changed() => {
                        if *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _peer)) => {
                                let u = Arc::clone(&upstream);
                                let p = Arc::clone(&policy);
                                let m = Arc::clone(&task_metrics);
                                tokio::spawn(handle_client(stream, u, p, m));
                            }
                            Err(err) => {
                                warn!("proxy accept error: {err}");
                            }
                        }
                    }
                }
            }
        });

        Ok(Self {
            listen_addr,
            metrics,
            shutdown_tx,
            accept_task: Some(accept_task),
        })
    }

    pub fn listen_addr(&self) -> SocketAddr {
        self.listen_addr
    }

    /// URL suitable for Chromium's `--proxy-server` flag or `Target.createBrowserContext`.
    pub fn chromium_proxy_url(&self) -> String {
        format!("http://{}", self.listen_addr)
    }

    pub fn metrics(&self) -> Arc<ProxyMetrics> {
        Arc::clone(&self.metrics)
    }

    pub async fn shutdown(mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for LocalProxyBridge {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let Some(task) = self.accept_task.take() {
            task.abort();
        }
    }
}

/// Largest request head the bridge accepts.
const MAX_REQUEST_HEAD: usize = 64 * 1024;
/// Largest response head accepted from an upstream proxy answering `CONNECT`.
const MAX_CONNECT_RESPONSE_HEAD: usize = 16 * 1024;
/// Bytes of a response needed to read its status: `HTTP/1.1 407`.
const STATUS_PREFIX_LEN: usize = 12;
/// Longest piece of a request quoted in an error report.
const MAX_QUOTED: usize = 120;

/// Who is to blame for a request the bridge could not forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fault {
    /// The request itself is malformed.
    Request,
    /// The target is on the session's block list.
    Blocked,
    /// The target could not be reached, directly or through the upstream proxy.
    Target,
    /// The configured upstream proxy is unreachable, misbehaves or rejects the
    /// configured credentials.
    Upstream,
}

/// Why the bridge could not forward a request. The browser receives it as an HTTP error
/// response. `detail` never holds credentials.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Failure {
    status: u16,
    /// Error type for the `Proxy-Status` header (RFC 9209).
    kind: &'static str,
    fault: Fault,
    detail: String,
}

impl Failure {
    fn bad_request(detail: String) -> Self {
        Self {
            status: 400,
            kind: "http_request_error",
            fault: Fault::Request,
            detail,
        }
    }

    fn blocked(host: &str) -> Self {
        Self {
            status: 403,
            kind: "http_request_denied",
            fault: Fault::Blocked,
            detail: format!("{} is on this session's block list", quoted(host)),
        }
    }

    /// The response sent to the browser.
    ///
    /// The body is empty on purpose: Chromium renders an error response that has a body
    /// as an ordinary page, so a navigation through a dead proxy would look like it
    /// worked. With an empty body the navigation fails, as it should.
    fn response(&self) -> Vec<u8> {
        let reason = match self.status {
            400 => "Bad Request",
            403 => "Forbidden",
            431 => "Request Header Fields Too Large",
            504 => "Gateway Timeout",
            _ => "Bad Gateway",
        };
        format!(
            "HTTP/1.1 {} {reason}\r\nProxy-Status: guise; error={}; details=\"{}\"\r\n\
             Content-Length: 0\r\nConnection: close\r\n\r\n",
            self.status,
            self.kind,
            header_string(&self.detail),
        )
        .into_bytes()
    }
}

/// The machine a connection is opened to, as it is named in error reports.
struct Hop {
    label: String,
    fault: Fault,
}

impl Hop {
    fn upstream(what: &str, host: &str, port: u16) -> Self {
        Self {
            label: format!("{what} {}", authority(host, port)),
            fault: Fault::Upstream,
        }
    }

    fn target(host: &str, port: u16) -> Self {
        Self {
            label: quoted(&authority(host, port)),
            fault: Fault::Target,
        }
    }

    fn fail(&self, kind: &'static str, detail: String) -> Failure {
        Failure {
            status: 502,
            kind,
            fault: self.fault,
            detail,
        }
    }

    fn timed_out(&self, deadline: Deadline) -> Failure {
        Failure {
            status: 504,
            kind: "connection_timeout",
            fault: self.fault,
            detail: format!(
                "{} did not answer within {} ms",
                self.label, deadline.budget_ms
            ),
        }
    }
}

/// When the bridge gives up on opening a route for a request.
#[derive(Debug, Clone, Copy)]
struct Deadline {
    at: Instant,
    budget_ms: u64,
}

impl Deadline {
    fn after(budget_ms: u64) -> Self {
        Self {
            at: Instant::now() + Duration::from_millis(budget_ms),
            budget_ms,
        }
    }
}

/// A proxy handshake that did not succeed: what the proxy did, phrased to follow its name.
#[derive(Debug)]
struct Refusal {
    kind: &'static str,
    fault: Fault,
    what: String,
}

impl Refusal {
    /// The proxy itself is unusable as configured.
    fn upstream(kind: &'static str, what: impl Into<String>) -> Self {
        Self {
            kind,
            fault: Fault::Upstream,
            what: what.into(),
        }
    }

    /// The proxy works, but would not or could not reach the target.
    fn target(kind: &'static str, what: impl Into<String>) -> Self {
        Self {
            kind,
            fault: Fault::Target,
            what: what.into(),
        }
    }
}

impl From<io::Error> for Refusal {
    fn from(err: io::Error) -> Self {
        let what = if err.kind() == io::ErrorKind::UnexpectedEof {
            "closed the connection during the handshake".to_string()
        } else {
            format!("broke off the handshake: {err}")
        };
        Self::upstream("connection_terminated", what)
    }
}

/// A request head read from the browser, with whatever followed it in the same read.
struct Request {
    buf: Vec<u8>,
    head_len: usize,
}

impl Request {
    fn head(&self) -> &[u8] {
        &self.buf[..self.head_len]
    }

    /// Bytes the browser sent after the head: the start of a body, or of the tunnelled
    /// protocol.
    fn rest(&self) -> &[u8] {
        &self.buf[self.head_len..]
    }
}

async fn handle_client(
    mut client: TcpStream,
    upstream: Arc<UpstreamProxy>,
    policy: Arc<ProxyPolicy>,
    metrics: Arc<ProxyMetrics>,
) {
    let request = match read_request(&mut client).await {
        Ok(Some(request)) => Ok(request),
        // The browser opened a connection it did not use.
        Ok(None) => return,
        Err(failure) => Err(failure),
    };
    metrics.total_requests.fetch_add(1, Ordering::Relaxed);

    let outcome = match request {
        Ok(request) => serve(&mut client, &request, &upstream, &policy, &metrics).await,
        Err(failure) => Err(failure),
    };
    if let Err(failure) = outcome {
        reject(&mut client, &metrics, &failure).await;
    }
}

/// Reads one request head. `Ok(None)` means the browser went away before sending one.
async fn read_request(client: &mut TcpStream) -> Result<Option<Request>, Failure> {
    let mut buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 4096];
    loop {
        match client.read(&mut chunk).await {
            Ok(0) | Err(_) => return Ok(None),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
        if let Some(head_len) = find_header_end(&buf) {
            return Ok(Some(Request { buf, head_len }));
        }
        if buf.len() > MAX_REQUEST_HEAD {
            return Err(Failure {
                status: 431,
                kind: "http_request_error",
                fault: Fault::Request,
                detail: format!("the request head is larger than {MAX_REQUEST_HEAD} bytes"),
            });
        }
    }
}

/// Forwards one request. An `Err` is returned only while nothing has been written to the
/// browser yet, so the caller can still answer with an error response; once relaying has
/// started, a broken connection simply ends it.
async fn serve(
    client: &mut TcpStream,
    request: &Request,
    upstream: &UpstreamProxy,
    policy: &ProxyPolicy,
    metrics: &ProxyMetrics,
) -> Result<(), Failure> {
    let head = std::str::from_utf8(request.head())
        .map_err(|_| Failure::bad_request("the request head is not valid UTF-8".to_string()))?;
    let mut parts = head.lines().next().unwrap_or_default().split_whitespace();
    let (Some(method), Some(target)) = (parts.next(), parts.next()) else {
        return Err(Failure::bad_request(
            "the request line has no method or no target".to_string(),
        ));
    };
    let version = parts.next().unwrap_or("HTTP/1.1");
    let deadline = Deadline::after(policy.connect_timeout_ms);

    if method.eq_ignore_ascii_case("CONNECT") {
        let (host, port) = split_host_port(target, 443)?;
        if policy.is_blocked(&host) {
            return Err(Failure::blocked(&host));
        }
        let (mut remote, early) = open_tunnel(upstream, &host, port, deadline).await?;
        let relayed = async {
            client
                .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                .await?;
            client.write_all(&early).await?;
            remote.write_all(request.rest()).await?;
            tokio::io::copy_bidirectional(&mut *client, &mut remote).await
        }
        .await;
        account(metrics, request.rest().len(), early.len(), relayed);
        return Ok(());
    }

    // Plain HTTP proxy request, e.g. `GET http://example.com/path HTTP/1.1`.
    let (host, port, path) = forward_target(target)?;
    if policy.is_blocked(&host) {
        return Err(Failure::blocked(&host));
    }

    match upstream {
        UpstreamProxy::Http {
            host: proxy_host,
            port: proxy_port,
            username,
            password,
        } => {
            let hop = Hop::upstream("upstream proxy", proxy_host, *proxy_port);
            let mut remote = connect(proxy_host, *proxy_port, &hop, deadline).await?;
            let auth = format_basic_auth(username.as_deref(), password.as_deref());
            let rewritten = proxy_request_head(head, auth.as_deref());
            let sent = async {
                remote.write_all(rewritten.as_bytes()).await?;
                remote.write_all(request.rest()).await
            }
            .await;
            if let Err(err) = sent {
                return Err(hop.fail(
                    "connection_terminated",
                    format!("{} closed the connection: {err}", hop.label),
                ));
            }
            let relayed =
                relay_through_http_proxy(client, &mut remote, &hop, auth.is_some()).await?;
            account(metrics, rewritten.len() + request.rest().len(), 0, relayed);
        }
        UpstreamProxy::Direct | UpstreamProxy::Socks5 { .. } => {
            let (mut remote, _) = open_tunnel(upstream, &host, port, deadline).await?;
            let rewritten = origin_request_head(method, &path, version, head);
            let relayed = async {
                remote.write_all(rewritten.as_bytes()).await?;
                remote.write_all(request.rest()).await?;
                tokio::io::copy_bidirectional(&mut *client, &mut remote).await
            }
            .await;
            account(metrics, rewritten.len() + request.rest().len(), 0, relayed);
        }
    }
    Ok(())
}

/// Answers a request that could not be forwarded, and records why.
async fn reject(client: &mut TcpStream, metrics: &ProxyMetrics, failure: &Failure) {
    if failure.fault == Fault::Blocked {
        metrics.blocked_requests.fetch_add(1, Ordering::Relaxed);
        debug!("proxy bridge blocked a request: {}", failure.detail);
    } else {
        let is_news = metrics.record_failure(&failure.detail);
        // A broken upstream proxy fails every request the same way: say so once, loudly,
        // and keep the repeats quiet.
        if failure.fault == Fault::Upstream && is_news {
            warn!("proxy bridge cannot forward requests: {}", failure.detail);
        } else {
            debug!(
                "proxy bridge could not forward a request: {}",
                failure.detail
            );
        }
    }
    let _ = client.write_all(&failure.response()).await;
    let _ = client.shutdown().await;
}

/// Adds the bytes of a finished relay to the counters: `sent_first` and `received_first`
/// are what went to and came from the upstream side before the relay took over (the
/// request head and whatever arrived with it).
fn account(
    metrics: &ProxyMetrics,
    sent_first: usize,
    received_first: usize,
    relayed: io::Result<(u64, u64)>,
) {
    match relayed {
        Ok((tx, rx)) => {
            metrics
                .bytes_tx
                .fetch_add(tx + sent_first as u64, Ordering::Relaxed);
            metrics
                .bytes_rx
                .fetch_add(rx + received_first as u64, Ordering::Relaxed);
        }
        Err(err) => debug!("proxy relay ended: {err}"),
    }
}

/// Relays a forwarded request through an HTTP upstream proxy, which answers on the same
/// connection either for the origin or for itself.
///
/// Its own refusals are not passed on. A `407` would make the browser ask the user for
/// credentials the bridge never uses, and a connection closed without an answer says
/// nothing at all; both become a [`Failure`] naming the proxy. The start of the response
/// is therefore read here, while the request body keeps flowing the other way.
///
/// Returns the bytes relayed to and from the proxy.
async fn relay_through_http_proxy(
    client: &mut TcpStream,
    remote: &mut TcpStream,
    hop: &Hop,
    has_credentials: bool,
) -> Result<io::Result<(u64, u64)>, Failure> {
    let (mut client_rd, mut client_wr) = client.split();
    let (mut remote_rd, mut remote_wr) = remote.split();

    let upload = async {
        let copied = tokio::io::copy(&mut client_rd, &mut remote_wr).await;
        let _ = remote_wr.shutdown().await;
        copied
    };
    tokio::pin!(upload);
    let mut uploaded: Option<io::Result<u64>> = None;

    let start = {
        let start = read_response_start(&mut remote_rd);
        tokio::pin!(start);
        loop {
            tokio::select! {
                done = &mut upload, if uploaded.is_none() => uploaded = Some(done),
                start = &mut start => break start,
            }
        }
    };
    let start = match start {
        Ok(start) if !start.is_empty() => start,
        Ok(_) => {
            return Err(hop.fail(
                "connection_terminated",
                format!("{} closed the connection without answering", hop.label),
            ));
        }
        Err(err) => {
            return Err(hop.fail(
                "connection_terminated",
                format!(
                    "{} broke the connection without answering: {err}",
                    hop.label
                ),
            ));
        }
    };
    if response_status(&start) == Some(407) {
        return Err(hop.fail(
            "proxy_configuration_error",
            format!("{} {}", hop.label, credentials_refusal(has_credentials)),
        ));
    }

    let download = async {
        client_wr.write_all(&start).await?;
        let copied = tokio::io::copy(&mut remote_rd, &mut client_wr).await?;
        let _ = client_wr.shutdown().await;
        Ok::<u64, io::Error>(start.len() as u64 + copied)
    };
    let (up, down) = match uploaded {
        Some(up) => (up, download.await),
        None => tokio::join!(upload, download),
    };
    Ok(up.and_then(|tx| down.map(|rx| (tx, rx))))
}

/// Reads enough of a response to know its status code; less only if the stream ends.
async fn read_response_start(remote: &mut (impl AsyncRead + Unpin)) -> io::Result<Vec<u8>> {
    let mut start = Vec::with_capacity(4096);
    let mut chunk = [0u8; 4096];
    while start.len() < STATUS_PREFIX_LEN {
        let n = remote.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        start.extend_from_slice(&chunk[..n]);
    }
    Ok(start)
}

/// The status code of an HTTP/1.x response, given at least its first twelve bytes.
fn response_status(start: &[u8]) -> Option<u16> {
    let prefix = start.get(..STATUS_PREFIX_LEN)?;
    if !prefix.starts_with(b"HTTP/1.") || prefix[8] != b' ' {
        return None;
    }
    std::str::from_utf8(&prefix[9..]).ok()?.parse().ok()
}

/// What a proxy that answers `407` did, phrased to follow its name.
fn credentials_refusal(has_credentials: bool) -> &'static str {
    if has_credentials {
        "rejected the configured username and password (HTTP 407)"
    } else {
        "requires a username and password, and none are configured (HTTP 407)"
    }
}

/// Opens a byte stream to `host:port` through the configured upstream. Also returns any
/// bytes of that stream that arrived together with the upstream proxy's answer.
async fn open_tunnel(
    upstream: &UpstreamProxy,
    host: &str,
    port: u16,
    deadline: Deadline,
) -> Result<(TcpStream, Vec<u8>), Failure> {
    match upstream {
        UpstreamProxy::Direct => {
            let hop = Hop::target(host, port);
            Ok((connect(host, port, &hop, deadline).await?, Vec::new()))
        }
        UpstreamProxy::Http {
            host: proxy_host,
            port: proxy_port,
            username,
            password,
        } => {
            let hop = Hop::upstream("upstream proxy", proxy_host, *proxy_port);
            let mut stream = connect(proxy_host, *proxy_port, &hop, deadline).await?;
            let auth = format_basic_auth(username.as_deref(), password.as_deref());
            let target = authority(host, port);
            let early = handshake(
                &hop,
                deadline,
                http_connect(&mut stream, &target, auth.as_deref()),
            )
            .await?;
            Ok((stream, early))
        }
        UpstreamProxy::Socks5 {
            host: proxy_host,
            port: proxy_port,
            username,
            password,
        } => {
            let hop = Hop::upstream("upstream SOCKS5 proxy", proxy_host, *proxy_port);
            let mut stream = connect(proxy_host, *proxy_port, &hop, deadline).await?;
            handshake(
                &hop,
                deadline,
                socks5_connect(
                    &mut stream,
                    host,
                    port,
                    username.as_deref(),
                    password.as_deref(),
                ),
            )
            .await?;
            Ok((stream, Vec::new()))
        }
    }
}

/// Resolves `host` and connects to it, trying each address until `deadline`.
async fn connect(
    host: &str,
    port: u16,
    hop: &Hop,
    deadline: Deadline,
) -> Result<TcpStream, Failure> {
    let attempt = async {
        let addrs = tokio::net::lookup_host((host, port)).await.map_err(|err| {
            hop.fail(
                "dns_error",
                format!("could not resolve {}: {err}", hop.label),
            )
        })?;
        let mut last_error = None;
        for addr in addrs {
            match TcpStream::connect(addr).await {
                Ok(stream) => return Ok(stream),
                Err(err) => last_error = Some(err),
            }
        }
        Err(match last_error {
            Some(err) => hop.fail(
                match err.kind() {
                    io::ErrorKind::ConnectionRefused => "connection_refused",
                    io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
                        "destination_ip_unroutable"
                    }
                    _ => "destination_unavailable",
                },
                format!("could not connect to {}: {err}", hop.label),
            ),
            None => hop.fail(
                "dns_error",
                format!("could not resolve {}: no addresses", hop.label),
            ),
        })
    };
    match tokio::time::timeout_at(deadline.at, attempt).await {
        Ok(result) => result,
        Err(_) => Err(hop.timed_out(deadline)),
    }
}

/// Runs a proxy handshake, giving up at `deadline`: a proxy that accepts the connection
/// and then stays silent must not hold the request forever.
async fn handshake<T>(
    hop: &Hop,
    deadline: Deadline,
    steps: impl Future<Output = Result<T, Refusal>>,
) -> Result<T, Failure> {
    match tokio::time::timeout_at(deadline.at, steps).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(refusal)) => Err(Failure {
            status: 502,
            kind: refusal.kind,
            fault: refusal.fault,
            detail: format!("{} {}", hop.label, refusal.what),
        }),
        Err(_) => Err(hop.timed_out(deadline)),
    }
}

/// Asks an HTTP proxy for a tunnel to `target` (`host:port`). Returns the bytes that
/// followed the proxy's answer, which already belong to the tunnel.
async fn http_connect(
    stream: &mut TcpStream,
    target: &str,
    auth: Option<&str>,
) -> Result<Vec<u8>, Refusal> {
    let mut request = format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n");
    if let Some(auth) = auth {
        request.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes()).await?;

    let mut response = Vec::with_capacity(512);
    let mut chunk = [0u8; 512];
    let head_len = loop {
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::Error::from(io::ErrorKind::UnexpectedEof).into());
        }
        response.extend_from_slice(&chunk[..n]);
        if let Some(head_len) = find_header_end(&response) {
            break head_len;
        }
        if response.len() > MAX_CONNECT_RESPONSE_HEAD {
            return Err(Refusal::upstream(
                "http_protocol_error",
                "answered CONNECT with an oversized response",
            ));
        }
    };

    match response_status(&response) {
        Some(200..=299) => Ok(response.split_off(head_len)),
        Some(407) => Err(Refusal::upstream(
            "proxy_configuration_error",
            credentials_refusal(auth.is_some()),
        )),
        Some(status) => Err(Refusal::target(
            "destination_unavailable",
            format!("answered CONNECT to {} with HTTP {status}", quoted(target)),
        )),
        None => Err(Refusal::upstream(
            "http_protocol_error",
            "did not answer CONNECT with an HTTP response",
        )),
    }
}

/// RFC 1928 + RFC 1929 SOCKS5 handshake asking for a connection to `host:port`.
///
/// A host name is passed on as a name (`ATYP=0x03`), so it is resolved at the proxy's
/// exit and never on this machine; an IP literal is sent as the address it is.
async fn socks5_connect(
    stream: &mut TcpStream,
    host: &str,
    port: u16,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(), Refusal> {
    let has_auth = username.is_some() || password.is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream.write_all(greeting).await?;

    let mut choice = [0u8; 2];
    stream.read_exact(&mut choice).await?;
    if choice[0] != 0x05 {
        return Err(Refusal::upstream(
            "proxy_configuration_error",
            "does not speak SOCKS5",
        ));
    }

    match choice[1] {
        0x00 => {}
        0x02 if has_auth => {
            let user = username.unwrap_or_default().as_bytes();
            let pass = password.unwrap_or_default().as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err(Refusal::upstream(
                    "proxy_configuration_error",
                    "cannot be given a username or password longer than 255 bytes",
                ));
            }
            let mut auth = Vec::with_capacity(3 + user.len() + pass.len());
            auth.push(0x01);
            auth.push(user.len() as u8);
            auth.extend_from_slice(user);
            auth.push(pass.len() as u8);
            auth.extend_from_slice(pass);
            stream.write_all(&auth).await?;

            let mut verdict = [0u8; 2];
            stream.read_exact(&mut verdict).await?;
            if verdict[1] != 0x00 {
                return Err(Refusal::upstream(
                    "proxy_configuration_error",
                    "rejected the configured username and password",
                ));
            }
        }
        0xFF if has_auth => {
            return Err(Refusal::upstream(
                "proxy_configuration_error",
                "accepts neither username/password authentication nor anonymous access",
            ));
        }
        0xFF => {
            return Err(Refusal::upstream(
                "proxy_configuration_error",
                "requires authentication, and no username or password is configured",
            ));
        }
        other => {
            return Err(Refusal::upstream(
                "proxy_configuration_error",
                format!("chose an authentication method that was not offered ({other:#04x})"),
            ));
        }
    }

    let mut request = vec![0x05, 0x01, 0x00];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(addr)) => {
            request.push(0x01);
            request.extend_from_slice(&addr.octets());
        }
        Ok(IpAddr::V6(addr)) => {
            request.push(0x04);
            request.extend_from_slice(&addr.octets());
        }
        Err(_) => {
            let Ok(len) = u8::try_from(host.len()) else {
                return Err(Refusal::target(
                    "destination_not_found",
                    "cannot be asked for a host name longer than 255 bytes",
                ));
            };
            request.push(0x03);
            request.push(len);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).await?;

    let mut reply = [0u8; 4];
    stream.read_exact(&mut reply).await?;
    if reply[1] != 0x00 {
        let (kind, reason) = match reply[1] {
            0x01 => ("destination_unavailable", "general failure"),
            0x02 => (
                "destination_ip_prohibited",
                "not allowed by the proxy's rules",
            ),
            0x03 => ("destination_ip_unroutable", "network unreachable"),
            0x04 => ("destination_ip_unroutable", "host unreachable"),
            0x05 => ("connection_refused", "connection refused"),
            0x06 => ("connection_timeout", "timed out"),
            0x07 => ("destination_unavailable", "command not supported"),
            0x08 => ("destination_unavailable", "address type not supported"),
            _ => ("destination_unavailable", "unknown error"),
        };
        return Err(Refusal::target(
            kind,
            format!(
                "could not connect to {}: {reason} (SOCKS5 reply {})",
                quoted(&authority(host, port)),
                reply[1]
            ),
        ));
    }

    // Drain BND.ADDR + BND.PORT according to ATYP.
    let bound_len = match reply[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            usize::from(len[0]) + 2
        }
        other => {
            return Err(Refusal::upstream(
                "proxy_configuration_error",
                format!("sent a reply with an unknown address type ({other:#04x})"),
            ));
        }
    };
    let mut bound = vec![0u8; bound_len];
    stream.read_exact(&mut bound).await?;

    Ok(())
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

/// `host:port`, with the brackets an IPv6 literal needs there.
fn authority(host: &str, port: u16) -> String {
    if host.contains(':') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

/// A piece of the browser's request, shortened and marked off for an error report.
fn quoted(text: &str) -> String {
    match text.char_indices().nth(MAX_QUOTED) {
        Some((cut, _)) => format!("`{}…`", &text[..cut]),
        None => format!("`{text}`"),
    }
}

/// Makes `text` safe inside a quoted header value: printable ASCII only, with `"` and
/// `\` escaped.
fn header_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '"' | '\\' => {
                out.push('\\');
                out.push(ch);
            }
            ' '..='~' => out.push(ch),
            '…' => out.push_str("..."),
            _ => out.push('?'),
        }
    }
    out
}

/// Splits the target of a `CONNECT` request into a host, without the brackets of an IPv6
/// literal, and a port.
fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), Failure> {
    let malformed = || {
        Failure::bad_request(format!(
            "CONNECT target {} is not a host:port",
            quoted(authority)
        ))
    };
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest.split_once(']').ok_or_else(malformed)?;
        match tail.strip_prefix(':') {
            Some(port) => (host, Some(port)),
            None if tail.is_empty() => (host, None),
            None => return Err(malformed()),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    let port = match port {
        Some(port) => port.parse::<u16>().map_err(|_| malformed())?,
        None => default_port,
    };
    if host.is_empty() {
        return Err(malformed());
    }
    Ok((host.to_string(), port))
}

/// Splits the absolute URL of a forwarded request into the host to connect to (without
/// the brackets of an IPv6 literal), its port, and the path and query to ask it for.
fn forward_target(target: &str) -> Result<(String, u16, String), Failure> {
    let url = Url::parse(target).map_err(|_| {
        Failure::bad_request(format!(
            "request target {} is not an absolute URL; this port is an HTTP proxy, \
             not a web server",
            quoted(target)
        ))
    })?;
    if url.scheme() != "http" {
        return Err(Failure::bad_request(format!(
            "cannot forward a `{}:` request; only http:// requests and CONNECT tunnels \
             are supported",
            url.scheme()
        )));
    }
    let host = match url.host() {
        Some(Host::Ipv6(addr)) => addr.to_string(),
        Some(Host::Ipv4(addr)) => addr.to_string(),
        Some(Host::Domain(name)) if !name.is_empty() => name.to_string(),
        _ => {
            return Err(Failure::bad_request(format!(
                "request target {} has no host",
                quoted(target)
            )));
        }
    };
    let path = match url.query() {
        Some(query) => format!("{}?{query}", url.path()),
        None => url.path().to_string(),
    };
    Ok((host, url.port_or_known_default().unwrap_or(80), path))
}

fn format_basic_auth(username: Option<&str>, password: Option<&str>) -> Option<String> {
    if username.is_none() && password.is_none() {
        return None;
    }
    let creds = format!(
        "{}:{}",
        username.unwrap_or_default(),
        password.unwrap_or_default()
    );
    Some(BASE64.encode(creds.as_bytes()))
}

/// Whether a header line is meant for the bridge itself and must not be passed on.
/// `Proxy-Authorization` is among them: whatever the browser sends there is addressed to
/// the bridge, and neither an origin nor the upstream proxy should see it.
fn is_hop_header(line: &str) -> bool {
    let lower = line.to_ascii_lowercase();
    lower.starts_with("proxy-connection:")
        || lower.starts_with("connection:")
        || lower.starts_with("proxy-authorization:")
}

/// Rewrites the head of a plain HTTP proxy request for the origin: the target becomes a
/// path, hop-by-hop headers go, and `Connection: close` makes each relay serve one
/// request.
fn origin_request_head(method: &str, origin_path: &str, version: &str, raw_head: &str) -> String {
    let mut out = format!("{method} {origin_path} {version}\r\n");
    for line in raw_head.lines().skip(1) {
        if line.is_empty() || is_hop_header(line) {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

/// Rewrites the head of a plain HTTP proxy request for an upstream HTTP proxy: the
/// request line stays, hop-by-hop headers go, and the configured credentials are added.
fn proxy_request_head(raw_head: &str, auth: Option<&str>) -> String {
    let mut out = String::with_capacity(raw_head.len() + 96);
    for (idx, line) in raw_head.lines().enumerate() {
        if line.is_empty() || (idx > 0 && is_hop_header(line)) {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if let Some(auth) = auth {
        out.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    out.push_str("Proxy-Connection: close\r\nConnection: close\r\n\r\n");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc;

    const OK_RESPONSE: &[u8] =
        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\nok";

    async fn bridge_with(upstream: UpstreamProxy, policy: ProxyPolicy) -> LocalProxyBridge {
        LocalProxyBridge::start(upstream, policy)
            .await
            .expect("bridge start")
    }

    async fn bridge(upstream: &str) -> LocalProxyBridge {
        let upstream = match upstream {
            "direct" => UpstreamProxy::Direct,
            url => UpstreamProxy::parse(url).expect("proxy url"),
        };
        let policy = ProxyPolicy {
            connect_timeout_ms: 3_000,
            ..Default::default()
        };
        bridge_with(upstream, policy).await
    }

    /// Sends `request` to the bridge and returns everything it answers before closing.
    async fn ask(bridge: &LocalProxyBridge, request: &[u8]) -> String {
        let mut client = TcpStream::connect(bridge.listen_addr())
            .await
            .expect("connect");
        client.write_all(request).await.expect("write");
        client.shutdown().await.expect("half-close");
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), client.read_to_end(&mut answer))
            .await
            .expect("the bridge answers and closes")
            .expect("read");
        String::from_utf8_lossy(&answer).into_owned()
    }

    fn get(url: &str) -> Vec<u8> {
        format!("GET {url} HTTP/1.1\r\nHost: test\r\n\r\n").into_bytes()
    }

    fn connect_to(target: &str) -> Vec<u8> {
        format!("CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").into_bytes()
    }

    /// A loopback port nothing listens on.
    async fn closed_port() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        listener.local_addr().expect("addr").port()
    }

    async fn read_head(stream: &mut TcpStream) -> Vec<u8> {
        let mut head = Vec::new();
        let mut chunk = [0u8; 4096];
        while find_header_end(&head).is_none() {
            match stream.read(&mut chunk).await {
                Ok(0) | Err(_) => break,
                Ok(n) => head.extend_from_slice(&chunk[..n]),
            }
        }
        head
    }

    async fn drain(stream: &mut TcpStream) {
        let mut sink = [0u8; 4096];
        while matches!(stream.read(&mut sink).await, Ok(n) if n > 0) {}
    }

    /// A server that answers every connection with `answer` once it has read a request
    /// head, and reports each head it saw.
    async fn canned_server_on(
        bind: &str,
        answer: &'static [u8],
    ) -> Option<(u16, mpsc::UnboundedReceiver<String>)> {
        let listener = TcpListener::bind(bind).await.ok()?;
        let port = listener.local_addr().expect("addr").port();
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_tx = seen_tx.clone();
                tokio::spawn(async move {
                    let head = read_head(&mut stream).await;
                    let _ = seen_tx.send(String::from_utf8_lossy(&head).into_owned());
                    let _ = stream.write_all(answer).await;
                    let _ = stream.shutdown().await;
                    drain(&mut stream).await;
                });
            }
        });
        Some((port, seen_rx))
    }

    async fn canned_server(answer: &'static [u8]) -> (u16, mpsc::UnboundedReceiver<String>) {
        canned_server_on("127.0.0.1:0", answer).await.expect("bind")
    }

    /// A server that accepts connections and never says anything.
    async fn silent_server() -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        port
    }

    #[derive(Debug, PartialEq, Eq)]
    struct SocksRequest {
        credentials: Option<(String, String)>,
        atyp: u8,
        addr: Vec<u8>,
        port: u16,
    }

    async fn read_n(stream: &mut TcpStream, n: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0u8; n];
        stream.read_exact(&mut buf).await?;
        Ok(buf)
    }

    async fn socks5_session(
        stream: &mut TcpStream,
        require: Option<(&'static str, &'static str)>,
        reply: u8,
        seen: mpsc::UnboundedSender<SocksRequest>,
    ) -> io::Result<()> {
        let greeting = read_n(stream, 2).await?;
        let methods = read_n(stream, usize::from(greeting[1])).await?;
        let mut credentials = None;
        if let Some((user, pass)) = require {
            if !methods.contains(&0x02) {
                return stream.write_all(&[0x05, 0xFF]).await;
            }
            stream.write_all(&[0x05, 0x02]).await?;
            let ulen = read_n(stream, 2).await?[1];
            let got_user =
                String::from_utf8_lossy(&read_n(stream, usize::from(ulen)).await?).into_owned();
            let plen = read_n(stream, 1).await?[0];
            let got_pass =
                String::from_utf8_lossy(&read_n(stream, usize::from(plen)).await?).into_owned();
            let accepted = got_user == user && got_pass == pass;
            stream.write_all(&[0x01, u8::from(!accepted)]).await?;
            if !accepted {
                return Ok(());
            }
            credentials = Some((got_user, got_pass));
        } else {
            stream.write_all(&[0x05, 0x00]).await?;
        }

        let request = read_n(stream, 4).await?;
        let atyp = request[3];
        let addr = match atyp {
            0x01 => read_n(stream, 4).await?,
            0x04 => read_n(stream, 16).await?,
            _ => {
                let len = read_n(stream, 1).await?[0];
                read_n(stream, usize::from(len)).await?
            }
        };
        let port = read_n(stream, 2).await?;
        let _ = seen.send(SocksRequest {
            credentials,
            atyp,
            addr,
            port: u16::from_be_bytes([port[0], port[1]]),
        });
        stream
            .write_all(&[0x05, reply, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
            .await?;
        if reply == 0x00 {
            read_head(stream).await;
            stream.write_all(OK_RESPONSE).await?;
            stream.shutdown().await?;
            drain(stream).await;
        }
        Ok(())
    }

    /// A SOCKS5 proxy that answers connect requests with `reply` and, when that is
    /// success, plays an origin answering `OK_RESPONSE`.
    async fn socks5_server(
        require: Option<(&'static str, &'static str)>,
        reply: u8,
    ) -> (u16, mpsc::UnboundedReceiver<SocksRequest>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        let (seen_tx, seen_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let seen_tx = seen_tx.clone();
                tokio::spawn(async move {
                    let _ = socks5_session(&mut stream, require, reply, seen_tx).await;
                });
            }
        });
        (port, seen_rx)
    }

    fn proxy_status(answer: &str) -> &str {
        answer
            .lines()
            .find_map(|line| line.strip_prefix("Proxy-Status: "))
            .unwrap_or_default()
    }

    /// Checks that `answer` is the bridge's own empty-bodied error response.
    fn assert_refused(answer: &str, status: &str, error: &str) {
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status}")),
            "{answer}"
        );
        assert!(
            proxy_status(answer).starts_with(&format!("guise; error={error}; details=\"")),
            "{answer}"
        );
        assert!(answer.contains("\r\nContent-Length: 0\r\n"), "{answer}");
        assert!(
            answer.ends_with("\r\n\r\n"),
            "an error response has no body: {answer}"
        );
    }

    #[tokio::test]
    async fn blocks_matching_domains_with_403() {
        let bridge = bridge_with(
            UpstreamProxy::Direct,
            ProxyPolicy {
                blocked_domains: vec!["tracker.example".to_string()],
                ..Default::default()
            },
        )
        .await;

        let answer = ask(&bridge, &connect_to("ads.tracker.example:443")).await;
        assert_refused(&answer, "403 Forbidden", "http_request_denied");
        let answer = ask(&bridge, &get("http://Tracker.Example/pixel")).await;
        assert_refused(&answer, "403 Forbidden", "http_request_denied");

        let metrics = bridge.metrics().snapshot();
        assert_eq!(metrics.blocked_requests, 2);
        assert_eq!(metrics.failed_requests, 0);
        assert_eq!(metrics.last_error, None);

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn relays_connect_tunnel_to_local_echo_server() {
        let echo_listener = TcpListener::bind("127.0.0.1:0").await.expect("bind echo");
        let echo_addr = echo_listener.local_addr().expect("addr");
        tokio::spawn(async move {
            if let Ok((mut s, _)) = echo_listener.accept().await {
                let mut buf = [0u8; 32];
                if let Ok(n) = s.read(&mut buf).await {
                    let _ = s.write_all(&buf[..n]).await;
                }
            }
        });

        let bridge = bridge("direct").await;
        let mut client = TcpStream::connect(bridge.listen_addr())
            .await
            .expect("connect");
        client
            .write_all(&connect_to(&echo_addr.to_string()))
            .await
            .expect("write req");

        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.expect("read resp");
        assert!(std::str::from_utf8(&resp[..n]).unwrap().contains("200"));

        client
            .write_all(b"ping-guise")
            .await
            .expect("write payload");
        let mut echoed = [0u8; 32];
        let m = client.read(&mut echoed).await.expect("read echo");
        assert_eq!(&echoed[..m], b"ping-guise");

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn forwards_plain_requests_and_ipv6_targets_directly() {
        let (port, mut seen) = canned_server(OK_RESPONSE).await;
        let bridge = bridge("direct").await;

        let request = format!(
            "GET http://127.0.0.1:{port}/a/b?q=1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\
             Proxy-Connection: keep-alive\r\nProxy-Authorization: Basic c2VjcmV0\r\n\r\n"
        );
        let answer = ask(&bridge, request.as_bytes()).await;
        assert!(
            answer.starts_with("HTTP/1.1 200 OK") && answer.ends_with("ok"),
            "{answer}"
        );
        let head = seen.recv().await.expect("origin saw the request");
        assert!(head.starts_with("GET /a/b?q=1 HTTP/1.1\r\n"), "{head}");
        assert!(!head.to_ascii_lowercase().contains("proxy-"), "{head}");

        if let Some((port, mut seen)) = canned_server_on("[::1]:0", OK_RESPONSE).await {
            let answer = ask(&bridge, &get(&format!("http://[::1]:{port}/v6"))).await;
            assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
            assert!(seen.recv().await.expect("seen").starts_with("GET /v6 "));
            let request =
                format!("CONNECT [::1]:{port} HTTP/1.1\r\n\r\nGET /tunnel HTTP/1.1\r\n\r\n");
            let answer = ask(&bridge, request.as_bytes()).await;
            assert!(
                answer.starts_with("HTTP/1.1 200 Connection Established"),
                "{answer}"
            );
            assert!(seen.recv().await.expect("seen").starts_with("GET /tunnel "));
        }

        assert_eq!(bridge.metrics().snapshot().failed_requests, 0);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn byte_counters_include_the_request_and_the_whole_response() {
        let (port, _seen) = canned_server(OK_RESPONSE).await;
        let bridge = bridge("direct").await;
        let request = format!("GET http://127.0.0.1:{port}/ HTTP/1.1\r\nHost: h\r\n\r\n");
        ask(&bridge, request.as_bytes()).await;
        // The relay task finishes just after the client has read the last byte.
        let sent = "GET / HTTP/1.1\r\nHost: h\r\nConnection: close\r\n\r\n".len() as u64;
        for _ in 0..100 {
            if bridge.metrics().snapshot().bytes_rx > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let metrics = bridge.metrics().snapshot();
        assert_eq!(metrics.bytes_tx, sent);
        assert_eq!(metrics.bytes_rx, OK_RESPONSE.len() as u64);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn an_unreachable_target_is_answered_with_502() {
        let port = closed_port().await;
        let bridge = bridge("direct").await;

        let answer = ask(&bridge, &connect_to(&format!("127.0.0.1:{port}"))).await;
        assert_refused(&answer, "502 Bad Gateway", "connection_refused");
        let answer = ask(&bridge, &get(&format!("http://127.0.0.1:{port}/"))).await;
        assert_refused(&answer, "502 Bad Gateway", "connection_refused");
        // No resolver has an answer for a label longer than 63 bytes, whatever DNS this
        // machine uses.
        let unresolvable = format!("{}.invalid", "x".repeat(64));
        let answer = ask(&bridge, &connect_to(&format!("{unresolvable}:443"))).await;
        assert_refused(&answer, "502 Bad Gateway", "dns_error");

        let metrics = bridge.metrics().snapshot();
        assert_eq!(metrics.total_requests, 3);
        assert_eq!(metrics.failed_requests, 3);
        let reason = metrics.last_error.expect("reason");
        assert!(reason.starts_with("could not resolve `xxxx"), "{reason}");
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn malformed_requests_are_answered_with_400() {
        let bridge = bridge("direct").await;
        for request in [
            &b"GARBAGE\r\n\r\n"[..],
            b"GET / HTTP/1.1\r\nHost: x\r\n\r\n",
            b"GET https://example.com/ HTTP/1.1\r\n\r\n",
            b"CONNECT example.com:99999 HTTP/1.1\r\n\r\n",
            b"CONNECT :443 HTTP/1.1\r\n\r\n",
            b"CONNECT [::1 HTTP/1.1\r\n\r\n",
            b"GET http://x/ HTTP/1.1\r\nX-Bytes: \xff\xfe\r\n\r\n",
        ] {
            let answer = ask(&bridge, request).await;
            assert_refused(&answer, "400 Bad Request", "http_request_error");
        }
        // Whatever the request held, the header that reports it stays one clean line.
        let answer = ask(
            &bridge,
            "GET caf\u{e9}\"\\\u{7} HTTP/1.1\r\n\r\n".as_bytes(),
        )
        .await;
        assert_refused(&answer, "400 Bad Request", "http_request_error");
        assert!(proxy_status(&answer).contains(r#"`caf?\"\\?`"#), "{answer}");
        assert!(answer.is_ascii(), "{answer}");
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn an_unreachable_upstream_proxy_is_answered_with_502() {
        let port = closed_port().await;
        for scheme in ["http", "socks5"] {
            let bridge = bridge(&format!("{scheme}://user:hunter2@127.0.0.1:{port}")).await;
            for request in [connect_to("example.com:443"), get("http://example.com/")] {
                let answer = ask(&bridge, &request).await;
                assert_refused(&answer, "502 Bad Gateway", "connection_refused");
                assert!(
                    answer.contains(&format!("proxy 127.0.0.1:{port}")),
                    "{answer}"
                );
                assert!(!answer.contains("hunter2"), "{answer}");
            }
            let metrics = bridge.metrics().snapshot();
            assert_eq!(metrics.failed_requests, 2);
            assert!(!metrics.last_error.expect("reason").contains("hunter2"));
            bridge.shutdown().await;
        }
    }

    #[tokio::test]
    async fn an_http_upstream_gets_decoded_credentials_and_bracketed_ipv6_targets() {
        let (port, mut seen) = canned_server(b"HTTP/1.1 200 OK\r\n\r\nEARLY").await;
        let bridge = bridge(&format!("http://user:p%40ss%3Aw%25rd@127.0.0.1:{port}")).await;
        let expected_auth = format!(
            "Proxy-Authorization: Basic {}\r\n",
            BASE64.encode("user:p@ss:w%rd")
        );

        let answer = ask(&bridge, &connect_to("[2001:db8::1]:443")).await;
        // Bytes that arrived with the proxy's answer belong to the tunnel.
        assert_eq!(answer, "HTTP/1.1 200 Connection Established\r\n\r\nEARLY");
        let head = seen.recv().await.expect("seen");
        assert!(
            head.starts_with("CONNECT [2001:db8::1]:443 HTTP/1.1\r\nHost: [2001:db8::1]:443\r\n"),
            "{head}"
        );
        assert!(head.contains(&expected_auth), "{head}");

        let request = b"GET http://example.com/x HTTP/1.1\r\nHost: example.com\r\n\
                        Proxy-Authorization: Basic c3RyYXk=\r\n\r\n";
        let answer = ask(&bridge, request).await;
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        let head = seen.recv().await.expect("seen");
        assert!(
            head.starts_with("GET http://example.com/x HTTP/1.1\r\n"),
            "{head}"
        );
        assert!(head.contains(&expected_auth), "{head}");
        assert_eq!(head.matches("Proxy-Authorization").count(), 1, "{head}");

        assert_eq!(bridge.metrics().snapshot().failed_requests, 0);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn an_http_upstream_on_ipv6_loopback_is_reachable() {
        let Some((port, mut seen)) = canned_server_on("[::1]:0", OK_RESPONSE).await else {
            return; // no IPv6 loopback on this machine
        };
        let bridge = bridge(&format!("http://[::1]:{port}")).await;
        let answer = ask(&bridge, &get("http://example.com/")).await;
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert!(
            seen.recv()
                .await
                .expect("seen")
                .starts_with("GET http://example.com/ ")
        );
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn an_http_upstream_rejecting_the_credentials_is_reported_as_502() {
        let (port, _seen) = canned_server(
            b"HTTP/1.1 407 Proxy Authentication Required\r\n\
              Proxy-Authenticate: Basic realm=\"x\"\r\nContent-Length: 0\r\n\r\n",
        )
        .await;

        let with_credentials = bridge(&format!("http://user:hunter2@127.0.0.1:{port}")).await;
        for request in [connect_to("example.com:443"), get("http://example.com/")] {
            let answer = ask(&with_credentials, &request).await;
            assert_refused(&answer, "502 Bad Gateway", "proxy_configuration_error");
            assert!(
                answer.contains("rejected the configured username and password"),
                "{answer}"
            );
            // A 407 would make the browser ask the user for credentials.
            assert!(!answer.contains("Proxy-Authenticate"), "{answer}");
            assert!(!answer.contains("hunter2"), "{answer}");
        }
        assert_eq!(with_credentials.metrics().snapshot().failed_requests, 2);
        with_credentials.shutdown().await;

        let anonymous = bridge(&format!("http://127.0.0.1:{port}")).await;
        for request in [connect_to("example.com:443"), get("http://example.com/")] {
            let answer = ask(&anonymous, &request).await;
            assert_refused(&answer, "502 Bad Gateway", "proxy_configuration_error");
            assert!(answer.contains("none are configured"), "{answer}");
        }
        anonymous.shutdown().await;
    }

    #[tokio::test]
    async fn an_http_upstream_refusing_or_dropping_a_request_is_reported_as_502() {
        let (port, _seen) =
            canned_server(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n").await;
        let refusing = bridge(&format!("http://127.0.0.1:{port}")).await;
        let answer = ask(&refusing, &connect_to("example.com:443")).await;
        assert_refused(&answer, "502 Bad Gateway", "destination_unavailable");
        assert!(
            answer.contains("answered CONNECT to `example.com:443` with HTTP 403"),
            "{answer}"
        );
        // A forwarded request it answers itself is its answer to give.
        let answer = ask(&refusing, &get("http://example.com/")).await;
        assert!(answer.starts_with("HTTP/1.1 403 Forbidden"), "{answer}");
        assert_eq!(refusing.metrics().snapshot().failed_requests, 1);
        refusing.shutdown().await;

        let (port, _seen) = canned_server(b"").await;
        let dropping = bridge(&format!("http://127.0.0.1:{port}")).await;
        for request in [connect_to("example.com:443"), get("http://example.com/")] {
            let answer = ask(&dropping, &request).await;
            assert_refused(&answer, "502 Bad Gateway", "connection_terminated");
        }
        dropping.shutdown().await;

        let (port, _seen) = canned_server(b"220 smtp.example ESMTP\r\n\r\n").await;
        let not_http = bridge(&format!("http://127.0.0.1:{port}")).await;
        let answer = ask(&not_http, &connect_to("example.com:443")).await;
        assert_refused(&answer, "502 Bad Gateway", "http_protocol_error");
        not_http.shutdown().await;
    }

    #[tokio::test]
    async fn a_silent_upstream_proxy_is_answered_with_504() {
        let port = silent_server().await;
        for scheme in ["http", "socks5"] {
            let bridge = bridge_with(
                UpstreamProxy::parse(&format!("{scheme}://127.0.0.1:{port}")).unwrap(),
                ProxyPolicy {
                    connect_timeout_ms: 300,
                    ..Default::default()
                },
            )
            .await;
            let started = std::time::Instant::now();
            let answer = ask(&bridge, &connect_to("example.com:443")).await;
            assert_refused(&answer, "504 Gateway Timeout", "connection_timeout");
            assert!(answer.contains("did not answer within 300 ms"), "{answer}");
            assert!(started.elapsed() < Duration::from_secs(3));
            bridge.shutdown().await;
        }
    }

    #[tokio::test]
    async fn a_request_body_flows_while_the_http_upstream_has_not_answered_yet() {
        // An upstream that reads the whole body before it answers: the bridge has to keep
        // relaying the upload while it waits for the start of the response.
        const BODY_LEN: usize = 4 * 1024 * 1024;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let head = read_head(&mut stream).await;
            let head_len = find_header_end(&head).expect("head");
            let mut received = head.len() - head_len;
            let mut chunk = vec![0u8; 64 * 1024];
            while received < BODY_LEN {
                match stream.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => received += n,
                }
            }
            let body = received.to_string();
            let answer = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(answer.as_bytes()).await;
            let _ = stream.shutdown().await;
            drain(&mut stream).await;
        });

        let bridge = bridge(&format!("http://127.0.0.1:{port}")).await;
        let mut client = TcpStream::connect(bridge.listen_addr())
            .await
            .expect("connect");
        let head = format!(
            "POST http://example.com/upload HTTP/1.1\r\nContent-Length: {BODY_LEN}\r\n\r\n"
        );
        client.write_all(head.as_bytes()).await.expect("head");
        client.write_all(&vec![b'x'; BODY_LEN]).await.expect("body");
        // Like a browser, the client keeps its side open until the response is complete.
        let mut answer = Vec::new();
        tokio::time::timeout(Duration::from_secs(20), client.read_to_end(&mut answer))
            .await
            .expect("the response arrives")
            .expect("read");
        let answer = String::from_utf8_lossy(&answer);
        assert!(answer.ends_with(&format!("\r\n\r\n{BODY_LEN}")), "{answer}");
        drop(client);

        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn a_socks5_upstream_gets_decoded_credentials_and_typed_addresses() {
        let (port, mut seen) = socks5_server(Some(("us er", "p@ss:w%rd")), 0x00).await;
        let bridge = bridge(&format!(
            "socks5://us%20er:p%40ss%3Aw%25rd@127.0.0.1:{port}"
        ))
        .await;
        let credentials = Some(("us er".to_string(), "p@ss:w%rd".to_string()));

        // A name is resolved by the proxy, never here.
        let answer = ask(&bridge, &get("http://some-host.example/x")).await;
        assert!(answer.starts_with("HTTP/1.1 200 OK"), "{answer}");
        assert_eq!(
            seen.recv().await.expect("seen"),
            SocksRequest {
                credentials: credentials.clone(),
                atyp: 0x03,
                addr: b"some-host.example".to_vec(),
                port: 80,
            }
        );

        let tunnelled =
            |target: &str| format!("CONNECT {target} HTTP/1.1\r\n\r\nGET / HTTP/1.1\r\n\r\n");
        let answer = ask(&bridge, tunnelled("93.184.216.34:443").as_bytes()).await;
        assert!(
            answer.starts_with("HTTP/1.1 200 Connection Established\r\n\r\nHTTP/1.1 200 OK"),
            "{answer}"
        );
        assert_eq!(
            seen.recv().await.expect("seen"),
            SocksRequest {
                credentials: credentials.clone(),
                atyp: 0x01,
                addr: vec![93, 184, 216, 34],
                port: 443,
            }
        );

        let answer = ask(&bridge, tunnelled("[2001:db8::1]:8443").as_bytes()).await;
        assert!(
            answer.starts_with("HTTP/1.1 200 Connection Established"),
            "{answer}"
        );
        let request = seen.recv().await.expect("seen");
        assert_eq!(request.atyp, 0x04);
        assert_eq!(
            request.addr,
            "2001:db8::1"
                .parse::<std::net::Ipv6Addr>()
                .unwrap()
                .octets()
        );
        assert_eq!(request.port, 8443);

        assert_eq!(bridge.metrics().snapshot().failed_requests, 0);
        bridge.shutdown().await;
    }

    #[tokio::test]
    async fn socks5_refusals_are_answered_with_502() {
        let (port, _seen) = socks5_server(Some(("user", "right")), 0x00).await;
        let wrong = bridge(&format!("socks5://user:hunter2@127.0.0.1:{port}")).await;
        for request in [connect_to("example.com:443"), get("http://example.com/")] {
            let answer = ask(&wrong, &request).await;
            assert_refused(&answer, "502 Bad Gateway", "proxy_configuration_error");
            assert!(
                answer.contains("rejected the configured username and password"),
                "{answer}"
            );
            assert!(!answer.contains("hunter2"), "{answer}");
        }
        wrong.shutdown().await;

        let anonymous = bridge(&format!("socks5://127.0.0.1:{port}")).await;
        let answer = ask(&anonymous, &connect_to("example.com:443")).await;
        assert_refused(&answer, "502 Bad Gateway", "proxy_configuration_error");
        assert!(answer.contains("requires authentication"), "{answer}");
        anonymous.shutdown().await;

        let (port, _seen) = socks5_server(None, 0x05).await;
        let refused = bridge(&format!("socks5://127.0.0.1:{port}")).await;
        let answer = ask(&refused, &connect_to("example.com:443")).await;
        assert_refused(&answer, "502 Bad Gateway", "connection_refused");
        assert!(
            answer.contains(
                "could not connect to `example.com:443`: connection refused (SOCKS5 reply 5)"
            ),
            "{answer}"
        );
        refused.shutdown().await;

        // Something that is not a SOCKS5 proxy: it answers the greeting in HTTP.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let port = listener.local_addr().expect("addr").port();
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let _ = stream.write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n").await;
                drain(&mut stream).await;
            }
        });
        let not_socks = bridge(&format!("socks5://127.0.0.1:{port}")).await;
        let answer = ask(&not_socks, &connect_to("example.com:443")).await;
        assert_refused(&answer, "502 Bad Gateway", "proxy_configuration_error");
        assert!(answer.contains("does not speak SOCKS5"), "{answer}");
        not_socks.shutdown().await;
    }

    #[test]
    fn connect_targets_are_split_into_host_and_port() {
        let split = |target: &str| split_host_port(target, 443).ok();
        assert_eq!(
            split("example.com:8443"),
            Some(("example.com".to_string(), 8443))
        );
        assert_eq!(split("example.com"), Some(("example.com".to_string(), 443)));
        assert_eq!(
            split("[2001:db8::1]:8443"),
            Some(("2001:db8::1".to_string(), 8443))
        );
        assert_eq!(split("[::1]"), Some(("::1".to_string(), 443)));
        for bad in [
            "",
            ":443",
            "[::1",
            "[::1]443",
            "[]:443",
            "example.com:",
            "example.com:https",
        ] {
            assert_eq!(split(bad), None, "{bad}");
        }
    }

    #[test]
    fn response_statuses_are_read_from_the_first_bytes() {
        assert_eq!(
            response_status(b"HTTP/1.1 407 Proxy Authentication Required\r\n"),
            Some(407)
        );
        assert_eq!(response_status(b"HTTP/1.0 200"), Some(200));
        assert_eq!(response_status(b"HTTP/1.1 20"), None);
        assert_eq!(response_status(b"HTTP/1.1  200 OK"), None);
        assert_eq!(response_status(b"SSH-2.0-OpenSSH_9.6\r\n"), None);
        assert_eq!(response_status(b""), None);
    }

    #[test]
    fn authorities_bracket_ipv6_literals() {
        assert_eq!(authority("example.com", 80), "example.com:80");
        assert_eq!(authority("10.0.0.1", 1080), "10.0.0.1:1080");
        assert_eq!(authority("2001:db8::1", 443), "[2001:db8::1]:443");
    }

    #[test]
    fn long_request_pieces_are_shortened_in_reports() {
        let long = "é".repeat(500);
        let shown = quoted(&long);
        assert_eq!(shown.chars().count(), MAX_QUOTED + 3);
        assert!(shown.ends_with("…`"));
    }
}
