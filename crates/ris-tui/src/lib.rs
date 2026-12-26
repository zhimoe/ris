//! Ris's terminal UI: a pure reducer (`App`) plus a cached Ratatui renderer,
//! driven by a `TuiHost` (local runtime or remote HTTP/SSE).

pub mod app;
pub mod command;
pub mod editor;
pub mod host;
pub mod markdown;
pub mod render;
pub mod text;
pub mod theme;

pub use app::{App, TuiOptions};
pub use host::{ActionResult, Prompt, TuiAction, TuiHost};
mod connect;
pub use connect::read_secret;

use futures::StreamExt;
use ratatui::crossterm::event::{
    DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event,
    EventStream, KeyCode, KeyEventKind, KeyboardEnhancementFlags, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use ratatui::crossterm::execute;
use ris_wire::*;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::{UnboundedSender, unbounded_channel};

enum AppMessage {
    Result(ActionResult),
}

async fn execute_action(
    host: &Arc<dyn TuiHost>,
    action: TuiAction,
    agent_tx: &UnboundedSender<AgentEvent>,
) -> ActionResult {
    match action {
        TuiAction::SaveDefault { provider, model } => {
            ActionResult::SavedDefault(host.save_default(&provider, &model))
        }
        TuiAction::Submit { session_id, req } => {
            ActionResult::Submit(host.submit(&session_id, req).await)
        }
        TuiAction::Cancel { session_id } => {
            ActionResult::Unit(Some("Cancel failed".into()), host.cancel(&session_id).await)
        }
        TuiAction::Approve {
            session_id,
            request_id,
            choice,
        } => ActionResult::Unit(
            Some("Approval failed".into()),
            host.approve(&session_id, &request_id, choice).await,
        ),
        TuiAction::Answer {
            session_id,
            request_id,
            answer,
        } => ActionResult::Unit(
            Some("Answer failed".into()),
            host.answer_question(&session_id, &request_id, answer).await,
        ),
        TuiAction::SetMode { session_id, mode } => ActionResult::Unit(
            Some("Mode change failed".into()),
            host.set_mode(&session_id, mode).await,
        ),
        TuiAction::SetModel {
            session_id,
            provider,
            model,
        } => ActionResult::Unit(
            Some("Model change failed".into()),
            host.set_model(&session_id, &provider, &model).await,
        ),
        TuiAction::SetEffort { session_id, effort } => ActionResult::Unit(
            Some("Effort change failed".into()),
            host.set_effort(&session_id, effort).await.map(|_| ()),
        ),
        TuiAction::RenameSession { session_id, title } => ActionResult::Unit(
            Some("Rename failed".into()),
            host.rename_session(&session_id, &title).await,
        ),
        TuiAction::SessionChanges { session_id } => match host.session_changes(&session_id).await {
            Ok(changes) => {
                let mut lines = Vec::new();
                if changes.is_empty() {
                    lines.push("No file changes recorded in this session.".into());
                } else {
                    lines.push("## Session file changes".into());
                    for c in changes {
                        lines.push(format!(
                            "{}\t{}  +{} -{} ({} edit{})",
                            c.path,
                            c.action,
                            c.added,
                            c.removed,
                            c.edit_count,
                            if c.edit_count == 1 { "" } else { "s" }
                        ));
                    }
                }
                ActionResult::InfoModal {
                    title: "Changes".into(),
                    lines,
                }
            }
            Err(e) => ActionResult::Unit(Some("Changes failed".into()), Err(e)),
        },
        TuiAction::RewindPreview {
            session_id,
            entry_id,
        } => match host.rewind_preview(&session_id, &entry_id).await {
            Ok(p) => {
                let mut lines = vec![
                    format!("Target entry: {}", p.target_entry_id),
                    format!("Messages/items to discard: {}", p.removed_items),
                    String::new(),
                ];
                if p.files.is_empty() {
                    lines.push("No workspace files would be modified.".into());
                } else {
                    lines.push("## Files to restore".into());
                    for f in p.files {
                        let flag = if f.conflict { "  [CONFLICT]" } else { "" };
                        lines.push(format!("{}\t{}{}", f.path, f.action, flag));
                    }
                }
                if !p.conflicts.is_empty() {
                    lines.push(String::new());
                    lines.push(format!(
                        "Warning: {} file(s) changed on disk since the agent edited them; rewind will refuse unless resolved.",
                        p.conflicts.len()
                    ));
                }
                ActionResult::InfoModal {
                    title: "Rewind Preview (dry-run)".into(),
                    lines,
                }
            }
            Err(e) => ActionResult::Unit(Some("Rewind preview failed".into()), Err(e)),
        },
        TuiAction::StartGoal { session_id, spec } => {
            ActionResult::GoalState(host.start_goal(&session_id, spec).await.map(Some))
        }
        TuiAction::GoalStatus { session_id } => {
            ActionResult::GoalState(host.goal_status(&session_id).await)
        }
        TuiAction::StopGoal { session_id } => {
            ActionResult::GoalState(host.stop_goal(&session_id).await)
        }
        TuiAction::ShellEscape {
            session_id,
            command,
        } => match host.run_shell_escape(&session_id, &command).await {
            Ok(out) => {
                let mut lines = vec![format!("$ {command}"), String::new()];
                if out.trim().is_empty() {
                    lines.push("(no output)".into());
                } else {
                    lines.extend(out.lines().map(str::to_string));
                }
                ActionResult::InfoModal {
                    title: "Shell output".into(),
                    lines,
                }
            }
            Err(e) => ActionResult::Unit(Some("Shell command failed".into()), Err(e)),
        },
        TuiAction::InspectInfo {
            session_id,
            topic,
            arg,
        } => match host.inspect_info(&session_id, &topic, &arg).await {
            Ok((title, lines)) => ActionResult::InfoModal { title, lines },
            Err(e) => ActionResult::Unit(Some(format!("/{topic} failed")), Err(e)),
        },
        TuiAction::Compact { session_id } => ActionResult::Unit(
            Some("Compact failed".into()),
            host.compact(&session_id).await,
        ),
        TuiAction::Rewind {
            session_id,
            entry_id,
        } => match host.rewind(&session_id, &entry_id).await {
            Ok(snapshot) => ActionResult::Snapshot {
                snapshot: Box::new(snapshot),
                switch: false,
            },
            Err(e) => ActionResult::Unit(Some("Rewind failed".into()), Err(e)),
        },
        TuiAction::Fork { session_id } => match host.fork(&session_id).await {
            Ok(snapshot) => ActionResult::Snapshot {
                snapshot: Box::new(snapshot),
                switch: true,
            },
            Err(e) => ActionResult::Unit(Some("Fork failed".into()), Err(e)),
        },
        TuiAction::RemoveQueued {
            session_id,
            queue_id,
        } => ActionResult::Unit(
            Some("Could not remove queue item".into()),
            host.remove_queued(&session_id, &queue_id).await,
        ),
        TuiAction::PromoteQueued {
            session_id,
            queue_id,
            text,
        } => match host.remove_queued(&session_id, &queue_id).await {
            Ok(()) => ActionResult::Submit(
                host.submit(
                    &session_id,
                    SubmitRequest {
                        text,
                        images: Vec::new(),
                        mode: SubmitMode::StartOrSteer,
                        idempotency_key: None,
                        client_id: None,
                        output_schema: None,
                    },
                )
                .await,
            ),
            Err(e) => ActionResult::Unit(Some("Could not send queued item now".into()), Err(e)),
        },
        TuiAction::LoadSnapshot { session_id, switch } => {
            match host.load_snapshot(&session_id).await {
                Ok(snapshot) => ActionResult::Snapshot {
                    snapshot: Box::new(snapshot),
                    switch,
                },
                Err(e) => ActionResult::Unit(Some("Load session failed".into()), Err(e)),
            }
        }
        TuiAction::CreateSession => match host.create_session().await {
            Ok(snapshot) => ActionResult::Snapshot {
                snapshot: Box::new(snapshot),
                switch: true,
            },
            Err(e) => ActionResult::Unit(Some("Create session failed".into()), Err(e)),
        },
        TuiAction::ListSessions => ActionResult::Sessions(host.list_sessions().await),
        TuiAction::SearchSessions { query } => ActionResult::SearchSessions {
            results: host.search_sessions(&query).await,
            query,
        },
        TuiAction::CompleteMention {
            session_id,
            at_pos,
            cursor,
            prefix,
        } => {
            let candidates = host
                .complete_mention(&session_id, &prefix)
                .await
                .unwrap_or_default();
            ActionResult::MentionCompletions {
                at_pos,
                cursor,
                prefix,
                candidates,
            }
        }
        TuiAction::ListModels => ActionResult::Models(host.list_models().await),
        TuiAction::Subscribe {
            session_id,
            after_seq,
        } => ActionResult::Unit(
            None,
            host.subscribe(&session_id, after_seq, agent_tx.clone())
                .await,
        ),
    }
}

fn spawn_action(
    host: Arc<dyn TuiHost>,
    action: TuiAction,
    agent_tx: UnboundedSender<AgentEvent>,
    msg_tx: UnboundedSender<AppMessage>,
) {
    tokio::spawn(async move {
        let result = execute_action(&host, action, &agent_tx).await;
        let _ = msg_tx.send(AppMessage::Result(result));
    });
}

fn draw_frame(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    cache: &mut render::RenderCache,
) -> Result<(), String> {
    use std::io::Write;
    // Wrap each frame in Synchronized Output (DEC private mode 2026) to
    // prevent mid-frame tearing on supporting terminals; others ignore it.
    let _ = std::io::stdout().write_all(b"\x1b[?2026h");
    let res = terminal
        .draw(|frame| render::draw(frame, app, cache))
        .map(|_| ())
        .map_err(|e| format!("terminal draw failed: {e}"));
    let _ = std::io::stdout().write_all(b"\x1b[?2026l");
    let _ = std::io::stdout().flush();
    res
}

#[cfg(windows)]
struct WindowsConsoleGuard {
    orig_in_cp: Option<u32>,
    orig_out_cp: Option<u32>,
}

#[cfg(windows)]
impl WindowsConsoleGuard {
    fn enter_utf8() -> Self {
        const CP_UTF8: u32 = 65001;
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetConsoleCP() -> u32;
            fn SetConsoleCP(code_page_id: u32) -> i32;
            fn GetConsoleOutputCP() -> u32;
            fn SetConsoleOutputCP(code_page_id: u32) -> i32;
        }
        let orig_in_cp = unsafe {
            let cp = GetConsoleCP();
            if cp != 0 && cp != CP_UTF8 && SetConsoleCP(CP_UTF8) != 0 {
                Some(cp)
            } else {
                None
            }
        };
        let orig_out_cp = unsafe {
            let cp = GetConsoleOutputCP();
            if cp != 0 && cp != CP_UTF8 && SetConsoleOutputCP(CP_UTF8) != 0 {
                Some(cp)
            } else {
                None
            }
        };
        Self {
            orig_in_cp,
            orig_out_cp,
        }
    }
}

#[cfg(windows)]
impl Drop for WindowsConsoleGuard {
    fn drop(&mut self) {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn SetConsoleCP(code_page_id: u32) -> i32;
            fn SetConsoleOutputCP(code_page_id: u32) -> i32;
        }
        unsafe {
            if let Some(cp) = self.orig_in_cp {
                SetConsoleCP(cp);
            }
            if let Some(cp) = self.orig_out_cp {
                SetConsoleOutputCP(cp);
            }
        }
    }
}

/// Run the interactive TUI until the user quits. Restores the terminal on exit.
pub async fn run(
    host: Arc<dyn TuiHost>,
    initial: SessionSnapshot,
    models: ModelsResponse,
    options: TuiOptions,
) -> Result<(), String> {
    let mouse = options.mouse;
    let history_path = options.history_path.clone();
    let sidebar = options.sidebar;
    let mut app = App::new(
        initial,
        models,
        TuiOptions {
            history_path,
            sidebar,
            mouse,
        },
    );
    app.manages_providers = host.manages_providers();
    let mut cache = render::RenderCache::new();

    #[cfg(windows)]
    let _win_console = WindowsConsoleGuard::enter_utf8();

    let mut terminal = ratatui::init();
    let _ = execute!(std::io::stdout(), EnableBracketedPaste);
    let enhanced_keys = execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES)
    )
    .is_ok();
    if mouse {
        let _ = execute!(std::io::stdout(), EnableMouseCapture);
    }
    struct TerminalModeGuard {
        mouse: bool,
        enhanced_keys: bool,
    }
    impl Drop for TerminalModeGuard {
        fn drop(&mut self) {
            if self.mouse {
                let _ = execute!(std::io::stdout(), DisableMouseCapture);
            }
            if self.enhanced_keys {
                let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
            }
            let _ = execute!(std::io::stdout(), DisableBracketedPaste);
            ratatui::restore();
        }
    }
    let _guard = TerminalModeGuard {
        mouse,
        enhanced_keys,
    };
    run_loop(&mut terminal, &mut app, &mut cache, host).await
}

/// Copy selected transcript text to the system clipboard, falling back to the
/// OSC 52 terminal clipboard when no platform helper is available (e.g. SSH).
fn copy_to_clipboard(text: &str) {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let candidates: &[(&str, &[&str])] = if cfg!(target_os = "macos") {
        &[("pbcopy", &[])]
    } else if cfg!(target_os = "windows") {
        &[("clip", &[])]
    } else {
        &[
            ("wl-copy", &[]),
            ("xclip", &["-selection", "clipboard"]),
            ("xsel", &["--clipboard", "--input"]),
        ]
    };
    for (program, args) in candidates {
        let Ok(mut child) = Command::new(program)
            .args(*args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            continue;
        };
        let wrote = child
            .stdin
            .take()
            .is_some_and(|mut stdin| stdin.write_all(text.as_bytes()).is_ok());
        if wrote && child.wait().is_ok_and(|status| status.success()) {
            return;
        }
        let _ = child.kill();
        let _ = child.wait();
    }
    let encoded = base64_encode(text.as_bytes());
    let mut stdout = std::io::stdout();
    let _ = write!(stdout, "\x1b]52;c;{encoded}\x07");
    let _ = stdout.flush();
}

fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = chunk.get(1).copied().unwrap_or(0) as u32;
        let b2 = chunk.get(2).copied().unwrap_or(0) as u32;
        let triple = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((triple >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((triple >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((triple >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(triple & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

async fn run_loop(
    terminal: &mut ratatui::DefaultTerminal,
    app: &mut App,
    cache: &mut render::RenderCache,
    host: Arc<dyn TuiHost>,
) -> Result<(), String> {
    let mut term_events = EventStream::new();
    let (agent_tx, mut agent_rx) = unbounded_channel::<AgentEvent>();
    let (msg_tx, mut msg_rx) = unbounded_channel::<AppMessage>();
    for action in app.take_actions() {
        spawn_action(host.clone(), action, agent_tx.clone(), msg_tx.clone());
    }
    let mut tick = tokio::time::interval(Duration::from_millis(33));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    app.dirty = true;
    app.immediate = true;

    loop {
        let mut immediate = false;
        let mut ticked = false;
        tokio::select! {
            ev = term_events.next() => {
                match ev {
                    Some(Ok(event)) => match event {
                        Event::Key(key) => {
                            // Legacy terminals without bracketed paste (e.g. Windows CMD.EXE)
                            // deliver pasted newlines as rapid KeyCode::Enter events with
                            // more input already queued in the terminal buffer.
                            if app.overlay.is_none()
                                && key.kind != KeyEventKind::Release
                                && key.code == KeyCode::Enter
                                && key.modifiers.is_empty()
                                && ratatui::crossterm::event::poll(Duration::ZERO).unwrap_or(false)
                            {
                                app.handle_paste("\n");
                            } else {
                                app.handle_key(key);
                            }
                            immediate = true;
                        }
                        Event::Paste(text) => {
                            app.handle_paste(&text);
                            immediate = true;
                        }
                        Event::Mouse(mouse) => {
                            app.handle_mouse(mouse);
                        }
                        Event::Resize(_, _) => {
                            app.dirty = true;
                        }
                        _ => {}
                    },
                    Some(Err(_)) => {}
                    None => break,
                }
            }
            Some(ev) = agent_rx.recv() => {
                app.handle_event(ev);
            }
            Some(msg) = msg_rx.recv() => {
                match msg {
                    AppMessage::Result(result) => app.handle_result(result),
                }
            }
            _ = tick.tick() => {
                app.on_tick();
                ticked = true;
            }
        }
        if let Some(id) = app.connect_request.take() {
            match connect::run(terminal, &mut term_events, host.clone(), id).await {
                Ok(provider) => match host.list_models().await {
                    Ok(resp) => {
                        app.handle_result(ActionResult::Models(Ok(resp)));
                        app.run_command("model", "");
                        if let Some(app::Overlay::Models(p)) = &mut app.overlay {
                            p.query = provider;
                            p.refilter();
                        }
                    }
                    Err(e) => app.toast(NoticeLevel::Error, e),
                },
                Err(e) => app.toast(NoticeLevel::Error, e),
            }
            app.dirty = true;
            immediate = true;
        }
        // Coalesce everything that arrived while we were handling the last event.
        while let Ok(ev) = agent_rx.try_recv() {
            app.handle_event(ev);
        }
        while let Ok(msg) = msg_rx.try_recv() {
            match msg {
                AppMessage::Result(result) => app.handle_result(result),
            }
        }
        for action in app.take_actions() {
            spawn_action(host.clone(), action, agent_tx.clone(), msg_tx.clone());
        }
        if let Some(text) = app.clipboard.take() {
            copy_to_clipboard(&text);
        }
        if app.should_quit {
            break;
        }
        let draw_now = immediate || app.immediate || (ticked && (app.dirty || app.is_animating()));
        if draw_now {
            draw_frame(terminal, app, cache)?;
            app.dirty = false;
            app.immediate = false;
        }
    }
    Ok(())
}
