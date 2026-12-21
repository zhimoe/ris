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
use ris_protocol::*;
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
    let result = run_loop(&mut terminal, &mut app, &mut cache, host).await;
    if mouse {
        let _ = execute!(std::io::stdout(), DisableMouseCapture);
    }
    if enhanced_keys {
        let _ = execute!(std::io::stdout(), PopKeyboardEnhancementFlags);
    }
    let _ = execute!(std::io::stdout(), DisableBracketedPaste);
    ratatui::restore();
    result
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
