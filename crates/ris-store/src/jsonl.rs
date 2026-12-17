use crate::{LoadedSession, SessionHeader, SessionStore, StoreError, summarize};
use async_trait::async_trait;
use ris_protocol::{SessionEntry, SessionId, SessionMeta, SessionSummary};
use std::collections::HashMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

pub struct JsonlStore {
    root: PathBuf,
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
}

impl JsonlStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self {
            root: root.into(),
            locks: Mutex::new(HashMap::new()),
        }
    }

    fn sessions_root(&self) -> PathBuf {
        self.root.join("sessions")
    }

    fn session_dir(&self, id: &SessionId) -> PathBuf {
        self.sessions_root().join(id.as_str())
    }

    fn lock_for(&self, id: &SessionId) -> Arc<tokio::sync::Mutex<()>> {
        let mut map = self.locks.lock().unwrap();
        map.entry(id.0.clone())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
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
        if !p.is_file() {
            return Ok(None);
        }
        let data = fs::read_to_string(&p)?;
        Ok(Some(serde_json::from_str(&data)?))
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
        let _guard = self.lock_for(&meta.id).lock_owned().await;
        let dir = self.session_dir(&meta.id);
        if dir.exists() {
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
        Self::write_meta_atomic(&dir, &meta)?;
        Ok(())
    }

    async fn load(&self, id: &SessionId) -> Result<LoadedSession, StoreError> {
        let dir = self.session_dir(id);
        if !dir.is_dir() {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        let file = dir.join("session.jsonl");
        let f = fs::File::open(&file).map_err(|_| StoreError::NotFound(id.0.clone()))?;
        let reader = BufReader::new(f);
        let mut header: Option<SessionHeader> = None;
        let mut entries: Vec<SessionEntry> = Vec::new();
        for (idx, line) in reader.lines().enumerate() {
            let Ok(line) = line else { break };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if idx == 0 {
                match serde_json::from_str::<SessionHeader>(trimmed) {
                    Ok(h) => {
                        header = Some(h);
                        continue;
                    }
                    Err(e) => {
                        return Err(StoreError::Serde(format!("invalid session header: {e}")));
                    }
                }
            }
            match serde_json::from_str::<SessionEntry>(trimmed) {
                Ok(e) => entries.push(e),
                Err(e) => {
                    tracing::warn!(session = %id, line = idx + 1, "skipping malformed session entry: {e}");
                }
            }
        }
        let mut meta = match Self::read_meta(&dir)? {
            Some(m) => m,
            None => {
                let Some(h) = header else {
                    return Err(StoreError::Other(
                        "session has neither meta.json nor header".into(),
                    ));
                };
                h.meta
            }
        };
        // Repair a dangling leaf cursor (e.g. truncated write).
        if let Some(leaf) = &meta.leaf {
            if !entries.iter().any(|e| &e.id == leaf) {
                meta.leaf = entries.last().map(|e| e.id.clone());
            }
        } else if !entries.is_empty() {
            meta.leaf = entries.last().map(|e| e.id.clone());
        }
        Ok(LoadedSession { meta, entries })
    }

    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        let root = self.sessions_root();
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let mut out = Vec::new();
        for entry in fs::read_dir(&root)? {
            let Ok(entry) = entry else { continue };
            let dir = entry.path();
            if !dir.is_dir() {
                continue;
            }
            let Some(name) = dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let id = SessionId::from(name);
            match self.load(&id).await {
                Ok(loaded) => out.push(summarize(&loaded.meta, &loaded.entries)),
                Err(e) => tracing::warn!(session = %name, "skipping unreadable session: {e}"),
            }
        }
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
        let _guard = self.lock_for(id).lock_owned().await;
        let dir = self.session_dir(id);
        if !dir.is_dir() {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        let mut f = fs::OpenOptions::new()
            .append(true)
            .open(dir.join("session.jsonl"))?;
        writeln!(f, "{}", serde_json::to_string(&entry)?)?;
        f.flush()?;
        Self::write_meta_atomic(&dir, meta)?;
        Ok(())
    }

    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), StoreError> {
        let _guard = self.lock_for(&meta.id).lock_owned().await;
        let dir = self.session_dir(&meta.id);
        if !dir.is_dir() {
            return Err(StoreError::NotFound(meta.id.0.clone()));
        }
        Self::write_meta_atomic(&dir, meta)
    }

    async fn delete(&self, id: &SessionId) -> Result<(), StoreError> {
        let _guard = self.lock_for(id).lock_owned().await;
        let dir = self.session_dir(id);
        if !dir.is_dir() {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    async fn put_blob(&self, id: &SessionId, hash: &str, data: &[u8]) -> Result<(), StoreError> {
        let dir = self.session_dir(id).join("blobs");
        if !self.session_dir(id).is_dir() {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        fs::create_dir_all(&dir)?;
        let path = dir.join(crate::safe_component(hash));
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
    }

    async fn get_blob(&self, id: &SessionId, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let path = self
            .session_dir(id)
            .join("blobs")
            .join(crate::safe_component(hash));
        if !path.is_file() {
            return Ok(None);
        }
        Ok(Some(fs::read(path)?))
    }

    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, StoreError> {
        let dir = self.session_dir(id).join("spill");
        if !self.session_dir(id).is_dir() {
            return Err(StoreError::NotFound(id.0.clone()));
        }
        fs::create_dir_all(&dir)?;
        let path = dir.join(crate::safe_component(name));
        fs::write(&path, data)?;
        Ok(path)
    }
}
