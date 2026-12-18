use crate::{LoadedSession, SessionStore, StoreError, summarize};
use async_trait::async_trait;
use ris_protocol::{SessionEntry, SessionId, SessionMeta, SessionSummary};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

#[derive(Default)]
struct Inner {
    sessions: HashMap<String, (SessionMeta, Vec<SessionEntry>)>,
    blobs: HashMap<(String, String), Vec<u8>>,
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
        crate::validate_entries(&entries)?;
        crate::reconcile_leaf(&mut meta, &entries)?;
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
        let path = dir.join(crate::safe_component(name));
        std::fs::write(&path, data)?;
        Ok(path)
    }
}
