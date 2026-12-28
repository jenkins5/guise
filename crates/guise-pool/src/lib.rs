//! Cross-platform Chromium process pool and Per-Context session scheduler.
//!
//! Supports both `Dedicated` isolation (one Chromium process per fingerprint seed,
//! guaranteeing full Canvas/Audio/Font/GPU isolation on `fingerprint-chromium` 148)
//! and `Shared` isolation (multiplexing multiple `BrowserContext` sessions per
//! Chromium process for minimal RAM usage).

pub mod error;
pub mod files;
pub mod launcher;
pub mod pool;
pub mod process_guard;

pub use error::PoolError;
pub use files::{FileError, HandedFile, IncomingFile, SessionFiles};
pub use launcher::{
    BROWSER_PATH_ENV, BrowserCapabilities, BrowserInstance, BrowserKind, LaunchConfig,
    detect_browser_version, probe_browser_binary, requested_browser_path, resolve_browser_binary,
    resolve_browser_binary_off_thread,
};
pub use pool::{BrowserPool, IsolationMode, PoolConfig, PoolStats, SessionHandle, SessionRequest};
