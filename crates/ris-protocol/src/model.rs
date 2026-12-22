use crate::content::{Message, Role};
use crate::tool::ToolSpec;
use serde::{Deserialize, Serialize};
use std::ops::{Add, AddAssign};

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
}

/// Token accounting. `input_tokens` is always *uncached* input; context usage
/// is `input_tokens + cache_read_tokens + cache_write_tokens`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub cache_read_tokens: u64,
    #[serde(default)]
    pub cache_write_tokens: u64,
    #[serde(default)]
    pub reasoning_tokens: u64,
}

impl Usage {
    pub fn context_tokens(&self) -> u64 {
        self.input_tokens + self.cache_read_tokens + self.cache_write_tokens
    }

    pub fn billable_input_tokens(&self) -> u64 {
        self.context_tokens()
    }
}

impl Add for Usage {
    type Output = Usage;
    fn add(self, rhs: Usage) -> Usage {
        Usage {
            input_tokens: self.input_tokens + rhs.input_tokens,
            output_tokens: self.output_tokens + rhs.output_tokens,
            cache_read_tokens: self.cache_read_tokens + rhs.cache_read_tokens,
            cache_write_tokens: self.cache_write_tokens + rhs.cache_write_tokens,
            reasoning_tokens: self.reasoning_tokens + rhs.reasoning_tokens,
        }
    }
}

impl AddAssign for Usage {
    fn add_assign(&mut self, rhs: Usage) {
        *self = *self + rhs;
    }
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
        arguments: serde_json::Value,
    },
    Usage {
        usage: Usage,
    },
    Finished {
        stop_reason: StopReason,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default)]
    pub display_name: Option<String>,
    pub context_window: u32,
    pub max_output_tokens: u32,
    #[serde(default)]
    pub input_cost_per_mtok: f64,
    #[serde(default)]
    pub output_cost_per_mtok: f64,
    #[serde(default)]
    pub cache_read_cost_per_mtok: Option<f64>,
    #[serde(default)]
    pub supports_reasoning: bool,
}

impl ModelInfo {
    pub fn simple(id: &str, context_window: u32) -> Self {
        Self {
            id: id.to_string(),
            display_name: None,
            context_window,
            max_output_tokens: 8192.min(context_window / 2),
            input_cost_per_mtok: 0.0,
            output_cost_per_mtok: 0.0,
            cache_read_cost_per_mtok: None,
            supports_reasoning: false,
        }
    }

    /// Cost in USD for one usage record.
    pub fn cost_usd(&self, usage: &Usage) -> f64 {
        let mut cost = usage.input_tokens as f64 * self.input_cost_per_mtok
            + usage.output_tokens as f64 * self.output_cost_per_mtok;
        let cache_read_price = self
            .cache_read_cost_per_mtok
            .unwrap_or(self.input_cost_per_mtok * 0.1);
        cost += usage.cache_read_tokens as f64 * cache_read_price;
        cost += usage.cache_write_tokens as f64 * self.input_cost_per_mtok * 1.25;
        cost / 1_000_000.0
    }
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
    matches!(ch as u32,
        0x3040..=0x30FF | 0x3400..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF | 0x20000..=0x2FA1F)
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
                crate::ContentBlock::Text { text } => estimate_tokens_text(text),
                crate::ContentBlock::Thinking { text, redacted, .. } => {
                    estimate_tokens_text(text) + if redacted.is_some() { 64 } else { 0 }
                }
                crate::ContentBlock::Image { .. } => 1_200,
                crate::ContentBlock::ToolUse { name, input, .. } => {
                    estimate_tokens_text(name) + estimate_tokens_text(&input.to_string()) + 8
                }
                crate::ContentBlock::ToolResult { content, .. } => {
                    estimate_tokens_text(content) + 8
                }
            };
        }
        let _ = Role::User;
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

    #[test]
    fn usage_addition_and_context() {
        let mut u = Usage::default();
        u += Usage {
            input_tokens: 10,
            output_tokens: 5,
            cache_read_tokens: 90,
            cache_write_tokens: 20,
            reasoning_tokens: 2,
        };
        assert_eq!(u.context_tokens(), 120);
        assert_eq!(u.output_tokens, 5);
    }
}
