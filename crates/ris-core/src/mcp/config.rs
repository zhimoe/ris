use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

fn default_true() -> bool {
    true
}

/// Configuration for one MCP server (stdio or Streamable HTTP).
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpServerConfig {
    /// stdio transport: executable to spawn.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub env: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Streamable HTTP transport: endpoint URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
    /// Per-request timeout; defaults to 120s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u64>,
    /// Hide this server's tool schemas until the model discovers them via
    /// `mcp_search_tools` (deferred tool loading to save context tokens).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub deferred: bool,
    /// Alias accepted for compatibility with other agent configs
    /// (`"deferred"` enables deferred loading).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exposure: Option<String>,
}

impl McpServerConfig {
    pub fn stdio(
        command: impl Into<String>,
        args: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        Self {
            command: Some(command.into()),
            args: args.into_iter().map(Into::into).collect(),
            enabled: true,
            ..Default::default()
        }
    }

    pub fn http(url: impl Into<String>) -> Self {
        Self {
            url: Some(url.into()),
            enabled: true,
            ..Default::default()
        }
    }

    pub fn timeout(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.timeout_ms.unwrap_or(120_000).clamp(100, 3_600_000))
    }

    /// True when this server's tools should be discovered lazily.
    pub fn is_deferred(&self) -> bool {
        self.deferred
            || self
                .exposure
                .as_deref()
                .is_some_and(|e| e.trim().eq_ignore_ascii_case("deferred"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deferred_flag_and_exposure_alias_are_supported() {
        let direct: McpServerConfig = serde_json::from_str(r#"{"command":"echo"}"#).unwrap();
        assert!(!direct.is_deferred());
        let flag: McpServerConfig =
            serde_json::from_str(r#"{"command":"echo","deferred":true}"#).unwrap();
        assert!(flag.is_deferred());
        let alias: McpServerConfig =
            serde_json::from_str(r#"{"command":"echo","exposure":"deferred"}"#).unwrap();
        assert!(alias.is_deferred());
        let direct_alias: McpServerConfig =
            serde_json::from_str(r#"{"command":"echo","exposure":"direct"}"#).unwrap();
        assert!(!direct_alias.is_deferred());
    }
}
