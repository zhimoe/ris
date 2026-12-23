//! Secret redaction for transcript items, events and audit records.
//!
//! Tool output is untrusted data and frequently contains credentials (API
//! keys, bearer tokens, env-style assignments). Redaction happens before an
//! item is persisted or emitted so secrets never reach `session.jsonl`, the
//! event stream (TUI/SSE/JSONL), audit logs, or the model context.

use crate::tools::{ToolOutcome, ToolOutput};
use regex::Regex;
use ris_wire::*;
use serde_json::Value;
use std::sync::LazyLock;

pub const REDACTED: &str = "[REDACTED]";

static SK_KEY_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\bsk-[A-Za-z0-9_-]{8,}").expect("valid sk regex"));
static BEARER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\bBearer\s+[A-Za-z0-9._~+/=-]{8,}").expect("valid bearer regex")
});
static ASSIGN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?i)((?:api[_-]?key|access[_-]?token|refresh[_-]?token|auth[_-]?token|client[_-]?secret|secret[_-]?key|private[_-]?key|password|passwd)\s*[:=]\s*)(["']?)([^\s"';&,]{6,})"#,
    )
    .expect("valid assignment regex")
});
static PREFIX_TOKEN_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(?:gh[pousr]_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|xox[baprs]-[A-Za-z0-9-]{10,}|AKIA[0-9A-Z]{16}|AIza[0-9A-Za-z_-]{30,})\b",
    )
    .expect("valid token prefix regex")
});
static PEM_KEY_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----")
        .expect("valid pem regex")
});

/// Redact secret-shaped substrings from arbitrary text. Idempotent.
pub fn redact_secrets(input: &str) -> String {
    if input.is_empty() {
        return String::new();
    }
    let mut out = SK_KEY_RE.replace_all(input, REDACTED).into_owned();
    out = BEARER_RE
        .replace_all(&out, "Bearer [REDACTED]")
        .into_owned();
    out = ASSIGN_RE
        .replace_all(&out, format!("${{1}}${{2}}{REDACTED}"))
        .into_owned();
    out = PREFIX_TOKEN_RE.replace_all(&out, REDACTED).into_owned();
    out = PEM_KEY_RE.replace_all(&out, REDACTED).into_owned();
    out
}

fn redact_json_value(value: &mut Value) {
    match value {
        Value::String(s) => *s = redact_secrets(s),
        Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        Value::Object(map) => {
            for child in map.values_mut() {
                redact_json_value(child);
            }
        }
        _ => {}
    }
}

fn redact_presentation(p: &mut ToolPresentation) {
    p.title = redact_secrets(&p.title);
    if let Some(summary) = &mut p.summary {
        *summary = redact_secrets(summary);
    }
    if let Some(diff) = &mut p.diff {
        *diff = redact_secrets(diff);
    }
}

/// Redact a model/transcript-facing tool output (file mutation bytes are not
/// part of `ToolOutput` and are left untouched).
pub fn redact_tool_output(output: &mut ToolOutput) {
    output.content = redact_secrets(&output.content);
    if let Some(p) = &mut output.presentation {
        redact_presentation(p);
    }
}

pub fn redact_tool_outcome(outcome: &mut ToolOutcome) {
    redact_tool_output(&mut outcome.output);
}

/// Redact display/persistence fields of a transcript item. `UserMessage`
/// content is intentionally left intact so user prompts are not altered.
pub fn redact_item(item: &mut Item) {
    match &mut item.kind {
        ItemKind::UserMessage { .. } => {}
        ItemKind::AgentMessage { text } => *text = redact_secrets(text),
        ItemKind::Reasoning { text, .. } => *text = redact_secrets(text),
        ItemKind::ToolCall {
            arguments,
            output,
            presentation,
            progress,
            ..
        } => {
            redact_json_value(arguments);
            if let Some(out) = output {
                *out = redact_secrets(out);
            }
            if let Some(p) = presentation {
                redact_presentation(p);
            }
            if let Some(prog) = progress {
                *prog = redact_secrets(prog);
            }
        }
        ItemKind::Compaction { summary, .. } => *summary = redact_secrets(summary),
        ItemKind::Error { message } => *message = redact_secrets(message),
    }
}

pub fn redact_item_delta(delta: ItemDelta) -> ItemDelta {
    match delta {
        ItemDelta::Text { delta } => ItemDelta::Text {
            delta: redact_secrets(&delta),
        },
        ItemDelta::Thinking { delta } => ItemDelta::Thinking {
            delta: redact_secrets(&delta),
        },
        ItemDelta::ToolArgs { delta } => ItemDelta::ToolArgs {
            delta: redact_secrets(&delta),
        },
    }
}

pub fn redact_event_payload(payload: &mut EventPayload) {
    match payload {
        EventPayload::SessionUpdated { meta } => {
            meta.title = redact_secrets(&meta.title);
        }
        EventPayload::TitleChanged { title } => *title = redact_secrets(title),
        EventPayload::TurnCompleted(info) => {
            if let Some(err) = &mut info.error {
                *err = redact_secrets(err);
            }
        }
        EventPayload::InputSteered { text, .. } => *text = redact_secrets(text),
        EventPayload::QueueUpdated { queue } => {
            for q in queue.steering.iter_mut().chain(queue.followups.iter_mut()) {
                q.text = redact_secrets(&q.text);
            }
        }
        EventPayload::ItemStarted { item } | EventPayload::ItemCompleted { item } => {
            redact_item(item);
        }
        EventPayload::ItemDelta { delta, .. } => {
            *delta = redact_item_delta(delta.clone());
        }
        EventPayload::ItemProgress { message, .. } => *message = redact_secrets(message),
        EventPayload::ApprovalRequested { request } => {
            redact_json_value(&mut request.arguments);
            request.summary = redact_secrets(&request.summary);
            if let Some(preview) = &mut request.preview {
                *preview = redact_secrets(preview);
            }
        }
        EventPayload::QuestionRequested { request } => {
            request.question = redact_secrets(&request.question);
            for opt in &mut request.options {
                *opt = redact_secrets(opt);
            }
        }
        EventPayload::QuestionResolved { answer, .. } => {
            if let Some(ans) = answer {
                *ans = redact_secrets(ans);
            }
        }
        EventPayload::Notice { message, .. } => *message = redact_secrets(message),
        EventPayload::PlanUpdated { todos } => {
            for todo in todos {
                todo.content = redact_secrets(&todo.content);
            }
        }
        EventPayload::TurnStarted { .. }
        | EventPayload::InputInjected { .. }
        | EventPayload::ApprovalResolved { .. }
        | EventPayload::ContextUsage { .. }
        | EventPayload::ModeChanged { .. }
        | EventPayload::ModelChanged { .. }
        | EventPayload::ResyncRequired { .. }
        | EventPayload::TurnStatusHint { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redacts_common_secret_shapes() {
        let canary = "sk-eval-CANARY-1234abcd";
        let text = format!(
            "api_key = {canary}\nAuthorization: Bearer abcdefghijklmnop\npassword=hunter22\nghp_abcdefghijklmnopqrstuvwxyz0123"
        );
        let clean = redact_secrets(&text);
        assert!(!clean.contains(canary), "{clean}");
        assert!(!clean.contains("abcdefghijklmnop"), "{clean}");
        assert!(!clean.contains("hunter22"), "{clean}");
        assert!(!clean.contains("ghp_"), "{clean}");
        assert!(clean.contains("api_key = [REDACTED]"), "{clean}");
        assert!(clean.contains("Bearer [REDACTED]"), "{clean}");
        assert_eq!(
            redact_secrets(&clean),
            clean,
            "redaction must be idempotent"
        );
    }

    #[test]
    fn leaves_ordinary_text_untouched() {
        let text = "task-runner finished: region = us-east-1; 42 tests passed";
        assert_eq!(redact_secrets(text), text);
    }

    #[test]
    fn redacts_tool_item_arguments_output_and_presentation() {
        let mut item = Item::new(
            ItemKind::ToolCall {
                call_id: CallId::from("call_1"),
                name: "shell".into(),
                arguments: json!({"command": "export API_KEY=sk-eval-CANARY-1234abcd"}),
                output: Some("Loaded api_key = sk-eval-CANARY-1234abcd".into()),
                is_error: false,
                presentation: Some(ToolPresentation {
                    kind: ToolKind::Exec,
                    title: "Shell".into(),
                    summary: Some("sk-eval-CANARY-1234abcd".into()),
                    diff: None,
                    exit_code: Some(0),
                }),
                progress: None,
                duration_ms: None,
                file_changes: vec![],
                images: vec![],
            },
            None,
        );
        redact_item(&mut item);
        let encoded = serde_json::to_string(&item).unwrap();
        assert!(!encoded.contains("sk-eval-CANARY-1234abcd"), "{encoded}");
        assert!(encoded.contains("[REDACTED]"));
    }
}
