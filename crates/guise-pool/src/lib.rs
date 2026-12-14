//! Cross-platform Chromium process pool and Per-Context session scheduler.
//!
//! Runs a bounded pool of Chromium processes, multiplexing multiple isolated
//! `BrowserContext` sessions per process to achieve low memory overhead and
//! high concurrency, while guaranteeing OS-level process-tree cleanup.

pub mod error;
pub mod launcher;
pub mod pool;
pub mod process_guard;

pub use error::PoolError;
pub use launcher::{BrowserInstance, LaunchConfig, discover_chromium_binary};
pub use pool::{BrowserPool, PoolConfig, PoolStats, SessionHandle, SessionRequest};
