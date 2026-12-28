use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use axum::body::Body;
use axum::extract::{FromRequestParts, Path, Query, RawPathParams, Request, State};
use axum::http::request::Parts;
use axum::http::{HeaderValue, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use futures_util::{Stream, StreamExt};
use guise_cdp::navigation::url_for_error;
use guise_cdp::{
    CdpError, ContentFormat, ContentOptions, DialogPolicy, DialogRecord, Direction, DownloadPolicy,
    DownloadRecord, DownloadState, ElementReport, ElementState, ElementTarget, FrameInfo,
    MouseButton, Navigation, PageContent, PageInfo, PageReport, ResourceType, Snapshot,
    SnapshotOptions, WaitUntil,
};
use guise_pool::{
    BrowserKind, BrowserPool, FileError, HandedFile, IsolationMode, PoolError, PoolStats,
    SessionFiles, SessionHandle, SessionRequest,
};
use guise_profile::{
    CoherenceIssue, FingerprintProfile, GenerateOptions, Platform, ProfileGenerator,
    validate_coherence,
};
use guise_proxy::{ExitLocation, ProxyMetrics, ProxyMetricsSnapshot, ProxyPolicy, UpstreamProxy};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncReadExt;
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot, watch};
use tracing::{error, info, warn};
use uuid::Uuid;

use crate::access::{AccessPolicy, Denied, MIN_RECOMMENDED_TOKEN_LEN, UrlRefusal};
use crate::mcp::{self, McpServer};

/// How often idle and dead sessions are looked for.
const REAP_INTERVAL: Duration = Duration::from_secs(2);

/// How long the last traces of the sessions (their files, for one) are given to go when
/// the process stops.
const SETTLE_TIME: Duration = Duration::from_secs(10);

/// How long a client is waited for when everything else has stopped: to send the rest of
/// its request, or to take the rest of its answer.
const PARTING_TIME: Duration = Duration::from_secs(3);

/// Longest navigation, or wait for an element, a request may ask for. A session is busy
/// for the whole wait.
const MAX_NAV_TIMEOUT_MS: u64 = 600_000;

/// How long an element is waited for unless a request says otherwise.
const DEFAULT_ELEMENT_TIMEOUT_MS: u64 = 10_000;

/// How long a download is waited for unless a request says otherwise.
const DEFAULT_DOWNLOAD_TIMEOUT_MS: u64 = 30_000;

/// Longest outline of a page unless a request says otherwise.
const DEFAULT_SNAPSHOT_CHARS: usize = 50_000;

/// The DevTools protocol's code for a command whose parameters the browser rejects.
const INVALID_PARAMS: i64 = -32602;

type ApiError = (StatusCode, Json<ErrorBody>);

/// A session as the server tracks it.
///
/// The browser handle sits behind `op`, which a request holds for as long as its browser
/// operation runs. Everything needed to describe the session is kept outside that lock,
/// so listing sessions never waits for a slow navigation.
struct SessionSlot {
    info: SessionInfo,
    created_at: Instant,
    last_active: std::sync::Mutex<Instant>,
    /// `None` once the session has been closed.
    op: Arc<Mutex<Option<SessionHandle>>>,
    /// Turns `true` when the session is about to be closed. An operation running on it
    /// gives up at that point, so closing never waits for a navigation to finish.
    closing: watch::Sender<bool>,
}

/// The facts about a session that never change while it is open.
struct SessionInfo {
    browser_id: Uuid,
    browser_context_id: String,
    browser_kind: BrowserKind,
    isolation_mode: IsolationMode,
    persistent: bool,
    worker_seed: u32,
    profile_seed: u32,
    platform: Platform,
    proxy_metrics: Option<Arc<ProxyMetrics>>,
    pages: PageReport,
    files: SessionFiles,
}

impl SessionSlot {
    fn new(handle: SessionHandle) -> Self {
        let now = Instant::now();
        Self {
            info: SessionInfo {
                browser_id: handle.browser_id(),
                browser_context_id: handle.browser_context_id().to_string(),
                browser_kind: handle.browser_kind(),
                isolation_mode: handle.isolation_mode(),
                persistent: handle.is_persistent(),
                worker_seed: handle.worker_seed(),
                profile_seed: handle.profile().seed,
                platform: handle.profile().platform,
                proxy_metrics: handle.proxy_bridge().map(|bridge| bridge.metrics()),
                pages: handle.page_report(),
                files: handle.files(),
            },
            created_at: now,
            last_active: std::sync::Mutex::new(now),
            op: Arc::new(Mutex::new(Some(handle))),
            closing: watch::Sender::new(false),
        }
    }

    /// Tells whatever is running on the session to give up.
    fn begin_close(&self) {
        self.closing.send_replace(true);
    }

    fn is_closing(&self) -> bool {
        *self.closing.borrow()
    }

    /// Resolves once the session is being closed.
    async fn closing(&self) {
        let mut closing = self.closing.subscribe();
        // The sender lives in `self`, so this cannot fail while it is awaited.
        let _ = closing.wait_for(|closing| *closing).await;
    }

    fn touch(&self) {
        *self.last_active.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
    }

    /// Waits for something that takes no operation on the session. It counts as active
    /// for as long as someone waits, up to `timeout`; `None` when that has passed.
    async fn wait_for<T>(
        &self,
        id: Uuid,
        timeout: Duration,
        what: impl Future<Output = T>,
    ) -> Result<Option<T>, ApiError> {
        let mut active = tokio::time::interval(Duration::from_secs(1));
        let deadline = tokio::time::sleep(timeout);
        tokio::pin!(what, deadline);
        loop {
            tokio::select! {
                biased;
                done = &mut what => return Ok(Some(done)),
                () = self.closing() => return Err(closed_meanwhile(id)),
                () = &mut deadline => return Ok(None),
                _ = active.tick() => self.touch(),
            }
        }
    }

    fn idle_for(&self) -> Duration {
        self.last_active
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }
}

/// Exclusive use of an open session for one browser operation.
///
/// The session counts as active when the operation starts and again when it ends, so a
/// long operation does not leave the session looking idle the moment it finishes.
struct SessionGuard {
    slot: Arc<SessionSlot>,
    op: OwnedMutexGuard<Option<SessionHandle>>,
}

impl SessionGuard {
    fn handle(&self) -> &SessionHandle {
        self.op
            .as_ref()
            .expect("lock_session only returns sessions that are still open")
    }

    /// Takes the handle out, which marks the session as closed.
    fn take_handle(&mut self) -> Option<SessionHandle> {
        self.op.take()
    }

    /// Runs one browser operation on the session, abandoning it if the session is closed
    /// in the meantime.
    async fn run<T>(
        &self,
        operation: impl Future<Output = Result<T, CdpError>>,
    ) -> Result<T, OperationError> {
        tokio::select! {
            biased;
            result = operation => result.map_err(OperationError::Browser),
            () = self.slot.closing() => Err(OperationError::SessionClosing),
        }
    }
}

/// Why a browser operation on a session produced no result.
enum OperationError {
    /// The browser reported a failure, or could not be reached.
    Browser(CdpError),
    /// The session was closed while the operation ran.
    SessionClosing,
}

impl Drop for SessionGuard {
    fn drop(&mut self) {
        self.slot.touch();
    }
}

#[derive(Clone)]
pub struct AppState {
    pool: BrowserPool,
    sessions: Arc<Mutex<HashMap<Uuid, Arc<SessionSlot>>>>,
    /// Set once no session may be added to `sessions` any more. Read and written while
    /// that is locked.
    stopping: Arc<AtomicBool>,
    session_idle_ttl: Duration,
    access: Arc<AccessPolicy>,
}

impl AppState {
    pub fn new(pool: BrowserPool, session_idle_ttl: Duration, access: AccessPolicy) -> Self {
        Self {
            pool,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            stopping: Arc::default(),
            session_idle_ttl,
            access: Arc::new(access),
        }
    }

    /// Closes every session and stops every browser. Whatever runs on a session, or waits
    /// for something to happen in it, is told so and gives up. When this returns, nothing
    /// of them is left on the machine.
    pub async fn shutdown_all(&self) {
        {
            let sessions = self.sessions.lock().await;
            self.stopping.store(true, Ordering::Relaxed);
            for slot in sessions.values() {
                slot.begin_close();
            }
        }
        // Queued creates fail right away, and those whose browser is just starting too.
        self.pool.shutdown().await;

        let entries: Vec<Arc<SessionSlot>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for slot in entries {
            let handle = slot.op.lock().await.take();
            if let Some(handle) = handle {
                handle.close().await;
            }
        }
        if !self.pool.settled(SETTLE_TIME).await {
            warn!("some sessions could not be cleaned up after within {SETTLE_TIME:?}");
        }
    }

    async fn snapshot(&self) -> Vec<(Uuid, Arc<SessionSlot>)> {
        let map = self.sessions.lock().await;
        map.iter()
            .map(|(id, slot)| (*id, Arc::clone(slot)))
            .collect()
    }

    /// Closes sessions whose browser is gone, and sessions idle longer than
    /// `session_idle_ttl` (when it is non-zero). A session that is busy with a request is
    /// skipped; a dead one is then closed by that request when it fails.
    pub async fn reap_sessions(&self) -> usize {
        let snapshot = self.snapshot().await;

        let mut reaped = 0usize;
        for (id, slot) in snapshot {
            let Ok(mut guard) = slot.op.try_lock() else {
                continue;
            };
            let Some(handle) = guard.as_ref() else {
                continue;
            };
            let dead = !handle.is_alive();
            let idle = !self.session_idle_ttl.is_zero() && slot.idle_for() >= self.session_idle_ttl;
            if !dead && !idle {
                continue;
            }

            let handle = guard.take();
            drop(guard);
            // Someone may be waiting for a download, or handing over a file.
            slot.begin_close();
            self.sessions.lock().await.remove(&id);
            if dead {
                warn!(session_id = %id, "closing session whose browser is gone");
            } else {
                warn!(session_id = %id, ttl_secs = self.session_idle_ttl.as_secs(), "reaping idle session");
            }
            if let Some(handle) = handle {
                handle.close().await;
                reaped += 1;
            }
        }
        reaped
    }
}

/// The API's routes, as they are once a request has been let in.
fn api_routes() -> Router<AppState> {
    Router::new()
        .route("/v1/profiles/generate", post(generate_profile))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}/navigate", post(navigate_session))
        .route("/v1/sessions/{id}/back", post(go_back))
        .route("/v1/sessions/{id}/forward", post(go_forward))
        .route("/v1/sessions/{id}/reload", post(reload_session))
        .route("/v1/sessions/{id}/content", get(session_content))
        .route("/v1/sessions/{id}/eval", post(eval_session))
        .route("/v1/sessions/{id}/screenshot", get(screenshot_session))
        .route("/v1/sessions/{id}/mouse", post(mouse_session))
        .route("/v1/sessions/{id}/keyboard", post(keyboard_session))
        .route("/v1/sessions/{id}/frames", get(session_frames))
        .route("/v1/sessions/{id}/snapshot", get(snapshot_session))
        .route("/v1/sessions/{id}/element", post(element_session))
        // The same on any other page of the session: a tab that was opened, or a
        // window one of its pages opened.
        .route(
            "/v1/sessions/{id}/pages",
            get(session_pages).post(open_session_page),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}",
            delete(close_session_page),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/navigate",
            post(navigate_session),
        )
        .route("/v1/sessions/{id}/pages/{page_id}/back", post(go_back))
        .route(
            "/v1/sessions/{id}/pages/{page_id}/forward",
            post(go_forward),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/reload",
            post(reload_session),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/content",
            get(session_content),
        )
        .route("/v1/sessions/{id}/pages/{page_id}/eval", post(eval_session))
        .route(
            "/v1/sessions/{id}/pages/{page_id}/screenshot",
            get(screenshot_session),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/mouse",
            post(mouse_session),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/keyboard",
            post(keyboard_session),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/frames",
            get(session_frames),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/snapshot",
            get(snapshot_session),
        )
        .route(
            "/v1/sessions/{id}/pages/{page_id}/element",
            post(element_session),
        )
        .route("/v1/sessions/{id}/dialogs", get(session_dialogs))
        .route("/v1/sessions/{id}/downloads", get(session_downloads))
        .route(
            "/v1/sessions/{id}/downloads/{seq}",
            get(session_download).delete(delete_session_download),
        )
        .route(
            "/v1/sessions/{id}/downloads/{seq}/file",
            get(session_download_file),
        )
        .route("/v1/sessions/{id}/files", get(session_files))
        .route(
            "/v1/sessions/{id}/files/{name}",
            put(hand_session_file).delete(delete_session_file),
        )
        .route(
            "/v1/sessions/{id}/cookies",
            get(session_cookies)
                .post(set_session_cookies)
                .delete(clear_session_cookies),
        )
        .route("/v1/sessions/{id}", delete(delete_session))
}

/// The API as MCP tools. A tool call goes to the routes directly: whoever can make one
/// has passed the access check, or is the process that started this one.
fn mcp_server(state: &AppState) -> McpServer {
    McpServer::new(
        api_routes().with_state(state.clone()),
        state.session_idle_ttl,
    )
}

pub fn router(state: AppState) -> Router {
    // Everything that touches a browser goes through the access check. `/health` stays
    // open so that a liveness probe needs no credentials.
    let api = api_routes()
        .route("/mcp", mcp::endpoint(mcp_server(&state)))
        .route_layer(middleware::from_fn_with_state(
            state.clone(),
            require_access,
        ));

    Router::new()
        .route("/health", get(health))
        .merge(api)
        .with_state(state)
}

/// Lets a request through to the API only if the access policy allows it.
async fn require_access(State(state): State<AppState>, request: Request, next: Next) -> Response {
    let headers = request.headers();
    let authorization = headers
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok());
    // A Host header that is not text names no host this server answers to.
    let host = match headers.get(header::HOST) {
        Some(value) => Some(value.to_str().unwrap_or("")),
        None => request
            .uri()
            .authority()
            .map(|authority| authority.as_str()),
    };

    match state.access.authorize(authorization, host) {
        Ok(()) => next.run(request).await,
        Err(Denied::Unauthorized) => (
            StatusCode::UNAUTHORIZED,
            [(header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer"))],
            Json(ErrorBody::new(
                "missing or invalid API token: send `Authorization: Bearer <token>`".to_string(),
            )),
        )
            .into_response(),
        Err(Denied::HostNotAllowed(host)) => api_error(
            StatusCode::FORBIDDEN,
            format!(
                "requests addressed to host `{host}` are not accepted: without an API token \
                 this server only answers to localhost. Set --api-token to reach it under \
                 another name"
            ),
        )
        .into_response(),
    }
}

pub async fn run_server(
    bind: SocketAddr,
    pool: BrowserPool,
    session_idle_ttl: Duration,
    access: AccessPolicy,
) -> Result<(), String> {
    let auth = if access.requires_token() {
        "bearer token"
    } else if bind.ip().is_loopback() {
        "none (loopback only)"
    } else {
        "none"
    };
    let profile_root = access
        .profile_root()
        .map(|root| root.display().to_string())
        .unwrap_or_else(|| "none (persistent profiles disabled)".to_string());
    if access
        .token_len()
        .is_some_and(|len| len < MIN_RECOMMENDED_TOKEN_LEN)
    {
        warn!(
            "the API token is shorter than {MIN_RECOMMENDED_TOKEN_LEN} characters and may be guessable"
        );
    }
    if !access.requires_token() && !bind.ip().is_loopback() {
        warn!(%bind, "serving WITHOUT authentication on a non-loopback address: anyone who can reach it can drive browsers on this machine");
    }
    if access.allows_local_urls() {
        warn!(
            "local URLs are allowed: API clients can read this machine's files through file:// pages"
        );
    }

    let state = AppState::new(pool, session_idle_ttl, access);
    let app = router(state.clone());

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| format!("failed to bind {bind}: {e}"))?;
    // The address actually bound: with port 0 the system picked one, and this line is
    // the only place to learn which.
    let bind = listener.local_addr().unwrap_or(bind);
    info!(
        %bind,
        idle_ttl_secs = session_idle_ttl.as_secs(),
        auth,
        profile_root,
        "guise control server listening"
    );

    let reaper_state = state.clone();
    let reaper_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(REAP_INTERVAL);
        loop {
            interval.tick().await;
            let _ = reaper_state.reap_sessions().await;
        }
    });

    let shutdown_state = state.clone();
    let (all_closed, everything_closed) = oneshot::channel();
    let serving = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let signal = shutdown_signal().await;
            info!(
                signal,
                "received shutdown signal, closing browser sessions..."
            );
            shutdown_state.shutdown_all().await;
            let _ = all_closed.send(());
        })
        .into_future();
    // The server waits for every request it has taken on, and one ends only when its
    // client has sent the whole of it and taken the whole answer.
    let out_of_patience = async {
        if everything_closed.await.is_err() {
            std::future::pending::<()>().await;
        }
        tokio::time::sleep(PARTING_TIME).await;
    };
    let serve_result = tokio::select! {
        served = serving => served.map_err(|e| format!("server error: {e}")),
        () = out_of_patience => {
            warn!("leaving clients behind that did not finish within {PARTING_TIME:?}");
            Ok(())
        }
    };

    reaper_task.abort();
    serve_result
}

/// Serves one MCP client over this process's standard input and output, until the
/// client closes the input or the process is told to stop. Every browser is closed on
/// the way out.
pub async fn run_mcp_stdio(pool: BrowserPool, session_idle_ttl: Duration, access: AccessPolicy) {
    if access.allows_local_urls() {
        warn!(
            "local URLs are allowed: the MCP client can read this machine's files through file:// pages"
        );
    }
    let state = AppState::new(pool, session_idle_ttl, access);
    let server = mcp_server(&state);

    let reaper_state = state.clone();
    let reaper_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(REAP_INTERVAL);
        loop {
            interval.tick().await;
            let _ = reaper_state.reap_sessions().await;
        }
    });

    info!(
        idle_ttl_secs = session_idle_ttl.as_secs(),
        "guise MCP server ready on standard input and output"
    );
    tokio::select! {
        () = mcp::serve_stdio(server, tokio::io::stdin(), tokio::io::stdout()) => {
            info!("the client closed the input, closing browser sessions...");
        }
        signal = shutdown_signal() => {
            info!(signal, "received shutdown signal, closing browser sessions...");
        }
    }
    reaper_task.abort();
    state.shutdown_all().await;
}

/// Resolves on the first request to stop: Ctrl-C, on Windows also Ctrl-Break (which can be
/// sent to one process, unlike Ctrl-C), and on Unix also SIGTERM (`kill`,
/// `docker stop`, systemd) and SIGHUP (the controlling terminal went away). Without a
/// handler those two end the process immediately and leave the browsers running.
async fn shutdown_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};

        let mut terminate = signal(SignalKind::terminate()).ok();
        let mut hangup = signal(SignalKind::hangup()).ok();
        let on_terminate = async {
            match terminate.as_mut() {
                Some(stream) => stream.recv().await,
                None => std::future::pending().await,
            }
        };
        let on_hangup = async {
            match hangup.as_mut() {
                Some(stream) => stream.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "SIGINT",
            _ = on_terminate => "SIGTERM",
            _ = on_hangup => "SIGHUP",
        }
    }

    #[cfg(windows)]
    {
        let mut ctrl_break = tokio::signal::windows::ctrl_break().ok();
        let on_ctrl_break = async {
            match ctrl_break.as_mut() {
                Some(stream) => stream.recv().await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => "Ctrl-C",
            _ = on_ctrl_break => "Ctrl-Break",
        }
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "Ctrl-C"
    }
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    host_os: Platform,
    session_idle_ttl_secs: u64,
    pool: PoolStats,
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        host_os: Platform::current_host(),
        session_idle_ttl_secs: state.session_idle_ttl.as_secs(),
        pool: state.pool.stats().await,
    })
}

#[derive(Serialize)]
struct GenerateProfileResponse {
    profile: FingerprintProfile,
    coherence_issues: Vec<CoherenceIssue>,
}

async fn generate_profile(
    State(state): State<AppState>,
    Json(mut opts): Json<GenerateOptions>,
) -> Result<Json<GenerateProfileResponse>, ApiError> {
    opts.validate()
        .map_err(|reason| api_error(StatusCode::BAD_REQUEST, reason))?;
    // Same defaults as a session would get, so the previewed profile is the one used.
    state.pool.complete_generate_options(&mut opts).await;
    let profile = ProfileGenerator::generate(opts);
    let coherence_issues = validate_coherence(&profile, Platform::current_host());
    Ok(Json(GenerateProfileResponse {
        profile,
        coherence_issues,
    }))
}

#[derive(Serialize)]
struct SessionSummary {
    session_id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
    browser_kind: BrowserKind,
    isolation_mode: IsolationMode,
    /// `true` when the session keeps its cookies and storage in a `profile_dir`.
    persistent: bool,
    worker_seed: u32,
    profile_seed: u32,
    platform: Platform,
    age_secs: u64,
    /// Time since the last operation started or ended; `0` while one is running.
    idle_secs: u64,
    /// `true` while a browser operation (a navigation, say) is running on the session.
    busy: bool,
    /// Requests refused because of their kind (`blocked_resource_types`).
    blocked_requests: u64,
    proxy_metrics: Option<ProxyMetricsSnapshot>,
}

/// Answers from what is tracked outside the operation lock, so it returns at once even
/// while sessions are busy.
async fn list_sessions(State(state): State<AppState>) -> Json<Vec<SessionSummary>> {
    let mut sessions = state.snapshot().await;
    sessions.sort_by_key(|(_, slot)| slot.created_at);

    let mut out = Vec::with_capacity(sessions.len());
    for (id, slot) in sessions {
        let busy = match slot.op.try_lock() {
            // Closed, and about to leave the map.
            Ok(guard) if guard.is_none() => continue,
            Ok(_) => false,
            Err(_) => true,
        };
        let info = &slot.info;
        out.push(SessionSummary {
            session_id: id,
            browser_id: info.browser_id,
            browser_context_id: info.browser_context_id.clone(),
            browser_kind: info.browser_kind,
            isolation_mode: info.isolation_mode,
            persistent: info.persistent,
            worker_seed: info.worker_seed,
            profile_seed: info.profile_seed,
            platform: info.platform,
            age_secs: slot.created_at.elapsed().as_secs(),
            idle_secs: if busy { 0 } else { slot.idle_for().as_secs() },
            busy,
            blocked_requests: info.pages.blocked_requests(),
            proxy_metrics: info.proxy_metrics.as_ref().map(|m| m.snapshot()),
        });
    }
    Json(out)
}

#[derive(Deserialize)]
struct CreateSessionBody {
    #[serde(default)]
    profile: Option<FingerprintProfile>,
    #[serde(default)]
    generate_options: GenerateOptions,
    /// Optional proxy URL (`http://user:pass@host:port`, `https://…` for an HTTP proxy
    /// spoken to in TLS, or `socks5://user:pass@host:port`).
    #[serde(default)]
    proxy: Option<String>,
    /// Optional domain suffixes to block for RAM/bandwidth savings.
    #[serde(default)]
    blocked_domains: Vec<String>,
    /// Optional name of a persistent profile under the server's `--profile-root`. The
    /// session gets a browser process of its own, and its cookies and site storage are
    /// kept in that directory across sessions. Only one session can use a profile at a
    /// time (`409` otherwise).
    #[serde(default)]
    profile_dir: Option<PathBuf>,
    /// What to answer when the page opens a dialog: `accept` (the default) presses OK,
    /// `dismiss` presses Cancel. "Leave site?" always gets a yes.
    #[serde(default)]
    dialogs: DialogPolicy,
    /// Whether files the session's pages download are kept (`save`) until it is closed,
    /// or refused (`refuse`, the default).
    #[serde(default)]
    downloads: DownloadPolicy,
    /// Kinds of requests the session's pages are not to make, such as `image`, `font`
    /// and `media`. Left out, the server's `--block-resource-types` apply; `[]` blocks
    /// nothing.
    #[serde(default)]
    blocked_resource_types: Option<Vec<ResourceType>>,
}

#[derive(Serialize)]
struct CreateSessionResponse {
    session_id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
    browser_kind: BrowserKind,
    isolation_mode: IsolationMode,
    persistent: bool,
    worker_seed: u32,
    downloads: DownloadPolicy,
    /// The kinds of resources the session does not load, whether the request named
    /// them or the server's default applied.
    blocked_resource_types: Vec<ResourceType>,
    /// Where the session's traffic leaves, when that was looked up to give the profile
    /// its time zone and language (`--exit-lookup-url`); `null` otherwise.
    exit: Option<ExitLocation>,
    profile: FingerprintProfile,
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
    /// Why the session's proxy bridge could not forward a request while the failed
    /// operation ran. The browser itself reports that only as a generic network error.
    #[serde(skip_serializing_if = "Option::is_none")]
    proxy_error: Option<String>,
}

impl ErrorBody {
    fn new(error: String) -> Self {
        Self {
            error,
            proxy_error: None,
        }
    }
}

async fn create_session(
    State(state): State<AppState>,
    Json(body): Json<CreateSessionBody>,
) -> Result<(StatusCode, Json<CreateSessionResponse>), ApiError> {
    let upstream_proxy = match body.proxy {
        Some(raw) => Some(
            UpstreamProxy::parse(&raw)
                .map_err(|e| (StatusCode::BAD_REQUEST, Json(ErrorBody::new(e))))?,
        ),
        None => None,
    };

    let profile_dir = match &body.profile_dir {
        Some(requested) => Some(
            state
                .access
                .resolve_profile_dir(requested)
                .map_err(|reason| api_error(StatusCode::BAD_REQUEST, reason))?,
        ),
        None => None,
    };

    let proxy_policy = if body.blocked_domains.is_empty() {
        None
    } else {
        Some(ProxyPolicy {
            blocked_domains: body.blocked_domains,
            ..Default::default()
        })
    };

    let handle = state
        .pool
        .acquire(SessionRequest {
            profile: body.profile,
            generate_options: body.generate_options,
            upstream_proxy,
            proxy_policy,
            profile_dir,
            dialog_policy: body.dialogs,
            downloads: body.downloads,
            blocked_resources: body.blocked_resource_types,
        })
        .await
        .map_err(|e| {
            error!("failed to acquire session: {e}");
            let status = match e {
                PoolError::IncoherentProfile(_)
                | PoolError::InvalidGenerateOptions(_)
                | PoolError::UnsupportedBrowser { .. }
                | PoolError::ProfileDirUnusable { .. }
                | PoolError::Cdp(CdpError::InvalidOverride { .. }) => StatusCode::BAD_REQUEST,
                PoolError::Capacity(_) | PoolError::PoolClosed => StatusCode::SERVICE_UNAVAILABLE,
                PoolError::ProfileDirInUse(_) => StatusCode::CONFLICT,
                // Neither the request nor this server is at fault: the proxy or the
                // lookup service did not do its part.
                PoolError::ExitLookup(_) | PoolError::ExitUnknown { .. } => StatusCode::BAD_GATEWAY,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (status, Json(ErrorBody::new(e.to_string())))
        })?;

    let resp = CreateSessionResponse {
        session_id: handle.id,
        browser_id: handle.browser_id(),
        browser_context_id: handle.browser_context_id().to_string(),
        browser_kind: handle.browser_kind(),
        isolation_mode: handle.isolation_mode(),
        persistent: handle.is_persistent(),
        worker_seed: handle.worker_seed(),
        downloads: handle.downloads(),
        blocked_resource_types: handle.blocked_resources().to_vec(),
        exit: handle.exit().cloned(),
        profile: handle.profile().clone(),
    };

    {
        let mut sessions = state.sessions.lock().await;
        if !state.stopping.load(Ordering::Relaxed) {
            sessions.insert(handle.id, Arc::new(SessionSlot::new(handle)));
            return Ok((StatusCode::CREATED, Json(resp)));
        }
    }
    handle.close().await;
    Err(api_error(
        StatusCode::SERVICE_UNAVAILABLE,
        PoolError::PoolClosed.to_string(),
    ))
}

/// The page a request is about: `/v1/sessions/{id}/...` is the page the session started
/// with, `/v1/sessions/{id}/pages/{page_id}/...` any of its pages.
struct OnPage {
    session: Uuid,
    page: Option<String>,
}

impl<S: Send + Sync> FromRequestParts<S> for OnPage {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Self, Self::Rejection> {
        let bad = |reason: String| api_error(StatusCode::BAD_REQUEST, reason);
        let params = RawPathParams::from_request_parts(parts, state)
            .await
            .map_err(|err| bad(err.to_string()))?;
        let named = |name: &str| {
            params
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, value)| value)
        };
        let id = named("id").unwrap_or_default();
        let session = id
            .parse()
            .map_err(|_| bad(format!("`{id}` is not a session id")))?;
        Ok(Self {
            session,
            page: named("page_id").map(str::to_string),
        })
    }
}

fn api_error(status: StatusCode, error: String) -> ApiError {
    (status, Json(ErrorBody::new(error)))
}

fn closed_meanwhile(id: Uuid) -> ApiError {
    api_error(
        StatusCode::GONE,
        format!("session {id} was closed while this request was running"),
    )
}

/// An open session, for what does not take an operation on it.
async fn find_session(state: &AppState, id: Uuid) -> Result<Arc<SessionSlot>, ApiError> {
    let sessions = state.sessions.lock().await;
    let slot = sessions.get(&id).cloned();
    slot.ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("session {id} not found")))
}

/// Locks an open session for one browser operation and marks it as active.
async fn lock_session(state: &AppState, id: Uuid) -> Result<SessionGuard, ApiError> {
    let slot = find_session(state, id).await?;
    let op = Arc::clone(&slot.op).lock_owned().await;
    if op.is_none() || slot.is_closing() {
        return Err(api_error(
            StatusCode::GONE,
            format!("session {id} already closed"),
        ));
    }
    slot.touch();
    Ok(SessionGuard { slot, op })
}

/// Turns the outcome of a browser operation into an HTTP result.
///
/// A failure on a session whose browser is gone cannot be retried, so that session is
/// closed here (freeing its pool slot) and reported as `410 Gone`. Otherwise the session
/// stays open: a request the browser could not be asked to carry out is `400 Bad Request`,
/// a navigation or an element that ran out of time is `504 Gateway Timeout`, and any other
/// failure is `502 Bad Gateway`. An operation cut short because the session was deleted is
/// `410 Gone` as well.
async fn settle<T>(
    state: &AppState,
    id: Uuid,
    mut guard: SessionGuard,
    result: Result<T, OperationError>,
) -> Result<T, ApiError> {
    let err = match result {
        Ok(value) => return Ok(value),
        Err(OperationError::Browser(err)) => err,
        Err(OperationError::SessionClosing) => {
            // Released at once: the request closing the session is waiting for it.
            drop(guard);
            return Err(closed_meanwhile(id));
        }
    };
    // The request itself was wrong; the browser did nothing.
    if matches!(
        err,
        CdpError::UnsupportedKey(_)
            | CdpError::InvalidUrl(_)
            | CdpError::InvalidSelector(_)
            | CdpError::ElementRefused { .. }
    ) {
        return Err(api_error(StatusCode::BAD_REQUEST, err.to_string()));
    }
    // The session is fine; what was asked for is not in it (any more).
    if matches!(
        err,
        CdpError::UnknownPage(_)
            | CdpError::UnknownFrame(_)
            | CdpError::UnknownElement(_)
            | CdpError::NoMatch(_)
    ) {
        return Err(api_error(StatusCode::NOT_FOUND, err.to_string()));
    }
    if matches!(err, CdpError::NoHistory(_)) {
        return Err(api_error(StatusCode::CONFLICT, err.to_string()));
    }
    if guard.handle().is_alive() {
        let status = match err {
            CdpError::NavigationTimeout { .. } | CdpError::ElementNotReady { .. } => {
                StatusCode::GATEWAY_TIMEOUT
            }
            _ => StatusCode::BAD_GATEWAY,
        };
        return Err(api_error(status, err.to_string()));
    }

    let handle = guard.take_handle();
    guard.slot.begin_close();
    drop(guard);
    state.sessions.lock().await.remove(&id);
    warn!(session_id = %id, "closing session whose browser is gone: {err}");
    if let Some(handle) = handle {
        handle.close().await;
    }
    Err(api_error(
        StatusCode::GONE,
        format!("browser for session {id} is gone ({err}); the session has been closed"),
    ))
}

#[derive(Deserialize)]
struct NavigateBody {
    url: String,
    /// Upper bound for the whole navigation, from the request to the `wait_until` point.
    #[serde(default = "default_nav_timeout_ms")]
    timeout_ms: u64,
    /// `commit`, `domcontentloaded` or `load` (the default).
    #[serde(default)]
    wait_until: WaitUntil,
}

fn default_nav_timeout_ms() -> u64 {
    30_000
}

fn checked_timeout(timeout_ms: u64) -> Result<Duration, ApiError> {
    if !(1..=MAX_NAV_TIMEOUT_MS).contains(&timeout_ms) {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("timeout_ms must be between 1 and {MAX_NAV_TIMEOUT_MS}, got {timeout_ms}"),
        ));
    }
    Ok(Duration::from_millis(timeout_ms))
}

async fn navigate_session(
    State(state): State<AppState>,
    at: OnPage,
    Json(body): Json<NavigateBody>,
) -> Result<Json<Navigation>, ApiError> {
    let timeout = checked_timeout(body.timeout_ms)?;
    check_url(&state, &body.url)?;
    move_page(state, at, Move::To(body.url), body.wait_until, timeout).await
}

/// How to go through the history, or to reload. All of it can be left out, and the body
/// with it.
#[derive(Deserialize)]
#[serde(default)]
struct RevisitBody {
    timeout_ms: u64,
    wait_until: WaitUntil,
}

impl Default for RevisitBody {
    fn default() -> Self {
        Self {
            timeout_ms: default_nav_timeout_ms(),
            wait_until: WaitUntil::default(),
        }
    }
}

#[derive(Default, Deserialize)]
struct ReloadBody {
    #[serde(flatten)]
    how: RevisitBody,
    /// Ask for everything anew instead of taking it from the browser's cache.
    #[serde(default)]
    ignore_cache: bool,
}

async fn go_back(
    State(state): State<AppState>,
    at: OnPage,
    body: Option<Json<RevisitBody>>,
) -> Result<Json<Navigation>, ApiError> {
    let how = body.unwrap_or_default().0;
    let timeout = checked_timeout(how.timeout_ms)?;
    let back = Move::Through(Direction::Back);
    move_page(state, at, back, how.wait_until, timeout).await
}

async fn go_forward(
    State(state): State<AppState>,
    at: OnPage,
    body: Option<Json<RevisitBody>>,
) -> Result<Json<Navigation>, ApiError> {
    let how = body.unwrap_or_default().0;
    let timeout = checked_timeout(how.timeout_ms)?;
    let forward = Move::Through(Direction::Forward);
    move_page(state, at, forward, how.wait_until, timeout).await
}

async fn reload_session(
    State(state): State<AppState>,
    at: OnPage,
    body: Option<Json<ReloadBody>>,
) -> Result<Json<Navigation>, ApiError> {
    let ReloadBody { how, ignore_cache } = body.unwrap_or_default().0;
    let timeout = checked_timeout(how.timeout_ms)?;
    let reload = Move::Reload { ignore_cache };
    move_page(state, at, reload, how.wait_until, timeout).await
}

/// Refuses a URL that a session is not to be sent to.
fn check_url(state: &AppState, url: &str) -> Result<(), ApiError> {
    match state.access.check_navigation_url(url) {
        Ok(()) => Ok(()),
        Err(UrlRefusal::Invalid) => {
            let err = CdpError::InvalidUrl(url_for_error(url));
            Err(api_error(StatusCode::BAD_REQUEST, err.to_string()))
        }
        Err(UrlRefusal::NonWebScheme(scheme)) => Err(api_error(
            StatusCode::FORBIDDEN,
            format!(
                "navigating to `{scheme}:` URLs is disabled: only web URLs (http, https, \
                 data, blob, javascript, about:blank) are allowed, because other schemes \
                 can reach this machine's files, browser internals or installed \
                 applications. Start the server with --allow-local-urls to lift this"
            ),
        )),
    }
}

/// What a page can be made to show.
enum Move {
    To(String),
    Through(Direction),
    Reload { ignore_cache: bool },
}

async fn move_page(
    state: AppState,
    at: OnPage,
    to: Move,
    wait_until: WaitUntil,
    timeout: Duration,
) -> Result<Json<Navigation>, ApiError> {
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let proxy_metrics = guard.handle().proxy_bridge().map(|bridge| bridge.metrics());
    let proxy_failures = |metrics: &ProxyMetrics| metrics.failed_requests.load(Ordering::Relaxed);
    let failures_before = proxy_metrics.as_deref().map(proxy_failures);

    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        match to {
            Move::To(url) => page.navigate(&url, wait_until, timeout).await,
            Move::Through(direction) => {
                let entry = page.history_entry(direction).await?;
                // The tab a browser starts with begins on a page of the browser's own, which
                // a client is not let onto and did not come from.
                if state.access.check_navigation_url(&entry.url).is_err() {
                    return Err(CdpError::NoHistory(direction.name()));
                }
                page.revisit(&entry, wait_until, timeout).await
            }
            Move::Reload { ignore_cache } => page.reload(ignore_cache, wait_until, timeout).await,
        }
    };
    let result = guard.run(operation).await;

    match settle(&state, id, guard, result).await {
        Ok(navigation) => Ok(Json(navigation)),
        Err((status, Json(mut error))) => {
            // A request the proxy bridge could not forward reaches the browser as a bare
            // `ERR_TUNNEL_CONNECTION_FAILED` or the like; the bridge knows the reason.
            let navigation_failed = matches!(
                status,
                StatusCode::BAD_GATEWAY | StatusCode::GATEWAY_TIMEOUT
            );
            if let Some(metrics) = proxy_metrics.as_deref().filter(|_| navigation_failed)
                && Some(proxy_failures(metrics)) != failures_before
            {
                error.proxy_error = metrics.last_error();
            }
            Err((status, Json(error)))
        }
    }
}

#[derive(Deserialize)]
struct EvalBody {
    expression: String,
    /// The frame whose document the expression is evaluated in, by the `frame_id` that
    /// `frames` lists. Without it, the page's own document.
    #[serde(default)]
    frame: Option<String>,
}

async fn eval_session(
    State(state): State<AppState>,
    at: OnPage,
    Json(body): Json<EvalBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        page.eval_in_frame(body.frame.as_deref(), &body.expression)
            .await
    };
    let result = guard.run(operation).await;
    let value = settle(&state, id, guard, result).await?;
    Ok(Json(serde_json::json!({ "value": value })))
}

#[derive(Serialize)]
struct FramesResponse {
    frames: Vec<FrameInfo>,
}

/// The frames of a page: its own document and every `<iframe>` in it.
async fn session_frames(
    State(state): State<AppState>,
    at: OnPage,
) -> Result<Json<FramesResponse>, ApiError> {
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        page.frames().await
    };
    let result = guard.run(operation).await;
    let frames = settle(&state, id, guard, result).await?;
    Ok(Json(FramesResponse { frames }))
}

#[derive(Serialize)]
struct PageSummary {
    #[serde(flatten)]
    page: PageInfo,
    /// The page the session started with, which `/v1/sessions/{id}/...` acts on.
    main: bool,
}

#[derive(Serialize)]
struct PagesResponse {
    pages: Vec<PageSummary>,
}

/// The pages of a session: the one it started with, the tabs that were opened and the
/// windows its pages opened themselves.
async fn session_pages(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<PagesResponse>, ApiError> {
    let guard = lock_session(&state, id).await?;
    let result = guard.run(guard.handle().page_list()).await;
    let main = guard.handle().main_page_id().to_string();
    let pages = settle(&state, id, guard, result).await?;
    let pages = pages
        .into_iter()
        .map(|page| PageSummary {
            main: page.page_id == main,
            page,
        })
        .collect();
    Ok(Json(PagesResponse { pages }))
}

#[derive(Serialize)]
struct OpenedPage {
    page_id: String,
}

/// Opens a blank tab in the session.
async fn open_session_page(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<(StatusCode, Json<OpenedPage>), ApiError> {
    let guard = lock_session(&state, id).await?;
    let result = guard.run(guard.handle().open_page()).await;
    let page_id = settle(&state, id, guard, result).await?;
    Ok((StatusCode::CREATED, Json(OpenedPage { page_id })))
}

/// Closes a page of the session other than the one it started with.
async fn close_session_page(
    State(state): State<AppState>,
    Path((id, page_id)): Path<(Uuid, String)>,
) -> Result<StatusCode, ApiError> {
    let guard = lock_session(&state, id).await?;
    if page_id == guard.handle().main_page_id() {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!(
                "page {page_id} is the one session {id} started with and stays as long as the session does; close the session instead"
            ),
        ));
    }
    let result = guard.run(guard.handle().close_page(&page_id)).await;
    settle(&state, id, guard, result).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn screenshot_session(
    State(state): State<AppState>,
    at: OnPage,
) -> Result<impl IntoResponse, ApiError> {
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        page.screenshot_png().await
    };
    let result = guard.run(operation).await;
    let png = settle(&state, id, guard, result).await?;

    Ok((
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        png,
    ))
}

#[derive(Serialize)]
struct DialogsResponse {
    dialogs: Vec<DialogRecord>,
}

/// The dialogs the session's page has opened and how each was answered. Never waits for
/// an operation running on the session: that operation may be what opened the dialog.
async fn session_dialogs(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<DialogsResponse>, ApiError> {
    let slot = find_session(&state, id).await?;
    Ok(Json(DialogsResponse {
        dialogs: slot.info.pages.dialogs.snapshot(),
    }))
}

#[derive(Serialize)]
struct DownloadsResponse {
    downloads: Vec<DownloadRecord>,
}

/// What the session's pages have downloaded or tried to. Never waits for an operation
/// running on the session.
async fn session_downloads(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<DownloadsResponse>, ApiError> {
    let slot = find_session(&state, id).await?;
    Ok(Json(DownloadsResponse {
        downloads: slot.info.pages.downloads.snapshot(),
    }))
}

#[derive(Deserialize)]
struct DownloadQuery {
    /// How long to wait for the download to end, or to begin and end.
    #[serde(default = "default_download_timeout_ms")]
    timeout_ms: u64,
    /// Include the content, up to this many characters of it, if it is text.
    #[serde(default)]
    max_chars: Option<usize>,
}

fn default_download_timeout_ms() -> u64 {
    DEFAULT_DOWNLOAD_TIMEOUT_MS
}

#[derive(Serialize)]
struct DownloadResponse {
    #[serde(flatten)]
    record: DownloadRecord,
    /// What is in the file, when that was asked for and is text.
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<String>,
    /// `text` is only the beginning.
    #[serde(skip_serializing_if = "Option::is_none")]
    truncated: Option<bool>,
}

/// Waits for a download to end. It need not have begun: they are counted from 1, so the
/// next one can be waited for by its number.
async fn ended_download(
    slot: &SessionSlot,
    id: Uuid,
    seq: u64,
    timeout_ms: u64,
) -> Result<DownloadRecord, ApiError> {
    if timeout_ms > MAX_NAV_TIMEOUT_MS {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("timeout_ms must be at most {MAX_NAV_TIMEOUT_MS}, got {timeout_ms}"),
        ));
    }
    let not_found = |why: &str| {
        let sentence = format!("download {seq} of session {id} {why}");
        api_error(StatusCode::NOT_FOUND, sentence)
    };
    if seq == 0 {
        return Err(not_found("does not exist: they are counted from 1"));
    }
    let log = &slot.info.pages.downloads;
    let waited = slot
        .wait_for(id, Duration::from_millis(timeout_ms), log.ended(seq))
        .await?;
    match waited {
        Some(Some(record)) => Ok(record),
        Some(None) => Err(not_found("is no longer kept")),
        None => Err(match log.get(seq) {
            Some(DownloadRecord {
                received_bytes,
                total_bytes,
                ..
            }) => {
                let of = total_bytes.map(|total| format!(" of {total}"));
                api_error(
                    StatusCode::GATEWAY_TIMEOUT,
                    format!(
                        "download {seq} has not ended within {timeout_ms} ms: {received_bytes}{} bytes are there",
                        of.unwrap_or_default()
                    ),
                )
            }
            None => api_error(
                StatusCode::GATEWAY_TIMEOUT,
                format!("no download {seq} has begun within {timeout_ms} ms"),
            ),
        }),
    }
}

/// One download, once it has ended.
async fn session_download(
    State(state): State<AppState>,
    Path((id, seq)): Path<(Uuid, u64)>,
    Query(query): Query<DownloadQuery>,
) -> Result<Json<DownloadResponse>, ApiError> {
    let slot = find_session(&state, id).await?;
    let record = ended_download(&slot, id, seq, query.timeout_ms).await?;
    let (mut text, mut truncated) = (None, None);
    if let (Some(path), Some(max_chars)) = (&record.path, query.max_chars) {
        let begun = read_text(path, max_chars).await.map_err(unreadable)?;
        (text, truncated) = begun.unzip();
    }
    Ok(Json(DownloadResponse {
        record,
        text,
        truncated,
    }))
}

fn unreadable(err: std::io::Error) -> ApiError {
    api_error(
        StatusCode::INTERNAL_SERVER_ERROR,
        format!("the file could not be read: {err}"),
    )
}

/// The beginning of a file and whether there is more of it. `None` when it is no text.
async fn read_text(
    path: &std::path::Path,
    max_chars: usize,
) -> std::io::Result<Option<(String, bool)>> {
    // No character takes more than four bytes.
    let most = max_chars.saturating_mul(4) as u64;
    let file = tokio::fs::File::open(path).await?;
    let more = file.metadata().await?.len() > most;
    let mut bytes = Vec::new();
    file.take(most).read_to_end(&mut bytes).await?;
    let whole = match std::str::from_utf8(&bytes) {
        Ok(_) => bytes.len(),
        // Cut off within a character.
        Err(err) if more && err.error_len().is_none() => err.valid_up_to(),
        Err(_) => return Ok(None),
    };
    bytes.truncate(whole);
    let Ok(mut text) = String::from_utf8(bytes) else {
        return Ok(None);
    };
    if text.contains('\0') {
        return Ok(None);
    }
    let end = text.char_indices().nth(max_chars).map(|(end, _)| end);
    if let Some(end) = end {
        text.truncate(end);
    }
    Ok(Some((text, more || end.is_some())))
}

/// The content of a download, once it is complete.
async fn session_download_file(
    State(state): State<AppState>,
    Path((id, seq)): Path<(Uuid, u64)>,
    Query(query): Query<DownloadQuery>,
) -> Result<impl IntoResponse, ApiError> {
    let slot = find_session(&state, id).await?;
    let record = ended_download(&slot, id, seq, query.timeout_ms).await?;
    let why = match (&record.path, record.state) {
        (Some(path), _) => {
            let file = tokio::fs::File::open(path).await.map_err(unreadable)?;
            let size = file.metadata().await.map_err(unreadable)?.len();
            let name = utf8_percent_encode(&record.filename, NON_ALPHANUMERIC);
            let headers = [
                (header::CONTENT_TYPE, "application/octet-stream".to_string()),
                (header::CONTENT_LENGTH, size.to_string()),
                (
                    header::CONTENT_DISPOSITION,
                    format!("attachment; filename*=UTF-8''{name}"),
                ),
                // A stranger's file: nothing is to take it for a page of this server.
                (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
            ];
            return Ok((headers, Body::from_stream(chunks(file))));
        }
        (None, DownloadState::Refused) => {
            "was refused: open the session with `\"downloads\": \"save\"` to keep files"
        }
        (None, DownloadState::TooLarge) => {
            "was stopped: it is more than the session has room for (--max-session-files-mb)"
        }
        (None, DownloadState::Deleted) => "was deleted",
        (None, _) => "was broken off",
    };
    Err(api_error(
        StatusCode::CONFLICT,
        format!("download {seq} (`{}`) {why}", record.filename),
    ))
}

fn chunks(file: tokio::fs::File) -> impl Stream<Item = std::io::Result<Vec<u8>>> {
    futures_util::stream::try_unfold(file, |mut file| async move {
        let mut chunk = vec![0; 64 * 1024];
        let read = file.read(&mut chunk).await?;
        chunk.truncate(read);
        Ok((read > 0).then_some((chunk, file)))
    })
}

/// Stops a download, or removes its file.
async fn delete_session_download(
    State(state): State<AppState>,
    Path((id, seq)): Path<(Uuid, u64)>,
) -> Result<StatusCode, ApiError> {
    let guard = lock_session(&state, id).await?;
    let result = guard.run(guard.handle().delete_download(seq)).await;
    if settle(&state, id, guard, result).await? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(api_error(
            StatusCode::NOT_FOUND,
            format!("session {id} has no download {seq}"),
        ))
    }
}

#[derive(Serialize)]
struct FilesResponse {
    files: Vec<HandedFile>,
}

/// The files the session was handed.
async fn session_files(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<FilesResponse>, ApiError> {
    let slot = find_session(&state, id).await?;
    Ok(Json(FilesResponse {
        files: slot.info.files.handed(),
    }))
}

fn file_error(err: FileError) -> ApiError {
    let status = match err {
        FileError::BadName(_) => StatusCode::BAD_REQUEST,
        FileError::NoRoom(_) => StatusCode::PAYLOAD_TOO_LARGE,
        FileError::Closed => StatusCode::GONE,
        FileError::Io(_) => StatusCode::INTERNAL_SERVER_ERROR,
    };
    api_error(status, err.to_string())
}

/// Hands the session a file, the body of the request, to give to pages later. Does not
/// wait for an operation running on the session.
async fn hand_session_file(
    State(state): State<AppState>,
    Path((id, name)): Path<(Uuid, String)>,
    body: Body,
) -> Result<(StatusCode, Json<HandedFile>), ApiError> {
    let slot = find_session(&state, id).await?;
    let mut incoming = slot.info.files.receive(&name).map_err(file_error)?;
    let mut body = body.into_data_stream();
    loop {
        let chunk = tokio::select! {
            biased;
            // Without this a client that stops sending would keep the request, and with
            // it the server, from ending.
            () = slot.closing() => return Err(closed_meanwhile(id)),
            chunk = body.next() => chunk,
        };
        let Some(chunk) = chunk else { break };
        let chunk = chunk.map_err(|err| {
            api_error(
                StatusCode::BAD_REQUEST,
                format!("the file did not arrive whole: {err}"),
            )
        })?;
        slot.touch();
        incoming.write(&chunk).await.map_err(file_error)?;
    }
    let file = incoming.finish().await.map_err(file_error)?;
    Ok((StatusCode::CREATED, Json(file)))
}

/// Removes a file the session was handed.
async fn delete_session_file(
    State(state): State<AppState>,
    Path((id, name)): Path<(Uuid, String)>,
) -> Result<StatusCode, ApiError> {
    let slot = find_session(&state, id).await?;
    if slot.info.files.remove(&name).map_err(file_error)? {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(api_error(
            StatusCode::NOT_FOUND,
            format!("session {id} was handed no file `{name}`"),
        ))
    }
}

#[derive(Serialize, Deserialize)]
struct CookiesBody {
    cookies: Vec<serde_json::Value>,
}

/// Every cookie of the session, as the browser describes it, `httpOnly` ones included.
async fn session_cookies(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<CookiesBody>, ApiError> {
    let guard = lock_session(&state, id).await?;
    let result = guard.run(guard.handle().cookies()).await;
    let cookies = settle(&state, id, guard, result).await?;
    Ok(Json(CookiesBody { cookies }))
}

/// Says what a cookie lacks that the browser needs to store it.
fn check_cookie(cookie: &serde_json::Value) -> Result<(), &'static str> {
    let text = |field: &str| cookie.get(field).is_some_and(serde_json::Value::is_string);
    if !cookie.is_object() {
        Err("not an object")
    } else if !text("name") || !text("value") {
        Err("`name` and `value` have to be strings")
    } else if !text("url") && !text("domain") {
        Err("needs a `domain` or a `url` to belong to")
    } else if cookie
        .get("sameSite")
        .is_some_and(|same_site| same_site == "None")
        && cookie.get("secure") != Some(&serde_json::Value::Bool(true))
    {
        // The browser takes such a cookie without a word and does not keep it.
        Err("`sameSite: None` needs `secure: true`")
    } else {
        Ok(())
    }
}

/// Adds cookies to the session. Each is what `GET` returns for a cookie, or less: a
/// `name`, a `value` and a `domain` or `url`.
async fn set_session_cookies(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<CookiesBody>,
) -> Result<StatusCode, ApiError> {
    for (index, cookie) in body.cookies.iter().enumerate() {
        check_cookie(cookie).map_err(|lacking| {
            api_error(
                StatusCode::BAD_REQUEST,
                format!("cookie {index}: {lacking}"),
            )
        })?;
    }
    let guard = lock_session(&state, id).await?;
    let result = guard.run(guard.handle().set_cookies(body.cookies)).await;
    // The browser's word for "these are not cookies I can store"; the session is fine.
    if let Err(OperationError::Browser(CdpError::Protocol {
        code: INVALID_PARAMS,
        message,
    })) = &result
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            format!("the browser did not take the cookies: {message}"),
        ));
    }
    settle(&state, id, guard, result).await?;
    Ok(StatusCode::NO_CONTENT)
}

/// Removes every cookie of the session.
async fn clear_session_cookies(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let guard = lock_session(&state, id).await?;
    let result = guard.run(guard.handle().clear_cookies()).await;
    settle(&state, id, guard, result).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum MouseAction {
    Move {
        /// Where to start; the pointer's own position when left out.
        #[serde(default)]
        from_x: Option<f64>,
        #[serde(default)]
        from_y: Option<f64>,
        to_x: f64,
        to_y: f64,
        /// About how many positions to pass; as many as the distance takes when left out.
        #[serde(default)]
        steps: Option<usize>,
    },
    Click {
        x: f64,
        y: f64,
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        click_count: u32,
    },
    Wheel {
        x: f64,
        y: f64,
        #[serde(default)]
        delta_x: f64,
        delta_y: f64,
    },
}

fn default_click_count() -> u32 {
    1
}

async fn mouse_session(
    State(state): State<AppState>,
    at: OnPage,
    Json(body): Json<MouseAction>,
) -> Result<StatusCode, ApiError> {
    let id = at.session;
    if let MouseAction::Move { from_x, from_y, .. } = &body
        && from_x.is_some() != from_y.is_some()
    {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "from_x and from_y go together: give both, or neither to start where the pointer is"
                .to_string(),
        ));
    }
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let target = handle.page(at.page.as_deref()).await?;
        match body {
            MouseAction::Move {
                from_x,
                from_y,
                to_x,
                to_y,
                steps,
            } => {
                target
                    .human_move_mouse(from_x.zip(from_y), (to_x, to_y), steps)
                    .await
            }
            MouseAction::Click {
                x,
                y,
                button,
                click_count,
            } => target.human_click(x, y, button, click_count).await,
            MouseAction::Wheel {
                x,
                y,
                delta_x,
                delta_y,
            } => target.mouse_wheel(x, y, delta_x, delta_y).await,
        }
    };
    let result = guard.run(operation).await;
    settle(&state, id, guard, result).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum KeyboardAction {
    Type {
        text: String,
        #[serde(default = "default_type_delay_ms")]
        delay_ms: u64,
    },
    Press {
        key: String,
    },
}

fn default_type_delay_ms() -> u64 {
    55
}

async fn keyboard_session(
    State(state): State<AppState>,
    at: OnPage,
    Json(body): Json<KeyboardAction>,
) -> Result<StatusCode, ApiError> {
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let target = handle.page(at.page.as_deref()).await?;
        match body {
            KeyboardAction::Type { text, delay_ms } => target.human_type(&text, delay_ms).await,
            KeyboardAction::Press { key } => target.press_key(&key).await,
        }
    };
    let result = guard.run(operation).await;
    settle(&state, id, guard, result).await?;
    Ok(StatusCode::NO_CONTENT)
}

#[derive(Deserialize)]
struct SnapshotQuery {
    /// Only what can be acted on, without the text around it.
    #[serde(default)]
    interactive_only: bool,
    /// Longest outline to return; a longer one is cut off and marked `truncated`.
    #[serde(default = "default_snapshot_chars")]
    max_chars: usize,
}

fn default_snapshot_chars() -> usize {
    DEFAULT_SNAPSHOT_CHARS
}

/// Describes what a page shows and numbers what can be acted on.
async fn snapshot_session(
    State(state): State<AppState>,
    at: OnPage,
    Query(query): Query<SnapshotQuery>,
) -> Result<Json<Snapshot>, ApiError> {
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        page.snapshot(SnapshotOptions {
            interactive_only: query.interactive_only,
            max_chars: query.max_chars,
        })
        .await
    };
    let result = guard.run(operation).await;
    Ok(Json(settle(&state, id, guard, result).await?))
}

#[derive(Deserialize)]
struct ContentQuery {
    /// `markdown` (the default), `text` or `html`.
    #[serde(default)]
    format: ContentFormat,
    /// Only what this CSS selector finds.
    selector: Option<String>,
    /// The frame to read, by the `frame_id` that `frames` lists. Without it, the page's
    /// own document.
    frame: Option<String>,
    /// Leave out menus, the footer and whatever else is around the page's subject.
    #[serde(default)]
    main_only: bool,
    /// How many characters to skip, to go on where an earlier answer stopped.
    #[serde(default)]
    offset: usize,
    /// How many characters to return at most. Without it, all of them.
    max_chars: Option<usize>,
}

/// Reads what a page says.
async fn session_content(
    State(state): State<AppState>,
    at: OnPage,
    Query(query): Query<ContentQuery>,
) -> Result<Json<PageContent>, ApiError> {
    if query.selector.is_some() && query.main_only {
        return Err(api_error(
            StatusCode::BAD_REQUEST,
            "pass selector or main_only, not both".to_string(),
        ));
    }
    let options = ContentOptions {
        format: query.format,
        selector: query.selector,
        frame: query.frame,
        main_only: query.main_only,
        offset: query.offset,
        max_chars: query.max_chars,
    };
    let id = at.session;
    let guard = lock_session(&state, id).await?;
    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        page.content(&options).await
    };
    let result = guard.run(operation).await;
    Ok(Json(settle(&state, id, guard, result).await?))
}

#[derive(Deserialize)]
struct ElementBody {
    /// The element by the number a snapshot gave it (`e12`).
    #[serde(default, rename = "ref")]
    reference: Option<String>,
    /// Or by a CSS selector: its first visible match, or its first when none is visible.
    #[serde(default)]
    selector: Option<String>,
    /// The frame `selector` is looked up in, by the `frame_id` that `frames` lists.
    /// Without it, the page's own document.
    #[serde(default)]
    frame: Option<String>,
    /// How long to wait for the element to be ready.
    #[serde(default = "default_element_timeout_ms")]
    timeout_ms: u64,
    #[serde(flatten)]
    action: ElementAction,
}

fn default_element_timeout_ms() -> u64 {
    DEFAULT_ELEMENT_TIMEOUT_MS
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum ElementAction {
    Click {
        #[serde(default)]
        button: MouseButton,
        #[serde(default = "default_click_count")]
        click_count: u32,
    },
    Hover,
    /// Replaces what a field holds.
    Fill {
        text: String,
        #[serde(default = "default_type_delay_ms")]
        delay_ms: u64,
    },
    /// Chooses from a drop-down list, by value or by the name shown.
    Select {
        options: Vec<String>,
    },
    /// Gives files to a field, or to what opens a file chooser when clicked. Each is one
    /// the session was handed, or one under the upload root.
    Upload {
        files: Vec<String>,
    },
    Wait {
        #[serde(default)]
        state: ElementState,
    },
}

/// Acts on an element of a page, once it is ready for that.
async fn element_session(
    State(state): State<AppState>,
    at: OnPage,
    Json(body): Json<ElementBody>,
) -> Result<Json<ElementReport>, ApiError> {
    let id = at.session;
    let timeout = checked_timeout(body.timeout_ms)?;
    let target = match (body.reference, body.selector, body.frame) {
        (Some(reference), None, None) => ElementTarget::Ref(reference),
        (None, Some(selector), frame) => ElementTarget::Selector { selector, frame },
        (Some(_), None, Some(_)) => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "a ref already says which frame it is in: leave out `frame`".to_string(),
            ));
        }
        _ => {
            return Err(api_error(
                StatusCode::BAD_REQUEST,
                "name the element by either `ref` (from a snapshot) or `selector`".to_string(),
            ));
        }
    };
    let guard = lock_session(&state, id).await?;
    let mut uploads = Vec::new();
    if let ElementAction::Upload { files } = &body.action {
        for name in files {
            let file = match guard.slot.info.files.path_of(name) {
                Some(file) => file,
                None => state
                    .access
                    .resolve_upload(name)
                    .map_err(|reason| api_error(StatusCode::BAD_REQUEST, reason))?,
            };
            uploads.push(file);
        }
    }
    let handle = guard.handle();
    let operation = async {
        let page = handle.page(at.page.as_deref()).await?;
        match body.action {
            ElementAction::Click {
                button,
                click_count,
            } => {
                page.click_element(&target, button, click_count, timeout)
                    .await
            }
            ElementAction::Hover => page.hover_element(&target, timeout).await,
            ElementAction::Fill { text, delay_ms } => {
                page.fill_element(&target, &text, delay_ms, timeout).await
            }
            ElementAction::Select { options } => {
                page.select_options(&target, &options, timeout).await
            }
            ElementAction::Upload { .. } => page.upload_files(&target, &uploads, timeout).await,
            ElementAction::Wait { state } => page.wait_for_element(&target, state, timeout).await,
        }
    };
    let result = guard.run(operation).await;
    Ok(Json(settle(&state, id, guard, result).await?))
}

async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, ApiError> {
    let slot = state
        .sessions
        .lock()
        .await
        .remove(&id)
        .ok_or_else(|| api_error(StatusCode::NOT_FOUND, format!("session {id} not found")))?;

    // Whatever is running on the session is abandoned rather than waited for: a navigation
    // may take minutes, and its result is of no use to a session that is going away.
    slot.begin_close();
    let handle = slot.op.lock().await.take();
    if let Some(handle) = handle {
        handle.close().await;
    }

    Ok(StatusCode::NO_CONTENT)
}
