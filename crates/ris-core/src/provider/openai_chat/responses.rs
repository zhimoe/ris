//! Stateless Responses API adapter. Replay only encrypted reasoning from this model.
use super::*;
pub(super) fn body(cfg: &OpenAiChatConfig, r: &ModelRequest) -> Value {
    let mut input = Vec::new();
    for msg in &r.messages {
        for block in &msg.content {
            input.push(match block {
                ContentBlock::Text{text}=>json!({"role":msg.role,"content":text}),
                ContentBlock::Image{media_type,data}=>json!({"role":"user","content":[{"type":"input_image","image_url":format!("data:{media_type};base64,{data}")}]}),
                ContentBlock::ToolUse{id,name,input}=>json!({"type":"function_call","name":name,"call_id":id.0,"arguments":input.to_string()}),
                ContentBlock::ToolResult{tool_use_id,content,..}=>json!({"type":"function_call_output","call_id":tool_use_id.0,"output":content}),
                ContentBlock::Thinking{model:Some(model),redacted:Some(data),..} if model==&r.model && data.starts_with("responses:")=>json!({"type":"reasoning","summary":[],"encrypted_content":&data[10..]}),
                _=>continue,
            });
        }
    }
    let tools:Vec<_>=r.tools.iter().map(|t|json!({"type":"function","name":t.name,"description":t.description,"parameters":t.input_schema,"strict":false})).collect();
    let mut v = json!({"model":r.model,"input":input,"stream":true,"store":false,"instructions":r.system.join("\n\n"),"tools":tools,"include":["reasoning.encrypted_content"]});
    if r.max_output_tokens > 0 {
        v["max_output_tokens"] = r.max_output_tokens.into()
    }
    if cfg.thinking
        && let Some(e) = r.effort.as_ref().or(cfg.effort.as_ref())
    {
        let effort = match e.as_str() {
            "max" => "xhigh",
            "off" => "none",
            s => s,
        };
        if !effort.is_empty() {
            v["reasoning"] = json!({"effort":effort});
        }
    }
    v
}

impl StreamState {
    pub(super) fn response_event(
        &mut self,
        data: &str,
        out: &mut Vec<Result<StreamEvent, ProviderError>>,
    ) -> Result<(), ProviderError> {
        let v: Value = serde_json::from_str(data)
            .map_err(|_| ProviderError::Network("invalid Responses event".into()))?;
        let index = v["output_index"].as_u64().unwrap_or_default() as u32;
        let item = &v["item"];
        let delta = v["delta"].as_str().unwrap_or_default().to_owned();
        let response = &v["response"];
        let ty = v["type"].as_str().unwrap_or_default();
        match ty {
            "response.created" => out.push(Ok(StreamEvent::MessageStart {
                model: response["model"].as_str().map(str::to_owned),
            })),
            "response.output_text.delta" | "response.refusal.delta" => {
                if ty == "response.refusal.delta" {
                    self.stop_reason = Some(StopReason::Refusal);
                }
                out.push(Ok(StreamEvent::TextDelta { text: delta }));
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                out.push(Ok(StreamEvent::ThinkingDelta { text: delta }))
            }
            "response.output_item.done" if item["type"] == "reasoning" => {
                let text = item["summary"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|t| t["text"].as_str())
                    .collect::<Vec<_>>()
                    .join("\n");
                let redacted = item["encrypted_content"]
                    .as_str()
                    .map(|s| format!("responses:{s}"));
                out.push(Ok(StreamEvent::ThinkingCompleted {
                    index,
                    text,
                    signature: None,
                    redacted,
                }));
            }
            "response.output_item.added" | "response.output_item.done"
                if item["type"] == "function_call" =>
            {
                self.record_call(index, item, out)
            }
            "response.function_call_arguments.delta" => {
                self.tools.entry(index).or_default().args.push_str(&delta);
                out.push(Ok(StreamEvent::ToolCallDelta { index, delta }));
            }
            "response.function_call_arguments.done" => {
                if let Some(args) = v["arguments"].as_str() {
                    self.tools.entry(index).or_default().args = args.into()
                }
            }
            "response.failed" | "error" => {
                let err = if ty == "error" {
                    &v
                } else {
                    &response["error"]
                };
                return Err(classify_stream_error(
                    err["code"].as_str().unwrap_or_default(),
                    err["message"]
                        .as_str()
                        .unwrap_or("Responses request failed"),
                ));
            }
            "response.completed" | "response.incomplete" => {
                for (i, item) in response["output"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .enumerate()
                {
                    if item["type"] == "function_call" {
                        self.record_call(i as u32, item, out);
                    }
                }
                if self
                    .tools
                    .values()
                    .any(|t| t.id.is_empty() || t.name.is_empty())
                {
                    return Err(ProviderError::Network(
                        "Responses call missing id or name".into(),
                    ));
                }
                if ty == "response.incomplete" {
                    self.stop_reason = Some(
                        if response["incomplete_details"]["reason"] == "max_output_tokens" {
                            StopReason::MaxTokens
                        } else {
                            self.tools.clear();
                            StopReason::Refusal
                        },
                    );
                }
                let u = &response["usage"];
                if u.is_object() {
                    let cached = u["input_tokens_details"]["cached_tokens"]
                        .as_u64()
                        .unwrap_or_default();
                    self.usage = Usage {
                        input_tokens: u["input_tokens"]
                            .as_u64()
                            .unwrap_or_default()
                            .saturating_sub(cached),
                        output_tokens: u["output_tokens"].as_u64().unwrap_or_default(),
                        cache_read_tokens: cached,
                        reasoning_tokens: u["output_tokens_details"]["reasoning_tokens"]
                            .as_u64()
                            .unwrap_or_default(),
                        ..Default::default()
                    };
                    out.push(Ok(StreamEvent::Usage { usage: self.usage }));
                }
                out.extend(self.finalize());
            }
            _ => {}
        }
        Ok(())
    }
    fn record_call(
        &mut self,
        index: u32,
        item: &Value,
        out: &mut Vec<Result<StreamEvent, ProviderError>>,
    ) {
        let t = self.tools.entry(index).or_default();
        if let Some(id) = item["call_id"].as_str() {
            t.id = id.into()
        }
        if let Some(name) = item["name"].as_str() {
            t.name = name.into()
        }
        if let Some(args) = item["arguments"].as_str().filter(|s| !s.is_empty()) {
            t.args = args.into()
        }
        if !t.started {
            t.started = true;
            out.push(Ok(StreamEvent::ToolCallStarted {
                index,
                id: t.id.clone(),
                name: t.name.clone(),
            }));
        }
    }
}
