//! Built-in service metadata shared by configuration and onboarding.
use crate::config::ProviderKind;
#[derive(Clone, Copy, Debug)]
pub struct ProviderPreset {
    pub id: &'static str,
    pub label: &'static str,
    pub kind: ProviderKind,
    pub base_url: &'static str,
    pub api_key_env: Option<&'static str>,
    pub default_model: &'static str,
    pub models: &'static [&'static str],
}

pub const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek (default)",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.deepseek.com/v1",
        api_key_env: Some("DEEPSEEK_API_KEY"),
        default_model: "deepseek-chat",
        models: &["deepseek-chat", "deepseek-reasoner"],
    },
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.openai.com/v1",
        api_key_env: Some("OPENAI_API_KEY"),
        default_model: "gpt-5",
        models: &["gpt-5", "gpt-5-mini", "gpt-4.1", "o3", "o4-mini"],
    },
    ProviderPreset {
        id: "gemini",
        label: "Google Gemini API",
        kind: ProviderKind::Gemini,
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        api_key_env: Some("GEMINI_API_KEY"),
        default_model: "gemini-2.5-pro",
        // Use the adapter's full catalog, including pricing and limits.
        models: &[],
    },
    ProviderPreset {
        id: "anthropic",
        label: "Anthropic (Messages API)",
        kind: ProviderKind::Anthropic,
        base_url: "https://api.anthropic.com",
        api_key_env: Some("ANTHROPIC_API_KEY"),
        default_model: "claude-opus-5-5",
        models: &[],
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
    },
    ProviderPreset {
        id: "ollama",
        label: "Ollama / Local OpenAI-compatible",
        kind: ProviderKind::OpenAiChat,
        base_url: "http://localhost:11434/v1",
        api_key_env: None,
        default_model: "qwen3:32b",
        models: &["qwen3:32b", "llama3.3"],
    },
];

pub fn preset(id: &str) -> Option<&'static ProviderPreset> {
    PRESETS.iter().find(|p| p.id == id)
}

pub fn endpoint(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw).map_err(|_| "invalid provider URL")?;
    if !matches!(url.scheme(), "https" | "http")
        || url.host().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err("expected an HTTP(S) base URL without credentials, query or fragment".into());
    }
    Ok(url)
}

pub fn is_local(raw: &str) -> bool {
    endpoint(raw).is_ok_and(|url| match url.host() {
        Some(url::Host::Domain(name)) => name == "localhost",
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        None => false,
    })
}
