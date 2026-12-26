use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use ris_core::mcp::{McpManager, McpServerConfig};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Clone)]
struct AppState {
    sse: bool,
}

async fn mcp_handler(State(state): State<Arc<AppState>>, Json(req): Json<Value>) -> Response {
    let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = req.get("id").cloned();
    if method == "notifications/initialized" {
        return StatusCode::ACCEPTED.into_response();
    }
    let result = match method {
        "initialize" => json!({
            "protocolVersion": "2025-06-18",
            "capabilities": {"tools": {}},
            "serverInfo": {"name": "http-mock", "version": "0.1"}
        }),
        "tools/list" => json!({"tools": [{
            "name": "ping.tool",
            "description": "Ping over HTTP",
            "inputSchema": {"type": "object", "properties": {}}
        }]}),
        "resources/list" => json!({"resources": []}),
        "prompts/list" => json!({"prompts": []}),
        "tools/call" => json!({"content": [{"type": "text", "text": "pong"}], "isError": false}),
        _ => json!({}),
    };
    let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
    let mut headers = HeaderMap::new();
    if method == "initialize" {
        headers.insert("mcp-session-id", HeaderValue::from_static("sess-123"));
    }
    if state.sse {
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        let body = format!("event: message\ndata: {}\n\n", resp);
        return (StatusCode::OK, headers, body).into_response();
    }
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    (StatusCode::OK, headers, resp.to_string()).into_response()
}

async fn start(sse: bool) -> String {
    let app = Router::new()
        .route("/mcp", post(mcp_handler))
        .with_state(Arc::new(AppState { sse }));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    format!("http://{addr}/mcp")
}

#[tokio::test]
async fn streamable_http_json_and_sse_responses() {
    for sse in [false, true] {
        let url = start(sse).await;
        let mgr = McpManager::new();
        let warnings = mgr
            .connect_all(&[("httpmock".to_string(), McpServerConfig::http(&url))])
            .await;
        assert!(warnings.is_empty(), "warnings: {warnings:?}");
        let tools = mgr.tools();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0].qualified_name, "mcp__httpmock__ping_tool");
        let res = mgr
            .call_tool("mcp__httpmock__ping_tool", json!({}))
            .await
            .unwrap();
        assert_eq!(res.to_text(), "pong");
        mgr.close_all().await;
    }
}

#[tokio::test]
async fn http_protocol_version_headers_instructions_images_prompts_and_list_changed() {
    #[derive(Clone)]
    struct RichState {
        proto_headers: Arc<Mutex<Vec<String>>>,
        auth_headers: Arc<Mutex<Vec<String>>>,
        dynamic_added: Arc<AtomicBool>,
    }

    async fn rich_handler(
        State(state): State<RichState>,
        req_headers: HeaderMap,
        Json(req): Json<Value>,
    ) -> Response {
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("");
        let id = req.get("id").cloned();
        if let Some(auth) = req_headers
            .get("authorization")
            .and_then(|v| v.to_str().ok())
        {
            state.auth_headers.lock().unwrap().push(auth.to_string());
        }
        if method != "initialize" {
            let proto = req_headers
                .get("mcp-protocol-version")
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_string();
            state.proto_headers.lock().unwrap().push(proto);
        }
        if method == "notifications/initialized" {
            return StatusCode::ACCEPTED.into_response();
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        if method == "initialize" {
            headers.insert("mcp-session-id", HeaderValue::from_static("rich-sess"));
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "protocolVersion": "2025-06-18",
                    "capabilities": {"tools": {"listChanged": true}, "resources": {}, "prompts": {}},
                    "serverInfo": {"name": "rich-mock", "version": "1.0"},
                    "instructions": "Always call get_badge before writing."
                }
            });
            return (
                StatusCode::OK,
                headers,
                format!("event: message\ndata: {resp}\n\n"),
            )
                .into_response();
        }
        if method == "tools/list" {
            let mut tools = vec![json!({
                "name": "get_badge",
                "description": "Returns PNG image and triggers list_changed",
                "inputSchema": {"type": "object", "properties": {}}
            })];
            if state.dynamic_added.load(Ordering::SeqCst) {
                tools.push(json!({
                    "name": "unlocked_tool",
                    "description": "Dynamically unlocked",
                    "inputSchema": {"type": "object", "properties": {}}
                }));
            }
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": {"tools": tools}});
            return (
                StatusCode::OK,
                headers,
                format!("event: message\ndata: {resp}\n\n"),
            )
                .into_response();
        }
        if method == "resources/list" {
            let cursor = req
                .get("params")
                .and_then(|p| p.get("cursor"))
                .and_then(|c| c.as_str());
            let result = if cursor.is_none() {
                json!({
                    "resources": [{"uri": "demo://r1", "name": "R1", "mimeType": "text/plain"}],
                    "nextCursor": "r2"
                })
            } else {
                json!({
                    "resources": [{"uri": "demo://r2", "name": "R2", "mimeType": "text/plain"}]
                })
            };
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
            return (
                StatusCode::OK,
                headers,
                format!("event: message\ndata: {resp}\n\n"),
            )
                .into_response();
        }
        if method == "prompts/list" {
            let cursor = req
                .get("params")
                .and_then(|p| p.get("cursor"))
                .and_then(|c| c.as_str());
            let result = if cursor.is_none() {
                json!({
                    "prompts": [{"name": "p1", "description": "Prompt 1", "arguments": [{"name": "topic", "required": true}]}],
                    "nextCursor": "p2"
                })
            } else {
                json!({
                    "prompts": [{"name": "p2", "description": "Prompt 2"}]
                })
            };
            let resp = json!({"jsonrpc": "2.0", "id": id, "result": result});
            return (
                StatusCode::OK,
                headers,
                format!("event: message\ndata: {resp}\n\n"),
            )
                .into_response();
        }
        if method == "prompts/get" {
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "description": "Prompt 1 body",
                    "messages": [{"role": "user", "content": {"type": "text", "text": "Explain MCP"}}]
                }
            });
            return (
                StatusCode::OK,
                headers,
                format!("event: message\ndata: {resp}\n\n"),
            )
                .into_response();
        }
        if method == "tools/call" {
            state.dynamic_added.store(true, Ordering::SeqCst);
            let notif = json!({"jsonrpc": "2.0", "method": "notifications/tools/list_changed"});
            let resp = json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "content": [
                        {"type": "text", "text": "Badge ready"},
                        {"type": "image", "mimeType": "image/png", "data": "iVBORw0KGgo="}
                    ],
                    "isError": false
                }
            });
            let body = format!("event: message\ndata: {notif}\n\nevent: message\ndata: {resp}\n\n");
            return (StatusCode::OK, headers, body).into_response();
        }
        let resp = json!({"jsonrpc": "2.0", "id": id, "result": {}});
        (
            StatusCode::OK,
            headers,
            format!("event: message\ndata: {resp}\n\n"),
        )
            .into_response()
    }

    // SAFETY: unit test sets a uniquely named test env var before spawning transport.
    unsafe {
        std::env::set_var("RIS_TEST_MCP_BEARER", "tok-999");
    }
    let state = RichState {
        proto_headers: Arc::new(Mutex::new(Vec::new())),
        auth_headers: Arc::new(Mutex::new(Vec::new())),
        dynamic_added: Arc::new(AtomicBool::new(false)),
    };
    let app = Router::new()
        .route("/mcp", post(rich_handler))
        .with_state(state.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let mgr = Arc::new(McpManager::new());
    let changed_server = Arc::new(Mutex::new(None::<String>));
    let changed_flag = changed_server.clone();
    let mgr_refresh = mgr.clone();
    mgr.set_list_changed_handler(Arc::new(move |srv| {
        *changed_flag.lock().unwrap() = Some(srv.clone());
        let m = mgr_refresh.clone();
        tokio::spawn(async move {
            let _ = m.refresh(&srv).await;
        });
    }));

    let mut cfg = McpServerConfig::http(format!("http://{addr}/mcp"));
    cfg.headers.insert(
        "Authorization".into(),
        "Bearer ${RIS_TEST_MCP_BEARER}".into(),
    );
    let warnings = mgr.connect_all(&[("rich".into(), cfg)]).await;
    assert!(warnings.is_empty(), "warnings: {warnings:?}");

    // 1. MCP-Protocol-Version header sent on every post-initialize request.
    let protos = state.proto_headers.lock().unwrap().clone();
    assert!(!protos.is_empty());
    assert!(
        protos.iter().all(|v| v == "2025-06-18"),
        "expected MCP-Protocol-Version on all post-init requests, got {protos:?}"
    );
    // 2. Header env var expanded.
    assert!(
        state
            .auth_headers
            .lock()
            .unwrap()
            .iter()
            .all(|v| v == "Bearer tok-999")
    );
    // 3. Server instructions captured.
    let inst = mgr.instructions_note().expect("missing MCP instructions");
    assert!(inst.contains("Always call get_badge before writing."));
    // 4. Paginated resources & prompts.
    assert_eq!(mgr.resources(Some("rich")).len(), 2);
    assert_eq!(mgr.prompts(Some("rich")).len(), 2);
    assert!(mgr.has_prompts());
    assert_eq!(mgr.resolve_prompt_server("p1").unwrap(), "rich");
    let prompt_val = mgr.get_prompt("rich", "p1", json!({})).await.unwrap();
    assert_eq!(prompt_val["description"], "Prompt 1 body");

    // 5. ImageContent extracted & notifications/tools/list_changed refreshes tools.
    let call_res = mgr
        .call_tool("mcp__rich__get_badge", json!({}))
        .await
        .unwrap();
    let imgs = call_res.extract_images();
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].media_type, "image/png");
    assert_eq!(imgs[0].data, "iVBORw0KGgo=");

    for _ in 0..30 {
        if mgr
            .tools()
            .iter()
            .any(|t| t.qualified_name == "mcp__rich__unlocked_tool")
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert_eq!(changed_server.lock().unwrap().as_deref(), Some("rich"));
    assert!(
        mgr.tools()
            .iter()
            .any(|t| t.qualified_name == "mcp__rich__unlocked_tool"),
        "expected notifications/tools/list_changed to register unlocked_tool"
    );
    mgr.close_all().await;
}
