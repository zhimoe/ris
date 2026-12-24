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
pub mod types;

pub use jsonl::JsonlStore;
pub use memory::MemoryStore;
pub use types::{
    IdempotencyRecord, InteractionKind, InteractionStatus, PersistedInteraction,
    SESSION_FORMAT_VERSION, SessionEntry, SessionEntryKind, SessionRuntimeState,
};

use async_trait::async_trait;
use ris_wire::{
    AgentEvent, ArtifactCleanupReport, ArtifactRecord, EntryId, ItemKind, SessionId, SessionMeta,
    SessionSummary,
};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone, thiserror::Error)]
pub enum StoreError {
    #[error("session not found: {0}")]
    NotFound(String),
    #[error("invalid session id: {0}")]
    InvalidSessionId(String),
    #[error("io error: {0}")]
    Io(String),
    #[error("serialization error: {0}")]
    Serde(String),
    /// Structurally invalid session history (bad header/meta, duplicate entry
    /// ids, missing parents, parent cycles, or a dangling authoritative leaf).
    #[error("corrupt session history: {0}")]
    Corrupt(String),
    /// A final, incomplete JSONL record (crash during append). The history is
    /// refused rather than silently truncated or appended to.
    #[error("truncated session history: {0}")]
    Truncated(String),
    #[error("quota exceeded: {0}")]
    QuotaExceeded(String),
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
            version: SESSION_FORMAT_VERSION,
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
/// Stops on missing parents or cycles; callers that need integrity guarantees
/// should use [`validate_entries`] / [`reconcile_leaf`] first.
pub fn active_path<'a>(
    entries: &'a [SessionEntry],
    leaf: Option<&EntryId>,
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

/// Distinct states of the persisted leaf cursor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LeafState {
    /// `Some(id)` (found in entries) or `None` on an explicitly authoritative
    /// empty branch.
    Valid(Option<EntryId>),
    /// Legacy metadata with no leaf cursor and no authoritative marker.
    Unset,
    /// The cursor names an entry that is not present in the log.
    Dangling(EntryId),
}

/// Classify the leaf cursor without mutating metadata.
pub fn leaf_state(meta: &SessionMeta, entries: &[SessionEntry]) -> LeafState {
    match &meta.leaf {
        Some(id) if entries.iter().any(|e| &e.id == id) => LeafState::Valid(Some(id.clone())),
        Some(id) => LeafState::Dangling(id.clone()),
        None if meta.leaf_authoritative => LeafState::Valid(None),
        None => LeafState::Unset,
    }
}

/// Validate the structural integrity of a session entry log: duplicate ids,
/// missing parents, and parent cycles are rejected.
pub fn validate_entries(entries: &[SessionEntry]) -> Result<(), StoreError> {
    use std::collections::HashMap;
    let mut by_id: HashMap<&str, &SessionEntry> = HashMap::with_capacity(entries.len());
    for (idx, entry) in entries.iter().enumerate() {
        if by_id.insert(entry.id.0.as_str(), entry).is_some() {
            return Err(StoreError::Corrupt(format!(
                "duplicate entry id `{}` (record {})",
                entry.id.0,
                idx + 1
            )));
        }
    }
    for entry in entries {
        if let Some(parent) = &entry.parent_id
            && !by_id.contains_key(parent.0.as_str())
        {
            return Err(StoreError::Corrupt(format!(
                "entry `{}` references missing parent `{}`",
                entry.id.0, parent.0
            )));
        }
    }
    // Cycle detection on the parent chain (each entry has at most one parent),
    // O(n) with three-color marking instead of walking each chain separately.
    let mut state: HashMap<&str, u8> = HashMap::with_capacity(entries.len());
    for entry in entries {
        if state.get(entry.id.0.as_str()).copied().unwrap_or(0) == 2 {
            continue;
        }
        let mut path: Vec<&str> = Vec::new();
        let mut cur = Some(entry);
        while let Some(e) = cur {
            let id = e.id.0.as_str();
            match state.get(id).copied().unwrap_or(0) {
                1 => {
                    return Err(StoreError::Corrupt(format!(
                        "entry parent cycle involving `{id}`"
                    )));
                }
                2 => break,
                _ => {
                    state.insert(id, 1);
                    path.push(id);
                    cur = e
                        .parent_id
                        .as_ref()
                        .and_then(|p| by_id.get(p.0.as_str()).copied());
                }
            }
        }
        for id in path {
            state.insert(id, 2);
        }
    }
    Ok(())
}

/// Resolve the leaf cursor after validating entries. A dangling cursor is an
/// error (history is corrupt, not silently repointed). Legacy metadata with no
/// authoritative marker and a non-empty log is repaired to the last recorded
/// entry; returns `Ok(true)` when that legacy repair occurred.
pub fn reconcile_leaf(
    meta: &mut SessionMeta,
    entries: &[SessionEntry],
) -> Result<bool, StoreError> {
    match leaf_state(meta, entries) {
        LeafState::Valid(_) => Ok(false),
        LeafState::Dangling(id) => Err(StoreError::Corrupt(format!(
            "leaf cursor `{}` does not exist in the entry log",
            id.0
        ))),
        LeafState::Unset => {
            if let Some(last) = entries.last() {
                meta.leaf = Some(last.id.clone());
                meta.leaf_authoritative = true;
                Ok(true)
            } else {
                Ok(false)
            }
        }
    }
}

pub fn summarize(meta: &SessionMeta, entries: &[SessionEntry]) -> SessionSummary {
    let mut item_count = 0u32;
    let mut preview = String::new();
    for e in entries {
        if let SessionEntryKind::Item { item } = &e.kind {
            item_count += 1;
            if preview.is_empty()
                && let ItemKind::UserMessage { text, .. } = &item.kind
            {
                preview = ris_wire::truncate_chars(text.trim(), 80);
            }
        }
    }
    let title = if meta.title.trim().is_empty() {
        if preview.is_empty() {
            "New session".to_string()
        } else {
            ris_wire::truncate_chars(&preview, 60)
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

    /// Directory holding spill files for `id`, if backed by the local filesystem.
    fn spill_dir(&self, id: &SessionId) -> Option<PathBuf> {
        let _ = id;
        None
    }

    /// Load durable runtime state (idempotency keys, runs, queue, interactions,
    /// monotonic event seq). Returns default state for legacy sessions that do
    /// not yet have a runtime state file.
    async fn load_runtime_state(&self, id: &SessionId) -> Result<SessionRuntimeState, StoreError> {
        let _ = id;
        Ok(SessionRuntimeState::default())
    }

    /// Atomically persist the session's durable runtime state.
    async fn save_runtime_state(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
    ) -> Result<(), StoreError> {
        let _ = (id, state);
        Ok(())
    }

    /// Append a durable event to the session's event log.
    async fn append_event(&self, id: &SessionId, event: &AgentEvent) -> Result<(), StoreError> {
        let _ = (id, event);
        Ok(())
    }

    /// Load persisted events with `seq > after_seq` (up to `limit` most recent).
    async fn load_events(
        &self,
        id: &SessionId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<AgentEvent>, StoreError> {
        let _ = (id, after_seq, limit);
        Ok(Vec::new())
    }

    /// Atomically commit a submission's runtime state (idempotency record, run
    /// or queue entry, updated `last_seq`) together with its initial durable
    /// events under a single per-session write boundary.
    async fn commit_submission(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
        events: &[AgentEvent],
    ) -> Result<(), StoreError> {
        for ev in events {
            self.append_event(id, ev).await?;
        }
        self.save_runtime_state(id, state).await
    }

    /// Store an immutable content-addressed artifact snapshot and commit its
    /// metadata record only after the snapshot is written. Enforces `quota_bytes`.
    async fn put_artifact(
        &self,
        id: &SessionId,
        record: ArtifactRecord,
        data: &[u8],
        quota_bytes: u64,
    ) -> Result<ArtifactRecord, StoreError> {
        let _ = (id, record, data, quota_bytes);
        Err(StoreError::Other("artifacts not supported by store".into()))
    }

    /// List artifact metadata records for a session.
    async fn list_artifacts(&self, id: &SessionId) -> Result<Vec<ArtifactRecord>, StoreError> {
        let _ = id;
        Ok(Vec::new())
    }

    /// Fetch artifact metadata and immutable bytes, verifying SHA-256 integrity.
    async fn get_artifact(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Option<(ArtifactRecord, Vec<u8>)>, StoreError> {
        let _ = (id, artifact_id);
        Ok(None)
    }

    /// Fetch artifact metadata without loading content bytes.
    async fn get_artifact_meta(
        &self,
        id: &SessionId,
        artifact_id: &str,
    ) -> Result<Option<ArtifactRecord>, StoreError> {
        let _ = (id, artifact_id);
        Ok(None)
    }

    /// Delete an artifact record and garbage-collect its unreferenced snapshot.
    async fn delete_artifact(&self, id: &SessionId, artifact_id: &str) -> Result<bool, StoreError> {
        let _ = (id, artifact_id);
        Ok(false)
    }

    /// Remove expired artifacts and orphaned temporary/unreferenced object files.
    async fn cleanup_artifacts(
        &self,
        id: &SessionId,
        now_ms: i64,
    ) -> Result<ArtifactCleanupReport, StoreError> {
        let _ = (id, now_ms);
        Ok(ArtifactCleanupReport {
            expired_removed: 0,
            orphan_files_removed: 0,
            reclaimed_bytes: 0,
        })
    }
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
    use ris_wire::*;

    fn meta(id: SessionId, leaf: Option<EntryId>) -> SessionMeta {
        let leaf_authoritative = leaf.is_some();
        SessionMeta {
            id,
            title: String::new(),
            cwd: "/tmp/ws".into(),
            created_at: 1,
            updated_at: 1,
            parent: None,
            provider: "mock".into(),
            model: "mock".into(),
            effort: None,
            mode: PermissionMode::Default,
            leaf,
            leaf_authoritative,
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

        // A cyclic parent chain terminates without looping infinitely.
        let mut cyc_a = user_entry(None, "cyc_a");
        let cyc_b = user_entry(Some(cyc_a.id.clone()), "cyc_b");
        cyc_a.parent_id = Some(cyc_b.id.clone());
        let cyc_entries = vec![cyc_a.clone(), cyc_b.clone()];
        let p = active_path(&cyc_entries, Some(&cyc_b.id));
        assert_eq!(
            p.iter().map(|e| e.id.clone()).collect::<Vec<_>>(),
            vec![cyc_a.id, cyc_b.id]
        );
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
    async fn jsonl_distinguishes_truncation_corruption_and_valid_empty_leaf() {
        let root = tempfile::tempdir().unwrap();
        let store = JsonlStore::new(root.path().to_path_buf());
        let id = SessionId::new();
        let mut m = meta(id.clone(), None);
        m.leaf_authoritative = true;
        store.create(m.clone()).await.unwrap();
        let e = user_entry(None, "valid");
        m.leaf = Some(e.id.clone());
        store.append_entry(&id, e.clone(), &m).await.unwrap();
        let file = root
            .path()
            .join("sessions")
            .join(id.as_str())
            .join("session.jsonl");

        // Truncated final line (crash mid-write) is reported distinctly and
        // appending onto it is refused.
        let original = std::fs::read_to_string(&file).unwrap();
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        write!(f, "{{\"id\":\"ent_broken\",\"type\":\"item\",\"item\":{{").unwrap();
        drop(f);
        assert!(matches!(
            store.load(&id).await,
            Err(StoreError::Truncated(_))
        ));
        let e2 = user_entry(Some(e.id.clone()), "next");
        assert!(matches!(
            store.append_entry(&id, e2, &m).await,
            Err(StoreError::Truncated(_))
        ));
        // Restore, then inject a corrupt middle line followed by a valid line.
        std::fs::write(&file, &original).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "not json").unwrap();
        let e3 = user_entry(Some(e.id.clone()), "after");
        writeln!(f, "{}", serde_json::to_string(&e3).unwrap()).unwrap();
        drop(f);
        assert!(matches!(store.load(&id).await, Err(StoreError::Corrupt(_))));
        assert!(matches!(
            store.append_entry(&id, e3, &m).await,
            Err(StoreError::Corrupt(_))
        ));

        // Duplicate entry id and missing parent are structural corruption.
        std::fs::write(&file, &original).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "{}", serde_json::to_string(&e).unwrap()).unwrap();
        drop(f);
        assert!(matches!(store.load(&id).await, Err(StoreError::Corrupt(_))));

        let mut bad_parent = e.clone();
        bad_parent.id = EntryId::new();
        bad_parent.parent_id = Some(EntryId::new());
        std::fs::write(&file, &original).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "{}", serde_json::to_string(&bad_parent).unwrap()).unwrap();
        drop(f);
        assert!(matches!(store.load(&id).await, Err(StoreError::Corrupt(_))));

        // Cycle: a -> b -> a.
        let a = user_entry(None, "a");
        let mut b = user_entry(Some(a.id.clone()), "b");
        let mut a_cyclic = a.clone();
        a_cyclic.parent_id = Some(b.id.clone());
        b.parent_id = Some(a.id.clone());
        std::fs::write(&file, &original).unwrap();
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&file)
            .unwrap();
        writeln!(f, "{}", serde_json::to_string(&a_cyclic).unwrap()).unwrap();
        writeln!(f, "{}", serde_json::to_string(&b).unwrap()).unwrap();
        drop(f);
        assert!(matches!(store.load(&id).await, Err(StoreError::Corrupt(_))));

        // Valid explicit empty leaf survives a reload (rewound-to-empty branch).
        std::fs::write(&file, &original).unwrap();
        let mut empty = m.clone();
        empty.leaf = None;
        empty.leaf_authoritative = true;
        store.update_meta(&empty).await.unwrap();
        let loaded = store.load(&id).await.unwrap();
        assert_eq!(loaded.entries.len(), 1);
        assert_eq!(loaded.meta.leaf, None);
        assert!(loaded.meta.leaf_authoritative);
        assert!(loaded.active_path().is_empty());

        // Dangling authoritative cursor is corruption, not silently repointed.
        let mut dangling = empty;
        dangling.leaf = Some(EntryId::new());
        store.update_meta(&dangling).await.unwrap();
        assert!(matches!(store.load(&id).await, Err(StoreError::Corrupt(_))));

        // Legacy metadata without an authoritative marker is repaired to the last entry.
        std::fs::write(&file, &original).unwrap();
        let mut legacy = m.clone();
        legacy.leaf = None;
        legacy.leaf_authoritative = false;
        store.update_meta(&legacy).await.unwrap();
        let loaded = store.load(&id).await.unwrap();
        assert_eq!(loaded.meta.leaf, Some(e.id.clone()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn jsonl_permission_error_is_io_not_not_found() {
        use std::os::unix::fs::PermissionsExt;
        let root = tempfile::tempdir().unwrap();
        let store = JsonlStore::new(root.path().to_path_buf());
        let id = SessionId::new();
        let m = meta(id.clone(), None);
        store.create(m.clone()).await.unwrap();
        let file = root
            .path()
            .join("sessions")
            .join(id.as_str())
            .join("session.jsonl");
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000)).unwrap();
        let res = store.load(&id).await;
        // Restore permissions before asserting so the tempdir can be cleaned up.
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(matches!(res, Err(StoreError::Io(_))), "{res:?}");
    }

    #[tokio::test]
    async fn jsonl_rejects_symlink_and_non_session_dir_on_delete() {
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let sentinel = outside.path().join("sentinel.txt");
        std::fs::write(&sentinel, "do-not-delete").unwrap();

        let store = JsonlStore::new(root.path().to_path_buf());
        let sessions_dir = root.path().join("sessions");
        std::fs::create_dir_all(&sessions_dir).unwrap();

        // Non-session directory lacking session.jsonl and meta.json
        let bogus_id = SessionId::parse("sess_not_a_session").unwrap();
        let bogus_dir = sessions_dir.join(bogus_id.as_str());
        std::fs::create_dir_all(&bogus_dir).unwrap();
        std::fs::write(bogus_dir.join("keep.txt"), "keep").unwrap();
        assert!(matches!(
            store.delete(&bogus_id).await,
            Err(StoreError::InvalidSessionId(_))
        ));
        assert!(bogus_dir.join("keep.txt").is_file());

        // Symlinked session dir pointing outside the store root
        #[cfg(unix)]
        {
            let link_id = SessionId::parse("sess_symlink_escape").unwrap();
            let link_path = sessions_dir.join(link_id.as_str());
            std::os::unix::fs::symlink(outside.path(), &link_path).unwrap();
            assert!(matches!(
                store.load(&link_id).await,
                Err(StoreError::InvalidSessionId(_))
            ));
            assert!(matches!(
                store.delete(&link_id).await,
                Err(StoreError::InvalidSessionId(_))
            ));
            assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "do-not-delete");
        }
    }

    #[tokio::test]
    async fn jsonl_storage_io_does_not_block_async_heartbeat() {
        use std::time::{Duration, Instant};
        let root = tempfile::tempdir().unwrap();
        let store = JsonlStore::new(root.path().to_path_buf());
        let id = SessionId::new();
        let m = meta(id.clone(), None);
        store.create(m.clone()).await.unwrap();
        let dir = root.path().join("sessions").join(id.as_str());
        let mut body = String::new();
        let header = serde_json::to_string(&SessionHeader::new(m)).unwrap();
        body.push_str(&header);
        body.push('\n');
        let mut parent: Option<EntryId> = None;
        for i in 0..6000 {
            let e = user_entry(
                parent.clone(),
                &format!("entry {i} payload {}", "x".repeat(80)),
            );
            parent = Some(e.id.clone());
            body.push_str(&serde_json::to_string(&e).unwrap());
            body.push('\n');
        }
        std::fs::write(dir.join("session.jsonl"), body).unwrap();
        // Heartbeat task ticks on the async executor while load/list run.
        let stats = std::sync::Arc::new(std::sync::Mutex::new((0u128, 0u64)));
        let stats2 = stats.clone();
        let hb = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_millis(2));
            let mut last = Instant::now();
            loop {
                interval.tick().await;
                let gap = last.elapsed().as_millis();
                last = Instant::now();
                let mut s = stats2.lock().unwrap();
                s.0 = s.0.max(gap);
                s.1 += 1;
            }
        });
        let loaded = store.load(&id).await.unwrap();
        assert_eq!(loaded.entries.len(), 6000);
        let listed = store.list().await.unwrap();
        assert_eq!(listed.len(), 1);
        tokio::time::sleep(Duration::from_millis(10)).await;
        hb.abort();
        let _ = hb.await;
        let (max_gap, ticks) = *stats.lock().unwrap();
        assert!(ticks > 0, "heartbeat task never ran");
        assert!(
            max_gap < 150,
            "blocking storage I/O stalled async heartbeat for {max_gap}ms"
        );
    }
}
