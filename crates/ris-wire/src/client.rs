//! Typed HTTP/SSE client for a Ris server. Used by `ris attach`,
//! `ris run --remote`, SDKs and tests.

use crate::*;
use futures::{Stream, StreamExt};
use reqwest::{Method, Response};
use serde::Serialize;
use serde::de::DeserializeOwned;
use std::collections::VecDeque;
use std::pin::Pin;
use std::time::Duration;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ClientError {
    #[error("HTTP transport error: {0}")]
    Transport(String),
    #[error("unauthorized: {0}")]
    Unauthorized(String),
    #[error("not found: {0}")]
    NotFound(String),
    #[error("session busy: {0}")]
    Busy(String),
    #[error("server error ({status}): {message}")]
    Status { status: u16, message: String },
    #[error("decode error: {0}")]
    Decode(String),
    #[error("stream error: {0}")]
    Stream(String),
}

pub type EventStream = Pin<Box<dyn Stream<Item = Result<AgentEvent, ClientError>> + Send>>;

#[derive(Clone)]
pub struct RisClient {
    base_url: String,
    token: Option<String>,
    http: reqwest::Client,
}

impl RisClient {
    pub fn new(base_url: impl Into<String>, token: Option<String>) -> Self {
        let base = base_url.into().trim_end_matches('/').to_string();
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(60))
            .user_agent(format!("ris-client/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base,
            token: token.filter(|t| !t.is_empty()),
            http,
        }
    }

    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn builder(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        let mut rb = self.http.request(method, self.url(path));
        if let Some(t) = &self.token {
            rb = rb.bearer_auth(t);
        }
        rb
    }

    async fn check(resp: Response) -> Result<String, ClientError> {
        let status = resp.status();
        let text = resp
            .text()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        if status.is_success() {
            return Ok(text);
        }
        let code = status.as_u16();
        let msg = serde_json::from_str::<ErrorResponse>(&text)
            .map(|e| e.error)
            .unwrap_or_else(|_| {
                if text.trim().is_empty() {
                    status.to_string()
                } else {
                    text.chars().take(500).collect()
                }
            });
        Err(match code {
            401 => ClientError::Unauthorized(msg),
            404 => ClientError::NotFound(msg),
            409 => ClientError::Busy(msg),
            _ => ClientError::Status {
                status: code,
                message: msg,
            },
        })
    }

    async fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let resp = self
            .builder(Method::GET, path)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let text = Self::check(resp).await?;
        serde_json::from_str(&text).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    async fn send_json<B: Serialize + ?Sized, T: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        let resp = self
            .builder(method, path)
            .timeout(Duration::from_secs(120))
            .json(body)
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let text = Self::check(resp).await?;
        serde_json::from_str(&text).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    async fn send_unit<B: Serialize + ?Sized>(
        &self,
        method: Method,
        path: &str,
        body: Option<&B>,
    ) -> Result<(), ClientError> {
        let mut rb = self.builder(method, path).timeout(Duration::from_secs(60));
        if let Some(b) = body {
            rb = rb.json(b);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        Self::check(resp).await.map(|_| ())
    }

    pub async fn health(&self) -> Result<serde_json::Value, ClientError> {
        self.get_json("/healthz").await
    }

    pub async fn ready(&self) -> Result<serde_json::Value, ClientError> {
        self.get_json("/readyz").await
    }

    pub async fn diagnostics(&self) -> Result<RuntimeDiagnostics, ClientError> {
        self.get_json("/v1/diagnostics").await
    }

    pub async fn models(&self) -> Result<ModelsResponse, ClientError> {
        self.get_json("/v1/models").await
    }

    pub async fn skills(&self) -> Result<serde_json::Value, ClientError> {
        self.get_json("/v1/skills").await
    }

    pub async fn mcp(&self) -> Result<serde_json::Value, ClientError> {
        self.get_json("/v1/mcp").await
    }

    pub async fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionSummary>, ClientError> {
        let mut url = reqwest::Url::parse(&format!("{}/v1/sessions/search", self.base_url))
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        url.query_pairs_mut()
            .append_pair("q", query)
            .append_pair("limit", &limit.to_string());
        let mut rb = self
            .http
            .request(Method::GET, url)
            .timeout(Duration::from_secs(60));
        if let Some(tok) = &self.token {
            rb = rb.bearer_auth(tok);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let text = Self::check(resp).await?;
        let body: SessionListResponse =
            serde_json::from_str(&text).map_err(|e| ClientError::Decode(e.to_string()))?;
        Ok(body.sessions)
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, ClientError> {
        let resp: SessionListResponse = self.get_json("/v1/sessions").await?;
        Ok(resp.sessions)
    }

    pub async fn create_session(
        &self,
        req: &CreateSessionRequest,
    ) -> Result<SessionSnapshot, ClientError> {
        self.send_json(Method::POST, "/v1/sessions", req).await
    }

    pub async fn snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, ClientError> {
        self.get_json(&format!("/v1/sessions/{id}")).await
    }

    pub async fn delete_session(&self, id: &SessionId) -> Result<(), ClientError> {
        self.send_unit::<()>(Method::DELETE, &format!("/v1/sessions/{id}"), None)
            .await
    }

    pub async fn submit(
        &self,
        id: &SessionId,
        req: &SubmitRequest,
    ) -> Result<SubmitOutcome, ClientError> {
        self.send_json(Method::POST, &format!("/v1/sessions/{id}/messages"), req)
            .await
    }

    pub async fn cancel(&self, id: &SessionId) -> Result<(), ClientError> {
        self.send_unit::<()>(Method::POST, &format!("/v1/sessions/{id}/cancel"), None)
            .await
    }

    pub async fn approve(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), ClientError> {
        self.send_unit(
            Method::POST,
            &format!("/v1/sessions/{id}/approvals/{request_id}"),
            Some(&serde_json::json!({"choice": choice})),
        )
        .await
    }

    pub async fn answer_question(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        answer: &str,
    ) -> Result<(), ClientError> {
        self.send_unit(
            Method::POST,
            &format!("/v1/sessions/{id}/questions/{request_id}"),
            Some(&serde_json::json!({"answer": answer})),
        )
        .await
    }

    pub async fn set_mode(&self, id: &SessionId, mode: PermissionMode) -> Result<(), ClientError> {
        self.send_unit(
            Method::POST,
            &format!("/v1/sessions/{id}/mode"),
            Some(&serde_json::json!({"mode": mode})),
        )
        .await
    }

    pub async fn set_model(
        &self,
        id: &SessionId,
        provider: &str,
        model: &str,
    ) -> Result<(), ClientError> {
        self.send_unit(
            Method::POST,
            &format!("/v1/sessions/{id}/model"),
            Some(&serde_json::json!({"provider": provider, "model": model})),
        )
        .await
    }

    pub async fn set_effort(
        &self,
        id: &SessionId,
        effort: Option<&str>,
    ) -> Result<Option<String>, ClientError> {
        let v: serde_json::Value = self
            .send_json(
                Method::POST,
                &format!("/v1/sessions/{id}/effort"),
                &SetEffortRequest {
                    effort: effort.map(str::to_string),
                },
            )
            .await?;
        Ok(v.get("effort").and_then(|e| e.as_str()).map(str::to_string))
    }

    pub async fn rename_session(&self, id: &SessionId, title: &str) -> Result<(), ClientError> {
        self.send_unit(
            Method::POST,
            &format!("/v1/sessions/{id}/rename"),
            Some(&RenameSessionRequest {
                title: title.to_string(),
            }),
        )
        .await
    }

    pub async fn session_changes(
        &self,
        id: &SessionId,
    ) -> Result<Vec<FileChangeSummary>, ClientError> {
        let v: serde_json::Value = self.get_json(&format!("/v1/sessions/{id}/changes")).await?;
        let changes = v
            .get("changes")
            .cloned()
            .unwrap_or_else(|| serde_json::Value::Array(Vec::new()));
        serde_json::from_value(changes).map_err(|e| ClientError::Decode(e.to_string()))
    }

    pub async fn rewind_preview(
        &self,
        id: &SessionId,
        entry_id: &EntryId,
    ) -> Result<RewindPreviewResponse, ClientError> {
        self.send_json(
            Method::POST,
            &format!("/v1/sessions/{id}/rewind/preview"),
            &serde_json::json!({"entry_id": entry_id}),
        )
        .await
    }

    pub async fn start_goal(
        &self,
        id: &SessionId,
        spec: &GoalSpec,
    ) -> Result<GoalState, ClientError> {
        self.send_json(Method::POST, &format!("/v1/sessions/{id}/goal"), spec)
            .await
    }

    pub async fn goal_status(&self, id: &SessionId) -> Result<Option<GoalState>, ClientError> {
        let v: serde_json::Value = self.get_json(&format!("/v1/sessions/{id}/goal")).await?;
        match v.get("goal") {
            Some(g) if !g.is_null() => serde_json::from_value(g.clone())
                .map(Some)
                .map_err(|e| ClientError::Decode(e.to_string())),
            _ => Ok(None),
        }
    }

    pub async fn stop_goal(&self, id: &SessionId) -> Result<Option<GoalState>, ClientError> {
        let resp = self
            .builder(Method::DELETE, &format!("/v1/sessions/{id}/goal"))
            .timeout(Duration::from_secs(30))
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let text = Self::check(resp).await?;
        let v: serde_json::Value =
            serde_json::from_str(&text).map_err(|e| ClientError::Decode(e.to_string()))?;
        match v.get("goal") {
            Some(g) if !g.is_null() => serde_json::from_value(g.clone())
                .map(Some)
                .map_err(|e| ClientError::Decode(e.to_string())),
            _ => Ok(None),
        }
    }

    pub async fn compact(&self, id: &SessionId) -> Result<(), ClientError> {
        self.send_unit::<()>(Method::POST, &format!("/v1/sessions/{id}/compact"), None)
            .await
    }

    pub async fn rewind(
        &self,
        id: &SessionId,
        entry_id: &EntryId,
    ) -> Result<SessionSnapshot, ClientError> {
        self.send_json(
            Method::POST,
            &format!("/v1/sessions/{id}/rewind"),
            &serde_json::json!({"entry_id": entry_id}),
        )
        .await
    }

    pub async fn fork(&self, id: &SessionId) -> Result<SessionSnapshot, ClientError> {
        self.send_json(
            Method::POST,
            &format!("/v1/sessions/{id}/fork"),
            &serde_json::json!({}),
        )
        .await
    }

    pub async fn remove_queued(&self, id: &SessionId, queue_id: &str) -> Result<(), ClientError> {
        self.send_unit::<()>(
            Method::DELETE,
            &format!("/v1/sessions/{id}/queue/{queue_id}"),
            None,
        )
        .await
    }

    pub async fn edit_queued(
        &self,
        id: &SessionId,
        queue_id: &str,
        text: &str,
        expected_revision: Option<u64>,
    ) -> Result<QueueState, ClientError> {
        self.send_json(
            Method::PATCH,
            &format!("/v1/sessions/{id}/queue/{queue_id}"),
            &QueueEditRequest {
                text: text.to_string(),
                expected_revision,
            },
        )
        .await
    }

    pub async fn clear_queue(
        &self,
        id: &SessionId,
        expected_revision: Option<u64>,
    ) -> Result<QueueState, ClientError> {
        let path = match expected_revision {
            Some(rev) => format!("/v1/sessions/{id}/queue?expected_revision={rev}"),
            None => format!("/v1/sessions/{id}/queue"),
        };
        let resp = self
            .builder(Method::DELETE, &path)
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let text = Self::check(resp).await?;
        serde_json::from_str(&text).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    pub async fn runs(&self, id: &SessionId) -> Result<Vec<RunRecord>, ClientError> {
        let resp: RunsResponse = self.get_json(&format!("/v1/sessions/{id}/runs")).await?;
        Ok(resp.runs)
    }

    pub async fn retry_run(
        &self,
        id: &SessionId,
        turn_id: &TurnId,
        confirm_side_effects: bool,
    ) -> Result<SubmitOutcome, ClientError> {
        self.send_json(
            Method::POST,
            &format!("/v1/sessions/{id}/runs/{turn_id}/retry"),
            &RetryRunRequest {
                confirm_side_effects,
            },
        )
        .await
    }

    pub async fn list_artifacts(&self, id: &SessionId) -> Result<ArtifactsResponse, ClientError> {
        self.get_json(&format!("/v1/sessions/{id}/artifacts")).await
    }

    pub async fn upload_artifact(
        &self,
        id: &SessionId,
        name: &str,
        kind: ArtifactKind,
        content_type: &str,
        data: Vec<u8>,
    ) -> Result<ArtifactRecord, ClientError> {
        let encoded_name = percent_encode_query(name);
        let path = format!(
            "/v1/sessions/{id}/artifacts?name={encoded_name}&kind={}",
            kind.as_str()
        );
        let resp = self
            .builder(Method::POST, &path)
            .header("content-type", content_type)
            .timeout(Duration::from_secs(120))
            .body(data)
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        let text = Self::check(resp).await?;
        serde_json::from_str(&text).map_err(|e| ClientError::Decode(format!("{path}: {e}")))
    }

    pub async fn publish_artifact(
        &self,
        id: &SessionId,
        req: &PublishArtifactRequest,
    ) -> Result<ArtifactRecord, ClientError> {
        self.send_json(
            Method::POST,
            &format!("/v1/sessions/{id}/artifacts/publish"),
            req,
        )
        .await
    }

    pub async fn download_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Vec<u8>, ClientError> {
        let path = format!("/v1/sessions/{id}/artifacts/{artifact_id}/content");
        let resp = self
            .builder(Method::GET, &path)
            .timeout(Duration::from_secs(120))
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        if !resp.status().is_success() {
            let _ = Self::check(resp).await?;
            return Err(ClientError::Transport("download failed".into()));
        }
        resp.bytes()
            .await
            .map(|b| b.to_vec())
            .map_err(|e| ClientError::Transport(e.to_string()))
    }

    pub async fn delete_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<(), ClientError> {
        self.send_unit::<()>(
            Method::DELETE,
            &format!("/v1/sessions/{id}/artifacts/{artifact_id}"),
            None,
        )
        .await
    }

    pub async fn cleanup_artifacts(
        &self,
        id: &SessionId,
    ) -> Result<ArtifactCleanupReport, ClientError> {
        self.send_json(
            Method::POST,
            &format!("/v1/sessions/{id}/artifacts/cleanup"),
            &serde_json::json!({}),
        )
        .await
    }

    /// Open the session SSE stream after `after_seq`. The stream yields every
    /// replayed and live event, then ends on EOF/error. A server-side resync
    /// signal becomes a synthetic `ResyncRequired` event (seq 0) so the UI can
    /// refetch the snapshot and resubscribe.
    pub async fn open_events(
        &self,
        id: &SessionId,
        after_seq: u64,
    ) -> Result<EventStream, ClientError> {
        let url = format!(
            "{}?after_seq={}",
            self.url(&format!("/v1/sessions/{id}/events")),
            after_seq
        );
        let mut rb = self.http.get(url).header("accept", "text/event-stream");
        if let Some(t) = &self.token {
            rb = rb.bearer_auth(t);
        }
        let resp = rb
            .send()
            .await
            .map_err(|e| ClientError::Transport(e.to_string()))?;
        if !resp.status().is_success() {
            let _ = Self::check(resp).await?;
            return Err(ClientError::Stream(
                "unexpected non-success SSE response".into(),
            ));
        }
        let session_id = id.clone();
        let byte_stream = resp.bytes_stream();
        let state = (
            byte_stream,
            SseBuffer::default(),
            VecDeque::<Result<AgentEvent, ClientError>>::new(),
            session_id,
            false,
        );
        let stream = futures::stream::unfold(
            state,
            |(mut bytes, mut decoder, mut queue, sid, mut done)| async move {
                loop {
                    if let Some(ev) = queue.pop_front() {
                        return Some((ev, (bytes, decoder, queue, sid, done)));
                    }
                    if done {
                        return None;
                    }
                    match bytes.next().await {
                        Some(Ok(chunk)) => {
                            for frame in decoder.push(&chunk) {
                                if let Some(ev) = frame_to_event(frame, &sid) {
                                    queue.push_back(ev);
                                }
                            }
                        }
                        Some(Err(e)) => {
                            queue.push_back(Err(ClientError::Stream(e.to_string())));
                            done = true;
                        }
                        None => {
                            for frame in decoder.finish() {
                                if let Some(ev) = frame_to_event(frame, &sid) {
                                    queue.push_back(ev);
                                }
                            }
                            done = true;
                        }
                    }
                }
            },
        );
        Ok(Box::pin(stream))
    }
}

fn percent_encode_query(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write;
            let _ = write!(&mut out, "%{b:02X}");
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Minimal SSE decoding
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct SseFrame {
    pub event: Option<String>,
    pub data: String,
}

#[derive(Default)]
struct SseBuffer {
    buf: Vec<u8>,
}

impl SseBuffer {
    fn push(&mut self, chunk: &[u8]) -> Vec<SseFrame> {
        self.buf.extend_from_slice(chunk);
        let mut frames = Vec::new();
        loop {
            let mut boundary = None;
            let mut i = 0;
            while i < self.buf.len() {
                if self.buf[i] == b'\n' {
                    if i + 1 < self.buf.len() && self.buf[i + 1] == b'\n' {
                        boundary = Some((i, i + 2));
                        break;
                    }
                    if i + 2 < self.buf.len()
                        && self.buf[i + 1] == b'\r'
                        && self.buf[i + 2] == b'\n'
                    {
                        boundary = Some((i, i + 3));
                        break;
                    }
                }
                i += 1;
            }
            let Some((end, next)) = boundary else { break };
            let raw = String::from_utf8_lossy(&self.buf[..end]).into_owned();
            self.buf.drain(..next);
            if let Some(frame) = parse_frame(&raw) {
                frames.push(frame);
            }
        }
        frames
    }

    fn finish(&mut self) -> Vec<SseFrame> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let raw = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
        parse_frame(&raw).into_iter().collect()
    }
}

fn parse_frame(raw: &str) -> Option<SseFrame> {
    let mut event = None;
    let mut data: Vec<&str> = Vec::new();
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() || line.starts_with(':') {
            continue;
        }
        let (field, value) = match line.split_once(':') {
            Some((f, v)) => (f, v.strip_prefix(' ').unwrap_or(v)),
            None => (line, ""),
        };
        match field {
            "event" => event = Some(value.to_string()),
            "data" => data.push(value),
            _ => {}
        }
    }
    if data.is_empty() && event.is_none() {
        return None;
    }
    Some(SseFrame {
        event,
        data: data.join("\n"),
    })
}

fn frame_to_event(frame: SseFrame, sid: &SessionId) -> Option<Result<AgentEvent, ClientError>> {
    let event = frame.event.as_deref().unwrap_or("agent");
    match event {
        "agent" | "message" => {
            if frame.data.trim().is_empty() {
                return None;
            }
            match serde_json::from_str::<AgentEvent>(&frame.data) {
                Ok(ev) => Some(Ok(ev)),
                Err(e) => Some(Err(ClientError::Decode(format!("agent event: {e}")))), // skip malformed frames
            }
        }
        "resync" => {
            let oldest = serde_json::from_str::<serde_json::Value>(&frame.data)
                .ok()
                .and_then(|v| v.get("oldest_seq").and_then(|o| o.as_u64()))
                .unwrap_or(0);
            Some(Ok(AgentEvent {
                seq: 0,
                session_id: sid.clone(),
                turn_id: None,
                timestamp: now_ms(),
                payload: EventPayload::ResyncRequired { oldest_seq: oldest },
            }))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_decoder_parses_agent_and_resync_frames() {
        let ev = AgentEvent {
            seq: 5,
            session_id: SessionId::parse("sess_x").unwrap(),
            turn_id: None,
            timestamp: 1,
            payload: EventPayload::Notice {
                level: NoticeLevel::Info,
                message: "hi".into(),
            },
        };
        let data = serde_json::to_string(&ev).unwrap();
        let wire = format!(
            "event: agent\nid: 5\ndata: {data}\n\nevent: resync\ndata: {{\"oldest_seq\":12}}\n\n: ping\n\n"
        );
        let mut b = SseBuffer::default();
        let frames = b.push(wire.as_bytes());
        assert_eq!(frames.len(), 2);
        let sid = SessionId::parse("sess_x").unwrap();
        let got = frame_to_event(frames[0].clone(), &sid).unwrap().unwrap();
        assert_eq!(got, ev);
        let got = frame_to_event(frames[1].clone(), &sid).unwrap().unwrap();
        assert!(matches!(
            got.payload,
            EventPayload::ResyncRequired { oldest_seq: 12 }
        ));
    }
}
