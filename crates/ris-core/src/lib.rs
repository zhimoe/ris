//! Ris core: model providers, sandboxing, MCP, skills, persistence,
//! configuration, policy, tools, context management and the per-session actor
//! runtime that powers the CLI, TUI and HTTP server.

pub mod audit;
pub mod auth;
pub mod catalog;
mod checkpoint;
pub mod compaction;
pub mod config;
pub mod context;
pub mod goal;
pub mod hooks;
pub mod mcp;
pub mod memory;
pub mod mentions;
pub mod policy;
pub mod prompt;
pub mod provider;
pub mod redact;
mod rewind;
pub mod runtime;
mod safe_fs;
pub mod sandbox;
pub mod schema;
pub mod shared;
pub mod shell_classify;
pub mod skills;
pub mod store;
pub mod tools;
pub mod turn;

pub use config::{CliOverrides, ConfigError, RuntimeConfig, RuntimePaths};
pub use runtime::{
    AgentRuntime, EventHook, HostOptions, RuntimeBuilder, RuntimeError, SessionHandle,
};
