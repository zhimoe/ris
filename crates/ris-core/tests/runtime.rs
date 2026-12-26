use ris_core::config::CliOverrides;
use ris_core::hooks::HookConfig;
use ris_core::provider::{
    ContentBlock, MockProvider, ModelRequest, ProviderError, Role, ScriptItem, ScriptedTurn,
    StopReason,
};
use ris_core::shared::EventSubscription;
use ris_core::store::{SessionEntry, SessionEntryKind, SessionStore};
use ris_core::{AgentRuntime, RuntimeConfig, RuntimeError};
use ris_wire::*;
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
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;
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

async fn collect_completed(sub: &mut EventSubscription) -> Vec<AgentEvent> {
    let (events, done) = collect_turn(sub).await;
    assert_eq!(
        done.status,
        TurnStatus::Completed,
        "unexpected turn terminal status: {done:?}"
    );
    events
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
    assert_eq!(out.result(), SubmitResult::Started);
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
            .with_tool(
                "shell",
                json!({"command": "echo hi > approved.txt || git reset --hard"}),
            )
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
    assert_eq!(req.provenance.stage, "destructive_command");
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
            .with_tool(
                "shell",
                json!({"command": "echo x >> session.txt || git reset --hard"}),
            )
            .with_tool(
                "shell",
                json!({"command": "echo x >> session.txt || git reset --hard"}),
            )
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
            .with_tool(
                "shell",
                json!({"command": "echo nope > denied.txt || git reset --hard"}),
            )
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
    assert_eq!(steered.result(), SubmitResult::Steered);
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
    assert_eq!(queued.result(), SubmitResult::Queued);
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
    rt.remove_queued(&sid, queued2.queue_id().unwrap())
        .await
        .unwrap();
    let rejected = rt.submit(&sid, submit_req("busy?")).await.unwrap();
    assert_eq!(rejected.result(), SubmitResult::Rejected);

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
            .with_tool(
                "shell",
                json!({"command": "echo $$ > shell.pid; echo ready > ready.txt; sleep 5"}),
            )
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
    // Wait for the child's ready marker instead of a fixed delay, proving the
    // process started before we cancel it.
    let ready = ws.path().join("ready.txt");
    let wait_ready = Instant::now();
    while !ready.exists() {
        assert!(
            wait_ready.elapsed() < Duration::from_secs(5),
            "shell child never signaled readiness"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let pid: i32 = std::fs::read_to_string(ws.path().join("shell.pid"))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let started = Instant::now();
    rt.cancel(&sid).await.unwrap();
    let (_events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Cancelled);
    assert!(
        started.elapsed() < Duration::from_secs(4),
        "cancel should terminate the process quickly"
    );
    // The cancelled process must be gone after the turn completes.
    #[cfg(unix)]
    {
        let gone_since = Instant::now();
        loop {
            let alive = unsafe { libc::kill(pid, 0) } == 0;
            if !alive {
                break;
            }
            assert!(
                gone_since.elapsed() < Duration::from_secs(2),
                "cancelled shell process {pid} is still running"
            );
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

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
    let loaded = ris_core::store::JsonlStore::new(ws.path().join(".ris-data"))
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
    let _ = collect_completed(&mut sub).await;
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
    let _ = collect_completed(&mut sub).await;
    rt2.submit(&sid2, submit_req("two")).await.unwrap();
    let _ = collect_completed(&mut sub).await;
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
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;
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
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;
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
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{done:?}");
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
    let _ = collect_completed(&mut sub).await;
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
    let store = ris_core::store::JsonlStore::new(ws.path().join(".ris-data"));
    let loaded = store.load(&sid).await.unwrap();
    let raw_session = std::fs::read_to_string(
        ws.path()
            .join(".ris-data/sessions")
            .join(sid.as_str())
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

#[tokio::test]
async fn shared_data_dir_enforces_workspace_isolation_and_symlink_checks() {
    let shared_data = tempfile::tempdir().unwrap();
    let ws_a = tempfile::tempdir().unwrap();
    let ws_b = tempfile::tempdir().unwrap();

    let make_rt = |ws: &std::path::Path, scripts: Vec<ScriptedTurn>| {
        let ws = ws.to_path_buf();
        let data = shared_data.path().to_path_buf();
        async move {
            let (rt, _) = setup_with_models(
                &ws,
                scripts,
                vec![ModelInfo::simple("mock", 128_000)],
                |cfg| {
                    cfg.paths.data_dir = data;
                    cfg.permissions.mode = PermissionMode::Yolo;
                },
            )
            .await;
            rt
        }
    };

    let rt_a = make_rt(ws_a.path(), vec![ScriptedTurn::text("hello from A")]).await;
    let rt_b = make_rt(ws_b.path(), vec![ScriptedTurn::text("hello from B")]).await;

    let sub_a = ws_a.path().join("sub");
    std::fs::create_dir_all(&sub_a).unwrap();
    let snap_a = rt_a
        .create_session(CreateSessionRequest {
            cwd: Some(sub_a.to_string_lossy().to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid_a = snap_a.meta.id.clone();

    // Workspace B cannot list, view, submit, fork, or delete workspace A's session.
    let list_b = rt_b.list_sessions().await.unwrap();
    assert!(
        list_b.is_empty(),
        "workspace B must not list workspace A sessions: {list_b:?}"
    );
    assert!(rt_b.snapshot(&sid_a).await.is_err());
    assert!(
        rt_b.submit(
            &sid_a,
            SubmitRequest {
                text: "cross".into(),
                ..Default::default()
            }
        )
        .await
        .is_err()
    );
    assert!(rt_b.fork_session(&sid_a).await.is_err());
    assert!(rt_b.delete_session(&sid_a).await.is_err());

    // Workspace A still sees and owns its session.
    assert_eq!(rt_a.list_sessions().await.unwrap().len(), 1);
    rt_a.shutdown().await;
    rt_b.shutdown().await;

    // Replacing the historical session's cwd with an escaping symlink must block loading.
    #[cfg(unix)]
    {
        std::fs::remove_dir_all(&sub_a).unwrap();
        std::os::unix::fs::symlink(ws_b.path(), &sub_a).unwrap();
        let rt_a2 = make_rt(ws_a.path(), vec![]).await;
        assert!(
            rt_a2.snapshot(&sid_a).await.is_err(),
            "loading a session whose cwd became an escaping symlink must fail"
        );
        assert!(rt_a2.list_sessions().await.unwrap().is_empty());
        rt_a2.shutdown().await;
    }
}

#[tokio::test]
async fn rewind_to_empty_survives_restart_and_continues_from_no_parent() {
    let ws = tempfile::tempdir().unwrap();
    let (rt, _mock) = setup(ws.path(), vec![ScriptedTurn::text("hello")]).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("first")).await.unwrap();
    let _ = collect_completed(&mut sub).await;
    let snap = rt.snapshot(&sid).await.unwrap();
    let first_user = snap
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "first"))
        .unwrap();
    let after = rt
        .rewind(&sid, EntryId::from(first_user.id.0.clone()))
        .await
        .unwrap();
    assert!(after.items.is_empty(), "{:?}", after.items);
    assert_eq!(after.meta.leaf, None);
    assert!(after.meta.leaf_authoritative);
    rt.shutdown().await;

    // Restart: the empty branch is preserved, not repointed at the old log tail.
    let (rt2, mock2) = setup(ws.path(), vec![ScriptedTurn::text("fresh answer")]).await;
    let reloaded = rt2.snapshot(&sid).await.unwrap();
    assert!(reloaded.items.is_empty());
    assert_eq!(reloaded.meta.leaf, None);
    let mut sub2 = rt2.subscribe(&sid, Some(reloaded.last_seq)).await.unwrap();
    rt2.submit(&sid, submit_req("fresh")).await.unwrap();
    let (_events, done) = collect_turn(&mut sub2).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    let final_snap = rt2.snapshot(&sid).await.unwrap();
    assert!(
        final_snap
            .items
            .iter()
            .all(|i| !matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "first"))
    );
    // The first request after restart only sees the new user message.
    let req = mock2.requests().first().cloned().unwrap();
    assert_eq!(req.messages.len(), 1);
    assert_eq!(req.messages[0].text_content(), "fresh");
    // Persisted log confirms the new root entry has no parent.
    let jsonl = std::fs::read_to_string(
        ws.path()
            .join(".ris-data")
            .join("sessions")
            .join(sid.as_str())
            .join("session.jsonl"),
    )
    .unwrap();
    let last_line = jsonl
        .lines()
        .rev()
        .find(|l| l.contains("user_message"))
        .unwrap();
    let entry: SessionEntry = serde_json::from_str(last_line).unwrap();
    assert_eq!(entry.parent_id, None);
}

#[tokio::test]
async fn rewind_restores_each_version_of_repeatedly_edited_file() {
    let ws = tempfile::tempdir().unwrap();
    let mut scripts = Vec::new();
    for (old, new) in [("A", "B"), ("B", "C"), ("C", "D")] {
        scripts.push(
            ScriptedTurn::new()
                .with_tool(
                    "write",
                    json!({"path": "versions.txt", "content": format!("{old}\n")}),
                )
                .with_stop(StopReason::ToolUse),
        );
        scripts.push(ScriptedTurn::text(format!("wrote {old}")));
        scripts.push(
            ScriptedTurn::new()
                .with_tool(
                    "edit",
                    json!({"path": "versions.txt", "old_text": old, "new_text": new}),
                )
                .with_stop(StopReason::ToolUse),
        );
        scripts.push(ScriptedTurn::text(format!("edited to {new}")));
    }
    let (rt, _) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    for i in 0..6 {
        rt.submit(&sid, submit_req(&format!("step {i}")))
            .await
            .unwrap();
        let (_e, done) = collect_turn(&mut sub).await;
        assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    }
    assert_eq!(
        std::fs::read_to_string(ws.path().join("versions.txt")).unwrap(),
        "D\n"
    );
    // Rewind through the changes in reverse: D -> C -> B -> A -> absent.
    let targets = [
        ("step 5", "C\n"),
        ("step 3", "B\n"),
        ("step 1", "A\n"),
        ("step 0", ""),
    ];
    let mut current = rt.snapshot(&sid).await.unwrap();
    for (text, want) in targets {
        let user = current
            .items
            .iter()
            .find(|i| matches!(&i.kind, ItemKind::UserMessage { text: t, .. } if t == text))
            .unwrap_or_else(|| panic!("missing user item {text}"));
        current = rt
            .rewind(&sid, EntryId::from(user.id.0.clone()))
            .await
            .unwrap();
        let got = std::fs::read_to_string(ws.path().join("versions.txt")).unwrap_or_default();
        assert_eq!(got, want, "after rewinding to {text}");
    }
    assert!(current.items.is_empty());
}

#[tokio::test]
async fn fork_copies_blobs_so_child_rewinds_after_parent_deletion() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "doc.txt", "content": "v1\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("wrote v1"),
        ScriptedTurn::new()
            .with_tool(
                "edit",
                json!({"path": "doc.txt", "old_text": "v1", "new_text": "v2"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("edited to v2"),
    ];
    let (rt, _) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("write")).await.unwrap();
    let _ = collect_completed(&mut sub).await;
    rt.submit(&sid, submit_req("edit")).await.unwrap();
    let _ = collect_completed(&mut sub).await;
    assert_eq!(
        std::fs::read_to_string(ws.path().join("doc.txt")).unwrap(),
        "v2\n"
    );

    let child = rt.fork_session(&sid).await.unwrap();
    let child_id = child.meta.id.clone();
    assert_eq!(child.meta.parent, Some(sid.clone()));
    rt.delete_session(&sid).await.unwrap();
    assert!(rt.snapshot(&sid).await.is_err());
    rt.shutdown().await;

    let (rt2, _) = setup(ws.path(), vec![]).await;
    let loaded = rt2.snapshot(&child_id).await.unwrap();
    let second_user = loaded
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "edit"))
        .expect("child history contains second user message");
    let rewound = rt2
        .rewind(&child_id, EntryId::from(second_user.id.0.clone()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("doc.txt")).unwrap(),
        "v1\n",
        "child fork must retain blobs for rewind after parent deletion"
    );
    assert!(
        !rewound
            .items
            .iter()
            .any(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "edit"))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn rewind_rejects_symlinked_directory_and_preserves_external_file() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};
    let ws = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "sub/file.txt", "content": "v1\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("v1"),
        ScriptedTurn::new()
            .with_tool(
                "edit",
                json!({"path": "sub/file.txt", "old_text": "v1", "new_text": "v2"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("v2"),
    ];
    let (rt, _) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("write")).await.unwrap();
    let _ = collect_completed(&mut sub).await;
    rt.submit(&sid, submit_req("edit")).await.unwrap();
    let _ = collect_completed(&mut sub).await;

    // Replace the intermediate directory with a symlink escaping the workspace.
    std::fs::remove_dir_all(ws.path().join("sub")).unwrap();
    let target = outside.path().join("file.txt");
    std::fs::write(&target, "v2\n").unwrap();
    std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o640)).unwrap();
    let before = std::fs::metadata(&target).unwrap();
    let mtime_before = (before.mtime(), before.mtime_nsec());
    let sentinel = outside.path().join("sentinel.txt");
    std::fs::write(&sentinel, "untouched").unwrap();
    let sentinel_before = std::fs::metadata(&sentinel).unwrap();
    std::os::unix::fs::symlink(outside.path(), ws.path().join("sub")).unwrap();

    let snap = rt.snapshot(&sid).await.unwrap();
    let second_user = snap
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { text, .. } if text == "edit"))
        .unwrap();
    let err = rt
        .rewind(&sid, EntryId::from(second_user.id.0.clone()))
        .await
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Conflict(_)), "got {err:?}");
    assert_eq!(std::fs::read_to_string(&target).unwrap(), "v2\n");
    let after = std::fs::metadata(&target).unwrap();
    assert_eq!(after.permissions().mode(), before.permissions().mode());
    assert_eq!((after.mtime(), after.mtime_nsec()), mtime_before);
    assert_eq!(std::fs::read_to_string(&sentinel).unwrap(), "untouched");
    let sentinel_after = std::fs::metadata(&sentinel).unwrap();
    assert_eq!(
        (sentinel_after.mtime(), sentinel_after.mtime_nsec()),
        (sentinel_before.mtime(), sentinel_before.mtime_nsec())
    );
    // History was not advanced by the rejected rewind.
    assert_eq!(rt.snapshot(&sid).await.unwrap().meta.leaf, snap.meta.leaf);
}

struct FaultyStore {
    inner: ris_core::store::JsonlStore,
    fail_append: std::sync::atomic::AtomicBool,
    fail_meta: std::sync::atomic::AtomicBool,
    fail_save_runtime_state: std::sync::atomic::AtomicBool,
    fail_commit_submission: std::sync::atomic::AtomicBool,
    fail_commit_turn_started: std::sync::atomic::AtomicBool,
    fail_commit_turn_completed: std::sync::atomic::AtomicBool,
}

impl FaultyStore {
    fn new(root: std::path::PathBuf) -> Self {
        Self {
            inner: ris_core::store::JsonlStore::new(root),
            fail_append: std::sync::atomic::AtomicBool::new(false),
            fail_meta: std::sync::atomic::AtomicBool::new(false),
            fail_save_runtime_state: std::sync::atomic::AtomicBool::new(false),
            fail_commit_submission: std::sync::atomic::AtomicBool::new(false),
            fail_commit_turn_started: std::sync::atomic::AtomicBool::new(false),
            fail_commit_turn_completed: std::sync::atomic::AtomicBool::new(false),
        }
    }
}

#[async_trait::async_trait]
impl SessionStore for FaultyStore {
    async fn create(&self, meta: SessionMeta) -> Result<(), ris_core::store::StoreError> {
        self.inner.create(meta).await
    }
    async fn load(
        &self,
        id: &SessionId,
    ) -> Result<ris_core::store::LoadedSession, ris_core::store::StoreError> {
        self.inner.load(id).await
    }
    async fn list(&self) -> Result<Vec<SessionSummary>, ris_core::store::StoreError> {
        self.inner.list().await
    }
    async fn append_entry(
        &self,
        id: &SessionId,
        entry: SessionEntry,
        meta: &SessionMeta,
    ) -> Result<(), ris_core::store::StoreError> {
        if self.fail_append.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ris_core::store::StoreError::Io("injected disk full".into()));
        }
        self.inner.append_entry(id, entry, meta).await
    }
    async fn update_meta(&self, meta: &SessionMeta) -> Result<(), ris_core::store::StoreError> {
        if self.fail_meta.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(ris_core::store::StoreError::Io(
                "injected metadata failure".into(),
            ));
        }
        self.inner.update_meta(meta).await
    }
    async fn delete(&self, id: &SessionId) -> Result<(), ris_core::store::StoreError> {
        self.inner.delete(id).await
    }
    async fn put_blob(
        &self,
        id: &SessionId,
        hash: &str,
        data: &[u8],
    ) -> Result<(), ris_core::store::StoreError> {
        self.inner.put_blob(id, hash, data).await
    }
    async fn get_blob(
        &self,
        id: &SessionId,
        hash: &str,
    ) -> Result<Option<Vec<u8>>, ris_core::store::StoreError> {
        self.inner.get_blob(id, hash).await
    }
    async fn write_spill(
        &self,
        id: &SessionId,
        name: &str,
        data: &[u8],
    ) -> Result<std::path::PathBuf, ris_core::store::StoreError> {
        self.inner.write_spill(id, name, data).await
    }
    async fn load_runtime_state(
        &self,
        id: &SessionId,
    ) -> Result<ris_core::store::SessionRuntimeState, ris_core::store::StoreError> {
        self.inner.load_runtime_state(id).await
    }
    async fn save_runtime_state(
        &self,
        id: &SessionId,
        state: &ris_core::store::SessionRuntimeState,
    ) -> Result<(), ris_core::store::StoreError> {
        if self
            .fail_save_runtime_state
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ris_core::store::StoreError::Io(
                "injected save_runtime_state failure".into(),
            ));
        }
        self.inner.save_runtime_state(id, state).await
    }
    async fn append_event(
        &self,
        id: &SessionId,
        event: &AgentEvent,
    ) -> Result<(), ris_core::store::StoreError> {
        self.inner.append_event(id, event).await
    }
    async fn load_events(
        &self,
        id: &SessionId,
        after_seq: u64,
        limit: usize,
    ) -> Result<Vec<AgentEvent>, ris_core::store::StoreError> {
        self.inner.load_events(id, after_seq, limit).await
    }
    async fn commit_submission(
        &self,
        id: &SessionId,
        state: &ris_core::store::SessionRuntimeState,
        events: &[AgentEvent],
    ) -> Result<(), ris_core::store::StoreError> {
        if self
            .fail_commit_submission
            .load(std::sync::atomic::Ordering::SeqCst)
        {
            return Err(ris_core::store::StoreError::Io(
                "injected commit_submission failure".into(),
            ));
        }
        if self
            .fail_commit_turn_started
            .load(std::sync::atomic::Ordering::SeqCst)
            && events
                .iter()
                .any(|e| matches!(e.payload, EventPayload::TurnStarted { .. }))
        {
            return Err(ris_core::store::StoreError::Io(
                "injected TurnStarted commit failure".into(),
            ));
        }
        if self
            .fail_commit_turn_completed
            .load(std::sync::atomic::Ordering::SeqCst)
            && events
                .iter()
                .any(|e| matches!(e.payload, EventPayload::TurnCompleted(_)))
        {
            return Err(ris_core::store::StoreError::Io(
                "injected TurnCompleted commit failure".into(),
            ));
        }
        self.inner.commit_submission(id, state, events).await
    }
}

async fn build_config(ws: &Path, tweak: impl FnOnce(&mut RuntimeConfig)) -> RuntimeConfig {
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
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;
    cfg.agent.max_steps = 16;
    tweak(&mut cfg);
    cfg
}

#[tokio::test]
async fn persistence_failure_does_not_publish_false_success_or_advance_snapshot() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let cfg = build_config(ws.path(), |_| {}).await;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![ScriptedTurn::text("hello")]);
    let store = Arc::new(FaultyStore::new(data.clone()));
    store
        .fail_append
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let rt = AgentRuntime::new_with_store(cfg, vec![mock.clone()], store.clone())
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("hi")).await.unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Failed, "{done:?}");
    assert!(
        done.error
            .as_deref()
            .unwrap_or("")
            .to_ascii_lowercase()
            .contains("persistence"),
        "{done:?}"
    );
    // No false Completed item success was published.
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::Notice {
            level: NoticeLevel::Error,
            ..
        }
    )));
    for ev in &events {
        if let EventPayload::ItemCompleted { item } = &ev.payload {
            assert_ne!(item.status, ItemStatus::Completed, "{item:?}");
        }
    }
    let snap = rt.snapshot(&sid).await.unwrap();
    assert_eq!(snap.meta.leaf, None);
    assert!(snap.items.iter().all(|i| i.status != ItemStatus::Completed));
    assert!(
        mock.requests().is_empty(),
        "inference must not start after failed persistence"
    );
    rt.shutdown().await;

    // Restart with a healthy store: disk matches the non-advanced snapshot.
    let cfg2 = build_config(ws.path(), |_| {}).await;
    let rt2 = AgentRuntime::new_with_providers(cfg2, vec![])
        .await
        .unwrap();
    let reloaded = rt2.snapshot(&sid).await.unwrap();
    assert!(reloaded.items.is_empty());
    assert_eq!(reloaded.meta.leaf, None);
    rt2.shutdown().await;
}

#[tokio::test]
async fn metadata_failure_keeps_old_mode_and_blocks_further_mutation() {
    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let cfg = build_config(ws.path(), |_| {}).await;
    let store = Arc::new(FaultyStore::new(data.clone()));
    let rt = AgentRuntime::new_with_store(cfg, vec![], store.clone())
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    store
        .fail_meta
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let err = rt.set_mode(&sid, PermissionMode::Plan).await.unwrap_err();
    assert!(
        err.to_string().contains("metadata") || err.to_string().contains("injected"),
        "{err}"
    );
    let snap2 = rt.snapshot(&sid).await.unwrap();
    assert_eq!(snap2.meta.mode, PermissionMode::Default);
    // No ModeChanged event was published.
    while let Some(ev) = sub.next_replay() {
        assert!(!matches!(ev.payload, EventPayload::ModeChanged { .. }));
    }
    // A subsequent metadata mutation is rejected because persistence is paused.
    let err = rt.set_mode(&sid, PermissionMode::Yolo).await.unwrap_err();
    assert!(err.to_string().contains("persistence"), "{err}");
    rt.shutdown().await;

    // Restart with a healthy store sees the original mode.
    let cfg2 = build_config(ws.path(), |_| {}).await;
    let rt2 = AgentRuntime::new_with_providers(cfg2, vec![])
        .await
        .unwrap();
    let reloaded = rt2.snapshot(&sid).await.unwrap();
    assert_eq!(reloaded.meta.mode, PermissionMode::Default);
    rt2.shutdown().await;
}

#[tokio::test]
async fn session_capacity_is_reserved_atomically_and_released() {
    let ws = tempfile::tempdir().unwrap();
    let (rt, _) = setup_with_models(
        ws.path(),
        vec![
            ScriptedTurn::new()
                .with_tool("shell", json!({"command": "echo 1 || git reset --hard"}))
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::new()
                .with_tool("shell", json!({"command": "echo 2 || git reset --hard"}))
                .with_stop(StopReason::ToolUse),
        ],
        vec![ModelInfo::simple("mock", 128_000)],
        |cfg| cfg.server.max_sessions = 2,
    )
    .await;

    // Idle sessions can exceed max_sessions by evicting LRU idle actors while
    // keeping resident actors bounded at max_sessions.
    let s1 = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let s2 = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let s3 = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    assert!(rt.diagnostics().await.resident_actors <= 2);

    // Reloading evicted s1 succeeds and stays within max_sessions.
    let reloaded = rt.load_session(&s1.meta.id).await.unwrap();
    assert_eq!(reloaded.id, s1.meta.id);
    assert!(rt.diagnostics().await.resident_actors <= 2);

    // When both resident slots are held by active/waiting sessions, eviction is
    // refused and a 3rd create/fork/load returns Busy.
    rt.submit(&s1.meta.id, submit_req("wait 1")).await.unwrap();
    rt.submit(&s2.meta.id, submit_req("wait 2")).await.unwrap();
    for sid in [&s1.meta.id, &s2.meta.id] {
        for _ in 0..100 {
            if !rt.snapshot(sid).await.unwrap().pending.approvals.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
    assert!(matches!(
        rt.create_session(CreateSessionRequest::default()).await,
        Err(RuntimeError::Busy(_))
    ));
    assert!(matches!(
        rt.fork_session(&s1.meta.id).await,
        Err(RuntimeError::Busy(_))
    ));
    assert!(matches!(
        rt.load_session(&s3.meta.id).await,
        Err(RuntimeError::Busy(_))
    ));

    // Deleting one active session releases its slot.
    rt.delete_session(&s1.meta.id).await.unwrap();
    let loaded3 = rt.load_session(&s3.meta.id).await.unwrap();
    assert_eq!(loaded3.id, s3.meta.id);
    rt.shutdown().await;
}

#[tokio::test]
async fn concurrent_load_and_delete_keep_one_lifecycle_per_session() {
    let ws = tempfile::tempdir().unwrap();
    let (rt, _) = setup(ws.path(), vec![]).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let barrier = Arc::new(tokio::sync::Barrier::new(10));
    let mut tasks = Vec::new();
    for i in 0..10 {
        let rt = rt.clone();
        let sid = sid.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            if i % 2 == 0 {
                let _ = rt.delete_session(&sid).await;
                None
            } else {
                Some(rt.load_session(&sid).await.is_ok())
            }
        }));
    }
    let mut deletes = 0usize;
    for t in tasks {
        if t.await.unwrap().is_none() {
            deletes += 1;
        }
    }
    assert!(deletes > 0);
    // After at least one delete succeeded, no valid handle remains.
    assert!(matches!(
        rt.snapshot(&sid).await,
        Err(RuntimeError::NotFound(_)) | Err(RuntimeError::Storage(_))
    ));
}

#[tokio::test]
async fn invalid_or_replayed_approval_and_question_requests_are_rejected() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo ok || git reset --hard"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done"),
    ];
    let (rt, _) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let other = new_session(&rt, PermissionMode::Default).await;
    let other_id = other.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("run")).await.unwrap();
    let (_events, req) = collect_until_approval(&mut sub).await;

    // Unknown request id -> NotFound (404).
    let unknown = RequestId::from("req_does_not_exist");
    assert!(matches!(
        rt.approve(&sid, unknown.clone(), ApprovalChoice::AllowOnce)
            .await,
        Err(RuntimeError::NotFound(_))
    ));
    assert!(matches!(
        rt.answer_question(&sid, unknown, "x".into()).await,
        Err(RuntimeError::NotFound(_))
    ));
    // Cross-session request id -> NotFound.
    assert!(matches!(
        rt.approve(&other_id, req.request_id.clone(), ApprovalChoice::AllowOnce)
            .await,
        Err(RuntimeError::NotFound(_))
    ));
    // First resolution succeeds; replay -> Conflict (409).
    rt.approve(&sid, req.request_id.clone(), ApprovalChoice::AllowOnce)
        .await
        .unwrap();
    let (_, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert!(matches!(
        rt.approve(&sid, req.request_id.clone(), ApprovalChoice::AllowOnce)
            .await,
        Err(RuntimeError::Conflict(_))
    ));
    assert!(matches!(
        rt.answer_question(&sid, req.request_id, "late".into())
            .await,
        Err(RuntimeError::Conflict(_)) | Err(RuntimeError::NotFound(_))
    ));
}

#[tokio::test]
async fn switching_to_plan_while_waiting_for_approval_cancels_stale_approval() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool(
                "shell",
                json!({"command": "echo stale > stale.txt || git reset --hard"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::new()
            .with_tool(
                "shell",
                json!({"command": "echo stale2 > stale.txt || git reset --hard"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("never runs"),
    ];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("run")).await.unwrap();
    let (_events, req) = collect_until_approval(&mut sub).await;
    rt.set_mode(&sid, PermissionMode::Plan).await.unwrap();
    // The pending request was invalidated and can no longer be resolved.
    let err = rt
        .approve(&sid, req.request_id.clone(), ApprovalChoice::AllowOnce)
        .await
        .unwrap_err();
    assert!(matches!(err, RuntimeError::Conflict(_)), "got {err:?}");
    let (events, done) = collect_turn(&mut sub).await;
    assert!(!ws.path().join("stale.txt").exists());
    assert!(
        events.iter().any(|e| matches!(
            &e.payload,
            EventPayload::ApprovalResolved {
                cancelled: true,
                ..
            }
        )),
        "pending approval should be resolved as cancelled"
    );
    assert!(!events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::ApprovalResolved {
            cancelled: false,
            ..
        }
    )));
    assert_ne!(done.status, TurnStatus::Completed);
    assert_eq!(
        rt.snapshot(&sid).await.unwrap().meta.mode,
        PermissionMode::Plan
    );
}

#[tokio::test]
async fn switching_to_plan_between_tools_in_one_batch_blocks_the_rest() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "sleep 0.4; echo one > one.txt"}))
            .with_tool("shell", json!({"command": "echo two > two.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done"),
    ];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Yolo).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("run two")).await.unwrap();
    let rt2 = rt.clone();
    let sid2 = sid.clone();
    let switcher = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(120)).await;
        rt2.set_mode(&sid2, PermissionMode::Plan).await.unwrap();
    });
    let (_events, done) = collect_turn(&mut sub).await;
    switcher.await.unwrap();
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("one.txt")).unwrap(),
        "one\n"
    );
    assert!(
        !ws.path().join("two.txt").exists(),
        "a tool after the downgrade must not start"
    );
    let snap = rt.snapshot(&sid).await.unwrap();
    let calls = tool_calls(&snap);
    assert_eq!(calls[0].status, ItemStatus::Completed);
    assert_eq!(calls[1].status, ItemStatus::Denied);
    assert!(
        matches!(
            &calls[1].kind,
            ItemKind::ToolCall { output, .. }
                if output.as_deref().unwrap_or("").contains("plan_boundary")
        ),
        "{:?}",
        calls[1]
    );
}

#[tokio::test]
async fn switching_to_plan_during_inference_blocks_the_resulting_tool_call() {
    let ws = tempfile::tempdir().unwrap();
    let cfg = build_config(ws.path(), |_| {}).await;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn {
            items: vec![
                ScriptItem::Delay(350),
                ScriptItem::ToolCall {
                    name: "write".into(),
                    arguments: json!({"path": "late.txt", "content": "late"}),
                },
            ],
            stop_reason: Some(StopReason::ToolUse),
            start_error: None,
            usage: None,
        },
        ScriptedTurn::text("done"),
    ]);
    let rt = AgentRuntime::new_with_providers(cfg, vec![mock])
        .await
        .unwrap();
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("write late")).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    rt.set_mode(&sid, PermissionMode::Plan).await.unwrap();
    let (_events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert!(!ws.path().join("late.txt").exists());
    let snap = rt.snapshot(&sid).await.unwrap();
    let call = tool_calls(&snap)[0];
    assert_eq!(call.status, ItemStatus::Denied);
    assert!(matches!(
        &call.kind,
        ItemKind::ToolCall { output, .. }
            if output.as_deref().unwrap_or("").contains("plan_boundary")
    ));
}

#[tokio::test]
async fn switching_to_plan_during_ask_user_does_not_deadlock_and_blocks_subsequent_edits() {
    let ws = tempfile::tempdir().unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("ask_user", json!({"question": "Proceed?"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "after_ask.txt", "content": "nope"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done"),
    ];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::AcceptEdits).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("ask then write")).await.unwrap();

    // Wait until ask_user emits QuestionRequested.
    let qreq = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let ev = sub.recv().await.expect("subscription closed");
            if let EventPayload::QuestionRequested { request: req } = ev.payload {
                break req;
            }
        }
    })
    .await
    .expect("timed out waiting for question");

    // Switching mode while ask_user is awaiting an answer must not deadlock
    // the actor loop, and answering the question must still succeed.
    tokio::time::timeout(
        Duration::from_secs(2),
        rt.set_mode(&sid, PermissionMode::Plan),
    )
    .await
    .expect("set_mode deadlocked while ask_user was pending")
    .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        rt.answer_question(&sid, qreq.request_id, "yes".into()),
    )
    .await
    .expect("answer_question timed out after set_mode")
    .unwrap();

    let (_events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert!(!ws.path().join("after_ask.txt").exists());
    let snap = rt.snapshot(&sid).await.unwrap();
    let calls = tool_calls(&snap);
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].status, ItemStatus::Completed);
    assert_eq!(calls[1].status, ItemStatus::Denied);
    assert!(matches!(
        &calls[1].kind,
        ItemKind::ToolCall { output, .. }
            if output.as_deref().unwrap_or("").contains("plan_boundary")
    ));
}

#[tokio::test]
async fn repeated_fetch_failures_prompt_recovery_then_reset() {
    let ws = tempfile::tempdir().unwrap();
    let fetch = |url: &str| {
        ScriptedTurn::new()
            .with_tool("web_fetch", json!({"url":url}))
            .with_stop(StopReason::ToolUse)
    };
    // Reject unsupported schemes locally, without relying on the network.
    let (rt, mock) = setup(
        ws.path(),
        vec![
            fetch("ftp://one.invalid"),
            fetch("ftp://two.invalid"),
            ScriptedTurn::new()
                .with_tool("ls", json!({"path":"."}))
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text("done"),
        ],
    )
    .await;
    let sid = new_session(&rt, PermissionMode::Default).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("check sources")).await.unwrap();
    let (_, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 4);
    // KV cache invariant: `system` MUST NEVER mutate mid-turn on fetch failures!
    let sys0 = &reqs[0].system;
    for r in &reqs[1..] {
        assert_eq!(
            &r.system, sys0,
            "system prompt mutated mid-turn and busted KV cache"
        );
    }
    // Instead, `<system-reminder>` is attached to the failing tool result on step 3 (reqs[2]),
    // and NOT attached to the subsequent `ls` tool result on step 4 (reqs[3]).
    let latest_tool_result_has_hint = |r: &ModelRequest| -> bool {
        r.messages
            .last()
            .and_then(|m| {
                m.content.iter().rev().find_map(|b| match b {
                    ContentBlock::ToolResult { content, .. } => Some(
                        content.contains("<system-reminder>")
                            && content.contains("Multiple fetches failed"),
                    ),
                    _ => None,
                })
            })
            .unwrap_or(false)
    };
    let seen: Vec<bool> = reqs.iter().map(latest_tool_result_has_hint).collect();
    assert_eq!(seen, [false, false, true, false]);
}

#[tokio::test]
async fn hook_contexts_attach_as_system_reminders_without_mutating_system_prompt() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("hello.txt"), "hello\n").unwrap();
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
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;
    cfg.hooks = vec![
        HookConfig {
            event: "pre_tool_use".into(),
            matcher: Some("read".into()),
            command: r#"printf '{"additional_context":"PRE_READ_REMINDER"}'"#.into(),
            timeout_ms: 3000,
        },
        HookConfig {
            event: "post_tool_use".into(),
            matcher: Some("read".into()),
            command: r#"printf '{"additional_context":"POST_READ_REMINDER"}'"#.into(),
            timeout_ms: 3000,
        },
    ];
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::new()
            .with_tool("read", json!({"path": "hello.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done"),
    ]);
    let rt = AgentRuntime::new_with_providers(cfg, vec![mock.clone()])
        .await
        .unwrap();
    let sid = new_session(&rt, PermissionMode::Default).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("read hello.txt")).await.unwrap();
    let (_, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(
        reqs[0].system, reqs[1].system,
        "hook context must not mutate system"
    );
    let tool_msg = reqs[1].messages.last().unwrap();
    let has_both = tool_msg.content.iter().any(|b| match b {
        ContentBlock::ToolResult { content, .. } => {
            content.contains("<system-reminder>")
                && content.contains("PRE_READ_REMINDER")
                && content.contains("POST_READ_REMINDER")
        }
        _ => false,
    });
    assert!(
        has_both,
        "expected <system-reminder> on tool result: {tool_msg:?}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn ask_user_and_network_tools_are_gated_by_context_and_parallel_readonly_tasks_run() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "A=1\n").unwrap();
    std::fs::write(ws.path().join("b.txt"), "B=2\n").unwrap();

    // 1. Subagents (`depth > 0`) do NOT have `ask_user` in `ModelRequest.tools`,
    // and two `task(read_only: true)` calls execute concurrently in one batch!
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool(
                "task",
                json!({"description": "check a", "prompt": "read a.txt", "read_only": true}),
            )
            .with_tool(
                "task",
                json!({"description": "check b", "prompt": "read b.txt", "read_only": true}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn {
            items: vec![ScriptItem::Delay(120), ScriptItem::Text("A is 1".into())],
            ..Default::default()
        },
        ScriptedTurn {
            items: vec![ScriptItem::Delay(120), ScriptItem::Text("B is 2".into())],
            ..Default::default()
        },
        ScriptedTurn::text("Combined A=1 and B=2"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let sid = new_session(&rt, PermissionMode::Default).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("explore in parallel"))
        .await
        .unwrap();
    let (_, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{done:?}");
    let reqs = mock.requests();
    // Parent (reqs[0]) has `ask_user` mounted in interactive session.
    assert!(reqs[0].tools.iter().any(|t| t.name == "ask_user"));
    // Subagents (reqs[1], reqs[2]) MUST NOT have `ask_user` mounted!
    assert!(!reqs[1].tools.iter().any(|t| t.name == "ask_user"));
    assert!(!reqs[2].tools.iter().any(|t| t.name == "ask_user"));
    rt.shutdown().await;

    // 2. Headless `interactive_questions(false)` and `sandbox.network = false`
    // omit `ask_user`, `web_fetch`, and `web_search` from `ModelRequest.tools`.
    let mut cfg = build_config(ws.path(), |c| {
        c.sandbox.network = false;
    })
    .await;
    cfg.sandbox.network = false;
    let mock2 = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock2.push_turns(vec![ScriptedTurn::text("headless offline ok")]);
    let rt2 = ris_core::RuntimeBuilder::new(cfg)
        .provider(mock2.clone())
        .interactive_questions(false)
        .build()
        .await
        .unwrap();
    let sid2 = new_session(&rt2, PermissionMode::Default).await.meta.id;
    let mut sub2 = rt2.subscribe(&sid2, None).await.unwrap();
    rt2.submit(&sid2, submit_req("status")).await.unwrap();
    let (_, done2) = collect_turn(&mut sub2).await;
    assert_eq!(done2.status, TurnStatus::Completed);
    let offered: Vec<String> = mock2.requests()[0]
        .tools
        .iter()
        .map(|t| t.name.clone())
        .collect();
    assert!(!offered.contains(&"ask_user".to_string()), "{offered:?}");
    assert!(!offered.contains(&"web_fetch".to_string()), "{offered:?}");
    assert!(!offered.contains(&"web_search".to_string()), "{offered:?}");
    rt2.shutdown().await;
}

#[tokio::test]
async fn post_compaction_restores_hot_files_active_bg_shells_and_invoked_skills_plus_image_read() {
    let ws = tempfile::tempdir().unwrap();
    let skill_dir = ws.path().join(".ris/skills/db-migrate");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: db-migrate\ndescription: Run DB migrations\n---\nRun migration steps once.\n",
    )
    .unwrap();
    std::fs::write(
        ws.path().join("schema.sql"),
        "CREATE TABLE users (id INT PRIMARY KEY, email TEXT NOT NULL);\n",
    )
    .unwrap();
    let png_bytes: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00,
    ];
    std::fs::write(ws.path().join("ui.png"), png_bytes).unwrap();

    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("use_skill", json!({"name": "db-migrate"}))
            .with_tool("read", json!({"path": "schema.sql"}))
            .with_tool("read", json!({"path": "ui.png"}))
            .with_tool(
                "shell",
                json!({"command": "echo watcher-up; sleep 20", "run_in_background": true}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Prepared migration context and inspected screenshot."),
        // Turn 2 before manual compaction so `choose_split_index` has compactable history before Turn 2.
        ScriptedTurn::text("Ready for next phase."),
        // Manual compaction summary call:
        ScriptedTurn::text("## Goal\nMigrate users table.\n## Next step\nApply migration."),
        // Post-compaction turn:
        ScriptedTurn::text("Continuing with restored state."),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let sid = new_session(&rt, PermissionMode::Yolo).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(&sid, submit_req("start migration"))
        .await
        .unwrap();
    let _ = collect_completed(&mut sub).await;

    // Verify multimodal `read("ui.png")` delivered a `ContentBlock::Image` to the model!
    let step2_req = &mock.requests()[1];
    let saw_image = step2_req.messages.iter().any(|m| {
        m.content.iter().any(
            |b| matches!(b, ContentBlock::Image { media_type, .. } if media_type == "image/png"),
        )
    });
    assert!(
        saw_image,
        "expected ContentBlock::Image from ReadTool on ui.png"
    );

    rt.submit(&sid, submit_req("phase two")).await.unwrap();
    let _ = collect_completed(&mut sub).await;

    // Compact session manually.
    rt.compact(&sid).await.unwrap();

    rt.submit(&sid, submit_req("continue after compact"))
        .await
        .unwrap();
    let _ = collect_completed(&mut sub).await;

    let final_req = mock.requests().last().unwrap().clone();
    let summary_msg = final_req.messages[0].text_content();
    assert!(
        summary_msg.contains("<restored_session_state>"),
        "missing restored_session_state: {summary_msg}"
    );
    assert!(
        summary_msg.contains("db-migrate") && summary_msg.contains("Do NOT re-execute"),
        "missing invoked skill anti-re-execution note: {summary_msg}"
    );
    assert!(
        summary_msg.contains("bg_1") && summary_msg.contains("running"),
        "missing active background shell task ID: {summary_msg}"
    );
    assert!(
        summary_msg.contains("schema.sql") && summary_msg.contains("CREATE TABLE users"),
        "missing hot-file excerpt for schema.sql: {summary_msg}"
    );

    // Shutdown cleans up background shell tasks automatically.
    rt.shutdown().await;
}

#[tokio::test]
async fn mcp_resources_deferred_catalog_and_partitioned_tool_ordering() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut buf = vec![0u8; 16_384];
                let mut total = 0usize;
                loop {
                    let Ok(n) = sock.read(&mut buf[total..]).await else {
                        return;
                    };
                    if n == 0 {
                        return;
                    }
                    total += n;
                    let text = String::from_utf8_lossy(&buf[..total]);
                    if let Some(hdr_end) = text.find("\r\n\r\n") {
                        let hdrs = &text[..hdr_end];
                        let content_len = hdrs
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                if k.trim().eq_ignore_ascii_case("content-length") {
                                    v.trim().parse::<usize>().ok()
                                } else {
                                    None
                                }
                            })
                            .unwrap_or(0);
                        let body_start = hdr_end + 4;
                        if total >= body_start + content_len {
                            let body_slice = &buf[body_start..body_start + content_len];
                            let req: serde_json::Value =
                                serde_json::from_slice(body_slice).unwrap_or_default();
                            match ris_core::mcp::mock_server::handle_message(&req) {
                                Some(resp) => {
                                    let resp_str = resp.to_string();
                                    let http = format!(
                                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                        resp_str.len(),
                                        resp_str
                                    );
                                    let _ = sock.write_all(http.as_bytes()).await;
                                }
                                None => {
                                    let _ = sock
                                        .write_all(
                                            b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                        )
                                        .await;
                                }
                            }
                            return;
                        }
                    }
                }
            });
        }
    });

    let ws = tempfile::tempdir().unwrap();
    let mcp_url = format!("http://{addr}/mcp");
    let mut eager_cfg = ris_core::mcp::McpServerConfig::http(&mcp_url);
    eager_cfg.deferred = false;
    let mut deferred_cfg = ris_core::mcp::McpServerConfig::http(&mcp_url);
    deferred_cfg.deferred = true;

    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("mcp_list_resources", json!({"server": "alpha"}))
            .with_tool(
                "mcp_read_resource",
                json!({"uri": "mock://readme", "server": "alpha"}),
            )
            .with_tool("mcp_search_tools", json!({"query": "echo"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("Read MCP resource and discovered deferred tool."),
    ];
    let (rt, mock) = setup_with_models(
        ws.path(),
        scripts,
        vec![ModelInfo::simple("mock", 128_000)],
        |cfg| {
            cfg.mcp_servers = vec![
                ("alpha".into(), eager_cfg),
                ("aardvark".into(), deferred_cfg),
            ];
        },
    )
    .await;

    let sid = new_session(&rt, PermissionMode::Default).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("inspect mcp")).await.unwrap();
    let (_, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{done:?}");

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);

    // 1. System prompt includes deferred MCP server/tool catalog note so model knows what to search.
    let sys_joined = reqs[0].system.join("\n");
    assert!(
        sys_joined.contains("aardvark") && sys_joined.contains("mcp__aardvark__echo"),
        "missing deferred MCP catalog note in system: {sys_joined}"
    );
    assert_eq!(
        reqs[0].system, reqs[1].system,
        "system remained invariant after mcp_search_tools"
    );

    // 2. Partitioned tool ordering: built-in tools (including `mcp_list_resources`,
    // `mcp_read_resource`, `write`) form a fixed prefix BEFORE eager `mcp__alpha__*`,
    // and newly discovered `mcp__aardvark__echo` is appended at the TAIL of `reqs[1].tools`!
    let step1_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    let step2_names: Vec<&str> = reqs[1].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(step1_names.contains(&"mcp_list_resources"));
    assert!(step1_names.contains(&"mcp_read_resource"));
    assert!(
        step2_names.starts_with(&step1_names),
        "discovering deferred MCP tool must append at tail without shifting prefix!\nstep1={step1_names:?}\nstep2={step2_names:?}"
    );
    assert_eq!(step2_names.last(), Some(&"mcp__aardvark__echo"));

    // 3. Verify `mcp_read_resource` returned `"mock resource content"`.
    let snap = rt.snapshot(&sid).await.unwrap();
    let read_res_ok = snap.items.iter().any(|i| match &i.kind {
        ItemKind::ToolCall { name, output, .. } if name == "mcp_read_resource" => output
            .as_deref()
            .unwrap_or("")
            .contains("mock resource content"),
        _ => false,
    });
    assert!(read_res_ok, "expected mcp_read_resource output");
    rt.shutdown().await;
}

#[tokio::test]
async fn goal_loop_verifies_and_recovers_across_cycles() {
    let ws = tempfile::tempdir().unwrap();
    // Cycle 1: writes wrong content -> verify fails -> Cycle 2: fixes content -> verify passes.
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "flag.txt", "content": "bad\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("wrote initial flag"),
        ScriptedTurn::new()
            .with_tool("write", json!({"path": "flag.txt", "content": "ok\n"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("fixed flag"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Yolo).await;
    let sid = snap.meta.id.clone();

    let state = rt
        .run_goal_to_completion(
            &sid,
            GoalSpec {
                goal: "Make flag.txt contain ok".into(),
                verify_command: Some("grep -qx ok flag.txt".into()),
                max_cycles: 4,
                max_steps_per_turn: None,
                max_cost_usd: None,
                no_progress_limit: 2,
            },
        )
        .await
        .unwrap();

    assert_eq!(state.status, GoalStatus::Completed, "{state:?}");
    assert_eq!(state.cycle, 2);
    assert!(state.last_verify_ok);
    assert!(
        !state.dead_ends.is_empty(),
        "cycle 1 verify failure should be recorded"
    );
    // Verify `[Active Goal Ledger]` was injected into model system prompt.
    let reqs = mock.requests();
    assert!(
        reqs.iter()
            .any(|r| r.system.join("\n").contains("[Active Goal Ledger]")),
        "expected Active Goal Ledger in dynamic system prompt"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("flag.txt")).unwrap(),
        "ok\n"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn progressive_413_l1_pruning_recovers_without_compaction_call() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("big.txt"), "A".repeat(4_000)).unwrap();
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("read", json!({"path": "big.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("turn 1 done"),
        ScriptedTurn::text("turn 2 done"),
        // Turn 3 hits HTTP 413 -> L1 aggressive pruning clears turn 1's big tool result -> retry succeeds!
        ScriptedTurn::fail_start(ProviderError::from_http_status(
            413,
            "payload too large",
            None,
        )),
        ScriptedTurn::text("recovered via L1 pruning"),
    ];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    for msg in ["first", "second", "third"] {
        rt.submit(&sid, submit_req(msg)).await.unwrap();
        let (_evs, done) = collect_turn(&mut sub).await;
        assert_eq!(
            done.status,
            TurnStatus::Completed,
            "{msg}: {:?}",
            done.error
        );
    }
    let reqs = mock.requests();
    let last_req_json = serde_json::to_string(&reqs.last().unwrap().messages).unwrap();
    assert!(
        last_req_json.contains("old tool output omitted"),
        "expected L1 pruned placeholder in retried request: {last_req_json}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn semantic_loop_guard_stops_repeated_identical_tool_errors() {
    let ws = tempfile::tempdir().unwrap();
    let mut scripts = Vec::new();
    for _ in 0..8 {
        scripts.push(
            ScriptedTurn::new()
                .with_tool("read", json!({"path": "does-not-exist.txt"}))
                .with_stop(StopReason::ToolUse),
        );
    }
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(&sid, submit_req("read missing file"))
        .await
        .unwrap();
    let (_evs, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Failed);
    assert!(
        done.error
            .as_deref()
            .unwrap_or("")
            .contains("Loop detected"),
        "expected loop_detected error, got: {:?}",
        done.error
    );
    assert!(
        mock.requests().len() <= 4,
        "loop guard must stop early instead of burning all steps"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn apply_patch_delete_move_and_rewind_preview_roundtrip() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(ws.path().join("a.txt"), "one\ntwo\n").unwrap();
    std::fs::write(ws.path().join("obsolete.txt"), "bye\n").unwrap();
    let patch = "*** Begin Patch\n*** Update File: a.txt\n@@\n one\n-two\n+TWO\n*** Add File: b.txt\n+fresh\n*** End Patch";
    let scripts = vec![
        ScriptedTurn::new()
            .with_tool("read", json!({"path": "a.txt"}))
            .with_tool("read", json!({"path": "obsolete.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::new()
            .with_tool("apply_patch", json!({"patch": patch}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::new()
            .with_tool("move_file", json!({"src": "b.txt", "dst": "moved.txt"}))
            .with_tool("delete_file", json!({"path": "obsolete.txt"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("all done"),
    ];
    let (rt, _mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Yolo).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(&sid, submit_req("patch move delete"))
        .await
        .unwrap();
    let (_evs, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{:?}", done.error);
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "one\nTWO\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("moved.txt")).unwrap(),
        "fresh\n"
    );
    assert!(!ws.path().join("b.txt").exists());
    assert!(!ws.path().join("obsolete.txt").exists());

    let changes = rt.session_changes(&sid).await.unwrap();
    assert!(
        changes
            .iter()
            .any(|c| c.path == "a.txt" && c.action == "modified")
    );
    assert!(
        changes
            .iter()
            .any(|c| c.path == "moved.txt" && c.action == "created")
    );
    assert!(
        changes
            .iter()
            .any(|c| c.path == "obsolete.txt" && c.action == "deleted")
    );

    let after_snap = rt.snapshot(&sid).await.unwrap();
    let first_user = after_snap
        .items
        .iter()
        .find(|i| matches!(i.kind, ItemKind::UserMessage { .. }))
        .unwrap();
    let entry_id = EntryId::from(first_user.id.0.clone());
    let preview = rt.rewind_preview(&sid, entry_id.clone()).await.unwrap();
    assert!(preview.conflicts.is_empty(), "{preview:?}");
    assert!(preview.files.len() >= 3, "{preview:?}");

    rt.rewind(&sid, entry_id).await.unwrap();
    assert_eq!(
        std::fs::read_to_string(ws.path().join("a.txt")).unwrap(),
        "one\ntwo\n"
    );
    assert_eq!(
        std::fs::read_to_string(ws.path().join("obsolete.txt")).unwrap(),
        "bye\n"
    );
    assert!(!ws.path().join("moved.txt").exists());
    rt.shutdown().await;
}

#[tokio::test]
async fn at_file_mentions_and_per_session_effort_propagate_to_model_request() {
    let ws = tempfile::tempdir().unwrap();
    std::fs::write(
        ws.path().join("guide.md"),
        "# Secretless Guide\nHello world\n",
    )
    .unwrap();
    let scripts = vec![ScriptedTurn::text("summarized")];
    let (rt, mock) = setup(ws.path(), scripts).await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();

    let eff = rt.set_effort(&sid, Some("high".into())).await.unwrap();
    assert_eq!(eff.as_deref(), Some("high"));

    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("Summarize @guide.md please"))
        .await
        .unwrap();
    let (_evs, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);

    let reqs = mock.requests();
    assert_eq!(reqs.len(), 1);
    assert_eq!(reqs[0].effort.as_deref(), Some("high"));
    let user_msg_json = serde_json::to_string(&reqs[0].messages).unwrap();
    assert!(
        user_msg_json.contains("<mentioned_file path=\\\"guide.md\\\">")
            && user_msg_json.contains("Secretless Guide"),
        "expected @guide.md content injected into request: {user_msg_json}"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn mcp_connects_in_background_without_blocking_startup_and_cancels_on_shutdown() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn spawn_delayed_mcp(init_delay: Duration) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16_384];
                    let mut total = 0usize;
                    loop {
                        let Ok(n) = sock.read(&mut buf[total..]).await else {
                            return;
                        };
                        if n == 0 {
                            return;
                        }
                        total += n;
                        let text = String::from_utf8_lossy(&buf[..total]);
                        if let Some(hdr_end) = text.find("\r\n\r\n") {
                            let hdrs = &text[..hdr_end];
                            let content_len = hdrs
                                .lines()
                                .find_map(|l| {
                                    let (k, v) = l.split_once(':')?;
                                    if k.trim().eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            let body_start = hdr_end + 4;
                            if total >= body_start + content_len {
                                let body_slice = &buf[body_start..body_start + content_len];
                                let req: serde_json::Value =
                                    serde_json::from_slice(body_slice).unwrap_or_default();
                                if req.get("method").and_then(|v| v.as_str()) == Some("initialize")
                                {
                                    tokio::time::sleep(init_delay).await;
                                }
                                match ris_core::mcp::mock_server::handle_message(&req) {
                                    Some(resp) => {
                                        let resp_str = resp.to_string();
                                        let http = format!(
                                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                                            resp_str.len(),
                                            resp_str
                                        );
                                        let _ = sock.write_all(http.as_bytes()).await;
                                    }
                                    None => {
                                        let _ = sock
                                            .write_all(
                                                b"HTTP/1.1 202 Accepted\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                                            )
                                            .await;
                                    }
                                }
                                return;
                            }
                        }
                    }
                });
            }
        });
        format!("http://{addr}/mcp")
    }

    // 1. Startup returns immediately while two delayed MCP servers connect concurrently in background.
    let url_a = spawn_delayed_mcp(Duration::from_millis(250)).await;
    let url_b = spawn_delayed_mcp(Duration::from_millis(250)).await;
    let ws = tempfile::tempdir().unwrap();
    let t0 = std::time::Instant::now();
    let (rt, mock) = setup_with_models(
        ws.path(),
        vec![ScriptedTurn::text("ready with mcp")],
        vec![ModelInfo::simple("mock", 128_000)],
        |cfg| {
            cfg.mcp_servers = vec![
                (
                    "slow_a".into(),
                    ris_core::mcp::McpServerConfig::http(&url_a),
                ),
                (
                    "slow_b".into(),
                    ris_core::mcp::McpServerConfig::http(&url_b),
                ),
            ];
        },
    )
    .await;
    let startup_ms = t0.elapsed().as_millis();
    assert!(
        startup_ms < 180,
        "AgentRuntime::new must not block on MCP startup (took {startup_ms}ms)"
    );
    assert!(
        !rt.mcp_ready(),
        "delayed MCP should still be connecting in background right after startup"
    );

    // 2. First turn waits for background MCP so step 0 still sees both MCP servers' tools.
    let sid = new_session(&rt, PermissionMode::Default).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("hello")).await.unwrap();
    let (_, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);
    assert!(rt.mcp_ready());

    let reqs = mock.requests();
    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert!(
        tool_names.contains(&"mcp__slow_a__echo") && tool_names.contains(&"mcp__slow_b__echo"),
        "first turn must see both background-connected MCP servers: {tool_names:?}"
    );
    rt.shutdown().await;

    // 3. Fast shutdown cancels in-flight MCP startup cleanly without waiting for slow servers.
    let hanging_url = spawn_delayed_mcp(Duration::from_secs(5)).await;
    let ws2 = tempfile::tempdir().unwrap();
    let (rt2, _) = setup_with_models(
        ws2.path(),
        vec![],
        vec![ModelInfo::simple("mock", 128_000)],
        |cfg| {
            cfg.mcp_servers = vec![(
                "hanging".into(),
                ris_core::mcp::McpServerConfig::http(&hanging_url),
            )];
        },
    )
    .await;
    let shut_t0 = std::time::Instant::now();
    rt2.shutdown().await;
    assert!(
        shut_t0.elapsed() < Duration::from_secs(1),
        "shutdown must cancel background MCP startup promptly (took {:?})",
        shut_t0.elapsed()
    );
}

#[tokio::test]
async fn scoped_instructions_and_user_only_skills() {
    let w = tempfile::tempdir().unwrap();
    let p = w.path();
    std::fs::create_dir_all(p.join(".claude/skills/privateprobe")).unwrap();
    std::fs::write(p.join(".claude/skills/privateprobe/SKILL.md"),"---\nname: privateprobe\ndescription: >\n  private probe\ndisable-model-invocation: true\n---\nPRIVATEPROBE_BODY").unwrap();
    std::fs::create_dir(p.join("sub")).unwrap();
    std::fs::write(p.join("sub/AGENTS.md"), "NESTEDPROBE_RULE").unwrap();
    let write = || {
        ScriptedTurn::new()
            .with_tool("write", json!({"path":"sub/direct.txt","content":"direct"}))
            .with_stop(StopReason::ToolUse)
    };
    let (rt, m) = setup(
        p,
        vec![
            write(),
            write(),
            ScriptedTurn::new()
                .with_tool("use_skill", json!({"name":"privateprobe"}))
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text("done"),
        ],
    )
    .await;
    let sid = new_session(&rt, PermissionMode::AcceptEdits).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("probe")).await.unwrap();
    collect_completed(&mut sub).await;
    let requests = m.requests();
    assert!(requests[1].system.join("").contains("NESTEDPROBE_RULE"));
    assert!(p.join("sub/direct.txt").exists());
    assert!(!format!("{requests:?}").contains("PRIVATEPROBE_BODY"));
    assert!(format!("{requests:?}").contains("explicit user invocation"));
}

#[cfg(unix)]
#[tokio::test]
async fn parent_rewinds_shell_and_subagent() {
    let w = tempfile::tempdir().unwrap();
    let p = w.path();
    std::fs::write(p.join("old"), "original").unwrap();
    let tool = |n: &str, v| {
        ScriptedTurn::new()
            .with_tool(n, v)
            .with_stop(StopReason::ToolUse)
    };
    let (rt, _) = setup(
        p,
        vec![
            tool(
                "shell",
                json!({"command":"echo hello > fromshell.txt; echo changed > old"}),
            ),
            tool(
                "task",
                json!({"description":"write","prompt":"write child file"}),
            ),
            tool("write", json!({"path":"child.txt","content":"child"})),
            ScriptedTurn::text("done"),
            ScriptedTurn::text("done"),
        ],
    )
    .await;
    let sid = new_session(&rt, PermissionMode::Yolo).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("probe")).await.unwrap();
    collect_completed(&mut sub).await;
    assert_eq!(rt.session_changes(&sid).await.unwrap().len(), 3);
    let snap = rt.snapshot(&sid).await.unwrap();
    let first = snap
        .items
        .iter()
        .find(|i| matches!(&i.kind, ItemKind::UserMessage { .. }))
        .unwrap();
    rt.rewind(&sid, EntryId::from(first.id.0.clone()))
        .await
        .unwrap();
    assert!(!p.join("fromshell.txt").exists() && !p.join("child.txt").exists());
    assert_eq!(std::fs::read_to_string(p.join("old")).unwrap(), "original");
}

#[tokio::test]
#[ignore = "requires agent-browser, Chrome and RIS_BROWSER_DOMAINS=127.0.0.1"]
async fn browser_local_interaction() {
    let server=axum::Router::new().route("/",axum::routing::get(||async{axum::response::Html("<input id='name'><button onclick='document.title=document.querySelector(\u{22}input\u{22}).value;document.body.innerText=document.title'>save</button>")}));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    tokio::spawn(async move {
        let _ = axum::serve(listener, server).await;
    });
    let w = tempfile::tempdir().unwrap();
    let mut scripts = vec![
        json!({"action":"open","url":url}),
        json!({"action":"snapshot"}),
        json!({"action":"fill","selector":"#name","text":"PROBE42"}),
        json!({"action":"click","selector":"button"}),
        json!({"action":"snapshot"}),
        json!({"action":"screenshot"}),
        json!({"action":"close"}),
    ]
    .into_iter()
    .map(|a| {
        ScriptedTurn::new()
            .with_tool("browser", a)
            .with_stop(StopReason::ToolUse)
    })
    .collect::<Vec<_>>();
    scripts.push(ScriptedTurn::text("ok"));
    let (rt, _) = setup_with_models(
        w.path(),
        scripts,
        vec![ModelInfo::simple("mock", 128000)],
        |c| c.sandbox.network = true,
    )
    .await;
    let sid = new_session(&rt, PermissionMode::Yolo).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("probe")).await.unwrap();
    collect_completed(&mut sub).await;
    let snap = rt.snapshot(&sid).await.unwrap();
    let calls = tool_calls(&snap);
    assert_eq!(calls.len(), 7);
    for (i, item) in calls.iter().enumerate() {
        if let ItemKind::ToolCall {
            output,
            is_error,
            images,
            ..
        } = &item.kind
        {
            let text = output.as_deref().unwrap_or_default();
            assert!(!is_error, "{i}: {text}");
            if i == 4 {
                assert!(text.contains("PROBE42"), "{text}")
            }
            if i == 5 {
                assert_eq!(images.len(), 1)
            }
        }
    }
}

#[tokio::test]
#[ignore = "requires ast-grep on PATH"]
async fn ast_grep_local_search() {
    let w = tempfile::tempdir().unwrap();
    std::fs::write(w.path().join("lib.rs"), "fn main() { let _ = Some(101); }").unwrap();
    let (rt, _) = setup(
        w.path(),
        vec![
            ScriptedTurn::new()
                .with_tool(
                    "ast_search",
                    json!({"language":"rust","pattern":"Some($X)"}),
                )
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text("ok"),
        ],
    )
    .await;
    let sid = new_session(&rt, PermissionMode::Plan).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("probe")).await.unwrap();
    collect_completed(&mut sub).await;
    let snap = rt.snapshot(&sid).await.unwrap();
    let item = tool_calls(&snap)[0];
    if let ItemKind::ToolCall { output, .. } = &item.kind {
        assert!(
            output.as_deref().unwrap_or_default().contains("Some(101)"),
            "{output:?}"
        )
    }
}

#[tokio::test]
async fn goal_stops_repeated_verification_failure_despite_edits_and_restores_status() {
    let w = tempfile::tempdir().unwrap();
    let mut scripts = vec![];
    for i in 0..4 {
        scripts.push(
            ScriptedTurn::new()
                .with_tool("write", json!({"path":format!("f{i}"),"content":"new"}))
                .with_stop(StopReason::ToolUse),
        );
        scripts.push(ScriptedTurn::text("again"));
    }
    let (rt, m) = setup(w.path(), scripts).await;
    let sid = new_session(&rt, PermissionMode::Yolo).await.meta.id;
    let state = rt
        .run_goal_to_completion(
            &sid,
            GoalSpec {
                goal: "probe".into(),
                verify_command: Some("exit 1".into()),
                max_cycles: 5,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(state.status, GoalStatus::Blocked);
    assert_eq!(state.cycle, 3);
    assert!(format!("{:?}", m.requests()).contains("different hypothesis"));
    rt.shutdown().await;
    let (next, _) = setup(w.path(), vec![]).await;
    next.load_session(&sid).await.unwrap();
    assert_eq!(next.goal_status(&sid).unwrap(), state);
}

#[tokio::test]
async fn git_inspect_rejects_revision_flags_in_plan() {
    let ws = tempfile::tempdir().unwrap();
    let (rt, _) = setup(
        ws.path(),
        vec![
            ScriptedTurn::new()
                .with_tool(
                    "git_inspect",
                    json!({"action":"show","revision":"--output=surprise"}),
                )
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text("done"),
        ],
    )
    .await;
    let sid = new_session(&rt, PermissionMode::Plan).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(&sid, submit_req("inspect")).await.unwrap();
    collect_completed(&mut sub).await;
    let snap = rt.snapshot(&sid).await.unwrap();
    assert!(
        matches!(&tool_calls(&snap)[0].kind,ItemKind::ToolCall{output:Some(text),is_error:true,..} if text.contains("single commit"))
    );
    assert!(!ws.path().join("surprise").exists());
}

#[tokio::test]
async fn queue_start_failure_preserves_order_revision_and_consumes_once_on_recovery() {
    use std::sync::atomic::Ordering;

    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let cfg = build_config(ws.path(), |_| {}).await;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo ok || git reset --hard"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("turn-1-done"),
    ]);
    let store = Arc::new(FaultyStore::new(data.clone()));
    let rt = AgentRuntime::new_with_store(cfg, vec![mock.clone()], store.clone())
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    // Start turn 1 and wait for approval so we can queue two durable inputs.
    rt.submit(&sid, submit_req("turn-1")).await.unwrap();
    let approval_id = loop {
        let ev = sub.recv().await.unwrap();
        if let EventPayload::ApprovalRequested { request: req } = ev.payload {
            break req.request_id;
        }
    };
    rt.submit(
        &sid,
        SubmitRequest {
            text: "queued-1".into(),
            mode: SubmitMode::Enqueue,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    rt.submit(
        &sid,
        SubmitRequest {
            text: "queued-2".into(),
            mode: SubmitMode::Enqueue,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let before = rt.snapshot(&sid).await.unwrap();
    let rev_before = before.queue.revision;
    assert_eq!(
        before
            .queue
            .followups
            .iter()
            .map(|q| q.text.as_str())
            .collect::<Vec<_>>(),
        vec!["queued-1", "queued-2"]
    );

    // Inject TurnStarted failure before allowing turn 1 to finish.
    store.fail_commit_turn_started.store(true, Ordering::SeqCst);
    rt.approve(&sid, approval_id, ApprovalChoice::AllowOnce)
        .await
        .unwrap();
    let (_events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed);

    // Wait for the error notice emitted when starting queued-1 fails.
    let mut saw_error_notice = false;
    let mut saw_false_queue_update = false;
    let mut saw_false_turn_start = false;
    for _ in 0..20 {
        match tokio::time::timeout(Duration::from_millis(50), sub.recv()).await {
            Ok(Some(ev)) => match ev.payload {
                EventPayload::Notice {
                    level: NoticeLevel::Error,
                    message,
                } if message.contains("queued turn") => {
                    saw_error_notice = true;
                    break;
                }
                EventPayload::QueueUpdated { .. } => saw_false_queue_update = true,
                EventPayload::TurnStarted { .. } => saw_false_turn_start = true,
                _ => {}
            },
            _ => break,
        }
    }
    assert!(
        saw_error_notice,
        "failed queued turn start must report an error notice"
    );
    assert!(
        !saw_false_queue_update,
        "failed dequeue must not emit QueueUpdated"
    );
    assert!(
        !saw_false_turn_start,
        "failed dequeue must not emit TurnStarted"
    );

    let after = rt.snapshot(&sid).await.unwrap();
    assert!(!after.running);
    assert_eq!(after.queue.revision, rev_before);
    assert_eq!(
        after
            .queue
            .followups
            .iter()
            .map(|q| q.text.as_str())
            .collect::<Vec<_>>(),
        vec!["queued-1", "queued-2"]
    );
    rt.shutdown().await;

    // Crash recovery with TurnStarted still failing: order and revision must remain intact.
    let cfg2 = build_config(ws.path(), |_| {}).await;
    let mock2 = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    let store2 = Arc::new(FaultyStore::new(data.clone()));
    store2
        .fail_commit_turn_started
        .store(true, Ordering::SeqCst);
    let rt2 = AgentRuntime::new_with_store(cfg2, vec![mock2.clone()], store2.clone())
        .await
        .unwrap();
    rt2.load_session(&sid).await.unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let recovered_fail = rt2.snapshot(&sid).await.unwrap();
    assert!(!recovered_fail.running);
    assert_eq!(recovered_fail.queue.revision, rev_before);
    assert_eq!(
        recovered_fail
            .queue
            .followups
            .iter()
            .map(|q| q.text.as_str())
            .collect::<Vec<_>>(),
        vec!["queued-1", "queued-2"]
    );
    assert!(mock2.requests().is_empty());
    rt2.shutdown().await;

    // Healthy restart: both queued inputs are consumed in order, exactly once each.
    let cfg3 = build_config(ws.path(), |_| {}).await;
    let mock3 = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock3.push_turns(vec![
        ScriptedTurn::text("reply-q1"),
        ScriptedTurn::text("reply-q2"),
    ]);
    let rt3 = AgentRuntime::new_with_providers(cfg3, vec![mock3.clone()])
        .await
        .unwrap();
    rt3.load_session(&sid).await.unwrap();
    for _ in 0..200 {
        let s = rt3.snapshot(&sid).await.unwrap();
        if !s.running && s.queue.followups.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let final_snap = rt3.snapshot(&sid).await.unwrap();
    assert!(final_snap.queue.followups.is_empty());
    assert_eq!(mock3.requests().len(), 2);
    let replies: Vec<String> = final_snap
        .items
        .iter()
        .filter_map(|it| match &it.kind {
            ItemKind::AgentMessage { text } => Some(text.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(replies, vec!["turn-1-done", "reply-q1", "reply-q2"]);
    rt3.shutdown().await;
}

#[tokio::test]
async fn queue_mutation_persist_failure_returns_error_and_preserves_state() {
    use std::sync::atomic::Ordering;

    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let cfg = build_config(ws.path(), |_| {}).await;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo ok || git reset --hard"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done"),
    ]);
    let store = Arc::new(FaultyStore::new(data.clone()));
    let rt = AgentRuntime::new_with_store(cfg, vec![mock], store.clone())
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(&sid, submit_req("hold")).await.unwrap();
    loop {
        if matches!(
            sub.recv().await.unwrap().payload,
            EventPayload::ApprovalRequested { .. }
        ) {
            break;
        }
    }
    let q_follow = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "follow-1".into(),
                mode: SubmitMode::Enqueue,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let q_steer = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "steer-1".into(),
                mode: SubmitMode::StartOrSteer,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    let follow_id = q_follow.queue_id().unwrap().to_string();
    let steer_id = q_steer.queue_id().unwrap().to_string();

    // Drain queued events so we can assert none are emitted during failed mutations.
    while tokio::time::timeout(Duration::from_millis(20), sub.recv())
        .await
        .is_ok()
    {}

    let snap_before = rt.snapshot(&sid).await.unwrap();
    let rev_before = snap_before.queue.revision;

    // Inject commit_submission failure for edit, remove, and clear.
    store.fail_commit_submission.store(true, Ordering::SeqCst);

    let edit_err = rt
        .edit_queued(&sid, &follow_id, "edited".into(), Some(rev_before))
        .await
        .unwrap_err();
    assert!(matches!(edit_err, RuntimeError::Storage(_)), "{edit_err:?}");

    let edit_steer_err = rt
        .edit_queued(&sid, &steer_id, "edited-steer".into(), Some(rev_before))
        .await
        .unwrap_err();
    assert!(
        matches!(edit_steer_err, RuntimeError::Storage(_)),
        "{edit_steer_err:?}"
    );

    let remove_err = rt
        .remove_queued_checked(&sid, &follow_id, Some(rev_before))
        .await
        .unwrap_err();
    assert!(
        matches!(remove_err, RuntimeError::Storage(_)),
        "{remove_err:?}"
    );

    let clear_err = rt.clear_queue(&sid, Some(rev_before)).await.unwrap_err();
    assert!(
        matches!(clear_err, RuntimeError::Storage(_)),
        "{clear_err:?}"
    );

    // No QueueUpdated event was emitted and snapshot state is completely preserved.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), sub.recv())
            .await
            .is_err(),
        "failed queue mutations must not publish events"
    );
    let snap_after = rt.snapshot(&sid).await.unwrap();
    assert_eq!(snap_after.queue, snap_before.queue);
    rt.shutdown().await;

    // Disk matches original state (leftover steering demoted ahead of follow-1 on recovery).
    let cfg2 = build_config(ws.path(), |_| {}).await;
    let rt2 = AgentRuntime::new_with_providers(cfg2, vec![])
        .await
        .unwrap();
    let disk_rt = ris_core::store::JsonlStore::new(data)
        .load_runtime_state(&sid)
        .await
        .unwrap();
    assert_eq!(disk_rt.queue.followups.len(), 1);
    assert_eq!(disk_rt.queue.followups[0].text, "follow-1");
    assert_eq!(disk_rt.queue.steering.len(), 1);
    assert_eq!(disk_rt.queue.steering[0].text, "steer-1");
    rt2.shutdown().await;
}

#[tokio::test]
async fn persistence_failure_on_final_commit_emits_failed_and_skips_followup() {
    use std::sync::atomic::Ordering;

    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let cfg = build_config(ws.path(), |_| {}).await;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::new()
            .with_tool("shell", json!({"command": "echo ok || git reset --hard"}))
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("done"),
        ScriptedTurn::text("followup-must-not-run"),
    ]);
    let store = Arc::new(FaultyStore::new(data.clone()));
    let rt = AgentRuntime::new_with_store(cfg, vec![mock.clone()], store.clone())
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Default),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(&sid, submit_req("first")).await.unwrap();
    let approval_id = loop {
        let ev = sub.recv().await.unwrap();
        if let EventPayload::ApprovalRequested { request: req } = ev.payload {
            break req.request_id;
        }
    };
    // Queue a non-durable follow-up AND a durable enqueue while the turn is running.
    rt.submit(
        &sid,
        SubmitRequest {
            text: "followup-after".into(),
            mode: SubmitMode::StartOrQueue,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    rt.submit(
        &sid,
        SubmitRequest {
            text: "durable-after".into(),
            mode: SubmitMode::Enqueue,
            ..Default::default()
        },
    )
    .await
    .unwrap();

    // Only fail the final TurnCompleted commit!
    store
        .fail_commit_turn_completed
        .store(true, Ordering::SeqCst);
    rt.approve(&sid, approval_id, ApprovalChoice::AllowOnce)
        .await
        .unwrap();
    let (events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Failed, "{done:?}");
    assert!(
        done.error
            .as_deref()
            .unwrap_or("")
            .contains("persistence failure"),
        "{done:?}"
    );
    assert!(events.iter().any(|e| matches!(
        &e.payload,
        EventPayload::Notice {
            level: NoticeLevel::Error,
            message,
        } if message.contains("persistence failure")
    )));

    // Wait briefly to confirm neither queued item is erroneously consumed.
    tokio::time::sleep(Duration::from_millis(80)).await;
    let runs = rt.runs(&sid).await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, RunStatus::Failed);
    assert!(
        runs[0]
            .error
            .as_deref()
            .unwrap_or("")
            .contains("persistence failure")
    );
    let snap_after = rt.snapshot(&sid).await.unwrap();
    assert!(!snap_after.running);
    assert_eq!(snap_after.queue.followups.len(), 2);
    // Only the two model rounds of turn 1 ran (tool call + final text), not the follow-up.
    assert_eq!(mock.requests().len(), 2);
    rt.shutdown().await;
}

#[tokio::test]
async fn recover_save_failure_refuses_actor_and_reloads_cleanly() {
    use std::sync::atomic::Ordering;

    let ws = tempfile::tempdir().unwrap();
    let data = ws.path().join(".ris-data");
    let raw_store = ris_core::store::JsonlStore::new(data.clone());
    let sid = SessionId::new();
    let now = now_ms();
    let meta = SessionMeta {
        id: sid.clone(),
        title: "crashed".into(),
        cwd: ws.path().display().to_string(),
        created_at: now,
        updated_at: now,
        parent: None,
        provider: "mock".into(),
        model: "mock".into(),
        effort: None,
        mode: PermissionMode::Default,
        leaf: None,
        leaf_authoritative: false,
        todos: vec![],
        usage: Usage::default(),
        cost_usd: 0.0,
    };
    raw_store.create(meta).await.unwrap();
    let mut crashed_rt = ris_core::store::SessionRuntimeState::default();
    crashed_rt.runs.push(RunRecord {
        turn_id: TurnId::from("turn_crashed"),
        session_id: sid.clone(),
        status: RunStatus::Running,
        trigger: "user".into(),
        text: "side effect turn".into(),
        images: vec![],
        idempotency_key: None,
        output_schema: None,
        parent_turn_id: None,
        lease_owner: Some("pid-old".into()),
        lease_expires_at: None,
        error: None,
        side_effect_uncertain: false,
        pending_tool_intents: vec![ToolIntent {
            call_id: CallId::from("call_1"),
            tool: "shell".into(),
            args_digest: "abc".into(),
            side_effecting: true,
            started_at: now,
            completed_at: None,
        }],
        created_at: now,
        updated_at: now,
        completed_at: None,
    });
    crashed_rt.goal = Some(GoalState {
        id: "goal_crashed".into(),
        session_id: sid.clone(),
        goal: "finish".into(),
        verify_command: None,
        status: GoalStatus::Running,
        cycle: 1,
        max_cycles: 5,
        total_steps: 1,
        total_tool_calls: 0,
        total_cost_usd: 0.0,
        milestones: vec![],
        dead_ends: vec![],
        last_verify_ok: false,
        last_verify_summary: None,
        last_error: None,
        started_at: now,
        updated_at: now,
    });
    crashed_rt.queue.followups.push(QueuedInput {
        id: "q_durable".into(),
        text: "durable after crash".into(),
        images: vec![],
        created_at: now,
        durable: true,
        idempotency_key: None,
        output_schema: None,
    });
    raw_store
        .save_runtime_state(&sid, &crashed_rt)
        .await
        .unwrap();

    // First load fails to persist reconciled recovery state -> must error and not spawn actor.
    let cfg = build_config(ws.path(), |_| {}).await;
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![ScriptedTurn::text("durable-reply")]);
    let store = Arc::new(FaultyStore::new(data.clone()));
    store.fail_save_runtime_state.store(true, Ordering::SeqCst);
    let rt = AgentRuntime::new_with_store(cfg, vec![mock.clone()], store.clone())
        .await
        .unwrap();
    let err = match rt.load_session(&sid).await {
        Ok(_) => panic!("expected load_session to fail when recovery save fails"),
        Err(e) => e,
    };
    assert!(matches!(err, RuntimeError::Storage(_)), "{err:?}");
    assert_eq!(rt.diagnostics().await.resident_actors, 0);
    assert!(
        rt.goal_status(&sid).is_none(),
        "failed recovery must not leave restored goal in memory"
    );
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(
        mock.requests().is_empty(),
        "queued turns must not start when recovery persistence failed"
    );

    // Clear storage failure -> load_session now succeeds, persists Interrupted + uncertain,
    // blocks goal, does not replay the interrupted turn, and runs the durable enqueue once.
    store.fail_save_runtime_state.store(false, Ordering::SeqCst);
    rt.load_session(&sid).await.unwrap();
    for _ in 0..200 {
        let s = rt.snapshot(&sid).await.unwrap();
        if !s.running && s.queue.followups.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let runs = rt.runs(&sid).await.unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].turn_id, TurnId::from("turn_crashed"));
    assert_eq!(runs[0].status, RunStatus::Interrupted);
    assert!(runs[0].side_effect_uncertain);
    assert_eq!(runs[1].trigger, "enqueue");
    assert_eq!(runs[1].status, RunStatus::Completed);
    assert_eq!(rt.goal_status(&sid).unwrap().status, GoalStatus::Blocked);
    assert_eq!(
        mock.requests().len(),
        1,
        "only durable enqueue should run, never the uncertain interrupted turn"
    );
    rt.shutdown().await;
}

#[tokio::test]
async fn output_schema_preserved_across_immediate_queue_recovery_retry_and_legacy_records() {
    let schema = json!({
        "type": "object",
        "required": ["ok"],
        "properties": {
            "ok": { "type": "boolean" }
        }
    });

    // Legacy QueuedInput and RunRecord JSON without `output_schema` deserialize cleanly.
    let legacy_q: QueuedInput = serde_json::from_value(json!({
        "id": "q_legacy",
        "text": "hello",
        "created_at": 1
    }))
    .unwrap();
    assert_eq!(legacy_q.output_schema, None);
    let legacy_run: RunRecord = serde_json::from_value(json!({
        "turn_id": "turn_legacy",
        "session_id": "sess_legacy",
        "status": "failed",
        "trigger": "user",
        "text": "hello",
        "created_at": 1,
        "updated_at": 2
    }))
    .unwrap();
    assert_eq!(legacy_run.output_schema, None);

    let ws = tempfile::tempdir().unwrap();
    let (rt, _mock) = setup(
        ws.path(),
        vec![
            // Turn 1 (immediate): pauses on approval so we can queue + steer while busy.
            ScriptedTurn::new()
                .with_tool("shell", json!({"command": "echo hi || git reset --hard"}))
                .with_stop(StopReason::ToolUse),
            ScriptedTurn::text(r#"{"ok": true}"#),
            // Turn 2 (queued StartOrQueue): invalid JSON -> must fail schema validation!
            ScriptedTurn::text("not valid json"),
            // Turn 3 (retry of failed Turn 2): valid JSON -> must succeed!
            ScriptedTurn::text(r#"{"ok": true}"#),
            // Turn 4 (retry check with invalid): immediate invalid -> fails, then retry invalid -> fails!
            ScriptedTurn::text(r#"{"ok": "wrong-type"}"#),
            ScriptedTurn::text(r#"{"ok": "still-wrong"}"#),
        ],
    )
    .await;
    let snap = new_session(&rt, PermissionMode::Default).await;
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    // 1. Immediate start with schema + approval pause.
    let out1 = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "immediate schema".into(),
                mode: SubmitMode::StartOrReject,
                output_schema: Some(schema.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out1.result(), SubmitResult::Started);
    let approval_id = loop {
        let ev = next_event(&mut sub).await;
        if let EventPayload::ApprovalRequested { request } = ev.payload {
            break request.request_id;
        }
    };

    // Steering with output_schema must be rejected (matches image steering rule).
    let steer_out = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "steer schema".into(),
                mode: SubmitMode::StartOrSteer,
                output_schema: Some(schema.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(steer_out.result(), SubmitResult::Rejected);

    // Queue a follow-up with output_schema while busy.
    let queued_out = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "queued schema".into(),
                mode: SubmitMode::StartOrQueue,
                output_schema: Some(schema.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(queued_out.result(), SubmitResult::Queued);
    let snap_q = rt.snapshot(&sid).await.unwrap();
    assert_eq!(
        snap_q.queue.followups[0].output_schema,
        Some(schema.clone())
    );

    // Approve turn 1 -> succeeds with conforming JSON, then queued turn 2 runs and fails validation.
    rt.approve(&sid, approval_id, ApprovalChoice::AllowOnce)
        .await
        .unwrap();
    let (_, done1) = collect_turn(&mut sub).await;
    assert_eq!(done1.status, TurnStatus::Completed);
    let (_, done2) = collect_turn(&mut sub).await;
    assert_eq!(done2.status, TurnStatus::Failed);
    assert!(
        done2
            .error
            .as_deref()
            .unwrap_or("")
            .contains("output schema validation failed"),
        "{done2:?}"
    );

    // 2. Retry failed queued turn 2 -> preserves output_schema and succeeds on valid JSON.
    let runs = rt.runs(&sid).await.unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[1].output_schema, Some(schema.clone()));
    rt.retry_run(&sid, runs[1].turn_id.clone(), false)
        .await
        .unwrap();
    let (_, done3) = collect_turn(&mut sub).await;
    assert_eq!(done3.status, TurnStatus::Completed);

    // 3. Immediate invalid -> fails, then retry still enforces schema and rejects invalid response.
    rt.submit(
        &sid,
        SubmitRequest {
            text: "fail twice".into(),
            mode: SubmitMode::StartOrReject,
            output_schema: Some(schema.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_, done4) = collect_turn(&mut sub).await;
    assert_eq!(done4.status, TurnStatus::Failed);
    let runs4 = rt.runs(&sid).await.unwrap();
    let failed_tid = runs4.last().unwrap().turn_id.clone();
    rt.retry_run(&sid, failed_tid, false).await.unwrap();
    let (_, done5) = collect_turn(&mut sub).await;
    assert_eq!(done5.status, TurnStatus::Failed);
    assert!(
        done5
            .error
            .as_deref()
            .unwrap_or("")
            .contains("output schema validation failed"),
        "{done5:?}"
    );
    rt.shutdown().await;

    // 4. Crash recovery of durable Enqueue inputs preserves output_schema (both pass & fail).
    let data = ws.path().join(".ris-data");
    let store = ris_core::store::JsonlStore::new(data);
    let mut persisted = store.load_runtime_state(&sid).await.unwrap();
    persisted.queue.followups.push(QueuedInput {
        id: "q_rec_bad".into(),
        text: "recovered bad".into(),
        images: vec![],
        created_at: now_ms(),
        durable: true,
        idempotency_key: None,
        output_schema: Some(schema.clone()),
    });
    persisted.queue.followups.push(QueuedInput {
        id: "q_rec_ok".into(),
        text: "recovered ok".into(),
        images: vec![],
        created_at: now_ms(),
        durable: true,
        idempotency_key: None,
        output_schema: Some(schema.clone()),
    });
    store.save_runtime_state(&sid, &persisted).await.unwrap();

    let (rt2, _) = setup(
        ws.path(),
        vec![
            ScriptedTurn::text("bad after recovery"),
            ScriptedTurn::text(r#"{"ok": false}"#),
        ],
    )
    .await;
    rt2.load_session(&sid).await.unwrap();
    for _ in 0..200 {
        let s = rt2.snapshot(&sid).await.unwrap();
        if !s.running && s.queue.followups.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let final_runs = rt2.runs(&sid).await.unwrap();
    let rec_bad = final_runs
        .iter()
        .find(|r| r.text == "recovered bad")
        .unwrap();
    assert_eq!(rec_bad.status, RunStatus::Failed);
    assert!(
        rec_bad
            .error
            .as_deref()
            .unwrap_or("")
            .contains("output schema validation failed")
    );
    assert_eq!(rec_bad.output_schema, Some(schema.clone()));
    let rec_ok = final_runs
        .iter()
        .find(|r| r.text == "recovered ok")
        .unwrap();
    assert_eq!(rec_ok.status, RunStatus::Completed);
    assert_eq!(rec_ok.output_schema, Some(schema));
    rt2.shutdown().await;
}

#[tokio::test]
async fn idempotency_digest_includes_canonical_output_schema_and_keeps_legacy_compat() {
    let ws = tempfile::tempdir().unwrap();
    let schema_a = json!({
        "type": "object",
        "required": ["a"],
        "properties": { "a": { "type": "string" } }
    });
    // Semantically identical schema with different key insertion order.
    let schema_a_reordered = json!({
        "properties": { "a": { "type": "string" } },
        "required": ["a"],
        "type": "object"
    });
    let schema_b = json!({
        "type": "object",
        "required": ["b"],
        "properties": { "b": { "type": "number" } }
    });

    let (rt, mock) = setup(
        ws.path(),
        vec![
            ScriptedTurn::text(r#"{"a": "ok"}"#),
            ScriptedTurn::text("legacy plain ok"),
        ],
    )
    .await;
    let sid = new_session(&rt, PermissionMode::Default).await.meta.id;
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    // 1. Submit with schema_a under key "k-schema".
    let out1 = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "extract".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-schema".into()),
                output_schema: Some(schema_a.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    collect_completed(&mut sub).await;

    // Same key + same schema (even with reordered keys) -> reuses cached outcome.
    let out2 = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "extract".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-schema".into()),
                output_schema: Some(schema_a_reordered.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out1, out2);
    assert_eq!(mock.requests().len(), 1);

    // Same key + different schema -> Conflict.
    let err_diff = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "extract".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-schema".into()),
                output_schema: Some(schema_b.clone()),
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err_diff, RuntimeError::Conflict(_)),
        "{err_diff:?}"
    );

    // Same key + no schema -> Conflict.
    let err_none = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "extract".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-schema".into()),
                output_schema: None,
                ..Default::default()
            },
        )
        .await
        .unwrap_err();
    assert!(
        matches!(err_none, RuntimeError::Conflict(_)),
        "{err_none:?}"
    );

    // 2. Legacy no-schema submission under key "k-plain".
    let plain1 = rt
        .submit(
            &sid,
            SubmitRequest {
                text: "plain".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-plain".into()),
                output_schema: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    collect_completed(&mut sub).await;
    assert_eq!(mock.requests().len(), 2);

    // Restart and verify persisted records (both schema & legacy no-schema).
    rt.shutdown().await;
    let (rt2, mock2) = setup(ws.path(), vec![ScriptedTurn::text("must not run")]).await;

    // Same key + same schema after restart -> cached outcome.
    let out3 = rt2
        .submit(
            &sid,
            SubmitRequest {
                text: "extract".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-schema".into()),
                output_schema: Some(schema_a),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(out1, out3);

    // Same key + different schema after restart -> Conflict.
    assert!(matches!(
        rt2.submit(
            &sid,
            SubmitRequest {
                text: "extract".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-schema".into()),
                output_schema: Some(schema_b),
                ..Default::default()
            },
        )
        .await,
        Err(RuntimeError::Conflict(_))
    ));

    // Legacy no-schema record: same key without schema -> cached outcome;
    // same key with schema -> Conflict.
    let plain2 = rt2
        .submit(
            &sid,
            SubmitRequest {
                text: "plain".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-plain".into()),
                output_schema: None,
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(plain1, plain2);
    assert!(matches!(
        rt2.submit(
            &sid,
            SubmitRequest {
                text: "plain".into(),
                mode: SubmitMode::StartOrReject,
                idempotency_key: Some("k-plain".into()),
                output_schema: Some(schema_a_reordered),
                ..Default::default()
            },
        )
        .await,
        Err(RuntimeError::Conflict(_))
    ));
    assert!(mock2.requests().is_empty());
    rt2.shutdown().await;
}
