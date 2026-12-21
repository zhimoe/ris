//! Ris core: configuration, policy, tools, context management and the
//! per-session actor runtime that powers the CLI, TUI and HTTP server.

pub mod audit;
pub mod auth;
pub mod catalog;
pub mod compaction;
pub mod config;
pub mod context;
pub mod hooks;
pub mod policy;
pub mod prompt;
pub mod redact;
mod rewind;
pub mod runtime;
mod safe_fs;
pub mod shared;
pub mod tools;
pub mod turn;

pub use config::{CliOverrides, ConfigError, RuntimeConfig, RuntimePaths};
pub use runtime::{
    AgentRuntime, EventHook, HostOptions, RuntimeBuilder, RuntimeError, SessionHandle,
};
