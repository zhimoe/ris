use ris_wire::{CallId, Usage};
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    System,
    #[default]
    User,
    Assistant,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text {
        text: String,
    },
    /// Model reasoning. `signature` / `redacted` carry provider-authenticated
    /// replay data (Anthropic); `model` records provenance so adapters can drop
    /// thinking produced by a different model when replaying.
    Thinking {
        #[serde(default, skip_serializing_if = "String::is_empty")]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redacted: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
    },
    Image {
        media_type: String,
        data: String,
    },
    ToolUse {
        id: CallId,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: CallId,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
}

impl ContentBlock {
    pub fn text(s: impl Into<String>) -> Self {
        Self::Text { text: s.into() }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
pub struct Message {
    pub role: Role,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn new(role: Role, content: Vec<ContentBlock>) -> Self {
        Self { role, content }
    }

    pub fn system(text: impl Into<String>) -> Self {
        Self::new(Role::System, vec![ContentBlock::text(text)])
    }

    pub fn user(text: impl Into<String>) -> Self {
        Self::new(Role::User, vec![ContentBlock::text(text)])
    }

    pub fn assistant(text: impl Into<String>) -> Self {
        Self::new(Role::Assistant, vec![ContentBlock::text(text)])
    }

    pub fn is_empty(&self) -> bool {
        self.content.is_empty()
    }

    pub fn text_content(&self) -> String {
        self.content
            .iter()
            .filter_map(|b| match b {
                ContentBlock::Text { text } => Some(text.as_str()),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n")
    }
}

/// The model-facing description of a tool.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

/// A model request, fully normalized. Provider adapters translate this into
/// their wire format; the core never sees provider-specific fields.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelRequest {
    pub model: String,
    /// System prompt sections in stable order. Adapters may cache the prefix.
    #[serde(default)]
    pub system: Vec<String>,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    pub max_output_tokens: u32,
    /// Optional per-session reasoning effort override (`low`, `medium`, `high`, `max`, `off`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StopReason {
    EndTurn,
    ToolUse,
    MaxTokens,
    Refusal,
    StopSequence,
    Other,
}

/// Normalized streaming events emitted by every provider adapter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum StreamEvent {
    MessageStart {
        #[serde(default)]
        model: Option<String>,
    },
    TextDelta {
        text: String,
    },
    ThinkingDelta {
        text: String,
    },
    /// Authoritative reasoning block for a content index (signature/redacted data).
    ThinkingCompleted {
        index: u32,
        #[serde(default)]
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        redacted: Option<String>,
    },
    ToolCallStarted {
        index: u32,
        id: String,
        name: String,
    },
    ToolCallDelta {
        index: u32,
        delta: String,
    },
    ToolCallCompleted {
        index: u32,
        id: String,
        name: String,
        arguments: Value,
    },
    Usage {
        usage: Usage,
    },
    Finished {
        stop_reason: StopReason,
    },
}

/// Rough, language-aware token estimation. Used for display and compaction
/// cut planning; provider-reported usage always takes precedence.
pub fn estimate_tokens_text(text: &str) -> u64 {
    let mut cjk = 0u64;
    let mut other = 0u64;
    for ch in text.chars() {
        if is_wide_script(ch) {
            cjk += 1;
        } else {
            other += 1;
        }
    }
    ((other as f64 / 3.8).ceil() as u64).saturating_add(cjk)
}

fn is_wide_script(ch: char) -> bool {
    matches!(
        ch as u32,
        0x3040..=0x30FF
            | 0x3400..=0x9FFF
            | 0xAC00..=0xD7AF
            | 0xF900..=0xFAFF
            | 0xFF00..=0xFFEF
            | 0x20000..=0x2FA1F
    )
}

pub fn estimate_tokens_messages(system: &[String], messages: &[Message]) -> u64 {
    let mut total = 0u64;
    for s in system {
        total += estimate_tokens_text(s) + 4;
    }
    for m in messages {
        total += 4;
        for b in &m.content {
            total += match b {
                ContentBlock::Text { text } => estimate_tokens_text(text),
                ContentBlock::Thinking { text, redacted, .. } => {
                    estimate_tokens_text(text) + if redacted.is_some() { 64 } else { 0 }
                }
                ContentBlock::Image { .. } => 1_200,
                ContentBlock::ToolUse { name, input, .. } => {
                    estimate_tokens_text(name) + estimate_tokens_text(&input.to_string()) + 8
                }
                ContentBlock::ToolResult { content, .. } => estimate_tokens_text(content) + 8,
            };
        }
    }
    total
}

pub fn estimate_tokens_tools(tools: &[ToolSpec]) -> u64 {
    let mut total = 0u64;
    for t in tools {
        total += estimate_tokens_text(&t.name)
            + estimate_tokens_text(&t.description)
            + estimate_tokens_text(&t.input_schema.to_string())
            + 12;
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimates_cjk_higher_than_ascii() {
        let ascii = estimate_tokens_text("hello world this is an english sentence");
        let cjk = estimate_tokens_text("这是一段中文测试句子");
        assert!(ascii < 20);
        assert!(cjk >= 9);
    }
}
