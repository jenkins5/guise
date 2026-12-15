//! Cross-platform Chromium process pool and Per-Context session scheduler.
//!
//! Supports both `Dedicated` isolation (one Chromium process per fingerprint seed,
//! guaranteeing full Canvas/Audio/Font/GPU isolation on `fingerprint-chromium` 148)
//! and `Shared` isolation (multiplexing multiple `BrowserContext` sessions per
//! Chromium process for minimal RAM usage).

pub mod error;
pub mod launcher;
pub mod pool;
pub mod process_guard;

pub use error::PoolError;
pub use launcher::{
    BrowserCapabilities, BrowserInstance, BrowserKind, LaunchConfig, detect_browser_version,
    discover_chromium_binary, probe_browser_binary,
};
pub use pool::{
    BrowserPool, IsolationMode, PoolConfig, PoolStats, SessionHandle, SessionRequest,
};
