//! Context compaction: structured summary checkpoint appended to the session.

use crate::context::{
    COMPACTION_SYSTEM_PROMPT, build_messages, choose_split_index, estimate_entries_range_tokens,
    format_messages_for_summary, has_compactable_history,
};
use crate::runtime::RuntimeError;
use crate::shared::SharedSession;
use ris_protocol::*;
use ris_provider::collect_completion;
use std::sync::Arc;

#[derive(Clone, Debug)]
pub struct CompactionOutcome {
    pub item_id: ItemId,
    pub tokens_before: u32,
    pub tokens_after: u32,
}

/// Compact the conversation if there is compactable history before the chosen
/// split point. Returns `Ok(None)` when there is nothing to compact.
pub async fn compact_session(
    shared: &Arc<SharedSession>,
    turn_id: Option<TurnId>,
    _manual: bool,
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
    let path = ris_store::active_path(&entries, meta.leaf.as_ref());
    if path.is_empty() {
        return Ok(None);
    }
    let provider = shared.inner.providers.get(&meta.provider).ok_or_else(|| {
        RuntimeError::InvalidInput(format!("provider `{}` is unavailable", meta.provider))
    })?;
    let info =
        shared
            .inner
            .config
            .resolve_model(&shared.inner.providers, &meta.provider, &meta.model)?;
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
    let max_chars = ((window as usize).saturating_mul(3)).clamp(8_000, 360_000);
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

    let Some((summary_text, summary_usage)) = summary else {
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
