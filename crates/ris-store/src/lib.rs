//! Session persistence: an append-only entry log per session plus atomic
//! metadata, content-addressed blobs and spill files.
//!
//! Layout under `<root>/sessions/<session-id>/`:
//! - `session.jsonl` — header line + one `SessionEntry` per line
//! - `meta.json` — mutable session metadata (leaf cursor, title, model, usage…)
//! - `blobs/<sha256>` — content-addressed file snapshots
//! - `spill/<name>` — full tool output logs

mod jsonl;
mod memory;

pub use jsonl::JsonlStore;
pub use memory::MemoryStore;

use async_trait::async_trait;
use ris_protocol::{SessionEntry, SessionId, SessionMeta, SessionSummary};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, thiserror::Error)]
pub enum StoreError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("serialization error: {0}")]
    Serde(String),
    #[error("store error: {0}")]
    Other(String),
}

impl From<std::io::Error> for StoreError {
    fn from(e: std::io::Error) -> Self {
        StoreError::Io(e.to_string())
    }
}

impl From<serde_json::Error> for StoreError {
    fn from(e: serde_json::Error) -> Self {
        StoreError::Serde(e.to_string())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SessionHeader {
    pub format: String,
    pub version: u32,
    pub meta: SessionMeta,
}

impl SessionHeader {
    pub fn new(meta: SessionMeta) -> Self {
        Self {
            format: "ris-session".into(),
            version: ris_protocol::SESSION_FORMAT_VERSION,
            meta,
        }
    }
}

#[derive(Clone, Debug)]
pub struct LoadedSession {
    pub meta: SessionMeta,
    pub entries: Vec<SessionEntry>,
}

impl LoadedSession {
    pub fn summary(&self) -> SessionSummary {
        summarize(&self.meta, &self.entries)
    }

    /// Entries along the active leaf path, root first.
    pub fn active_path(&self) -> Vec<&SessionEntry> {
        active_path(&self.entries, self.meta.leaf.as_ref())
    }
}

/// Entries on the path from the root to `leaf` (inclusive), root first.
/// Stops on missing parents or cycles.
pub fn active_path<'a>(
    entries: &'a [SessionEntry],
    leaf: Option<&ris_protocol::EntryId>,
) -> Vec<&'a SessionEntry> {
    use std::collections::{HashMap, HashSet};
    let by_id: HashMap<&str, &SessionEntry> =
        entries.iter().map(|e| (e.id.0.as_str(), e)).collect();
    let mut path = Vec::new();
    let mut seen = HashSet::new();
    let mut cur = leaf.map(|l| l.0.as_str());
    while let Some(id) = cur {
        if !seen.insert(id) {
            break;
        }
        let Some(entry) = by_id.get(id) else { break };
        path.push(*entry);
        cur = entry.parent_id.as_ref().map(|p| p.0.as_str());
    }
    path.reverse();
    path
}

pub fn summarize(meta: &SessionMeta, entries: &[SessionEntry]) -> SessionSummary {
    let mut item_count = 0u32;
    let mut preview = String::new();
    for e in entries {
        if let ris_protocol::SessionEntryKind::Item { item } = &e.kind {
            item_count += 1;
            if preview.is_empty()
                && let ris_protocol::ItemKind::UserMessage { text, .. } = &item.kind
            {
                preview = ris_protocol::truncate_chars(text.trim(), 80);
            }
        }
    }
    let title = if meta.title.trim().is_empty() {
        if preview.is_empty() {
            "New session".to_string()
        } else {
            ris_protocol::truncate_chars(&preview, 60)
        }
    } else {
        meta.title.clone()
    };
    SessionSummary {
        id: meta.id.clone(),
        title,
        cwd: meta.cwd.clone(),
        created_at: meta.created_at,
        updated_at: meta.updated_at,
        parent: meta.parent.clone(),
        provider: meta.provider.clone(),
        model: meta.model.clone(),
        mode: meta.mode,
        item_count,
        preview,
    }
}

pub fn sha256_hex(data: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(data);
    let out = h.finalize();
    let mut s = String::with_capacity(64);
    for b in out {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

#[async_trait]
pub trait SessionStore: Send + Sync {
    async fn create(&self, meta: SessionMeta) -> Result<(), StoreError>;
    async fn load(&self, id: &SessionId) -> Result<LoadedSession, StoreError>;
    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError>;
    /// Append an entry and persist the (already updated) metadata atomically.
    async fn append_entry(
        &self,
        id: &SessionId,
        entry: SessionEntry,
        meta: &SessionMeta,
    ) -> Result<(), StoreError>;
    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), StoreError>;
    async fn delete(&self, id: &SessionId) -> Result<(), StoreError>;
    async fn put_blob(&self, id: &SessionId, hash: &str, data: &[u8]) -> Result<(), StoreError>;
    async fn get_blob(&self, id: &SessionId, hash: &str) -> Result<Option<Vec<u8>>, StoreError>;
    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, StoreError>;
}

pub type DynStore = Arc<dyn SessionStore>;

/// Sanitize a spill file name to a single safe path component.
pub fn safe_component(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_start_matches('.').to_string();
    if cleaned.is_empty() {
        "spill".to_string()
    } else {
        cleaned
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ris_protocol::*;

    fn meta(id: SessionId, leaf: Option<EntryId>) -> SessionMeta {
        SessionMeta {
            id,
            title: String::new(),
            cwd: "/tmp/ws".into(),
            created_at: 1,
            updated_at: 1,
            parent: None,
            provider: "mock".into(),
            model: "mock".into(),
            mode: PermissionMode::Default,
            leaf,
            todos: vec![],
            usage: Usage::default(),
            cost_usd: 0.0,
        }
    }

    fn user_entry(parent: Option<EntryId>, text: &str) -> SessionEntry {
        SessionEntry::item(
            EntryId::new(),
            parent,
            Item::new(
                ItemKind::UserMessage {
                    text: text.into(),
                    images: vec![],
                },
                None,
            )
            .finish(ItemStatus::Completed),
        )
    }

    #[test]
    fn active_path_walks_parents_and_stops_on_cycles() {
        let a = user_entry(None, "a");
        let b = user_entry(Some(a.id.clone()), "b");
        let c = user_entry(Some(b.id.clone()), "c");
        let entries = vec![a.clone(), b.clone(), c.clone()];
        let p = active_path(&entries, Some(&c.id));
        assert_eq!(
            p.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![a.id.clone(), b.id.clone(), c.id.clone()]
        );
        // Rewind to a: b and c remain stored but are not on the active path.
        let p = active_path(&entries, Some(&a.id));
        assert_eq!(p.len(), 1);
    }

    #[tokio::test]
    async fn jsonl_and_memory_stores_roundtrip() {
        for store in [
            Arc::new(JsonlStore::new(
                tempfile::tempdir().unwrap().path().to_path_buf(),
            )) as DynStore,
            Arc::new(MemoryStore::new(
                tempfile::tempdir().unwrap().path().to_path_buf(),
            )) as DynStore,
        ] {
            let id = SessionId::new();
            let mut m = meta(id.clone(), None);
            store.create(m.clone()).await.unwrap();
            let e1 = user_entry(None, "hello world");
            m.leaf = Some(e1.id.clone());
            m.updated_at = 2;
            store.append_entry(&id, e1.clone(), &m).await.unwrap();
            let e2 = user_entry(Some(e1.id.clone()), "second");
            m.leaf = Some(e2.id.clone());
            m.title = "My session".into();
            store.append_entry(&id, e2.clone(), &m).await.unwrap();

            let loaded = store.load(&id).await.unwrap();
            assert_eq!(loaded.entries.len(), 2);
            assert_eq!(loaded.meta.title, "My session");
            assert_eq!(loaded.meta.leaf, Some(e2.id.clone()));
            assert_eq!(loaded.active_path().len(), 2);
            let list = store.list().await.unwrap();
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].title, "My session");
            assert_eq!(list[0].item_count, 2);

            let hash = sha256_hex(b"blobdata");
            store.put_blob(&id, &hash, b"blobdata").await.unwrap();
            assert_eq!(
                store.get_blob(&id, &hash).await.unwrap(),
                Some(b"blobdata".to_vec())
            );
            store
                .write_spill(&id, "../bad name.txt", b"spill")
                .await
                .unwrap();

            store.delete(&id).await.unwrap();
            assert!(matches!(
                store.load(&id).await,
                Err(StoreError::NotFound(_))
            ));
        }
    }

    #[tokio::test]
    async fn jsonl_ignores_corrupted_trailing_line() {
        let root = tempfile::tempdir().unwrap();
        let store = JsonlStore::new(root.path().to_path_buf());
        let id = SessionId::new();
        let mut m = meta(id.clone(), None);
        store.create(m.clone()).await.unwrap();
        let e = user_entry(None, "valid");
        m.leaf = Some(e.id.clone());
        store.append_entry(&id, e, &m).await.unwrap();
        // Simulate a crash mid-write.
        let file = root
            .path()
            .join("sessions")
            .join(id.as_str())
            .join("session.jsonl");
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "{{\"id\":\"ent_broken\",\"type\":\"item\",\"item\":{{").unwrap();
        let loaded = store.load(&id).await.unwrap();
        assert_eq!(loaded.entries.len(), 1);
    }
}
