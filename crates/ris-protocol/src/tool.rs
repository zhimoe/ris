use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The model-facing description of a tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// Side-effect class used by the permission policy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolEffect {
    ReadOnly,
    WorkspaceWrite,
    Exec,
    Network,
    External,
}

impl ToolEffect {
    pub fn is_read_only(self) -> bool {
        matches!(self, ToolEffect::ReadOnly)
    }
}

/// Presentation category consumed by UIs. Pure data; tools never render.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Exec,
    Search,
    Fetch,
    Task,
    Skill,
    Plan,
    Mcp,
    #[default]
    Other,
}

/// The normalized result of a tool call: text for the model, an error flag and
/// optional presentation metadata for UIs.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    #[serde(default)]
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub presentation: Option<ToolPresentation>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<crate::content::InputImage>,
}

/// UI presentation metadata returned alongside a tool result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct ToolPresentation {
    #[serde(default = "default_tool_kind")]
    pub kind: ToolKind,
    #[serde(default)]
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub diff: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
}

fn default_tool_kind() -> ToolKind {
    ToolKind::Other
}

impl ToolPresentation {
    pub fn new(kind: ToolKind, title: impl Into<String>) -> Self {
        Self {
            kind,
            title: title.into(),
            ..Default::default()
        }
    }

    pub fn with_summary(mut self, summary: impl Into<String>) -> Self {
        self.summary = Some(summary.into());
        self
    }

    pub fn with_diff(mut self, diff: impl Into<String>) -> Self {
        self.diff = Some(diff.into());
        self
    }

    pub fn with_exit_code(mut self, code: Option<i32>) -> Self {
        self.exit_code = code;
        self
    }
}

/// A file mutation recorded for rewind. Paths are relative to the workspace root.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before_hash: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub after_hash: Option<String>,
    #[serde(default)]
    pub added: u32,
    #[serde(default)]
    pub removed: u32,
}

/// Structured explanation of a permission decision.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionProvenance {
    pub stage: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rule: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl PermissionProvenance {
    pub fn new(stage: &str, rule: Option<&str>, detail: Option<&str>) -> Self {
        Self {
            stage: stage.to_string(),
            rule: rule.map(str::to_string),
            detail: detail.map(str::to_string),
        }
    }
}

/// What a tool call is about to do, as declared by the tool before policy
/// evaluation. `target` is matched against allow/deny patterns: a command
/// string for shell, a relative path for file tools, or the tool name.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionDescriptor {
    pub effect: ToolEffect,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}
