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
    pub context_window: Option<u32>,
}

pub const PRESETS: &[ProviderPreset] = &[
    ProviderPreset {
        id: "deepseek",
        label: "DeepSeek (default)",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.deepseek.com/v1",
        api_key_env: Some("DEEPSEEK_API_KEY"),
        default_model: "deepseek-flash",
        models: &["deepseek-flash", "deepseek-v4-pro"],
        context_window: Some(1_048_576),
    },
    ProviderPreset {
        id: "openai",
        label: "OpenAI",
        kind: ProviderKind::OpenAiChat,
        base_url: "https://api.openai.com/v1",
        api_key_env: Some("OPENAI_API_KEY"),
        default_model: "gpt-6.3-astra",
        models: &[
            "gpt-6.3-astra",
            "gpt-6.2-sol",
            "gpt-6.1-terra",
            "gpt-6-luna",
        ],
        context_window: Some(1_050_000),
    },
    ProviderPreset {
        id: "gemini",
        label: "Google Gemini API",
        kind: ProviderKind::Gemini,
        base_url: "https://generativelanguage.googleapis.com/v1beta",
        api_key_env: Some("GEMINI_API_KEY"),
        default_model: "gemini-4-neon",
        // Use the adapter's full catalog, including pricing and limits.
        models: &[],
        context_window: Some(1_048_576),
    },
    ProviderPreset {
        id: "anthropic",
        label: "Anthropic (Messages API)",
        kind: ProviderKind::Anthropic,
        base_url: "https://api.anthropic.com",
        api_key_env: Some("ANTHROPIC_API_KEY"),
        default_model: "claude-opus-5-5",
        models: &[],
        context_window: None,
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtin_presets_point_at_current_models() {
        let deepseek = preset("deepseek").unwrap();
        assert_eq!(deepseek.default_model, "deepseek-flash");
        assert!(deepseek.models.contains(&"deepseek-flash"));
        assert!(!deepseek.models.contains(&"deepseek-chat"));
        assert_eq!(preset("openai").unwrap().default_model, "gpt-6.3-astra");
        assert_eq!(preset("gemini").unwrap().default_model, "gemini-4-neon");
    }
}
