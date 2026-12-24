use super::error::{ProviderError, parse_retry_after};
use super::sse::SseDecoder;
use super::{
    ContentBlock, Message, ModelProvider, ModelRequest, ModelStream, Role, StopReason, StreamEvent,
    default_http_client,
};
use async_trait::async_trait;
use futures::StreamExt;
use ris_wire::{ModelInfo, Usage};
use serde_json::{Map, Value, json};
use std::collections::HashMap;

pub const DEFAULT_GEMINI_BASE_URL: &str = "https://generativelanguage.googleapis.com/v1beta";

#[derive(Clone, Debug)]
pub struct GeminiConfig {
    pub base_url: String,
    pub api_key: String,
    /// Enable thinking on Gemini thinking-capable models.
    pub thinking: bool,
    /// Optional reasoning effort (`low`, `medium`, `high`, `off`, `none`).
    pub effort: Option<String>,
    pub extra_headers: Vec<(String, String)>,
    pub models: Vec<ModelInfo>,
}

impl GeminiConfig {
    pub fn new(api_key: impl Into<String>) -> Self {
        Self {
            base_url: DEFAULT_GEMINI_BASE_URL.to_string(),
            api_key: api_key.into(),
            thinking: true,
            effort: None,
            extra_headers: Vec::new(),
            models: default_gemini_models(),
        }
    }
}

/// Mainstream Google Gemini API model catalog (context window, USD per million tokens).
pub fn default_gemini_models() -> Vec<ModelInfo> {
    fn m(
        id: &str,
        name: &str,
        input: f64,
        output: f64,
        cache_read: f64,
        reasoning: bool,
    ) -> ModelInfo {
        ModelInfo {
            id: id.to_string(),
            display_name: Some(name.to_string()),
            context_window: 1_048_576,
            max_output_tokens: 65_536,
            input_cost_per_mtok: input,
            output_cost_per_mtok: output,
            cache_read_cost_per_mtok: Some(cache_read),
            supports_reasoning: reasoning,
        }
    }
    vec![
        m("gemini-4-neon", "Gemini 4 Neon", 3.00, 15.0, 0.30, true),
        m("gemini-4-carbon", "Gemini 4 Carbon", 0.0, 0.0, 0.0, true),
        m("gemini-helium", "Gemini Helium", 0.0, 0.0, 0.0, true),
        m(
            "gemini-3.8-flash",
            "Gemini 3.8 Flash",
            0.75,
            3.75,
            0.075,
            true,
        ),
        m(
            "gemini-3.1-pro-preview",
            "Gemini 3.1 Pro Preview",
            2.00,
            12.0,
            0.20,
            true,
        ),
        m(
            "gemini-3.1-flash-lite",
            "Gemini 3.1 Flash-Lite",
            0.25,
            1.50,
            0.025,
            false,
        ),
        m(
            "gemini-3-flash-preview",
            "Gemini 3 Flash Preview",
            0.50,
            3.00,
            0.05,
            true,
        ),
    ]
}

pub struct GeminiProvider {
    id: String,
    cfg: GeminiConfig,
    client: reqwest::Client,
}

impl GeminiProvider {
    pub fn new(id: impl Into<String>, cfg: GeminiConfig) -> Self {
        Self {
            id: id.into(),
            cfg,
            client: default_http_client(),
        }
    }

    pub fn with_client(id: impl Into<String>, cfg: GeminiConfig, client: reqwest::Client) -> Self {
        Self {
            id: id.into(),
            cfg,
            client,
        }
    }

    fn endpoint(&self, model: &str) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        let model_path = if model.starts_with("models/") {
            model.to_string()
        } else {
            format!("models/{model}")
        };
        format!("{base}/{model_path}:streamGenerateContent?alt=sse")
    }

    fn models_endpoint(&self) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        format!("{base}/models")
    }
}

fn is_non_chat_gemini_model(id: &str) -> bool {
    let m = id.to_ascii_lowercase();
    m.contains("embedding")
        || m.contains("imagen")
        || m.contains("veo")
        || m.contains("lyria")
        || m.contains("-tts")
        || m == "aqa"
}

#[async_trait]
impl ModelProvider for GeminiProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "gemini"
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.cfg.models.clone()
    }

    async fn fetch_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let mut out = Vec::new();
        let mut page_token: Option<String> = None;
        for _ in 0..10 {
            let mut url = url::Url::parse(&self.models_endpoint())
                .map_err(|e| ProviderError::Other(format!("invalid models URL: {e}")))?;
            {
                let mut query = url.query_pairs_mut();
                query.append_pair("pageSize", "1000");
                if let Some(token) = &page_token {
                    query.append_pair("pageToken", token);
                }
            }
            let mut req = self.client.get(url).header("accept", "application/json");
            if !self.cfg.api_key.is_empty() {
                req = req.header("x-goog-api-key", self.cfg.api_key.as_str());
            }
            for (k, v) in &self.cfg.extra_headers {
                req = req.header(k.as_str(), v.as_str());
            }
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
            let models = body
                .get("models")
                .and_then(|v| v.as_array())
                .ok_or_else(|| ProviderError::Other("missing `models` array in /models".into()))?;
            for item in models {
                let Some(raw_name) = item.get("name").and_then(|v| v.as_str()) else {
                    continue;
                };
                let id = raw_name.strip_prefix("models/").unwrap_or(raw_name);
                if id.trim().is_empty() || is_non_chat_gemini_model(id) {
                    continue;
                }
                let supports_generate = item
                    .get("supportedGenerationMethods")
                    .and_then(|v| v.as_array())
                    .is_none_or(|methods| {
                        methods
                            .iter()
                            .any(|m| m.as_str() == Some("generateContent"))
                    });
                if !supports_generate {
                    continue;
                }
                let display_name = item
                    .get("displayName")
                    .and_then(|v| v.as_str())
                    .map(String::from);
                let input_limit = item
                    .get("inputTokenLimit")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok());
                let output_limit = item
                    .get("outputTokenLimit")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok());
                let thinking = item.get("thinking").and_then(|v| v.as_bool());

                let mut info = self
                    .cfg
                    .models
                    .iter()
                    .find(|m| m.id == id)
                    .cloned()
                    .unwrap_or_else(|| ModelInfo {
                        id: id.to_string(),
                        display_name: None,
                        context_window: 1_048_576,
                        max_output_tokens: 65_536,
                        input_cost_per_mtok: 0.0,
                        output_cost_per_mtok: 0.0,
                        cache_read_cost_per_mtok: None,
                        supports_reasoning: true,
                    });
                if let Some(dn) = display_name {
                    info.display_name = Some(dn);
                }
                if let Some(ctx) = input_limit.filter(|&n| n > 0) {
                    info.context_window = ctx;
                }
                if let Some(max_out) = output_limit.filter(|&n| n > 0) {
                    info.max_output_tokens = max_out;
                }
                if let Some(th) = thinking {
                    info.supports_reasoning = th;
                }
                out.push(info);
            }
            let next = body
                .get("nextPageToken")
                .and_then(|v| v.as_str())
                .filter(|t| !t.is_empty())
                .map(str::to_string);
            match next {
                Some(token) if page_token.as_deref() != Some(token.as_str()) => {
                    page_token = Some(token);
                }
                _ => break,
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out.dedup_by(|a, b| a.id == b.id);
        Ok(out)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let body = build_body(&self.cfg, &request);
        let mut req = self
            .client
            .post(self.endpoint(&request.model))
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        if !self.cfg.api_key.is_empty() {
            req = req.header("x-goog-api-key", self.cfg.api_key.as_str());
        }
        for (k, v) in &self.cfg.extra_headers {
            req = req.header(k.as_str(), v.as_str());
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
            let text = resp.text().await.unwrap_or_default();
            return Err(ProviderError::from_http_status(
                status.as_u16(),
                &text,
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
                            return Some((
                                vec![Err(ProviderError::Network(format!("stream error: {e}")))],
                                (bytes, decoder, state, true),
                            ));
                        }
                        None => {
                            let frames = decoder.finish();
                            let (mut events, _) = state.handle_frames(frames);
                            if !state.finished {
                                events.extend(state.finalize());
                                if !state.saw_any {
                                    events.push(Err(ProviderError::Network(
                                        "stream ended before any data".into(),
                                    )));
                                }
                                state.finished = true;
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

fn is_gemini_thinking_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    if m.contains("flash-lite") {
        return false;
    }
    m.contains("gemini-2.5")
        || m.contains("gemini-3")
        || m.contains("gemini-4")
        || m.contains("gemini-helium")
}

/// Remove JSON Schema keywords rejected by Gemini's OpenAPI-subset `parameters` schema.
fn sanitize_schema(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut out = Map::new();
            for (k, v) in map {
                if matches!(
                    k.as_str(),
                    "$schema"
                        | "$id"
                        | "$defs"
                        | "definitions"
                        | "additionalProperties"
                        | "default"
                        | "title"
                ) {
                    continue;
                }
                out.insert(k.clone(), sanitize_schema(v));
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_schema).collect()),
        other => other.clone(),
    }
}

/// Build a Google Gemini `generateContent` / `streamGenerateContent` request body.
pub fn build_body(cfg: &GeminiConfig, req: &ModelRequest) -> Value {
    let mut system_parts: Vec<String> = req
        .system
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();

    let mut conversation: Vec<&Message> = Vec::new();
    for m in &req.messages {
        if m.role == Role::System {
            let text = m.text_content();
            if !text.trim().is_empty() {
                system_parts.push(text);
            }
        } else {
            conversation.push(m);
        }
    }

    // Track call_id -> function name so ToolResult blocks can emit matching functionResponse.name.
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut contents: Vec<Value> = Vec::new();

    for msg in conversation {
        match msg.role {
            Role::System => {}
            Role::User => {
                let mut parts: Vec<Value> = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text } if !text.is_empty() => {
                            parts.push(json!({"text": text}));
                        }
                        ContentBlock::Image { media_type, data } => {
                            parts.push(json!({
                                "inlineData": {
                                    "mimeType": media_type,
                                    "data": data,
                                }
                            }));
                        }
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            is_error,
                            name,
                        } => {
                            let fn_name = name
                                .clone()
                                .or_else(|| tool_names.get(&tool_use_id.0).cloned())
                                .unwrap_or_else(|| tool_use_id.0.clone());
                            let response = if *is_error {
                                json!({"error": content})
                            } else {
                                json!({"output": content})
                            };
                            parts.push(json!({
                                "functionResponse": {
                                    "name": fn_name,
                                    "response": response,
                                }
                            }));
                        }
                        _ => {}
                    }
                }
                if parts.is_empty() {
                    parts.push(json!({"text": ""}));
                }
                contents.push(json!({"role": "user", "parts": parts}));
            }
            Role::Assistant => {
                let mut parts: Vec<Value> = Vec::new();
                let mut pending_sig: Option<String> = None;
                for block in &msg.content {
                    match block {
                        ContentBlock::Thinking {
                            signature, model, ..
                        } => {
                            let same_model =
                                model.as_deref().map(|m| m == req.model).unwrap_or(true);
                            if same_model && signature.is_some() {
                                pending_sig = signature.clone();
                            }
                        }
                        ContentBlock::Text { text } if !text.is_empty() => {
                            let mut obj = Map::new();
                            obj.insert("text".into(), json!(text));
                            if let Some(sig) = pending_sig.take() {
                                obj.insert("thoughtSignature".into(), json!(sig));
                            }
                            parts.push(Value::Object(obj));
                        }
                        ContentBlock::ToolUse { id, name, input } => {
                            tool_names.insert(id.0.clone(), name.clone());
                            let args = if input.is_object() {
                                input.clone()
                            } else {
                                json!({})
                            };
                            let mut obj = Map::new();
                            obj.insert(
                                "functionCall".into(),
                                json!({
                                    "name": name,
                                    "args": args,
                                }),
                            );
                            if let Some(sig) = pending_sig.take() {
                                obj.insert("thoughtSignature".into(), json!(sig));
                            }
                            parts.push(Value::Object(obj));
                        }
                        _ => {}
                    }
                }
                if !parts.is_empty() {
                    contents.push(json!({"role": "model", "parts": parts}));
                }
            }
        }
    }

    let mut body = Map::new();
    body.insert("contents".into(), Value::Array(contents));

    if !system_parts.is_empty() {
        body.insert(
            "systemInstruction".into(),
            json!({
                "parts": [{"text": system_parts.join("\n\n")}]
            }),
        );
    }

    let mut gen_cfg = Map::new();
    gen_cfg.insert(
        "maxOutputTokens".into(),
        json!(req.max_output_tokens.max(1)),
    );
    if is_gemini_thinking_model(&req.model) {
        let effort_raw = req
            .effort
            .as_deref()
            .or(cfg.effort.as_deref())
            .map(str::trim)
            .filter(|e| !e.is_empty())
            .map(|e| e.to_ascii_lowercase());
        let effort_off = matches!(effort_raw.as_deref(), Some("off" | "none"));
        if !cfg.thinking || effort_off {
            gen_cfg.insert("thinkingConfig".into(), json!({"thinkingBudget": 0}));
        } else {
            let mut tc = Map::new();
            tc.insert("includeThoughts".into(), json!(true));
            if let Some(eff) = effort_raw {
                let budget = match eff.as_str() {
                    "minimal" | "low" => Some(2048),
                    "medium" => Some(8192),
                    "high" | "xhigh" | "max" => Some(24576),
                    _ => None,
                };
                if let Some(b) = budget {
                    tc.insert("thinkingBudget".into(), json!(b));
                }
            }
            gen_cfg.insert("thinkingConfig".into(), Value::Object(tc));
        }
    }
    body.insert("generationConfig".into(), Value::Object(gen_cfg));

    if !req.tools.is_empty() {
        let decls: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                let mut decl = Map::new();
                decl.insert("name".into(), json!(t.name));
                decl.insert("description".into(), json!(t.description));
                if t.input_schema.is_object() {
                    decl.insert("parameters".into(), sanitize_schema(&t.input_schema));
                }
                Value::Object(decl)
            })
            .collect();
        body.insert("tools".into(), json!([{"functionDeclarations": decls}]));
    }

    Value::Object(body)
}

#[derive(Default)]
struct StreamState {
    usage: Usage,
    stop_reason: Option<StopReason>,
    saw_tool_call: bool,
    tool_counter: u32,
    thinking_text: String,
    thinking_index: u32,
    finished: bool,
    saw_any: bool,
}

impl StreamState {
    fn handle_frames(
        &mut self,
        frames: Vec<super::sse::SseFrame>,
    ) -> (Vec<Result<StreamEvent, ProviderError>>, bool) {
        let mut out = Vec::new();
        for frame in frames {
            let data = frame.data.trim();
            if data.is_empty() {
                continue;
            }
            self.saw_any = true;
            if data == "[DONE]" {
                out.extend(self.finalize());
                self.finished = true;
                return (out, true);
            }
            let v: Value = match serde_json::from_str(data) {
                Ok(v) => v,
                Err(_) => continue,
            };
            if let Some(err) = v.get("error") {
                let msg = err
                    .get("message")
                    .and_then(|m| m.as_str())
                    .map(String::from)
                    .unwrap_or_else(|| err.to_string());
                out.push(Err(ProviderError::Other(msg)));
                self.finished = true;
                return (out, true);
            }
            if let Some(u) = v.get("usageMetadata") {
                let prompt = u
                    .get("promptTokenCount")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let candidates = u
                    .get("candidatesTokenCount")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let thoughts = u
                    .get("thoughtsTokenCount")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                let cached = u
                    .get("cachedContentTokenCount")
                    .and_then(|x| x.as_u64())
                    .unwrap_or(0);
                self.usage.input_tokens = prompt.saturating_sub(cached);
                self.usage.cache_read_tokens = cached;
                self.usage.output_tokens = candidates.saturating_add(thoughts);
                self.usage.reasoning_tokens = thoughts;
            }
            if let Some(cand) = v
                .get("candidates")
                .and_then(|c| c.as_array())
                .and_then(|arr| arr.first())
            {
                if let Some(parts) = cand.pointer("/content/parts").and_then(|p| p.as_array()) {
                    for part in parts {
                        if let Some(text) = part.get("text").and_then(|t| t.as_str())
                            && !text.is_empty()
                        {
                            let is_thought = part
                                .get("thought")
                                .and_then(|b| b.as_bool())
                                .unwrap_or(false);
                            if is_thought {
                                self.thinking_text.push_str(text);
                                out.push(Ok(StreamEvent::ThinkingDelta {
                                    text: text.to_string(),
                                }));
                            } else {
                                out.push(Ok(StreamEvent::TextDelta {
                                    text: text.to_string(),
                                }));
                            }
                        }
                        if let Some(sig) = part.get("thoughtSignature").and_then(|s| s.as_str())
                            && !sig.is_empty()
                        {
                            let idx = self.thinking_index;
                            self.thinking_index += 1;
                            out.push(Ok(StreamEvent::ThinkingCompleted {
                                index: idx,
                                text: std::mem::take(&mut self.thinking_text),
                                signature: Some(sig.to_string()),
                                redacted: None,
                            }));
                        }
                        if let Some(fc) = part.get("functionCall")
                            && let Some(name) = fc.get("name").and_then(|n| n.as_str())
                        {
                            let idx = self.tool_counter;
                            self.tool_counter += 1;
                            self.saw_tool_call = true;
                            let id = fc
                                .get("id")
                                .and_then(|i| i.as_str())
                                .filter(|s| !s.is_empty())
                                .map(String::from)
                                .unwrap_or_else(|| format!("call_gemini_{}", self.tool_counter));
                            let arguments = fc.get("args").cloned().unwrap_or_else(|| json!({}));
                            out.push(Ok(StreamEvent::ToolCallStarted {
                                index: idx,
                                id: id.clone(),
                                name: name.to_string(),
                            }));
                            out.push(Ok(StreamEvent::ToolCallCompleted {
                                index: idx,
                                id,
                                name: name.to_string(),
                                arguments,
                            }));
                        }
                    }
                }
                if let Some(reason) = cand.get("finishReason").and_then(|r| r.as_str())
                    && !reason.is_empty()
                {
                    self.stop_reason = Some(match reason {
                        "MAX_TOKENS" => StopReason::MaxTokens,
                        "SAFETY" | "RECITATION" | "PROHIBITED_CONTENT" | "BLOCKLIST" | "SPII" => {
                            StopReason::Refusal
                        }
                        _ => {
                            if self.saw_tool_call {
                                StopReason::ToolUse
                            } else {
                                StopReason::EndTurn
                            }
                        }
                    });
                }
            }
        }
        (out, false)
    }

    fn finalize(&mut self) -> Vec<Result<StreamEvent, ProviderError>> {
        let mut out = Vec::new();
        if self.usage.input_tokens > 0
            || self.usage.output_tokens > 0
            || self.usage.cache_read_tokens > 0
        {
            out.push(Ok(StreamEvent::Usage { usage: self.usage }));
        }
        let stop = if self.saw_tool_call {
            StopReason::ToolUse
        } else {
            self.stop_reason.unwrap_or(StopReason::EndTurn)
        };
        out.push(Ok(StreamEvent::Finished { stop_reason: stop }));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::super::ToolSpec;
    use super::*;
    use ris_wire::CallId;

    #[test]
    fn builds_gemini_request_with_system_tools_and_tool_results() {
        let cfg = GeminiConfig::new("test-key");
        let req = ModelRequest {
            model: "gemini-2.5-pro".into(),
            system: vec!["Be concise.".into()],
            messages: vec![
                Message::user("Read a.txt"),
                Message::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::Thinking {
                            text: "plan".into(),
                            signature: Some("sig_123".into()),
                            redacted: None,
                            model: Some("gemini-2.5-pro".into()),
                        },
                        ContentBlock::ToolUse {
                            id: CallId::from("call_1"),
                            name: "read".into(),
                            input: json!({"path": "a.txt"}),
                        },
                    ],
                ),
                Message::new(
                    Role::User,
                    vec![ContentBlock::ToolResult {
                        tool_use_id: CallId::from("call_1"),
                        content: "hello".into(),
                        is_error: false,
                        name: None,
                    }],
                ),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read a file".into(),
                input_schema: json!({
                    "$schema": "http://json-schema.org/draft-07/schema#",
                    "type": "object",
                    "additionalProperties": false,
                    "properties": {"path": {"type": "string"}}
                }),
            }],
            max_output_tokens: 4096,
            effort: None,
        };
        let body = build_body(&cfg, &req);
        assert_eq!(body["systemInstruction"]["parts"][0]["text"], "Be concise.");
        assert_eq!(body["generationConfig"]["maxOutputTokens"], 4096);
        assert_eq!(
            body["generationConfig"]["thinkingConfig"]["includeThoughts"],
            true
        );
        let params = &body["tools"][0]["functionDeclarations"][0]["parameters"];
        assert!(params.get("$schema").is_none());
        assert!(params.get("additionalProperties").is_none());
        assert_eq!(
            body["contents"][1]["parts"][0]["functionCall"]["name"],
            "read"
        );
        assert_eq!(
            body["contents"][1]["parts"][0]["thoughtSignature"],
            "sig_123"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["name"],
            "read"
        );
        assert_eq!(
            body["contents"][2]["parts"][0]["functionResponse"]["response"]["output"],
            "hello"
        );
    }

    #[test]
    fn parses_gemini_sse_stream_with_thoughts_text_and_function_call() {
        let mut decoder = SseDecoder::new();
        let mut state = StreamState::default();
        let payload = concat!(
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"thinking...\",\"thought\":true}]}}]}\n\n",
            "data: {\"candidates\":[{\"content\":{\"role\":\"model\",\"parts\":[{\"text\":\"Hello!\"},{\"functionCall\":{\"name\":\"read\",\"args\":{\"path\":\"x.rs\"}},\"thoughtSignature\":\"sig_9\"}]}}]}\n\n",
            "data: {\"candidates\":[{\"finishReason\":\"STOP\"}],\"usageMetadata\":{\"promptTokenCount\":120,\"candidatesTokenCount\":15,\"thoughtsTokenCount\":5,\"cachedContentTokenCount\":20}}\n\n"
        );
        let frames = decoder.push(payload.as_bytes());
        let (mut events, _) = state.handle_frames(frames);
        events.extend(state.finalize());
        let events: Vec<StreamEvent> = events.into_iter().map(|r| r.unwrap()).collect();
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta { text } if text == "thinking..."))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::TextDelta { text } if text == "Hello!"))
        );
        assert!(events.iter().any(
            |e| matches!(e, StreamEvent::ThinkingCompleted { signature: Some(s), .. } if s == "sig_9")
        ));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::ToolCallCompleted { name, arguments, .. } if name == "read" && arguments["path"] == "x.rs")));
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Usage { usage } if usage.input_tokens == 100 && usage.cache_read_tokens == 20 && usage.output_tokens == 20)));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Finished {
                stop_reason: StopReason::ToolUse
            }
        )));
    }
}
