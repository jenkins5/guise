use std::path::PathBuf;

use guise_cdp::CdpError;
use guise_profile::CoherenceIssue;
use guise_proxy::{ExitError, ProxyError};
use thiserror::Error;

use crate::files::FileError;

#[derive(Debug, Error)]
pub enum PoolError {
    #[error(
        "no Chromium or fingerprint-chromium binary found; set GUISE_BROWSER_PATH or pass --browser-path"
    )]
    BrowserNotFound,
    #[error(
        "browser path `{}` cannot be used: {reason}. It was set explicitly (--browser-path or GUISE_BROWSER_PATH), so no other browser is tried",
        .path.display()
    )]
    BrowserPathUnusable { path: PathBuf, reason: String },
    #[error(
        "binary `{path}` is stock Chromium/Chrome without `--fingerprint` patch support; install fingerprint-chromium or opt in explicitly with --allow-stock-chromium"
    )]
    UnsupportedBrowser { path: PathBuf },
    #[error("generate_options cannot be used: {0}")]
    InvalidGenerateOptions(String),
    #[error("profile failed coherence check: {0:?}")]
    IncoherentProfile(Vec<CoherenceIssue>),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("{0}")]
    Files(#[from] FileError),
    #[error("proxy bridge error: {0}")]
    Proxy(#[from] ProxyError),
    #[error("CDP error: {0}")]
    Cdp(#[from] CdpError),
    /// The session was to take its time zone and language from where its traffic leaves,
    /// and that could not be found out.
    #[error(
        "{0}. Nothing was started; give `timezone` and `locale` in `generate_options` to do without the lookup"
    )]
    ExitLookup(#[from] ExitError),
    #[error(
        "{service} named no {missing} for where the session's traffic leaves. Nothing was started; give `{option}` in `generate_options` to do without it"
    )]
    ExitUnknown {
        service: String,
        missing: &'static str,
        option: &'static str,
    },
    #[error("pool is shutting down or closed")]
    PoolClosed,
    #[error("failed to acquire browser capacity: {0}")]
    Capacity(String),
    #[error(
        "profile directory `{}` is already in use by another browser; close that session first",
        .0.display()
    )]
    ProfileDirInUse(PathBuf),
    #[error("profile directory `{}` cannot be used: {reason}", .path.display())]
    ProfileDirUnusable { path: PathBuf, reason: String },
    #[error("session setup task ended abnormally: {0}")]
    SetupAborted(String),
}
