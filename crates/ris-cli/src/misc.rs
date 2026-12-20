//! Non-runtime CLI commands: sessions, models, mcp, skills, doctor, init.

use ris_core::audit::{audit_path, read_entries, verify_file};
use ris_core::config::RuntimeConfig;
use ris_mcp::McpManager;
use ris_protocol::*;
use ris_sandbox::{SandboxPolicy, create_sandbox};
use ris_skills::{SkillRegistry, assemble_instructions, discover_instructions};
use ris_store::{JsonlStore, SessionStore};
use std::path::Path;

fn e<E: std::fmt::Display>(err: E) -> String {
    err.to_string()
}

pub(crate) fn format_ts(ms: i64) -> String {
    chrono::DateTime::from_timestamp_millis(ms)
        .map(|dt| {
            dt.with_timezone(&chrono::Local)
                .format("%Y-%m-%d %H:%M")
                .to_string()
        })
        .unwrap_or_else(|| "?".into())
}

fn store_for(cfg: &RuntimeConfig) -> JsonlStore {
    JsonlStore::new(cfg.paths.data_dir.clone())
}

pub(crate) async fn resolve_session(
    store: &JsonlStore,
    id_or_prefix: &str,
) -> Result<SessionId, String> {
    if let Ok(exact) = SessionId::parse(id_or_prefix)
        && store.load(&exact).await.is_ok()
    {
        return Ok(exact);
    }
    let sessions = store.list().await.map_err(e)?;
    let matches: Vec<SessionId> = sessions
        .into_iter()
        .map(|s| s.id)
        .filter(|id| id.as_str().starts_with(id_or_prefix) || id.short().starts_with(id_or_prefix))
        .collect();
    match matches.len() {
        0 => Err(format!("no session matches `{id_or_prefix}`")),
        1 => Ok(matches.into_iter().next().unwrap()),
        _ => Err(format!(
            "`{id_or_prefix}` is ambiguous: matches {}",
            matches
                .iter()
                .map(|m| m.short())
                .collect::<Vec<_>>()
                .join(", ")
        )),
    }
}

pub(crate) async fn sessions_rename(
    cfg: &RuntimeConfig,
    id_or_prefix: &str,
    title: &str,
) -> Result<(), String> {
    let store = store_for(cfg);
    let id = resolve_session(&store, id_or_prefix).await?;
    let mut loaded = store.load(&id).await.map_err(e)?;
    loaded.meta.title = title.trim().to_string();
    loaded.meta.updated_at = ris_protocol::now_ms();
    store.update_meta(&loaded.meta).await.map_err(e)?;
    println!("Renamed {} -> {}", id.short(), loaded.meta.title);
    Ok(())
}

pub(crate) async fn sessions_search(cfg: &RuntimeConfig, query: &str) -> Result<(), String> {
    let store = store_for(cfg);
    let q = query.trim().to_ascii_lowercase();
    if q.is_empty() {
        return Err("search query cannot be empty".into());
    }
    let summaries = store.list().await.map_err(e)?;
    let mut hits = 0usize;
    for s in summaries {
        let mut matched = s.title.to_ascii_lowercase().contains(&q)
            || s.preview.to_ascii_lowercase().contains(&q);
        if !matched && let Ok(loaded) = store.load(&s.id).await {
            for entry in &loaded.entries {
                if let SessionEntryKind::Item { item } = &entry.kind {
                    let hay = match &item.kind {
                        ItemKind::UserMessage { text, .. } | ItemKind::AgentMessage { text } => {
                            text.as_str()
                        }
                        _ => "",
                    };
                    if hay.to_ascii_lowercase().contains(&q) {
                        matched = true;
                        break;
                    }
                }
            }
        }
        if matched {
            hits += 1;
            println!(
                "{}  {}  {}  {}",
                s.id.short(),
                format_ts(s.updated_at),
                s.model,
                s.title
            );
        }
    }
    if hits == 0 {
        println!("No sessions matched `{query}`.");
    }
    Ok(())
}

fn resolve_audit_path(data_dir: &Path, file: Option<&str>) -> std::path::PathBuf {
    file.map(std::path::PathBuf::from)
        .unwrap_or_else(|| audit_path(data_dir))
}

pub(crate) fn audit_verify(data_dir: &Path, file: Option<&str>) -> Result<(), String> {
    let path = resolve_audit_path(data_dir, file);
    match verify_file(&path) {
        Ok(v) => {
            let short = &v.last_hash[..12.min(v.last_hash.len())];
            println!("audit chain OK: {} entries (last hash {short})", v.entries);
            Ok(())
        }
        Err(e) => Err(format!("audit verification failed: {e}")),
    }
}

pub(crate) fn audit_list(
    data_dir: &Path,
    limit: usize,
    json: bool,
    file: Option<&str>,
) -> Result<(), String> {
    let path = resolve_audit_path(data_dir, file);
    let mut entries = read_entries(&path).map_err(e)?;
    if limit > 0 && entries.len() > limit {
        entries = entries.split_off(entries.len() - limit);
    }
    if json {
        println!("{}", serde_json::to_string_pretty(&entries).map_err(e)?);
        return Ok(());
    }
    for entry in entries {
        let tool = entry
            .tool
            .as_deref()
            .map(|t| format!(" tool={t}"))
            .unwrap_or_default();
        let status = entry
            .status
            .as_deref()
            .map(|s| format!(" [{s}]"))
            .unwrap_or_default();
        let detail = entry
            .detail
            .as_deref()
            .map(|d| format!(" — {d}"))
            .unwrap_or_default();
        println!(
            "{:>5}  {}  {}  {}{}{}{}",
            entry.seq,
            format_ts(entry.timestamp),
            entry.session_id,
            entry.action,
            tool,
            status,
            detail
        );
    }
    Ok(())
}

pub(crate) async fn sessions_list(cfg: &RuntimeConfig) -> Result<(), String> {
    let store = store_for(cfg);
    let sessions = store.list().await.map_err(e)?;
    if sessions.is_empty() {
        println!("No sessions yet. Start one with `ris` or `ris run \"...\"`.");
        return Ok(());
    }
    println!(
        "{:<26} {:<17} {:<28} {:>5}  TITLE",
        "ID", "UPDATED", "MODEL", "ITEMS"
    );
    for s in sessions {
        let title = if s.title.trim().is_empty() {
            "(untitled)"
        } else {
            s.title.trim()
        };
        println!(
            "{:<26} {:<17} {:<28} {:>5}  {}",
            s.id.as_str(),
            format_ts(s.updated_at),
            format!("{}/{}", s.provider, s.model),
            s.item_count,
            ris_protocol::truncate_chars(title, 60)
        );
    }
    Ok(())
}

pub(crate) async fn sessions_show(
    cfg: &RuntimeConfig,
    id_or_prefix: &str,
    json: bool,
) -> Result<(), String> {
    let store = store_for(cfg);
    let id = resolve_session(&store, id_or_prefix).await?;
    let loaded = store.load(&id).await.map_err(e)?;
    if json {
        let value = serde_json::json!({"meta": loaded.meta, "entries": loaded.entries});
        println!("{}", serde_json::to_string_pretty(&value).map_err(e)?);
        return Ok(());
    }
    let m = &loaded.meta;
    println!(
        "Session   {}  ({})",
        if m.title.is_empty() {
            "untitled"
        } else {
            &m.title
        },
        m.id
    );
    println!("Workspace {}", m.cwd);
    println!(
        "Model     {}/{}   Mode: {}",
        m.provider,
        m.model,
        m.mode.as_str()
    );
    println!(
        "Created   {}   Updated: {}",
        format_ts(m.created_at),
        format_ts(m.updated_at)
    );
    println!(
        "Usage     {} input, {} output, {} cache-read · ${:.4}",
        m.usage.input_tokens, m.usage.output_tokens, m.usage.cache_read_tokens, m.cost_usd
    );
    if let Some(parent) = &m.parent {
        println!("Parent    {parent}");
    }
    println!(
        "Entries   {} total, {} on active branch",
        loaded.entries.len(),
        loaded.active_path().len()
    );
    if !m.todos.is_empty() {
        println!("Plan:");
        for t in &m.todos {
            let mark = match t.status {
                TodoStatus::Completed => "✓",
                TodoStatus::InProgress => "◐",
                TodoStatus::Pending => "○",
            };
            println!("  {mark} {}", t.content);
        }
    }
    println!("Transcript:");
    for item in loaded
        .active_path()
        .iter()
        .filter_map(|entry| entry.as_item())
    {
        let preview = match &item.kind {
            ItemKind::UserMessage { text, .. } => ris_protocol::preview_text(text, 100),
            ItemKind::AgentMessage { text } => ris_protocol::preview_text(text, 100),
            ItemKind::Reasoning { text, .. } => {
                format!("(thinking, {} chars)", text.chars().count())
            }
            ItemKind::ToolCall {
                name,
                is_error,
                presentation,
                ..
            } => {
                let s = presentation
                    .as_ref()
                    .and_then(|p| p.summary.clone())
                    .or_else(|| presentation.as_ref().map(|p| p.title.clone()))
                    .unwrap_or_default();
                format!(
                    "{name}{} {}",
                    if *is_error { " (error)" } else { "" },
                    ris_protocol::truncate_chars(&s, 70)
                )
            }
            ItemKind::Compaction {
                tokens_before,
                tokens_after,
                ..
            } => format!("compacted {tokens_before} → {tokens_after} tokens"),
            ItemKind::Error { message } => ris_protocol::preview_text(message, 100),
        };
        println!(
            "  {:<12} {:<10} {}",
            item.type_name(),
            format!("{:?}", item.status).to_lowercase(),
            preview
        );
    }
    Ok(())
}

pub(crate) async fn sessions_delete(cfg: &RuntimeConfig, id_or_prefix: &str) -> Result<(), String> {
    let store = store_for(cfg);
    let id = resolve_session(&store, id_or_prefix).await?;
    store.delete(&id).await.map_err(e)?;
    println!("Deleted session {id}");
    Ok(())
}

pub(crate) async fn sessions_export(
    cfg: &RuntimeConfig,
    id_or_prefix: &str,
    output: Option<&str>,
) -> Result<(), String> {
    let store = store_for(cfg);
    let id = resolve_session(&store, id_or_prefix).await?;
    let loaded = store.load(&id).await.map_err(e)?;
    let m = &loaded.meta;
    let mut md = String::new();
    md.push_str(&format!(
        "# {}\n\n",
        if m.title.is_empty() {
            "Ris session"
        } else {
            &m.title
        }
    ));
    md.push_str(&format!(
        "- Session: `{}`\n- Workspace: `{}`\n- Model: `{}/{}`\n- Updated: {}\n\n---\n\n",
        m.id,
        m.cwd,
        m.provider,
        m.model,
        format_ts(m.updated_at)
    ));
    for item in loaded
        .active_path()
        .iter()
        .filter_map(|entry| entry.as_item())
    {
        match &item.kind {
            ItemKind::UserMessage { text, .. } => {
                md.push_str(&format!("## You\n\n{}\n\n", text.trim()))
            }
            ItemKind::AgentMessage { text } => {
                md.push_str(&format!("## Ris\n\n{}\n\n", text.trim()))
            }
            ItemKind::ToolCall {
                name,
                output,
                is_error,
                presentation,
                ..
            } => {
                let title = presentation
                    .as_ref()
                    .map(|p| p.title.clone())
                    .unwrap_or_else(|| name.clone());
                md.push_str(&format!(
                    "### Tool · {title}{}\n\n",
                    if *is_error { " (error)" } else { "" }
                ));
                if let Some(diff) = presentation.as_ref().and_then(|p| p.diff.as_deref()) {
                    md.push_str(&format!("```diff\n{}\n```\n\n", diff.trim_end()));
                } else if let Some(out) = output {
                    let fence = if out.contains("```") { "~~~~" } else { "```" };
                    md.push_str(&format!(
                        "{fence}text\n{}\n{fence}\n\n",
                        ris_protocol::truncate_chars(out.trim_end(), 6000)
                    ));
                }
            }
            ItemKind::Compaction {
                summary,
                tokens_before,
                tokens_after,
            } => {
                md.push_str(&format!(
                    "> **Context compacted** · {tokens_before} → {tokens_after} tokens\n\n{}\n\n",
                    summary.trim()
                ));
            }
            ItemKind::Error { message } => md.push_str(&format!("> **Error:** {message}\n\n")),
            ItemKind::Reasoning { .. } => {}
        }
    }
    match output {
        Some(path) => {
            std::fs::write(path, md).map_err(|e| format!("cannot write {path}: {e}"))?;
            println!("Exported session {id} to {path}");
        }
        None => print!("{md}"),
    }
    Ok(())
}

pub(crate) fn models_list(cfg: &RuntimeConfig) {
    println!("Default model: {}/{}", cfg.model.provider, cfg.model.name);
    println!();
    for id in &cfg.provider_order {
        let Some(p) = cfg.providers.get(id) else {
            continue;
        };
        let active = if cfg.model.provider == *id { " *" } else { "" };
        println!(
            "{id}{active}  [{}, key: {}, base: {}, thinking: {}, effort: {}]",
            p.kind.as_str(),
            p.api_key_source,
            if p.base_url.is_empty() {
                "(local)"
            } else {
                &p.base_url
            },
            if p.thinking { "on" } else { "off" },
            p.effort.as_deref().unwrap_or("default")
        );
        for m in &p.models {
            let ctx = if m.context_window >= 1_000_000 {
                format!("{}M", m.context_window / 1_000_000)
            } else {
                format!("{}k", m.context_window / 1000)
            };
            let price = if m.input_cost_per_mtok > 0.0 || m.output_cost_per_mtok > 0.0 {
                format!(
                    "  ${:.2}/${:.2} per MTok",
                    m.input_cost_per_mtok, m.output_cost_per_mtok
                )
            } else {
                String::new()
            };
            println!(
                "    {:<28} ctx {:<5} max-out {:<7}{}",
                m.id, ctx, m.max_output_tokens, price
            );
        }
    }
}

pub(crate) async fn mcp_list(cfg: &RuntimeConfig) {
    if cfg.mcp_servers.is_empty() {
        println!(
            "No MCP servers configured. Add [mcp.servers.<name>] to ~/.config/ris/config.toml or .ris/config.toml."
        );
        return;
    }
    for (name, c) in &cfg.mcp_servers {
        let transport = if let Some(cmd) = &c.command {
            format!("stdio: {} {}", cmd, c.args.join(" "))
        } else if let Some(url) = &c.url {
            format!("http: {url}")
        } else {
            "invalid (no command or url)".into()
        };
        println!(
            "{:<18} {:<8} {}{}",
            name,
            if c.enabled { "enabled" } else { "disabled" },
            transport,
            if c.is_deferred() { " [deferred]" } else { "" }
        );
    }
}

pub(crate) async fn mcp_test(cfg: &RuntimeConfig, only: Option<&str>) {
    let configs: Vec<(String, ris_mcp::McpServerConfig)> = match only {
        Some(name) => cfg
            .mcp_servers
            .iter()
            .filter(|(n, _)| n == name)
            .cloned()
            .collect(),
        None => cfg.mcp_servers.clone(),
    };
    if configs.is_empty() {
        println!(
            "Nothing to test: {}",
            if only.is_some() {
                "server not configured"
            } else {
                "no MCP servers configured"
            }
        );
        return;
    }
    let mgr = McpManager::new();
    let warnings = mgr.connect_all(&configs).await;
    for w in &warnings {
        println!("WARN  {w}");
    }
    for s in mgr.servers_summary() {
        let info = s
            .server_info
            .get("name")
            .and_then(|n| n.as_str())
            .unwrap_or("?");
        let ver = s
            .server_info
            .get("version")
            .and_then(|n| n.as_str())
            .unwrap_or("?");
        println!(
            "OK    {} — {} {} (protocol {})",
            s.name, info, ver, s.protocol_version
        );
        println!(
            "      {} tools, {} resources, {} prompts",
            s.tool_count, s.resource_count, s.prompt_count
        );
        for t in &s.tools {
            println!("      • {t}");
        }
    }
    mgr.close_all().await;
}

pub(crate) fn skills_list(cfg: &RuntimeConfig) {
    let home = ris_core::config::home_dir();
    let reg = SkillRegistry::discover(&cfg.workspace, home.as_deref(), &cfg.skills_extra_dirs);
    if reg.skills().is_empty() {
        println!(
            "No skills found. Add a SKILL.md under .ris/skills/<name>/ in your project or ~/.ris/skills/<name>/."
        );
    } else {
        println!("{:<20} {:<8} {:<58} PATH", "NAME", "SOURCE", "DESCRIPTION");
        for s in reg.skills() {
            println!(
                "{:<20} {:<8} {:<58} {}",
                s.name,
                s.source.as_str(),
                ris_protocol::truncate_chars(&s.description, 56),
                s.path.display()
            );
        }
    }
    let instructions = discover_instructions(&cfg.workspace, &cfg.workspace);
    if !instructions.is_empty() {
        println!("\nInstruction files:");
        for f in &instructions {
            println!("  • {}", f.path.display());
        }
        let text = assemble_instructions(&instructions, 32 * 1024);
        println!("  ({} chars assembled)", text.chars().count());
    }
}

pub(crate) fn skills_show(cfg: &RuntimeConfig, name: &str, args: &str) -> Result<(), String> {
    let home = ris_core::config::home_dir();
    let reg = SkillRegistry::discover(&cfg.workspace, home.as_deref(), &cfg.skills_extra_dirs);
    let exp = reg.expand(name, args)?;
    println!("# {}\n", exp.skill.name);
    println!("{}\n", exp.content);
    if !exp.resources.is_empty() {
        let dir = exp
            .skill
            .path
            .parent()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        println!("Bundled resources ({dir}):");
        for r in exp.resources {
            println!("  - {r}");
        }
    }
    Ok(())
}

pub(crate) fn doctor(cfg: &RuntimeConfig) {
    println!("Ris doctor\n=============");
    for line in cfg.doctor_lines() {
        println!("{line}");
    }
    println!();
    let policy = SandboxPolicy {
        mode: cfg.sandbox.mode,
        network: cfg.sandbox.network,
        workspace: cfg.workspace.clone(),
        extra_writable: cfg.sandbox.extra_writable.clone(),
    };
    let sb = create_sandbox(policy);
    let info = sb.info();
    println!(
        "sandbox: backend={} enforced={} — {}",
        info.backend, info.enforced, info.detail
    );

    // Data directory writability.
    match std::fs::create_dir_all(&cfg.paths.data_dir).and_then(|_| {
        let probe = cfg
            .paths
            .data_dir
            .join(format!(".doctor-{}", std::process::id()));
        std::fs::write(&probe, b"ok")?;
        std::fs::remove_file(&probe)
    }) {
        Ok(()) => println!("data dir: writable ({})", cfg.paths.data_dir.display()),
        Err(e) => println!(
            "data dir: NOT writable ({}): {e}",
            cfg.paths.data_dir.display()
        ),
    }

    // Provider readiness.
    match cfg.build_providers() {
        Ok(reg) => println!("providers ready: {}", reg.ids().join(", ")),
        Err(e) => println!("providers: selected provider not ready: {e}"),
    }

    let home = ris_core::config::home_dir();
    let skills = SkillRegistry::discover(&cfg.workspace, home.as_deref(), &cfg.skills_extra_dirs);
    println!("skills: {} found", skills.skills().len());
    println!("mcp: {} server(s) configured", cfg.mcp_servers.len());
    println!("hooks: {} configured", cfg.hooks.len());
    if !cfg.mcp_servers.is_empty() {
        println!("hint: run `ris mcp test` to verify MCP servers");
    }
}

pub(crate) fn init(workspace: &Path, force: bool) -> Result<(), String> {
    let config_path = workspace.join(".ris").join("config.toml");
    let agents_path = workspace.join("AGENTS.md");
    let mut wrote = 0;
    if force || !config_path.exists() {
        std::fs::create_dir_all(workspace.join(".ris"))
            .map_err(|e| format!("cannot create .ris: {e}"))?;
        let template = r#"# Ris project configuration.
# User-wide defaults live in ~/.config/ris/config.toml and are merged under this file.
#
# [model]
# provider = "anthropic"
# name = "claude-opus-5-5"
#
# [providers.openai]
# kind = "openai_chat"
# base_url = "https://api.openai.com/v1"
# api_key_env = "OPENAI_API_KEY"
# models = ["gpt-5"]
#
# [permissions]
# mode = "default"            # plan | default | accept_edits | yolo
# allow = ["shell(git status*)", "shell(cargo test*)"]
# deny = ["shell(rm -rf /*)"]
#
# [sandbox]
# mode = "workspace_write"    # read_only | workspace_write | danger_full_access
# network = false
#
# [agent]
# max_steps = 32
# auto_compact = true
# compact_threshold = 0.8
# keep_ratio = 0.25
#
# [[hooks]]
# event = "pre_tool_use"
# matcher = "shell"
# command = "python3 ~/.ris/hooks/check_shell.py"
#
# [mcp.servers.filesystem]
# command = "npx"
# args = ["-y", "@modelcontextprotocol/server-filesystem", "."]
"#;
        std::fs::write(&config_path, template)
            .map_err(|e| format!("cannot write {}: {e}", config_path.display()))?;
        println!("created {}", config_path.display());
        wrote += 1;
    } else {
        println!("exists  {}", config_path.display());
    }
    if force || !agents_path.exists() {
        let template = r#"# Project instructions for Ris

Describe conventions, build/test commands, and constraints that the agent should follow in this repository.

- Build:
- Test:
- Style:
- Do not touch:
"#;
        std::fs::write(&agents_path, template)
            .map_err(|e| format!("cannot write AGENTS.md: {e}"))?;
        println!("created {}", agents_path.display());
        wrote += 1;
    } else {
        println!("exists  {}", agents_path.display());
    }
    println!("{} file(s) written. Try `ris doctor` next.", wrote);
    Ok(())
}
