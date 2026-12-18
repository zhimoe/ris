//! Headless one-shot execution with plain-text or JSONL output.

use ris_client::{EventStream, RisClient};
use ris_core::shared::EventSubscription;
use ris_core::{AgentRuntime, RuntimeConfig};
use ris_protocol::*;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum OutputFormat {
    Text,
    Json,
}

/// Which existing session headless `ris run` should continue.
#[derive(Clone, Debug)]
pub enum ResumeTarget {
    /// Most recently updated session in the workspace/data dir.
    Latest,
    /// A specific resolved session id.
    Session(SessionId),
}

async fn resolve_local_snapshot(
    runtime: &Arc<AgentRuntime>,
    target: ResumeTarget,
) -> Result<SessionSnapshot, String> {
    match target {
        ResumeTarget::Session(id) => runtime.snapshot(&id).await.map_err(|e| e.to_string()),
        ResumeTarget::Latest => {
            let sessions = runtime.list_sessions().await.map_err(|e| e.to_string())?;
            match sessions.first() {
                Some(s) => runtime.snapshot(&s.id).await.map_err(|e| e.to_string()),
                None => runtime
                    .create_session(CreateSessionRequest::default())
                    .await
                    .map_err(|e| e.to_string()),
            }
        }
    }
}

pub async fn run_local(
    cfg: RuntimeConfig,
    prompt: String,
    format: OutputFormat,
    quiet: bool,
    resume: Option<ResumeTarget>,
) -> i32 {
    let runtime = match AgentRuntime::new(cfg).await {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ris: {e}");
            eprintln!(
                "hint: set the provider API key, configure `.ris/config.toml`, or try the offline demo: ris run --provider mock --model mock-demo --yolo \"demo\""
            );
            return 1;
        }
    };
    let snap = match resume {
        Some(target) => match resolve_local_snapshot(&runtime, target).await {
            Ok(s) => s,
            Err(e) => {
                eprintln!("ris: could not resume session: {e}");
                runtime.shutdown().await;
                return 1;
            }
        },
        None => match runtime
            .create_session(CreateSessionRequest::default())
            .await
        {
            Ok(s) => s,
            Err(e) => {
                eprintln!("ris: could not create session: {e}");
                runtime.shutdown().await;
                return 1;
            }
        },
    };
    let sid = snap.meta.id.clone();
    let mut sub = match runtime.subscribe(&sid, Some(snap.last_seq)).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ris: could not subscribe to session events: {e}");
            runtime.shutdown().await;
            return 1;
        }
    };
    let outcome = match runtime
        .submit(
            &sid,
            SubmitRequest {
                text: prompt,
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("ris: {e}");
            runtime.shutdown().await;
            return 1;
        }
    };
    if outcome.result == SubmitResult::Rejected {
        eprintln!(
            "ris: {}",
            outcome.reason.unwrap_or_else(|| "request rejected".into())
        );
        runtime.shutdown().await;
        return 1;
    }

    let code = drive_local(&runtime, &sid, &mut sub, format, quiet).await;
    runtime.shutdown().await;
    code
}

/// Enum dispatch so local and remote runs share the exact same output and
/// headless approval semantics.
enum Ctl<'a> {
    Local(&'a Arc<AgentRuntime>),
    Remote(&'a RisClient),
}

impl Ctl<'_> {
    async fn approve(&self, sid: &SessionId, request_id: &RequestId) {
        match self {
            Ctl::Local(rt) => {
                let _ = rt
                    .approve(sid, request_id.clone(), ApprovalChoice::Deny)
                    .await;
            }
            Ctl::Remote(c) => {
                let _ = c.approve(sid, request_id, ApprovalChoice::Deny).await;
            }
        }
    }
    async fn answer(&self, sid: &SessionId, request_id: &RequestId, answer: &str) {
        match self {
            Ctl::Local(rt) => {
                let _ = rt
                    .answer_question(sid, request_id.clone(), answer.to_string())
                    .await;
            }
            Ctl::Remote(c) => {
                let _ = c.answer_question(sid, request_id, answer).await;
            }
        }
    }
}

async fn resolve_remote_snapshot(
    client: &RisClient,
    create: &CreateSessionRequest,
    resume: Option<ResumeTarget>,
) -> Result<SessionSnapshot, String> {
    match resume {
        None => client
            .create_session(create)
            .await
            .map_err(|e| e.to_string()),
        Some(ResumeTarget::Latest) => {
            let sessions = client.list_sessions().await.map_err(|e| e.to_string())?;
            match sessions.first() {
                Some(s) => client.snapshot(&s.id).await.map_err(|e| e.to_string()),
                None => client
                    .create_session(create)
                    .await
                    .map_err(|e| e.to_string()),
            }
        }
        Some(ResumeTarget::Session(id)) => match client.snapshot(&id).await {
            Ok(s) => Ok(s),
            Err(err) => {
                let sessions = client.list_sessions().await.map_err(|e| e.to_string())?;
                let matches: Vec<SessionId> = sessions
                    .into_iter()
                    .map(|s| s.id)
                    .filter(|sid| sid.0.starts_with(&id.0) || sid.short().starts_with(&id.0))
                    .collect();
                match matches.len() {
                    1 => client
                        .snapshot(&matches[0])
                        .await
                        .map_err(|e| e.to_string()),
                    0 => Err(format!("no session matches `{}`: {err}", id.0)),
                    _ => Err(format!(
                        "`{}` is ambiguous: matches {}",
                        id.0,
                        matches
                            .iter()
                            .map(|m| m.short())
                            .collect::<Vec<_>>()
                            .join(", ")
                    )),
                }
            }
        },
    }
}

pub async fn run_remote(
    client: RisClient,
    create: CreateSessionRequest,
    prompt: String,
    format: OutputFormat,
    quiet: bool,
    resume: Option<ResumeTarget>,
) -> i32 {
    let snap = match resolve_remote_snapshot(&client, &create, resume).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ris: could not open remote session: {e}");
            return 1;
        }
    };
    let sid = snap.meta.id.clone();
    let mut stream = match client.open_events(&sid, snap.last_seq).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ris: could not subscribe to remote session events: {e}");
            return 1;
        }
    };
    let outcome = match client
        .submit(
            &sid,
            &SubmitRequest {
                text: prompt,
                mode: SubmitMode::StartOrReject,
                ..Default::default()
            },
        )
        .await
    {
        Ok(o) => o,
        Err(e) => {
            eprintln!("ris: {e}");
            return 1;
        }
    };
    if outcome.result == SubmitResult::Rejected {
        eprintln!(
            "ris: {}",
            outcome.reason.unwrap_or_else(|| "request rejected".into())
        );
        return 1;
    }
    drive_remote(&client, &sid, &mut stream, format, quiet).await
}

enum Source<'a> {
    Local(&'a mut EventSubscription),
    Remote(&'a mut EventStream),
}

async fn next_event(src: &mut Source<'_>) -> Option<AgentEvent> {
    match src {
        Source::Local(sub) => {
            if let Some(ev) = sub.next_replay() {
                return Some(ev);
            }
            sub.recv().await
        }
        Source::Remote(stream) => {
            use futures::StreamExt;
            match stream.next().await {
                Some(Ok(ev)) => Some(ev),
                Some(Err(_)) | None => None,
            }
        }
    }
}

/// Consume events until `TurnCompleted`, rendering text or JSONL and answering
/// interactive requests headlessly (approvals are denied, questions answered
/// with a non-interactive fallback).
async fn drive_local(
    runtime: &Arc<AgentRuntime>,
    sid: &SessionId,
    sub: &mut EventSubscription,
    format: OutputFormat,
    quiet: bool,
) -> i32 {
    let mut src = Source::Local(sub);
    drive_events(Ctl::Local(runtime), sid, &mut src, format, quiet).await
}

async fn drive_remote(
    client: &RisClient,
    sid: &SessionId,
    stream: &mut EventStream,
    format: OutputFormat,
    quiet: bool,
) -> i32 {
    let mut src = Source::Remote(stream);
    drive_events(Ctl::Remote(client), sid, &mut src, format, quiet).await
}

async fn drive_events(
    ctl: Ctl<'_>,
    sid: &SessionId,
    src: &mut Source<'_>,
    format: OutputFormat,
    quiet: bool,
) -> i32 {
    let mut at_line_start = true;
    let mut last_error_printed: Option<String> = None;
    loop {
        let Some(ev) = next_event(src).await else {
            eprintln!("ris: event stream closed before the turn completed");
            return 1;
        };
        match format {
            OutputFormat::Json => {
                if let Ok(line) = serde_json::to_string(&ev) {
                    println!("{line}");
                }
            }
            OutputFormat::Text => {
                if !quiet {
                    render_text_event(&ev, &mut at_line_start, &mut last_error_printed);
                } else if let EventPayload::ItemDelta {
                    delta: ItemDelta::Text { delta },
                    ..
                } = &ev.payload
                {
                    print!("{delta}");
                    at_line_start = delta.ends_with('\n');
                }
            }
        }
        match &ev.payload {
            EventPayload::ApprovalRequested { request } => {
                if format == OutputFormat::Text && !quiet {
                    if !at_line_start {
                        println!();
                        at_line_start = true;
                    }
                    eprintln!(
                        "[approval] {} — denied (headless mode; use --yolo, --mode accept-edits, or allow rules)",
                        request.summary
                    );
                }
                ctl.approve(sid, &request.request_id).await;
            }
            EventPayload::QuestionRequested { request } => {
                ctl.answer(
                    sid,
                    &request.request_id,
                    "No interactive user is available. Continue using your best judgment and state any assumptions.",
                )
                .await;
            }
            EventPayload::TurnCompleted(info) => {
                if format == OutputFormat::Text {
                    if !quiet && !at_line_start {
                        println!();
                    }
                    match info.status {
                        TurnStatus::Completed => {}
                        TurnStatus::Cancelled => eprintln!("ris: turn cancelled"),
                        other => {
                            let label = match other {
                                TurnStatus::Failed => "failed",
                                TurnStatus::MaxSteps => "stopped at the maximum step count",
                                TurnStatus::BudgetExceeded => "stopped at the token budget",
                                _ => "ended",
                            };
                            if let Some(err) = &info.error {
                                if last_error_printed.as_deref() != Some(err.as_str()) {
                                    eprintln!("ris: {err}");
                                }
                            } else {
                                eprintln!("ris: turn {label}");
                            }
                        }
                    }
                }
                return match info.status {
                    TurnStatus::Completed => 0,
                    TurnStatus::Cancelled => 130,
                    _ => 1,
                };
            }
            _ => {}
        }
    }
}

fn render_text_event(
    ev: &AgentEvent,
    at_line_start: &mut bool,
    last_error_printed: &mut Option<String>,
) {
    match &ev.payload {
        EventPayload::ItemStarted { item } => {
            if let ItemKind::ToolCall {
                name, arguments, ..
            } = &item.kind
            {
                if !*at_line_start {
                    println!();
                    *at_line_start = true;
                }
                let summary = match name.as_str() {
                    "read" | "write" | "edit" | "ls" => {
                        arguments.get("path").and_then(|p| p.as_str()).unwrap_or("")
                    }
                    "shell" => arguments
                        .get("command")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "grep" | "glob" => arguments
                        .get("pattern")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "task" => arguments
                        .get("description")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "web_fetch" => arguments.get("url").and_then(|p| p.as_str()).unwrap_or(""),
                    _ => "",
                };
                eprintln!(
                    "[tool] {name} {}",
                    ris_protocol::truncate_chars(summary, 90)
                );
            }
        }
        EventPayload::ItemDelta {
            delta: ItemDelta::Text { delta },
            ..
        } => {
            print!("{delta}");
            *at_line_start = delta.ends_with('\n');
            use std::io::Write;
            let _ = std::io::stdout().flush();
        }
        EventPayload::ItemCompleted { item } => match &item.kind {
            ItemKind::AgentMessage { .. } => {
                if !*at_line_start {
                    println!();
                    *at_line_start = true;
                }
            }
            ItemKind::ToolCall {
                name,
                output,
                is_error,
                duration_ms,
                presentation,
                ..
            } => {
                if !*at_line_start {
                    println!();
                    *at_line_start = true;
                }
                let secs = duration_ms.unwrap_or(0) as f64 / 1000.0;
                let glyph = match item.status {
                    ItemStatus::Completed => "ok",
                    ItemStatus::Denied => "denied",
                    ItemStatus::Cancelled => "cancelled",
                    _ => "error",
                };
                let mut line = format!("[tool] {glyph} {name} ({secs:.1}s)");
                if let Some(p) = presentation
                    && let Some(s) = &p.summary
                    && !s.is_empty()
                    && name != "shell"
                {
                    line.push_str(&format!(
                        " · {}",
                        ris_protocol::truncate_chars(&one_line(s), 60)
                    ));
                }
                eprintln!("{line}");
                if *is_error
                    && let Some(first) = output
                        .as_deref()
                        .and_then(|o| o.lines().find(|l| !l.trim().is_empty()))
                {
                    eprintln!(
                        "       {}",
                        ris_protocol::truncate_chars(&one_line(first), 140)
                    );
                }
            }
            ItemKind::Compaction {
                summary: _,
                tokens_before,
                tokens_after,
            } => {
                if !*at_line_start {
                    println!();
                    *at_line_start = true;
                }
                eprintln!("[context] compacted {tokens_before} → {tokens_after} tokens");
            }
            ItemKind::Error { message } => {
                if !*at_line_start {
                    println!();
                    *at_line_start = true;
                }
                eprintln!("ris: {message}");
                *last_error_printed = Some(message.clone());
            }
            _ => {}
        },
        EventPayload::Notice { level, message } => {
            let label = match level {
                NoticeLevel::Info => "info",
                NoticeLevel::Warn => "warn",
                NoticeLevel::Error => "error",
            };
            eprintln!("[ris:{label}] {message}");
        }
        _ => {}
    }
}

fn one_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}
