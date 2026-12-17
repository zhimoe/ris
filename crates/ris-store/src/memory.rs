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
        if inner.sessions.contains_key(&meta.id.0) {
            return Err(StoreError::Other(format!(
                "session {} already exists",
                meta.id
            )));
        }
        inner.sessions.insert(meta.id.0.clone(), (meta, Vec::new()));
        Ok(())
    }

    async fn load(&self, id: &SessionId) -> Result<LoadedSession, StoreError> {
        let inner = self.inner.lock().unwrap();
        let (meta, entries) = inner
            .sessions
            .get(&id.0)
            .ok_or_else(|| StoreError::NotFound(id.0.clone()))?;
        Ok(LoadedSession {
            meta: meta.clone(),
            entries: entries.clone(),
        })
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
                .then_with(|| a.id.0.cmp(&b.id.0))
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
            .get_mut(&id.0)
            .ok_or_else(|| StoreError::NotFound(id.0.clone()))?;
        slot.0 = meta.clone();
        slot.1.push(entry);
        Ok(())
    }

    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        let slot = inner
            .sessions
            .get_mut(&meta.id.0)
            .ok_or_else(|| StoreError::NotFound(meta.id.0.clone()))?;
        slot.0 = meta.clone();
        Ok(())
    }

    async fn delete(&self, id: &SessionId) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        inner
            .sessions
            .remove(&id.0)
            .ok_or_else(|| StoreError::NotFound(id.0.clone()))?;
        inner.blobs.retain(|(sid, _), _| sid != &id.0);
        Ok(())
    }

    async fn put_blob(&self, id: &SessionId, hash: &str, data: &[u8]) -> Result<(), StoreError> {
        let mut inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(&id.0) {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        inner
            .blobs
            .insert((id.0.clone(), hash.to_string()), data.to_vec());
        Ok(())
    }

    async fn get_blob(&self, id: &SessionId, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let inner = self.inner.lock().unwrap();
        Ok(inner.blobs.get(&(id.0.clone(), hash.to_string())).cloned())
    }

    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, StoreError> {
        let inner = self.inner.lock().unwrap();
        if !inner.sessions.contains_key(&id.0) {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        drop(inner);
        let dir = self.spill_root.join("spill").join(id.as_str());
        std::fs::create_dir_all(&dir)?;
        let path = dir.join(crate::safe_component(name));
        std::fs::write(&path, data)?;
        Ok(path)
    }
}
