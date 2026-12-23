use serde::{Deserialize, Serialize};
use std::ops::{Add, AddAssign};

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

#[cfg(test)]
mod tests {
    use super::*;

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
