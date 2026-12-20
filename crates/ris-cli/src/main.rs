mod local_host;
mod login;
mod misc;
mod remote_host;
mod run_cmd;

use clap::{Parser, Subcommand};
use local_host::LocalHost;
use remote_host::RemoteHost;
use ris_client::RisClient;
use ris_core::AgentRuntime;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_protocol::*;
use ris_store::JsonlStore;
use ris_tui::TuiOptions;
use run_cmd::OutputFormat;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser, Debug)]
#[command(
    name = "ris",
    version,
    about = "Ris — an agent runtime for the terminal and the cloud",
    long_about = "Ris is a coding and general-purpose agent CLI. Run `ris` for the full-screen TUI, `ris run` for headless execution, or `ris serve` for the HTTP/SSE + Web UI server."
)]
struct Cli {
    /// Model id to use (overrides config).
    #[arg(long, global = true)]
    model: Option<String>,
    /// Provider id to use (anthropic, openai, deepseek, mock, ...).
    #[arg(long, global = true)]
    provider: Option<String>,
    /// Permission mode: plan, default, accept-edits, yolo.
    #[arg(long, global = true, value_name = "MODE")]
    mode: Option<String>,
    /// Shorthand for --mode yolo (approvals bypassed; hard blocks remain).
    #[arg(long, global = true)]
    yolo: bool,
    /// Working directory / workspace root (default: current directory).
    #[arg(long, global = true)]
    cwd: Option<String>,
    /// Explicit config file (overrides the user config path).
    #[arg(long, global = true)]
    config: Option<String>,
    /// API key for the selected provider (prefer env vars in normal use).
    #[arg(long, global = true, hide_env_values = true)]
    api_key: Option<String>,
    /// Base URL override for the selected provider.
    #[arg(long, global = true)]
    base_url: Option<String>,
    /// Data directory for sessions/history (default: ~/.ris or $RIS_HOME).
    #[arg(long, global = true)]
    data_dir: Option<String>,
    /// Sandbox mode: read_only, workspace_write, danger_full_access.
    #[arg(long, global = true)]
    sandbox: Option<String>,
    /// Continue the most recent session in the workspace.
    #[arg(short = 'c', long = "continue", global = true)]
    continue_: bool,
    /// Resume a session (latest when no id is given).
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "", value_name = "ID")]
    resume: Option<String>,
    /// Verbose diagnostics on stderr.
    #[arg(long, global = true)]
    verbose: bool,
    /// Trust executable project configuration (hooks and local stdio MCP
    /// servers) in `.ris/config.toml` for this workspace.
    #[arg(long, global = true)]
    trust_project: bool,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run one prompt headlessly (text or JSONL output).
    Run(RunArgs),
    /// Manage persisted sessions.
    Sessions {
        #[command(subcommand)]
        cmd: SessionsCmd,
    },
    /// Inspect or verify the append-only audit log.
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
    /// Configure a model provider (base URL, API key, model ID, message format).
    Login(LoginArgs),
    /// Remove a stored provider API key from auth.json.
    Logout(LogoutArgs),
    /// List configured providers and models.
    Models,
    /// Inspect MCP servers.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// Discover and inspect skills and instruction files.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    /// Start the HTTP + SSE API and Web UI server.
    Serve(ServeArgs),
    /// Attach the full-screen TUI to a remote Ris server.
    Attach(AttachArgs),
    /// Diagnose configuration, providers, sandbox and data directory.
    Doctor,
    /// Create a starter .ris/config.toml and AGENTS.md.
    Init(InitArgs),
    /// Internal mock MCP stdio server used by tests and demos.
    #[command(name = "debug-mcp-server", hide = true)]
    DebugMcpServer,
}

#[derive(clap::Args, Debug)]
struct RunArgs {
    /// The prompt. Reads from stdin when omitted.
    #[arg(value_name = "PROMPT")]
    prompt: Vec<String>,
    /// Output format (text, json, or final-json).
    #[arg(long, value_enum, default_value = "text")]
    format: OutputFormat,
    /// Shorthand for --format json (JSONL AgentEvent stream).
    #[arg(long)]
    json: bool,
    /// Shorthand for --format final-json (single structured summary JSON on stdout).
    #[arg(long)]
    final_json: bool,
    /// JSON Schema (inline JSON or path to .json file) that the final response must satisfy.
    #[arg(long, value_name = "JSON_OR_PATH")]
    output_schema: Option<String>,
    /// Tool preset: minimal, coding, research, office, or custom.
    #[arg(long)]
    preset: Option<String>,
    /// Maximum agent steps for this run.
    #[arg(long)]
    max_steps: Option<u32>,
    /// Print only assistant text (suppress tool/context diagnostics on stderr).
    #[arg(long)]
    quiet: bool,
    /// Run against a remote Ris server instead of the local runtime.
    #[arg(long, value_name = "URL")]
    remote: Option<String>,
    /// Bearer token for the remote server (or RIS_TOKEN).
    #[arg(long, env = "RIS_TOKEN")]
    token: Option<String>,
}

#[derive(clap::Args, Debug)]
struct ServeArgs {
    /// Address to bind (default: [server].bind or 127.0.0.1:8787). Use :0 for an ephemeral port.
    #[arg(long)]
    bind: Option<String>,
    /// Bearer token required for /v1 and /api/v1 requests (overrides config/env).
    #[arg(long)]
    token: Option<String>,
    /// Workspace root: sessions cannot escape this directory.
    #[arg(long)]
    workspace_root: Option<String>,
    /// Allow CORS from this origin for browser clients on another host.
    #[arg(long)]
    cors_origin: Option<String>,
    /// Tool preset: minimal, coding, research, office, or custom.
    #[arg(long)]
    preset: Option<String>,
    /// Emit a single-line JSON readiness announcement on stdout once bound.
    #[arg(long)]
    ready_json: bool,
    /// Exit cleanly when stdin reaches EOF (for parent process managers).
    #[arg(long)]
    exit_on_stdin_eof: bool,
}

#[derive(clap::Args, Debug)]
struct AttachArgs {
    /// Base URL of the Ris server, e.g. http://127.0.0.1:8787
    url: String,
    /// Bearer token (or RIS_TOKEN).
    #[arg(long, env = "RIS_TOKEN")]
    token: Option<String>,
}

#[derive(Subcommand, Debug)]
enum SessionsCmd {
    /// List sessions.
    List,
    /// Show one session (accepts a unique id prefix).
    Show {
        id: String,
        #[arg(long)]
        json: bool,
    },
    /// Rename a session.
    Rename { id: String, title: String },
    /// Search sessions by title or message content.
    Search { query: String },
    /// Delete a session.
    Delete { id: String },
    /// Export a session as Markdown.
    Export {
        id: String,
        #[arg(long, short)]
        output: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum AuditCmd {
    /// Verify the SHA-256 hash chain
    Verify {
        /// Audit log path (defaults to <data-dir>/audit/audit.log)
        #[arg(long)]
        file: Option<String>,
    },
    /// List recent audit entries
    List {
        /// Maximum entries to print (0 = all)
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// Print JSON array instead of a text table
        #[arg(long)]
        json: bool,
        /// Audit log path (defaults to <data-dir>/audit/audit.log)
        #[arg(long)]
        file: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum McpCmd {
    /// List configured MCP servers.
    List,
    /// Connect and list tools/resources/prompts (optionally for one server).
    Test { name: Option<String> },
}

#[derive(Subcommand, Debug)]
enum SkillsCmd {
    /// List discovered skills and instruction files.
    List,
    /// Show a skill's expanded instructions.
    Show {
        name: String,
        /// Arguments substituted into the skill's placeholders.
        #[arg(long, default_value = "")]
        args: String,
    },
}

#[derive(clap::Args, Debug)]
struct LoginArgs {
    /// Optional provider id (deepseek, openai, gemini, anthropic, openrouter, or custom).
    #[arg(value_name = "PROVIDER")]
    target: Option<String>,
    /// Message format / wire protocol for custom providers (openai_chat, anthropic, gemini).
    #[arg(long, value_name = "FORMAT")]
    format: Option<String>,
    /// Read the API key from stdin (avoids putting secrets in shell history).
    #[arg(long)]
    api_key_stdin: bool,
    /// Save provider settings without making it the default model.
    #[arg(long)]
    no_default: bool,
    /// List configured providers and stored credential status.
    #[arg(long)]
    list: bool,
}

#[derive(clap::Args, Debug)]
struct LogoutArgs {
    /// Provider id to remove from auth.json (prompts if omitted).
    #[arg(value_name = "PROVIDER")]
    provider: Option<String>,
}

#[derive(clap::Args, Debug)]
struct InitArgs {
    #[arg(long)]
    force: bool,
}

#[tokio::main]
async fn main() {
    #[cfg(unix)]
    unsafe {
        // Behave like a normal Unix filter when stdout is piped to `head`, etc.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
    }
    let cli = Cli::parse();
    let is_tui = cli.command.is_none();
    let is_mcp_stdio = matches!(cli.command, Some(Commands::DebugMcpServer));
    if !is_tui && !is_mcp_stdio {
        let filter = if cli.verbose { "debug" } else { "warn" };
        let _ = tracing_subscriber::fmt()
            .with_env_filter(
                tracing_subscriber::EnvFilter::try_from_default_env()
                    .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new(filter)),
            )
            .with_writer(std::io::stderr)
            .with_target(false)
            .try_init();
    }
    let code = run(cli).await;
    std::process::exit(code);
}

async fn run(mut cli: Cli) -> i32 {
    match cli.command.take() {
        None => cmd_tui(cli).await,
        Some(cmd) => match cmd {
            Commands::Run(args) => cmd_run(cli, args).await,
            Commands::Serve(args) => cmd_serve(cli, args).await,
            Commands::Attach(args) => cmd_attach(cli, args).await,
            Commands::Sessions { cmd } => cmd_sessions(cli, cmd).await,
            Commands::Audit { cmd } => match load_cfg(&cli) {
                Ok(cfg) => cmd_audit(cfg, cmd),
                Err(e) => fail(e),
            },
            Commands::Login(args) => {
                let cfg = load_cfg(&cli).ok();
                let provider = args.target.or_else(|| cli.provider.clone());
                let opts = login::LoginOptions {
                    provider,
                    format: args.format,
                    base_url: cli.base_url.clone(),
                    api_key: cli.api_key.clone(),
                    api_key_stdin: args.api_key_stdin,
                    model: cli.model.clone(),
                    no_default: args.no_default,
                    list: args.list,
                    config_file: cli.config.clone(),
                };
                match login::run_login(cfg.as_ref(), opts) {
                    Ok(()) => 0,
                    Err(e) => fail(e),
                }
            }
            Commands::Logout(args) => {
                let provider = args.provider.or_else(|| cli.provider.clone());
                match login::run_logout(provider.as_deref(), cli.config.as_deref()) {
                    Ok(()) => 0,
                    Err(e) => fail(e),
                }
            }
            Commands::Models => match load_cfg(&cli) {
                Ok(cfg) => {
                    misc::models_list(&cfg);
                    0
                }
                Err(e) => fail(e),
            },
            Commands::Mcp { cmd } => cmd_mcp(cli, cmd).await,
            Commands::Skills { cmd } => cmd_skills(cli, cmd),
            Commands::Doctor => match load_cfg(&cli) {
                Ok(cfg) => {
                    misc::doctor(&cfg);
                    0
                }
                Err(e) => fail(e),
            },
            Commands::Init(args) => cmd_init(cli, args),
            Commands::DebugMcpServer => match ris_mcp::mock_server::run_stdio().await {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("ris-mcp-mock: {e}");
                    1
                }
            },
        },
    }
}

fn fail(msg: String) -> i32 {
    eprintln!("ris: {msg}");
    1
}

fn workspace_dir(cli: &Cli) -> Result<PathBuf, String> {
    let p = match &cli.cwd {
        Some(c) => PathBuf::from(c),
        None => std::env::current_dir()
            .map_err(|e| format!("cannot determine current directory: {e}"))?,
    };
    let canon = p
        .canonicalize()
        .map_err(|e| format!("workspace `{}` is not accessible: {e}", p.display()))?;
    if !canon.is_dir() {
        return Err(format!(
            "workspace `{}` is not a directory",
            canon.display()
        ));
    }
    Ok(canon)
}

fn parse_mode(cli: &Cli) -> Result<Option<PermissionMode>, String> {
    cli.mode
        .as_deref()
        .map(|m| {
            PermissionMode::parse(m).ok_or_else(|| {
                format!("unknown mode `{m}` (use plan, default, accept-edits, yolo)")
            })
        })
        .transpose()
}

fn load_cfg_at(cli: &Cli, cwd: &Path) -> Result<RuntimeConfig, String> {
    let canon = cwd
        .canonicalize()
        .map_err(|e| format!("workspace `{}` is not accessible: {e}", cwd.display()))?;
    if !canon.is_dir() {
        return Err(format!(
            "workspace `{}` is not a directory",
            canon.display()
        ));
    }
    let overrides = CliOverrides {
        provider: cli.provider.clone(),
        model: cli.model.clone(),
        api_key: cli.api_key.clone(),
        base_url: cli.base_url.clone(),
        mode: parse_mode(cli)?,
        workspace: None,
        data_dir: cli.data_dir.clone(),
        config_file: cli.config.clone(),
        sandbox_mode: cli.sandbox.clone(),
        max_steps: None,
        yolo: cli.yolo,
        extra_writable: Vec::new(),
        trust_project: cli.trust_project,
    };
    RuntimeConfig::load(&canon, &overrides).map_err(|e| e.to_string())
}

fn load_cfg(cli: &Cli) -> Result<RuntimeConfig, String> {
    let cwd = workspace_dir(cli)?;
    load_cfg_at(cli, &cwd)
}

fn provider_hint() -> &'static str {
    "hint: run `ris login` to configure a provider and API key, or try the offline demo:\n      ris --provider mock --model mock-demo\n      ris run --provider mock --model mock-demo --yolo \"demo\""
}

async fn cmd_tui(cli: Cli) -> i32 {
    let cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ris: {e}");
            return 1;
        }
    };
    let history_path = cfg.paths.history_file.clone();
    let sidebar = cfg.ui.sidebar;
    let mouse = cfg.ui.mouse;
    let data_dir = cfg.paths.data_dir.clone();
    let default_provider = cfg.model.provider.clone();
    let default_model = cfg.model.name.clone();
    let runtime = match AgentRuntime::new(cfg).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ris: {e}");
            eprintln!("{hint}", hint = provider_hint());
            return 1;
        }
    };
    for w in runtime.startup_warnings() {
        eprintln!("ris: warning: {w}");
    }
    let store = JsonlStore::new(data_dir);

    // Resolve which session to open.
    let want_resume = cli.continue_ || cli.resume.is_some();
    let snapshot = if let Some(resume) = &cli.resume {
        if resume.is_empty() {
            resume_latest(&runtime).await
        } else {
            match misc::resolve_session(&store, resume).await {
                Ok(id) => runtime.snapshot(&id).await.map_err(|e| e.to_string()),
                Err(e) => Err(e),
            }
        }
    } else if want_resume {
        resume_latest(&runtime).await
    } else {
        runtime
            .create_session(CreateSessionRequest::default())
            .await
            .map_err(|e| e.to_string())
    };
    let snapshot = match snapshot {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ris: {e}");
            runtime.shutdown().await;
            return 1;
        }
    };
    let models = ModelsResponse {
        providers: runtime.model_catalog(),
        default_provider: Some(default_provider),
        default_model: Some(default_model),
    };
    let host = Arc::new(LocalHost::new(runtime.clone()));
    let options = TuiOptions {
        history_path: Some(history_path),
        sidebar,
        mouse,
    };
    let result = ris_tui::run(host, snapshot, models, options).await;
    runtime.shutdown().await;
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("ris: {e}");
            1
        }
    }
}

async fn resume_latest(runtime: &Arc<AgentRuntime>) -> Result<SessionSnapshot, String> {
    let sessions = runtime.list_sessions().await.map_err(|e| e.to_string())?;
    match sessions.first() {
        Some(s) => runtime.snapshot(&s.id).await.map_err(|e| e.to_string()),
        None => runtime
            .create_session(CreateSessionRequest::default())
            .await
            .map_err(|e| e.to_string()),
    }
}

async fn cmd_run(cli: Cli, args: RunArgs) -> i32 {
    let format = if args.final_json {
        OutputFormat::FinalJson
    } else if args.json {
        OutputFormat::Json
    } else {
        args.format
    };
    let output_schema = match args.output_schema.as_deref() {
        Some(raw) => {
            let trimmed = raw.trim();
            let text = if trimmed.starts_with('{') {
                trimmed.to_string()
            } else {
                match std::fs::read_to_string(trimmed) {
                    Ok(s) => s,
                    Err(e) => {
                        return fail(format!("cannot read --output-schema `{trimmed}`: {e}"));
                    }
                }
            };
            match serde_json::from_str::<serde_json::Value>(&text) {
                Ok(v) => Some(v),
                Err(e) => return fail(format!("invalid --output-schema JSON: {e}")),
            }
        }
        None => None,
    };
    let preset = match args.preset.as_deref() {
        Some(raw) => match ToolPreset::parse(raw) {
            Some(p) => p,
            None => {
                return fail(format!(
                    "unknown tool preset `{raw}` (expected minimal, coding, research, office, or custom)"
                ));
            }
        },
        None => ToolPreset::Coding,
    };
    let mut prompt = args.prompt.join(" ");
    if prompt.trim().is_empty() {
        use tokio::io::AsyncReadExt;
        let mut buf = String::new();
        if tokio::io::stdin().read_to_string(&mut buf).await.is_ok() {
            prompt = buf;
        }
    }
    if prompt.trim().is_empty() {
        eprintln!("ris: no prompt provided (pass it as an argument or on stdin)");
        return 1;
    }
    // Explicit --resume ID wins over -c; --resume without an ID and -c both mean
    // "latest session".
    let resume_spec: Option<String> = match (&cli.resume, cli.continue_) {
        (Some(id), _) if !id.is_empty() => Some(id.clone()),
        (Some(_), _) | (None, true) => Some(String::new()),
        (None, false) => None,
    };
    if let Some(url) = &args.remote {
        let client = RisClient::new(url.clone(), args.token.clone());
        let mode = if cli.yolo {
            Some(PermissionMode::Yolo)
        } else {
            match parse_mode(&cli) {
                Ok(m) => m,
                Err(e) => return fail(e),
            }
        };
        let create = CreateSessionRequest {
            provider: cli.provider.clone(),
            model: cli.model.clone(),
            mode,
            ..Default::default()
        };
        let resume = match resume_spec {
            None => None,
            Some(id) if id.is_empty() => Some(run_cmd::ResumeTarget::Latest),
            Some(id) => Some(run_cmd::ResumeTarget::Session(id)),
        };
        return run_cmd::run_remote(
            client,
            create,
            prompt,
            format,
            args.quiet,
            resume,
            output_schema,
        )
        .await;
    }
    let mut cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    if let Some(steps) = args.max_steps {
        cfg.agent.max_steps = steps.clamp(1, 500);
    }
    let resume = match resume_spec {
        None => None,
        Some(id) if id.is_empty() => Some(run_cmd::ResumeTarget::Latest),
        Some(id) => {
            let store = JsonlStore::new(cfg.paths.data_dir.clone());
            match misc::resolve_session(&store, &id).await {
                Ok(sid) => Some(run_cmd::ResumeTarget::Session(sid.to_string())),
                Err(e) => return fail(e),
            }
        }
    };
    run_cmd::run_local(
        cfg,
        prompt,
        format,
        args.quiet,
        resume,
        output_schema,
        preset,
    )
    .await
}

fn cmd_audit(cfg: RuntimeConfig, cmd: AuditCmd) -> i32 {
    let data_dir = cfg.paths.data_dir.clone();
    let result = match cmd {
        AuditCmd::Verify { file } => misc::audit_verify(&data_dir, file.as_deref()),
        AuditCmd::List { limit, json, file } => {
            misc::audit_list(&data_dir, limit, json, file.as_deref())
        }
    };
    match result {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

async fn cmd_serve(cli: Cli, args: ServeArgs) -> i32 {
    let cwd = match workspace_dir(&cli) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let base_cfg = match load_cfg_at(&cli, &cwd) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let mut root = match &args.workspace_root {
        Some(p) => PathBuf::from(p),
        None => base_cfg.server.workspace_root.clone(),
    };
    if !root.is_absolute() {
        root = cwd.join(root);
    }
    let workspace_root = match root.canonicalize() {
        Ok(r) if r.is_dir() => r,
        Ok(r) => {
            return fail(format!(
                "workspace root `{}` is not a directory",
                r.display()
            ));
        }
        Err(e) => {
            return fail(format!(
                "workspace root `{}` is not accessible: {e}",
                root.display()
            ));
        }
    };
    // Re-load configuration with the workspace root as the project directory.
    let mut cfg = if workspace_root != cwd {
        match load_cfg_at(&cli, &workspace_root) {
            Ok(c) => c,
            Err(e) => return fail(e),
        }
    } else {
        base_cfg
    };
    let token = args.token.clone().or(cfg.server.token.clone());
    let bind = args.bind.clone().unwrap_or_else(|| cfg.server.bind.clone());
    let cors = args.cors_origin.clone().or(cfg.server.cors_origin.clone());
    if let Err(e) = ris_server::validate_bind(&bind, &token) {
        eprintln!("ris: {e}");
        return 1;
    }
    cfg.server.bind = bind.clone();
    cfg.server.token = token.clone();
    cfg.server.workspace_root = workspace_root.clone();
    cfg.server.cors_origin = cors.clone();

    let preset = match args.preset.as_deref() {
        Some(raw) => match ToolPreset::parse(raw) {
            Some(p) => p,
            None => {
                return fail(format!(
                    "unknown tool preset `{raw}` (expected minimal, coding, research, office, or custom)"
                ));
            }
        },
        None => ToolPreset::Coding,
    };

    let runtime = match ris_core::RuntimeBuilder::new(cfg)
        .tool_preset(preset)
        .build()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ris: {e}");
            eprintln!("{hint}", hint = provider_hint());
            return 1;
        }
    };
    for w in runtime.startup_warnings() {
        eprintln!("ris: warning: {w}");
    }
    let listener = match tokio::net::TcpListener::bind(&bind).await {
        Ok(l) => l,
        Err(e) => {
            runtime.shutdown().await;
            return fail(format!("cannot bind {bind}: {e}"));
        }
    };
    let actual_addr = match listener.local_addr() {
        Ok(a) => a.to_string(),
        Err(_) => bind.clone(),
    };
    let state =
        ris_server::server_state(runtime.clone(), token.clone(), workspace_root.clone(), cors);
    if args.ready_json {
        use std::io::Write;
        let ready_line = serde_json::json!({
            "ready": true,
            "addr": actual_addr,
            "url": format!("http://{actual_addr}"),
            "version": env!("CARGO_PKG_VERSION"),
            "workspace": workspace_root.display().to_string(),
            "preset": preset.as_str(),
            "auth": token.is_some(),
        });
        println!("{ready_line}");
        let _ = std::io::stdout().flush();
    } else {
        println!("Ris server");
        println!("  url:            http://{actual_addr}");
        println!("  workspace root: {}", workspace_root.display());
        println!("  preset:         {}", preset.as_str());
        println!(
            "  auth:           {}",
            if token.is_some() {
                "bearer token required"
            } else {
                "none (loopback only)"
            }
        );
        println!("  web ui:         http://{actual_addr}/");
    }

    let stdin_eof = async {
        if args.exit_on_stdin_eof {
            use tokio::io::AsyncReadExt;
            let mut buf = [0u8; 64];
            let mut stdin = tokio::io::stdin();
            loop {
                match stdin.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        } else {
            std::future::pending::<()>().await;
        }
    };

    let res = tokio::select! {
        r = ris_server::run_with_listener(state, listener) => r,
        _ = tokio::signal::ctrl_c() => {
            if !args.ready_json {
                println!("\nShutting down…");
            }
            runtime.shutdown().await;
            return 0;
        }
        _ = stdin_eof => {
            runtime.shutdown().await;
            return 0;
        }
    };
    runtime.shutdown().await;
    match res {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

async fn cmd_attach(cli: Cli, args: AttachArgs) -> i32 {
    let client = RisClient::new(args.url.clone(), args.token.clone());
    let models = match client.models().await {
        Ok(m) => m,
        Err(e) => {
            eprintln!("ris: cannot connect to {}: {e}", args.url);
            return 1;
        }
    };
    let sessions = match client.list_sessions().await {
        Ok(s) => s,
        Err(e) => return fail(e.to_string()),
    };
    let snapshot = if let Some(first) = sessions.first() {
        match client.snapshot(&first.id).await {
            Ok(s) => s,
            Err(e) => return fail(e.to_string()),
        }
    } else {
        match client
            .create_session(&CreateSessionRequest::default())
            .await
        {
            Ok(s) => s,
            Err(e) => return fail(e.to_string()),
        }
    };
    let (history_path, sidebar, mouse) = match load_cfg(&cli) {
        Ok(c) => (Some(c.paths.history_file.clone()), c.ui.sidebar, c.ui.mouse),
        Err(_) => (
            Some(ris_core::config::default_data_dir().join("history.jsonl")),
            true,
            true,
        ),
    };
    let host = Arc::new(RemoteHost::new(Arc::new(client)));
    let options = TuiOptions {
        history_path,
        sidebar,
        mouse,
    };
    match ris_tui::run(host, snapshot, models, options).await {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

async fn cmd_sessions(cli: Cli, cmd: SessionsCmd) -> i32 {
    let cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    let res = match cmd {
        SessionsCmd::List => misc::sessions_list(&cfg).await,
        SessionsCmd::Show { id, json } => misc::sessions_show(&cfg, &id, json).await,
        SessionsCmd::Rename { id, title } => misc::sessions_rename(&cfg, &id, &title).await,
        SessionsCmd::Search { query } => misc::sessions_search(&cfg, &query).await,
        SessionsCmd::Delete { id } => misc::sessions_delete(&cfg, &id).await,
        SessionsCmd::Export { id, output } => {
            misc::sessions_export(&cfg, &id, output.as_deref()).await
        }
    };
    match res {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

async fn cmd_mcp(cli: Cli, cmd: McpCmd) -> i32 {
    let cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match cmd {
        McpCmd::List => {
            misc::mcp_list(&cfg).await;
            0
        }
        McpCmd::Test { name } => {
            misc::mcp_test(&cfg, name.as_deref()).await;
            0
        }
    }
}

fn cmd_skills(cli: Cli, cmd: SkillsCmd) -> i32 {
    let cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    match cmd {
        SkillsCmd::List => {
            misc::skills_list(&cfg);
            0
        }
        SkillsCmd::Show { name, args } => match misc::skills_show(&cfg, &name, &args) {
            Ok(()) => 0,
            Err(e) => fail(e),
        },
    }
}

fn cmd_init(cli: Cli, args: InitArgs) -> i32 {
    match workspace_dir(&cli).and_then(|ws| misc::init(&ws, args.force)) {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}
