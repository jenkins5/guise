use thiserror::Error;

#[derive(Debug, Error)]
pub enum CdpError {
    #[error("forbidden CDP method `{0}` blocked by stealth policy")]
    ForbiddenStealthMethod(String),
    #[error("failed to discover browser debugger websocket: {0}")]
    Discovery(String),
    #[error("websocket error: {0}")]
    WebSocket(#[from] tokio_tungstenite::tungstenite::Error),
    #[error("serialization error: {0}")]
    Serde(#[from] serde_json::Error),
    #[error("CDP protocol error ({code}): {message}")]
    Protocol { code: i64, message: String },
    #[error("CDP transport closed")]
    Closed,
    /// The process that ran the page is gone. The browser and its other pages are not.
    #[error("the page has crashed: navigate or reload it, or close it")]
    PageCrashed,
    #[error("CDP operation timed out: {0}")]
    Timeout(String),
    #[error("browser rejected {field} `{value}`: {reason}")]
    InvalidOverride {
        field: &'static str,
        value: String,
        reason: String,
    },
    #[error("unsupported key `{0}`")]
    UnsupportedKey(String),
    #[error("cannot navigate to `{0}`: not a valid URL")]
    InvalidUrl(String),
    #[error("navigation to `{url}` failed: {reason}")]
    NavigationFailed { url: String, reason: String },
    #[error("there is no page to go {0} to")]
    NoHistory(&'static str),
    #[error("navigation to `{url}` timed out after {timeout_ms} ms waiting for {waiting_for}")]
    NavigationTimeout {
        url: String,
        timeout_ms: u64,
        waiting_for: &'static str,
    },
    #[error("page `{0}` is not one of this session's pages")]
    UnknownPage(String),
    #[error("frame `{0}` is not in this page")]
    UnknownFrame(String),
    #[error("`{0}` is not a CSS selector")]
    InvalidSelector(String),
    #[error("nothing in the page matches `{0}`")]
    NoMatch(String),
    #[error(
        "element `{0}` is not in the page any more, or no snapshot named it: take a new snapshot"
    )]
    UnknownElement(String),
    /// It was not ready in time, and might have been later.
    #[error("`{element}` was not ready within {timeout_ms} ms: {reason}")]
    ElementNotReady {
        element: String,
        timeout_ms: u64,
        reason: String,
    },
    /// It cannot do what it was asked to, however long one waits.
    #[error("`{element}` {reason}")]
    ElementRefused { element: String, reason: String },
    #[error("unexpected CDP response shape: {0}")]
    UnexpectedResponse(String),
}
