//! HTTP + SSE API and embedded Web UI for Ris sessions.
//!
//! Security model: optional shared bearer token; when no token is configured
//! the server refuses to bind a non-loopback address. Sessions share the
//! runtime's configured workspace root, and the runtime rejects session `cwd`
//! values outside it.

mod a2a;
mod compat_mote;

use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, patch, post};
use axum::{Json, Router};
use futures::Stream;
use ris_core::{AgentRuntime, RuntimeError};
use ris_wire::*;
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
    pub a2a_base_url: Option<String>,
}

#[derive(Debug)]
pub enum ApiError {
    NotFound(String),
    BadRequest(String),
    Conflict(String),
    Unauthorized(String),
    PayloadTooLarge(String),
    Internal(String),
}

impl From<RuntimeError> for ApiError {
    fn from(e: RuntimeError) -> Self {
        match e {
            RuntimeError::NotFound(m) => ApiError::NotFound(m),
            RuntimeError::Busy(m) => ApiError::Conflict(m),
            RuntimeError::Conflict(m) => ApiError::Conflict(m),
            RuntimeError::QuotaExceeded(m) => ApiError::PayloadTooLarge(m),
            RuntimeError::InvalidInput(m) => ApiError::BadRequest(m),
            RuntimeError::Config(m) => ApiError::BadRequest(m.to_string()),
            RuntimeError::Storage(m) => ApiError::Internal(m),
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
            ApiError::PayloadTooLarge(m) => (StatusCode::PAYLOAD_TOO_LARGE, m, "quota_exceeded"),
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
    let req_id = req
        .headers()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| {
            !s.is_empty()
                && s.len() <= 128
                && ris_core::redact::redact_secrets(s) == *s
                && s.bytes().all(|b| b.is_ascii_graphic() && b != b' ')
        })
        .map(str::to_string)
        .unwrap_or_else(|| RequestId::new().0);

    let path = req.uri().path();
    let needs_auth = path.starts_with("/v1/") || path.starts_with("/api/v1/") || path == "/metrics";
    let mut resp = if let Some(token) = &state.token
        && needs_auth
    {
        let provided = req
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "))
            .map(str::trim);
        let ok = provided.map(|p| ct_eq(p, token)).unwrap_or(false);
        if !ok {
            ApiError::Unauthorized("missing or invalid bearer token".into()).into_response()
        } else {
            next.run(req).await
        }
    } else {
        next.run(req).await
    };

    if let Ok(val) = HeaderValue::from_str(&req_id) {
        resp.headers_mut()
            .insert(header::HeaderName::from_static("x-request-id"), val);
    }
    resp.headers_mut().insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    resp.headers_mut()
        .insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    resp
}

pub fn build_router(state: Arc<ServerState>) -> Router {
    let base = state.a2a_base_url.clone();
    build_router_with_a2a(state, base.as_deref())
}

/// Optional text-only A2A binding. An explicit advertised URL avoids trusting Host.
pub fn build_router_with_a2a(state: Arc<ServerState>, base: Option<&str>) -> Router {
    let artifact_upload_route = Router::new()
        .route(
            "/v1/sessions/{id}/artifacts",
            get(list_artifacts).post(upload_artifact),
        )
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024));

    let mut router = Router::new()
        .route("/", get(index_page))
        .route("/healthz", get(health))
        .route("/readyz", get(ready))
        .route("/metrics", get(get_metrics))
        .route("/v1/models", get(get_models))
        .route("/v1/diagnostics", get(get_diagnostics))
        .route("/v1/skills", get(list_skills))
        .route("/v1/mcp", get(list_mcp))
        .route("/v1/sessions", get(list_sessions).post(create_session))
        .route("/v1/sessions/search", get(search_sessions))
        .route(
            "/v1/sessions/{id}",
            get(get_session).delete(delete_session_handler),
        )
        .route("/v1/sessions/{id}/messages", post(post_message))
        .route("/v1/sessions/{id}/events", get(session_events))
        .route("/v1/sessions/{id}/cancel", post(cancel_turn))
        .route("/v1/sessions/{id}/runs", get(list_runs))
        .route("/v1/sessions/{id}/runs/{turn_id}/retry", post(retry_run))
        .route("/v1/sessions/{id}/approvals/{request_id}", post(approve))
        .route(
            "/v1/sessions/{id}/questions/{request_id}",
            post(answer_question),
        )
        .route("/v1/sessions/{id}/mode", post(set_mode))
        .route("/v1/sessions/{id}/model", post(set_model))
        .route("/v1/sessions/{id}/effort", post(set_effort))
        .route("/v1/sessions/{id}/rename", post(rename_session))
        .route("/v1/sessions/{id}/usage", get(session_usage))
        .route("/v1/sessions/{id}/changes", get(session_changes))
        .route("/v1/sessions/{id}/compact", post(compact))
        .route("/v1/sessions/{id}/rewind", post(rewind))
        .route("/v1/sessions/{id}/rewind/preview", post(rewind_preview))
        .route("/v1/sessions/{id}/fork", post(fork))
        .route(
            "/v1/sessions/{id}/goal",
            get(get_goal).post(start_goal).delete(stop_goal),
        )
        .route(
            "/v1/sessions/{id}/queue",
            get(get_queue).delete(clear_queue),
        )
        .route(
            "/v1/sessions/{id}/queue/{queue_id}",
            patch(edit_queued).delete(remove_queued),
        )
        .route(
            "/v1/sessions/{id}/artifacts/publish",
            post(publish_artifact),
        )
        .route(
            "/v1/sessions/{id}/artifacts/cleanup",
            post(cleanup_artifacts),
        )
        .route(
            "/v1/sessions/{id}/artifacts/{artifact_id}",
            get(get_artifact_meta).delete(delete_artifact),
        )
        .route(
            "/v1/sessions/{id}/artifacts/{artifact_id}/content",
            get(download_artifact),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .merge(artifact_upload_route)
        .merge(compat_mote::router(state.clone()))
        .merge(a2a::routes(base, state.token.is_some()))
        .layer(middleware::from_fn_with_state(
            state.clone(),
            auth_middleware,
        ))
        .with_state(state.clone());
    if let Some(origin) = state
        .cors_origin
        .as_deref()
        .and_then(|o| HeaderValue::from_str(o).ok())
    {
        router = router.layer(
            CorsLayer::new()
                .allow_origin(origin)
                .allow_methods([
                    Method::GET,
                    Method::POST,
                    Method::PATCH,
                    Method::DELETE,
                    Method::OPTIONS,
                ])
                .allow_headers([
                    header::AUTHORIZATION,
                    header::CONTENT_TYPE,
                    header::ACCEPT,
                    header::HeaderName::from_static("idempotency-key"),
                ]),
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
    let a2a_base_url = runtime.config().server.a2a_base_url.clone();
    Arc::new(ServerState {
        runtime,
        token,
        workspace_root,
        cors_origin,
        a2a_base_url,
    })
}

pub fn server_state_with_a2a(
    runtime: Arc<AgentRuntime>,
    token: Option<String>,
    workspace_root: std::path::PathBuf,
    cors_origin: Option<String>,
    a2a_base_url: Option<String>,
) -> Arc<ServerState> {
    Arc::new(ServerState {
        runtime,
        token,
        workspace_root,
        cors_origin,
        a2a_base_url,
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

async fn ready(State(state): State<Arc<ServerState>>) -> Response {
    let ws_ok = state.workspace_root.is_dir();
    if state.runtime.is_ready() && ws_ok {
        (StatusCode::OK, Json(json!({"ready": true}))).into_response()
    } else {
        (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({"ready": false, "workspace_ok": ws_ok})),
        )
            .into_response()
    }
}

async fn get_metrics(State(state): State<Arc<ServerState>>) -> Response {
    let d = state.runtime.diagnostics().await;
    let body = format!(
        "# TYPE ris_resident_actors gauge\nris_resident_actors {}\n\
         # TYPE ris_running_turns gauge\nris_running_turns {}\n\
         # TYPE ris_persisted_sessions gauge\nris_persisted_sessions {}\n\
         # TYPE ris_evictions_total counter\nris_evictions_total {}\n",
        d.resident_actors, d.running_turns, d.total_persisted_sessions, d.total_evictions
    );
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
        )],
        body,
    )
        .into_response()
}

async fn get_diagnostics(State(state): State<Arc<ServerState>>) -> Json<RuntimeDiagnostics> {
    Json(state.runtime.diagnostics().await)
}

async fn get_models(State(state): State<Arc<ServerState>>) -> Json<ModelsResponse> {
    let cfg = state.runtime.config();
    Json(ModelsResponse {
        providers: state.runtime.model_catalog_live().await,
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

fn parse_session_id(raw: &str) -> Result<SessionId, ApiError> {
    SessionId::parse(raw).map_err(|e| ApiError::BadRequest(e.to_string()))
}

async fn get_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let sid = parse_session_id(&id)?;
    let snap = state.runtime.snapshot(&sid).await?;
    Ok(Json(snap))
}

async fn delete_session_handler(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    state.runtime.delete_session(&sid).await?;
    Ok(Json(json!({"ok": true})))
}

async fn post_message(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Json(mut req): Json<SubmitRequest>,
) -> Result<Response, ApiError> {
    let header_key = headers
        .get("idempotency-key")
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let body_client_id = req
        .client_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let body_idem_key = req
        .idempotency_key
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let (Some(hk), Some(bk)) = (header_key.as_deref(), body_idem_key)
        && hk != bk
    {
        return Err(ApiError::BadRequest(
            "Idempotency-Key header conflicts with body idempotency_key".into(),
        ));
    }
    if let (Some(hk), Some(cid)) = (header_key.as_deref(), body_client_id)
        && hk != cid
    {
        return Err(ApiError::BadRequest(
            "Idempotency-Key header conflicts with body client_id".into(),
        ));
    }
    if let Some(hk) = header_key {
        req.idempotency_key = Some(hk);
    }

    let sid = parse_session_id(&id)?;
    let outcome = state.runtime.submit(&sid, req).await?;
    match outcome.result() {
        SubmitResult::Rejected => Err(ApiError::Conflict(
            outcome.reason().unwrap_or("session is busy").to_string(),
        )),
        SubmitResult::Queued | SubmitResult::Steered => {
            Ok((StatusCode::ACCEPTED, Json(outcome)).into_response())
        }
        SubmitResult::Started => Ok((StatusCode::OK, Json(outcome)).into_response()),
    }
}

async fn list_runs(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<RunsResponse>, ApiError> {
    let sid = parse_session_id(&id)?;
    let runs = state.runtime.runs(&sid).await?;
    Ok(Json(RunsResponse { runs }))
}

async fn retry_run(
    State(state): State<Arc<ServerState>>,
    Path((id, turn_id)): Path<(String, String)>,
    body: Option<Json<RetryRunRequest>>,
) -> Result<Json<SubmitOutcome>, ApiError> {
    let sid = parse_session_id(&id)?;
    let confirm = body.map(|b| b.confirm_side_effects).unwrap_or(false);
    let outcome = state
        .runtime
        .retry_run(&sid, TurnId::from(turn_id), confirm)
        .await?;
    Ok(Json(outcome))
}

async fn cancel_turn(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    state.runtime.cancel(&sid).await?;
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
    let sid = parse_session_id(&id)?;
    state
        .runtime
        .approve(&sid, RequestId::from(request_id), body.choice)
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
    let sid = parse_session_id(&id)?;
    state
        .runtime
        .answer_question(&sid, RequestId::from(request_id), body.answer)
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
    let sid = parse_session_id(&id)?;
    state.runtime.set_mode(&sid, body.mode).await?;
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
    let sid = parse_session_id(&id)?;
    state
        .runtime
        .set_model(&sid, &body.provider, &body.model)
        .await?;
    Ok(Json(json!({"ok": true})))
}

async fn compact(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    state.runtime.compact(&sid).await?;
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
    let sid = parse_session_id(&id)?;
    let snap = state.runtime.rewind(&sid, body.entry_id).await?;
    Ok(Json(snap))
}

async fn fork(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let sid = parse_session_id(&id)?;
    let snap = state.runtime.fork_session(&sid).await?;
    Ok(Json(snap))
}

#[derive(Deserialize, Default)]
struct RevisionQuery {
    expected_revision: Option<u64>,
}

async fn edit_queued(
    State(state): State<Arc<ServerState>>,
    Path((id, queue_id)): Path<(String, String)>,
    Json(body): Json<QueueEditRequest>,
) -> Result<Json<QueueState>, ApiError> {
    let sid = parse_session_id(&id)?;
    let queue = state
        .runtime
        .edit_queued(&sid, &queue_id, body.text, body.expected_revision)
        .await?;
    Ok(Json(queue))
}

async fn remove_queued(
    State(state): State<Arc<ServerState>>,
    Path((id, queue_id)): Path<(String, String)>,
    Query(query): Query<RevisionQuery>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    state
        .runtime
        .remove_queued_checked(&sid, &queue_id, query.expected_revision)
        .await?;
    Ok(Json(json!({"ok": true})))
}

async fn clear_queue(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Query(query): Query<RevisionQuery>,
) -> Result<Json<QueueState>, ApiError> {
    let sid = parse_session_id(&id)?;
    let queue = state
        .runtime
        .clear_queue(&sid, query.expected_revision)
        .await?;
    Ok(Json(queue))
}

#[derive(Deserialize, Default)]
struct UploadArtifactQuery {
    name: Option<String>,
    kind: Option<String>,
    source_turn_id: Option<String>,
    ttl_seconds: Option<u64>,
}

async fn list_artifacts(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<ArtifactsResponse>, ApiError> {
    let sid = parse_session_id(&id)?;
    let resp = state.runtime.list_artifacts(&sid).await?;
    Ok(Json(resp))
}

async fn upload_artifact(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Query(query): Query<UploadArtifactQuery>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Response, ApiError> {
    let sid = parse_session_id(&id)?;
    let name = query
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| ApiError::BadRequest("missing `name` query parameter".into()))?;
    let kind = match query.kind.as_deref() {
        Some(raw) => ArtifactKind::parse(raw)
            .ok_or_else(|| ApiError::BadRequest(format!("invalid artifact kind `{raw}`")))?,
        None => ArtifactKind::Input,
    };
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok());
    let source_turn_id = query.source_turn_id.map(TurnId::from);
    let rec = state
        .runtime
        .upload_artifact(
            &sid,
            kind,
            name,
            content_type,
            source_turn_id,
            query.ttl_seconds,
            &body,
        )
        .await?;
    Ok((StatusCode::CREATED, Json(rec)).into_response())
}

async fn publish_artifact(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<PublishArtifactRequest>,
) -> Result<Response, ApiError> {
    let sid = parse_session_id(&id)?;
    let rec = state.runtime.publish_workspace_artifact(&sid, req).await?;
    Ok((StatusCode::CREATED, Json(rec)).into_response())
}

async fn get_artifact_meta(
    State(state): State<Arc<ServerState>>,
    Path((id, artifact_id)): Path<(String, String)>,
) -> Result<Json<ArtifactRecord>, ApiError> {
    let sid = parse_session_id(&id)?;
    let rec = state.runtime.get_artifact_meta(&sid, &artifact_id).await?;
    Ok(Json(rec))
}

async fn download_artifact(
    State(state): State<Arc<ServerState>>,
    Path((id, artifact_id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let sid = parse_session_id(&id)?;
    let (rec, bytes) = state.runtime.get_artifact(&sid, &artifact_id).await?;
    if let Some(inm) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        && inm.trim() == rec.etag
    {
        return Ok((StatusCode::NOT_MODIFIED, [(header::ETAG, rec.etag.clone())]).into_response());
    }
    let mut resp_headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&rec.content_type) {
        resp_headers.insert(header::CONTENT_TYPE, v);
    }
    if let Ok(v) = HeaderValue::from_str(&rec.etag) {
        resp_headers.insert(header::ETAG, v);
    }
    if let Ok(v) = HeaderValue::from_str(&rec.sha256) {
        resp_headers.insert(header::HeaderName::from_static("x-content-sha256"), v);
    }
    let disp = format!("attachment; filename=\"{}\"", rec.name.replace('"', "_"));
    if let Ok(v) = HeaderValue::from_str(&disp) {
        resp_headers.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok((StatusCode::OK, resp_headers, bytes).into_response())
}

async fn delete_artifact(
    State(state): State<Arc<ServerState>>,
    Path((id, artifact_id)): Path<(String, String)>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    state.runtime.delete_artifact(&sid, &artifact_id).await?;
    Ok(Json(json!({"ok": true})))
}

async fn cleanup_artifacts(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<ArtifactCleanupReport>, ApiError> {
    let sid = parse_session_id(&id)?;
    let report = state.runtime.cleanup_artifacts(&sid).await?;
    Ok(Json(report))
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
    let sid = parse_session_id(&id)?;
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
                ev = sub.recv() => match ev {
                    Some(ev) => match &ev.payload {
                        EventPayload::ResyncRequired { oldest_seq } => {
                            let data = json!({"oldest_seq": oldest_seq, "after_seq": last_sent}).to_string();
                            let _ = tx.send(Ok(SseEvent::default().event("resync").data(data))).await;
                            return;
                        }
                        _ => {
                            if ev.seq <= last_sent {
                                continue;
                            }
                            last_sent = ev.seq;
                            if send_agent_event(&tx, &ev).await.is_err() {
                                return;
                            }
                        }
                    },
                    None => return,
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

#[derive(Deserialize, Default)]
pub(crate) struct SearchSessionsQuery {
    #[serde(default)]
    pub q: String,
    #[serde(default)]
    pub limit: Option<usize>,
}

pub(crate) async fn search_sessions(
    State(state): State<Arc<ServerState>>,
    Query(query): Query<SearchSessionsQuery>,
) -> Result<Json<SessionListResponse>, ApiError> {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    let sessions = state.runtime.search_sessions(&query.q, limit).await?;
    Ok(Json(SessionListResponse { sessions }))
}

pub(crate) async fn set_effort(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<SetEffortRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    let eff = state.runtime.set_effort(&sid, req.effort).await?;
    Ok(Json(json!({"effort": eff})))
}

pub(crate) async fn rename_session(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<RenameSessionRequest>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    state.runtime.rename_session(&sid, &req.title).await?;
    Ok(Json(json!({"title": req.title.trim()})))
}

pub(crate) async fn session_usage(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<SessionUsageResponse>, ApiError> {
    let sid = parse_session_id(&id)?;
    let snap = state.runtime.snapshot(&sid).await?;
    Ok(Json(SessionUsageResponse {
        usage: snap.meta.usage,
        cost_usd: snap.meta.cost_usd,
        context_used_tokens: snap.context.used_tokens,
        context_window: snap.context.context_window,
    }))
}

pub(crate) async fn session_changes(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    let changes = state.runtime.session_changes(&sid).await?;
    Ok(Json(json!({"changes": changes})))
}

#[derive(Deserialize)]
pub(crate) struct RewindPreviewBody {
    pub entry_id: EntryId,
}

pub(crate) async fn rewind_preview(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(req): Json<RewindPreviewBody>,
) -> Result<Json<RewindPreviewResponse>, ApiError> {
    let sid = parse_session_id(&id)?;
    let preview = state.runtime.rewind_preview(&sid, req.entry_id).await?;
    Ok(Json(preview))
}

pub(crate) async fn get_queue(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<QueueState>, ApiError> {
    let sid = parse_session_id(&id)?;
    let snap = state.runtime.snapshot(&sid).await?;
    Ok(Json(snap.queue))
}

pub(crate) async fn get_goal(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    let _ = state.runtime.snapshot(&sid).await?;
    Ok(Json(json!({"goal": state.runtime.goal_status(&sid)})))
}

pub(crate) async fn start_goal(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    Json(spec): Json<GoalSpec>,
) -> Result<(StatusCode, Json<GoalState>), ApiError> {
    let sid = parse_session_id(&id)?;
    let st = state.runtime.start_goal(&sid, spec).await?;
    Ok((StatusCode::ACCEPTED, Json(st)))
}

pub(crate) async fn stop_goal(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = parse_session_id(&id)?;
    let st = state.runtime.stop_goal(&sid).await?;
    Ok(Json(json!({"goal": st})))
}

pub(crate) async fn list_skills(State(state): State<Arc<ServerState>>) -> Json<serde_json::Value> {
    let reg = state.runtime.discover_skills();
    let skills: Vec<serde_json::Value> = reg
        .skills()
        .iter()
        .map(|s| {
            json!({
                "name": s.name,
                "description": s.description,
                "path": s.path.display().to_string(),
            })
        })
        .collect();
    Json(json!({"skills": skills}))
}

pub(crate) async fn list_mcp(State(state): State<Arc<ServerState>>) -> Json<serde_json::Value> {
    let ready = state.runtime.mcp_ready();
    let connected: std::collections::HashMap<String, usize> = state
        .runtime
        .mcp()
        .servers_summary()
        .into_iter()
        .map(|s| (s.name, s.tool_count))
        .collect();
    let servers: Vec<serde_json::Value> = state
        .runtime
        .config()
        .mcp_servers
        .iter()
        .map(|(name, cfg)| {
            let tool_count = connected.get(name).copied();
            json!({
                "name": name,
                "enabled": cfg.enabled,
                "deferred": cfg.is_deferred(),
                "connected": tool_count.is_some(),
                "tool_count": tool_count.unwrap_or(0),
            })
        })
        .collect();
    Json(json!({
        "ready": ready,
        "servers": servers,
        "warnings": state.runtime.mcp().warnings(),
    }))
}
