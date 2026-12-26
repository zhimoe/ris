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
use std::collections::BTreeMap;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MaxTokensField {
    MaxTokens,
    MaxCompletionTokens,
}

#[derive(Clone, Debug)]
pub struct OpenAiChatConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    pub max_tokens_field: MaxTokensField,
    /// Replay accumulated reasoning as `reasoning_content` on assistant
    /// messages (required by DeepSeek/Kimi during tool-call loops).
    pub reasoning_replay: bool,
    /// Whether hybrid reasoning models should think. For DeepSeek hybrid
    /// models this maps to `thinking: {type: enabled|disabled}`; for OpenAI
    /// reasoning models it gates `reasoning_effort`.
    pub thinking: bool,
    /// Reasoning effort (low/medium/high/xhigh/max/off) forwarded using the
    /// provider's native request field.
    pub effort: Option<String>,
    pub extra_headers: Vec<(String, String)>,
    pub models: Vec<ModelInfo>,
}

impl OpenAiChatConfig {
    pub fn new(
        base_url: impl Into<String>,
        api_key: Option<String>,
        models: Vec<ModelInfo>,
    ) -> Self {
        Self {
            base_url: base_url.into(),
            api_key,
            max_tokens_field: MaxTokensField::MaxTokens,
            reasoning_replay: false,
            thinking: true,
            effort: None,
            extra_headers: Vec::new(),
            models,
        }
    }
}

mod responses;
pub struct OpenAiChatProvider {
    responses: bool,
    id: String,
    cfg: OpenAiChatConfig,
    client: reqwest::Client,
}

impl OpenAiChatProvider {
    pub fn new(id: impl Into<String>, cfg: OpenAiChatConfig) -> Self {
        Self {
            responses: false,
            id: id.into(),
            cfg,
            client: default_http_client(),
        }
    }

    pub fn with_client(
        id: impl Into<String>,
        cfg: OpenAiChatConfig,
        client: reqwest::Client,
    ) -> Self {
        Self {
            responses: false,
            id: id.into(),
            cfg,
            client,
        }
    }

    pub fn with_responses(mut self, enabled: bool) -> Self {
        self.responses = enabled;
        self
    }

    fn endpoint(&self) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        if self.responses {
            let root = base
                .strip_suffix("/responses")
                .or_else(|| base.strip_suffix("/chat/completions"))
                .unwrap_or(base);
            return format!("{root}/responses");
        }
        if base.ends_with("/chat/completions") {
            base.to_string()
        } else {
            format!("{base}/chat/completions")
        }
    }

    fn models_endpoint(&self) -> String {
        let base = self.cfg.base_url.trim_end_matches('/');
        let base = base
            .strip_suffix("/responses")
            .or_else(|| base.strip_suffix("/chat/completions"))
            .unwrap_or(base);
        format!("{base}/models")
    }
}

fn is_non_chat_openai_model(id: &str) -> bool {
    let m = id.to_ascii_lowercase();
    m.starts_with("whisper")
        || m.starts_with("tts-")
        || m.starts_with("dall-e")
        || m.starts_with("text-embedding")
        || m.starts_with("omni-moderation")
        || m.starts_with("text-moderation")
        || m.starts_with("babbage")
        || m.starts_with("davinci")
        || m.starts_with("sora")
        || m.starts_with("gpt-image")
        || m.starts_with("chatgpt-image")
        || m.starts_with("gpt-audio")
        || m.starts_with("gpt-realtime")
        || m.contains("embedding")
        || m.contains("-transcribe")
        || m.contains("-tts")
        || m.contains("-realtime")
        || m.contains("-audio")
}

#[async_trait]
impl ModelProvider for OpenAiChatProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        if self.responses {
            "openai_responses"
        } else {
            "openai_chat"
        }
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.cfg.models.clone()
    }

    async fn fetch_models(&self) -> Result<Vec<ModelInfo>, ProviderError> {
        let is_openai = self.cfg.base_url.contains("api.openai.com");
        let default_ctx = self
            .cfg
            .models
            .first()
            .map(|m| m.context_window)
            .unwrap_or(128_000);
        let mut out = Vec::new();
        let mut after: Option<String> = None;
        for _ in 0..10 {
            let mut endpoint = self.models_endpoint();
            if let Some(cursor) = &after {
                let mut url = url::Url::parse(&endpoint)
                    .map_err(|e| ProviderError::Other(format!("invalid models URL: {e}")))?;
                url.query_pairs_mut().append_pair("after", cursor);
                endpoint = url.to_string();
            }
            let mut req = self
                .client
                .get(endpoint)
                .header("accept", "application/json");
            if let Some(key) = &self.cfg.api_key
                && !key.is_empty()
            {
                req = req.header("authorization", format!("Bearer {key}"));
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
            let data = body
                .get("data")
                .and_then(|v| v.as_array())
                .ok_or_else(|| ProviderError::Other("missing `data` array in /models".into()))?;
            let mut last_seen: Option<String> = None;
            for item in data {
                let Some(id) = item.get("id").and_then(|v| v.as_str()) else {
                    continue;
                };
                if id.trim().is_empty() {
                    continue;
                }
                last_seen = Some(id.to_string());
                if item
                    .get("shutdown_date")
                    .is_some_and(|v| !v.is_null() && v.as_str() != Some(""))
                {
                    continue;
                }
                if is_openai && is_non_chat_openai_model(id) {
                    continue;
                }
                let api_name = item
                    .get("name")
                    .and_then(|v| v.as_str())
                    .or_else(|| item.get("display_name").and_then(|v| v.as_str()))
                    .filter(|s| !s.trim().is_empty())
                    .map(str::to_string);
                let api_ctx = item
                    .get("context_window")
                    .or_else(|| item.get("context_length"))
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0);
                let api_max_out = item
                    .get("max_output_tokens")
                    .and_then(|v| v.as_u64())
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0);
                let effort = item
                    .get("effort")
                    .and_then(|v| v.get("supported_levels"))
                    .and_then(|v| v.as_array())
                    .is_some_and(|levels| !levels.is_empty());
                let api_reasoning = effort
                    || item
                        .get("thinking")
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                let ctx = api_ctx.unwrap_or(default_ctx);
                let mut info = if let Some(existing) = self.cfg.models.iter().find(|m| m.id == id) {
                    let mut info = existing.clone();
                    let configured_max = info.max_output_tokens;
                    let context = info.context_window.max(ctx);
                    crate::config::apply_openai_model_defaults(&mut info, configured_max, context);
                    info
                } else {
                    let mut info = ModelInfo::simple(id, ctx);
                    crate::config::apply_openai_model_defaults(&mut info, 0, ctx);
                    info
                };
                if let Some(name) = api_name {
                    info.display_name = Some(name);
                }
                if let Some(context) = api_ctx {
                    info.context_window = context;
                }
                if let Some(max_out) = api_max_out {
                    info.max_output_tokens = max_out;
                }
                info.supports_reasoning = info.supports_reasoning
                    || api_reasoning
                    || is_openai_reasoning_model(id)
                    || is_deepseek_thinking_model(id)
                    || id.to_ascii_lowercase().contains("reasoner");
                out.push(info);
            }
            let has_more = body
                .get("has_more")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            if !has_more {
                break;
            }
            let next = body
                .get("last_id")
                .and_then(|v| v.as_str())
                .filter(|id| !id.is_empty())
                .map(str::to_string)
                .or(last_seen);
            match next {
                Some(cursor) if after.as_deref() != Some(cursor.as_str()) => {
                    after = Some(cursor);
                }
                _ => break,
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out.dedup_by(|a, b| a.id == b.id);
        Ok(out)
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        let body = if self.responses {
            responses::body(&self.cfg, &request)
        } else {
            build_body(&self.cfg, &request)
        };
        let mut req = self
            .client
            .post(self.endpoint())
            .header("content-type", "application/json")
            .header("accept", "text/event-stream");
        if let Some(key) = &self.cfg.api_key
            && !key.is_empty()
        {
            req = req.header("authorization", format!("Bearer {key}"));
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
        let state = StreamState {
            responses: self.responses,
            ..Default::default()
        };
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
                            if state.responses && !state.finished {
                                events.push(Err(ProviderError::Network(
                                    "Responses stream ended before completion".into(),
                                )));
                            } else if !state.finished {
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

/// DeepSeek hybrid-reasoning models accept `thinking` + `reasoning_effort`;
/// legacy `deepseek-chat` / `deepseek-reasoner` aliases do not.
fn is_deepseek_thinking_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.contains("deepseek-flash") || m.contains("deepseek-v4")
}

/// OpenAI reasoning model families that accept `reasoning_effort` on Chat Completions.
fn is_openai_reasoning_model(model: &str) -> bool {
    let m = model.to_ascii_lowercase();
    m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("gpt-5")
        || m.starts_with("gpt5")
        || m.starts_with("gpt-6")
        || m.starts_with("gpt6")
}

fn normalize_reasoning_effort(effort: &str) -> Option<String> {
    let e = effort.trim().to_ascii_lowercase();
    match e.as_str() {
        "" | "off" | "none" => None,
        "minimal" | "low" | "medium" | "high" => Some(e),
        "xhigh" | "max" => Some("high".to_string()),
        other => Some(other.to_string()),
    }
}

/// Build an OpenAI Chat Completions request body.
pub fn build_body(cfg: &OpenAiChatConfig, req: &ModelRequest) -> Value {
    let mut system_parts: Vec<String> = req
        .system
        .iter()
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .collect();
    let mut messages: Vec<Value> = Vec::new();

    // Role::System blocks inside the normalized transcript fold into the system prompt.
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
    if !system_parts.is_empty() {
        messages.push(json!({"role": "system", "content": system_parts.join("\n\n")}));
    }

    for msg in conversation {
        match msg.role {
            Role::System => {}
            Role::User => {
                let mut tool_msgs: Vec<Value> = Vec::new();
                let mut text_parts: Vec<String> = Vec::new();
                let mut images: Vec<&ContentBlock> = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::ToolResult {
                            tool_use_id,
                            content,
                            ..
                        } => {
                            tool_msgs.push(json!({
                                "role": "tool",
                                "tool_call_id": tool_use_id.0,
                                "content": content,
                            }));
                        }
                        ContentBlock::Text { text } => text_parts.push(text.clone()),
                        ContentBlock::Image { .. } => images.push(block),
                        _ => {}
                    }
                }
                messages.extend(tool_msgs);
                if !images.is_empty() {
                    let mut parts: Vec<Value> = Vec::new();
                    let joined = text_parts.join("\n");
                    if !joined.is_empty() {
                        parts.push(json!({"type": "text", "text": joined}));
                    }
                    for img in images {
                        if let ContentBlock::Image { media_type, data } = img {
                            parts.push(json!({
                                "type": "image_url",
                                "image_url": {"url": format!("data:{media_type};base64,{data}")}
                            }));
                        }
                    }
                    messages.push(json!({"role": "user", "content": parts}));
                } else if !text_parts.is_empty() || msg.content.is_empty() {
                    messages.push(json!({"role": "user", "content": text_parts.join("\n")}));
                }
            }
            Role::Assistant => {
                let mut text = String::new();
                let mut reasoning = String::new();
                let mut tool_calls: Vec<Value> = Vec::new();
                for block in &msg.content {
                    match block {
                        ContentBlock::Text { text: t } => {
                            if !text.is_empty() {
                                text.push('\n');
                            }
                            text.push_str(t);
                        }
                        ContentBlock::Thinking {
                            text: t,
                            redacted,
                            model,
                            ..
                        } => {
                            let same_model =
                                model.as_deref().map(|m| m == req.model).unwrap_or(true);
                            if redacted.is_none() && !t.is_empty() && same_model {
                                if !reasoning.is_empty() {
                                    reasoning.push('\n');
                                }
                                reasoning.push_str(t);
                            }
                        }
                        ContentBlock::ToolUse { id, name, input } => {
                            let args = if input.is_null() {
                                "{}".to_string()
                            } else {
                                serde_json::to_string(input).unwrap_or_else(|_| "{}".into())
                            };
                            tool_calls.push(json!({
                                "id": id.0,
                                "type": "function",
                                "function": {"name": name, "arguments": args}
                            }));
                        }
                        _ => {}
                    }
                }
                let mut obj = Map::new();
                obj.insert("role".into(), json!("assistant"));
                if tool_calls.is_empty() {
                    obj.insert("content".into(), json!(text));
                } else {
                    obj.insert("tool_calls".into(), Value::Array(tool_calls));
                    if text.is_empty() {
                        obj.insert("content".into(), Value::Null);
                    } else {
                        obj.insert("content".into(), json!(text));
                    }
                }
                if cfg.reasoning_replay
                    && !reasoning.is_empty()
                    && (!is_deepseek_thinking_model(&req.model) || !req.tools.is_empty())
                {
                    obj.insert("reasoning_content".into(), json!(reasoning));
                }
                messages.push(Value::Object(obj));
            }
        }
    }

    let mut body = Map::new();
    body.insert("model".into(), json!(req.model));
    body.insert("messages".into(), Value::Array(messages));
    body.insert("stream".into(), json!(true));
    body.insert("stream_options".into(), json!({"include_usage": true}));
    let max_key = match cfg.max_tokens_field {
        MaxTokensField::MaxTokens => "max_tokens",
        MaxTokensField::MaxCompletionTokens => "max_completion_tokens",
    };
    body.insert(max_key.into(), json!(req.max_output_tokens.max(1)));
    // Reasoning controls: DeepSeek hybrid models use thinking + reasoning_effort;
    // OpenAI reasoning models use reasoning_effort; other models get neither.
    let effort_raw = req
        .effort
        .as_deref()
        .or(cfg.effort.as_deref())
        .map(str::trim)
        .filter(|e| !e.is_empty());
    let effort_off = effort_raw
        .map(|e| matches!(e.to_ascii_lowercase().as_str(), "off" | "none"))
        .unwrap_or(false);
    if is_deepseek_thinking_model(&req.model) {
        if !cfg.thinking || effort_off {
            body.insert("thinking".into(), json!({"type": "disabled"}));
        } else {
            body.insert("thinking".into(), json!({"type": "enabled"}));
            if let Some(eff) = effort_raw.and_then(normalize_reasoning_effort) {
                body.insert("reasoning_effort".into(), json!(eff));
            }
        }
    } else if is_openai_reasoning_model(&req.model)
        && cfg.thinking
        && !effort_off
        && let Some(eff) = effort_raw.and_then(normalize_reasoning_effort)
    {
        body.insert("reasoning_effort".into(), json!(eff));
    }
    if !req.tools.is_empty() {
        let tools: Vec<Value> = req
            .tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.input_schema,
                    }
                })
            })
            .collect();
        body.insert("tools".into(), Value::Array(tools));
    }
    Value::Object(body)
}

#[derive(Debug, Default)]
struct ToolAcc {
    id: String,
    name: String,
    args: String,
    started: bool,
}

#[derive(Default)]
struct StreamState {
    responses: bool,
    usage: Usage,
    stop_reason: Option<StopReason>,
    tools: BTreeMap<u32, ToolAcc>,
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
            if self.responses {
                if let Err(e) = self.response_event(data, &mut out) {
                    out.push(Err(e));
                    self.finished = true;
                }
                if self.finished {
                    return (out, true);
                }
                continue;
            }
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
                    .or_else(|| err.as_str())
                    .unwrap_or("provider stream error")
                    .to_string();
                let code = err.get("code").and_then(|c| c.as_str()).unwrap_or("");
                let pe = classify_stream_error(code, &msg);
                out.push(Err(pe));
                self.finished = true;
                return (out, true);
            }
            if let Some(usage) = v.get("usage").filter(|u| u.is_object()) {
                self.usage = parse_usage(usage);
                out.push(Ok(StreamEvent::Usage { usage: self.usage }));
            }
            if let Some(choices) = v.get("choices").and_then(|c| c.as_array()) {
                for choice in choices {
                    if let Some(delta) = choice.get("delta") {
                        self.handle_delta(delta, &mut out);
                    }
                    if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
                        self.stop_reason = Some(map_finish_reason(fr));
                    }
                }
            }
        }
        (out, self.finished)
    }

    fn handle_delta(&mut self, delta: &Value, out: &mut Vec<Result<StreamEvent, ProviderError>>) {
        match delta.get("content") {
            Some(Value::String(s)) if !s.is_empty() => {
                out.push(Ok(StreamEvent::TextDelta { text: s.clone() }));
            }
            Some(Value::Array(parts)) => {
                for p in parts {
                    if let Some(t) = p.get("text").and_then(|t| t.as_str())
                        && !t.is_empty()
                    {
                        out.push(Ok(StreamEvent::TextDelta {
                            text: t.to_string(),
                        }));
                    }
                }
            }
            _ => {}
        }
        for key in ["reasoning_content", "reasoning"] {
            if let Some(Value::String(r)) = delta.get(key)
                && !r.is_empty()
            {
                out.push(Ok(StreamEvent::ThinkingDelta { text: r.clone() }));
            }
        }
        if let Some(calls) = delta.get("tool_calls").and_then(|t| t.as_array()) {
            for (pos, call) in calls.iter().enumerate() {
                let index = call
                    .get("index")
                    .and_then(|i| i.as_u64())
                    .unwrap_or(pos as u64) as u32;
                let acc = self.tools.entry(index).or_default();
                if let Some(id) = call.get("id").and_then(|i| i.as_str())
                    && !acc.started
                    && acc.id.is_empty()
                {
                    acc.id = id.to_string();
                }
                if let Some(func) = call.get("function") {
                    if let Some(name) = func.get("name").and_then(|n| n.as_str())
                        && name != acc.name
                        && !acc.started
                        && !name.is_empty()
                    {
                        acc.name.push_str(name);
                    }
                    if let Some(args) = func.get("arguments").and_then(|a| a.as_str()) {
                        if !acc.started {
                            if acc.id.is_empty() {
                                acc.id = format!("call_{index}");
                            }
                            acc.started = true;
                            out.push(Ok(StreamEvent::ToolCallStarted {
                                index,
                                id: acc.id.clone(),
                                name: acc.name.clone(),
                            }));
                        }
                        acc.args.push_str(args);
                        out.push(Ok(StreamEvent::ToolCallDelta {
                            index,
                            delta: args.to_string(),
                        }));
                    }
                }
            }
        }
    }

    fn finalize(&mut self) -> Vec<Result<StreamEvent, ProviderError>> {
        if self.finished {
            return Vec::new();
        }
        let mut out = Vec::new();
        let tools = std::mem::take(&mut self.tools);
        let had_tools = !tools.is_empty();
        for (index, acc) in tools {
            let id = if acc.id.is_empty() {
                format!("call_{index}")
            } else {
                acc.id.clone()
            };
            let name = if acc.name.is_empty() {
                "unknown".to_string()
            } else {
                acc.name.clone()
            };
            if !acc.started {
                out.push(Ok(StreamEvent::ToolCallStarted {
                    index,
                    id: id.clone(),
                    name: name.clone(),
                }));
            }
            let arguments = if acc.args.trim().is_empty() {
                json!({})
            } else {
                match serde_json::from_str::<Value>(&acc.args) {
                    Ok(v) => v,
                    Err(_) => Value::Null,
                }
            };
            out.push(Ok(StreamEvent::ToolCallCompleted {
                index,
                id,
                name,
                arguments,
            }));
        }
        let stop = self.stop_reason.unwrap_or(if had_tools {
            StopReason::ToolUse
        } else {
            StopReason::EndTurn
        });
        out.push(Ok(StreamEvent::Finished { stop_reason: stop }));
        self.finished = true;
        out
    }
}

fn classify_stream_error(code: &str, msg: &str) -> ProviderError {
    let c = format!("{code} {msg}").to_ascii_lowercase();
    if c.contains("rate limit") || c.contains("rate_limit") {
        ProviderError::RateLimited {
            message: msg.to_string(),
            retry_after_ms: None,
        }
    } else if c.contains("context length")
        || c.contains("context_length")
        || c.contains("maximum context")
    {
        ProviderError::ContextLengthExceeded(msg.to_string())
    } else if c.contains("invalid api key")
        || c.contains("authentication")
        || c.contains("unauthorized")
    {
        ProviderError::Authentication(msg.to_string())
    } else {
        ProviderError::Other(msg.to_string())
    }
}

fn map_finish_reason(s: &str) -> StopReason {
    match s {
        "stop" => StopReason::EndTurn,
        "tool_calls" | "function_call" => StopReason::ToolUse,
        "length" => StopReason::MaxTokens,
        "content_filter" => StopReason::Refusal,
        _ => StopReason::Other,
    }
}

/// Normalize an OpenAI usage object. `input_tokens` is always uncached input.
fn parse_usage(u: &Value) -> Usage {
    let prompt = u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
    let completion = u
        .get("completion_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let details_cached = u
        .pointer("/prompt_tokens_details/cached_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_hit = u.get("prompt_cache_hit_tokens").and_then(|v| v.as_u64());
    let cache_miss = u.get("prompt_cache_miss_tokens").and_then(|v| v.as_u64());
    let (input, cache_read) = match (cache_hit, cache_miss) {
        (Some(hit), Some(miss)) => (miss, hit),
        _ => (prompt.saturating_sub(details_cached), details_cached),
    };
    let reasoning = u
        .pointer("/completion_tokens_details/reasoning_tokens")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    Usage {
        input_tokens: input,
        output_tokens: completion,
        cache_read_tokens: cache_read,
        cache_write_tokens: 0,
        reasoning_tokens: reasoning,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ToolSpec;
    use crate::provider::sse::SseFrame;
    use ris_wire::CallId;

    fn frames(data: &[&str]) -> Vec<SseFrame> {
        data.iter()
            .map(|d| SseFrame {
                event: None,
                data: d.to_string(),
            })
            .collect()
    }

    #[test]
    fn builds_chat_request_with_tool_history_and_images() {
        let cfg = OpenAiChatConfig {
            reasoning_replay: true,
            ..OpenAiChatConfig::new("https://example.test/v1", Some("k".into()), vec![])
        };
        let req = ModelRequest {
            model: "deepseek-chat".into(),
            system: vec!["sys".into()],
            messages: vec![
                Message::user("hi"),
                Message::new(
                    Role::Assistant,
                    vec![
                        ContentBlock::Thinking {
                            text: "think".into(),
                            signature: None,
                            redacted: None,
                            model: None,
                        },
                        ContentBlock::ToolUse {
                            id: CallId::from("call_1"),
                            name: "read".into(),
                            input: json!({"path": "x"}),
                        },
                    ],
                ),
                Message::new(
                    Role::User,
                    vec![
                        ContentBlock::ToolResult {
                            tool_use_id: CallId::from("call_1"),
                            content: "data".into(),
                            is_error: false,
                            name: None,
                        },
                        ContentBlock::Text {
                            text: "go on".into(),
                        },
                        ContentBlock::Image {
                            media_type: "image/png".into(),
                            data: "AAA".into(),
                        },
                    ],
                ),
            ],
            tools: vec![ToolSpec {
                name: "read".into(),
                description: "Read".into(),
                input_schema: json!({"type": "object"}),
            }],
            max_output_tokens: 100,
            effort: None,
        };
        let body = build_body(&cfg, &req);
        let msgs = body["messages"].as_array().unwrap();
        assert_eq!(msgs[0]["role"], "system");
        assert_eq!(msgs[0]["content"], "sys");
        assert_eq!(msgs[1]["content"], "hi");
        assert_eq!(msgs[2]["role"], "assistant");
        assert_eq!(msgs[2]["reasoning_content"], "think");
        let mut plain = req.clone();
        plain.model = "deepseek-flash".into();
        plain.tools.clear();
        assert!(
            build_body(&cfg, &plain)["messages"][2]
                .get("reasoning_content")
                .is_none()
        );
        assert_eq!(
            msgs[2]["tool_calls"][0]["function"]["arguments"],
            "{\"path\":\"x\"}"
        );
        assert_eq!(msgs[3]["role"], "tool");
        assert_eq!(msgs[3]["tool_call_id"], "call_1");
        assert_eq!(msgs[4]["role"], "user");
        assert_eq!(msgs[4]["content"][0]["text"], "go on");
        assert_eq!(
            msgs[4]["content"][1]["image_url"]["url"],
            "data:image/png;base64,AAA"
        );
        assert_eq!(body["max_tokens"], 100);
        assert_eq!(body["tools"][0]["function"]["name"], "read");
        assert_eq!(body["stream_options"]["include_usage"], true);
    }

    #[test]
    fn parses_stream_text_reasoning_tool_calls_and_usage() {
        let mut st = StreamState::default();
        let chunk1 = r#"{"choices":[{"delta":{"reasoning_content":"hmm ","content":"Hel"}}]}"#;
        let chunk2 = r#"{"choices":[{"delta":{"content":"lo","tool_calls":[{"index":0,"id":"call_9","type":"function","function":{"name":"read","arguments":"{\"pa"}}]}}]}"#;
        let chunk3 = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"th\":\"a.txt\"}"}}]},"finish_reason":"tool_calls"}]}"#;
        let usage = r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":20,"prompt_tokens_details":{"cached_tokens":60},"completion_tokens_details":{"reasoning_tokens":5}}}"#;
        let (mut evs, _) = st.handle_frames(frames(&[chunk1, chunk2, chunk3, usage]));
        let (more, done) = st.handle_frames(frames(&["[DONE]"]));
        evs.extend(more);
        assert!(done);
        let evs: Vec<StreamEvent> = evs.into_iter().map(|e| e.unwrap()).collect();
        assert!(
            evs.iter()
                .any(|e| matches!(e, StreamEvent::ThinkingDelta { text } if text == "hmm "))
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, StreamEvent::TextDelta { text } if text == "Hel"))
        );
        assert!(
            evs.iter()
                .any(|e| matches!(e, StreamEvent::TextDelta { text } if text == "lo"))
        );
        assert!(evs.iter().any(|e| matches!(
            e,
            StreamEvent::ToolCallCompleted { id, name, arguments, .. }
                if id == "call_9" && name == "read" && arguments["path"] == "a.txt"
        )));
        let u = evs
            .iter()
            .find_map(|e| {
                if let StreamEvent::Usage { usage } = e {
                    Some(*usage)
                } else {
                    None
                }
            })
            .unwrap();
        assert_eq!(u.input_tokens, 40);
        assert_eq!(u.cache_read_tokens, 60);
        assert_eq!(u.output_tokens, 20);
        assert_eq!(u.reasoning_tokens, 5);
        assert_eq!(u.context_tokens(), 100);
        assert!(matches!(
            evs.last(),
            Some(StreamEvent::Finished {
                stop_reason: StopReason::ToolUse
            })
        ));
    }

    #[test]
    fn deepseek_cache_fields_are_normalized() {
        let u = parse_usage(&json!({
            "prompt_tokens": 100,
            "completion_tokens": 7,
            "prompt_cache_hit_tokens": 80,
            "prompt_cache_miss_tokens": 20
        }));
        assert_eq!(u.input_tokens, 20);
        assert_eq!(u.cache_read_tokens, 80);
        assert_eq!(u.context_tokens(), 100);
    }

    #[test]
    fn invalid_tool_arguments_become_null() {
        let mut st = StreamState::default();
        let chunk = r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"c","function":{"name":"x","arguments":"{bad"}}]},"finish_reason":"tool_calls"}]}"#;
        let (mut evs, _) = st.handle_frames(frames(&[chunk]));
        evs.extend(st.handle_frames(frames(&["[DONE]"])).0);
        let completed = evs
            .into_iter()
            .filter_map(|e| e.ok())
            .find_map(|e| match e {
                StreamEvent::ToolCallCompleted { arguments, .. } => Some(arguments),
                _ => None,
            });
        assert_eq!(completed, Some(Value::Null));
    }

    #[test]
    fn stream_error_is_classified() {
        let mut st = StreamState::default();
        let (evs, done) = st.handle_frames(frames(&[
            r#"{"error":{"message":"Rate limit reached","code":"rate_limit_exceeded"}}"#,
        ]));
        assert!(done);
        assert!(matches!(evs[0], Err(ProviderError::RateLimited { .. })));
    }

    fn body_req(model: &str) -> ModelRequest {
        ModelRequest {
            model: model.into(),
            system: vec![],
            messages: vec![Message::user("hi")],
            tools: vec![],
            max_output_tokens: 1024,
            effort: None,
        }
    }

    #[test]
    fn deepseek_thinking_and_effort_are_forwarded() {
        let mut cfg =
            OpenAiChatConfig::new("https://api.deepseek.com/v1", Some("k".into()), vec![]);
        cfg.thinking = true;
        cfg.effort = Some("high".into());

        let body = build_body(&cfg, &body_req("deepseek-flash"));
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "high");

        // xhigh/max normalize to high, and "off" disables thinking.
        cfg.effort = Some("max".into());
        let body = build_body(&cfg, &body_req("deepseek-flash"));
        assert_eq!(body["reasoning_effort"], "high");
        cfg.effort = Some("off".into());
        let body = build_body(&cfg, &body_req("deepseek-flash"));
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body.get("reasoning_effort").is_none());

        // thinking=false wins over an effort level.
        cfg.thinking = false;
        cfg.effort = Some("high".into());
        let body = build_body(&cfg, &body_req("deepseek-flash"));
        assert_eq!(body["thinking"]["type"], "disabled");
        assert!(body.get("reasoning_effort").is_none());

        // Legacy DeepSeek aliases must not receive hybrid-thinking fields.
        cfg.thinking = true;
        let body = build_body(&cfg, &body_req("deepseek-chat"));
        assert!(body.get("thinking").is_none());
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn openai_reasoning_effort_only_applies_to_reasoning_models() {
        let mut cfg = OpenAiChatConfig::new("https://api.openai.com/v1", Some("k".into()), vec![]);
        cfg.thinking = true;
        cfg.effort = Some("low".into());
        let body = build_body(&cfg, &body_req("o4-mini"));
        assert_eq!(body["reasoning_effort"], "low");
        assert!(body.get("thinking").is_none());

        let body = build_body(&cfg, &body_req("gpt-4.1"));
        assert!(body.get("reasoning_effort").is_none());

        cfg.thinking = false;
        let body = build_body(&cfg, &body_req("gpt-5"));
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn responses_adapter_effort_gating_incomplete_and_reasoning_content() {
        let mut cfg = OpenAiChatConfig::new(
            "https://api.openai.com/v1/chat/completions",
            Some("k".into()),
            vec![],
        );
        cfg.thinking = true;
        cfg.effort = Some("high".into());
        let provider = OpenAiChatProvider::new("resp", cfg.clone()).with_responses(true);
        assert_eq!(provider.kind(), "openai_responses");
        assert_eq!(provider.endpoint(), "https://api.openai.com/v1/responses");

        // Non-reasoning model must not receive `reasoning` field.
        let body_non_reasoning = responses::body(&cfg, &body_req("gpt-4.1"));
        assert!(body_non_reasoning.get("reasoning").is_none());

        // Reasoning model with thinking=false sends explicit `{"effort": "none"}`.
        let mut cfg_off = cfg.clone();
        cfg_off.thinking = false;
        cfg_off.effort = None;
        let body_off = responses::body(&cfg_off, &body_req("gpt-5"));
        assert_eq!(body_off["reasoning"]["effort"], "none");

        // `output_item.done` falls back to `item.content` when `summary` is empty.
        let mut st = StreamState::default();
        let mut out = Vec::new();
        st.response_event(
            r#"{"type":"response.output_item.done","output_index":0,"item":{"type":"reasoning","summary":[],"content":[{"type":"reasoning_text","text":"step by step"}],"encrypted_content":"enc123"}}"#,
            &mut out,
        )
        .unwrap();
        assert!(out.iter().any(|ev| matches!(
            ev,
            Ok(StreamEvent::ThinkingCompleted { text, redacted, .. })
                if text == "step by step" && redacted.as_deref() == Some("responses:enc123")
        )));

        // `response.incomplete` with content_filter returns StopReason::Refusal instead of retryable Network error.
        let mut st_refusal = StreamState::default();
        let mut out_refusal = Vec::new();
        st_refusal
            .response_event(
                r#"{"type":"response.incomplete","response":{"incomplete_details":{"reason":"content_filter"},"output":[{"type":"function_call"}]}}"#,
                &mut out_refusal,
            )
            .unwrap();
        assert!(out_refusal.iter().any(|ev| matches!(
            ev,
            Ok(StreamEvent::Finished {
                stop_reason: StopReason::Refusal
            })
        )));
    }
}
