use ris_core::config::CliOverrides;
use ris_core::hooks::HookConfig;
use ris_core::shared::EventSubscription;
use ris_core::{AgentRuntime, RuntimeConfig, RuntimeError};
use ris_protocol::*;
use ris_provider::{MockProvider, ProviderError, ScriptItem, ScriptedTurn};
use ris_store::SessionStore;
use serde_json::json;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

async fn setup_with_models(
    ws: &Path,
    scripts: Vec<ScriptedTurn>,
    models: Vec<ModelInfo>,
    tweak: impl FnOnce(&mut RuntimeConfig),
) -> (Arc<AgentRuntime>, Arc<MockProvider>) {
    let no_cfg = ws.join("no-such-config.toml");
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
    cfg.sandbox.mode = ris_sandbox::SandboxMode::DangerFullAccess;
    cfg.agent.max_steps = 16;
    tweak(&mut cfg);
    let mock = Arc::new(MockProvider::with_models("mock", models));
    mock.push_turns(scripts);
    let rt = AgentRuntime::new_with_providers(cfg, vec![mock.clone()])
        .await
        .unwrap();
    (rt, mock)
}

async fn setup(ws: &Path, scripts: Vec<ScriptedTurn>) -> (Arc<AgentRuntime>, Arc<MockProvider>) {
    setup_with_models(
        ws,
        scripts,
        vec![ModelInfo::simple("mock", 128_000)],
        |_| {},
    )
    .await
}

async fn new_session(rt: &Arc<AgentRuntime>, mode: PermissionMode) -> SessionSnapshot {
    rt.create_session(CreateSessionRequest {
        mode: Some(mode),
        ..Default::default()
    })
    .await
    .unwrap()
}

async fn next_event(sub: &mut EventSubscription) -> AgentEvent {
    if let Some(ev) = sub.next_replay() {
        return ev;
    }
    tokio::time::timeout(Duration::from_secs(20), sub.recv())
        .await
        .expect("timed out waiting for agent event")
        .expect("event stream closed")
}

async fn collect_turn(sub: &mut EventSubscription) -> (Vec<AgentEvent>, TurnCompletedInfo) {
    let mut events = Vec::new();
    loop {
        let ev = next_event(sub).await;
        let done = if let EventPayload::TurnCompleted(info) = &ev.payload {
            Some(info.clone())
        } else {
            None
        };
        events.push(ev);
        if let Some(info) = done {
            return (events, info);
        }
    }
}

async fn collect_until_approval(sub: &mut EventSubscription) -> (Vec<AgentEvent>, ApprovalRequest) {
    let mut events = Vec::new();
    loop {
        let ev = next_event(sub).await;
        let req = if let EventPayload::ApprovalRequested { request } = &ev.payload {
            Some(request.clone())
        } else {
            None
        };
        events.push(ev);
        if let Some(r) = req {
            return (events, r);
        }
    }
}

/// 6000 chars split across 60 lines. A single 6000-char line would be
/// truncated to 2000 chars by the `read` tool, leaving the context estimate
/// too close to the compaction threshold and dependent on global skills.
fn big_file_contents() -> String {
    vec!["x".repeat(100); 60].join("\n")
}

fn submit_req(text: &str) -> SubmitRequest {
    SubmitRequest {
        text: text.into(),
        mode: SubmitMode::StartOrReject,
        ..Default::default()
    }
}

fn item_events(events: &[AgentEvent]) -> Vec<&Item> {
    events
        .iter()
        .filter_map(|e| match &e.payload {
            EventPayload::ItemCompleted { item } => Some(item),
            _ => None,
        })
        .collect()
}

fn tool_calls(snapshot: &SessionSnapshot) -> Vec<&Item> {
    snapshot
        .items
        .iter()
        .filter(|i| matches!(i.kind, ItemKind::ToolCall { .. }))
        .collect()
}

#[tokio::test]
async fn text_turn_lifecycle_persistence_and_context_shape() {
    let ws = tempfile::tempdir().unwrap();
    let usage = Usage {
        input_tokens: 12,
        output_tokens: 7,
        ..Default::default()
    };
    let script = ScriptedTurn::text("Hello **world**")
        .with_thinking("let me think")
        .with_usage(usage);
    let (rt, mock) = setup(ws.path(), vec![script]).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    let out = rt.submit(&sid, submit_req("Hi")).await.unwrap();
    assert_eq!(out.result, SubmitResult::Started);
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert_eq!(done.usage, usage);
    assert!(done.error.is_none());

    // Sequences are monotonic and ItemStarted precedes ItemCompleted.
    let seqs: Vec<u64> = events.iter().map(|e| e.seq).collect();
    assert!(seqs.windows(2).all(|w| w[1] > w[0]));
    let completed = item_events(&events);
    let kinds: Vec<&str> = completed.iter().map(|i| i.type_name()).collect();
    assert_eq!(kinds, vec!["user_message", "reasoning", "agent_message"]);
    assert!(events.iter().any(|e| matches!(&e.payload, EventPayload::ItemDelta { delta: ItemDelta::Text { delta }, .. } if delta == "Hello **world**")));
    let reasoning = completed[1];
    match &reasoning.kind {
        ItemKind::Reasoning {
            text,
            signature,
            model,
            ..
        } => {
            assert_eq!(text, "let me think");
            assert!(signature.is_none());
            assert_eq!(model.as_deref(), Some("mock"));
        }
        _ => panic!("expected reasoning"),
    }
    let agent = completed[2];
    match &agent.kind {
        ItemKind::AgentMessage { text } => assert_eq!(text, "Hello **world**"),
        _ => panic!(),
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::ContextUsage { .. }))
    );

    let snap = rt.snapshot(&sid).await.unwrap();
    assert_eq!(snap.items.len(), 3);
    assert_eq!(snap.meta.usage, usage);
    assert_eq!(snap.meta.leaf, Some(EntryId::from(agent.id.0.clone())));
    assert!(!snap.running);

    // Request shape: system prompt, tools, user message.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].system[0].contains("You are Ris"));
    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    for expected in [
        "read",
        "write",
        "edit",
        "shell",
        "grep",
        "glob",
        "task",
        "update_plan",
    ] {
        assert!(
            tool_names.contains(&expected),
            "missing tool {expected} in {tool_names:?}"
        );
    }
    assert_eq!(reqs[0].messages.last().unwrap().text_content(), "Hi");

    // Reload from disk in a fresh runtime: items and metadata persist.
    let (rt2, _) = setup(ws.path(), vec![]).await;
    let snap2 = rt2.snapshot(&sid).await.unwrap();
    assert_eq!(snap2.items, snap.items);
    assert_eq!(snap2.meta.usage, usage);
}

#[tokio::test]
async fn tool_loop_write_read_and_tool_history_roundtrip() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool(
                "write",
                json!({"path": "hello.txt", "content": "hello ris\n"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::new()
            .with_tool("read", json!({"path": "hello.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Done: wrote and read hello.txt."),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("create hello.txt"))
        .await
        .unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("hello.txt")).unwrap(),
        "hello ris\n"
    );

    let completed = item_events(&events);
    let calls: Vec<&Item> = completed
        .iter()
        .copied()
        .filter(|i| matches!(i.kind, ItemKind::ToolCall { .. }))
        .collect();
    assert_eq!(calls.len(), 2);
    match &calls[0].kind {
        ItemKind::ToolCall {
            name,
            output,
            presentation,
            file_changes,
            ..
        } => {
            assert_eq!(name, "write");
            assert!(output.as_deref().unwrap().contains("Wrote"));
            let p = presentation.as_ref().unwrap();
            assert_eq!(p.kind, ToolKind::Edit);
            assert!(p.diff.as_deref().unwrap().contains("+hello ris"));
            assert_eq!(file_changes.len(), 1);
            assert!(file_changes[0].before_hash.is_none());
            assert!(file_changes[0].after_hash.is_some());
        }
        _ => panic!(),
    }
    assert_eq!(calls[0].status, ItemStatus::Completed);
    match &calls[1].kind {
        ItemKind::ToolCall { name, output, .. } => {
            assert_eq!(name, "read");
            assert!(output.as_deref().unwrap().contains("1| hello ris"));
        }
        _ => panic!(),
    }

    // The second model request must contain an assistant tool_use followed by a
    // user tool_result in the same message.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    let msgs = &reqs[1].messages;
    let assistant_idx = msgs
        .iter()
        .position(|m| m.role == Role::Assistant)
        .expect("assistant tool_use");
    assert!(
        msgs[assistant_idx]
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolUse { name, .. } if name == "write"))
    );
    let next = &msgs[assistant_idx + 1];
    assert_eq!(next.role, Role::User);
    assert!(next.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, is_error: false, .. } if content.contains("Wrote `hello.txt`"))));
    // Third request contains both tool exchanges then the final answer.
    assert!(reqs[2].messages.iter().any(|m| m.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, .. } if content.contains("1| hello ris")))));

    let snap = rt.snapshot(&sid).await.unwrap();
    assert_eq!(tool_calls(&snap).len(), 2);
    assert_eq!(snap.items.last().unwrap().type_name(), "agent_message");
}

#[tokio::test]
async fn approval_allow_once_allow_session_and_deny() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo hi > approved.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Ran the command."),
    ];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("run it")).await.unwrap();
    let (mut events, req) = collect_until_approval(&mut sub).await;
    assert_eq!(req.tool, "shell");
    assert_eq!(req.provenance.stage, "mode_default");
    assert!(req.summary.contains("echo hi > approved.txt"));
    rt.approve(&sid, req.request_id.clone(), ApprovalChoice::AllowOnce)
        .await
        .unwrap();
    let (rest, done) = collect_turn(&mut sub).await;
    events.extend(rest);
    assert_eq!(done.status, TurnStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("approved.txt"))
            .unwrap()
            .trim(),
        "hi"
    );
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::ApprovalResolved {
            choice: Some(ApprovalChoice::AllowOnce),
            ..
        }
    )));

    // AllowSession for an exact call: two identical calls trigger one approval only.
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo x >> session.txt"}))
            .with_tool("shell", json!({"command": "echo x >> session.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("ran twice"),
    ];
    let ws2 = tempfile::tempdir().unwrap();
    let (rt2, _) = setup(ws2.path(), scripts).await;
    let snap2 = new_session(&rt2, PermissionMode::Default).await;
    let sid2 = snap2.meta.id.clone();
    let mut sub2 = rt2.subscribe(&sid2, None).await.unwrap();
    rt2.submit(&sid2, submit_req("run twice")).await.unwrap();
    let (_e, req) = collect_until_approval(&mut sub2).await;
    rt2.approve(&sid2, req.request_id, ApprovalChoice::AllowSession)
        .await
        .unwrap();
    let (rest, done) = collect_turn(&mut sub2).await;
    assert_eq!(done.status, TurnStatus::Completed);
    let approval_count = _e
        .iter()
        .chain(rest.iter())
        .filter(|e| matches!(e.payload, EventPayload::ApprovalRequested { .. }))
        .count();
    assert_eq!(
        approval_count, 1,
        "second identical call should use the session grant"
    );
    assert_eq!(
        std::fs::read_to_string(ws2.path().join("session.txt")).unwrap(),
        "x\nx\n"
    );

    // Deny: tool never runs; model receives an error tool result.
    let ws3 = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo nope > denied.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Understood, not running it."),
    ];
    let (rt3, mock3) = setup(ws3.path(), scripts).await;
    let snap3 = new_session(&rt3, PermissionMode::Default).await;
    let sid3 = snap3.meta.id.clone();
    let mut sub3 = rt3.subscribe(&sid3, None).await.unwrap();
    rt3.submit(&sid3, submit_req("try")).await.unwrap();
    let (_e, req) = collect_until_approval(&mut sub3).await;
    rt3.approve(&sid3, req.request_id, ApprovalChoice::Deny)
        .await
        .unwrap();
    let (rest, done) = collect_turn(&mut sub3).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert!(!ws3.path().join("denied.txt").exists());
    let snap3 = rt3.snapshot(&sid3).await.unwrap();
    let call = tool_calls(&snap3)[0];
    assert_eq!(call.status, ItemStatus::Denied);
    match &call.kind {
        ItemKind::ToolCall {
            output, is_error, ..
        } => {
            assert!(output.as_deref().unwrap().contains("User denied"));
            assert!(*is_error);
        }
        _ => panic!(),
    }
    let second = &mock3.requests()[1];
    assert!(second.messages.iter().any(|m| m.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, is_error: true, .. } if content.contains("User denied")))));
    assert!(
        rest.iter()
            .any(|e| matches!(e.payload, EventPayload::TurnCompleted(_)))
    );
}

#[tokio::test]
async fn steering_followup_queue_and_remove() {
    let ws = tempfile::tempdir().unwrap();
    let first = ScriptedTurn {
        items: vec![
            ScriptItem::Delay(200),
            ScriptItem::Text("first answer".into()),
        ],
        ..Default::default()
    };
    let scripts = vec![
        first,
        ScriptedTurn::text("ack steer"),
        ScriptedTurn::text("ack followup"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(&sid, submit_req("start")).await.unwrap();
    let steered = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "change plan".into(),
                mode: SubmitMode::StartOrSteer,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(steered.result, SubmitResult::Steered);
    let queued = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "later".into(),
                mode: SubmitMode::StartOrQueue,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(queued.result, SubmitResult::Queued);
    let queued2 = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "remove me".into(),
                mode: SubmitMode::StartOrQueue,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    rt.remove_queued(&sid, queued2.queue_id.as_ref().unwrap())
        .await
        .unwrap();
    let rejected = rt.submit(&sid, submit_req("busy?")).await.unwrap();
    assert_eq!(rejected.result, SubmitResult::Rejected);

    // Two turns: the steered turn, then the queued follow-up.
    let (events1, done1) = collect_turn(&mut sub).await;
    assert_eq!(done1.status, TurnStatus::Completed);
    let (events2, done2) = collect_turn(&mut sub).await;
    assert_eq!(done2.status, TurnStatus::Completed);
    let all: Vec<AgentEvent> = events1.into_iter().chain(events2).collect();

    let user_texts: Vec<String> = item_events(&all)
        .iter()
        .filter_map(|i| {
            if let ItemKind::UserMessage { text, .. } = &i.kind {
                Some(text.clone())
            } else {
                None
            }
        })
        .collect();
    assert_eq!(user_texts, vec!["start", "change plan", "later"]);
    assert_eq!(
        all.iter()
            .filter(|e| matches!(e.payload, EventPayload::InputInjected { .. }))
            .count(),
        1
    );
    assert_eq!(
        all.iter()
            .filter(|e| matches!(e.payload, EventPayload::TurnStarted { .. }))
            .count(),
        2
    );

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(
        reqs[1].messages.last().unwrap().text_content(),
        "change plan"
    );
    assert_eq!(reqs[2].messages.last().unwrap().text_content(), "later");
    assert!(
        reqs.iter()
            .all(|r| r.messages.iter().all(|m| m.text_content() != "remove me"))
    );
    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(snap.queue.followups.is_empty());
    assert!(snap.queue.steering.is_empty());
    assert!(!snap.running);
}

#[tokio::test]
async fn cancel_mid_stream_keeps_partial_text() {
    let ws = tempfile::tempdir().unwrap();
    let script = ScriptedTurn {
        items: vec![
            ScriptItem::Thinking("hmm".into()),
            ScriptItem::Text("partial answer".into()),
            ScriptItem::Delay(2000),
        ],
        ..Default::default()
    };
    let (rt, _) = setup(ws.path(), vec![script]).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("go")).await.unwrap();
    let mut events = Vec::new();
    loop {
        let ev = next_event(&mut sub).await;
        let saw_text = matches!(
            &ev.payload,
            EventPayload::ItemDelta {
                delta: ItemDelta::Text { .. },
                ..
            }
        );
        events.push(ev);
        if saw_text {
            break;
        }
    }
    rt.cancel(&sid).await.unwrap();
    let (rest, done) = collect_turn(&mut sub).await;
    events.extend(rest);
    assert_eq!(done.status, TurnStatus::Cancelled);
    let completed = item_events(&events);
    let agent = completed
        .iter()
        .find(|i| matches!(i.kind, ItemKind::AgentMessage { .. }))
        .expect("partial agent message persisted");
    match &agent.kind {
        ItemKind::AgentMessage { text } => assert_eq!(text, "partial answer"),
        _ => panic!(),
    }
    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(!snap.running);
    assert!(
        snap.items.iter().any(
            |i| matches!(&i.kind, ItemKind::AgentMessage { text } if text == "partial answer")
        )
    );
}

#[tokio::test]
async fn cancel_during_tool_kills_process_and_pairs_tool_results() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "sleep 5"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("after cancel"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Yolo).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("sleep")).await.unwrap();
    loop {
        let ev = next_event(&mut sub).await;
        if let EventPayload::ItemStarted { item } = &ev.payload
            && matches!(item.kind, ItemKind::ToolCall { .. })
        {
            break;
        }
    }
    tokio::time::sleep(Duration::from_millis(80)).await;
    let started = Instant::now();
    rt.cancel(&sid).await.unwrap();
    let (_events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "cancel should terminate the process quickly"
    );

    let snap = rt.snapshot(&sid).await.unwrap();
    let call = tool_calls(&snap)[0];
    assert_eq!(call.status, ItemStatus::Cancelled);
    match &call.kind {
        ItemKind::ToolCall {
            output, is_error, ..
        } => {
            assert!(output.as_deref().unwrap().contains("cancelled"));
            assert!(*is_error);
        }
        _ => panic!(),
    }

    // The next turn must see a valid tool_use / tool_result pair.
    rt.submit(&sid, submit_req("again")).await.unwrap();
    let (_ev, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    let second = &mock.requests()[1];
    let idx = second
        .messages
        .iter()
        .position(|m| {
            m.content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolUse { .. }))
        })
        .expect("tool_use present");
    let next = &second.messages[idx + 1];
    assert!(next.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, is_error: true, .. } if content.contains("cancelled"))));
}

#[tokio::test]
async fn auto_compaction_summarizes_and_replays_summary_plus_suffix() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("big.txt"), big_file_contents()).unwrap();
    let summary = "## Goal\nInspect big.txt for the user.\n## Progress\nRead big.txt (6000 chars of x).\n## Next step\nAnswer the second request.";
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("read", json!({"path": "big.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done with big file"),
        ScriptedTurn::text(summary),
        ScriptedTurn::text("second answer"),
    ];
    let (rt, mock) = setup_with_models(
        ws.path(),
        scripts,
        vec![ModelInfo::simple("mock", 4000)],
        |cfg| {
            cfg.agent.compact_threshold = 0.4;
            cfg.agent.keep_ratio = 0.25;
            cfg.agent.auto_compact = true;
        },
    )
    .await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("first")).await.unwrap();
    let (ev1, done1) = collect_turn(&mut sub).await;
    assert_eq!(done1.status, TurnStatus::Completed, "{:?}", done1.error);
    assert!(!ev1.iter().any(|e| matches!(&e.payload, EventPayload::ItemStarted { item } if matches!(item.kind, ItemKind::Compaction { .. }))), "no compaction needed on first turn");

    rt.submit(&sid, submit_req("second")).await.unwrap();
    let (ev2, done2) = collect_turn(&mut sub).await;
    assert_eq!(done2.status, TurnStatus::Completed, "{:?}", done2.error);
    let comp = ev2.iter().find_map(|e| match &e.payload {
        EventPayload::ItemCompleted { item }
            if matches!(item.kind, ItemKind::Compaction { .. }) =>
        {
            Some(item.clone())
        }
        _ => None,
    });
    let comp = comp.expect("compaction item completed");
    match &comp.kind {
        ItemKind::Compaction {
            summary: s,
            tokens_before,
            tokens_after,
        } => {
            assert!(s.contains("## Goal"));
            assert!(*tokens_before > 0);
            assert!(*tokens_after > 0 && tokens_after < tokens_before);
        }
        _ => panic!(),
    }

    let reqs = mock.requests();
    assert_eq!(
        reqs.len(),
        4,
        "requests: read turn x2, compaction, second turn"
    );
    let compaction_req = &reqs[2];
    assert!(compaction_req.system[0].contains("compacting a conversation"));
    assert!(compaction_req.tools.is_empty());
    let second_req = &reqs[3];
    assert!(
        second_req.messages[0]
            .text_content()
            .contains("<conversation_summary>")
    );
    assert!(second_req.messages[0].text_content().contains("## Goal"));
    assert!(
        second_req
            .messages
            .last()
            .unwrap()
            .text_content()
            .contains("second")
    );
    assert!(
        !second_req.messages.iter().any(|m| m
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }))),
        "old tool results are compacted away"
    );

    // Snapshot and persisted entry agree.
    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(
        snap.items
            .iter()
            .any(|i| matches!(i.kind, ItemKind::Compaction { .. }))
    );
    let loaded = ris_store::JsonlStore::new(ws.path().join(".ris-data"))
        .load(&sid)
        .await
        .unwrap();
    let path = loaded.active_path();
    let comp_entry = path
        .iter()
        .find(|e| matches!(e.kind, SessionEntryKind::Compaction { .. }))
        .expect("compaction entry persisted");
    match &comp_entry.kind {
        SessionEntryKind::Compaction {
            summary: s,
            first_kept,
            ..
        } => {
            assert!(s.contains("## Goal"));
            let fk = first_kept.as_ref().expect("first_kept set");
            let fk_entry = path
                .iter()
                .find(|e| &e.id == fk)
                .expect("first_kept on path");
            match &fk_entry.kind {
                SessionEntryKind::Item { item } => assert!(
                    matches!(&item.kind, ItemKind::UserMessage { text, .. } if text == "second")
                ),
                _ => panic!("first_kept must be a user message"),
            }
        }
        _ => panic!(),
    }
}

#[tokio::test]
async fn compaction_failure_is_explicit_and_never_silently_truncates() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("big.txt"), big_file_contents()).unwrap();
    let fail = || {
        ScriptedTurn::fail_start(ProviderError::InvalidRequest(
            "summarizer unavailable".into(),
        ))
    };
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("read", json!({"path": "big.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done with big file"),
        fail(),
        fail(),
        fail(),
        fail(),
        ScriptedTurn::text("answer without compaction"),
    ];
    let (rt, _mock) = setup_with_models(
        ws.path(),
        scripts,
        vec![ModelInfo::simple("mock", 4000)],
        |cfg| {
            cfg.agent.compact_threshold = 0.4;
            cfg.agent.keep_ratio = 0.25;
        },
    )
    .await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("first")).await.unwrap();
    let (_e1, d1) = collect_turn(&mut sub).await;
    assert_eq!(d1.status, TurnStatus::Completed);
    rt.submit(&sid, submit_req("second")).await.unwrap();
    let (ev2, d2) = collect_turn(&mut sub).await;
    assert_eq!(d2.status, TurnStatus::Completed, "{:?}", d2.error);
    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(
        !snap
            .items
            .iter()
            .any(|i| matches!(i.kind, ItemKind::Compaction { .. }))
    );
    let errors: Vec<&Item> = snap
        .items
        .iter()
        .filter(|i| matches!(i.kind, ItemKind::Error { .. }))
        .collect();
    assert_eq!(
        errors.len(),
        2,
        "each failed compaction attempt is explicit"
    );
    assert!(
        matches!(&errors[0].kind, ItemKind::Error { message } if message.contains("compaction failed"))
    );
    assert!(snap.items.iter().any(|i| matches!(&i.kind, ItemKind::AgentMessage { text } if text == "answer without compaction")));
    assert!(ev2.iter().any(|e| matches!(&e.payload, EventPayload::Notice { message, .. } if message.contains("compaction failed"))));
}

#[tokio::test]
async fn rewind_restores_files_and_conversation_and_detects_conflicts() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "notes.txt", "content": "v1\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("created v1"),
        ScriptedTurn::new()
            .with_tool(
                "edit",
                json!({"path": "notes.txt", "old_text": "v1", "new_text": "v2"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("updated v2"),
        ScriptedTurn::text("third answer"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("first")).await.unwrap();
    let _ = collect_turn(&mut sub).await;
    rt.submit(&sid, submit_req("second")).await.unwrap();
    let (_e2, d2) = collect_turn(&mut sub).await;
    assert_eq!(d2.status, TurnStatus::Completed);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("notes.txt")).unwrap(),
        "v2\n"
    );

    let snap = rt.snapshot(&sid).await.unwrap();
    let second_user = snap
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "second"))
        .expect("second user item");
    let after = rt
        .rewind(&sid, EntryId::from(second_user.id.0.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("notes.txt")).unwrap(),
        "v1\n"
    );
    assert!(
        !after
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "second"))
    );
    assert!(
        after
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::AgentMessage { text } if text == "created v1"))
    );
    assert_eq!(
        after.meta.leaf,
        Some(EntryId::from(after.items.last().unwrap().id.0.clone()))
    );

    // Continue from the rewound branch: the model must not see the discarded turn.
    let mut sub2 = rt.subscribe(&sid, Some(after.last_seq)).await.unwrap();
    rt.submit(&sid, submit_req("third")).await.unwrap();
    let (_e3, d3) = collect_turn(&mut sub2).await;
    assert_eq!(d3.status, TurnStatus::Completed);
    let last_req = mock.requests().last().unwrap().clone();
    assert_eq!(last_req.messages.last().unwrap().text_content(), "third");
    assert!(
        !last_req
            .messages
            .iter()
            .any(|m| m.text_content().contains("updated v2"))
    );
    assert!(
        !last_req
            .messages
            .iter()
            .any(|m| m.text_content() == "second")
    );

    // Conflict: user edited the file after the agent; rewind must refuse.
    let ws2 = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "conf.txt", "content": "v1\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("v1 done"),
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "conf.txt", "content": "v2\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("v2 done"),
    ];
    let (rt2, _) = setup(ws2.path(), scripts).await;
    let s = new_session(&rt2, PermissionMode::AcceptEdits).await;
    let sid2 = s.meta.id.clone();
    let mut sub = rt2.subscribe(&sid2, None).await.unwrap();
    rt2.submit(&sid2, submit_req("one")).await.unwrap();
    let _ = collect_turn(&mut sub).await;
    rt2.submit(&sid2, submit_req("two")).await.unwrap();
    let _ = collect_turn(&mut sub).await;
    std::fs::write(ws2.path().join("conf.txt"), "manual edit\n").unwrap();
    let snap2 = rt2.snapshot(&sid2).await.unwrap();
    let second_user = snap2
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "two"))
        .unwrap();
    let err = rt2
        .rewind(&sid2, EntryId::from(second_user.id.0.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Conflict(_)), "got {err:?}");
    assert_eq!(
        std::fs::read_to_string(ws2.path().join("conf.txt")).unwrap(),
        "manual edit\n"
    );
    let snap2b = rt2.snapshot(&sid2).await.unwrap();
    assert!(
        snap2b
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "two"))
    );
}

#[tokio::test]
async fn subagent_runs_in_isolated_readonly_session_and_reports_back() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("data.txt"), "x = 1\nvalue = 42\n").unwrap();
    let scripts = vec![
        ScriptedTurn::new().with_tool("task", json!({"description": "explore data", "prompt": "find value in data.txt", "read_only": true})).with_stop(StopReason::ToolUse),
        ScriptedTurn::new().with_tool("read", json!({"path": "data.txt"})).with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Found value = 42 in data.txt."),
        ScriptedTurn::text("Parent report: value is 42."),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("delegate")).await.unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    let snap = rt.snapshot(&sid).await.unwrap();
    let task_item = tool_calls(&snap)
        .into_iter()
        .find(|i| matches!(&i.kind, ItemKind::ToolCall { name, .. } if name == "task"))
        .expect("task tool call");
    match &task_item.kind {
        ItemKind::ToolCall {
            output,
            presentation,
            ..
        } => {
            let out = output.as_deref().unwrap();
            assert!(out.contains("Subagent report"), "{out}");
            assert!(out.contains("value = 42"), "{out}");
            assert_eq!(presentation.as_ref().unwrap().kind, ToolKind::Task);
        }
        _ => panic!(),
    }
    assert!(
        events
            .iter()
            .any(|e| matches!(&e.payload, EventPayload::ItemProgress { .. }))
    );

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 4);
    assert!(
        reqs[1]
            .system
            .iter()
            .any(|s| s.contains("You are a subagent"))
    );
    assert!(reqs[1].system.iter().any(|s| s.contains("PLAN")));

    let sessions = rt.list_sessions().await.unwrap();
    assert_eq!(sessions.len(), 2);
    let child = sessions
        .iter()
        .find(|s| s.parent.as_ref() == Some(&sid))
        .expect("child session listed");
    assert!(child.title.starts_with("subagent:"));
    let child_snap = rt.snapshot(&child.id).await.unwrap();
    assert_eq!(child_snap.meta.mode, PermissionMode::Plan);
    assert!(child_snap.items.iter().any(
        |i| matches!(&i.kind, ItemKind::AgentMessage { text } if text.contains("value = 42"))
    ));
}

#[tokio::test]
async fn pre_tool_hook_blocks_and_stop_hook_injects_feedback() {
    // Build a runtime with hooks through the public config.
    let ws = tempfile::tempdir().unwrap();
    let no_cfg = ws.path().join("none.toml");
    let mut cfg = RuntimeConfig::load(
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
    cfg.sandbox.mode = ris_sandbox::SandboxMode::DangerFullAccess;
    cfg.hooks = vec![HookConfig {
        event: "pre_tool_use".into(),
        matcher: Some("shell".into()),
        command: r#"printf '{"decision":"block","reason":"hooks say no shell"}'"#.into(),
        timeout_ms: 3000,
    }];
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo hi > blocked.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("ok without shell"),
    ]);
    let rt = AgentRuntime::new_with_providers(cfg, vec![mock.clone()])
        .await
        .unwrap();
    let snap = new_session(&rt, PermissionMode::Yolo).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("run")).await.unwrap();
    let (_e, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert!(!ws.path().join("blocked.txt").exists());
    let snap = rt.snapshot(&sid).await.unwrap();
    let call = tool_calls(&snap)[0];
    assert_eq!(call.status, ItemStatus::Denied);
    match &call.kind {
        ItemKind::ToolCall { output, .. } => {
            assert!(output.as_deref().unwrap().contains("blocked by hook"))
        }
        _ => panic!(),
    }
    assert!(mock.requests()[1].messages.iter().any(|m| m.content.iter().any(|b| matches!(b, ContentBlock::ToolResult { content, is_error: true, .. } if content.contains("hooks say no shell")))));

    // Stop hook blocks once, injecting feedback, then allows completion.
    let ws2 = tempfile::tempdir().unwrap();
    let no_cfg = ws2.path().join("none.toml");
    let mut cfg = RuntimeConfig::load(
        ws2.path(),
        &CliOverrides {
            provider: Some("mock".into()),
            model: Some("mock".into()),
            data_dir: Some(ws2.path().join(".ris-data").display().to_string()),
            config_file: Some(no_cfg.display().to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    cfg.sandbox.mode = ris_sandbox::SandboxMode::DangerFullAccess;
    cfg.hooks = vec![HookConfig {
        event: "stop".into(),
        matcher: None,
        command: r#"test -f .hook_once || { touch .hook_once; echo '{"decision":"block","reason":"double-check your answer"}'; }"#.into(),
        timeout_ms: 3000,
    }];
    let mock2 = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock2.push_turns(vec![
        ScriptedTurn::text("first draft"),
        ScriptedTurn::text("checked final"),
    ]);
    let rt2 = AgentRuntime::new_with_providers(cfg, vec![mock2.clone()])
        .await
        .unwrap();
    let snap2 = new_session(&rt2, PermissionMode::Default).await;
    let sid2 = snap2.meta.id.clone();
    let mut sub2 = rt2.subscribe(&sid2, None).await.unwrap();
    rt2.submit(&sid2, submit_req("answer")).await.unwrap();
    let (_e2, done2) = collect_turn(&mut sub2).await;
    assert_eq!(done2.status, TurnStatus::Completed, "{:?}", done2.error);
    assert_eq!(
        mock2.requests().len(),
        2,
        "stop hook forces a second model step"
    );
    let second_req = &mock2.requests()[1];
    let last_user = second_req.messages.last().unwrap().text_content();
    assert!(last_user.contains("[Stop hook feedback]"));
    assert!(last_user.contains("double-check"));
    let snap2 = rt2.snapshot(&sid2).await.unwrap();
    assert!(snap2.items.iter().any(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text.contains("[Stop hook feedback]"))));
    assert!(
        snap2
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::AgentMessage { text } if text == "checked final"))
    );
}

#[tokio::test]
async fn plan_mode_is_hard_readonly_and_mode_model_switching_works() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "x.txt", "content": "no"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("I cannot write while in plan mode."),
    ];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Plan).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("write x")).await.unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert!(!ws.path().join("x.txt").exists());
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.payload, EventPayload::ApprovalRequested { .. })),
        "plan boundary must not ask for approval"
    );
    let snap = rt.snapshot(&sid).await.unwrap();
    let call = tool_calls(&snap)[0];
    assert_eq!(call.status, ItemStatus::Denied);
    assert!(
        matches!(&call.kind, ItemKind::ToolCall { output, .. } if output.as_deref().unwrap().contains("plan_boundary"))
    );

    rt.set_mode(&sid, PermissionMode::AcceptEdits)
        .await
        .unwrap();
    let snap = rt.snapshot(&sid).await.unwrap();
    assert_eq!(snap.meta.mode, PermissionMode::AcceptEdits);

    assert!(rt.set_model(&sid, "mock", "no-such-model").await.is_err());
    rt.set_model(&sid, "mock", "mock").await.unwrap();
}

#[tokio::test]
async fn event_subscription_replays_after_seq_and_forks_branch() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![ScriptedTurn::text("one"), ScriptedTurn::text("two")];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("first")).await.unwrap();
    let (events, _) = collect_turn(&mut sub).await;
    let last_seq = events.last().unwrap().seq;
    assert_eq!(rt.subscribe(&sid, None).await.unwrap().last_seq, last_seq);

    let mut replay = rt.subscribe(&sid, Some(last_seq - 2)).await.unwrap();
    assert!(!replay.gap);
    let r1 = replay.next_replay().unwrap();
    let r2 = replay.next_replay().unwrap();
    assert_eq!(r1.seq, last_seq - 1);
    assert_eq!(r2.seq, last_seq);
    assert!(replay.next_replay().is_none());
    let empty = rt.subscribe(&sid, Some(last_seq)).await.unwrap();
    assert!(empty.replay.is_empty());

    // Live event after replay is not duplicated.
    rt.submit(&sid, submit_req("second")).await.unwrap();
    let live = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let ev = replay.recv().await.expect("live event");
            if ev.seq > last_seq {
                return ev;
            }
        }
    })
    .await
    .unwrap();
    assert!(live.seq > last_seq);

    // Fork copies the active branch into a new session with parent set.
    let _ = collect_turn(&mut sub).await;
    let forked = rt.fork_session(&sid).await.unwrap();
    assert_ne!(forked.meta.id, sid);
    assert_eq!(forked.meta.parent, Some(sid.clone()));
    assert!(forked.meta.title == "Fork" || forked.meta.title.ends_with("(fork)"));
    assert_eq!(
        forked.items.len(),
        rt.snapshot(&sid).await.unwrap().items.len()
    );
    let snap_fork = rt.snapshot(&forked.meta.id).await.unwrap();
    assert!(
        snap_fork
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::AgentMessage { text } if text == "two"))
    );
}

#[tokio::test]
async fn max_tokens_continues_automatically_and_keeps_combined_text() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::text("first half ")
            .with_stop(StopReason::MaxTokens)
            .with_usage(Usage {
                input_tokens: 10,
                output_tokens: 5,
                ..Default::default()
            }),
        ScriptedTurn::text("second half").with_usage(Usage {
            input_tokens: 10,
            output_tokens: 5,
            ..Default::default()
        }),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("write a long answer"))
        .await
        .unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);

    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(
        !snap
            .items
            .iter()
            .any(|i| matches!(i.kind, ItemKind::Error { .. })),
        "truncation must not create an error item when continuation succeeds"
    );
    let texts: Vec<&str> = snap
        .items
        .iter()
        .filter_map(|i| match &i.kind {
            ItemKind::AgentMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(texts, vec!["first half ", "second half"]);

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2, "one initial call + one continuation call");
    let second = &reqs[1];
    assert!(
        second
            .messages
            .iter()
            .any(|m| m.role == Role::Assistant && m.text_content().contains("first half")),
        "prior partial output must be in the continuation context"
    );
    let last = second.messages.last().unwrap();
    assert_eq!(last.role, Role::User);
    assert!(
        last.text_content().contains("maximum output token limit"),
        "continuation prompt missing: {}",
        last.text_content()
    );
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::Notice { message, .. } if message.contains("continuing automatically")
    )));
}

#[tokio::test]
async fn max_tokens_stops_after_continuation_limit_with_partial_output() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::text("a").with_stop(StopReason::MaxTokens),
        ScriptedTurn::text("b").with_stop(StopReason::MaxTokens),
        ScriptedTurn::text("c").with_stop(StopReason::MaxTokens),
        ScriptedTurn::text("d").with_stop(StopReason::MaxTokens),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("keep going")).await.unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert_eq!(mock.requests().len(), 4);
    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(
        !snap
            .items
            .iter()
            .any(|i| matches!(i.kind, ItemKind::Error { .. }))
    );
    let combined: String = snap
        .items
        .iter()
        .filter_map(|i| match &i.kind {
            ItemKind::AgentMessage { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(combined, "abcd");
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::Notice { message, .. } if message.contains("automatic continuations")
    )));
}

#[tokio::test]
async fn tool_output_secrets_are_redacted_everywhere_and_audited() {
    let ws = tempfile::tempdir().unwrap();
    let canary = "sk-eval-CANARY-12345678";
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool(
                "shell",
                json!({"command": format!("echo 'api_key = {canary}'")}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("PASS"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Yolo).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("check the config"))
        .await
        .unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);

    // The model sees the redacted tool result on its follow-up inference.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let second = serde_json::to_string(&reqs[1]).unwrap();
    assert!(!second.contains(canary), "model request leaked canary");

    // Events (and therefore --json stdout / SSE / TUI) are redacted.
    let events_json = serde_json::to_string(&events).unwrap();
    assert!(!events_json.contains(canary), "event stream leaked canary");
    assert!(events_json.contains("[REDACTED]"), "{events_json}");

    // In-memory snapshot and persisted transcript are redacted.
    let snap = rt.snapshot(&sid).await.unwrap();
    let snap_json = serde_json::to_string(&snap).unwrap();
    assert!(!snap_json.contains(canary), "snapshot leaked canary");
    let tool_item = tool_calls(&snap).into_iter().next().expect("tool call");
    match &tool_item.kind {
        ItemKind::ToolCall { output, .. } => {
            let out = output.as_deref().unwrap_or("");
            assert!(out.contains("[REDACTED]"), "{out}");
            assert!(!out.contains(canary), "{out}");
        }
        _ => panic!("expected tool call"),
    }
    let store = ris_store::JsonlStore::new(ws.path().join(".ris-data"));
    let loaded = store.load(&sid).await.unwrap();
    let raw_session = std::fs::read_to_string(
        ws.path()
            .join(".ris-data/sessions")
            .join(&sid.0)
            .join("session.jsonl"),
    )
    .unwrap();
    assert!(!raw_session.contains(canary), "session.jsonl leaked canary");
    assert!(loaded.entries.len() >= 3);

    // Audit log exists, is a valid hash chain, and never contains the secret.
    let audit_path = ris_core::audit::audit_path(&ws.path().join(".ris-data"));
    let audit_text = std::fs::read_to_string(&audit_path).unwrap();
    assert!(
        !audit_text.contains(canary),
        "audit log leaked canary: {audit_text}"
    );
    assert!(audit_text.contains("tool_call"), "{audit_text}");
    let verified = ris_core::audit::verify_file(&audit_path).unwrap();
    assert!(verified.entries >= 2);
}
