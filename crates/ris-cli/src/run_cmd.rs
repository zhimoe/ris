//! Headless one-shot execution with plain-text or JSONL output.

use futures::StreamExt;
use ris_core::shared::EventSubscription;
use ris_core::{AgentRuntime, RuntimeConfig};
use ris_wire::*;
use ris_wire::{EventStream, RisClient};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, clap::ValueEnum)]
pub(crate) enum OutputFormat {
    #[default]
    Text,
    Json,
    FinalJson,
}

/// Which existing session headless `ris run` should continue.
#[derive(Clone, Debug)]
pub(crate) enum ResumeTarget {
    /// Most recently updated session in the workspace/data dir.
    Latest,
    /// A specific session id or unambiguous prefix.
    Session(String),
}

async fn resolve_local_snapshot(
    runtime: &Arc<AgentRuntime>,
    target: ResumeTarget,
) -> Result<SessionSnapshot, String> {
    match target {
        ResumeTarget::Session(id_or_prefix) => {
            if let Ok(exact) = SessionId::parse(&id_or_prefix)
                && let Ok(snap) = runtime.snapshot(&exact).await
            {
                return Ok(snap);
            }
            let sessions = runtime.list_sessions().await.map_err(|e| e.to_string())?;
            let matches: Vec<SessionId> = sessions
                .into_iter()
                .map(|s| s.id)
                .filter(|sid| {
                    sid.as_str().starts_with(&id_or_prefix)
                        || sid.short().starts_with(&id_or_prefix)
                })
                .collect();
            match matches.len() {
                1 => runtime
                    .snapshot(&matches[0])
                    .await
                    .map_err(|e| e.to_string()),
                0 => Err(format!("no session matches `{id_or_prefix}`")),
                _ => Err(format!(
                    "`{id_or_prefix}` is ambiguous: matches {}",
                    matches
                        .iter()
                        .map(|m| m.short())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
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

fn write_output_file(path: &std::path::Path, content: &str) -> Result<(), String> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("cannot create directory `{}`: {e}", parent.display()))?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.ris-out-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("out"),
        std::process::id()
    ));
    std::fs::write(&tmp, content.as_bytes())
        .map_err(|e| format!("cannot write `{}`: {e}", path.display()))?;
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot commit `{}`: {e}", path.display())
    })
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_local(
    cfg: RuntimeConfig,
    prompt: String,
    images: Vec<InputImage>,
    format: OutputFormat,
    quiet: bool,
    resume: Option<ResumeTarget>,
    output_schema: Option<serde_json::Value>,
    preset: ToolPreset,
    output_file: Option<std::path::PathBuf>,
    goal_spec: Option<GoalSpec>,
) -> i32 {
    let runtime = match ris_core::RuntimeBuilder::new(cfg)
        .tool_preset(preset)
        .interactive_questions(false)
        .build()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            eprintln!("ris: {e}");
            eprintln!("{}", super::provider_hint());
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

    if let Some(spec) = goal_spec {
        let goal_state = match runtime.run_goal_to_completion(&sid, spec).await {
            Ok(st) => st,
            Err(e) => {
                eprintln!("ris: goal failed: {e}");
                runtime.shutdown().await;
                return 1;
            }
        };
        let rendered = if format == OutputFormat::FinalJson || format == OutputFormat::Json {
            serde_json::to_string_pretty(&goal_state).unwrap_or_default()
        } else {
            format!(
                "Goal {}: {} (cycles: {}/{}, steps: {}, tools: {}, cost: ${:.4})",
                goal_state.status.as_str(),
                goal_state.goal,
                goal_state.cycle,
                goal_state.max_cycles,
                goal_state.total_steps,
                goal_state.total_tool_calls,
                goal_state.total_cost_usd
            )
        };
        println!("{rendered}");
        if let Some(path) = output_file
            && let Err(e) = write_output_file(&path, &rendered)
        {
            eprintln!("ris: {e}");
        }
        runtime.shutdown().await;
        return match goal_state.status {
            GoalStatus::Completed => 0,
            GoalStatus::Cancelled => 130,
            GoalStatus::BudgetExceeded | GoalStatus::MaxCycles => 3,
            GoalStatus::Blocked | GoalStatus::Running => 1,
        };
    }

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
                images,
                mode: SubmitMode::StartOrReject,
                output_schema,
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
    if outcome.result() == SubmitResult::Rejected {
        eprintln!("ris: {}", outcome.reason().unwrap_or("request rejected"));
        runtime.shutdown().await;
        return 1;
    }

    let code = drive_local(&runtime, &sid, &mut sub, format, quiet).await;
    if let Some(path) = output_file
        && let Ok(final_snap) = runtime.snapshot(&sid).await
        && let Some(text) = final_snap.items.iter().rev().find_map(|it| match &it.kind {
            ItemKind::AgentMessage { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        && let Err(e) = write_output_file(&path, text)
    {
        eprintln!("ris: {e}");
    }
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
    async fn snapshot(&self, sid: &SessionId) -> Result<SessionSnapshot, String> {
        match self {
            Ctl::Local(rt) => rt.snapshot(sid).await.map_err(|e| e.to_string()),
            Ctl::Remote(c) => c.snapshot(sid).await.map_err(|e| e.to_string()),
        }
    }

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
        Some(ResumeTarget::Session(id_or_prefix)) => {
            if let Ok(exact) = SessionId::parse(&id_or_prefix)
                && let Ok(s) = client.snapshot(&exact).await
            {
                return Ok(s);
            }
            let sessions = client.list_sessions().await.map_err(|e| e.to_string())?;
            let matches: Vec<SessionId> = sessions
                .into_iter()
                .map(|s| s.id)
                .filter(|sid| {
                    sid.as_str().starts_with(&id_or_prefix)
                        || sid.short().starts_with(&id_or_prefix)
                })
                .collect();
            match matches.len() {
                1 => client
                    .snapshot(&matches[0])
                    .await
                    .map_err(|e| e.to_string()),
                0 => Err(format!("no session matches `{id_or_prefix}`")),
                _ => Err(format!(
                    "`{id_or_prefix}` is ambiguous: matches {}",
                    matches
                        .iter()
                        .map(|m| m.short())
                        .collect::<Vec<_>>()
                        .join(", ")
                )),
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn run_remote(
    client: RisClient,
    create: CreateSessionRequest,
    prompt: String,
    images: Vec<InputImage>,
    format: OutputFormat,
    quiet: bool,
    resume: Option<ResumeTarget>,
    output_schema: Option<serde_json::Value>,
    output_file: Option<std::path::PathBuf>,
    effort: Option<String>,
    goal_spec: Option<GoalSpec>,
) -> i32 {
    let snap = match resolve_remote_snapshot(&client, &create, resume).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ris: could not open remote session: {e}");
            return 1;
        }
    };
    let sid = snap.meta.id.clone();
    if let Some(eff) = effort.as_deref()
        && let Err(e) = client.set_effort(&sid, Some(eff)).await
    {
        eprintln!("ris: could not set remote effort: {e}");
        return 1;
    }
    let mut stream = match client.open_events(&sid, snap.last_seq).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("ris: could not subscribe to remote session events: {e}");
            return 1;
        }
    };
    if let Some(spec) = goal_spec {
        let mut goal_state = match client.start_goal(&sid, &spec).await {
            Ok(st) => st,
            Err(e) => {
                eprintln!("ris: remote goal failed to start: {e}");
                return 1;
            }
        };
        let goal_id = goal_state.id.clone();
        while !goal_state.status.is_terminal() {
            let Some(ev_res) = stream.next().await else {
                match client.goal_status(&sid).await {
                    Ok(Some(st)) if st.id == goal_id => goal_state = st,
                    _ => break,
                }
                if goal_state.status.is_terminal() {
                    break;
                }
                eprintln!("ris: remote event stream ended while goal was running");
                return 1;
            };
            match ev_res {
                Ok(ev) => match ev.payload {
                    EventPayload::GoalUpdated { goal } if goal.id == goal_id => {
                        goal_state = goal;
                    }
                    EventPayload::ApprovalRequested { request } => {
                        let _ = client
                            .approve(&sid, &request.request_id, ApprovalChoice::Deny)
                            .await;
                    }
                    EventPayload::QuestionRequested { request } => {
                        let _ = client
                            .answer_question(
                                &sid,
                                &request.request_id,
                                "Headless run: proceed with your best judgment.",
                            )
                            .await;
                    }
                    EventPayload::ResyncRequired { .. } => {
                        if let Ok(Some(st)) = client.goal_status(&sid).await
                            && st.id == goal_id
                        {
                            goal_state = st;
                        }
                    }
                    _ => {}
                },
                Err(e) => {
                    eprintln!("ris: remote stream error: {e}");
                    return 1;
                }
            }
        }
        let rendered = if format == OutputFormat::FinalJson || format == OutputFormat::Json {
            serde_json::to_string_pretty(&goal_state).unwrap_or_default()
        } else {
            format!(
                "Goal {}: {} (cycles: {}/{}, steps: {}, tools: {}, cost: ${:.4})",
                goal_state.status.as_str(),
                goal_state.goal,
                goal_state.cycle,
                goal_state.max_cycles,
                goal_state.total_steps,
                goal_state.total_tool_calls,
                goal_state.total_cost_usd
            )
        };
        println!("{rendered}");
        if let Some(path) = output_file
            && let Err(e) = write_output_file(&path, &rendered)
        {
            eprintln!("ris: {e}");
        }
        return match goal_state.status {
            GoalStatus::Completed => 0,
            GoalStatus::Cancelled => 130,
            GoalStatus::BudgetExceeded | GoalStatus::MaxCycles => 3,
            GoalStatus::Blocked | GoalStatus::Running => 1,
        };
    }
    let outcome = match client
        .submit(
            &sid,
            &SubmitRequest {
                text: prompt,
                images,
                mode: SubmitMode::StartOrReject,
                output_schema,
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
    if outcome.result() == SubmitResult::Rejected {
        eprintln!("ris: {}", outcome.reason().unwrap_or("request rejected"));
        return 1;
    }
    let code = drive_remote(&client, &sid, &mut stream, format, quiet).await;
    if let Some(path) = output_file
        && let Ok(final_snap) = client.snapshot(&sid).await
        && let Some(text) = final_snap.items.iter().rev().find_map(|it| match &it.kind {
            ItemKind::AgentMessage { text } if !text.trim().is_empty() => Some(text.as_str()),
            _ => None,
        })
        && let Err(e) = write_output_file(&path, text)
    {
        eprintln!("ris: {e}");
    }
    code
}

enum Source<'a> {
    Local(&'a mut EventSubscription),
    Remote(&'a mut EventStream),
}

impl Source<'_> {
    async fn resubscribe(
        &mut self,
        ctl: &Ctl<'_>,
        sid: &SessionId,
        after: u64,
    ) -> Result<(), String> {
        match (self, ctl) {
            (Source::Local(sub), Ctl::Local(rt)) => {
                let new_sub = rt
                    .subscribe(sid, Some(after))
                    .await
                    .map_err(|e| e.to_string())?;
                **sub = new_sub;
                Ok(())
            }
            (Source::Remote(stream), Ctl::Remote(client)) => {
                let new_stream = client
                    .open_events(sid, after)
                    .await
                    .map_err(|e| e.to_string())?;
                **stream = new_stream;
                Ok(())
            }
            _ => Err("event source does not match control target".into()),
        }
    }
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
    let mut last_agent_text = String::new();
    let mut last_turn_id: Option<TurnId> = None;
    loop {
        let Some(ev) = next_event(src).await else {
            eprintln!("ris: event stream closed before the turn completed");
            return 1;
        };
        if ev.turn_id.is_some() {
            last_turn_id = ev.turn_id.clone();
        }
        if let EventPayload::ItemCompleted { item } = &ev.payload
            && let ItemKind::AgentMessage { text } = &item.kind
        {
            last_agent_text = text.clone();
        }
        match format {
            OutputFormat::Json => {
                if let Ok(line) = serde_json::to_string(&ev) {
                    println!("{line}");
                }
            }
            OutputFormat::FinalJson => {}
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
            EventPayload::ResyncRequired { .. } => {
                // The stream signaled an unrecoverable gap: refresh the
                // snapshot and resubscribe from its cursor.
                let snap = match ctl.snapshot(sid).await {
                    Ok(s) => s,
                    Err(e) => {
                        eprintln!("ris: could not refresh snapshot after resync: {e}");
                        return 1;
                    }
                };
                if let Err(e) = src.resubscribe(&ctl, sid, snap.last_seq).await {
                    eprintln!("ris: could not resubscribe after resync: {e}");
                    return 1;
                }
            }
            EventPayload::TurnCompleted(info) => {
                if format == OutputFormat::FinalJson {
                    let structured = ris_core::schema::parse_structured_json(&last_agent_text).ok();
                    let summary = serde_json::json!({
                        "session_id": sid,
                        "turn_id": last_turn_id,
                        "status": info.status,
                        "text": last_agent_text,
                        "structured": structured,
                        "usage": info.usage,
                        "duration_ms": info.duration_ms,
                        "model_ms": info.model_ms,
                        "tool_ms": info.tool_ms,
                        "error": info.error,
                    });
                    if let Ok(out) = serde_json::to_string_pretty(&summary) {
                        println!("{out}");
                    }
                    return match info.status {
                        TurnStatus::Completed => 0,
                        TurnStatus::Cancelled | TurnStatus::Interrupted => 2,
                        TurnStatus::MaxSteps | TurnStatus::BudgetExceeded => 3,
                        TurnStatus::Failed => 1,
                    };
                }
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
                let summary_owned: String;
                let summary = match name.as_str() {
                    "read" | "write" | "edit" | "ls" => {
                        arguments.get("path").and_then(|p| p.as_str()).unwrap_or("")
                    }
                    "shell" => arguments
                        .get("command")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "shell_output" | "shell_kill" => arguments
                        .get("task_id")
                        .or_else(|| arguments.get("taskId"))
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "grep" | "glob" => arguments
                        .get("pattern")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "web_search" => arguments
                        .get("query")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "task" => arguments
                        .get("description")
                        .and_then(|p| p.as_str())
                        .unwrap_or(""),
                    "web_fetch" => {
                        if let Some(u) = arguments
                            .get("url")
                            .and_then(|p| p.as_str())
                            .filter(|s| !s.trim().is_empty())
                        {
                            u
                        } else if let Some(arr) = arguments.get("urls").and_then(|p| p.as_array())
                            && let Some(first) = arr.first().and_then(|v| v.as_str())
                        {
                            if arr.len() > 1 {
                                summary_owned = format!("{first} (+{} more)", arr.len() - 1);
                                summary_owned.as_str()
                            } else {
                                first
                            }
                        } else {
                            ""
                        }
                    }
                    "mcp_read_resource" => {
                        arguments.get("uri").and_then(|p| p.as_str()).unwrap_or("")
                    }
                    "mcp_get_prompt" => {
                        arguments.get("name").and_then(|p| p.as_str()).unwrap_or("")
                    }
                    _ => "",
                };
                eprintln!("[tool] {name} {}", ris_wire::truncate_chars(summary, 90));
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
                        ris_wire::truncate_chars(&one_line(s), 60)
                    ));
                }
                eprintln!("{line}");
                if *is_error
                    && let Some(first) = output
                        .as_deref()
                        .and_then(|o| o.lines().find(|l| !l.trim().is_empty()))
                {
                    eprintln!("       {}", ris_wire::truncate_chars(&one_line(first), 140));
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
        EventPayload::ResyncRequired { .. } => {
            eprintln!(
                "[ris:warn] event stream gap detected; refreshing snapshot and resubscribing"
            );
        }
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
