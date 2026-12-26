//! Typed ACP v1 Agent -> Client reverse JSON-RPC methods (`session/request_permission`,
//! `fs/*`, and `terminal/*`), gated by the client capabilities negotiated during `initialize`.

use super::AcpServer;
use super::protocol::{AcpError, PermissionOption, PermissionOutcome};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::BTreeMap;
use tokio_util::sync::CancellationToken;

#[derive(Clone, Debug, Default)]
#[allow(dead_code)]
pub(crate) struct TerminalCreateRequest {
    pub(crate) session_id: String,
    pub(crate) command: String,
    pub(crate) args: Vec<String>,
    pub(crate) env: BTreeMap<String, String>,
    pub(crate) cwd: Option<String>,
    pub(crate) output_byte_limit: Option<usize>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TerminalExitStatus {
    #[serde(default)]
    pub(crate) exit_code: Option<i32>,
    #[serde(default)]
    pub(crate) signal: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TerminalOutputResult {
    pub(crate) output: String,
    pub(crate) truncated: bool,
    pub(crate) exit_status: Option<TerminalExitStatus>,
}

impl AcpServer {
    /// Call ACP v1 `session/request_permission` on the connected client.
    pub(crate) async fn request_permission(
        &self,
        session_id: &str,
        tool_call: Value,
        options: &[PermissionOption],
        cancel: &CancellationToken,
    ) -> Result<PermissionOutcome, AcpError> {
        let params = json!({
            "sessionId": session_id,
            "toolCall": tool_call,
            "options": options,
        });
        let resp = self
            .call_client("session/request_permission", params, cancel)
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        Ok(parse_permission_outcome(resp.result.as_ref()))
    }

    /// Call optional ACP v1 client method `fs/read_text_file`.
    #[allow(dead_code)]
    pub(crate) async fn read_text_file(
        &self,
        session_id: &str,
        path: &str,
        line: Option<u32>,
        limit: Option<u32>,
        cancel: &CancellationToken,
    ) -> Result<String, AcpError> {
        if !self.client_capabilities().fs.read_text_file {
            return Err(AcpError::method_not_found("fs/read_text_file"));
        }
        let mut params = serde_json::Map::new();
        params.insert("sessionId".into(), Value::String(session_id.to_string()));
        params.insert("path".into(), Value::String(path.to_string()));
        if let Some(l) = line {
            params.insert("line".into(), json!(l));
        }
        if let Some(lim) = limit {
            params.insert("limit".into(), json!(lim));
        }
        let resp = self
            .call_client("fs/read_text_file", Value::Object(params), cancel)
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        Ok(resp
            .result
            .as_ref()
            .and_then(|v| v.get("content"))
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string())
    }

    /// Call optional ACP v1 client method `fs/write_text_file`.
    #[allow(dead_code)]
    pub(crate) async fn write_text_file(
        &self,
        session_id: &str,
        path: &str,
        content: &str,
        cancel: &CancellationToken,
    ) -> Result<(), AcpError> {
        if !self.client_capabilities().fs.write_text_file {
            return Err(AcpError::method_not_found("fs/write_text_file"));
        }
        let resp = self
            .call_client(
                "fs/write_text_file",
                json!({
                    "sessionId": session_id,
                    "path": path,
                    "content": content,
                }),
                cancel,
            )
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        Ok(())
    }

    /// Call optional ACP v1 client method `terminal/create`.
    #[allow(dead_code)]
    pub(crate) async fn create_terminal(
        &self,
        req: TerminalCreateRequest,
        cancel: &CancellationToken,
    ) -> Result<String, AcpError> {
        if !self.client_capabilities().terminal {
            return Err(AcpError::method_not_found("terminal/create"));
        }
        let mut params = serde_json::Map::new();
        params.insert("sessionId".into(), Value::String(req.session_id));
        params.insert("command".into(), Value::String(req.command));
        if !req.args.is_empty() {
            params.insert("args".into(), json!(req.args));
        }
        if !req.env.is_empty() {
            let env_entries: Vec<Value> = req
                .env
                .into_iter()
                .map(|(k, v)| json!({ "name": k, "value": v }))
                .collect();
            params.insert("env".into(), Value::Array(env_entries));
        }
        if let Some(cwd) = req.cwd {
            params.insert("cwd".into(), Value::String(cwd));
        }
        if let Some(lim) = req.output_byte_limit {
            params.insert("outputByteLimit".into(), json!(lim));
        }
        let resp = self
            .call_client("terminal/create", Value::Object(params), cancel)
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        let term_id = resp
            .result
            .as_ref()
            .and_then(|v| v.get("terminalId"))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| AcpError::internal("terminal/create returned empty terminalId"))?;
        Ok(term_id.to_string())
    }

    /// Call optional ACP v1 client method `terminal/output`.
    #[allow(dead_code)]
    pub(crate) async fn terminal_output(
        &self,
        session_id: &str,
        terminal_id: &str,
        cancel: &CancellationToken,
    ) -> Result<TerminalOutputResult, AcpError> {
        if !self.client_capabilities().terminal {
            return Err(AcpError::method_not_found("terminal/output"));
        }
        let resp = self
            .call_client(
                "terminal/output",
                json!({ "sessionId": session_id, "terminalId": terminal_id }),
                cancel,
            )
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        let res = resp.result.unwrap_or(Value::Null);
        let exit_status = res
            .get("exitStatus")
            .and_then(|v| serde_json::from_value::<TerminalExitStatus>(v.clone()).ok());
        Ok(TerminalOutputResult {
            output: res
                .get("output")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            truncated: res
                .get("truncated")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            exit_status,
        })
    }

    /// Call optional ACP v1 client method `terminal/wait_for_exit`.
    #[allow(dead_code)]
    pub(crate) async fn wait_for_terminal_exit(
        &self,
        session_id: &str,
        terminal_id: &str,
        cancel: &CancellationToken,
    ) -> Result<TerminalExitStatus, AcpError> {
        if !self.client_capabilities().terminal {
            return Err(AcpError::method_not_found("terminal/wait_for_exit"));
        }
        let resp = self
            .call_client(
                "terminal/wait_for_exit",
                json!({ "sessionId": session_id, "terminalId": terminal_id }),
                cancel,
            )
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        let res = resp.result.unwrap_or(Value::Null);
        Ok(serde_json::from_value(res).unwrap_or_default())
    }

    /// Call optional ACP v1 client method `terminal/kill`.
    #[allow(dead_code)]
    pub(crate) async fn kill_terminal(
        &self,
        session_id: &str,
        terminal_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), AcpError> {
        if !self.client_capabilities().terminal {
            return Err(AcpError::method_not_found("terminal/kill"));
        }
        let resp = self
            .call_client(
                "terminal/kill",
                json!({ "sessionId": session_id, "terminalId": terminal_id }),
                cancel,
            )
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        Ok(())
    }

    /// Call optional ACP v1 client method `terminal/release`.
    #[allow(dead_code)]
    pub(crate) async fn release_terminal(
        &self,
        session_id: &str,
        terminal_id: &str,
        cancel: &CancellationToken,
    ) -> Result<(), AcpError> {
        if !self.client_capabilities().terminal {
            return Err(AcpError::method_not_found("terminal/release"));
        }
        let resp = self
            .call_client(
                "terminal/release",
                json!({ "sessionId": session_id, "terminalId": terminal_id }),
                cancel,
            )
            .await?;
        if let Some(err) = resp.error {
            return Err(AcpError {
                code: err.code,
                message: err.message,
                data: err.data,
            });
        }
        Ok(())
    }
}

pub(crate) fn parse_permission_outcome(result: Option<&Value>) -> PermissionOutcome {
    let Some(outcome) = result.and_then(|v| v.get("outcome")) else {
        return PermissionOutcome::Cancelled;
    };
    if let Some(s) = outcome.as_str() {
        return if s == "cancelled" {
            PermissionOutcome::Cancelled
        } else {
            PermissionOutcome::Selected {
                option_id: s.to_string(),
            }
        };
    }
    if outcome.get("outcome").and_then(Value::as_str) == Some("cancelled") {
        return PermissionOutcome::Cancelled;
    }
    if let Some(option_id) = outcome.get("optionId").and_then(Value::as_str)
        && !option_id.is_empty()
    {
        return PermissionOutcome::Selected {
            option_id: option_id.to_string(),
        };
    }
    PermissionOutcome::Cancelled
}
