use ris_wire::{
    CallId, EntryId, Item, ItemId, ItemKind, ItemStatus, QueueState, RequestId, RunRecord,
    SessionId, SubmitOutcome, TurnId, now_ms,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Schema version written into session files.
pub const SESSION_FORMAT_VERSION: u32 = 1;

/// One node in a session's append-only entry tree.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionEntry {
    pub id: EntryId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<EntryId>,
    pub timestamp: i64,
    #[serde(flatten)]
    pub kind: SessionEntryKind,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)] // JSONL format keeps Item inline in SessionEntryKind
pub enum SessionEntryKind {
    /// A completed (terminal) transcript item.
    Item { item: Item },
    /// Context checkpoint. `first_kept` points to the earliest entry whose items
    /// are replayed verbatim after the summary.
    Compaction {
        item_id: ItemId,
        summary: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        first_kept: Option<EntryId>,
        tokens_before: u32,
        tokens_after: u32,
    },
}

impl SessionEntry {
    pub fn item(id: EntryId, parent_id: Option<EntryId>, item: Item) -> Self {
        Self {
            id,
            parent_id,
            timestamp: now_ms(),
            kind: SessionEntryKind::Item { item },
        }
    }

    pub fn from_compaction(
        id: EntryId,
        parent_id: Option<EntryId>,
        item_id: ItemId,
        summary: String,
        first_kept: Option<EntryId>,
        tokens_before: u32,
        tokens_after: u32,
    ) -> Self {
        Self {
            id,
            parent_id,
            timestamp: now_ms(),
            kind: SessionEntryKind::Compaction {
                item_id,
                summary,
                first_kept,
                tokens_before,
                tokens_after,
            },
        }
    }

    /// UI projection of this entry (compaction entries project to a Compaction item).
    pub fn as_item(&self) -> Option<Item> {
        match &self.kind {
            SessionEntryKind::Item { item } => Some(item.clone()),
            SessionEntryKind::Compaction {
                item_id,
                summary,
                tokens_before,
                tokens_after,
                ..
            } => Some(Item {
                id: item_id.clone(),
                turn_id: None,
                kind: ItemKind::Compaction {
                    summary: summary.clone(),
                    tokens_before: *tokens_before,
                    tokens_after: *tokens_after,
                },
                status: ItemStatus::Completed,
                created_at: self.timestamp,
                completed_at: Some(self.timestamp),
            }),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionKind {
    Approval,
    Question,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InteractionStatus {
    Pending,
    Resolved,
    Expired,
    Cancelled,
}

/// Persisted interactive request (approval or question) bound to session,
/// turn, tool call, argument digest, and policy version.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct PersistedInteraction {
    pub request_id: RequestId,
    pub session_id: SessionId,
    pub turn_id: TurnId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<CallId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args_digest: Option<String>,
    pub policy_version: u64,
    pub kind: InteractionKind,
    pub status: InteractionStatus,
    pub created_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved_at: Option<i64>,
}

/// Cached result of an idempotent submission for a session.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct IdempotencyRecord {
    pub key: String,
    pub request_digest: String,
    pub outcome: SubmitOutcome,
    pub created_at: i64,
}

/// Durable per-session runtime state persisted atomically alongside `session.jsonl`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionRuntimeState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<ris_wire::GoalState>,
    #[serde(default = "default_generation")]
    pub generation: u64,
    #[serde(default)]
    pub last_seq: u64,
    #[serde(default)]
    pub idempotency: HashMap<String, IdempotencyRecord>,
    #[serde(default)]
    pub runs: Vec<RunRecord>,
    #[serde(default)]
    pub queue: QueueState,
    #[serde(default)]
    pub interactions: Vec<PersistedInteraction>,
}

fn default_generation() -> u64 {
    1
}
