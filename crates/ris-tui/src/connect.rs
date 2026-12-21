//! A dedicated input path keeps credentials out of App, history and actions.
use crate::{TuiHost, theme::Theme};
use futures::StreamExt;
use ratatui::crossterm::event::{Event, EventStream, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::{
    DefaultTerminal,
    layout::Constraint,
    layout::Flex,
    layout::Layout,
    style::Style,
    widgets::{Block, Paragraph, Wrap},
};
use std::sync::{Arc, mpsc};

struct Question {
    label: String,
    secret: bool,
    reply: mpsc::Sender<String>,
}

pub(super) async fn run(
    term: &mut DefaultTerminal,
    events: &mut EventStream,
    host: Arc<dyn TuiHost>,
    id: String,
) -> Result<String, String> {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    // Only the wizard blocks. The terminal remains owned by this event loop.
    let task = tokio::task::spawn_blocking(move || {
        host.connect((!id.is_empty()).then_some(id), &mut |label, secret| {
            let (reply, answer) = mpsc::channel();
            tx.send(Question {
                label: label.into(),
                secret,
                reply,
            })
            .map_err(|_| "Connection cancelled")?;
            answer.recv().map_err(|_| "Connection cancelled".into())
        })
    });
    while let Some(question) = rx.recv().await {
        let mut value = String::new();
        loop {
            term.draw(|frame| {
                let [row] = Layout::vertical([Constraint::Length(18)])
                    .flex(Flex::Center)
                    .areas(frame.area());
                let [area] = Layout::horizontal([Constraint::Length(74)])
                    .flex(Flex::Center)
                    .areas(row);
                let display = if question.secret {
                    "•".repeat(value.chars().count().min(32))
                } else {
                    value.clone()
                };
                let body = format!(
                    "\n{}\n\n› {}▏\n\nEnter continue · Esc cancel",
                    question.label, display
                );
                frame.render_widget(
                    Paragraph::new(body)
                        .wrap(Wrap { trim: false })
                        .style(Theme::panel())
                        .block(
                            Block::bordered()
                                .title(" Connect provider ")
                                .border_style(Style::new().fg(Theme::ACCENT)),
                        ),
                    area,
                );
            })
            .map_err(|e| e.to_string())?;
            let event = events
                .next()
                .await
                .ok_or("Connection interrupted")?
                .map_err(|e| e.to_string())?;
            if edit(event, &mut value)? {
                break;
            }
        }
        question
            .reply
            .send(value.trim().into())
            .map_err(|_| "Connection cancelled")?;
    }
    task.await.map_err(|_| "Connection wizard stopped")?
}

fn edit(event: Event, value: &mut String) -> Result<bool, String> {
    match event {
        Event::Key(k) if k.kind != KeyEventKind::Release => match k.code {
            KeyCode::Esc => return Err("Connection cancelled".into()),
            KeyCode::Enter => return Ok(true),
            KeyCode::Backspace => {
                value.pop();
            }
            KeyCode::Char('c' | 'd') if k.modifiers.contains(KeyModifiers::CONTROL) => {
                return Err("Connection cancelled".into());
            }
            KeyCode::Char(c) if !c.is_control() && !k.modifiers.contains(KeyModifiers::CONTROL) => {
                value.push(c)
            }
            _ => {}
        },
        Event::Paste(text) => value.extend(text.chars().filter(|c| !c.is_control())),
        _ => {}
    }
    Ok(false)
}

/// Standalone CLI secret prompt. Raw mode disables echo and lets the guard
/// restore the terminal on cancellation as well as on read errors.
pub fn read_secret(label: &str) -> Result<String, String> {
    use ratatui::crossterm::{event, terminal};
    use std::io::Write;
    struct Restore;
    impl Drop for Restore {
        fn drop(&mut self) {
            let _ = terminal::disable_raw_mode();
        }
    }
    let mut out = std::io::stdout();
    terminal::enable_raw_mode().map_err(|e| e.to_string())?;
    let guard = Restore;
    if !label.is_empty() {
        write!(out, "{}: ", label.replace('\n', "\r\n"))
            .and_then(|_| out.flush())
            .map_err(|e| e.to_string())?;
    }
    let mut value = String::new();
    while !edit(event::read().map_err(|e| e.to_string())?, &mut value)? {}
    drop(guard);
    writeln!(out).ok();
    Ok(value.trim().to_string())
}
