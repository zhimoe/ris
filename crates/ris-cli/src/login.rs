//! CLI and local TUI share the same user-only connection wizard.
use super::{Cli, LoginArgs};
use ris_core::auth::{auth_file_path, load_auth_store, mask_secret, remove_credential};
use ris_core::catalog::{PRESETS, endpoint, is_local};
use ris_core::config::{
    ProviderConfigUpdate, ProviderKind, RuntimeConfig, persist_connection, set_user_default,
    user_config_path,
};
use ris_core::provider::{
    GeminiConfig, GeminiProvider, ModelProvider, OpenAiChatConfig, OpenAiChatProvider,
};
use ris_wire::{ModelInfo, provider_alias, split_model_ref};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

fn user(config: Option<&str>) -> Result<RuntimeConfig, String> {
    RuntimeConfig::load_user(config.map(Path::new)).map_err(|e| e.to_string())
}

fn canonical(cfg: &RuntimeConfig, raw: &str) -> String {
    let id = raw.trim().to_ascii_lowercase();
    if cfg.providers.contains_key(&id) {
        id
    } else {
        provider_alias(&id).into()
    }
}

fn validate_provider_id(id: &str) -> Result<String, String> {
    let id = id.trim().to_ascii_lowercase();
    if id.is_empty() {
        return Err("provider id cannot be empty".into());
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return Err(format!(
            "invalid provider id `{id}` (use letters, digits, `-`, or `_`)"
        ));
    }
    if id == "mock" {
        return Err("cannot overwrite built-in `mock` provider via login".into());
    }
    Ok(id)
}

fn supports_live_models(id: &str) -> bool {
    matches!(id, "deepseek" | "openai" | "gemini")
}

/// Fetch the provider's live model catalog from a blocking context. The TUI
/// connection wizard runs in `spawn_blocking` while CLI login may run on a
/// Tokio worker, so isolate the short-lived runtime in its own thread.
fn discover_models(
    id: &str,
    kind: ProviderKind,
    base_url: &str,
    api_key: Option<&str>,
) -> Result<Vec<ModelInfo>, String> {
    if !matches!(
        kind,
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses | ProviderKind::Gemini
    ) {
        return Ok(Vec::new());
    }
    let id = id.to_string();
    let base_url = base_url.to_string();
    let key = api_key.map(str::to_string);
    let joined = std::thread::scope(|scope| {
        scope
            .spawn(move || -> Result<Vec<ModelInfo>, String> {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| format!("model discovery runtime: {e}"))?;
                rt.block_on(async move {
                    let fetch = async {
                        match kind {
                            ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses => {
                                let cfg = OpenAiChatConfig::new(&base_url, key.clone(), Vec::new());
                                let provider = OpenAiChatProvider::new(id, cfg)
                                    .with_responses(kind == ProviderKind::OpenAiResponses);
                                provider.fetch_models().await
                            }
                            ProviderKind::Gemini => {
                                let key = key.ok_or_else(|| {
                                    ris_core::provider::ProviderError::Other(
                                        "API key required".into(),
                                    )
                                })?;
                                let mut cfg = GeminiConfig::new(key);
                                cfg.base_url = base_url;
                                let provider = GeminiProvider::new(id, cfg);
                                provider.fetch_models().await
                            }
                            _ => Ok(Vec::new()),
                        }
                    };
                    match tokio::time::timeout(std::time::Duration::from_secs(5), fetch).await {
                        Ok(result) => result.map_err(|e| e.to_string()),
                        Err(_) => Err("timed out".into()),
                    }
                })
            })
            .join()
    });
    match joined {
        Ok(result) => result,
        Err(_) => Err("model discovery failed".into()),
    }
}

fn normalize_model_input(provider: &str, raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix(&format!("{provider}/"))
        .unwrap_or(trimmed)
        .trim()
        .to_string()
}

fn model_menu(id: &str, models: &[ModelInfo], preferred: &str) -> String {
    let mut menu = format!("Available models for {id}\n");
    let shown = models.len().min(12);
    for (i, m) in models.iter().take(shown).enumerate() {
        let ctx = if m.context_window >= 1_000_000 {
            format!("{}M", m.context_window / 1_000_000)
        } else {
            format!("{}k", m.context_window / 1000)
        };
        let display = m
            .display_name
            .as_deref()
            .filter(|d| !d.is_empty())
            .map(|d| format!("  {d}"))
            .unwrap_or_default();
        menu.push_str(&format!("  [{}] {}{}  {} ctx\n", i + 1, m.id, display, ctx));
    }
    if models.len() > shown {
        menu.push_str(&format!(
            "  … and {} more (type a model ID)\n",
            models.len() - shown
        ));
    }
    if preferred.is_empty() {
        menu.push_str("Model name or ID");
    } else {
        menu.push_str(&format!(
            "Model [Enter for {preferred}, number, name or ID]"
        ));
    }
    menu
}

fn select_live_model(
    provider: &str,
    models: &[ModelInfo],
    answer: &str,
    preferred: &str,
) -> Result<String, String> {
    let raw = normalize_model_input(provider, answer);
    if raw.is_empty() {
        if !preferred.is_empty() {
            return Ok(preferred.to_string());
        }
        return Err("empty model ID".into());
    }
    if let Ok(index) = raw.parse::<usize>()
        && (1..=models.len()).contains(&index)
    {
        return Ok(models[index - 1].id.clone());
    }
    if let Some(m) = models.iter().find(|m| m.id == raw) {
        return Ok(m.id.clone());
    }
    if let Some(m) = models.iter().find(|m| {
        m.display_name
            .as_deref()
            .is_some_and(|d| d.eq_ignore_ascii_case(&raw))
    }) {
        return Ok(m.id.clone());
    }
    if let Some(m) = models.iter().find(|m| m.id.eq_ignore_ascii_case(&raw)) {
        return Ok(m.id.clone());
    }
    Ok(raw)
}

fn prompt_manual_model(
    provider: &str,
    default: &str,
    note: Option<&str>,
    ask: &mut ris_tui::Prompt<'_>,
) -> Result<String, String> {
    let mut label = String::new();
    if let Some(note) = note {
        label.push_str(&format!("Could not fetch models ({note})\n"));
    }
    if default.is_empty() {
        label.push_str("Model name or ID");
    } else {
        label.push_str(&format!("Model name or ID [{default}]"));
    }
    let ans = ask(&label, false)?;
    let model = normalize_model_input(provider, &ans);
    if model.is_empty() {
        if default.is_empty() {
            return Err("empty model ID".into());
        }
        return Ok(default.to_string());
    }
    Ok(model)
}

struct KeyPrompt<'a> {
    api_key_stdin: bool,
    cli_api_key: Option<&'a str>,
    tty: bool,
    local: bool,
    can_keep: bool,
    id: &'a str,
    base_url: &'a str,
}

fn acquire_api_key(
    prompt: KeyPrompt<'_>,
    ask: &mut ris_tui::Prompt<'_>,
) -> Result<Option<String>, String> {
    if prompt.api_key_stdin {
        Ok(Some(ask("", true)?))
    } else if let Some(key) = prompt.cli_api_key {
        Ok(Some(key.to_string()))
    } else if prompt.tty && !prompt.local {
        let label = if prompt.can_keep {
            "API key (Enter keeps current credentials)"
        } else {
            "API key"
        };
        let k = ask(
            &format!("{} · {}\n{label}", prompt.id, prompt.base_url),
            true,
        )?;
        Ok((!k.is_empty()).then_some(k))
    } else {
        Ok(None)
    }
}

fn validate_api_key(
    key: Option<String>,
    local: bool,
    can_keep: bool,
) -> Result<Option<String>, String> {
    let trimmed = key.map(|k| k.trim().to_string());
    if trimmed.as_deref() == Some("") || (!local && trimmed.is_none() && !can_keep) {
        return Err(
            "missing API key; use --api-key-stdin or configure the provider environment variable"
                .into(),
        );
    }
    Ok(trimmed.filter(|k| !k.is_empty()))
}

fn resolve_effort(
    cli: &Cli,
    id: &str,
    tty: bool,
    ask: &mut ris_tui::Prompt<'_>,
) -> Result<Option<String>, String> {
    match cli.effort.as_deref().map(str::trim) {
        Some(e) if !e.is_empty() => Ok(Some(e.to_ascii_lowercase())),
        _ if tty && ris_core::catalog::preset(id).is_none() => {
            let ans = ask(
                "Thinking effort (low/medium/high/xhigh/max/off, Enter for default)",
                false,
            )?;
            let trimmed = ans.trim();
            Ok((!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase()))
        }
        _ => Ok(None),
    }
}

pub(crate) fn login(cli: &Cli, args: LoginArgs, onboard: bool) -> Result<(String, String), String> {
    let input = io::stdin();
    let tty = input.is_terminal();
    let mut reader = input.lock();
    let mut out = io::stdout();
    wizard(
        cli,
        args,
        onboard,
        tty,
        &mut |label, secret| {
            if secret && tty {
                ris_tui::read_secret(label)
            } else {
                prompt_line(&mut reader, &mut out, label)
            }
        },
        &mut io::stdout(),
    )
}

pub(crate) fn wizard(
    cli: &Cli,
    args: LoginArgs,
    onboard: bool,
    tty: bool,
    ask: &mut ris_tui::Prompt<'_>,
    out: &mut impl Write,
) -> Result<(String, String), String> {
    let target = args.target;
    if args.api_key_stdin && (target.is_none() || cli.api_key.is_some()) {
        return Err("--api-key-stdin requires a provider and conflicts with --api-key".into());
    }
    let id = match target {
        Some(id) => id,
        None if tty => {
            let mut menu = if onboard {
                format!(
                    "✦ Ris · v{}\n\nConnect a provider\n",
                    env!("CARGO_PKG_VERSION")
                )
            } else {
                String::from("Connect a provider\n")
            };
            for (i, p) in PRESETS.iter().enumerate() {
                menu.push_str(&format!("  [{}] {}\n", i + 1, p.label));
            }
            menu.push_str("  [c] Custom provider\n");
            if onboard {
                menu.push_str("  [m] Offline demo\n");
            }
            menu.push_str("Provider [1]");
            let choice = ask(&menu, false)?;
            match choice.as_str() {
                "" => PRESETS[0].id.into(),
                "m" | "mock" if onboard => return Ok(("mock".into(), "mock-demo".into())),
                "c" | "custom" => ask("Provider ID", false)?,
                _ => {
                    if let Ok(n) = choice.parse::<usize>() {
                        PRESETS
                            .get(n.saturating_sub(1))
                            .filter(|_| n > 0)
                            .ok_or("invalid selection")?
                            .id
                            .into()
                    } else {
                        choice
                    }
                }
            }
        }
        None => return Err("provider required in non-interactive mode".into()),
    };
    let cfg = user(cli.config.as_deref())?;
    let id = validate_provider_id(&canonical(&cfg, &id))?;
    let existing = cfg.providers.get(&id);
    let kind = match args.format {
        Some(fmt) => ProviderKind::parse(&fmt).ok_or("unknown format")?,
        None => match existing {
            Some(p) => p.kind,
            None if tty => prompt_wire_format(ask)?,
            None => ProviderKind::OpenAiChat,
        },
    };
    if kind == ProviderKind::Mock {
        return Err("mock has no credentials".into());
    }
    let base_url = match cli
        .base_url
        .clone()
        .or_else(|| existing.map(|p| p.base_url.clone()))
    {
        Some(url) => url,
        None if tty => ask("Base URL", false)?,
        None => return Err("custom providers require --base-url and --model".into()),
    };
    endpoint(&base_url)?;
    let local = matches!(
        kind,
        ProviderKind::OpenAiChat | ProviderKind::OpenAiResponses
    ) && is_local(&base_url);
    let changed = existing.is_none_or(|p| p.base_url != base_url || p.kind != kind);
    let can_keep = !changed && existing.is_some_and(|p| p.available());
    let existing_default = existing
        .map(|p| p.default_model.clone())
        .unwrap_or_default();
    let preset_default = ris_core::catalog::preset(&id)
        .map(|p| p.default_model.to_string())
        .unwrap_or_default();

    // Built-in DeepSeek, OpenAI and Gemini providers expose a live model
    // catalog; fetch it during interactive login so stale defaults cannot be
    // saved. Other providers keep manual model name/ID entry.
    let live =
        tty && cli.model.is_none() && supports_live_models(&id) && kind != ProviderKind::Mock;
    let (model, effort, key) = if live {
        let key = validate_api_key(
            acquire_api_key(
                KeyPrompt {
                    api_key_stdin: args.api_key_stdin,
                    cli_api_key: cli.api_key.as_deref(),
                    tty,
                    local,
                    can_keep,
                    id: &id,
                    base_url: &base_url,
                },
                ask,
            )?,
            local,
            can_keep,
        )?;
        let effective_key = key
            .clone()
            .or_else(|| existing.and_then(|p| p.api_key.clone()))
            .or_else(|| cli.api_key.clone());
        let fallback = if existing_default.is_empty() {
            preset_default.as_str()
        } else {
            existing_default.as_str()
        };
        let model = match discover_models(&id, kind, &base_url, effective_key.as_deref()) {
            Ok(models) if !models.is_empty() => {
                let preferred = if !existing_default.is_empty()
                    && models.iter().any(|m| m.id == existing_default)
                {
                    existing_default.clone()
                } else if !preset_default.is_empty()
                    && models.iter().any(|m| m.id == preset_default)
                {
                    preset_default.clone()
                } else {
                    models[0].id.clone()
                };
                let menu = model_menu(&id, &models, &preferred);
                let ans = ask(&menu, false)?;
                select_live_model(&id, &models, &ans, &preferred)?
            }
            Ok(_) => prompt_manual_model(&id, fallback, None, ask)?,
            Err(err) => prompt_manual_model(&id, fallback, Some(&err), ask)?,
        };
        let effort = resolve_effort(cli, &id, tty, ask)?;
        (model, effort, key)
    } else {
        let model = if let Some(raw) = cli.model.clone() {
            let model = normalize_model_input(&id, &raw);
            if model.is_empty() {
                return Err("empty model ID".into());
            }
            model
        } else if !tty {
            if !existing_default.is_empty() {
                existing_default.clone()
            } else {
                return Err("custom providers require --model".into());
            }
        } else {
            let default = if existing_default.is_empty() {
                preset_default.as_str()
            } else {
                existing_default.as_str()
            };
            prompt_manual_model(&id, default, None, ask)?
        };
        let effort = resolve_effort(cli, &id, tty, ask)?;
        let key = validate_api_key(
            acquire_api_key(
                KeyPrompt {
                    api_key_stdin: args.api_key_stdin,
                    cli_api_key: cli.api_key.as_deref(),
                    tty,
                    local,
                    can_keep,
                    id: &id,
                    base_url: &base_url,
                },
                ask,
            )?,
            local,
            can_keep,
        )?;
        (model, effort, key)
    };
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err("empty model ID".into());
    }

    let edit = changed || effort.is_some() || existing.is_some_and(|p| p.default_model != model);
    let update = ProviderConfigUpdate {
        id: id.clone(),
        kind,
        base_url,
        default_model: model.clone(),
        models: Vec::new(),
        api_key_env: None,
        effort: effort.clone(),
        set_default: args.set_default,
    };
    let set_default = persist_connection(
        &user_config_path(cli.config.as_deref().map(Path::new)),
        &update,
        key.as_deref(),
        edit,
        !args.no_default,
    )
    .map_err(|e| e.to_string())?;
    writeln!(out, "Saved provider `{id}`:\n  format:   {}", kind.as_str()).ok();
    if let Some(k) = key.as_deref() {
        writeln!(out, "  api_key:  {} (auth.json)", mask_secret(k)).ok();
        if let Some(p) = existing
            && p.api_key_source.starts_with("env:")
            && p.api_key.is_some()
        {
            writeln!(out, "  {} overrides the saved key", p.api_key_source).ok();
        }
    }
    if let Some(eff) = &effort {
        writeln!(out, "  effort:   {eff}").ok();
    }
    if set_default {
        writeln!(out, "  default:  {id}/{model}").ok();
    }
    Ok((id, model))
}

pub(crate) fn status(config: Option<&str>, filter: Option<&str>, json: bool) -> Result<(), String> {
    let cfg = user(config)?;
    let store =
        load_auth_store(&auth_file_path(config.map(Path::new))).map_err(|e| e.to_string())?;
    let target = filter.map(|id| canonical(&cfg, id));
    let mut rows = Vec::new();
    if !json {
        println!("Default: {}/{}", cfg.model.provider, cfg.model.name);
    }
    let mut ids = cfg.provider_order.clone();
    ids.extend(
        store
            .providers
            .keys()
            .filter(|id| !cfg.providers.contains_key(*id))
            .cloned(),
    );
    for id in ids {
        if id == "mock" || target.as_ref().is_some_and(|t| *t != id) {
            continue;
        }
        let p = cfg.providers.get(&id);
        let source = p.map(|p| p.api_key_source.as_str()).unwrap_or("none");
        let status = match p {
            None => "unconfigured",
            Some(p) if !p.available() => "missing",
            Some(p) if p.api_key.is_none() => "local",
            _ => "configured",
        };
        let stored = store.providers.contains_key(&id);
        if !json {
            println!("{id:<16} {status:<14} {source}  stored={stored}");
        }
        rows.push(
            serde_json::json!({"provider":id,"source":source,"status":status,"stored":stored}),
        );
    }
    if rows.is_empty() {
        return Err("unknown provider".into());
    }
    if json {
        println!("{}", serde_json::Value::Array(rows));
    }
    Ok(())
}

pub(crate) fn model_default(cli: &Cli, selection: Option<&str>, json: bool) -> Result<(), String> {
    let path = cli.config.as_deref().map(Path::new);
    let cfg = user(cli.config.as_deref())?;
    let (id, name) = if let Some(raw) = selection {
        let (provider, name) = split_model_ref(raw, |id| cfg.providers.contains_key(id));
        let id = provider.ok_or("expected a known provider/model")?;
        if name.trim().is_empty()
            || (cfg.providers[id].kind == ProviderKind::Mock
                && !cfg.providers[id].models.iter().any(|m| m.id == name))
        {
            return Err("invalid model ID".into());
        }
        set_user_default(&user_config_path(path), id, name).map_err(|e| e.to_string())?;
        (id, name)
    } else {
        (cfg.model.provider.as_str(), cfg.model.name.as_str())
    };
    if json {
        println!("{}", serde_json::json!({"provider":id,"model":name}));
    } else {
        println!("{id}/{name}");
    }
    Ok(())
}

pub(crate) async fn models(
    cli: &Cli,
    target: Option<&str>,
    all: bool,
    json: bool,
) -> Result<(), String> {
    let mut cfg = super::load_cfg(cli)?;
    let filter = target.map(|id| canonical(&cfg, id));
    cfg.provider_order.retain(|id| match &filter {
        Some(f) => id == f,
        None => all || cfg.providers[id].available(),
    });
    if cfg.provider_order.is_empty() {
        return Err("unknown provider".into());
    }
    if let Ok(registry) = cfg.build_providers() {
        let live = registry.catalog_live().await;
        for pm in live {
            if let Some(p) = cfg.providers.get_mut(&pm.id)
                && !pm.models.is_empty()
            {
                p.models = pm.models;
            }
        }
    }
    if json {
        let rows: Vec<_> = cfg
            .provider_order
            .iter()
            .map(|id| {
                let p = &cfg.providers[id];
                serde_json::json!({
                    "id": id, "available": p.available(),
                    "default_model": p.default_model, "models": p.models
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::json!({"default_provider":cfg.model.provider,"default_model":cfg.model.name,"providers":rows})
        );
    } else {
        super::misc::models_list(&cfg);
    }
    Ok(())
}

pub(crate) fn run_logout(provider: Option<&str>, config_file: Option<&str>) -> Result<(), String> {
    let config_override = config_file.map(Path::new);
    let auth_path = auth_file_path(config_override);
    if provider.is_none() && !io::stdin().is_terminal() {
        return Err("provider required for non-interactive logout".into());
    }
    let store = load_auth_store(&auth_path).map_err(|e| e.to_string())?;
    if store.providers.is_empty() {
        println!("No credentials stored in {}.", auth_path.display());
        return Ok(());
    }

    let normalize_provider_alias = |id: &str| {
        if store.providers.contains_key(id) {
            id.to_string()
        } else {
            provider_alias(&id.to_ascii_lowercase()).to_owned()
        }
    };
    let target = match provider {
        Some(p) => normalize_provider_alias(p),
        None => {
            let keys: Vec<String> = store.providers.keys().cloned().collect();
            let stdin = io::stdin();
            let mut reader = stdin.lock();
            let mut stdout = io::stdout();
            writeln!(stdout, "Stored provider credentials:").ok();
            for (i, id) in keys.iter().enumerate() {
                writeln!(stdout, "  [{}] {id}", i + 1).ok();
            }
            let choice = prompt_line(&mut reader, &mut stdout, "Remove provider")?;
            if choice.is_empty() {
                return Err("Logout cancelled".into());
            }
            if let Ok(idx) = choice.parse::<usize>()
                && idx >= 1
                && idx <= keys.len()
            {
                keys[idx - 1].clone()
            } else {
                normalize_provider_alias(&choice)
            }
        }
    };

    if remove_credential(&auth_path, &target).map_err(|e| e.to_string())? {
        println!(
            "Removed stored API key for `{target}` from {}.",
            auth_path.display()
        );
    } else {
        println!(
            "No stored API key found for `{target}` in {}.",
            auth_path.display()
        );
    }
    Ok(())
}

fn prompt_wire_format(ask: &mut ris_tui::Prompt<'_>) -> Result<ProviderKind, String> {
    let answer = ask(
        "Protocol\n[1] OpenAI Chat Completions\n[2] Anthropic Messages\n[3] Gemini\nFormat [1]",
        false,
    )?;
    match answer.trim() {
        "" | "1" => Ok(ProviderKind::OpenAiChat),
        "2" => Ok(ProviderKind::Anthropic),
        "3" => Ok(ProviderKind::Gemini),
        other => ProviderKind::parse(other).ok_or_else(|| {
            format!("unknown message format `{other}` (use openai_chat, openai_responses, anthropic, or gemini)")
        }),
    }
}

fn prompt_line(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
) -> Result<String, String> {
    if !label.is_empty() {
        write!(out, "{label}: ")
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())?;
    }
    let mut buf = String::new();
    let n = reader
        .read_line(&mut buf)
        .map_err(|e| format!("failed to read input: {e}"))?;
    if n == 0 {
        return Err("input cancelled".into());
    }
    Ok(buf.trim().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn model(id: &str, name: Option<&str>) -> ModelInfo {
        let mut info = ModelInfo::simple(id, 1_000_000);
        info.display_name = name.map(str::to_string);
        info
    }

    #[test]
    fn live_model_selection_accepts_number_name_and_id() {
        let models = vec![
            model("deepseek-flash", Some("DeepSeek-V4.1-Flash")),
            model("deepseek-v4-pro", Some("DeepSeek-V4-Pro")),
        ];
        assert_eq!(
            select_live_model("deepseek", &models, "", "deepseek-flash").unwrap(),
            "deepseek-flash"
        );
        assert_eq!(
            select_live_model("deepseek", &models, "2", "deepseek-flash").unwrap(),
            "deepseek-v4-pro"
        );
        assert_eq!(
            select_live_model("deepseek", &models, "DeepSeek-V4-Pro", "deepseek-flash").unwrap(),
            "deepseek-v4-pro"
        );
        assert_eq!(
            select_live_model(
                "deepseek",
                &models,
                "deepseek/deepseek-flash",
                "deepseek-v4-pro"
            )
            .unwrap(),
            "deepseek-flash"
        );
        assert_eq!(
            select_live_model("deepseek", &models, "deepseek-next", "deepseek-flash").unwrap(),
            "deepseek-next"
        );
        let menu = model_menu("deepseek", &models, "deepseek-flash");
        assert!(menu.contains("deepseek-flash"), "{menu}");
        assert!(menu.contains("DeepSeek-V4-Pro"), "{menu}");
        assert!(menu.contains("Enter for deepseek-flash"), "{menu}");
    }

    #[test]
    fn interactive_login_prompts_manual_model_for_remaining_providers() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("config.toml");
        let cli = Cli {
            config: Some(config.display().to_string()),
            ..Default::default()
        };
        let args = LoginArgs {
            target: Some("anthropic".into()),
            ..Default::default()
        };
        let mut labels = Vec::new();
        let mut answers = vec!["claude-sonnet-5-5", "sk-ant-test"];
        let (id, model) = wizard(
            &cli,
            args,
            false,
            true,
            &mut |label, _secret| {
                labels.push(label.to_string());
                Ok(answers.remove(0).to_string())
            },
            &mut Vec::new(),
        )
        .unwrap();
        assert_eq!(id, "anthropic");
        assert_eq!(model, "claude-sonnet-5-5");
        assert!(
            labels[0].contains("Model name or ID [claude-opus-5-5]"),
            "{labels:?}"
        );
        assert!(
            labels.iter().any(|label| label.contains("API key")),
            "{labels:?}"
        );
        let saved = RuntimeConfig::load_user(Some(&config)).unwrap();
        assert_eq!(
            saved.providers["anthropic"].default_model,
            "claude-sonnet-5-5"
        );
    }

    #[test]
    fn live_discovery_is_limited_to_builtin_api_providers() {
        assert!(supports_live_models("deepseek"));
        assert!(supports_live_models("openai"));
        assert!(supports_live_models("gemini"));
        assert!(!supports_live_models("anthropic"));
        assert!(!supports_live_models("company"));
    }
}
