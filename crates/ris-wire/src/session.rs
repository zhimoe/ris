use crate::command::{ApprovalRequest, PermissionMode, QuestionRequest};
use crate::content::InputImage;
use crate::event::ContextUsage;
use crate::ids::{EntryId, SessionId};
use crate::item::{Item, TodoItem};
use crate::model::Usage;
use serde::{Deserialize, Serialize};

/// Status of an autonomous `/goal` outer verification loop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GoalStatus {
    #[default]
    Running,
    Completed,
    Blocked,
    Cancelled,
    BudgetExceeded,
    MaxCycles,
}

impl GoalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            GoalStatus::Running => "running",
            GoalStatus::Completed => "completed",
            GoalStatus::Blocked => "blocked",
            GoalStatus::Cancelled => "cancelled",
            GoalStatus::BudgetExceeded => "budget_exceeded",
            GoalStatus::MaxCycles => "max_cycles",
        }
    }

    pub fn is_terminal(self) -> bool {
        !matches!(self, GoalStatus::Running)
    }
}

/// Specification for starting an autonomous `/goal` verification loop on a session.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct GoalSpec {
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    /// Maximum outer cycles (default 8, clamped 1..=30).
    #[serde(default = "default_goal_max_cycles")]
    pub max_cycles: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps_per_turn: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_cost_usd: Option<f64>,
    /// Consecutive cycles with no file changes and no todo progress before blocking (default 2).
    #[serde(default = "default_goal_no_progress_limit")]
    pub no_progress_limit: u32,
}

fn default_goal_max_cycles() -> u32 {
    8
}

fn default_goal_no_progress_limit() -> u32 {
    2
}

/// Live / most-recent state of a session's `/goal` loop (also persisted into
/// compaction checkpoints as `[Active Goal Ledger]`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct GoalState {
    pub id: String,
    pub session_id: SessionId,
    pub goal: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verify_command: Option<String>,
    pub status: GoalStatus,
    pub cycle: u32,
    pub max_cycles: u32,
    #[serde(default)]
    pub total_steps: u32,
    #[serde(default)]
    pub total_tool_calls: u32,
    #[serde(default)]
    pub total_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub milestones: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dead_ends: Vec<String>,
    #[serde(default)]
    pub last_verify_ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verify_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_error: Option<String>,
    pub started_at: i64,
    pub updated_at: i64,
}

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
    /// Optional per-session reasoning effort (`low`, `medium`, `high`, `max`, `off`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_goal: Option<GoalState>,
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
    /// Optional JSON Schema that the queued turn's final response must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<serde_json::Value>,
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
