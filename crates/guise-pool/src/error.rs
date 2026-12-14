use std::path::PathBuf;

use guise_cdp::CdpError;
use guise_profile::CoherenceIssue;
use guise_proxy::ProxyError;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum PoolError {
    #[error("no Chromium or fingerprint-chromium binary found; set GUISE_BROWSER_PATH or pass --browser-path")]
    BrowserNotFound,
    #[error(
        "binary `{path}` is stock Chromium/Chrome without `--fingerprint` patch support; install fingerprint-chromium or opt in explicitly with --allow-stock-chromium"
    )]
    UnsupportedBrowser { path: PathBuf },
    #[error("profile failed coherence check: {0:?}")]
    IncoherentProfile(Vec<CoherenceIssue>),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("proxy bridge error: {0}")]
    Proxy(#[from] ProxyError),
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    #[error("pool is shutting down or closed")]
    PoolClosed,
    #[error("failed to acquire browser capacity: {0}")]
    Capacity(String),
    #[error("session setup task ended abnormally: {0}")]
    SetupAborted(String),
}
