use crate::command::{
    ApprovalChoice, ApprovalRequest, PermissionMode, QuestionRequest, TurnCompletedInfo, TurnStatus,
};
use crate::ids::{ItemId, RequestId, SessionId, TurnId};
use crate::item::{Item, ItemDelta, TodoItem};
use crate::session::{GoalState, QueueState, SessionMeta};
use serde::{Deserialize, Serialize};

/// A sequenced event from a session's event log. `seq` is monotonic per session
/// starting at 1. Clients dedupe by `seq`; the flattened payload carries `type`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AgentEvent {
    pub seq: u64,
    pub session_id: SessionId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<TurnId>,
    pub timestamp: i64,
    #[serde(flatten)]
    pub payload: EventPayload,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeLevel {
    Info,
    Warn,
    Error,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub used_tokens: u64,
    pub context_window: u32,
    #[serde(default)]
    pub last_input_tokens: u64,
    #[serde(default)]
    pub last_output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub estimated: bool,
    #[serde(default)]
    pub cost_usd: f64,
}

impl ContextUsage {
    pub fn percent(&self) -> u8 {
        if self.context_window == 0 {
            return 0;
        }
        ((self.used_tokens as f64 / self.context_window as f64) * 100.0).clamp(0.0, 999.0) as u8
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum EventPayload {
    SessionUpdated {
        meta: SessionMeta,
    },
    TurnStarted {
        #[serde(default)]
        trigger: String,
    },
    TurnCompleted(TurnCompletedInfo),
    /// A steer was accepted (will be injected at the next step boundary).
    InputSteered {
        queue_id: String,
        text: String,
    },
    /// A steer was actually injected into the model context as a user message.
    InputInjected {
        item_id: ItemId,
    },
    QueueUpdated {
        queue: QueueState,
    },
    ItemStarted {
        item: Item,
    },
    ItemDelta {
        item_id: ItemId,
        delta: ItemDelta,
    },
    ItemProgress {
        item_id: ItemId,
        message: String,
    },
    ItemCompleted {
        item: Item,
    },
    ApprovalRequested {
        request: ApprovalRequest,
    },
    ApprovalResolved {
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        choice: Option<ApprovalChoice>,
        #[serde(default)]
        cancelled: bool,
    },
    QuestionRequested {
        request: QuestionRequest,
    },
    QuestionResolved {
        request_id: RequestId,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
        #[serde(default)]
        cancelled: bool,
    },
    ContextUsage {
        usage: ContextUsage,
    },
    ModeChanged {
        mode: PermissionMode,
    },
    ModelChanged {
        provider: String,
        model: String,
    },
    EffortChanged {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        effort: Option<String>,
    },
    GoalUpdated {
        goal: GoalState,
    },
    TitleChanged {
        title: String,
    },
    PlanUpdated {
        todos: Vec<TodoItem>,
    },
    /// Transient notice for toasts; transcript-visible errors use Error items.
    Notice {
        level: NoticeLevel,
        message: String,
    },
    /// The requested `after_seq` fell out of the replay buffer; refetch snapshot.
    ResyncRequired {
        oldest_seq: u64,
    },
    TurnStatusHint {
        status: TurnStatus,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ids::SessionId;

    #[test]
    fn event_json_flattens_payload_type() {
        let ev = AgentEvent {
            seq: 7,
            session_id: SessionId::parse("sess_abc").unwrap(),
            turn_id: None,
            timestamp: 123,
            payload: EventPayload::Notice {
                level: NoticeLevel::Info,
                message: "hello".into(),
            },
        };
        let v = serde_json::to_value(&ev).unwrap();
        assert_eq!(v["seq"], 7);
        assert_eq!(v["type"], "notice");
        assert_eq!(v["level"], "info");
        assert_eq!(v["message"], "hello");
        let round: AgentEvent = serde_json::from_value(v).unwrap();
        assert_eq!(round, ev);
    }
}
