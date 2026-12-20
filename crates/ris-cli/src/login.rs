//! Interactive and non-interactive provider login (`ris login` / `ris logout`).
//!
//! Stores API keys in `auth.json` (mode `0600` on Unix) and provider metadata
//! (`kind`, `base_url`, `default_model`, `models`, `[model]`) in `config.toml`.

use ris_core::auth::{
    auth_file_path, load_auth_store, mask_secret, remove_credential, set_api_key,
};
use ris_core::config::{
    ProviderConfigUpdate, ProviderKind, RuntimeConfig, upsert_provider_config, user_config_path,
};
use std::io::{self, BufRead, IsTerminal, Write};
use std::path::Path;

#[derive(Clone, Copy, Debug)]
struct ProviderPreset {
    id: &'static str,
    label: &'static str,
    kind: ProviderKind,
    base_url: &'static str,
    api_key_env: Option<&'static str>,
    default_model: &'static str,
    models: &'static [&'static str],
    key_optional: bool,
}

const PRIMARY_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek (default)",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.deepseek.com/v1",
        api_key_env: Some("DEEPSEEK_API_KEY"),
        default_model: "deepseek-chat",
        models: &["deepseek-chat", "deepseek-reasoner"],
        key_optional: false,
    },
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.openai.com/v1",
        api_key_env: Some("OPENAI_API_KEY"),
        default_model: "gpt-5",
        models: &["gpt-5", "gpt-5-mini", "gpt-4.1", "o3", "o4-mini"],
        key_optional: false,
    },
    ProviderPreset {
        id: "gemini",
        label: "Google Gemini API",
        kind: ProviderKind::Gemini,
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        api_key_env: Some("GEMINI_API_KEY"),
        default_model: "gemini-2.5-pro",
        models: &[
            "gemini-2.5-pro",
            "gemini-2.5-flash",
            "gemini-2.5-flash-lite",
            "gemini-3-flash-preview",
            "gemini-3.1-pro-preview",
        ],
        key_optional: false,
    },
];

const OTHER_PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "anthropic",
        label: "Anthropic (Messages API)",
        kind: ProviderKind::Anthropic,
        base_url: "https://api.anthropic.com",
        api_key_env: Some("ANTHROPIC_API_KEY"),
        default_model: "claude-sonnet-5-5",
        models: &["claude-sonnet-5-5", "claude-opus-5-5", "claude-haiku-5-5"],
        key_optional: false,
    },
    ProviderPreset {
        id: "openrouter",
        label: "OpenRouter (OpenAI-compatible)",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://openrouter.ai/api/v1",
        api_key_env: Some("OPENROUTER_API_KEY"),
        default_model: "anthropic/claude-sonnet-4",
        models: &[
            "anthropic/claude-sonnet-4",
            "openai/gpt-5",
            "google/gemini-2.5-pro",
            "deepseek/deepseek-chat",
        ],
        key_optional: false,
    },
    ProviderPreset {
        id: "ollama",
        label: "Ollama / Local OpenAI-compatible",
        kind: ProviderKind::OpenAiChat,
        base_url: "http://localhost:11434/v1",
        api_key_env: None,
        default_model: "qwen3:32b",
        models: &["qwen3:32b", "llama3.3"],
        key_optional: true,
    },
];

fn find_preset(id: &str) -> Option<&'static ProviderPreset> {
    let norm = normalize_provider_alias(id);
    PRIMARY_PRESETS
        .iter()
        .chain(OTHER_PRESETS.iter())
        .find(|p| p.id == norm)
}

fn normalize_provider_alias(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "google" | "google-gemini" | "google_gemini" => "gemini".to_string(),
        "claude" => "anthropic".to_string(),
        other => other.to_string(),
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

#[derive(Clone, Debug, Default)]
pub(crate) struct LoginOptions {
    pub provider: Option<String>,
    pub format: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub api_key_stdin: bool,
    pub model: Option<String>,
    pub no_default: bool,
    pub list: bool,
    pub config_file: Option<String>,
}

pub(crate) fn run_login(cfg: Option<&RuntimeConfig>, opts: LoginOptions) -> Result<(), String> {
    let config_override = opts.config_file.as_deref().map(Path::new);
    let config_path = user_config_path(config_override);
    let auth_path = auth_file_path(config_override);
    let auth_store = load_auth_store(&auth_path).map_err(|e| e.to_string())?;

    if opts.list {
        print_status(cfg, &auth_store, &config_path, &auth_path);
        return Ok(());
    }

    let stdin = io::stdin();
    let is_tty = stdin.is_terminal();
    let mut reader = stdin.lock();
    let mut stdout = io::stdout();

    let key_from_stdin = if opts.api_key_stdin {
        let mut line = String::new();
        reader
            .read_line(&mut line)
            .map_err(|e| format!("failed to read API key from stdin: {e}"))?;
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            return Err("empty API key on stdin".into());
        }
        Some(trimmed)
    } else {
        None
    };

    let non_interactive = opts.provider.is_some()
        && (opts.api_key.is_some()
            || key_from_stdin.is_some()
            || opts
                .provider
                .as_deref()
                .and_then(find_preset)
                .is_some_and(|p| p.key_optional));

    if !non_interactive {
        writeln!(stdout, "Ris provider login").ok();
        writeln!(stdout, "──────────────────").ok();
        if let Some(c) = cfg {
            writeln!(
                stdout,
                "Current default: {}/{}",
                c.model.provider, c.model.name
            )
            .ok();
        }
        writeln!(stdout).ok();
    }

    // 1. Select provider + wire format (kind) + defaults.
    let (provider_id, kind, preset) = if let Some(raw_provider) = opts.provider.as_deref() {
        let norm = normalize_provider_alias(raw_provider);
        let id = validate_provider_id(&norm)?;
        let preset = find_preset(&id);
        let kind = if let Some(fmt) = opts.format.as_deref() {
            ProviderKind::parse(fmt).ok_or_else(|| {
                format!(
                    "unknown message format `{fmt}` (expected openai_chat, anthropic, or gemini)"
                )
            })?
        } else if let Some(p) = preset {
            p.kind
        } else if let Some(existing) = cfg.and_then(|c| c.providers.get(&id)) {
            existing.kind
        } else {
            ProviderKind::OpenAiChat
        };
        (id, kind, preset)
    } else {
        prompt_provider_choice(&mut reader, &mut stdout, &auth_store)?
    };

    let existing_rp = cfg.and_then(|c| c.providers.get(&provider_id));
    let existing_stored_key = auth_store
        .providers
        .get(&provider_id)
        .map(|c| c.api_key.as_str());

    // 2. Base URL.
    let default_base_url = opts
        .base_url
        .clone()
        .or_else(|| {
            existing_rp
                .map(|r| r.base_url.clone())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| preset.map(|p| p.base_url.to_string()))
        .unwrap_or_else(|| match kind {
            ProviderKind::Anthropic => "https://api.anthropic.com".to_string(),
            ProviderKind::Gemini => "https://generativelanguage.googleapis.com/v1beta".to_string(),
            ProviderKind::OpenAiChat => "https://api.openai.com/v1".to_string(),
            ProviderKind::Mock => String::new(),
        });

    let base_url = if opts.base_url.is_some() || non_interactive {
        default_base_url
    } else {
        prompt_line(
            &mut reader,
            &mut stdout,
            "Base URL",
            Some(&default_base_url),
        )?
    };
    let is_local = base_url.contains("localhost") || base_url.contains("127.0.0.1");
    let key_optional = is_local || preset.is_some_and(|p| p.key_optional);

    // 3. API Key.
    let api_key_input = opts.api_key.clone().or(key_from_stdin);
    let final_api_key: Option<String> = if let Some(k) = api_key_input {
        let trimmed = k.trim().to_string();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    } else if non_interactive {
        existing_stored_key.map(String::from)
    } else {
        let prompt_label = if let Some(existing) = existing_stored_key {
            format!(
                "API key [saved: {}, press Enter to keep]",
                mask_secret(existing)
            )
        } else if key_optional {
            "API key (optional for local endpoint, press Enter to skip)".to_string()
        } else if let Some(env_name) = preset.and_then(|p| p.api_key_env) {
            format!("API key (or leave empty to use ${env_name})")
        } else {
            "API key".to_string()
        };
        let entered = prompt_secret(&mut reader, &mut stdout, &prompt_label, is_tty)?;
        if entered.is_empty() {
            existing_stored_key.map(String::from)
        } else {
            Some(entered)
        }
    };

    // 4. Model ID.
    let default_model = opts
        .model
        .clone()
        .or_else(|| {
            existing_rp
                .and_then(|r| r.models.first())
                .map(|m| m.id.clone())
        })
        .or_else(|| preset.map(|p| p.default_model.to_string()))
        .unwrap_or_else(|| match kind {
            ProviderKind::Anthropic => "claude-sonnet-5-5".to_string(),
            ProviderKind::Gemini => "gemini-2.5-pro".to_string(),
            ProviderKind::OpenAiChat => "deepseek-chat".to_string(),
            ProviderKind::Mock => "mock".to_string(),
        });

    let model_id = if opts.model.is_some() || non_interactive {
        default_model
    } else {
        let candidates: Vec<&str> = preset.map(|p| p.models.to_vec()).unwrap_or_default();
        prompt_model(&mut reader, &mut stdout, &default_model, &candidates)?
    };
    if model_id.trim().is_empty() {
        return Err("model id cannot be empty".into());
    }

    // 5. Set as default?
    let set_default = if opts.no_default {
        false
    } else if non_interactive {
        true
    } else {
        prompt_yes_no(
            &mut reader,
            &mut stdout,
            &format!("Set `{provider_id}/{model_id}` as default?"),
            true,
        )?
    };

    // Persist credentials to auth.json (mode 0600) and provider config to config.toml.
    if let Some(ref key) = final_api_key {
        set_api_key(&auth_path, &provider_id, key).map_err(|e| e.to_string())?;
    }

    let mut models_to_save: Vec<String> = vec![model_id.clone()];
    if let Some(p) = preset {
        for m in p.models {
            if !models_to_save.iter().any(|x| x == m) {
                models_to_save.push((*m).to_string());
            }
        }
    }

    let update = ProviderConfigUpdate {
        id: provider_id.clone(),
        kind,
        base_url: base_url.clone(),
        default_model: model_id.clone(),
        models: models_to_save,
        api_key_env: preset.and_then(|p| p.api_key_env).map(String::from),
        set_default,
    };
    upsert_provider_config(&config_path, &update).map_err(|e| e.to_string())?;

    writeln!(stdout).ok();
    writeln!(stdout, "Saved provider `{provider_id}`:").ok();
    writeln!(stdout, "  format:   {}", kind.as_str()).ok();
    writeln!(stdout, "  base_url: {base_url}").ok();
    writeln!(stdout, "  model:    {model_id}").ok();
    match &final_api_key {
        Some(k) => writeln!(
            stdout,
            "  api_key:  {} (saved in {})",
            mask_secret(k),
            auth_path.display()
        )
        .ok(),
        None => writeln!(stdout, "  api_key:  (not stored in auth.json)").ok(),
    };
    writeln!(stdout, "  config:   {}", config_path.display()).ok();
    if set_default {
        writeln!(stdout, "  default:  {provider_id}/{model_id}").ok();
    }
    writeln!(
        stdout,
        "\nNext: run `ris` to start, or use `/provider` and `/model` in TUI to switch."
    )
    .ok();
    Ok(())
}

pub(crate) fn run_logout(provider: Option<&str>, config_file: Option<&str>) -> Result<(), String> {
    let config_override = config_file.map(Path::new);
    let auth_path = auth_file_path(config_override);
    let store = load_auth_store(&auth_path).map_err(|e| e.to_string())?;
    if store.providers.is_empty() {
        println!("No credentials stored in {}.", auth_path.display());
        return Ok(());
    }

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
            let choice = prompt_line(&mut reader, &mut stdout, "Remove provider", Some(&keys[0]))?;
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

fn print_status(
    cfg: Option<&RuntimeConfig>,
    auth_store: &ris_core::auth::AuthStore,
    config_path: &Path,
    auth_path: &Path,
) {
    println!("Config: {}", config_path.display());
    println!("Auth:   {}", auth_path.display());
    if let Some(c) = cfg {
        println!("Default: {}/{}", c.model.provider, c.model.name);
        println!();
        for id in &c.provider_order {
            if id == "mock" {
                continue;
            }
            if let Some(p) = c.providers.get(id) {
                let stored = auth_store
                    .providers
                    .get(id)
                    .map(|cred| mask_secret(&cred.api_key))
                    .unwrap_or_else(|| "-".to_string());
                let active = if c.model.provider == *id { " *" } else { "" };
                println!(
                    "  {:<14} [{}]  key={} (stored: {})  base={}",
                    format!("{id}{active}"),
                    p.kind.as_str(),
                    p.api_key_source,
                    stored,
                    p.base_url
                );
            }
        }
    } else if auth_store.providers.is_empty() {
        println!("No stored credentials.");
    } else {
        for (id, cred) in &auth_store.providers {
            println!("  {:<14} {}", id, mask_secret(&cred.api_key));
        }
    }
}

fn prompt_provider_choice(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    auth_store: &ris_core::auth::AuthStore,
) -> Result<(String, ProviderKind, Option<&'static ProviderPreset>), String> {
    writeln!(out, "Select provider:").ok();
    for (i, p) in PRIMARY_PRESETS.iter().enumerate() {
        let saved = if auth_store.providers.contains_key(p.id) {
            " [logged in]"
        } else {
            ""
        };
        writeln!(out, "  [{}] {}{}", i + 1, p.label, saved).ok();
    }
    writeln!(
        out,
        "  [4] Other (Anthropic, OpenRouter, Ollama, or custom provider)"
    )
    .ok();

    let answer = prompt_line(reader, out, "Choice [1-4]", Some("1"))?;
    let trimmed = answer.trim();
    match trimmed {
        "" | "1" | "deepseek" => Ok((
            PRIMARY_PRESETS[0].id.to_string(),
            PRIMARY_PRESETS[0].kind,
            Some(&PRIMARY_PRESETS[0]),
        )),
        "2" | "openai" => Ok((
            PRIMARY_PRESETS[1].id.to_string(),
            PRIMARY_PRESETS[1].kind,
            Some(&PRIMARY_PRESETS[1]),
        )),
        "3" | "gemini" | "google" => Ok((
            PRIMARY_PRESETS[2].id.to_string(),
            PRIMARY_PRESETS[2].kind,
            Some(&PRIMARY_PRESETS[2]),
        )),
        "4" | "other" => prompt_other_provider(reader, out, auth_store),
        other => {
            let norm = normalize_provider_alias(other);
            if let Some(p) = find_preset(&norm) {
                Ok((p.id.to_string(), p.kind, Some(p)))
            } else {
                let id = validate_provider_id(&norm)?;
                let kind = prompt_wire_format(reader, out)?;
                Ok((id, kind, None))
            }
        }
    }
}

fn prompt_other_provider(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    auth_store: &ris_core::auth::AuthStore,
) -> Result<(String, ProviderKind, Option<&'static ProviderPreset>), String> {
    writeln!(out, "\nOther providers:").ok();
    for (i, p) in OTHER_PRESETS.iter().enumerate() {
        let saved = if auth_store.providers.contains_key(p.id) {
            " [logged in]"
        } else {
            ""
        };
        writeln!(out, "  [{}] {}{}", i + 1, p.label, saved).ok();
    }
    writeln!(
        out,
        "  [4] Custom (specify provider id, base URL, and message format)"
    )
    .ok();

    let answer = prompt_line(reader, out, "Choice [1-4]", Some("1"))?;
    match answer.trim() {
        "" | "1" | "anthropic" | "claude" => Ok((
            OTHER_PRESETS[0].id.to_string(),
            OTHER_PRESETS[0].kind,
            Some(&OTHER_PRESETS[0]),
        )),
        "2" | "openrouter" => Ok((
            OTHER_PRESETS[1].id.to_string(),
            OTHER_PRESETS[1].kind,
            Some(&OTHER_PRESETS[1]),
        )),
        "3" | "ollama" => Ok((
            OTHER_PRESETS[2].id.to_string(),
            OTHER_PRESETS[2].kind,
            Some(&OTHER_PRESETS[2]),
        )),
        "4" | "custom" => {
            let raw_id = prompt_line(reader, out, "Provider ID (e.g. my-proxy, moonshot)", None)?;
            let id = validate_provider_id(&raw_id)?;
            let kind = prompt_wire_format(reader, out)?;
            Ok((id, kind, None))
        }
        other => {
            let id = validate_provider_id(&normalize_provider_alias(other))?;
            let kind = prompt_wire_format(reader, out)?;
            Ok((id, kind, None))
        }
    }
}

fn prompt_wire_format(
    reader: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<ProviderKind, String> {
    writeln!(out, "\nMessage format (wire protocol):").ok();
    writeln!(out, "  [1] OpenAI Chat Completions (openai_chat) — default").ok();
    writeln!(out, "  [2] Anthropic Messages (anthropic)").ok();
    writeln!(out, "  [3] Google Gemini API (gemini)").ok();
    let answer = prompt_line(reader, out, "Format [1-3]", Some("1"))?;
    match answer.trim() {
        "" | "1" => Ok(ProviderKind::OpenAiChat),
        "2" => Ok(ProviderKind::Anthropic),
        "3" => Ok(ProviderKind::Gemini),
        other => ProviderKind::parse(other).ok_or_else(|| {
            format!("unknown message format `{other}` (use openai_chat, anthropic, or gemini)")
        }),
    }
}

fn prompt_model(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    default_model: &str,
    candidates: &[&str],
) -> Result<String, String> {
    if !candidates.is_empty() {
        writeln!(out, "\nSelect model (or enter any custom model ID):").ok();
        for (i, m) in candidates.iter().enumerate() {
            let tag = if *m == default_model {
                " (default)"
            } else {
                ""
            };
            writeln!(out, "  [{}] {}{}", i + 1, m, tag).ok();
        }
    }
    let answer = prompt_line(reader, out, "Model ID", Some(default_model))?;
    let trimmed = answer.trim();
    if let Ok(idx) = trimmed.parse::<usize>()
        && idx >= 1
        && idx <= candidates.len()
    {
        return Ok(candidates[idx - 1].to_string());
    }
    Ok(trimmed.to_string())
}

fn prompt_line(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    default: Option<&str>,
) -> Result<String, String> {
    match default {
        Some(d) if !d.is_empty() => write!(out, "{label} [{d}]: ").ok(),
        _ => write!(out, "{label}: ").ok(),
    };
    out.flush().ok();
    let mut buf = String::new();
    let n = reader
        .read_line(&mut buf)
        .map_err(|e| format!("failed to read input: {e}"))?;
    if n == 0 {
        return Ok(default.unwrap_or("").to_string());
    }
    let trimmed = buf.trim();
    if trimmed.is_empty()
        && let Some(d) = default
    {
        return Ok(d.to_string());
    }
    Ok(trimmed.to_string())
}

fn prompt_yes_no(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    default_yes: bool,
) -> Result<bool, String> {
    let hint = if default_yes { "Y/n" } else { "y/N" };
    write!(out, "{label} [{hint}]: ").ok();
    out.flush().ok();
    let mut buf = String::new();
    let n = reader
        .read_line(&mut buf)
        .map_err(|e| format!("failed to read input: {e}"))?;
    if n == 0 {
        return Ok(default_yes);
    }
    match buf.trim().to_ascii_lowercase().as_str() {
        "" => Ok(default_yes),
        "y" | "yes" => Ok(true),
        "n" | "no" => Ok(false),
        _ => Ok(default_yes),
    }
}

fn prompt_secret(
    reader: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    is_tty: bool,
) -> Result<String, String> {
    write!(out, "{label}: ").ok();
    out.flush().ok();

    let mut buf = String::new();
    if is_tty {
        let _guard = NoEchoGuard::enable();
        let res = reader.read_line(&mut buf);
        drop(_guard);
        writeln!(out).ok();
        res.map_err(|e| format!("failed to read API key: {e}"))?;
    } else {
        reader
            .read_line(&mut buf)
            .map_err(|e| format!("failed to read API key: {e}"))?;
    }
    Ok(buf.trim().to_string())
}

#[cfg(unix)]
struct NoEchoGuard {
    fd: libc::c_int,
    original: Option<libc::termios>,
}

#[cfg(unix)]
impl NoEchoGuard {
    fn enable() -> Self {
        let fd = libc::STDIN_FILENO;
        let mut term: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut term) } != 0 {
            return Self { fd, original: None };
        }
        let original = term;
        term.c_lflag &= !libc::ECHO;
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &term) } != 0 {
            return Self { fd, original: None };
        }
        Self {
            fd,
            original: Some(original),
        }
    }
}

#[cfg(unix)]
impl Drop for NoEchoGuard {
    fn drop(&mut self) {
        if let Some(orig) = &self.original {
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, orig);
            }
        }
    }
}

#[cfg(not(unix))]
struct NoEchoGuard;

#[cfg(not(unix))]
impl NoEchoGuard {
    fn enable() -> Self {
        Self
    }
}
