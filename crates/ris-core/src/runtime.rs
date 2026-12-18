//! The Agent runtime: one actor per session, single submission decision point,
//! event-log fan-out, rewind/fork and all public command APIs.

use crate::config::{ConfigError, RuntimeConfig};
use crate::context::build_messages;
use crate::hooks::HookEngine;
use crate::policy::PolicyEngine;
use crate::prompt::git_branch;
use crate::shared::*;
use crate::tools::ToolRegistry;
use crate::tools::mcp::McpToolAdapter;
use crate::turn::{TurnReport, run_turn};
use ris_mcp::McpManager;
use ris_protocol::*;
use ris_provider::{ModelProvider, ProviderRegistry};
use ris_sandbox::{SandboxPolicy, create_sandbox};
use ris_skills::{SkillRegistry, discover_instructions};
use ris_store::{DynStore, JsonlStore, active_path, sha256_hex};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, thiserror::Error)]
pub enum RuntimeError {
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("store error: {0}")]
    Store(#[from] ris_store::StoreError),
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("session is busy: {0}")]
    Busy(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("rewind conflict; the following files changed since the agent wrote them: {0}")]
    Conflict(String),
    #[error("internal error: {0}")]
    Internal(String),
}

pub struct RuntimeInner {
    pub config: RuntimeConfig,
    pub providers: ProviderRegistry,
    pub tools: ToolRegistry,
    pub store: DynStore,
    pub mcp: Arc<McpManager>,
    pub audit: Arc<crate::audit::AuditLog>,
    pub startup_warnings: Vec<String>,
}

pub struct SessionHandle {
    pub id: SessionId,
    pub hub: Arc<EventHub>,
    pub workspace: PathBuf,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<ActorCommand>,
}

enum ActorCommand {
    Submit {
        req: SubmitRequest,
        reply: oneshot::Sender<SubmitOutcome>,
    },
    Cancel {
        reply: oneshot::Sender<()>,
    },
    Approve {
        request_id: RequestId,
        choice: ApprovalChoice,
        reply: oneshot::Sender<()>,
    },
    AnswerQuestion {
        request_id: RequestId,
        answer: String,
        reply: oneshot::Sender<()>,
    },
    SetMode {
        mode: PermissionMode,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    SetModel {
        provider: String,
        model: String,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Compact {
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    Rewind {
        entry_id: EntryId,
        reply: oneshot::Sender<Result<SessionSnapshot, RuntimeError>>,
    },
    RemoveQueued {
        queue_id: String,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    GetSnapshot {
        reply: oneshot::Sender<SessionSnapshot>,
    },
    GetForkData {
        reply: oneshot::Sender<ForkData>,
    },
    Shutdown {
        reply: oneshot::Sender<()>,
    },
}

pub struct ForkData {
    pub meta: SessionMeta,
    pub entries: Vec<SessionEntry>,
}

struct ActiveTurn {
    turn_id: TurnId,
    cancel: CancellationToken,
    steering: Arc<StdMutex<VecDeque<QueuedInput>>>,
    approvals: Arc<ApprovalBroker>,
    questions: Arc<QuestionBroker>,
    task: JoinHandle<TurnReport>,
    cancelling: bool,
}

impl SessionHandle {
    async fn request<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> ActorCommand,
    ) -> Result<T, RuntimeError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(make(tx))
            .map_err(|_| RuntimeError::Internal("session actor is not running".into()))?;
        rx.await
            .map_err(|_| RuntimeError::Internal("session actor dropped the reply".into()))
    }

    pub async fn snapshot(&self) -> Result<SessionSnapshot, RuntimeError> {
        self.request(|reply| ActorCommand::GetSnapshot { reply })
            .await
    }

    pub async fn submit(&self, req: SubmitRequest) -> Result<SubmitOutcome, RuntimeError> {
        self.request(|reply| ActorCommand::Submit { req, reply })
            .await
    }

    pub async fn cancel(&self) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::Cancel { reply }).await
    }

    pub async fn approve(
        &self,
        request_id: RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::Approve {
            request_id,
            choice,
            reply,
        })
        .await
    }

    pub async fn answer_question(
        &self,
        request_id: RequestId,
        answer: String,
    ) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::AnswerQuestion {
            request_id,
            answer,
            reply,
        })
        .await
    }

    pub async fn set_mode(&self, mode: PermissionMode) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::SetMode { mode, reply })
            .await?
    }

    pub async fn set_model(&self, provider: String, model: String) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::SetModel {
            provider,
            model,
            reply,
        })
        .await?
    }

    pub async fn compact(&self) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::Compact { reply })
            .await?
    }

    pub async fn rewind(&self, entry_id: EntryId) -> Result<SessionSnapshot, RuntimeError> {
        self.request(|reply| ActorCommand::Rewind { entry_id, reply })
            .await?
    }

    pub async fn remove_queued(&self, queue_id: String) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::RemoveQueued { queue_id, reply })
            .await?
    }

    async fn fork_data(&self) -> Result<ForkData, RuntimeError> {
        self.request(|reply| ActorCommand::GetForkData { reply })
            .await
    }

    async fn shutdown(&self) {
        let _ = self.request(|reply| ActorCommand::Shutdown { reply }).await;
    }
}

pub struct AgentRuntime {
    pub(crate) inner: Arc<RuntimeInner>,
    sessions: StdMutex<HashMap<SessionId, Arc<SessionHandle>>>,
}

impl AgentRuntime {
    pub async fn new(config: RuntimeConfig) -> Result<Arc<Self>, RuntimeError> {
        Self::new_with_providers(config, Vec::new()).await
    }

    /// Build a runtime and register/replace providers by id (used for custom
    /// providers and deterministic tests).
    pub async fn new_with_providers(
        config: RuntimeConfig,
        extra_providers: Vec<Arc<dyn ModelProvider>>,
    ) -> Result<Arc<Self>, RuntimeError> {
        std::fs::create_dir_all(&config.paths.data_dir)
            .map_err(|e| RuntimeError::Internal(format!("cannot create data dir: {e}")))?;
        let mut providers = config.build_providers()?;
        for p in extra_providers {
            providers.register(p);
        }
        config.resolve_model(&providers, &config.model.provider, &config.model.name)?;
        let store: DynStore = Arc::new(JsonlStore::new(config.paths.data_dir.clone()));
        let audit = crate::audit::AuditLog::open(&config.paths.data_dir);

        let mcp = Arc::new(McpManager::new());
        let startup_warnings = mcp.connect_all(&config.mcp_servers).await;
        let mut tools = ToolRegistry::with_builtins();
        for t in mcp.tools() {
            tools.register(Arc::new(McpToolAdapter {
                registered: t,
                manager: mcp.clone(),
            }));
        }
        let inner = Arc::new(RuntimeInner {
            providers,
            tools,
            store,
            mcp,
            audit,
            config,
            startup_warnings,
        });
        Ok(Arc::new(Self {
            inner,
            sessions: StdMutex::new(HashMap::new()),
        }))
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.inner.config
    }

    pub fn startup_warnings(&self) -> &[String] {
        &self.inner.startup_warnings
    }

    pub fn model_catalog(&self) -> Vec<ProviderModels> {
        self.inner.providers.catalog()
    }

    pub fn mcp(&self) -> &Arc<McpManager> {
        &self.inner.mcp
    }

    pub async fn create_session(
        &self,
        req: CreateSessionRequest,
    ) -> Result<SessionSnapshot, RuntimeError> {
        let root = self
            .inner
            .config
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| self.inner.config.workspace.clone());
        let cwd = match &req.cwd {
            Some(c) => {
                let p = Path::new(c);
                let candidate = if p.is_absolute() {
                    p.to_path_buf()
                } else {
                    root.join(p)
                };
                let canon = candidate.canonicalize().map_err(|e| {
                    RuntimeError::InvalidInput(format!("cwd `{c}` is not accessible: {e}"))
                })?;
                if !canon.is_dir() {
                    return Err(RuntimeError::InvalidInput(format!(
                        "cwd `{c}` is not a directory"
                    )));
                }
                if !canon.starts_with(&root) {
                    return Err(RuntimeError::InvalidInput(format!(
                        "cwd `{c}` is outside the configured workspace root `{}`",
                        root.display()
                    )));
                }
                canon
            }
            None => root,
        };
        let provider = req
            .provider
            .clone()
            .unwrap_or_else(|| self.inner.config.model.provider.clone());
        let model = match req.model.clone() {
            Some(m) => m,
            None => {
                if provider == self.inner.config.model.provider {
                    self.inner.config.model.name.clone()
                } else {
                    self.inner
                        .config
                        .providers
                        .get(&provider)
                        .and_then(|p| p.models.first().map(|m| m.id.clone()))
                        .ok_or_else(|| ConfigError::ProviderUnavailable {
                            provider: provider.clone(),
                            hint: "no models configured".into(),
                        })?
                }
            }
        };
        self.inner
            .config
            .resolve_model(&self.inner.providers, &provider, &model)?;
        let mode = req.mode.unwrap_or(self.inner.config.permissions.mode);
        let now = now_ms();
        let meta = SessionMeta {
            id: SessionId::new(),
            title: req.title.unwrap_or_default(),
            cwd: cwd.to_string_lossy().to_string(),
            created_at: now,
            updated_at: now,
            parent: None,
            provider,
            model,
            mode,
            leaf: None,
            todos: Vec::new(),
            usage: Usage::default(),
            cost_usd: 0.0,
        };
        {
            let count = self.sessions.lock().unwrap().len();
            if count >= self.inner.config.server.max_sessions {
                return Err(RuntimeError::Busy(format!(
                    "session limit reached ({}); delete or close sessions first",
                    self.inner.config.server.max_sessions
                )));
            }
        }
        self.inner.store.create(meta.clone()).await?;
        let hub = Arc::new(EventHub::new());
        let handle = spawn_actor(self.inner.clone(), meta, Vec::new(), hub).await?;
        let snapshot = handle.snapshot().await?;
        self.sessions
            .lock()
            .unwrap()
            .insert(handle.id.clone(), handle);
        Ok(snapshot)
    }

    pub async fn load_session(&self, id: &SessionId) -> Result<Arc<SessionHandle>, RuntimeError> {
        if let Some(h) = self.sessions.lock().unwrap().get(id) {
            return Ok(h.clone());
        }
        let loaded = self.inner.store.load(id).await?;
        let hub = Arc::new(EventHub::new());
        let handle = spawn_actor(self.inner.clone(), loaded.meta, loaded.entries, hub).await?;
        let mut map = self.sessions.lock().unwrap();
        if let Some(existing) = map.get(id) {
            return Ok(existing.clone());
        }
        map.insert(id.clone(), handle.clone());
        Ok(handle)
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, RuntimeError> {
        // Prefer live metadata for loaded sessions; fall back to disk.
        let mut summaries = self.inner.store.list().await?;
        let handles: HashMap<SessionId, Arc<SessionHandle>> = {
            let map = self.sessions.lock().unwrap();
            summaries
                .iter()
                .filter_map(|s| map.get(&s.id).map(|h| (s.id.clone(), h.clone())))
                .collect()
        };
        for s in summaries.iter_mut() {
            if let Some(h) = handles.get(&s.id)
                && let Ok(snap) = h.snapshot().await
            {
                s.title = if snap.meta.title.trim().is_empty() {
                    s.title.clone()
                } else {
                    snap.meta.title.clone()
                };
                s.model = snap.meta.model.clone();
                s.provider = snap.meta.provider.clone();
                s.mode = snap.meta.mode;
                s.updated_at = snap.meta.updated_at;
                s.item_count = snap.items.len() as u32;
            }
        }
        summaries.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.0.cmp(&b.id.0))
        });
        Ok(summaries)
    }

    pub async fn snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, RuntimeError> {
        let h = self.load_session(id).await?;
        h.snapshot().await
    }

    pub async fn delete_session(&self, id: &SessionId) -> Result<(), RuntimeError> {
        let handle = self.sessions.lock().unwrap().remove(id);
        if let Some(h) = handle {
            h.shutdown().await;
        }
        self.inner.store.delete(id).await?;
        Ok(())
    }

    pub async fn fork_session(&self, id: &SessionId) -> Result<SessionSnapshot, RuntimeError> {
        let handle = self.load_session(id).await?;
        let data = handle.fork_data().await?;
        let mut meta = data.meta;
        let new_id = SessionId::new();
        meta.id = new_id.clone();
        meta.parent = Some(id.clone());
        meta.title = if meta.title.trim().is_empty() {
            "Fork".to_string()
        } else {
            format!("{} (fork)", meta.title)
        };
        let now = now_ms();
        meta.created_at = now;
        meta.updated_at = now;
        meta.leaf = data.entries.last().map(|e| e.id.clone());

        // Persist copied active path into a new session.
        let mut writing = meta.clone();
        writing.leaf = None;
        self.inner.store.create(writing.clone()).await?;
        for e in &data.entries {
            writing.leaf = Some(e.id.clone());
            writing.updated_at = now_ms();
            self.inner
                .store
                .append_entry(&new_id, e.clone(), &writing)
                .await?;
        }
        self.inner.store.update_meta(&meta).await?;
        let hub = Arc::new(EventHub::new());
        let new_handle = spawn_actor(self.inner.clone(), meta, data.entries, hub).await?;
        let snapshot = new_handle.snapshot().await?;
        self.sessions.lock().unwrap().insert(new_id, new_handle);
        Ok(snapshot)
    }

    pub async fn submit(
        &self,
        id: &SessionId,
        req: SubmitRequest,
    ) -> Result<SubmitOutcome, RuntimeError> {
        self.load_session(id).await?.submit(req).await
    }

    pub async fn cancel(&self, id: &SessionId) -> Result<(), RuntimeError> {
        self.load_session(id).await?.cancel().await
    }

    pub async fn approve(
        &self,
        id: &SessionId,
        request_id: RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), RuntimeError> {
        self.load_session(id)
            .await?
            .approve(request_id, choice)
            .await
    }

    pub async fn answer_question(
        &self,
        id: &SessionId,
        request_id: RequestId,
        answer: String,
    ) -> Result<(), RuntimeError> {
        self.load_session(id)
            .await?
            .answer_question(request_id, answer)
            .await
    }

    pub async fn set_mode(&self, id: &SessionId, mode: PermissionMode) -> Result<(), RuntimeError> {
        self.load_session(id).await?.set_mode(mode).await
    }

    pub async fn set_model(
        &self,
        id: &SessionId,
        provider: &str,
        model: &str,
    ) -> Result<(), RuntimeError> {
        self.load_session(id)
            .await?
            .set_model(provider.to_string(), model.to_string())
            .await
    }

    pub async fn compact(&self, id: &SessionId) -> Result<(), RuntimeError> {
        self.load_session(id).await?.compact().await
    }

    pub async fn rewind(
        &self,
        id: &SessionId,
        entry_id: EntryId,
    ) -> Result<SessionSnapshot, RuntimeError> {
        self.load_session(id).await?.rewind(entry_id).await
    }

    pub async fn remove_queued(&self, id: &SessionId, queue_id: &str) -> Result<(), RuntimeError> {
        self.load_session(id)
            .await?
            .remove_queued(queue_id.to_string())
            .await
    }

    pub async fn subscribe(
        &self,
        id: &SessionId,
        after_seq: Option<u64>,
    ) -> Result<EventSubscription, RuntimeError> {
        let h = self.load_session(id).await?;
        Ok(h.hub.subscribe(after_seq))
    }

    pub async fn shutdown(&self) {
        let handles: Vec<Arc<SessionHandle>> = self
            .sessions
            .lock()
            .unwrap()
            .drain()
            .map(|(_, h)| h)
            .collect();
        for h in handles {
            h.shutdown().await;
        }
        self.inner.mcp.close_all().await;
    }
}

/// Spawn the session actor for `meta` + `entries`.
async fn spawn_actor(
    inner: Arc<RuntimeInner>,
    mut meta: SessionMeta,
    mut entries: Vec<SessionEntry>,
    hub: Arc<EventHub>,
) -> Result<Arc<SessionHandle>, RuntimeError> {
    let workspace = PathBuf::from(&meta.cwd);
    // Repair a missing/dangling leaf cursor.
    let mut repaired = false;
    if meta.leaf.is_none() && !entries.is_empty() {
        meta.leaf = entries.last().map(|e| e.id.clone());
        repaired = true;
    } else if let Some(leaf) = &meta.leaf
        && !entries.iter().any(|e| &e.id == leaf)
    {
        meta.leaf = entries.last().map(|e| e.id.clone());
        repaired = true;
    }
    if repaired {
        let _ = inner.store.update_meta(&meta).await;
    }

    let home = crate::config::home_dir();
    let skills = Arc::new(SkillRegistry::discover(
        &workspace,
        home.as_deref(),
        &inner.config.skills_extra_dirs,
    ));
    let instructions = discover_instructions(&workspace, &workspace);
    let policy = PolicyEngine::new(
        meta.mode,
        &inner.config.permissions.allow,
        &inner.config.permissions.deny,
        &workspace,
    );
    let sandbox = create_sandbox(SandboxPolicy {
        mode: inner.config.sandbox.mode,
        network: inner.config.sandbox.network,
        workspace: workspace.clone(),
        extra_writable: inner.config.sandbox.extra_writable.clone(),
    });
    let hooks = HookEngine::new(inner.config.hooks.clone(), &workspace);
    let branch = git_branch(&workspace);

    let path = active_path(&entries, meta.leaf.as_ref());
    let items: Vec<Item> = path.iter().filter_map(|e| e.as_item()).collect();
    let messages = build_messages(&path);
    let est = ris_protocol::estimate_tokens_messages(&[], &messages);
    let window = inner
        .providers
        .model_info(&meta.provider, &meta.model)
        .map(|m| m.context_window)
        .or_else(|| {
            inner
                .config
                .resolve_model(&inner.providers, &meta.provider, &meta.model)
                .ok()
                .map(|m| m.context_window)
        })
        .unwrap_or(128_000);
    let context = ContextUsage {
        used_tokens: est,
        context_window: window,
        estimated: true,
        cost_usd: meta.cost_usd,
        ..Default::default()
    };

    let state = LiveState {
        meta: meta.clone(),
        entries: std::mem::take(&mut entries),
        items,
        queue: QueueState::default(),
        pending_approvals: Vec::new(),
        pending_questions: Vec::new(),
        running: false,
        context,
        reported_context_tokens: 0,
        context_from_provider: false,
        grants: Default::default(),
    };
    let shared = Arc::new(SharedSession {
        inner,
        hub: hub.clone(),
        state: StdMutex::new(state),
        persist: tokio::sync::Mutex::new(()),
        skills,
        instructions,
        policy,
        sandbox,
        hooks,
        git_branch: branch,
        auto_deny_approvals: false,
    });
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(actor_loop(shared, rx));
    Ok(Arc::new(SessionHandle {
        id: meta.id,
        hub,
        workspace,
        cmd_tx: tx,
    }))
}

fn start_turn(
    shared: &Arc<SharedSession>,
    text: String,
    images: Vec<InputImage>,
    trigger: &str,
) -> ActiveTurn {
    let turn_id = TurnId::new();
    let cancel = CancellationToken::new();
    let control = TurnControl::new(shared.clone(), turn_id.clone(), cancel.clone(), 0);
    let steering = control.steering.clone();
    let approvals = control.approvals.clone();
    let questions = control.questions.clone();
    shared.state.lock().unwrap().running = true;
    shared.emit(
        Some(turn_id.clone()),
        EventPayload::TurnStarted {
            trigger: trigger.to_string(),
        },
    );
    let shared2 = shared.clone();
    let task = tokio::spawn(async move { run_turn(shared2, control, text, images).await });
    ActiveTurn {
        turn_id,
        cancel,
        steering,
        approvals,
        questions,
        task,
        cancelling: false,
    }
}

async fn actor_loop(
    shared: Arc<SharedSession>,
    mut rx: tokio::sync::mpsc::UnboundedReceiver<ActorCommand>,
) {
    let mut active: Option<ActiveTurn> = None;
    loop {
        if active.is_some() {
            enum Outcome {
                Cmd(Option<ActorCommand>),
                Finished(Result<TurnReport, tokio::task::JoinError>),
            }
            let outcome = {
                let at = active.as_mut().unwrap();
                tokio::select! {
                    biased;
                    cmd = rx.recv() => Outcome::Cmd(cmd),
                    res = &mut at.task => Outcome::Finished(res),
                }
            };
            match outcome {
                Outcome::Cmd(Some(cmd)) => {
                    if handle_command(&shared, cmd, &mut active).await {
                        break;
                    }
                }
                Outcome::Cmd(None) => {
                    if let Some(at) = active.take() {
                        at.cancel.cancel();
                        at.approvals.cancel_all();
                        at.questions.cancel_all();
                        at.task.abort();
                    }
                    break;
                }
                Outcome::Finished(res) => {
                    let at = active.take().unwrap();
                    let report = finish_turn(&shared, &at, res).await;
                    if report.status == TurnStatus::Completed
                        && let Some(q) = shared.pop_followup()
                    {
                        let new_at = start_turn(&shared, q.text, q.images, "followup");
                        active = Some(new_at);
                    }
                }
            }
        } else {
            match rx.recv().await {
                Some(cmd) => {
                    if handle_command(&shared, cmd, &mut active).await {
                        break;
                    }
                }
                None => break,
            }
        }
    }
}

async fn finish_turn(
    shared: &Arc<SharedSession>,
    at: &ActiveTurn,
    res: Result<TurnReport, tokio::task::JoinError>,
) -> TurnReport {
    at.approvals.cancel_all();
    at.questions.cancel_all();
    shared.demote_leftover_steering(&at.steering);
    let report = match res {
        Ok(r) => r,
        Err(e) => TurnReport::failed(format!("turn task terminated unexpectedly: {e}")),
    };
    let usage = report.usage;
    let cost = report.cost_usd;
    let updated_meta = shared
        .update_meta(|m| {
            m.usage += usage;
            m.cost_usd += cost;
        })
        .await;
    let total_cost = updated_meta.as_ref().map(|m| m.cost_usd).unwrap_or(cost);
    {
        let mut st = shared.state.lock().unwrap();
        st.running = false;
        st.context.cost_usd = total_cost;
    }
    if let Some(mut ctx) = report.context.clone() {
        ctx.cost_usd = total_cost;
        shared.state.lock().unwrap().context = ctx.clone();
        shared.emit(
            Some(at.turn_id.clone()),
            EventPayload::ContextUsage { usage: ctx },
        );
    }
    if let Err(e) = &updated_meta {
        shared.emit(
            Some(at.turn_id.clone()),
            EventPayload::Notice {
                level: NoticeLevel::Error,
                message: format!("failed to persist usage: {e}"),
            },
        );
    }
    shared.emit(
        Some(at.turn_id.clone()),
        EventPayload::TurnCompleted(TurnCompletedInfo {
            status: report.status,
            usage: report.usage,
            error: report.error.clone(),
        }),
    );
    report
}

/// Handle one command. Returns true when the actor should shut down.
async fn handle_command(
    shared: &Arc<SharedSession>,
    cmd: ActorCommand,
    active: &mut Option<ActiveTurn>,
) -> bool {
    match cmd {
        ActorCommand::Submit { req, reply } => {
            let text_ok = !req.text.trim().is_empty();
            if !text_ok && req.images.is_empty() {
                let _ = reply.send(SubmitOutcome::rejected("message is empty"));
                return false;
            }
            let text = req.text.clone();
            let images = req.images.clone();
            match active.as_mut() {
                None => {
                    let at = start_turn(shared, text, images, "user");
                    let tid = at.turn_id.clone();
                    *active = Some(at);
                    let _ = reply.send(SubmitOutcome::started(tid));
                }
                Some(at) => {
                    if at.cancelling {
                        match req.mode {
                            SubmitMode::StartOrReject => {
                                let _ = reply.send(SubmitOutcome::rejected(
                                    "the current turn is cancelling; try again shortly",
                                ));
                            }
                            _ => {
                                let q = shared.push_followup(text, images);
                                let _ = reply.send(SubmitOutcome::queued(q.id));
                            }
                        }
                    } else {
                        match req.mode {
                            SubmitMode::StartOrReject => {
                                let _ = reply.send(SubmitOutcome::rejected(
                                    "session is busy with an active turn",
                                ));
                            }
                            SubmitMode::StartOrQueue => {
                                let q = shared.push_followup(text, images);
                                let _ = reply.send(SubmitOutcome::queued(q.id));
                            }
                            SubmitMode::StartOrSteer => {
                                if !images.is_empty() {
                                    let _ = reply.send(SubmitOutcome::rejected(
                                        "steering accepts text only; queue the message with images instead",
                                    ));
                                } else {
                                    let q = shared.push_steer(&at.steering, text);
                                    let _ = reply.send(SubmitOutcome::steered(q.id));
                                }
                            }
                        }
                    }
                }
            }
        }
        ActorCommand::Cancel { reply } => {
            if let Some(at) = active.as_mut()
                && !at.cancelling
            {
                at.cancelling = true;
                at.cancel.cancel();
                at.approvals.cancel_all();
                at.questions.cancel_all();
            }
            let _ = reply.send(());
        }
        ActorCommand::Approve {
            request_id,
            choice,
            reply,
        } => {
            if let Some(at) = active.as_ref() {
                at.approvals.resolve(&request_id, choice);
            }
            let _ = reply.send(());
        }
        ActorCommand::AnswerQuestion {
            request_id,
            answer,
            reply,
        } => {
            if let Some(at) = active.as_ref() {
                at.questions.resolve(&request_id, answer);
            }
            let _ = reply.send(());
        }
        ActorCommand::SetMode { mode, reply } => {
            let res = shared.update_meta(|m| m.mode = mode).await.map(|_| {
                shared.emit(current_turn(active), EventPayload::ModeChanged { mode });
            });
            let _ = reply.send(res);
        }
        ActorCommand::SetModel {
            provider,
            model,
            reply,
        } => {
            let res: Result<(), RuntimeError> = async {
                if shared.inner.providers.get(&provider).is_none() {
                    return Err(RuntimeError::InvalidInput(format!(
                        "provider `{provider}` is not available"
                    )));
                }
                let info = shared.inner.config.resolve_model(
                    &shared.inner.providers,
                    &provider,
                    &model,
                )?;
                shared
                    .update_meta(|m| {
                        m.provider = provider.clone();
                        m.model = model.clone();
                    })
                    .await?;
                {
                    let mut st = shared.state.lock().unwrap();
                    st.context.context_window = info.context_window;
                    st.context_from_provider = false;
                    st.reported_context_tokens = 0;
                }
                shared.emit(
                    current_turn(active),
                    EventPayload::ModelChanged {
                        provider: provider.clone(),
                        model: model.clone(),
                    },
                );
                Ok(())
            }
            .await;
            let _ = reply.send(res);
        }
        ActorCommand::Compact { reply } => {
            if active.is_some() {
                let _ = reply.send(Err(RuntimeError::Busy(
                    "cannot compact while a turn is running".into(),
                )));
            } else {
                let res = match crate::compaction::compact_session(shared, None, true).await {
                    Ok(Some(_)) => Ok(()),
                    Ok(None) => Err(RuntimeError::InvalidInput("nothing to compact yet".into())),
                    Err(e) => Err(e),
                };
                let _ = reply.send(res);
            }
        }
        ActorCommand::Rewind { entry_id, reply } => {
            if active.is_some() {
                let _ = reply.send(Err(RuntimeError::Busy(
                    "cannot rewind while a turn is running".into(),
                )));
            } else {
                let res = rewind_session(shared, &entry_id).await;
                let _ = reply.send(res);
            }
        }
        ActorCommand::RemoveQueued { queue_id, reply } => {
            let steering = active.as_ref().map(|a| a.steering.clone());
            let removed = shared.remove_queued(&queue_id, steering.as_ref());
            let _ = reply.send(if removed {
                Ok(())
            } else {
                Err(RuntimeError::NotFound(format!("queue item {queue_id}")))
            });
        }
        ActorCommand::GetSnapshot { reply } => {
            let _ = reply.send(shared.snapshot());
        }
        ActorCommand::GetForkData { reply } => {
            let data = {
                let _guard = shared.persist.lock().await;
                let st = shared.state.lock().unwrap();
                let path = active_path(&st.entries, st.meta.leaf.as_ref());
                ForkData {
                    meta: st.meta.clone(),
                    entries: path.into_iter().cloned().collect(),
                }
            };
            let _ = reply.send(data);
        }
        ActorCommand::Shutdown { reply } => {
            if let Some(at) = active.take() {
                at.cancel.cancel();
                at.approvals.cancel_all();
                at.questions.cancel_all();
                at.task.abort();
            }
            let _ = reply.send(());
            return true;
        }
    }
    false
}

fn current_turn(active: &Option<ActiveTurn>) -> Option<TurnId> {
    active.as_ref().map(|a| a.turn_id.clone())
}

// ---------------------------------------------------------------------------
// Rewind
// ---------------------------------------------------------------------------

fn safe_relative_path(workspace: &Path, rel: &str) -> Option<PathBuf> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return None;
    }
    let mut out = workspace.to_path_buf();
    for c in p.components() {
        match c {
            std::path::Component::Normal(part) => out.push(part),
            std::path::Component::CurDir => {}
            _ => return None,
        }
    }
    Some(out)
}

fn atomic_restore(path: &Path, data: &[u8]) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create dir {}: {e}", parent.display()))?;
    }
    let tmp = path.with_extension(format!("ris-rewind-{}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&tmp, data).map_err(|e| format!("write temp {}: {e}", tmp.display()))?;
    #[cfg(windows)]
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {}: {e}", path.display())
    })
}

async fn rewind_session(
    shared: &Arc<SharedSession>,
    target: &EntryId,
) -> Result<SessionSnapshot, RuntimeError> {
    let _guard = shared.persist.lock().await;
    let (entries, mut meta) = {
        let st = shared.state.lock().unwrap();
        (st.entries.clone(), st.meta.clone())
    };
    let path = active_path(&entries, meta.leaf.as_ref());
    let idx = path.iter().position(|e| &e.id == target).ok_or_else(|| {
        RuntimeError::NotFound(format!("entry {target} is not on the active branch"))
    })?;
    if matches!(path[idx].kind, SessionEntryKind::Compaction { .. }) {
        return Err(RuntimeError::InvalidInput(
            "cannot rewind to a compaction marker; choose a message".into(),
        ));
    }
    let new_leaf = path[idx].parent_id.clone();

    // Fold file changes from the entries being discarded, newest first.
    // desired: hash the file should have after rewind (None = delete).
    // expected: current hash the file must have for a safe restore.
    let mut desired: HashMap<String, Option<String>> = HashMap::new();
    let mut expected: HashMap<String, Option<String>> = HashMap::new();
    for entry in path[idx..].iter().rev() {
        if let SessionEntryKind::Item { item } = &entry.kind
            && let ItemKind::ToolCall { file_changes, .. } = &item.kind
        {
            for change in file_changes.iter().rev() {
                if !desired.contains_key(&change.path) {
                    desired.insert(change.path.clone(), change.before_hash.clone());
                    expected.insert(change.path.clone(), change.after_hash.clone());
                }
            }
        }
    }

    let session_id = meta.id.clone();
    let workspace = PathBuf::from(&meta.cwd)
        .canonicalize()
        .unwrap_or_else(|_| PathBuf::from(&meta.cwd));
    // Preflight: validate paths, expected hashes, and blob availability.
    let mut conflicts: Vec<String> = Vec::new();
    type RestorePlanEntry = (PathBuf, Option<Vec<u8>>, Option<Vec<u8>>);
    let mut plan: Vec<RestorePlanEntry> = Vec::new(); // (path, new bytes, current bytes)
    for (rel, target_hash) in &desired {
        let Some(abs) = safe_relative_path(&workspace, rel) else {
            conflicts.push(format!("{rel} (invalid path)"));
            continue;
        };
        let current = if abs.exists() {
            Some(
                std::fs::read(&abs)
                    .map_err(|e| RuntimeError::Internal(format!("read {rel}: {e}")))?,
            )
        } else {
            None
        };
        let current_hash = current.as_deref().map(sha256_hex);
        let exp = expected.get(rel).cloned().flatten();
        if current_hash != exp {
            conflicts.push(format!(
                "{rel} (modified since it was written by the agent)"
            ));
            continue;
        }
        let new_bytes = match target_hash {
            Some(h) => match shared.inner.store.get_blob(&session_id, h).await? {
                Some(b) => Some(b),
                None => {
                    conflicts.push(format!("{rel} (snapshot blob {h} is missing)"));
                    continue;
                }
            },
            None => None,
        };
        plan.push((abs, new_bytes, current));
    }
    if !conflicts.is_empty() {
        return Err(RuntimeError::Conflict(conflicts.join(", ")));
    }
    // Apply with rollback on failure.
    let mut applied: Vec<(PathBuf, Option<Vec<u8>>)> = Vec::new();
    for (abs, new_bytes, current) in &plan {
        let res = match new_bytes {
            Some(bytes) => atomic_restore(abs, bytes),
            None => {
                if abs.exists() {
                    std::fs::remove_file(abs).map_err(|e| format!("remove {}: {e}", abs.display()))
                } else {
                    Ok(())
                }
            }
        };
        match res {
            Ok(()) => applied.push((abs.clone(), current.clone())),
            Err(e) => {
                // Best-effort rollback of already-applied files.
                for (p, orig) in applied.iter().rev() {
                    match orig {
                        Some(bytes) => {
                            let _ = atomic_restore(p, bytes);
                        }
                        None => {
                            let _ = std::fs::remove_file(p);
                        }
                    }
                }
                return Err(RuntimeError::Internal(format!(
                    "rewind failed while restoring {}: {e}; no changes were kept",
                    abs.display()
                )));
            }
        }
    }

    // Move the leaf and rebuild derived state.
    meta.leaf = new_leaf;
    meta.updated_at = now_ms();
    shared.inner.store.update_meta(&meta).await?;
    {
        let mut st = shared.state.lock().unwrap();
        st.meta = meta.clone();
        let (new_items, est, window) = {
            let path2 = active_path(&st.entries, st.meta.leaf.as_ref());
            let items: Vec<Item> = path2.iter().filter_map(|e| e.as_item()).collect();
            let msgs = build_messages(&path2);
            let est = ris_protocol::estimate_tokens_messages(&[], &msgs);
            (items, est, st.context.context_window)
        };
        st.items = new_items;
        st.context = ContextUsage {
            used_tokens: est,
            context_window: window,
            estimated: true,
            cost_usd: st.meta.cost_usd,
            ..Default::default()
        };
        st.reported_context_tokens = 0;
        st.context_from_provider = false;
    }
    shared.emit(None, EventPayload::ResyncRequired { oldest_seq: 0 });
    shared.emit(None, EventPayload::Notice {
        level: NoticeLevel::Info,
        message: format!("Rewound conversation and restored {} file(s). Unchanged shell side effects are not reverted.", plan.len()),
    });
    Ok(shared.snapshot())
}

#[allow(dead_code)]
fn _default_retry_base() -> Duration {
    Duration::from_millis(100)
}
