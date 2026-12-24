//! Append-only, SHA-256 hash-chained audit log.
//!
//! Stored at `<data_dir>/audit/audit.log` as JSON Lines. Every entry records
//! the previous hash and its own hash over the canonical serialized entry
//! (with `hash` cleared), so tampering with or removing entries in the middle
//! of the log is detectable with `ris audit verify`.
//!
//! Integrity scope: verification walks the existing chain. Truncating the tail
//! (removing the last N entries) leaves a shorter but internally valid chain;
//! detecting tail truncation requires an independent trusted checkpoint, which
//! this implementation does not maintain. Appends are serialized by an
//! in-process mutex plus a cross-process file lock, and the chain tail is read
//! on demand under that lock so multiple processes never reuse a sequence
//! number. Write, lock and serialization failures are reported explicitly
//! (logged and returned) and never advance the chain.

use crate::redact::redact_secrets;
use crate::store::sha256_hex;
use ris_wire::*;
use serde::{Deserialize, Serialize};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Read, Seek, SeekFrom, Write};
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

/// Handle to the append-only audit log shared by all sessions in a runtime.
pub struct AuditLog {
    path: PathBuf,
    lock: Mutex<()>,
}

fn lock_path(path: &Path) -> PathBuf {
    path.with_extension("lock")
}

#[cfg(unix)]
struct ProcessLock {
    file: fs::File,
}

#[cfg(unix)]
fn acquire_process_lock(path: &Path) -> Result<ProcessLock, String> {
    use std::os::fd::AsRawFd;
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create audit dir: {e}"))?;
    }
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(path)
        .map_err(|e| format!("open audit lock `{}`: {e}", path.display()))?;
    let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
    if rc != 0 {
        return Err(format!(
            "lock audit log `{}`: {}",
            path.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(ProcessLock { file })
}

#[cfg(unix)]
impl Drop for ProcessLock {
    fn drop(&mut self) {
        use std::os::fd::AsRawFd;
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

#[cfg(not(unix))]
struct ProcessLock {
    path: PathBuf,
}

#[cfg(not(unix))]
fn acquire_process_lock(path: &Path) -> Result<ProcessLock, String> {
    use std::time::{Duration, Instant};
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create audit dir: {e}"))?;
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        match OpenOptions::new().create_new(true).write(true).open(path) {
            Ok(_) => {
                return Ok(ProcessLock {
                    path: path.to_path_buf(),
                });
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                if Instant::now() >= deadline {
                    return Err(format!(
                        "timed out waiting for audit lock `{}`",
                        path.display()
                    ));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(format!("create audit lock `{}`: {e}", path.display())),
        }
    }
}

#[cfg(not(unix))]
impl Drop for ProcessLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Read the final non-empty JSONL record efficiently from the end of the file.
fn read_last_entry(path: &Path) -> Result<Option<AuditEntry>, String> {
    let mut file = match fs::File::open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("open audit log `{}`: {e}", path.display())),
    };
    let len = file
        .metadata()
        .map_err(|e| format!("stat audit log `{}`: {e}", path.display()))?
        .len();
    if len == 0 {
        return Ok(None);
    }
    const CHUNK: u64 = 8192;
    const MAX_TAIL: usize = 1_048_576;
    let mut pos = len;
    let mut buf: Vec<u8> = Vec::new();
    loop {
        let read_size = CHUNK.min(pos);
        pos -= read_size;
        file.seek(SeekFrom::Start(pos))
            .map_err(|e| format!("seek audit log: {e}"))?;
        let mut chunk = vec![0u8; read_size as usize];
        file.read_exact(&mut chunk)
            .map_err(|e| format!("read audit log: {e}"))?;
        chunk.extend_from_slice(&buf);
        buf = chunk;
        let Some(end) = buf.iter().rposition(|b| !b.is_ascii_whitespace()) else {
            if pos == 0 {
                return Ok(None);
            }
            continue;
        };
        let line_start = buf[..=end].iter().rposition(|b| *b == b'\n').map(|i| i + 1);
        let complete = line_start.is_some() || pos == 0;
        if complete {
            let start = line_start.unwrap_or(0);
            let line = std::str::from_utf8(&buf[start..=end])
                .map_err(|e| format!("audit log tail is not UTF-8: {e}"))?;
            let entry: AuditEntry = serde_json::from_str(line)
                .map_err(|e| format!("audit log tail is corrupt: {e}"))?;
            if entry.hash != compute_hash(&entry) {
                return Err(format!(
                    "audit log tail entry {} has an invalid hash",
                    entry.seq
                ));
            }
            return Ok(Some(entry));
        }
        if buf.len() > MAX_TAIL {
            return Err("audit log tail record exceeds 1 MiB".into());
        }
    }
}

impl AuditLog {
    /// Open (or initialize) the audit log under `data_dir`.
    pub fn open(data_dir: &Path) -> Arc<Self> {
        let path = audit_path(data_dir);
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        Arc::new(Self {
            path,
            lock: Mutex::new(()),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    #[allow(clippy::too_many_arguments)] // audit schema fields are explicit positional columns
    fn append(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        action: &str,
        tool: Option<&str>,
        status: Option<&str>,
        detail: Option<&str>,
    ) -> Result<(), String> {
        let _in_process = self.lock.lock().unwrap();
        let _process_lock = acquire_process_lock(&lock_path(&self.path))?;
        let (next_seq, last_hash) = match read_last_entry(&self.path)? {
            Some(last) => (last.seq + 1, last.hash),
            None => (1, AUDIT_GENESIS.to_string()),
        };
        let mut entry = AuditEntry {
            seq: next_seq,
            timestamp: now_ms(),
            session_id: session_id.to_string(),
            turn_id: turn_id.map(str::to_string),
            action: action.to_string(),
            tool: tool.map(str::to_string),
            status: status.map(str::to_string),
            detail: detail.map(|d| redact_secrets(&truncate_chars(d, 500))),
            prev_hash: last_hash,
            hash: String::new(),
        };
        entry.hash = compute_hash(&entry);
        let line =
            serde_json::to_string(&entry).map_err(|e| format!("serialize audit entry: {e}"))?;
        if let Some(parent) = self.path.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("create audit dir: {e}"))?;
        }
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|e| format!("open audit log `{}`: {e}", self.path.display()))?;
        writeln!(file, "{line}").map_err(|e| format!("write audit entry: {e}"))?;
        file.flush().map_err(|e| format!("flush audit log: {e}"))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // mirrors append columns
    fn write(
        &self,
        session_id: &str,
        turn_id: Option<&str>,
        action: &str,
        tool: Option<&str>,
        status: Option<&str>,
        detail: Option<&str>,
    ) {
        if let Err(e) = self.append(session_id, turn_id, action, tool, status, detail) {
            tracing::error!(path = %self.path.display(), "failed to append audit entry: {e}");
        }
    }

    /// Record a redacted projection of a runtime event.
    pub fn record_event(
        &self,
        session_id: &SessionId,
        turn_id: Option<&TurnId>,
        payload: &EventPayload,
    ) {
        let sid = session_id.as_str();
        let tid = turn_id.map(|t| t.0.as_str());
        match payload {
            EventPayload::TurnStarted { .. } => {
                self.write(sid, tid, "turn_started", None, None, None);
            }
            EventPayload::TurnCompleted(info) => {
                let status = format!("{:?}", info.status).to_lowercase();
                let timing = format!(
                    "duration_ms={} model_ms={} tool_ms={} ttft_ms={} ttftool_ms={} ttfur_ms={} approval_wait_ms={} rounds={} tool_calls={} cache_hit={}",
                    info.duration_ms,
                    info.model_ms,
                    info.tool_ms,
                    info.time_to_first_token_ms,
                    info.time_to_first_tool_ms,
                    info.time_to_first_useful_result_ms,
                    info.approval_wait_ms,
                    info.model_rounds,
                    info.tool_calls,
                    info.cache_hit_tokens,
                );
                let detail = match info.error.as_deref() {
                    Some(err) => format!("{timing}; error={err}"),
                    None => timing,
                };
                self.write(
                    sid,
                    tid,
                    "turn_completed",
                    None,
                    Some(&status),
                    Some(&detail),
                );
            }
            EventPayload::ItemStarted { item } => {
                if let ItemKind::ToolCall { name, .. } = &item.kind {
                    self.write(sid, tid, "tool_call_started", Some(name), None, None);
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
                    self.write(
                        sid,
                        tid,
                        "tool_call",
                        Some(name),
                        Some(&status),
                        detail.as_deref(),
                    );
                }
                ItemKind::Error { message } => {
                    self.write(sid, tid, "error", None, Some("failed"), Some(message));
                }
                ItemKind::Compaction {
                    tokens_before,
                    tokens_after,
                    ..
                } => {
                    let detail = format!("{tokens_before} -> {tokens_after} tokens");
                    self.write(sid, tid, "compaction", None, None, Some(&detail));
                }
                _ => {}
            },
            EventPayload::ApprovalRequested { request } => {
                self.write(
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
                self.write(
                    sid,
                    tid,
                    "approval_resolved",
                    None,
                    Some(&status),
                    Some(&request_id.0),
                );
            }
            EventPayload::QuestionRequested { request } => {
                self.write(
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
                self.write(
                    sid,
                    tid,
                    "question_resolved",
                    None,
                    Some(status),
                    Some(&request_id.0),
                );
            }
            EventPayload::ModeChanged { mode } => {
                self.write(sid, tid, "mode_changed", None, None, Some(mode.as_str()));
            }
            EventPayload::ModelChanged { provider, model } => {
                let detail = format!("{provider}/{model}");
                self.write(sid, tid, "model_changed", None, None, Some(&detail));
            }
            EventPayload::EffortChanged { effort } => {
                self.write(
                    sid,
                    tid,
                    "effort_changed",
                    None,
                    None,
                    effort.as_deref().or(Some("default")),
                );
            }
            EventPayload::GoalUpdated { goal } => {
                let detail = format!(
                    "{} cycle {}/{}",
                    goal.status.as_str(),
                    goal.cycle,
                    goal.max_cycles
                );
                self.write(sid, tid, "goal_updated", None, None, Some(&detail));
            }
            EventPayload::PlanUpdated { todos } => {
                let detail = format!("{} todos", todos.len());
                self.write(sid, tid, "plan_updated", None, None, Some(&detail));
            }
            EventPayload::TitleChanged { title } => {
                self.write(sid, tid, "title_changed", None, None, Some(title));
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
        log.append("s1", Some("t1"), "turn_started", None, None, None)
            .unwrap();
        log.append(
            "s1",
            Some("t1"),
            "tool_call",
            Some("shell"),
            Some("completed"),
            Some("echo api_key = sk-eval-CANARY-1234abcd"),
        )
        .unwrap();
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
        let sid = SessionId::parse("sess_audit").unwrap();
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
                images: vec![],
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

    #[test]
    fn concurrent_appends_share_one_sequence_and_chain() {
        let dir = tempfile::tempdir().unwrap();
        let path = audit_path(dir.path());
        let mut threads = Vec::new();
        for t in 0..4 {
            let path = path.clone();
            threads.push(std::thread::spawn(move || {
                // Separate AuditLog instances simulate separate processes
                // racing on the same file; the file lock serializes them.
                let log = AuditLog {
                    path,
                    lock: Mutex::new(()),
                };
                for i in 0..25 {
                    log.append(
                        "s1",
                        Some(&format!("t{t}")),
                        "tool_call",
                        Some("shell"),
                        Some("completed"),
                        Some(&format!("worker {t} item {i}")),
                    )
                    .unwrap();
                }
            }));
        }
        for th in threads {
            th.join().unwrap();
        }
        let entries = read_entries(&path).unwrap();
        assert_eq!(entries.len(), 100);
        let v = verify_file(&path).unwrap();
        assert_eq!(v.entries, 100);
    }

    #[test]
    fn tail_truncation_is_documented_limitation_and_write_failure_is_explicit() {
        let dir = tempfile::tempdir().unwrap();
        let log = AuditLog::open(dir.path());
        for i in 0..3 {
            log.append("s1", None, "turn_started", None, None, Some(&i.to_string()))
                .unwrap();
        }
        let path = log.path().to_path_buf();
        assert_eq!(verify_file(&path).unwrap().entries, 3);
        let lines: Vec<String> = fs::read_to_string(&path)
            .unwrap()
            .lines()
            .map(str::to_string)
            .collect();
        // Remove the tail: verification passes (documented limitation).
        fs::write(&path, format!("{}\n", lines[..2].join("\n"))).unwrap();
        assert_eq!(verify_file(&path).unwrap().entries, 2);
        // Middle tampering is detected.
        let mut entries = read_entries(&path).unwrap();
        entries[0].action = "tampered".into();
        let text = entries
            .iter()
            .map(|e| serde_json::to_string(e).unwrap())
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, format!("{text}\n")).unwrap();
        assert!(verify_file(&path).is_err());

        // Write failure is returned explicitly. Make the audit dir read-only.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir = tempfile::tempdir().unwrap();
            let audit_dir = dir.path().join("audit");
            fs::create_dir_all(&audit_dir).unwrap();
            let log2 = AuditLog::open(dir.path());
            fs::set_permissions(&audit_dir, fs::Permissions::from_mode(0o500)).unwrap();
            let res = log2.append("s1", None, "turn_started", None, None, None);
            fs::set_permissions(&audit_dir, fs::Permissions::from_mode(0o755)).unwrap();
            assert!(res.is_err(), "write failure must not be silent");
        }
    }
}
