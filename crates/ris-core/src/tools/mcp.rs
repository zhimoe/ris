use super::{PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, parse_args};
use crate::mcp::{McpManager, RegisteredMcpTool};
use crate::provider::ToolSpec;
use async_trait::async_trait;
use ris_wire::{ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_MCP_OUTPUT: usize = 50_000;

/// Wraps one remote MCP tool in the ordinary tool contract so it shares the
/// policy, approval, cancellation and presentation pipeline.
pub struct McpToolAdapter {
    pub registered: RegisteredMcpTool,
    pub manager: Arc<McpManager>,
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.registered.qualified_name.clone(),
            description: self.registered.description.clone(),
            input_schema: self.registered.input_schema.clone(),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let preview = serde_json::to_string_pretty(args)
            .ok()
            .map(|s| ris_wire::truncate_chars(&s, 1500));
        PermissionDescriptor {
            effect: ToolEffect::External,
            summary: format!(
                "MCP {}/{}",
                self.registered.server, self.registered.remote_name
            ),
            target: Some(self.registered.qualified_name.clone()),
            preview,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        self.registered.read_only_hint
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let call = self
            .manager
            .call_tool(&self.registered.qualified_name, args);
        let result = tokio::select! {
            r = call => r.map_err(|e| ToolError::Failed(format!("MCP call failed: {e}")))?,
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        let text = ris_wire::truncate_chars(&result.to_text(), MAX_MCP_OUTPUT);
        let pres = ToolPresentation::new(
            ToolKind::Mcp,
            format!("{}/{}", self.registered.server, self.registered.remote_name),
        );
        if result.is_error {
            Ok(ToolOutcome::error(text, pres))
        } else {
            Ok(ToolOutcome::ok(text, pres))
        }
    }
}

// ---------------------------------------------------------------------------
// mcp_list_resources
// ---------------------------------------------------------------------------

pub struct McpListResourcesTool {
    pub manager: Arc<McpManager>,
}

#[derive(Deserialize)]
struct McpListResourcesArgs {
    #[serde(default)]
    server: Option<String>,
}

#[async_trait]
impl Tool for McpListResourcesTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_list_resources".into(),
            description: "List read-only context resources advertised by connected MCP servers (optionally filtered by server name). Use `mcp_read_resource` to read a resource's content by URI.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "server": {"type": "string", "description": "Optional MCP server name filter."}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let srv = args.get("server").and_then(|s| s.as_str()).unwrap_or("all");
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("List MCP resources ({srv})"),
            target: Some(srv.to_string()),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let args: McpListResourcesArgs = parse_args(&args)?;
        let list = self.manager.resources(args.server.as_deref());
        let pres = ToolPresentation::new(ToolKind::Mcp, "List MCP resources")
            .with_summary(format!("{} resource(s)", list.len()));
        if list.is_empty() {
            return Ok(ToolOutcome::ok("No MCP resources available.", pres));
        }
        let mut lines = Vec::with_capacity(list.len());
        for (server, res) in list {
            let mime = res
                .mime_type
                .as_deref()
                .map(|m| format!(" [{m}]"))
                .unwrap_or_default();
            let desc = res
                .description
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .map(|d| format!(" — {}", d.trim()))
                .unwrap_or_default();
            lines.push(format!(
                "- `{server}` · `{}` ({}){mime}{desc}",
                res.uri, res.name
            ));
        }
        Ok(ToolOutcome::ok(lines.join("\n"), pres))
    }
}

// ---------------------------------------------------------------------------
// mcp_read_resource
// ---------------------------------------------------------------------------

pub struct McpReadResourceTool {
    pub manager: Arc<McpManager>,
}

#[derive(Deserialize)]
struct McpReadResourceArgs {
    uri: String,
    #[serde(default)]
    server: Option<String>,
}

#[async_trait]
impl Tool for McpReadResourceTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_read_resource".into(),
            description: "Read the contents of an MCP resource by URI (discover URIs with `mcp_list_resources`). `server` is optional when the URI uniquely matches an advertised resource.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "uri": {"type": "string", "description": "Resource URI to read."},
                    "server": {"type": "string", "description": "MCP server name (optional when URI is unambiguous)."}
                },
                "required": ["uri"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let uri = args.get("uri").and_then(|u| u.as_str()).unwrap_or("?");
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Read MCP resource {uri}"),
            target: Some(uri.to_string()),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let args: McpReadResourceArgs = parse_args(&args)?;
        let uri = args.uri.trim();
        if uri.is_empty() {
            return Err(ToolError::InvalidArgs("uri must not be empty".into()));
        }
        let server = match args
            .server
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            Some(s) => s.to_string(),
            None => self
                .manager
                .resolve_resource_server(uri)
                .map_err(|e| ToolError::Failed(e.to_string()))?,
        };
        let fut = self.manager.read_resource(&server, uri);
        let raw = tokio::select! {
            r = fut => r.map_err(|e| ToolError::Failed(format!("MCP resource read failed: {e}")))?,
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        let mut parts: Vec<String> = Vec::new();
        if let Some(contents) = raw.get("contents").and_then(|c| c.as_array()) {
            for item in contents {
                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                    parts.push(text.to_string());
                } else if let Some(blob) = item.get("blob").and_then(|b| b.as_str()) {
                    let mime = item
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("application/octet-stream");
                    parts.push(format!(
                        "[binary resource `{uri}` ({mime}, {} base64 chars)]",
                        blob.len()
                    ));
                }
            }
        }
        let text = if parts.is_empty() {
            serde_json::to_string_pretty(&raw).unwrap_or_default()
        } else {
            parts.join("\n")
        };
        let pres = ToolPresentation::new(ToolKind::Mcp, format!("MCP resource ({server})"))
            .with_summary(ris_wire::truncate_chars(uri, 80));
        Ok(ToolOutcome::ok(
            ris_wire::truncate_chars(&text, MAX_MCP_OUTPUT),
            pres,
        ))
    }
}
