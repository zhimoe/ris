use super::{PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, parse_args};
use crate::mcp::{McpManager, RegisteredMcpTool};
use crate::provider::ToolSpec;
use async_trait::async_trait;
use ris_wire::{InputImage, ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::Arc;

const MAX_MCP_OUTPUT: usize = 50_000;
const MAX_RESOURCE_IMAGE_B64: usize = 11_184_810;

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
        let images = result.extract_images();
        let pres = ToolPresentation::new(
            ToolKind::Mcp,
            format!("{}/{}", self.registered.server, self.registered.remote_name),
        );
        if result.is_error {
            Ok(ToolOutcome::error(text, pres).with_images(images))
        } else {
            Ok(ToolOutcome::ok(text, pres).with_images(images))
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
        let mut images: Vec<InputImage> = Vec::new();
        let mut total_img_b64 = 0usize;
        if let Some(contents) = raw.get("contents").and_then(|c| c.as_array()) {
            for item in contents {
                if let Some(text) = item.get("text").and_then(|t| t.as_str()) {
                    parts.push(text.to_string());
                } else if let Some(blob) = item.get("blob").and_then(|b| b.as_str()) {
                    let mime = item
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("application/octet-stream");
                    if matches!(
                        mime,
                        "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                    ) && blob.len() <= MAX_RESOURCE_IMAGE_B64 * 2
                    {
                        let cleaned: String = blob.chars().filter(|c| !c.is_whitespace()).collect();
                        if !cleaned.is_empty()
                            && total_img_b64 + cleaned.len() <= MAX_RESOURCE_IMAGE_B64
                        {
                            total_img_b64 += cleaned.len();
                            images.push(InputImage {
                                media_type: mime.to_string(),
                                data: cleaned,
                            });
                            parts.push(format!("[image resource `{uri}` ({mime})]"));
                            continue;
                        }
                    }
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
        Ok(
            ToolOutcome::ok(ris_wire::truncate_chars(&text, MAX_MCP_OUTPUT), pres)
                .with_images(images),
        )
    }
}

// ---------------------------------------------------------------------------
// mcp_list_prompts
// ---------------------------------------------------------------------------

pub struct McpListPromptsTool {
    pub manager: Arc<McpManager>,
}

#[derive(Deserialize)]
struct McpListPromptsArgs {
    #[serde(default)]
    server: Option<String>,
}

#[async_trait]
impl Tool for McpListPromptsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_list_prompts".into(),
            description: "List reusable prompt templates advertised by connected MCP servers (optionally filtered by server name). Use `mcp_get_prompt` to render a prompt.".into(),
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
            summary: format!("List MCP prompts ({srv})"),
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
        let args: McpListPromptsArgs = parse_args(&args)?;
        let list = self.manager.prompts(args.server.as_deref());
        let pres = ToolPresentation::new(ToolKind::Mcp, "List MCP prompts")
            .with_summary(format!("{} prompt(s)", list.len()));
        if list.is_empty() {
            return Ok(ToolOutcome::ok("No MCP prompts available.", pres));
        }
        let mut lines = Vec::with_capacity(list.len());
        for (server, prompt) in list {
            let arg_summary = if prompt.arguments.is_empty() {
                String::new()
            } else {
                let parts: Vec<String> = prompt
                    .arguments
                    .iter()
                    .map(|a| {
                        if a.required {
                            format!("{}*", a.name)
                        } else {
                            a.name.clone()
                        }
                    })
                    .collect();
                format!(" ({})", parts.join(", "))
            };
            let desc = prompt
                .description
                .as_deref()
                .filter(|d| !d.trim().is_empty())
                .map(|d| format!(" — {}", d.trim()))
                .unwrap_or_default();
            lines.push(format!(
                "- `{server}` · `{}`{arg_summary}{desc}",
                prompt.name
            ));
        }
        Ok(ToolOutcome::ok(lines.join("\n"), pres))
    }
}

// ---------------------------------------------------------------------------
// mcp_get_prompt
// ---------------------------------------------------------------------------

pub struct McpGetPromptTool {
    pub manager: Arc<McpManager>,
}

#[derive(Deserialize)]
struct McpGetPromptArgs {
    name: String,
    #[serde(default)]
    server: Option<String>,
    #[serde(default)]
    arguments: Value,
}

#[async_trait]
impl Tool for McpGetPromptTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "mcp_get_prompt".into(),
            description: "Retrieve and render a named MCP prompt template (discover prompts with `mcp_list_prompts`). `server` is optional when the prompt name is unambiguous.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "name": {"type": "string", "description": "Prompt name to fetch."},
                    "server": {"type": "string", "description": "Optional MCP server name."},
                    "arguments": {"type": "object", "description": "Optional string arguments for the prompt template."}
                },
                "required": ["name"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let name = args.get("name").and_then(|n| n.as_str()).unwrap_or("?");
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Get MCP prompt {name}"),
            target: Some(name.to_string()),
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
        let args: McpGetPromptArgs = parse_args(&args)?;
        let name = args.name.trim();
        if name.is_empty() {
            return Err(ToolError::InvalidArgs("name must not be empty".into()));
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
                .resolve_prompt_server(name)
                .map_err(|e| ToolError::Failed(e.to_string()))?,
        };
        let prompt_args = if args.arguments.is_object() {
            args.arguments
        } else {
            json!({})
        };
        let fut = self.manager.get_prompt(&server, name, prompt_args);
        let raw = tokio::select! {
            r = fut => r.map_err(|e| ToolError::Failed(format!("MCP prompt get failed: {e}")))?,
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        let mut parts: Vec<String> = Vec::new();
        let mut images: Vec<InputImage> = Vec::new();
        if let Some(desc) = raw.get("description").and_then(|d| d.as_str())
            && !desc.trim().is_empty()
        {
            parts.push(desc.trim().to_string());
        }
        if let Some(messages) = raw.get("messages").and_then(|m| m.as_array()) {
            let mut total_img_b64 = 0usize;
            for msg in messages {
                let role = msg.get("role").and_then(|r| r.as_str()).unwrap_or("");
                let content = msg.get("content");
                let text = match content {
                    Some(c) if c.get("type").and_then(|t| t.as_str()) == Some("text") => c
                        .get("text")
                        .and_then(|t| t.as_str())
                        .unwrap_or("")
                        .to_string(),
                    Some(c) if c.get("type").and_then(|t| t.as_str()) == Some("image") => {
                        let mime = c
                            .get("mimeType")
                            .and_then(|m| m.as_str())
                            .unwrap_or("image");
                        if matches!(
                            mime,
                            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
                        ) && let Some(data) = c.get("data").and_then(|d| d.as_str())
                            && data.len() <= MAX_RESOURCE_IMAGE_B64 * 2
                        {
                            let cleaned: String =
                                data.chars().filter(|ch| !ch.is_whitespace()).collect();
                            if !cleaned.is_empty()
                                && total_img_b64 + cleaned.len() <= MAX_RESOURCE_IMAGE_B64
                            {
                                total_img_b64 += cleaned.len();
                                images.push(InputImage {
                                    media_type: mime.to_string(),
                                    data: cleaned,
                                });
                            }
                        }
                        format!("[image: {mime}]")
                    }
                    Some(c) if c.get("type").and_then(|t| t.as_str()) == Some("resource") => c
                        .get("resource")
                        .and_then(|r| r.get("text").or_else(|| r.get("uri")))
                        .and_then(|v| v.as_str())
                        .unwrap_or("")
                        .to_string(),
                    Some(c) => serde_json::to_string(c).unwrap_or_default(),
                    None => String::new(),
                };
                if !text.is_empty() {
                    if role.is_empty() {
                        parts.push(text);
                    } else {
                        parts.push(format!("[{role}] {text}"));
                    }
                }
            }
        }
        let text = if parts.is_empty() {
            serde_json::to_string_pretty(&raw).unwrap_or_default()
        } else {
            parts.join("\n")
        };
        let pres = ToolPresentation::new(ToolKind::Mcp, format!("MCP prompt ({server})"))
            .with_summary(ris_wire::truncate_chars(name, 80));
        Ok(
            ToolOutcome::ok(ris_wire::truncate_chars(&text, MAX_MCP_OUTPUT), pres)
                .with_images(images),
        )
    }
}
