//! Autonomous `/goal` outer verification loop and compaction-proof Goal Ledger.
//!
//! Coordinates multi-cycle task execution over `AgentRuntime`, checking plan
//! completion and an optional workspace verification command after each cycle,
//! while injecting `[Active Goal Ledger]` into dynamic system prompts and
//! compaction checkpoints so long tasks never drift from the user's goal.

use crate::policy::Decision;
use crate::runtime::{AgentRuntime, RuntimeError};
use crate::sandbox::platform_shell_command;
use crate::shared::SharedSession;
use crate::tools::{PermissionDescriptor, head_tail_bytes};
use ris_wire::*;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio_util::sync::CancellationToken;

const MAX_MILESTONES: usize = 12;
const MAX_DEAD_ENDS: usize = 6;
const VERIFY_TIMEOUT_SECS: u64 = 180;

struct GoalEntry {
    state: GoalState,
    cancel: CancellationToken,
}

pub(crate) fn reconcile_goal_recovery(goal: &mut GoalState) -> bool {
    let interrupted = goal.status == GoalStatus::Running;
    if interrupted {
        goal.status = GoalStatus::Blocked;
        goal.last_error =
            Some("Runtime interrupted. Inspect changes and explicitly restart the goal.".into());
        goal.updated_at = now_ms();
    }
    interrupted
}

#[derive(Default)]
pub struct GoalManager {
    entries: Mutex<HashMap<SessionId, GoalEntry>>,
}

impl GoalManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Insert an already-reconciled goal snapshot into memory if absent.
    /// Returns `true` when this call inserted the entry (so callers can roll
    /// back only entries they introduced).
    pub(crate) fn insert_restored(&self, goal: GoalState) -> bool {
        let mut entries = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if entries.contains_key(&goal.session_id) {
            return false;
        }
        entries.insert(
            goal.session_id.clone(),
            GoalEntry {
                state: goal,
                cancel: CancellationToken::new(),
            },
        );
        true
    }
    pub fn status(&self, session_id: &SessionId) -> Option<GoalState> {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .map(|e| e.state.clone())
    }

    pub fn is_running(&self, session_id: &SessionId) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(session_id)
            .is_some_and(|e| e.state.status == GoalStatus::Running)
    }

    /// Cancel any active goal loop for `session_id` and remove its entry so
    /// deleted sessions never pin `Arc<SharedSession>` or hang background tasks.
    pub fn cancel_and_remove(&self, session_id: &SessionId) {
        if let Some(entry) = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(session_id)
        {
            entry.cancel.cancel();
        }
    }

    /// Cancel all active goal loops during runtime shutdown.
    pub fn cancel_all(&self) {
        let drained: Vec<GoalEntry> = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drain()
            .map(|(_, e)| e)
            .collect();
        for entry in drained {
            entry.cancel.cancel();
        }
    }

    /// Compaction-proof `[Active Goal Ledger]` injected into dynamic prompts
    /// and compaction checkpoints while a goal is actively running.
    pub fn ledger_summary(&self, session_id: &SessionId) -> Option<String> {
        let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get(session_id)?;
        if entry.state.status != GoalStatus::Running {
            return None;
        }
        Some(format_goal_ledger(&entry.state))
    }

    pub fn begin(
        &self,
        session_id: &SessionId,
        spec: &GoalSpec,
    ) -> Result<(GoalState, CancellationToken), RuntimeError> {
        let goal_text = spec.goal.trim();
        if goal_text.is_empty() {
            return Err(RuntimeError::InvalidInput(
                "goal description is empty".into(),
            ));
        }
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(existing) = guard.get(session_id)
            && existing.state.status == GoalStatus::Running
        {
            return Err(RuntimeError::Busy(
                "a goal is already running in this session; use `/goal stop` first".into(),
            ));
        }
        let now = now_ms();
        let max_cycles = if spec.max_cycles == 0 {
            8
        } else {
            spec.max_cycles.clamp(1, 30)
        };
        let state = GoalState {
            id: format!("goal_{}", uuid::Uuid::new_v4().simple()),
            session_id: session_id.clone(),
            goal: goal_text.to_string(),
            verify_command: spec
                .verify_command
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string),
            status: GoalStatus::Running,
            cycle: 0,
            max_cycles,
            total_steps: 0,
            total_tool_calls: 0,
            total_cost_usd: 0.0,
            milestones: Vec::new(),
            dead_ends: Vec::new(),
            last_verify_ok: false,
            last_verify_summary: None,
            last_error: None,
            started_at: now,
            updated_at: now,
        };
        let cancel = CancellationToken::new();
        guard.insert(
            session_id.clone(),
            GoalEntry {
                state: state.clone(),
                cancel: cancel.clone(),
            },
        );
        Ok((state, cancel))
    }

    pub fn update(
        &self,
        session_id: &SessionId,
        goal_id: &str,
        f: impl FnOnce(&mut GoalState),
    ) -> Option<GoalState> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(session_id)?;
        if entry.state.id != goal_id {
            return None;
        }
        if entry.state.status == GoalStatus::Cancelled {
            return Some(entry.state.clone());
        }
        f(&mut entry.state);
        entry.state.updated_at = now_ms();
        if entry.state.milestones.len() > MAX_MILESTONES {
            let drop_n = entry.state.milestones.len() - MAX_MILESTONES;
            entry.state.milestones.drain(0..drop_n);
        }
        if entry.state.dead_ends.len() > MAX_DEAD_ENDS {
            let drop_n = entry.state.dead_ends.len() - MAX_DEAD_ENDS;
            entry.state.dead_ends.drain(0..drop_n);
        }
        Some(entry.state.clone())
    }

    pub fn stop(&self, session_id: &SessionId) -> Option<GoalState> {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let entry = guard.get_mut(session_id)?;
        entry.cancel.cancel();
        if entry.state.status == GoalStatus::Running {
            entry.state.status = GoalStatus::Cancelled;
            entry.state.updated_at = now_ms();
        }
        Some(entry.state.clone())
    }
}

pub fn format_goal_ledger(state: &GoalState) -> String {
    let mut out = String::from("[Active Goal Ledger]\n");
    out.push_str(&format!("- Goal: {}\n", state.goal));
    out.push_str(&format!(
        "- Progress: cycle {}/{} · ${:.4}\n",
        state.cycle.max(1),
        state.max_cycles,
        state.total_cost_usd
    ));
    if let Some(cmd) = &state.verify_command {
        let status = match &state.last_verify_summary {
            Some(summary) if state.last_verify_ok => format!("passed ({summary})"),
            Some(summary) => format!("failed ({summary})"),
            None => "not yet verified".to_string(),
        };
        out.push_str(&format!("- Verify command: `{cmd}` — {status}\n"));
    }
    if !state.milestones.is_empty() {
        out.push_str("- Completed milestones:\n");
        for m in &state.milestones {
            out.push_str(&format!("  * {m}\n"));
        }
    }
    if !state.dead_ends.is_empty() {
        out.push_str("- Avoid repeating (failed attempts):\n");
        for d in &state.dead_ends {
            out.push_str(&format!("  * {d}\n"));
        }
    }
    out.push_str(
        "Keep working toward the goal above. Use `update_plan` to track remaining steps and run verification before finishing.",
    );
    out
}

fn count_file_mutations(items: &[Item]) -> usize {
    items
        .iter()
        .map(|it| match &it.kind {
            ItemKind::ToolCall { file_changes, .. } => file_changes.len(),
            _ => 0,
        })
        .sum()
}

fn count_completed_todos(todos: &[TodoItem]) -> usize {
    todos
        .iter()
        .filter(|t| t.status == TodoStatus::Completed)
        .count()
}

fn unfinished_todos(todos: &[TodoItem]) -> Vec<String> {
    todos
        .iter()
        .filter(|t| t.status != TodoStatus::Completed)
        .map(|t| {
            format!(
                "[{}] {}",
                format!("{:?}", t.status).to_lowercase(),
                t.content
            )
        })
        .collect()
}

/// Run the verification command safely through the session's policy & sandbox.
/// Never bypasses Plan mode, protected paths, dangerous commands, or deny rules.
async fn run_verify_command(
    shared: &Arc<SharedSession>,
    command: &str,
    cancel: CancellationToken,
) -> Result<(bool, String), String> {
    let desc = PermissionDescriptor {
        effect: ToolEffect::Exec,
        summary: command.to_string(),
        target: Some(command.to_string()),
        preview: None,
    };
    let decision = shared.current_policy().evaluate("shell", &desc, true);
    if matches!(decision.decision, Decision::Deny) {
        let reason = decision
            .provenance
            .detail
            .unwrap_or_else(|| "blocked by policy".to_string());
        return Err(format!("verification command blocked by policy: {reason}"));
    }
    let workspace = shared.workspace();
    let req = platform_shell_command(command)
        .cwd(workspace)
        .timeout_ms(VERIFY_TIMEOUT_SECS * 1000)
        .max_output_bytes(32_768);
    let out = shared
        .sandbox
        .execute(req, Some(cancel))
        .await
        .map_err(|e| format!("verification command failed to launch: {e}"))?;
    if out.cancelled {
        return Err("verification command cancelled".into());
    }
    let mut combined = String::new();
    if !out.stdout.trim().is_empty() {
        combined.push_str(out.stdout.trim_end());
    }
    if !out.stderr.trim().is_empty() {
        if !combined.is_empty() {
            combined.push('\n');
        }
        combined.push_str(out.stderr.trim_end());
    }
    let (clipped, _) = head_tail_bytes(&combined, 3_000);
    let safe_output = crate::redact::redact_secrets(&clipped);
    if out.timed_out {
        return Ok((
            false,
            format!("timed out after {VERIFY_TIMEOUT_SECS}s\n{safe_output}"),
        ));
    }
    let code = out.exit_code.unwrap_or(-1);
    if code == 0 {
        let summary = if safe_output.is_empty() {
            "exit 0".to_string()
        } else {
            ris_wire::preview_text(&safe_output, 120)
        };
        Ok((true, summary))
    } else {
        let summary = if safe_output.is_empty() {
            format!("exit {code}")
        } else {
            format!("exit {code}: {safe_output}")
        };
        Ok((false, summary))
    }
}

/// Drive the outer autonomous `/goal` loop until completion, cancellation,
/// budget exhaustion, max cycles, or no-progress circuit break.
pub async fn run_goal_loop(
    runtime: Arc<AgentRuntime>,
    session_id: SessionId,
    spec: GoalSpec,
    initial: GoalState,
    cancel: CancellationToken,
) -> GoalState {
    let mut result = drive_goal(runtime.clone(), session_id.clone(), spec, initial, cancel).await;
    if let Ok(shared) = runtime.shared_session(&session_id).await
        && let Err(e) = shared.persist_runtime_state().await
    {
        result.last_error = Some(format!("Goal state not persisted: {e}"));
        shared.emit(
            None,
            EventPayload::Notice {
                level: NoticeLevel::Error,
                message: format!("Goal state not persisted: {e}"),
            },
        );
    }
    result
}

async fn drive_goal(
    runtime: Arc<AgentRuntime>,
    session_id: SessionId,
    spec: GoalSpec,
    initial: GoalState,
    cancel: CancellationToken,
) -> GoalState {
    let goal_id = initial.id.clone();
    let mut last_failure = String::new();
    let mut repeats = 0u32;
    let max_cycles = initial.max_cycles;
    let no_progress_limit = if spec.no_progress_limit == 0 {
        2
    } else {
        spec.no_progress_limit.clamp(1, 10)
    };
    let max_cost_usd = spec.max_cost_usd.filter(|v| *v > 0.0);
    let mut no_progress_streak = 0u32;
    let mut next_reason: Option<String> = None;

    let emit_goal =
        |shared: &Arc<SharedSession>, state: &GoalState, notice: Option<(NoticeLevel, String)>| {
            shared.emit(
                None,
                EventPayload::GoalUpdated {
                    goal: state.clone(),
                },
            );
            if let Some((level, message)) = notice {
                shared.emit(None, EventPayload::Notice { level, message });
            }
        };

    let shared = match runtime.shared_session(&session_id).await {
        Ok(s) => s,
        Err(e) => {
            return runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| {
                    s.status = GoalStatus::Blocked;
                    s.last_error = Some(e.to_string());
                })
                .unwrap_or(initial);
        }
    };

    emit_goal(
        &shared,
        &initial,
        Some((
            NoticeLevel::Info,
            format!(
                "Goal started (up to {max_cycles} cycles): {}",
                ris_wire::preview_text(&initial.goal, 80)
            ),
        )),
    );

    for cycle in 1..=max_cycles {
        if cancel.is_cancelled() {
            let st = runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| s.status = GoalStatus::Cancelled)
                .unwrap_or(initial);
            emit_goal(
                &shared,
                &st,
                Some((NoticeLevel::Warn, "Goal cancelled.".into())),
            );
            return st;
        }

        let before_snap = match runtime.snapshot(&session_id).await {
            Ok(s) => s,
            Err(e) => {
                let st = runtime
                    .inner_goals()
                    .update(&session_id, &goal_id, |s| {
                        s.status = GoalStatus::Blocked;
                        s.last_error = Some(e.to_string());
                    })
                    .unwrap_or(initial);
                emit_goal(&shared, &st, None);
                return st;
            }
        };
        let mutations_before = count_file_mutations(&before_snap.items);
        let completed_before = count_completed_todos(&before_snap.meta.todos);

        if let Some(st) = runtime
            .inner_goals()
            .update(&session_id, &goal_id, |s| s.cycle = cycle)
        {
            emit_goal(
                &shared,
                &st,
                (cycle > 1).then(|| {
                    (
                        NoticeLevel::Info,
                        format!("Goal cycle {cycle}/{max_cycles} starting..."),
                    )
                }),
            );
        }

        if let Err(e) = shared.persist_runtime_state().await {
            let st = runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| {
                    s.status = GoalStatus::Blocked;
                    s.last_error = Some(format!("Could not persist goal cycle: {e}"));
                })
                .unwrap_or(initial);
            emit_goal(&shared, &st, None);
            return st;
        }
        let prompt = if cycle == 1 {
            let mut p = format!(
                "Autonomous goal (cycle 1/{max_cycles}):\n{}\n\nUse `update_plan` to break this into concrete steps, execute carefully, and verify your changes.",
                spec.goal.trim()
            );
            if let Some(cmd) = &initial.verify_command {
                p.push_str(&format!(
                    "\nAcceptance verification command that must pass: `{cmd}`"
                ));
            }
            p
        } else {
            let reason = next_reason
                .take()
                .unwrap_or_else(|| "Continue working toward the goal.".into());
            format!(
                "Autonomous goal continuation (cycle {cycle}/{max_cycles}):\n{reason}\n\nInspect the latest failure or remaining steps, fix the root cause, update your plan, and verify."
            )
        };

        let mut sub = match runtime
            .subscribe(&session_id, Some(before_snap.last_seq))
            .await
        {
            Ok(s) => s,
            Err(e) => {
                let st = runtime
                    .inner_goals()
                    .update(&session_id, &goal_id, |s| {
                        s.status = GoalStatus::Blocked;
                        s.last_error = Some(e.to_string());
                    })
                    .unwrap_or(initial);
                emit_goal(&shared, &st, None);
                return st;
            }
        };

        let req = SubmitRequest {
            text: prompt,
            images: Vec::new(),
            mode: SubmitMode::StartOrReject,
            client_id: None,
            idempotency_key: None,
            output_schema: None,
        };
        let turn_id = match runtime.submit(&session_id, req).await {
            Ok(SubmitOutcome::Started { turn_id }) => turn_id,
            Ok(other) => {
                let msg = format!("Could not start goal cycle {cycle}: {other:?}");
                let st = runtime
                    .inner_goals()
                    .update(&session_id, &goal_id, |s| {
                        s.status = GoalStatus::Blocked;
                        s.last_error = Some(msg.clone());
                    })
                    .unwrap_or(initial);
                emit_goal(&shared, &st, Some((NoticeLevel::Error, msg)));
                return st;
            }
            Err(e) => {
                let msg = format!("Goal cycle {cycle} failed to submit: {e}");
                let st = runtime
                    .inner_goals()
                    .update(&session_id, &goal_id, |s| {
                        s.status = GoalStatus::Blocked;
                        s.last_error = Some(msg.clone());
                    })
                    .unwrap_or(initial);
                emit_goal(&shared, &st, Some((NoticeLevel::Error, msg)));
                return st;
            }
        };

        // Wait for this cycle's turn to complete or for goal cancellation.
        let mut completed_info: Option<TurnCompletedInfo> = None;
        while let Some(ev) = sub.next_replay() {
            if ev.turn_id.as_ref() == Some(&turn_id)
                && let EventPayload::TurnCompleted(info) = ev.payload
            {
                completed_info = Some(info);
                break;
            }
        }
        while completed_info.is_none() {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {
                    let _ = runtime.cancel(&session_id).await;
                    let st = runtime
                        .inner_goals()
                        .update(&session_id, &goal_id, |s| s.status = GoalStatus::Cancelled)
                        .unwrap_or(initial);
                    emit_goal(&shared, &st, Some((NoticeLevel::Warn, "Goal cancelled.".into())));
                    return st;
                }
                ev = sub.recv() => {
                    let Some(ev) = ev else { break; };
                    if ev.turn_id.as_ref() == Some(&turn_id)
                        && let EventPayload::TurnCompleted(info) = ev.payload
                    {
                        completed_info = Some(info);
                    }
                }
            }
        }

        let Some(turn_info) = completed_info else {
            let st = runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| {
                    s.status = GoalStatus::Blocked;
                    s.last_error = Some("event stream ended before turn completion".into());
                })
                .unwrap_or(initial);
            emit_goal(&shared, &st, None);
            return st;
        };

        let cost_before = before_snap.meta.cost_usd;
        let after_snap = runtime.snapshot(&session_id).await.unwrap_or(before_snap);
        let cycle_cost = (after_snap.meta.cost_usd - cost_before).max(0.0);
        let mutations_after = count_file_mutations(&after_snap.items);
        let completed_after = count_completed_todos(&after_snap.meta.todos);
        let made_progress =
            mutations_after > mutations_before || completed_after > completed_before;

        let updated = runtime
            .inner_goals()
            .update(&session_id, &goal_id, |s| {
                s.total_cost_usd += cycle_cost;
                s.total_steps = s.total_steps.saturating_add(turn_info.model_rounds);
                s.total_tool_calls = s.total_tool_calls.saturating_add(turn_info.tool_calls);
                if made_progress {
                    let delta_files = mutations_after.saturating_sub(mutations_before);
                    let delta_todos = completed_after.saturating_sub(completed_before);
                    s.milestones.push(format!(
                        "cycle {cycle}: +{delta_files} file edits, +{delta_todos} plan steps done"
                    ));
                }
                if let Some(err) = &turn_info.error {
                    s.last_error = Some(err.clone());
                    s.dead_ends.push(format!(
                        "cycle {cycle}: {}",
                        ris_wire::preview_text(err, 120)
                    ));
                }
            })
            .unwrap_or_else(|| initial.clone());

        if cancel.is_cancelled() || turn_info.status == TurnStatus::Cancelled {
            let st = runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| s.status = GoalStatus::Cancelled)
                .unwrap_or(updated);
            emit_goal(
                &shared,
                &st,
                Some((NoticeLevel::Warn, "Goal cancelled.".into())),
            );
            return st;
        }
        if turn_info.status == TurnStatus::BudgetExceeded
            || max_cost_usd.is_some_and(|cap| updated.total_cost_usd >= cap)
        {
            let st = runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| {
                    s.status = GoalStatus::BudgetExceeded;
                })
                .unwrap_or(updated);
            emit_goal(
                &shared,
                &st,
                Some((
                    NoticeLevel::Warn,
                    format!(
                        "Goal stopped: budget limit reached (${:.4}).",
                        st.total_cost_usd
                    ),
                )),
            );
            return st;
        }

        // Verification gate.
        let pending_todos = unfinished_todos(&after_snap.meta.todos);
        if let Some(cmd) = &initial.verify_command {
            match run_verify_command(&shared, cmd, cancel.clone()).await {
                Ok((true, summary)) => {
                    if pending_todos.is_empty() && turn_info.status == TurnStatus::Completed {
                        let st = runtime
                            .inner_goals()
                            .update(&session_id, &goal_id, |s| {
                                s.last_verify_ok = true;
                                s.last_verify_summary = Some(summary.clone());
                                s.status = GoalStatus::Completed;
                            })
                            .unwrap_or(updated);
                        emit_goal(
                            &shared,
                            &st,
                            Some((
                                NoticeLevel::Info,
                                format!("Goal completed in {cycle} cycle(s); verify passed."),
                            )),
                        );
                        return st;
                    }
                    let _ = runtime.inner_goals().update(&session_id, &goal_id, |s| {
                        s.last_verify_ok = true;
                        s.last_verify_summary = Some(summary);
                    });
                    if pending_todos.is_empty() {
                        next_reason = Some(format!(
                            "Verification passed but the turn ended with {:?}. Finish the task and report remaining problems.",
                            turn_info.status
                        ));
                    } else {
                        next_reason = Some(format!(
                            "Verification command passed, but plan still has unfinished steps:\n- {}",
                            pending_todos.join("\n- ")
                        ));
                    }
                    repeats = 0;
                }
                Ok((false, summary)) => {
                    let fingerprint = summary.split_whitespace().collect::<Vec<_>>().join(" ");
                    repeats = if last_failure == fingerprint {
                        repeats + 1
                    } else {
                        1
                    };
                    last_failure = fingerprint;
                    let _ = runtime.inner_goals().update(&session_id, &goal_id, |s| {
                        s.last_verify_ok = false;
                        s.last_verify_summary = Some(ris_wire::preview_text(&summary, 160));
                        s.dead_ends.push(format!(
                            "cycle {cycle} verify failed: {}",
                            ris_wire::preview_text(&summary, 120)
                        ));
                    });
                    if repeats >= no_progress_limit.max(3) {
                        let msg = format!(
                            "Goal blocked after {repeats} identical verification failures: {}",
                            ris_wire::preview_text(&summary, 160)
                        );
                        let st = runtime
                            .inner_goals()
                            .update(&session_id, &goal_id, |s| {
                                s.status = GoalStatus::Blocked;
                                s.last_error = Some(msg.clone());
                            })
                            .unwrap_or(updated);
                        emit_goal(&shared, &st, Some((NoticeLevel::Warn, msg)));
                        return st;
                    }
                    let correction = if repeats > 1 {
                        "The same failure recurred. Test a different hypothesis and do not repeat the previous edit."
                    } else {
                        "Inspect the failing assertion or diagnostic before editing."
                    };
                    let evidence = crate::redact::frame_untrusted_data("goal_verify", &summary);
                    next_reason = Some(format!(
                        "Verification command `{cmd}` failed (attempt {repeats}):\n{evidence}\n{correction}"
                    ));
                    if let Some(st) = runtime.goal_status(&session_id) {
                        emit_goal(
                            &shared,
                            &st,
                            Some((
                                NoticeLevel::Warn,
                                format!(
                                    "Cycle {cycle} verification failed: {}",
                                    ris_wire::preview_text(&summary, 160)
                                ),
                            )),
                        );
                    }
                }
                Err(err) => {
                    let st = runtime
                        .inner_goals()
                        .update(&session_id, &goal_id, |s| {
                            s.status = GoalStatus::Blocked;
                            s.last_verify_ok = false;
                            s.last_error = Some(err.clone());
                        })
                        .unwrap_or(updated);
                    emit_goal(&shared, &st, Some((NoticeLevel::Error, err)));
                    return st;
                }
            }
        } else if turn_info.status == TurnStatus::Completed && pending_todos.is_empty() {
            let st = runtime
                .inner_goals()
                .update(&session_id, &goal_id, |s| s.status = GoalStatus::Completed)
                .unwrap_or(updated);
            emit_goal(
                &shared,
                &st,
                Some((
                    NoticeLevel::Info,
                    format!("Goal completed in {cycle} cycle(s)."),
                )),
            );
            return st;
        } else if !pending_todos.is_empty() {
            next_reason = Some(format!(
                "Plan still has unfinished steps:\n- {}",
                pending_todos.join("\n- ")
            ));
        } else if turn_info.status == TurnStatus::MaxSteps {
            next_reason = Some(
                "Previous cycle hit the per-turn step limit. Continue from where you left off."
                    .into(),
            );
        } else {
            next_reason = Some(format!(
                "Previous cycle ended with status {:?} ({}). Re-evaluate and resolve the failure.",
                turn_info.status,
                turn_info.error.as_deref().unwrap_or("unknown error")
            ));
        }

        if made_progress {
            no_progress_streak = 0;
        } else {
            no_progress_streak += 1;
            if no_progress_streak >= no_progress_limit {
                let msg = format!(
                    "Goal blocked: {no_progress_streak} consecutive cycles without file edits or plan progress."
                );
                let st = runtime
                    .inner_goals()
                    .update(&session_id, &goal_id, |s| {
                        s.status = GoalStatus::Blocked;
                        s.last_error = Some(msg.clone());
                    })
                    .unwrap_or(updated);
                emit_goal(&shared, &st, Some((NoticeLevel::Warn, msg)));
                return st;
            }
        }
    }

    let st = runtime
        .inner_goals()
        .update(&session_id, &goal_id, |s| {
            if s.status == GoalStatus::Running {
                s.status = GoalStatus::MaxCycles;
            }
        })
        .unwrap_or(initial);
    emit_goal(
        &shared,
        &st,
        Some((
            NoticeLevel::Warn,
            format!("Goal reached max cycles ({max_cycles})."),
        )),
    );
    st
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn goal_ledger_formats_goal_verify_milestones_and_dead_ends() {
        let state = GoalState {
            id: "goal_1".into(),
            session_id: SessionId::parse("sess_abc").unwrap(),
            goal: "Refactor auth middleware".into(),
            verify_command: Some("cargo test".into()),
            status: GoalStatus::Running,
            cycle: 2,
            max_cycles: 8,
            total_steps: 10,
            total_tool_calls: 15,
            total_cost_usd: 0.042,
            milestones: vec!["cycle 1: +2 file edits, +1 plan steps done".into()],
            dead_ends: vec!["cycle 1 verify failed: test_login panicked".into()],
            last_verify_ok: false,
            last_verify_summary: Some("exit 101".into()),
            last_error: None,
            started_at: 100,
            updated_at: 200,
        };
        let ledger = format_goal_ledger(&state);
        assert!(ledger.contains("[Active Goal Ledger]"));
        assert!(ledger.contains("Refactor auth middleware"));
        assert!(ledger.contains("cycle 2/8"));
        assert!(ledger.contains("cargo test"));
        assert!(ledger.contains("cycle 1: +2 file edits"));
        assert!(ledger.contains("test_login panicked"));
    }
}
