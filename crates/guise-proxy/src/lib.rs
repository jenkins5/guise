//! Embedded asynchronous local proxy bridge for Chromium sessions.
//!
//! Solves Chromium's lack of native SOCKS5 username/password authentication,
//! prevents local DNS leaks by delegating domain resolution to SOCKS5 upstreams,
//! and supports fast domain-level request blocking to cut renderer RAM and bandwidth.

pub mod bridge;
pub mod config;
pub mod exit;
pub mod tls;

pub use bridge::{LocalProxyBridge, ProxyError};
pub use config::{ProxyMetrics, ProxyMetricsSnapshot, ProxyPolicy, UpstreamProxy};
pub use exit::{ExitError, ExitLocation, ExitLocator};
pub use tls::TlsTrust;
