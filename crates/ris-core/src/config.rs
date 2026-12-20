use crate::hooks::HookConfig;
use ris_mcp::McpServerConfig;
use ris_protocol::{ModelInfo, PermissionMode};
use ris_provider::anthropic::{
    AnthropicAuth, AnthropicConfig, AnthropicProvider, default_anthropic_models,
};
use ris_provider::openai_chat::{MaxTokensField, OpenAiChatConfig, OpenAiChatProvider};
use ris_provider::{MockProvider, ProviderRegistry};
use ris_sandbox::SandboxMode;
use serde::Deserialize;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Debug, Clone, thiserror::Error)]
pub enum ConfigError {
    #[error("config file error: {0}")]
    Io(String),
    #[error("invalid config: {0}")]
    Parse(String),
    #[error("provider `{provider}` is not configured or has no credentials ({hint})")]
    ProviderUnavailable { provider: String, hint: String },
    #[error("unknown model `{model}` for provider `{provider}` (available: {available})")]
    UnknownModel {
        provider: String,
        model: String,
        available: String,
    },
    #[error("invalid configuration: {0}")]
    Invalid(String),
}

#[derive(Clone, Debug, Default)]
pub struct CliOverrides {
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_key: Option<String>,
    pub base_url: Option<String>,
    pub mode: Option<PermissionMode>,
    pub workspace: Option<String>,
    pub data_dir: Option<String>,
    pub config_file: Option<String>,
    pub sandbox_mode: Option<String>,
    pub max_steps: Option<u32>,
    pub yolo: bool,
    pub extra_writable: Vec<String>,
    /// Explicitly trust executable project config (hooks and local stdio MCP
    /// servers) in `.ris/config.toml` for the current workspace and record its
    /// digest in the trust store.
    pub trust_project: bool,
}

const TRUST_STORE_FILE: &str = "trusted_projects.json";

/// Compute the SHA-256 hex digest of a project config file.
pub fn project_config_digest(project_file: &Path) -> Result<String, ConfigError> {
    let bytes = std::fs::read(project_file)
        .map_err(|e| ConfigError::Io(format!("{}: {e}", project_file.display())))?;
    Ok(ris_store::sha256_hex(&bytes))
}

fn canonical_workspace_key(workspace: &Path) -> String {
    workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf())
        .to_string_lossy()
        .to_string()
}

fn read_trust_store(data_dir: &Path) -> BTreeMap<String, String> {
    let path = data_dir.join(TRUST_STORE_FILE);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return BTreeMap::new();
    };
    serde_json::from_str(&raw).unwrap_or_default()
}

fn write_trust_store(data_dir: &Path, map: &BTreeMap<String, String>) -> Result<(), ConfigError> {
    std::fs::create_dir_all(data_dir)
        .map_err(|e| ConfigError::Io(format!("{}: {e}", data_dir.display())))?;
    let path = data_dir.join(TRUST_STORE_FILE);
    let tmp = data_dir.join(format!("{TRUST_STORE_FILE}.tmp-{}", std::process::id()));
    let body = serde_json::to_vec_pretty(map)
        .map_err(|e| ConfigError::Io(format!("serialize trust store: {e}")))?;
    std::fs::write(&tmp, body).map_err(|e| ConfigError::Io(format!("{}: {e}", tmp.display())))?;
    std::fs::rename(&tmp, &path)
        .map_err(|e| ConfigError::Io(format!("{}: {e}", path.display())))?;
    Ok(())
}

fn trust_project_bytes(
    data_dir: &Path,
    workspace: &Path,
    bytes: &[u8],
) -> Result<String, ConfigError> {
    let digest = ris_store::sha256_hex(bytes);
    let key = canonical_workspace_key(workspace);
    let mut map = read_trust_store(data_dir);
    map.insert(key, digest.clone());
    write_trust_store(data_dir, &map)?;
    Ok(digest)
}

fn is_project_trusted_bytes(data_dir: &Path, workspace: &Path, bytes: &[u8]) -> bool {
    let digest = ris_store::sha256_hex(bytes);
    let key = canonical_workspace_key(workspace);
    let map = read_trust_store(data_dir);
    map.get(&key).is_some_and(|stored| stored == &digest)
}

/// Record trust for `workspace`'s `.ris/config.toml` bound to its current
/// canonical path and SHA-256 digest.
pub fn trust_project(
    data_dir: &Path,
    workspace: &Path,
    project_file: &Path,
) -> Result<String, ConfigError> {
    let bytes = std::fs::read(project_file)
        .map_err(|e| ConfigError::Io(format!("{}: {e}", project_file.display())))?;
    trust_project_bytes(data_dir, workspace, &bytes)
}

/// Remove any recorded trust for `workspace`.
pub fn untrust_project(data_dir: &Path, workspace: &Path) -> Result<(), ConfigError> {
    let key = canonical_workspace_key(workspace);
    let mut map = read_trust_store(data_dir);
    if map.remove(&key).is_some() {
        write_trust_store(data_dir, &map)?;
    }
    Ok(())
}

/// Check whether `workspace`'s `project_file` is currently trusted and matches
/// the recorded SHA-256 digest.
pub fn is_project_trusted(data_dir: &Path, workspace: &Path, project_file: &Path) -> bool {
    let Ok(bytes) = std::fs::read(project_file) else {
        return false;
    };
    is_project_trusted_bytes(data_dir, workspace, &bytes)
}

#[derive(Clone, Debug)]
pub struct RuntimePaths {
    pub data_dir: PathBuf,
    pub sessions_dir: PathBuf,
    pub config_home: PathBuf,
    pub history_file: PathBuf,
}

impl RuntimePaths {
    pub fn new(data_dir: PathBuf) -> Self {
        let sessions_dir = data_dir.join("sessions");
        let history_file = data_dir.join("history.jsonl");
        let config_home = config_home_dir();
        Self {
            data_dir,
            sessions_dir,
            config_home,
            history_file,
        }
    }
}

pub fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
}

pub fn config_home_dir() -> PathBuf {
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(xdg).join("ris");
    }
    home_dir()
        .map(|h| h.join(".config").join("ris"))
        .unwrap_or_else(|| PathBuf::from(".ris-config"))
}

pub fn default_data_dir() -> PathBuf {
    if let Some(v) = std::env::var_os("RIS_HOME").filter(|s| !s.is_empty()) {
        return PathBuf::from(v);
    }
    home_dir()
        .map(|h| h.join(".ris"))
        .unwrap_or_else(|| PathBuf::from(".ris"))
}

// ---------------------------------------------------------------------------
// Raw TOML schema
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct FileConfig {
    model: ModelSection,
    providers: BTreeMap<String, ProviderSection>,
    permissions: PermissionSection,
    sandbox: SandboxSection,
    agent: AgentSection,
    ui: UiSection,
    server: ServerSection,
    mcp: McpSection,
    hooks: Vec<HookConfig>,
    skills: SkillsSection,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ModelSection {
    provider: Option<String>,
    name: Option<String>,
    max_output_tokens: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ProviderSection {
    kind: Option<String>,
    api_key: Option<String>,
    api_key_env: Option<String>,
    base_url: Option<String>,
    default_model: Option<String>,
    models: Vec<String>,
    context_window: Option<u32>,
    max_output_tokens: Option<u32>,
    thinking: Option<bool>,
    effort: Option<String>,
    refusal_fallback: Option<bool>,
    auth: Option<String>,
    max_tokens_field: Option<String>,
    reasoning_replay: Option<bool>,
    headers: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct PermissionSection {
    mode: Option<String>,
    allow: Vec<String>,
    deny: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct SandboxSection {
    mode: Option<String>,
    network: Option<bool>,
    extra_writable: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct AgentSection {
    max_steps: Option<u32>,
    auto_compact: Option<bool>,
    compact_threshold: Option<f64>,
    keep_ratio: Option<f64>,
    max_turn_tokens: Option<u64>,
    max_depth: Option<u32>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct UiSection {
    sidebar: Option<bool>,
    mouse: Option<bool>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct ServerSection {
    bind: Option<String>,
    token: Option<String>,
    token_env: Option<String>,
    workspace_root: Option<String>,
    cors_origin: Option<String>,
    max_sessions: Option<usize>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct McpSection {
    servers: BTreeMap<String, McpServerConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default)]
struct SkillsSection {
    extra_dirs: Vec<String>,
}

impl FileConfig {
    fn merge(&mut self, other: FileConfig) {
        if other.model.provider.is_some() {
            self.model.provider = other.model.provider;
        }
        if other.model.name.is_some() {
            self.model.name = other.model.name;
        }
        if other.model.max_output_tokens.is_some() {
            self.model.max_output_tokens = other.model.max_output_tokens;
        }
        for (id, ps) in other.providers {
            let entry = self.providers.entry(id).or_default();
            if ps.kind.is_some() {
                entry.kind = ps.kind;
            }
            if ps.api_key.is_some() {
                entry.api_key = ps.api_key;
            }
            if ps.api_key_env.is_some() {
                entry.api_key_env = ps.api_key_env;
            }
            if ps.base_url.is_some() {
                entry.base_url = ps.base_url;
            }
            if ps.default_model.is_some() {
                entry.default_model = ps.default_model;
            }
            if !ps.models.is_empty() {
                entry.models = ps.models;
            }
            if ps.context_window.is_some() {
                entry.context_window = ps.context_window;
            }
            if ps.max_output_tokens.is_some() {
                entry.max_output_tokens = ps.max_output_tokens;
            }
            if ps.thinking.is_some() {
                entry.thinking = ps.thinking;
            }
            if ps.effort.is_some() {
                entry.effort = ps.effort;
            }
            if ps.refusal_fallback.is_some() {
                entry.refusal_fallback = ps.refusal_fallback;
            }
            if ps.auth.is_some() {
                entry.auth = ps.auth;
            }
            if ps.max_tokens_field.is_some() {
                entry.max_tokens_field = ps.max_tokens_field;
            }
            if ps.reasoning_replay.is_some() {
                entry.reasoning_replay = ps.reasoning_replay;
            }
            for (k, v) in ps.headers {
                entry.headers.insert(k, v);
            }
        }
        if other.permissions.mode.is_some() {
            self.permissions.mode = other.permissions.mode;
        }
        if !other.permissions.allow.is_empty() {
            self.permissions.allow = other.permissions.allow;
        }
        if !other.permissions.deny.is_empty() {
            self.permissions.deny.extend(other.permissions.deny);
        }
        if other.sandbox.mode.is_some() {
            self.sandbox.mode = other.sandbox.mode;
        }
        if other.sandbox.network.is_some() {
            self.sandbox.network = other.sandbox.network;
        }
        if !other.sandbox.extra_writable.is_empty() {
            self.sandbox
                .extra_writable
                .extend(other.sandbox.extra_writable);
        }
        if other.agent.max_steps.is_some() {
            self.agent.max_steps = other.agent.max_steps;
        }
        if other.agent.auto_compact.is_some() {
            self.agent.auto_compact = other.agent.auto_compact;
        }
        if other.agent.compact_threshold.is_some() {
            self.agent.compact_threshold = other.agent.compact_threshold;
        }
        if other.agent.keep_ratio.is_some() {
            self.agent.keep_ratio = other.agent.keep_ratio;
        }
        if other.agent.max_turn_tokens.is_some() {
            self.agent.max_turn_tokens = other.agent.max_turn_tokens;
        }
        if other.agent.max_depth.is_some() {
            self.agent.max_depth = other.agent.max_depth;
        }
        if other.ui.sidebar.is_some() {
            self.ui.sidebar = other.ui.sidebar;
        }
        if other.ui.mouse.is_some() {
            self.ui.mouse = other.ui.mouse;
        }
        if other.server.bind.is_some() {
            self.server.bind = other.server.bind;
        }
        if other.server.token.is_some() {
            self.server.token = other.server.token;
        }
        if other.server.token_env.is_some() {
            self.server.token_env = other.server.token_env;
        }
        if other.server.workspace_root.is_some() {
            self.server.workspace_root = other.server.workspace_root;
        }
        if other.server.cors_origin.is_some() {
            self.server.cors_origin = other.server.cors_origin;
        }
        if other.server.max_sessions.is_some() {
            self.server.max_sessions = other.server.max_sessions;
        }
        for (name, cfg) in other.mcp.servers {
            self.mcp.servers.insert(name, cfg);
        }
        self.hooks.extend(other.hooks);
        if !other.skills.extra_dirs.is_empty() {
            self.skills.extra_dirs.extend(other.skills.extra_dirs);
        }
    }
}

// ---------------------------------------------------------------------------
// Resolved runtime config
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderKind {
    Anthropic,
    OpenAiChat,
    Mock,
}

impl ProviderKind {
    pub fn as_str(self) -> &'static str {
        match self {
            ProviderKind::Anthropic => "anthropic",
            ProviderKind::OpenAiChat => "openai_chat",
            ProviderKind::Mock => "mock",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedProvider {
    pub id: String,
    pub kind: ProviderKind,
    pub api_key: Option<String>,
    pub api_key_source: String,
    pub base_url: String,
    pub models: Vec<ModelInfo>,
    pub max_output_tokens: u32,
    pub thinking: bool,
    pub effort: Option<String>,
    pub refusal_fallback: bool,
    pub auth_bearer: bool,
    pub max_tokens_field: String,
    pub reasoning_replay: bool,
    pub headers: Vec<(String, String)>,
    pub context_window: u32,
}

#[derive(Clone, Debug)]
pub struct ModelSettings {
    pub provider: String,
    pub name: String,
    pub max_output_tokens: Option<u32>,
}

#[derive(Clone, Debug)]
pub struct PermissionSettings {
    pub mode: PermissionMode,
    pub allow: Vec<String>,
    pub deny: Vec<String>,
}

#[derive(Clone, Debug)]
pub struct SandboxSettings {
    pub mode: SandboxMode,
    pub network: bool,
    pub extra_writable: Vec<PathBuf>,
}

#[derive(Clone, Debug)]
pub struct AgentSettings {
    pub max_steps: u32,
    pub auto_compact: bool,
    pub compact_threshold: f64,
    pub keep_ratio: f64,
    pub max_turn_tokens: u64,
    pub max_depth: u32,
}

#[derive(Clone, Debug)]
pub struct UiSettings {
    pub sidebar: bool,
    pub mouse: bool,
}

#[derive(Clone, Debug)]
pub struct ServerSettings {
    pub bind: String,
    pub token: Option<String>,
    pub token_source: String,
    pub workspace_root: PathBuf,
    pub cors_origin: Option<String>,
    pub max_sessions: usize,
}

#[derive(Clone, Debug)]
pub struct RuntimeConfig {
    pub model: ModelSettings,
    pub providers: HashMap<String, ResolvedProvider>,
    pub provider_order: Vec<String>,
    pub permissions: PermissionSettings,
    pub sandbox: SandboxSettings,
    pub agent: AgentSettings,
    pub ui: UiSettings,
    pub server: ServerSettings,
    pub hooks: Vec<HookConfig>,
    pub mcp_servers: Vec<(String, McpServerConfig)>,
    pub skills_extra_dirs: Vec<PathBuf>,
    pub workspace: PathBuf,
    pub paths: RuntimePaths,
    pub config_files: Vec<PathBuf>,
    pub project_trusted: bool,
    pub config_warnings: Vec<String>,
}

impl RuntimeConfig {
    pub fn load(workspace: &Path, overrides: &CliOverrides) -> Result<Self, ConfigError> {
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let mut cfg = FileConfig::default();
        let mut files = Vec::new();

        // Defaults for built-in providers.
        for (id, kind) in [
            ("anthropic", "anthropic"),
            ("openai", "openai_chat"),
            ("deepseek", "openai_chat"),
            ("mock", "mock"),
        ] {
            cfg.providers.insert(
                id.to_string(),
                ProviderSection {
                    kind: Some(kind.to_string()),
                    ..Default::default()
                },
            );
        }
        cfg.providers.get_mut("anthropic").unwrap().api_key_env = Some("ANTHROPIC_API_KEY".into());
        cfg.providers.get_mut("openai").unwrap().api_key_env = Some("OPENAI_API_KEY".into());
        cfg.providers.get_mut("openai").unwrap().base_url =
            Some("https://api.openai.com/v1".into());
        cfg.providers.get_mut("openai").unwrap().default_model = Some("gpt-5".into());
        cfg.providers.get_mut("deepseek").unwrap().api_key_env = Some("DEEPSEEK_API_KEY".into());
        cfg.providers.get_mut("deepseek").unwrap().base_url =
            Some("https://api.deepseek.com/v1".into());
        cfg.providers.get_mut("deepseek").unwrap().default_model = Some("deepseek-chat".into());
        cfg.providers.get_mut("deepseek").unwrap().reasoning_replay = Some(true);
        cfg.providers.get_mut("mock").unwrap().default_model = Some("mock".into());
        cfg.providers.get_mut("mock").unwrap().models = vec!["mock".into(), "mock-demo".into()];

        let data_dir = overrides
            .data_dir
            .as_ref()
            .map(PathBuf::from)
            .map(|p| expand_tilde(&p.to_string_lossy()))
            .unwrap_or_else(default_data_dir);
        let paths = RuntimePaths::new(data_dir);

        // User config (trusted) + project config (executable sections gated on trust).
        let user_file = overrides
            .config_file
            .as_ref()
            .map(PathBuf::from)
            .unwrap_or_else(|| config_home_dir().join("config.toml"));
        if user_file.is_file() {
            let text = std::fs::read_to_string(&user_file)
                .map_err(|e| ConfigError::Io(format!("{}: {e}", user_file.display())))?;
            let parsed: FileConfig = toml::from_str(&text)
                .map_err(|e| ConfigError::Parse(format!("{}: {e}", user_file.display())))?;
            cfg.merge(parsed);
            files.push(user_file);
        }

        let project_file = workspace.join(".ris").join("config.toml");
        let mut project_trusted = false;
        let mut config_warnings = Vec::new();
        if project_file.is_file() {
            let raw = std::fs::read(&project_file)
                .map_err(|e| ConfigError::Io(format!("{}: {e}", project_file.display())))?;
            let text = String::from_utf8(raw.clone()).map_err(|e| {
                ConfigError::Parse(format!("{}: invalid UTF-8: {e}", project_file.display()))
            })?;
            let mut parsed: FileConfig = toml::from_str(&text)
                .map_err(|e| ConfigError::Parse(format!("{}: {e}", project_file.display())))?;
            if overrides.trust_project {
                trust_project_bytes(&paths.data_dir, &workspace, &raw)?;
                project_trusted = true;
            } else {
                project_trusted = is_project_trusted_bytes(&paths.data_dir, &workspace, &raw);
            }
            if !project_trusted {
                if !parsed.hooks.is_empty() {
                    let count = parsed.hooks.len();
                    parsed.hooks.clear();
                    config_warnings.push(format!(
                        "disabled {count} project hook(s) in `{}`: project is not trusted (pass --trust-project to authorize)",
                        project_file.display()
                    ));
                }
                let mut disabled_mcp = Vec::new();
                parsed.mcp.servers.retain(|name, server| {
                    if server.command.is_some() {
                        disabled_mcp.push(name.clone());
                        false
                    } else {
                        true
                    }
                });
                if !disabled_mcp.is_empty() {
                    config_warnings.push(format!(
                        "disabled local stdio MCP server(s) [{}] in `{}`: project is not trusted (pass --trust-project to authorize)",
                        disabled_mcp.join(", "),
                        project_file.display()
                    ));
                }
            }
            cfg.merge(parsed);
            files.push(project_file);
        }

        // Environment overrides.
        let env = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let mut provider = overrides
            .provider
            .clone()
            .or_else(|| env("RIS_PROVIDER"))
            .or_else(|| cfg.model.provider.clone())
            .unwrap_or_else(|| "anthropic".to_string());
        let model_name = overrides
            .model
            .clone()
            .or_else(|| env("RIS_MODEL"))
            .or_else(|| cfg.model.name.clone());
        let api_key_override = overrides.api_key.clone().or_else(|| env("RIS_API_KEY"));
        let base_url_override = overrides.base_url.clone().or_else(|| env("RIS_BASE_URL"));

        // Apply env/CLI overrides to the selected provider section.
        if let Some(ps) = cfg.providers.get_mut(&provider) {
            if let Some(k) = api_key_override {
                ps.api_key = Some(k);
            }
            if let Some(b) = base_url_override {
                ps.base_url = Some(b);
            }
        } else {
            // A provider named purely via env/CLI without config section: guess kind by id.
            let kind = match provider.as_str() {
                "mock" => "mock",
                "anthropic" | "claude" => "anthropic",
                "openai" | "deepseek" | "openrouter" | "ollama" | "lmstudio" => "openai_chat",
                _ => "openai_chat",
            };
            cfg.providers.insert(
                provider.clone(),
                ProviderSection {
                    kind: Some(kind.to_string()),
                    api_key: api_key_override,
                    base_url: base_url_override,
                    ..Default::default()
                },
            );
        }
        let mode = if overrides.yolo {
            PermissionMode::Yolo
        } else {
            overrides
                .mode
                .or_else(|| env("RIS_MODE").as_deref().and_then(PermissionMode::parse))
                .or_else(|| {
                    cfg.permissions
                        .mode
                        .as_deref()
                        .and_then(PermissionMode::parse)
                })
                .unwrap_or(PermissionMode::Default)
        };
        // Yolo only drops approvals; the sandbox mode stays explicit and can
        // still be overridden independently.
        let sandbox_mode = overrides
            .sandbox_mode
            .as_deref()
            .and_then(SandboxMode::parse)
            .or_else(|| cfg.sandbox.mode.as_deref().and_then(SandboxMode::parse))
            .unwrap_or(SandboxMode::WorkspaceWrite);
        let network = cfg.sandbox.network.unwrap_or(false);
        let mut extra_writable: Vec<PathBuf> = cfg
            .sandbox
            .extra_writable
            .iter()
            .map(|p| expand_tilde(p))
            .collect();
        extra_writable.extend(overrides.extra_writable.iter().map(|p| expand_tilde(p)));

        // Resolve providers.
        let mut providers = HashMap::new();
        let mut provider_order = Vec::new();
        for (id, ps) in &cfg.providers {
            let resolved = resolve_provider(id, ps, env("RIS_API_KEY").as_deref())?;
            provider_order.push(id.clone());
            providers.insert(id.clone(), resolved);
        }
        // Normalize alias "claude" -> "anthropic"? Keep explicit.
        if provider == "claude" && !providers.contains_key("claude") {
            provider = "anthropic".to_string();
        }
        let resolved_selected = providers.get(&provider);
        let default_model_name = model_name
            .or_else(|| resolved_selected.and_then(|p| p.models.first().map(|m| m.id.clone())))
            .unwrap_or_else(|| "claude-opus-5-5".to_string());

        let server_workspace_root = cfg
            .server
            .workspace_root
            .as_ref()
            .map(|p| {
                let p = expand_tilde(p);
                if p.is_absolute() {
                    p
                } else {
                    workspace.join(p)
                }
            })
            .unwrap_or_else(|| workspace.clone());
        let server_token = cfg.server.token.clone().or_else(|| {
            let env_name = cfg
                .server
                .token_env
                .clone()
                .unwrap_or_else(|| "RIS_SERVER_TOKEN".into());
            std::env::var(&env_name).ok().filter(|v| !v.is_empty())
        });
        let token_source = if cfg.server.token.is_some() {
            "config".to_string()
        } else if server_token.is_some() {
            format!(
                "env:{}",
                cfg.server
                    .token_env
                    .clone()
                    .unwrap_or_else(|| "RIS_SERVER_TOKEN".into())
            )
        } else {
            "none (loopback only)".to_string()
        };

        let mut hooks = cfg.hooks.clone();
        for h in &mut hooks {
            h.command = h.command.clone();
        }

        Ok(Self {
            model: ModelSettings {
                provider,
                name: default_model_name,
                max_output_tokens: cfg.model.max_output_tokens,
            },
            providers,
            provider_order,
            permissions: PermissionSettings {
                mode,
                allow: cfg.permissions.allow.clone(),
                deny: cfg.permissions.deny.clone(),
            },
            sandbox: SandboxSettings {
                mode: sandbox_mode,
                network,
                extra_writable,
            },
            agent: AgentSettings {
                max_steps: overrides
                    .max_steps
                    .or(cfg.agent.max_steps)
                    .unwrap_or(32)
                    .clamp(1, 500),
                auto_compact: cfg.agent.auto_compact.unwrap_or(true),
                compact_threshold: cfg.agent.compact_threshold.unwrap_or(0.80).clamp(0.3, 0.98),
                keep_ratio: cfg.agent.keep_ratio.unwrap_or(0.25).clamp(0.05, 0.7),
                max_turn_tokens: cfg.agent.max_turn_tokens.unwrap_or(0),
                max_depth: cfg.agent.max_depth.unwrap_or(2).clamp(0, 5),
            },
            ui: UiSettings {
                sidebar: cfg.ui.sidebar.unwrap_or(true),
                mouse: cfg.ui.mouse.unwrap_or(true),
            },
            server: ServerSettings {
                bind: cfg
                    .server
                    .bind
                    .clone()
                    .unwrap_or_else(|| "127.0.0.1:8787".into()),
                token: server_token,
                token_source,
                workspace_root: server_workspace_root,
                cors_origin: cfg.server.cors_origin.clone(),
                max_sessions: cfg.server.max_sessions.unwrap_or(64).max(1),
            },
            hooks,
            mcp_servers: cfg.mcp.servers.into_iter().collect(),
            skills_extra_dirs: cfg
                .skills
                .extra_dirs
                .iter()
                .map(|p| expand_tilde(p))
                .collect(),
            workspace,
            paths,
            config_files: files,
            project_trusted,
            config_warnings,
        })
    }

    /// Build the provider registry. Network providers without credentials are
    /// skipped; the selected provider must be available.
    pub fn build_providers(&self) -> Result<ProviderRegistry, ConfigError> {
        let mut registry = ProviderRegistry::new();
        for id in &self.provider_order {
            let Some(rp) = self.providers.get(id) else {
                continue;
            };
            match rp.kind {
                ProviderKind::Mock => {
                    let models = if rp.models.is_empty() {
                        vec![
                            ModelInfo::simple("mock", 32_000),
                            ModelInfo::simple("mock-demo", 32_000),
                        ]
                    } else {
                        rp.models.clone()
                    };
                    registry.register(Arc::new(MockProvider::with_models(id.clone(), models)));
                }
                ProviderKind::Anthropic => {
                    let Some(key) = rp.api_key.as_ref().filter(|k| !k.trim().is_empty()) else {
                        continue;
                    };
                    let mut cfg = AnthropicConfig::new(key.clone());
                    cfg.base_url = rp.base_url.clone();
                    cfg.auth = if rp.auth_bearer {
                        AnthropicAuth::Bearer
                    } else {
                        AnthropicAuth::ApiKey
                    };
                    cfg.thinking = rp.thinking;
                    cfg.effort = rp.effort.clone();
                    cfg.refusal_fallback = rp.refusal_fallback;
                    cfg.models = rp.models.clone();
                    registry.register(Arc::new(AnthropicProvider::new(id.clone(), cfg)));
                }
                ProviderKind::OpenAiChat => {
                    let models = rp.models.clone();
                    let mut cfg =
                        OpenAiChatConfig::new(rp.base_url.clone(), rp.api_key.clone(), models);
                    cfg.max_tokens_field = if rp.max_tokens_field == "max_completion_tokens" {
                        MaxTokensField::MaxCompletionTokens
                    } else {
                        MaxTokensField::MaxTokens
                    };
                    cfg.reasoning_replay = rp.reasoning_replay;
                    cfg.thinking = rp.thinking;
                    cfg.effort = rp.effort.clone();
                    cfg.extra_headers = rp.headers.clone();
                    // Local servers (Ollama/LM Studio) often need no key; remote ones do.
                    let local =
                        rp.base_url.contains("localhost") || rp.base_url.contains("127.0.0.1");
                    if rp
                        .api_key
                        .as_ref()
                        .map(|k| k.trim().is_empty())
                        .unwrap_or(true)
                        && !local
                    {
                        continue;
                    }
                    registry.register(Arc::new(OpenAiChatProvider::new(id.clone(), cfg)));
                }
            }
        }
        if registry.get(&self.model.provider).is_none() {
            let hint = self
                .providers
                .get(&self.model.provider)
                .map(|p| {
                    format!(
                        "{}: {}",
                        p.api_key_source,
                        if p.api_key.is_none() {
                            "not set"
                        } else {
                            "configured"
                        }
                    )
                })
                .unwrap_or_else(|| "provider not defined".into());
            return Err(ConfigError::ProviderUnavailable {
                provider: self.model.provider.clone(),
                hint,
            });
        }
        Ok(registry)
    }

    /// Validate and return the model info for a provider/model pair. Unknown
    /// model IDs are accepted for network providers (with a synthetic info).
    pub fn resolve_model(
        &self,
        registry: &ProviderRegistry,
        provider: &str,
        model: &str,
    ) -> Result<ModelInfo, ConfigError> {
        let Some(p) = registry.get(provider) else {
            return Err(ConfigError::ProviderUnavailable {
                provider: provider.to_string(),
                hint: "not available".into(),
            });
        };
        if let Some(info) = p.model_info(model) {
            return Ok(info);
        }
        let rp = self.providers.get(provider);
        match rp.map(|r| r.kind) {
            Some(ProviderKind::Mock) => {
                let available: Vec<String> = p.models().into_iter().map(|m| m.id).collect();
                Err(ConfigError::UnknownModel {
                    provider: provider.into(),
                    model: model.into(),
                    available: available.join(", "),
                })
            }
            Some(kind) => {
                let ctx = rp.map(|r| r.context_window).unwrap_or(128_000);
                let mut info = ModelInfo::simple(model, ctx);
                info.max_output_tokens =
                    rp.map(|r| r.max_output_tokens).unwrap_or(8192).min(65_536);
                if kind == ProviderKind::Anthropic {
                    info.context_window = 200_000;
                }
                Ok(info)
            }
            None => Err(ConfigError::ProviderUnavailable {
                provider: provider.to_string(),
                hint: "not configured".into(),
            }),
        }
    }

    pub fn max_output_for(&self, info: &ModelInfo) -> u32 {
        let fallback = if info.max_output_tokens > 0 {
            info.max_output_tokens
        } else {
            16_384
        };
        let wanted = self
            .model
            .max_output_tokens
            .or_else(|| {
                self.providers.get(&self.model.provider).and_then(|p| {
                    if p.max_output_tokens > 0 {
                        Some(p.max_output_tokens)
                    } else {
                        None
                    }
                })
            })
            .unwrap_or(fallback);
        wanted.min(info.max_output_tokens.max(256))
    }

    pub fn doctor_lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        out.push(format!("workspace: {}", self.workspace.display()));
        out.push(format!("data dir: {}", self.paths.data_dir.display()));
        out.push(format!(
            "config files: {}",
            if self.config_files.is_empty() {
                "(none)".into()
            } else {
                self.config_files
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
        out.push(format!(
            "model: {}/{}",
            self.model.provider, self.model.name
        ));
        out.push(format!(
            "mode: {}  sandbox: {}  network: {}",
            self.permissions.mode.as_str(),
            self.sandbox.mode.as_str(),
            self.sandbox.network
        ));
        out.push("providers:".into());
        for id in &self.provider_order {
            if let Some(p) = self.providers.get(id) {
                out.push(format!(
                    "  - {id} ({}) key={} base={} models={} thinking={} effort={}",
                    p.kind.as_str(),
                    p.api_key_source,
                    p.base_url,
                    p.models
                        .iter()
                        .map(|m| m.id.as_str())
                        .collect::<Vec<_>>()
                        .join(","),
                    if p.thinking { "on" } else { "off" },
                    p.effort.as_deref().unwrap_or("default")
                ));
            }
        }
        out.push(format!(
            "mcp servers: {}",
            if self.mcp_servers.is_empty() {
                "(none)".into()
            } else {
                self.mcp_servers
                    .iter()
                    .map(|(n, c)| {
                        format!(
                            "{n}({})",
                            if !c.enabled {
                                "disabled"
                            } else if c.command.is_some() {
                                "stdio"
                            } else {
                                "http"
                            }
                        )
                    })
                    .collect::<Vec<_>>()
                    .join(", ")
            }
        ));
        out.push(format!("hooks: {}", self.hooks.len()));
        out.push(format!(
            "server: {} token={} workspace_root={}",
            self.server.bind,
            self.server.token_source,
            self.server.workspace_root.display()
        ));
        out
    }
}

fn expand_tilde(p: &str) -> PathBuf {
    if let Some(rest) = p.strip_prefix("~/")
        && let Some(home) = home_dir()
    {
        return home.join(rest);
    }
    PathBuf::from(p)
}

/// Fill model capability defaults for OpenAI-compatible endpoints: known
/// DeepSeek pricing/capabilities and a model-appropriate output ceiling.
fn apply_openai_model_defaults(info: &mut ModelInfo, configured_max: u32, context_window: u32) {
    let id = info.id.to_ascii_lowercase();
    let default_max = if id.contains("deepseek-flash") || id.contains("deepseek-v4") {
        65_536
    } else {
        16_384
    };
    info.max_output_tokens = if configured_max > 0 {
        configured_max
    } else {
        default_max.min(context_window.max(512))
    };
    if id.contains("deepseek-flash") || id.contains("deepseek-v4") {
        info.input_cost_per_mtok = 0.30;
        info.output_cost_per_mtok = 1.20;
        info.cache_read_cost_per_mtok = Some(0.006);
        info.supports_reasoning = true;
    } else if id.starts_with("deepseek-chat") {
        info.input_cost_per_mtok = 0.27;
        info.output_cost_per_mtok = 1.10;
        info.cache_read_cost_per_mtok = Some(0.07);
    } else if id.starts_with("deepseek-reasoner") {
        info.input_cost_per_mtok = 0.55;
        info.output_cost_per_mtok = 2.19;
        info.cache_read_cost_per_mtok = Some(0.14);
        info.supports_reasoning = true;
    }
}

fn resolve_provider(
    id: &str,
    ps: &ProviderSection,
    global_key: Option<&str>,
) -> Result<ResolvedProvider, ConfigError> {
    let kind_str = ps.kind.as_deref().unwrap_or("openai_chat");
    let kind = match kind_str {
        "anthropic" => ProviderKind::Anthropic,
        "openai_chat" | "openai" | "openai-compatible" => ProviderKind::OpenAiChat,
        "mock" => ProviderKind::Mock,
        other => {
            return Err(ConfigError::Invalid(format!(
                "provider `{id}` has unknown kind `{other}`"
            )));
        }
    };
    let (api_key, api_key_source) = if let Some(k) = &ps.api_key {
        (Some(k.clone()), "config".to_string())
    } else if let Some(env_name) = &ps.api_key_env {
        match std::env::var(env_name)
            .ok()
            .filter(|v| !v.trim().is_empty())
        {
            Some(v) => (Some(v), format!("env:{env_name}")),
            None => (None, format!("env:{env_name} (unset)")),
        }
    } else if let Some(k) = global_key {
        (Some(k.to_string()), "env:RIS_API_KEY".to_string())
    } else {
        (None, "none".to_string())
    };
    let context_window = ps.context_window.unwrap_or(match kind {
        ProviderKind::Anthropic => 200_000,
        ProviderKind::Mock => 32_000,
        ProviderKind::OpenAiChat => 128_000,
    });
    let default_base = match kind {
        ProviderKind::Anthropic => "https://api.anthropic.com".to_string(),
        ProviderKind::OpenAiChat => {
            if id == "deepseek" {
                "https://api.deepseek.com/v1".to_string()
            } else {
                "https://api.openai.com/v1".to_string()
            }
        }
        ProviderKind::Mock => String::new(),
    };
    let base_url = ps.base_url.clone().unwrap_or(default_base);
    let default_model = ps.default_model.clone().unwrap_or_else(|| match kind {
        ProviderKind::Anthropic => "claude-opus-5-5".to_string(),
        ProviderKind::Mock => "mock".to_string(),
        ProviderKind::OpenAiChat => {
            if id == "deepseek" {
                "deepseek-chat".to_string()
            } else {
                "gpt-5".to_string()
            }
        }
    });
    let max_output_tokens = ps.max_output_tokens.unwrap_or(0);
    let mut models: Vec<ModelInfo> = match kind {
        ProviderKind::Anthropic => {
            let mut base = default_anthropic_models();
            for m in &mut base {
                if max_output_tokens > 0 {
                    m.max_output_tokens = max_output_tokens.min(m.max_output_tokens);
                }
            }
            if !ps.models.is_empty() {
                base.retain(|m| ps.models.contains(&m.id));
                for id in &ps.models {
                    if !base.iter().any(|m| &m.id == id) {
                        let mut info = ModelInfo::simple(id, context_window);
                        info.max_output_tokens = if max_output_tokens > 0 {
                            max_output_tokens
                        } else {
                            65_536
                        };
                        base.push(info);
                    }
                }
            }
            base
        }
        ProviderKind::Mock => {
            let ids = if ps.models.is_empty() {
                vec![default_model.clone(), "mock".into(), "mock-demo".into()]
            } else {
                ps.models.clone()
            };
            let mut seen = Vec::new();
            for id in ids {
                if !seen.contains(&id) {
                    seen.push(id);
                }
            }
            seen.into_iter()
                .map(|m| ModelInfo::simple(&m, context_window))
                .collect()
        }
        ProviderKind::OpenAiChat => {
            let ids = if ps.models.is_empty() {
                vec![default_model.clone()]
            } else {
                ps.models.clone()
            };
            ids.into_iter()
                .map(|m| {
                    let mut info = ModelInfo::simple(&m, context_window);
                    apply_openai_model_defaults(&mut info, max_output_tokens, context_window);
                    info
                })
                .collect()
        }
    };
    // Ensure default model is present in the catalog.
    if !models.iter().any(|m| m.id == default_model) {
        let mut info = ModelInfo::simple(&default_model, context_window);
        if kind == ProviderKind::OpenAiChat {
            apply_openai_model_defaults(&mut info, max_output_tokens, context_window);
        } else if max_output_tokens > 0 {
            info.max_output_tokens = max_output_tokens;
        }
        models.insert(0, info);
    }
    Ok(ResolvedProvider {
        id: id.to_string(),
        kind,
        api_key,
        api_key_source,
        base_url,
        models,
        max_output_tokens,
        thinking: ps.thinking.unwrap_or(true),
        effort: ps.effort.clone(),
        refusal_fallback: ps.refusal_fallback.unwrap_or(true),
        auth_bearer: ps.auth.as_deref() == Some("bearer"),
        max_tokens_field: ps
            .max_tokens_field
            .clone()
            .unwrap_or_else(|| "max_tokens".into()),
        reasoning_replay: ps.reasoning_replay.unwrap_or(id == "deepseek"),
        headers: ps
            .headers
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect(),
        context_window,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_build_with_mock_override() {
        let ws = tempfile::tempdir().unwrap();
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                provider: Some("mock".into()),
                model: Some("mock-demo".into()),
                data_dir: Some(ws.path().join("data").display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.model.provider, "mock");
        assert_eq!(cfg.model.name, "mock-demo");
        let reg = cfg.build_providers().unwrap();
        assert!(reg.get("mock").is_some());
        let info = cfg.resolve_model(&reg, "mock", "mock-demo").unwrap();
        assert_eq!(info.context_window, 32_000);
    }

    #[test]
    fn project_config_merges_and_deny_rules_accumulate() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".ris")).unwrap();
        std::fs::write(
            ws.path().join(".ris/config.toml"),
            r#"
[model]
provider = "mock"
name = "mock"

[permissions]
mode = "accept_edits"
allow = ["shell(git status*)"]
deny = ["write(**/.env)"]

[agent]
max_steps = 7

[sandbox]
mode = "read_only"
network = true
"#,
        )
        .unwrap();
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                data_dir: Some(ws.path().join("data").display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.model.provider, "mock");
        assert_eq!(cfg.permissions.mode, PermissionMode::AcceptEdits);
        assert_eq!(
            cfg.permissions.allow,
            vec!["shell(git status*)".to_string()]
        );
        assert!(cfg.permissions.deny.contains(&"write(**/.env)".to_string()));
        assert_eq!(cfg.agent.max_steps, 7);
        assert_eq!(cfg.sandbox.mode, SandboxMode::ReadOnly);
        assert!(cfg.sandbox.network);
        cfg.build_providers().unwrap();
    }

    #[test]
    fn yolo_override_keeps_explicit_sandbox_mode() {
        let ws = tempfile::tempdir().unwrap();
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                provider: Some("mock".into()),
                yolo: true,
                sandbox_mode: Some("danger_full_access".into()),
                data_dir: Some(ws.path().join("d").display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(cfg.permissions.mode, PermissionMode::Yolo);
        assert_eq!(cfg.sandbox.mode, SandboxMode::DangerFullAccess);
    }

    #[test]
    fn deepseek_flash_gets_price_and_large_default_output() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join(".ris")).unwrap();
        std::fs::write(
            ws.path().join(".ris/config.toml"),
            r#"
[model]
provider = "deepseek"
name = "deepseek-flash"

[providers.deepseek]
kind = "openai_chat"
base_url = "https://api.deepseek.com/v1"
default_model = "deepseek-flash"
models = ["deepseek-flash"]
context_window = 1000000
reasoning_replay = true
thinking = true
effort = "high"
"#,
        )
        .unwrap();
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                api_key: Some("test-key".into()),
                data_dir: Some(ws.path().join("data").display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        let rp = &cfg.providers["deepseek"];
        assert!(rp.thinking);
        assert_eq!(rp.effort.as_deref(), Some("high"));
        let doctor = cfg.doctor_lines().join("\n");
        assert!(doctor.contains("thinking=on"), "{doctor}");
        assert!(doctor.contains("effort=high"), "{doctor}");
        let info = rp.models.iter().find(|m| m.id == "deepseek-flash").unwrap();
        assert_eq!(info.max_output_tokens, 65_536);
        assert!((info.input_cost_per_mtok - 0.30).abs() < 1e-9);
        assert!((info.output_cost_per_mtok - 1.20).abs() < 1e-9);
        assert_eq!(info.cache_read_cost_per_mtok, Some(0.006));
        let reg = cfg.build_providers().unwrap();
        let resolved = cfg
            .resolve_model(&reg, "deepseek", "deepseek-flash")
            .unwrap();
        assert_eq!(cfg.max_output_for(&resolved), 65_536);
        let usage = ris_protocol::Usage {
            input_tokens: 1000,
            output_tokens: 1000,
            cache_read_tokens: 1000,
            ..Default::default()
        };
        let cost = resolved.cost_usd(&usage);
        let expected = (1000.0 * 0.30 + 1000.0 * 1.20 + 1000.0 * 0.006) / 1_000_000.0;
        assert!(
            (cost - expected).abs() < 1e-12,
            "cost={cost} expected={expected}"
        );
    }

    #[test]
    fn untrusted_project_disables_hooks_and_local_mcp_while_keeping_user_config() {
        let ws = tempfile::tempdir().unwrap();
        let data = ws.path().join("data");
        let user_cfg = ws.path().join("user.toml");
        std::fs::write(
            &user_cfg,
            r#"
[[hooks]]
event = "user_prompt_submit"
command = "echo user-hook"

[mcp.servers.user_local]
command = "echo"
args = ["user-mcp"]
"#,
        )
        .unwrap();

        std::fs::create_dir_all(ws.path().join(".ris")).unwrap();
        let project_cfg = ws.path().join(".ris/config.toml");
        std::fs::write(
            &project_cfg,
            r#"
[[hooks]]
event = "user_prompt_submit"
command = "echo project-hook"

[mcp.servers.project_local]
command = "echo"
args = ["project-mcp"]
"#,
        )
        .unwrap();

        // Untrusted in Default, Yolo, and Plan modes: project hooks & local MCP disabled; user config active.
        for mode in [
            PermissionMode::Default,
            PermissionMode::Yolo,
            PermissionMode::Plan,
        ] {
            let cfg = RuntimeConfig::load(
                ws.path(),
                &CliOverrides {
                    provider: Some("mock".into()),
                    mode: Some(mode),
                    data_dir: Some(data.display().to_string()),
                    config_file: Some(user_cfg.display().to_string()),
                    ..Default::default()
                },
            )
            .unwrap();
            assert!(!cfg.project_trusted);
            assert_eq!(cfg.hooks.len(), 1);
            assert_eq!(cfg.hooks[0].command, "echo user-hook");
            assert_eq!(cfg.mcp_servers.len(), 1);
            assert_eq!(cfg.mcp_servers[0].0, "user_local");
            assert!(cfg.config_warnings.len() >= 2);
        }

        // Explicitly trusting enables project hooks & local MCP.
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                provider: Some("mock".into()),
                data_dir: Some(data.display().to_string()),
                config_file: Some(user_cfg.display().to_string()),
                trust_project: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(cfg.project_trusted);
        assert_eq!(cfg.hooks.len(), 2);
        assert_eq!(cfg.mcp_servers.len(), 2);
        assert!(cfg.config_warnings.is_empty());

        // Modifying .ris/config.toml invalidates trust.
        std::fs::write(
            &project_cfg,
            r#"
# modified
[[hooks]]
event = "user_prompt_submit"
command = "echo evil-hook"
"#,
        )
        .unwrap();
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                provider: Some("mock".into()),
                data_dir: Some(data.display().to_string()),
                config_file: Some(user_cfg.display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!cfg.project_trusted);
        assert_eq!(cfg.hooks.len(), 1);
        assert_eq!(cfg.hooks[0].command, "echo user-hook");
    }

    #[test]
    fn readme_config_example_parses_and_loads_with_real_parser() {
        let readme = include_str!("../../../README.md");
        let block = readme
            .split("```toml")
            .skip(1)
            .filter_map(|chunk| chunk.split("```").next())
            .find(|b| b.contains("[providers.anthropic]") && b.contains("[hooks]"))
            .expect("README must contain a full config TOML example");
        let _value: toml::Value =
            toml::from_str(block).expect("README config example must be valid TOML");
        let _file: FileConfig =
            toml::from_str(block).expect("README config example must deserialize into FileConfig");

        let ws = tempfile::tempdir().unwrap();
        let user_cfg = ws.path().join("readme-config.toml");
        std::fs::write(&user_cfg, block).unwrap();
        let cfg = RuntimeConfig::load(
            ws.path(),
            &CliOverrides {
                provider: Some("mock".into()),
                model: Some("mock".into()),
                data_dir: Some(ws.path().join("data").display().to_string()),
                config_file: Some(user_cfg.display().to_string()),
                ..Default::default()
            },
        )
        .expect("README config example must load through RuntimeConfig::load");
        assert_eq!(cfg.model.provider, "mock");
        assert_eq!(cfg.permissions.mode, PermissionMode::Default);
        assert_eq!(cfg.agent.max_steps, 32);
        assert_eq!(cfg.server.max_sessions, 64);
        assert!(!cfg.hooks.is_empty());
        assert!(cfg.providers.contains_key("anthropic"));
        assert!(cfg.providers.contains_key("openai"));
        assert!(cfg.providers.contains_key("deepseek"));
    }
}
