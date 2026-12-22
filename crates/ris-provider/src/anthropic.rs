use crate::error::{ProviderError, parse_retry_after};
use crate::sse::SseDecoder;
use crate::{ModelProvider, ModelStream, default_http_client};
use async_trait::async_trait;
use futures::StreamExt;
use ris_protocol::{
    ContentBlock, Message, ModelInfo, ModelRequest, Role, StopReason, StreamEvent, ToolSpec, Usage,
};
use serde_json::{Value, json};
use std::collections::HashMap;

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com";
const ANTHROPIC_VERSION: &str = "2026-10-21";
const FALLBACK_BETA: &str = "server-side-fallback-2026-07-01";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AnthropicAuth {
    ApiKey,
    Bearer,
}

#[derive(Clone, Debug)]
pub struct AnthropicConfig {
    pub base_url: String,
    pub api_key: String,
    pub auth: AnthropicAuth,
    /// Send adaptive thinking (`{"type":"adaptive","display":"summarized"}`).
    pub thinking: bool,
    /// Optional `output_config.effort` (low/medium/high/xhigh/max).
    pub effort: Option<String>,
    /// Enable server-side model fallback on refusal for supported first-party
    /// models. Ignored for non-first-party base URLs.
    pub refusal_fallback: bool,
    pub models: Vec<ModelInfo>,
}

impl AnthropicConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_BASE_URL.to_string(),
            api_key: api_key.into(),
            auth: AnthropicAuth::ApiKey,
            thinking: true,
            effort: None,
            refusal_fallback: true,
            models: default_anthropic_models(),
        }
    }

    fn is_first_party(&self) -> bool {
        let url = self.base_url.trim_end_matches('/');
        url == DEFAULT_BASE_URL || url.starts_with("https://api.anthropic.com")
    }
}

/// Model catalog as of 2026-12 (context window, USD per million tokens).
pub fn default_anthropic_models() -> Vec<ModelInfo> {
    fn m(
        id: &str,
        name: &str,
        ctx: u32,
        max_out: u32,
        input: f64,
        output: f64,
        cache_read: f64,
    ) -> ModelInfo {
        ModelInfo {
            id: id.to_string(),
            display_name: Some(name.to_string()),
            context_window: ctx,
            max_output_tokens: max_out,
            input_cost_per_mtok: input,
            output_cost_per_mtok: output,
            cache_read_cost_per_mtok: Some(cache_read),
            supports_reasoning: true,
        }
    }
    vec![
        m(
            "claude-opus-5-5",
            "Claude Opus 5.5",
            1_000_000,
            128_000,
            4.0,
            20.0,
            0.20,
        ),
        m(
            "claude-sonnet-5-5",
            "Claude Sonnet 5.5",
            1_000_000,
            128_000,
            2.0,
            10.0,
            0.10,
        ),
        m(
            "claude-haiku-5-5",
            "Claude Haiku 5.5",
            1_000_000,
            128_000,
            0.10,
            0.50,
            0.01,
        ),
        m(
            "claude-fable-5-2",
            "Claude Fable 5.2",
            1_000_000,
            128_000,
            8.0,
            40.0,
            0.20,
        ),
        m(
            "claude-opus-5",
            "Claude Opus 5",
            1_000_000,
            128_000,
            5.0,
            25.0,
            0.25,
        ),
        m(
            "claude-sonnet-5",
            "Claude Sonnet 5",
            1_000_000,
            128_000,
            2.0,
            10.0,
            0.10,
        ),
    ]
}

fn model_supports_adaptive_thinking(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    let families = [
        "claude-opus-5",
        "claude-sonnet-5",
        "claude-haiku-5",
        "claude-fable-5",
    ];
    if families.iter().any(|f| m.starts_with(f)) {
        return true;
    }
    [
        "claude-opus-4-6",
        "claude-opus-4-7",
        "claude-opus-4-8",
        "claude-sonnet-4-6",
    ]
    .iter()
    .any(|f| m.starts_with(f))
}

fn supports_default_fallback(model: &str) -> bool {
    matches!(
        model,
        "claude-opus-5-5"
            | "claude-opus-5"
            | "claude-sonnet-5-5"
            | "claude-fable-5-2"
            | "claude-fable-5-1"
    )
}

pub struct AnthropicProvider {
    id: String,
    cfg: AnthropicConfig,
    client: reqwest::Client,
}

impl AnthropicProvider {
    pub fn new(id: impl Into<String>, cfg: AnthropicConfig) -> Self {
        Self {
            id: id.into(),
            cfg,
            client: default_http_client(),
        }
    }

    pub fn with_client(
        id: impl Into<String>,
        cfg: AnthropicConfig,
        client: reqwest::Client,
    ) -> Self {
        Self {
            id: id.into(),
            cfg,
            client,
        }
    }

    fn endpoint(&self) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        }
    }

    fn use_fallback(&self, model: &str) -> bool {
        self.cfg.refusal_fallback && self.cfg.is_first_party() && supports_default_fallback(model)
    }
}

#[async_trait]
impl ModelProvider for AnthropicProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "anthropic"
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.cfg.models.clone()
    }

    async fn fetch_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let base = self.cfg.base_url.trim_end_matches('/');
        let url = if base.ends_with("/v1") {
            format!("{base}/models?limit=1000")
        } else {
            format!("{base}/v1/models?limit=1000")
        };
        let mut req = self
            .client
            .get(url)
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("accept", "application/json");
        req = match self.cfg.auth {
            AnthropicAuth::ApiKey => req.header("x-api-key", &self.cfg.api_key),
            AnthropicAuth::Bearer => {
                req.header("authorization", format!("Bearer {}", self.cfg.api_key))
            }
        };
        let resp = req
            .send()
            .await
            .map_err(|e| ProviderError::Network(format!("models request failed: {e}")))?;
        let status = resp.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(
                resp.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            );
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::from_http_status(
                status.as_u16(),
                &text,
                retry_after,
            ));
        }
        let body: Value = resp
            .json()
            .await
            .map_err(|e| ProviderError::Other(format!("invalid models response: {e}")))?;
        let data = body
            .get("data")
            .and_then(|v| v.as_array())
            .ok_or_else(|| ProviderError::Other("missing `data` array in /v1/models".into()))?;
        let mut out = Vec::new();
        for item in data {
            let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                continue;
            };
            if id.trim().is_empty() {
                continue;
            }
            let display_name = item
                .get("display_name")
                .and_then(|v| v.as_str())
                .map(String::from);
            let mut info = self
                .cfg
                .models
                .iter()
                .find(|m| m.id == id)
                .cloned()
                .unwrap_or_else(|| ModelInfo {
                    id: id.to_string(),
                    display_name: None,
                    context_window: 200_000,
                    max_output_tokens: 64_000,
                    input_cost_per_mtok: 0.0,
                    output_cost_per_mtok: 0.0,
                    cache_read_cost_per_mtok: None,
                    supports_reasoning: true,
                });
            if let Some(dn) = display_name {
                info.display_name = Some(dn);
            }
            out.push(info);
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out.dedup_by(|a, b| a.id == b.id);
        Ok(out)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let body = build_body(&self.cfg, &request);
        let mut req = self
            .client
            .post(self.endpoint())
            .header("content-type", "application/json")
            .header("anthropic-version", ANTHROPIC_VERSION)
            .header("accept", "text/event-stream");
        req = match self.cfg.auth {
            AnthropicAuth::ApiKey => req.header("x-api-key", &self.cfg.api_key),
            AnthropicAuth::Bearer => {
                req.header("authorization", format!("Bearer {}", self.cfg.api_key))
            }
        };
        if self.use_fallback(&request.model) {
            req = req.header("anthropic-beta", FALLBACK_BETA);
        }
        let resp = req
            .json(&body)
            .send()
            .await
            .map_err(|e| ProviderError::Network(format!("request failed: {e}")))?;

        let status = resp.status();
        if !status.is_success() {
            let retry_after = parse_retry_after(
                resp.headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok()),
            );
            let body_text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::from_http_status(
                status.as_u16(),
                &body_text,
                retry_after,
            ));
        }

        let decoder = SseDecoder::new();
        let state = StreamState::default();
        let byte_stream = resp.bytes_stream();
        let output = futures::stream::unfold(
            (byte_stream, decoder, state, false),
            |(mut bytes, mut decoder, mut state, done)| async move {
                if done {
                    return None;
                }
                loop {
                    match bytes.next().await {
                        Some(Ok(chunk)) => {
                            let frames = decoder.push(&chunk);
                            if !frames.is_empty() {
                                let (events, finished) = state.handle_frames(frames);
                                if events.is_empty() {
                                    if finished {
                                        return None;
                                    }
                                    continue;
                                }
                                return Some((events, (bytes, decoder, state, finished)));
                            }
                        }
                        Some(Err(e)) => {
                            let ev =
                                vec![Err(ProviderError::Network(format!("stream error: {e}")))];
                            return Some((ev, (bytes, decoder, state, true)));
                        }
                        None => {
                            let frames = decoder.finish();
                            let (mut events, _) = state.handle_frames(frames);
                            if !state.finished {
                                if let Some(stop) = state.stop_reason {
                                    events.push(Ok(StreamEvent::Finished { stop_reason: stop }));
                                } else if !state.saw_any_frame {
                                    events.push(Err(ProviderError::Network(
                                        "stream ended before any event".into(),
                                    )));
                                } else {
                                    events.push(Ok(StreamEvent::Finished {
                                        stop_reason: if state.tools.is_empty() {
                                            StopReason::EndTurn
                                        } else {
                                            StopReason::ToolUse
                                        },
                                    }));
                                }
                            }
                            return Some((events, (bytes, decoder, state, true)));
                        }
                    }
                }
            },
        )
        .flat_map(futures::stream::iter);
        Ok(Box::pin(output))
    }
}

/// Build the Anthropic Messages request body. Public for tests and diagnostics.
pub fn build_body(cfg: &AnthropicConfig, req: &ModelRequest) -> Value {
    let mut body = json!({
        "model": req.model,
        "max_tokens": req.max_output_tokens.max(1),
        "stream": true,
    });

    if !req.system.is_empty() {
        let non_empty: Vec<&String> = req
            .system
            .iter()
            .filter(|s| !s.trim().is_empty())
            .collect();
        let mut blocks: Vec<Value> = non_empty
            .iter()
            .map(|s| json!({"type": "text", "text": s}))
            .collect();
        // Place an ephemeral cache breakpoint on the static prefix boundary
        // (IDENTITY + Project instructions + Available skills) AND on the final
        // system block (when volatile sections follow), keeping total request
        // breakpoints <= 4 (2 system + 1 tools + 1 messages).
        if !blocks.is_empty() {
            let static_end = static_system_prefix_end(&non_empty);
            blocks[static_end]["cache_control"] = json!({"type": "ephemeral"});
            let last_idx = blocks.len() - 1;
            if last_idx != static_end {
                blocks[last_idx]["cache_control"] = json!({"type": "ephemeral"});
            }
            body["system"] = Value::Array(blocks);
        }
    }

    let messages = convert_messages(&req.messages, &req.model);
    body["messages"] = Value::Array(messages);

    if !req.tools.is_empty() {
        let mut tools = tools_to_wire(&req.tools);
        if let Some(last) = tools.last_mut() {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
        body["tools"] = Value::Array(tools);
    }

    if cfg.thinking && model_supports_adaptive_thinking(&req.model) {
        body["thinking"] = json!({"type": "adaptive", "display": "summarized"});
        if let Some(effort) =
            cfg.effort.as_deref().map(str::trim).filter(|e| {
                !e.is_empty() && !matches!(e.to_ascii_lowercase().as_str(), "off" | "none")
            })
        {
            body["output_config"] = json!({"effort": effort});
        }
    }
    if cfg.refusal_fallback && cfg.is_first_party() && supports_default_fallback(&req.model) {
        body["fallbacks"] = json!("default");
    }
    body
}

fn static_system_prefix_end(sections: &[&String]) -> usize {
    let mut end = 0usize;
    for (idx, s) in sections.iter().enumerate().skip(1) {
        let trimmed = s.trim_start();
        if trimmed.starts_with("# Project instructions")
            || trimmed.starts_with("# Available skills")
        {
            end = idx;
        } else {
            break;
        }
    }
    end
}

fn tools_to_wire(tools: &[ToolSpec]) -> Vec<Value> {
    tools
        .iter()
        .map(|t| {
            json!({
                "name": t.name,
                "description": t.description,
                "input_schema": t.input_schema,
            })
        })
        .collect()
}

/// Convert normalized messages into Anthropic's alternating message format.
fn convert_messages(messages: &[Message], current_model: &str) -> Vec<Value> {
    let mut merged: Vec<(Role, Vec<Value>)> = Vec::new();
    let mut system_notes: Vec<String> = Vec::new();

    for msg in messages {
        let mut blocks: Vec<Value> = Vec::new();
        for block in &msg.content {
            match block {
                ContentBlock::Text { text } => {
                    if msg.role == Role::System {
                        if !text.trim().is_empty() {
                            system_notes.push(text.clone());
                        }
                    } else if !text.is_empty() {
                        blocks.push(json!({"type": "text", "text": text}));
                    }
                }
                ContentBlock::Thinking {
                    text,
                    signature,
                    redacted,
                    model,
                    ..
                } => {
                    if msg.role != Role::Assistant {
                        continue;
                    }
                    if model
                        .as_deref()
                        .map(|m| m != current_model)
                        .unwrap_or(false)
                    {
                        continue;
                    }
                    if let Some(data) = redacted {
                        blocks.push(json!({"type": "redacted_thinking", "data": data}));
                    } else if let Some(sig) = signature {
                        blocks.push(json!({
                            "type": "thinking",
                            "thinking": text,
                            "signature": sig,
                        }));
                    }
                    // Unsigned thinking cannot be replayed to Anthropic; drop it.
                }
                ContentBlock::Image { media_type, data } => {
                    if msg.role == Role::User {
                        blocks.push(json!({
                            "type": "image",
                            "source": {"type": "base64", "media_type": media_type, "data": data}
                        }));
                    }
                }
                ContentBlock::ToolUse { id, name, input } => {
                    if msg.role != Role::Assistant {
                        continue;
                    }
                    let input = if input.is_object() {
                        input.clone()
                    } else {
                        json!({})
                    };
                    blocks.push(
                        json!({"type": "tool_use", "id": id.0, "name": name, "input": input}),
                    );
                }
                ContentBlock::ToolResult {
                    tool_use_id,
                    content,
                    is_error,
                    ..
                } => {
                    if msg.role != Role::User {
                        continue;
                    }
                    let mut b = json!({
                        "type": "tool_result",
                        "tool_use_id": tool_use_id.0,
                        "content": content,
                    });
                    if *is_error {
                        b["is_error"] = json!(true);
                    }
                    blocks.push(b);
                }
            }
        }
        if blocks.is_empty() {
            continue;
        }
        let role = if msg.role == Role::Assistant {
            Role::Assistant
        } else {
            Role::User
        };
        if let Some((last_role, last_blocks)) = merged.last_mut()
            && *last_role == role
        {
            last_blocks.extend(blocks);
            continue;
        }
        merged.push((role, blocks));
    }

    // Anthropic requires the first message to be from the user.
    if merged.first().map(|(r, _)| *r) == Some(Role::Assistant) {
        merged.insert(
            0,
            (
                Role::User,
                vec![json!({"type": "text", "text": "(continue)"})],
            ),
        );
    }
    if let Some((_, blocks)) = merged.last_mut()
        && let Some(last) = blocks.last_mut()
    {
        let ty = last.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(ty, "text" | "tool_result" | "image") {
            last["cache_control"] = json!({"type": "ephemeral"});
        }
    }
    // System-role blocks embedded in the message list are rare; fold them into
    // the first user message as a prefixed text block to avoid dropping them.
    if !system_notes.is_empty() {
        let note = system_notes.join("\n\n");
        if let Some((_, blocks)) = merged.first_mut() {
            blocks.insert(
                0,
                json!({"type": "text", "text": format!("[system note]\n{note}")}),
            );
        }
    }
    merged
        .into_iter()
        .map(|(role, blocks)| {
            json!({"role": if role == Role::Assistant { "assistant" } else { "user" }, "content": blocks})
        })
        .collect()
}

#[derive(Debug, Default)]
struct ToolAcc {
    id: String,
    name: String,
    initial_input: Value,
    json: String,
}

#[derive(Debug, Default)]
struct ThinkingAcc {
    text: String,
    signature: Option<String>,
    redacted: Option<String>,
    is_thinking: bool,
}

#[derive(Default)]
struct StreamState {
    usage: Usage,
    stop_reason: Option<StopReason>,
    tools: HashMap<u32, ToolAcc>,
    thinking: HashMap<u32, ThinkingAcc>,
    finished: bool,
    saw_any_frame: bool,
    model: Option<String>,
}

#[derive(Default)]
struct PartialUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
}

fn parse_usage(v: &Value) -> PartialUsage {
    PartialUsage {
        input_tokens: v.get("input_tokens").and_then(|x| x.as_u64()),
        output_tokens: v.get("output_tokens").and_then(|x| x.as_u64()),
        cache_read_input_tokens: v.get("cache_read_input_tokens").and_then(|x| x.as_u64()),
        cache_creation_input_tokens: v
            .get("cache_creation_input_tokens")
            .and_then(|x| x.as_u64()),
    }
}

impl StreamState {
    fn apply_usage(&mut self, p: PartialUsage) {
        if let Some(v) = p.input_tokens {
            self.usage.input_tokens = v;
        }
        if let Some(v) = p.output_tokens {
            self.usage.output_tokens = v;
        }
        if let Some(v) = p.cache_read_input_tokens {
            self.usage.cache_read_tokens = v;
        }
        if let Some(v) = p.cache_creation_input_tokens {
            self.usage.cache_write_tokens = v;
        }
    }

    fn handle_frames(
        &mut self,
        frames: Vec<crate::sse::SseFrame>,
    ) -> (Vec<Result<StreamEvent, ProviderError>>, bool) {
        let mut out: Vec<Result<StreamEvent, ProviderError>> = Vec::new();
        for frame in frames {
            self.saw_any_frame = true;
            let data = frame.data.trim();
            if data.is_empty() || data == "[DONE]" {
                continue;
            }
            let v: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            let ty = v
                .get("type")
                .and_then(|t| t.as_str())
                .or(frame.event.as_deref())
                .unwrap_or("");
            match ty {
                "message_start" => {
                    if let Some(msg) = v.get("message") {
                        self.model = msg
                            .get("model")
                            .and_then(|m| m.as_str())
                            .map(str::to_string);
                        out.push(Ok(StreamEvent::MessageStart {
                            model: self.model.clone(),
                        }));
                        if let Some(u) = msg.get("usage") {
                            self.apply_usage(parse_usage(u));
                            out.push(Ok(StreamEvent::Usage { usage: self.usage }));
                        }
                    }
                }
                "content_block_start" => {
                    let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                    let block = v.get("content_block").cloned().unwrap_or(Value::Null);
                    match block.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "text" => {
                            if let Some(t) = block.get("text").and_then(|t| t.as_str())
                                && !t.is_empty()
                            {
                                out.push(Ok(StreamEvent::TextDelta {
                                    text: t.to_string(),
                                }));
                            }
                        }
                        "thinking" => {
                            let initial =
                                block.get("thinking").and_then(|t| t.as_str()).unwrap_or("");
                            let mut acc = ThinkingAcc {
                                is_thinking: true,
                                ..Default::default()
                            };
                            acc.text.push_str(initial);
                            self.thinking.insert(index, acc);
                        }
                        "redacted_thinking" => {
                            let data = block
                                .get("data")
                                .and_then(|d| d.as_str())
                                .unwrap_or("")
                                .to_string();
                            self.thinking.insert(
                                index,
                                ThinkingAcc {
                                    redacted: Some(data),
                                    ..Default::default()
                                },
                            );
                        }
                        "tool_use" => {
                            let id = block
                                .get("id")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string();
                            let initial = block.get("input").cloned().unwrap_or(Value::Null);
                            out.push(Ok(StreamEvent::ToolCallStarted {
                                index,
                                id: id.clone(),
                                name: name.clone(),
                            }));
                            self.tools.insert(
                                index,
                                ToolAcc {
                                    id,
                                    name,
                                    initial_input: initial,
                                    json: String::new(),
                                },
                            );
                        }
                        _ => {}
                    }
                }
                "content_block_delta" => {
                    let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                    let delta = v.get("delta").cloned().unwrap_or(Value::Null);
                    match delta.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(|t| t.as_str())
                                && !t.is_empty()
                            {
                                out.push(Ok(StreamEvent::TextDelta {
                                    text: t.to_string(),
                                }));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = delta.get("thinking").and_then(|t| t.as_str())
                                && !t.is_empty()
                            {
                                if let Some(acc) = self.thinking.get_mut(&index) {
                                    acc.text.push_str(t);
                                }
                                out.push(Ok(StreamEvent::ThinkingDelta {
                                    text: t.to_string(),
                                }));
                            }
                        }
                        "signature_delta" => {
                            if let Some(sig) = delta.get("signature").and_then(|t| t.as_str())
                                && let Some(acc) = self.thinking.get_mut(&index)
                            {
                                acc.signature.get_or_insert_with(String::new).push_str(sig);
                            }
                        }
                        "input_json_delta" => {
                            if let Some(pj) = delta.get("partial_json").and_then(|t| t.as_str()) {
                                if let Some(tool) = self.tools.get_mut(&index) {
                                    tool.json.push_str(pj);
                                }
                                out.push(Ok(StreamEvent::ToolCallDelta {
                                    index,
                                    delta: pj.to_string(),
                                }));
                            }
                        }
                        _ => {}
                    }
                }
                "content_block_stop" => {
                    let index = v.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as u32;
                    if let Some(acc) = self.thinking.remove(&index)
                        && (acc.is_thinking || acc.redacted.is_some())
                    {
                        out.push(Ok(StreamEvent::ThinkingCompleted {
                            index,
                            text: acc.text,
                            signature: acc.signature,
                            redacted: acc.redacted,
                        }));
                    }
                    if let Some(tool) = self.tools.remove(&index) {
                        let (arguments, _parse_err) = finalize_tool_input(&tool);
                        out.push(Ok(StreamEvent::ToolCallCompleted {
                            index,
                            id: tool.id,
                            name: tool.name,
                            arguments,
                        }));
                    }
                }
                "message_delta" => {
                    if let Some(u) = v.get("usage") {
                        self.apply_usage(parse_usage(u));
                        out.push(Ok(StreamEvent::Usage { usage: self.usage }));
                    }
                    if let Some(delta) = v.get("delta")
                        && let Some(sr) = delta.get("stop_reason").and_then(|s| s.as_str())
                    {
                        self.stop_reason = Some(match sr {
                            "end_turn" => StopReason::EndTurn,
                            "tool_use" => StopReason::ToolUse,
                            "max_tokens" => StopReason::MaxTokens,
                            "refusal" => StopReason::Refusal,
                            "stop_sequence" => StopReason::StopSequence,
                            "pause_turn" => StopReason::Other,
                            _ => StopReason::Other,
                        });
                    }
                }
                "message_stop" => {
                    out.push(Ok(StreamEvent::Finished {
                        stop_reason: self.stop_reason.unwrap_or(StopReason::EndTurn),
                    }));
                    self.finished = true;
                    return (out, true);
                }
                "error" => {
                    let err = v.get("error").cloned().unwrap_or(Value::Null);
                    let etype = err.get("type").and_then(|s| s.as_str()).unwrap_or("");
                    let message = err
                        .get("message")
                        .and_then(|s| s.as_str())
                        .unwrap_or("unknown provider error")
                        .to_string();
                    let pe = match etype {
                        "overloaded_error" => ProviderError::Server {
                            status: 529,
                            message,
                        },
                        "rate_limit_error" => ProviderError::RateLimited {
                            message,
                            retry_after_ms: None,
                        },
                        "authentication_error" | "permission_error" => {
                            ProviderError::Authentication(message)
                        }
                        "invalid_request_error" => {
                            let lower = message.to_ascii_lowercase();
                            if lower.contains("prompt is too long") || lower.contains("context") {
                                ProviderError::ContextLengthExceeded(message)
                            } else {
                                ProviderError::InvalidRequest(message)
                            }
                        }
                        "api_error" => ProviderError::Server {
                            status: 500,
                            message,
                        },
                        _ => ProviderError::Other(format!("{etype}: {message}")),
                    };
                    out.push(Err(pe));
                    self.finished = true;
                    return (out, true);
                }
                "ping" => {}
                _ => {}
            }
        }
        (out, self.finished)
    }
}

fn finalize_tool_input(tool: &ToolAcc) -> (Value, Option<String>) {
    if !tool.json.trim().is_empty() {
        match serde_json::from_str::<Value>(&tool.json) {
            Ok(v) if v.is_object() => (v, None),
            Ok(v) => (v, None),
            Err(e) => (Value::Null, Some(e.to_string())),
        }
    } else if tool.initial_input.is_object() {
        (tool.initial_input.clone(), None)
    } else if tool.initial_input.is_null() {
        (json!({}), None)
    } else {
        (tool.initial_input.clone(), None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sse::SseFrame;
    use ris_protocol::{CallId, ToolSpec};

    fn base_cfg() -> AnthropicConfig {
        let mut c = AnthropicConfig::new("test-key");
        c.refusal_fallback = false;
        c
    }

    #[test]
    fn builds_request_with_cache_breakpoints_and_tool_history() {
        let cfg = base_cfg();
        let req = ModelRequest {
            model: "claude-opus-5-5".into(),
            system: vec!["sys prompt".into()],
            messages: vec![
                Message::user("read a file"),
                Message::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::Thinking {
                            text: "let me look".into(),
                            signature: Some("sig123".into()),
                            redacted: None,
                            model: None,
                        },
                        ContentBlock::Text {
                            text: "Sure.".into(),
                        },
                        ContentBlock::ToolUse {
                            id: CallId::from("toolu_1"),
                            name: "read".into(),
                            input: json!({"path": "a.txt"}),
                        },
                    ],
                ),
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::ToolResult {
                            tool_use_id: CallId::from("toolu_1"),
                            content: "hello".into(),
                            is_error: false,
                            name: Some("read".into()),
                        },
                        ContentBlock::Text {
                            text: "now summarize".into(),
                        },
                    ],
                ),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}),
            }],
            max_output_tokens: 4096,
        };
        let body = build_body(&cfg, &req);
        assert_eq!(body["model"], "claude-opus-5-5");
        assert_eq!(body["max_tokens"], 4096);
        assert_eq!(body["stream"], true);
        assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["thinking"]["type"], "adaptive");
        assert!(body.get("temperature").is_none());
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs.len(), 3);
        assert_eq!(msgs[1]["content"][0]["type"], "thinking");
        assert_eq!(msgs[1]["content"][0]["signature"], "sig123");
        assert_eq!(msgs[1]["content"][2]["type"], "tool_use");
        assert_eq!(msgs[2]["content"][0]["type"], "tool_result");
        assert_eq!(msgs[2]["content"][0]["tool_use_id"], "toolu_1");
        assert_eq!(msgs[2]["content"][1]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn places_cache_breakpoints_on_static_prefix_and_tail_within_four_limit() {
        fn count_cache_controls(v: &Value) -> usize {
            match v {
                Value::Object(map) => {
                    let here = usize::from(map.contains_key("cache_control"));
                    here + map.values().map(count_cache_controls).sum::<usize>()
                }
                Value::Array(arr) => arr.iter().map(count_cache_controls).sum(),
                _ => 0,
            }
        }
        let cfg = base_cfg();
        let req = ModelRequest {
            model: "claude-opus-5-5".into(),
            system: vec![
                "You are Ris...".into(),
                "# Project instructions\n\nUse Rust 2024.".into(),
                "# Available skills\n\n- deploy".into(),
                "## Environment\n- Date: 2026-12-22".into(),
                "Current mode: AUTO".into(),
            ],
            messages: vec![Message::user("hello")],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read file".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_output_tokens: 1024,
        };
        let body = build_body(&cfg, &req);
        // Static prefix ends at index 2 (# Available skills), final system block is index 4.
        assert_eq!(body["system"][2]["cache_control"]["type"], "ephemeral");
        assert!(body["system"][0].get("cache_control").is_none());
        assert!(body["system"][1].get("cache_control").is_none());
        assert!(body["system"][3].get("cache_control").is_none());
        assert_eq!(body["system"][4]["cache_control"]["type"], "ephemeral");
        assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
        assert_eq!(
            body["messages"][0]["content"][0]["cache_control"]["type"],
            "ephemeral"
        );
        assert_eq!(count_cache_controls(&body), 4);
    }

    #[test]
    fn merges_consecutive_same_role_messages() {
        let msgs = convert_messages(
            &[
                Message::new(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: CallId::from("t1"),
                        content: "r".into(),
                        is_error: false,
                        name: None,
                    }],
                ),
                Message::user("steer"),
            ],
            "claude-opus-5-5",
        );
        assert_eq!(msgs.len(), 1);
        assert_eq!(msgs[0]["content"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn parses_anthropic_stream_with_thinking_tool_and_usage() {
        let mut st = StreamState::default();
        let frames: Vec<SseFrame> = [
            (Some("message_start"), r#"{"type":"message_start","message":{"model":"claude-opus-5-5","usage":{"input_tokens":10,"cache_read_input_tokens":100,"cache_creation_input_tokens":5,"output_tokens":0}}}"#),
            (Some("content_block_start"), r#"{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}"#),
            (Some("content_block_delta"), r#"{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#),
            (Some("content_block_delta"), r#"{"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"sig"}}"#),
            (Some("content_block_stop"), r#"{"type":"content_block_stop","index":0}"#),
            (Some("content_block_start"), r#"{"type":"content_block_start","index":1,"content_block":{"type":"tool_use","id":"toolu_1","name":"read","input":{}}}"#),
            (Some("content_block_delta"), r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"path\":"}}"#),
            (Some("content_block_delta"), r#"{"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"\"a.txt\"}"}}"#),
            (Some("content_block_stop"), r#"{"type":"content_block_stop","index":1}"#),
            (Some("message_delta"), r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":42}}"#),
            (Some("message_stop"), r#"{"type":"message_stop"}"#),
        ]
        .into_iter()
        .map(|(e, d)| SseFrame { event: e.map(str::to_string), data: d.to_string() })
        .collect();
        let (events, done) = st.handle_frames(frames);
        assert!(done);
        let events: Vec<StreamEvent> = events.into_iter().map(|e| e.unwrap()).collect();
        assert!(matches!(events[1], StreamEvent::Usage { usage } if usage.context_tokens() == 115));
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta { text } if text == "hmm"))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ThinkingCompleted { signature: Some(s), .. } if s == "sig"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ToolCallCompleted { arguments, .. } if arguments["path"] == "a.txt"
        )));
        assert!(matches!(
            events.last(),
            Some(StreamEvent::Finished {
                stop_reason: StopReason::ToolUse
            })
        ));
        assert_eq!(st.usage.input_tokens, 10);
        assert_eq!(st.usage.cache_read_tokens, 100);
        assert_eq!(st.usage.cache_write_tokens, 5);
        assert_eq!(st.usage.output_tokens, 42);
    }
}
