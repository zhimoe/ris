//! Rewind: restore workspace files to the state before discarded entries and
//! move the session leaf. File operations are workspace-anchored and
//! symlink-safe; file changes and the metadata cursor commit or compensate as
//! one unit, reporting explicit damaged state when compensation fails.

use crate::runtime::RuntimeError;
use crate::safe_fs::FileOps;
use crate::store::{SessionEntry, SessionEntryKind, SessionStore, sha256_hex};
use ris_wire::*;
use std::collections::BTreeMap;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct FoldedChange {
    /// Content hash the file should have after rewind (`None` = absent).
    pub target: Option<String>,
    /// Current content hash required for a conflict-free rewind.
    pub expected: Option<String>,
}

/// Fold all file changes in the discarded entries. Walking newest-first, the
/// first seen `after_hash` is the conflict-check value while the target is
/// repeatedly replaced by older `before_hash` values until the earliest
/// pre-change content is reached. This handles repeated edits of one path as
/// well as create/delete/recreate sequences.
pub(crate) fn fold_file_changes(discarded: &[&SessionEntry]) -> BTreeMap<String, FoldedChange> {
    let mut folded: BTreeMap<String, FoldedChange> = BTreeMap::new();
    for entry in discarded.iter().rev() {
        if let SessionEntryKind::Item { item } = &entry.kind
            && let ItemKind::ToolCall { file_changes, .. } = &item.kind
        {
            for change in file_changes.iter().rev() {
                match folded.get_mut(&change.path) {
                    None => {
                        folded.insert(
                            change.path.clone(),
                            FoldedChange {
                                target: change.before_hash.clone(),
                                expected: change.after_hash.clone(),
                            },
                        );
                    }
                    Some(existing) => {
                        existing.target = change.before_hash.clone();
                    }
                }
            }
        }
    }
    folded
}

/// Non-mutating dry-run preview of rewinding `discarded` entries, reporting
/// which files would be restored/deleted and whether any conflict with on-disk
/// edits made outside the session.
pub(crate) fn preview_rewind(
    fs: &dyn FileOps,
    target_entry_id: &EntryId,
    discarded: &[&SessionEntry],
) -> RewindPreviewResponse {
    let folded = fold_file_changes(discarded);
    let mut files = Vec::with_capacity(folded.len());
    let mut conflicts = Vec::new();
    for (rel, fc) in folded {
        let current_hash = match fs.read(&rel) {
            Ok(Some(bytes)) => Some(sha256_hex(&bytes)),
            Ok(None) => None,
            Err(_) => {
                conflicts.push(rel.clone());
                files.push(RewindPreviewFile {
                    path: rel,
                    action: "blocked (unsafe path)".into(),
                    conflict: true,
                });
                continue;
            }
        };
        let conflict = current_hash != fc.expected;
        if conflict {
            conflicts.push(rel.clone());
        }
        let action = match (fc.target.is_some(), fc.expected.is_some()) {
            (false, true) => "delete (undo create)",
            (true, false) => "recreate (undo delete)",
            (true, true) => "restore previous content",
            (false, false) => "no-op",
        }
        .to_string();
        files.push(RewindPreviewFile {
            path: rel,
            action,
            conflict,
        });
    }
    RewindPreviewResponse {
        target_entry_id: target_entry_id.0.clone(),
        removed_items: discarded.len(),
        files,
        conflicts,
    }
}

#[derive(Debug)]
pub(crate) struct RewindOutcome {
    pub restored_files: usize,
    pub new_meta: SessionMeta,
}

struct PlanEntry {
    rel: String,
    expected: Option<String>,
    target: Option<Vec<u8>>,
}

struct UndoEntry {
    rel: String,
    /// `Some(bytes)` restores pre-rewind content, `None` removes a created file.
    backup: Option<Vec<u8>>,
}

fn compensate(fs: &dyn FileOps, undo: &[UndoEntry]) -> Vec<String> {
    let mut failures = Vec::new();
    for item in undo.iter().rev() {
        let res = match &item.backup {
            Some(bytes) => fs.write(&item.rel, bytes),
            None => fs.remove(&item.rel),
        };
        if let Err(e) = res {
            failures.push(format!("{}: {e}", item.rel));
        }
    }
    failures
}

fn damaged_error(context: String, failures: &[String]) -> RuntimeError {
    RuntimeError::Internal(format!(
        "{context}; rollback was incomplete and the workspace may be damaged. Failed paths: {}; recovery plan: inspect these paths, restore their original contents from the session blobs or backups, and re-run rewind",
        failures.join("; ")
    ))
}

/// Preflight, apply, and commit a rewind.
///
/// The preflight validates paths/symlink safety, expected current hashes, and
/// blob availability. During apply each path is re-read immediately before
/// mutation (capturing its pre-change backup) and written/removed through
/// `fs`; any failure compensates already-applied paths. Metadata is committed
/// last and included in compensation on failure.
pub(crate) async fn apply_rewind(
    store: &dyn SessionStore,
    fs: &dyn FileOps,
    session_id: &SessionId,
    old_meta: &SessionMeta,
    discarded: &[&SessionEntry],
    new_leaf: Option<EntryId>,
) -> Result<RewindOutcome, RuntimeError> {
    let folded = fold_file_changes(discarded);
    let mut conflicts: Vec<String> = Vec::new();
    let mut plan: Vec<PlanEntry> = Vec::new();
    for (rel, change) in folded {
        let current = match fs.read(&rel) {
            Ok(c) => c,
            Err(e) => {
                conflicts.push(format!("{rel} ({e})"));
                continue;
            }
        };
        let current_hash = current.as_deref().map(sha256_hex);
        if current_hash != change.expected {
            conflicts.push(format!(
                "{rel} (modified since it was written by the agent)"
            ));
            continue;
        }
        let target = match &change.target {
            Some(h) => match store.get_blob(session_id, h).await {
                Ok(Some(bytes)) => {
                    if sha256_hex(&bytes) != *h {
                        conflicts.push(format!("{rel} (snapshot blob {h} is corrupted)"));
                        continue;
                    }
                    Some(bytes)
                }
                Ok(None) => {
                    conflicts.push(format!("{rel} (snapshot blob {h} is missing)"));
                    continue;
                }
                Err(e) => return Err(e.into()),
            },
            None => None,
        };
        plan.push(PlanEntry {
            rel,
            expected: change.expected,
            target,
        });
    }
    if !conflicts.is_empty() {
        return Err(RuntimeError::Conflict(conflicts.join(", ")));
    }

    let mut undo: Vec<UndoEntry> = Vec::new();
    for entry in &plan {
        // Re-open and re-verify right before mutating so directory swaps
        // between preflight and apply are rejected.
        let current = match fs.read(&entry.rel) {
            Ok(c) => c,
            Err(e) => {
                let failures = compensate(fs, &undo);
                let msg = format!(
                    "rewind could not re-open {} immediately before restore: {e}",
                    entry.rel
                );
                return Err(if failures.is_empty() {
                    RuntimeError::Conflict(msg)
                } else {
                    damaged_error(msg, &failures)
                });
            }
        };
        let current_hash = current.as_deref().map(sha256_hex);
        if current_hash != entry.expected {
            let failures = compensate(fs, &undo);
            let msg = format!(
                "rewind conflict while restoring {} (file changed during rewind)",
                entry.rel
            );
            return Err(if failures.is_empty() {
                RuntimeError::Conflict(msg)
            } else {
                damaged_error(msg, &failures)
            });
        }
        let res = match &entry.target {
            Some(bytes) => fs.write(&entry.rel, bytes),
            None => fs.remove(&entry.rel),
        };
        match res {
            Ok(()) => undo.push(UndoEntry {
                rel: entry.rel.clone(),
                backup: current,
            }),
            Err(e) => {
                let failures = compensate(fs, &undo);
                let msg = format!("rewind failed while restoring {}: {e}", entry.rel);
                return Err(if failures.is_empty() {
                    RuntimeError::Internal(format!("{msg}; no changes were kept"))
                } else {
                    damaged_error(msg, &failures)
                });
            }
        }
    }

    let mut new_meta = old_meta.clone();
    new_meta.leaf = new_leaf;
    new_meta.leaf_authoritative = true;
    new_meta.updated_at = now_ms();

    if let Err(e) = store.update_meta(&new_meta).await {
        // A metadata write failure is part of the same commit boundary: try to
        // restore the original metadata (in case of a partial write) and undo
        // applied file changes.
        let meta_restore = store.update_meta(old_meta).await.err();
        let file_failures = compensate(fs, &undo);
        let mut failures = file_failures;
        if let Some(me) = meta_restore {
            failures.push(format!("metadata restore: {me}"));
        }
        let msg = format!("rewind metadata update failed: {e}");
        return Err(if failures.is_empty() {
            RuntimeError::Internal(format!("{msg}; file changes were rolled back"))
        } else {
            damaged_error(msg, &failures)
        });
    }

    Ok(RewindOutcome {
        restored_files: plan.len(),
        new_meta,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{SessionEntry, SessionEntryKind};
    use async_trait::async_trait;
    use ris_wire::{EntryId, Item, ItemKind, ItemStatus, SessionMeta};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::Mutex;

    fn entry_with_changes(
        id: &str,
        parent: Option<&str>,
        changes: Vec<FileChange>,
    ) -> SessionEntry {
        let item = Item::new(
            ItemKind::ToolCall {
                call_id: CallId::from(format!("call_{id}")),
                name: "write".into(),
                arguments: serde_json::json!({}),
                output: None,
                is_error: false,
                presentation: None,
                progress: None,
                duration_ms: None,
                file_changes: changes,
                images: vec![],
            },
            None,
        )
        .finish(ItemStatus::Completed);
        SessionEntry {
            id: EntryId::from(id),
            parent_id: parent.map(EntryId::from),
            timestamp: 1,
            kind: SessionEntryKind::Item { item },
        }
    }

    fn change(path: &str, before: Option<&str>, after: Option<&str>) -> FileChange {
        FileChange {
            path: path.into(),
            before_hash: before.map(str::to_string),
            after_hash: after.map(str::to_string),
            added: 0,
            removed: 0,
        }
    }

    #[test]
    fn fold_repeated_edits_restores_earliest_version() {
        let e1 = entry_with_changes("e1", None, vec![change("a.txt", Some("A"), Some("B"))]);
        let e2 = entry_with_changes(
            "e2",
            Some("e1"),
            vec![change("a.txt", Some("B"), Some("C"))],
        );
        let e3 = entry_with_changes(
            "e3",
            Some("e2"),
            vec![change("a.txt", Some("C"), Some("D"))],
        );
        let entries = [&e1, &e2, &e3];
        let folded = fold_file_changes(&entries);
        let f = &folded["a.txt"];
        assert_eq!(f.target.as_deref(), Some("A"));
        assert_eq!(f.expected.as_deref(), Some("D"));
    }

    #[test]
    fn fold_covers_create_delete_and_recreate() {
        let e1 = entry_with_changes("e1", None, vec![change("f", None, Some("B"))]);
        let e2 = entry_with_changes("e2", Some("e1"), vec![change("f", Some("B"), None)]);
        let e3 = entry_with_changes("e3", Some("e2"), vec![change("f", None, Some("C"))]);
        let all = [&e1, &e2, &e3];
        let folded = fold_file_changes(&all);
        assert_eq!(folded["f"].target, None);
        assert_eq!(folded["f"].expected.as_deref(), Some("C"));

        // Rewinding only the recreate restores absence (already absent? no: expected C, target None).
        let last = [&e3];
        let folded = fold_file_changes(&last);
        assert_eq!(folded["f"].target, None);
        assert_eq!(folded["f"].expected.as_deref(), Some("C"));

        // Rewinding delete + recreate restores B.
        let tail = [&e2, &e3];
        let folded = fold_file_changes(&tail);
        assert_eq!(folded["f"].target.as_deref(), Some("B"));
        assert_eq!(folded["f"].expected.as_deref(), Some("C"));
    }

    fn meta(leaf: Option<EntryId>) -> SessionMeta {
        SessionMeta {
            id: SessionId::parse("sess_rewind_test").unwrap(),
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
            leaf_authoritative: true,
            todos: vec![],
            usage: Usage::default(),
            cost_usd: 0.0,
        }
    }

    #[derive(Default)]
    struct FakeFs {
        files: Mutex<HashMap<String, Vec<u8>>>,
        fail_write: Mutex<Option<String>>,
        fail_write_count: Mutex<usize>,
        fail_remove: Mutex<Option<String>>,
    }

    impl FileOps for FakeFs {
        fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, String> {
            Ok(self.files.lock().unwrap().get(rel).cloned())
        }
        fn write(&self, rel: &str, data: &[u8]) -> Result<(), String> {
            let mut count = self.fail_write_count.lock().unwrap();
            if *count > 0 {
                *count -= 1;
                return Err("injected write failure".into());
            }
            if let Some(p) = self.fail_write.lock().unwrap().as_ref()
                && p == rel
            {
                return Err("injected write failure".into());
            }
            self.files
                .lock()
                .unwrap()
                .insert(rel.to_string(), data.to_vec());
            Ok(())
        }
        fn remove(&self, rel: &str) -> Result<(), String> {
            if let Some(p) = self.fail_remove.lock().unwrap().as_ref()
                && p == rel
            {
                return Err("injected remove failure".into());
            }
            self.files.lock().unwrap().remove(rel);
            Ok(())
        }
    }

    struct FakeStore {
        blobs: Mutex<HashMap<String, Vec<u8>>>,
        meta: Mutex<Option<SessionMeta>>,
        fail_meta_calls: Mutex<usize>,
        fail_meta_forever: Mutex<bool>,
    }

    impl FakeStore {
        fn new() -> Self {
            Self {
                blobs: Mutex::new(HashMap::new()),
                meta: Mutex::new(None),
                fail_meta_calls: Mutex::new(0),
                fail_meta_forever: Mutex::new(false),
            }
        }
    }

    #[async_trait]
    impl SessionStore for FakeStore {
        async fn create(&self, _meta: SessionMeta) -> Result<(), crate::store::StoreError> {
            Ok(())
        }
        async fn load(
            &self,
            _id: &SessionId,
        ) -> Result<crate::store::LoadedSession, crate::store::StoreError> {
            unimplemented!()
        }
        async fn list(&self) -> Result<Vec<SessionSummary>, crate::store::StoreError> {
            Ok(vec![])
        }
        async fn append_entry(
            &self,
            _id: &SessionId,
            _entry: SessionEntry,
            _meta: &SessionMeta,
        ) -> Result<(), crate::store::StoreError> {
            Ok(())
        }
        async fn update_meta(&self, meta: &SessionMeta) -> Result<(), crate::store::StoreError> {
            if *self.fail_meta_forever.lock().unwrap() {
                return Err(crate::store::StoreError::Io("injected meta failure".into()));
            }
            let mut calls = self.fail_meta_calls.lock().unwrap();
            if *calls > 0 {
                *calls -= 1;
                return Err(crate::store::StoreError::Io("injected meta failure".into()));
            }
            *self.meta.lock().unwrap() = Some(meta.clone());
            Ok(())
        }
        async fn delete(&self, _id: &SessionId) -> Result<(), crate::store::StoreError> {
            Ok(())
        }
        async fn put_blob(
            &self,
            _id: &SessionId,
            hash: &str,
            data: &[u8],
        ) -> Result<(), crate::store::StoreError> {
            self.blobs
                .lock()
                .unwrap()
                .insert(hash.to_string(), data.to_vec());
            Ok(())
        }
        async fn get_blob(
            &self,
            _id: &SessionId,
            hash: &str,
        ) -> Result<Option<Vec<u8>>, crate::store::StoreError> {
            Ok(self.blobs.lock().unwrap().get(hash).cloned())
        }
        async fn write_spill(
            &self,
            _id: &SessionId,
            _name: &str,
            _data: &[u8],
        ) -> Result<PathBuf, crate::store::StoreError> {
            unimplemented!()
        }
    }

    fn setup_store() -> (FakeStore, SessionId, SessionEntry, SessionMeta) {
        let sid = SessionId::parse("sess_rewind_test").unwrap();
        let store = FakeStore::new();
        let h_a = sha256_hex(b"alpha");
        let h_b = sha256_hex(b"beta");
        store
            .blobs
            .lock()
            .unwrap()
            .insert(h_a.clone(), b"alpha".to_vec());
        store
            .blobs
            .lock()
            .unwrap()
            .insert(h_b.clone(), b"beta".to_vec());
        let e = entry_with_changes("e1", None, vec![change("a.txt", Some(&h_a), Some(&h_b))]);
        let m = meta(Some(EntryId::from("e1")));
        (store, sid, e, m)
    }

    #[tokio::test]
    async fn apply_rewind_restores_and_compensates_on_write_failure() {
        let (store, sid, e, m) = setup_store();
        let fs = FakeFs::default();
        fs.files
            .lock()
            .unwrap()
            .insert("a.txt".into(), b"beta".to_vec());
        let discarded = [&e];
        // Normal rewind restores alpha and advances metadata.
        let out = apply_rewind(&store, &fs, &sid, &m, &discarded, None)
            .await
            .unwrap();
        assert_eq!(out.restored_files, 1);
        assert_eq!(fs.files.lock().unwrap().get("a.txt").unwrap(), b"alpha");
        assert_eq!(out.new_meta.leaf, None);

        // Restore state to beta, then inject a metadata failure: files roll back.
        fs.files
            .lock()
            .unwrap()
            .insert("a.txt".into(), b"beta".to_vec());
        *store.fail_meta_calls.lock().unwrap() = 1;
        let err = apply_rewind(&store, &fs, &sid, &m, &discarded, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("metadata update failed"), "{err}");
        assert_eq!(fs.files.lock().unwrap().get("a.txt").unwrap(), b"beta");

        // Inject a write failure on apply: nothing kept.
        *fs.fail_write.lock().unwrap() = Some("a.txt".into());
        let err = apply_rewind(&store, &fs, &sid, &m, &discarded, None)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("rewind failed"), "{err}");
        assert_eq!(fs.files.lock().unwrap().get("a.txt").unwrap(), b"beta");
        *fs.fail_write.lock().unwrap() = None;
    }

    #[tokio::test]
    async fn apply_rewind_reports_damaged_state_when_compensation_fails() {
        let (store, sid, e, m) = setup_store();
        let fs = FakeFs::default();
        fs.files
            .lock()
            .unwrap()
            .insert("a.txt".into(), b"beta".to_vec());
        // Apply succeeds, metadata fails once (so restore retry succeeds), but
        // every write during compensation fails after the first apply write.
        *store.fail_meta_forever.lock().unwrap() = true;
        // First write is the apply (write count 0 -> allowed); the next write
        // is compensation and fails.
        *fs.fail_write_count.lock().unwrap() = 0;
        // Use a wrapper that fails writes after the first successful write.
        struct FailAfterOne {
            inner: FakeFs,
            writes: Mutex<usize>,
        }
        impl FileOps for FailAfterOne {
            fn read(&self, rel: &str) -> Result<Option<Vec<u8>>, String> {
                self.inner.read(rel)
            }
            fn write(&self, rel: &str, data: &[u8]) -> Result<(), String> {
                let mut n = self.writes.lock().unwrap();
                *n += 1;
                if *n > 1 {
                    return Err("injected compensation write failure".into());
                }
                self.inner.write(rel, data)
            }
            fn remove(&self, rel: &str) -> Result<(), String> {
                self.inner.remove(rel)
            }
        }
        let fs = FailAfterOne {
            inner: fs,
            writes: Mutex::new(0),
        };
        let discarded = [&e];
        let err = apply_rewind(&store, &fs, &sid, &m, &discarded, None)
            .await
            .unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("may be damaged"), "{msg}");
        assert!(msg.contains("a.txt"), "{msg}");
    }
}
