//! Minimal, spec-shaped MCP client supporting stdio and Streamable HTTP.
//!
//! Scope: initialize handshake, tools/list + tools/call, resources/list + read,
//! prompts/list + get, pagination, `_meta` passthrough, and qualified tool names
//! (`mcp__<server>__<tool>`) safe for model providers.

pub mod client;
pub mod config;
pub mod error;
pub mod manager;
pub mod mock_server;
pub mod transport;

pub use client::{
    McpCallResult, McpClient, McpPrompt, McpPromptArgument, McpResource, McpTool,
    McpToolAnnotations,
};
pub use config::McpServerConfig;
pub use error::McpError;
pub use manager::{McpManager, RegisteredMcpTool, qualified_tool_name};
