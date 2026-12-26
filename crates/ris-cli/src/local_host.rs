use async_trait::async_trait;
use ris_core::AgentRuntime;
use ris_tui::TuiHost;
use ris_wire::*;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

/// In-process host that binds the TUI directly to `AgentRuntime`.
pub(crate) struct LocalHost {
    config: Option<String>,
    pub runtime: Arc<AgentRuntime>,
    subs: Mutex<HashMap<SessionId, CancellationToken>>,
}

impl LocalHost {
    pub(crate) fn new(runtime: Arc<AgentRuntime>, config: Option<String>) -> Self {
        Self {
            config,
            runtime,
            subs: Mutex::new(HashMap::new()),
        }
    }
}

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

#[async_trait]
impl TuiHost for LocalHost {
    fn manages_providers(&self) -> bool {
        true
    }

    fn connect(
        &self,
        target: Option<String>,
        ask: &mut ris_tui::Prompt<'_>,
    ) -> Result<String, String> {
        let cli = super::Cli {
            config: self.config.clone(),
            ..Default::default()
        };
        let (id, _) = super::login::wizard(
            &cli,
            super::LoginArgs {
                target,
                no_default: true,
                ..Default::default()
            },
            false,
            true,
            ask,
            &mut std::io::sink(),
        )?;
        let user = ris_core::config::RuntimeConfig::load_user(
            self.config.as_deref().map(std::path::Path::new),
        )
        .map_err(e)?;
        self.runtime.refresh_provider(user, &id).map_err(e)?;
        Ok(id)
    }

    fn save_default(&self, provider: &str, model: &str) -> Result<(), String> {
        use ris_core::config::{RuntimeConfig, set_user_default, user_config_path};
        let path = self.config.as_deref().map(std::path::Path::new);
        if !RuntimeConfig::load_user(path)
            .map_err(e)?
            .providers
            .contains_key(provider)
        {
            return Err("Connect this provider in user settings first".into());
        }
        set_user_default(&user_config_path(path), provider, model).map_err(e)
    }

    async fn list_sessions(&self) -> Result<Vec<SessionSummary>, String> {
        self.runtime.list_sessions().await.map_err(e)
    }

    async fn search_sessions(&self, query: &str) -> Result<Vec<SessionSummary>, String> {
        self.runtime.search_sessions(query, 50).await.map_err(e)
    }

    async fn complete_mention(&self, id: &SessionId, prefix: &str) -> Result<Vec<String>, String> {
        let ws = match self.runtime.snapshot(id).await {
            Ok(snap) => std::path::PathBuf::from(snap.meta.cwd),
            Err(_) => self.runtime.config().workspace.clone(),
        };
        let query = prefix.to_string();
        tokio::task::spawn_blocking(move || collect_mention_candidates(&ws, &query, 12))
            .await
            .map_err(e)
    }

    async fn load_snapshot(&self, id: &SessionId) -> Result<SessionSnapshot, String> {
        self.runtime.snapshot(id).await.map_err(e)
    }

    async fn create_session(&self) -> Result<SessionSnapshot, String> {
        self.runtime
            .create_session(CreateSessionRequest::default())
            .await
            .map_err(e)
    }

    async fn submit(&self, id: &SessionId, req: SubmitRequest) -> Result<SubmitOutcome, String> {
        self.runtime.submit(id, req).await.map_err(e)
    }

    async fn cancel(&self, id: &SessionId) -> Result<(), String> {
        self.runtime.cancel(id).await.map_err(e)
    }

    async fn approve(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        choice: ApprovalChoice,
    ) -> Result<(), String> {
        self.runtime
            .approve(id, request_id.clone(), choice)
            .await
            .map_err(e)
    }

    async fn answer_question(
        &self,
        id: &SessionId,
        request_id: &RequestId,
        answer: String,
    ) -> Result<(), String> {
        self.runtime
            .answer_question(id, request_id.clone(), answer)
            .await
            .map_err(e)
    }

    async fn set_mode(&self, id: &SessionId, mode: PermissionMode) -> Result<(), String> {
        self.runtime.set_mode(id, mode).await.map_err(e)
    }

    async fn set_model(&self, id: &SessionId, provider: &str, model: &str) -> Result<(), String> {
        self.runtime.set_model(id, provider, model).await.map_err(e)
    }

    async fn set_effort(
        &self,
        id: &SessionId,
        effort: Option<String>,
    ) -> Result<Option<String>, String> {
        self.runtime.set_effort(id, effort).await.map_err(e)
    }

    async fn rename_session(&self, id: &SessionId, title: &str) -> Result<(), String> {
        self.runtime
            .rename_session(id, title)
            .await
            .map(|_| ())
            .map_err(e)
    }

    async fn session_changes(&self, id: &SessionId) -> Result<Vec<FileChangeSummary>, String> {
        self.runtime.session_changes(id).await.map_err(e)
    }

    async fn rewind_preview(
        &self,
        id: &SessionId,
        entry_id: &EntryId,
    ) -> Result<RewindPreviewResponse, String> {
        self.runtime
            .rewind_preview(id, entry_id.clone())
            .await
            .map_err(e)
    }

    async fn start_goal(&self, id: &SessionId, spec: GoalSpec) -> Result<GoalState, String> {
        self.runtime.start_goal(id, spec).await.map_err(e)
    }

    async fn goal_status(&self, id: &SessionId) -> Result<Option<GoalState>, String> {
        Ok(self.runtime.goal_status(id))
    }

    async fn stop_goal(&self, id: &SessionId) -> Result<Option<GoalState>, String> {
        self.runtime.stop_goal(id).await.map_err(e)
    }

    async fn run_shell_escape(&self, id: &SessionId, command: &str) -> Result<String, String> {
        let snap = self.runtime.snapshot(id).await.map_err(e)?;
        let ws = std::path::PathBuf::from(&snap.meta.cwd);
        let cfg = self.runtime.config();
        let policy = ris_core::policy::PolicyEngine::new(
            snap.meta.mode,
            &cfg.permissions.allow,
            &cfg.permissions.deny,
            &ws,
        );
        let desc = ris_core::tools::PermissionDescriptor {
            effect: ToolEffect::Exec,
            summary: command.to_string(),
            target: Some(command.to_string()),
            preview: None,
        };
        let decision = policy.evaluate("shell", &desc, true);
        if matches!(decision.decision, ris_core::policy::Decision::Deny) {
            return Err(decision
                .provenance
                .detail
                .unwrap_or_else(|| "command blocked by policy".into()));
        }
        let sandbox = ris_core::sandbox::create_sandbox(ris_core::sandbox::SandboxPolicy {
            mode: cfg.sandbox.mode,
            workspace: ws.clone(),
            extra_writable: cfg.sandbox.extra_writable.clone(),
            network: cfg.sandbox.network,
        });
        let req = ris_core::sandbox::platform_shell_command(command)
            .cwd(ws)
            .timeout_ms(60_000)
            .max_output_bytes(32_768);
        let out = sandbox.execute(req, None).await.map_err(e)?;
        let mut combined = String::new();
        if !out.stdout.is_empty() {
            combined.push_str(&out.stdout);
        }
        if !out.stderr.is_empty() {
            if !combined.is_empty() && !combined.ends_with('\n') {
                combined.push('\n');
            }
            combined.push_str(&out.stderr);
        }
        if let Some(code) = out.exit_code
            && code != 0
        {
            combined.push_str(&format!("\n[exit {code}]"));
        }
        Ok(ris_core::redact::redact_secrets(&combined))
    }

    async fn inspect_info(
        &self,
        id: &SessionId,
        topic: &str,
        arg: &str,
    ) -> Result<(String, Vec<String>), String> {
        let snap = self.runtime.snapshot(id).await.map_err(e)?;
        let ws = std::path::PathBuf::from(&snap.meta.cwd);
        match topic {
            "diff" => {
                let mut cmd = std::process::Command::new("git");
                cmd.arg("diff");
                let a = arg.trim();
                if a == "staged" || a == "--staged" || a == "--cached" {
                    cmd.arg("--cached");
                } else if !a.is_empty() {
                    cmd.arg("--").arg(a);
                }
                let output = cmd.current_dir(&ws).output().map_err(e)?;
                let text = String::from_utf8_lossy(&output.stdout);
                let lines = if text.trim().is_empty() {
                    vec!["No diff.".into()]
                } else {
                    text.lines().take(400).map(str::to_string).collect()
                };
                Ok(("Git Diff".into(), lines))
            }
            "memory" => {
                let store = ris_core::memory::MemoryStore::default_store();
                let trimmed = arg.trim();
                if let Some(rest) = trimmed.strip_prefix("add ") {
                    let entry = store.add(rest, vec![])?;
                    return Ok((
                        "Personal Memory".into(),
                        vec![format!("Saved `{}`: {}", entry.id, entry.content)],
                    ));
                }
                if let Some(rest) = trimmed.strip_prefix("delete ") {
                    let removed = store.delete(rest)?;
                    return Ok((
                        "Personal Memory".into(),
                        vec![format!("Deleted `{}`.", removed.id)],
                    ));
                }
                let entries = store.list()?;
                let mut lines = vec![format!("Store: {}", store.path().display()), String::new()];
                if entries.is_empty() {
                    lines.push("No saved personal memories.".into());
                    lines.push("Use `/memory add <note>` or `/memory delete <id>`.".into());
                } else {
                    for entry in entries {
                        lines.push(format!("{}\t{}", entry.id, entry.content));
                    }
                }
                Ok(("Personal Memory".into(), lines))
            }
            "skills" => {
                let home = ris_core::config::home_dir();
                let reg = ris_core::skills::SkillRegistry::discover(
                    &ws,
                    home.as_deref(),
                    &self.runtime.config().skills_extra_dirs,
                );
                let lines = if reg.skills().is_empty() {
                    vec!["No skills discovered in workspace or user directories.".into()]
                } else {
                    reg.skills()
                        .iter()
                        .map(|s| format!("{}\t{}", s.name, s.description))
                        .collect()
                };
                Ok(("Skills".into(), lines))
            }
            "mcp" => {
                let servers = &self.runtime.config().mcp_servers;
                let ready = self.runtime.mcp_ready();
                let connected: HashMap<String, usize> = self
                    .runtime
                    .mcp()
                    .servers_summary()
                    .into_iter()
                    .map(|s| (s.name, s.tool_count))
                    .collect();
                let warnings = self.runtime.mcp().warnings();
                let mut lines = if servers.is_empty() {
                    vec!["No MCP servers configured.".into()]
                } else {
                    servers
                        .iter()
                        .map(|(name, cfg)| {
                            let state = if !cfg.enabled {
                                "disabled".to_string()
                            } else if let Some(count) = connected.get(name) {
                                let suffix = if cfg.is_deferred() { ", deferred" } else { "" };
                                format!("connected ({count} tools{suffix})")
                            } else if !ready {
                                "connecting…".to_string()
                            } else {
                                "unavailable".to_string()
                            };
                            format!("{name}\t{state}")
                        })
                        .collect()
                };
                if !warnings.is_empty() {
                    lines.push(String::new());
                    lines.push("## Warnings".into());
                    lines.extend(warnings);
                }
                Ok(("MCP Servers".into(), lines))
            }
            "doctor" => {
                let cfg = self.runtime.config();
                let sandbox = ris_core::sandbox::create_sandbox(ris_core::sandbox::SandboxPolicy {
                    mode: cfg.sandbox.mode,
                    workspace: ws.clone(),
                    extra_writable: cfg.sandbox.extra_writable.clone(),
                    network: cfg.sandbox.network,
                });
                let sb = sandbox.info();
                let lines = vec![
                    format!("Version:\tris {}", env!("CARGO_PKG_VERSION")),
                    format!("Workspace:\t{}", ws.display()),
                    format!("Project trusted:\t{}", cfg.project_trusted),
                    format!(
                        "Sandbox:\t{} ({})",
                        sb.backend,
                        if sb.enforced { "enforced" } else { "host" }
                    ),
                    format!("Sandbox detail:\t{}", sb.detail),
                    format!("Default model:\t{}/{}", cfg.model.provider, cfg.model.name),
                    format!("Data dir:\t{}", cfg.paths.data_dir.display()),
                ];
                Ok(("Doctor".into(), lines))
            }
            other => Err(format!("unknown inspect topic `{other}`")),
        }
    }

    async fn compact(&self, id: &SessionId) -> Result<(), String> {
        self.runtime.compact(id).await.map_err(e)
    }

    async fn rewind(&self, id: &SessionId, entry_id: &EntryId) -> Result<SessionSnapshot, String> {
        self.runtime.rewind(id, entry_id.clone()).await.map_err(e)
    }

    async fn fork(&self, id: &SessionId) -> Result<SessionSnapshot, String> {
        self.runtime.fork_session(id).await.map_err(e)
    }

    async fn remove_queued(&self, id: &SessionId, queue_id: &str) -> Result<(), String> {
        self.runtime.remove_queued(id, queue_id).await.map_err(e)
    }

    async fn list_models(&self) -> Result<ModelsResponse, String> {
        let cfg = self.runtime.config();
        Ok(ModelsResponse {
            providers: self.runtime.model_catalog_live().await,
            default_provider: Some(cfg.model.provider.clone()),
            default_model: Some(cfg.model.name.clone()),
        })
    }

    async fn subscribe(
        &self,
        id: &SessionId,
        after_seq: u64,
        sink: tokio::sync::mpsc::UnboundedSender<AgentEvent>,
    ) -> Result<(), String> {
        // Cancel all previous session forwarders on session switch or resync so
        // switched-away sessions never leak background subscription tasks.
        let token = CancellationToken::new();
        {
            let mut subs = self.subs.lock().await;
            for (_, old) in subs.drain() {
                old.cancel();
            }
            subs.insert(id.clone(), token.clone());
        }
        let mut sub = self
            .runtime
            .subscribe(id, Some(after_seq))
            .await
            .map_err(e)?;
        let token2 = token.clone();
        tokio::spawn(async move {
            for ev in std::iter::from_fn(|| sub.next_replay()) {
                if sink.send(ev).is_err() {
                    return;
                }
            }
            loop {
                tokio::select! {
                    _ = token2.cancelled() => return,
                    ev = sub.recv() => match ev {
                        Some(ev) => {
                            if sink.send(ev).is_err() {
                                return;
                            }
                        }
                        None => return,
                    }
                }
            }
        });
        Ok(())
    }
}

fn collect_mention_candidates(
    workspace: &std::path::Path,
    query: &str,
    limit: usize,
) -> Vec<String> {
    if !workspace.is_dir() {
        return Vec::new();
    }
    let mut files = Vec::new();
    walk_mention_dir(workspace, workspace, 0, &mut files);
    let q = query.trim().to_ascii_lowercase();
    let mut scored: Vec<(u8, String)> = files
        .into_iter()
        .filter_map(|rel| {
            if q.is_empty() {
                return Some((0, rel));
            }
            let lower = rel.to_ascii_lowercase();
            let base = lower.rsplit('/').next().unwrap_or(&lower);
            if base.starts_with(&q) {
                Some((0, rel))
            } else if lower.starts_with(&q) {
                Some((1, rel))
            } else if base.contains(&q) {
                Some((2, rel))
            } else if lower.contains(&q) {
                Some((3, rel))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(limit).map(|(_, p)| p).collect()
}

fn walk_mention_dir(
    root: &std::path::Path,
    dir: &std::path::Path,
    depth: usize,
    out: &mut Vec<String>,
) {
    const SKIP: &[&str] = &[
        ".git",
        "target",
        "node_modules",
        ".venv",
        "venv",
        "__pycache__",
        "dist",
        "build",
    ];
    if depth > 5 || out.len() >= 1_000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= 1_000 {
            return;
        }
        let Ok(ft) = entry.file_type() else { continue };
        if ft.is_symlink() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        if ft.is_dir() {
            if !SKIP.contains(&name_str.as_ref()) {
                walk_mention_dir(root, &path, depth + 1, out);
            }
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}
