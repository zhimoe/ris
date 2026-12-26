use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ris_tui::app::{App, Overlay, TuiOptions};
use ris_tui::host::TuiAction;
use ris_tui::render::{RenderCache, draw};
use ris_wire::*;
use serde_json::json;

fn meta(todos: Vec<TodoItem>) -> SessionMeta {
    SessionMeta {
        id: SessionId::parse("sess_demo12345678").unwrap(),
        title: "Fix the parser".into(),
        cwd: "/Users/dev/project".into(),
        created_at: 1_700_000_000_000,
        updated_at: 1_700_000_000_000,
        parent: None,
        provider: "anthropic".into(),
        model: "claude-opus-5-5".into(),
        effort: None,
        mode: PermissionMode::Default,
        leaf: None,
        leaf_authoritative: true,
        todos,
        usage: Usage {
            input_tokens: 12000,
            output_tokens: 3400,
            cache_read_tokens: 5000,
            ..Default::default()
        },
        cost_usd: 0.0,
    }
}

fn snapshot_with(items: Vec<Item>, todos: Vec<TodoItem>, running: bool) -> SessionSnapshot {
    SessionSnapshot {
        meta: meta(todos),
        items,
        queue: QueueState::default(),
        running,
        last_seq: 42,
        context: ContextUsage {
            used_tokens: 24_000,
            context_window: 200_000,
            last_input_tokens: 20_000,
            last_output_tokens: 4_000,
            cache_read_tokens: 5_000,
            estimated: false,
            cost_usd: 0.1234,
        },
        git_branch: Some("main".into()),
        pending: PendingRequests::default(),
        active_goal: None,
    }
}

fn models_response() -> ModelsResponse {
    ModelsResponse {
        providers: vec![ProviderModels {
            default_model: None,
            id: "anthropic".into(),
            kind: "anthropic".into(),
            models: vec![ModelInfo {
                id: "claude-opus-5-5".into(),
                display_name: Some("Claude Opus 5.5".into()),
                context_window: 1_000_000,
                max_output_tokens: 128_000,
                input_cost_per_mtok: 4.0,
                output_cost_per_mtok: 20.0,
                cache_read_cost_per_mtok: Some(0.2),
                supports_reasoning: true,
            }],
        }],
        default_provider: Some("anthropic".into()),
        default_model: Some("claude-opus-5-5".into()),
    }
}

fn harness(
    snapshot: SessionSnapshot,
    width: u16,
    height: u16,
) -> (App, Terminal<TestBackend>, RenderCache) {
    let app = App::new(snapshot, models_response(), TuiOptions::default());
    let terminal = Terminal::new(TestBackend::new(width, height)).unwrap();
    (app, terminal, RenderCache::new())
}

fn render(app: &mut App, terminal: &mut Terminal<TestBackend>, cache: &mut RenderCache) -> String {
    terminal.draw(|f| draw(f, app, cache)).unwrap();
    let buffer = terminal.backend().buffer();
    let width = terminal.size().unwrap().width as usize;
    let content = buffer.content();
    let mut out = String::new();
    for row in content.chunks(width) {
        let line: String = row.iter().map(|c| c.symbol()).collect();
        out.push_str(line.trim_end());
        out.push('\n');
    }
    out
}

fn key(code: KeyCode, mods: KeyModifiers) -> KeyEvent {
    KeyEvent::new(code, mods)
}

fn sample_items() -> Vec<Item> {
    let mut user = Item::new(
        ItemKind::UserMessage {
            text: "Fix the parser in src/parser.rs".into(),
            images: vec![],
        },
        None,
    )
    .finish(ItemStatus::Completed);
    user.id = ItemId::from("item_user1");
    let mut reasoning = Item::new(
        ItemKind::Reasoning {
            text: "Checking parser tests first.\nThen inspect tokenizer edge cases.".into(),
            signature: None,
            redacted: None,
            model: Some("claude-opus-5-5".into()),
            duration_ms: Some(2100),
        },
        None,
    )
    .finish(ItemStatus::Completed);
    reasoning.id = ItemId::from("item_think1");
    let mut agent = Item::new(
        ItemKind::AgentMessage {
            text: "Sure — I'll inspect `src/parser.rs` first.\n\n- Read the failing test\n- Patch the tokenizer\n\n```rust\nfn parse() -> Result<()> { todo!() }\n```".into(),
        },
        None,
    )
    .finish(ItemStatus::Completed);
    agent.id = ItemId::from("item_agent1");
    let mut read = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("call_1"),
            name: "read".into(),
            arguments: json!({"path": "src/parser.rs"}),
            output: Some(
                "    1| fn hidden_read_line() {\n    2|     secret_body_line\n    3| }".into(),
            ),
            is_error: false,
            presentation: Some(
                ToolPresentation::new(ToolKind::Read, "Read src/parser.rs")
                    .with_summary("lines 1-20 of 120"),
            ),
            progress: None,
            duration_ms: Some(210),
            file_changes: vec![],
            images: vec![],
        },
        None,
    )
    .finish(ItemStatus::Completed);
    read.id = ItemId::from("item_read1");
    let diff = "--- a/src/parser.rs\n+++ b/src/parser.rs\n@@ -1,2 +1,2 @@\n-fn parse() {\n+fn parse() -> Result<()> {\n     Ok(())\n";
    let mut edit = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("call_2"),
            name: "edit".into(),
            arguments: json!({"path": "src/parser.rs"}),
            output: Some("Edited `src/parser.rs` (+1 -1 lines).".into()),
            is_error: false,
            presentation: Some(
                ToolPresentation::new(ToolKind::Edit, "Edit src/parser.rs")
                    .with_summary("+1 -1")
                    .with_diff(diff),
            ),
            progress: None,
            duration_ms: Some(12),
            file_changes: vec![FileChange {
                path: "src/parser.rs".into(),
                before_hash: Some("a".into()),
                after_hash: Some("b".into()),
                added: 1,
                removed: 1,
            }],
            images: vec![],
        },
        None,
    )
    .finish(ItemStatus::Completed);
    edit.id = ItemId::from("item_edit1");
    let mut comp = Item::new(
        ItemKind::Compaction {
            summary: "## Goal\nFix parser".into(),
            tokens_before: 48_200,
            tokens_after: 9_100,
        },
        None,
    )
    .finish(ItemStatus::Completed);
    comp.id = ItemId::from("item_comp1");
    vec![user, reasoning, agent, read, edit, comp]
}

fn todos() -> Vec<TodoItem> {
    vec![
        TodoItem::completed("Read failing test"),
        TodoItem::in_progress("Patch tokenizer"),
        TodoItem::pending("Run cargo test"),
    ]
}

#[test]
fn renders_transcript_header_sidebar_and_toggles_details() {
    let mut app_snapshot = snapshot_with(sample_items(), todos(), false);
    app_snapshot.meta.cwd = "/tmp/project".into();
    let (mut app, mut terminal, mut cache) = harness(app_snapshot, 124, 38);
    let text = render(&mut app, &mut terminal, &mut cache);
    // No redundant top header bar echoing the user message; sidebar is off by default.
    assert!(
        !text.contains("SESSION"),
        "sidebar should default off: {text}"
    );
    assert!(
        text.contains("▸ auto · claude-opus-5-5 · /tmp/project (main)"),
        "{text}"
    );
    assert!(
        text.contains("ctx 12% · ↑12k ↓3.4k tok"),
        "status line telemetry: {text}"
    );
    assert!(
        !text.contains("You"),
        "user prefix should be omitted: {text}"
    );
    assert!(text.contains("▌ Fix the parser in src/parser.rs"), "{text}");
    assert!(text.contains("Sure — I'll inspect"), "{text}");
    // Consecutive tools group by semantic category (Explore / Edit / Command) like Mote & Jig.
    assert!(
        text.contains("Explored 1 file (parser.rs)"),
        "expected semantic explore summary: {text}"
    );
    assert!(
        text.contains("Edited 1 file (parser.rs)"),
        "expected semantic edit summary: {text}"
    );
    assert!(text.contains("Thought for 2.1s"), "{text}");
    assert!(text.contains("Context compacted"), "{text}");
    // Collapsed tool details hide output and diff.
    assert!(
        !text.contains("hidden_read_line"),
        "collapsed read output should be hidden: {text}"
    );
    assert!(
        !text.contains("+fn parse() -> Result"),
        "collapsed diff should be hidden: {text}"
    );
    // Collapsed thinking shows only a preview line, not the full block.
    assert!(text.contains("✧ Thought for 2.1s"), "{text}");
    assert!(!text.contains("Checking parser tests first."), "{text}");
    assert!(!text.contains('\u{1b}'));

    // Ctrl+O expands tools (output + diff).
    app.handle_key(key(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Read src/parser.rs"), "{text}");
    assert!(text.contains("Edit src/parser.rs"), "{text}");
    assert!(
        text.contains("hidden_read_line"),
        "expanded read output: {text}"
    );
    assert!(text.contains("secret_body_line"), "{text}");
    assert!(
        text.contains("+fn parse() -> Result<()>"),
        "expanded diff: {text}"
    );
    assert!(text.contains("-fn parse() {"), "{text}");

    // Ctrl+T expands thinking.
    app.handle_key(key(KeyCode::Char('t'), KeyModifiers::CONTROL));
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Checking parser tests first."), "{text}");
    assert!(
        text.contains("Then inspect tokenizer edge cases."),
        "{text}"
    );

    // Ctrl+B toggles the optional sidebar on.
    app.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("SESSION"), "{text}");
    assert!(text.contains("CONTEXT"), "{text}");
    assert!(text.contains("PLAN"), "{text}");
    assert!(text.contains("FILES"), "{text}");
    assert!(text.contains("Patch tokenizer"), "{text}");
    assert!(text.contains("12%"), "sidebar percent: {text}");

    // Narrow terminal hides the sidebar gracefully even when toggled on.
    let (mut narrow_app, mut narrow_term, mut narrow_cache) =
        harness(snapshot_with(sample_items(), todos(), false), 80, 24);
    narrow_app.handle_key(key(KeyCode::Char('b'), KeyModifiers::CONTROL));
    let text = render(&mut narrow_app, &mut narrow_term, &mut narrow_cache);
    assert!(
        !text.contains("SESSION"),
        "sidebar must be hidden on narrow terminals: {text}"
    );
    assert!(text.contains("Fix the parser"), "{text}");
    assert!(
        text.contains("Plan 1/3"),
        "todo strip shows when sidebar is hidden: {text}"
    );
    for line in text.lines() {
        assert!(line.chars().count() <= 80, "line overflow: {line}");
    }
}

#[test]
fn multiline_paste_and_continuation_keys_work() {
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(vec![], vec![], false), 100, 30);
    let _ = app.take_actions(); // drain initial Subscribe action
    app.handle_paste("line one\r\nline two\nline three");
    assert_eq!(app.input.text, "line one\nline two\nline three");
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("3 lines"), "multiline indicator: {text}");

    // Backslash + Enter inserts a newline without submitting.
    app.input.clear();
    for ch in "first\\".chars() {
        app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    for ch in "second".chars() {
        app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    assert_eq!(app.input.text, "first\nsecond");
    assert!(app.take_actions().is_empty());

    // Alt+Enter inserts a newline without submitting.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(app.input.text, "first\nsecond\n");
    assert!(app.take_actions().is_empty());
}

#[test]
fn sticky_turn_header_and_resync_scroll_preservation_and_windowed_plan() {
    let mut user = Item::new(
        ItemKind::UserMessage {
            text: "Explain the sticky header design".into(),
            images: vec![],
        },
        None,
    );
    user.id = ItemId::from("item_u_sticky");
    user.status = ItemStatus::Completed;

    // Tall assistant response so the user message scrolls above the viewport.
    let body = (1..=40)
        .map(|i| format!("Paragraph line {i}: detailing viewport composition."))
        .collect::<Vec<_>>()
        .join("\n");
    let mut agent = Item::new(ItemKind::AgentMessage { text: body }, None);
    agent.id = ItemId::from("item_a_sticky");
    agent.status = ItemStatus::Completed;

    let snap = snapshot_with(vec![user, agent], vec![], false);
    let (mut app, mut terminal, mut cache) = harness(snap.clone(), 90, 20);
    let text = render(&mut app, &mut terminal, &mut cache);
    // At bottom of a tall turn, row 0 pins the owning user message with `lines above`.
    let first_line = text.lines().next().unwrap_or("");
    assert!(
        first_line.contains("Explain the sticky header design"),
        "expected sticky turn header on row 0: {first_line}"
    );
    assert!(
        first_line.contains("lines above"),
        "expected lines-above hint: {first_line}"
    );

    // Scroll up into history -> shows `End ⇣`, and same-session resync preserves scroll!
    app.scroll_by(-5);
    let saved_top = app.scroll.top;
    assert!(!app.scroll.follow);
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(
        text.lines().next().unwrap_or("").contains("End ⇣"),
        "{text}"
    );

    app.handle_result(ris_tui::ActionResult::Snapshot {
        snapshot: Box::new(snap),
        switch: false,
    });
    assert!(!app.scroll.follow, "resync must not reset scroll.follow");
    assert_eq!(app.scroll.top, saved_top, "resync must preserve scroll.top");

    // Pressing End with empty input jumps back to bottom.
    app.handle_key(key(KeyCode::End, KeyModifiers::NONE));
    assert!(app.scroll.follow);

    // Windowed plan strip: 10 todos with step 6 in_progress shows earlier & more markers.
    let many_todos: Vec<TodoItem> = (1..=10)
        .map(|i| {
            if i < 6 {
                TodoItem::completed(format!("Step {i}"))
            } else if i == 6 {
                TodoItem::in_progress(format!("Step {i}"))
            } else {
                TodoItem::pending(format!("Step {i}"))
            }
        })
        .collect();
    let (mut p_app, mut p_term, mut p_cache) =
        harness(snapshot_with(vec![], many_todos, false), 90, 26);
    let p_text = render(&mut p_app, &mut p_term, &mut p_cache);
    assert!(p_text.contains("Plan 5/10"), "{p_text}");
    assert!(p_text.contains("earlier"), "{p_text}");
    assert!(p_text.contains("more"), "{p_text}");
    assert!(p_text.contains("Step 6"), "{p_text}");
}

#[test]
fn approval_and_question_modals_render_and_emit_choices() {
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(vec![], vec![], false), 100, 32);
    let req = ApprovalRequest {
        request_id: RequestId::from("req_1"),
        call_id: CallId::from("call_1"),
        tool: "shell".into(),
        arguments: json!({"command": "cargo test --all"}),
        summary: "cargo test --all".into(),
        preview: Some("Sandbox: seatbelt\n$ cargo test --all".into()),
        provenance: PermissionProvenance::new(
            "mode_default",
            Some("default"),
            Some("shell execution requires approval in this mode"),
        ),
    };
    app.handle_event(AgentEvent {
        seq: 1,
        session_id: app.session_id(),
        turn_id: None,
        timestamp: 0,
        payload: EventPayload::ApprovalRequested { request: req },
    });
    assert!(matches!(app.overlay, Some(Overlay::Approval(_))));
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Permission required"), "{text}");
    assert!(text.contains("cargo test --all"), "{text}");
    assert!(text.contains("Allow once"), "{text}");
    assert!(text.contains("Allow for session"), "{text}");
    assert!(text.contains("Deny"), "{text}");
    assert!(text.contains("mode_default"), "{text}");
    let _ = app.take_actions();

    app.handle_key(key(KeyCode::Char('2'), KeyModifiers::NONE));
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::Approve {
            choice: ApprovalChoice::AllowSession,
            ..
        }
    )));
    assert!(app.overlay.is_none());

    // Resolve event closes/reopens nothing; then a question with options.
    app.handle_event(AgentEvent {
        seq: 2,
        session_id: app.session_id(),
        turn_id: None,
        timestamp: 0,
        payload: EventPayload::ApprovalResolved {
            request_id: RequestId::from("req_1"),
            choice: Some(ApprovalChoice::AllowSession),
            cancelled: false,
        },
    });
    let q = QuestionRequest {
        request_id: RequestId::from("req_q"),
        question: "Which database should I use?".into(),
        options: vec!["Postgres".into(), "SQLite".into()],
        allow_free_text: true,
    };
    app.handle_event(AgentEvent {
        seq: 3,
        session_id: app.session_id(),
        turn_id: None,
        timestamp: 0,
        payload: EventPayload::QuestionRequested { request: q },
    });
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Question"), "{text}");
    assert!(text.contains("Which database"), "{text}");
    assert!(text.contains("Postgres"), "{text}");
    assert!(text.contains("Other"), "{text}");
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE)); // selects "Other…" -> custom input
    assert!(matches!(&app.overlay, Some(Overlay::Question(q)) if q.custom));
    for ch in "duckdb".chars() {
        app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("duckdb"), "{text}");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = app.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, TuiAction::Answer { answer, .. } if answer == "duckdb"))
    );

    // Delayed FIFO: an approval requested while a user overlay is open waits.
    let (mut app2, _t, _c) = harness(snapshot_with(vec![], vec![], true), 100, 30);
    app2.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(matches!(app2.overlay, Some(Overlay::Palette(_))));
    let req2 = ApprovalRequest {
        request_id: RequestId::from("req_2"),
        call_id: CallId::from("call_2"),
        tool: "write".into(),
        arguments: json!({}),
        summary: "Write x".into(),
        preview: None,
        provenance: PermissionProvenance::new("mode_default", None, None),
    };
    app2.handle_event(AgentEvent {
        seq: 4,
        session_id: app2.session_id(),
        turn_id: None,
        timestamp: 0,
        payload: EventPayload::ApprovalRequested { request: req2 },
    });
    assert!(
        matches!(app2.overlay, Some(Overlay::Palette(_))),
        "approval must wait behind an open palette"
    );
    app2.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        matches!(app2.overlay, Some(Overlay::Approval(_))),
        "approval appears after the palette closes"
    );
}

#[test]
fn slash_commands_palette_pickers_and_input_modes() {
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(vec![], vec![], false), 100, 30);
    for ch in "/mod".chars() {
        app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let sugg: Vec<&str> = app.slash_suggestions().iter().map(|c| c.name).collect();
    assert!(
        sugg.contains(&"model") && sugg.contains(&"mode"),
        "{sugg:?}"
    );
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("/model"), "{text}");
    assert!(text.contains("/mode"), "{text}");
    // Enter executes the highlighted command (/model) which asks for models and opens the picker.
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(a, TuiAction::ListModels)));
    assert!(matches!(app.overlay, Some(Overlay::Models(_))));

    // Feed models result and pick with the keyboard.
    app.handle_result(ris_tui::ActionResult::Models(Ok(models_response())));
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(a, TuiAction::SetModel { provider, model, .. } if provider == "anthropic" && model == "claude-opus-5-5")));
    assert!(app.overlay.is_none());

    // Command palette: search "rew" and run rewind (no messages -> toast, overlay closes).
    app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
    for ch in "rew".chars() {
        app.handle_key(key(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    assert!(
        app.toast
            .as_ref()
            .map(|t| t.text.contains("rewind"))
            .unwrap_or(false)
    );

    // /new emits CreateSession.
    app.input.set_text("/new");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.take_actions()
            .iter()
            .any(|a| matches!(a, TuiAction::CreateSession))
    );

    // Enter while idle submits; Tab while running queues; Enter while running steers.
    app.input.set_text("hello");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(a, TuiAction::Submit { req, .. } if req.text == "hello" && req.mode == SubmitMode::StartOrSteer)));
    // Rejected submission restores the input.
    app.handle_result(ris_tui::ActionResult::Submit(Ok(SubmitOutcome::rejected(
        "busy",
    ))));
    assert_eq!(app.input.text, "hello");

    let (mut running, _t, _c) = harness(snapshot_with(vec![], vec![], true), 100, 30);
    running.input.set_text("steer me");
    running.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = running.take_actions();
    assert!(actions.iter().any(
        |a| matches!(a, TuiAction::Submit { req, .. } if req.mode == SubmitMode::StartOrSteer)
    ));
    running.input.set_text("queue me");
    running.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    let actions = running.take_actions();
    assert!(actions.iter().any(|a| matches!(a, TuiAction::Submit { req, .. } if req.text == "queue me" && req.mode == SubmitMode::StartOrQueue)));

    // Shift+Tab cycles the mode (auto <-> yolo).
    let (mut modal, _t2, _c2) = harness(snapshot_with(vec![], vec![], false), 100, 30);
    modal.handle_key(key(KeyCode::BackTab, KeyModifiers::SHIFT));
    assert!(modal.take_actions().iter().any(|a| matches!(
        a,
        TuiAction::SetMode {
            mode: PermissionMode::Yolo,
            ..
        }
    )));

    // /rewind picker on a session with user messages selects the latest message and emits Rewind.
    let (mut rw, mut rt, mut rc) = harness(snapshot_with(sample_items(), vec![], false), 100, 30);
    rw.run_command("rewind", "");
    assert!(matches!(rw.overlay, Some(Overlay::Rewind(_))));
    let text = render(&mut rw, &mut rt, &mut rc);
    assert!(text.contains("Rewind to before a message"), "{text}");
    rw.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = rw.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, TuiAction::Rewind { entry_id, .. } if entry_id.0 == "item_user1"))
    );

    // /provider alias lists models and switches on Enter; `/provider <id> <model>`
    // and `/model <provider>/<custom-model>` switch directly.
    let (mut prov_app, mut pt, mut pc) = harness(snapshot_with(vec![], vec![], false), 100, 30);
    prov_app.handle_result(ris_tui::ActionResult::Models(Ok(ModelsResponse {
        providers: vec![
            ProviderModels {
                default_model: None,
                id: "deepseek".into(),
                kind: "openai_chat".into(),
                models: vec![ModelInfo::simple("deepseek-chat", 128_000)],
            },
            ProviderModels {
                default_model: None,
                id: "gemini".into(),
                kind: "gemini".into(),
                models: vec![ModelInfo::simple("gemini-2.5-pro", 1_048_576)],
            },
        ],
        default_provider: Some("deepseek".into()),
        default_model: Some("deepseek-chat".into()),
    })));
    prov_app.run_command("provider", "");
    assert!(matches!(prov_app.overlay, Some(Overlay::Models(_))));
    let text = render(&mut prov_app, &mut pt, &mut pc);
    assert!(text.contains("Models"), "{text}");
    assert!(text.contains("deepseek"), "{text}");
    assert!(text.contains("gemini"), "{text}");
    // Select second provider (gemini) and press Enter.
    prov_app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    prov_app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    let actions = prov_app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SetModel { provider, model, .. }
            if provider == "gemini" && model == "gemini-2.5-pro"
    )));

    // Direct `/provider deepseek deepseek-reasoner`
    prov_app.run_command("provider", "deepseek deepseek-reasoner");
    let actions = prov_app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SetModel { provider, model, .. }
            if provider == "deepseek" && model == "deepseek-reasoner"
    )));

    // Direct `/model gemini/gemini-3-flash-preview` (custom model id on network provider)
    prov_app.run_command("model", "gemini/gemini-3-flash-preview");
    let actions = prov_app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SetModel { provider, model, .. }
            if provider == "gemini" && model == "gemini-3-flash-preview"
    )));

    // Fork emits Fork when idle.
    rw.run_command("fork", "");
    assert!(
        rw.take_actions()
            .iter()
            .any(|a| matches!(a, TuiAction::Fork { .. }))
    );

    // /mode picker selects Yolo (auto -> yolo).
    let (mut md, _t3, _c3) = harness(snapshot_with(vec![], vec![], false), 100, 30);
    md.run_command("mode", "");
    md.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
    md.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(md.take_actions().iter().any(|a| matches!(
        a,
        TuiAction::SetMode {
            mode: PermissionMode::Yolo,
            ..
        }
    )));
}

#[test]
fn scrolling_anchors_when_reading_and_new_output_hint_appears() {
    let items: Vec<Item> = (0..60)
        .map(|i| {
            let mut it = Item::new(ItemKind::AgentMessage { text: format!("Message number {i} with enough text to wrap across several lines when the terminal is only eighty columns wide, ensuring the transcript overflows the viewport comfortably.") }, None).finish(ItemStatus::Completed);
            it.id = ItemId::from(format!("item_m{i}"));
            it
        })
        .collect();
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(items, vec![], false), 80, 24);
    let _ = render(&mut app, &mut terminal, &mut cache);
    assert!(app.scroll.follow);
    assert!(
        app.scroll.max > 20,
        "transcript must overflow: max={}",
        app.scroll.max
    );
    assert_eq!(app.scroll.top, app.scroll.max);

    // Scroll up with the wheel.
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::ScrollUp,
        column: 10,
        row: 10,
        modifiers: KeyModifiers::NONE,
    });
    let _ = render(&mut app, &mut terminal, &mut cache);
    assert!(!app.scroll.follow);
    let anchored_top = app.scroll.top;
    assert!(anchored_top < app.scroll.max);

    // New output arrives while scrolled up: viewport stays anchored and a hint appears.
    let last_id = app.session.items.last().unwrap().id.clone();
    app.handle_event(AgentEvent {
        seq: 43,
        session_id: app.session_id(),
        turn_id: None,
        timestamp: 0,
        payload: EventPayload::ItemDelta {
            item_id: last_id,
            delta: ItemDelta::Text {
                delta: "\n\nmore streaming text\nmore lines\nand more".into(),
            },
        },
    });
    let text = render(&mut app, &mut terminal, &mut cache);
    assert_eq!(
        app.scroll.top, anchored_top,
        "reader position must not jump while scrolled up"
    );
    assert!(app.scroll.new_output);
    assert!(
        text.contains("new output"),
        "hint should be visible: {text}"
    );

    // Page down to the bottom resumes following and clears the hint.
    for _ in 0..30 {
        app.handle_key(key(KeyCode::PageDown, KeyModifiers::NONE));
    }
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(app.scroll.follow);
    assert_eq!(app.scroll.top, app.scroll.max);
    assert!(!app.scroll.new_output);
    assert!(!text.contains("new output"));
    assert!(
        text.contains("Message number 59"),
        "bottom content visible: {text}"
    );

    // Escape/PageUp semantics don't mutate input and remain panic-free at 80x24.
    let _ = render(&mut app, &mut terminal, &mut cache);
}

#[test]
fn streaming_items_and_running_states_render_without_panics() {
    let snap = snapshot_with(vec![], vec![], true);
    let (mut app, mut terminal, mut cache) = harness(snap, 100, 30);
    let sid = app.session_id();
    let mut ev_seq = 10u64;
    let mut next = |payload: EventPayload| {
        ev_seq += 1;
        AgentEvent {
            seq: ev_seq,
            session_id: sid.clone(),
            turn_id: Some(TurnId::from("turn_1")),
            timestamp: 0,
            payload,
        }
    };
    let item = Item::new(
        ItemKind::AgentMessage {
            text: String::new(),
        },
        Some(TurnId::from("turn_1")),
    );
    let id = item.id.clone();
    app.handle_event(next(EventPayload::TurnStarted {
        trigger: "user".into(),
    }));
    app.handle_event(next(EventPayload::ItemStarted { item }));
    app.handle_event(next(EventPayload::ItemDelta {
        item_id: id.clone(),
        delta: ItemDelta::Text {
            delta: "Hello ".into(),
        },
    }));
    app.handle_event(next(EventPayload::ItemDelta {
        item_id: id.clone(),
        delta: ItemDelta::Text {
            delta: "**Ris**".into(),
        },
    }));
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Hello"), "{text}");
    assert!(app.activity.contains("Writing"), "{}", app.activity);
    assert!(
        text.contains("Thinking") || text.contains("Working") || text.contains("Writing"),
        "{text}"
    );

    // Tool call running with spinner and progress.
    let tool = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("call_9"),
            name: "shell".into(),
            arguments: json!({"command": "cargo test"}),
            output: None,
            is_error: false,
            presentation: Some(
                ToolPresentation::new(ToolKind::Exec, "Shell").with_summary("cargo test"),
            ),
            progress: None,
            duration_ms: None,
            file_changes: vec![],
            images: vec![],
        },
        Some(TurnId::from("turn_1")),
    );
    let tid = tool.id.clone();
    app.handle_event(next(EventPayload::ItemStarted { item: tool }));
    app.handle_event(next(EventPayload::ItemProgress {
        item_id: tid.clone(),
        message: "compiling ris-core".into(),
    }));
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Running command…"), "{text}");
    assert!(text.contains("cargo test"), "{text}");
    assert!(text.contains("compiling ris-core"), "{text}");

    // A hostile output full of ANSI escapes must be sanitized.
    let evil = Item::new(
        ItemKind::AgentMessage {
            text: "safe text \u{1b}[2J\u{1b}]0;pwned\u{07} after".into(),
        },
        Some(TurnId::from("turn_1")),
    );
    let evil_id = evil.id.clone();
    app.verbose_tools = true;
    app.handle_event(next(EventPayload::ItemStarted { item: evil }));
    app.handle_event(next(EventPayload::ItemCompleted {
        item: Item::new(
            ItemKind::AgentMessage {
                text: "safe text  after".into(),
            },
            Some(TurnId::from("turn_1")),
        )
        .finish(ItemStatus::Completed),
    }));
    let _ = evil_id;
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("safe text"), "{text}");
    assert!(!text.contains('\u{1b}'));
    assert!(!text.contains("pwned"));
    assert!(!text.contains("[2J"));

    app.handle_event(next(EventPayload::TurnCompleted(TurnCompletedInfo {
        status: TurnStatus::Completed,
        usage: Usage::default(),
        error: None,
        duration_ms: 0,
        model_ms: 0,
        tool_ms: 0,
        time_to_first_token_ms: 0,
        time_to_first_tool_ms: 0,
        time_to_first_useful_result_ms: 0,
        approval_wait_ms: 0,
        model_rounds: 0,
        tool_calls: 0,
        cache_hit_tokens: 0,
    })));
    assert!(!app.running);
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Enter send"), "{text}");
}

#[test]
fn statusline_degrades_without_overflow() {
    for width in [124u16, 90, 70, 60, 40, 30] {
        let (mut app, mut terminal, mut cache) =
            harness(snapshot_with(vec![], vec![], false), width, 24);
        let text = render(&mut app, &mut terminal, &mut cache);
        for line in text.lines() {
            assert!(
                line.chars().count() <= width as usize,
                "width {width}: line overflow: {line}"
            );
        }
        assert!(text.contains("▸ auto"), "width {width}: {text}");
        assert!(text.contains("claude-opus-5-5"), "width {width}: {text}");
        if width >= 60 {
            assert!(text.contains("ctx 12%"), "width {width}: {text}");
        }
        let footer = text
            .lines()
            .find(|line| line.contains("▸ auto"))
            .unwrap_or("");
        assert!(
            !footer.contains('$'),
            "width {width}: cost must not appear in statusline: {footer}"
        );
    }
}

#[test]
fn connection_aliases_bypass_history_and_model_controls_are_distinct() {
    let (mut app, _, _) = harness(snapshot_with(vec![], vec![], false), 100, 30);
    let history = app.input.history.clone();
    for input in ["/login openai", "/connect openai forbidden-key", "/models"] {
        app.input.set_text(input);
        app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
        match input {
            "/login openai" => assert_eq!(app.connect_request.take().as_deref(), Some("openai")),
            "/models" => assert!(matches!(app.overlay, Some(Overlay::Models(_)))),
            _ => assert!(app.connect_request.is_none()),
        }
        if input != "/models" {
            assert_eq!(app.input.history, history);
        }
    }
    app.handle_key(key(KeyCode::Char('d'), KeyModifiers::CONTROL));
    let actions = app.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, TuiAction::SaveDefault { .. }))
    );
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, TuiAction::SetModel { .. }))
    );
    app.providers[0].default_model = Some("named-default".into());
    app.run_command("providers", "anthropic");
    assert!(
        app.take_actions()
            .iter()
            .any(|a| matches!(a,TuiAction::SetModel{model,..} if model=="named-default"))
    );
}

#[test]
fn slash_model_default_saves_current_or_custom_model_and_guards_remote() {
    let (mut app, _, _) = harness(snapshot_with(vec![], vec![], false), 100, 30);

    // `/model default` with no args saves the active session model without emitting SetModel.
    app.run_command("model", "default");
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SaveDefault { provider, model }
            if provider == "anthropic" && model == "claude-opus-5-5"
    )));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, TuiAction::SetModel { .. }))
    );

    // `/model default <provider/model>` matching current model saves default without redundant SetModel.
    app.run_command("model", "default anthropic/claude-opus-5-5");
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SaveDefault { provider, model }
            if provider == "anthropic" && model == "claude-opus-5-5"
    )));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, TuiAction::SetModel { .. }))
    );

    // `/model default <provider/model>` supports unlisted custom model IDs, switching and saving.
    app.run_command("model", "default anthropic/claude-custom-flash");
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SetModel { provider, model, .. }
            if provider == "anthropic" && model == "claude-custom-flash"
    )));
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::SaveDefault { provider, model }
            if provider == "anthropic" && model == "claude-custom-flash"
    )));

    // Remote sessions do not emit SaveDefault.
    app.manages_providers = false;
    app.run_command("model", "default anthropic/claude-custom-flash");
    assert!(app.take_actions().is_empty());
}

#[test]
fn welcome_and_topic_help_adapt_to_available_space() {
    for (width, height) in [(20, 8), (36, 12), (58, 18), (79, 24), (110, 32), (144, 42)] {
        let (mut app, mut terminal, mut cache) =
            harness(snapshot_with(vec![], vec![], false), width, height);
        let screen = render(&mut app, &mut terminal, &mut cache);

        assert!(
            screen.contains(&format!("{APP_MARK} {APP_NAME}")),
            "{screen}"
        );
        assert!(screen.contains(&format!("v{APP_VERSION}")), "{screen}");
        if width >= 58 {
            assert!(screen.contains(APP_TAGLINE), "{screen}");
        }
        assert_eq!(screen.matches("Shortcuts").count(), 1, "{screen}");
        assert!(screen.contains("/help"), "{screen}");
        if width >= 79 {
            assert!(screen.contains("/help · /connect · /model · /sessions"));
            assert!(screen.contains(&"─".repeat(width as usize - 2)));
        }
        app.run_command("help", "model");
        let help = render(&mut app, &mut terminal, &mut cache);

        assert!(help.contains("/model"), "{help}");
        if width >= 58 {
            assert!(help.contains("Ctrl+D"), "{help}");
        }
    }
}

#[test]
fn slash_and_palette_follow_selection_and_exact_match_wins() {
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(vec![], vec![], false), 70, 17);
    app.input.set_text("/mode");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Modes(_))));
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    for palette in [false, true] {
        if palette {
            app.input.clear();
            app.handle_key(key(KeyCode::Char('p'), KeyModifiers::CONTROL));
        } else {
            app.input.set_text("/");
        }
        for _ in 1..ris_tui::command::COMMANDS.len() {
            app.handle_key(key(KeyCode::Down, KeyModifiers::NONE));
        }
        let text = render(&mut app, &mut terminal, &mut cache);
        assert!(text.contains("▸ /quit"), "{text}");
        app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    }
    app.run_command("quit", "unexpected");
    assert!(!app.should_quit);
    app.run_command("help", "models");
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(
        text.contains("/connect") && text.contains("/model"),
        "{text}"
    );
}

#[test]
fn remote_views_do_not_offer_local_connection_actions() {
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(vec![], vec![], false), 100, 26);
    app.manages_providers = false;
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("/status") && !text.contains("/connect"));
    app.input.set_text("/con");
    assert!(
        !app.slash_suggestions()
            .iter()
            .any(|cmd| cmd.name == "connect")
    );
    app.input.clear();
    app.run_command("help", "models");
    assert!(!render(&mut app, &mut terminal, &mut cache).contains("/connect"));
    app.run_command("model", "");
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(!text.contains("Ctrl+D") && !text.contains("Ctrl+N"));
}

#[test]
fn help_modal_left_border_is_continuous_over_cjk_transcript() {
    let mut items = Vec::new();
    for i in 0..8 {
        let mut msg = Item::new(
            ItemKind::AgentMessage {
                text: format!(
                    "这是一段很长的中文测试内容用于覆盖弹窗左侧边界验证宽字符不会截断边框第{i}行"
                ),
            },
            None,
        );
        msg.id = ItemId::from(format!("cjk_{i}"));
        msg.status = ItemStatus::Completed;
        items.push(msg);
    }
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(items, vec![], false), 100, 28);
    app.run_command("help", "");
    let _ = render(&mut app, &mut terminal, &mut cache);
    let buf = terminal.backend().buffer();

    // Locate the top-left corner `╭` of the Help modal.
    let mut corner = None;
    for y in 0..buf.area.height {
        for x in 0..buf.area.width {
            if buf[(x, y)].symbol() == "╭" {
                // Verify this is the Help modal (title contains "Help").
                let row: String = (x..buf.area.width)
                    .map(|cx| buf[(cx, y)].symbol())
                    .collect();
                if row.contains("Help") {
                    corner = Some((x, y));
                    break;
                }
            }
        }
        if corner.is_some() {
            break;
        }
    }
    let (mx, my) = corner.expect("expected Help modal top-left corner");
    assert!(mx > 0, "modal should be centered away from x=0");

    let mut bottom_y = my;
    for y in (my + 1)..buf.area.height {
        let sym = buf[(mx, y)].symbol();
        if sym == "╰" {
            bottom_y = y;
            break;
        }
        assert_eq!(sym, "│", "broken left border at ({mx}, {y}): {sym:?}");
        let left_sym = buf[(mx - 1, y)].symbol();
        assert!(
            ris_tui::text::text_width(left_sym) <= 1,
            "wide glyph {left_sym:?} at ({}, {y}) would eat left border",
            mx - 1
        );
    }
    assert!(bottom_y > my + 2, "expected multi-row Help modal");
}

#[test]
fn clear_and_resume_slash_commands_work() {
    let (mut app, mut terminal, mut cache) = harness(snapshot_with(vec![], vec![], false), 100, 26);
    let _ = app.take_actions();

    app.run_command("clear", "");
    let actions = app.take_actions();
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, TuiAction::CreateSession)),
        "expected /clear to emit CreateSession: {actions:?}"
    );

    app.run_command("resume", "abc");
    let actions = app.take_actions();
    assert!(
        actions.iter().any(|a| matches!(a, TuiAction::ListSessions)),
        "expected /resume to emit ListSessions: {actions:?}"
    );
    match &app.overlay {
        Some(Overlay::Sessions(p)) => assert_eq!(p.query, "abc"),
        other => panic!("expected Sessions overlay, got {other:?}"),
    }
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Sessions"), "{text}");
}

#[test]
fn process_steps_are_compact_and_final_output_has_blank_line_above() {
    let user = Item::new(
        ItemKind::UserMessage {
            text: "Inspect the logs".into(),
            images: vec![],
        },
        None,
    )
    .finish(ItemStatus::Completed);
    let think = Item::new(
        ItemKind::Reasoning {
            text: "Need to run a command".into(),
            signature: None,
            redacted: None,
            model: None,
            duration_ms: Some(10),
        },
        None,
    )
    .finish(ItemStatus::Completed);
    let shell = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("call_s"),
            name: "shell".into(),
            arguments: json!({"command": "ls"}),
            output: Some("a.txt".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Exec, "Shell")),
            progress: None,
            duration_ms: Some(5),
            file_changes: vec![],
            images: vec![],
        },
        None,
    )
    .finish(ItemStatus::Completed);
    let interim = Item::new(
        ItemKind::AgentMessage {
            text: "Checking one more file.".into(),
        },
        None,
    )
    .finish(ItemStatus::Completed);
    let fetch = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("call_f"),
            name: "web_fetch".into(),
            arguments: json!({"url": "https://example.com"}),
            output: Some("ok".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Fetch, "Fetch example.com")),
            progress: None,
            duration_ms: Some(8),
            file_changes: vec![],
            images: vec![],
        },
        None,
    )
    .finish(ItemStatus::Completed);
    let final_msg = Item::new(
        ItemKind::AgentMessage {
            text: "Everything is healthy.".into(),
        },
        None,
    )
    .finish(ItemStatus::Completed);
    let (mut app, mut terminal, mut cache) = harness(
        snapshot_with(
            vec![user, think, shell, interim, fetch, final_msg],
            vec![],
            false,
        ),
        100,
        30,
    );
    let text = render(&mut app, &mut terminal, &mut cache);
    let lines: Vec<&str> = text.lines().collect();
    let find = |needle: &str| {
        lines
            .iter()
            .position(|line| line.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in:\n{text}"))
    };
    let thinking = find("Thought for");
    let shell_line = find("Ran 1 command");
    let interim_line = find("Checking one more file.");
    let fetch_line = find("Fetched 1 page (example.com)");
    let final_line = find("Everything is healthy.");
    assert_eq!(shell_line, thinking + 1, "{text}");
    assert_eq!(interim_line, shell_line + 1, "{text}");
    assert_eq!(fetch_line, interim_line + 1, "{text}");
    assert_eq!(
        final_line,
        fetch_line + 2,
        "blank line above final output:\n{text}"
    );
    assert!(lines[final_line - 1].trim().is_empty(), "{text}");
    assert!(
        !lines[fetch_line].contains('↗'),
        "fetch icon arrow should be removed: {}",
        lines[fetch_line]
    );
    assert!(
        lines[fetch_line].contains("✓ Fetched 1 page (example.com)"),
        "{}",
        lines[fetch_line]
    );
}

#[test]
fn mouse_drag_selects_transcript_text_and_queues_clipboard_copy() {
    let (mut app, mut terminal, mut cache) =
        harness(snapshot_with(sample_items(), vec![], false), 100, 30);
    let _ = render(&mut app, &mut terminal, &mut cache);
    let view = app.transcript_view.clone();
    let (line_idx, col) = view
        .lines
        .iter()
        .enumerate()
        .find_map(|(i, line)| {
            line.find("Fix the parser")
                .map(|byte| (i, line[..byte].chars().count()))
        })
        .expect("user message line should be visible");
    let x = view.x + col as u16;
    let y = view.y + line_idx as u16;
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    });
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: x + 3,
        row: y,
        modifiers: KeyModifiers::NONE,
    });
    app.handle_mouse(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: x + 3,
        row: y,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(app.clipboard.as_deref(), Some("Fix"));
    assert!(app.selection.is_none());
}

#[test]
fn activity_spec_web_mcp_silent_meta_and_thinking_star_icons() {
    let tid = Some(TurnId::from("turn_spec_1"));
    let think = Item::new(
        ItemKind::Reasoning {
            text: "Compare web docs and MCP results.".into(),
            signature: None,
            redacted: None,
            model: None,
            duration_ms: Some(1500),
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);

    // SilentMeta (mcp_search_tools) bridges consecutive Explore calls.
    let read_a = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("r1"),
            name: "read".into(),
            arguments: json!({"path": "src/a.rs"}),
            output: Some("fn a() {}".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Read, "Read src/a.rs")),
            progress: None,
            duration_ms: Some(10),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);
    let search_meta = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("m0"),
            name: "mcp_search_tools".into(),
            arguments: json!({"query": "github"}),
            output: Some("mcp__github__list_prs".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Mcp, "Search MCP tools")),
            progress: None,
            duration_ms: Some(5),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);
    let read_b = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("r2"),
            name: "read".into(),
            arguments: json!({"path": "src/b.rs"}),
            output: Some("fn b() {}".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Read, "Read src/b.rs")),
            progress: None,
            duration_ms: Some(15),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);

    // Web group with mixed web_search + web_fetch and one failure inline.
    let mut web_s = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("w1"),
            name: "web_search".into(),
            arguments: json!({"query": "ratatui tui"}),
            output: Some("results".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(
                ToolKind::Search,
                "Web search: ratatui tui",
            )),
            progress: None,
            duration_ms: Some(200),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);
    web_s.created_at = 1_000;
    web_s.completed_at = Some(1_200);
    let mut web_f = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("w2"),
            name: "web_fetch".into(),
            arguments: json!({"url": "https://private.local/api"}),
            output: Some("blocked by egress policy".into()),
            is_error: true,
            presentation: Some(ToolPresentation::new(
                ToolKind::Fetch,
                "Fetch private.local",
            )),
            progress: None,
            duration_ms: Some(40),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Failed);
    web_f.created_at = 1_050;
    web_f.completed_at = Some(1_090);

    // MCP grouped by server name.
    let mcp1 = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("m1"),
            name: "mcp__github__list_prs".into(),
            arguments: json!({}),
            output: Some("[]".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Mcp, "list_prs")),
            progress: None,
            duration_ms: Some(90),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);
    let mcp2 = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("m2"),
            name: "mcp__github__get_issue".into(),
            arguments: json!({}),
            output: Some("{}".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(ToolKind::Mcp, "get_issue")),
            progress: None,
            duration_ms: Some(110),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);

    // Standalone skill tool (single icon, no stacked double icon).
    let skill = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("sk1"),
            name: "use_skill".into(),
            arguments: json!({"name": "modern-rust"}),
            output: Some("loaded".into()),
            is_error: false,
            presentation: Some(
                ToolPresentation::new(ToolKind::Skill, "Use skill").with_summary("modern-rust"),
            ),
            progress: None,
            duration_ms: Some(5),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);

    let (mut app, mut terminal, mut cache) = harness(
        snapshot_with(
            vec![
                think,
                read_a,
                search_meta,
                read_b,
                web_s,
                web_f,
                mcp1,
                mcp2,
                skill,
            ],
            vec![],
            false,
        ),
        140,
        36,
    );
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("✧ Thought for 1.5s"), "{text}");
    assert!(text.contains("Explored 2 files (a.rs, b.rs)"), "{text}");
    assert!(
        !text.contains("mcp_search_tools"),
        "SilentMeta should be hidden when collapsed:\n{text}"
    );
    assert!(
        text.contains("✗ Browsed web · 1 search, 1 page (\"ratatui tui\", private.local/api) · 1 failed · 0.2s"),
        "expected mixed Web group with wall-clock 0.2s and inline error:\n{text}"
    );
    assert!(
        text.contains("⎿ ✗ web_fetch (private.local/api): blocked by egress policy"),
        "{text}"
    );
    assert!(
        text.contains("✓ Queried github 2 times (list_prs, get_issue)"),
        "{text}"
    );
    assert!(text.contains("✓ Loaded skill  modern-rust"), "{text}");
    assert!(
        !text.contains("◈") && !text.contains("✓ ✦"),
        "must not stack double icons or ambiguous glyph ◈:\n{text}"
    );

    // Expanding thinking switches ✧ → ✦ and indents body lines with `│ `.
    app.show_thinking = true;
    let expanded = render(&mut app, &mut terminal, &mut cache);
    assert!(expanded.contains("✦ Thought for 1.5s"), "{expanded}");
    assert!(
        expanded.contains("  │ Compare web docs and MCP results."),
        "expanded thinking body must use │ block indentation:\n{expanded}"
    );

    // Active (Running) thinking uses present-participle `Thinking · <dur>` with spinner.
    let mut running_reasoning = Item::new(
        ItemKind::Reasoning {
            text: "Drafting plan".into(),
            redacted: None,
            signature: None,
            model: None,
            duration_ms: Some(1200),
        },
        None,
    );
    running_reasoning.status = ItemStatus::Running;
    let mut running_edit = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("e_run"),
            name: "edit".into(),
            arguments: json!({"path": "src/main.rs"}),
            output: None,
            images: vec![],
            is_error: false,
            presentation: None,
            progress: None,
            file_changes: vec![],
            duration_ms: None,
        },
        None,
    );
    running_edit.status = ItemStatus::Running;
    let (mut run_app, mut run_term, mut run_cache) = harness(
        snapshot_with(vec![running_reasoning, running_edit], vec![], true),
        120,
        24,
    );
    let run_screen = render(&mut run_app, &mut run_term, &mut run_cache);
    assert!(
        run_screen.contains("Thinking · 1.2s"),
        "running reasoning must use present participle `Thinking · <dur>`:\n{run_screen}"
    );
    assert!(
        run_screen.contains("Editing file… (src/main.rs)"),
        "single active edit must use singular `Editing file…`:\n{run_screen}"
    );
}

#[test]
fn parallel_subagent_tree_and_status_badge() {
    let tid = Some(TurnId::from("turn_sub"));
    let sub1 = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("t1"),
            name: "task".into(),
            arguments: json!({"description": "Inspect router", "read_only": true}),
            output: Some("found 3 routes".into()),
            is_error: false,
            presentation: Some(ToolPresentation::new(
                ToolKind::Task,
                "Subagent: Inspect router",
            )),
            progress: None,
            duration_ms: Some(420),
            file_changes: vec![],
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);
    let sub2 = Item::new(
        ItemKind::ToolCall {
            call_id: CallId::from("t2"),
            name: "task".into(),
            arguments: json!({"description": "Audit egress policy", "read_only": true}),
            output: None,
            is_error: false,
            presentation: Some(ToolPresentation::new(
                ToolKind::Task,
                "Subagent: Audit egress policy",
            )),
            progress: Some("3 tools · read, grep".into()),
            duration_ms: None,
            file_changes: vec![],
            images: vec![],
        },
        tid,
    );

    let (mut app, mut terminal, mut cache) =
        harness(snapshot_with(vec![sub1, sub2], vec![], true), 130, 30);
    let text = render(&mut app, &mut terminal, &mut cache);
    assert!(text.contains("Running 2 subagents (1/2 done)"), "{text}");
    assert!(text.contains("├─ ✓ Inspect router · 0.4s · Done"), "{text}");
    assert!(text.contains("└─ "), "{text}");
    assert!(text.contains("Audit egress policy"), "{text}");
    assert!(text.contains("⎿ 3 tools · read, grep"), "{text}");
    assert!(
        text.contains("1 sub"),
        "status bar should show active subagent badge:\n{text}"
    );
    assert!(
        !text.contains("Ran 2 tools") && !text.contains("◈"),
        "parallel subagents must never collapse into Ran N tools or use ◈:\n{text}"
    );
}

#[test]
fn heavy_turn_auto_rollup_and_two_level_mouse_click_expand() {
    let tid = Some(TurnId::from("turn_heavy"));
    let mut user = Item::new(
        ItemKind::UserMessage {
            text: "Fix concurrent refresh race".into(),
            images: vec![],
        },
        tid.clone(),
    )
    .finish(ItemStatus::Completed);
    user.id = ItemId::from("item_user_heavy");

    let mk_think = |id: &str, text: &str| {
        let mut it = Item::new(
            ItemKind::Reasoning {
                text: text.into(),
                signature: None,
                redacted: None,
                model: None,
                duration_ms: Some(1000),
            },
            tid.clone(),
        )
        .finish(ItemStatus::Completed);
        it.id = ItemId::from(id);
        it
    };
    let mk_tool = |id: &str,
                   name: &str,
                   kind: ToolKind,
                   args: serde_json::Value,
                   out: &str,
                   is_err: bool,
                   start: i64,
                   end: i64| {
        let mut it = Item::new(
            ItemKind::ToolCall {
                call_id: CallId::from(format!("c_{id}")),
                name: name.into(),
                arguments: args,
                output: Some(out.into()),
                is_error: is_err,
                presentation: Some(ToolPresentation::new(kind, name)),
                progress: None,
                duration_ms: Some((end - start) as u64),
                file_changes: vec![],
                images: vec![],
            },
            tid.clone(),
        )
        .finish(if is_err {
            ItemStatus::Failed
        } else {
            ItemStatus::Completed
        });
        it.id = ItemId::from(id);
        it.created_at = start;
        it.completed_at = Some(end);
        it
    };

    // 2 cycles of think + read + edit + shell => 9 collapsed process lines (>= 8).
    let items = vec![
        user,
        mk_think("th1", "round 1 reasoning"),
        mk_tool(
            "t1",
            "read",
            ToolKind::Read,
            json!({"path": "src/auth.rs"}),
            "fn auth() {}",
            false,
            1000,
            1100,
        ),
        mk_tool(
            "t2",
            "edit",
            ToolKind::Edit,
            json!({"path": "src/auth.rs"}),
            "+lock_guard();",
            false,
            1100,
            1250,
        ),
        mk_tool(
            "t3",
            "shell",
            ToolKind::Exec,
            json!({"command": "cargo test"}),
            "FAIL test_refresh",
            true,
            1250,
            1750,
        ),
        mk_think("th2", "round 2 reasoning"),
        mk_tool(
            "t4",
            "read",
            ToolKind::Read,
            json!({"path": "src/lock.rs"}),
            "fn lock() {}",
            false,
            1750,
            1850,
        ),
        mk_tool(
            "t5",
            "edit",
            ToolKind::Edit,
            json!({"path": "src/auth.rs"}),
            "+drop(guard);",
            false,
            1850,
            2000,
        ),
        mk_tool(
            "t6",
            "shell",
            ToolKind::Exec,
            json!({"command": "cargo test"}),
            "test result: ok",
            false,
            2000,
            2500,
        ),
        Item::new(
            ItemKind::AgentMessage {
                text: "Fixed the refresh race and all tests pass.".into(),
            },
            tid,
        )
        .finish(ItemStatus::Completed),
    ];

    let (mut app, mut terminal, mut cache) = harness(snapshot_with(items, vec![], false), 140, 42);
    let collapsed = render(&mut app, &mut terminal, &mut cache);
    assert!(
        collapsed.contains(
            "✧ Worked for 1.5s · read 2 files, edited 2 files, ran 2 commands · 1 failed"
        ),
        "expected rolled-up heavy turn:\n{collapsed}"
    );
    assert!(
        !collapsed.contains("Explored 1 file (auth.rs)"),
        "inner groups should be hidden while turn is rolled up:\n{collapsed}"
    );
    assert!(
        collapsed.contains("Fixed the refresh race"),
        "final agent answer must stay visible:\n{collapsed}"
    );

    // Helper to simulate a pure left click (Down + Up at same cell) on a line containing `needle`.
    let click_line = |app: &mut App, needle: &str| {
        let view = app.transcript_view.clone();
        let line_idx = view
            .lines
            .iter()
            .position(|l| l.contains(needle))
            .unwrap_or_else(|| panic!("missing {needle:?} in view:\n{}", view.lines.join("\n")));
        let x = view.x + 4;
        let y = view.y + line_idx as u16;
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
        app.handle_mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: x,
            row: y,
            modifiers: KeyModifiers::NONE,
        });
    };

    // Level-1 click: expand turn roll-up -> switches ✧ to ✦ and reveals inner groups.
    click_line(&mut app, "✧ Worked for 1.5s");
    let level1 = render(&mut app, &mut terminal, &mut cache);
    assert!(level1.contains("✦ Worked for 1.5s"), "{level1}");
    assert!(level1.contains("Explored 1 file (auth.rs)"), "{level1}");
    assert!(level1.contains("Edited 1 file (auth.rs)"), "{level1}");
    assert!(
        !level1.contains("+lock_guard();"),
        "inner tool output stays collapsed at level 1:\n{level1}"
    );

    // Level-2 click: expand the first inner Edit group directly.
    click_line(&mut app, "Edited 1 file (auth.rs)");
    let level2 = render(&mut app, &mut terminal, &mut cache);
    assert!(
        level2.contains("+lock_guard();"),
        "level-2 click should reveal inner tool output:\n{level2}"
    );

    // Click turn header again to collapse the entire turn back to 1 line.
    click_line(&mut app, "✦ Worked for 1.5s");
    let collapsed_again = render(&mut app, &mut terminal, &mut cache);
    assert!(
        collapsed_again.contains("✧ Worked for 1.5s"),
        "{collapsed_again}"
    );
    assert!(
        !collapsed_again.contains("Explored 1 file (auth.rs)"),
        "{collapsed_again}"
    );
}

#[test]
fn goal_effort_bang_escape_and_at_mention_completion() {
    let ws_dir = tempfile::tempdir().unwrap();
    let ws_path = ws_dir.path();
    std::fs::create_dir_all(ws_path.join("src")).unwrap();
    std::fs::write(ws_path.join("src/auth.rs"), "pub fn login() {}\n").unwrap();

    let mut snap = snapshot_with(vec![], vec![], false);
    snap.meta.cwd = ws_path.display().to_string();
    snap.meta.effort = Some("high".into());
    snap.active_goal = Some(GoalState {
        id: "goal_1".into(),
        session_id: snap.meta.id.clone(),
        goal: "Ship tests".into(),
        verify_command: Some("cargo test".into()),
        status: GoalStatus::Running,
        cycle: 2,
        max_cycles: 6,
        total_steps: 4,
        total_tool_calls: 7,
        total_cost_usd: 0.01,
        milestones: vec![],
        dead_ends: vec![],
        last_verify_ok: false,
        last_verify_summary: None,
        last_error: None,
        started_at: 1,
        updated_at: 2,
    });
    let (mut app, mut terminal, mut cache) = harness(snap, 140, 28);
    let screen = render(&mut app, &mut terminal, &mut cache);
    assert!(
        screen.contains("claude-opus-5-5:high"),
        "status bar should show model:effort:\n{screen}"
    );
    assert!(
        screen.contains("goal 2/6"),
        "status bar should show active goal badge:\n{screen}"
    );

    // `@file` Tab completion delegates to TuiHost via CompleteMention action.
    app.input.set_text("Explain @src/au");
    app.handle_key(key(KeyCode::Tab, KeyModifiers::NONE));
    let actions = app.take_actions();
    let req = actions
        .iter()
        .find_map(|a| match a {
            TuiAction::CompleteMention {
                at_pos,
                cursor,
                prefix,
                ..
            } => Some((*at_pos, *cursor, prefix.clone())),
            _ => None,
        })
        .expect("Tab on @prefix should emit CompleteMention");
    assert_eq!(req.2, "src/au");
    app.handle_result(ris_tui::ActionResult::MentionCompletions {
        at_pos: req.0,
        cursor: req.1,
        prefix: req.2,
        candidates: vec!["src/auth.rs".into()],
    });
    assert_eq!(app.input.text, "Explain @src/auth.rs ");

    // `!cmd` shell escape emits ShellEscape in auto mode, blocked in Plan mode.
    app.input.set_text("!git status");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        app.take_actions().iter().any(
            |a| matches!(a, TuiAction::ShellEscape { command, .. } if command == "git status")
        )
    );

    app.session.meta.mode = PermissionMode::Plan;
    app.input.set_text("!rm -rf tmp");
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(
        !app.take_actions()
            .iter()
            .any(|a| matches!(a, TuiAction::ShellEscape { .. })),
        "!cmd must be blocked in Plan mode"
    );

    // `/effort low` emits SetEffort.
    app.run_command("effort", "low");
    assert!(
        app.take_actions()
            .iter()
            .any(|a| matches!(a, TuiAction::SetEffort { effort: Some(e), .. } if e == "low"))
    );

    // Esc while goal is running emits StopGoal.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(
        app.take_actions()
            .iter()
            .any(|a| matches!(a, TuiAction::StopGoal { .. }))
    );
}

#[test]
fn queued_strip_sidebar_plan_and_toasts_use_safe_1cell_glyphs_and_alt_m_promotes() {
    let mut snap = snapshot_with(
        vec![],
        vec![
            TodoItem {
                content: "Inspect parser".into(),
                status: TodoStatus::Completed,
            },
            TodoItem {
                content: "Fix queued glyph".into(),
                status: TodoStatus::InProgress,
            },
            TodoItem {
                content: "Verify terminal widths".into(),
                status: TodoStatus::Pending,
            },
        ],
        true,
    );
    snap.queue.followups.push(QueuedInput {
        id: "q_1".into(),
        text: "Check the logs next".into(),
        images: Vec::new(),
        created_at: 1_700_000_001_000,
        durable: false,
        idempotency_key: None,
        output_schema: None,
    });

    // Wide terminal with sidebar enabled: queued strip, sidebar QUEUE, sidebar/dock PLAN, and toasts.
    let (mut app, mut terminal, mut cache) = harness(snap.clone(), 120, 32);
    app.sidebar = true;
    app.run_command("unknown_cmd_for_error_toast", "");
    let err_screen = render(&mut app, &mut terminal, &mut cache);
    assert!(
        err_screen.contains("▸ queued · Check the logs next"),
        "queued strip must use safe 1-cell ▸ prefix:\n{err_screen}"
    );
    assert!(
        err_screen.contains("(Alt+M to send immediately · /queue)"),
        "queued strip should show Alt+M hint when space allows:\n{err_screen}"
    );
    assert!(
        err_screen.contains("▸ Plan 1/3")
            && err_screen.contains("  ▸ Fix queued glyph")
            && err_screen.contains("  - Verify terminal widths"),
        "dock Plan must use safe 1-cell ▸ / ✓ / - glyphs:\n{err_screen}"
    );
    assert!(
        err_screen.contains("(main)"),
        "sidebar branch must avoid rare ⎇ glyph:\n{err_screen}"
    );
    for forbidden in ['⏳', '▣', '◐', '○', '⚠', 'ℹ', '⎇'] {
        assert!(
            !err_screen.contains(forbidden),
            "unsafe/ambiguous glyph `{forbidden}` must not appear in TUI:\n{err_screen}"
        );
    }

    // Warn toast uses ASCII `!` instead of `⚠`.
    app.run_command("new", ""); // rejected while running -> Warn toast
    let warn_screen = render(&mut app, &mut terminal, &mut cache);
    assert!(
        !warn_screen.contains('⚠') && warn_screen.contains(" ! "),
        "warn toast must use ASCII `!`:\n{warn_screen}"
    );

    // Narrow terminals degrade the Alt+M hint gracefully without using unsafe glyphs.
    for width in [60u16, 40u16] {
        let (mut narrow_app, mut narrow_term, mut narrow_cache) = harness(snap.clone(), width, 24);
        let screen = render(&mut narrow_app, &mut narrow_term, &mut narrow_cache);
        assert!(
            screen.contains("▸ queued ·"),
            "width {width} should still render ▸ queued:\n{screen}"
        );
        assert!(!screen.contains('⏳'), "width {width}:\n{screen}");
    }

    // Alt+M promotes the first text-only queued follow-up immediately.
    app.handle_key(key(KeyCode::Char('m'), KeyModifiers::ALT));
    let actions = app.take_actions();
    assert!(actions.iter().any(|a| matches!(
        a,
        TuiAction::PromoteQueued { queue_id, text, .. }
            if queue_id == "q_1" && text == "Check the logs next"
    )));

    // `/queue` modal Enter promotes the selected queued item immediately.
    app.run_command("queue", "");
    assert!(matches!(app.overlay, Some(Overlay::Queue(_))));
    app.handle_key(key(KeyCode::Enter, KeyModifiers::NONE));
    assert!(app.overlay.is_none());
    let modal_actions = app.take_actions();
    assert!(modal_actions.iter().any(|a| matches!(
        a,
        TuiAction::PromoteQueued { queue_id, .. } if queue_id == "q_1"
    )));

    // Queued item with images is NOT promoted via Alt+M (steering accepts text only).
    let mut img_snap = snap;
    img_snap.queue.followups[0].images.push(InputImage {
        media_type: "image/png".into(),
        data: "AA==".into(),
    });
    let (mut img_app, mut img_term, mut img_cache) = harness(img_snap, 100, 24);
    let img_screen = render(&mut img_app, &mut img_term, &mut img_cache);
    assert!(
        img_screen.contains("(/queue to manage)")
            && !img_screen.contains("Alt+M to send immediately"),
        "image queued items should not advertise Alt+M steer:\n{img_screen}"
    );
    img_app.handle_key(key(KeyCode::Char('m'), KeyModifiers::ALT));
    assert!(
        !img_app
            .take_actions()
            .iter()
            .any(|a| matches!(a, TuiAction::PromoteQueued { .. })),
        "image queued items must not emit PromoteQueued"
    );
}

#[test]
fn info_modal_defers_behind_approval_sanitizes_ansi_and_accept_edits_label_is_distinct() {
    assert_eq!(
        ris_tui::theme::Theme::mode_label(PermissionMode::AcceptEdits),
        "accept-edits"
    );
    assert_ne!(
        ris_tui::theme::Theme::mode_description(PermissionMode::AcceptEdits),
        ris_tui::theme::Theme::mode_description(PermissionMode::Default)
    );

    let snap = snapshot_with(vec![], vec![], true);
    let (mut app, mut terminal, mut cache) = harness(snap, 100, 26);

    // `/search` must obey busy guard while a turn is running.
    app.run_command("search", "something");
    assert!(
        !app.take_actions().iter().any(|a| matches!(
            a,
            TuiAction::SearchSessions { .. } | TuiAction::LoadSnapshot { .. }
        )),
        "/search must be blocked while running"
    );

    // Active Approval modal must NOT be overwritten by async InfoModal results.
    let req = ApprovalRequest {
        request_id: RequestId::from("req_1"),
        call_id: CallId::from("call_1"),
        tool: "shell".into(),
        summary: "git push --force".into(),
        arguments: json!({"command": "git push --force"}),
        preview: None,
        provenance: PermissionProvenance::new("destructive_command", None, None),
    };
    app.handle_event(AgentEvent {
        seq: 1,
        session_id: app.session_id(),
        turn_id: None,
        timestamp: 0,
        payload: EventPayload::ApprovalRequested { request: req },
    });
    assert!(matches!(app.overlay, Some(Overlay::Approval(_))));
    app.handle_result(ris_tui::ActionResult::InfoModal {
        title: "Shell output".into(),
        lines: vec!["\x1b[2J\x1b[31mclean line\x1b[0m".into()],
    });
    assert!(
        matches!(app.overlay, Some(Overlay::Approval(_))),
        "InfoModal must not overwrite open Approval modal"
    );
    assert!(app.deferred_info_modal.is_some());

    // After closing approval, deferred info modal opens and strips ANSI escapes.
    app.handle_key(key(KeyCode::Esc, KeyModifiers::NONE));
    assert!(matches!(app.overlay, Some(Overlay::Info(_))));
    let screen = render(&mut app, &mut terminal, &mut cache);
    assert!(screen.contains("clean line"), "{screen}");
    assert!(!screen.contains("\x1b["), "ANSI escape leaked:\n{screen}");
}
