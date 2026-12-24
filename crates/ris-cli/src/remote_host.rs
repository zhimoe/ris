use async_trait::async_trait;
use futures::StreamExt;
use ris_tui::TuiHost;
use ris_wire::*;
use ris_wire::{ClientError, RisClient};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// TUI host backed by a remote Ris server (HTTP + SSE).
pub(crate) struct RemoteHost {
    client: Arc<RisClient>,
    subs: Mutex<HashMap<SessionId, CancellationToken>>,
}

impl RemoteHost {
    pub(crate) fn new(client: Arc<RisClient>) -> Self {
        Self {
            client,
            subs: Mutex::new(HashMap::new()),
        }
    }
}

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

#[async_trait]
impl TuiHost for RemoteHost {
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, String> {
        self.client.list_sessions().await.map_err(e)
    }

    async fn load_snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, String> {
        self.client.snapshot(id).await.map_err(e)
    }

    async fn create_session(&self) -> Result<SessionSnapshot, String> {
        self.client
            .create_session(&CreateSessionRequest::default())
            .await
            .map_err(e)
    }

    async fn submit(&self, id: &SessionId, req: SubmitRequest) -> Result<SubmitOutcome, String> {
        match self.client.submit(id, &req).await {
            Ok(o) => Ok(o),
            Err(ClientError::Busy(msg)) => Ok(SubmitOutcome::rejected(msg)),
            Err(e) => Err(e.to_string()),
        }
    }

    async fn cancel(&self, id: &SessionId) -> Result<(), String> {
        self.client.cancel(id).await.map_err(e)
    }

    async fn approve(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), String> {
        self.client.approve(id, request_id, choice).await.map_err(e)
    }

    async fn answer_question(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        answer: String,
    ) -> Result<(), String> {
        self.client
            .answer_question(id, request_id, &answer)
            .await
            .map_err(e)
    }

    async fn set_mode(&self, id: &SessionId, mode: PermissionMode) -> Result<(), String> {
        self.client.set_mode(id, mode).await.map_err(e)
    }

    async fn set_model(&self, id: &SessionId, provider: &str, model: &str) -> Result<(), String> {
        self.client.set_model(id, provider, model).await.map_err(e)
    }

    async fn set_effort(
        &self,
        id: &SessionId,
        effort: Option<String>,
    ) -> Result<Option<String>, String> {
        self.client
            .set_effort(id, effort.as_deref())
            .await
            .map_err(e)
    }

    async fn rename_session(&self, id: &SessionId, title: &str) -> Result<(), String> {
        self.client.rename_session(id, title).await.map_err(e)
    }

    async fn session_changes(&self, id: &SessionId) -> Result<Vec<FileChangeSummary>, String> {
        self.client.session_changes(id).await.map_err(e)
    }

    async fn rewind_preview(
        &self,
        id: &SessionId,
        entry_id: &EntryId,
    ) -> Result<RewindPreviewResponse, String> {
        self.client.rewind_preview(id, entry_id).await.map_err(e)
    }

    async fn start_goal(&self, id: &SessionId, spec: GoalSpec) -> Result<GoalState, String> {
        self.client.start_goal(id, &spec).await.map_err(e)
    }

    async fn goal_status(&self, id: &SessionId) -> Result<Option<GoalState>, String> {
        self.client.goal_status(id).await.map_err(e)
    }

    async fn stop_goal(&self, id: &SessionId) -> Result<Option<GoalState>, String> {
        self.client.stop_goal(id).await.map_err(e)
    }

    async fn compact(&self, id: &SessionId) -> Result<(), String> {
        self.client.compact(id).await.map_err(e)
    }

    async fn rewind(&self, id: &SessionId, entry_id: &EntryId) -> Result<SessionSnapshot, String> {
        self.client.rewind(id, entry_id).await.map_err(e)
    }

    async fn fork(&self, id: &SessionId) -> Result<SessionSnapshot, String> {
        self.client.fork(id).await.map_err(e)
    }

    async fn remove_queued(&self, id: &SessionId, queue_id: &str) -> Result<(), String> {
        self.client.remove_queued(id, queue_id).await.map_err(e)
    }

    async fn list_models(&self) -> Result<ModelsResponse, String> {
        self.client.models().await.map_err(e)
    }

    async fn subscribe(
        &self,
        id: &SessionId,
        after_seq: u64,
        sink: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(), String> {
        let token = CancellationToken::new();
        {
            let mut subs = self.subs.lock().await;
            if let Some(old) = subs.insert(id.clone(), token.clone()) {
                old.cancel();
            }
        }
        let client = self.client.clone();
        let sid = id.clone();
        tokio::spawn(async move {
            let mut cursor = after_seq;
            loop {
                if token.is_cancelled() {
                    return;
                }
                match client.open_events(&sid, cursor).await {
                    Ok(mut stream) => loop {
                        tokio::select! {
                            _ = token.cancelled() => return,
                            item = stream.next() => match item {
                                Some(Ok(ev)) => {
                                    if ev.seq > 0 {
                                        cursor = cursor.max(ev.seq);
                                    }
                                    if sink.send(ev).is_err() {
                                        return;
                                    }
                                }
                                Some(Err(err)) => {
                                    let _ = sink.send(notice_event(&sid, format!("Stream error: {err}; reconnecting…")));
                                    break;
                                }
                                None => break,
                            }
                        }
                    },
                    Err(err) => {
                        let _ = sink.send(notice_event(
                            &sid,
                            format!("Connection problem: {err}; reconnecting…"),
                        ));
                    }
                }
                tokio::select! {
                    _ = token.cancelled() => return,
                    _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                }
            }
        });
        Ok(())
    }
}

fn notice_event(sid: &SessionId, message: String) -> AgentEvent {
    AgentEvent {
        seq: 0,
        session_id: sid.clone(),
        turn_id: None,
        timestamp: now_ms(),
        payload: EventPayload::Notice {
            level: NoticeLevel::Warn,
            message,
        },
    }
}
