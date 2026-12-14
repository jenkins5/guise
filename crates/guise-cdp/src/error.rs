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
    #[error("CDP operation timed out: {0}")]
    Timeout(String),
    #[error("unexpected CDP response shape: {0}")]
    UnexpectedResponse(String),
}
