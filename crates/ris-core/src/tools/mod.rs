mod ast;
mod browser;
pub mod fs;
pub mod git;
pub mod json_select;
pub mod mcp;
pub mod misc;
pub mod patch;
pub mod shell;
pub mod web;

use crate::provider::ToolSpec;
use crate::sandbox::Sandbox;
use crate::skills::SkillRegistry;
use async_trait::async_trait;
use ris_wire::{
    CallId, InputImage, SessionId, TodoItem, ToolEffect, ToolPresentation, ToolPreset, TurnId,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

/// The normalized result of a tool call: text for the model, an error flag,
/// optional presentation metadata for UIs, and optional images.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<ToolPresentation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<InputImage>,
}

/// What a tool call is about to do, as declared by the tool before policy
/// evaluation. `target` is matched against allow/deny patterns: a command
/// string for shell, a relative path for file tools, or the tool name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDescriptor {
    pub effect: ToolEffect,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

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
    /// Search deferred MCP tools and load their schemas for this session.
    async fn search_deferred_tools(
        &self,
        _query: &str,
        _server: Option<&str>,
    ) -> Result<String, String> {
        Err("deferred tool search is not available".into())
    }
    /// Search across persisted workspace sessions.
    async fn search_sessions(&self, _query: &str, _limit: usize) -> Result<String, String> {
        Err("session search is not available".into())
    }
    /// Publish a workspace file as a downloadable session output artifact.
    async fn publish_artifact(
        &self,
        _path: &str,
        _name: Option<&str>,
        _content_type: Option<&str>,
    ) -> Result<String, String> {
        Err("artifact publishing is not available".into())
    }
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
    /// Optional read-only directory holding session spill outputs (`[full output: ...]`).
    pub spill_dir: Option<PathBuf>,
    /// Optional session-scoped file state cache enforcing read-before-edit/overwrite.
    pub file_state_cache: Option<Arc<fs::FileStateCache>>,
    /// Optional session-scoped background shell process manager.
    pub bg_shells: Option<Arc<shell::BackgroundShellManager>>,
    /// Allowed host names for the `browser` tool (configured via `sandbox.browser_domains` or `RIS_BROWSER_DOMAINS`).
    pub browser_domains: Vec<String>,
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
                images: Vec::new(),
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
                images: Vec::new(),
            },
            mutations: Vec::new(),
        }
    }

    pub fn with_mutations(mut self, mutations: Vec<FileMutationData>) -> Self {
        self.mutations = mutations;
        self
    }

    pub fn with_images(mut self, images: Vec<InputImage>) -> Self {
        self.output.images = images;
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
    /// Additional target paths/operands that must also be checked by
    /// `PolicyEngine` (e.g. secondary targets in `apply_patch` or both `src`
    /// and `dst` in `move_file`).
    fn extra_permission_targets(&self, _args: &Value) -> Vec<String> {
        Vec::new()
    }
    /// Whether this invocation must prompt for explicit approval in non-yolo
    /// modes (e.g. interactive PTY sessions and `write_stdin`).
    fn requires_explicit_approval(&self, _args: &Value) -> bool {
        false
    }
    fn concurrency_safe(&self, args: &Value) -> bool {
        self.permission(args).effect.is_read_only()
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError>;
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ToolTier {
    Builtin,
    EagerMcp,
    DeferredMcp(String),
}

impl ToolTier {
    fn rank(&self) -> u8 {
        match self {
            ToolTier::Builtin => 0,
            ToolTier::EagerMcp => 1,
            ToolTier::DeferredMcp(_) => 2,
        }
    }
}

#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
    tiers: HashMap<String, ToolTier>,
    /// Deferred tools (name -> server) whose schemas are hidden until the model
    /// discovers them via `mcp_search_tools`.
    deferred: HashMap<String, String>,
    /// Ownership map (tool_name -> mcp_server) for dynamic per-server refresh.
    mcp_owners: HashMap<String, String>,
}

impl ToolRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a built-in (or host-provided) tool in the invariant prefix tier.
    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.deferred.remove(&name);
        self.mcp_owners.remove(&name);
        self.tiers.insert(name.clone(), ToolTier::Builtin);
        self.tools.insert(name, tool);
    }

    /// Register an eager MCP tool in the middle tier (after built-ins, before
    /// session-discovered deferred MCP tools).
    pub fn register_eager_mcp(&mut self, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        self.deferred.remove(&name);
        self.tiers.insert(name.clone(), ToolTier::EagerMcp);
        self.tools.insert(name, tool);
    }

    /// Register an eager MCP tool owned by `server` so dynamic `list_changed`
    /// refreshes can cleanly replace that server's tools.
    pub fn register_eager_mcp_for_server(
        &mut self,
        server: impl Into<String>,
        tool: Arc<dyn Tool>,
    ) {
        let name = tool.spec().name;
        self.deferred.remove(&name);
        self.mcp_owners.insert(name.clone(), server.into());
        self.tiers.insert(name.clone(), ToolTier::EagerMcp);
        self.tools.insert(name, tool);
    }

    /// Register a deferred MCP tool whose schema is withheld until discovered,
    /// and placed at the tail tier when loaded so built-in and eager MCP prefix
    /// caches are never invalidated mid-session.
    pub fn register_deferred(&mut self, server: impl Into<String>, tool: Arc<dyn Tool>) {
        let name = tool.spec().name;
        let server = server.into();
        self.deferred.insert(name.clone(), server.clone());
        self.mcp_owners.insert(name.clone(), server.clone());
        self.tiers
            .insert(name.clone(), ToolTier::DeferredMcp(server));
        self.tools.insert(name, tool);
    }

    /// Remove all MCP tools currently owned by `server`.
    pub fn remove_mcp_server(&mut self, server: &str) {
        let owned: Vec<String> = self
            .mcp_owners
            .iter()
            .filter(|(_, owner)| owner.as_str() == server)
            .map(|(name, _)| name.clone())
            .collect();
        for name in owned {
            self.mcp_owners.remove(&name);
            self.deferred.remove(&name);
            self.tiers.remove(&name);
            self.tools.remove(&name);
        }
    }

    /// Remove a single registered tool by name (used when dynamic MCP helper
    /// capabilities disappear after `list_changed`).
    pub fn remove(&mut self, name: &str) {
        self.mcp_owners.remove(name);
        self.deferred.remove(name);
        self.tiers.remove(name);
        self.tools.remove(name);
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

    pub fn is_deferred(&self, name: &str) -> bool {
        self.deferred.contains_key(name)
    }

    pub fn has_deferred(&self) -> bool {
        !self.deferred.is_empty()
    }

    /// Concise catalog note listing deferred MCP servers and their tool names so
    /// the model knows what is discoverable via `mcp_search_tools`.
    pub fn deferred_catalog_note(&self) -> Option<String> {
        if self.deferred.is_empty() {
            return None;
        }
        let mut by_server: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for (tool_name, server_name) in &self.deferred {
            by_server
                .entry(server_name.as_str())
                .or_default()
                .push(tool_name.as_str());
        }
        let mut out = String::from(
            "## Deferred MCP tools\nThe following MCP servers have deferred tools (call `mcp_search_tools` to load schemas before calling them):",
        );
        for (srv, mut tool_names) in by_server {
            tool_names.sort_unstable();
            out.push_str(&format!("\n- `{srv}`: {}", tool_names.join(", ")));
        }
        Some(out)
    }

    fn tier_rank(&self, name: &str) -> u8 {
        self.tiers.get(name).map(ToolTier::rank).unwrap_or(0)
    }

    /// Model-facing specs in partitioned (Builtin -> EagerMcp -> DeferredMcp) order.
    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self.tools.values().map(|t| t.spec()).collect();
        specs.sort_by(|a, b| {
            self.tier_rank(&a.name)
                .cmp(&self.tier_rank(&b.name))
                .then_with(|| a.name.cmp(&b.name))
        });
        specs
    }

    /// Visible specs for a step: built-in tools sorted alphabetically, followed
    /// by eager MCP tools sorted alphabetically, followed by discovered deferred
    /// MCP tools sorted alphabetically at the tail.
    pub fn specs_with_discovered(&self, discovered: &HashSet<String>) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .tools
            .iter()
            .filter(|(name, _)| !self.deferred.contains_key(*name) || discovered.contains(*name))
            .map(|(_, t)| t.spec())
            .collect();
        specs.sort_by(|a, b| {
            self.tier_rank(&a.name)
                .cmp(&self.tier_rank(&b.name))
                .then_with(|| a.name.cmp(&b.name))
        });
        specs
    }

    /// All deferred tool specs, sorted by name.
    pub fn deferred_specs(&self) -> Vec<ToolSpec> {
        let mut specs: Vec<ToolSpec> = self
            .deferred
            .keys()
            .filter_map(|name| self.tools.get(name).map(|t| t.spec()))
            .collect();
        specs.sort_by(|a, b| a.name.cmp(&b.name));
        specs
    }

    /// Search deferred tools by whitespace-separated query terms matched
    /// against name, description and server name. Returns `(matched, total)`.
    pub fn search_deferred_specs(
        &self,
        query: &str,
        server: Option<&str>,
    ) -> (Vec<ToolSpec>, usize) {
        let terms: Vec<String> = query
            .to_lowercase()
            .split_whitespace()
            .map(str::to_string)
            .collect();
        let mut matched: Vec<ToolSpec> = Vec::new();
        let mut total = 0usize;
        for (name, tool) in &self.tools {
            let Some(srv) = self.deferred.get(name) else {
                continue;
            };
            if let Some(filter) = server
                && !srv.eq_ignore_ascii_case(filter.trim())
            {
                continue;
            }
            total += 1;
            let spec = tool.spec();
            if terms.is_empty() {
                matched.push(spec);
                continue;
            }
            let haystack = format!(
                "{} {} {} {}",
                spec.name,
                spec.description,
                srv,
                spec.name.replace('_', " ")
            )
            .to_lowercase();
            if terms.iter().all(|t| haystack.contains(t)) {
                matched.push(spec);
            }
        }
        matched.sort_by(|a, b| a.name.cmp(&b.name));
        (matched, total)
    }

    /// Register built-in coding/agent tools.
    pub fn with_builtins() -> Self {
        Self::for_preset(ToolPreset::Coding)
    }

    /// Assemble a `ToolRegistry` for the requested preset.
    pub fn for_preset(preset: ToolPreset) -> Self {
        let mut r = Self::new();
        match preset {
            ToolPreset::Custom => {}
            ToolPreset::Minimal => {
                r.register(Arc::new(misc::AskUserTool));
            }
            ToolPreset::Research => {
                r.register(Arc::new(fs::ReadTool));
                r.register(Arc::new(fs::LsTool));
                r.register(Arc::new(fs::GlobTool));
                r.register(Arc::new(fs::GrepTool));
                r.register(Arc::new(web::WebFetchTool));
                r.register(Arc::new(web::WebSearchTool));
                r.register(Arc::new(misc::SearchSessionsTool));
                r.register(Arc::new(misc::AskUserTool));
                r.register(Arc::new(misc::TaskTool));
            }
            ToolPreset::Office => {
                r.register(Arc::new(fs::ReadTool));
                r.register(Arc::new(fs::WriteTool));
                r.register(Arc::new(fs::EditTool));
                r.register(Arc::new(fs::DeleteFileTool));
                r.register(Arc::new(fs::MoveFileTool));
                r.register(Arc::new(patch::ApplyPatchTool));
                r.register(Arc::new(fs::LsTool));
                r.register(Arc::new(fs::GlobTool));
                r.register(Arc::new(browser::Browser));
                r.register(Arc::new(shell::ShellTool));
                r.register(Arc::new(shell::ShellOutputTool));
                r.register(Arc::new(shell::ShellKillTool));
                #[cfg(unix)]
                r.register(Arc::new(shell::WriteStdinTool));
                r.register(Arc::new(web::WebFetchTool));
                r.register(Arc::new(web::WebSearchTool));
                r.register(Arc::new(misc::UpdatePlanTool));
                r.register(Arc::new(misc::UseSkillTool));
                r.register(Arc::new(misc::SearchSessionsTool));
                r.register(Arc::new(misc::PublishArtifactTool));
                r.register(Arc::new(crate::memory::MemoryTool::default_tool()));
                r.register(Arc::new(misc::TaskTool));
                r.register(Arc::new(misc::AskUserTool));
            }
            ToolPreset::Coding => {
                r.register(Arc::new(fs::ReadTool));
                r.register(Arc::new(fs::WriteTool));
                r.register(Arc::new(fs::EditTool));
                r.register(Arc::new(fs::DeleteFileTool));
                r.register(Arc::new(fs::MoveFileTool));
                r.register(Arc::new(patch::ApplyPatchTool));
                r.register(Arc::new(fs::LsTool));
                r.register(Arc::new(fs::GlobTool));
                r.register(Arc::new(fs::GrepTool));
                r.register(Arc::new(git::GitStatusTool));
                r.register(Arc::new(git::GitDiffTool));
                r.register(Arc::new(git::GitLogTool));
                r.register(Arc::new(git::GitInspectTool));
                r.register(Arc::new(ast::AstSearch));
                r.register(Arc::new(browser::Browser));
                r.register(Arc::new(shell::ShellTool));
                r.register(Arc::new(shell::ShellOutputTool));
                r.register(Arc::new(shell::ShellKillTool));
                #[cfg(unix)]
                r.register(Arc::new(shell::WriteStdinTool));
                r.register(Arc::new(web::WebFetchTool));
                r.register(Arc::new(web::WebSearchTool));
                r.register(Arc::new(misc::UpdatePlanTool));
                r.register(Arc::new(misc::UseSkillTool));
                r.register(Arc::new(misc::SearchSessionsTool));
                r.register(Arc::new(misc::PublishArtifactTool));
                r.register(Arc::new(crate::memory::MemoryTool::default_tool()));
                r.register(Arc::new(misc::TaskTool));
                r.register(Arc::new(misc::AskUserTool));
            }
        }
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

#[cfg(test)]
mod tests {
    use super::*;
    use ris_wire::ToolEffect;
    use serde_json::Value;

    struct FakeTool {
        name: String,
        description: String,
    }

    #[async_trait]
    impl Tool for FakeTool {
        fn spec(&self) -> ToolSpec {
            ToolSpec {
                name: self.name.clone(),
                description: self.description.clone(),
                input_schema: serde_json::json!({"type": "object"}),
            }
        }

        fn permission(&self, _args: &Value) -> PermissionDescriptor {
            PermissionDescriptor {
                effect: ToolEffect::External,
                summary: self.name.clone(),
                target: Some(self.name.clone()),
                preview: None,
            }
        }

        async fn execute(
            &self,
            _args: Value,
            _ctx: &ToolContext,
        ) -> Result<ToolOutcome, ToolError> {
            Err(ToolError::Failed("unused".into()))
        }
    }

    fn fake(name: &str, description: &str) -> Arc<dyn Tool> {
        Arc::new(FakeTool {
            name: name.into(),
            description: description.into(),
        })
    }

    #[test]
    fn deferred_tools_stay_at_tail_preserving_builtin_and_eager_prefix_cache() {
        let mut reg = ToolRegistry::new();
        reg.register(fake("write", "write files"));
        reg.register(fake("edit", "edit files"));
        reg.register(fake("read", "read files"));
        reg.register_eager_mcp(fake("mcp__alpha__ping", "Ping alpha"));
        reg.register_deferred(
            "evalmock",
            fake("mcp__evalmock__lookup_record", "Look up a payroll record"),
        );
        reg.register_deferred(
            "other",
            fake("mcp__other__sum_values", "Sum numeric values"),
        );
        assert!(reg.has_deferred());
        assert!(reg.is_deferred("mcp__evalmock__lookup_record"));

        let note = reg.deferred_catalog_note().expect("deferred catalog note");
        assert!(note.contains("evalmock"));
        assert!(note.contains("mcp__evalmock__lookup_record"));
        assert!(note.contains("mcp__other__sum_values"));

        let none = HashSet::new();
        let visible_before = reg.specs_with_discovered(&none);
        assert_eq!(
            visible_before
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec!["edit", "read", "write", "mcp__alpha__ping"]
        );

        // Discovering `mcp__evalmock__lookup_record` MUST append at the tail,
        // never inserting before `read`/`write`!
        let mut found = HashSet::new();
        found.insert("mcp__evalmock__lookup_record".to_string());
        let visible_after = reg.specs_with_discovered(&found);
        assert_eq!(
            visible_after
                .iter()
                .map(|s| s.name.as_str())
                .collect::<Vec<_>>(),
            vec![
                "edit",
                "read",
                "write",
                "mcp__alpha__ping",
                "mcp__evalmock__lookup_record"
            ]
        );

        let (matched, total) = reg.search_deferred_specs("payroll record", None);
        assert_eq!(total, 2);
        assert_eq!(matched.len(), 1);
        assert_eq!(matched[0].name, "mcp__evalmock__lookup_record");
        let (matched, total) = reg.search_deferred_specs("", Some("other"));
        assert_eq!(total, 1);
        assert_eq!(matched[0].name, "mcp__other__sum_values");
        let (matched, _) = reg.search_deferred_specs("no-such-thing", None);
        assert!(matched.is_empty());
    }
}
