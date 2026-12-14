use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use axum::extract::{Path, State};
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::IntoResponse;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use guise_cdp::MouseButton;
use guise_pool::{
    BrowserKind, BrowserPool, IsolationMode, PoolStats, SessionHandle, SessionRequest,
};
use guise_profile::{
    CoherenceIssue, FingerprintProfile, GenerateOptions, Platform, ProfileGenerator,
    validate_coherence,
};
use guise_proxy::{ProxyMetricsSnapshot, ProxyPolicy, UpstreamProxy};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{error, info, warn};
use uuid::Uuid;

struct TrackedSession {
    handle: Option<SessionHandle>,
    created_at: Instant,
    last_active: Instant,
}

#[derive(Clone)]
pub struct AppState {
    pool: BrowserPool,
    sessions: Arc<Mutex<HashMap<Uuid, Arc<Mutex<TrackedSession>>>>>,
    session_idle_ttl: Duration,
}

impl AppState {
    pub fn new(pool: BrowserPool, session_idle_ttl: Duration) -> Self {
        Self {
            pool,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            session_idle_ttl,
        }
    }

    pub async fn shutdown_all(&self) {
        let entries: Vec<Arc<Mutex<TrackedSession>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for slot in entries {
            if let Some(handle) = slot.lock().await.handle.take() {
                handle.close().await;
            }
        }
        self.pool.shutdown().await;
    }

    /// Reaps sessions that have been idle longer than `session_idle_ttl`.
    pub async fn reap_idle_sessions(&self) -> usize {
        if self.session_idle_ttl.is_zero() {
            return 0;
        }

        let snapshot: Vec<(Uuid, Arc<Mutex<TrackedSession>>)> = {
            let map = self.sessions.lock().await;
            map.iter().map(|(id, slot)| (*id, Arc::clone(slot))).collect()
        };

        let mut expired_ids = Vec::new();
        for (id, slot) in snapshot {
            if let Ok(guard) = slot.try_lock() {
                if guard.handle.is_some() && guard.last_active.elapsed() >= self.session_idle_ttl {
                    expired_ids.push(id);
                }
            }
        }

        let mut reaped = 0usize;
        for id in expired_ids {
            let removed = self.sessions.lock().await.remove(&id);
            if let Some(slot) = removed {
                if let Some(handle) = slot.lock().await.handle.take() {
                    warn!(session_id = %id, ttl_secs = self.session_idle_ttl.as_secs(), "reaping idle session");
                    handle.close().await;
                    reaped += 1;
                }
            }
        }
        reaped
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/profiles/generate", post(generate_profile))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/{id}/navigate", post(navigate_session))
        .route("/v1/sessions/{id}/eval", post(eval_session))
        .route("/v1/sessions/{id}/screenshot", get(screenshot_session))
        .route("/v1/sessions/{id}/mouse", post(mouse_session))
        .route("/v1/sessions/{id}/keyboard", post(keyboard_session))
        .route("/v1/sessions/{id}", delete(delete_session))
        .with_state(state)
}

pub async fn run_server(
    bind: SocketAddr,
    pool: BrowserPool,
    session_idle_ttl: Duration,
) -> Result<(), String> {
    let state = AppState::new(pool, session_idle_ttl);
    let app = router(state.clone());

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| format!("failed to bind {bind}: {e}"))?;
    info!(
        %bind,
        idle_ttl_secs = session_idle_ttl.as_secs(),
        "guise control server listening"
    );

    let reaper_state = state.clone();
    let reaper_task = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(15));
        loop {
            interval.tick().await;
            let _ = reaper_state.reap_idle_sessions().await;
        }
    });

    let shutdown_state = state.clone();
    let serve_result = axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("received shutdown signal, draining browser sessions...");
            shutdown_state.shutdown_all().await;
        })
        .await
        .map_err(|e| format!("server error: {e}"));

    reaper_task.abort();
    serve_result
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
    Json(opts): Json<GenerateOptions>,
) -> Json<GenerateProfileResponse> {
    let profile = ProfileGenerator::generate(opts);
    let coherence_issues = validate_coherence(&profile, Platform::current_host());
    Json(GenerateProfileResponse {
        profile,
        coherence_issues,
    })
}

#[derive(Serialize)]
struct SessionSummary {
    session_id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
    browser_kind: BrowserKind,
    isolation_mode: IsolationMode,
    worker_seed: u32,
    profile_seed: u32,
    platform: Platform,
    age_secs: u64,
    idle_secs: u64,
    proxy_metrics: Option<ProxyMetricsSnapshot>,
}

async fn list_sessions(State(state): State<AppState>) -> Json<Vec<SessionSummary>> {
    let entries: Vec<(Uuid, Arc<Mutex<TrackedSession>>)> = {
        let map = state.sessions.lock().await;
        map.iter().map(|(id, slot)| (*id, Arc::clone(slot))).collect()
    };

    let mut out = Vec::with_capacity(entries.len());
    for (id, slot) in entries {
        let guard = slot.lock().await;
        if let Some(handle) = guard.handle.as_ref() {
            out.push(SessionSummary {
                session_id: id,
                browser_id: handle.browser_id(),
                browser_context_id: handle.browser_context_id().to_string(),
                browser_kind: handle.browser_kind(),
                isolation_mode: handle.isolation_mode(),
                worker_seed: handle.worker_seed(),
                profile_seed: handle.profile().seed,
                platform: handle.profile().platform,
                age_secs: guard.created_at.elapsed().as_secs(),
                idle_secs: guard.last_active.elapsed().as_secs(),
                proxy_metrics: handle.proxy_bridge().map(|b| b.metrics().snapshot()),
            });
        }
    }
    Json(out)
}

#[derive(Deserialize)]
struct CreateSessionBody {
    #[serde(default)]
    profile: Option<FingerprintProfile>,
    #[serde(default)]
    generate_options: GenerateOptions,
    /// Optional proxy URL (`http://user:pass@host:port` or `socks5://user:pass@host:port`).
    #[serde(default)]
    proxy: Option<String>,
    /// Optional domain suffixes to block for RAM/bandwidth savings.
    #[serde(default)]
    blocked_domains: Vec<String>,
    /// Optional persistent Chromium user-data-dir (forces Dedicated isolation and survives session close).
    #[serde(default)]
    profile_dir: Option<PathBuf>,
}

#[derive(Serialize)]
struct CreateSessionResponse {
    session_id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
    browser_kind: BrowserKind,
    isolation_mode: IsolationMode,
    worker_seed: u32,
    profile: FingerprintProfile,
}

#[derive(Serialize)]
struct ErrorBody {
    error: String,
}

async fn create_session(
    State(state): State<AppState>,
    Json(body): Json<CreateSessionBody>,
) -> Result<(StatusCode, Json<CreateSessionResponse>), (StatusCode, Json<ErrorBody>)> {
    let upstream_proxy = match body.proxy {
        Some(raw) => Some(UpstreamProxy::parse(&raw).map_err(|e| {
            (
                StatusCode::BAD_REQUEST,
                Json(ErrorBody { error: e }),
            )
        })?),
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
            profile_dir: body.profile_dir,
        })
        .await
        .map_err(|e| {
            error!("failed to acquire session: {e}");
            let status = match e {
                guise_pool::PoolError::IncoherentProfile(_)
                | guise_pool::PoolError::UnsupportedBrowser { .. } => StatusCode::BAD_REQUEST,
                guise_pool::PoolError::Capacity(_) => StatusCode::SERVICE_UNAVAILABLE,
                _ => StatusCode::INTERNAL_SERVER_ERROR,
            };
            (
                status,
                Json(ErrorBody {
                    error: e.to_string(),
                }),
            )
        })?;

    let resp = CreateSessionResponse {
        session_id: handle.id,
        browser_id: handle.browser_id(),
        browser_context_id: handle.browser_context_id().to_string(),
        browser_kind: handle.browser_kind(),
        isolation_mode: handle.isolation_mode(),
        worker_seed: handle.worker_seed(),
        profile: handle.profile().clone(),
    };

    let now = Instant::now();
    state.sessions.lock().await.insert(
        handle.id,
        Arc::new(Mutex::new(TrackedSession {
            handle: Some(handle),
            created_at: now,
            last_active: now,
        })),
    );

    Ok((StatusCode::CREATED, Json(resp)))
}

async fn lookup_session(
    state: &AppState,
    id: Uuid,
) -> Result<Arc<Mutex<TrackedSession>>, (StatusCode, Json<ErrorBody>)> {
    state
        .sessions
        .lock()
        .await
        .get(&id)
        .cloned()
        .ok_or_else(|| {
            (
                StatusCode::NOT_FOUND,
                Json(ErrorBody {
                    error: format!("session {id} not found"),
                }),
            )
        })
}

#[derive(Deserialize)]
struct NavigateBody {
    url: String,
    #[serde(default = "default_nav_timeout_ms")]
    timeout_ms: u64,
}

fn default_nav_timeout_ms() -> u64 {
    30_000
}

async fn navigate_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<NavigateBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorBody>)> {
    let slot = lookup_session(&state, id).await?;
    let mut guard = slot.lock().await;
    guard.last_active = Instant::now();
    let handle = guard.handle.as_ref().ok_or_else(|| {
        (
            StatusCode::GONE,
            Json(ErrorBody {
                error: format!("session {id} already closed"),
            }),
        )
    })?;

    let res = handle
        .target()
        .navigate(&body.url, Duration::from_millis(body.timeout_ms))
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody {
                    error: e.to_string(),
                }),
            )
        })?;

    Ok(Json(res))
}

#[derive(Deserialize)]
struct EvalBody {
    expression: String,
}

async fn eval_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<EvalBody>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorBody>)> {
    let slot = lookup_session(&state, id).await?;
    let mut guard = slot.lock().await;
    guard.last_active = Instant::now();
    let handle = guard.handle.as_ref().ok_or_else(|| {
        (
            StatusCode::GONE,
            Json(ErrorBody {
                error: format!("session {id} already closed"),
            }),
        )
    })?;

    let value = handle
        .target()
        .eval_isolated(&body.expression)
        .await
        .map_err(|e| {
            (
                StatusCode::BAD_GATEWAY,
                Json(ErrorBody {
                    error: e.to_string(),
                }),
            )
        })?;

    Ok(Json(serde_json::json!({ "value": value })))
}

async fn screenshot_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<impl IntoResponse, (StatusCode, Json<ErrorBody>)> {
    let slot = lookup_session(&state, id).await?;
    let mut guard = slot.lock().await;
    guard.last_active = Instant::now();
    let handle = guard.handle.as_ref().ok_or_else(|| {
        (
            StatusCode::GONE,
            Json(ErrorBody {
                error: format!("session {id} already closed"),
            }),
        )
    })?;

    let png = handle.target().screenshot_png().await.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
    })?;

    Ok((
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        png,
    ))
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
enum MouseAction {
    Move {
        from_x: f64,
        from_y: f64,
        to_x: f64,
        to_y: f64,
        #[serde(default = "default_mouse_steps")]
        steps: usize,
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

fn default_mouse_steps() -> usize {
    18
}

fn default_click_count() -> u32 {
    1
}

async fn mouse_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
    Json(body): Json<MouseAction>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let slot = lookup_session(&state, id).await?;
    let mut guard = slot.lock().await;
    guard.last_active = Instant::now();
    let handle = guard.handle.as_ref().ok_or_else(|| {
        (
            StatusCode::GONE,
            Json(ErrorBody {
                error: format!("session {id} already closed"),
            }),
        )
    })?;

    let res = match body {
        MouseAction::Move {
            from_x,
            from_y,
            to_x,
            to_y,
            steps,
        } => {
            handle
                .target()
                .human_move_mouse((from_x, from_y), (to_x, to_y), steps)
                .await
        }
        MouseAction::Click {
            x,
            y,
            button,
            click_count,
        } => handle.target().human_click(x, y, button, click_count).await,
        MouseAction::Wheel {
            x,
            y,
            delta_x,
            delta_y,
        } => handle.target().mouse_wheel(x, y, delta_x, delta_y).await,
    };

    res.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
    })?;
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
    Path(id): Path<Uuid>,
    Json(body): Json<KeyboardAction>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let slot = lookup_session(&state, id).await?;
    let mut guard = slot.lock().await;
    guard.last_active = Instant::now();
    let handle = guard.handle.as_ref().ok_or_else(|| {
        (
            StatusCode::GONE,
            Json(ErrorBody {
                error: format!("session {id} already closed"),
            }),
        )
    })?;

    let res = match body {
        KeyboardAction::Type { text, delay_ms } => {
            handle.target().human_type(&text, delay_ms).await
        }
        KeyboardAction::Press { key } => handle.target().press_key(&key).await,
    };

    res.map_err(|e| {
        (
            StatusCode::BAD_GATEWAY,
            Json(ErrorBody {
                error: e.to_string(),
            }),
        )
    })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn delete_session(
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<StatusCode, (StatusCode, Json<ErrorBody>)> {
    let slot = state.sessions.lock().await.remove(&id).ok_or_else(|| {
        (
            StatusCode::NOT_FOUND,
            Json(ErrorBody {
                error: format!("session {id} not found"),
            }),
        )
    })?;

    if let Some(handle) = slot.lock().await.handle.take() {
        handle.close().await;
    }

    Ok(StatusCode::NO_CONTENT)
}
