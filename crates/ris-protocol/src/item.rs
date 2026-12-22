use crate::content::InputImage;
use crate::ids::{CallId, ItemId, TurnId};
use crate::now_ms;
use crate::tool::{FileChange, ToolPresentation};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemStatus {
    Pending,
    Running,
    Completed,
    Failed,
    Denied,
    Cancelled,
}

impl ItemStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, ItemStatus::Pending | ItemStatus::Running)
    }
}

/// The atomic transcript record shared by the runtime, persistence, TUI,
/// HTTP/SSE and the web UI.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Item {
    pub id: ItemId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    #[serde(flatten)]
    pub kind: ItemKind,
    pub status: ItemStatus,
    #[serde(default)]
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ItemKind {
    UserMessage {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<InputImage>,
    },
    AgentMessage {
        text: String,
    },
    Reasoning {
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redacted: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    ToolCall {
        call_id: CallId,
        name: String,
        #[serde(default)]
        arguments: Value,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        presentation: Option<ToolPresentation>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        file_changes: Vec<FileChange>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<InputImage>,
    },
    Compaction {
        summary: String,
        tokens_before: u32,
        tokens_after: u32,
    },
    Error {
        message: String,
    },
}

impl Item {
    pub fn new(kind: ItemKind, turn_id: Option<TurnId>) -> Self {
        let status = match &kind {
            ItemKind::ToolCall { .. } => ItemStatus::Running,
            ItemKind::Compaction { .. } => ItemStatus::Running,
            _ => ItemStatus::Running,
        };
        Self {
            id: ItemId::new(),
            turn_id,
            kind,
            status,
            created_at: now_ms(),
            completed_at: None,
        }
    }

    pub fn with_status(mut self, status: ItemStatus) -> Self {
        self.status = status;
        if status.is_terminal() {
            self.completed_at = Some(now_ms());
        }
        self
    }

    pub fn finish(mut self, status: ItemStatus) -> Self {
        self.status = status;
        self.completed_at = Some(now_ms());
        self
    }

    pub fn type_name(&self) -> &'static str {
        match &self.kind {
            ItemKind::UserMessage { .. } => "user_message",
            ItemKind::AgentMessage { .. } => "agent_message",
            ItemKind::Reasoning { .. } => "reasoning",
            ItemKind::ToolCall { .. } => "tool_call",
            ItemKind::Compaction { .. } => "compaction",
            ItemKind::Error { .. } => "error",
        }
    }

    pub fn as_text_mut(&mut self) -> Option<&mut String> {
        match &mut self.kind {
            ItemKind::AgentMessage { text } => Some(text),
            ItemKind::Reasoning { text, .. } => Some(text),
            _ => None,
        }
    }
}

/// Streaming delta addressed to an existing item.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ItemDelta {
    Text { delta: String },
    Thinking { delta: String },
    ToolArgs { delta: String },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TodoStatus {
    Pending,
    InProgress,
    Completed,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct TodoItem {
    pub content: String,
    pub status: TodoStatus,
}

impl TodoItem {
    pub fn pending(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            status: TodoStatus::Pending,
        }
    }
    pub fn in_progress(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            status: TodoStatus::InProgress,
        }
    }
    pub fn completed(content: impl Into<String>) -> Self {
        Self {
            content: content.into(),
            status: TodoStatus::Completed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tool::ToolKind;
    use serde_json::json;

    #[test]
    fn item_flattens_kind_tag_and_fields() {
        let item = Item::new(ItemKind::AgentMessage { text: "hi".into() }, None)
            .finish(ItemStatus::Completed);
        let v = serde_json::to_value(&item).unwrap();
        assert_eq!(v["type"], "agent_message");
        assert_eq!(v["text"], "hi");
        assert_eq!(v["status"], "completed");
        assert!(v["id"].as_str().unwrap().starts_with("item_"));
        let round: Item = serde_json::from_value(v).unwrap();
        assert_eq!(round, item);
    }

    #[test]
    fn tool_call_roundtrip() {
        let kind = ItemKind::ToolCall {
            call_id: CallId::from("call_1"),
            name: "read".into(),
            arguments: json!({"path":"a.txt"}),
            output: Some("ok".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Read, "Read a.txt")),
            progress: None,
            duration_ms: Some(12),
            file_changes: vec![FileChange {
                path: "a.txt".into(),
                before_hash: None,
                after_hash: Some("h".into()),
                added: 1,
                removed: 0,
            }],
            images: vec![],
        };
        let item = Item::new(kind, Some(TurnId::from("turn_x"))).finish(ItemStatus::Completed);
        let v = serde_json::to_value(&item).unwrap();
        assert_eq!(v["type"], "tool_call");
        assert_eq!(v["presentation"]["kind"], "read");
        let round: Item = serde_json::from_value(v).unwrap();
        assert_eq!(round, item);
    }
}
