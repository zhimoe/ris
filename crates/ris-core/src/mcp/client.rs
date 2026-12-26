use super::error::McpError;
use super::transport::Transport;
use ris_wire::InputImage;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::time::Duration;

pub const MCP_PROTOCOL_VERSION: &str = "2025-06-18";
const MAX_MCP_IMAGES_BASE64_BYTES: usize = 11_184_810; // ~8 MiB raw image data
const MAX_MCP_SERVER_INSTRUCTIONS_CHARS: usize = 4096;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpToolAnnotations {
    #[serde(default, rename = "readOnlyHint")]
    pub read_only_hint: Option<bool>,
    #[serde(default, rename = "destructiveHint")]
    pub destructive_hint: Option<bool>,
    #[serde(default, rename = "idempotentHint")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, rename = "openWorldHint")]
    pub open_world_hint: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpTool {
    pub name: String,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "inputSchema")]
    pub input_schema: Value,
    #[serde(default)]
    pub annotations: Option<McpToolAnnotations>,
    #[serde(default, rename = "outputSchema")]
    pub output_schema: Option<Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpResource {
    pub uri: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default, rename = "mimeType")]
    pub mime_type: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpPromptArgument {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub required: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct McpPrompt {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub arguments: Vec<McpPromptArgument>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct McpCallResult {
    #[serde(default)]
    pub content: Vec<Value>,
    #[serde(default, rename = "structuredContent")]
    pub structured_content: Option<Value>,
    #[serde(default, rename = "isError")]
    pub is_error: bool,
}

impl McpCallResult {
    /// Flatten content items into text suitable for the model transcript.
    pub fn to_text(&self) -> String {
        let mut parts: Vec<String> = Vec::new();
        for item in &self.content {
            match item.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                "text" => {
                    if let Some(t) = item.get("text").and_then(|t| t.as_str()) {
                        parts.push(t.to_string());
                    }
                }
                "image" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("image");
                    parts.push(format!("[image: {mime}]"));
                }
                "audio" => {
                    let mime = item
                        .get("mimeType")
                        .and_then(|m| m.as_str())
                        .unwrap_or("audio");
                    parts.push(format!("[audio: {mime}]"));
                }
                "resource" => {
                    if let Some(res) = item.get("resource") {
                        if let Some(t) = res.get("text").and_then(|t| t.as_str()) {
                            parts.push(t.to_string());
                        } else if let Some(uri) = res.get("uri").and_then(|u| u.as_str()) {
                            parts.push(format!("[resource: {uri}]"));
                        }
                    }
                }
                "resource_link" => {
                    let uri = item.get("uri").and_then(|u| u.as_str()).unwrap_or("");
                    parts.push(format!("[resource link: {uri}]"));
                }
                other => parts.push(format!("[{other} content]")),
            }
        }
        let mut text = parts.join("\n");
        if let Some(structured) = &self.structured_content {
            let s = serde_json::to_string_pretty(structured).unwrap_or_default();
            if !s.is_empty() && !text.contains(&s) {
                if !text.is_empty() {
                    text.push('\n');
                }
                text.push_str(&s);
            }
        }
        if text.is_empty() && self.is_error {
            text = "MCP tool returned an error with no content".into();
        }
        text
    }

    /// Extract supported multimodal image items (`image/png`, `image/jpeg`,
    /// `image/gif`, `image/webp`) bounded to ~8 MiB total.
    pub fn extract_images(&self) -> Vec<InputImage> {
        let mut images = Vec::new();
        let mut total_b64 = 0usize;
        for item in &self.content {
            if item.get("type").and_then(|t| t.as_str()) != Some("image") {
                continue;
            }
            let Some(mime) = item.get("mimeType").and_then(|m| m.as_str()) else {
                continue;
            };
            if !matches!(
                mime,
                "image/png" | "image/jpeg" | "image/gif" | "image/webp"
            ) {
                continue;
            }
            let Some(raw_data) = item.get("data").and_then(|d| d.as_str()) else {
                continue;
            };
            if raw_data.len() > MAX_MCP_IMAGES_BASE64_BYTES * 2 {
                continue;
            }
            let cleaned: String = raw_data.chars().filter(|c| !c.is_whitespace()).collect();
            if cleaned.is_empty() || total_b64 + cleaned.len() > MAX_MCP_IMAGES_BASE64_BYTES {
                continue;
            }
            total_b64 += cleaned.len();
            images.push(InputImage {
                media_type: mime.to_string(),
                data: cleaned,
            });
        }
        images
    }
}

pub struct McpClient {
    pub server: String,
    transport: Box<dyn Transport>,
    timeout: Duration,
    pub protocol_version: String,
    pub server_info: Value,
    pub capabilities: Value,
    pub instructions: Option<String>,
}

impl McpClient {
    /// Perform the initialize handshake and send `notifications/initialized`.
    pub async fn connect(
        server: impl Into<String>,
        transport: Box<dyn Transport>,
        timeout: Duration,
    ) -> Result<Self, McpError> {
        let server = server.into();
        let params = json!({
            "protocolVersion": MCP_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "ris", "version": env!("CARGO_PKG_VERSION")},
        });
        let res = transport.request("initialize", params, timeout).await?;
        let protocol_version = res
            .get("protocolVersion")
            .and_then(|v| v.as_str())
            .unwrap_or(MCP_PROTOCOL_VERSION)
            .to_string();
        let server_info = res.get("serverInfo").cloned().unwrap_or(Value::Null);
        let capabilities = res
            .get("capabilities")
            .cloned()
            .unwrap_or_else(|| json!({}));
        let instructions = res
            .get("instructions")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| ris_wire::truncate_chars(s, MAX_MCP_SERVER_INSTRUCTIONS_CHARS));
        transport.set_protocol_version(&protocol_version);
        transport.notify("notifications/initialized", None).await?;
        Ok(Self {
            server,
            transport,
            timeout,
            protocol_version,
            server_info,
            capabilities,
            instructions,
        })
    }

    pub async fn request(&self, method: &str, params: Value) -> Result<Value, McpError> {
        self.transport.request(method, params, self.timeout).await
    }

    pub async fn ping(&self) -> Result<(), McpError> {
        self.request("ping", json!({})).await.map(|_| ())
    }

    pub async fn list_tools(&self) -> Result<Vec<McpTool>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let res = self.request("tools/list", params).await?;
            if let Some(arr) = res.get("tools").and_then(|t| t.as_array()) {
                for v in arr {
                    if let Ok(tool) = serde_json::from_value::<McpTool>(v.clone()) {
                        out.push(tool);
                    }
                }
            }
            cursor = res
                .get("nextCursor")
                .and_then(|c| c.as_str())
                .map(str::to_string);
            if cursor.is_none() {
                break;
            }
        }
        Ok(out)
    }

    pub async fn list_resources(&self) -> Result<Vec<McpResource>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let res = self.request("resources/list", params).await?;
            if let Some(arr) = res.get("resources").and_then(|r| r.as_array()) {
                for v in arr {
                    if let Ok(r) = serde_json::from_value::<McpResource>(v.clone()) {
                        out.push(r);
                    }
                }
            }
            let next = res
                .get("nextCursor")
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        Ok(out)
    }

    pub async fn read_resource(&self, uri: &str) -> Result<Value, McpError> {
        self.request("resources/read", json!({"uri": uri})).await
    }

    pub async fn list_prompts(&self) -> Result<Vec<McpPrompt>, McpError> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..50 {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let res = self.request("prompts/list", params).await?;
            if let Some(arr) = res.get("prompts").and_then(|p| p.as_array()) {
                for v in arr {
                    if let Ok(p) = serde_json::from_value::<McpPrompt>(v.clone()) {
                        out.push(p);
                    }
                }
            }
            let next = res
                .get("nextCursor")
                .and_then(|c| c.as_str())
                .filter(|c| !c.is_empty())
                .map(str::to_string);
            if next.is_none() || next == cursor {
                break;
            }
            cursor = next;
        }
        Ok(out)
    }

    pub async fn get_prompt(&self, name: &str, arguments: Value) -> Result<Value, McpError> {
        self.request("prompts/get", json!({"name": name, "arguments": arguments}))
            .await
    }

    pub async fn call_tool(&self, name: &str, arguments: Value) -> Result<McpCallResult, McpError> {
        let args = if arguments.is_object() {
            arguments
        } else {
            json!({})
        };
        let res = self
            .request("tools/call", json!({"name": name, "arguments": args}))
            .await?;
        let parsed: McpCallResult = serde_json::from_value(res)?;
        Ok(parsed)
    }

    pub async fn close(&self) {
        self.transport.close().await;
    }
}
