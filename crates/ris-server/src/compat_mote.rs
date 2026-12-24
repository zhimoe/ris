//! M4 compatibility adapter mapping Mote's `/api/v1/*` HTTP/SSE contract onto
//! RIS's single native runtime, scheduling, and permission engine.
//!
//! Explicit semantic guards:
//! - Mote HTTP omits `mode` on message submit -> defaults to `StartOrReject`
//!   (busy = 409), NOT RIS's `StartOrSteer`.
//! - Mote `enqueue` maps to RIS `SubmitMode::Enqueue` (durable FIFO surviving
//!   cancellation), NOT `StartOrQueue`.
//! - Mote `auto` permission mode maps to `PermissionMode::Default`, NEVER
//!   `PermissionMode::Yolo`.

use crate::{ApiError, ServerState};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::HeaderMap;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use ris_wire::*;
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;

pub(crate) fn router(state: Arc<ServerState>) -> Router<Arc<ServerState>> {
    let artifact_upload = Router::new()
        .route(
            "/api/v1/sessions/{id}/artifacts",
            get(crate::list_artifacts).post(crate::upload_artifact),
        )
        .layer(DefaultBodyLimit::max(50 * 1024 * 1024));

    Router::new()
        .route("/api/v1/capabilities", get(capabilities))
        .route("/api/v1/diagnostics", get(crate::get_diagnostics))
        .route("/api/v1/models", get(crate::get_models))
        .route(
            "/api/v1/sessions",
            get(crate::list_sessions).post(create_session_mote),
        )
        .route("/api/v1/sessions/search", get(crate::search_sessions))
        .route("/api/v1/skills", get(crate::list_skills))
        .route("/api/v1/mcp", get(crate::list_mcp))
        .route(
            "/api/v1/sessions/{id}",
            get(crate::get_session).delete(crate::delete_session_handler),
        )
        .route("/api/v1/sessions/{id}/state", get(get_session_state))
        .route("/api/v1/sessions/{id}/messages", post(post_message_mote))
        .route("/api/v1/sessions/{id}/prompt", post(post_prompt_mote))
        .route("/api/v1/sessions/{id}/cancel", post(crate::cancel_turn))
        .route("/api/v1/sessions/{id}/compact", post(crate::compact))
        .route("/api/v1/sessions/{id}/effort", post(crate::set_effort))
        .route("/api/v1/sessions/{id}/rename", post(crate::rename_session))
        .route("/api/v1/sessions/{id}/usage", get(crate::session_usage))
        .route("/api/v1/sessions/{id}/changes", get(crate::session_changes))
        .route(
            "/api/v1/sessions/{id}/queue",
            get(crate::get_queue).delete(crate::clear_queue),
        )
        .route(
            "/api/v1/sessions/{id}/goal",
            get(crate::get_goal)
                .post(crate::start_goal)
                .delete(crate::stop_goal),
        )
        .route("/api/v1/sessions/{id}/runs", get(crate::list_runs))
        .route(
            "/api/v1/sessions/{id}/runs/{turn_id}/retry",
            post(crate::retry_run),
        )
        .route(
            "/api/v1/sessions/{id}/approvals/{request_id}",
            post(crate::approve),
        )
        .route(
            "/api/v1/sessions/{id}/questions/{request_id}",
            post(crate::answer_question),
        )
        .route("/api/v1/sessions/{id}/events", get(crate::session_events))
        .route("/api/v1/sessions/{id}/rewind", post(crate::rewind))
        .route(
            "/api/v1/sessions/{id}/rewind/preview",
            post(crate::rewind_preview),
        )
        .route("/api/v1/sessions/{id}/fork", post(crate::fork))
        .route(
            "/api/v1/sessions/{id}/artifacts/publish",
            post(crate::publish_artifact),
        )
        .route(
            "/api/v1/sessions/{id}/artifacts/{artifact_id}",
            get(crate::get_artifact_meta).delete(crate::delete_artifact),
        )
        .route(
            "/api/v1/sessions/{id}/artifacts/{artifact_id}/content",
            get(crate::download_artifact),
        )
        .layer(DefaultBodyLimit::max(2 * 1024 * 1024))
        .merge(artifact_upload)
        .with_state(state)
}

async fn capabilities() -> Json<serde_json::Value> {
    Json(json!({
        "engine": "ris",
        "compat": "mote-v1",
        "version": env!("CARGO_PKG_VERSION"),
        "capabilities": {
            "sessions": true,
            "runs": true,
            "durable_enqueue": true,
            "idempotency": true,
            "queue_revision": true,
            "approvals": true,
            "questions": true,
            "sse": true,
            "artifacts": true,
            "rewind": true,
            "fork": true,
            "diagnostics": true,
            "structured_output": true
        }
    }))
}

#[derive(Deserialize, Default)]
struct MoteCreateSessionRequest {
    title: Option<String>,
    cwd: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    /// Mote permission mode string (`auto`, `plan`, `accept_edits`, `yolo`).
    mode: Option<String>,
    permission_mode: Option<String>,
}

/// Map Mote permission mode strings to RIS `PermissionMode`.
/// Critically, Mote `auto` maps to `PermissionMode::Default` (never `Yolo`).
pub(crate) fn map_mote_permission_mode(raw: &str) -> Result<PermissionMode, ApiError> {
    match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
        "auto" | "default" | "ask" => Ok(PermissionMode::Default),
        "plan" | "read_only" | "readonly" => Ok(PermissionMode::Plan),
        "accept_edits" | "acceptedits" | "edits" => Ok(PermissionMode::AcceptEdits),
        "yolo" | "bypass" | "full" => Ok(PermissionMode::Yolo),
        other => Err(ApiError::BadRequest(format!(
            "unknown permission mode `{other}`"
        ))),
    }
}

async fn create_session_mote(
    State(state): State<Arc<ServerState>>,
    Json(req): Json<MoteCreateSessionRequest>,
) -> Result<Json<SessionSnapshot>, ApiError> {
    let raw_mode = req.mode.as_deref().or(req.permission_mode.as_deref());
    let mode = match raw_mode {
        Some(m) => Some(map_mote_permission_mode(m)?),
        None => None,
    };
    let snap = state
        .runtime
        .create_session(CreateSessionRequest {
            title: req.title,
            cwd: req.cwd,
            provider: req.provider,
            model: req.model,
            mode,
        })
        .await?;
    Ok(Json(snap))
}

async fn get_session_state(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let sid = crate::parse_session_id(&id)?;
    let snap = state.runtime.snapshot(&sid).await?;
    let runs = state.runtime.runs(&sid).await?;
    Ok(Json(json!({
        "session": snap.meta,
        "running": snap.running,
        "last_seq": snap.last_seq,
        "items": snap.items,
        "queue": snap.queue,
        "pending": snap.pending,
        "runs": runs,
    })))
}

#[derive(Deserialize)]
struct MoteSubmitRequest {
    text: String,
    #[serde(default)]
    images: Vec<InputImage>,
    /// Mote busy mode: omitted defaults to `"reject"` (`StartOrReject`).
    /// `"enqueue"` maps to durable `SubmitMode::Enqueue`.
    mode: Option<String>,
    client_id: Option<String>,
    idempotency_key: Option<String>,
    output_schema: Option<serde_json::Value>,
}

fn map_mote_submit_mode(raw: Option<&str>) -> Result<SubmitMode, ApiError> {
    match raw
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_ascii_lowercase().replace('-', "_"))
        .as_deref()
    {
        None | Some("reject") | Some("start_or_reject") => Ok(SubmitMode::StartOrReject),
        Some("enqueue") => Ok(SubmitMode::Enqueue),
        Some("steer") | Some("start_or_steer") => Ok(SubmitMode::StartOrSteer),
        Some("followup") | Some("queue") | Some("start_or_queue") => Ok(SubmitMode::StartOrQueue),
        Some(other) => Err(ApiError::BadRequest(format!(
            "unknown submit mode `{other}`"
        ))),
    }
}

async fn post_message_mote(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(_q): Query<std::collections::HashMap<String, String>>,
    Json(req): Json<MoteSubmitRequest>,
) -> Result<Response, ApiError> {
    let mode = map_mote_submit_mode(req.mode.as_deref())?;
    let native = SubmitRequest {
        text: req.text,
        images: req.images,
        mode,
        client_id: req.client_id,
        idempotency_key: req.idempotency_key,
        output_schema: req.output_schema,
    };
    let resp = crate::post_message(State(state), Path(id), headers, Json(native)).await?;
    Ok(resp)
}

#[derive(Deserialize)]
struct MotePromptRequest {
    #[serde(alias = "text")]
    prompt: String,
    #[serde(default)]
    images: Vec<InputImage>,
    #[serde(alias = "mode")]
    queue_mode: Option<String>,
    client_id: Option<String>,
    idempotency_key: Option<String>,
    output_schema: Option<serde_json::Value>,
}

async fn post_prompt_mote(
    State(state): State<Arc<ServerState>>,
    Path(id): Path<String>,
    headers: HeaderMap,
    Query(_q): Query<std::collections::HashMap<String, String>>,
    Json(req): Json<MotePromptRequest>,
) -> Result<Response, ApiError> {
    let mode = map_mote_submit_mode(req.queue_mode.as_deref())?;
    let native = SubmitRequest {
        text: req.prompt,
        images: req.images,
        mode,
        client_id: req.client_id,
        idempotency_key: req.idempotency_key,
        output_schema: req.output_schema,
    };
    let resp = crate::post_message(State(state), Path(id), headers, Json(native)).await?;
    Ok(resp)
}
