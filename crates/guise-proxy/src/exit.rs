//! Finding out where a session's traffic leaves for the internet.
//!
//! A site sees the address its visitor's requests come from, and knows roughly where that
//! is. A browser on New York time behind an address in Berlin does not look like someone
//! in either place. [`ExitLocator`] asks a service of the operator's choosing "where am
//! I?" along the route a session is going to use, before its browser is started, so that
//! the session can be given the time zone and language of that place.

use std::collections::HashMap;
use std::io;
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;
use serde_json::Value;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::Instant;
use tokio_rustls::rustls::pki_types::ServerName;
use url::{Host, Url};

use crate::bridge::LocalProxyBridge;
use crate::config::{ProxyPolicy, UpstreamProxy};
use crate::tls::TlsTrust;

/// How long one lookup may take, from connecting to the last byte of the answer.
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(20);
/// How long what was found for a route is used again without asking.
const KEPT_FOR: Duration = Duration::from_secs(300);
/// Largest answer read. A location is a few hundred bytes.
const MAX_ANSWER: usize = 256 * 1024;

/// Where traffic leaves for the internet, as far as the lookup service said.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ExitLocation {
    /// The address sites see.
    pub ip: Option<String>,
    /// ISO 3166 country code in capitals, such as `DE`.
    pub country: Option<String>,
    /// IANA time zone name, such as `Europe/Berlin`.
    pub timezone: Option<String>,
}

impl ExitLocation {
    /// Reads a location from the JSON object a lookup service answered with.
    ///
    /// Services name their fields differently. Understood are `timezone` or `time_zone`,
    /// either a name or an object with the name under `id` or `name`; `country_code`,
    /// `countryCode`, `country_code2`, or `country` where that is a two-letter code; and
    /// `ip`, `query` or `ip_address`.
    pub fn from_answer(answer: &Value) -> Self {
        fn text(value: &Value) -> Option<&str> {
            value
                .as_str()
                .map(str::trim)
                .filter(|text| !text.is_empty())
        }
        let first = |keys: &[&str]| keys.iter().find_map(|key| text(&answer[*key]));

        let timezone = ["timezone", "time_zone"].iter().find_map(|key| {
            let field = &answer[*key];
            text(field).or_else(|| ["id", "name"].iter().find_map(|inner| text(&field[*inner])))
        });
        let country = ["country_code", "countryCode", "country_code2", "country"]
            .iter()
            .filter_map(|key| text(&answer[*key]))
            .find(|code| code.len() == 2 && code.chars().all(|c| c.is_ascii_alphabetic()));

        Self {
            ip: first(&["ip", "query", "ip_address"]).map(str::to_string),
            country: country.map(str::to_ascii_uppercase),
            timezone: timezone.map(str::to_string),
        }
    }
}

/// Why a lookup gave no location. The service is named by scheme and host only: the rest
/// of its URL may hold an access key.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ExitError {
    #[error("could not ask {service} where the session's traffic leaves: {reason}")]
    Unreachable { service: String, reason: String },
    #[error("{service} did not say where the session's traffic leaves: {reason}")]
    Answer { service: String, reason: String },
}

/// The lookup service, taken apart.
#[derive(Debug, Clone)]
struct Service {
    https: bool,
    /// Without the brackets of an IPv6 literal.
    host: String,
    port: u16,
    /// Path and query.
    path: String,
    /// Scheme and host, for messages.
    shown: String,
}

impl Service {
    fn parse(raw: &str) -> Result<Self, String> {
        let url = Url::parse(raw.trim()).map_err(|err| format!("not a URL: {err}"))?;
        let https = match url.scheme() {
            "https" => true,
            "http" => false,
            other => return Err(format!("`{other}://` is neither http:// nor https://")),
        };
        let host = match url.host() {
            Some(Host::Domain(name)) if !name.is_empty() => name.to_string(),
            Some(Host::Ipv4(addr)) => addr.to_string(),
            Some(Host::Ipv6(addr)) => addr.to_string(),
            _ => return Err("it names no host".to_string()),
        };
        if !url.username().is_empty() || url.password().is_some() {
            return Err("a user name or password in it is not supported".to_string());
        }
        let port = url.port_or_known_default().unwrap_or(80);
        let mut path = url.path().to_string();
        if let Some(query) = url.query() {
            path.push('?');
            path.push_str(query);
        }
        let shown = format!("{}://{}", url.scheme(), url.host_str().unwrap_or_default());
        Ok(Self {
            https,
            host,
            port,
            path,
            shown,
        })
    }

    /// `host` or `host:port` as it goes into a `Host` header and a `CONNECT` request.
    fn authority(&self, always_port: bool) -> String {
        let host = if self.host.contains(':') {
            format!("[{}]", self.host)
        } else {
            self.host.clone()
        };
        let default_port = if self.https { 443 } else { 80 };
        if always_port || self.port != default_port {
            format!("{host}:{}", self.port)
        } else {
            host
        }
    }
}

/// Asks a lookup service where traffic leaves, once per route and a while.
pub struct ExitLocator {
    service: Service,
    /// Who may certify an `https://` proxy on the way to the service. The service
    /// itself has to be certified by a public authority.
    proxy_trust: TlsTrust,
    /// What was found for a route, and when.
    kept: Mutex<HashMap<UpstreamProxy, (Instant, ExitLocation)>>,
}

impl std::fmt::Debug for ExitLocator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExitLocator")
            .field("service", &self.service.shown)
            .finish_non_exhaustive()
    }
}

impl ExitLocator {
    /// `url` is the `http://` or `https://` address of a service that answers a `GET`
    /// with a JSON object [`ExitLocation::from_answer`] understands.
    pub fn new(url: &str) -> Result<Self, String> {
        let service = Service::parse(url)?;
        Ok(Self {
            service,
            proxy_trust: TlsTrust::public(),
            kept: Mutex::new(HashMap::new()),
        })
    }

    /// Lets `trust` say who may certify an `https://` proxy that a lookup goes through,
    /// as it does for the sessions that use the proxy.
    pub fn trusting_proxies_of(mut self, trust: TlsTrust) -> Self {
        self.proxy_trust = trust;
        self
    }

    /// Scheme and host of the service, without what else its URL holds.
    pub fn service(&self) -> &str {
        &self.service.shown
    }

    /// Where traffic sent through `upstream` leaves. A route that was asked about less
    /// than five minutes ago is not asked about again; a failure is never kept.
    pub async fn locate(&self, upstream: &UpstreamProxy) -> Result<ExitLocation, ExitError> {
        if let Some(found) = self.remembered(upstream) {
            return Ok(found);
        }
        let unreachable = |reason: String| ExitError::Unreachable {
            service: self.service.shown.clone(),
            reason,
        };
        let answer = match tokio::time::timeout(LOOKUP_TIMEOUT, self.ask(upstream)).await {
            Ok(answer) => answer.map_err(unreachable)?,
            Err(_) => {
                return Err(unreachable(format!(
                    "no answer within {} s",
                    LOOKUP_TIMEOUT.as_secs()
                )));
            }
        };
        let found = self.read(&answer)?;
        self.kept
            .lock()
            .expect("exit lookup cache")
            .insert(upstream.clone(), (Instant::now(), found.clone()));
        Ok(found)
    }

    fn remembered(&self, upstream: &UpstreamProxy) -> Option<ExitLocation> {
        let mut kept = self.kept.lock().expect("exit lookup cache");
        kept.retain(|_, (at, _)| at.elapsed() < KEPT_FOR);
        kept.get(upstream).map(|(_, found)| found.clone())
    }

    fn read(&self, answer: &Answer) -> Result<ExitLocation, ExitError> {
        let wrong = |reason: String| ExitError::Answer {
            service: self.service.shown.clone(),
            reason,
        };
        if !(200..300).contains(&answer.status) {
            return Err(wrong(format!("it answered {}", answer.status)));
        }
        let json: Value = serde_json::from_slice(&answer.body)
            .map_err(|_| wrong("its answer is not JSON".to_string()))?;
        if !json.is_object() {
            return Err(wrong("its answer is not a JSON object".to_string()));
        }
        Ok(ExitLocation::from_answer(&json))
    }

    /// Sends the request along the route and returns the answer.
    async fn ask(&self, upstream: &UpstreamProxy) -> Result<Answer, String> {
        let service = &self.service;
        let io_error = |what: &str, err: io::Error| format!("{what}: {err}");

        // The route is the session's own: the same local bridge a browser would be
        // pointed at, in front of the same upstream proxy. Without one, straight there.
        let bridge = match upstream {
            UpstreamProxy::Direct => None,
            upstream => Some(
                LocalProxyBridge::start_trusting(
                    upstream.clone(),
                    ProxyPolicy::default(),
                    self.proxy_trust.clone(),
                )
                .await
                .map_err(|err| err.to_string())?,
            ),
        };
        let mut stream = match &bridge {
            Some(bridge) => TcpStream::connect(bridge.listen_addr())
                .await
                .map_err(|err| io_error("the local proxy bridge", err))?,
            None => TcpStream::connect((service.host.as_str(), service.port))
                .await
                .map_err(|err| io_error("could not connect", err))?,
        };

        // Through a proxy, a plain request names the whole URL and an encrypted one asks
        // for a tunnel first.
        let target = match (&bridge, service.https) {
            (Some(_), false) => format!("http://{}{}", service.authority(false), service.path),
            _ => service.path.clone(),
        };
        if bridge.is_some() && service.https {
            open_tunnel(&mut stream, &service.authority(true)).await?;
        }
        let request = format!(
            "GET {target} HTTP/1.1\r\nHost: {}\r\nAccept: application/json\r\n\
             Accept-Encoding: identity\r\nUser-Agent: Mozilla/5.0 (compatible)\r\n\
             Connection: close\r\n\r\n",
            service.authority(false)
        );

        let answer = if service.https {
            let name = ServerName::try_from(service.host.clone())
                .map_err(|_| "its host is no name a certificate can be for".to_string())?;
            let stream = TlsTrust::public()
                .connector()
                .connect(name, stream)
                .await
                .map_err(|err| io_error("TLS", err))?;
            exchange(stream, &request).await
        } else {
            exchange(stream, &request).await
        }?;

        // The bridge answers for a route that does not work, and says what is wrong.
        match proxy_status_details(&answer) {
            Some(details) => Err(details),
            None => Ok(answer),
        }
    }
}

/// Asks the bridge on `stream` for a tunnel to `authority`.
async fn open_tunnel(stream: &mut TcpStream, authority: &str) -> Result<(), String> {
    let request = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n\r\n");
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|err| format!("the local proxy bridge: {err}"))?;
    // Byte by byte: what follows the answer belongs to the tunnel.
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let mut byte = [0u8; 1];
        match stream.read(&mut byte).await {
            Ok(1) if head.len() < 16 * 1024 => head.push(byte[0]),
            _ => return Err("the local proxy bridge closed the connection".to_string()),
        }
    }
    let answer = match parse_answer(&head, true) {
        Some(Ok(answer)) => answer,
        _ => return Err("the local proxy bridge gave no HTTP answer".to_string()),
    };
    if answer.status == 200 {
        return Ok(());
    }
    Err(proxy_status_details(&answer)
        .unwrap_or_else(|| format!("the proxy answered {} to CONNECT", answer.status)))
}

/// The reason in the `Proxy-Status` header the bridge puts on an answer of its own.
fn proxy_status_details(answer: &Answer) -> Option<String> {
    let status = answer.header("proxy-status")?;
    let quoted = status
        .strip_prefix("guise;")?
        .split_once("details=\"")?
        .1
        .strip_suffix('"')?;
    let mut details = String::with_capacity(quoted.len());
    let mut chars = quoted.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '\\' => details.extend(chars.next()),
            ch => details.push(ch),
        }
    }
    Some(details)
}

/// Sends `request` and reads the answer to its end.
async fn exchange<S>(mut stream: S, request: &str) -> Result<Answer, String>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    stream
        .write_all(request.as_bytes())
        .await
        .map_err(|err| format!("could not send the request: {err}"))?;
    let mut raw = Vec::new();
    let mut buf = [0u8; 8192];
    loop {
        // An error counts as the end: a TLS peer may hang up without saying so, and
        // whether the answer is whole is decided by the answer.
        let read = stream.read(&mut buf).await.unwrap_or(0);
        raw.extend_from_slice(&buf[..read]);
        if raw.len() > MAX_ANSWER {
            return Err(format!("its answer is longer than {MAX_ANSWER} bytes"));
        }
        if let Some(answer) = parse_answer(&raw, read == 0) {
            return answer;
        }
    }
}

/// An HTTP response.
#[derive(Debug, PartialEq, Eq)]
struct Answer {
    status: u16,
    /// Names in lower case.
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Answer {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    }
}

/// Reads an HTTP response from what has arrived so far. `None` asks for more; `ended`
/// says there will be none.
fn parse_answer(raw: &[u8], ended: bool) -> Option<Result<Answer, String>> {
    let cut_short =
        || ended.then(|| Err("the connection closed before the answer was whole".to_string()));
    let Some(head_len) = raw.windows(4).position(|w| w == b"\r\n\r\n") else {
        return cut_short();
    };
    let head = String::from_utf8_lossy(&raw[..head_len]);
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .filter(|line| line.starts_with("HTTP/"))
        .and_then(|line| line.split(' ').nth(1))
        .and_then(|code| code.parse::<u16>().ok());
    let Some(status) = status else {
        return Some(Err("what came back is not HTTP".to_string()));
    };
    let headers: Vec<(String, String)> = lines
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.trim().to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    let rest = &raw[head_len + 4..];
    let header = |name: &str| {
        headers
            .iter()
            .find(|(header, _)| header == name)
            .map(|(_, value)| value.as_str())
    };

    let chunked = header("transfer-encoding")
        .is_some_and(|encoding| encoding.to_ascii_lowercase().contains("chunked"));
    let length = header("content-length").and_then(|length| length.parse::<usize>().ok());
    let body = if chunked {
        match unchunk(rest) {
            Some(body) => body,
            None => return cut_short(),
        }
    } else if let Some(length) = length {
        match rest.get(..length) {
            Some(body) => body.to_vec(),
            None => return cut_short(),
        }
    } else if ended {
        rest.to_vec()
    } else {
        return None;
    };
    Some(Ok(Answer {
        status,
        headers,
        body,
    }))
}

/// Joins the chunks of a chunked body, or `None` while its last chunk has not arrived.
fn unchunk(mut rest: &[u8]) -> Option<Vec<u8>> {
    let mut body = Vec::new();
    loop {
        let line_len = rest.windows(2).position(|w| w == b"\r\n")?;
        let line = std::str::from_utf8(&rest[..line_len]).ok()?;
        let size = line.split(';').next().unwrap_or_default().trim();
        let size = usize::from_str_radix(size, 16).ok()?;
        rest = &rest[line_len + 2..];
        if size == 0 {
            return Some(body);
        }
        body.extend_from_slice(rest.get(..size)?);
        rest = rest.get(size + 2..)?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::Arc;
    use tokio::net::TcpListener;

    #[test]
    fn the_answers_of_different_services_are_understood() {
        let found = |answer: Value| {
            let location = ExitLocation::from_answer(&answer);
            (location.ip, location.country, location.timezone)
        };
        let some = |text: &str| Some(text.to_string());
        let berlin = (some("203.0.113.9"), some("DE"), some("Europe/Berlin"));

        // Flat, with one name for the country code or another.
        assert_eq!(
            found(
                json!({ "ip": "203.0.113.9", "country_code": "DE", "timezone": "Europe/Berlin" })
            ),
            berlin
        );
        assert_eq!(
            found(json!({
                "query": "203.0.113.9", "country": "Germany", "countryCode": "DE",
                "timezone": "Europe/Berlin"
            })),
            berlin
        );
        // The code under `country`, the country's name elsewhere.
        assert_eq!(
            found(json!({ "ip": "203.0.113.9", "country": "de", "timezone": "Europe/Berlin" })),
            berlin
        );
        // The time zone as an object.
        assert_eq!(
            found(json!({
                "ip": "203.0.113.9", "country": "Germany", "country_code": "DE",
                "timezone": { "id": "Europe/Berlin", "utc": "+01:00" }
            })),
            berlin
        );
        assert_eq!(
            found(json!({
                "ip": "203.0.113.9", "country_code2": "DE",
                "time_zone": { "name": "Europe/Berlin", "offset": 1 }
            })),
            berlin
        );
        // What is not there is not made up.
        assert_eq!(
            found(json!({ "country": "Germany", "timezone": "" })),
            (None, None, None)
        );
    }

    #[test]
    fn a_service_url_is_taken_apart_and_shown_without_its_key() {
        let service = Service::parse("https://geo.example/json?token=secret").unwrap();
        assert!(service.https);
        assert_eq!((service.host.as_str(), service.port), ("geo.example", 443));
        assert_eq!(service.path, "/json?token=secret");
        assert_eq!(service.shown, "https://geo.example");
        assert_eq!(service.authority(false), "geo.example");
        assert_eq!(service.authority(true), "geo.example:443");

        let service = Service::parse("http://[::1]:8080").unwrap();
        assert_eq!((service.host.as_str(), service.port), ("::1", 8080));
        assert_eq!(service.path, "/");
        assert_eq!(service.authority(false), "[::1]:8080");

        for wrong in [
            "geo.example/json",
            "ftp://geo.example/",
            "https://user:pw@geo.example/",
        ] {
            assert!(Service::parse(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn answers_are_read_whole_however_their_length_is_given() {
        let body = |raw: &str, ended: bool| {
            parse_answer(raw.as_bytes(), ended).map(|answer| answer.map(|answer| answer.body))
        };
        let whole = Some(Ok(b"{\"a\":1}".to_vec()));

        let counted = "HTTP/1.1 200 OK\r\nContent-Length: 7\r\n\r\n{\"a\":1}";
        assert_eq!(body(counted, false), whole);
        assert_eq!(body(&counted[..counted.len() - 2], false), None);
        assert!(matches!(
            body(&counted[..counted.len() - 2], true),
            Some(Err(_))
        ));

        let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n\
                       3\r\n{\"a\r\n4;note=1\r\n\":1}\r\n0\r\n\r\n";
        assert_eq!(body(chunked, false), whole);
        assert_eq!(body(&chunked[..chunked.len() - 5], false), None);

        // With neither, the end of the connection is the end of the answer.
        let open_ended = "HTTP/1.0 200 OK\r\n\r\n{\"a\":1}";
        assert_eq!(body(open_ended, false), None);
        assert_eq!(body(open_ended, true), whole);

        assert_eq!(body("HTTP/1.1 200 OK\r\nContent-Le", false), None);
        assert!(matches!(
            body("SSH-2.0-OpenSSH\r\n\r\n", false),
            Some(Err(_))
        ));
    }

    #[test]
    fn the_bridge_says_why_a_route_does_not_work() {
        let raw = "HTTP/1.1 502 Bad Gateway\r\nProxy-Status: guise; error=connection_refused; \
                   details=\"could not connect to upstream proxy \\\"p\\\": refused\"\r\n\
                   Content-Length: 0\r\n\r\n";
        let answer = parse_answer(raw.as_bytes(), false).unwrap().unwrap();
        assert_eq!(
            proxy_status_details(&answer).as_deref(),
            Some("could not connect to upstream proxy \"p\": refused")
        );
        // A 502 of the service's own is not the bridge speaking.
        let raw = "HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\n\r\n";
        let answer = parse_answer(raw.as_bytes(), false).unwrap().unwrap();
        assert_eq!(proxy_status_details(&answer), None);
    }

    /// A lookup service on a local port. It answers each request with `answer` and counts
    /// them; what it was asked is not looked at.
    async fn service(answer: &'static str) -> (String, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/where", listener.local_addr().unwrap());
        let asked = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&asked);
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut head = Vec::new();
                let mut byte = [0u8; 1];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).await.unwrap_or(0) == 1
                {
                    head.push(byte[0]);
                }
                record
                    .lock()
                    .unwrap()
                    .push(String::from_utf8_lossy(&head).into_owned());
                let _ = stream.write_all(answer.as_bytes()).await;
            }
        });
        (url, asked)
    }

    const BERLIN: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n\
                          {\"ip\":\"203.0.113.9\",\"country_code\":\"DE\",\"timezone\":\"Europe/Berlin\"}";

    #[tokio::test]
    async fn a_route_is_asked_about_once_and_remembered() {
        let (url, asked) = service(BERLIN).await;
        let locator = ExitLocator::new(&url).unwrap();
        let found = locator.locate(&UpstreamProxy::Direct).await.unwrap();
        assert_eq!(found.country.as_deref(), Some("DE"));
        assert_eq!(found.timezone.as_deref(), Some("Europe/Berlin"));
        assert_eq!(found.ip.as_deref(), Some("203.0.113.9"));
        assert_eq!(locator.locate(&UpstreamProxy::Direct).await.unwrap(), found);

        let asked = asked.lock().unwrap();
        assert_eq!(asked.len(), 1);
        assert!(
            asked[0].starts_with("GET /where HTTP/1.1\r\n"),
            "{}",
            asked[0]
        );
    }

    #[tokio::test]
    async fn a_proxied_route_is_asked_about_through_its_proxy() {
        // The "proxy" is the service itself: it answers whatever it is sent, and shows
        // that the request came to it as one for a proxy.
        let (proxy_url, asked) = service(BERLIN).await;
        let proxy_port = Url::parse(&proxy_url).unwrap().port().unwrap();
        let upstream = UpstreamProxy::Http {
            host: "127.0.0.1".to_string(),
            port: proxy_port,
            username: Some("user".to_string()),
            password: Some("secret".to_string()),
        };
        let locator = ExitLocator::new("http://lookup.invalid/where?key=1").unwrap();
        let found = locator.locate(&upstream).await.unwrap();
        assert_eq!(found.country.as_deref(), Some("DE"));

        let asked = asked.lock().unwrap();
        assert!(
            asked[0].starts_with("GET http://lookup.invalid/where?key=1 HTTP/1.1\r\n"),
            "{}",
            asked[0]
        );
        assert!(
            asked[0].contains("Proxy-Authorization: Basic "),
            "{}",
            asked[0]
        );
    }

    #[tokio::test]
    async fn a_route_through_an_https_proxy_is_asked_about_inside_tls() {
        use crate::tls::testing::{self as tls, Authority, Goodbye, Validity};

        let authority = Authority::new("guise test authority");
        let acceptor = authority.acceptor(&["localhost"], Validity::Now);
        let (port, mut asked) =
            tls::serve(acceptor, BERLIN.as_bytes().to_vec(), Goodbye::Unsaid).await;
        let upstream = UpstreamProxy::Https {
            host: "localhost".to_string(),
            port,
            username: Some("user".to_string()),
            password: Some("secret".to_string()),
        };

        // The proxy has to be certified to those who look up as to those who browse.
        let wary = ExitLocator::new("http://lookup.invalid/where").unwrap();
        let err = wary.locate(&upstream).await.unwrap_err().to_string();
        assert!(err.contains("upstream HTTPS proxy localhost"), "{err}");
        assert!(err.contains("authority that is not trusted"), "{err}");
        assert!(!err.contains("secret"), "{err}");
        assert!(asked.try_recv().is_err());

        let locator = ExitLocator::new("http://lookup.invalid/where")
            .unwrap()
            .trusting_proxies_of(authority.trust());
        let found = locator.locate(&upstream).await.unwrap();
        assert_eq!(found.country.as_deref(), Some("DE"));
        let asked = asked.recv().await.unwrap();
        assert!(
            asked.starts_with("GET http://lookup.invalid/where HTTP/1.1\r\n"),
            "{asked}"
        );
        assert!(asked.contains("Proxy-Authorization: Basic "), "{asked}");
    }

    #[tokio::test]
    async fn a_route_that_does_not_work_is_explained_and_asked_about_again() {
        // A port nothing listens on.
        let gone = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = gone.local_addr().unwrap().port();
        drop(gone);
        let upstream = UpstreamProxy::Http {
            host: "127.0.0.1".to_string(),
            port,
            username: None,
            password: None,
        };
        for url in [
            "http://lookup.invalid/",
            "https://lookup.invalid/?key=secret",
        ] {
            let locator = ExitLocator::new(url).unwrap();
            for _ in 0..2 {
                let err = locator.locate(&upstream).await.unwrap_err();
                assert!(matches!(err, ExitError::Unreachable { .. }), "{err}");
                let message = err.to_string();
                assert!(message.contains("upstream proxy"), "{message}");
                assert!(message.contains("lookup.invalid"), "{message}");
                assert!(!message.contains("secret"), "{message}");
            }
        }
    }

    #[tokio::test]
    async fn an_answer_that_is_no_location_is_refused() {
        for (answer, why) in [
            (
                "HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\n\r\n",
                "429",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nhello",
                "not JSON",
            ),
            (
                "HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\n[]",
                "not a JSON object",
            ),
        ] {
            let (url, _) = service(answer).await;
            let err = ExitLocator::new(&url)
                .unwrap()
                .locate(&UpstreamProxy::Direct)
                .await
                .unwrap_err();
            assert!(matches!(err, ExitError::Answer { .. }), "{err}");
            assert!(err.to_string().contains(why), "{err}");
        }
    }
}
