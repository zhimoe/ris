//! Context compaction: structured summary checkpoint appended to the session,
//! enriched with bounded hot-file excerpts, active background shell task IDs,
//! and previously loaded skill reminders to prevent post-compaction amnesia.

use crate::context::{
    COMPACTION_SYSTEM_PROMPT, build_messages, choose_split_index, estimate_entries_range_tokens,
    format_messages_for_summary, has_compactable_history,
};
use crate::provider::{
    ContentBlock, Message, ModelRequest, Role, StopReason, collect_completion, estimate_tokens_text,
};
use crate::runtime::RuntimeError;
use crate::shared::SharedSession;
use crate::store::{SessionEntry, SessionEntryKind};
use crate::tools::head_tail_bytes;
use ris_wire::*;
use std::sync::Arc;

const MAX_HOT_FILES: usize = 4;
const MAX_BYTES_PER_HOT_FILE: usize = 4_000;
const MAX_TOTAL_HOT_BYTES: usize = 16_000;

#[derive(Clone, Debug)]
pub struct CompactionOutcome {
    pub item_id: ItemId,
    pub tokens_before: u32,
    pub tokens_after: u32,
}

fn collect_invoked_skills(path: &[&SessionEntry]) -> Vec<String> {
    let mut skills: Vec<String> = Vec::new();
    for entry in path {
        let SessionEntryKind::Item { item } = &entry.kind else {
            continue;
        };
        if let ItemKind::ToolCall {
            name,
            arguments,
            is_error: false,
            ..
        } = &item.kind
            && name == "use_skill"
            && let Some(skill_name) = arguments
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
            && !skills.iter().any(|existing| existing == skill_name)
        {
            skills.push(skill_name.to_string());
        }
    }
    skills
}

struct PostCompactionRestoration {
    /// Small, invariant metadata (`[Active Goal Ledger]`, loaded skills, active
    /// background shells) that must survive compaction even when hot-file
    /// excerpts would exceed the token reduction budget.
    critical: Vec<String>,
    /// Optional hot workspace file excerpts (dropped first under tight budgets).
    hot_files: Option<String>,
}

impl PostCompactionRestoration {
    fn render(&self, include_hot_files: bool) -> Option<String> {
        let mut sections = self.critical.clone();
        if include_hot_files && let Some(hot) = &self.hot_files {
            sections.push(hot.clone());
        }
        if sections.is_empty() {
            None
        } else {
            Some(format!(
                "<restored_session_state>\n{}\n</restored_session_state>",
                sections.join("\n\n")
            ))
        }
    }
}

fn build_post_compaction_restoration(
    shared: &SharedSession,
    path: &[&SessionEntry],
    window: u64,
) -> PostCompactionRestoration {
    let mut critical: Vec<String> = Vec::new();

    // 0. Active autonomous `/goal` ledger (never lost across multi-cycle compactions).
    if let Some(ledger) = shared.inner.goals.ledger_summary(&shared.session_id()) {
        critical.push(ledger);
    }

    // 1. Previously invoked skills (with explicit anti-re-execution warning).
    let invoked_skills = collect_invoked_skills(path);
    if !invoked_skills.is_empty() {
        critical.push(format!(
            "### Previously loaded skills\nSkills already loaded earlier in this session: {}. Do NOT re-execute completed one-off setup steps from these skills; call `use_skill` again only if you need to re-read their reference instructions.",
            invoked_skills.join(", ")
        ));
    }

    // 2. Active background shell tasks.
    let active_bg = shared.bg_shells.active_task_summaries();
    if !active_bg.is_empty() {
        let mut bg_block = String::from(
            "### Active background shell tasks\nThese background tasks are still running in this session (use `shell_output` to inspect or `shell_kill` to stop — do NOT spawn duplicate servers/watchers):",
        );
        for (task_id, status, cmd) in active_bg {
            bg_block.push_str(&format!("\n- `{task_id}` ({status}): `{cmd}`"));
        }
        critical.push(bg_block);
    }

    // 3. Up to 4 most recently read/edited hot workspace files (bounded up to 16 KB total,
    // proportionally scaled on tiny synthetic test context windows).
    let mut hot_files = None;
    let total_budget = ((window as usize).saturating_sub(2_500) / 3).min(MAX_TOTAL_HOT_BYTES);
    if total_budget >= 128 {
        let workspace = shared.workspace();
        let cached_files = shared
            .file_state_cache
            .recent_hot_files(&workspace, MAX_HOT_FILES);
        let mut remaining = total_budget;
        let mut file_blocks: Vec<String> = Vec::new();
        for cached in cached_files {
            if remaining < 128 {
                break;
            }
            let Ok(bytes) = std::fs::read(&cached.canonical_path) else {
                continue;
            };
            if bytes.is_empty() || bytes.iter().take(4096).any(|b| *b == 0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let file_budget = MAX_BYTES_PER_HOT_FILE.min(remaining);
            let (excerpt, omitted) = head_tail_bytes(text.trim_end(), file_budget);
            remaining = remaining.saturating_sub(excerpt.len());
            let note = if omitted > 0 {
                format!(" truncated=\"true\" omitted_bytes=\"{omitted}\"")
            } else {
                String::new()
            };
            file_blocks.push(format!(
                "<hot_file path=\"{}\"{note}>\n{}\n</hot_file>",
                cached.rel_path, excerpt
            ));
        }
        if !file_blocks.is_empty() {
            hot_files = Some(format!(
                "### Recently touched workspace files (current on-disk state)\n{}",
                file_blocks.join("\n")
            ));
        }
    }

    PostCompactionRestoration {
        critical,
        hot_files,
    }
}

/// Level-1 zero-LLM-cost aggressive tool-output pruning for 413 context
/// overflow recovery. Replaces large successful tool results outside the most
/// recent `keep_recent_exchanges` user/assistant exchanges with compact
/// placeholders. Returns the total bytes freed.
pub fn prune_tool_results_aggressive(
    messages: &mut [Message],
    keep_recent_exchanges: usize,
) -> usize {
    // Identify message index where the protected recent tail begins.
    let mut protected_from = messages.len();
    let mut exchanges_seen = 0usize;
    for (idx, msg) in messages.iter().enumerate().rev() {
        if msg.role == Role::User
            && !msg
                .content
                .iter()
                .any(|b| matches!(b, ContentBlock::ToolResult { .. }))
        {
            exchanges_seen += 1;
            protected_from = idx;
            if exchanges_seen >= keep_recent_exchanges {
                break;
            }
        }
    }
    // If there are fewer than `keep_recent_exchanges` plain user turns, keep
    // at least the last 4 messages (roughly 2 tool rounds) intact.
    if exchanges_seen < keep_recent_exchanges {
        protected_from = messages.len().saturating_sub(4);
    }

    let mut freed = 0usize;
    for msg in messages.iter_mut().take(protected_from) {
        for block in &mut msg.content {
            if let ContentBlock::ToolResult {
                content,
                is_error,
                name,
                ..
            } = block
                && !*is_error
                && content.len() > 400
            {
                let original_len = content.len();
                let tool = name.as_deref().unwrap_or("tool");
                let placeholder = format!(
                    "[old tool output omitted: {tool}, {original_len} bytes; re-read if needed]"
                );
                if placeholder.len() < original_len {
                    freed += original_len - placeholder.len();
                    *content = placeholder;
                }
            }
        }
    }
    freed
}

/// Compact the conversation if there is compactable history before the chosen
/// split point. Returns `Ok(None)` when there is nothing to compact.
pub async fn compact_session(
    shared: &Arc<SharedSession>,
    turn_id: Option<TurnId>,
    manual: bool,
) -> Result<Option<CompactionOutcome>, RuntimeError> {
    compact_session_with_input_limit(shared, turn_id, manual, None).await
}

/// Compact the conversation with an optional cap on the summary input
/// character budget (used for Level-3 halved-budget 413 fallback compaction).
pub async fn compact_session_with_input_limit(
    shared: &Arc<SharedSession>,
    turn_id: Option<TurnId>,
    _manual: bool,
    input_char_limit: Option<usize>,
) -> Result<Option<CompactionOutcome>, RuntimeError> {
    let (entries, meta, reported, from_provider) = {
        let st = shared.state.lock().unwrap();
        (
            st.entries.clone(),
            st.meta.clone(),
            st.reported_context_tokens,
            st.context_from_provider,
        )
    };
    let path = crate::store::active_path(&entries, meta.leaf.as_ref());
    if path.is_empty() {
        return Ok(None);
    }
    let provider = shared.inner.providers.get(&meta.provider).ok_or_else(|| {
        RuntimeError::InvalidInput(format!("provider `{}` is unavailable", meta.provider))
    })?;
    let info = shared
        .inner
        .providers
        .resolve_model(&meta.provider, &meta.model)?;
    let window = info.context_window.max(1) as u64;
    let keep_tokens = ((window as f64) * shared.inner.config.agent.keep_ratio).max(256.0) as u64;

    let Some(split_idx) = choose_split_index(&path, keep_tokens) else {
        return Ok(None);
    };
    if !has_compactable_history(&path, split_idx) {
        return Ok(None);
    }

    let est_before = estimate_entries_range_tokens(&path, 0, path.len());
    let tokens_before = if from_provider && reported > 0 {
        reported
    } else {
        est_before
    }
    .min(u32::MAX as u64) as u32;

    // Summarize the normalized messages before the split point (this includes
    // any earlier compaction summary, so repeated compaction is incremental).
    let history_messages = build_messages(&path[..split_idx]);
    let default_max_chars = ((window as usize).saturating_mul(3)).clamp(8_000, 360_000);
    let max_chars = match input_char_limit {
        Some(limit) => limit.clamp(8_000, default_max_chars),
        None => default_max_chars,
    };
    let transcript = format_messages_for_summary(&history_messages, max_chars);
    let user_prompt = format!(
        "Summarize the following conversation segment into a checkpoint for continuing the work.\n\n<conversation>\n{transcript}\n</conversation>"
    );

    // Emit a running compaction item.
    let mut item = Item::new(
        ItemKind::Compaction {
            summary: String::new(),
            tokens_before,
            tokens_after: 0,
        },
        turn_id.clone(),
    );
    shared.item_started(&item);

    let request = ModelRequest {
        model: meta.model.clone(),
        system: vec![COMPACTION_SYSTEM_PROMPT.to_string()],
        messages: vec![Message::user(user_prompt)],
        tools: Vec::new(),
        max_output_tokens: 4096u32.min(info.max_output_tokens.max(512)),
        effort: None,
    };

    let mut last_err: Option<String> = None;
    let mut summary: Option<(String, Usage)> = None;
    for attempt in 0..2 {
        match provider.stream(request.clone()).await {
            Ok(stream) => match collect_completion(stream).await {
                Ok((text, usage, stop)) => {
                    if stop == StopReason::Refusal {
                        last_err = Some("model refused to summarize the conversation".into());
                    } else if text.trim().is_empty() {
                        last_err = Some("model returned an empty summary".into());
                    } else {
                        summary = Some((text.trim().to_string(), usage));
                        break;
                    }
                }
                Err(e) => last_err = Some(e.to_string()),
            },
            Err(e) => last_err = Some(e.to_string()),
        }
        if attempt == 0 {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        }
    }

    let Some((mut summary_text, summary_usage)) = summary else {
        let msg = format!(
            "Context compaction failed: {}. Conversation history was left unchanged.",
            last_err.unwrap_or_else(|| "unknown error".into())
        );
        // Replace the running item with a persisted error item (ignored by context building).
        item.kind = ItemKind::Error {
            message: msg.clone(),
        };
        item.status = ItemStatus::Running;
        let _ = shared.finish_item(item.finish(ItemStatus::Failed)).await;
        return Err(RuntimeError::Internal(msg));
    };

    // Attach bounded hot-file excerpts, active background tasks, goal ledger, and loaded skill reminders.
    // Drop hot-file excerpts first under tight budgets so critical state (`[Active Goal Ledger]`,
    // active background shell IDs, loaded skills) is preserved.
    let restoration = build_post_compaction_restoration(shared, &path[..split_idx], window);
    let kept_tokens = estimate_entries_range_tokens(&path, split_idx, path.len());
    let mut attached_restoration = false;
    if let Some(full_restored) = restoration.render(true) {
        let candidate = format!("{summary_text}\n\n{full_restored}");
        let candidate_est = kept_tokens + estimate_tokens_text(&candidate) + 32;
        if candidate_est < tokens_before as u64 {
            summary_text = candidate;
            attached_restoration = true;
        }
    }
    if !attached_restoration && let Some(critical_only) = restoration.render(false) {
        summary_text = format!("{summary_text}\n\n{critical_only}");
    }

    // Account for the summarization call in session usage.
    let summary_cost = info.cost_usd(&summary_usage);
    let updated_meta = shared
        .update_meta(|m| {
            m.usage += summary_usage;
            m.cost_usd += summary_cost;
        })
        .await
        .ok();

    let kept_estimate = estimate_entries_range_tokens(&path, split_idx, path.len());
    let summary_estimate = estimate_tokens_text(&summary_text) + 32;
    let tokens_after = (kept_estimate + summary_estimate).min(u32::MAX as u64) as u32;
    let first_kept = Some(path[split_idx].id.clone());
    let item_id = item.id.clone();
    let _finished = shared
        .finish_compaction(
            item,
            summary_text,
            first_kept,
            tokens_before,
            tokens_after.max(1),
        )
        .await;

    let cost_usd = updated_meta.map(|m| m.cost_usd).unwrap_or(0.0);
    let window_u32 = window as u32;
    {
        let mut st = shared.state.lock().unwrap();
        st.reported_context_tokens = 0;
        st.context_from_provider = false;
        st.context = ContextUsage {
            used_tokens: tokens_after.max(1) as u64,
            context_window: window_u32,
            estimated: true,
            cost_usd,
            ..Default::default()
        };
    }
    let usage_snapshot = shared.state.lock().unwrap().context.clone();
    shared.emit(
        turn_id,
        EventPayload::ContextUsage {
            usage: usage_snapshot,
        },
    );

    Ok(Some(CompactionOutcome {
        item_id,
        tokens_before,
        tokens_after: tokens_after.max(1),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ContentBlock;

    #[test]
    fn aggressive_prune_drops_old_tool_outputs_and_keeps_recent() {
        let big = "x".repeat(2_000);
        let mut msgs = vec![
            Message::user("turn 1"),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: CallId::from("c1"),
                    content: big.clone(),
                    is_error: false,
                    name: Some("read".into()),
                }],
            ),
            Message::user("turn 2"),
            Message::user("turn 3"),
            Message::new(
                Role::User,
                vec![ContentBlock::ToolResult {
                    tool_use_id: CallId::from("c2"),
                    content: big.clone(),
                    is_error: false,
                    name: Some("read".into()),
                }],
            ),
        ];
        let freed = prune_tool_results_aggressive(&mut msgs, 2);
        assert!(freed > 1_500, "expected bytes freed, got {freed}");
        match &msgs[1].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert!(content.contains("old tool output omitted"), "{content}");
            }
            _ => panic!("expected tool result"),
        }
        match &msgs[4].content[0] {
            ContentBlock::ToolResult { content, .. } => {
                assert_eq!(content.len(), 2_000, "recent tool output must stay intact");
            }
            _ => panic!("expected tool result"),
        }
    }
}
