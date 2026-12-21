use async_trait::async_trait;
use ris_protocol::*;
use tokio::sync::mpsc::UnboundedSender;

pub type Prompt<'a> = dyn FnMut(&str, bool) -> Result<String, String> + 'a;

/// Everything the TUI needs from a runtime. Implemented locally over
/// `AgentRuntime` and remotely over the HTTP/SSE client.
#[async_trait]
pub trait TuiHost: Send + Sync {
    fn manages_providers(&self) -> bool {
        false
    }

    fn connect(
        &self,
        _provider: Option<String>,
        _prompt: &mut Prompt<'_>,
    ) -> Result<String, String> {
        Err("Remote providers are managed on the server. Use /model to select one.".into())
    }
    fn save_default(&self, _provider: &str, _model: &str) -> Result<(), String> {
        Err("Remote defaults are managed on the server.".into())
    }
    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, String>;
    async fn load_snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, String>;
    async fn create_session(&self) -> Result<SessionSnapshot, String>;
    async fn submit(&self, id: &SessionId, req: SubmitRequest) -> Result<SubmitOutcome, String>;
    async fn cancel(&self, id: &SessionId) -> Result<(), String>;
    async fn approve(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), String>;
    async fn answer_question(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        answer: String,
    ) -> Result<(), String>;
    async fn set_mode(&self, id: &SessionId, mode: PermissionMode) -> Result<(), String>;
    async fn set_model(&self, id: &SessionId, provider: &str, model: &str) -> Result<(), String>;
    async fn compact(&self, id: &SessionId) -> Result<(), String>;
    async fn rewind(&self, id: &SessionId, entry_id: &EntryId) -> Result<SessionSnapshot, String>;
    async fn fork(&self, id: &SessionId) -> Result<SessionSnapshot, String>;
    async fn remove_queued(&self, id: &SessionId, queue_id: &str) -> Result<(), String>;
    async fn list_models(&self) -> Result<ModelsResponse, String>;
    /// Subscribe to a session's event stream starting after `after_seq`. The
    /// host forwards replay + live events to `sink` on a background task and
    /// returns immediately. The TUI ignores events from other sessions.
    async fn subscribe(
        &self,
        id: &SessionId,
        after_seq: u64,
        sink: UnboundedSender<AgentEvent>,
    ) -> Result<(), String>;
}

#[derive(Clone, Debug)]
pub enum TuiAction {
    SaveDefault {
        provider: String,
        model: String,
    },
    Submit {
        session_id: SessionId,
        req: SubmitRequest,
    },
    Cancel {
        session_id: SessionId,
    },
    Approve {
        session_id: SessionId,
        request_id: RequestId,
        choice: ApprovalChoice,
    },
    Answer {
        session_id: SessionId,
        request_id: RequestId,
        answer: String,
    },
    SetMode {
        session_id: SessionId,
        mode: PermissionMode,
    },
    SetModel {
        session_id: SessionId,
        provider: String,
        model: String,
    },
    Compact {
        session_id: SessionId,
    },
    Rewind {
        session_id: SessionId,
        entry_id: EntryId,
    },
    Fork {
        session_id: SessionId,
    },
    RemoveQueued {
        session_id: SessionId,
        queue_id: String,
    },
    LoadSnapshot {
        session_id: SessionId,
        switch: bool,
    },
    CreateSession,
    ListSessions,
    ListModels,
    Subscribe {
        session_id: SessionId,
        after_seq: u64,
    },
}

#[derive(Debug)]
pub enum ActionResult {
    SavedDefault(Result<(), String>),
    Submit(Result<SubmitOutcome, String>),
    Snapshot {
        snapshot: Box<SessionSnapshot>,
        switch: bool,
    },
    Sessions(Result<Vec<SessionSummary>, String>),
    Models(Result<ModelsResponse, String>),
    /// A unit result; the optional label is used in error toasts.
    Unit(Option<String>, Result<(), String>),
}
