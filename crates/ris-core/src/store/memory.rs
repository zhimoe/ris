use super::{
    LoadedSession, SessionEntry, SessionRuntimeState, SessionStore, StoreError, reconcile_leaf,
    safe_component, summarize, validate_entries,
};
use async_trait::async_trait;
use ris_wire::{
    AgentEvent, ArtifactCleanupReport, ArtifactRecord, SessionId, SessionMeta, SessionSummary,
};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, (SessionMeta, Vec<SessionEntry>)>,
    blobs: HashMap<(String, String), Vec<u8>>,
    runtime_states: HashMap<String, SessionRuntimeState>,
    events: HashMap<String, Vec<AgentEvent>>,
    artifacts: HashMap<String, Vec<(ArtifactRecord, Vec<u8>)>>,
}

/// In-memory store with the same semantics as `JsonlStore`, used in tests.
pub struct MemoryStore {
    inner: Mutex<Inner>,
    spill_root: PathBuf,
}

impl MemoryStore {
    pub fn new(spill_root: impl Into<PathBuf>) -> Self {
        Self {
            inner: Mutex::new(Inner::default()),
            spill_root: spill_root.into(),
        }
    }
}

#[async_trait]
impl SessionStore for MemoryStore {
    async fn create(&self, meta: SessionMeta) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if inner.sessions.contains_key(meta.id.as_str()) {
            return Err(StoreError::Other(format!(
                "session {} already exists",
                meta.id
            )));
        }
        inner
            .sessions
            .insert(meta.id.as_str().to_string(), (meta, Vec::new()));
        Ok(())
    }

    async fn load(&self, id: &SessionId) -> Result<LoadedSession, StoreError> {
        let inner = self.inner.lock().unwrap();
        let (meta, entries) = inner
            .sessions
            .get(id.as_str())
            .ok_or_else(|| StoreError::NotFound(id.to_string()))?;
        let entries = entries.clone();
        let mut meta = meta.clone();
        validate_entries(&entries)?;
        reconcile_leaf(&mut meta, &entries)?;
        Ok(LoadedSession { meta, entries })
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let inner = self.inner.lock().unwrap();
        let mut out: Vec<SessionSummary> = inner
            .sessions
            .values()
            .map(|(m, e)| summarize(m, e))
            .collect();
        out.sort_by(|a, b| {
            b.updated_at
                .cmp(&a.updated_at)
                .then_with(|| a.id.as_str().cmp(b.id.as_str()))
        });
        Ok(out)
    }

    async fn append_entry(
        &self,
        id: &SessionId,
        entry: SessionEntry,
        meta: &SessionMeta,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let slot = inner
            .sessions
            .get_mut(id.as_str())
            .ok_or_else(|| StoreError::NotFound(id.to_string()))?;
        slot.0 = meta.clone();
        slot.1.push(entry);
        Ok(())
    }

    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let slot = inner
            .sessions
            .get_mut(meta.id.as_str())
            .ok_or_else(|| StoreError::NotFound(meta.id.to_string()))?;
        slot.0 = meta.clone();
        Ok(())
    }

    async fn delete(&self, id: &SessionId) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .sessions
            .remove(id.as_str())
            .ok_or_else(|| StoreError::NotFound(id.to_string()))?;
        inner.blobs.retain(|(sid, _), _| sid != id.as_str());
        inner.runtime_states.remove(id.as_str());
        inner.events.remove(id.as_str());
        Ok(())
    }

    async fn put_blob(&self, id: &SessionId, hash: &str, data: &[u8]) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        inner
            .blobs
            .insert((id.as_str().to_string(), hash.to_string()), data.to_vec());
        Ok(())
    }

    async fn get_blob(&self, id: &SessionId, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner
            .blobs
            .get(&(id.as_str().to_string(), hash.to_string()))
            .cloned())
    }

    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, StoreError> {
        let inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        drop(inner);
        let dir = self.spill_root.join("spill").join(id.as_str());
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(safe_component(name));
        std::fs::write(&path, data)?;
        Ok(path)
    }

    fn spill_dir(&self, id: &SessionId) -> Option<PathBuf> {
        Some(self.spill_root.join("spill").join(id.as_str()))
    }

    async fn load_runtime_state(&self, id: &SessionId) -> Result<SessionRuntimeState, StoreError> {
        let inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(inner
            .runtime_states
            .get(id.as_str())
            .cloned()
            .unwrap_or_default())
    }

    async fn save_runtime_state(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        inner
            .runtime_states
            .insert(id.as_str().to_string(), state.clone());
        Ok(())
    }

    async fn append_event(&self, id: &SessionId, event: &AgentEvent) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        inner
            .events
            .entry(id.as_str().to_string())
            .or_default()
            .push(event.clone());
        Ok(())
    }

    async fn load_events(
        &self,
        id: &SessionId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<AgentEvent>, StoreError> {
        let inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let mut out: Vec<AgentEvent> = inner
            .events
            .get(id.as_str())
            .map(|evs| evs.iter().filter(|e| e.seq > after_seq).cloned().collect())
            .unwrap_or_default();
        if limit > 0 && out.len() > limit {
            let skip = out.len() - limit;
            out.drain(..skip);
        }
        Ok(out)
    }

    async fn commit_submission(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
        events: &[AgentEvent],
    ) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        inner
            .events
            .entry(id.as_str().to_string())
            .or_default()
            .extend(events.iter().cloned());
        inner
            .runtime_states
            .insert(id.as_str().to_string(), state.clone());
        Ok(())
    }

    async fn put_artifact(
        &self,
        id: &SessionId,
        record: ArtifactRecord,
        data: &[u8],
        quota_bytes: u64,
    ) -> Result<ArtifactRecord, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let list = inner.artifacts.entry(id.as_str().to_string()).or_default();
        let used: u64 = list.iter().map(|(r, _)| r.size_bytes).sum();
        let next_used = used.saturating_add(record.size_bytes);
        if quota_bytes > 0 && next_used > quota_bytes {
            return Err(StoreError::QuotaExceeded(format!(
                "artifact quota exceeded ({next_used} > {quota_bytes} bytes)"
            )));
        }
        list.push((record.clone(), data.to_vec()));
        Ok(record)
    }

    async fn list_artifacts(&self, id: &SessionId) -> Result<Vec<ArtifactRecord>, StoreError> {
        let inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(inner
            .artifacts
            .get(id.as_str())
            .map(|v| v.iter().map(|(r, _)| r.clone()).collect())
            .unwrap_or_default())
    }

    async fn get_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Option<(ArtifactRecord, Vec<u8>)>, StoreError> {
        let inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        Ok(inner.artifacts.get(id.as_str()).and_then(|v| {
            v.iter()
                .find(|(r, _)| r.id == artifact_id && &r.session_id == id)
                .cloned()
        }))
    }

    async fn get_artifact_meta(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        Ok(self.get_artifact(id, artifact_id).await?.map(|(r, _)| r))
    }

    async fn delete_artifact(&self, id: &SessionId, artifact_id: &str) -> Result<bool, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let Some(list) = inner.artifacts.get_mut(id.as_str()) else {
            return Ok(false);
        };
        let before = list.len();
        list.retain(|(r, _)| !(r.id == artifact_id && &r.session_id == id));
        Ok(list.len() != before)
    }

    async fn cleanup_artifacts(
        &self,
        id: &SessionId,
        now_ms: i64,
    ) -> Result<ArtifactCleanupReport, StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(id.as_str()) {
            return Err(StoreError::NotFound(id.to_string()));
        }
        let Some(list) = inner.artifacts.get_mut(id.as_str()) else {
            return Ok(ArtifactCleanupReport {
                expired_removed: 0,
                orphan_files_removed: 0,
                reclaimed_bytes: 0,
            });
        };
        let mut expired_removed = 0usize;
        let mut reclaimed_bytes = 0u64;
        list.retain(|(r, _)| {
            if r.expires_at.is_some_and(|exp| exp <= now_ms) {
                expired_removed += 1;
                reclaimed_bytes = reclaimed_bytes.saturating_add(r.size_bytes);
                false
            } else {
                true
            }
        });
        Ok(ArtifactCleanupReport {
            expired_removed,
            orphan_files_removed: 0,
            reclaimed_bytes,
        })
    }
}
