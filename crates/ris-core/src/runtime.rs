//! The Agent runtime: one actor per session, single submission decision point,
//! event-log fan-out, rewind/fork and all public command APIs.

use crate::config::{ConfigError, ModelDefaults, RuntimeConfig};
use crate::context::build_messages;
use crate::hooks::HookEngine;
use crate::mcp::McpManager;
use crate::policy::PolicyEngine;
use crate::prompt::git_branch;
use crate::provider::{ModelProvider, ProviderRegistry};
use crate::sandbox::{SandboxPolicy, create_sandbox};
use crate::shared::*;
use crate::skills::{SkillRegistry, discover_instructions};
use crate::store::{
    DynStore, IdempotencyRecord, InteractionKind, InteractionStatus, JsonlStore, SessionEntry,
    SessionEntryKind, SessionRuntimeState, active_path, reconcile_leaf, sha256_hex,
};
use crate::tools::ToolRegistry;
use crate::tools::mcp::McpToolAdapter;
use crate::turn::{TurnReport, run_turn};
use ris_wire::*;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::sync::oneshot;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, thiserror::Error)]
pub enum RuntimeError {
    #[error("configuration error: {0}")]
    Config(#[from] ConfigError),
    #[error("storage error: {0}")]
    Storage(String),
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("session is busy: {0}")]
    Busy(String),
    #[error("invalid input: {0}")]
    InvalidInput(String),
    #[error("rewind conflict; the following files changed since the agent wrote them: {0}")]
    Conflict(String),
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<crate::store::StoreError> for RuntimeError {
    fn from(e: crate::store::StoreError) -> Self {
        use crate::store::StoreError;
        match e {
            StoreError::NotFound(m) => RuntimeError::NotFound(m),
            StoreError::InvalidSessionId(m) => RuntimeError::InvalidInput(m),
            StoreError::QuotaExceeded(m) => RuntimeError::QuotaExceeded(m),
            StoreError::Io(m)
            | StoreError::Serde(m)
            | StoreError::Corrupt(m)
            | StoreError::Truncated(m)
            | StoreError::Other(m) => RuntimeError::Storage(m),
        }
    }
}

/// Optional callback invoked on every published `AgentEvent`.
pub type EventHook = Arc<dyn Fn(&AgentEvent) + Send + Sync>;

/// Default per-session artifact storage quota (100 MiB).
pub const DEFAULT_ARTIFACT_QUOTA_BYTES: u64 = 100 * 1024 * 1024;

/// Host customization options assembled by [`RuntimeBuilder`].
#[derive(Clone)]
pub struct HostOptions {
    pub tool_preset: ToolPreset,
    pub system_prompt_override: Option<String>,
    pub extra_instructions: Vec<String>,
    pub discover_local_skills: bool,
    pub discover_local_instructions: bool,
    pub enable_git_context: bool,
    pub include_workspace_env: bool,
    pub interactive_questions: bool,
    pub sandbox_override: Option<Arc<dyn crate::sandbox::Sandbox>>,
    pub event_hook: Option<EventHook>,
    pub artifact_quota_bytes: u64,
}

impl Default for HostOptions {
    fn default() -> Self {
        Self::for_preset(ToolPreset::Coding)
    }
}

impl HostOptions {
    pub fn for_preset(preset: ToolPreset) -> Self {
        let coding_like = matches!(preset, ToolPreset::Coding | ToolPreset::Office);
        let workspace_like = matches!(
            preset,
            ToolPreset::Coding | ToolPreset::Office | ToolPreset::Research
        );
        Self {
            tool_preset: preset,
            system_prompt_override: None,
            extra_instructions: Vec::new(),
            discover_local_skills: coding_like,
            discover_local_instructions: coding_like,
            enable_git_context: matches!(preset, ToolPreset::Coding),
            include_workspace_env: workspace_like,
            interactive_questions: true,
            sandbox_override: None,
            event_hook: None,
            artifact_quota_bytes: DEFAULT_ARTIFACT_QUOTA_BYTES,
        }
    }
}

/// Builder for embedding RIS as a general-purpose or domain-specific Agent
/// runtime with injected providers, storage, tool presets, custom tools,
/// instructions, sandbox, budgets, and event hooks.
pub struct RuntimeBuilder {
    config: RuntimeConfig,
    providers: Vec<Arc<dyn ModelProvider>>,
    store: Option<DynStore>,
    host: HostOptions,
    custom_tools: Vec<Arc<dyn crate::tools::Tool>>,
    connect_mcp: Option<bool>,
}

impl RuntimeBuilder {
    pub fn new(config: RuntimeConfig) -> Self {
        Self {
            config,
            providers: Vec::new(),
            store: None,
            host: HostOptions::default(),
            custom_tools: Vec::new(),
            connect_mcp: None,
        }
    }

    pub fn provider(mut self, provider: Arc<dyn ModelProvider>) -> Self {
        self.providers.push(provider);
        self
    }

    pub fn providers(mut self, providers: Vec<Arc<dyn ModelProvider>>) -> Self {
        self.providers.extend(providers);
        self
    }

    pub fn store(mut self, store: DynStore) -> Self {
        self.store = Some(store);
        self
    }

    pub fn tool_preset(mut self, preset: ToolPreset) -> Self {
        let prev_prompt = self.host.system_prompt_override.take();
        let prev_extra = std::mem::take(&mut self.host.extra_instructions);
        let prev_sandbox = self.host.sandbox_override.take();
        let prev_hook = self.host.event_hook.take();
        let prev_interactive = self.host.interactive_questions;
        self.host = HostOptions::for_preset(preset);
        self.host.system_prompt_override = prev_prompt;
        self.host.extra_instructions = prev_extra;
        self.host.sandbox_override = prev_sandbox;
        self.host.event_hook = prev_hook;
        self.host.interactive_questions = prev_interactive;
        self
    }

    pub fn interactive_questions(mut self, enabled: bool) -> Self {
        self.host.interactive_questions = enabled;
        self
    }

    pub fn tool(mut self, tool: Arc<dyn crate::tools::Tool>) -> Self {
        self.custom_tools.push(tool);
        self
    }

    pub fn tools(mut self, tools: Vec<Arc<dyn crate::tools::Tool>>) -> Self {
        self.custom_tools.extend(tools);
        self
    }

    pub fn system_prompt(mut self, prompt: impl Into<String>) -> Self {
        self.host.system_prompt_override = Some(prompt.into());
        self
    }

    pub fn extra_instruction(mut self, instruction: impl Into<String>) -> Self {
        self.host.extra_instructions.push(instruction.into());
        self
    }

    pub fn discover_local_skills(mut self, enabled: bool) -> Self {
        self.host.discover_local_skills = enabled;
        self
    }

    pub fn discover_local_instructions(mut self, enabled: bool) -> Self {
        self.host.discover_local_instructions = enabled;
        self
    }

    pub fn enable_git_context(mut self, enabled: bool) -> Self {
        self.host.enable_git_context = enabled;
        self
    }

    pub fn include_workspace_env(mut self, enabled: bool) -> Self {
        self.host.include_workspace_env = enabled;
        self
    }

    pub fn connect_mcp(mut self, enabled: bool) -> Self {
        self.connect_mcp = Some(enabled);
        self
    }

    pub fn sandbox(mut self, sandbox: Arc<dyn crate::sandbox::Sandbox>) -> Self {
        self.host.sandbox_override = Some(sandbox);
        self
    }

    pub fn max_steps(mut self, max_steps: u32) -> Self {
        self.config.agent.max_steps = max_steps;
        self
    }

    pub fn event_hook(mut self, hook: EventHook) -> Self {
        self.host.event_hook = Some(hook);
        self
    }

    pub fn artifact_quota_bytes(mut self, quota_bytes: u64) -> Self {
        self.host.artifact_quota_bytes = quota_bytes;
        self
    }

    pub async fn build(self) -> Result<Arc<AgentRuntime>, RuntimeError> {
        let store: DynStore = self
            .store
            .unwrap_or_else(|| Arc::new(JsonlStore::new(self.config.paths.data_dir.clone())));
        let connect_mcp = self.connect_mcp.unwrap_or(matches!(
            self.host.tool_preset,
            ToolPreset::Coding | ToolPreset::Office
        ));
        AgentRuntime::build_internal(
            self.config,
            self.providers,
            store,
            self.host,
            self.custom_tools,
            connect_mcp,
        )
        .await
    }
}

/// Swap provider instances and their model metadata together. Calls that
/// already hold an Arc finish on the previous connection.
pub struct LiveProviders(std::sync::RwLock<ProviderState>);

struct ProviderState {
    registry: ProviderRegistry,
    defaults: HashMap<String, ModelDefaults>,
}

impl LiveProviders {
    fn new(registry: ProviderRegistry, config: &RuntimeConfig) -> Self {
        let defaults = config
            .providers
            .iter()
            .map(|(id, p)| (id.clone(), p.into()))
            .collect();
        Self(std::sync::RwLock::new(ProviderState { registry, defaults }))
    }

    pub fn get(&self, id: &str) -> Option<Arc<dyn ModelProvider>> {
        self.0.read().unwrap().registry.get(id)
    }

    pub(crate) fn resolve_model(
        &self,
        provider: &str,
        model: &str,
    ) -> Result<ModelInfo, ConfigError> {
        let state = self.0.read().unwrap();
        RuntimeConfig::resolve_registered_model(
            &state.registry,
            provider,
            model,
            state.defaults.get(provider),
        )
    }

    fn catalog(&self) -> Vec<ProviderModels> {
        let state = self.0.read().unwrap();
        let mut catalog = state.registry.catalog();
        for p in &mut catalog {
            p.default_model = state.defaults.get(&p.id).map(|rp| rp.default_model.clone());
        }
        catalog
    }

    async fn catalog_live(&self) -> Vec<ProviderModels> {
        let (registry, defaults) = {
            let state = self.0.read().unwrap();
            let defaults: HashMap<String, String> = state
                .defaults
                .iter()
                .map(|(k, v)| (k.clone(), v.default_model.clone()))
                .collect();
            (state.registry.clone(), defaults)
        };
        let mut catalog = registry.catalog_live().await;
        for p in &mut catalog {
            p.default_model = defaults.get(&p.id).cloned();
        }
        catalog
    }

    fn default_model(&self, id: &str) -> Option<String> {
        self.0
            .read()
            .unwrap()
            .defaults
            .get(id)
            .map(|d| d.default_model.clone())
    }
}

pub struct RuntimeInner {
    pub config: RuntimeConfig,
    pub providers: LiveProviders,
    pub tools: std::sync::RwLock<ToolRegistry>,
    pub store: DynStore,
    pub mcp: Arc<McpManager>,
    pub mcp_ready_rx: tokio::sync::watch::Receiver<bool>,
    pub audit: Arc<crate::audit::AuditLog>,
    pub goals: Arc<crate::goal::GoalManager>,
    pub startup_warnings: Vec<String>,
    pub host: HostOptions,
}

impl RuntimeInner {
    pub fn mcp_ready(&self) -> bool {
        *self.mcp_ready_rx.borrow()
    }

    pub async fn wait_for_mcp(&self) {
        if self.mcp_ready() {
            return;
        }
        let mut rx = self.mcp_ready_rx.clone();
        let _ = rx.wait_for(|&ready| ready).await;
    }

    pub async fn wait_for_mcp_cancellable(&self, cancel: &CancellationToken) {
        if self.mcp_ready() {
            return;
        }
        let mut rx = self.mcp_ready_rx.clone();
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = rx.wait_for(|&ready| ready) => {}
        }
    }
}

fn register_mcp_tools(inner: &RuntimeInner) {
    let deferred_servers: HashMap<String, bool> = inner
        .config
        .mcp_servers
        .iter()
        .map(|(name, cfg)| (name.clone(), cfg.is_deferred()))
        .collect();
    let mcp_tools = inner.mcp.tools();
    let has_resources = inner.mcp.has_resources();
    let has_prompts = inner.mcp.has_prompts();
    let mut tools = inner.tools.write().unwrap();
    for t in mcp_tools {
        let adapter: Arc<dyn crate::tools::Tool> = Arc::new(McpToolAdapter {
            registered: t.clone(),
            manager: inner.mcp.clone(),
        });
        if deferred_servers.get(&t.server).copied().unwrap_or(false) {
            tools.register_deferred(t.server.clone(), adapter);
        } else {
            tools.register_eager_mcp_for_server(t.server.clone(), adapter);
        }
    }
    sync_mcp_helper_tools(&mut tools, &inner.mcp, has_resources, has_prompts);
}

fn sync_mcp_helper_tools(
    tools: &mut ToolRegistry,
    mcp: &Arc<McpManager>,
    has_resources: bool,
    has_prompts: bool,
) {
    if tools.has_deferred() {
        tools.register(Arc::new(crate::tools::misc::McpSearchToolsTool));
    } else {
        tools.remove("mcp_search_tools");
    }
    if has_resources {
        tools.register(Arc::new(crate::tools::mcp::McpListResourcesTool {
            manager: mcp.clone(),
        }));
        tools.register(Arc::new(crate::tools::mcp::McpReadResourceTool {
            manager: mcp.clone(),
        }));
    } else {
        tools.remove("mcp_list_resources");
        tools.remove("mcp_read_resource");
    }
    if has_prompts {
        tools.register(Arc::new(crate::tools::mcp::McpListPromptsTool {
            manager: mcp.clone(),
        }));
        tools.register(Arc::new(crate::tools::mcp::McpGetPromptTool {
            manager: mcp.clone(),
        }));
    } else {
        tools.remove("mcp_list_prompts");
        tools.remove("mcp_get_prompt");
    }
}

fn sync_mcp_server_tools(inner: &RuntimeInner, server: &str) {
    let is_deferred = inner
        .config
        .mcp_servers
        .iter()
        .find(|(name, _)| name == server)
        .is_some_and(|(_, cfg)| cfg.is_deferred());
    let server_tools = inner.mcp.tools_for_server(server);
    let has_resources = inner.mcp.has_resources();
    let has_prompts = inner.mcp.has_prompts();
    let mut tools = inner.tools.write().unwrap();
    tools.remove_mcp_server(server);
    for t in server_tools {
        let adapter: Arc<dyn crate::tools::Tool> = Arc::new(McpToolAdapter {
            registered: t.clone(),
            manager: inner.mcp.clone(),
        });
        if is_deferred {
            tools.register_deferred(t.server.clone(), adapter);
        } else {
            tools.register_eager_mcp_for_server(t.server.clone(), adapter);
        }
    }
    sync_mcp_helper_tools(&mut tools, &inner.mcp, has_resources, has_prompts);
}

pub struct SessionHandle {
    pub id: SessionId,
    pub hub: Arc<EventHub>,
    pub workspace: PathBuf,
    shared: Arc<SharedSession>,
    cmd_tx: tokio::sync::mpsc::UnboundedSender<ActorCommand>,
}

enum ActorCommand {
    Submit {
        req: SubmitRequest,
        reply: oneshot::Sender<Result<SubmitOutcome, RuntimeError>>,
    },
    Cancel {
        expected: Option<TurnId>,
        reply: oneshot::Sender<bool>,
    },
    Approve {
        request_id: RequestId,
        choice: ApprovalChoice,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    AnswerQuestion {
        request_id: RequestId,
        answer: String,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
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
    EditQueued {
        queue_id: String,
        text: String,
        expected_revision: Option<u64>,
        reply: oneshot::Sender<Result<QueueState, RuntimeError>>,
    },
    RemoveQueued {
        queue_id: String,
        expected_revision: Option<u64>,
        reply: oneshot::Sender<Result<(), RuntimeError>>,
    },
    ClearQueue {
        expected_revision: Option<u64>,
        reply: oneshot::Sender<Result<QueueState, RuntimeError>>,
    },
    GetRuns {
        reply: oneshot::Sender<Vec<RunRecord>>,
    },
    RetryRun {
        turn_id: TurnId,
        confirm_side_effects: bool,
        reply: oneshot::Sender<Result<SubmitOutcome, RuntimeError>>,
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
    pub fn is_idle(&self) -> bool {
        self.shared.is_idle()
    }

    pub fn last_activity_ms(&self) -> i64 {
        self.shared.last_activity_ms()
    }

    pub fn is_running(&self) -> bool {
        self.shared.state.lock().unwrap().running
    }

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
            .await?
    }

    pub async fn cancel(&self) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::Cancel {
            expected: None,
            reply,
        })
        .await
        .map(|_| ())
    }

    /// Compare and cancel inside the session actor so a newer turn is safe.
    pub async fn cancel_turn(&self, turn: TurnId) -> Result<bool, RuntimeError> {
        self.request(|reply| ActorCommand::Cancel {
            expected: Some(turn),
            reply,
        })
        .await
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
        .await?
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
        .await?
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

    pub async fn edit_queued(
        &self,
        queue_id: String,
        text: String,
        expected_revision: Option<u64>,
    ) -> Result<QueueState, RuntimeError> {
        self.request(|reply| ActorCommand::EditQueued {
            queue_id,
            text,
            expected_revision,
            reply,
        })
        .await?
    }

    pub async fn remove_queued(&self, queue_id: String) -> Result<(), RuntimeError> {
        self.remove_queued_checked(queue_id, None).await
    }

    pub async fn remove_queued_checked(
        &self,
        queue_id: String,
        expected_revision: Option<u64>,
    ) -> Result<(), RuntimeError> {
        self.request(|reply| ActorCommand::RemoveQueued {
            queue_id,
            expected_revision,
            reply,
        })
        .await?
    }

    pub async fn clear_queue(
        &self,
        expected_revision: Option<u64>,
    ) -> Result<QueueState, RuntimeError> {
        self.request(|reply| ActorCommand::ClearQueue {
            expected_revision,
            reply,
        })
        .await?
    }

    pub async fn runs(&self) -> Result<Vec<RunRecord>, RuntimeError> {
        self.request(|reply| ActorCommand::GetRuns { reply }).await
    }

    pub async fn retry_run(
        &self,
        turn_id: TurnId,
        confirm_side_effects: bool,
    ) -> Result<SubmitOutcome, RuntimeError> {
        self.request(|reply| ActorCommand::RetryRun {
            turn_id,
            confirm_side_effects,
            reply,
        })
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

struct ActiveSession {
    handle: Arc<SessionHandle>,
    _permit: OwnedSemaphorePermit,
}

pub struct AgentRuntime {
    pub(crate) inner: Arc<RuntimeInner>,
    sessions: StdMutex<HashMap<SessionId, ActiveSession>>,
    capacity: Arc<Semaphore>,
    run_slots: Arc<Semaphore>,
    max_concurrent_runs: usize,
    total_evictions: Arc<std::sync::atomic::AtomicU64>,
    shutting_down: Arc<std::sync::atomic::AtomicBool>,
    lifecycle_locks: StdMutex<HashMap<SessionId, Arc<tokio::sync::Mutex<()>>>>,
    mcp_cancel: CancellationToken,
    mcp_task: tokio::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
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
        let store: DynStore = Arc::new(JsonlStore::new(config.paths.data_dir.clone()));
        Self::new_with_store(config, extra_providers, store).await
    }

    /// Build a runtime with a caller-supplied session store (used by fault
    /// injection tests to replace a single failure point with a real disk or
    /// fault-wrapping store).
    #[doc(hidden)]
    pub async fn new_with_store(
        config: RuntimeConfig,
        extra_providers: Vec<Arc<dyn ModelProvider>>,
        store: DynStore,
    ) -> Result<Arc<Self>, RuntimeError> {
        Self::build_internal(
            config,
            extra_providers,
            store,
            HostOptions::default(),
            Vec::new(),
            true,
        )
        .await
    }

    pub(crate) async fn build_internal(
        config: RuntimeConfig,
        extra_providers: Vec<Arc<dyn ModelProvider>>,
        store: DynStore,
        host: HostOptions,
        custom_tools: Vec<Arc<dyn crate::tools::Tool>>,
        connect_mcp: bool,
    ) -> Result<Arc<Self>, RuntimeError> {
        std::fs::create_dir_all(&config.paths.data_dir)
            .map_err(|e| RuntimeError::Internal(format!("cannot create data dir: {e}")))?;
        let mut providers = config.build_providers()?;
        for p in extra_providers {
            providers.register(p);
        }
        config.resolve_model(&providers, &config.model.provider, &config.model.name)?;
        let audit = crate::audit::AuditLog::open(&config.paths.data_dir);

        let mcp = Arc::new(McpManager::new());
        let startup_warnings = config.config_warnings.clone();
        let mut tools = ToolRegistry::for_preset(host.tool_preset);
        for t in custom_tools {
            tools.register(t);
        }
        let has_enabled_mcp = connect_mcp && config.mcp_servers.iter().any(|(_, c)| c.enabled);
        let (mcp_ready_tx, mcp_ready_rx) = tokio::sync::watch::channel(!has_enabled_mcp);
        let max_sessions = config.server.max_sessions;
        let max_concurrent_runs = max_sessions.clamp(1, 16);
        let inner = Arc::new(RuntimeInner {
            providers: LiveProviders::new(providers, &config),
            tools: std::sync::RwLock::new(tools),
            store,
            mcp,
            mcp_ready_rx,
            audit,
            goals: Arc::new(crate::goal::GoalManager::new()),
            config,
            startup_warnings,
            host,
        });
        let mcp_cancel = CancellationToken::new();
        {
            let inner_weak = Arc::downgrade(&inner);
            let cancel_notif = mcp_cancel.clone();
            inner
                .mcp
                .set_list_changed_handler(Arc::new(move |server: String| {
                    if cancel_notif.is_cancelled() {
                        return;
                    }
                    let Some(inner_ref) = inner_weak.upgrade() else {
                        return;
                    };
                    // Coalesce bursty notifications and serialize refreshes per server so
                    // stale responses can never overwrite newer tool lists.
                    if !inner_ref.mcp.mark_refresh_needed(&server) {
                        return;
                    }
                    let cancel_task = cancel_notif.clone();
                    tokio::spawn(async move {
                        loop {
                            if cancel_task.is_cancelled() {
                                let _ = inner_ref.mcp.finish_refresh_pass(&server);
                                break;
                            }
                            let refreshed = tokio::select! {
                                biased;
                                _ = cancel_task.cancelled() => {
                                    let _ = inner_ref.mcp.finish_refresh_pass(&server);
                                    break;
                                }
                                r = inner_ref.mcp.refresh(&server) => r,
                            };
                            match refreshed {
                                Ok(()) => sync_mcp_server_tools(&inner_ref, &server),
                                Err(e) => {
                                    tracing::warn!(server = %server, "MCP dynamic refresh failed: {e}")
                                }
                            }
                            if !inner_ref.mcp.finish_refresh_pass(&server) {
                                break;
                            }
                        }
                    });
                }));
        }
        let mcp_task = if has_enabled_mcp {
            let inner_bg = inner.clone();
            let cancel_bg = mcp_cancel.clone();
            Some(tokio::spawn(async move {
                let servers = inner_bg.config.mcp_servers.clone();
                let completed = tokio::select! {
                    biased;
                    _ = cancel_bg.cancelled() => false,
                    _warnings = inner_bg.mcp.connect_all(&servers) => true,
                };
                if completed && !cancel_bg.is_cancelled() {
                    register_mcp_tools(&inner_bg);
                }
                let _ = mcp_ready_tx.send(true);
            }))
        } else {
            None
        };
        Ok(Arc::new(Self {
            inner,
            sessions: StdMutex::new(HashMap::new()),
            capacity: Arc::new(Semaphore::new(max_sessions)),
            run_slots: Arc::new(Semaphore::new(max_concurrent_runs)),
            max_concurrent_runs,
            total_evictions: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            shutting_down: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            lifecycle_locks: StdMutex::new(HashMap::new()),
            mcp_cancel,
            mcp_task: tokio::sync::Mutex::new(mcp_task),
        }))
    }

    pub fn is_ready(&self) -> bool {
        !self
            .shutting_down
            .load(std::sync::atomic::Ordering::Acquire)
    }

    pub async fn diagnostics(&self) -> RuntimeDiagnostics {
        let (resident_actors, running_turns) = {
            let map = self.sessions.lock().unwrap();
            let running = map.values().filter(|a| a.handle.is_running()).count();
            (map.len(), running)
        };
        let total_persisted_sessions = self
            .inner
            .store
            .list()
            .await
            .map(|v| v.len())
            .unwrap_or(resident_actors);
        RuntimeDiagnostics {
            resident_actors,
            max_resident_actors: self.inner.config.server.max_sessions,
            running_turns,
            max_concurrent_runs: self.max_concurrent_runs,
            total_persisted_sessions,
            total_evictions: self
                .total_evictions
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    fn lifecycle_lock(&self, id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.lifecycle_locks.lock().unwrap();
        map.entry(id.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn active_handle(&self, id: &SessionId) -> Option<Arc<SessionHandle>> {
        let h = self
            .sessions
            .lock()
            .unwrap()
            .get(id)
            .map(|entry| entry.handle.clone());
        if let Some(ref handle) = h {
            handle.shared.touch_activity();
        }
        h
    }

    /// Reserve a resident actor slot, evicting the least-recently-active idle
    /// actor when at capacity. Active, waiting, or queued sessions are never
    /// evicted.
    async fn try_reserve_or_evict(&self) -> Result<OwnedSemaphorePermit, RuntimeError> {
        if let Ok(permit) = self.capacity.clone().try_acquire_owned() {
            return Ok(permit);
        }
        let victim_id = {
            let map = self.sessions.lock().unwrap();
            map.iter()
                .filter(|(_, active)| active.handle.is_idle())
                .min_by_key(|(_, active)| active.handle.last_activity_ms())
                .map(|(id, _)| id.clone())
        };
        if let Some(vid) = victim_id {
            let lock = self.lifecycle_lock(&vid);
            let _guard = lock.lock().await;
            let removed = {
                let mut map = self.sessions.lock().unwrap();
                if map.get(&vid).is_some_and(|a| a.handle.is_idle()) {
                    map.remove(&vid)
                } else {
                    None
                }
            };
            if let Some(active) = removed {
                active.handle.shutdown().await;
                self.total_evictions
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                return Ok(active._permit);
            }
        }
        self.capacity.clone().try_acquire_owned().map_err(|_| {
            RuntimeError::Busy(format!(
                "session limit reached ({}); all resident sessions are active",
                self.inner.config.server.max_sessions
            ))
        })
    }

    pub fn config(&self) -> &RuntimeConfig {
        &self.inner.config
    }

    pub fn startup_warnings(&self) -> &[String] {
        &self.inner.startup_warnings
    }

    /// Refresh just the explicitly connected provider, leaving sessions,
    /// injected providers, permissions, hooks and MCP connections untouched.
    pub fn refresh_provider(&self, mut user: RuntimeConfig, id: &str) -> Result<(), RuntimeError> {
        let defaults = user
            .providers
            .get(id)
            .map(ModelDefaults::from)
            .ok_or_else(|| RuntimeError::InvalidInput("unknown provider".into()))?;
        user.model.provider = id.into();
        user.provider_order = vec![id.into()];
        let provider = user
            .build_providers()?
            .get(id)
            .ok_or_else(|| RuntimeError::InvalidInput("provider unavailable".into()))?;
        let mut state = self.inner.providers.0.write().unwrap();
        state.registry.register(provider);
        state.defaults.insert(id.into(), defaults);
        Ok(())
    }

    pub fn model_catalog(&self) -> Vec<ProviderModels> {
        self.inner.providers.catalog()
    }

    pub async fn model_catalog_live(&self) -> Vec<ProviderModels> {
        self.inner.providers.catalog_live().await
    }

    pub fn mcp(&self) -> &Arc<McpManager> {
        &self.inner.mcp
    }

    /// Returns `true` once background MCP startup (if any) has finished.
    pub fn mcp_ready(&self) -> bool {
        self.inner.mcp_ready()
    }

    /// Wait until background MCP startup finishes. Returns immediately when no
    /// MCP servers are enabled or startup has already completed.
    pub async fn wait_for_mcp(&self) {
        self.inner.wait_for_mcp().await;
    }

    pub async fn create_session(
        &self,
        req: CreateSessionRequest,
    ) -> Result<SessionSnapshot, RuntimeError> {
        let validated_cwd =
            ValidatedWorkspacePath::resolve(&self.inner.config.workspace, req.cwd.as_deref())?;
        let cwd = validated_cwd.as_path().to_path_buf();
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
                        .providers
                        .default_model(&provider)
                        .ok_or_else(|| ConfigError::ProviderUnavailable {
                            provider: provider.clone(),
                            hint: "no models configured".into(),
                        })?
                }
            }
        };
        self.inner.providers.resolve_model(&provider, &model)?;
        let mode = req.mode.unwrap_or(self.inner.config.permissions.mode);
        let now = now_ms();
        let default_effort = self
            .inner
            .config
            .providers
            .get(&provider)
            .and_then(|p| p.effort.clone());
        let meta = SessionMeta {
            id: SessionId::new(),
            title: req.title.unwrap_or_default(),
            cwd: cwd.to_string_lossy().to_string(),
            created_at: now,
            updated_at: now,
            parent: None,
            provider,
            model,
            effort: default_effort,
            mode,
            leaf: None,
            leaf_authoritative: true,
            todos: Vec::new(),
            usage: Usage::default(),
            cost_usd: 0.0,
        };
        let id = meta.id.clone();
        let permit = self.try_reserve_or_evict().await?;
        self.inner.store.create(meta.clone()).await?;
        let hub = Arc::new(EventHub::new());
        let handle = match spawn_actor(
            self.inner.clone(),
            validated_cwd,
            meta,
            Vec::new(),
            SessionRuntimeState::default(),
            hub,
            self.run_slots.clone(),
        )
        .await
        {
            Ok(h) => h,
            Err(e) => {
                let _ = self.inner.store.delete(&id).await;
                return Err(e);
            }
        };
        let snapshot = match handle.snapshot().await {
            Ok(s) => s,
            Err(e) => {
                handle.shutdown().await;
                let _ = self.inner.store.delete(&id).await;
                return Err(e);
            }
        };
        self.sessions.lock().unwrap().insert(
            id,
            ActiveSession {
                handle,
                _permit: permit,
            },
        );
        Ok(snapshot)
    }

    pub async fn load_session(&self, id: &SessionId) -> Result<Arc<SessionHandle>, RuntimeError> {
        if let Some(h) = self.active_handle(id) {
            return Ok(h);
        }
        let lock = self.lifecycle_lock(id);
        let _guard = lock.lock().await;
        if let Some(h) = self.active_handle(id) {
            return Ok(h);
        }
        let permit = self.try_reserve_or_evict().await?;
        let loaded = self.inner.store.load(id).await?;
        let validated_cwd =
            ValidatedWorkspacePath::resolve(&self.inner.config.workspace, Some(&loaded.meta.cwd))?;
        let mut rt_state = self.inner.store.load_runtime_state(id).await?;
        let events = self.inner.store.load_events(id, 0, 4096).await?;
        let initial_seq = rt_state
            .last_seq
            .max(events.last().map(|e| e.seq).unwrap_or(0));
        let mut recovered = reconcile_crash_recovery(&mut rt_state);
        let goal_to_restore = rt_state
            .goal
            .as_mut()
            .filter(|g| &g.session_id == id)
            .map(|goal| {
                recovered |= crate::goal::reconcile_goal_recovery(goal);
                goal.clone()
            });
        rt_state.last_seq = initial_seq;
        if recovered && let Err(e) = self.inner.store.save_runtime_state(id, &rt_state).await {
            tracing::error!(
                session_id = %id,
                stage = "crash_recovery_save_runtime_state",
                error = %e,
                "failed to persist crash recovery state; refusing to spawn actor"
            );
            return Err(e.into());
        }
        let inserted_goal = goal_to_restore
            .map(|goal| self.inner.goals.insert_restored(goal))
            .unwrap_or(false);
        let hub = Arc::new(EventHub::with_initial(initial_seq, events));
        let handle = match spawn_actor(
            self.inner.clone(),
            validated_cwd,
            loaded.meta,
            loaded.entries,
            rt_state,
            hub,
            self.run_slots.clone(),
        )
        .await
        {
            Ok(h) => h,
            Err(e) => {
                if inserted_goal {
                    self.inner.goals.cancel_and_remove(id);
                }
                return Err(e);
            }
        };
        if let Some(existing) = self.active_handle(id) {
            drop(handle);
            return Ok(existing);
        }
        self.sessions.lock().unwrap().insert(
            id.clone(),
            ActiveSession {
                handle: handle.clone(),
                _permit: permit,
            },
        );
        Ok(handle)
    }

    pub async fn list_sessions(&self) -> Result<Vec<SessionSummary>, RuntimeError> {
        // Ensure workspace root itself is valid before filtering.
        let _root = ValidatedWorkspacePath::canonical_root(&self.inner.config.workspace)?;
        // Prefer live metadata for loaded sessions; fall back to disk.
        let mut summaries: Vec<SessionSummary> = self
            .inner
            .store
            .list()
            .await?
            .into_iter()
            .filter(|s| {
                ValidatedWorkspacePath::resolve(&self.inner.config.workspace, Some(&s.cwd)).is_ok()
            })
            .collect();
        let handles: HashMap<SessionId, Arc<SessionHandle>> = {
            let map = self.sessions.lock().unwrap();
            summaries
                .iter()
                .filter_map(|s| map.get(&s.id).map(|e| (s.id.clone(), e.handle.clone())))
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
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        Ok(summaries)
    }

    pub async fn snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, RuntimeError> {
        let h = self.load_session(id).await?;
        h.snapshot().await
    }

    pub async fn delete_session(&self, id: &SessionId) -> Result<(), RuntimeError> {
        let lock = self.lifecycle_lock(id);
        let _guard = lock.lock().await;
        // Enforce workspace boundary before removing any session from disk.
        let loaded = self.inner.store.load(id).await?;
        let validated_cwd =
            ValidatedWorkspacePath::resolve(&self.inner.config.workspace, Some(&loaded.meta.cwd))?;
        self.inner.goals.cancel_and_remove(id);
        let active = self.sessions.lock().unwrap().remove(id);
        let (handle, permit) = match active {
            Some(a) => (Some(a.handle), Some(a._permit)),
            None => (None, None),
        };
        if let Some(h) = &handle {
            h.shutdown().await;
        }
        if let Err(e) = self.inner.store.delete(id).await {
            // Explicitly restore lifecycle state when deletion fails: bring
            // the actor back with the same capacity permit.
            if handle.is_some() {
                let rt_state = self
                    .inner
                    .store
                    .load_runtime_state(id)
                    .await
                    .unwrap_or_default();
                let restored = spawn_actor(
                    self.inner.clone(),
                    validated_cwd,
                    loaded.meta,
                    loaded.entries,
                    rt_state,
                    Arc::new(EventHub::new()),
                    self.run_slots.clone(),
                )
                .await;
                match restored {
                    Ok(h) => {
                        if let Some(p) = permit {
                            self.sessions.lock().unwrap().insert(
                                id.clone(),
                                ActiveSession {
                                    handle: h,
                                    _permit: p,
                                },
                            );
                        }
                    }
                    Err(re) => {
                        return Err(RuntimeError::Internal(format!(
                            "delete failed: {e}; restoring the active session failed: {re}"
                        )));
                    }
                }
            }
            return Err(e.into());
        }
        drop(permit);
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
        meta.leaf_authoritative = true;

        let validated_cwd =
            ValidatedWorkspacePath::resolve(&self.inner.config.workspace, Some(&meta.cwd))?;
        let permit = self.try_reserve_or_evict().await?;
        let from_id = id.clone();
        let entries = data.entries;
        let result: Result<Arc<SessionHandle>, RuntimeError> = async {
            // Persist copied active path into a new session. Blobs referenced
            // by the copied entries are copied (deduplicated, hash-verified)
            // before the fork becomes visible so the child can restore files
            // even after the parent is deleted.
            let mut writing = meta.clone();
            writing.leaf = None;
            writing.leaf_authoritative = true;
            self.inner.store.create(writing.clone()).await?;
            let mut hashes: Vec<String> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for e in &entries {
                if let SessionEntryKind::Item { item } = &e.kind
                    && let ItemKind::ToolCall { file_changes, .. } = &item.kind
                {
                    for fc in file_changes {
                        for h in [&fc.before_hash, &fc.after_hash].into_iter().flatten() {
                            if seen.insert(h.clone()) {
                                hashes.push(h.clone());
                            }
                        }
                    }
                }
            }
            for h in hashes {
                let bytes = match self.inner.store.get_blob(&from_id, &h).await? {
                    Some(b) => b,
                    None => {
                        return Err(RuntimeError::Internal(format!(
                            "cannot fork: snapshot blob {h} is missing from the parent session"
                        )));
                    }
                };
                if sha256_hex(&bytes) != h {
                    return Err(RuntimeError::Internal(format!(
                        "cannot fork: snapshot blob {h} failed integrity verification"
                    )));
                }
                self.inner.store.put_blob(&new_id, &h, &bytes).await?;
            }
            for e in &entries {
                writing.leaf = Some(e.id.clone());
                writing.updated_at = now_ms();
                self.inner
                    .store
                    .append_entry(&new_id, e.clone(), &writing)
                    .await?;
            }
            self.inner.store.update_meta(&meta).await?;
            let hub = Arc::new(EventHub::new());
            let new_handle = spawn_actor(
                self.inner.clone(),
                validated_cwd,
                meta.clone(),
                entries.clone(),
                SessionRuntimeState::default(),
                hub,
                self.run_slots.clone(),
            )
            .await?;
            Ok(new_handle)
        }
        .await;
        let new_handle = match result {
            Ok(h) => h,
            Err(e) => {
                let _ = self.inner.store.delete(&new_id).await;
                return Err(e);
            }
        };
        let snapshot = match new_handle.snapshot().await {
            Ok(s) => s,
            Err(e) => {
                new_handle.shutdown().await;
                let _ = self.inner.store.delete(&new_id).await;
                return Err(e);
            }
        };
        self.sessions.lock().unwrap().insert(
            new_id,
            ActiveSession {
                handle: new_handle,
                _permit: permit,
            },
        );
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

    /// Rename a session's title and emit `EventPayload::TitleChanged`.
    pub async fn rename_session(
        &self,
        id: &SessionId,
        title: &str,
    ) -> Result<String, RuntimeError> {
        let trimmed = title.trim().to_string();
        if trimmed.is_empty() {
            return Err(RuntimeError::InvalidInput("title must not be empty".into()));
        }
        let handle = self.load_session(id).await?;
        handle
            .shared
            .update_meta(|m| m.title = trimmed.clone())
            .await?;
        handle.shared.emit(
            None,
            EventPayload::TitleChanged {
                title: trimmed.clone(),
            },
        );
        Ok(trimmed)
    }

    /// Set per-session reasoning effort (`low`, `medium`, `high`, `max`, `off`, or `None` for provider default).
    pub async fn set_effort(
        &self,
        id: &SessionId,
        effort: Option<String>,
    ) -> Result<Option<String>, RuntimeError> {
        let normalized = match effort.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            None => None,
            Some(raw) => {
                let lower = raw.to_ascii_lowercase();
                if matches!(lower.as_str(), "default" | "auto" | "reset") {
                    None
                } else if matches!(
                    lower.as_str(),
                    "off" | "none" | "low" | "medium" | "high" | "max"
                ) {
                    Some(if lower == "none" { "off".into() } else { lower })
                } else {
                    return Err(RuntimeError::InvalidInput(format!(
                        "invalid effort `{raw}`; use one of: low, medium, high, max, off, default"
                    )));
                }
            }
        };
        let handle = self.load_session(id).await?;
        handle
            .shared
            .update_meta(|m| m.effort = normalized.clone())
            .await?;
        handle.shared.emit(
            None,
            EventPayload::EffortChanged {
                effort: normalized.clone(),
            },
        );
        Ok(normalized)
    }

    pub(crate) async fn shared_session(
        &self,
        id: &SessionId,
    ) -> Result<Arc<SharedSession>, RuntimeError> {
        Ok(self.load_session(id).await?.shared.clone())
    }

    pub(crate) fn inner_goals(&self) -> &Arc<crate::goal::GoalManager> {
        &self.inner.goals
    }

    /// Start an autonomous `/goal` verification loop on the session in the background.
    pub async fn start_goal(
        self: &Arc<Self>,
        id: &SessionId,
        spec: GoalSpec,
    ) -> Result<GoalState, RuntimeError> {
        let _ = self.load_session(id).await?;
        let (initial, cancel) = self.inner.goals.begin(id, &spec)?;
        let rt = self.clone();
        let sid = id.clone();
        let state_out = initial.clone();
        tokio::spawn(async move {
            let _ = crate::goal::run_goal_loop(rt, sid, spec, initial, cancel).await;
        });
        Ok(state_out)
    }

    /// Run an autonomous `/goal` verification loop to completion and return its final state.
    pub async fn run_goal_to_completion(
        self: &Arc<Self>,
        id: &SessionId,
        spec: GoalSpec,
    ) -> Result<GoalState, RuntimeError> {
        let _ = self.load_session(id).await?;
        let (initial, cancel) = self.inner.goals.begin(id, &spec)?;
        Ok(crate::goal::run_goal_loop(self.clone(), id.clone(), spec, initial, cancel).await)
    }

    /// Return the active or most recent goal state for a session.
    pub fn goal_status(&self, id: &SessionId) -> Option<GoalState> {
        self.inner.goals.status(id)
    }

    /// Cancel an active goal loop (and any active turn) on a session.
    pub async fn stop_goal(&self, id: &SessionId) -> Result<Option<GoalState>, RuntimeError> {
        if !self.inner.goals.is_running(id) {
            return Ok(self.goal_status(id));
        }
        let stopped = self.inner.goals.stop(id);
        if stopped.is_some() {
            let _ = self.cancel(id).await;
            if let Ok(shared) = self.shared_session(id).await
                && let Some(ref st) = stopped
            {
                shared.emit(None, EventPayload::GoalUpdated { goal: st.clone() });
                shared.persist_runtime_state().await?;
            }
        }
        Ok(stopped)
    }

    /// Summarize all file mutations recorded on the session's active branch.
    pub async fn session_changes(
        &self,
        id: &SessionId,
    ) -> Result<Vec<FileChangeSummary>, RuntimeError> {
        let snap = self.snapshot(id).await?;
        struct PathChangeAcc {
            first_before: Option<String>,
            last_after: Option<String>,
            added: u32,
            removed: u32,
            edit_count: u32,
        }
        let mut by_path: std::collections::BTreeMap<String, PathChangeAcc> =
            std::collections::BTreeMap::new();
        for item in &snap.items {
            if let ItemKind::ToolCall { file_changes, .. } = &item.kind {
                for fc in file_changes {
                    let entry = by_path
                        .entry(fc.path.clone())
                        .or_insert_with(|| PathChangeAcc {
                            first_before: fc.before_hash.clone(),
                            last_after: fc.after_hash.clone(),
                            added: 0,
                            removed: 0,
                            edit_count: 0,
                        });
                    entry.last_after = fc.after_hash.clone();
                    entry.added = entry.added.saturating_add(fc.added);
                    entry.removed = entry.removed.saturating_add(fc.removed);
                    entry.edit_count = entry.edit_count.saturating_add(1);
                }
            }
        }
        Ok(by_path
            .into_iter()
            .map(|(path, acc)| {
                let action = match (acc.first_before.is_some(), acc.last_after.is_some()) {
                    (false, true) => "created",
                    (true, false) => "deleted",
                    (true, true) => "modified",
                    (false, false) => "unchanged",
                }
                .to_string();
                FileChangeSummary {
                    path,
                    action,
                    added: acc.added,
                    removed: acc.removed,
                    edit_count: acc.edit_count,
                }
            })
            .collect())
    }

    /// Dry-run preview of rewinding a session to `entry_id` without mutating disk or metadata.
    pub async fn rewind_preview(
        &self,
        id: &SessionId,
        entry_id: EntryId,
    ) -> Result<RewindPreviewResponse, RuntimeError> {
        let handle = self.load_session(id).await?;
        let (entries, meta) = {
            let st = handle.shared.state.lock().unwrap();
            (st.entries.clone(), st.meta.clone())
        };
        let path = active_path(&entries, meta.leaf.as_ref());
        let Some(pos) = path.iter().position(|e| e.id == entry_id) else {
            return Err(RuntimeError::NotFound(format!(
                "entry `{}` is not on the active branch",
                entry_id.0
            )));
        };
        let discarded = &path[pos..];
        let ws = crate::safe_fs::SafeWorkspace::new(&handle.workspace)
            .map_err(RuntimeError::Internal)?;
        Ok(crate::rewind::preview_rewind(&ws, &entry_id, discarded))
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

    pub async fn remove_queued_checked(
        &self,
        id: &SessionId,
        queue_id: &str,
        expected_revision: Option<u64>,
    ) -> Result<(), RuntimeError> {
        self.load_session(id)
            .await?
            .remove_queued_checked(queue_id.to_string(), expected_revision)
            .await
    }

    pub async fn edit_queued(
        &self,
        id: &SessionId,
        queue_id: &str,
        text: String,
        expected_revision: Option<u64>,
    ) -> Result<QueueState, RuntimeError> {
        self.load_session(id)
            .await?
            .edit_queued(queue_id.to_string(), text, expected_revision)
            .await
    }

    pub async fn clear_queue(
        &self,
        id: &SessionId,
        expected_revision: Option<u64>,
    ) -> Result<QueueState, RuntimeError> {
        self.load_session(id)
            .await?
            .clear_queue(expected_revision)
            .await
    }

    pub async fn runs(&self, id: &SessionId) -> Result<Vec<RunRecord>, RuntimeError> {
        self.load_session(id).await?.runs().await
    }

    pub async fn retry_run(
        &self,
        id: &SessionId,
        turn_id: TurnId,
        confirm_side_effects: bool,
    ) -> Result<SubmitOutcome, RuntimeError> {
        self.load_session(id)
            .await?
            .retry_run(turn_id, confirm_side_effects)
            .await
    }

    // ---- Web file artifacts ----------------------------------------------

    #[allow(clippy::too_many_arguments)]
    pub async fn upload_artifact(
        &self,
        id: &SessionId,
        kind: ArtifactKind,
        name: &str,
        content_type: Option<&str>,
        source_turn_id: Option<TurnId>,
        ttl_seconds: Option<u64>,
        data: &[u8],
    ) -> Result<ArtifactRecord, RuntimeError> {
        // Ensure session exists and resides inside this runtime's workspace root.
        let _ = self.load_session(id).await?;
        let clean_name = crate::store::safe_component(name);
        let sha = sha256_hex(data);
        let now = now_ms();
        let expires_at = ttl_seconds.map(|s| now.saturating_add((s as i64).saturating_mul(1000)));
        let ct = content_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string();
        let record = ArtifactRecord {
            id: format!("art_{}", uuid::Uuid::new_v4().simple()),
            session_id: id.clone(),
            kind,
            name: clean_name,
            content_type: ct,
            size_bytes: data.len() as u64,
            etag: format!("\"{sha}\""),
            sha256: sha,
            source_turn_id,
            created_at: now,
            expires_at,
        };
        let saved = self
            .inner
            .store
            .put_artifact(id, record, data, self.inner.host.artifact_quota_bytes)
            .await?;
        Ok(saved)
    }

    /// Explicitly publish a workspace file as an immutable `Output` artifact.
    /// Rejects any path outside the session's workspace boundary.
    pub async fn publish_workspace_artifact(
        &self,
        id: &SessionId,
        req: PublishArtifactRequest,
    ) -> Result<ArtifactRecord, RuntimeError> {
        use crate::safe_fs::FileOps;
        let handle = self.load_session(id).await?;
        let fs = crate::safe_fs::SafeWorkspace::new(&handle.workspace)
            .map_err(RuntimeError::InvalidInput)?;
        let bytes = fs
            .read(&req.path)
            .map_err(|e| RuntimeError::InvalidInput(format!("cannot publish `{}`: {e}", req.path)))?
            .ok_or_else(|| RuntimeError::NotFound(format!("file `{}` not found", req.path)))?;
        let fallback_name = Path::new(&req.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("artifact");
        let name = req.name.as_deref().unwrap_or(fallback_name);
        self.upload_artifact(
            id,
            ArtifactKind::Output,
            name,
            req.content_type.as_deref(),
            req.source_turn_id,
            req.ttl_seconds,
            &bytes,
        )
        .await
    }

    pub async fn list_artifacts(&self, id: &SessionId) -> Result<ArtifactsResponse, RuntimeError> {
        let _ = self.load_session(id).await?;
        let artifacts = self.inner.store.list_artifacts(id).await?;
        let total_bytes = artifacts.iter().map(|a| a.size_bytes).sum();
        Ok(ArtifactsResponse {
            artifacts,
            total_bytes,
            quota_bytes: self.inner.host.artifact_quota_bytes,
        })
    }

    pub async fn get_artifact_meta(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<ArtifactRecord, RuntimeError> {
        let _ = self.load_session(id).await?;
        self.inner
            .store
            .get_artifact_meta(id, artifact_id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound(format!("artifact {artifact_id}")))
    }

    pub async fn get_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<(ArtifactRecord, Vec<u8>), RuntimeError> {
        let _ = self.load_session(id).await?;
        self.inner
            .store
            .get_artifact(id, artifact_id)
            .await?
            .ok_or_else(|| RuntimeError::NotFound(format!("artifact {artifact_id}")))
    }

    pub async fn delete_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<(), RuntimeError> {
        let _ = self.load_session(id).await?;
        let removed = self.inner.store.delete_artifact(id, artifact_id).await?;
        if !removed {
            return Err(RuntimeError::NotFound(format!("artifact {artifact_id}")));
        }
        Ok(())
    }

    pub async fn cleanup_artifacts(
        &self,
        id: &SessionId,
    ) -> Result<ArtifactCleanupReport, RuntimeError> {
        let _ = self.load_session(id).await?;
        Ok(self.inner.store.cleanup_artifacts(id, now_ms()).await?)
    }

    pub async fn subscribe(
        &self,
        id: &SessionId,
        after_seq: Option<u64>,
    ) -> Result<EventSubscription, RuntimeError> {
        let h = self.load_session(id).await?;
        let mut sub = h.hub.subscribe(after_seq);
        sub.set_session_id(id.clone());
        Ok(sub)
    }

    pub fn discover_skills(&self) -> crate::skills::SkillRegistry {
        crate::skills::SkillRegistry::discover(
            &self.inner.config.workspace,
            Some(&self.inner.config.paths.config_home),
            &self.inner.config.skills_extra_dirs,
        )
    }

    /// Search workspace sessions by title, preview, ID, or persisted message content.
    pub async fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SessionSummary>, RuntimeError> {
        let needle = query.trim().to_ascii_lowercase();
        let cap = limit.clamp(1, 100);
        let sessions = self.list_sessions().await?;
        if needle.is_empty() {
            return Ok(sessions.into_iter().take(cap).collect());
        }
        let mut matched = Vec::new();
        for s in sessions {
            let meta_hit = s.title.to_ascii_lowercase().contains(&needle)
                || s.preview.to_ascii_lowercase().contains(&needle)
                || s.id.as_str().to_ascii_lowercase().contains(&needle);
            let content_hit = if meta_hit {
                true
            } else if let Ok(loaded) = self.inner.store.load(&s.id).await {
                loaded.entries.iter().any(|entry| match &entry.kind {
                    SessionEntryKind::Item { item } => match &item.kind {
                        ItemKind::UserMessage { text, .. } | ItemKind::AgentMessage { text } => {
                            text.to_ascii_lowercase().contains(&needle)
                        }
                        _ => false,
                    },
                    SessionEntryKind::Compaction { summary, .. } => {
                        summary.to_ascii_lowercase().contains(&needle)
                    }
                })
            } else {
                false
            };
            if content_hit {
                matched.push(s);
                if matched.len() >= cap {
                    break;
                }
            }
        }
        Ok(matched)
    }

    pub fn read_audit_entries(&self) -> Result<Vec<crate::audit::AuditEntry>, RuntimeError> {
        crate::audit::read_entries(self.inner.audit.path()).map_err(RuntimeError::Internal)
    }

    pub async fn shutdown(&self) {
        self.shutting_down
            .store(true, std::sync::atomic::Ordering::Release);
        self.inner.goals.cancel_all();
        self.mcp_cancel.cancel();
        if let Some(task) = self.mcp_task.lock().await.take() {
            let _ = task.await;
        }
        let active: Vec<ActiveSession> = self
            .sessions
            .lock()
            .unwrap()
            .drain()
            .map(|(_, a)| a)
            .collect();
        for a in active {
            a.handle.shutdown().await;
        }
        self.inner.mcp.close_all().await;
    }
}

/// A canonicalized directory path verified to reside inside the runtime's
/// configured workspace root.
#[derive(Clone, Debug)]
struct ValidatedWorkspacePath(PathBuf);

impl ValidatedWorkspacePath {
    fn canonical_root(workspace_root: &Path) -> Result<PathBuf, RuntimeError> {
        let canon = workspace_root.canonicalize().map_err(|e| {
            RuntimeError::InvalidInput(format!(
                "configured workspace root `{}` is not accessible: {e}",
                workspace_root.display()
            ))
        })?;
        if !canon.is_dir() {
            return Err(RuntimeError::InvalidInput(format!(
                "configured workspace root `{}` is not a directory",
                workspace_root.display()
            )));
        }
        Ok(canon)
    }

    fn resolve(workspace_root: &Path, candidate: Option<&str>) -> Result<Self, RuntimeError> {
        let root = Self::canonical_root(workspace_root)?;
        let Some(c) = candidate else {
            return Ok(Self(root));
        };
        let p = Path::new(c);
        let joined = if p.is_absolute() {
            p.to_path_buf()
        } else {
            root.join(p)
        };
        let canon = joined
            .canonicalize()
            .map_err(|e| RuntimeError::InvalidInput(format!("cwd `{c}` is not accessible: {e}")))?;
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
        Ok(Self(canon))
    }

    fn as_path(&self) -> &Path {
        &self.0
    }

    fn into_path_buf(self) -> PathBuf {
        self.0
    }
}

/// Reconcile persisted runtime state after a crash/restart:
/// - Any `Running` or `Waiting` run becomes `Interrupted`, and if it had an
///   unfinished side-effecting tool intent, `side_effect_uncertain` is set.
/// - Any `Pending` approval/question becomes `Expired` so it cannot authorize
///   execution after restart.
/// - Leftover `steering` items from an interrupted turn are demoted to the
///   front of `followups` so no acknowledged input is lost.
fn reconcile_crash_recovery(rt: &mut SessionRuntimeState) -> bool {
    let now = now_ms();
    let mut changed = false;
    for run in &mut rt.runs {
        if matches!(run.status, RunStatus::Running | RunStatus::Waiting) {
            run.status = RunStatus::Interrupted;
            run.updated_at = now;
            run.completed_at = Some(now);
            if run.error.is_none() {
                run.error = Some("interrupted by server restart".into());
            }
            if run
                .pending_tool_intents
                .iter()
                .any(|i| i.side_effecting && i.completed_at.is_none())
            {
                run.side_effect_uncertain = true;
            }
            changed = true;
        }
    }
    for inter in &mut rt.interactions {
        if inter.status == InteractionStatus::Pending {
            inter.status = InteractionStatus::Expired;
            inter.resolved_at = Some(now);
            changed = true;
        }
    }
    if !rt.queue.steering.is_empty() {
        let leftover = std::mem::take(&mut rt.queue.steering);
        for (i, item) in leftover.into_iter().enumerate() {
            rt.queue.followups.insert(i, item);
        }
        rt.queue.revision += 1;
        changed = true;
    }
    changed
}

fn canonicalize_json(value: &serde_json::Value) -> serde_json::Value {
    match value {
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(canonicalize_json).collect())
        }
        serde_json::Value::Object(map) => {
            let mut entries: Vec<(&String, &serde_json::Value)> = map.iter().collect();
            entries.sort_by_key(|(a, _)| *a);
            let mut out = serde_json::Map::with_capacity(entries.len());
            for (k, v) in entries {
                out.insert(k.clone(), canonicalize_json(v));
            }
            serde_json::Value::Object(out)
        }
        other => other.clone(),
    }
}

fn request_digest(req: &SubmitRequest) -> String {
    // Keep the legacy canonical shape when `output_schema` is absent so
    // persisted IdempotencyRecords created before schema digest support remain
    // compatible; when a schema is provided, include its canonical form so
    // differing schemas trigger an idempotency conflict instead of replaying a
    // mismatched result.
    let canonical = match &req.output_schema {
        Some(schema) => serde_json::json!({
            "text": req.text,
            "images": req.images,
            "mode": req.mode,
            "output_schema": canonicalize_json(schema),
        }),
        None => serde_json::json!({
            "text": req.text,
            "images": req.images,
            "mode": req.mode,
        }),
    };
    sha256_hex(
        serde_json::to_string(&canonical)
            .unwrap_or_default()
            .as_bytes(),
    )
}

/// Spawn the session actor for `meta` + `entries`.
async fn spawn_actor(
    inner: Arc<RuntimeInner>,
    validated_workspace: ValidatedWorkspacePath,
    mut meta: SessionMeta,
    mut entries: Vec<SessionEntry>,
    rt_state: SessionRuntimeState,
    hub: Arc<EventHub>,
    run_slots: Arc<Semaphore>,
) -> Result<Arc<SessionHandle>, RuntimeError> {
    let workspace = validated_workspace.into_path_buf();
    // Unified leaf-cursor reconciliation: legacy metadata missing a cursor is
    // repaired to the last entry, while a dangling cursor is rejected as
    // corrupt history. A legal empty branch (authoritative `None`) is kept.
    let repaired = reconcile_leaf(&mut meta, &entries)?;
    if repaired {
        let _ = inner.store.update_meta(&meta).await;
    }

    let home = crate::config::home_dir();
    let skills = if inner.host.discover_local_skills {
        Arc::new(SkillRegistry::discover(
            &workspace,
            home.as_deref(),
            &inner.config.skills_extra_dirs,
        ))
    } else {
        Arc::new(SkillRegistry::default())
    };
    let instructions = if inner.host.discover_local_instructions {
        discover_instructions(&workspace, &workspace)
    } else {
        Vec::new()
    };
    let policy = PolicyEngine::new(
        meta.mode,
        &inner.config.permissions.allow,
        &inner.config.permissions.deny,
        &workspace,
    );
    let sandbox = inner.host.sandbox_override.clone().unwrap_or_else(|| {
        create_sandbox(SandboxPolicy {
            mode: inner.config.sandbox.mode,
            network: inner.config.sandbox.network,
            workspace: workspace.clone(),
            extra_writable: inner.config.sandbox.extra_writable.clone(),
        })
    });
    let hooks = HookEngine::new(inner.config.hooks.clone(), &workspace);
    let branch = if inner.host.enable_git_context {
        git_branch(&workspace)
    } else {
        None
    };

    let path = active_path(&entries, meta.leaf.as_ref());
    let file_state_cache = Arc::new(crate::tools::fs::FileStateCache::new());
    hydrate_file_state_cache(&file_state_cache, &workspace, &path);
    let bg_shells = Arc::new(crate::tools::shell::BackgroundShellManager::new());
    let items: Vec<Item> = path.iter().filter_map(|e| e.as_item()).collect();
    let messages = build_messages(&path);
    let est = crate::provider::estimate_tokens_messages(&[], &messages);
    let window = inner
        .providers
        .resolve_model(&meta.provider, &meta.model)
        .ok()
        .map(|m| m.context_window)
        .unwrap_or(128_000);
    let context = ContextUsage {
        used_tokens: est,
        context_window: window,
        estimated: true,
        cost_usd: meta.cost_usd,
        ..Default::default()
    };

    let mut issued_approvals = HashSet::new();
    let mut issued_questions = HashSet::new();
    for inter in &rt_state.interactions {
        match inter.kind {
            InteractionKind::Approval => {
                issued_approvals.insert(inter.request_id.clone());
            }
            InteractionKind::Question => {
                issued_questions.insert(inter.request_id.clone());
            }
        }
    }

    let state = LiveState {
        meta: meta.clone(),
        entries: std::mem::take(&mut entries),
        items,
        queue: rt_state.queue,
        pending_approvals: Vec::new(),
        pending_questions: Vec::new(),
        running: false,
        context,
        reported_context_tokens: 0,
        context_from_provider: false,
        grants: Default::default(),
        discovered_tools: Default::default(),
        generation: rt_state.generation.max(1),
        idempotency: rt_state.idempotency,
        runs: rt_state.runs,
        interactions: rt_state.interactions,
        last_activity_ms: now_ms(),
    };
    let shared = Arc::new(SharedSession {
        parent_changes: None,
        inner,
        hub: hub.clone(),
        state: StdMutex::new(state),
        persist: tokio::sync::Mutex::new(()),
        skills,
        instructions,
        scoped_instructions: StdMutex::new(Vec::new()),
        policy,
        sandbox,
        hooks,
        git_branch: branch,
        file_state_cache,
        bg_shells,
        auto_deny_approvals: false,
        mode_gate: tokio::sync::Mutex::new(()),
        policy_version: std::sync::atomic::AtomicU64::new(0),
        issued_approvals: StdMutex::new(issued_approvals),
        issued_questions: StdMutex::new(issued_questions),
        persist_failure: StdMutex::new(None),
    });
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(actor_loop(shared.clone(), rx, run_slots));
    Ok(Arc::new(SessionHandle {
        id: meta.id,
        hub,
        workspace,
        shared,
        cmd_tx: tx,
    }))
}

#[allow(clippy::too_many_arguments)]
async fn start_durable_turn(
    shared: &Arc<SharedSession>,
    run_slots: &Arc<Semaphore>,
    text: String,
    images: Vec<InputImage>,
    trigger: &str,
    idempotency_key: Option<String>,
    request_digest: Option<String>,
    parent_turn_id: Option<TurnId>,
    output_schema: Option<serde_json::Value>,
) -> Result<ActiveTurn, RuntimeError> {
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    let turn_id = TurnId::new();
    let now = now_ms();
    let sid = shared.session_id();
    let run = RunRecord {
        turn_id: turn_id.clone(),
        session_id: sid.clone(),
        status: RunStatus::Running,
        trigger: trigger.to_string(),
        text: text.clone(),
        images: images.clone(),
        idempotency_key: idempotency_key.clone(),
        output_schema: output_schema.clone(),
        parent_turn_id,
        lease_owner: Some(format!("pid-{}", std::process::id())),
        lease_expires_at: None,
        error: None,
        side_effect_uncertain: false,
        pending_tool_intents: Vec::new(),
        created_at: now,
        updated_at: now,
        completed_at: None,
    };
    let idem_rec = idempotency_key
        .zip(request_digest)
        .map(|(key, digest)| IdempotencyRecord {
            key,
            request_digest: digest,
            outcome: SubmitOutcome::started(turn_id.clone()),
            created_at: now,
        });

    // Commit run record, idempotency entry and initial TurnStarted event before
    // replying or starting execution.
    let ev = {
        let _guard = shared.persist.lock().await;
        let ev = shared.hub.allocate(
            &sid,
            Some(turn_id.clone()),
            EventPayload::TurnStarted {
                trigger: trigger.to_string(),
            },
        );
        let mut candidate_rt = shared.snapshot_runtime_state();
        candidate_rt.last_seq = candidate_rt.last_seq.max(ev.seq);
        candidate_rt.runs.push(run.clone());
        if let Some(ref rec) = idem_rec {
            candidate_rt
                .idempotency
                .insert(rec.key.clone(), rec.clone());
        }
        if let Err(e) = shared
            .inner
            .store
            .commit_submission(&sid, &candidate_rt, std::slice::from_ref(&ev))
            .await
        {
            shared.hub.discard_allocated(&[ev.seq]);
            return Err(e.into());
        }
        {
            let mut st = shared.state.lock().unwrap();
            st.runs.push(run);
            if let Some(rec) = idem_rec {
                st.idempotency.insert(rec.key.clone(), rec);
            }
            st.running = true;
            st.last_activity_ms = now;
        }
        shared.hub.publish_allocated(ev)
    };
    shared
        .inner
        .audit
        .record_event(&sid, Some(&turn_id), &ev.payload);

    Ok(spawn_turn_task(
        shared,
        run_slots,
        turn_id,
        text,
        images,
        output_schema,
    ))
}

/// Atomically dequeue the next eligible queued input and commit the new
/// `RunRecord` + `[QueueUpdated, TurnStarted]` events in a single candidate
/// submission. On storage failure, in-memory queue order, revision, and live
/// events remain unchanged.
async fn start_next_queued_turn(
    shared: &Arc<SharedSession>,
    run_slots: &Arc<Semaphore>,
    only_durable: bool,
) -> Result<Option<ActiveTurn>, RuntimeError> {
    let _guard = shared.persist.lock().await;
    let mut candidate_rt = shared.snapshot_runtime_state();
    let idx = if only_durable {
        candidate_rt.queue.followups.iter().position(|q| q.durable)
    } else if !candidate_rt.queue.followups.is_empty() {
        Some(0)
    } else {
        None
    };
    let Some(idx) = idx else {
        return Ok(None);
    };
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    let q = candidate_rt.queue.followups.remove(idx);
    candidate_rt.queue.revision += 1;
    let trigger = if q.durable { "enqueue" } else { "followup" };
    let turn_id = TurnId::new();
    let now = now_ms();
    let sid = shared.session_id();
    let run = RunRecord {
        turn_id: turn_id.clone(),
        session_id: sid.clone(),
        status: RunStatus::Running,
        trigger: trigger.to_string(),
        text: q.text.clone(),
        images: q.images.clone(),
        idempotency_key: q.idempotency_key.clone(),
        output_schema: q.output_schema.clone(),
        parent_turn_id: None,
        lease_owner: Some(format!("pid-{}", std::process::id())),
        lease_expires_at: None,
        error: None,
        side_effect_uncertain: false,
        pending_tool_intents: Vec::new(),
        created_at: now,
        updated_at: now,
        completed_at: None,
    };
    let ev_queue = shared.hub.allocate(
        &sid,
        None,
        EventPayload::QueueUpdated {
            queue: candidate_rt.queue.clone(),
        },
    );
    let ev_start = shared.hub.allocate(
        &sid,
        Some(turn_id.clone()),
        EventPayload::TurnStarted {
            trigger: trigger.to_string(),
        },
    );
    candidate_rt.last_seq = candidate_rt.last_seq.max(ev_start.seq);
    candidate_rt.runs.push(run.clone());
    if let Err(e) = shared
        .inner
        .store
        .commit_submission(&sid, &candidate_rt, &[ev_queue.clone(), ev_start.clone()])
        .await
    {
        shared.hub.discard_allocated(&[ev_queue.seq, ev_start.seq]);
        return Err(e.into());
    }
    {
        let mut st = shared.state.lock().unwrap();
        st.queue = candidate_rt.queue;
        st.runs.push(run);
        st.running = true;
        st.last_activity_ms = now;
    }
    let p_queue = shared.hub.publish_allocated(ev_queue);
    let p_start = shared.hub.publish_allocated(ev_start);
    drop(_guard);
    shared
        .inner
        .audit
        .record_event(&sid, None, &p_queue.payload);
    shared
        .inner
        .audit
        .record_event(&sid, Some(&turn_id), &p_start.payload);
    Ok(Some(spawn_turn_task(
        shared,
        run_slots,
        turn_id,
        q.text,
        q.images,
        q.output_schema,
    )))
}

fn spawn_turn_task(
    shared: &Arc<SharedSession>,
    run_slots: &Arc<Semaphore>,
    turn_id: TurnId,
    text: String,
    images: Vec<InputImage>,
    output_schema: Option<serde_json::Value>,
) -> ActiveTurn {
    let cancel = CancellationToken::new();
    let mut control = TurnControl::new(shared.clone(), turn_id.clone(), cancel.clone(), 0);
    if let Some(ref schema) = output_schema {
        let schema_str = serde_json::to_string_pretty(schema).unwrap_or_default();
        control.system_note = Some(format!(
            "## Structured Output Requirement\nYou MUST respond with valid JSON conforming to the following JSON Schema (output raw JSON with no surrounding prose):\n```json\n{schema_str}\n```"
        ));
    }
    let steering = control.steering.clone();
    let approvals = control.approvals.clone();
    let questions = control.questions.clone();
    let shared2 = shared.clone();
    let slots = run_slots.clone();
    let task_cancel = cancel.clone();
    let task = tokio::spawn(async move {
        let _permit = tokio::select! {
            biased;
            _ = task_cancel.cancelled() => {
                return TurnReport {
                    status: TurnStatus::Cancelled,
                    final_text: None,
                    usage: Usage::default(),
                    cost_usd: 0.0,
                    context: None,
                    error: None,
                    duration_ms: 0,
                    model_ms: 0,
                    tool_ms: 0,
                    time_to_first_token_ms: 0,
                    time_to_first_tool_ms: 0,
                    time_to_first_useful_result_ms: 0,
                    approval_wait_ms: 0,
                    model_rounds: 0,
                    tool_calls: 0,
                    cache_hit_tokens: 0,
                };
            }
            p = slots.acquire_owned() => match p {
                Ok(permit) => permit,
                Err(_) => return TurnReport::failed("runtime shutting down"),
            }
        };
        let mut report = run_turn(shared2, control, text, images).await;
        if let Some(schema) = output_schema
            && report.status == TurnStatus::Completed
        {
            let raw = report.final_text.as_deref().unwrap_or("");
            match crate::schema::parse_structured_json(raw) {
                Ok(parsed) => {
                    if let Err(errs) = crate::schema::validate_json_schema(&schema, &parsed) {
                        report.status = TurnStatus::Failed;
                        report.error = Some(format!(
                            "output schema validation failed: {}",
                            errs.join("; ")
                        ));
                    }
                }
                Err(e) => {
                    report.status = TurnStatus::Failed;
                    report.error = Some(format!("output schema validation failed: {e}"));
                }
            }
        }
        report
    });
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
    run_slots: Arc<Semaphore>,
) {
    let mut active: Option<ActiveTurn> = None;

    // On crash recovery, automatically resume any durable (`Enqueue`) inputs.
    match start_next_queued_turn(&shared, &run_slots, true).await {
        Ok(Some(new_at)) => active = Some(new_at),
        Ok(None) => {}
        Err(e) => {
            tracing::error!(
                session_id = %shared.session_id(),
                error = %e,
                "failed to start recovered queued turn"
            );
            shared.emit(
                None,
                EventPayload::Notice {
                    level: NoticeLevel::Error,
                    message: format!("failed to start queued turn: {e}"),
                },
            );
        }
    }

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
                    if handle_command(&shared, &run_slots, cmd, &mut active).await {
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
                    shared.bg_shells.kill_all().await;
                    break;
                }
                Outcome::Finished(res) => {
                    let at = active.take().unwrap();
                    let report = finish_turn(&shared, &at, res).await;
                    let only_durable = report.status != TurnStatus::Completed;
                    match start_next_queued_turn(&shared, &run_slots, only_durable).await {
                        Ok(Some(new_at)) => active = Some(new_at),
                        Ok(None) => {}
                        Err(e) => {
                            tracing::error!(
                                session_id = %shared.session_id(),
                                error = %e,
                                "failed to start next queued turn"
                            );
                            shared.emit(
                                None,
                                EventPayload::Notice {
                                    level: NoticeLevel::Error,
                                    message: format!("failed to start queued turn: {e}"),
                                },
                            );
                        }
                    }
                }
            }
        } else {
            match rx.recv().await {
                Some(cmd) => {
                    if handle_command(&shared, &run_slots, cmd, &mut active).await {
                        break;
                    }
                }
                None => {
                    shared.bg_shells.kill_all().await;
                    break;
                }
            }
        }
    }
}

fn turn_completed_payload(report: &TurnReport) -> EventPayload {
    EventPayload::TurnCompleted(TurnCompletedInfo {
        status: report.status,
        usage: report.usage,
        error: report.error.clone(),
        duration_ms: report.duration_ms,
        model_ms: report.model_ms,
        tool_ms: report.tool_ms,
        time_to_first_token_ms: report.time_to_first_token_ms,
        time_to_first_tool_ms: report.time_to_first_tool_ms,
        time_to_first_useful_result_ms: report.time_to_first_useful_result_ms,
        approval_wait_ms: report.approval_wait_ms,
        model_rounds: report.model_rounds,
        tool_calls: report.tool_calls,
        cache_hit_tokens: report.cache_hit_tokens,
    })
}

fn run_status_for_turn(status: TurnStatus) -> RunStatus {
    match status {
        TurnStatus::Completed => RunStatus::Completed,
        TurnStatus::Cancelled => RunStatus::Cancelled,
        TurnStatus::Interrupted => RunStatus::Interrupted,
        TurnStatus::Failed | TurnStatus::MaxSteps | TurnStatus::BudgetExceeded => RunStatus::Failed,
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
    let mut report = match res {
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
        st.last_activity_ms = now_ms();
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
    if let Some(err) = shared.persist_failure()
        && report.status == TurnStatus::Completed
    {
        report.status = TurnStatus::Failed;
        report.error = Some(format!("persistence failure: {err}"));
    }
    let run_status = run_status_for_turn(report.status);
    shared.record_run_status(&at.turn_id, run_status, report.error.clone());
    let completed_payload = turn_completed_payload(&report);
    if let Err(e) = shared
        .emit_durable(Some(at.turn_id.clone()), completed_payload)
        .await
    {
        // Persistence failed earlier or on final commit: update report and
        // in-memory RunRecord to reflect the terminal failure, preserve any
        // side-effect intent records, and notify live subscribers so they
        // never hang or observe a false Completed status.
        let persist_msg = format!("persistence failure: {e}");
        if report.status == TurnStatus::Completed {
            report.status = TurnStatus::Failed;
            report.error = Some(persist_msg.clone());
        } else if !report
            .error
            .as_deref()
            .is_some_and(|m| m.contains("persistence failure"))
        {
            report.error = Some(match report.error.take() {
                Some(prev) => format!("{prev}; {persist_msg}"),
                None => persist_msg.clone(),
            });
        }
        let final_run_status = run_status_for_turn(report.status);
        shared.record_run_status(&at.turn_id, final_run_status, report.error.clone());
        shared.emit(
            Some(at.turn_id.clone()),
            EventPayload::Notice {
                level: NoticeLevel::Error,
                message: persist_msg,
            },
        );
        shared.emit(Some(at.turn_id.clone()), turn_completed_payload(&report));
    }
    report
}

/// Handle one command. Returns true when the actor should shut down.
async fn handle_command(
    shared: &Arc<SharedSession>,
    run_slots: &Arc<Semaphore>,
    cmd: ActorCommand,
    active: &mut Option<ActiveTurn>,
) -> bool {
    shared.touch_activity();
    match cmd {
        ActorCommand::Submit { req, reply } => {
            let text_ok = !req.text.trim().is_empty();
            if !text_ok && req.images.is_empty() {
                let _ = reply.send(Ok(SubmitOutcome::rejected("message is empty")));
                return false;
            }
            let effective_key = req
                .idempotency_key
                .as_deref()
                .filter(|s| !s.is_empty())
                .or_else(|| req.client_id.as_deref().filter(|s| !s.is_empty()))
                .map(str::to_string);
            let digest = request_digest(&req);

            if let Some(ref key) = effective_key {
                let existing = shared.state.lock().unwrap().idempotency.get(key).cloned();
                if let Some(rec) = existing {
                    if rec.request_digest == digest {
                        let _ = reply.send(Ok(rec.outcome));
                    } else {
                        let _ = reply.send(Err(RuntimeError::Conflict(format!(
                            "idempotency key `{key}` was already used with a different request payload"
                        ))));
                    }
                    return false;
                }
            }

            let text = req.text.clone();
            let images = req.images.clone();
            match active.as_mut() {
                None => {
                    let trigger = if req.mode == SubmitMode::Enqueue {
                        "enqueue"
                    } else {
                        "user"
                    };
                    match start_durable_turn(
                        shared,
                        run_slots,
                        text,
                        images,
                        trigger,
                        effective_key,
                        Some(digest),
                        None,
                        req.output_schema,
                    )
                    .await
                    {
                        Ok(at) => {
                            let tid = at.turn_id.clone();
                            *active = Some(at);
                            let _ = reply.send(Ok(SubmitOutcome::started(tid)));
                        }
                        Err(e) => {
                            let _ = reply.send(Err(e));
                        }
                    }
                }
                Some(at) => {
                    let busy_mode = if at.cancelling {
                        match req.mode {
                            SubmitMode::StartOrReject => SubmitMode::StartOrReject,
                            SubmitMode::Enqueue => SubmitMode::Enqueue,
                            _ => SubmitMode::StartOrQueue,
                        }
                    } else {
                        req.mode
                    };
                    match busy_mode {
                        SubmitMode::StartOrReject => {
                            let msg = if at.cancelling {
                                "the current turn is cancelling; try again shortly"
                            } else {
                                "session is busy with an active turn"
                            };
                            let _ = reply.send(Ok(SubmitOutcome::rejected(msg)));
                        }
                        SubmitMode::StartOrQueue | SubmitMode::Enqueue => {
                            let durable = busy_mode == SubmitMode::Enqueue;
                            let res = commit_queue_submission(
                                shared,
                                text,
                                images,
                                durable,
                                effective_key,
                                digest,
                                req.output_schema,
                            )
                            .await;
                            let _ = reply.send(res);
                        }
                        SubmitMode::StartOrSteer => {
                            if !images.is_empty() {
                                let _ = reply.send(Ok(SubmitOutcome::rejected(
                                    "steering accepts text only; queue the message with images instead",
                                )));
                            } else if req.output_schema.is_some() {
                                let _ = reply.send(Ok(SubmitOutcome::rejected(
                                    "steering does not support output_schema; queue the message instead",
                                )));
                            } else {
                                let res = commit_steer_submission(
                                    shared,
                                    &at.steering,
                                    text,
                                    effective_key,
                                    digest,
                                )
                                .await;
                                let _ = reply.send(res);
                            }
                        }
                    }
                }
            }
        }
        ActorCommand::Cancel { expected, reply } => {
            let mut cancelled = false;
            if let Some(at) = active.as_mut()
                && expected.as_ref().is_none_or(|id| id == &at.turn_id)
                && !at.cancelling
            {
                at.cancelling = true;
                at.cancel.cancel();
                at.approvals.cancel_all();
                at.questions.cancel_all();
                cancelled = true;
            }
            let _ = reply.send(cancelled);
        }
        ActorCommand::Approve {
            request_id,
            choice,
            reply,
        } => {
            let res = match active.as_ref() {
                Some(at) => at.approvals.resolve(&request_id, choice),
                None => Err(if shared.approval_was_issued(&request_id) {
                    RuntimeError::Conflict(format!(
                        "approval request {request_id} is no longer pending (the turn ended, was cancelled, or expired after restart)"
                    ))
                } else {
                    RuntimeError::NotFound(format!("approval request {request_id}"))
                }),
            };
            if res.is_ok() {
                let _ = shared.persist_runtime_state().await;
            }
            let _ = reply.send(res);
        }
        ActorCommand::AnswerQuestion {
            request_id,
            answer,
            reply,
        } => {
            let res = match active.as_ref() {
                Some(at) => at.questions.resolve(&request_id, answer),
                None => Err(if shared.question_was_issued(&request_id) {
                    RuntimeError::Conflict(format!(
                        "question request {request_id} is no longer pending (the turn ended, was cancelled, or expired after restart)"
                    ))
                } else {
                    RuntimeError::NotFound(format!("question request {request_id}"))
                }),
            };
            if res.is_ok() {
                let _ = shared.persist_runtime_state().await;
            }
            let _ = reply.send(res);
        }
        ActorCommand::SetMode { mode, reply } => {
            let _gate = shared.mode_gate.lock().await;
            let res = shared.update_meta(|m| m.mode = mode).await.map(|_| {
                shared.bump_policy_version();
                // Pending approvals were authorized under the previous mode;
                // invalidate them so a downgrade (e.g. to Plan) cannot proceed
                // on a stale grant.
                if let Some(at) = active.as_ref() {
                    at.approvals.cancel_all();
                }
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
                let info = shared.inner.providers.resolve_model(&provider, &model)?;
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
        ActorCommand::EditQueued {
            queue_id,
            text,
            expected_revision,
            reply,
        } => {
            let steering = active.as_ref().map(|a| a.steering.clone());
            let res = commit_edit_queued(
                shared,
                &queue_id,
                text,
                expected_revision,
                steering.as_ref(),
            )
            .await;
            let _ = reply.send(res);
        }
        ActorCommand::RemoveQueued {
            queue_id,
            expected_revision,
            reply,
        } => {
            let steering = active.as_ref().map(|a| a.steering.clone());
            let res =
                commit_remove_queued(shared, &queue_id, expected_revision, steering.as_ref()).await;
            let _ = reply.send(res);
        }
        ActorCommand::ClearQueue {
            expected_revision,
            reply,
        } => {
            let steering = active.as_ref().map(|a| a.steering.clone());
            let res = commit_clear_queue(shared, expected_revision, steering.as_ref()).await;
            let _ = reply.send(res);
        }
        ActorCommand::GetRuns { reply } => {
            let runs = shared.state.lock().unwrap().runs.clone();
            let _ = reply.send(runs);
        }
        ActorCommand::RetryRun {
            turn_id,
            confirm_side_effects,
            reply,
        } => {
            if active.is_some() {
                let _ = reply.send(Err(RuntimeError::Busy(
                    "session is busy with an active turn".into(),
                )));
                return false;
            }
            let target = shared
                .state
                .lock()
                .unwrap()
                .runs
                .iter()
                .find(|r| r.turn_id == turn_id)
                .cloned();
            let Some(run) = target else {
                let _ = reply.send(Err(RuntimeError::NotFound(format!("run {turn_id}"))));
                return false;
            };
            if run.status == RunStatus::Completed {
                let _ = reply.send(Err(RuntimeError::Conflict(format!(
                    "run {turn_id} already completed"
                ))));
                return false;
            }
            if run.side_effect_uncertain && !confirm_side_effects {
                let _ = reply.send(Err(RuntimeError::Conflict(format!(
                    "run {turn_id} was interrupted during a side-effecting tool call; verify external state and pass confirm_side_effects=true to retry"
                ))));
                return false;
            }
            match start_durable_turn(
                shared,
                run_slots,
                run.text,
                run.images,
                "retry",
                None,
                None,
                Some(turn_id),
                run.output_schema,
            )
            .await
            {
                Ok(at) => {
                    let tid = at.turn_id.clone();
                    *active = Some(at);
                    let _ = reply.send(Ok(SubmitOutcome::started(tid)));
                }
                Err(e) => {
                    let _ = reply.send(Err(e));
                }
            }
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
            shared.bg_shells.kill_all().await;
            let _ = reply.send(());
            return true;
        }
    }
    false
}

async fn commit_queue_submission(
    shared: &Arc<SharedSession>,
    text: String,
    images: Vec<InputImage>,
    durable: bool,
    idempotency_key: Option<String>,
    digest: String,
    output_schema: Option<serde_json::Value>,
) -> Result<SubmitOutcome, RuntimeError> {
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    let now = now_ms();
    let sid = shared.session_id();
    let input = QueuedInput {
        id: QueueId::new().0,
        text,
        images,
        created_at: now,
        durable,
        idempotency_key: idempotency_key.clone(),
        output_schema,
    };
    let outcome = SubmitOutcome::queued(input.id.clone());
    let idem_rec = idempotency_key.map(|key| IdempotencyRecord {
        key,
        request_digest: digest,
        outcome: outcome.clone(),
        created_at: now,
    });
    let _guard = shared.persist.lock().await;
    let mut candidate_rt = shared.snapshot_runtime_state();
    candidate_rt.queue.followups.push(input.clone());
    candidate_rt.queue.revision += 1;
    let ev = shared.hub.allocate(
        &sid,
        None,
        EventPayload::QueueUpdated {
            queue: candidate_rt.queue.clone(),
        },
    );
    candidate_rt.last_seq = candidate_rt.last_seq.max(ev.seq);
    if let Some(ref rec) = idem_rec {
        candidate_rt
            .idempotency
            .insert(rec.key.clone(), rec.clone());
    }
    if let Err(e) = shared
        .inner
        .store
        .commit_submission(&sid, &candidate_rt, std::slice::from_ref(&ev))
        .await
    {
        shared.hub.discard_allocated(&[ev.seq]);
        return Err(e.into());
    }
    {
        let mut st = shared.state.lock().unwrap();
        st.queue = candidate_rt.queue;
        if let Some(rec) = idem_rec {
            st.idempotency.insert(rec.key.clone(), rec);
        }
        st.last_activity_ms = now;
    }
    let published = shared.hub.publish_allocated(ev);
    shared
        .inner
        .audit
        .record_event(&sid, None, &published.payload);
    Ok(outcome)
}

async fn commit_steer_submission(
    shared: &Arc<SharedSession>,
    steering: &Arc<StdMutex<VecDeque<QueuedInput>>>,
    text: String,
    idempotency_key: Option<String>,
    digest: String,
) -> Result<SubmitOutcome, RuntimeError> {
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    let now = now_ms();
    let sid = shared.session_id();
    let input = QueuedInput {
        id: QueueId::new().0,
        text: text.clone(),
        images: Vec::new(),
        created_at: now,
        durable: false,
        idempotency_key: idempotency_key.clone(),
        output_schema: None,
    };
    let outcome = SubmitOutcome::steered(input.id.clone());
    let idem_rec = idempotency_key.map(|key| IdempotencyRecord {
        key,
        request_digest: digest,
        outcome: outcome.clone(),
        created_at: now,
    });
    let _guard = shared.persist.lock().await;
    let mut candidate_rt = shared.snapshot_runtime_state();
    candidate_rt.queue.steering.push(input.clone());
    candidate_rt.queue.revision += 1;
    let ev1 = shared.hub.allocate(
        &sid,
        None,
        EventPayload::InputSteered {
            queue_id: input.id.clone(),
            text,
        },
    );
    let ev2 = shared.hub.allocate(
        &sid,
        None,
        EventPayload::QueueUpdated {
            queue: candidate_rt.queue.clone(),
        },
    );
    candidate_rt.last_seq = candidate_rt.last_seq.max(ev2.seq);
    if let Some(ref rec) = idem_rec {
        candidate_rt
            .idempotency
            .insert(rec.key.clone(), rec.clone());
    }
    if let Err(e) = shared
        .inner
        .store
        .commit_submission(&sid, &candidate_rt, &[ev1.clone(), ev2.clone()])
        .await
    {
        shared.hub.discard_allocated(&[ev1.seq, ev2.seq]);
        return Err(e.into());
    }
    steering.lock().unwrap().push_back(input);
    {
        let mut st = shared.state.lock().unwrap();
        st.queue = candidate_rt.queue;
        if let Some(rec) = idem_rec {
            st.idempotency.insert(rec.key.clone(), rec);
        }
        st.last_activity_ms = now;
    }
    let p1 = shared.hub.publish_allocated(ev1);
    let p2 = shared.hub.publish_allocated(ev2);
    shared.inner.audit.record_event(&sid, None, &p1.payload);
    shared.inner.audit.record_event(&sid, None, &p2.payload);
    Ok(outcome)
}

async fn commit_edit_queued(
    shared: &Arc<SharedSession>,
    queue_id: &str,
    text: String,
    expected_revision: Option<u64>,
    steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
) -> Result<QueueState, RuntimeError> {
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    if text.trim().is_empty() {
        return Err(RuntimeError::InvalidInput(
            "queued message text cannot be empty".into(),
        ));
    }
    let now = now_ms();
    let sid = shared.session_id();
    let _guard = shared.persist.lock().await;
    let mut candidate_rt = shared.snapshot_runtime_state();
    if let Some(exp) = expected_revision
        && candidate_rt.queue.revision != exp
    {
        return Err(RuntimeError::Conflict(format!(
            "queue revision mismatch: expected {exp}, actual {}",
            candidate_rt.queue.revision
        )));
    }
    let mut found = false;
    for item in &mut candidate_rt.queue.followups {
        if item.id == queue_id {
            item.text = text.clone();
            found = true;
            break;
        }
    }
    if !found {
        for item in &mut candidate_rt.queue.steering {
            if item.id == queue_id {
                item.text = text.clone();
                found = true;
                break;
            }
        }
    }
    if !found {
        return Err(RuntimeError::NotFound(format!("queue item {queue_id}")));
    }
    candidate_rt.queue.revision += 1;
    let ev = shared.hub.allocate(
        &sid,
        None,
        EventPayload::QueueUpdated {
            queue: candidate_rt.queue.clone(),
        },
    );
    candidate_rt.last_seq = candidate_rt.last_seq.max(ev.seq);
    if let Err(e) = shared
        .inner
        .store
        .commit_submission(&sid, &candidate_rt, std::slice::from_ref(&ev))
        .await
    {
        shared.hub.discard_allocated(&[ev.seq]);
        return Err(e.into());
    }
    let queue = {
        let mut st = shared.state.lock().unwrap();
        for item in &mut st.queue.followups {
            if item.id == queue_id {
                item.text = text.clone();
                break;
            }
        }
        for item in &mut st.queue.steering {
            if item.id == queue_id {
                item.text = text.clone();
                break;
            }
        }
        if let Some(s) = steering {
            let mut q = s.lock().unwrap();
            for item in q.iter_mut() {
                if item.id == queue_id {
                    item.text = text.clone();
                    break;
                }
            }
        }
        st.queue.revision = st.queue.revision.max(candidate_rt.queue.revision);
        st.last_activity_ms = now;
        st.queue.clone()
    };
    let published = shared.hub.publish_allocated(ev);
    shared
        .inner
        .audit
        .record_event(&sid, None, &published.payload);
    Ok(queue)
}

async fn commit_remove_queued(
    shared: &Arc<SharedSession>,
    queue_id: &str,
    expected_revision: Option<u64>,
    steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
) -> Result<(), RuntimeError> {
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    let now = now_ms();
    let sid = shared.session_id();
    let _guard = shared.persist.lock().await;
    let mut candidate_rt = shared.snapshot_runtime_state();
    if let Some(exp) = expected_revision
        && candidate_rt.queue.revision != exp
    {
        return Err(RuntimeError::Conflict(format!(
            "queue revision mismatch: expected {exp}, actual {}",
            candidate_rt.queue.revision
        )));
    }
    let b1 = candidate_rt.queue.steering.len();
    let b2 = candidate_rt.queue.followups.len();
    candidate_rt.queue.steering.retain(|x| x.id != queue_id);
    candidate_rt.queue.followups.retain(|x| x.id != queue_id);
    let in_steering_deque = steering
        .map(|s| s.lock().unwrap().iter().any(|x| x.id == queue_id))
        .unwrap_or(false);
    if candidate_rt.queue.steering.len() == b1
        && candidate_rt.queue.followups.len() == b2
        && !in_steering_deque
    {
        return Err(RuntimeError::NotFound(format!("queue item {queue_id}")));
    }
    candidate_rt.queue.revision += 1;
    let ev = shared.hub.allocate(
        &sid,
        None,
        EventPayload::QueueUpdated {
            queue: candidate_rt.queue.clone(),
        },
    );
    candidate_rt.last_seq = candidate_rt.last_seq.max(ev.seq);
    if let Err(e) = shared
        .inner
        .store
        .commit_submission(&sid, &candidate_rt, std::slice::from_ref(&ev))
        .await
    {
        shared.hub.discard_allocated(&[ev.seq]);
        return Err(e.into());
    }
    {
        let mut st = shared.state.lock().unwrap();
        st.queue.steering.retain(|x| x.id != queue_id);
        st.queue.followups.retain(|x| x.id != queue_id);
        if let Some(s) = steering {
            s.lock().unwrap().retain(|x| x.id != queue_id);
        }
        st.queue.revision = st.queue.revision.max(candidate_rt.queue.revision);
        st.last_activity_ms = now;
    }
    let published = shared.hub.publish_allocated(ev);
    shared
        .inner
        .audit
        .record_event(&sid, None, &published.payload);
    Ok(())
}

async fn commit_clear_queue(
    shared: &Arc<SharedSession>,
    expected_revision: Option<u64>,
    steering: Option<&Arc<StdMutex<VecDeque<QueuedInput>>>>,
) -> Result<QueueState, RuntimeError> {
    if let Some(err) = shared.persist_failure() {
        return Err(RuntimeError::Storage(format!(
            "session persistence failed earlier: {err}"
        )));
    }
    let now = now_ms();
    let sid = shared.session_id();
    let _guard = shared.persist.lock().await;
    let mut candidate_rt = shared.snapshot_runtime_state();
    if let Some(exp) = expected_revision
        && candidate_rt.queue.revision != exp
    {
        return Err(RuntimeError::Conflict(format!(
            "queue revision mismatch: expected {exp}, actual {}",
            candidate_rt.queue.revision
        )));
    }
    candidate_rt.queue.steering.clear();
    candidate_rt.queue.followups.clear();
    candidate_rt.queue.revision += 1;
    let ev = shared.hub.allocate(
        &sid,
        None,
        EventPayload::QueueUpdated {
            queue: candidate_rt.queue.clone(),
        },
    );
    candidate_rt.last_seq = candidate_rt.last_seq.max(ev.seq);
    if let Err(e) = shared
        .inner
        .store
        .commit_submission(&sid, &candidate_rt, std::slice::from_ref(&ev))
        .await
    {
        shared.hub.discard_allocated(&[ev.seq]);
        return Err(e.into());
    }
    let queue = {
        let mut st = shared.state.lock().unwrap();
        if let Some(s) = steering {
            s.lock().unwrap().clear();
        }
        st.queue.steering.clear();
        st.queue.followups.clear();
        st.queue.revision = st.queue.revision.max(candidate_rt.queue.revision);
        st.last_activity_ms = now;
        st.queue.clone()
    };
    let published = shared.hub.publish_allocated(ev);
    shared
        .inner
        .audit
        .record_event(&sid, None, &published.payload);
    Ok(queue)
}

fn current_turn(active: &Option<ActiveTurn>) -> Option<TurnId> {
    active.as_ref().map(|a| a.turn_id.clone())
}

fn hydrate_file_state_cache(
    cache: &crate::tools::fs::FileStateCache,
    workspace: &Path,
    path: &[&SessionEntry],
) {
    for entry in path {
        let SessionEntryKind::Item { item } = &entry.kind else {
            continue;
        };
        let ItemKind::ToolCall {
            name,
            arguments,
            is_error: false,
            file_changes,
            ..
        } = &item.kind
        else {
            continue;
        };
        if !matches!(name.as_str(), "read" | "write" | "edit") {
            continue;
        }
        let Some(raw_path) = arguments.get("path").and_then(|p| p.as_str()) else {
            continue;
        };
        let Ok((full, rel)) = crate::tools::fs::resolve_workspace_path(workspace, raw_path) else {
            continue;
        };
        if !full.is_file() {
            continue;
        }
        let Ok(bytes) = std::fs::read(&full) else {
            continue;
        };
        if let Some(expected_after) = file_changes
            .iter()
            .find(|fc| fc.path == rel)
            .and_then(|fc| fc.after_hash.as_deref())
            && sha256_hex(&bytes) != expected_after
        {
            // File was modified externally on disk after this persisted mutation;
            // leave unseeded (or stale) so staleness protection catches it.
            continue;
        }
        let mtime = std::fs::metadata(&full)
            .ok()
            .and_then(|m| m.modified().ok());
        if name == "read" {
            let is_partial = arguments.get("offset").is_some()
                || arguments.get("limit").is_some()
                || arguments.get("select").is_some();
            cache.record_read(full, rel, &bytes, mtime, is_partial, false);
        } else {
            cache.record_write(full, rel, &bytes, mtime);
        }
    }
}

// ---------------------------------------------------------------------------
// Rewind
// ---------------------------------------------------------------------------

async fn rewind_session(
    shared: &Arc<SharedSession>,
    target: &EntryId,
) -> Result<SessionSnapshot, RuntimeError> {
    let _guard = shared.persist.lock().await;
    let (entries, meta) = {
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
    let session_id = meta.id.clone();
    let fs = crate::safe_fs::SafeWorkspace::new(Path::new(&meta.cwd))
        .map_err(RuntimeError::InvalidInput)?;
    let discarded: Vec<&SessionEntry> = path[idx..].to_vec();
    let outcome = crate::rewind::apply_rewind(
        shared.inner.store.as_ref(),
        &fs,
        &session_id,
        &meta,
        &discarded,
        new_leaf,
    )
    .await?;
    let new_meta = outcome.new_meta;
    {
        let mut st = shared.state.lock().unwrap();
        st.meta = new_meta.clone();
        let (new_items, est, window) = {
            let path2 = active_path(&st.entries, st.meta.leaf.as_ref());
            let items: Vec<Item> = path2.iter().filter_map(|e| e.as_item()).collect();
            let msgs = build_messages(&path2);
            let est = crate::provider::estimate_tokens_messages(&[], &msgs);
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
    {
        shared.file_state_cache.clear();
        let st = shared.state.lock().unwrap();
        let path2 = active_path(&st.entries, st.meta.leaf.as_ref());
        hydrate_file_state_cache(&shared.file_state_cache, Path::new(&st.meta.cwd), &path2);
    }
    shared.emit(None, EventPayload::ResyncRequired { oldest_seq: 0 });
    shared.emit(None, EventPayload::Notice {
        level: NoticeLevel::Info,
        message: format!("Rewound conversation and restored {} file(s). Unchanged shell side effects are not reverted.", outcome.restored_files),
    });
    Ok(shared.snapshot())
}
