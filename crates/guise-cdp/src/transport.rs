use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, broadcast, mpsc, oneshot};
use tokio::task::JoinHandle;
use tokio_tungstenite::connect_async_with_config;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;
use tracing::{debug, warn};

use crate::error::CdpError;

/// CDP methods blocked at the transport layer because they expose automation to anti-bot scripts.
const FORBIDDEN_METHODS: &[&str] = &["Runtime.enable"];

/// What the browser itself answers for a page, whether or not the page's process is alive:
/// how a page that has crashed is brought back, and what may arrive while it is.
/// Everything else is passed on to that process and gets no answer without it, or a
/// meaningless one.
const ANSWERED_BY_BROWSER: &[&str] = &[
    "Fetch.continueRequest",
    "Fetch.enable",
    "Fetch.failRequest",
    "Page.bringToFront",
    "Page.getNavigationHistory",
    "Page.navigate",
    "Page.navigateToHistoryEntry",
    "Page.reload",
    "Page.stopLoading",
];

/// Largest CDP message accepted from the browser. Chromium sends each response as one frame,
/// and the library default of 16 MiB per frame is exceeded by large `Runtime.evaluate`
/// results and screenshots; exceeding the limit tears down the whole connection.
const MAX_CDP_MESSAGE_BYTES: usize = 256 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct CdpEvent {
    pub session_id: Option<String>,
    pub method: String,
    pub params: Value,
}

#[derive(Debug, Serialize)]
struct OutgoingCommand<'a> {
    id: u64,
    method: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<Value>,
    #[serde(rename = "sessionId", skip_serializing_if = "Option::is_none")]
    session_id: Option<&'a str>,
}

#[derive(Debug, Deserialize)]
struct IncomingMessage {
    id: Option<u64>,
    method: Option<String>,
    params: Option<Value>,
    result: Option<Value>,
    error: Option<IncomingError>,
    #[serde(rename = "sessionId")]
    session_id: Option<String>,
}

#[derive(Debug, Deserialize)]
struct IncomingError {
    code: i64,
    message: String,
}

/// The commands that have not been answered, and the sessions that cannot answer any.
#[derive(Default)]
struct InFlight {
    commands: HashMap<u64, Command>,
    /// Sessions of pages and frames whose process is gone.
    crashed: HashSet<String>,
}

struct Command {
    /// The session it was sent to, if it takes the process of its page to answer it.
    needs_page: Option<String>,
    answer: oneshot::Sender<Result<Value, CdpError>>,
}

impl InFlight {
    /// Keeps track of which pages have crashed. Every session of a page is told of its
    /// crash, one that joins it afterwards as well. A command its process was still to
    /// answer never will be, so it fails now.
    fn note(&mut self, event: &CdpEvent) {
        match (event.method.as_str(), &event.session_id) {
            ("Inspector.targetCrashed", Some(session_id)) => {
                debug!(session_id, "a page has crashed");
                let lost = self
                    .commands
                    .extract_if(|_, command| command.needs_page.as_ref() == Some(session_id));
                for (_, command) in lost {
                    let _ = command.answer.send(Err(CdpError::PageCrashed));
                }
                self.crashed.insert(session_id.clone());
            }
            ("Inspector.targetReloadedAfterCrash", Some(session_id)) => {
                self.crashed.remove(session_id);
            }
            ("Target.detachedFromTarget", _) => {
                if let Some(session_id) = event.params["sessionId"].as_str() {
                    self.crashed.remove(session_id);
                }
            }
            _ => {}
        }
    }
}

/// Someone who must not miss certain events (see [`CdpTransport::listen`]).
struct Listener {
    methods: &'static [&'static str],
    events: mpsc::UnboundedSender<CdpEvent>,
}

type Listeners = Arc<std::sync::Mutex<Vec<Listener>>>;

/// Multiplexed async WebSocket transport for Chromium DevTools Protocol.
pub struct CdpTransport {
    next_id: AtomicU64,
    outgoing_tx: mpsc::UnboundedSender<Message>,
    in_flight: Arc<Mutex<InFlight>>,
    events_tx: broadcast::Sender<CdpEvent>,
    listeners: Listeners,
    io_task: JoinHandle<()>,
}

impl CdpTransport {
    pub async fn connect(ws_url: &str) -> Result<Self, CdpError> {
        let ws_config = WebSocketConfig::default()
            .max_message_size(Some(MAX_CDP_MESSAGE_BYTES))
            .max_frame_size(Some(MAX_CDP_MESSAGE_BYTES));
        let (ws_stream, _response) =
            connect_async_with_config(ws_url, Some(ws_config), false).await?;
        let (mut write, mut read) = ws_stream.split();

        let (outgoing_tx, mut outgoing_rx) = mpsc::unbounded_channel::<Message>();
        let in_flight = Arc::<Mutex<InFlight>>::default();
        let (events_tx, _) = broadcast::channel(512);

        let listeners = Listeners::default();

        let in_flight_reader = Arc::clone(&in_flight);
        let events_reader = events_tx.clone();
        let listeners_reader = Arc::clone(&listeners);

        let io_task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    maybe_out = outgoing_rx.recv() => {
                        match maybe_out {
                            Some(msg) => {
                                if let Err(err) = write.send(msg).await {
                                    warn!("CDP websocket send error: {err}");
                                    break;
                                }
                            }
                            None => break,
                        }
                    }
                    maybe_in = read.next() => {
                        match maybe_in {
                            Some(Ok(Message::Text(text))) => {
                                match serde_json::from_str::<IncomingMessage>(&text) {
                                    Ok(msg) => {
                                        if let Some(id) = msg.id {
                                            let command = in_flight_reader.lock().await.commands.remove(&id);
                                            if let Some(command) = command {
                                                let outcome = if let Some(err) = msg.error {
                                                    Err(CdpError::Protocol {
                                                        code: err.code,
                                                        message: err.message,
                                                    })
                                                } else {
                                                    Ok(msg.result.unwrap_or(Value::Null))
                                                };
                                                let _ = command.answer.send(outcome);
                                            }
                                        } else if let Some(method) = msg.method {
                                            let event = CdpEvent {
                                                session_id: msg.session_id,
                                                method,
                                                params: msg.params.unwrap_or(Value::Null),
                                            };
                                            in_flight_reader.lock().await.note(&event);
                                            listeners_reader
                                                .lock()
                                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                                .retain(|listener| {
                                                    !listener.methods.contains(&event.method.as_str())
                                                        || listener.events.send(event.clone()).is_ok()
                                                });
                                            let _ = events_reader.send(event);
                                        }
                                    }
                                    Err(err) => {
                                        debug!("ignoring malformed CDP frame: {err}");
                                    }
                                }
                            }
                            Some(Ok(Message::Close(_))) | None => break,
                            Some(Ok(_)) => {}
                            Some(Err(err)) => {
                                warn!("CDP websocket read error: {err}");
                                break;
                            }
                        }
                    }
                }
            }

            // Refuse new commands first, so a caller racing with the disconnect either fails
            // to enqueue or has its pending entry drained below instead of waiting for a timeout.
            outgoing_rx.close();

            // Fail all remaining in-flight callers on disconnect.
            let mut guard = in_flight_reader.lock().await;
            for (_, command) in guard.commands.drain() {
                let _ = command.answer.send(Err(CdpError::Closed));
            }
        });

        Ok(Self {
            next_id: AtomicU64::new(1),
            outgoing_tx,
            in_flight,
            events_tx,
            listeners,
            io_task,
        })
    }

    /// Every event with one of these names from now on, none left out. [`Self::subscribe`]
    /// drops events on a receiver that falls behind; this is for the few events whose
    /// loss would leave a page waiting forever, and whose receiver always keeps reading.
    pub fn listen(&self, methods: &'static [&'static str]) -> mpsc::UnboundedReceiver<CdpEvent> {
        let (events, receiver) = mpsc::unbounded_channel();
        self.listeners
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(Listener { methods, events });
        receiver
    }

    pub fn subscribe(&self) -> broadcast::Receiver<CdpEvent> {
        self.events_tx.subscribe()
    }

    /// Returns `true` once the WebSocket to the browser is gone (browser exited, crashed,
    /// or the connection was dropped). A closed transport never recovers.
    pub fn is_closed(&self) -> bool {
        self.outgoing_tx.is_closed()
    }

    /// Whether the process of the page or frame this session belongs to is gone.
    pub(crate) async fn has_crashed(&self, session_id: &str) -> bool {
        self.in_flight.lock().await.crashed.contains(session_id)
    }

    /// Sends a command and waits for its answer, for at most `timeout`. One that a page
    /// has to answer fails with [`CdpError::PageCrashed`] as soon as the page is known to
    /// have crashed.
    pub async fn send_command(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Option<Value>,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        let posted = self.post_command(session_id, method, params).await?;
        self.answer(posted, timeout).await
    }

    /// Sends a command and returns without waiting for its answer, which
    /// [`answer`](Self::answer) is to be asked for afterwards. Commands are sent in the
    /// order this is called.
    ///
    /// For what a target answers only later: one that is held back at its start may
    /// answer nothing before it is let go, so whatever it is to be told first has to be
    /// on its way before the command that lets it go.
    pub(crate) async fn post_command(
        &self,
        session_id: Option<&str>,
        method: &str,
        params: Option<Value>,
    ) -> Result<Posted, CdpError> {
        if FORBIDDEN_METHODS.contains(&method) {
            return Err(CdpError::ForbiddenStealthMethod(method.to_string()));
        }

        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let payload = serde_json::to_string(&OutgoingCommand {
            id,
            method,
            params,
            session_id,
        })?;

        let (tx, rx) = oneshot::channel();
        let needs_page = session_id
            .filter(|_| !ANSWERED_BY_BROWSER.contains(&method))
            .map(str::to_string);
        {
            let mut in_flight = self.in_flight.lock().await;
            if needs_page
                .as_ref()
                .is_some_and(|session_id| in_flight.crashed.contains(session_id))
            {
                return Err(CdpError::PageCrashed);
            }
            let command = Command {
                needs_page,
                answer: tx,
            };
            in_flight.commands.insert(id, command);
        }

        if self
            .outgoing_tx
            .send(Message::Text(payload.into()))
            .is_err()
        {
            self.in_flight.lock().await.commands.remove(&id);
            return Err(CdpError::Closed);
        }

        Ok(Posted {
            id,
            method: method.to_string(),
            answer: rx,
        })
    }

    /// Waits for the answer to a command that was sent with
    /// [`post_command`](Self::post_command), for at most `timeout` from now.
    pub(crate) async fn answer(
        &self,
        posted: Posted,
        timeout: Duration,
    ) -> Result<Value, CdpError> {
        match tokio::time::timeout(timeout, posted.answer).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(CdpError::Closed),
            Err(_) => {
                self.in_flight.lock().await.commands.remove(&posted.id);
                Err(CdpError::Timeout(posted.method))
            }
        }
    }
}

/// A command that is on its way and has not been answered yet.
pub(crate) struct Posted {
    id: u64,
    method: String,
    answer: oneshot::Receiver<Result<Value, CdpError>>,
}

impl Drop for CdpTransport {
    fn drop(&mut self) {
        self.io_task.abort();
    }
}

/// Polls `http://127.0.0.1:<port>/json/version` without pulling in an HTTP client stack,
/// returning Chromium's `webSocketDebuggerUrl`.
pub async fn fetch_browser_ws_url(port: u16, timeout: Duration) -> Result<String, CdpError> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut last_err = String::from("no attempts made");

    while tokio::time::Instant::now() < deadline {
        match try_fetch_version_json(port).await {
            Ok(ws_url) => return Ok(ws_url),
            Err(err) => {
                last_err = err;
                tokio::time::sleep(Duration::from_millis(75)).await;
            }
        }
    }

    Err(CdpError::Discovery(format!(
        "timed out waiting for Chromium debugger on port {port}: {last_err}"
    )))
}

async fn try_fetch_version_json(port: u16) -> Result<String, String> {
    let mut stream = TcpStream::connect(("127.0.0.1", port))
        .await
        .map_err(|e| format!("tcp connect failed: {e}"))?;
    let req = format!(
        "GET /json/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
    );
    stream
        .write_all(req.as_bytes())
        .await
        .map_err(|e| format!("http write failed: {e}"))?;

    let mut raw = Vec::with_capacity(1024);
    stream
        .read_to_end(&mut raw)
        .await
        .map_err(|e| format!("http read failed: {e}"))?;

    let body_start = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map(|p| p + 4)
        .ok_or_else(|| "incomplete HTTP response".to_string())?;
    let body = &raw[body_start..];
    let parsed: Value =
        serde_json::from_slice(body).map_err(|e| format!("invalid json body: {e}"))?;

    parsed
        .get("webSocketDebuggerUrl")
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .ok_or_else(|| "missing `webSocketDebuggerUrl` field".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forbidden_methods_contains_runtime_enable() {
        assert!(FORBIDDEN_METHODS.contains(&"Runtime.enable"));
    }
}
