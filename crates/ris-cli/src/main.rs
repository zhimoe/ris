mod acp;
mod help;
mod local_host;
mod login;
mod misc;
mod remote_host;
mod run_cmd;

use clap::{FromArgMatches, Parser, Subcommand};
use local_host::LocalHost;
use remote_host::RemoteHost;
use ris_core::AgentRuntime;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_core::store::JsonlStore;
use ris_tui::TuiOptions;
use ris_wire::RisClient;
use ris_wire::*;
use run_cmd::OutputFormat;
use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[derive(Parser, Debug, Default)]
#[command(
    name = "ris",
    version,
    about = concat!("Ris v", env!("CARGO_PKG_VERSION"), " · Terminal coding agent"),
    max_term_width = 100,
    after_help = "Examples:\n  ris                            Open an interactive session\n  ris auth login openai          Connect a provider\n  ris -m openai/gpt-5            Select a model for this session\n  ris run --json \"Review README\"  Stream events as JSON Lines\n\nUse ris <command> --help for details, or /help in a session."
)]
struct Cli {
    /// Use MODEL or PROVIDER/MODEL.
    #[arg(short = 'm', long, global = true)]
    model: Option<String>,
    /// Thinking effort: off, low, medium, high, xhigh or max.
    #[arg(long, global = true, value_name = "EFFORT")]
    effort: Option<String>,
    /// Choose auto or yolo (also accepts plan).
    #[arg(long, global = true, value_name = "MODE")]
    mode: Option<String>,
    /// Bypass approvals while retaining hard blocks.
    #[arg(long, global = true)]
    yolo: bool,
    /// Set the workspace directory.
    #[arg(long, global = true)]
    cwd: Option<String>,
    /// Use this user configuration file.
    #[arg(long, global = true)]
    config: Option<String>,
    /// Override the key (prefer an environment variable).
    #[arg(long, global = true, hide_env_values = true)]
    api_key: Option<String>,
    /// Override the provider endpoint.
    #[arg(long, global = true)]
    base_url: Option<String>,
    /// Session storage (default $RIS_HOME or ~/.ris).
    #[arg(long, global = true)]
    data_dir: Option<String>,
    /// Choose read_only, workspace_write or danger_full_access.
    #[arg(long, global = true)]
    sandbox: Option<String>,
    /// Continue the latest workspace session.
    #[arg(short = 'c', long = "continue", global = true)]
    continue_: bool,
    /// Resume by ID or use the latest session.
    #[arg(long, global = true, num_args = 0..=1, default_missing_value = "", value_name = "ID")]
    resume: Option<String>,
    /// Verbose diagnostics on stderr.
    #[arg(long, global = true)]
    verbose: bool,
    /// Trust project endpoints, hooks and local MCP servers.
    #[arg(long, global = true)]
    trust_project: bool,
    /// Run a one-shot headless prompt and exit (shortcut for `ris run`).
    #[arg(short = 'p', long = "print", value_name = "PROMPT")]
    print_prompt: Option<String>,
    #[command(subcommand)]
    command: Option<Commands>,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run a prompt and exit.
    Run(RunArgs),
    /// Manage persisted sessions.
    Sessions {
        #[command(subcommand)]
        cmd: SessionsCmd,
    },
    /// Inspect or verify the audit log.
    Audit {
        #[command(subcommand)]
        cmd: AuditCmd,
    },
    /// Manage saved provider credentials.
    Auth {
        #[command(subcommand)]
        cmd: AuthCmd,
    },
    /// List models or manage the user default.
    Models {
        /// Filter by provider ID.
        #[arg(value_name = "PROVIDER")]
        target: Option<String>,
        #[command(subcommand)]
        cmd: Option<ModelCmd>,
        /// Include providers without credentials.
        #[arg(long)]
        all: bool,
        /// Print machine-readable JSON.
        #[arg(long, global = true)]
        json: bool,
    },
    /// List or test MCP servers.
    Mcp {
        #[command(subcommand)]
        cmd: McpCmd,
    },
    /// List skills and inspect their instructions.
    Skills {
        #[command(subcommand)]
        cmd: SkillsCmd,
    },
    /// Start the HTTP + SSE API and Web UI server.
    Serve(ServeArgs),
    /// Run Agent Client Protocol (ACP v1) on stdio.
    Acp(AcpArgs),
    /// Attach the full-screen TUI to a remote Ris server.
    Attach(AttachArgs),
    /// Check providers, sandbox and storage.
    Doctor,
    /// Create a starter .ris/config.toml and AGENTS.md.
    Init(InitArgs),
    /// Manage persistent trust for a project workspace.
    Trust(TrustArgs),
    /// Internal mock MCP stdio server used by tests and demos.
    #[command(name = "debug-mcp-server", hide = true)]
    DebugMcpServer,
}

#[derive(clap::Args, Debug, Default)]
struct RunArgs {
    /// Omit to read the prompt from stdin.
    #[arg(value_name = "PROMPT")]
    prompt: Vec<String>,
    /// Output format: text, json or final-json.
    #[arg(long, value_enum, default_value = "text", hide_possible_values = true)]
    format: OutputFormat,
    /// Stream events as JSON Lines.
    #[arg(long)]
    json: bool,
    /// Print one JSON summary when done.
    #[arg(long)]
    final_json: bool,
    /// Validate the final response against a JSON Schema.
    #[arg(long, value_name = "JSON_OR_PATH")]
    output_schema: Option<String>,
    /// Write the final response to a file.
    #[arg(long, value_name = "PATH")]
    output_file: Option<String>,
    /// Attach an image file (repeatable).
    #[arg(long = "image", value_name = "PATH")]
    images: Vec<String>,
    /// Run in autonomous goal loop mode.
    #[arg(long)]
    goal: bool,
    /// Verification shell command for --goal mode.
    #[arg(long, value_name = "CMD")]
    verify: Option<String>,
    /// Maximum outer cycles for --goal mode (default 8).
    #[arg(long, value_name = "N")]
    cycles: Option<u32>,
    /// Maximum USD budget for --goal mode.
    #[arg(long, value_name = "USD")]
    budget: Option<f64>,
    /// Skip connecting configured MCP servers for this run.
    #[arg(long)]
    no_mcp: bool,
    /// Disable sandbox network access for this run.
    #[arg(long)]
    no_net: bool,
    /// Tool preset: minimal, coding, research, office, or custom.
    #[arg(long)]
    preset: Option<String>,
    /// Maximum agent steps for this run.
    #[arg(long)]
    max_steps: Option<u32>,
    /// Suppress progress messages on stderr.
    #[arg(long)]
    quiet: bool,
    /// Run on a remote Ris server.
    #[arg(long, value_name = "URL")]
    remote: Option<String>,
    /// Authenticate to the remote server.
    #[arg(long, env = "RIS_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

#[derive(clap::Args, Debug, Default)]
struct AcpArgs {
    /// Skip connecting configured MCP servers.
    #[arg(long)]
    no_mcp: bool,
    /// Disable sandbox network access.
    #[arg(long)]
    no_net: bool,
    /// Tool preset: minimal, coding, research, office, or custom.
    #[arg(long)]
    preset: Option<String>,
}

#[derive(clap::Args, Debug)]
struct TrustArgs {
    /// Workspace directory (defaults to current directory).
    #[arg(value_name = "DIR")]
    dir: Option<String>,
    /// Revoke trust for the workspace.
    #[arg(long)]
    revoke: bool,
}

#[derive(clap::Args, Debug)]
struct ServeArgs {
    /// Listen on HOST:PORT (port 0 selects a free port).
    #[arg(long)]
    bind: Option<String>,
    /// Set the server token (prefer RIS_SERVER_TOKEN).
    #[arg(long)]
    token: Option<String>,
    /// Keep sessions within this directory.
    #[arg(long, value_name = "DIR")]
    workspace_root: Option<String>,
    /// Allow browser requests from this origin.
    #[arg(long, value_name = "ORIGIN")]
    cors_origin: Option<String>,
    /// Public base URL to enable text-only A2A endpoints.
    #[arg(long, value_name = "URL")]
    a2a_base_url: Option<String>,
    /// Tool preset: minimal, coding, research, office, or custom.
    #[arg(long)]
    preset: Option<String>,
    /// Print a JSON readiness event after binding.
    #[arg(long)]
    ready_json: bool,
    /// Shut down when stdin closes.
    #[arg(long)]
    exit_on_stdin_eof: bool,
}

#[derive(clap::Args, Debug)]
struct AttachArgs {
    /// Ris server URL, e.g. http://127.0.0.1:8787
    url: String,
    /// Authenticate to the remote server.
    #[arg(long, env = "RIS_TOKEN", hide_env_values = true)]
    token: Option<String>,
}

#[derive(Subcommand, Debug)]
enum SessionsCmd {
    /// List sessions.
    List,
    /// Show one session (accepts a unique id prefix).
    Show {
        /// Session ID or unique prefix.
        id: String,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
    /// Rename a session.
    Rename {
        /// Session ID or unique prefix.
        id: String,
        /// New session title.
        title: String,
    },
    /// Search sessions by title or message content.
    Search {
        /// Text to find.
        query: String,
    },
    /// Delete a session.
    Delete {
        /// Session ID or unique prefix.
        id: String,
    },
    /// Export a session as Markdown.
    Export {
        /// Session ID or unique prefix.
        id: String,
        /// Write Markdown to this path instead of stdout.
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
    Test {
        /// Server to test. Omit to test all servers.
        name: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum SkillsCmd {
    /// List discovered skills and instruction files.
    List,
    /// Show a skill's expanded instructions.
    Show {
        /// Skill name.
        name: String,
        /// Values for the skill placeholders.
        #[arg(long, default_value = "", hide_default_value = true)]
        args: String,
    },
}

#[derive(Subcommand, Debug)]
enum ModelCmd {
    /// Show or set the user default for new launches.
    Default {
        /// Omit to print the current user default.
        #[arg(value_name = "PROVIDER/MODEL")]
        selection: Option<String>,
    },
}

#[derive(Subcommand, Debug)]
enum AuthCmd {
    /// Connect a provider or replace its saved API key.
    Login(LoginArgs),
    /// Remove a saved API key.
    Logout(LogoutArgs),
    /// Show credential sources without making network requests.
    Status {
        /// Filter by provider ID.
        provider: Option<String>,
        /// Print machine-readable JSON.
        #[arg(long)]
        json: bool,
    },
}

#[derive(clap::Args, Debug, Default)]
struct LoginArgs {
    /// Provider ID. Omit to select interactively.
    #[arg(value_name = "PROVIDER")]
    target: Option<String>,
    /// Custom protocol: openai_chat, openai_responses, anthropic or gemini.
    #[arg(long, value_name = "FORMAT")]
    format: Option<String>,
    /// Read one key from stdin. Requires a provider ID.
    #[arg(long)]
    api_key_stdin: bool,
    /// Skip setting the first login as the default.
    #[arg(long)]
    no_default: bool,
    /// Make this model the user default.
    #[arg(long, conflicts_with = "no_default")]
    set_default: bool,
}

#[derive(clap::Args, Debug)]
struct LogoutArgs {
    /// Provider ID. Omit to select interactively.
    #[arg(value_name = "PROVIDER")]
    provider: Option<String>,
}

#[derive(clap::Args, Debug)]
struct InitArgs {
    /// Overwrite existing project configuration and AGENTS.md.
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
    let mut matches = help::command().get_matches();
    let cli = Cli::from_arg_matches_mut(&mut matches).unwrap_or_else(|e| e.exit());
    let is_tui = (cli.command.is_none() && cli.print_prompt.is_none())
        || matches!(cli.command, Some(Commands::Attach(_)));
    let is_stdio_proto = matches!(cli.command, Some(Commands::DebugMcpServer))
        || (matches!(cli.command, Some(Commands::Acp(_))) && !cli.verbose);
    if !is_tui && !is_stdio_proto {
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
        None => {
            if let Some(prompt) = cli.print_prompt.take() {
                let args = RunArgs {
                    prompt: vec![prompt],
                    ..Default::default()
                };
                cmd_run(cli, args).await
            } else {
                cmd_tui(cli).await
            }
        }
        Some(cmd) => match cmd {
            Commands::Run(args) => cmd_run(cli, args).await,
            Commands::Serve(args) => cmd_serve(cli, args).await,
            Commands::Acp(args) => cmd_acp(cli, args).await,
            Commands::Attach(args) => cmd_attach(cli, args).await,
            Commands::Sessions { cmd } => cmd_sessions(cli, cmd).await,
            Commands::Audit { cmd } => match load_cfg(&cli) {
                Ok(cfg) => cmd_audit(cfg, cmd),
                Err(e) => fail(e),
            },
            Commands::Auth { cmd } => auth(&cli, cmd),
            Commands::Models {
                target,
                cmd,
                all,
                json,
            } => {
                let result = match cmd {
                    Some(ModelCmd::Default { .. }) if target.is_some() || all => {
                        Err("use ris models default [provider/model]".into())
                    }
                    Some(ModelCmd::Default { selection }) => {
                        login::model_default(&cli, selection.as_deref(), json)
                    }
                    None => login::models(&cli, target.as_deref(), all, json).await,
                };
                match result {
                    Ok(()) => 0,
                    Err(e) => fail(e),
                }
            }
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
            Commands::Trust(args) => cmd_trust(cli, args),
            Commands::DebugMcpServer => match ris_core::mcp::mock_server::run_stdio().await {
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
        provider: None,
        model: cli.model.clone(),
        effort: cli.effort.clone(),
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

fn auth(cli: &Cli, cmd: AuthCmd) -> i32 {
    let config = cli.config.as_deref();
    let result = match cmd {
        AuthCmd::Login(args) => login::login(cli, args, false).map(|_| ()),
        AuthCmd::Logout(args) => login::run_logout(args.provider.as_deref(), config),
        AuthCmd::Status { provider, json } => login::status(config, provider.as_deref(), json),
    };
    match result {
        Ok(()) => 0,
        Err(e) => fail(e),
    }
}

fn provider_hint() -> &'static str {
    "hint: run `ris auth login` to configure a provider and API key, or try the offline demo:\n      ris -m mock/mock-demo\n      ris run -m mock/mock-demo --yolo \"demo\""
}

async fn cmd_tui(mut cli: Cli) -> i32 {
    let mut cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ris: {e}");
            return 1;
        }
    };
    if cli.model.is_none()
        && !cli.continue_
        && cli.resume.is_none()
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal()
        && !cfg.providers[&cfg.model.provider].available()
    {
        let ready: Vec<_> = cfg
            .providers
            .values()
            .filter(|p| p.api_key.is_some() && p.available())
            .collect();
        let (provider, model) = if !cfg.has_explicit_default
            && let [p] = ready.as_slice()
        {
            (p.id.clone(), p.default_model.clone())
        } else {
            match login::login(&cli, LoginArgs::default(), true) {
                Ok(selection) => selection,
                Err(e) => return fail(e),
            }
        };
        cli.model = Some(format!("{provider}/{model}"));
        cfg = match load_cfg(&cli) {
            Ok(c) => c,
            Err(e) => return fail(e),
        };
    }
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
    let host = Arc::new(LocalHost::new(runtime.clone(), cli.config.clone()));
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
    let mut attached_images: Vec<InputImage> = Vec::new();
    for path_str in &args.images {
        match ris_core::tools::fs::load_input_image(Path::new(path_str)) {
            Ok(img) => attached_images.push(img),
            Err(e) => return fail(e),
        }
    }
    let output_file = args.output_file.map(PathBuf::from);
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
        let mut provider = None;
        let mut model = cli.model.clone();
        if let Some(raw) = cli.model.as_deref().filter(|s| s.contains('/')) {
            let catalog = match client.models().await {
                Ok(m) => m,
                Err(e) => return fail(e.to_string()),
            };
            let (prefix, name) =
                split_model_ref(raw, |id| catalog.providers.iter().any(|p| p.id == id));
            if let Some(id) = prefix {
                if name.trim().is_empty() {
                    return fail("empty model ID".into());
                }
                provider = Some(id.into());
                model = Some(name.into());
            }
        }
        let create = CreateSessionRequest {
            provider,
            model,
            mode,
            ..Default::default()
        };
        let resume = match resume_spec {
            None => None,
            Some(id) if id.is_empty() => Some(run_cmd::ResumeTarget::Latest),
            Some(id) => Some(run_cmd::ResumeTarget::Session(id)),
        };
        let goal_spec = if args.goal || args.verify.is_some() {
            Some(GoalSpec {
                goal: prompt.clone(),
                verify_command: args.verify,
                max_cycles: args.cycles.unwrap_or(8).clamp(1, 30),
                max_steps_per_turn: args.max_steps,
                max_cost_usd: args.budget,
                no_progress_limit: 2,
            })
        } else {
            None
        };
        return run_cmd::run_remote(
            client,
            create,
            prompt,
            attached_images,
            format,
            args.quiet,
            resume,
            output_schema,
            output_file,
            cli.effort.clone(),
            goal_spec,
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
    if args.no_net {
        cfg.sandbox.network = false;
    }
    if args.no_mcp {
        cfg.mcp_servers.clear();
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
    let goal_spec = if args.goal || args.verify.is_some() {
        Some(GoalSpec {
            goal: prompt.clone(),
            verify_command: args.verify,
            max_cycles: args.cycles.unwrap_or(8).clamp(1, 30),
            max_steps_per_turn: args.max_steps,
            max_cost_usd: args.budget,
            no_progress_limit: 2,
        })
    } else {
        None
    };
    run_cmd::run_local(
        cfg,
        prompt,
        attached_images,
        format,
        args.quiet,
        resume,
        output_schema,
        preset,
        output_file,
        goal_spec,
    )
    .await
}

fn cmd_trust(cli: Cli, args: TrustArgs) -> i32 {
    let dir = match args.dir {
        Some(d) => PathBuf::from(d),
        None => match workspace_dir(&cli) {
            Ok(d) => d,
            Err(e) => return fail(e),
        },
    };
    let canon = match dir.canonicalize() {
        Ok(c) => c,
        Err(e) => {
            return fail(format!(
                "workspace `{}` is not accessible: {e}",
                dir.display()
            ));
        }
    };
    let data_dir = cli
        .data_dir
        .as_deref()
        .map(PathBuf::from)
        .unwrap_or_else(ris_core::config::default_data_dir);
    if args.revoke {
        return match ris_core::config::untrust_project(&data_dir, &canon) {
            Ok(()) => {
                println!("Revoked project trust for {}", canon.display());
                0
            }
            Err(e) => fail(e.to_string()),
        };
    }
    let project_cfg = canon.join(".ris").join("config.toml");
    if !project_cfg.is_file() {
        return fail(format!(
            "no project config found at `{}` (run `ris init` first)",
            project_cfg.display()
        ));
    }
    match ris_core::config::trust_project(&data_dir, &canon, &project_cfg) {
        Ok(digest) => {
            println!("Trusted {} (sha256: {})", canon.display(), &digest[..12]);
            0
        }
        Err(e) => fail(e.to_string()),
    }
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
    let a2a_base_url = args
        .a2a_base_url
        .clone()
        .or(cfg.server.a2a_base_url.clone());
    if let Err(e) = ris_server::validate_bind(&bind, &token) {
        eprintln!("ris: {e}");
        return 1;
    }
    cfg.server.bind = bind.clone();
    cfg.server.token = token.clone();
    cfg.server.workspace_root = workspace_root.clone();
    cfg.server.cors_origin = cors.clone();
    cfg.server.a2a_base_url = a2a_base_url.clone();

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
    let state = ris_server::server_state_with_a2a(
        runtime.clone(),
        token.clone(),
        workspace_root.clone(),
        cors,
        a2a_base_url,
    );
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
            false,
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

async fn cmd_acp(cli: Cli, args: AcpArgs) -> i32 {
    let mut cfg = match load_cfg(&cli) {
        Ok(c) => c,
        Err(e) => return fail(e),
    };
    if args.no_net {
        cfg.sandbox.network = false;
    }
    let preset = match args.preset.as_deref() {
        Some(raw) => match ToolPreset::parse(raw) {
            Some(p) => p,
            None => {
                return fail(format!(
                    "invalid --preset `{raw}` (use minimal, coding, research, office, or custom)"
                ));
            }
        },
        None => ToolPreset::Coding,
    };
    let runtime = match ris_core::RuntimeBuilder::new(cfg)
        .tool_preset(preset)
        .interactive_questions(false)
        .connect_mcp(!args.no_mcp)
        .build()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ris: {e}");
            eprintln!("{}", provider_hint());
            return 1;
        }
    };
    let result = acp::run_stdio(runtime.clone()).await;
    runtime.shutdown().await;
    match result {
        Ok(()) => 0,
        Err(e) => fail(format!("acp error: {e}")),
    }
}
