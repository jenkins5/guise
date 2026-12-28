//! Minimal, high-concurrency stealth CDP client over a single multiplexed WebSocket.
//!
//! Design invariants:
//! - Never invokes `Runtime.enable` (enforced at the transport boundary).
//! - Uses Chromium's `flatten: true` session multiplexing so dozens of isolated
//!   `BrowserContext` targets share one WebSocket per browser process.
//! - Evaluates page scripts inside an isolated world via `Page.createIsolatedWorld`.

#[cfg(test)]
mod against_a_fake;
pub mod content;
pub mod dialogs;
pub mod downloads;
pub mod elements;
pub mod error;
mod humanize;
pub mod navigation;
pub mod pages;
pub mod resources;
pub mod session;
pub mod snapshot;
pub mod transport;

pub use content::{ContentFormat, ContentOptions, PageContent};
pub use dialogs::{DialogKind, DialogLog, DialogPolicy, DialogRecord};
pub use downloads::{DownloadDir, DownloadLog, DownloadPolicy, DownloadRecord, DownloadState};
pub use elements::{ElementReport, ElementState, ElementTarget};
pub use error::CdpError;
pub use navigation::{Direction, HistoryEntry, Navigation, NavigationOutcome, WaitUntil};
pub use pages::{PageReport, PageRules};
pub use resources::ResourceType;
pub use session::{
    FrameInfo, FrameRect, MouseButton, OverrideScope, PageInfo, PageTarget, StealthCdpClient,
    TargetSession, override_commands,
};
pub use snapshot::{Snapshot, SnapshotElement, SnapshotOptions};
pub use transport::{CdpEvent, CdpTransport, fetch_browser_ws_url};
