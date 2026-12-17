#[derive(Debug, Clone, thiserror::Error)]
pub enum McpError {
    #[error("failed to start MCP server: {0}")]
    Spawn(String),
    #[error("transport I/O error: {0}")]
    Io(String),
    #[error("protocol error: {0}")]
    Protocol(String),
    #[error("MCP server returned error {code}: {message}")]
    Rpc { code: i64, message: String },
    #[error("HTTP error: {0}")]
    Http(String),
    #[error("request `{0}` timed out")]
    Timeout(String),
    #[error("transport for `{0}` closed")]
    TransportClosed(String),
    #[error("not connected: {0}")]
    NotConnected(String),
    #[error("unsupported: {0}")]
    Unsupported(String),
    #[error("serialization error: {0}")]
    Serde(String),
}

impl From<std::io::Error> for McpError {
    fn from(e: std::io::Error) -> Self {
        McpError::Io(e.to_string())
    }
}

impl From<serde_json::Error> for McpError {
    fn from(e: serde_json::Error) -> Self {
        McpError::Serde(e.to_string())
    }
}

/// Convert a JSON-RPC error object into an `McpError`.
pub fn rpc_error_from_value(err: &serde_json::Value) -> McpError {
    let code = err.get("code").and_then(|c| c.as_i64()).unwrap_or(-32603);
    let message = err
        .get("message")
        .and_then(|m| m.as_str())
        .unwrap_or("unknown MCP error")
        .to_string();
    McpError::Rpc { code, message }
}
