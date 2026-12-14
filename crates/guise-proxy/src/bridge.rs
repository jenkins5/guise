use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::{debug, warn};
use url::Url;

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
                                tokio::spawn(async move {
                                    if let Err(err) = handle_client(stream, u, p, m).await {
                                        debug!("proxy connection ended: {err}");
                                    }
                                });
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

async fn handle_client(
    mut client: TcpStream,
    upstream: Arc<UpstreamProxy>,
    policy: Arc<ProxyPolicy>,
    metrics: Arc<ProxyMetrics>,
) -> Result<(), String> {
    let mut header_buf = Vec::with_capacity(2048);
    let mut chunk = [0u8; 1024];

    let header_end = loop {
        let n = client
            .read(&mut chunk)
            .await
            .map_err(|e| format!("client read error: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        header_buf.extend_from_slice(&chunk[..n]);
        if let Some(pos) = find_header_end(&header_buf) {
            break pos;
        }
        if header_buf.len() > 64 * 1024 {
            let _ = client
                .write_all(b"HTTP/1.1 431 Request Header Fields Too Large\r\n\r\n")
                .await;
            return Err("headers too large".to_string());
        }
    };

    let head_str = std::str::from_utf8(&header_buf[..header_end])
        .map_err(|_| "non-UTF8 HTTP request header".to_string())?;
    let first_line = head_str
        .lines()
        .next()
        .ok_or_else(|| "empty HTTP request".to_string())?;
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or_default();
    let target = parts.next().unwrap_or_default();
    let version = parts.next().unwrap_or("HTTP/1.1");

    metrics.total_requests.fetch_add(1, Ordering::Relaxed);
    let timeout = Duration::from_millis(policy.connect_timeout_ms);

    if method.eq_ignore_ascii_case("CONNECT") {
        let (target_host, target_port) = split_host_port(target, 443)?;
        if policy.is_blocked(&target_host) {
            metrics.blocked_requests.fetch_add(1, Ordering::Relaxed);
            let _ = client
                .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
                .await;
            return Ok(());
        }

        let mut remote = connect_tunnel(&upstream, &target_host, target_port, timeout).await?;
        client
            .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
            .await
            .map_err(|e| format!("failed to write 200: {e}"))?;

        if header_buf.len() > header_end {
            remote
                .write_all(&header_buf[header_end..])
                .await
                .map_err(|e| format!("failed forwarding trailing bytes: {e}"))?;
        }

        let (tx, rx) = tokio::io::copy_bidirectional(&mut client, &mut remote)
            .await
            .map_err(|e| format!("tunnel io error: {e}"))?;
        metrics.bytes_tx.fetch_add(tx, Ordering::Relaxed);
        metrics.bytes_rx.fetch_add(rx, Ordering::Relaxed);
        return Ok(());
    }

    // Plain HTTP proxy request: e.g. `GET http://example.com/path HTTP/1.1`
    let parsed_url = Url::parse(target).map_err(|e| format!("invalid HTTP target `{target}`: {e}"))?;
    let target_host = parsed_url
        .host_str()
        .ok_or_else(|| "HTTP target missing host".to_string())?
        .to_string();
    let target_port = parsed_url.port_or_known_default().unwrap_or(80);

    if policy.is_blocked(&target_host) {
        metrics.blocked_requests.fetch_add(1, Ordering::Relaxed);
        let _ = client
            .write_all(b"HTTP/1.1 403 Forbidden\r\nConnection: close\r\n\r\n")
            .await;
        return Ok(());
    }

    let mut remote = match upstream.as_ref() {
        UpstreamProxy::Http {
            host,
            port,
            username,
            password,
        } => {
            let mut stream = connect_with_timeout(host, *port, timeout).await?;
            let rewritten = inject_proxy_auth_header(&header_buf[..header_end], username.as_deref(), password.as_deref());
            stream
                .write_all(&rewritten)
                .await
                .map_err(|e| format!("upstream write error: {e}"))?;
            if header_buf.len() > header_end {
                stream
                    .write_all(&header_buf[header_end..])
                    .await
                    .map_err(|e| format!("upstream body write error: {e}"))?;
            }
            stream
        }
        UpstreamProxy::Direct | UpstreamProxy::Socks5 { .. } => {
            let mut stream = connect_tunnel(&upstream, &target_host, target_port, timeout).await?;
            let path = match parsed_url.query() {
                Some(q) => format!("{}?{q}", parsed_url.path()),
                None => parsed_url.path().to_string(),
            };
            let rewritten = rewrite_plain_http_headers(method, &path, version, head_str);
            stream
                .write_all(rewritten.as_bytes())
                .await
                .map_err(|e| format!("origin write error: {e}"))?;
            if header_buf.len() > header_end {
                stream
                    .write_all(&header_buf[header_end..])
                    .await
                    .map_err(|e| format!("origin body write error: {e}"))?;
            }
            stream
        }
    };

    let (tx, rx) = tokio::io::copy_bidirectional(&mut client, &mut remote)
        .await
        .map_err(|e| format!("http relay io error: {e}"))?;
    metrics.bytes_tx.fetch_add(tx, Ordering::Relaxed);
    metrics.bytes_rx.fetch_add(rx, Ordering::Relaxed);
    Ok(())
}

async fn connect_tunnel(
    upstream: &UpstreamProxy,
    target_host: &str,
    target_port: u16,
    timeout: Duration,
) -> Result<TcpStream, String> {
    match upstream {
        UpstreamProxy::Direct => connect_with_timeout(target_host, target_port, timeout).await,
        UpstreamProxy::Http {
            host,
            port,
            username,
            password,
        } => {
            let mut stream = connect_with_timeout(host, *port, timeout).await?;
            let mut req = format!(
                "CONNECT {target_host}:{target_port} HTTP/1.1\r\nHost: {target_host}:{target_port}\r\n"
            );
            if let Some(auth) = format_basic_auth(username.as_deref(), password.as_deref()) {
                req.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
            }
            req.push_str("\r\n");
            stream
                .write_all(req.as_bytes())
                .await
                .map_err(|e| format!("http upstream CONNECT write failed: {e}"))?;

            let mut resp = Vec::with_capacity(512);
            let mut buf = [0u8; 256];
            loop {
                let n = stream
                    .read(&mut buf)
                    .await
                    .map_err(|e| format!("http upstream CONNECT read failed: {e}"))?;
                if n == 0 {
                    return Err("http upstream closed during CONNECT".to_string());
                }
                resp.extend_from_slice(&buf[..n]);
                if find_header_end(&resp).is_some() {
                    break;
                }
                if resp.len() > 8192 {
                    return Err("http upstream response too large".to_string());
                }
            }
            let status_line = std::str::from_utf8(&resp)
                .unwrap_or_default()
                .lines()
                .next()
                .unwrap_or_default();
            if !status_line.contains(" 200") {
                return Err(format!("http upstream rejected CONNECT: {status_line}"));
            }
            Ok(stream)
        }
        UpstreamProxy::Socks5 {
            host,
            port,
            username,
            password,
        } => {
            let mut stream = connect_with_timeout(host, *port, timeout).await?;
            socks5_handshake(
                &mut stream,
                target_host,
                target_port,
                username.as_deref(),
                password.as_deref(),
            )
            .await?;
            Ok(stream)
        }
    }
}

/// Full RFC 1928 + RFC 1929 SOCKS5 handshake with remote DNS resolution (ATYP=0x03).
async fn socks5_handshake(
    stream: &mut TcpStream,
    target_host: &str,
    target_port: u16,
    username: Option<&str>,
    password: Option<&str>,
) -> Result<(), String> {
    let has_auth = username.is_some() || password.is_some();
    let greeting: &[u8] = if has_auth {
        &[0x05, 0x02, 0x00, 0x02]
    } else {
        &[0x05, 0x01, 0x00]
    };
    stream
        .write_all(greeting)
        .await
        .map_err(|e| format!("socks5 greeting write failed: {e}"))?;

    let mut method_resp = [0u8; 2];
    stream
        .read_exact(&mut method_resp)
        .await
        .map_err(|e| format!("socks5 method read failed: {e}"))?;
    if method_resp[0] != 0x05 {
        return Err(format!("invalid socks5 version: {}", method_resp[0]));
    }

    match method_resp[1] {
        0x00 => {}
        0x02 => {
            let user = username.unwrap_or_default().as_bytes();
            let pass = password.unwrap_or_default().as_bytes();
            if user.len() > 255 || pass.len() > 255 {
                return Err("socks5 credentials exceed 255 bytes".to_string());
            }
            let mut auth_pkt = Vec::with_capacity(3 + user.len() + pass.len());
            auth_pkt.push(0x01);
            auth_pkt.push(user.len() as u8);
            auth_pkt.extend_from_slice(user);
            auth_pkt.push(pass.len() as u8);
            auth_pkt.extend_from_slice(pass);
            stream
                .write_all(&auth_pkt)
                .await
                .map_err(|e| format!("socks5 auth write failed: {e}"))?;

            let mut auth_resp = [0u8; 2];
            stream
                .read_exact(&mut auth_resp)
                .await
                .map_err(|e| format!("socks5 auth read failed: {e}"))?;
            if auth_resp[1] != 0x00 {
                return Err("socks5 authentication rejected".to_string());
            }
        }
        0xFF => return Err("socks5 server rejected all auth methods".to_string()),
        other => return Err(format!("unsupported socks5 auth method: {other}")),
    }

    // CONNECT command with ATYP=0x03 (domain name) so DNS resolves at the proxy exit.
    let host_bytes = target_host.as_bytes();
    if host_bytes.len() > 255 {
        return Err("target host exceeds 255 bytes".to_string());
    }
    let mut connect_pkt = Vec::with_capacity(7 + host_bytes.len());
    connect_pkt.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_bytes.len() as u8]);
    connect_pkt.extend_from_slice(host_bytes);
    connect_pkt.extend_from_slice(&target_port.to_be_bytes());

    stream
        .write_all(&connect_pkt)
        .await
        .map_err(|e| format!("socks5 connect write failed: {e}"))?;

    let mut head = [0u8; 4];
    stream
        .read_exact(&mut head)
        .await
        .map_err(|e| format!("socks5 reply head read failed: {e}"))?;
    if head[1] != 0x00 {
        return Err(format!("socks5 connect failed with reply code {}", head[1]));
    }

    // Drain BND.ADDR + BND.PORT according to ATYP.
    let skip_len = match head[3] {
        0x01 => 4 + 2,
        0x04 => 16 + 2,
        0x03 => {
            let mut len = [0u8; 1];
            stream
                .read_exact(&mut len)
                .await
                .map_err(|e| format!("socks5 domain len read failed: {e}"))?;
            (len[0] as usize) + 2
        }
        other => return Err(format!("invalid socks5 reply atyp: {other}")),
    };
    let mut discard = vec![0u8; skip_len];
    stream
        .read_exact(&mut discard)
        .await
        .map_err(|e| format!("socks5 reply addr read failed: {e}"))?;

    Ok(())
}

async fn connect_with_timeout(
    host: &str,
    port: u16,
    timeout: Duration,
) -> Result<TcpStream, String> {
    tokio::time::timeout(timeout, TcpStream::connect((host, port)))
        .await
        .map_err(|_| format!("connect timeout to {host}:{port}"))?
        .map_err(|e| format!("connect error to {host}:{port}: {e}"))
}

fn find_header_end(buf: &[u8]) -> Option<usize> {
    buf.windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|pos| pos + 4)
}

fn split_host_port(authority: &str, default_port: u16) -> Result<(String, u16), String> {
    if let Some(rest) = authority.strip_prefix('[') {
        let (host, tail) = rest
            .split_once(']')
            .ok_or_else(|| format!("malformed IPv6 authority `{authority}`"))?;
        let port = tail
            .strip_prefix(':')
            .map(|p| p.parse::<u16>())
            .transpose()
            .map_err(|e| format!("invalid port in `{authority}`: {e}"))?
            .unwrap_or(default_port);
        return Ok((host.to_string(), port));
    }
    match authority.rsplit_once(':') {
        Some((h, p)) => {
            let port = p
                .parse::<u16>()
                .map_err(|e| format!("invalid port in `{authority}`: {e}"))?;
            Ok((h.to_string(), port))
        }
        None => Ok((authority.to_string(), default_port)),
    }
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

/// Rewrites a plain HTTP proxy request for origin forwarding:
/// strips hop-by-hop `Proxy-Connection` / `Connection` headers and enforces
/// `Connection: close` so each plain-HTTP relay targets one origin safely.
fn rewrite_plain_http_headers(
    method: &str,
    origin_path: &str,
    version: &str,
    raw_head: &str,
) -> String {
    let mut out = format!("{method} {origin_path} {version}\r\n");
    for line in raw_head.lines().skip(1) {
        if line.is_empty() {
            continue;
        }
        let lower = line.to_ascii_lowercase();
        if lower.starts_with("proxy-connection:") || lower.starts_with("connection:") {
            continue;
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    out.push_str("Connection: close\r\n\r\n");
    out
}

fn inject_proxy_auth_header(
    raw_headers: &[u8],
    username: Option<&str>,
    password: Option<&str>,
) -> Vec<u8> {
    let raw_str = std::str::from_utf8(raw_headers).unwrap_or_default();
    let mut out = String::with_capacity(raw_headers.len() + 96);
    for (idx, line) in raw_str.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        if idx > 0 {
            let lower = line.to_ascii_lowercase();
            if lower.starts_with("proxy-connection:") || lower.starts_with("connection:") {
                continue;
            }
        }
        out.push_str(line);
        out.push_str("\r\n");
    }
    if let Some(auth) = format_basic_auth(username, password) {
        out.push_str(&format!("Proxy-Authorization: Basic {auth}\r\n"));
    }
    out.push_str("Proxy-Connection: close\r\nConnection: close\r\n\r\n");
    out.into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn blocks_matching_domains_with_403() {
        let bridge = LocalProxyBridge::start(
            UpstreamProxy::Direct,
            ProxyPolicy {
                blocked_domains: vec!["tracker.example".to_string()],
                ..Default::default()
            },
        )
        .await
        .expect("bridge start");

        let mut client = TcpStream::connect(bridge.listen_addr())
            .await
            .expect("connect");
        client
            .write_all(b"CONNECT ads.tracker.example:443 HTTP/1.1\r\nHost: ads.tracker.example:443\r\n\r\n")
            .await
            .expect("write");

        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.expect("read");
        let text = std::str::from_utf8(&resp[..n]).unwrap();
        assert!(text.starts_with("HTTP/1.1 403"));
        assert_eq!(bridge.metrics().snapshot().blocked_requests, 1);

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

        let bridge = LocalProxyBridge::start(UpstreamProxy::Direct, ProxyPolicy::default())
            .await
            .expect("bridge start");

        let mut client = TcpStream::connect(bridge.listen_addr())
            .await
            .expect("connect");
        let req = format!("CONNECT {echo_addr} HTTP/1.1\r\nHost: {echo_addr}\r\n\r\n");
        client.write_all(req.as_bytes()).await.expect("write req");

        let mut resp = [0u8; 64];
        let n = client.read(&mut resp).await.expect("read resp");
        assert!(std::str::from_utf8(&resp[..n]).unwrap().contains("200"));

        client.write_all(b"ping-guise").await.expect("write payload");
        let mut echoed = [0u8; 32];
        let m = client.read(&mut echoed).await.expect("read echo");
        assert_eq!(&echoed[..m], b"ping-guise");

        bridge.shutdown().await;
    }
}
