//! HTTP + SSE API and embedded Web UI for Ris sessions.
//!
//! Security model: optional shared bearer token; when no token is configured
//! the server refuses to bind a non-loopback address. Sessions share the
//! runtime's configured workspace root, and the runtime rejects session `cwd`
//! values outside it.

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use futures::Stream;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_core::{AgentRuntime, RuntimeError};
use ris_protocol::*;
use serde::Deserialize;
use serde_json::json;
use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_stream::wrappers::ReceiverStream;
use tower_http::cors::CorsLayer;

const WEB_UI: &str = include_str!("web/index.html");

pub struct ServerState {
    pub runtime: Arc<AgentRuntime>,
    pub token: Option<String>,
    pub workspace_root: std::path::PathBuf,
    pub cors_origin: Option<String>,
}

#[derive(Debug)]
pub enum ApiError {
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    Unauthorized(String),
    Internal(String),
}

impl From<RuntimeError> for ApiError {
    fn from(e: RuntimeError) -> Self {
        match e {
            RuntimeError::NotFound(m) => ApiError::NotFound(m),
            RuntimeError::Busy(m) => ApiError::Conflict(m),
            RuntimeError::Conflict(m) => ApiError::Conflict(m),
            RuntimeError::InvalidInput(m) => ApiError::BadRequest(m),
            RuntimeError::Config(m) => ApiError::BadRequest(m.to_string()),
            RuntimeError::Store(ris_store::StoreError::NotFound(m)) => ApiError::NotFound(m),
            RuntimeError::Store(e) => ApiError::Internal(e.to_string()),
            RuntimeError::Internal(m) => ApiError::Internal(m),
        }
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let (status, message, code) = match self {
            ApiError::NotFound(m) => (StatusCode::NOT_FOUND, m, "not_found"),
            ApiError::BadRequest(m) => (StatusCode::BAD_REQUEST, m, "bad_request"),
            ApiError::Conflict(m) => (StatusCode::CONFLICT, m, "conflict"),
            ApiError::Unauthorized(m) => (StatusCode::UNAUTHORIZED, m, "unauthorized"),
            ApiError::Internal(m) => (StatusCode::INTERNAL_SERVER_ERROR, m, "internal"),
        };
        (
            status,
            Json(ErrorResponse {
                error: message,
                code: Some(code.into()),
            }),
        )
            .into_response()
    }
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

async fn auth_middleware(
    State(state): State<Arc<ServerState>>,
    req: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(token) = &state.token
        && req.uri().path().starts_with("/v1/")
    {
        let provided = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim);
        let ok = provided.map(|p| ct_eq(p, token)).unwrap_or(false);
        if !ok {
            return ApiError::Unauthorized("missing or invalid bearer token".into())
                .into_response();
        }
    }
    next.run(req).await
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    let mut router = Router::new()
        .route("/", get(index_page))
        .route("/healthz", get(health))
        .route("/v1/models", get(get_models))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route(
            "/v1/sessions/{id}",
            get(get_session).delete(delete_session_handler),
        )
        .route("/v1/sessions/{id}/messages", post(post_message))
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/sessions/{id}/cancel", post(cancel_turn))
        .route("/v1/sessions/{id}/approvals/{request_id}", post(approve))
        .route(
            "/v1/sessions/{id}/questions/{request_id}",
            post(answer_question),
        )
        .route("/v1/sessions/{id}/mode", post(set_mode))
        .route("/v1/sessions/{id}/model", post(set_model))
        .route("/v1/sessions/{id}/compact", post(compact))
        .route("/v1/sessions/{id}/rewind", post(rewind))
        .route("/v1/sessions/{id}/fork", post(fork))
        .route("/v1/sessions/{id}/queue/{queue_id}", delete(remove_queued))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .with_state(state.clone());
    if let Some(origin) = state
        .cors_origin
        .as_deref()
        .and_then(|o| HeaderValue::from_str(o).ok())
    {
        router = router.layer(
            CorsLayer::new()
                .allow_origin(origin)
                .allow_methods([Method::GET, Method::POST, Method::DELETE, Method::OPTIONS])
                .allow_headers([header::AUTHORIZATION, header::CONTENT_TYPE, header::ACCEPT]),
        );
    }
    router
}

/// Refuse unsafe exposure: a non-loopback bind requires an API token.
pub fn validate_bind(bind: &str, token: &Option<String>) -> Result<(), String> {
    if token.is_none() {
        let host = bind
            .rsplit_once(':')
            .map(|(h, _)| h)
            .unwrap_or(bind)
            .trim_matches(['[', ']']);
        if !matches!(host, "127.0.0.1" | "localhost" | "::1") {
            return Err(format!(
                "refusing to bind `{bind}` without an API token; configure a token (RIS_SERVER_TOKEN / [server] token_env), pass --token, or bind 127.0.0.1"
            ));
        }
    }
    Ok(())
}

/// Validate loopback/token policy and bind. Returns an error for unsafe binds.
pub async fn run_server(state: Arc<ServerState>, bind: &str) -> Result<(), String> {
    validate_bind(bind, &state.token)?;
    let listener = TcpListener::bind(bind)
        .await
        .map_err(|e| format!("cannot bind {bind}: {e}"))?;
    run_with_listener(state, listener).await
}

pub async fn run_with_listener(
    state: Arc<ServerState>,
    listener: TcpListener,
) -> Result<(), String> {
    let router = build_router(state);
    axum::serve(listener, router)
        .await
        .map_err(|e| format!("server error: {e}"))
}

pub fn server_state(
    runtime: Arc<AgentRuntime>,
    token: Option<String>,
    workspace_root: std::path::PathBuf,
    cors_origin: Option<String>,
) -> Arc<ServerState> {
    Arc::new(ServerState {
        runtime,
        token,
        workspace_root,
        cors_origin,
    })
}

// ---------------------------------------------------------------------------
// Handlers
// ---------------------------------------------------------------------------

async fn index_page() -> Html<&'static str> {
    Html(WEB_UI)
}

async fn health() -> Json<serde_json::Value> {
    Json(json!({
        "status": "ok",
        "name": "ris",
        "version": env!("CARGO_PKG_VERSION"),
    }))
}

async fn get_models(State(state): State<Arc<ServerState>>) -> Json<ModelsResponse> {
    let cfg = state.runtime.config();
    Json(ModelsResponse {
        providers: state.runtime.model_catalog(),
        default_provider: Some(cfg.model.provider.clone()),
        default_model: Some(cfg.model.name.clone()),
    })
}

async fn list_sessions(
    State(state): State<Arc<ServerState>>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let sessions = state.runtime.list_sessions().await?;
    Ok(Json(SessionListResponse { sessions }))
}

async fn create_session(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<CreateSessionRequest>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let snap = state.runtime.create_session(req).await?;
    Ok(Json(snap))
}

async fn get_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let snap = state.runtime.snapshot(&SessionId::from(id)).await?;
    Ok(Json(snap))
}

async fn delete_session_handler(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.runtime.delete_session(&SessionId::from(id)).await?;
    Ok(Json(json!({"ok": true})))
}

async fn post_message(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<SubmitRequest>,
) -> Result<Response, ApiError> {
    let outcome = state.runtime.submit(&SessionId::from(id), req).await?;
    match outcome.result {
        SubmitResult::Rejected => Err(ApiError::Conflict(
            outcome
                .reason
                .clone()
                .unwrap_or_else(|| "session is busy".into()),
        )),
        SubmitResult::Queued | SubmitResult::Steered => {
            Ok((StatusCode::ACCEPTED, Json(outcome)).into_response())
        }
        SubmitResult::Started => Ok((StatusCode::OK, Json(outcome)).into_response()),
    }
}

async fn cancel_turn(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.runtime.cancel(&SessionId::from(id)).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ChoiceBody {
    choice: ApprovalChoice,
}

async fn approve(
    State(state): State<Arc<ServerState>>,
    Path((id, request_id)): Path<(String, String)>,
    Json(body): Json<ChoiceBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .runtime
        .approve(
            &SessionId::from(id),
            RequestId::from(request_id),
            body.choice,
        )
        .await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct AnswerBody {
    answer: String,
}

async fn answer_question(
    State(state): State<Arc<ServerState>>,
    Path((id, request_id)): Path<(String, String)>,
    Json(body): Json<AnswerBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .runtime
        .answer_question(
            &SessionId::from(id),
            RequestId::from(request_id),
            body.answer,
        )
        .await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ModeBody {
    mode: PermissionMode,
}

async fn set_mode(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<ModeBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .runtime
        .set_mode(&SessionId::from(id), body.mode)
        .await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct ModelBody {
    provider: String,
    model: String,
}

async fn set_model(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<ModelBody>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .runtime
        .set_model(&SessionId::from(id), &body.provider, &body.model)
        .await?;
    Ok(Json(json!({"ok": true})))
}

async fn compact(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state.runtime.compact(&SessionId::from(id)).await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct RewindBody {
    entry_id: EntryId,
}

async fn rewind(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(body): Json<RewindBody>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let snap = state
        .runtime
        .rewind(&SessionId::from(id), body.entry_id)
        .await?;
    Ok(Json(snap))
}

async fn fork(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let snap = state.runtime.fork_session(&SessionId::from(id)).await?;
    Ok(Json(snap))
}

async fn remove_queued(
    State(state): State<Arc<ServerState>>,
    Path((id, queue_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    state
        .runtime
        .remove_queued(&SessionId::from(id), &queue_id)
        .await?;
    Ok(Json(json!({"ok": true})))
}

#[derive(Deserialize)]
struct EventsQuery {
    after_seq: Option<u64>,
}

async fn session_events(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Query(query): Query<EventsQuery>,
    headers: HeaderMap,
) -> Result<Sse<impl Stream<Item = Result<SseEvent, Infallible>>>, ApiError> {
    let last_event_id = headers
        .get("last-event-id")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<u64>().ok());
    let after = query.after_seq.or(last_event_id).unwrap_or(0);
    let sid = SessionId::from(id);
    let mut sub = state.runtime.subscribe(&sid, Some(after)).await?;
    let gap = sub.gap;
    let oldest = sub.oldest_seq;
    let (tx, rx) = mpsc::channel::<Result<SseEvent, Infallible>>(128);

    tokio::spawn(async move {
        if gap {
            let data = json!({"oldest_seq": oldest, "after_seq": after}).to_string();
            let _ = tx
                .send(Ok(SseEvent::default().event("resync").data(data)))
                .await;
            return;
        }
        let mut last_sent = after;
        while let Some(ev) = sub.next_replay() {
            last_sent = last_sent.max(ev.seq);
            if send_agent_event(&tx, &ev).await.is_err() {
                return;
            }
        }
        loop {
            tokio::select! {
                r = sub.receiver.recv() => match r {
                    Ok(ev) => {
                        if ev.seq <= last_sent {
                            continue;
                        }
                        last_sent = ev.seq;
                        if send_agent_event(&tx, &ev).await.is_err() {
                            return;
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        let data = json!({"oldest_seq": sub.oldest_seq, "after_seq": last_sent}).to_string();
                        let _ = tx.send(Ok(SseEvent::default().event("resync").data(data))).await;
                        return;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
                },
                _ = tx.closed() => return,
            }
        }
    });

    let stream = ReceiverStream::new(rx);
    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ris-keepalive"),
    ))
}

async fn send_agent_event(
    tx: &mpsc::Sender<Result<SseEvent, Infallible>>,
    ev: &AgentEvent,
) -> Result<(), ()> {
    let data = match serde_json::to_string(ev) {
        Ok(d) => d,
        Err(_) => return Ok(()),
    };
    let sse = SseEvent::default()
        .event("agent")
        .id(ev.seq.to_string())
        .data(data);
    tx.send(Ok(sse)).await.map_err(|_| ())
}

/// Resolve the workspace root and build a `RuntimeConfig` suitable for `ris serve`.
pub fn server_runtime_config(
    workspace_root: &std::path::Path,
    overrides: &CliOverrides,
) -> Result<RuntimeConfig, String> {
    let root = workspace_root.canonicalize().map_err(|e| {
        format!(
            "workspace root `{}` is not accessible: {e}",
            workspace_root.display()
        )
    })?;
    if !root.is_dir() {
        return Err(format!(
            "workspace root `{}` is not a directory",
            root.display()
        ));
    }
    let mut cfg = RuntimeConfig::load(&root, overrides).map_err(|e| e.to_string())?;
    // Server settings: bind from config/env/flags is resolved by the caller.
    let _ = &mut cfg;
    Ok(cfg)
}
