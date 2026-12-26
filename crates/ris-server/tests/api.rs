use futures::StreamExt;
use ris_core::AgentRuntime;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_core::provider::{MockProvider, ScriptItem, ScriptedTurn, StopReason};
use ris_server::{ServerState, run_server, run_with_listener, server_state};
use ris_wire::*;
use serde_json::json;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

async fn start(
    ws: &Path,
    scripts: Vec<ScriptedTurn>,
    token: Option<&str>,
) -> (Arc<AgentRuntime>, SocketAddr, Arc<MockProvider>) {
    let no_cfg = ws.join("none.toml");
    let mut cfg = RuntimeConfig::load(
        ws,
        &CliOverrides {
            provider: Some("mock".into()),
            model: Some("mock".into()),
            data_dir: Some(ws.join(".ris-data").display().to_string()),
            config_file: Some(no_cfg.display().to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;
    cfg.agent.max_steps = 12;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(scripts);
    let rt = AgentRuntime::new_with_providers(cfg.clone(), vec![mock.clone()])
        .await
        .unwrap();
    let state = server_state(
        rt.clone(),
        token.map(str::to_string),
        cfg.workspace.clone(),
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = run_with_listener(state, listener).await;
    });
    (rt, addr, mock)
}

async fn next_ev(stream: &mut EventStream) -> AgentEvent {
    tokio::time::timeout(Duration::from_secs(20), stream.next())
        .await
        .expect("timed out waiting for SSE event")
        .expect("SSE stream ended")
        .expect("SSE event error")
}

/// Collect events until TurnCompleted, auto-answering approvals with `approve`.
async fn drive_turn(
    client: &RisClient,
    sid: &SessionId,
    stream: &mut EventStream,
    approve: Option<ApprovalChoice>,
) -> (Vec<AgentEvent>, TurnCompletedInfo) {
    let mut events = Vec::new();
    loop {
        let ev = next_ev(stream).await;
        match &ev.payload {
            EventPayload::ApprovalRequested { request } => {
                let choice = approve.unwrap_or(ApprovalChoice::Deny);
                client
                    .approve(sid, &request.request_id, choice)
                    .await
                    .unwrap();
            }
            EventPayload::QuestionRequested { request } => {
                client
                    .answer_question(sid, &request.request_id, "auto answer")
                    .await
                    .unwrap();
            }
            EventPayload::TurnCompleted(info) => {
                let info = info.clone();
                events.push(ev);
                return (events, info);
            }
            _ => {}
        }
        events.push(ev);
    }
}

#[tokio::test]
async fn auth_html_health_and_workspace_root_enforcement() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(ws.path().join("sub")).unwrap();
    let (rt, addr, _mock) = start(ws.path(), vec![], Some("secret-token")).await;
    let base = format!("http://{addr}");

    // Public endpoints: HTML UI and health without a token.
    let page = reqwest::get(format!("{base}/")).await.unwrap();
    assert_eq!(page.status(), 200);
    let html = page.text().await.unwrap();
    assert!(html.contains("RIS"));
    assert!(html.contains("Permission required"));
    let health = reqwest::get(format!("{base}/healthz")).await.unwrap();
    assert_eq!(health.status(), 200);
    let health_json: serde_json::Value = health.json().await.unwrap();
    assert_eq!(health_json["status"], "ok");

    // /v1 requires the bearer token.
    let no_token = RisClient::new(&base, None);
    assert!(matches!(
        no_token.models().await,
        Err(ClientError::Unauthorized(_))
    ));
    let bad = RisClient::new(&base, Some("wrong".into()));
    assert!(matches!(
        bad.models().await,
        Err(ClientError::Unauthorized(_))
    ));
    let client = RisClient::new(&base, Some("secret-token".into()));
    let models = client.models().await.unwrap();
    assert_eq!(models.default_provider.as_deref(), Some("mock"));
    assert!(models.providers.iter().any(|p| p.id == "mock"));

    // Sessions can be created, but cwd cannot escape the workspace root.
    let ok = client
        .create_session(&CreateSessionRequest {
            cwd: Some("sub".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(ok.meta.cwd.ends_with("/sub"));
    let bad_cwd = client
        .create_session(&CreateSessionRequest {
            cwd: Some("/".into()),
            ..Default::default()
        })
        .await;
    assert!(
        matches!(bad_cwd, Err(ClientError::Status { status: 400, .. })),
        "{bad_cwd:?}"
    );
    let escape = client
        .create_session(&CreateSessionRequest {
            cwd: Some("../..".into()),
            ..Default::default()
        })
        .await;
    assert!(
        matches!(escape, Err(ClientError::Status { status: 400, .. })),
        "{escape:?}"
    );
    let sessions = client.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 1);
    rt.shutdown().await;
}

#[tokio::test]
async fn refuses_non_loopback_bind_without_token() {
    let ws = tempfile::tempdir().unwrap();
    let no_cfg = ws.path().join("none.toml");
    let cfg = RuntimeConfig::load(
        ws.path(),
        &CliOverrides {
            provider: Some("mock".into()),
            model: Some("mock".into()),
            data_dir: Some(ws.path().join(".ris-data").display().to_string()),
            config_file: Some(no_cfg.display().to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let rt =
        AgentRuntime::new_with_providers(cfg.clone(), vec![Arc::new(MockProvider::standard())])
            .await
            .unwrap();
    let state: Arc<ServerState> = server_state(rt.clone(), None, cfg.workspace.clone(), None);
    let err = run_server(state, "0.0.0.0:0").await.unwrap_err();
    assert!(err.contains("refusing to bind"), "{err}");
    rt.shutdown().await;
}

#[tokio::test]
async fn message_sse_approval_flow_and_busy_conflict() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool(
                "shell",
                json!({"command": "echo hello-web > web.txt || git reset --hard"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Done via the web API."),
    ];
    let (rt, addr, _mock) = start(ws.path(), scripts, None).await;
    let client = RisClient::new(format!("http://{addr}"), None);
    let snap = client
        .create_session(&CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut stream = client.open_events(&sid, snap.last_seq).await.unwrap();

    let outcome = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "write web.txt".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome.result(), SubmitResult::Started);

    // Wait for approval request, verify busy rejection while waiting, then allow once.
    let mut events = Vec::new();
    let mut approved = false;
    let done = loop {
        let ev = next_ev(&mut stream).await;
        match &ev.payload {
            EventPayload::ApprovalRequested { request } => {
                assert_eq!(request.tool, "shell");
                assert_eq!(request.provenance.stage, "destructive_command");
                let request_id = request.request_id.clone();
                let busy = client
                    .submit(
                        &sid,
                        &SubmitRequest {
                            text: "also do this".into(),
                            mode: SubmitMode::StartOrReject,
                            ..Default::default()
                        },
                    )
                    .await;
                assert!(
                    matches!(busy, Err(ClientError::Busy(_))),
                    "expected 409 busy, got {busy:?}"
                );
                events.push(ev);
                client
                    .approve(&sid, &request_id, ApprovalChoice::AllowOnce)
                    .await
                    .unwrap();
                approved = true;
            }
            EventPayload::TurnCompleted(info) => {
                let info = info.clone();
                events.push(ev);
                break info;
            }
            _ => events.push(ev),
        }
    };
    assert!(approved);
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("web.txt"))
            .unwrap()
            .trim(),
        "hello-web"
    );
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert!(
        seqs.windows(2).all(|w| w[1] > w[0]),
        "seq strictly increasing: {seqs:?}"
    );
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::ApprovalResolved {
            choice: Some(ApprovalChoice::AllowOnce),
            ..
        }
    )));
    assert!(events.iter().any(|e| matches!(&e.payload, EventPayload::ItemCompleted { item } if matches!(&item.kind, ItemKind::AgentMessage { text } if text == "Done via the web API."))));

    let snap = client.snapshot(&sid).await.unwrap();
    assert!(!snap.running);
    assert!(
        snap.items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::ToolCall { name, .. } if name == "shell"))
    );
    assert!(snap.meta.usage.output_tokens > 0);
    rt.shutdown().await;
}

#[tokio::test]
async fn sse_replay_after_seq_and_live_delivery() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![ScriptedTurn::text("one"), ScriptedTurn::text("two")];
    let (rt, addr, _mock) = start(ws.path(), scripts, None).await;
    let client = RisClient::new(format!("http://{addr}"), None);
    let snap = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sid = snap.meta.id.clone();

    // Turn 1 without an event stream: events are stored in the backlog.
    let out = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "first".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out.result(), SubmitResult::Started);
    // Wait for completion via snapshot polling.
    let mut snap2 = client.snapshot(&sid).await.unwrap();
    for _ in 0..100 {
        if !snap2.running {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
        snap2 = client.snapshot(&sid).await.unwrap();
    }
    assert!(!snap2.running);
    let last_seq = snap2.last_seq;
    assert!(last_seq >= 6);

    // Replay the last two events using after_seq.
    let mut replay = client.open_events(&sid, last_seq - 2).await.unwrap();
    let e1 = next_ev(&mut replay).await;
    let e2 = next_ev(&mut replay).await;
    assert_eq!(e1.seq, last_seq - 1);
    assert_eq!(e2.seq, last_seq);

    // Live delivery after replay on the same connection.
    let mut live = client.open_events(&sid, last_seq).await.unwrap();
    client
        .submit(
            &sid,
            &SubmitRequest {
                text: "second".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let mut saw_turn_start = false;
    let mut done = false;
    while !done {
        let ev = next_ev(&mut live).await;
        assert!(ev.seq > last_seq, "live event should be new: {}", ev.seq);
        if matches!(ev.payload, EventPayload::TurnStarted { .. }) {
            saw_turn_start = true;
        }
        if let EventPayload::TurnCompleted(info) = &ev.payload {
            assert_eq!(info.status, TurnStatus::Completed);
            done = true;
        }
    }
    assert!(saw_turn_start);
    rt.shutdown().await;
}

#[tokio::test]
async fn rewind_fork_mode_model_and_queue_endpoints() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "a.txt", "content": "v1\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("wrote v1"),
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "a.txt", "content": "v2\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("wrote v2"),
        ScriptedTurn::text("forked branch answer"),
    ];
    let (rt, addr, _mock) = start(ws.path(), scripts, None).await;
    let client = RisClient::new(format!("http://{addr}"), None);
    let snap = client
        .create_session(&CreateSessionRequest {
            mode: Some(PermissionMode::AcceptEdits),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut stream = client.open_events(&sid, snap.last_seq).await.unwrap();
    for text in ["first", "second"] {
        client
            .submit(
                &sid,
                &SubmitRequest {
                    text: text.into(),
                    mode: SubmitMode::StartOrReject,
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let (_e, info) = drive_turn(&client, &sid, &mut stream, None).await;
        assert_eq!(info.status, TurnStatus::Completed, "{:?}", info.error);
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "v2\n"
    );

    // Rewind to before "second".
    let snap = client.snapshot(&sid).await.unwrap();
    let second_user = snap
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "second"))
        .unwrap();
    let rewound = client
        .rewind(&sid, &EntryId::from(second_user.id.0.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "v1\n"
    );
    assert!(
        !rewound
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "second"))
    );

    // Fork creates a new independent session.
    let forked = client.fork(&sid).await.unwrap();
    assert_ne!(forked.meta.id, sid);
    assert_eq!(forked.meta.parent, Some(sid.clone()));
    assert!(
        forked
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::AgentMessage { text } if text == "wrote v1"))
    );

    // Mode and model switches.
    client
        .set_mode(&forked.meta.id, PermissionMode::Plan)
        .await
        .unwrap();
    assert_eq!(
        client.snapshot(&forked.meta.id).await.unwrap().meta.mode,
        PermissionMode::Plan
    );
    client
        .set_model(&forked.meta.id, "mock", "mock")
        .await
        .unwrap();
    let bad_model = client
        .set_model(&forked.meta.id, "mock", "does-not-exist")
        .await;
    assert!(
        matches!(bad_model, Err(ClientError::Status { status: 400, .. })),
        "{bad_model:?}"
    );

    // Delete session; subsequent lookups 404.
    client.delete_session(&sid).await.unwrap();
    assert!(matches!(
        client.snapshot(&sid).await,
        Err(ClientError::NotFound(_))
    ));
    rt.shutdown().await;
}

#[tokio::test]
async fn queue_over_http_can_be_listed_in_snapshot_and_removed() {
    let ws = tempfile::tempdir().unwrap();
    let first = ScriptedTurn {
        items: vec![
            ScriptItem::Delay(250),
            ScriptItem::Text("first done".into()),
        ],
        ..Default::default()
    };
    let scripts = vec![first, ScriptedTurn::text("should not run")];
    let (rt, addr, mock) = start(ws.path(), scripts, None).await;
    let client = RisClient::new(format!("http://{addr}"), None);
    let snap = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut stream = client.open_events(&sid, snap.last_seq).await.unwrap();
    client
        .submit(
            &sid,
            &SubmitRequest {
                text: "start".into(),
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let queued = client
        .submit(
            &sid,
            &SubmitRequest {
                text: "later".into(),
                mode: SubmitMode::StartOrQueue,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(queued.result(), SubmitResult::Queued);
    let queue_id = queued.queue_id().unwrap().to_string();
    let snap_q = client.snapshot(&sid).await.unwrap();
    assert_eq!(snap_q.queue.followups.len(), 1);
    assert_eq!(snap_q.queue.followups[0].text, "later");
    client.remove_queued(&sid, &queue_id).await.unwrap();
    let (_events, info) = drive_turn(&client, &sid, &mut stream, None).await;
    assert_eq!(info.status, TurnStatus::Completed);
    let snap_end = client.snapshot(&sid).await.unwrap();
    assert!(snap_end.queue.followups.is_empty());
    assert_eq!(
        mock.requests().len(),
        1,
        "removed follow-up must not run a second turn"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn invalid_session_ids_return_400_and_leave_external_files_untouched() {
    let ws = tempfile::tempdir().unwrap();
    let sentinel = ws.path().join("sentinel.txt");
    std::fs::write(&sentinel, "safe").unwrap();
    let (rt, addr, _mock) = start(ws.path(), vec![], None).await;
    let http = reqwest::Client::new();

    for bad_id in ["..%2F..%2Foutside", ".hidden", "-leading", "bad.dot"] {
        let url = format!("http://{addr}/v1/sessions/{bad_id}");
        let del = http.delete(&url).send().await.unwrap();
        assert_eq!(
            del.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "DELETE {bad_id} should return 400"
        );
        let get = http.get(&url).send().await.unwrap();
        assert_eq!(
            get.status(),
            reqwest::StatusCode::BAD_REQUEST,
            "GET {bad_id} should return 400"
        );
    }
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "safe");
    rt.shutdown().await;
}

#[tokio::test]
async fn new_v1_and_mote_compat_endpoints_and_headers() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![ScriptedTurn::text("hello from prompt")];
    let (rt, addr, _mock) = start(ws.path(), scripts, Some("tok123")).await;
    let client = RisClient::new(format!("http://{addr}"), Some("tok123".into()));
    let http = reqwest::Client::new();

    // Create session & verify effort, rename, changes, usage, queue, metrics, security headers.
    let snap = client
        .create_session(&CreateSessionRequest::default())
        .await
        .unwrap();
    let sid = snap.meta.id.clone();

    let eff = client.set_effort(&sid, Some("medium")).await.unwrap();
    assert_eq!(eff.as_deref(), Some("medium"));
    client.rename_session(&sid, "Auth Audit").await.unwrap();
    assert_eq!(
        client.snapshot(&sid).await.unwrap().meta.title,
        "Auth Audit"
    );
    assert!(client.session_changes(&sid).await.unwrap().is_empty());
    assert!(client.goal_status(&sid).await.unwrap().is_none());

    // Security headers + X-Request-ID echo + /metrics auth gate.
    let unauth_metrics = http
        .get(format!("http://{addr}/metrics"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth_metrics.status(), reqwest::StatusCode::UNAUTHORIZED);
    let metrics = http
        .get(format!("http://{addr}/metrics"))
        .header("Authorization", "Bearer tok123")
        .header("X-Request-ID", "trace-abc-123")
        .send()
        .await
        .unwrap();
    assert_eq!(metrics.status(), reqwest::StatusCode::OK);
    assert_eq!(
        metrics.headers().get("x-request-id").unwrap(),
        "trace-abc-123"
    );
    assert_eq!(
        metrics.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(metrics.headers().get("x-frame-options").unwrap(), "DENY");
    assert!(
        metrics
            .text()
            .await
            .unwrap()
            .contains("ris_resident_actors")
    );

    // Mote compat `/api/v1/sessions/{id}/prompt` accepts `{prompt, queue_mode}`.
    let mote_resp = http
        .post(format!("http://{addr}/api/v1/sessions/{sid}/prompt"))
        .header("Authorization", "Bearer tok123")
        .json(&json!({"prompt": "hi", "queue_mode": "reject"}))
        .send()
        .await
        .unwrap();
    assert_eq!(mote_resp.status(), reqwest::StatusCode::OK);
    let mote_body: serde_json::Value = mote_resp.json().await.unwrap();
    assert_eq!(mote_body["result"], "started");
    rt.shutdown().await;
}

#[tokio::test]
async fn a2a_auth_discovery_send_and_get() {
    let w = tempfile::tempdir().unwrap();
    let (rt, _, _) = start(
        w.path(),
        vec![ScriptedTurn::text("task-result")],
        Some("test-token"),
    )
    .await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let root = format!("http://{}", listener.local_addr().unwrap());
    let state = server_state(rt, Some("test-token".into()), w.path().to_owned(), None);
    let app = ris_server::build_router_with_a2a(state, Some(&root));
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let c = reqwest::Client::builder()
        .timeout(Duration::from_secs(6))
        .build()
        .unwrap();
    let card: serde_json::Value = c
        .get(format!("{root}/.well-known/agent-card.json"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let url = card["supportedInterfaces"][0]["url"].as_str().unwrap();
    let msg = json!({"id":1,"jsonrpc":"2.0","method":"SendMessage","params":{"message":{"role":"ROLE_USER","messageId":"one","parts":[{"text":"hello"}]}}});
    let unauth = c.post(url).json(&msg).send().await.unwrap();
    assert_eq!(unauth.status(), 401);
    assert!(unauth.headers().contains_key("x-request-id"));
    assert_eq!(
        unauth.headers().get("x-content-type-options").unwrap(),
        "nosniff"
    );
    assert_eq!(unauth.headers().get("x-frame-options").unwrap(), "DENY");
    // Push notifications are rejected with A2A standard -32003.
    let push_resp: serde_json::Value = c
        .post(url)
        .bearer_auth("test-token")
        .json(&json!({
            "id": 99,
            "jsonrpc": "2.0",
            "method": "SendMessage",
            "params": {
                "message": {"role": "ROLE_USER", "messageId": "push-1", "parts": [{"text": "hi"}]},
                "configuration": {"taskPushNotificationConfig": {"url": "https://example.invalid/hook"}}
            }
        }))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(push_resp["error"]["code"], -32003);
    let response: serde_json::Value = c
        .post(url)
        .bearer_auth("test-token")
        .json(&msg)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let task = &response["result"]["task"];
    assert_eq!(
        task["artifacts"][0]["parts"][0]["text"], "task-result",
        "{response}"
    );
    let response: serde_json::Value = c
        .post(url)
        .bearer_auth("test-token")
        .json(&json!({"id":2,"jsonrpc":"2.0","method":"GetTask","params":{"id":task["id"]}}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(&response["result"], task);
}
