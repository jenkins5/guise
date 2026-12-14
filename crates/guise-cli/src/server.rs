use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use guise_pool::{BrowserPool, PoolStats, SessionHandle, SessionRequest};
use guise_profile::{
    CoherenceIssue, FingerprintProfile, GenerateOptions, Platform, ProfileGenerator,
    validate_coherence,
};
use guise_proxy::{ProxyPolicy, UpstreamProxy};
use serde::{Deserialize, Serialize};
use tokio::sync::Mutex;
use tracing::{error, info};
use uuid::Uuid;

#[derive(Clone)]
pub struct AppState {
    pool: BrowserPool,
    sessions: Arc<Mutex<HashMap<Uuid, Arc<Mutex<Option<SessionHandle>>>>>>,
}

impl AppState {
    pub fn new(pool: BrowserPool) -> Self {
        Self {
            pool,
            sessions: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    pub async fn shutdown_all(&self) {
        let handles: Vec<Arc<Mutex<Option<SessionHandle>>>> = {
            let mut map = self.sessions.lock().await;
            map.drain().map(|(_, v)| v).collect()
        };
        for slot in handles {
            if let Some(handle) = slot.lock().await.take() {
                handle.close().await;
            }
        }
        self.pool.shutdown().await;
    }
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/v1/profiles/generate", post(generate_profile))
        .route("/v1/sessions", post(create_session))
        .route("/v1/sessions/{id}/navigate", post(navigate_session))
        .route("/v1/sessions/{id}/eval", post(eval_session))
        .route("/v1/sessions/{id}", delete(delete_session))
        .with_state(state)
}

pub async fn run_server(bind: SocketAddr, pool: BrowserPool) -> Result<(), String> {
    let state = AppState::new(pool);
    let app = router(state.clone());

    let listener = tokio::net::TcpListener::bind(bind)
        .await
        .map_err(|e| format!("failed to bind {bind}: {e}"))?;
    info!(%bind, "guise control server listening");

    let shutdown_state = state.clone();
    axum::serve(listener, app)
        .with_graceful_shutdown(async move {
            let _ = tokio::signal::ctrl_c().await;
            info!("received shutdown signal, draining browser sessions...");
            shutdown_state.shutdown_all().await;
        })
        .await
        .map_err(|e| format!("server error: {e}"))
}

#[derive(Serialize)]
struct HealthResponse {
    status: &'static str,
    host_os: Platform,
    pool: PoolStats,
}

async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        host_os: Platform::current_host(),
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
}

#[derive(Serialize)]
struct CreateSessionResponse {
    session_id: Uuid,
    browser_id: Uuid,
    browser_context_id: String,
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
        })
        .await
        .map_err(|e| {
            error!("failed to acquire session: {e}");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(ErrorBody {
                    error: e.to_string(),
                }),
            )
        })?;

    let resp = CreateSessionResponse {
        session_id: handle.id,
        browser_id: handle.browser_id(),
        browser_context_id: handle.browser_context_id().to_string(),
        profile: handle.profile().clone(),
    };

    state
        .sessions
        .lock()
        .await
        .insert(handle.id, Arc::new(Mutex::new(Some(handle))));

    Ok((StatusCode::CREATED, Json(resp)))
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
    let slot = {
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
            })?
    };

    let guard = slot.lock().await;
    let handle = guard.as_ref().ok_or_else(|| {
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
    let slot = {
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
            })?
    };

    let guard = slot.lock().await;
    let handle = guard.as_ref().ok_or_else(|| {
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

    if let Some(handle) = slot.lock().await.take() {
        handle.close().await;
    }

    Ok(StatusCode::NO_CONTENT)
}
