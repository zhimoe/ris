use crate::command::{ApprovalRequest, PermissionMode, QuestionRequest};
use crate::content::InputImage;
use crate::event::ContextUsage;
use crate::ids::{EntryId, RequestId, SessionId};
use crate::item::{Item, TodoItem};
use crate::model::Usage;
use serde::{Deserialize, Serialize};

/// Mutable per-session metadata exposed on snapshots and persisted next to the
/// append-only entry log.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMeta {
    pub id: SessionId,
    #[serde(default)]
    pub title: String,
    pub cwd: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    pub provider: String,
    pub model: String,
    #[serde(default)]
    pub mode: PermissionMode,
    /// Active leaf in the entry tree; `None` means the session is empty.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub leaf: Option<EntryId>,
    /// True when `leaf` is authoritative, including `None` for a session that
    /// was explicitly rewound to an empty branch. Legacy metadata omitted this
    /// marker, so readers repair a missing cursor only for non-authoritative
    /// metadata; a dangling or authoritative cursor is never silently rewritten.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub leaf_authoritative: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub todos: Vec<TodoItem>,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default)]
    pub cost_usd: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub id: SessionId,
    pub title: String,
    pub cwd: String,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent: Option<SessionId>,
    pub provider: String,
    pub model: String,
    pub mode: PermissionMode,
    #[serde(default)]
    pub item_count: u32,
    #[serde(default)]
    pub preview: String,
}

/// Snapshot returned to clients when attaching to a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    pub meta: SessionMeta,
    pub items: Vec<Item>,
    pub queue: QueueState,
    pub running: bool,
    pub last_seq: u64,
    pub context: ContextUsage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub pending: PendingRequests,
}

/// A queued follow-up, durable enqueue, or pending steer.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueuedInput {
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<InputImage>,
    pub created_at: i64,
    /// True for durable `Enqueue` inputs (dispatched even if the previous turn
    /// is cancelled or fails). False for `StartOrQueue` follow-ups (only
    /// consumed after `TurnStatus::Completed`).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub durable: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct QueueState {
    #[serde(default)]
    pub steering: Vec<QueuedInput>,
    #[serde(default)]
    pub followups: Vec<QueuedInput>,
    #[serde(default)]
    pub revision: u64,
}

/// Pending interactive requests. Used by snapshots so a reconnecting client can
/// re-render approval/question modals that are still awaiting an answer.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PendingRequests {
    #[serde(default)]
    pub approvals: Vec<ApprovalRequest>,
    #[serde(default)]
    pub questions: Vec<QuestionRequest>,
}

/// Requests the TUI/server can forward to a client.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RequestRef {
    pub request_id: RequestId,
}
