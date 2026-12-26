use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::Response;
use axum::routing::post;
use axum::{Json, Router};
use futures::StreamExt;
use ris_core::provider::anthropic::{AnthropicConfig, AnthropicProvider};
use ris_core::provider::gemini::{GeminiConfig, GeminiProvider};
use ris_core::provider::openai_chat::{OpenAiChatConfig, OpenAiChatProvider};
use ris_core::provider::{
    ContentBlock, Message, ModelProvider, ModelRequest, Role, StopReason, StreamEvent, ToolSpec,
};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Capture {
    requests: Arc<Mutex<Vec<(HeaderMap, Value)>>>,
}

async fn anthropic_handler(
    State(cap): State<Capture>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    cap.requests.lock().unwrap().push((headers, body));
    let events = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"model\":\"claude-opus-5-5\",\"usage\":{\"input_tokens\":5,\"cache_read_input_tokens\":10,\"cache_creation_input_tokens\":2,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"Hello \"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"from HTTP\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"tool_use\",\"id\":\"toolu_1\",\"name\":\"read\",\"input\":{}}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"{\\\"path\\\":\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":1,\"delta\":{\"type\":\"input_json_delta\",\"partial_json\":\"\\\"a.txt\\\"}\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"tool_use\"},\"usage\":{\"output_tokens\":9}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n"
    );
    // Split across two HTTP chunks to exercise incremental SSE buffering.
    let mid = events.len() / 2;
    let bytes = events.as_bytes();
    let (a, b) = (bytes[..mid].to_vec(), bytes[mid..].to_vec());
    let stream = futures::stream::iter(vec![Ok::<Vec<u8>, std::io::Error>(a), Ok(b)]);
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}

async fn openai_handler(
    State(cap): State<Capture>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    cap.requests.lock().unwrap().push((headers, body));
    let chunks = [
        r#"{"choices":[{"delta":{"reasoning_content":"think "}}]}"#,
        r#"{"choices":[{"delta":{"content":"Hi "}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_9","type":"function","function":{"name":"read","arguments":"{\"path\":"}}]}}]}"#,
        r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"b.txt\"}"}}]},"finish_reason":"tool_calls"}]}"#,
        r#"{"choices":[],"usage":{"prompt_tokens":100,"completion_tokens":7,"prompt_tokens_details":{"cached_tokens":90}}}"#,
        r#"[DONE]"#,
    ];
    let mut body = String::new();
    for c in chunks {
        body.push_str("data: ");
        body.push_str(c);
        body.push_str("\n\n");
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(body))
        .unwrap()
}

fn req(model: &str) -> ModelRequest {
    ModelRequest {
        model: model.into(),
        system: vec!["You are a test agent.".into()],
        messages: vec![Message::new(
            Role::User,
            vec![ContentBlock::Text {
                text: "hello".into(),
            }],
        )],
        tools: vec![ToolSpec {
            name: "read".into(),
            description: "Read a file".into(),
            input_schema: json!({"type": "object"}),
        }],
        max_output_tokens: 512,
        effort: None,
    }
}

#[tokio::test]
async fn anthropic_over_http_streams_text_tool_usage_and_headers() {
    let cap = Capture::default();
    // The router state wraps captures for both paths in one closure pair; use a
    // tiny adapter server per provider instead.
    let app = Router::new()
        .route("/v1/messages", post(anthropic_handler))
        .with_state(cap.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut cfg = AnthropicConfig::new("k-test");
    cfg.base_url = format!("http://{addr}");
    cfg.refusal_fallback = false;
    let provider = AnthropicProvider::new("anthropic", cfg);
    let mut stream = provider.stream(req("claude-opus-5-5")).await.unwrap();
    let mut text = String::new();
    let mut tool = None;
    let mut usage = None;
    let mut stop = None;
    while let Some(ev) = stream.next().await {
        match ev.unwrap() {
            StreamEvent::TextDelta { text: t } => text.push_str(&t),
            StreamEvent::ToolCallCompleted {
                id,
                name,
                arguments,
                ..
            } => tool = Some((id, name, arguments)),
            StreamEvent::Usage { usage: u } => usage = Some(u),
            StreamEvent::Finished { stop_reason } => stop = Some(stop_reason),
            _ => {}
        }
    }
    assert_eq!(text, "Hello from HTTP");
    let (id, name, args) = tool.unwrap();
    assert_eq!(id, "toolu_1");
    assert_eq!(name, "read");
    assert_eq!(args["path"], "a.txt");
    assert_eq!(stop, Some(StopReason::ToolUse));
    let u = usage.unwrap();
    assert_eq!(u.input_tokens, 5);
    assert_eq!(u.cache_read_tokens, 10);
    assert_eq!(u.cache_write_tokens, 2);
    assert_eq!(u.output_tokens, 9);
    assert_eq!(u.context_tokens(), 17);

    let captured = cap.requests.lock().unwrap().clone();
    let (headers, body) = &captured[0];
    assert_eq!(
        headers.get("x-api-key").unwrap().to_str().unwrap(),
        "k-test"
    );
    assert_eq!(
        headers.get("anthropic-version").unwrap().to_str().unwrap(),
        "2026-10-21"
    );
    assert_eq!(body["model"], "claude-opus-5-5");
    assert_eq!(body["stream"], true);
    assert_eq!(body["max_tokens"], 512);
    assert_eq!(body["system"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["tools"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(body["thinking"]["type"], "adaptive");
    assert_eq!(body["messages"][0]["content"][0]["text"], "hello");
}

#[tokio::test]
async fn openai_chat_over_http_streams_reasoning_tool_calls_and_normalized_usage() {
    let cap = Capture::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(openai_handler))
        .with_state(cap.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut cfg =
        OpenAiChatConfig::new(format!("http://{addr}/v1"), Some("sk-test".into()), vec![]);
    cfg.reasoning_replay = true;
    let provider = OpenAiChatProvider::new("openai", cfg);
    let mut stream = provider.stream(req("gpt-test")).await.unwrap();
    let mut text = String::new();
    let mut thinking = String::new();
    let mut tool = None;
    let mut usage = None;
    let mut stop = None;
    while let Some(ev) = stream.next().await {
        match ev.unwrap() {
            StreamEvent::TextDelta { text: t } => text.push_str(&t),
            StreamEvent::ThinkingDelta { text: t } => thinking.push_str(&t),
            StreamEvent::ToolCallCompleted {
                id,
                name,
                arguments,
                ..
            } => tool = Some((id, name, arguments)),
            StreamEvent::Usage { usage: u } => usage = Some(u),
            StreamEvent::Finished { stop_reason } => stop = Some(stop_reason),
            _ => {}
        }
    }
    assert_eq!(thinking, "think ");
    assert_eq!(text, "Hi ");
    let (id, name, args) = tool.unwrap();
    assert_eq!((id.as_str(), name.as_str()), ("call_9", "read"));
    assert_eq!(args["path"], "b.txt");
    assert_eq!(stop, Some(StopReason::ToolUse));
    let u = usage.unwrap();
    assert_eq!(u.input_tokens, 10);
    assert_eq!(u.cache_read_tokens, 90);
    assert_eq!(u.output_tokens, 7);
    assert_eq!(u.context_tokens(), 100);

    let captured = cap.requests.lock().unwrap().clone();
    let (headers, body) = &captured[0];
    assert_eq!(
        headers.get("authorization").unwrap().to_str().unwrap(),
        "Bearer sk-test"
    );
    assert_eq!(body["model"], "gpt-test");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["max_tokens"], 512);
    assert_eq!(body["messages"][0]["role"], "system");
    assert_eq!(body["messages"][0]["content"], "You are a test agent.");
    assert_eq!(body["messages"][1]["content"], "hello");
    assert_eq!(body["tools"][0]["function"]["name"], "read");
}

async fn gemini_handler(
    State(cap): State<Capture>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    cap.requests.lock().unwrap().push((headers, body));
    let chunks = [
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"plan ","thought":true}]}}]}"#,
        r#"{"candidates":[{"content":{"role":"model","parts":[{"text":"Hello Gemini!"},{"functionCall":{"name":"read","args":{"path":"c.txt"}},"thoughtSignature":"sig_gem"}]}}]}"#,
        r#"{"candidates":[{"finishReason":"STOP"}],"usageMetadata":{"promptTokenCount":80,"candidatesTokenCount":12,"thoughtsTokenCount":4,"cachedContentTokenCount":30}}"#,
    ];
    let mut body = String::new();
    for c in chunks {
        body.push_str("data: ");
        body.push_str(c);
        body.push_str("\n\n");
    }
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "text/event-stream")
        .body(Body::from(body))
        .unwrap()
}

#[tokio::test]
async fn gemini_over_http_streams_thoughts_text_tools_and_headers() {
    let cap = Capture::default();
    let app = Router::new()
        .route("/v1beta/models/{model_action}", post(gemini_handler))
        .with_state(cap.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mut cfg = GeminiConfig::new("gm-test-key");
    cfg.base_url = format!("http://{addr}/v1beta");
    let provider = GeminiProvider::new("gemini", cfg);
    let mut stream = provider.stream(req("gemini-2.5-pro")).await.unwrap();
    let mut text = String::new();
    let mut thinking = String::new();
    let mut sig = None;
    let mut tool = None;
    let mut usage = None;
    let mut stop = None;
    while let Some(ev) = stream.next().await {
        match ev.unwrap() {
            StreamEvent::TextDelta { text: t } => text.push_str(&t),
            StreamEvent::ThinkingDelta { text: t } => thinking.push_str(&t),
            StreamEvent::ThinkingCompleted { signature, .. } => sig = signature,
            StreamEvent::ToolCallCompleted {
                id,
                name,
                arguments,
                ..
            } => tool = Some((id, name, arguments)),
            StreamEvent::Usage { usage: u } => usage = Some(u),
            StreamEvent::Finished { stop_reason } => stop = Some(stop_reason),
            _ => {}
        }
    }
    assert_eq!(thinking, "plan ");
    assert_eq!(text, "Hello Gemini!");
    assert_eq!(sig.as_deref(), Some("sig_gem"));
    let (_id, name, args) = tool.unwrap();
    assert_eq!(name, "read");
    assert_eq!(args["path"], "c.txt");
    assert_eq!(stop, Some(StopReason::ToolUse));
    let u = usage.unwrap();
    assert_eq!(u.input_tokens, 50);
    assert_eq!(u.cache_read_tokens, 30);
    assert_eq!(u.output_tokens, 16);

    let captured = cap.requests.lock().unwrap().clone();
    let (headers, body) = &captured[0];
    assert_eq!(
        headers.get("x-goog-api-key").unwrap().to_str().unwrap(),
        "gm-test-key"
    );
    assert_eq!(
        body["systemInstruction"]["parts"][0]["text"],
        "You are a test agent."
    );
    assert_eq!(body["contents"][0]["parts"][0]["text"], "hello");
    assert_eq!(body["tools"][0]["functionDeclarations"][0]["name"], "read");
}

#[tokio::test]
async fn fetch_models_calls_provider_models_endpoints() {
    use axum::routing::get;

    let app = Router::new()
        .route(
            "/openai/v1/models",
            get(|| async {
                axum::Json(serde_json::json!({
                    "data": [
                        {"id": "gpt-6"},
                        {"id": "gpt-5-mini"},
                        {"id": "deepseek-reasoner"}
                    ]
                }))
            }),
        )
        .route(
            "/gemini/v1beta/models",
            get(|| async {
                axum::Json(serde_json::json!({
                    "models": [
                        {
                            "name": "models/gemini-4-pro",
                            "displayName": "Gemini 4 Pro",
                            "inputTokenLimit": 2000000,
                            "outputTokenLimit": 65536,
                            "supportedGenerationMethods": ["generateContent"],
                            "thinking": true
                        },
                        {
                            "name": "models/text-embedding-004",
                            "supportedGenerationMethods": ["embedContent"]
                        }
                    ]
                }))
            }),
        )
        .route(
            "/anthropic/v1/models",
            get(|| async {
                axum::Json(serde_json::json!({
                    "data": [
                        {"id": "claude-sonnet-5-5", "display_name": "Claude Sonnet 5.5"},
                        {"id": "claude-new-model", "display_name": "Claude New"}
                    ]
                }))
            }),
        );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let openai = OpenAiChatProvider::new(
        "openai",
        OpenAiChatConfig::new(
            format!("http://{addr}/openai/v1"),
            Some("sk-test".into()),
            vec![],
        ),
    );
    let oa_models = openai.fetch_models().await.unwrap();
    let oa_ids: Vec<&str> = oa_models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(oa_ids, vec!["deepseek-reasoner", "gpt-5-mini", "gpt-6"]);
    assert!(oa_models[0].supports_reasoning);

    let mut gcfg = GeminiConfig::new("gm-key");
    gcfg.base_url = format!("http://{addr}/gemini/v1beta");
    let gemini = GeminiProvider::new("gemini", gcfg);
    let g_models = gemini.fetch_models().await.unwrap();
    assert_eq!(g_models.len(), 1);
    assert_eq!(g_models[0].id, "gemini-4-pro");
    assert_eq!(g_models[0].context_window, 2_000_000);
    assert_eq!(g_models[0].display_name.as_deref(), Some("Gemini 4 Pro"));

    let mut acfg = AnthropicConfig::new("ant-key");
    acfg.base_url = format!("http://{addr}/anthropic");
    let anthropic = AnthropicProvider::new("anthropic", acfg);
    let a_models = anthropic.fetch_models().await.unwrap();
    let a_ids: Vec<&str> = a_models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(a_ids, vec!["claude-new-model", "claude-sonnet-5-5"]);
}

#[tokio::test]
async fn deepseek_models_parse_metadata_and_apply_known_defaults() {
    use axum::routing::get;

    let app = Router::new().route(
        "/deepseek/v1/models",
        get(|| async {
            axum::Json(json!({
                "object": "list",
                "data": [{
                    "id": "deepseek-flash",
                    "object": "model",
                    "owned_by": "deepseek",
                    "name": "DeepSeek-V4.1-Flash",
                    "context_window": 1048576,
                    "max_output_tokens": 393216,
                    "input_modalities": ["text", "image"],
                    "output_modalities": ["text"],
                    "effort": {
                        "supported_levels": ["low", "high", "max"],
                        "default_level": "high"
                    }
                }]
            }))
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let cfg = OpenAiChatConfig::new(
        format!("http://{addr}/deepseek/v1"),
        Some("sk-ds".into()),
        vec![ris_wire::ModelInfo::simple("deepseek-flash", 128_000)],
    );
    let provider = OpenAiChatProvider::new("deepseek", cfg);
    let models = provider.fetch_models().await.unwrap();
    assert_eq!(models.len(), 1);
    let m = &models[0];
    assert_eq!(m.id, "deepseek-flash");
    assert_eq!(m.display_name.as_deref(), Some("DeepSeek-V4.1-Flash"));
    assert_eq!(m.context_window, 1_048_576);
    assert_eq!(m.max_output_tokens, 393_216);
    assert!(m.supports_reasoning);
    assert!((m.input_cost_per_mtok - 0.30).abs() < 1e-9);
    assert!((m.output_cost_per_mtok - 1.20).abs() < 1e-9);
    assert_eq!(m.cache_read_cost_per_mtok, Some(0.006));
}

#[tokio::test]
async fn openai_models_page_and_skip_retiring_models() {
    use axum::extract::Query;
    use axum::routing::get;
    use std::collections::HashMap;

    #[derive(Clone, Default)]
    struct Queries(std::sync::Arc<Mutex<Vec<HashMap<String, String>>>>);
    let queries = Queries::default();
    let state = queries.clone();
    let app = Router::new().route(
        "/openai-paged/v1/models",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let state = state.clone();
            async move {
                let after = params.get("after").cloned();
                state.0.lock().unwrap().push(params);
                if after.as_deref() == Some("gpt-6-luna") {
                    axum::Json(json!({
                        "object": "list",
                        "data": [{"id": "gpt-6.2-sol"}],
                        "has_more": false
                    }))
                } else {
                    axum::Json(json!({
                        "object": "list",
                        "data": [
                            {"id": "gpt-6.3-astra"},
                            {"id": "gpt-retired", "shutdown_date": "2026-12-01"},
                            {"id": "gpt-6-luna"}
                        ],
                        "last_id": "gpt-6-luna",
                        "has_more": true
                    }))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let cfg = OpenAiChatConfig::new(
        format!("http://{addr}/openai-paged/v1"),
        Some("sk-test".into()),
        vec![],
    );
    let provider = OpenAiChatProvider::new("openai", cfg);
    let models = provider.fetch_models().await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["gpt-6-luna", "gpt-6.2-sol", "gpt-6.3-astra"]);
    let seen = queries.0.lock().unwrap();
    assert_eq!(seen.len(), 2, "must follow has_more pagination");
    assert_eq!(seen[1].get("after").map(String::as_str), Some("gpt-6-luna"));
}

#[tokio::test]
async fn gemini_models_follow_next_page_token() {
    use axum::extract::Query;
    use axum::routing::get;
    use std::collections::HashMap;

    #[derive(Clone, Default)]
    struct Queries(std::sync::Arc<Mutex<Vec<HashMap<String, String>>>>);
    let queries = Queries::default();
    let state = queries.clone();
    let app = Router::new().route(
        "/gemini-paged/v1beta/models",
        get(move |Query(params): Query<HashMap<String, String>>| {
            let state = state.clone();
            async move {
                let token = params.get("pageToken").cloned();
                state.0.lock().unwrap().push(params);
                if token.as_deref() == Some("page-2") {
                    axum::Json(json!({
                        "models": [{
                            "name": "models/gemini-3.8-flash",
                            "displayName": "Gemini 3.8 Flash",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "supportedGenerationMethods": ["generateContent"],
                            "thinking": true
                        }]
                    }))
                } else {
                    axum::Json(json!({
                        "models": [{
                            "name": "models/gemini-4-neon",
                            "displayName": "Gemini 4 Neon",
                            "inputTokenLimit": 1048576,
                            "outputTokenLimit": 65536,
                            "supportedGenerationMethods": ["generateContent"],
                            "thinking": true
                        }],
                        "nextPageToken": "page-2"
                    }))
                }
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let mut cfg = GeminiConfig::new("gm-key");
    cfg.base_url = format!("http://{addr}/gemini-paged/v1beta");
    let provider = GeminiProvider::new("gemini", cfg);
    let models = provider.fetch_models().await.unwrap();
    let ids: Vec<&str> = models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(ids, vec!["gemini-3.8-flash", "gemini-4-neon"]);
    let seen = queries.0.lock().unwrap();
    assert_eq!(seen.len(), 2);
    assert_eq!(seen[0].get("pageSize").map(String::as_str), Some("1000"));
    assert_eq!(seen[1].get("pageToken").map(String::as_str), Some("page-2"));
    assert_eq!(seen[1].get("pageSize").map(String::as_str), Some("1000"));
}

#[tokio::test]
async fn responses_http_call_and_usage() {
    let cap = Capture::default();
    let app=Router::new().route("/v1/responses",post(|State(cap):State<Capture>,headers:HeaderMap,Json(body):Json<Value>|async move{
     cap.requests.lock().unwrap().push((headers,body));
     [
        json!({"type":"response.output_text.delta","delta":"Hi"}),
        json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","call_id":"call_X","name":"read"}}),
        json!({"type":"response.function_call_arguments.delta","output_index":1,"delta":"{\"path\":\"a\"}"}),
        json!({"type":"response.completed","response":{"usage":{"input_tokens":20,"output_tokens":10,"input_tokens_details":{"cached_tokens":5},"output_tokens_details":{"reasoning_tokens":3}}}})
     ].iter().map(|v|format!("data: {v}\n\n")).collect::<String>()
 })).with_state(cap.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    let cfg = OpenAiChatConfig::new(format!("http://{addr}/v1"), None, vec![]);
    let provider = OpenAiChatProvider::new("test", cfg).with_responses(true);
    let events = provider
        .stream(req("gpt-test"))
        .await
        .unwrap()
        .map(Result::unwrap)
        .collect::<Vec<_>>()
        .await;
    assert!(events.iter().any(|v|matches!(v,StreamEvent::ToolCallCompleted{id,arguments,..} if id=="call_X" && arguments["path"]=="a")));
    assert!(events.iter().any(|v|matches!(v,StreamEvent::Usage{usage} if usage.input_tokens==15 && usage.reasoning_tokens==3)));
    assert!(matches!(
        events.last(),
        Some(StreamEvent::Finished {
            stop_reason: StopReason::ToolUse
        })
    ));
    let body = &cap.requests.lock().unwrap()[0].1;
    assert_eq!(body["store"], false);
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["input"][0]["role"], "user");
}
