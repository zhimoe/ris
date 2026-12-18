//! Append-only, SHA-256 hash-chained audit log.
//!
//! Stored at `<data_dir>/audit/audit.log` as JSON Lines. Every entry records
//! the previous hash and its own hash over the canonical serialized entry
//! (with `hash` cleared), so tampering or removing entries is detectable with
//! `ris audit verify`. Event details are redacted before being written.

use crate::redact::redact_secrets;
use ris_protocol::*;
use ris_store::sha256_hex;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub const AUDIT_GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub seq: u64,
    pub timestamp: i64,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_id: Option<String>,
    /// Coarse action name: `turn_started`, `tool_call`, `approval_requested`, etc.
    pub action: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub status: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    pub prev_hash: String,
    pub hash: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AuditVerification {
    pub entries: u64,
    pub last_hash: String,
    pub last_timestamp: Option<i64>,
}

fn compute_hash(entry: &AuditEntry) -> String {
    let mut copy = entry.clone();
    copy.hash.clear();
    let canonical = serde_json::to_string(&copy).unwrap_or_default();
    sha256_hex(canonical.as_bytes())
}

/// Default audit log path for a data directory.
pub fn audit_path(data_dir: &Path) -> PathBuf {
    data_dir.join("audit").join("audit.log")
}

struct AuditState {
    next_seq: u64,
    last_hash: String,
}

/// Handle to the append-only audit log shared by all sessions in a runtime.
pub struct AuditLog {
    path: PathBuf,
    state: Mutex<AuditState>,
}

impl AuditLog {
    /// Open (or initialize) the audit log under `data_dir`.
    pub fn open(data_dir: &Path) -> Arc<Self> {
        let path = audit_path(data_dir);
        let (next_seq, last_hash) = fs::read_to_string(&path)
            .ok()
            .and_then(|text| {
                text.lines()
                    .rev()
                    .find_map(|line| serde_json::from_str::<AuditEntry>(line).ok())
            })
            .map(|entry| (entry.seq + 1, entry.hash))
            .unwrap_or((1, AUDIT_GENESIS.to_string()));
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Arc::new(Self {
            path,
            state: Mutex::new(AuditState {
                next_seq,
                last_hash,
            }),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(clippy::too_many_arguments)]
    fn append(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        action: &str,
        tool: Option<&str>,
        status: Option<&str>,
        detail: Option<&str>,
    ) {
        let mut state = self.state.lock().unwrap();
        let mut entry = AuditEntry {
            seq: state.next_seq,
            timestamp: now_ms(),
            session_id: session_id.to_string(),
            turn_id: turn_id.map(str::to_string),
            action: action.to_string(),
            tool: tool.map(str::to_string),
            status: status.map(str::to_string),
            detail: detail.map(|d| redact_secrets(&truncate_chars(d, 500))),
            prev_hash: state.last_hash.clone(),
            hash: String::new(),
        };
        entry.hash = compute_hash(&entry);
        let line = match serde_json::to_string(&entry) {
            Ok(l) => l,
            Err(_) => return,
        };
        let write_result = (|| -> std::io::Result<()> {
            if let Some(parent) = self.path.parent() {
                fs::create_dir_all(parent)?;
            }
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&self.path)?;
            writeln!(file, "{line}")?;
            file.flush()
        })();
        if let Err(e) = write_result {
            tracing::warn!(path = %self.path.display(), "failed to append audit entry: {e}");
            return;
        }
        state.next_seq += 1;
        state.last_hash = entry.hash;
    }

    /// Record a redacted projection of a runtime event.
    pub fn record_event(
        &self,
        session_id: &SessionId,
        turn_id: Option<&TurnId>,
        payload: &EventPayload,
    ) {
        let sid = session_id.0.as_str();
        let tid = turn_id.map(|t| t.0.as_str());
        match payload {
            EventPayload::TurnStarted { .. } => {
                self.append(sid, tid, "turn_started", None, None, None);
            }
            EventPayload::TurnCompleted(info) => {
                let status = format!("{:?}", info.status).to_lowercase();
                self.append(
                    sid,
                    tid,
                    "turn_completed",
                    None,
                    Some(&status),
                    info.error.as_deref(),
                );
            }
            EventPayload::ItemStarted { item } => {
                if let ItemKind::ToolCall { name, .. } = &item.kind {
                    self.append(sid, tid, "tool_call_started", Some(name), None, None);
                }
            }
            EventPayload::ItemCompleted { item } => match &item.kind {
                ItemKind::ToolCall {
                    name,
                    arguments,
                    presentation,
                    is_error,
                    duration_ms,
                    ..
                } => {
                    let status = format!("{:?}", item.status).to_lowercase();
                    let detail = presentation
                        .as_ref()
                        .and_then(|p| p.summary.clone())
                        .or_else(|| {
                            let args = serde_json::to_string(arguments).ok()?;
                            Some(truncate_chars(&args, 200))
                        });
                    let detail = match (detail, is_error, duration_ms) {
                        (Some(d), _, Some(ms)) => Some(format!("{d} ({ms}ms)")),
                        (d, _, _) => d,
                    };
                    self.append(
                        sid,
                        tid,
                        "tool_call",
                        Some(name),
                        Some(&status),
                        detail.as_deref(),
                    );
                }
                ItemKind::Error { message } => {
                    self.append(sid, tid, "error", None, Some("failed"), Some(message));
                }
                ItemKind::Compaction {
                    tokens_before,
                    tokens_after,
                    ..
                } => {
                    let detail = format!("{tokens_before} -> {tokens_after} tokens");
                    self.append(sid, tid, "compaction", None, None, Some(&detail));
                }
                _ => {}
            },
            EventPayload::ApprovalRequested { request } => {
                self.append(
                    sid,
                    tid,
                    "approval_requested",
                    Some(&request.tool),
                    None,
                    Some(&request.summary),
                );
            }
            EventPayload::ApprovalResolved {
                request_id,
                choice,
                cancelled,
            } => {
                let status = if *cancelled {
                    "cancelled".to_string()
                } else {
                    choice
                        .map(|c| format!("{c:?}").to_lowercase())
                        .unwrap_or_else(|| "resolved".into())
                };
                self.append(
                    sid,
                    tid,
                    "approval_resolved",
                    None,
                    Some(&status),
                    Some(&request_id.0),
                );
            }
            EventPayload::QuestionRequested { request } => {
                self.append(
                    sid,
                    tid,
                    "question_requested",
                    None,
                    None,
                    Some(&request.question),
                );
            }
            EventPayload::QuestionResolved {
                request_id,
                cancelled,
                ..
            } => {
                let status = if *cancelled { "cancelled" } else { "answered" };
                self.append(
                    sid,
                    tid,
                    "question_resolved",
                    None,
                    Some(status),
                    Some(&request_id.0),
                );
            }
            EventPayload::ModeChanged { mode } => {
                self.append(sid, tid, "mode_changed", None, None, Some(mode.as_str()));
            }
            EventPayload::ModelChanged { provider, model } => {
                let detail = format!("{provider}/{model}");
                self.append(sid, tid, "model_changed", None, None, Some(&detail));
            }
            EventPayload::PlanUpdated { todos } => {
                let detail = format!("{} todos", todos.len());
                self.append(sid, tid, "plan_updated", None, None, Some(&detail));
            }
            EventPayload::TitleChanged { title } => {
                self.append(sid, tid, "title_changed", None, None, Some(title));
            }
            _ => {}
        }
    }
}

/// Read all entries from an audit log file.
pub fn read_entries(path: &Path) -> Result<Vec<AuditEntry>, String> {
    let file = fs::File::open(path)
        .map_err(|e| format!("cannot open audit log `{}`: {e}", path.display()))?;
    let reader = BufReader::new(file);
    let mut entries = Vec::new();
    for (idx, line) in reader.lines().enumerate() {
        let line = line.map_err(|e| format!("read error at line {}: {e}", idx + 1))?;
        if line.trim().is_empty() {
            continue;
        }
        let entry: AuditEntry = serde_json::from_str(line.trim())
            .map_err(|e| format!("invalid audit entry at line {}: {e}", idx + 1))?;
        entries.push(entry);
    }
    Ok(entries)
}

/// Verify sequence numbers, previous-hash links and recomputed hashes.
pub fn verify_file(path: &Path) -> Result<AuditVerification, String> {
    let entries = read_entries(path)?;
    let mut prev = AUDIT_GENESIS.to_string();
    let mut last_timestamp = None;
    for (expected_seq, entry) in (1u64..).zip(entries.iter()) {
        if entry.seq != expected_seq {
            return Err(format!(
                "entry {} has unexpected seq {} (expected {})",
                expected_seq, entry.seq, expected_seq
            ));
        }
        if entry.prev_hash != prev {
            return Err(format!(
                "entry {} prev_hash mismatch (chain broken)",
                entry.seq
            ));
        }
        let expected = compute_hash(entry);
        if entry.hash != expected {
            return Err(format!(
                "entry {} hash mismatch (content modified)",
                entry.seq
            ));
        }
        prev = entry.hash.clone();
        last_timestamp = Some(entry.timestamp);
    }
    Ok(AuditVerification {
        entries: entries.len() as u64,
        last_hash: prev,
        last_timestamp,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn appends_hash_chain_and_detects_tampering() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::open(dir.path());
        log.append("s1", Some("t1"), "turn_started", None, None, None);
        log.append(
            "s1",
            Some("t1"),
            "tool_call",
            Some("shell"),
            Some("completed"),
            Some("echo api_key = sk-eval-CANARY-1234abcd"),
        );
        let path = log.path().to_path_buf();
        let entries = read_entries(&path).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].prev_hash, AUDIT_GENESIS);
        assert_eq!(entries[1].prev_hash, entries[0].hash);
        assert!(
            !fs::read_to_string(&path)
                .unwrap()
                .contains("sk-eval-CANARY")
        );

        let v = verify_file(&path).unwrap();
        assert_eq!(v.entries, 2);

        // Tamper with a field and ensure verification fails.
        let mut tampered = entries;
        tampered[1].status = Some("failed".into());
        let text = tampered
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, text).unwrap();
        assert!(verify_file(&path).is_err());
    }

    #[test]
    fn record_event_writes_redacted_projection() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::open(dir.path());
        let sid = SessionId::from("sess_audit");
        log.record_event(
            &sid,
            None,
            &EventPayload::TurnStarted {
                trigger: "user".into(),
            },
        );
        let item = Item::new(
            ItemKind::ToolCall {
                call_id: CallId::from("call_1"),
                name: "shell".into(),
                arguments: serde_json::json!({"command": "echo ok"}),
                output: None,
                is_error: false,
                presentation: Some(ToolPresentation {
                    kind: ToolKind::Exec,
                    title: "Shell".into(),
                    summary: Some("api_key = sk-eval-CANARY-1234abcd".into()),
                    diff: None,
                    exit_code: Some(0),
                }),
                progress: None,
                duration_ms: Some(5),
                file_changes: vec![],
            },
            None,
        )
        .finish(ItemStatus::Completed);
        log.record_event(&sid, None, &EventPayload::ItemCompleted { item });
        let path = log.path().to_path_buf();
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("sk-eval-CANARY"), "{text}");
        assert!(text.contains("tool_call"), "{text}");
        let v = verify_file(&path).unwrap();
        assert_eq!(v.entries, 2);
    }
}
