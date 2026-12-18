use crate::{LoadedSession, SessionHeader, SessionStore, StoreError, summarize};
use async_trait::async_trait;
use ris_protocol::{SessionEntry, SessionId, SessionMeta, SessionSummary};
use std::collections::HashMap;
use std::fs;
use std::io::Write;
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
    crate::validate_entries(&entries)?;
    crate::reconcile_leaf(&mut meta, &entries)?;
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
            let path = dir.join(crate::safe_component(&hash));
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
            let path = session_dir.join("blobs").join(crate::safe_component(&hash));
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
            let path = dir.join(crate::safe_component(&name));
            fs::write(&path, data)?;
            Ok(path)
        })
        .await;
        blocking_join(res)
    }
}
