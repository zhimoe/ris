use async_trait::async_trait;
use ris_wire::*;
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
    async fn search_sessions(&self, query: &str) -> Result<Vec<SessionSummary>, String> {
        let q = query.trim().to_ascii_lowercase();
        let all = self.list_sessions().await?;
        if q.is_empty() {
            return Ok(all);
        }
        Ok(all
            .into_iter()
            .filter(|s| {
                s.title.to_ascii_lowercase().contains(&q)
                    || s.preview.to_ascii_lowercase().contains(&q)
                    || s.id.as_str().to_ascii_lowercase().contains(&q)
            })
            .collect())
    }
    async fn complete_mention(
        &self,
        _id: &SessionId,
        _prefix: &str,
    ) -> Result<Vec<String>, String> {
        Ok(Vec::new())
    }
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
    async fn set_effort(
        &self,
        _id: &SessionId,
        _effort: Option<String>,
    ) -> Result<Option<String>, String> {
        Err("Per-session effort is not supported by this host.".into())
    }
    async fn rename_session(&self, _id: &SessionId, _title: &str) -> Result<(), String> {
        Err("Session rename is not supported by this host.".into())
    }
    async fn session_changes(&self, _id: &SessionId) -> Result<Vec<FileChangeSummary>, String> {
        Err("Session changes are not supported by this host.".into())
    }
    async fn rewind_preview(
        &self,
        _id: &SessionId,
        _entry_id: &EntryId,
    ) -> Result<RewindPreviewResponse, String> {
        Err("Rewind preview is not supported by this host.".into())
    }
    async fn start_goal(&self, _id: &SessionId, _spec: GoalSpec) -> Result<GoalState, String> {
        Err("/goal is not supported by this host.".into())
    }
    async fn goal_status(&self, _id: &SessionId) -> Result<Option<GoalState>, String> {
        Ok(None)
    }
    async fn stop_goal(&self, _id: &SessionId) -> Result<Option<GoalState>, String> {
        Ok(None)
    }
    async fn run_shell_escape(&self, _id: &SessionId, _command: &str) -> Result<String, String> {
        Err("Local `!cmd` shell escape is only available in local sessions.".into())
    }
    async fn inspect_info(
        &self,
        _id: &SessionId,
        topic: &str,
        _arg: &str,
    ) -> Result<(String, Vec<String>), String> {
        Err(format!("`/{topic}` is not supported by this host."))
    }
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
    SetEffort {
        session_id: SessionId,
        effort: Option<String>,
    },
    RenameSession {
        session_id: SessionId,
        title: String,
    },
    SessionChanges {
        session_id: SessionId,
    },
    RewindPreview {
        session_id: SessionId,
        entry_id: EntryId,
    },
    StartGoal {
        session_id: SessionId,
        spec: GoalSpec,
    },
    GoalStatus {
        session_id: SessionId,
    },
    StopGoal {
        session_id: SessionId,
    },
    ShellEscape {
        session_id: SessionId,
        command: String,
    },
    InspectInfo {
        session_id: SessionId,
        topic: String,
        arg: String,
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
    PromoteQueued {
        session_id: SessionId,
        queue_id: String,
        text: String,
    },
    LoadSnapshot {
        session_id: SessionId,
        switch: bool,
    },
    CreateSession,
    ListSessions,
    SearchSessions {
        query: String,
    },
    CompleteMention {
        session_id: SessionId,
        at_pos: usize,
        cursor: usize,
        prefix: String,
    },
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
    SearchSessions {
        query: String,
        results: Result<Vec<SessionSummary>, String>,
    },
    MentionCompletions {
        at_pos: usize,
        cursor: usize,
        prefix: String,
        candidates: Vec<String>,
    },
    Models(Result<ModelsResponse, String>),
    InfoModal {
        title: String,
        lines: Vec<String>,
    },
    GoalState(Result<Option<GoalState>, String>),
    /// A unit result; the optional label is used in error toasts.
    Unit(Option<String>, Result<(), String>),
}
