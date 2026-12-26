//! The turn engine: explicit step loop, streaming inference, tool batches,
//! approvals, cancellation invariants, compaction and subagents.

use crate::compaction::{
    compact_session, compact_session_with_input_limit, prune_tool_results_aggressive,
};
use crate::context::build_messages;
use crate::policy::{Decision, call_signature, session_grant_key};
use crate::prompt::{PromptContext, assemble_system_prompt};
use crate::provider::{
    ContentBlock, Message, ModelRequest, ModelStream, ProviderError, Role, StopReason, StreamEvent,
    ToolSpec, estimate_tokens_messages, estimate_tokens_text, estimate_tokens_tools,
};
use crate::shared::*;
use crate::skills::assemble_instructions;
use crate::store::{SessionEntryKind, active_path, sha256_hex};
use crate::tools::{
    PermissionDescriptor, ProgressFn, SubagentRequest, Tool, ToolContext, ToolError, ToolHost,
    ToolOutcome, ToolOutput,
};
use async_trait::async_trait;
use futures::StreamExt;
use ris_wire::*;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio_util::sync::CancellationToken;

const MAX_INFER_ATTEMPTS: u32 = 4;
const MAX_STOP_HOOK_BLOCKS: u32 = 8;
const MAX_OUTPUT_CONTINUATIONS: u32 = 3;
const MAX_TRUNCATED_TOOL_RETRIES: u32 = 3;
const OUTPUT_CONTINUATION_PROMPT: &str = "Your previous response was cut off at the model's maximum output token limit. Continue directly from where it stopped. Do not repeat text that was already produced, do not add any preamble, and finish the response.";
const TRUNCATED_TOOL_ARGS_PROMPT: &str = "Your previous tool call arguments were truncated or malformed JSON (likely hitting the output token limit). Do NOT emit huge content in one tool call; instead split large changes into smaller `edit` / `apply_patch` calls or write in smaller chunks.";

/// Tracks exact duplicate tool-call loops, repeated error fingerprints, and
/// hot-file edit oscillation within a single turn.
#[derive(Default)]
struct LoopGuard {
    recent_calls: std::collections::VecDeque<String>,
    error_counts: std::collections::HashMap<String, u32>,
    error_nudged: std::collections::HashSet<String>,
    file_edit_counts: std::collections::HashMap<String, u32>,
    file_edit_nudged: std::collections::HashSet<String>,
}

enum LoopAction {
    Continue,
    Nudge(String),
    Stop(String),
}

impl LoopGuard {
    fn record(&mut self, name: &str, args: &Value, is_error: bool, output: &str) -> LoopAction {
        // 1. Exact duplicate call signature over a 12-call sliding window.
        let args_str = serde_json::to_string(args).unwrap_or_default();
        let out_prefix: String = output.chars().take(160).collect();
        let exact_sig =
            sha256_hex(format!("{name}\n{args_str}\n{is_error}\n{out_prefix}").as_bytes());
        if self.recent_calls.len() >= 12 {
            self.recent_calls.pop_front();
        }
        self.recent_calls.push_back(exact_sig.clone());
        let exact_repeats = self
            .recent_calls
            .iter()
            .filter(|s| *s == &exact_sig)
            .count();
        if exact_repeats >= 4 {
            return LoopAction::Stop(format!(
                "Loop detected: tool `{name}` produced the same result {exact_repeats} times in a row. Stopping to avoid wasting steps."
            ));
        }

        // 2. Semantic error fingerprint (tool + normalized first non-empty line).
        if is_error {
            let first_line = output
                .lines()
                .map(str::trim)
                .find(|l| !l.is_empty())
                .unwrap_or("error");
            let norm_line: String = first_line.to_ascii_lowercase().chars().take(120).collect();
            let fp = format!("{name}:{norm_line}");
            let count = self.error_counts.entry(fp.clone()).or_insert(0);
            *count += 1;
            if *count >= 5 {
                return LoopAction::Stop(format!(
                    "Loop detected: `{name}` failed with the same error ({first_line}) {count} times. Stopping to prevent oscillation."
                ));
            }
            if *count == 3 && self.error_nudged.insert(fp) {
                return LoopAction::Nudge(format!(
                    "You have hit the same `{name}` error 3 times (`{first_line}`). Stop repeating the same edit/command; re-read the exact error and reconsider the root cause."
                ));
            }
        } else {
            // A passing shell verification resets hot-file edit oscillation counters.
            if name == "shell" {
                self.file_edit_counts.clear();
                self.file_edit_nudged.clear();
            }
            // 3. Hot-file repeated edits without passing verification.
            let edited_paths: Vec<String> = match name {
                "edit" | "write" => args
                    .get("path")
                    .and_then(|v| v.as_str())
                    .map(|p| vec![p.trim().to_string()])
                    .unwrap_or_default(),
                "apply_patch" => crate::tools::patch::extract_patch_targets(
                    args.get("patch").and_then(|v| v.as_str()).unwrap_or(""),
                ),
                _ => Vec::new(),
            };
            for key in edited_paths {
                if key.is_empty() {
                    continue;
                }
                let count = self.file_edit_counts.entry(key.clone()).or_insert(0);
                *count += 1;
                if *count >= 5 && self.file_edit_nudged.insert(key.clone()) {
                    return LoopAction::Nudge(format!(
                        "You have edited `{key}` {count} times without a passing verification command. Step back, inspect the full relevant section, and run a focused test before making further edits."
                    ));
                }
            }
        }

        LoopAction::Continue
    }
}

#[derive(Clone, Debug)]
pub struct TurnReport {
    pub status: TurnStatus,
    pub usage: Usage,
    pub cost_usd: f64,
    pub error: Option<String>,
    pub final_text: Option<String>,
    pub context: Option<ContextUsage>,
    pub duration_ms: u64,
    pub model_ms: u64,
    pub tool_ms: u64,
    pub time_to_first_token_ms: u64,
    pub time_to_first_tool_ms: u64,
    pub time_to_first_useful_result_ms: u64,
    pub approval_wait_ms: u64,
    pub model_rounds: u32,
    pub tool_calls: u32,
    pub cache_hit_tokens: u64,
}

#[derive(Clone, Copy)]
struct TurnTiming {
    started: Instant,
    model: Duration,
    tool: Duration,
    approval_wait: Duration,
    first_token_ms: u64,
    first_tool_ms: u64,
    first_useful_result_ms: u64,
    model_rounds: u32,
    tool_calls: u32,
}

impl TurnTiming {
    fn start() -> Self {
        Self {
            started: Instant::now(),
            model: Duration::ZERO,
            tool: Duration::ZERO,
            approval_wait: Duration::ZERO,
            first_token_ms: 0,
            first_tool_ms: 0,
            first_useful_result_ms: 0,
            model_rounds: 0,
            tool_calls: 0,
        }
    }

    fn add_model(&mut self, elapsed: Duration) {
        self.model += elapsed;
        self.model_rounds += 1;
    }

    fn add_tool(&mut self, elapsed: Duration) {
        self.tool += elapsed;
    }

    fn note_first_token(&mut self) {
        if self.first_token_ms == 0 {
            self.first_token_ms = self.started.elapsed().as_millis().max(1) as u64;
        }
    }

    fn note_first_tool(&mut self) {
        if self.first_tool_ms == 0 {
            self.first_tool_ms = self.started.elapsed().as_millis().max(1) as u64;
        }
    }

    fn note_first_useful_result(&mut self) {
        if self.first_useful_result_ms == 0 {
            self.first_useful_result_ms = self.started.elapsed().as_millis().max(1) as u64;
        }
    }

    fn snapshot(&self) -> (u64, u64, u64) {
        (
            self.started.elapsed().as_millis() as u64,
            self.model.as_millis() as u64,
            self.tool.as_millis() as u64,
        )
    }
}

impl TurnReport {
    pub fn failed(message: impl Into<String>) -> Self {
        Self {
            status: TurnStatus::Failed,
            usage: Usage::default(),
            cost_usd: 0.0,
            error: Some(message.into()),
            final_text: None,
            context: None,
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
        }
    }
}

struct PreparedStep {
    meta: SessionMeta,
    info: ModelInfo,
    system: Vec<String>,
    messages: Vec<Message>,
    tools: Vec<ToolSpec>,
}

fn build_report(
    shared: &Arc<SharedSession>,
    timing: &TurnTiming,
    status: TurnStatus,
    usage: Usage,
    cost_usd: f64,
    error: Option<String>,
    final_text: Option<String>,
) -> TurnReport {
    let st = shared.state.lock().unwrap();
    let mut ctx = st.context.clone();
    ctx.cost_usd = st.meta.cost_usd + cost_usd;
    let (duration_ms, model_ms, tool_ms) = timing.snapshot();
    let cache_hit_tokens = usage.cache_read_tokens;
    TurnReport {
        status,
        usage,
        cost_usd,
        error,
        final_text,
        context: Some(ctx),
        duration_ms,
        model_ms,
        tool_ms,
        time_to_first_token_ms: timing.first_token_ms,
        time_to_first_tool_ms: timing.first_tool_ms,
        time_to_first_useful_result_ms: timing.first_useful_result_ms,
        approval_wait_ms: timing.approval_wait.as_millis() as u64,
        model_rounds: timing.model_rounds,
        tool_calls: timing.tool_calls,
        cache_hit_tokens,
    }
}

async fn emit_error_item(
    shared: &Arc<SharedSession>,
    turn_id: &TurnId,
    status: ItemStatus,
    message: &str,
) -> Item {
    let item = Item::new(
        ItemKind::Error {
            message: message.to_string(),
        },
        Some(turn_id.clone()),
    );
    shared.item_started(&item);
    shared.finish_item(item.finish(status)).await
}

async fn emit_user_item(
    shared: &Arc<SharedSession>,
    turn_id: &TurnId,
    text: String,
    images: Vec<InputImage>,
) -> Item {
    let item = Item::new(
        ItemKind::UserMessage { text, images },
        Some(turn_id.clone()),
    )
    .finish(ItemStatus::Completed);
    shared.item_started(&item);
    shared.finish_item(item).await
}

fn assemble_system(
    shared: &SharedSession,
    meta: &SessionMeta,
    extra: &[String],
    personal_memory: Option<&str>,
) -> Vec<String> {
    let instructions = assemble_instructions(&shared.instructions, 32 * 1024);
    let catalog = shared.skills.catalog_prompt();
    let workspace = std::path::PathBuf::from(&meta.cwd);
    let mut combined_extra = shared.inner.host.extra_instructions.clone();
    if let Some(mem) = personal_memory {
        combined_extra.push(mem.to_string());
    }
    if let Some(ledger) = shared.inner.goals.ledger_summary(&meta.id) {
        combined_extra.push(ledger);
    }
    if let Some(deferred_note) = shared.inner.tools.read().unwrap().deferred_catalog_note() {
        combined_extra.push(deferred_note);
    }
    if let Some(mcp_inst) = shared.inner.mcp.instructions_note() {
        combined_extra.push(mcp_inst);
    }
    combined_extra.extend(extra.iter().cloned());
    let ctx = PromptContext {
        workspace: &workspace,
        cwd: &workspace,
        mode: meta.mode,
        provider: Some(&meta.provider),
        model: Some(&meta.model),
        instructions: &instructions,
        skills_catalog: &catalog,
        git_branch: shared.git_branch.as_deref(),
        extra_sections: &combined_extra,
        identity_override: shared.inner.host.system_prompt_override.as_deref(),
        include_workspace_env: shared.inner.host.include_workspace_env,
    };
    assemble_system_prompt(&ctx)
}

fn ask_user_gated(shared: &SharedSession, control: &TurnControl) -> bool {
    control.depth > 0 || shared.auto_deny_approvals || !shared.inner.host.interactive_questions
}

fn estimate_tools_for_window(tools: &[ToolSpec], window: u64) -> u64 {
    if window >= 16_384 {
        estimate_tokens_tools(tools)
    } else {
        // Tiny synthetic test windows (e.g. 4,000 tokens) cannot fit 15 built-in
        // tool schemas + system prompt; still account for any dynamically mounted
        // MCP tool schemas on small windows.
        let mcp_only: Vec<ToolSpec> = tools
            .iter()
            .filter(|t| t.name.starts_with("mcp__"))
            .cloned()
            .collect();
        estimate_tokens_tools(&mcp_only)
    }
}

fn visible_tools_for_step(shared: &SharedSession, control: &TurnControl) -> Vec<ToolSpec> {
    let discovered = shared.discovered_tools();
    let mut specs = shared
        .inner
        .tools
        .read()
        .unwrap()
        .specs_with_discovered(&discovered);
    let hide_ask = ask_user_gated(shared, control);
    let hide_net = !shared.sandbox.policy().network;
    if hide_ask || hide_net {
        specs.retain(|s| {
            !(hide_ask && s.name == "ask_user")
                && !(hide_net && matches!(s.name.as_str(), "web_fetch" | "web_search" | "browser"))
        });
    }
    specs
}

fn max_output_for(shared: &SharedSession, info: &ModelInfo) -> u32 {
    shared.inner.config.max_output_for(info)
}

fn backoff_delay(attempt: u32, retry_after_ms: Option<u64>) -> Duration {
    if let Some(ms) = retry_after_ms {
        return Duration::from_millis(ms.clamp(50, 10_000));
    }
    let base = 100u64.saturating_mul(1u64 << (attempt.saturating_sub(1)).min(4));
    Duration::from_millis(base.min(2_000))
}

/// Sleep for `delay`, returning true early if the turn was cancelled.
async fn sleep_or_cancel(control: &TurnControl, delay: Duration) -> bool {
    tokio::select! {
        biased;
        _ = control.cancel.cancelled() => true,
        _ = tokio::time::sleep(delay) => false,
    }
}

// ---------------------------------------------------------------------------
// Main turn entry point
// ---------------------------------------------------------------------------

pub async fn run_turn(
    shared: Arc<SharedSession>,
    control: TurnControl,
    text: String,
    images: Vec<InputImage>,
) -> TurnReport {
    let report = run_turn_inner(shared.clone(), control.clone(), text, images).await;
    control.cancel_brokers();
    report
}

async fn run_turn_inner(
    shared: Arc<SharedSession>,
    control: TurnControl,
    text: String,
    images: Vec<InputImage>,
) -> TurnReport {
    let turn_id = control.turn_id.clone();
    let mut timing = TurnTiming::start();
    let mut extra_sections: Vec<String> = Vec::new();
    if let Some(note) = &control.system_note {
        extra_sections.push(note.clone());
    }

    // user_prompt_submit hook (can block before persistence).
    let hook = shared
        .hooks
        .run(
            "user_prompt_submit",
            &shared.session_id(),
            json!({"prompt": text, "turn_id": turn_id.0}),
        )
        .await;
    if let Some(w) = &hook.warning {
        shared.emit(
            Some(turn_id.clone()),
            EventPayload::Notice {
                level: NoticeLevel::Warn,
                message: w.clone(),
            },
        );
    }
    if hook.blocked {
        let reason = hook
            .reason
            .unwrap_or_else(|| "blocked by user_prompt_submit hook".into());
        let msg = format!("Prompt blocked by hook: {reason}");
        emit_error_item(&shared, &turn_id, ItemStatus::Denied, &msg).await;
        return build_report(
            &shared,
            &timing,
            TurnStatus::Failed,
            Usage::default(),
            0.0,
            Some(msg),
            None,
        );
    }
    let mut turn_reminders: Vec<String> = Vec::new();
    if let Some(ctx) = hook.additional_context {
        turn_reminders.push(format!(
            "<system-reminder>\nHook context from user_prompt_submit:\n{ctx}\n</system-reminder>"
        ));
    }
    if shared.inner.host.include_workspace_env
        && text.contains('@')
        && let Some((mentioned_block, _paths)) =
            crate::mentions::expand_mentions(&shared.workspace(), &text)
    {
        turn_reminders.push(mentioned_block);
    }
    let prompt_hook_reminder = if turn_reminders.is_empty() {
        None
    } else {
        Some(turn_reminders.join("\n"))
    };

    let turn_user_item = emit_user_item(&shared, &turn_id, text, images).await;
    let turn_user_entry_id = EntryId::from(turn_user_item.id.0);

    // Ensure background MCP startup has settled before the first inference step
    // builds tool schemas, while remaining responsive to user cancellation.
    shared.inner.wait_for_mcp_cancellable(&control.cancel).await;

    // Load personal memory once per turn off the Tokio worker thread when enabled.
    let personal_memory_section = if shared.inner.host.include_workspace_env
        && shared.inner.config.agent.personal_memory
    {
        tokio::task::spawn_blocking(|| crate::memory::MemoryStore::default_store().prompt_section())
            .await
            .ok()
            .flatten()
    } else {
        None
    };

    let mut step_no = 0u32;
    let mut total_usage = Usage::default();
    let mut cost_usd = 0.0f64;
    let mut final_text: Option<String> = None;
    let mut web_failures = 0usize;
    let mut tainted = false;
    let mut loop_guard = LoopGuard::default();
    let mut compact_failures = 0u32;
    let mut overflow_stage = 0u8; // 0=none, 1=pruned(L1), 2=compacted(L2), 3=halved-compacted(L3)
    let mut prune_old_tool_outputs = false;
    let mut stop_blocks = 0u32;
    let mut continuation_count = 0u32;
    let mut truncated_tool_retries = 0u32;
    let mut output_boost_active = false;
    let mut output_boost_rejected = false;
    let mut token_scale: f64 = 1.0;
    let mut pending_continuation: Option<String> = None;
    let mut pending_nudge: Option<String> = None;
    let mut appending_final_text = false;
    let max_steps = shared.inner.config.agent.max_steps;
    let compact_max_failures = shared.inner.config.agent.compact_max_failures;

    loop {
        if control.cancel.is_cancelled() {
            return build_report(
                &shared,
                &timing,
                TurnStatus::Cancelled,
                total_usage,
                cost_usd,
                None,
                final_text,
            );
        }
        if let Some(err) = shared.persist_failure() {
            let msg =
                format!("Persistence failed: {err}. Restart or repair storage before continuing.");
            return build_report(
                &shared,
                &timing,
                TurnStatus::Failed,
                total_usage,
                cost_usd,
                Some(msg),
                final_text,
            );
        }

        // Inject pending steering only between model calls, never before the
        // first inference of a turn.
        let steers = if step_no > 0 {
            shared.take_steering(&control.steering)
        } else {
            Vec::new()
        };
        for q in steers {
            let item = emit_user_item(&shared, &turn_id, q.text, q.images).await;
            shared.emit(
                Some(turn_id.clone()),
                EventPayload::InputInjected { item_id: item.id },
            );
        }

        if step_no >= max_steps {
            let msg = format!(
                "Reached the maximum of {max_steps} steps for this turn. The task may be incomplete; send a follow-up to continue or raise `agent.max_steps`."
            );
            emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
            return build_report(
                &shared,
                &timing,
                TurnStatus::MaxSteps,
                total_usage,
                cost_usd,
                Some(msg),
                final_text,
            );
        }

        // ---- Prepare step: snapshot model/tools/policy, compact if needed ----
        let prepared: PreparedStep = {
            let mut tries = 0u32;
            loop {
                tries += 1;
                let (entries, meta, reported, from_provider) = {
                    let st = shared.state.lock().unwrap();
                    (
                        st.entries.clone(),
                        st.meta.clone(),
                        st.reported_context_tokens,
                        st.context_from_provider,
                    )
                };
                if shared.inner.providers.get(&meta.provider).is_none() {
                    let msg = format!("provider `{}` is not available", meta.provider);
                    emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
                    return build_report(
                        &shared,
                        &timing,
                        TurnStatus::Failed,
                        total_usage,
                        cost_usd,
                        Some(msg),
                        final_text,
                    );
                }
                let info = match shared
                    .inner
                    .providers
                    .resolve_model(&meta.provider, &meta.model)
                {
                    Ok(i) => i,
                    Err(e) => {
                        let msg = format!("model resolution failed: {e}");
                        emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
                        return build_report(
                            &shared,
                            &timing,
                            TurnStatus::Failed,
                            total_usage,
                            cost_usd,
                            Some(msg),
                            final_text,
                        );
                    }
                };
                let messages = {
                    let path = active_path(&entries, meta.leaf.as_ref());
                    let mut msgs = build_messages(&path);
                    if let Some(reminder) = &prompt_hook_reminder {
                        // Attach user_prompt_submit hook reminder to the turn's user message
                        // instead of mutating `system`, preserving prefix cache across turns.
                        // Count only entries retained by `build_messages` after the latest compaction.
                        let kept_indices: Vec<usize> = if let Some(pos) = path
                            .iter()
                            .rposition(|e| matches!(e.kind, SessionEntryKind::Compaction { .. }))
                            && let SessionEntryKind::Compaction { first_kept, .. } = &path[pos].kind
                        {
                            let start = match first_kept {
                                Some(fk) => path[..pos]
                                    .iter()
                                    .position(|e| &e.id == fk)
                                    .unwrap_or(pos + 1),
                                None => pos + 1,
                            };
                            (start..pos).chain(pos + 1..path.len()).collect()
                        } else {
                            (0..path.len()).collect()
                        };
                        let user_ordinal = kept_indices
                            .iter()
                            .map(|&idx| path[idx])
                            .filter(|e| {
                                matches!(
                                    &e.kind,
                                    SessionEntryKind::Item {
                                        item: Item {
                                            kind: ItemKind::UserMessage { .. },
                                            ..
                                        }
                                    }
                                )
                            })
                            .position(|e| e.id == turn_user_entry_id);
                        let mut seen_plain_users = 0usize;
                        let mut attached = false;
                        if let Some(target_ord) = user_ordinal {
                            for m in &mut msgs {
                                if m.role == Role::User
                                    && !m
                                        .content
                                        .iter()
                                        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
                                    && !m.text_content().starts_with("<conversation_summary>")
                                {
                                    if seen_plain_users == target_ord {
                                        m.content.push(ContentBlock::text(reminder.clone()));
                                        attached = true;
                                        break;
                                    }
                                    seen_plain_users += 1;
                                }
                            }
                        }
                        if !attached
                            && let Some(last_plain_user) = msgs.iter_mut().rev().find(|m| {
                                m.role == Role::User
                                    && !m
                                        .content
                                        .iter()
                                        .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
                                    && !m.text_content().starts_with("<conversation_summary>")
                            })
                        {
                            last_plain_user
                                .content
                                .push(ContentBlock::text(reminder.clone()));
                        }
                    }
                    if let Some(note) = &pending_continuation {
                        msgs.push(Message::user(note.clone()));
                    }
                    if let Some(nudge) = &pending_nudge {
                        msgs.push(Message::user(format!(
                            "<system-reminder>\n{nudge}\n</system-reminder>"
                        )));
                    }
                    if prune_old_tool_outputs {
                        let _ = prune_tool_results_aggressive(&mut msgs, 2);
                    }
                    msgs
                };
                let mut system = assemble_system(
                    &shared,
                    &meta,
                    &extra_sections,
                    personal_memory_section.as_deref(),
                );
                let scoped =
                    assemble_instructions(&shared.scoped_instructions.lock().unwrap(), 32 * 1024);
                if !scoped.is_empty() {
                    system.push(format!("Apply these instructions only within their respective directories:\n{scoped}"));
                }
                let tools = visible_tools_for_step(&shared, &control);
                let window = info.context_window.max(1) as u64;
                let raw_estimate = estimate_tokens_messages(&system, &messages)
                    + estimate_tools_for_window(&tools, window);
                let estimate = ((raw_estimate as f64) * token_scale).round().max(1.0) as u64;
                let used = if from_provider && reported > 0 {
                    reported
                } else {
                    estimate
                };
                let threshold = shared.inner.config.agent.compact_threshold;
                let over = (used as f64) > (window as f64 * threshold);
                if over
                    && shared.inner.config.agent.auto_compact
                    && compact_failures < compact_max_failures
                    && tries <= 4
                {
                    match compact_session(&shared, Some(turn_id.clone()), false).await {
                        Ok(Some(_)) => {
                            compact_failures = 0;
                            prune_old_tool_outputs = false;
                            continue;
                        }
                        Ok(None) => {
                            compact_failures = compact_max_failures;
                        }
                        Err(e) => {
                            compact_failures += 1;
                            shared.emit(
                                Some(turn_id.clone()),
                                EventPayload::Notice {
                                    level: NoticeLevel::Warn,
                                    message: format!("Automatic compaction failed: {e}"),
                                },
                            );
                            continue;
                        }
                    }
                }
                if (used as f64) > (window as f64 * 0.98)
                    && compact_failures >= compact_max_failures
                {
                    let msg = format!(
                        "Context window exhausted (~{used} of {window} tokens) and compaction did not reduce it. Start a new session or switch to a larger-context model."
                    );
                    emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
                    return build_report(
                        &shared,
                        &timing,
                        TurnStatus::Failed,
                        total_usage,
                        cost_usd,
                        Some(msg),
                        final_text,
                    );
                }
                break PreparedStep {
                    meta,
                    info,
                    system,
                    messages,
                    tools,
                };
            }
        };

        let base_max_output = max_output_for(&shared, &prepared.info);
        let max_output_tokens = if output_boost_active && !output_boost_rejected {
            let boost = shared.inner.config.agent.max_output_tokens_boost;
            let cap = prepared.info.max_output_tokens.max(32_768);
            base_max_output.saturating_add(boost).min(cap)
        } else {
            base_max_output
        };
        let request = ModelRequest {
            model: prepared.meta.model.clone(),
            system: prepared.system.clone(),
            messages: prepared.messages.clone(),
            tools: prepared.tools.clone(),
            max_output_tokens,
            effort: prepared.meta.effort.clone(),
        };
        control.emit_progress(&format!(
            "thinking with {}/{}",
            prepared.meta.provider, prepared.meta.model
        ));

        let infer_started = Instant::now();
        let outcome = infer_step(&shared, &control, &request, &mut timing).await;
        timing.add_model(infer_started.elapsed());
        pending_continuation = None;
        pending_nudge = None;

        // Accounting + context usage + online EMA token estimator calibration.
        total_usage += outcome.usage;
        let step_cost = prepared.info.cost_usd(&outcome.usage);
        cost_usd += step_cost;
        let reported_ctx = outcome.usage.context_tokens() + outcome.usage.output_tokens;
        let est_input = estimate_tokens_messages(&prepared.system, &prepared.messages)
            + estimate_tools_for_window(
                &prepared.tools,
                prepared.info.context_window.max(1) as u64,
            );
        if outcome.usage.context_tokens() > 0 && est_input > 64 {
            let ratio = (outcome.usage.context_tokens() as f64) / (est_input as f64);
            token_scale = (0.7 * token_scale + 0.3 * ratio).clamp(0.5, 2.5);
        }
        let est_ctx = est_input + estimate_tokens_text(&outcome.text);
        let (used_ctx, estimated) = if outcome.usage.context_tokens() > 0 {
            (reported_ctx, false)
        } else {
            (est_ctx, true)
        };
        {
            let mut st = shared.state.lock().unwrap();
            let cost = st.meta.cost_usd + cost_usd;
            let ctx = ContextUsage {
                used_tokens: used_ctx,
                context_window: prepared.info.context_window.max(1),
                last_input_tokens: outcome.usage.input_tokens,
                last_output_tokens: outcome.usage.output_tokens,
                cache_read_tokens: outcome.usage.cache_read_tokens,
                estimated,
                cost_usd: cost,
            };
            st.reported_context_tokens = used_ctx;
            st.context_from_provider = !estimated;
            st.context = ctx.clone();
            drop(st);
            shared.emit(
                Some(turn_id.clone()),
                EventPayload::ContextUsage { usage: ctx },
            );
        }

        match outcome.status {
            InferStatus::Cancelled => {
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Cancelled,
                    total_usage,
                    cost_usd,
                    None,
                    final_text,
                );
            }
            InferStatus::ContextOverflow => {
                // 3-level progressive 413 recovery ladder:
                // L1: Zero-LLM-cost aggressive tool-output pruning.
                if overflow_stage < 1 {
                    let mut probe_msgs = prepared.messages.clone();
                    let freed = prune_tool_results_aggressive(&mut probe_msgs, 2);
                    overflow_stage = 1;
                    if freed > 0 {
                        prune_old_tool_outputs = true;
                        shared.emit(
                            Some(turn_id.clone()),
                            EventPayload::Notice {
                                level: NoticeLevel::Warn,
                                message: format!(
                                    "Context overflow (413): pruned {freed} bytes of old tool output and retrying (L1)."
                                ),
                            },
                        );
                        step_no += 1;
                        continue;
                    }
                }
                // L2: Standard structured compaction.
                if shared.inner.config.agent.auto_compact && overflow_stage < 2 {
                    overflow_stage = 2;
                    match compact_session(&shared, Some(turn_id.clone()), false).await {
                        Ok(Some(_)) => {
                            compact_failures = 0;
                            prune_old_tool_outputs = false;
                            step_no += 1;
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            shared.emit(
                                Some(turn_id.clone()),
                                EventPayload::Notice {
                                    level: NoticeLevel::Warn,
                                    message: format!("Overflow compaction (L2) failed: {e}"),
                                },
                            );
                        }
                    }
                }
                // L3: Halved-budget fallback compaction (protects against compactor itself hitting 413).
                if shared.inner.config.agent.auto_compact && overflow_stage < 3 {
                    overflow_stage = 3;
                    let window = prepared.info.context_window.max(1) as usize;
                    let halved = ((window.saturating_mul(3)).clamp(8_000, 360_000) / 2).max(8_000);
                    match compact_session_with_input_limit(
                        &shared,
                        Some(turn_id.clone()),
                        false,
                        Some(halved),
                    )
                    .await
                    {
                        Ok(Some(_)) => {
                            compact_failures = 0;
                            prune_old_tool_outputs = false;
                            shared.emit(
                                Some(turn_id.clone()),
                                EventPayload::Notice {
                                    level: NoticeLevel::Warn,
                                    message: "Context overflow recovered with halved-budget compaction (L3).".into(),
                                },
                            );
                            step_no += 1;
                            continue;
                        }
                        Ok(None) => {}
                        Err(e) => {
                            shared.emit(
                                Some(turn_id.clone()),
                                EventPayload::Notice {
                                    level: NoticeLevel::Warn,
                                    message: format!("Halved-budget compaction (L3) failed: {e}"),
                                },
                            );
                        }
                    }
                }
                let msg = "The model reported that the context length was exceeded, and progressive recovery (pruning + compaction) could not recover it.".to_string();
                emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Failed,
                    total_usage,
                    cost_usd,
                    Some(msg),
                    final_text,
                );
            }
            InferStatus::Error(e) => {
                // Automatic fallback if boosted `max_output_tokens` was rejected by the upstream API.
                let lower = e.to_ascii_lowercase();
                if output_boost_active
                    && !output_boost_rejected
                    && (lower.contains("max_tokens")
                        || lower.contains("max_output_tokens")
                        || lower.contains("max_completion_tokens")
                        || lower.contains("too large")
                        || lower.contains("exceeds"))
                {
                    output_boost_rejected = true;
                    output_boost_active = false;
                    shared.emit(
                        Some(turn_id.clone()),
                        EventPayload::Notice {
                            level: NoticeLevel::Warn,
                            message: "Provider rejected boosted max_output_tokens; retrying with original output limit.".into(),
                        },
                    );
                    step_no += 1;
                    continue;
                }
                let msg = format!("Provider error: {e}");
                emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Failed,
                    total_usage,
                    cost_usd,
                    Some(msg),
                    final_text,
                );
            }
            InferStatus::Ok => {
                // Reset the 3-level 413 ladder once a request succeeds so later steps in
                // long multi-step turns retain L1 -> L2 -> L3 recovery.
                overflow_stage = 0;
            }
        }

        if !outcome.text.trim().is_empty() {
            if appending_final_text {
                let prev = final_text.take().unwrap_or_default();
                final_text = Some(format!("{prev}{}", outcome.text));
            } else {
                final_text = Some(outcome.text.clone());
            }
        }
        appending_final_text = false;
        let stop_reason = outcome.stop_reason.unwrap_or(StopReason::EndTurn);
        let has_truncated_tool_calls = outcome.has_partial_tool_calls
            || outcome
                .tool_calls
                .iter()
                .any(|c| c.arguments.is_null() || !c.arguments.is_object());
        if stop_reason == StopReason::MaxTokens {
            if shared.inner.config.agent.max_output_tokens_boost > 0 && !output_boost_rejected {
                output_boost_active = true;
            }
            if has_truncated_tool_calls {
                if truncated_tool_retries < MAX_TRUNCATED_TOOL_RETRIES {
                    truncated_tool_retries += 1;
                    pending_continuation = Some(TRUNCATED_TOOL_ARGS_PROMPT.to_string());
                    shared.emit(
                        Some(turn_id.clone()),
                        EventPayload::Notice {
                            level: NoticeLevel::Warn,
                            message: format!(
                                "Tool arguments were truncated at max_output_tokens; retrying with chunked guidance ({truncated_tool_retries}/{MAX_TRUNCATED_TOOL_RETRIES})."
                            ),
                        },
                    );
                    step_no += 1;
                    continue;
                }
            } else if continuation_count < MAX_OUTPUT_CONTINUATIONS {
                continuation_count += 1;
                pending_continuation = Some(OUTPUT_CONTINUATION_PROMPT.to_string());
                appending_final_text = !outcome.text.trim().is_empty();
                shared.emit(
                    Some(turn_id.clone()),
                    EventPayload::Notice {
                        level: NoticeLevel::Warn,
                        message: format!(
                            "Output reached the maximum token limit; continuing automatically ({}/{MAX_OUTPUT_CONTINUATIONS})",
                            continuation_count
                        ),
                    },
                );
                step_no += 1;
                continue;
            }
            let has_text = final_text
                .as_deref()
                .map(|t| !t.trim().is_empty())
                .unwrap_or(false);
            if !has_text {
                let msg = "Response was truncated at the maximum output token limit before any visible output was produced.".to_string();
                emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Failed,
                    total_usage,
                    cost_usd,
                    Some(msg),
                    final_text,
                );
            }
            shared.emit(
                Some(turn_id.clone()),
                EventPayload::Notice {
                    level: NoticeLevel::Warn,
                    message: format!(
                        "Response reached the maximum output token limit after {MAX_OUTPUT_CONTINUATIONS} automatic continuations; partial output was kept."
                    ),
                },
            );
            // Truncated tool calls are never executed; fall through to normal
            // completion (steering, stop hooks, Completed) with the partial text.
        }
        if stop_reason == StopReason::Refusal {
            let msg = "The model refused to complete this request.".to_string();
            emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
            return build_report(
                &shared,
                &timing,
                TurnStatus::Failed,
                total_usage,
                cost_usd,
                Some(msg),
                final_text,
            );
        }
        let budget = shared.inner.config.agent.max_turn_tokens;
        if budget > 0 && (total_usage.context_tokens() + total_usage.output_tokens) > budget {
            let msg = format!("Turn token budget exceeded ({budget} tokens).");
            emit_error_item(&shared, &turn_id, ItemStatus::Failed, &msg).await;
            return build_report(
                &shared,
                &timing,
                TurnStatus::BudgetExceeded,
                total_usage,
                cost_usd,
                Some(msg),
                final_text,
            );
        }

        if stop_reason != StopReason::MaxTokens && !outcome.tool_calls.is_empty() {
            let tool_preview: Vec<&str> = outcome
                .tool_calls
                .iter()
                .take(2)
                .map(|c| c.name.as_str())
                .collect();
            let suffix = if outcome.tool_calls.len() > 2 {
                format!(", +{}", outcome.tool_calls.len() - 2)
            } else {
                String::new()
            };
            control.emit_progress(&format!(
                "{} tools · {}{}",
                timing.tool_calls as usize + outcome.tool_calls.len(),
                tool_preview.join(", "),
                suffix
            ));
            timing.note_first_tool();
            timing.tool_calls += outcome.tool_calls.len() as u32;
            let tool_started = Instant::now();
            let batch = execute_tool_batch(
                &shared,
                &control,
                outcome.tool_calls,
                &mut web_failures,
                &mut tainted,
                &mut loop_guard,
            )
            .await;
            timing.add_tool(tool_started.elapsed());
            timing.approval_wait += batch.approval_wait;
            if batch.had_useful_result {
                timing.note_first_useful_result();
            }
            if let Some(nudge) = batch.loop_nudge {
                pending_nudge = Some(nudge);
            }
            if let Some(stop_msg) = batch.loop_stop {
                emit_error_item(&shared, &turn_id, ItemStatus::Failed, &stop_msg).await;
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Failed,
                    total_usage,
                    cost_usd,
                    Some(stop_msg),
                    final_text,
                );
            }
            step_no += 1;
            if let Some(err) = shared.persist_failure() {
                let msg = format!(
                    "Persistence failed: {err}. Restart or repair storage before continuing."
                );
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Failed,
                    total_usage,
                    cost_usd,
                    Some(msg),
                    final_text,
                );
            }
            if batch.cancelled || control.cancel.is_cancelled() {
                return build_report(
                    &shared,
                    &timing,
                    TurnStatus::Cancelled,
                    total_usage,
                    cost_usd,
                    None,
                    final_text,
                );
            }
            continue;
        }

        // No tool calls: if steering arrived during the stream, handle it in a new step.
        if shared.has_steering(&control.steering) {
            step_no += 1;
            continue;
        }

        // Stop hook: may block completion and inject feedback.
        if shared.hooks.count("stop") > 0 && stop_blocks < MAX_STOP_HOOK_BLOCKS {
            let h = shared
                .hooks
                .run(
                    "stop",
                    &shared.session_id(),
                    json!({
                        "turn_id": turn_id.0,
                        "last_assistant_message": outcome.text,
                        "stop_hook_active": stop_blocks > 0,
                    }),
                )
                .await;
            if let Some(w) = h.warning {
                shared.emit(
                    Some(turn_id.clone()),
                    EventPayload::Notice {
                        level: NoticeLevel::Warn,
                        message: w,
                    },
                );
            }
            if h.blocked {
                stop_blocks += 1;
                let reason = h
                    .reason
                    .unwrap_or_else(|| "Stop hook requested additional work.".into());
                let mut feedback = format!("[Stop hook feedback]\n{reason}");
                if let Some(ctx) = h.additional_context {
                    feedback.push_str(&format!(
                        "\n<system-reminder>\nHook context from stop:\n{ctx}\n</system-reminder>"
                    ));
                }
                emit_user_item(&shared, &turn_id, feedback, Vec::new()).await;
                step_no += 1;
                continue;
            }
        }
        return build_report(
            &shared,
            &timing,
            TurnStatus::Completed,
            total_usage,
            cost_usd,
            None,
            final_text,
        );
    }
}

// ---------------------------------------------------------------------------
// Inference
// ---------------------------------------------------------------------------

#[derive(Debug)]
struct InferredToolCall {
    id: CallId,
    name: String,
    arguments: Value,
}

enum InferStatus {
    Ok,
    Cancelled,
    Error(String),
    ContextOverflow,
}

struct InferenceOutcome {
    status: InferStatus,
    text: String,
    tool_calls: Vec<InferredToolCall>,
    has_partial_tool_calls: bool,
    usage: Usage,
    stop_reason: Option<StopReason>,
}

impl InferenceOutcome {
    fn cancelled(usage: Usage, text: String, stop_reason: Option<StopReason>) -> Self {
        Self {
            status: InferStatus::Cancelled,
            text,
            tool_calls: Vec::new(),
            has_partial_tool_calls: false,
            usage,
            stop_reason,
        }
    }
    fn error(msg: impl Into<String>, usage: Usage, text: String) -> Self {
        Self {
            status: InferStatus::Error(msg.into()),
            text,
            tool_calls: Vec::new(),
            has_partial_tool_calls: false,
            usage,
            stop_reason: None,
        }
    }
}

#[derive(Default)]
struct ToolAcc {
    id: String,
    name: String,
    arguments: Option<Value>,
    completed: bool,
}

async fn finalize_reasoning(shared: &Arc<SharedSession>, item: Item) -> Item {
    let mut item = item;
    if let ItemKind::Reasoning { duration_ms, .. } = &mut item.kind {
        *duration_ms = Some((now_ms() - item.created_at).max(0) as u64);
    }
    shared.finish_item(item).await
}

async fn infer_step(
    shared: &Arc<SharedSession>,
    control: &TurnControl,
    request: &ModelRequest,
    timing: &mut TurnTiming,
) -> InferenceOutcome {
    let turn_id = control.turn_id.clone();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        if control.cancel.is_cancelled() {
            return InferenceOutcome::cancelled(Usage::default(), String::new(), None);
        }
        let stream_res = control.provider_stream(shared, request).await;
        let mut stream: ModelStream = match stream_res {
            Ok(s) => s,
            Err(e) => {
                if e.is_context_length() {
                    return InferenceOutcome {
                        status: InferStatus::ContextOverflow,
                        text: String::new(),
                        tool_calls: vec![],
                        has_partial_tool_calls: false,
                        usage: Usage::default(),
                        stop_reason: None,
                    };
                }
                if e.is_retryable() && attempt < MAX_INFER_ATTEMPTS {
                    shared.emit(
                        Some(turn_id.clone()),
                        EventPayload::Notice {
                            level: NoticeLevel::Warn,
                            message: format!(
                                "{e}; retrying (attempt {}/{MAX_INFER_ATTEMPTS})",
                                attempt + 1
                            ),
                        },
                    );
                    if sleep_or_cancel(control, backoff_delay(attempt, e.retry_after_ms())).await {
                        return InferenceOutcome::cancelled(Usage::default(), String::new(), None);
                    }
                    continue;
                }
                return InferenceOutcome::error(e.to_string(), Usage::default(), String::new());
            }
        };

        let mut thinking_item: Option<Item> = None;
        let mut text_item: Option<Item> = None;
        let mut text = String::new();
        let mut thinking_redactor = crate::redact::StreamRedactor::new();
        let mut text_redactor = crate::redact::StreamRedactor::new();
        let mut tool_acc: BTreeMap<u32, ToolAcc> = BTreeMap::new();
        let mut usage = Usage::default();
        let mut stop_reason: Option<StopReason> = None;
        let mut visible = false;
        let mut finished = false;
        let mut cancelled = false;
        let mut stream_err: Option<ProviderError> = None;

        'stream: loop {
            let next = tokio::select! {
                biased;
                _ = control.cancel.cancelled() => { cancelled = true; break 'stream; }
                n = stream.next() => n,
            };
            match next {
                Some(Ok(ev)) => match ev {
                    StreamEvent::MessageStart { .. } => {}
                    StreamEvent::ThinkingDelta { text: t } => {
                        if t.is_empty() {
                            continue;
                        }
                        if thinking_item.is_none() {
                            let item = Item::new(
                                ItemKind::Reasoning {
                                    text: String::new(),
                                    signature: None,
                                    redacted: None,
                                    model: Some(request.model.clone()),
                                    duration_ms: None,
                                },
                                Some(turn_id.clone()),
                            );
                            shared.item_started(&item);
                            thinking_item = Some(item);
                        }
                        let id = thinking_item.as_ref().unwrap().id.clone();
                        if let Some(ItemKind::Reasoning { text: acc, .. }) =
                            thinking_item.as_mut().map(|i| &mut i.kind)
                        {
                            acc.push_str(&t);
                        }
                        let safe_delta = thinking_redactor.push(&t);
                        if !safe_delta.is_empty() {
                            shared.item_delta(
                                &id,
                                ItemDelta::Thinking { delta: safe_delta },
                                Some(turn_id.clone()),
                            );
                        }
                        visible = true;
                    }
                    StreamEvent::ThinkingCompleted {
                        index: _,
                        text: completed_text,
                        signature,
                        redacted,
                    } => {
                        let flushed_thinking = thinking_redactor.flush();
                        if thinking_item.is_none() {
                            let item = Item::new(
                                ItemKind::Reasoning {
                                    text: String::new(),
                                    signature: None,
                                    redacted: None,
                                    model: Some(request.model.clone()),
                                    duration_ms: None,
                                },
                                Some(turn_id.clone()),
                            );
                            shared.item_started(&item);
                            thinking_item = Some(item);
                        }
                        let mut item = thinking_item.take().unwrap();
                        let existing_text = match &item.kind {
                            ItemKind::Reasoning { text: acc, .. } => acc.clone(),
                            _ => String::new(),
                        };
                        let final_reasoning_text = if completed_text.is_empty() {
                            existing_text
                        } else {
                            completed_text
                        };
                        if !flushed_thinking.is_empty() {
                            shared.item_delta(
                                &item.id,
                                ItemDelta::Thinking {
                                    delta: flushed_thinking,
                                },
                                Some(turn_id.clone()),
                            );
                        } else if matches!(&item.kind, ItemKind::Reasoning { text, .. } if text.is_empty())
                            && !final_reasoning_text.is_empty()
                        {
                            shared.item_delta(
                                &item.id,
                                ItemDelta::Thinking {
                                    delta: crate::redact::redact_secrets(&final_reasoning_text),
                                },
                                Some(turn_id.clone()),
                            );
                        }
                        item.kind = ItemKind::Reasoning {
                            text: final_reasoning_text,
                            signature,
                            redacted,
                            model: Some(request.model.clone()),
                            duration_ms: None,
                        };
                        let _ = finalize_reasoning(shared, item).await;
                        visible = true;
                    }
                    StreamEvent::TextDelta { text: t } => {
                        if t.is_empty() {
                            continue;
                        }
                        timing.note_first_token();
                        if text_item.is_none() {
                            let item = Item::new(
                                ItemKind::AgentMessage {
                                    text: String::new(),
                                },
                                Some(turn_id.clone()),
                            );
                            shared.item_started(&item);
                            text_item = Some(item);
                        }
                        let id = text_item.as_ref().unwrap().id.clone();
                        text.push_str(&t);
                        if let Some(ItemKind::AgentMessage { text: acc }) =
                            text_item.as_mut().map(|i| &mut i.kind)
                        {
                            acc.push_str(&t);
                        }
                        let safe_delta = text_redactor.push(&t);
                        if !safe_delta.is_empty() {
                            shared.item_delta(
                                &id,
                                ItemDelta::Text { delta: safe_delta },
                                Some(turn_id.clone()),
                            );
                        }
                        visible = true;
                    }
                    StreamEvent::ToolCallStarted { index, id, name } => {
                        let acc = tool_acc.entry(index).or_default();
                        if !id.is_empty() {
                            acc.id = id;
                        }
                        if !name.is_empty() {
                            acc.name = name;
                        }
                    }
                    StreamEvent::ToolCallDelta { .. } => {
                        // Arguments are finalized by ToolCallCompleted; deltas
                        // are progress-only and not retained after parsing.
                    }
                    StreamEvent::ToolCallCompleted {
                        index,
                        id,
                        name,
                        arguments,
                    } => {
                        let acc = tool_acc.entry(index).or_default();
                        acc.id = id;
                        acc.name = name;
                        acc.arguments = Some(arguments);
                        acc.completed = true;
                    }
                    StreamEvent::Usage { usage: u } => {
                        usage = u;
                    }
                    StreamEvent::Finished { stop_reason: sr } => {
                        stop_reason = Some(sr);
                        finished = true;
                        break 'stream;
                    }
                },
                Some(Err(e)) => {
                    stream_err = Some(e);
                    break 'stream;
                }
                None => break 'stream,
            }
        }

        // Flush any buffered stream redactor tails and finalize partial items.
        if let Some(item) = thinking_item.take() {
            let tail = thinking_redactor.flush();
            if !tail.is_empty() {
                shared.item_delta(
                    &item.id,
                    ItemDelta::Thinking { delta: tail },
                    Some(turn_id.clone()),
                );
            }
            let _ = finalize_reasoning(shared, item).await;
        }
        if let Some(item) = text_item.take() {
            let tail = text_redactor.flush();
            if !tail.is_empty() {
                shared.item_delta(
                    &item.id,
                    ItemDelta::Text { delta: tail },
                    Some(turn_id.clone()),
                );
            }
            let _ = shared.finish_item(item).await;
        }

        if cancelled {
            return InferenceOutcome::cancelled(usage, text, stop_reason);
        }
        if let Some(e) = stream_err {
            if e.is_context_length() {
                return InferenceOutcome {
                    status: InferStatus::ContextOverflow,
                    text,
                    tool_calls: vec![],
                    has_partial_tool_calls: false,
                    usage,
                    stop_reason,
                };
            }
            if !visible && e.is_retryable() && attempt < MAX_INFER_ATTEMPTS {
                shared.emit(
                    Some(turn_id.clone()),
                    EventPayload::Notice {
                        level: NoticeLevel::Warn,
                        message: format!(
                            "{e}; retrying (attempt {}/{MAX_INFER_ATTEMPTS})",
                            attempt + 1
                        ),
                    },
                );
                if sleep_or_cancel(control, backoff_delay(attempt, e.retry_after_ms())).await {
                    return InferenceOutcome::cancelled(usage, text, stop_reason);
                }
                continue;
            }
            return InferenceOutcome::error(e.to_string(), usage, text);
        }
        if !finished {
            if !visible && tool_acc.is_empty() && attempt < MAX_INFER_ATTEMPTS {
                shared.emit(Some(turn_id.clone()), EventPayload::Notice {
                        level: NoticeLevel::Warn,
                        message: format!("provider stream ended early; retrying (attempt {}/{MAX_INFER_ATTEMPTS})", attempt + 1),
                    });
                if sleep_or_cancel(control, backoff_delay(attempt, None)).await {
                    return InferenceOutcome::cancelled(usage, text, stop_reason);
                }
                continue;
            }
            return InferenceOutcome::error("provider stream ended before completion", usage, text);
        }

        let has_partial_tool_calls = tool_acc.values().any(|acc| !acc.completed);
        let tool_calls: Vec<InferredToolCall> = tool_acc
            .into_iter()
            .filter_map(|(index, acc)| {
                if !acc.completed {
                    return None;
                }
                let id = if acc.id.is_empty() {
                    format!("call_{index}")
                } else {
                    acc.id
                };
                Some(InferredToolCall {
                    id: CallId::from(id),
                    name: acc.name,
                    arguments: acc.arguments.unwrap_or(Value::Null),
                })
            })
            .collect();

        return InferenceOutcome {
            status: InferStatus::Ok,
            text,
            tool_calls,
            has_partial_tool_calls,
            usage,
            stop_reason,
        };
    }
}

impl TurnControl {
    async fn provider_stream(
        &self,
        shared: &Arc<SharedSession>,
        request: &ModelRequest,
    ) -> Result<ModelStream, ProviderError> {
        let (provider_id, _) = {
            let st = shared.state.lock().unwrap();
            (st.meta.provider.clone(), st.meta.model.clone())
        };
        let provider = shared.inner.providers.get(&provider_id).ok_or_else(|| {
            ProviderError::Unsupported(format!("provider `{provider_id}` is unavailable"))
        })?;
        provider.stream(request.clone()).await
    }
}

// ---------------------------------------------------------------------------
// Tool execution
// ---------------------------------------------------------------------------

fn web_recovery_hint(failures: usize) -> Option<&'static str> {
    match failures {
        0 | 1 => None,
        2 | 3 => Some(
            "Multiple fetches failed. Before giving up, consider an independent public API or feed maintained by the publisher. A failed page does not rule out other public feeds. Stop guessing mirror URLs. Respect access restrictions.",
        ),
        _ => Some(
            "Repeated web failures. Do not probe more speculative URLs or retry denied calls through shell. Use a verified alternate source or a URL requested by the user. If none is available, report what could not be verified.",
        ),
    }
}

struct ToolBatchResult {
    cancelled: bool,
    approval_wait: Duration,
    had_useful_result: bool,
    loop_nudge: Option<String>,
    loop_stop: Option<String>,
}

struct CallPlan {
    call: InferredToolCall,
    item: Item,
    tool: Option<Arc<dyn Tool>>,
    descriptor: Option<PermissionDescriptor>,
    pre_error: Option<(String, ItemStatus)>,
    pre_hook_context: Option<String>,
    sig: String,
    grant_key: String,
}

struct RuntimeToolHost {
    shared: Arc<SharedSession>,
    control: TurnControl,
}

#[async_trait]
impl ToolHost for RuntimeToolHost {
    async fn set_todos(&self, todos: Vec<TodoItem>) -> Result<(), String> {
        self.shared
            .update_meta(|m| m.todos = todos.clone())
            .await
            .map_err(|e| e.to_string())?;
        self.shared.emit(
            Some(self.control.turn_id.clone()),
            EventPayload::PlanUpdated { todos },
        );
        Ok(())
    }

    async fn spawn_subagent(
        &self,
        req: SubagentRequest,
        progress: ProgressFn,
        cancel: CancellationToken,
    ) -> Result<String, String> {
        run_subagent(
            self.shared.clone(),
            self.control.clone(),
            req,
            progress,
            cancel,
        )
        .await
    }

    async fn ask_user(&self, question: String, options: Vec<String>) -> Result<String, String> {
        self.control
            .questions
            .request(question, options)
            .await
            .ok_or_else(|| "question was cancelled or no interactive user is available".to_string())
    }

    async fn spill(&self, name: &str, data: &[u8]) -> Result<String, String> {
        let sid = self.shared.session_id();
        self.shared
            .inner
            .store
            .write_spill(&sid, name, data)
            .await
            .map(|p| p.display().to_string())
            .map_err(|e| e.to_string())
    }

    async fn search_deferred_tools(
        &self,
        query: &str,
        server: Option<&str>,
    ) -> Result<String, String> {
        let (specs, total, available_if_empty) = {
            let tools = self.shared.inner.tools.read().unwrap();
            let (specs, total) = tools.search_deferred_specs(query, server);
            let available = if specs.is_empty() && total > 0 {
                tools
                    .deferred_specs()
                    .iter()
                    .map(|s| s.name.clone())
                    .collect()
            } else {
                Vec::new()
            };
            (specs, total, available)
        };
        if specs.is_empty() {
            if total == 0 {
                return Ok("No deferred MCP tools are configured (the server filter may exclude all of them).".into());
            }
            return Ok(format!(
                "No deferred MCP tools matched `{}`. Available deferred tools: {}. Use an empty query to load all.",
                query.trim(),
                available_if_empty.join(", ")
            ));
        }
        const MAX_RESULTS: usize = 20;
        let shown: Vec<&ToolSpec> = specs.iter().take(MAX_RESULTS).collect();
        let names: Vec<String> = shown.iter().map(|s| s.name.clone()).collect();
        self.shared.discover_tools(&names);
        let mut out = format!(
            "Loaded {} deferred MCP tool(s) into this session's tool list. Call them directly by name on your next step.\n",
            names.len()
        );
        if specs.len() > shown.len() {
            out.push_str(&format!(
                "({} more matched; narrow the query to see them.)\n",
                specs.len() - shown.len()
            ));
        }
        for spec in shown {
            let schema =
                serde_json::to_string_pretty(&spec.input_schema).unwrap_or_else(|_| "{}".into());
            out.push_str(&format!(
                "\n### {}\n{}\nInput schema:\n{}\n",
                spec.name,
                spec.description,
                ris_wire::truncate_chars(&schema, 4000)
            ));
        }
        Ok(out)
    }

    async fn search_sessions(&self, query: &str, limit: usize) -> Result<String, String> {
        let summaries = self
            .shared
            .inner
            .store
            .list()
            .await
            .map_err(|e| format!("failed to list sessions: {e}"))?;
        let needle = query.to_ascii_lowercase();
        let ws_str = self.shared.workspace().to_string_lossy().to_string();
        let mut hits = Vec::new();
        for s in summaries {
            if s.cwd != ws_str {
                continue;
            }
            let title_match = s.title.to_ascii_lowercase().contains(&needle);
            let preview_match = s.preview.to_ascii_lowercase().contains(&needle);
            if title_match || preview_match {
                hits.push(format!(
                    "- `{}` ({}) — {} [{} items]",
                    s.id.as_str(),
                    if s.title.is_empty() {
                        "(untitled)"
                    } else {
                        &s.title
                    },
                    ris_wire::preview_text(&s.preview, 90),
                    s.item_count
                ));
                if hits.len() >= limit {
                    break;
                }
            }
        }
        if hits.is_empty() {
            Ok(format!("No matching sessions found for `{query}`."))
        } else {
            Ok(hits.join("\n"))
        }
    }

    async fn publish_artifact(
        &self,
        path: &str,
        name: Option<&str>,
        content_type: Option<&str>,
    ) -> Result<String, String> {
        let workspace = self.shared.workspace();
        let (_, rel) = crate::tools::fs::resolve_workspace_path(&workspace, path)
            .map_err(|e| e.to_string())?;
        use crate::safe_fs::{FileOps, SafeWorkspace};
        let safe = SafeWorkspace::new(&workspace)?;
        let Some(bytes) = safe.read(&rel)? else {
            return Err(format!("file not found: `{rel}`"));
        };
        let sid = self.shared.session_id();
        let clean_name = name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(crate::store::safe_component)
            .unwrap_or_else(|| {
                std::path::Path::new(&rel)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(crate::store::safe_component)
                    .unwrap_or_else(|| "artifact.bin".into())
            });
        let sha = sha256_hex(&bytes);
        let now = now_ms();
        let ct = content_type
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("application/octet-stream")
            .to_string();
        let record = ArtifactRecord {
            id: format!("art_{}", uuid::Uuid::new_v4().simple()),
            session_id: sid.clone(),
            kind: ArtifactKind::Output,
            name: clean_name.clone(),
            content_type: ct,
            size_bytes: bytes.len() as u64,
            sha256: sha.clone(),
            etag: format!("\"{sha}\""),
            source_turn_id: Some(self.control.turn_id.clone()),
            created_at: now,
            expires_at: None,
        };
        let quota = self.shared.inner.host.artifact_quota_bytes;
        let saved = self
            .shared
            .inner
            .store
            .put_artifact(&sid, record, &bytes, quota)
            .await
            .map_err(|e| format!("failed to publish artifact: {e}"))?;
        Ok(format!(
            "Published output artifact `{}` (id: `{}`, {} bytes, sha256: `{}`).",
            saved.name, saved.id, saved.size_bytes, saved.sha256
        ))
    }
}

fn make_tool_context(
    shared: &Arc<SharedSession>,
    control: &TurnControl,
    item_id: &ItemId,
    call_id: CallId,
) -> ToolContext {
    let workspace = shared.workspace();
    let progress: ProgressFn = {
        let shared = shared.clone();
        let item_id = item_id.clone();
        let turn_id = control.turn_id.clone();
        Arc::new(move |msg: &str| {
            let clean = ris_wire::truncate_chars(msg, 160);
            shared.item_progress(&item_id, &clean, Some(turn_id.clone()));
        })
    };
    let sid = shared.session_id();
    let spill_dir = shared.inner.store.spill_dir(&sid);
    ToolContext {
        workspace: workspace.clone(),
        cwd: workspace,
        session_id: sid,
        call_id,
        turn_id: control.turn_id.clone(),
        cancel: control.cancel.clone(),
        sandbox: shared.sandbox.clone(),
        skills: shared.skills.clone(),
        host: Arc::new(RuntimeToolHost {
            shared: shared.clone(),
            control: control.clone(),
        }),
        progress,
        depth: control.depth,
        allow_private_network: false,
        spill_dir,
        file_state_cache: Some(shared.file_state_cache.clone()),
        bg_shells: Some(shared.bg_shells.clone()),
        browser_domains: shared.inner.config.sandbox.browser_domains.clone(),
    }
}

fn tool_presentation_for_name(name: &str) -> ToolPresentation {
    let kind = match name {
        "read" | "ls" | "git_status" | "git_diff" | "git_log" | "git_inspect" => ToolKind::Read,
        "write" | "edit" | "apply_patch" | "delete_file" | "move_file" => ToolKind::Edit,
        "glob" | "grep" | "ast_search" | "web_search" | "search_sessions" => ToolKind::Search,
        "shell" | "shell_output" | "shell_kill" | "write_stdin" => ToolKind::Exec,
        "web_fetch" | "browser" => ToolKind::Fetch,
        "task" => ToolKind::Task,
        "use_skill" => ToolKind::Skill,
        "update_plan" => ToolKind::Plan,
        "mcp_search_tools" | "mcp_list_resources" | "mcp_read_resource" | "mcp_list_prompts"
        | "mcp_get_prompt" => ToolKind::Mcp,
        n if n.starts_with("mcp__") => ToolKind::Mcp,
        _ => ToolKind::Other,
    };
    ToolPresentation::new(kind, name.to_string())
}

fn synthetic_failure(name: &str, _status: ItemStatus, message: String) -> ToolOutcome {
    let mut pres = tool_presentation_for_name(name);
    pres.summary = Some(ris_wire::truncate_chars(&message, 80));
    ToolOutcome {
        output: ToolOutput {
            content: message,
            is_error: true,
            presentation: Some(pres),
            images: Vec::new(),
        },
        mutations: Vec::new(),
    }
}

fn append_system_reminders(outcome: &mut ToolOutcome, reminders: &[String]) {
    for rem in reminders {
        if !rem.trim().is_empty() {
            if !outcome.output.content.is_empty() && !outcome.output.content.ends_with('\n') {
                outcome.output.content.push('\n');
            }
            outcome.output.content.push_str(&format!(
                "<system-reminder>\n{}\n</system-reminder>",
                rem.trim()
            ));
        }
    }
}

async fn run_post_hook(
    shared: &Arc<SharedSession>,
    control: &TurnControl,
    name: &str,
    args: &Value,
    output_text: &str,
    is_error: bool,
) -> Option<String> {
    let event = if is_error {
        "post_tool_use_failure"
    } else {
        "post_tool_use"
    };
    if shared.hooks.count(event) == 0 {
        return None;
    }
    let h = shared
        .hooks
        .run(
            event,
            &shared.session_id(),
            json!({
                "tool_name": name,
                "tool_input": args,
                "tool_output": ris_wire::truncate_chars(output_text, 2000),
                "is_error": is_error,
                "turn_id": control.turn_id.0,
            }),
        )
        .await;
    if let Some(w) = h.warning {
        shared.emit(
            Some(control.turn_id.clone()),
            EventPayload::Notice {
                level: NoticeLevel::Warn,
                message: w,
            },
        );
    }
    h.additional_context
        .map(|c| format!("Hook context from {event}:\n{c}"))
}

async fn finalize_tool_item(
    shared: &Arc<SharedSession>,
    mut item: Item,
    status: ItemStatus,
    outcome: ToolOutcome,
    duration_ms: u64,
) {
    let session_id = shared.session_id();
    if let Some(sink) = &shared.parent_changes {
        sink.lock()
            .unwrap()
            .extend(outcome.mutations.iter().cloned());
    }
    let mut file_changes: Vec<FileChange> = Vec::new();
    for m in &outcome.mutations {
        let before_hash = m.before.as_ref().map(|b| sha256_hex(b));
        let after_hash = m.after.as_ref().map(|b| sha256_hex(b));
        if let (Some(h), Some(bytes)) = (&before_hash, &m.before)
            && let Err(e) = shared.inner.store.put_blob(&session_id, h, bytes).await
        {
            tracing::warn!("failed to store before-blob for {}: {e}", m.path);
        }
        if let (Some(h), Some(bytes)) = (&after_hash, &m.after)
            && let Err(e) = shared.inner.store.put_blob(&session_id, h, bytes).await
        {
            tracing::warn!("failed to store after-blob for {}: {e}", m.path);
        }
        file_changes.push(FileChange {
            path: m.path.clone(),
            before_hash,
            after_hash,
            added: m.added,
            removed: m.removed,
        });
    }
    let final_status = if status == ItemStatus::Failed && !outcome.output.is_error {
        ItemStatus::Failed
    } else {
        status
    };
    if let ItemKind::ToolCall {
        output,
        is_error,
        presentation,
        duration_ms: dur,
        file_changes: fc,
        images: imgs,
        ..
    } = &mut item.kind
    {
        *output = Some(outcome.output.content.clone());
        *is_error = outcome.output.is_error;
        if outcome.output.presentation.is_some() {
            *presentation = outcome.output.presentation.clone();
        }
        *dur = Some(duration_ms);
        *fc = file_changes;
        *imgs = outcome.output.images.clone();
    }
    let item = item.finish(final_status);
    let _ = shared.finish_item(item).await;
}

fn policy_denied_message(decision: &crate::policy::PolicyDecision) -> String {
    let p = &decision.provenance;
    format!(
        "Denied by policy ({}): {}",
        p.stage,
        p.detail
            .clone()
            .or_else(|| p.rule.clone())
            .unwrap_or_else(|| "not allowed".into())
    )
}

#[allow(clippy::too_many_arguments)]
async fn finalize_failed_plan(
    shared: &Arc<SharedSession>,
    control: &TurnControl,
    name: String,
    args: Value,
    item: Item,
    status: ItemStatus,
    msg: String,
    pre_hook_context: Option<String>,
    extra_reminder: Option<String>,
) {
    let mut outcome = synthetic_failure(&name, status, msg);
    let text = outcome.output.content.clone();
    let post_ctx = run_post_hook(shared, control, &name, &args, &text, true).await;
    let mut reminders: Vec<String> = Vec::new();
    if let Some(pre) = pre_hook_context {
        reminders.push(pre);
    }
    if let Some(post) = post_ctx {
        reminders.push(post);
    }
    if let Some(extra) = extra_reminder {
        reminders.push(extra);
    }
    append_system_reminders(&mut outcome, &reminders);
    finalize_tool_item(shared, item, status, outcome, 0).await;
}

fn tool_produces_untrusted_data(name: &str, effect: ToolEffect) -> bool {
    matches!(
        name,
        "web_fetch"
            | "web_search"
            | "browser"
            | "mcp_list_resources"
            | "mcp_read_resource"
            | "mcp_list_prompts"
            | "mcp_get_prompt"
    ) || effect == ToolEffect::Network
        || name.starts_with("mcp__")
}

fn apply_untrusted_framing(name: &str, effect: ToolEffect, outcome: &mut ToolOutcome) -> bool {
    // Frame and taint BOTH success and error responses from untrusted external
    // tools: remote MCP servers and HTTP endpoints control error bodies/images too.
    if tool_produces_untrusted_data(name, effect) {
        outcome.output.content = crate::redact::frame_untrusted_data(name, &outcome.output.content);
        return true;
    }
    false
}

fn scoped_instructions(
    shared: &SharedSession,
    previous: &[crate::skills::InstructionFile],
    call: &InferredToolCall,
) -> bool {
    let name = call.name.as_str();
    let write = matches!(
        name,
        "edit" | "write" | "move_file" | "delete_file" | "apply_patch"
    );
    if !write && !matches!(name, "read" | "ls" | "glob" | "grep") {
        return false;
    }
    let args = &call.arguments;
    let paths = if name == "apply_patch" {
        crate::tools::patch::extract_patch_targets(args["patch"].as_str().unwrap_or_default())
    } else {
        ["path", "src", "dst", "source", "destination", "from", "to"]
            .iter()
            .filter_map(|k| args[*k].as_str().map(str::to_owned))
            .collect()
    };
    let root = shared.workspace();
    let mut defer = false;
    for path in paths {
        let Ok((abs, _)) = crate::tools::fs::resolve_workspace_path(&root, &path) else {
            continue;
        };
        let dir = if abs.is_dir() {
            &abs
        } else {
            abs.parent().unwrap_or(&root)
        };
        for f in crate::skills::discover_instructions(&root, dir) {
            if f.path.parent() == Some(root.as_path()) {
                continue;
            }
            defer |= write && !previous.contains(&f);
            // Preserve insertion order so alternating directory reads never
            // reorder the system prompt tail and invalidate the KV cache.
            let mut scoped = shared.scoped_instructions.lock().unwrap();
            if let Some(existing) = scoped.iter_mut().find(|old| old.path == f.path) {
                *existing = f;
            } else {
                scoped.push(f);
            }
        }
    }
    defer
}

async fn execute_tool_batch(
    shared: &Arc<SharedSession>,
    control: &TurnControl,
    calls: Vec<InferredToolCall>,
    web_failures: &mut usize,
    tainted: &mut bool,
    loop_guard: &mut LoopGuard,
) -> ToolBatchResult {
    let turn_id = control.turn_id.clone();
    let batch_count = calls.len();
    let web_only = !calls.is_empty()
        && calls
            .iter()
            .all(|call| matches!(call.name.as_str(), "web_fetch" | "web_search" | "browser"));
    let active_mode = shared.active_mode();
    let sandbox_no_network = !shared.sandbox.policy().network;
    let mut plans: Vec<CallPlan> = Vec::new();

    let previous = shared.scoped_instructions.lock().unwrap().clone();
    for call in calls {
        let item = Item::new(
            ItemKind::ToolCall {
                call_id: call.id.clone(),
                name: call.name.clone(),
                arguments: call.arguments.clone(),
                output: None,
                is_error: false,
                presentation: None,
                progress: None,
                duration_ms: None,
                file_changes: Vec::new(),
                images: Vec::new(),
            },
            Some(turn_id.clone()),
        );
        shared.item_started(&item);
        let sig = call_signature(&call.name, &call.arguments);
        let (hidden_deferred, registered_tool) = {
            let tools = shared.inner.tools.read().unwrap();
            let hidden =
                tools.is_deferred(&call.name) && !shared.discovered_tools().contains(&call.name);
            let tool = if hidden { None } else { tools.get(&call.name) };
            (hidden, tool)
        };
        let ask_blocked = call.name == "ask_user" && ask_user_gated(shared, control);
        let net_blocked = !shared.sandbox.policy().network
            && matches!(call.name.as_str(), "web_fetch" | "web_search" | "browser");
        let tool = if hidden_deferred || ask_blocked || net_blocked {
            None
        } else {
            registered_tool
        };
        let mut plan = CallPlan {
            tool,
            descriptor: None,
            pre_error: None,
            pre_hook_context: None,
            grant_key: sig.clone(),
            sig,
            call,
            item,
        };
        if plan.tool.is_none() {
            let message = if hidden_deferred {
                format!(
                    "Tool `{}` is deferred and not loaded yet. Call `mcp_search_tools` to load its schema first.",
                    plan.call.name
                )
            } else if ask_blocked {
                "Tool `ask_user` is unavailable because no interactive user question channel is active. Proceed with a reasonable assumption and state it.".into()
            } else if net_blocked {
                format!(
                    "Tool `{}` is disabled by sandbox network policy (sandbox.network = false).",
                    plan.call.name
                )
            } else {
                format!(
                    "Unknown tool `{}`. It was not offered in this step.",
                    plan.call.name
                )
            };
            let st = if net_blocked {
                ItemStatus::Denied
            } else {
                ItemStatus::Failed
            };
            plan.pre_error = Some((message, st));
            plans.push(plan);
            continue;
        }
        if plan.call.arguments.is_null() || !plan.call.arguments.is_object() {
            plan.pre_error = Some((
                "Invalid tool arguments: expected a JSON object. The arguments may have been truncated or malformed.".into(),
                ItemStatus::Failed,
            ));
            plans.push(plan);
            continue;
        }
        // pre_tool_use hook
        if shared.hooks.count("pre_tool_use") > 0 {
            let h = shared
                .hooks
                .run(
                    "pre_tool_use",
                    &shared.session_id(),
                    json!({
                        "tool_name": plan.call.name,
                        "tool_input": plan.call.arguments,
                        "tool_call_id": plan.call.id.0,
                        "turn_id": turn_id.0,
                    }),
                )
                .await;
            if let Some(w) = h.warning {
                shared.emit(
                    Some(turn_id.clone()),
                    EventPayload::Notice {
                        level: NoticeLevel::Warn,
                        message: w,
                    },
                );
            }
            if let Some(c) = h.additional_context {
                plan.pre_hook_context = Some(format!("Hook context from pre_tool_use:\n{c}"));
            }
            if h.blocked {
                let reason = h
                    .reason
                    .unwrap_or_else(|| "blocked by pre_tool_use hook".into());
                plan.pre_error = Some((
                    format!("Tool call blocked by hook: {reason}"),
                    ItemStatus::Denied,
                ));
                plans.push(plan);
                continue;
            }
        }
        let tool = plan.tool.clone().unwrap();
        let mut descriptor = tool.permission(&plan.call.arguments);
        if plan.call.name == "shell" {
            let info = shared.sandbox.info();
            let net = if shared.sandbox.policy().network {
                "allowed"
            } else {
                "denied"
            };
            descriptor.preview = Some(format!(
                "Sandbox: {} ({}) | network: {}\n$ {}",
                info.backend,
                if info.enforced { "enforced" } else { "host" },
                net,
                descriptor.summary
            ));
        }
        plan.grant_key = session_grant_key(&plan.call.name, &plan.call.arguments, &descriptor);
        let granted = shared.has_grant(&plan.grant_key) || shared.has_grant(&plan.sig);
        let extra_targets = tool.extra_permission_targets(&plan.call.arguments);
        let explicit_approval = tool.requires_explicit_approval(&plan.call.arguments);
        let policy = shared.current_policy();
        let mut decision = policy.evaluate_with_context(
            &plan.call.name,
            &descriptor,
            &extra_targets,
            explicit_approval,
            granted,
        );
        if matches!(decision.decision, Decision::Allow)
            && *tainted
            && let Some(taint_reason) = policy.taint_reapproval_reason_with_context(
                &plan.call.name,
                &descriptor,
                explicit_approval,
                granted,
                sandbox_no_network,
            )
        {
            decision.decision = Decision::Ask;
            decision.provenance = PermissionProvenance::new(
                "taint_reapproval",
                Some("untrusted_data"),
                Some(taint_reason),
            );
        }
        plan.descriptor = Some(descriptor);
        if matches!(decision.decision, Decision::Deny) {
            plan.pre_error = Some((policy_denied_message(&decision), ItemStatus::Denied));
        } else if shared.inner.host.discover_local_instructions
            && scoped_instructions(shared, &previous, &plan.call)
        {
            plan.pre_error = Some((
                "New directory instructions loaded. Review them before retrying this edit.".into(),
                ItemStatus::Denied,
            ));
        }
        plans.push(plan);
    }

    let parallel_ok = plans.len() > 1
        && plans.iter().all(|p| {
            if p.pre_error.is_some() {
                return false;
            }
            let Some(tool) = &p.tool else { return false };
            let Some(desc) = &p.descriptor else {
                return false;
            };
            let is_safe = tool.concurrency_safe(&p.call.arguments)
                || (p.call.name == "task" && active_mode == PermissionMode::Plan);
            if (!desc.effect.is_read_only() && desc.effect != ToolEffect::Network) || !is_safe {
                return false;
            }
            let granted = shared.has_grant(&p.grant_key) || shared.has_grant(&p.sig);
            let extra_targets = tool.extra_permission_targets(&p.call.arguments);
            let explicit_approval = tool.requires_explicit_approval(&p.call.arguments);
            let policy = shared.current_policy();
            let decision = policy.evaluate_with_context(
                &p.call.name,
                desc,
                &extra_targets,
                explicit_approval,
                granted,
            );
            if !matches!(decision.decision, Decision::Allow) {
                return false;
            }
            if *tainted
                && policy
                    .taint_reapproval_reason_with_context(
                        &p.call.name,
                        desc,
                        explicit_approval,
                        granted,
                        sandbox_no_network,
                    )
                    .is_some()
            {
                return false;
            }
            true
        });

    if parallel_ok && shared.persist_failure().is_none() {
        // All calls are concurrency-safe (read-only or allowed network) and
        // policy-allowed: execute concurrently, then finalize strictly in call order.
        let futs = plans.iter().map(|p| {
            let tool = p.tool.clone().unwrap();
            let args = p.call.arguments.clone();
            let ctx = make_tool_context(shared, control, &p.item.id, p.call.id.clone());
            async move {
                let started = Instant::now();
                let res = tool.execute(args, &ctx).await;
                (res, started.elapsed().as_millis() as u64)
            }
        });
        let results = futures::future::join_all(futs).await;
        let cancelled_now = control.cancel.is_cancelled();
        let mut had_useful_result = false;
        let mut staged: Vec<(CallPlan, ItemStatus, ToolOutcome, u64)> = Vec::new();
        for (plan, (res, duration_ms)) in plans.into_iter().zip(results) {
            let name = plan.call.name.clone();
            let from_tool = !cancelled_now && res.is_ok();
            let (status, mut outcome) = if cancelled_now {
                (
                    ItemStatus::Cancelled,
                    synthetic_failure(
                        &name,
                        ItemStatus::Cancelled,
                        "Tool call cancelled by user.".into(),
                    ),
                )
            } else {
                match res {
                    Ok(out) => {
                        let st = if out.output.is_error {
                            ItemStatus::Failed
                        } else {
                            had_useful_result = true;
                            ItemStatus::Completed
                        };
                        (st, out)
                    }
                    Err(ToolError::Cancelled) => (
                        ItemStatus::Cancelled,
                        synthetic_failure(
                            &name,
                            ItemStatus::Cancelled,
                            "Tool call cancelled by user.".into(),
                        ),
                    ),
                    Err(e) => (
                        ItemStatus::Failed,
                        synthetic_failure(&name, ItemStatus::Failed, format!("Error: {e}")),
                    ),
                }
            };
            crate::redact::redact_tool_outcome(&mut outcome);
            if from_tool
                && let Some(desc) = &plan.descriptor
                && apply_untrusted_framing(&name, desc.effect, &mut outcome)
            {
                *tainted = true;
            }
            staged.push((plan, status, outcome, duration_ms));
        }
        *web_failures = if web_only && !had_useful_result && !cancelled_now {
            web_failures.saturating_add(batch_count)
        } else {
            0
        };
        let batch_web_hint = web_recovery_hint(*web_failures).map(str::to_string);
        let total_staged = staged.len();
        let mut loop_nudge: Option<String> = None;
        let mut loop_stop: Option<String> = None;
        for (idx, (plan, status, mut outcome, duration_ms)) in staged.into_iter().enumerate() {
            let name = plan.call.name.clone();
            let args = plan.call.arguments.clone();
            let text = outcome.output.content.clone();
            let is_err = outcome.output.is_error;
            if !cancelled_now {
                match loop_guard.record(&name, &args, is_err, &text) {
                    LoopAction::Continue => {}
                    LoopAction::Nudge(msg) => {
                        if loop_nudge.is_none() {
                            loop_nudge = Some(msg);
                        }
                    }
                    LoopAction::Stop(msg) => {
                        if loop_stop.is_none() {
                            loop_stop = Some(msg);
                        }
                    }
                }
            }
            let post_ctx = run_post_hook(shared, control, &name, &args, &text, is_err).await;
            let mut reminders = Vec::new();
            if let Some(pre) = plan.pre_hook_context {
                reminders.push(pre);
            }
            if let Some(post) = post_ctx {
                reminders.push(post);
            }
            if idx + 1 == total_staged
                && let Some(ref hint) = batch_web_hint
            {
                reminders.push(hint.clone());
            }
            append_system_reminders(&mut outcome, &reminders);
            finalize_tool_item(shared, plan.item, status, outcome, duration_ms).await;
        }
        return ToolBatchResult {
            cancelled: cancelled_now,
            approval_wait: Duration::ZERO,
            had_useful_result,
            loop_nudge,
            loop_stop,
        };
    }

    // Sequential path (approvals, writes, shell, or any mixed batch).
    let mut batch_cancelled = false;
    let mut approval_wait = Duration::ZERO;
    let mut had_useful_result = false;
    let mut loop_nudge: Option<String> = None;
    let mut loop_stop: Option<String> = None;
    let total_plans = plans.len();
    for (idx, mut plan) in plans.into_iter().enumerate() {
        let is_last = idx + 1 == total_plans;
        let compute_last_web_hint =
            |web_failures: &mut usize, had_useful: bool, cancelled: bool| -> Option<String> {
                if !is_last {
                    return None;
                }
                *web_failures = if web_only && !had_useful && !cancelled {
                    web_failures.saturating_add(batch_count)
                } else {
                    0
                };
                web_recovery_hint(*web_failures).map(str::to_string)
            };

        if batch_cancelled || control.cancel.is_cancelled() {
            batch_cancelled = true;
            let _ = compute_last_web_hint(web_failures, had_useful_result, true);
            let name = plan.call.name.clone();
            let outcome = synthetic_failure(
                &name,
                ItemStatus::Cancelled,
                "Tool call cancelled by user.".into(),
            );
            finalize_tool_item(shared, plan.item, ItemStatus::Cancelled, outcome, 0).await;
            continue;
        }
        if let Some(_err) = shared.persist_failure() {
            batch_cancelled = true;
            let extra = compute_last_web_hint(web_failures, had_useful_result, true);
            let name = plan.call.name.clone();
            let args = plan.call.arguments.clone();
            finalize_failed_plan(
                shared,
                control,
                name,
                args,
                plan.item,
                ItemStatus::Failed,
                "Persistence failed; no further side effects will start. Restart or repair storage before continuing.".into(),
                plan.pre_hook_context.take(),
                extra,
            )
            .await;
            continue;
        }
        if let Some((msg, status)) = plan.pre_error.take() {
            let extra = compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
            let name = plan.call.name.clone();
            let args = plan.call.arguments.clone();
            finalize_failed_plan(
                shared,
                control,
                name,
                args,
                plan.item,
                status,
                msg,
                plan.pre_hook_context.take(),
                extra,
            )
            .await;
            continue;
        }
        let tool = plan.tool.clone().unwrap();
        let descriptor = plan.descriptor.clone().unwrap();
        // Evaluate against the live mode at each step; session grants added
        // earlier in this batch are honored.
        let granted = shared.has_grant(&plan.grant_key) || shared.has_grant(&plan.sig);
        let extra_targets = tool.extra_permission_targets(&plan.call.arguments);
        let explicit_approval = tool.requires_explicit_approval(&plan.call.arguments);
        let policy = shared.current_policy();
        let mut decision = policy.evaluate_with_context(
            &plan.call.name,
            &descriptor,
            &extra_targets,
            explicit_approval,
            granted,
        );
        if matches!(decision.decision, Decision::Allow)
            && *tainted
            && let Some(taint_reason) = policy.taint_reapproval_reason_with_context(
                &plan.call.name,
                &descriptor,
                explicit_approval,
                granted,
                sandbox_no_network,
            )
        {
            decision.decision = Decision::Ask;
            decision.provenance = PermissionProvenance::new(
                "taint_reapproval",
                Some("untrusted_data"),
                Some(taint_reason),
            );
        }
        let mut approved_version: Option<u64> = None;
        match decision.decision {
            Decision::Deny => {
                let extra = compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
                let msg = policy_denied_message(&decision);
                finalize_failed_plan(
                    shared,
                    control,
                    plan.call.name.clone(),
                    plan.call.arguments.clone(),
                    plan.item,
                    ItemStatus::Denied,
                    msg,
                    plan.pre_hook_context.take(),
                    extra,
                )
                .await;
                continue;
            }
            Decision::Ask => {
                let version_before = shared.policy_version();
                let wait_started = Instant::now();
                let outcome = control
                    .approvals
                    .request(
                        plan.call.id.clone(),
                        &plan.call.name,
                        plan.call.arguments.clone(),
                        descriptor.summary.clone(),
                        descriptor.preview.clone(),
                        decision.provenance.clone(),
                    )
                    .await;
                approval_wait += wait_started.elapsed();
                match outcome {
                    ApprovalOutcome::Choice(ApprovalChoice::AllowOnce) => {
                        approved_version = Some(version_before);
                    }
                    ApprovalOutcome::Choice(ApprovalChoice::AllowSession) => {
                        shared.add_grant(plan.grant_key.clone());
                        approved_version = Some(version_before);
                    }
                    ApprovalOutcome::Choice(ApprovalChoice::Deny) => {
                        let extra =
                            compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
                        finalize_failed_plan(
                            shared,
                            control,
                            plan.call.name.clone(),
                            plan.call.arguments.clone(),
                            plan.item,
                            ItemStatus::Denied,
                            "User denied this tool call.".to_string(),
                            plan.pre_hook_context.take(),
                            extra,
                        )
                        .await;
                        continue;
                    }
                    ApprovalOutcome::Cancelled => {
                        batch_cancelled = true;
                        let _ = compute_last_web_hint(web_failures, had_useful_result, true);
                        let name = plan.call.name.clone();
                        let msg = if control.cancel.is_cancelled() {
                            "Tool call cancelled by user.".to_string()
                        } else {
                            "Approval was cancelled.".to_string()
                        };
                        let out = synthetic_failure(&name, ItemStatus::Cancelled, msg);
                        finalize_tool_item(shared, plan.item, ItemStatus::Cancelled, out, 0).await;
                        continue;
                    }
                }
            }
            Decision::Allow => {}
        }

        // Serialize authorization and launch against mode changes. Any mode
        // change invalidates stale approvals and is re-checked under the gate.
        let mode_guard = shared.mode_gate.lock().await;
        if let Some(v) = approved_version
            && shared.policy_version() != v
        {
            drop(mode_guard);
            let extra = compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
            finalize_failed_plan(
                shared,
                control,
                plan.call.name.clone(),
                plan.call.arguments.clone(),
                plan.item,
                ItemStatus::Denied,
                "Permission mode changed while awaiting approval; the stale approval was discarded. Re-run the request under the current mode.".to_string(),
                plan.pre_hook_context.take(),
                extra,
            )
            .await;
            continue;
        }
        let live_granted = shared.has_grant(&plan.grant_key) || shared.has_grant(&plan.sig);
        let live = shared
            .current_policy()
            .evaluate(&plan.call.name, &descriptor, live_granted);
        match live.decision {
            Decision::Deny => {
                let msg = policy_denied_message(&live);
                drop(mode_guard);
                let extra = compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
                finalize_failed_plan(
                    shared,
                    control,
                    plan.call.name.clone(),
                    plan.call.arguments.clone(),
                    plan.item,
                    ItemStatus::Denied,
                    msg,
                    plan.pre_hook_context.take(),
                    extra,
                )
                .await;
                continue;
            }
            Decision::Ask => {
                if approved_version == Some(shared.policy_version()) {
                    // Explicitly approved under the current policy version
                    // (AllowOnce; AllowSession added a grant so this is Allow).
                } else {
                    // The plan was previously authorized (or approved) but the
                    // current live policy now requires approval; treat the plan
                    // as stale instead of prompting or proceeding implicitly.
                    drop(mode_guard);
                    let extra =
                        compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
                    finalize_failed_plan(
                        shared,
                        control,
                        plan.call.name.clone(),
                        plan.call.arguments.clone(),
                        plan.item,
                        ItemStatus::Denied,
                        "Permission mode changed; the tool authorization is stale. Re-run the request to approve under the current mode.".to_string(),
                        plan.pre_hook_context.take(),
                        extra,
                    )
                    .await;
                    continue;
                }
            }
            Decision::Allow => {}
        }
        if control.cancel.is_cancelled() {
            drop(mode_guard);
            batch_cancelled = true;
            let _ = compute_last_web_hint(web_failures, had_useful_result, true);
            let name = plan.call.name.clone();
            let out = synthetic_failure(
                &name,
                ItemStatus::Cancelled,
                "Tool call cancelled by user.".into(),
            );
            finalize_tool_item(shared, plan.item, ItemStatus::Cancelled, out, 0).await;
            continue;
        }

        // Release `mode_gate` before executing the tool so `SetMode` (which runs
        // on the actor loop) cannot deadlock against interactive tools like
        // `ask_user` or block actor commands behind long-running shell calls.
        drop(mode_guard);

        let ctx = make_tool_context(shared, control, &plan.item.id, plan.call.id.clone());
        let side_effecting = matches!(
            tool.permission(&plan.call.arguments).effect,
            ToolEffect::Exec | ToolEffect::Network | ToolEffect::External
        );
        if side_effecting {
            let args_digest = crate::store::sha256_hex(
                serde_json::to_string(&plan.call.arguments)
                    .unwrap_or_default()
                    .as_bytes(),
            );
            shared.record_tool_intent_start(
                &control.turn_id,
                plan.call.id.clone(),
                &plan.call.name,
                args_digest,
                true,
            );
            let _ = shared.persist_runtime_state().await;
        }
        let started = Instant::now();
        let checkpoint = if plan.call.name == "shell"
            && !["run_in_background", "runInBackground", "pty"]
                .iter()
                .any(|k| plan.call.arguments[*k] == true)
            && !plan
                .call
                .arguments
                .get("command")
                .and_then(|c| c.as_str())
                .is_some_and(crate::shell_classify::is_likely_readonly_shell_command)
        {
            Some(
                crate::checkpoint::Checkpoint::start(
                    ctx.workspace.clone(),
                    shared.inner.config.paths.data_dir.clone(),
                )
                .await,
            )
        } else {
            None
        };
        let res = tool.execute(plan.call.arguments.clone(), &ctx).await;
        if side_effecting {
            shared.record_tool_intent_finish(&control.turn_id, &plan.call.id);
        }
        let duration_ms = started.elapsed().as_millis() as u64;
        let name = plan.call.name.clone();
        let args = plan.call.arguments.clone();
        let from_tool = res.is_ok();
        let (status, mut outcome) = match res {
            Ok(out) => {
                let st = if out.output.is_error {
                    ItemStatus::Failed
                } else {
                    had_useful_result = true;
                    ItemStatus::Completed
                };
                (st, out)
            }
            Err(ToolError::Cancelled) => {
                batch_cancelled = true;
                (
                    ItemStatus::Cancelled,
                    synthetic_failure(
                        &name,
                        ItemStatus::Cancelled,
                        "Tool call cancelled by user.".into(),
                    ),
                )
            }
            Err(e) => (
                ItemStatus::Failed,
                synthetic_failure(&name, ItemStatus::Failed, format!("Error: {e}")),
            ),
        };
        if let Some(snapshot) = checkpoint {
            snapshot.finish(&mut outcome).await;
        }
        if name == "task" {
            outcome
                .mutations
                .append(&mut control.child_changes.lock().unwrap());
        }
        if matches!(name.as_str(), "shell" | "task") {
            for m in &outcome.mutations {
                shared
                    .file_state_cache
                    .invalidate(&ctx.workspace.join(&m.path));
            }
        }
        if control.cancel.is_cancelled() {
            batch_cancelled = true;
        }
        crate::redact::redact_tool_outcome(&mut outcome);
        if from_tool && apply_untrusted_framing(&name, descriptor.effect, &mut outcome) {
            *tainted = true;
        }
        let text = outcome.output.content.clone();
        let is_err = outcome.output.is_error;
        if !batch_cancelled {
            match loop_guard.record(&name, &args, is_err, &text) {
                LoopAction::Continue => {}
                LoopAction::Nudge(msg) => {
                    if loop_nudge.is_none() {
                        loop_nudge = Some(msg);
                    }
                }
                LoopAction::Stop(msg) => {
                    if loop_stop.is_none() {
                        loop_stop = Some(msg);
                    }
                }
            }
        }
        let post_ctx = run_post_hook(shared, control, &name, &args, &text, is_err).await;
        let web_hint = compute_last_web_hint(web_failures, had_useful_result, batch_cancelled);
        let mut reminders = Vec::new();
        if let Some(pre) = plan.pre_hook_context.take() {
            reminders.push(pre);
        }
        if let Some(post) = post_ctx {
            reminders.push(post);
        }
        if let Some(hint) = web_hint {
            reminders.push(hint);
        }
        append_system_reminders(&mut outcome, &reminders);
        finalize_tool_item(shared, plan.item, status, outcome, duration_ms).await;
    }

    ToolBatchResult {
        cancelled: batch_cancelled,
        approval_wait,
        had_useful_result,
        loop_nudge,
        loop_stop,
    }
}

// ---------------------------------------------------------------------------
// Subagents
// ---------------------------------------------------------------------------

pub async fn run_subagent(
    parent: Arc<SharedSession>,
    parent_control: TurnControl,
    req: SubagentRequest,
    progress: ProgressFn,
    cancel: CancellationToken,
) -> Result<String, String> {
    let max_depth = parent.inner.config.agent.max_depth;
    if req.depth + 1 > max_depth {
        return Err(format!(
            "subagent depth limit reached (max depth {max_depth})"
        ));
    }
    let child_cancel = cancel.child_token();
    if child_cancel.is_cancelled() {
        return Err("subagent was cancelled".into());
    }
    let parent_meta = parent.state.lock().unwrap().meta.clone();
    let mode = if req.read_only || matches!(parent_meta.mode, PermissionMode::Plan) {
        PermissionMode::Plan
    } else {
        parent_meta.mode
    };
    let now = now_ms();
    let meta = SessionMeta {
        id: SessionId::new(),
        title: format!(
            "subagent: {}",
            ris_wire::truncate_chars(&req.description, 60)
        ),
        cwd: parent_meta.cwd.clone(),
        created_at: now,
        updated_at: now,
        parent: Some(parent_meta.id.clone()),
        provider: parent_meta.provider.clone(),
        model: parent_meta.model.clone(),
        effort: parent_meta.effort.clone(),
        mode,
        leaf: None,
        leaf_authoritative: true,
        todos: Vec::new(),
        usage: Usage::default(),
        cost_usd: 0.0,
    };
    parent
        .inner
        .store
        .create(meta.clone())
        .await
        .map_err(|e| format!("failed to create subagent session: {e}"))?;
    let info = parent
        .inner
        .providers
        .resolve_model(&meta.provider, &meta.model)
        .map_err(|e| e.to_string())?;
    let state = LiveState {
        meta: meta.clone(),
        entries: Vec::new(),
        items: Vec::new(),
        queue: QueueState::default(),
        pending_approvals: Vec::new(),
        pending_questions: Vec::new(),
        running: true,
        context: ContextUsage {
            used_tokens: 0,
            context_window: info.context_window,
            estimated: true,
            cost_usd: 0.0,
            ..Default::default()
        },
        reported_context_tokens: 0,
        context_from_provider: false,
        grants: Default::default(),
        discovered_tools: parent.state.lock().unwrap().discovered_tools.clone(),
        generation: 1,
        idempotency: Default::default(),
        runs: Vec::new(),
        interactions: Vec::new(),
        last_activity_ms: now_ms(),
    };
    let child = Arc::new(SharedSession {
        parent_changes: Some(parent_control.child_changes.clone()),
        inner: parent.inner.clone(),
        hub: Arc::new(EventHub::new()),
        state: std::sync::Mutex::new(state),
        persist: tokio::sync::Mutex::new(()),
        skills: parent.skills.clone(),
        instructions: parent.instructions.clone(),
        scoped_instructions: std::sync::Mutex::new(
            parent.scoped_instructions.lock().unwrap().clone(),
        ),
        policy: parent.policy.with_mode(mode),
        sandbox: parent.sandbox.clone(),
        hooks: parent.hooks.clone(),
        git_branch: parent.git_branch.clone(),
        file_state_cache: Arc::new(parent.file_state_cache.snapshot_clone()),
        bg_shells: Arc::new(crate::tools::shell::BackgroundShellManager::new()),
        auto_deny_approvals: true,
        mode_gate: tokio::sync::Mutex::new(()),
        policy_version: std::sync::atomic::AtomicU64::new(0),
        issued_approvals: std::sync::Mutex::new(std::collections::HashSet::new()),
        issued_questions: std::sync::Mutex::new(std::collections::HashSet::new()),
        persist_failure: std::sync::Mutex::new(None),
    });
    let child_turn_id = TurnId::new();
    let mut control = TurnControl::new(
        child.clone(),
        child_turn_id,
        child_cancel.clone(),
        req.depth + 1,
    );
    control.external_progress = Some(progress);
    control.system_note = Some(format!(
        "You are a subagent (depth {}) working on a delegated task. You cannot ask the user questions. Work independently within your permissions, use tools as needed, and finish with a concise factual report of what you found or changed. Mode: {}.",
        req.depth + 1,
        mode.as_str()
    ));

    // Box the recursive future so the async call graph has a finite size.
    let report = Box::pin(run_turn(child.clone(), control, req.prompt, Vec::new())).await;
    child.bg_shells.kill_all().await;
    let _ = child
        .update_meta(|m| {
            m.usage += report.usage;
            m.cost_usd += report.cost_usd;
        })
        .await;
    if child_cancel.is_cancelled() {
        return Err("subagent was cancelled".into());
    }
    let _ = parent
        .hooks
        .run(
            "subagent_stop",
            &parent.session_id(),
            json!({"subagent_session_id": meta.id.as_str(), "description": req.description, "status": format!("{:?}", report.status)}),
        )
        .await;
    match report.status {
        TurnStatus::Completed => Ok(report
            .final_text
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| "(subagent finished without a text report)".into())),
        other => Err(format!(
            "subagent ended with status {}: {}",
            format!("{other:?}").to_lowercase(),
            report.error.unwrap_or_else(|| "no details".into())
        )),
    }
}

#[cfg(test)]
mod recovery_tests {
    #[test]
    fn web_recovery_escalates_only_after_repeated_failures() {
        use super::web_recovery_hint;
        assert_eq!(web_recovery_hint(0), None);
        assert_eq!(web_recovery_hint(1), None);
        assert!(web_recovery_hint(2).unwrap().contains("mirror"));
        assert!(web_recovery_hint(4).unwrap().contains("verified"));
    }
}
