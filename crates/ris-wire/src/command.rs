use crate::content::InputImage;
use crate::ids::{CallId, RequestId, SessionId, TurnId};
use crate::model::Usage;
use crate::tool::PermissionProvenance;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The four approval modes. `Plan` is a hard read-only boundary, not merely a
/// default. `Default` (displayed as `auto`) allows workspace writes/shell/net
/// with prompts on destructive git and taint; `AcceptEdits` auto-allows edits
/// and prompts on shell/net/external; `Yolo` bypasses approvals except hard
/// blocks. Shift+Tab toggles `auto ↔ yolo`.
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
            PermissionMode::Default => "auto",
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

    /// Next mode when cycling with Shift+Tab (auto ↔ yolo).
    pub fn next(self) -> Self {
        match self {
            PermissionMode::Default => PermissionMode::Yolo,
            PermissionMode::Yolo => PermissionMode::Default,
            PermissionMode::Plan | PermissionMode::AcceptEdits => PermissionMode::Default,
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
    /// Idle → start; running → append to follow-up queue (runs only after Completed).
    StartOrQueue,
    /// Idle → start; running → append to durable FIFO queue (dispatched even after Cancel/Fail).
    Enqueue,
    /// Idle → start; busy → rejected.
    StartOrReject,
}

/// Built-in tool presets for assembling a runtime. Defaults to `Coding`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPreset {
    Minimal,
    #[default]
    Coding,
    Research,
    Office,
    Custom,
}

impl ToolPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            ToolPreset::Minimal => "minimal",
            ToolPreset::Coding => "coding",
            ToolPreset::Research => "research",
            ToolPreset::Office => "office",
            ToolPreset::Custom => "custom",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.to_ascii_lowercase().replace('-', "_").as_str() {
            "minimal" => Some(ToolPreset::Minimal),
            "coding" | "code" | "default" => Some(ToolPreset::Coding),
            "research" | "readonly" | "read_only" => Some(ToolPreset::Research),
            "office" | "web" => Some(ToolPreset::Office),
            "custom" | "none" => Some(ToolPreset::Custom),
            _ => None,
        }
    }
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
    /// Optional explicit idempotency key (also populated from `Idempotency-Key` header).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Optional JSON Schema that the assistant's final response must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    pub id: String,
    pub kind: String,
    pub models: Vec<crate::model::ModelInfo>,
}

impl ProviderModels {
    pub fn preferred_model(&self) -> Option<&str> {
        self.default_model
            .as_deref()
            .or_else(|| self.models.first().map(|m| m.id.as_str()))
    }
}

/// Explicitly configured IDs take precedence over these shorthand names.
pub fn provider_alias(raw: &str) -> &str {
    match raw {
        "google" | "google-gemini" | "google_gemini" => "gemini",
        "claude" => "anthropic",
        other => other,
    }
}

/// Only split the first slash, and only for a known provider. A model ID
/// may itself include slashes (e.g. OpenRouter).
pub fn split_model_ref(raw: &str, known: impl Fn(&str) -> bool) -> (Option<&str>, &str) {
    if let Some((id, model)) = raw.split_once('/') {
        if known(id) {
            return (Some(id), model);
        }
        let alias = provider_alias(id);
        if known(alias) {
            return (Some(alias), model);
        }
    }
    (None, raw)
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
    /// Time until the first streamed model token (text or reasoning).
    #[serde(default)]
    pub time_to_first_token_ms: u64,
    /// Time until the first tool call started.
    #[serde(default)]
    pub time_to_first_tool_ms: u64,
    /// Time until the first non-error tool result completed.
    #[serde(default)]
    pub time_to_first_useful_result_ms: u64,
    /// Cumulative time spent waiting on user approval prompts.
    #[serde(default)]
    pub approval_wait_ms: u64,
    /// Number of model inference rounds in this turn.
    #[serde(default)]
    pub model_rounds: u32,
    /// Number of tool calls executed in this turn.
    #[serde(default)]
    pub tool_calls: u32,
    /// Prompt tokens served from provider cache.
    #[serde(default)]
    pub cache_hit_tokens: u64,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnStatus {
    Completed,
    Cancelled,
    Failed,
    Interrupted,
    MaxSteps,
    BudgetExceeded,
}

impl TurnStatus {
    pub fn is_success(self) -> bool {
        matches!(self, TurnStatus::Completed)
    }
}

/// Persistent lifecycle state of a durable run.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    Running,
    Waiting,
    Completed,
    Failed,
    Cancelled,
    Interrupted,
}

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            RunStatus::Completed
                | RunStatus::Failed
                | RunStatus::Cancelled
                | RunStatus::Interrupted
        )
    }
}

/// Recorded intent to invoke a tool, persisted before execution so crash
/// recovery can detect uncertain external side effects.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolIntent {
    pub call_id: CallId,
    pub tool: String,
    pub args_digest: String,
    #[serde(default)]
    pub side_effecting: bool,
    pub started_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
}

/// Durable record of a submitted/running/finished turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunRecord {
    pub turn_id: TurnId,
    pub session_id: SessionId,
    pub status: RunStatus,
    pub trigger: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<InputImage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotency_key: Option<String>,
    /// Optional JSON Schema that this run's final response must satisfy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_turn_id: Option<TurnId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_owner: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lease_expires_at: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// True if a side-effecting tool was started before a crash and its result
    /// could not be confirmed; prevents blind automatic replay.
    #[serde(default)]
    pub side_effect_uncertain: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub pending_tool_intents: Vec<ToolIntent>,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<i64>,
}

/// Request payload to edit a queued input with optimistic concurrency control.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct QueueEditRequest {
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expected_revision: Option<u64>,
}

/// Request payload to explicitly retry a non-completed run.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RetryRunRequest {
    /// Must be true when retrying a run whose external side effects are uncertain.
    #[serde(default)]
    pub confirm_side_effects: bool,
}

/// Runtime operational metrics and diagnostics.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RuntimeDiagnostics {
    pub resident_actors: usize,
    pub max_resident_actors: usize,
    pub running_turns: usize,
    pub max_concurrent_runs: usize,
    pub total_persisted_sessions: usize,
    pub total_evictions: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RunsResponse {
    pub runs: Vec<RunRecord>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SetEffortRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RenameSessionRequest {
    pub title: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileChangeSummary {
    pub path: String,
    pub action: String,
    pub added: u32,
    pub removed: u32,
    #[serde(default)]
    pub edit_count: u32,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RewindPreviewFile {
    pub path: String,
    pub action: String,
    #[serde(default)]
    pub conflict: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct RewindPreviewResponse {
    pub target_entry_id: String,
    pub removed_items: usize,
    pub files: Vec<RewindPreviewFile>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub conflicts: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionUsageResponse {
    pub usage: Usage,
    pub cost_usd: f64,
    pub context_used_tokens: u64,
    pub context_window: u32,
}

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
