use super::{
    LoadedSession, SessionEntry, SessionHeader, SessionRuntimeState, SessionStore, StoreError,
    reconcile_leaf, safe_component, sha256_hex, summarize, validate_entries,
};
use async_trait::async_trait;
use ris_wire::{
    AgentEvent, ArtifactCleanupReport, ArtifactRecord, SessionId, SessionMeta, SessionSummary,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// JSONL-backed session store. Blocking filesystem operations run on Tokio's
/// blocking thread pool (`spawn_blocking`), so async executors (event delivery,
/// SSE heartbeats, cancellation) are not stalled by disk I/O. Per-session
/// writes are serialized with an in-process lock inside the blocking task.
pub struct JsonlStore {
    root: PathBuf,
    locks: Mutex<HashMap<String, Arc<Mutex<()>>>>,
}

impl JsonlStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn lock_for(&self, id: &SessionId) -> Arc<Mutex<()>> {
        let mut map = self.locks.lock().unwrap();
        map.entry(id.as_str().to_string())
            .or_insert_with(|| Arc::new(Mutex::new(())))
            .clone()
    }
}

fn sessions_root(root: &Path) -> PathBuf {
    root.join("sessions")
}

/// Defense-in-depth validation of a session directory path under
/// `<root>/sessions/<id>`. Rejects path traversal, separators, and symlinks.
fn session_dir(root: &Path, id: &SessionId) -> Result<PathBuf, StoreError> {
    let raw = id.as_str();
    SessionId::parse(raw).map_err(|e| StoreError::InvalidSessionId(e.to_string()))?;
    let mut comps = Path::new(raw).components();
    match (comps.next(), comps.next()) {
        (Some(std::path::Component::Normal(_)), None) => {}
        _ => {
            return Err(StoreError::InvalidSessionId(format!(
                "`{raw}` is not a single normal path component"
            )));
        }
    }
    let sessions = sessions_root(root);
    if let Ok(meta) = fs::symlink_metadata(&sessions)
        && meta.file_type().is_symlink()
    {
        return Err(StoreError::InvalidSessionId(
            "sessions root must not be a symlink".into(),
        ));
    }
    Ok(sessions.join(raw))
}

/// Verify that an existing session directory is a real directory (not a
/// symlink) strictly inside the canonical `sessions/` root.
fn existing_session_dir(root: &Path, id: &SessionId) -> Result<PathBuf, StoreError> {
    let dir = session_dir(root, id)?;
    let meta = match fs::symlink_metadata(&dir) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Err(e) => return Err(StoreError::Io(e.to_string())),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(StoreError::InvalidSessionId(format!(
            "session path for `{id}` is not a regular directory"
        )));
    }
    let canon_root = sessions_root(root).canonicalize()?;
    let canon_dir = dir.canonicalize()?;
    if canon_dir.parent() != Some(canon_root.as_path()) {
        return Err(StoreError::InvalidSessionId(format!(
            "session path for `{id}` escapes sessions root"
        )));
    }
    Ok(canon_dir)
}

fn write_meta_atomic(dir: &Path, meta: &SessionMeta) -> Result<(), StoreError> {
    let tmp = dir.join(format!("meta.json.tmp-{}", uuid_like()));
    let data = serde_json::to_vec_pretty(meta)?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, dir.join("meta.json"))?;
    Ok(())
}

fn write_runtime_state_atomic(dir: &Path, state: &SessionRuntimeState) -> Result<(), StoreError> {
    let tmp = dir.join(format!("runtime.json.tmp-{}", uuid_like()));
    let data = serde_json::to_vec_pretty(state)?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, dir.join("runtime.json"))?;
    Ok(())
}

fn read_runtime_state(dir: &Path) -> Result<SessionRuntimeState, StoreError> {
    let p = dir.join("runtime.json");
    let data = match fs::read_to_string(&p) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok(SessionRuntimeState::default());
        }
        Err(e) => return Err(StoreError::Io(format!("read {}: {e}", p.display()))),
    };
    serde_json::from_str(&data)
        .map_err(|e| StoreError::Corrupt(format!("invalid runtime.json: {e}")))
}

fn append_events_sync(dir: &Path, events: &[AgentEvent]) -> Result<(), StoreError> {
    if events.is_empty() {
        return Ok(());
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("events.jsonl"))?;
    for ev in events {
        writeln!(f, "{}", serde_json::to_string(ev)?)?;
    }
    f.flush()?;
    Ok(())
}

fn read_artifacts_index(dir: &Path) -> Result<Vec<ArtifactRecord>, StoreError> {
    let p = dir.join("artifacts").join("index.json");
    let raw = match fs::read_to_string(&p) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StoreError::Io(format!("read {}: {e}", p.display()))),
    };
    serde_json::from_str(&raw)
        .map_err(|e| StoreError::Corrupt(format!("invalid artifacts/index.json: {e}")))
}

fn write_artifacts_index_atomic(dir: &Path, records: &[ArtifactRecord]) -> Result<(), StoreError> {
    let art_dir = dir.join("artifacts");
    fs::create_dir_all(&art_dir)?;
    let tmp = art_dir.join(format!("index.json.tmp-{}", uuid_like()));
    let data = serde_json::to_vec_pretty(records)?;
    fs::write(&tmp, data)?;
    fs::rename(&tmp, art_dir.join("index.json"))?;
    Ok(())
}

fn write_artifact_object(dir: &Path, sha256: &str, data: &[u8]) -> Result<(), StoreError> {
    let obj_dir = dir.join("artifacts").join("objects");
    fs::create_dir_all(&obj_dir)?;
    let target = obj_dir.join(safe_component(sha256));
    if target.is_file() {
        return Ok(());
    }
    let tmp = obj_dir.join(format!(".tmp-{}", uuid_like()));
    fs::write(&tmp, data)?;
    match fs::rename(&tmp, &target) {
        Ok(()) => Ok(()),
        Err(_) if target.is_file() => {
            let _ = fs::remove_file(&tmp);
            Ok(())
        }
        Err(e) => {
            let _ = fs::remove_file(&tmp);
            Err(e.into())
        }
    }
}

fn gc_artifact_objects(dir: &Path, records: &[ArtifactRecord]) -> (usize, u64) {
    let obj_dir = dir.join("artifacts").join("objects");
    let Ok(entries) = fs::read_dir(&obj_dir) else {
        return (0, 0);
    };
    let referenced: HashSet<String> = records.iter().map(|r| safe_component(&r.sha256)).collect();
    let mut removed = 0usize;
    let mut reclaimed = 0u64;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !referenced.contains(name) {
            let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
            if fs::remove_file(&path).is_ok() {
                removed += 1;
                reclaimed = reclaimed.saturating_add(size);
            }
        }
    }
    (removed, reclaimed)
}

fn read_events_file(
    dir: &Path,
    after_seq: u64,
    limit: usize,
) -> Result<Vec<AgentEvent>, StoreError> {
    let p = dir.join("events.jsonl");
    let file = match fs::File::open(&p) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(StoreError::Io(format!("read {}: {e}", p.display()))),
    };
    let mut reader = BufReader::new(file);
    let mut out = if limit > 0 {
        VecDeque::with_capacity(limit.min(4096))
    } else {
        VecDeque::new()
    };
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| StoreError::Io(format!("read {}: {e}", p.display())))?;
        if n == 0 {
            break;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        match serde_json::from_str::<AgentEvent>(trimmed) {
            Ok(ev) => {
                if ev.seq > after_seq {
                    if limit > 0 && out.len() == limit {
                        out.pop_front();
                    }
                    out.push_back(ev);
                }
            }
            Err(e) => {
                tracing::warn!("skipping malformed/truncated event log line: {e}");
            }
        }
    }
    Ok(out.into_iter().collect())
}

fn read_meta(dir: &Path) -> Result<Option<SessionMeta>, StoreError> {
    let p = dir.join("meta.json");
    let data = match fs::read_to_string(&p) {
        Ok(d) => d,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(StoreError::Io(format!("read {}: {e}", p.display()))),
    };
    serde_json::from_str(&data)
        .map(Some)
        .map_err(|e| StoreError::Corrupt(format!("invalid meta.json: {e}")))
}

/// Strictly parse `session.jsonl` without mutating anything on disk.
fn read_session_file(id: &SessionId, dir: &Path) -> Result<LoadedSession, StoreError> {
    let file = dir.join("session.jsonl");
    let raw = match fs::read_to_string(&file) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Err(e) => {
            return Err(StoreError::Io(format!("read {}: {e}", file.display())));
        }
    };
    let ends_with_newline = raw.is_empty() || raw.ends_with('\n');
    let mut lines: Vec<&str> = raw.split('\n').collect();
    if raw.ends_with('\n') {
        lines.pop();
    }
    let last_nonempty = lines.iter().rposition(|l| !l.trim().is_empty());
    let mut header: Option<SessionHeader> = None;
    let mut entries: Vec<SessionEntry> = Vec::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let is_last = Some(idx) == last_nonempty;
        if header.is_none() {
            match serde_json::from_str::<SessionHeader>(trimmed) {
                Ok(h) => {
                    if h.meta.id != *id {
                        return Err(StoreError::Corrupt(format!(
                            "header session id `{}` does not match `{id}`",
                            h.meta.id
                        )));
                    }
                    header = Some(h);
                    continue;
                }
                Err(e) => {
                    if is_last && !ends_with_newline {
                        return Err(StoreError::Truncated(format!(
                            "incomplete header at line {}: {e}",
                            idx + 1
                        )));
                    }
                    return Err(StoreError::Corrupt(format!(
                        "invalid session header at line {}: {e}",
                        idx + 1
                    )));
                }
            }
        }
        match serde_json::from_str::<SessionEntry>(trimmed) {
            Ok(e) => entries.push(e),
            Err(e) => {
                if is_last {
                    return Err(StoreError::Truncated(format!(
                        "incomplete trailing entry at line {}: {e}",
                        idx + 1
                    )));
                }
                return Err(StoreError::Corrupt(format!(
                    "invalid entry at line {}: {e}",
                    idx + 1
                )));
            }
        }
    }
    let Some(header) = header else {
        return Err(StoreError::Corrupt("missing session header".into()));
    };
    let mut meta = match read_meta(dir)? {
        Some(m) => {
            if m.id != *id {
                return Err(StoreError::Corrupt(format!(
                    "meta.json session id `{}` does not match `{id}`",
                    m.id
                )));
            }
            m
        }
        None => header.meta,
    };
    validate_entries(&entries)?;
    reconcile_leaf(&mut meta, &entries)?;
    Ok(LoadedSession { meta, entries })
}

fn blocking_join<T>(
    res: Result<Result<T, StoreError>, tokio::task::JoinError>,
) -> Result<T, StoreError> {
    match res {
        Ok(r) => r,
        Err(e) => Err(StoreError::Other(format!(
            "storage blocking task failed: {e}"
        ))),
    }
}

fn uuid_like() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    format!("{}-{}", std::process::id(), nanos)
}

#[async_trait]
impl SessionStore for JsonlStore {
    async fn create(&self, meta: SessionMeta) -> Result<(), StoreError> {
        let lock = self.lock_for(&meta.id);
        let root = self.root.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = session_dir(&root, &meta.id)?;
            if fs::symlink_metadata(&dir).is_ok() {
                return Err(StoreError::Other(format!(
                    "session {} already exists",
                    meta.id
                )));
            }
            fs::create_dir_all(dir.join("blobs"))?;
            fs::create_dir_all(dir.join("spill"))?;
            let header = SessionHeader::new(meta.clone());
            let mut f = fs::File::create(dir.join("session.jsonl"))?;
            writeln!(f, "{}", serde_json::to_string(&header)?)?;
            f.flush()?;
            write_meta_atomic(&dir, &meta)?;
            Ok(())
        })
        .await;
        blocking_join(res)
    }

    async fn load(&self, id: &SessionId) -> Result<LoadedSession, StoreError> {
        let root = self.root.clone();
        let id = id.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<LoadedSession, StoreError> {
            let dir = existing_session_dir(&root, &id)?;
            read_session_file(&id, &dir)
        })
        .await;
        blocking_join(res)
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let root = self.root.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<SessionSummary>, StoreError> {
            let sessions = sessions_root(&root);
            if let Ok(meta) = fs::symlink_metadata(&sessions)
                && meta.file_type().is_symlink()
            {
                return Err(StoreError::InvalidSessionId(
                    "sessions root must not be a symlink".into(),
                ));
            }
            if !sessions.is_dir() {
                return Ok(Vec::new());
            }
            let mut out = Vec::new();
            for entry in fs::read_dir(&sessions)? {
                let Ok(entry) = entry else { continue };
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() || !ft.is_dir() {
                    continue;
                }
                let dir = entry.path();
                let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let Ok(id) = SessionId::parse(name) else {
                    tracing::warn!(session = %name, "skipping directory with invalid session id");
                    continue;
                };
                match existing_session_dir(&root, &id).and_then(|_| read_session_file(&id, &dir)) {
                    Ok(loaded) => out.push(summarize(&loaded.meta, &loaded.entries)),
                    Err(e) => tracing::warn!(session = %name, "skipping unreadable session: {e}"),
                }
            }
            out.sort_by(|a, b| {
                b.updated_at
                    .cmp(&a.updated_at)
                    .then_with(|| a.id.as_str().cmp(b.id.as_str()))
            });
            Ok(out)
        })
        .await;
        blocking_join(res)
    }

    async fn append_entry(
        &self,
        id: &SessionId,
        entry: SessionEntry,
        meta: &SessionMeta,
    ) -> Result<(), StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let meta = meta.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            // Refuse to append onto a corrupt or truncated history.
            let existing = read_session_file(&id, &dir)?;
            if existing.entries.iter().any(|e| e.id == entry.id) {
                return Err(StoreError::Corrupt(format!(
                    "duplicate entry id `{}`",
                    entry.id.0
                )));
            }
            if let Some(parent) = &entry.parent_id
                && !existing.entries.iter().any(|e| &e.id == parent)
            {
                return Err(StoreError::Corrupt(format!(
                    "entry `{}` references missing parent `{}`",
                    entry.id.0, parent.0
                )));
            }
            let mut f = fs::OpenOptions::new()
                .append(true)
                .open(dir.join("session.jsonl"))?;
            writeln!(f, "{}", serde_json::to_string(&entry)?)?;
            f.flush()?;
            write_meta_atomic(&dir, &meta)?;
            Ok(())
        })
        .await;
        blocking_join(res)
    }

    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), StoreError> {
        let lock = self.lock_for(&meta.id);
        let root = self.root.clone();
        let meta = meta.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &meta.id)?;
            write_meta_atomic(&dir, &meta)
        })
        .await;
        blocking_join(res)
    }

    async fn delete(&self, id: &SessionId) -> Result<(), StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            // Verify target directory is actually a Ris session directory before
            // recursive removal.
            if !dir.join("session.jsonl").is_file() && !dir.join("meta.json").is_file() {
                return Err(StoreError::InvalidSessionId(format!(
                    "refusing to delete `{id}`: directory is not a valid session"
                )));
            }
            fs::remove_dir_all(&dir)?;
            Ok(())
        })
        .await;
        blocking_join(res)
    }

    async fn put_blob(&self, id: &SessionId, hash: &str, data: &[u8]) -> Result<(), StoreError> {
        let root = self.root.clone();
        let id = id.clone();
        let hash = hash.to_string();
        let data = data.to_vec();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let session_dir = existing_session_dir(&root, &id)?;
            let dir = session_dir.join("blobs");
            fs::create_dir_all(&dir)?;
            let path = dir.join(safe_component(&hash));
            if path.is_file() {
                return Ok(());
            }
            let tmp = dir.join(format!(".tmp-{}", uuid_like()));
            fs::write(&tmp, data)?;
            match fs::rename(&tmp, &path) {
                Ok(()) => Ok(()),
                Err(_) if path.is_file() => {
                    let _ = fs::remove_file(&tmp);
                    Ok(())
                }
                Err(e) => Err(e.into()),
            }
        })
        .await;
        blocking_join(res)
    }

    async fn get_blob(&self, id: &SessionId, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let root = self.root.clone();
        let id = id.clone();
        let hash = hash.to_string();
        let res = tokio::task::spawn_blocking(move || -> Result<Option<Vec<u8>>, StoreError> {
            let session_dir = existing_session_dir(&root, &id)?;
            let path = session_dir.join("blobs").join(safe_component(&hash));
            if !path.is_file() {
                return Ok(None);
            }
            Ok(Some(fs::read(path)?))
        })
        .await;
        blocking_join(res)
    }

    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, StoreError> {
        let root = self.root.clone();
        let id = id.clone();
        let name = name.to_string();
        let data = data.to_vec();
        let res = tokio::task::spawn_blocking(move || -> Result<PathBuf, StoreError> {
            let session_dir = existing_session_dir(&root, &id)?;
            let dir = session_dir.join("spill");
            fs::create_dir_all(&dir)?;
            let path = dir.join(safe_component(&name));
            fs::write(&path, data)?;
            Ok(path)
        })
        .await;
        blocking_join(res)
    }

    fn spill_dir(&self, id: &SessionId) -> Option<PathBuf> {
        session_dir(&self.root, id).ok().map(|d| d.join("spill"))
    }

    async fn load_runtime_state(&self, id: &SessionId) -> Result<SessionRuntimeState, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let res =
            tokio::task::spawn_blocking(move || -> Result<SessionRuntimeState, StoreError> {
                let _guard = lock.lock().unwrap();
                let dir = existing_session_dir(&root, &id)?;
                read_runtime_state(&dir)
            })
            .await;
        blocking_join(res)
    }

    async fn save_runtime_state(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
    ) -> Result<(), StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let state = state.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            write_runtime_state_atomic(&dir, &state)
        })
        .await;
        blocking_join(res)
    }

    async fn append_event(&self, id: &SessionId, event: &AgentEvent) -> Result<(), StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let event = event.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            append_events_sync(&dir, &[event])
        })
        .await;
        blocking_join(res)
    }

    async fn load_events(
        &self,
        id: &SessionId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<AgentEvent>, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let res = tokio::task::spawn_blocking(move || -> Result<Vec<AgentEvent>, StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            read_events_file(&dir, after_seq, limit)
        })
        .await;
        blocking_join(res)
    }

    async fn commit_submission(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
        events: &[AgentEvent],
    ) -> Result<(), StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let state = state.clone();
        let events = events.to_vec();
        let res = tokio::task::spawn_blocking(move || -> Result<(), StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            append_events_sync(&dir, &events)?;
            write_runtime_state_atomic(&dir, &state)?;
            Ok(())
        })
        .await;
        blocking_join(res)
    }

    async fn put_artifact(
        &self,
        id: &SessionId,
        record: ArtifactRecord,
        data: &[u8],
        quota_bytes: u64,
    ) -> Result<ArtifactRecord, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let data = data.to_vec();
        let res = tokio::task::spawn_blocking(move || -> Result<ArtifactRecord, StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            let mut records = read_artifacts_index(&dir)?;
            let used: u64 = records.iter().map(|r| r.size_bytes).sum();
            let next_used = used.saturating_add(record.size_bytes);
            if quota_bytes > 0 && next_used > quota_bytes {
                return Err(StoreError::QuotaExceeded(format!(
                    "artifact quota exceeded ({next_used} > {quota_bytes} bytes)"
                )));
            }
            // Write immutable snapshot FIRST, then commit metadata atomically.
            write_artifact_object(&dir, &record.sha256, &data)?;
            records.push(record.clone());
            write_artifacts_index_atomic(&dir, &records)?;
            Ok(record)
        })
        .await;
        blocking_join(res)
    }

    async fn list_artifacts(&self, id: &SessionId) -> Result<Vec<ArtifactRecord>, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let res =
            tokio::task::spawn_blocking(move || -> Result<Vec<ArtifactRecord>, StoreError> {
                let _guard = lock.lock().unwrap();
                let dir = existing_session_dir(&root, &id)?;
                read_artifacts_index(&dir)
            })
            .await;
        blocking_join(res)
    }

    async fn get_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Option<(ArtifactRecord, Vec<u8>)>, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let artifact_id = artifact_id.to_string();
        let res = tokio::task::spawn_blocking(
            move || -> Result<Option<(ArtifactRecord, Vec<u8>)>, StoreError> {
                let _guard = lock.lock().unwrap();
                let dir = existing_session_dir(&root, &id)?;
                let records = read_artifacts_index(&dir)?;
                let Some(rec) = records
                    .into_iter()
                    .find(|r| r.id == artifact_id && r.session_id == id)
                else {
                    return Ok(None);
                };
                let obj_path = dir
                    .join("artifacts")
                    .join("objects")
                    .join(safe_component(&rec.sha256));
                let bytes = fs::read(&obj_path)?;
                let actual = sha256_hex(&bytes);
                if actual != rec.sha256 {
                    return Err(StoreError::Corrupt(format!(
                        "artifact {} digest mismatch (expected {}, got {actual})",
                        rec.id, rec.sha256
                    )));
                }
                Ok(Some((rec, bytes)))
            },
        )
        .await;
        blocking_join(res)
    }

    async fn get_artifact_meta(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let artifact_id = artifact_id.to_string();
        let res =
            tokio::task::spawn_blocking(move || -> Result<Option<ArtifactRecord>, StoreError> {
                let _guard = lock.lock().unwrap();
                let dir = existing_session_dir(&root, &id)?;
                let records = read_artifacts_index(&dir)?;
                Ok(records
                    .into_iter()
                    .find(|r| r.id == artifact_id && r.session_id == id))
            })
            .await;
        blocking_join(res)
    }

    async fn delete_artifact(&self, id: &SessionId, artifact_id: &str) -> Result<bool, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let artifact_id = artifact_id.to_string();
        let res = tokio::task::spawn_blocking(move || -> Result<bool, StoreError> {
            let _guard = lock.lock().unwrap();
            let dir = existing_session_dir(&root, &id)?;
            let mut records = read_artifacts_index(&dir)?;
            let before = records.len();
            records.retain(|r| !(r.id == artifact_id && r.session_id == id));
            if records.len() == before {
                return Ok(false);
            }
            write_artifacts_index_atomic(&dir, &records)?;
            let _ = gc_artifact_objects(&dir, &records);
            Ok(true)
        })
        .await;
        blocking_join(res)
    }

    async fn cleanup_artifacts(
        &self,
        id: &SessionId,
        now_ms: i64,
    ) -> Result<ArtifactCleanupReport, StoreError> {
        let lock = self.lock_for(id);
        let root = self.root.clone();
        let id = id.clone();
        let res =
            tokio::task::spawn_blocking(move || -> Result<ArtifactCleanupReport, StoreError> {
                let _guard = lock.lock().unwrap();
                let dir = existing_session_dir(&root, &id)?;
                let mut records = read_artifacts_index(&dir)?;
                let before = records.len();
                records.retain(|r| r.expires_at.is_none_or(|exp| exp > now_ms));
                let expired_removed = before - records.len();
                if expired_removed > 0 {
                    write_artifacts_index_atomic(&dir, &records)?;
                }
                let (orphan_files_removed, reclaimed_bytes) = gc_artifact_objects(&dir, &records);
                Ok(ArtifactCleanupReport {
                    expired_removed,
                    orphan_files_removed,
                    reclaimed_bytes,
                })
            })
            .await;
        blocking_join(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ris_wire::{EventPayload, NoticeLevel, PermissionMode, Usage};

    fn test_meta(id: SessionId) -> SessionMeta {
        SessionMeta {
            id,
            title: "events".into(),
            cwd: "/tmp".into(),
            created_at: 1,
            updated_at: 1,
            parent: None,
            provider: "mock".into(),
            model: "mock".into(),
            effort: None,
            mode: PermissionMode::Default,
            leaf: None,
            leaf_authoritative: false,
            todos: vec![],
            usage: Usage::default(),
            cost_usd: 0.0,
        }
    }

    #[tokio::test]
    async fn load_events_streams_bounded_tail_window_with_truncated_lines_and_limits() {
        let tmp = tempfile::tempdir().unwrap();
        let store = JsonlStore::new(tmp.path());
        let sid = SessionId::new();
        store.create(test_meta(sid.clone())).await.unwrap();

        let events_path = tmp
            .path()
            .join("sessions")
            .join(sid.as_str())
            .join("events.jsonl");
        let total = 10_000u64;
        let payload_pad = "x".repeat(512);
        {
            let mut f = std::io::BufWriter::new(fs::File::create(&events_path).unwrap());
            for seq in 1..=total {
                if seq == 5000 {
                    // Blank line + malformed line in the middle.
                    writeln!(f).unwrap();
                    writeln!(f, "{{\"seq\":5000,\"corrupt\":").unwrap();
                }
                let ev = AgentEvent {
                    seq,
                    session_id: sid.clone(),
                    turn_id: None,
                    timestamp: seq as i64,
                    payload: EventPayload::Notice {
                        level: NoticeLevel::Info,
                        message: format!("ev-{seq}-{payload_pad}"),
                    },
                };
                writeln!(f, "{}", serde_json::to_string(&ev).unwrap()).unwrap();
            }
            // Simulated crash-truncated trailing line without newline.
            write!(f, "{{\"seq\":10001,\"session_id\":\"{}\"", sid.as_str()).unwrap();
            f.flush().unwrap();
        }

        // Bounded tail window of 4096 events.
        let tail = store.load_events(&sid, 0, 4096).await.unwrap();
        assert_eq!(tail.len(), 4096);
        assert_eq!(tail.first().unwrap().seq, total - 4096 + 1);
        assert_eq!(tail.last().unwrap().seq, total);
        for (idx, ev) in tail.iter().enumerate() {
            assert_eq!(ev.seq, total - 4096 + 1 + idx as u64);
        }

        // `after_seq` inside the tail returns only strictly newer events.
        let recent = store.load_events(&sid, 9_995, 4096).await.unwrap();
        assert_eq!(
            recent.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![9_996, 9_997, 9_998, 9_999, 10_000]
        );

        // `after_seq` + smaller `limit` returns the last `limit` events after `after_seq`.
        let small = store.load_events(&sid, 9_990, 3).await.unwrap();
        assert_eq!(
            small.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![9_998, 9_999, 10_000]
        );

        // `limit = 0` preserves unbounded semantics.
        let all_after = store.load_events(&sid, 9_997, 0).await.unwrap();
        assert_eq!(
            all_after.iter().map(|e| e.seq).collect::<Vec<_>>(),
            vec![9_998, 9_999, 10_000]
        );
    }
}
