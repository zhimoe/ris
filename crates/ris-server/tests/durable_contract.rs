//! M0/M1 durable runtime contract regression tests.
//!
//! Turns the four behaviors observed by `probe.py` into deterministic,
//! repeatable assertions covering HTTP -> Actor -> Store -> Restart recovery.

use futures::StreamExt;
use ris_client::RisClient;
use ris_core::AgentRuntime;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_protocol::*;
use ris_provider::{MockProvider, ScriptedTurn};
use ris_server::{run_with_listener, server_state};
use serde_json::json;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

struct TestServer {
    rt: Arc<AgentRuntime>,
    addr: SocketAddr,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(ws: &Path, data_dir: &Path, scripts: Vec<ScriptedTurn>) -> Self {
        let no_cfg = ws.join("none.toml");
        let mut cfg = RuntimeConfig::load(
            ws,
            &CliOverrides {
                provider: Some("mock".into()),
                model: Some("mock".into()),
                data_dir: Some(data_dir.display().to_string()),
                config_file: Some(no_cfg.display().to_string()),
                ..Default::default()
            },
        )
        .unwrap();
        cfg.sandbox.mode = ris_sandbox::SandboxMode::DangerFullAccess;
        cfg.agent.max_steps = 12;
        let mock = Arc::new(MockProvider::with_models(
            "mock",
            vec![
                ModelInfo::simple("mock", 128_000),
                ModelInfo::simple("mock-demo", 128_000),
            ],
        ));
        mock.push_turns(scripts);
        let rt = AgentRuntime::new_with_providers(cfg.clone(), vec![mock])
            .await
            .unwrap();
        let state = server_state(rt.clone(), None, cfg.workspace.clone(), None);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let _ = run_with_listener(state, listener).await;
        });
        Self { rt, addr, task }
    }

    fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    fn client(&self) -> RisClient {
        RisClient::new(self.base_url(), None)
    }

    /// Simulate an abrupt crash: abort the HTTP server and shut down runtime
    /// without waiting for in-flight work to finish normally.
    async fn crash(self) {
        self.task.abort();
        self.rt.shutdown().await;
    }
}

async fn wait_until<F>(client: &RisClient, sid: &SessionId, mut pred: F) -> SessionSnapshot
where
    F: FnMut(&SessionSnapshot) -> bool,
{
    for _ in 0..200 {
        let snap = client.snapshot(sid).await.unwrap();
        if pred(&snap) {
            return snap;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("timed out waiting for session condition");
}

#[tokio::test]
async fn m0_idempotency_same_key_reuses_turn_across_retries_and_restart() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let srv = TestServer::start(
        ws.path(),
        &data,
        vec![
            ScriptedTurn::text("first reply"),
            ScriptedTurn::text("should not run for duplicate"),
        ],
    )
    .await;
    let client = srv.client();
    let http = reqwest::Client::new();
    let base = srv.base_url();

    let sess_a = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sess_b = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();

    // 1. Same client_id + Idempotency-Key twice -> identical turn_id, only 1 turn executed.
    let body = json!({"text": "hello", "client_id": "idem-1", "mode": "start_or_reject"});
    let r1: SubmitOutcome = http
        .post(format!("{base}/v1/sessions/{}/messages", sess_a.meta.id))
        .header("Idempotency-Key", "idem-1")
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let snap1 = wait_until(&client, &sess_a.meta.id, |s| {
        !s.running && s.items.len() >= 2
    })
    .await;
    assert_eq!(snap1.items.len(), 2);

    let r2: SubmitOutcome = http
        .post(format!("{base}/v1/sessions/{}/messages", sess_a.meta.id))
        .header("Idempotency-Key", "idem-1")
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r1, r2, "duplicate request must return the original outcome");
    let snap2 = client.snapshot(&sess_a.meta.id).await.unwrap();
    assert_eq!(snap2.items.len(), 2, "duplicate request must not re-run");

    // 2. Same key with DIFFERENT payload -> 409 Conflict.
    let conflict_resp = http
        .post(format!("{base}/v1/sessions/{}/messages", sess_a.meta.id))
        .header("Idempotency-Key", "idem-1")
        .json(&json!({"text": "different", "client_id": "idem-1", "mode": "start_or_reject"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        conflict_resp.status().as_u16(),
        409,
        "same key with different payload must return 409"
    );

    // 3. Different session with the same key -> independent, succeeds with new turn_id.
    let rb: SubmitOutcome = http
        .post(format!("{base}/v1/sessions/{}/messages", sess_b.meta.id))
        .header("Idempotency-Key", "idem-1")
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_ne!(r1.turn_id(), rb.turn_id());

    // 4. Restart server -> retrying same key on sess_a still returns original outcome.
    srv.crash().await;
    let srv2 = TestServer::start(ws.path(), &data, vec![ScriptedTurn::text("unexpected")]).await;
    let base2 = srv2.base_url();
    let r3: SubmitOutcome = http
        .post(format!("{base2}/v1/sessions/{}/messages", sess_a.meta.id))
        .header("Idempotency-Key", "idem-1")
        .json(&body)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(r1, r3, "retry after restart must reuse persisted outcome");
    srv2.crash().await;
}

#[tokio::test]
async fn m0_crash_preserves_queue_and_invalidates_stale_approval() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let srv = TestServer::start(
        ws.path(),
        &data,
        vec![
            ScriptedTurn::new()
                .with_tool("shell", json!({"command": "echo hi || git reset --hard"}))
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text("after shell"),
        ],
    )
    .await;
    let client = srv.client();

    let sess = client
        .create_session(&CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = sess.meta.id.clone();

    client
        .submit(
            &sid,
            &SubmitRequest {
                text: "run shell".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();

    let waiting = wait_until(&client, &sid, |s| s.pending.approvals.len() == 1).await;
    let stale_approval_id = waiting.pending.approvals[0].request_id.clone();

    // Enqueue a follow-up while waiting for approval.
    let q_outcome = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "next step".into(),
                mode: SubmitMode::StartOrQueue,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(q_outcome.result(), SubmitResult::Queued);

    // Simulate crash & restart.
    srv.crash().await;
    let srv2 = TestServer::start(ws.path(), &data, vec![]).await;
    let client2 = srv2.client();

    let reloaded = client2.snapshot(&sid).await.unwrap();
    assert!(
        !reloaded.running,
        "interrupted turn must not remain running"
    );
    assert!(
        reloaded.pending.approvals.is_empty(),
        "stale approval must not remain pending after crash"
    );
    assert_eq!(
        reloaded.queue.followups.len(),
        1,
        "queued follow-up must survive restart"
    );
    assert_eq!(reloaded.queue.followups[0].text, "next step");

    // Trying to approve the stale request_id must be rejected with 409 Conflict.
    let err = client2
        .approve(&sid, &stale_approval_id, ApprovalChoice::AllowOnce)
        .await
        .unwrap_err();
    assert!(
        matches!(err, ris_client::ClientError::Busy(_)),
        "stale approval after restart must return 409 Conflict, got {err:?}"
    );
    srv2.crash().await;
}

#[tokio::test]
async fn m0_monotonic_seq_and_sse_resync_across_restart() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let srv = TestServer::start(ws.path(), &data, vec![ScriptedTurn::text("turn one")]).await;
    let client = srv.client();

    let sess = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sid = sess.meta.id.clone();
    client
        .submit(
            &sid,
            &SubmitRequest {
                text: "hello".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let before = wait_until(&client, &sid, |s| !s.running && s.items.len() >= 2).await;
    assert!(before.last_seq > 0);

    // Crash & restart.
    srv.crash().await;
    let srv2 = TestServer::start(ws.path(), &data, vec![ScriptedTurn::text("turn two")]).await;
    let client2 = srv2.client();

    let reloaded = client2.snapshot(&sid).await.unwrap();
    assert_eq!(
        reloaded.last_seq, before.last_seq,
        "last_seq must be preserved monotonically across restart"
    );

    client2
        .submit(
            &sid,
            &SubmitRequest {
                text: "hello again".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let after = wait_until(&client2, &sid, |s| {
        !s.running && s.items.len() > before.items.len()
    })
    .await;
    assert!(
        after.last_seq > before.last_seq,
        "new turn seq ({}) must exceed pre-restart seq ({})",
        after.last_seq,
        before.last_seq
    );

    // Client subscribing with pre-restart cursor immediately receives the new events.
    let mut stream = client2.open_events(&sid, before.last_seq).await.unwrap();
    let first = tokio::time::timeout(Duration::from_secs(2), stream.next())
        .await
        .expect("old cursor must receive new events promptly")
        .expect("stream ended")
        .expect("event decode error");
    assert!(first.seq > before.last_seq);

    // Client subscribing with a cursor ahead of last_seq receives ResyncRequired promptly.
    let mut future_stream = client2
        .open_events(&sid, after.last_seq + 100)
        .await
        .unwrap();
    let resync = tokio::time::timeout(Duration::from_secs(2), future_stream.next())
        .await
        .expect("future cursor must receive resync promptly")
        .expect("stream ended")
        .expect("event decode error");
    assert!(
        matches!(resync.payload, EventPayload::ResyncRequired { .. }),
        "expected ResyncRequired, got {:?}",
        resync.payload
    );
    srv2.crash().await;
}

#[tokio::test]
async fn m0_idle_actor_eviction_allows_more_than_64_sessions() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let srv = TestServer::start(ws.path(), &data, vec![]).await;
    let client = srv.client();

    let mut ids = Vec::new();
    for i in 0..70 {
        let snap = client
            .create_session(&CreateSessionRequest {
                title: Some(format!("session-{i}")),
                ..Default::default()
            })
            .await
            .unwrap_or_else(|e| panic!("failed to create session #{i}: {e}"));
        ids.push(snap.meta.id);
    }

    // Reload the very first session (which was evicted) losslessly.
    let first = client.snapshot(&ids[0]).await.unwrap();
    assert_eq!(first.meta.title, "session-0");

    // List still returns all 70 persisted sessions.
    let all = client.list_sessions().await.unwrap();
    assert_eq!(all.len(), 70);

    let diag = client.diagnostics().await.unwrap();
    assert!(
        diag.total_evictions >= 6,
        "expected >= 6 evictions, got {diag:?}"
    );
    assert_eq!(diag.total_persisted_sessions, 70);
    assert!(diag.resident_actors <= diag.max_resident_actors);
    let ready = client.ready().await.unwrap();
    assert_eq!(ready["ready"], true);
    srv.crash().await;
}

#[tokio::test]
async fn m1_idempotency_concurrency_and_header_body_matrix() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let srv = TestServer::start(
        ws.path(),
        &data,
        vec![
            ScriptedTurn::text("one"),
            ScriptedTurn::text("two"),
            ScriptedTurn::text("three"),
            ScriptedTurn::text("four"),
        ],
    )
    .await;
    let client = srv.client();
    let http = reqwest::Client::new();
    let base = srv.base_url();
    let sess = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sid = sess.meta.id.clone();

    // Concurrent identical requests with only Idempotency-Key header -> all return same turn_id.
    let mut futs = Vec::new();
    for _ in 0..5 {
        let h = http.clone();
        let url = format!("{base}/v1/sessions/{sid}/messages");
        futs.push(tokio::spawn(async move {
            h.post(url)
                .header("Idempotency-Key", "concurrent-key")
                .json(&json!({"text": "race", "mode": "start_or_reject"}))
                .send()
                .await
                .unwrap()
                .json::<SubmitOutcome>()
                .await
                .unwrap()
        }));
    }
    let mut outcomes = Vec::new();
    for f in futs {
        outcomes.push(f.await.unwrap());
    }
    let first_id = outcomes[0].turn_id().cloned().expect("started");
    for o in &outcomes {
        assert_eq!(o.turn_id(), Some(&first_id));
    }
    wait_until(&client, &sid, |s| !s.running && s.items.len() >= 2).await;

    // Header and body client_id disagree -> 400 Bad Request.
    let mismatch = http
        .post(format!("{base}/v1/sessions/{sid}/messages"))
        .header("Idempotency-Key", "header-k")
        .json(&json!({"text": "hi", "client_id": "body-k", "mode": "start_or_reject"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mismatch.status().as_u16(), 400);

    // Only client_id -> idempotent.
    let c1: SubmitOutcome = http
        .post(format!("{base}/v1/sessions/{sid}/messages"))
        .json(
            &json!({"text": "only client_id", "client_id": "cid-only", "mode": "start_or_reject"}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    wait_until(&client, &sid, |s| !s.running && s.items.len() >= 4).await;
    let c2: SubmitOutcome = http
        .post(format!("{base}/v1/sessions/{sid}/messages"))
        .json(
            &json!({"text": "only client_id", "client_id": "cid-only", "mode": "start_or_reject"}),
        )
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(c1, c2);

    // Neither key -> two distinct turns.
    let n1 = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "no key".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_until(&client, &sid, |s| !s.running && s.items.len() >= 6).await;
    let n2 = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "no key".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_ne!(n1.turn_id(), n2.turn_id());
    srv.crash().await;
}

#[tokio::test]
async fn m1_durable_enqueue_survives_cancel_and_queue_revision_control() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let srv = TestServer::start(
        ws.path(),
        &data,
        vec![
            ScriptedTurn::new()
                .with_tool(
                    "shell",
                    json!({"command": "echo first || git reset --hard"}),
                )
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text("ran after cancel"),
        ],
    )
    .await;
    let client = srv.client();
    let sess = client
        .create_session(&CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = sess.meta.id.clone();

    client
        .submit(
            &sid,
            &SubmitRequest {
                text: "trigger approval".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    wait_until(&client, &sid, |s| s.pending.approvals.len() == 1).await;

    // Enqueue a durable message and edit it with optimistic concurrency check.
    let q = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "initial durable".into(),
                mode: SubmitMode::Enqueue,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let qid = q.queue_id().unwrap().to_string();
    let snap = client.snapshot(&sid).await.unwrap();
    let rev = snap.queue.revision;

    // Wrong expected_revision -> 409 Conflict.
    let err = client
        .edit_queued(&sid, &qid, "bad rev", Some(rev + 99))
        .await
        .unwrap_err();
    assert!(matches!(err, ris_client::ClientError::Busy(_)));

    // Matching expected_revision -> succeeds.
    let updated = client
        .edit_queued(&sid, &qid, "edited durable", Some(rev))
        .await
        .unwrap();
    assert_eq!(updated.followups[0].text, "edited durable");

    // Cancel the active turn -> durable Enqueue item still runs automatically!
    client.cancel(&sid).await.unwrap();
    let done = wait_until(&client, &sid, |s| {
        !s.running
            && s.queue.followups.is_empty()
            && s.items.iter().any(|i| {
                matches!(&i.kind, ItemKind::AgentMessage { text } if text.contains("ran after cancel"))
            })
    })
    .await;
    assert!(done.queue.followups.is_empty());

    // Runs endpoint records both the cancelled run and the completed enqueue run.
    let runs = client.runs(&sid).await.unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].status, RunStatus::Cancelled);
    assert_eq!(runs[1].status, RunStatus::Completed);
    assert_eq!(runs[1].trigger, "enqueue");

    // Explicitly retry the cancelled run -> creates a 3rd run linked via parent_turn_id.
    let retried = client
        .retry_run(&sid, &runs[0].turn_id, false)
        .await
        .unwrap();
    assert_eq!(retried.result(), SubmitResult::Started);
    let runs2 = client.runs(&sid).await.unwrap();
    assert_eq!(runs2.len(), 3);
    assert_eq!(runs2[2].parent_turn_id.as_ref(), Some(&runs[0].turn_id));
    srv.crash().await;
}
