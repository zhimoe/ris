//! CLI and local TUI share the same user-only connection wizard.
use super::{Cli, LoginArgs};
use ris_core::auth::{auth_file_path, load_auth_store, mask_secret, remove_credential};
use ris_core::catalog::{PRESETS, endpoint, is_local};
use ris_core::config::{
    ProviderConfigUpdate, ProviderKind, RuntimeConfig, persist_connection, set_user_default,
    user_config_path,
};
use ris_protocol::{provider_alias, split_model_ref};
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
    let model = match cli
        .model
        .clone()
        .or_else(|| existing.map(|p| p.default_model.clone()))
    {
        Some(raw) => raw
            .strip_prefix(&format!("{id}/"))
            .unwrap_or(&raw)
            .to_string(),
        None if tty => ask("Model ID", false)?,
        None => return Err("custom providers require --model".into()),
    };
    if model.trim().is_empty() {
        return Err("empty model ID".into());
    }
    let effort = match cli.effort.as_deref().map(str::trim) {
        Some(e) if !e.is_empty() => Some(e.to_ascii_lowercase()),
        _ if tty && ris_core::catalog::preset(&id).is_none() => {
            let ans = ask(
                "Thinking effort (low/medium/high/xhigh/max/off, Enter for default)",
                false,
            )?;
            let trimmed = ans.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_ascii_lowercase())
        }
        _ => None,
    };
    let local = kind == ProviderKind::OpenAiChat && is_local(&base_url);
    let changed = existing.is_none_or(|p| p.base_url != base_url || p.kind != kind);
    let can_keep = !changed && existing.is_some_and(|p| p.available());
    let key = if args.api_key_stdin {
        Some(ask("", true)?)
    } else if cli.api_key.is_some() {
        cli.api_key.clone()
    } else if tty && !local {
        let label = if can_keep {
            "API key (Enter keeps current credentials)"
        } else {
            "API key"
        };
        let k = ask(&format!("{id} · {base_url}\n{label}"), true)?;
        (!k.is_empty()).then_some(k)
    } else {
        None
    };
    let key = key.as_deref().map(str::trim);
    if key == Some("") || (!local && key.is_none() && !can_keep) {
        return Err(
            "missing API key; use --api-key-stdin or configure the provider environment variable"
                .into(),
        );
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
        key,
        edit,
        !args.no_default,
    )
    .map_err(|e| e.to_string())?;
    writeln!(out, "Saved provider `{id}`:\n  format:   {}", kind.as_str()).ok();
    if let Some(k) = key {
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
            format!("unknown message format `{other}` (use openai_chat, anthropic, or gemini)")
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
