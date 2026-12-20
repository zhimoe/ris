//! Ris's transport-neutral domain model.
//!
//! Everything shared between the runtime, model providers, stores, the TUI, the
//! HTTP server and clients lives here. No I/O, no runtime, no UI dependencies.

mod artifact;
mod command;
mod content;
mod event;
mod ids;
mod item;
mod model;
mod schema;
mod session;
mod tool;

pub use artifact::*;
pub use command::*;
pub use content::*;
pub use event::*;
pub use ids::*;
pub use item::*;
pub use model::*;
pub use schema::*;
pub use session::*;
pub use tool::*;

/// Schema version written into session files.
pub const SESSION_FORMAT_VERSION: u32 = 1;

/// Milliseconds since the Unix epoch.
pub fn now_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Truncate a string to at most `max_chars` characters, appending an ellipsis.
pub fn truncate_chars(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let take = max_chars.saturating_sub(1);
    let mut out: String = s.chars().take(take).collect();
    out.push('…');
    out
}

/// Produce a short single-line preview of arbitrary text.
pub fn preview_text(s: &str, max_chars: usize) -> String {
    let flat: String = s
        .chars()
        .map(|c| {
            if c == '\n' || c == '\r' || c == '\t' {
                ' '
            } else {
                c
            }
        })
        .collect();
    let trimmed = flat.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&trimmed, max_chars)
}
