//! ACP protocol version negotiation, JSON-RPC 2.0 framing, and ACP v1 schema types.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Major Agent Client Protocol version.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum ProtocolVersion {
    /// Stable ACP v1 wire protocol.
    V1 = 1,
    /// Reserved for future ACP v2 support (not yet implemented).
    V2 = 2,
}

impl ProtocolVersion {
    pub(crate) const MAX_SUPPORTED: Self = Self::V1;

    pub(crate) fn as_u64(self) -> u64 {
        self as u64
    }
}

/// Standard JSON-RPC 2.0 and ACP v1 error codes.
pub(crate) const ERR_PARSE: i64 = -32700;
pub(crate) const ERR_INVALID_REQUEST: i64 = -32600;
pub(crate) const ERR_METHOD_NOT_FOUND: i64 = -32601;
pub(crate) const ERR_INVALID_PARAMS: i64 = -32602;
pub(crate) const ERR_INTERNAL: i64 = -32603;
#[allow(dead_code)]
pub(crate) const ERR_AUTH_REQUIRED: i64 = -32000;
pub(crate) const ERR_RESOURCE_NOT_FOUND: i64 = -32002;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct RpcFrame {
    #[serde(default = "default_jsonrpc")]
    pub(crate) jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) id: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) method: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) params: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) error: Option<RpcError>,
}

fn default_jsonrpc() -> String {
    "2.0".to_string()
}

impl RpcFrame {
    pub(crate) fn notification(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: None,
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }

    pub(crate) fn request(id: Value, method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: Some(method.into()),
            params: Some(params),
            result: None,
            error: None,
        }
    }

    pub(crate) fn response(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id: Some(id),
            method: None,
            params: None,
            result: Some(result),
            error: None,
        }
    }

    pub(crate) fn error(id: Option<Value>, err: RpcError) -> Self {
        Self {
            jsonrpc: "2.0".to_string(),
            id,
            method: None,
            params: None,
            result: None,
            error: Some(err),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RpcError {
    pub(crate) code: i64,
    pub(crate) message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) data: Option<Value>,
}

#[derive(Clone, Debug)]
pub(crate) struct AcpError {
    pub(crate) code: i64,
    pub(crate) message: String,
    pub(crate) data: Option<Value>,
}

impl AcpError {
    pub(crate) fn invalid_params(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_INVALID_PARAMS,
            message: msg.into(),
            data: None,
        }
    }

    pub(crate) fn method_not_found(method: &str) -> Self {
        Self {
            code: ERR_METHOD_NOT_FOUND,
            message: format!("unsupported ACP method `{method}`"),
            data: None,
        }
    }

    pub(crate) fn resource_not_found(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_RESOURCE_NOT_FOUND,
            message: msg.into(),
            data: None,
        }
    }

    pub(crate) fn internal(msg: impl Into<String>) -> Self {
        Self {
            code: ERR_INTERNAL,
            message: msg.into(),
            data: None,
        }
    }

    pub(crate) fn into_rpc_error(self) -> RpcError {
        RpcError {
            code: self.code,
            message: self.message,
            data: self.data,
        }
    }
}

impl fmt::Display for AcpError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AcpError {}

/// Negotiate the client's requested `protocolVersion` against the versions
/// implemented by this server. If the client requests a higher version (e.g. 2),
/// respond with `ProtocolVersion::MAX_SUPPORTED` (`1`) so the client can proceed
/// on v1 or close the connection.
pub(crate) fn negotiate_protocol_version(raw: Option<&Value>) -> Result<ProtocolVersion, AcpError> {
    let Some(val) = raw else {
        return Ok(ProtocolVersion::V1);
    };
    if val.is_null() {
        return Ok(ProtocolVersion::V1);
    }
    let requested = if let Some(u) = val.as_u64() {
        u
    } else if let Some(i) = val.as_i64() {
        if i < 1 {
            return Err(AcpError::invalid_params("protocolVersion must be >= 1"));
        }
        i as u64
    } else {
        return Err(AcpError::invalid_params(
            "protocolVersion must be an integer",
        ));
    };
    if requested < 1 {
        return Err(AcpError::invalid_params("protocolVersion must be >= 1"));
    }
    if requested > ProtocolVersion::MAX_SUPPORTED.as_u64() {
        return Ok(ProtocolVersion::MAX_SUPPORTED);
    }
    Ok(ProtocolVersion::V1)
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientInfo {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) version: Option<String>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientFsCapabilities {
    #[serde(default)]
    pub(crate) read_text_file: bool,
    #[serde(default)]
    pub(crate) write_text_file: bool,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ClientCapabilities {
    #[serde(default)]
    pub(crate) fs: ClientFsCapabilities,
    #[serde(default)]
    pub(crate) terminal: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AgentInfo {
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    pub(crate) version: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AuthMethod {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionMode {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionModeState {
    pub(crate) current_mode_id: String,
    pub(crate) available_modes: Vec<SessionMode>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionConfigSelectOption {
    pub(crate) value: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionConfigOption {
    pub(crate) id: String,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) category: Option<String>,
    #[serde(rename = "type")]
    pub(crate) kind: String,
    pub(crate) current_value: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) options: Vec<SessionConfigSelectOption>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct SessionInfo {
    pub(crate) session_id: String,
    pub(crate) cwd: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) updated_at: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ToolCallLocation {
    pub(crate) path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line: Option<u32>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PlanEntry {
    pub(crate) content: String,
    pub(crate) priority: String,
    pub(crate) status: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailableCommandInput {
    pub(crate) hint: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct AvailableCommand {
    pub(crate) name: String,
    pub(crate) description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) input: Option<AvailableCommandInput>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct PermissionOption {
    pub(crate) option_id: String,
    pub(crate) name: String,
    pub(crate) kind: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PermissionOutcome {
    Selected { option_id: String },
    Cancelled,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct McpServerConfig {
    #[serde(default, skip_serializing_if = "Option::is_none", rename = "type")]
    pub(crate) kind: Option<String>,
    pub(crate) name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) url: Option<String>,
}
