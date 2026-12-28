use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use percent_encoding::percent_decode_str;
use serde::{Deserialize, Serialize};
use url::{Host, Url};

/// Upstream network egress configuration for a browser process or `BrowserContext`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UpstreamProxy {
    #[default]
    Direct,
    Http {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
    /// An HTTP proxy that is spoken to inside TLS, so that neither the credentials nor
    /// the names of the sites asked for cross the network in the clear.
    Https {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
}

impl UpstreamProxy {
    /// Parses a standard proxy URL such as `http://user:pass@1.2.3.4:8080`,
    /// `https://user:pass@proxy.example`, `socks5://user:pass@1.2.3.4:1080` (or
    /// `socks5h://...`) or `socks5://[2001:db8::1]:1080`.
    ///
    /// Credentials are percent-decoded, so a password holding `@`, `:`, `/` or `%` is
    /// written `p%40ss%3Aw%25rd`. Without a port, HTTP proxies default to 8080, HTTPS
    /// proxies to 443 and SOCKS5 proxies to 1080.
    ///
    /// Errors never repeat the URL, because it may carry a password.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let parsed = Url::parse(raw).map_err(|e| format!("invalid proxy URL: {e}"))?;
        // Stored without the brackets of an IPv6 literal: this is the name that gets
        // resolved and connected to, not a piece of a URL.
        let host = match parsed.host() {
            Some(Host::Ipv6(addr)) => addr.to_string(),
            Some(Host::Ipv4(addr)) => addr.to_string(),
            Some(Host::Domain(name)) if !name.is_empty() => name.to_string(),
            _ => return Err("invalid proxy URL: missing host".to_string()),
        };
        let username = match parsed.username() {
            "" => None,
            name => Some(decode_credential("username", name)?),
        };
        let password = parsed
            .password()
            .map(|password| decode_credential("password", password))
            .transpose()?;
        // `Url::port` hides a port that equals the scheme's own default, so an explicit
        // `:80` on an `http://` proxy has to be told apart from no port at all.
        let port = |default: u16| match parsed.port() {
            Some(port) => port,
            None if has_explicit_port(raw) => parsed.port_or_known_default().unwrap_or(default),
            None => default,
        };

        match parsed.scheme() {
            "http" => Ok(Self::Http {
                host,
                port: port(8080),
                username,
                password,
            }),
            "https" => Ok(Self::Https {
                host,
                port: port(443),
                username,
                password,
            }),
            "socks5" | "socks5h" => Ok(Self::Socks5 {
                host,
                port: port(1080),
                username,
                password,
            }),
            other => Err(format!(
                "unsupported proxy scheme `{other}` (expected http, https, socks5 or socks5h)"
            )),
        }
    }
}

/// Undoes the percent-encoding of the user or password part of a proxy URL. A `%` that
/// does not start an escape is kept as it is.
fn decode_credential(what: &str, encoded: &str) -> Result<String, String> {
    percent_decode_str(encoded)
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| format!("invalid proxy URL: the {what} is not UTF-8 once percent-decoded"))
}

/// Whether the authority of `raw` spells out a port.
fn has_explicit_port(raw: &str) -> bool {
    let after_scheme = raw.split_once("://").map_or(raw, |(_, rest)| rest);
    let authority = after_scheme
        .split(['/', '\\', '?', '#'])
        .next()
        .unwrap_or_default();
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    // The colons of an IPv6 literal sit inside its brackets.
    let after_host = host_port
        .rsplit_once(']')
        .map_or(host_port, |(_, rest)| rest);
    after_host
        .rsplit_once(':')
        .is_some_and(|(_, port)| !port.is_empty())
}

/// Traffic filtering and timeout policy enforced by `LocalProxyBridge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyPolicy {
    /// Domain suffixes blocked at CONNECT / request time (e.g. `"doubleclick.net"`).
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    /// How long, in milliseconds, the bridge may take to open a route for one request:
    /// resolving and connecting to the upstream proxy (or, without one, the target) and
    /// completing the proxy handshake.
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
    /// How long, in milliseconds, an HTTP upstream proxy may leave a forwarded plain
    /// `http://` request without any answer. Counted from the last piece of the request
    /// that was passed on to it.
    ///
    /// Whether the proxy or the site behind it is the slow one cannot be told, and some
    /// sites hold a request back on purpose until they have something to say. So this is
    /// to be much longer than `connect_timeout_ms`.
    #[serde(default = "default_response_timeout_ms")]
    pub response_timeout_ms: u64,
}

fn default_connect_timeout_ms() -> u64 {
    15_000
}

fn default_response_timeout_ms() -> u64 {
    120_000
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            blocked_domains: Vec::new(),
            connect_timeout_ms: default_connect_timeout_ms(),
            response_timeout_ms: default_response_timeout_ms(),
        }
    }
}

impl ProxyPolicy {
    /// Returns `true` if `host` matches or is a subdomain of any blocked domain.
    pub fn is_blocked(&self, host: &str) -> bool {
        let host_lc = host.trim_end_matches('.').to_ascii_lowercase();
        self.blocked_domains.iter().any(|rule| {
            let rule_lc = rule.trim_start_matches('.').to_ascii_lowercase();
            host_lc == rule_lc || host_lc.ends_with(&format!(".{rule_lc}"))
        })
    }
}

/// Traffic counters for observability and bandwidth accounting.
#[derive(Debug, Default)]
pub struct ProxyMetrics {
    pub total_requests: AtomicU64,
    pub blocked_requests: AtomicU64,
    /// Requests the bridge could not forward: the upstream proxy or the target was
    /// unreachable, refused the request or rejected the credentials, or the request was
    /// malformed. Blocked requests are not counted here.
    pub failed_requests: AtomicU64,
    pub bytes_tx: AtomicU64,
    pub bytes_rx: AtomicU64,
    last_error: Mutex<Option<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProxyMetricsSnapshot {
    pub total_requests: u64,
    pub blocked_requests: u64,
    #[serde(default)]
    pub failed_requests: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
    /// Why the most recent failed request failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
}

impl ProxyMetrics {
    pub fn snapshot(&self) -> ProxyMetricsSnapshot {
        ProxyMetricsSnapshot {
            total_requests: self.total_requests.load(Ordering::Relaxed),
            blocked_requests: self.blocked_requests.load(Ordering::Relaxed),
            failed_requests: self.failed_requests.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
            last_error: self.last_error(),
        }
    }

    /// Counts a request that could not be forwarded and remembers why. Returns whether
    /// the reason differs from that of the failure before it.
    pub fn record_failure(&self, reason: &str) -> bool {
        let mut last_error = self.lock_last_error();
        let is_news = last_error.as_deref() != Some(reason);
        if is_news {
            *last_error = Some(reason.to_string());
        }
        // Counted while the reason is locked, so whoever sees the new count finds it.
        self.failed_requests.fetch_add(1, Ordering::Relaxed);
        is_news
    }

    /// Why the most recent failed request failed.
    pub fn last_error(&self) -> Option<String> {
        self.lock_last_error().clone()
    }

    fn lock_last_error(&self) -> std::sync::MutexGuard<'_, Option<String>> {
        self.last_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(host: &str, port: u16, user: Option<&str>, pass: Option<&str>) -> UpstreamProxy {
        UpstreamProxy::Http {
            host: host.to_string(),
            port,
            username: user.map(str::to_string),
            password: pass.map(str::to_string),
        }
    }

    fn https(host: &str, port: u16, user: Option<&str>, pass: Option<&str>) -> UpstreamProxy {
        UpstreamProxy::Https {
            host: host.to_string(),
            port,
            username: user.map(str::to_string),
            password: pass.map(str::to_string),
        }
    }

    fn socks5(host: &str, port: u16, user: Option<&str>, pass: Option<&str>) -> UpstreamProxy {
        UpstreamProxy::Socks5 {
            host: host.to_string(),
            port,
            username: user.map(str::to_string),
            password: pass.map(str::to_string),
        }
    }

    #[test]
    fn credentials_are_percent_decoded() {
        assert_eq!(
            UpstreamProxy::parse("http://user:p%40ss%3Aw%25rd@10.0.0.1:3128"),
            Ok(http("10.0.0.1", 3128, Some("user"), Some("p@ss:w%rd")))
        );
        assert_eq!(
            UpstreamProxy::parse("socks5://us%2Fer:%E5%AF%86%E7%A0%81@proxy.example:1080"),
            Ok(socks5("proxy.example", 1080, Some("us/er"), Some("密码")))
        );
    }

    #[test]
    fn credentials_written_without_encoding_come_through_unchanged() {
        // The URL parser encodes these itself; decoding must give the original back.
        assert_eq!(
            UpstreamProxy::parse("http://us er:p@ss word@h:1"),
            Ok(http("h", 1, Some("us er"), Some("p@ss word")))
        );
        // A `%` that is not an escape stays.
        assert_eq!(
            UpstreamProxy::parse("http://u:100%sure@h:1"),
            Ok(http("h", 1, Some("u"), Some("100%sure")))
        );
        assert_eq!(
            UpstreamProxy::parse("socks5://user@h"),
            Ok(socks5("h", 1080, Some("user"), None))
        );
        assert_eq!(
            UpstreamProxy::parse("socks5://user:@h"),
            Ok(socks5("h", 1080, Some("user"), None))
        );
    }

    #[test]
    fn credentials_that_are_not_utf8_are_refused() {
        let err = UpstreamProxy::parse("http://user:%ff%fe@h:1").unwrap_err();
        assert!(err.contains("password"), "{err}");
    }

    #[test]
    fn ipv6_hosts_lose_their_brackets() {
        assert_eq!(
            UpstreamProxy::parse("socks5://[::1]:1080"),
            Ok(socks5("::1", 1080, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("http://u:p@[2001:db8::2]"),
            Ok(http("2001:db8::2", 8080, Some("u"), Some("p")))
        );
        assert_eq!(
            UpstreamProxy::parse("socks5h://[2001:DB8:0:0::2]"),
            Ok(socks5("2001:db8::2", 1080, None, None))
        );
    }

    #[test]
    fn explicit_ports_are_kept_even_when_they_are_the_scheme_default() {
        assert_eq!(
            UpstreamProxy::parse("http://h:80"),
            Ok(http("h", 80, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("http://h:80/"),
            Ok(http("h", 80, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("http://u:p@[::1]:80"),
            Ok(http("::1", 80, Some("u"), Some("p")))
        );
        assert_eq!(
            UpstreamProxy::parse("http://h"),
            Ok(http("h", 8080, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("http://h:"),
            Ok(http("h", 8080, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("http://u:80@h"),
            Ok(http("h", 8080, Some("u"), Some("80")))
        );
        assert_eq!(
            UpstreamProxy::parse("http://[::80]"),
            Ok(http("::80", 8080, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("socks5://h"),
            Ok(socks5("h", 1080, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse(" socks5://h:9050 "),
            Ok(socks5("h", 9050, None, None))
        );
    }

    #[test]
    fn an_https_proxy_is_one_of_its_own_kind_on_port_443() {
        assert_eq!(
            UpstreamProxy::parse("https://proxy.example"),
            Ok(https("proxy.example", 443, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("https://user:p%40ss@proxy.example:8443"),
            Ok(https("proxy.example", 8443, Some("user"), Some("p@ss")))
        );
        // A port that is written out is kept, whichever scheme it is the usual one of.
        assert_eq!(
            UpstreamProxy::parse("https://proxy.example:443/"),
            Ok(https("proxy.example", 443, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("https://proxy.example:80"),
            Ok(https("proxy.example", 80, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("http://proxy.example:443"),
            Ok(http("proxy.example", 443, None, None))
        );
        assert_eq!(
            UpstreamProxy::parse("HTTPS://u:p@[2001:db8::2]"),
            Ok(https("2001:db8::2", 443, Some("u"), Some("p")))
        );
    }

    #[test]
    fn unusable_urls_are_refused_without_repeating_them() {
        for raw in [
            "socks5://user:hunter2@:1080",
            "https://user:hunter2@:443",
            "ftp://user:hunter2@h:21",
            "user:hunter2@h:8080",
            "http://user:hunter2@h:99999",
            "socks4://user:hunter2@h",
            "",
        ] {
            let err = UpstreamProxy::parse(raw).expect_err(raw);
            assert!(!err.contains("hunter2"), "{err}");
        }
    }

    #[test]
    fn failures_are_counted_with_their_reason() {
        let metrics = ProxyMetrics::default();
        assert_eq!(metrics.snapshot().last_error, None);
        assert!(metrics.record_failure("first"));
        assert!(!metrics.record_failure("first"));
        assert!(metrics.record_failure("second"));
        let snapshot = metrics.snapshot();
        assert_eq!(snapshot.failed_requests, 3);
        assert_eq!(snapshot.last_error.as_deref(), Some("second"));
    }
}
