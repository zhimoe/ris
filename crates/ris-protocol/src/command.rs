use crate::content::InputImage;
use crate::ids::{CallId, RequestId, SessionId, TurnId};
use crate::model::Usage;
use crate::tool::PermissionProvenance;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The four approval modes. `Plan` is a hard read-only boundary, not merely a
/// default. The cycle order is Default → AcceptEdits → Plan → Yolo.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    Plan,
    #[default]
    Default,
    AcceptEdits,
    Yolo,
}

impl PermissionMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PermissionMode::Plan => "plan",
            PermissionMode::Default => "default",
            PermissionMode::AcceptEdits => "accept-edits",
            PermissionMode::Yolo => "yolo",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().replace('_', "-").as_str() {
            "plan" | "read-only" | "readonly" => Some(PermissionMode::Plan),
            "default" | "ask" | "auto" => Some(PermissionMode::Default),
            "accept-edits" | "acceptedits" | "edits" => Some(PermissionMode::AcceptEdits),
            "yolo" | "bypass" | "full" => Some(PermissionMode::Yolo),
            _ => None,
        }
    }

    /// Next mode when cycling with Shift+Tab.
    pub fn next(self) -> Self {
        match self {
            PermissionMode::Default => PermissionMode::AcceptEdits,
            PermissionMode::AcceptEdits => PermissionMode::Plan,
            PermissionMode::Plan => PermissionMode::Yolo,
            PermissionMode::Yolo => PermissionMode::Default,
        }
    }
}

/// The single place that decides whether busy input starts, steers, queues or
/// is rejected.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitMode {
    /// Idle → start; running → steer at the next step boundary.
    #[default]
    StartOrSteer,
    /// Idle → start; running → append to follow-up queue.
    StartOrQueue,
    /// Idle → start; busy → rejected.
    StartOrReject,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct SubmitRequest {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<InputImage>,
    #[serde(default)]
    pub mode: SubmitMode,
    /// Optional client-generated id for optimistic UI / idempotency.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubmitResult {
    Started,
    Steered,
    Queued,
    Rejected,
}

/// Result of submitting input to a session.
///
/// Serialized as a flat object with a `result` tag plus the fields that are
/// meaningful for that variant (`turn_id` for Started, `queue_id` for
/// Steered/Queued, `reason` for Rejected), preserving the wire format while
/// making illegal field combinations unrepresentable.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
pub enum SubmitOutcome {
    Started { turn_id: TurnId },
    Steered { queue_id: String },
    Queued { queue_id: String },
    Rejected { reason: String },
}

impl SubmitOutcome {
    pub fn started(turn_id: TurnId) -> Self {
        Self::Started { turn_id }
    }
    pub fn steered(queue_id: String) -> Self {
        Self::Steered { queue_id }
    }
    pub fn queued(queue_id: String) -> Self {
        Self::Queued { queue_id }
    }
    pub fn rejected(reason: impl Into<String>) -> Self {
        Self::Rejected {
            reason: reason.into(),
        }
    }

    pub fn result(&self) -> SubmitResult {
        match self {
            Self::Started { .. } => SubmitResult::Started,
            Self::Steered { .. } => SubmitResult::Steered,
            Self::Queued { .. } => SubmitResult::Queued,
            Self::Rejected { .. } => SubmitResult::Rejected,
        }
    }

    pub fn turn_id(&self) -> Option<&TurnId> {
        match self {
            Self::Started { turn_id } => Some(turn_id),
            _ => None,
        }
    }

    pub fn queue_id(&self) -> Option<&str> {
        match self {
            Self::Steered { queue_id } | Self::Queued { queue_id } => Some(queue_id),
            _ => None,
        }
    }

    pub fn reason(&self) -> Option<&str> {
        match self {
            Self::Rejected { reason } => Some(reason),
            _ => None,
        }
    }
}

/// Request creation payload shared by CLI, server and clients.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct CreateSessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mode: Option<PermissionMode>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalChoice {
    AllowOnce,
    AllowSession,
    Deny,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub request_id: RequestId,
    pub call_id: CallId,
    pub tool: String,
    pub arguments: Value,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
    pub provenance: PermissionProvenance,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionRequest {
    pub request_id: RequestId,
    pub question: String,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default = "default_true")]
    pub allow_free_text: bool,
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QuestionResponse {
    pub answer: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelsResponse {
    pub providers: Vec<ProviderModels>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ProviderModels {
    pub id: String,
    pub kind: String,
    pub models: Vec<crate::model::ModelInfo>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionListResponse {
    pub sessions: Vec<crate::session::SessionSummary>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnCompletedInfo {
    pub status: TurnStatus,
    #[serde(default)]
    pub usage: Usage,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Wall-clock duration of the turn.
    #[serde(default)]
    pub duration_ms: u64,
    /// Time spent waiting on model inference (including retries/backoff).
    #[serde(default)]
    pub model_ms: u64,
    /// Time spent executing tool batches.
    #[serde(default)]
    pub tool_ms: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
    MaxSteps,
    BudgetExceeded,
}

impl TurnStatus {
    pub fn is_success(self) -> bool {
        matches!(self, TurnStatus::Completed)
    }
}

pub type SessionIdAlias = SessionId;

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn submit_outcome_wire_format_is_strict_and_legacy_compatible() {
        let started = SubmitOutcome::started(TurnId::from("turn_abc"));
        let v = serde_json::to_value(&started).unwrap();
        assert_eq!(v, json!({"result": "started", "turn_id": "turn_abc"}));
        assert_eq!(serde_json::from_value::<SubmitOutcome>(v).unwrap(), started);

        let queued = SubmitOutcome::queued("q_1".into());
        assert_eq!(
            serde_json::to_value(&queued).unwrap(),
            json!({"result": "queued", "queue_id": "q_1"})
        );
        let steered = SubmitOutcome::steered("q_2".into());
        assert_eq!(
            serde_json::to_value(&steered).unwrap(),
            json!({"result": "steered", "queue_id": "q_2"})
        );
        let rejected = SubmitOutcome::rejected("busy");
        assert_eq!(
            serde_json::to_value(&rejected).unwrap(),
            json!({"result": "rejected", "reason": "busy"})
        );

        // Missing required tag payloads are rejected.
        assert!(serde_json::from_value::<SubmitOutcome>(json!({"result": "started"})).is_err());
        assert!(serde_json::from_value::<SubmitOutcome>(json!({"result": "queued"})).is_err());
        assert!(serde_json::from_value::<SubmitOutcome>(json!({"result": "rejected"})).is_err());
        // Conflicting/extra fields are rejected.
        assert!(
            serde_json::from_value::<SubmitOutcome>(
                json!({"result": "started", "turn_id": "turn_abc", "queue_id": "q_1"})
            )
            .is_err()
        );
        assert!(
            serde_json::from_value::<SubmitOutcome>(
                json!({"result": "rejected", "reason": "no", "turn_id": "turn_abc"})
            )
            .is_err()
        );
        // Unknown results are rejected.
        assert!(serde_json::from_value::<SubmitOutcome>(json!({"result": "weird"})).is_err());
    }
}
