use crate::provider::{ContentBlock, Message, Role, estimate_tokens_text};
use crate::store::{SessionEntry, SessionEntryKind};
use ris_wire::{Item, ItemKind};
use serde_json::Value;

pub const COMPACTION_SYSTEM_PROMPT: &str = r#"You are compacting a conversation between a user and an AI agent into a checkpoint summary so work can continue in a fresh context window.

Write a compact, factual Markdown summary with these sections (omit a section only if truly empty):
## Goal
The user's original request, constraints, and acceptance criteria.
## Progress
What has been done so far, in order. Include concrete outcomes, not intentions.
## Key decisions
Important technical choices and why they were made.
## Files and changes
Exact file paths created, modified, or inspected, and what changed. Include commands that were run and their results.
## Errors and fixes
Errors encountered and how they were resolved (or that they remain unresolved).
## Pending tasks
What still needs to be done.
## Next step
The single most useful next action.

Rules:
- Preserve exact file paths, identifiers, command lines, error messages, and user constraints.
- Do not invent anything. If something is unknown, say so.
- Keep the summary concise (target 400-900 words).
- Output only the summary, no preamble."#;

/// Convert entries on the active path into normalized model messages.
///
/// This is the single converter from persisted transcript to model context:
/// - the latest `Compaction` entry becomes a summary user message and only the
///   entries from `first_kept` onward are replayed;
/// - consecutive assistant-side items (reasoning, text, tool calls) are grouped
///   into one assistant message;
/// - tool results follow in call order as one user message containing
///   `tool_result` blocks, so `tool_use` and `tool_result` never separate.
pub fn build_messages(path: &[&SessionEntry]) -> Vec<Message> {
    let mut summary: Option<&str> = None;
    let mut indices: Vec<usize> = (0..path.len()).collect();

    if let Some(pos) = path
        .iter()
        .rposition(|e| matches!(e.kind, SessionEntryKind::Compaction { .. }))
        && let SessionEntryKind::Compaction {
            summary: s,
            first_kept,
            ..
        } = &path[pos].kind
    {
        summary = Some(s.as_str());
        let start = match first_kept {
            Some(fk) => path[..pos]
                .iter()
                .position(|e| &e.id == fk)
                .unwrap_or(pos + 1),
            None => pos + 1,
        };
        indices.clear();
        indices.extend(start..pos);
        indices.extend(pos + 1..path.len());
    }

    let mut messages: Vec<Message> = Vec::new();
    if let Some(s) = summary
        && !s.trim().is_empty()
    {
        messages.push(compaction_summary_message(s));
    }

    let mut assistant_blocks: Vec<ContentBlock> = Vec::new();
    let mut tool_results: Vec<ContentBlock> = Vec::new();
    let mut tool_attachments: Vec<ContentBlock> = Vec::new();

    for idx in indices {
        let SessionEntryKind::Item { item } = &path[idx].kind else {
            continue;
        };
        match &item.kind {
            ItemKind::UserMessage { text, images } => {
                flush_assistant(
                    &mut assistant_blocks,
                    &mut tool_results,
                    &mut tool_attachments,
                    &mut messages,
                );
                let mut blocks: Vec<ContentBlock> = Vec::new();
                for img in images {
                    blocks.push(ContentBlock::Image {
                        media_type: img.media_type.clone(),
                        data: img.data.clone(),
                    });
                }
                if !text.is_empty() || blocks.is_empty() {
                    blocks.push(ContentBlock::Text { text: text.clone() });
                }
                messages.push(Message::new(Role::User, blocks));
            }
            ItemKind::Reasoning {
                text,
                signature,
                redacted,
                model,
                ..
            } => {
                if !tool_results.is_empty() || !tool_attachments.is_empty() {
                    flush_assistant(
                        &mut assistant_blocks,
                        &mut tool_results,
                        &mut tool_attachments,
                        &mut messages,
                    );
                }
                if redacted.is_some() || !text.is_empty() || signature.is_some() {
                    assistant_blocks.push(ContentBlock::Thinking {
                        text: text.clone(),
                        signature: signature.clone(),
                        redacted: redacted.clone(),
                        model: model.clone(),
                    });
                }
            }
            ItemKind::AgentMessage { text } => {
                if !tool_results.is_empty() || !tool_attachments.is_empty() {
                    flush_assistant(
                        &mut assistant_blocks,
                        &mut tool_results,
                        &mut tool_attachments,
                        &mut messages,
                    );
                }
                if !text.trim().is_empty() {
                    assistant_blocks.push(ContentBlock::Text { text: text.clone() });
                }
            }
            ItemKind::ToolCall {
                call_id,
                name,
                arguments,
                output,
                is_error,
                images,
                ..
            } => {
                let input = if arguments.is_object() {
                    arguments.clone()
                } else {
                    Value::Object(Default::default())
                };
                assistant_blocks.push(ContentBlock::ToolUse {
                    id: call_id.clone(),
                    name: name.clone(),
                    input,
                });
                tool_results.push(ContentBlock::ToolResult {
                    tool_use_id: call_id.clone(),
                    content: output.clone().unwrap_or_else(|| "(no output)".into()),
                    is_error: *is_error,
                    name: Some(name.clone()),
                });
                for img in images {
                    tool_attachments.push(ContentBlock::Image {
                        media_type: img.media_type.clone(),
                        data: img.data.clone(),
                    });
                }
            }
            ItemKind::Compaction { .. } | ItemKind::Error { .. } => {}
        }
    }
    flush_assistant(
        &mut assistant_blocks,
        &mut tool_results,
        &mut tool_attachments,
        &mut messages,
    );
    messages
}

fn flush_assistant(
    assistant_blocks: &mut Vec<ContentBlock>,
    tool_results: &mut Vec<ContentBlock>,
    tool_attachments: &mut Vec<ContentBlock>,
    messages: &mut Vec<Message>,
) {
    if !assistant_blocks.is_empty() {
        messages.push(Message::new(
            Role::Assistant,
            std::mem::take(assistant_blocks),
        ));
    }
    if !tool_results.is_empty() || !tool_attachments.is_empty() {
        let mut combined = std::mem::take(tool_results);
        combined.extend(std::mem::take(tool_attachments));
        messages.push(Message::new(Role::User, combined));
    }
}

pub fn compaction_summary_message(summary: &str) -> Message {
    Message::user(format!(
        "<conversation_summary>\n{}\n</conversation_summary>\n\nThis is a checkpoint of the earlier conversation. Treat it as accurate context for prior turns and continue the work; do not repeat what is already complete.",
        summary.trim()
    ))
}

pub fn estimate_item_tokens(item: &Item) -> u64 {
    match &item.kind {
        ItemKind::UserMessage { text, images } => {
            estimate_tokens_text(text) + images.len() as u64 * 1_200 + 4
        }
        ItemKind::AgentMessage { text } => estimate_tokens_text(text) + 4,
        ItemKind::Reasoning {
            text, signature, ..
        } => estimate_tokens_text(text) + if signature.is_some() { 24 } else { 4 },
        ItemKind::ToolCall {
            name,
            arguments,
            output,
            images,
            ..
        } => {
            estimate_tokens_text(name)
                + estimate_tokens_text(&arguments.to_string())
                + output.as_deref().map(estimate_tokens_text).unwrap_or(0)
                + images.len() as u64 * 1_200
                + 16
        }
        ItemKind::Compaction { summary, .. } => estimate_tokens_text(summary) + 16,
        ItemKind::Error { message } => estimate_tokens_text(message) + 4,
    }
}

/// Sum estimated tokens of item entries in `path[start..end]`.
pub fn estimate_entries_range_tokens(path: &[&SessionEntry], start: usize, end: usize) -> u64 {
    let mut total = 0u64;
    for entry in &path[start.min(path.len())..end.min(path.len())] {
        if let SessionEntryKind::Item { item } = &entry.kind {
            total += estimate_item_tokens(item);
        }
    }
    total
}

/// Index of the last compaction entry on the path, if any.
pub fn last_compaction_index(path: &[&SessionEntry]) -> Option<usize> {
    path.iter()
        .rposition(|e| matches!(e.kind, SessionEntryKind::Compaction { .. }))
}

/// Choose the entry index where the kept suffix starts. The suffix always
/// begins at a user message (never splitting a tool exchange), and the latest
/// user message is always kept verbatim. Prefers the earliest user message
/// whose suffix fits within `keep_tokens`.
pub fn choose_split_index(path: &[&SessionEntry], keep_tokens: u64) -> Option<usize> {
    let last_compact = last_compaction_index(path);
    let search_from = last_compact.map(|p| p + 1).unwrap_or(0);
    let candidates: Vec<usize> = (search_from..path.len())
        .filter(|&i| match &path[i].kind {
            SessionEntryKind::Item { item } => matches!(item.kind, ItemKind::UserMessage { .. }),
            _ => false,
        })
        .collect();
    if candidates.is_empty() {
        return None;
    }
    // Only consider split points that actually fold something into the summary
    // (there must be item entries between the last compaction and the split).
    // Prefer the earliest such point whose kept suffix fits the keep budget.
    let mut last_valid: Option<usize> = None;
    for &idx in &candidates {
        if !has_compactable_history(path, idx) {
            continue;
        }
        last_valid = Some(idx);
        let suffix = estimate_entries_range_tokens(path, idx, path.len());
        if suffix <= keep_tokens {
            return Some(idx);
        }
    }
    // Even the latest user turn exceeds the keep budget: still keep it verbatim
    // and compact everything older.
    last_valid
}

/// True if there is anything before `split_idx` that would actually be folded
/// into a new summary (i.e. compaction makes progress).
pub fn has_compactable_history(path: &[&SessionEntry], split_idx: usize) -> bool {
    let last_compact = last_compaction_index(path);
    let from = last_compact.map(|p| p + 1).unwrap_or(0);
    (from..split_idx).any(|i| matches!(path[i].kind, SessionEntryKind::Item { .. }))
}

/// Format normalized messages as plain text for the summarization call.
pub fn format_messages_for_summary(messages: &[Message], max_chars: usize) -> String {
    let mut out = String::new();
    for m in messages {
        let role = match m.role {
            Role::System => "System",
            Role::User => "User",
            Role::Assistant => "Assistant",
        };
        out.push_str(&format!("### {role}\n"));
        let mut saw_tool_result = false;
        for b in &m.content {
            match b {
                ContentBlock::Text { text } => {
                    out.push_str(text.trim_end());
                    out.push('\n');
                }
                ContentBlock::Thinking { .. } => {
                    // Prior private reasoning is not needed to summarize outcomes.
                }
                ContentBlock::Image { .. } => out.push_str("[image attachment]\n"),
                ContentBlock::ToolUse { name, input, .. } => {
                    let args = ris_wire::truncate_chars(&input.to_string(), 600);
                    out.push_str(&format!("[tool call: {name}({args})]\n"));
                }
                ContentBlock::ToolResult {
                    content, is_error, ..
                } => {
                    saw_tool_result = true;
                    let body = ris_wire::truncate_chars(content.trim(), 4000);
                    out.push_str(&format!(
                        "[tool result{}]\n{}\n",
                        if *is_error { " ERROR" } else { "" },
                        body
                    ));
                }
            }
        }
        if saw_tool_result {
            // already formatted inline
        }
        out.push('\n');
    }
    truncate_middle(&out, max_chars)
}

fn truncate_middle(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        return s.to_string();
    }
    let head_n = max_chars * 2 / 5;
    let tail_n = max_chars.saturating_sub(head_n + 40);
    let head: String = s.chars().take(head_n).collect();
    let tail: String = s.chars().skip(count - tail_n).collect();
    format!(
        "{head}\n\n[... {omitted} characters omitted from the middle ...]\n\n{tail}",
        omitted = count - head_n - tail_n
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::{ContentBlock, Role};
    use crate::store::SessionEntry;
    use ris_wire::*;

    fn entry(kind: ItemKind) -> SessionEntry {
        SessionEntry::item(
            EntryId::new(),
            None,
            Item::new(kind, None).finish(ItemStatus::Completed),
        )
    }

    fn chain(entries: Vec<SessionEntry>) -> Vec<SessionEntry> {
        let mut out: Vec<SessionEntry> = Vec::new();
        for (i, mut e) in entries.into_iter().enumerate() {
            e.parent_id = if i == 0 {
                None
            } else {
                Some(out[i - 1].id.clone())
            };
            out.push(e);
        }
        out
    }

    #[test]
    fn builds_grouped_messages_with_tool_pairs_in_order() {
        let entries = chain(vec![
            entry(ItemKind::UserMessage {
                text: "read a.txt".into(),
                images: vec![],
            }),
            entry(ItemKind::Reasoning {
                text: "thinking".into(),
                signature: Some("sig".into()),
                redacted: None,
                model: None,
                duration_ms: None,
            }),
            entry(ItemKind::AgentMessage {
                text: "I'll read it.".into(),
            }),
            entry(ItemKind::ToolCall {
                call_id: CallId::from("call_1"),
                name: "read".into(),
                arguments: serde_json::json!({"path":"a.txt"}),
                output: Some("hello".into()),
                is_error: false,
                presentation: None,
                progress: None,
                duration_ms: None,
                file_changes: vec![],
                images: vec![],
            }),
            entry(ItemKind::ToolCall {
                call_id: CallId::from("call_2"),
                name: "read".into(),
                arguments: serde_json::json!({"path":"b.txt"}),
                output: Some("nope".into()),
                is_error: true,
                presentation: None,
                progress: None,
                duration_ms: None,
                file_changes: vec![],
                images: vec![],
            }),
            entry(ItemKind::AgentMessage {
                text: "Done: a says hello. b was missing.".into(),
            }),
        ]);
        let path: Vec<&SessionEntry> = entries.iter().collect();
        let msgs = build_messages(&path);
        assert_eq!(msgs.len(), 4);
        assert_eq!(msgs[0].role, Role::User);
        assert_eq!(msgs[1].role, Role::Assistant);
        assert_eq!(msgs[1].content.len(), 4); // thinking, text, tool_use, tool_use
        assert!(matches!(msgs[1].content[0], ContentBlock::Thinking { .. }));
        assert!(matches!(msgs[1].content[2], ContentBlock::ToolUse { .. }));
        assert_eq!(msgs[2].role, Role::User);
        assert_eq!(msgs[2].content.len(), 2);
        assert!(matches!(
            &msgs[2].content[1],
            ContentBlock::ToolResult { is_error: true, .. }
        ));
        assert_eq!(msgs[3].role, Role::Assistant);
        assert_eq!(msgs[3].text_content(), "Done: a says hello. b was missing.");
    }

    #[test]
    fn compaction_replays_summary_plus_kept_suffix() {
        let mut entries = chain(vec![
            entry(ItemKind::UserMessage {
                text: "old task".into(),
                images: vec![],
            }),
            entry(ItemKind::AgentMessage {
                text: "old answer".into(),
            }),
            entry(ItemKind::UserMessage {
                text: "new task".into(),
                images: vec![],
            }),
            entry(ItemKind::AgentMessage {
                text: "new answer".into(),
            }),
        ]);
        let first_kept = entries[2].id.clone();
        let comp = SessionEntry::from_compaction(
            EntryId::new(),
            Some(entries[3].id.clone()),
            ItemId::new(),
            "SUMMARY OF OLD".into(),
            Some(first_kept),
            100,
            20,
        );
        entries.push(comp);
        let path: Vec<&SessionEntry> = entries.iter().collect();
        let msgs = build_messages(&path);
        let full = msgs
            .iter()
            .map(|m| m.text_content())
            .collect::<Vec<_>>()
            .join("\n---\n");
        assert!(full.contains("SUMMARY OF OLD"));
        assert!(full.contains("new task"));
        assert!(full.contains("new answer"));
        assert!(
            !full.contains("old answer"),
            "pre-compaction raw messages should not be replayed"
        );
    }

    #[test]
    fn split_keeps_latest_user_message_and_prefers_earliest_fitting() {
        let big = "x".repeat(400); // ~106 tokens
        let entries = chain(vec![
            entry(ItemKind::UserMessage {
                text: "turn 1".into(),
                images: vec![],
            }),
            entry(ItemKind::AgentMessage { text: big.clone() }),
            entry(ItemKind::UserMessage {
                text: "turn 2".into(),
                images: vec![],
            }),
            entry(ItemKind::AgentMessage {
                text: "short".into(),
            }),
            entry(ItemKind::UserMessage {
                text: "turn 3".into(),
                images: vec![],
            }),
        ]);
        let path: Vec<&SessionEntry> = entries.iter().collect();
        // Budget small: only turn 3 fits.
        let idx = choose_split_index(&path, 15).unwrap();
        assert_eq!(idx, 4);
        // Budget for turn 2 + turn 3: starts at turn 2.
        let idx = choose_split_index(&path, 30).unwrap();
        assert_eq!(idx, 2);
        // Even a huge budget never chooses the first turn (nothing older to fold).
        let idx = choose_split_index(&path, 160).unwrap();
        assert_eq!(idx, 2);
        // Tiny budget still keeps the latest user message.
        let idx = choose_split_index(&path, 1).unwrap();
        assert_eq!(idx, 4);
        assert!(has_compactable_history(&path, 4));
        assert!(!has_compactable_history(&path, 0));
        // A large keep budget must not pick index 0 (which would fold nothing).
        assert_eq!(choose_split_index(&path, 10_000), Some(2));
    }
}
