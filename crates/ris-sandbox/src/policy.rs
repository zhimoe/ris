use serde::{Deserialize, Serialize};
use std::path::PathBuf;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SandboxMode {
    ReadOnly,
    #[default]
    WorkspaceWrite,
    DangerFullAccess,
}

impl SandboxMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SandboxMode::ReadOnly => "read_only",
            SandboxMode::WorkspaceWrite => "workspace_write",
            SandboxMode::DangerFullAccess => "danger_full_access",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().replace('-', "_").as_str() {
            "read_only" | "readonly" | "read-only" => Some(SandboxMode::ReadOnly),
            "workspace_write" | "workspace-write" | "workspace" => {
                Some(SandboxMode::WorkspaceWrite)
            }
            "danger_full_access" | "full_access" | "danger" | "off" | "none" => {
                Some(SandboxMode::DangerFullAccess)
            }
            _ => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SandboxPolicy {
    pub mode: SandboxMode,
    pub network: bool,
    pub workspace: PathBuf,
    pub extra_writable: Vec<PathBuf>,
}

impl SandboxPolicy {
    pub fn workspace_write(workspace: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::WorkspaceWrite,
            network: false,
            workspace: workspace.into(),
            extra_writable: Vec::new(),
        }
    }

    pub fn read_only(workspace: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::ReadOnly,
            network: false,
            workspace: workspace.into(),
            extra_writable: Vec::new(),
        }
    }

    pub fn danger_full_access(workspace: impl Into<PathBuf>) -> Self {
        Self {
            mode: SandboxMode::DangerFullAccess,
            network: true,
            workspace: workspace.into(),
            extra_writable: Vec::new(),
        }
    }

    pub fn with_network(mut self, allow: bool) -> Self {
        self.network = allow;
        self
    }

    pub fn with_extra_writable(mut self, paths: impl IntoIterator<Item = PathBuf>) -> Self {
        self.extra_writable = paths.into_iter().collect();
        self
    }
}
