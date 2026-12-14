use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use url::Url;

/// Upstream network egress configuration for a browser process or `BrowserContext`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    Socks5 {
        host: String,
        port: u16,
        username: Option<String>,
        password: Option<String>,
    },
}

impl UpstreamProxy {
    /// Parses a standard proxy URL such as `http://user:pass@1.2.3.4:8080`
    /// or `socks5://user:pass@1.2.3.4:1080` (or `socks5h://...`).
    pub fn parse(raw: &str) -> Result<Self, String> {
        let parsed = Url::parse(raw).map_err(|e| format!("invalid proxy url `{raw}`: {e}"))?;
        let host = parsed
            .host_str()
            .ok_or_else(|| format!("proxy url `{raw}` missing host"))?
            .to_string();
        let username = if parsed.username().is_empty() {
            None
        } else {
            Some(parsed.username().to_string())
        };
        let password = parsed.password().map(ToString::to_string);

        match parsed.scheme() {
            "http" => Ok(Self::Http {
                host,
                port: parsed.port().unwrap_or(8080),
                username,
                password,
            }),
            "socks5" | "socks5h" => Ok(Self::Socks5 {
                host,
                port: parsed.port().unwrap_or(1080),
                username,
                password,
            }),
            other => Err(format!("unsupported proxy scheme `{other}`")),
        }
    }
}

/// Traffic filtering and timeout policy enforced by `LocalProxyBridge`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProxyPolicy {
    /// Domain suffixes blocked at CONNECT / request time (e.g. `"doubleclick.net"`).
    #[serde(default)]
    pub blocked_domains: Vec<String>,
    /// Upstream TCP connection timeout in milliseconds.
    #[serde(default = "default_connect_timeout_ms")]
    pub connect_timeout_ms: u64,
}

fn default_connect_timeout_ms() -> u64 {
    15_000
}

impl Default for ProxyPolicy {
    fn default() -> Self {
        Self {
            blocked_domains: Vec::new(),
            connect_timeout_ms: default_connect_timeout_ms(),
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

/// Lock-free traffic counters for observability and bandwidth accounting.
#[derive(Debug, Default)]
pub struct ProxyMetrics {
    pub total_requests: AtomicU64,
    pub blocked_requests: AtomicU64,
    pub bytes_tx: AtomicU64,
    pub bytes_rx: AtomicU64,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct ProxyMetricsSnapshot {
    pub total_requests: u64,
    pub blocked_requests: u64,
    pub bytes_tx: u64,
    pub bytes_rx: u64,
}

impl ProxyMetrics {
    pub fn snapshot(&self) -> ProxyMetricsSnapshot {
        ProxyMetricsSnapshot {
            total_requests: self.total_requests.load(Ordering::Relaxed),
            blocked_requests: self.blocked_requests.load(Ordering::Relaxed),
            bytes_tx: self.bytes_tx.load(Ordering::Relaxed),
            bytes_rx: self.bytes_rx.load(Ordering::Relaxed),
        }
    }
}
