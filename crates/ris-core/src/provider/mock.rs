use super::{
    ContentBlock, ModelProvider, ModelRequest, ModelStream, ProviderError, Role, StopReason,
    StreamEvent, estimate_tokens_messages, estimate_tokens_text,
};
use async_trait::async_trait;
use ris_wire::{ModelInfo, Usage};
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

#[derive(Clone, Debug)]
pub enum ScriptItem {
    Text(String),
    Thinking(String),
    ToolCall { name: String, arguments: Value },
    Error(ProviderError),
    Delay(u64),
}

/// One scripted model response.
#[derive(Clone, Debug, Default)]
pub struct ScriptedTurn {
    pub items: Vec<ScriptItem>,
    pub stop_reason: Option<StopReason>,
    pub start_error: Option<ProviderError>,
    pub usage: Option<Usage>,
}

impl ScriptedTurn {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn text(s: impl Into<String>) -> Self {
        Self {
            items: vec![ScriptItem::Text(s.into())],
            ..Default::default()
        }
    }

    pub fn with_thinking(mut self, s: impl Into<String>) -> Self {
        self.items.insert(0, ScriptItem::Thinking(s.into()));
        self
    }

    pub fn with_tool(mut self, name: impl Into<String>, arguments: Value) -> Self {
        self.items.push(ScriptItem::ToolCall {
            name: name.into(),
            arguments,
        });
        self
    }

    pub fn with_usage(mut self, usage: Usage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_stop(mut self, stop: StopReason) -> Self {
        self.stop_reason = Some(stop);
        self
    }

    pub fn with_delay(mut self, ms: u64) -> Self {
        self.items.push(ScriptItem::Delay(ms));
        self
    }

    pub fn with_error(mut self, err: ProviderError) -> Self {
        self.items.push(ScriptItem::Error(err));
        self
    }

    pub fn fail_start(err: ProviderError) -> Self {
        Self {
            start_error: Some(err),
            ..Default::default()
        }
    }
}

/// Scriptable in-process provider. Used by tests, offline demos and as a
/// deterministic target for the TUI and server.
pub struct MockProvider {
    id: String,
    models: Vec<ModelInfo>,
    queue: Mutex<VecDeque<ScriptedTurn>>,
    requests: Mutex<Vec<ModelRequest>>,
    counter: AtomicU64,
    delay_ms: AtomicU64,
}

impl MockProvider {
    pub fn new(id: impl Into<String>) -> Self {
        Self::with_models(id, vec![ModelInfo::simple("mock", 32_000)])
    }

    pub fn with_models(id: impl Into<String>, models: Vec<ModelInfo>) -> Self {
        Self {
            id: id.into(),
            models,
            queue: Mutex::new(VecDeque::new()),
            requests: Mutex::new(Vec::new()),
            counter: AtomicU64::new(0),
            delay_ms: AtomicU64::new(0),
        }
    }

    /// Standard mock catalog: `mock` (echo) and `mock-demo` (scripted tool demo).
    pub fn standard() -> Self {
        Self::with_models(
            "mock",
            vec![
                ModelInfo::simple("mock", 32_000),
                ModelInfo::simple("mock-demo", 32_000),
            ],
        )
    }

    pub fn with_delay_ms(self, ms: u64) -> Self {
        self.delay_ms.store(ms, Ordering::Relaxed);
        self
    }

    pub fn push_turn(&self, turn: ScriptedTurn) {
        self.queue.lock().unwrap().push_back(turn);
    }

    pub fn push_turns(&self, turns: impl IntoIterator<Item = ScriptedTurn>) {
        let mut q = self.queue.lock().unwrap();
        for t in turns {
            q.push_back(t);
        }
    }

    pub fn pending_scripts(&self) -> usize {
        self.queue.lock().unwrap().len()
    }

    pub fn requests(&self) -> Vec<ModelRequest> {
        self.requests.lock().unwrap().clone()
    }
}

#[async_trait]
impl ModelProvider for MockProvider {
    fn id(&self) -> &str {
        &self.id
    }

    fn kind(&self) -> &str {
        "mock"
    }

    fn models(&self) -> Vec<ModelInfo> {
        self.models.clone()
    }

    async fn stream(&self, request: ModelRequest) -> Result<ModelStream, ProviderError> {
        self.requests.lock().unwrap().push(request.clone());
        let scripted = self.queue.lock().unwrap().pop_front();
        let turn = match scripted {
            Some(t) => t,
            None => fallback_turn(&request),
        };
        if let Some(err) = turn.start_error.clone() {
            return Err(err);
        }
        let delay_ms = self.delay_ms.load(Ordering::Relaxed);
        let counter = self.counter.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::mpsc::channel::<Result<StreamEvent, ProviderError>>(128);
        tokio::spawn(async move {
            let mut block_index: u32 = 0;
            let mut tool_count = 0usize;
            let mut streamed_text = String::new();
            let send = |tx: &tokio::sync::mpsc::Sender<Result<StreamEvent, ProviderError>>,
                        ev: StreamEvent| {
                let tx = tx.clone();
                async move { tx.send(Ok(ev)).await.is_ok() }
            };
            if !send(
                &tx,
                StreamEvent::MessageStart {
                    model: Some(request.model.clone()),
                },
            )
            .await
            {
                return;
            }
            for (item_pos, item) in turn.items.iter().enumerate() {
                match item {
                    ScriptItem::Text(text) => {
                        streamed_text.push_str(text);
                        for chunk in chunk_text(text, 24) {
                            if !send(&tx, StreamEvent::TextDelta { text: chunk }).await {
                                return;
                            }
                            if delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms))
                                    .await;
                            }
                        }
                    }
                    ScriptItem::Thinking(text) => {
                        for chunk in chunk_text(text, 24) {
                            if !send(&tx, StreamEvent::ThinkingDelta { text: chunk }).await {
                                return;
                            }
                            if delay_ms > 0 {
                                tokio::time::sleep(std::time::Duration::from_millis(delay_ms))
                                    .await;
                            }
                        }
                        let idx = block_index;
                        block_index += 1;
                        if !send(
                            &tx,
                            StreamEvent::ThinkingCompleted {
                                index: idx,
                                text: text.clone(),
                                signature: None,
                                redacted: None,
                            },
                        )
                        .await
                        {
                            return;
                        }
                    }
                    ScriptItem::ToolCall { name, arguments } => {
                        let n = counter * 1000 + item_pos as u64;
                        let id = format!("call_mock_{n}");
                        let idx = block_index;
                        block_index += 1;
                        tool_count += 1;
                        if !send(
                            &tx,
                            StreamEvent::ToolCallStarted {
                                index: idx,
                                id: id.clone(),
                                name: name.clone(),
                            },
                        )
                        .await
                        {
                            return;
                        }
                        let raw = serde_json::to_string(arguments).unwrap_or_else(|_| "{}".into());
                        for chunk in chunk_text(&raw, 24) {
                            if !send(
                                &tx,
                                StreamEvent::ToolCallDelta {
                                    index: idx,
                                    delta: chunk,
                                },
                            )
                            .await
                            {
                                return;
                            }
                        }
                        if !send(
                            &tx,
                            StreamEvent::ToolCallCompleted {
                                index: idx,
                                id,
                                name: name.clone(),
                                arguments: arguments.clone(),
                            },
                        )
                        .await
                        {
                            return;
                        }
                    }
                    ScriptItem::Error(err) => {
                        let _ = tx.send(Err(err.clone())).await;
                        return;
                    }
                    ScriptItem::Delay(ms) => {
                        if *ms > 0 {
                            tokio::time::sleep(std::time::Duration::from_millis(*ms)).await;
                        }
                    }
                }
            }
            let usage = turn.usage.unwrap_or_else(|| Usage {
                input_tokens: estimate_tokens_messages(&request.system, &request.messages),
                output_tokens: estimate_tokens_text(&streamed_text).max(1),
                ..Default::default()
            });
            if !send(&tx, StreamEvent::Usage { usage }).await {
                return;
            }
            let stop = turn.stop_reason.unwrap_or(if tool_count > 0 {
                StopReason::ToolUse
            } else {
                StopReason::EndTurn
            });
            let _ = send(&tx, StreamEvent::Finished { stop_reason: stop }).await;
        });
        Ok(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx)))
    }
}

fn chunk_text(text: &str, size: usize) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    chars
        .chunks(size.max(1))
        .map(|c| c.iter().collect())
        .collect()
}

fn fallback_turn(request: &ModelRequest) -> ScriptedTurn {
    if request.model == "mock-demo" {
        return demo_turn(request);
    }
    // Echo the last user-visible text, or acknowledge tool results.
    let mut last_user_text: Option<String> = None;
    let mut last_was_tool_result = false;
    for msg in request.messages.iter().rev() {
        if msg.role != Role::User {
            continue;
        }
        let has_tool_result = msg
            .content
            .iter()
            .any(|b| matches!(b, ContentBlock::ToolResult { .. }));
        if has_tool_result {
            last_was_tool_result = true;
            break;
        }
        let text = msg.text_content();
        if !text.trim().is_empty() {
            last_user_text = Some(text);
            break;
        }
    }
    if let Some(text) = last_user_text {
        let trimmed = text.trim();
        let clipped: String = trimmed.chars().take(400).collect();
        ScriptedTurn::text(format!(
            "Mock reply received: {clipped}\n\n(Configure a real provider in `.ris/config.toml` or set `RIS_PROVIDER` to use a model.)"
        ))
    } else if last_was_tool_result {
        ScriptedTurn::text("Done. (mock provider has no further scripted turns.)")
    } else {
        ScriptedTurn::text("Hello from Ris's mock provider.")
    }
}

/// Stateful-by-history demo script: write → read → summarize. If a tool call
/// fails or is denied, it stops and explains instead of pretending to succeed.
fn demo_turn(request: &ModelRequest) -> ScriptedTurn {
    let results: Vec<&ContentBlock> = request
        .messages
        .iter()
        .flat_map(|m| m.content.iter())
        .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
        .collect();
    if results.is_empty() {
        return ScriptedTurn::new()
            .with_thinking(
                "This is the offline mock demo. I will create a small file, then read it back to verify the contents.",
            )
            .with_tool(
                "write",
                json!({
                    "path": "ris-demo/hello.txt",
                    "content": "Hello from Ris — your agent runtime is alive.\n"
                }),
            )
            .with_stop(StopReason::ToolUse);
    }
    let failed: Vec<&ContentBlock> = results
        .iter()
        .copied()
        .filter(|b| matches!(b, ContentBlock::ToolResult { is_error: true, .. }))
        .collect();
    if let Some(ContentBlock::ToolResult { content, .. }) = failed.last() {
        let first = content
            .lines()
            .find(|l| !l.trim().is_empty())
            .unwrap_or("the tool call failed");
        return ScriptedTurn::text(format!(
            "The offline demo could not finish because a tool call was denied or failed:\n\n> {}\n\nNothing beyond what you approved was changed. In the interactive TUI, approve the write prompt (press `1` or `y`); headless runs deny approvals by default — try `--yolo` or `--mode accept-edits`, or add an allow rule to `.ris/config.toml`.",
            ris_wire::truncate_chars(first, 200)
        ));
    }
    match results.len() {
        1 => ScriptedTurn::new()
            .with_thinking("The file was written. Let me read it back to verify.")
            .with_tool("read", json!({"path": "ris-demo/hello.txt"}))
            .with_stop(StopReason::ToolUse),
        _ => ScriptedTurn::text(
            "## Demo complete\n\nI created `ris-demo/hello.txt`, read it back, and verified its contents.\n\n- The write went through the permission pipeline (approval in `default` mode).\n- The read was a concurrent-safe, read-only tool call.\n- This whole flow ran on the offline **mock** provider.\n\n```text\nHello from Ris — your agent runtime is alive.\n```\n\nConnect a real model in `.ris/config.toml` to start a real task.",
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures::StreamExt;

    #[tokio::test]
    async fn script_streams_text_then_finishes() {
        let p = MockProvider::new("mock");
        p.push_turn(ScriptedTurn::text("hello world").with_usage(Usage {
            input_tokens: 3,
            output_tokens: 2,
            ..Default::default()
        }));
        let req = ModelRequest {
            model: "mock".into(),
            system: vec![],
            messages: vec![crate::provider::Message::user("hi")],
            tools: vec![],
            max_output_tokens: 100,
            effort: None,
        };
        let mut stream = p.stream(req).await.unwrap();
        let mut text = String::new();
        let mut stop = None;
        let mut usage = None;
        while let Some(ev) = stream.next().await {
            match ev.unwrap() {
                StreamEvent::TextDelta { text: t } => text.push_str(&t),
                StreamEvent::Finished { stop_reason } => stop = Some(stop_reason),
                StreamEvent::Usage { usage: u } => usage = Some(u),
                _ => {}
            }
        }
        assert_eq!(text, "hello world");
        assert_eq!(stop, Some(StopReason::EndTurn));
        assert_eq!(usage.unwrap().input_tokens, 3);
        assert_eq!(p.requests().len(), 1);
    }

    #[tokio::test]
    async fn start_error_is_returned_directly() {
        let p = MockProvider::new("mock");
        p.push_turn(ScriptedTurn::fail_start(ProviderError::RateLimited {
            message: "later".into(),
            retry_after_ms: Some(10),
        }));
        let req = ModelRequest {
            model: "mock".into(),
            system: vec![],
            messages: vec![],
            tools: vec![],
            max_output_tokens: 10,
            effort: None,
        };
        assert!(matches!(
            p.stream(req).await,
            Err(ProviderError::RateLimited { .. })
        ));
    }

    #[tokio::test]
    async fn demo_provider_escalates_tool_calls_by_history() {
        let p = MockProvider::standard();
        let req0 = ModelRequest {
            model: "mock-demo".into(),
            system: vec![],
            messages: vec![crate::provider::Message::user("demo")],
            tools: vec![],
            max_output_tokens: 100,
            effort: None,
        };
        let mut stream = p.stream(req0).await.unwrap();
        let mut saw_tool = false;
        while let Some(ev) = stream.next().await {
            if let StreamEvent::ToolCallCompleted { name, .. } = ev.unwrap() {
                saw_tool = true;
                assert_eq!(name, "write");
            }
        }
        assert!(saw_tool);
        assert_eq!(p.pending_scripts(), 0);
    }
}
