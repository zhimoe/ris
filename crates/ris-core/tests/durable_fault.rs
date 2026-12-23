//! M1 fault-injection tests: verify storage failures never return success or
//! start unpersisted work.

use async_trait::async_trait;
use ris_core::AgentRuntime;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_core::provider::MockProvider;
use ris_core::store::{
    JsonlStore, LoadedSession, SessionEntry, SessionRuntimeState, SessionStore, StoreError,
};
use ris_wire::*;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

struct FailingCommitStore {
    inner: JsonlStore,
    fail_commit: AtomicBool,
}

#[async_trait]
impl SessionStore for FailingCommitStore {
    async fn create(&self, meta: SessionMeta) -> Result<(), StoreError> {
        self.inner.create(meta).await
    }
    async fn load(&self, id: &SessionId) -> Result<LoadedSession, StoreError> {
        self.inner.load(id).await
    }
    async fn list(&self) -> Result<Vec<SessionSummary>, StoreError> {
        self.inner.list().await
    }
    async fn append_entry(
        &self,
        id: &SessionId,
        entry: SessionEntry,
        meta: &SessionMeta,
    ) -> Result<(), StoreError> {
        self.inner.append_entry(id, entry, meta).await
    }
    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), StoreError> {
        self.inner.update_meta(meta).await
    }
    async fn delete(&self, id: &SessionId) -> Result<(), StoreError> {
        self.inner.delete(id).await
    }
    async fn put_blob(&self, id: &SessionId, hash: &str, data: &[u8]) -> Result<(), StoreError> {
        self.inner.put_blob(id, hash, data).await
    }
    async fn get_blob(&self, id: &SessionId, hash: &str) -> Result<Option<Vec<u8>>, StoreError> {
        self.inner.get_blob(id, hash).await
    }
    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<PathBuf, StoreError> {
        self.inner.write_spill(id, name, data).await
    }
    async fn load_runtime_state(&self, id: &SessionId) -> Result<SessionRuntimeState, StoreError> {
        self.inner.load_runtime_state(id).await
    }
    async fn save_runtime_state(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
    ) -> Result<(), StoreError> {
        self.inner.save_runtime_state(id, state).await
    }
    async fn append_event(&self, id: &SessionId, event: &AgentEvent) -> Result<(), StoreError> {
        self.inner.append_event(id, event).await
    }
    async fn load_events(
        &self,
        id: &SessionId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<AgentEvent>, StoreError> {
        self.inner.load_events(id, after_seq, limit).await
    }
    async fn commit_submission(
        &self,
        id: &SessionId,
        state: &SessionRuntimeState,
        events: &[AgentEvent],
    ) -> Result<(), StoreError> {
        if self.fail_commit.load(Ordering::SeqCst) {
            return Err(StoreError::Io("injected disk full".into()));
        }
        self.inner.commit_submission(id, state, events).await
    }
}

#[tokio::test]
async fn m1_fault_injection_commit_failure_does_not_return_success() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let no_cfg = ws.path().join("none.toml");
    let cfg = RuntimeConfig::load(
        ws.path(),
        &CliOverrides {
            provider: Some("mock".into()),
            model: Some("mock".into()),
            data_dir: Some(data.display().to_string()),
            config_file: Some(no_cfg.display().to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let store = Arc::new(FailingCommitStore {
        inner: JsonlStore::new(data),
        fail_commit: AtomicBool::new(true),
    });
    let rt = AgentRuntime::new_with_store(cfg, vec![Arc::new(MockProvider::standard())], store)
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest::default())
        .await
        .unwrap();
    let err = rt
        .submit(
            &snap.meta.id,
            SubmitRequest {
                text: "must fail on disk error".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err, ris_core::RuntimeError::Storage(_)),
        "expected storage error, got {err:?}"
    );
    let after = rt.snapshot(&snap.meta.id).await.unwrap();
    assert!(!after.running, "failed commit must not start turn");
    assert!(rt.runs(&snap.meta.id).await.unwrap().is_empty());
    rt.shutdown().await;
}
