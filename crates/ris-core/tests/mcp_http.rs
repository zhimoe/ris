use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use ris_core::mcp::{McpManager, McpServerConfig};
use serde_json::{Value, json};
use std::sync::Arc;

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
