pub mod fs;
pub mod mcp;
pub mod misc;
pub mod shell;
pub mod web;

use async_trait::async_trait;
use ris_protocol::{
    CallId, PermissionDescriptor, SessionId, TodoItem, ToolOutput, ToolPresentation, ToolSpec,
    TurnId,
};
use ris_sandbox::Sandbox;
use ris_skills::SkillRegistry;
use serde::de::DeserializeOwned;
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

pub type ProgressFn = Arc<dyn Fn(&str) + Send + Sync>;

#[derive(Clone, Debug)]
pub struct SubagentRequest {
    pub description: String,
    pub prompt: String,
    pub read_only: bool,
    pub depth: u32,
}

/// Services the runtime provides to tools without coupling tools to the actor.
#[async_trait]
pub trait ToolHost: Send + Sync {
    async fn set_todos(&self, todos: Vec<TodoItem>) -> Result<(), String>;
    async fn spawn_subagent(
        &self,
        req: SubagentRequest,
        progress: ProgressFn,
        cancel: CancellationToken,
    ) -> Result<String, String>;
    async fn ask_user(&self, question: String, options: Vec<String>) -> Result<String, String>;
    async fn spill(&self, name: &str, data: &[u8]) -> Result<String, String>;
}

#[derive(Clone)]
pub struct ToolContext {
    pub workspace: PathBuf,
    pub cwd: PathBuf,
    pub session_id: SessionId,
    pub call_id: CallId,
    pub turn_id: TurnId,
    pub cancel: CancellationToken,
    pub sandbox: Arc<dyn Sandbox>,
    pub skills: Arc<SkillRegistry>,
    pub host: Arc<dyn ToolHost>,
    pub progress: ProgressFn,
    pub depth: u32,
    pub allow_private_network: bool,
}

impl ToolContext {
    pub fn progress(&self, message: impl AsRef<str>) {
        (self.progress)(message.as_ref());
    }
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_cancelled()
    }
}

/// A file mutation carrying raw bytes for content-addressed snapshots.
#[derive(Clone, Debug)]
pub struct FileMutationData {
    /// Path relative to the workspace root, using `/` separators.
    pub path: String,
    pub before: Option<Vec<u8>>,
    pub after: Option<Vec<u8>>,
    pub added: u32,
    pub removed: u32,
}

#[derive(Clone, Debug)]
pub struct ToolOutcome {
    pub output: ToolOutput,
    pub mutations: Vec<FileMutationData>,
}

impl ToolOutcome {
    pub fn ok(content: impl Into<String>, presentation: ToolPresentation) -> Self {
        Self {
            output: ToolOutput {
                content: content.into(),
                is_error: false,
                presentation: Some(presentation),
            },
            mutations: Vec::new(),
        }
    }

    pub fn error(content: impl Into<String>, presentation: ToolPresentation) -> Self {
        Self {
            output: ToolOutput {
                content: content.into(),
                is_error: true,
                presentation: Some(presentation),
            },
            mutations: Vec::new(),
        }
    }

    pub fn with_mutations(mut self, mutations: Vec<FileMutationData>) -> Self {
        self.mutations = mutations;
        self
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum ToolError {
    #[error("invalid arguments: {0}")]
    InvalidArgs(String),
    #[error("{0}")]
    Failed(String),
    #[error("cancelled")]
    Cancelled,
}

impl ToolError {
    pub fn is_cancelled(&self) -> bool {
        matches!(self, ToolError::Cancelled)
    }
}

pub fn parse_args<T: DeserializeOwned>(args: &Value) -> Result<T, ToolError> {
    if args.is_null() {
        return Err(ToolError::InvalidArgs(
            "arguments were null (invalid or incomplete JSON)".into(),
        ));
    }
    serde_json::from_value::<T>(args.clone()).map_err(|e| ToolError::InvalidArgs(e.to_string()))
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn spec(&self) -> ToolSpec;
    fn permission(&self, args: &Value) -> PermissionDescriptor;
    fn concurrency_safe(&self, args: &Value) -> bool {
        self.permission(args).effect.is_read_only()
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError>;
}

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.spec().name, tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn contains(&self, name: &str) -> bool {
        self.tools.contains_key(name)
    }

    pub fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = self.tools.keys().cloned().collect();
        names.sort();
        names
    }

    /// Model-facing specs in a stable (name-sorted) order for prompt caching.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.values().map(|t| t.spec()).collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Register built-in coding/agent tools.
    pub fn with_builtins() -> Self {
        let mut r = Self::new();
        r.register(Arc::new(fs::ReadTool));
        r.register(Arc::new(fs::WriteTool));
        r.register(Arc::new(fs::EditTool));
        r.register(Arc::new(fs::LsTool));
        r.register(Arc::new(fs::GlobTool));
        r.register(Arc::new(fs::GrepTool));
        r.register(Arc::new(shell::ShellTool));
        r.register(Arc::new(web::WebFetchTool));
        r.register(Arc::new(misc::UpdatePlanTool));
        r.register(Arc::new(misc::UseSkillTool));
        r.register(Arc::new(misc::TaskTool));
        r.register(Arc::new(misc::AskUserTool));
        r
    }
}

/// Split text into head + tail with a middle omission marker when over `budget` bytes.
/// Returns (text, omitted_bytes).
pub fn head_tail_bytes(text: &str, budget: usize) -> (String, usize) {
    if text.len() <= budget {
        return (text.to_string(), 0);
    }
    let half = budget / 2;
    let mut head_end = half.min(text.len());
    while head_end > 0 && !text.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = text.len().saturating_sub(half);
    while tail_start < text.len() && !text.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    let omitted = tail_start.saturating_sub(head_end);
    (
        format!(
            "{}\n… [{} bytes omitted] …\n{}",
            &text[..head_end],
            omitted,
            &text[tail_start..]
        ),
        omitted,
    )
}

pub fn human_bytes(n: usize) -> String {
    if n < 1024 {
        format!("{n} B")
    } else if n < 1024 * 1024 {
        format!("{:.1} KB", n as f64 / 1024.0)
    } else {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    }
}
