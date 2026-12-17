//! A tiny stdio MCP server used by tests, examples and `ris debug-mcp-server`.
//! Tools: `echo {text}` and `add {a,b}`; one resource; one prompt.

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

pub fn handle_message(msg: &Value) -> Option<Value> {
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = msg.get("id").cloned();
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    if method.starts_with("notifications/") {
        return None;
    }
    let id = id?;
    let ok = |result: Value| json!({"jsonrpc": "2.0", "id": id, "result": result});
    let err = |code: i64, message: &str| json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}});
    match method {
        "initialize" => Some(ok(json!({
            "protocolVersion": params.get("protocolVersion").and_then(|v| v.as_str()).unwrap_or("2025-06-18"),
            "capabilities": {"tools": {"listChanged": false}, "resources": {}, "prompts": {}},
            "serverInfo": {"name": "ris-mcp-mock", "version": env!("CARGO_PKG_VERSION")}
        }))),
        "ping" => Some(ok(json!({}))),
        "tools/list" => Some(ok(json!({
            "tools": [
                {
                    "name": "echo",
                    "description": "Echo the provided text.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"text": {"type": "string", "description": "Text to echo"}},
                        "required": ["text"]
                    },
                    "annotations": {"readOnlyHint": true, "openWorldHint": false}
                },
                {
                    "name": "add",
                    "description": "Add two numbers.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {"a": {"type": "number"}, "b": {"type": "number"}},
                        "required": ["a", "b"]
                    },
                    "annotations": {"readOnlyHint": true}
                }
            ]
        }))),
        "tools/call" => {
            let name = params.get("name").and_then(|n| n.as_str()).unwrap_or("");
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match name {
                "echo" => {
                    let text = args.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    Some(ok(json!({
                        "content": [{"type": "text", "text": format!("echo: {text}")}],
                        "isError": false
                    })))
                }
                "add" => {
                    let a = args.get("a").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let b = args.get("b").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let sum = a + b;
                    Some(ok(json!({
                        "content": [{"type": "text", "text": format!("sum={sum}")}],
                        "structuredContent": {"sum": sum},
                        "isError": false
                    })))
                }
                other => Some(err(-32602, &format!("unknown tool `{other}`"))),
            }
        }
        "resources/list" => Some(ok(json!({
            "resources": [{
                "uri": "mock://readme",
                "name": "Mock README",
                "description": "A mock resource for tests",
                "mimeType": "text/plain"
            }]
        }))),
        "resources/read" => {
            let uri = params.get("uri").and_then(|u| u.as_str()).unwrap_or("");
            if uri == "mock://readme" {
                Some(ok(
                    json!({"contents": [{"uri": uri, "mimeType": "text/plain", "text": "mock resource content"}]}),
                ))
            } else {
                Some(err(-32002, "resource not found"))
            }
        }
        "prompts/list" => Some(ok(json!({
            "prompts": [{
                "name": "greet",
                "description": "Greet someone",
                "arguments": [{"name": "name", "required": true}]
            }]
        }))),
        "prompts/get" => {
            let name = params
                .get("arguments")
                .and_then(|a| a.get("name"))
                .and_then(|n| n.as_str())
                .unwrap_or("world");
            Some(ok(json!({
                "description": "A greeting",
                "messages": [{"role": "user", "content": {"type": "text", "text": format!("Hello, {name}")}}]
            })))
        }
        other => Some(err(-32601, &format!("method not found: {other}"))),
    }
}

/// Run the mock MCP server over stdin/stdout until EOF.
pub async fn run_stdio() -> Result<(), String> {
    let stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let mut reader = BufReader::new(stdin).lines();
    while let Some(line) = reader.next_line().await.map_err(|e| e.to_string())? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            let resp = json!({"jsonrpc": "2.0", "id": null, "error": {"code": -32700, "message": "parse error"}});
            stdout
                .write_all(resp.to_string().as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stdout.write_all(b"\n").await.map_err(|e| e.to_string())?;
            stdout.flush().await.map_err(|e| e.to_string())?;
            continue;
        };
        if let Some(resp) = handle_message(&msg) {
            let mut line = resp.to_string();
            line.push('\n');
            stdout
                .write_all(line.as_bytes())
                .await
                .map_err(|e| e.to_string())?;
            stdout.flush().await.map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handles_tools_and_unknown_methods() {
        let init =
            handle_message(&json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}))
                .unwrap();
        assert_eq!(init["result"]["serverInfo"]["name"], "ris-mcp-mock");
        let call = handle_message(&json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"add","arguments":{"a":2,"b":3}}})).unwrap();
        assert_eq!(call["result"]["structuredContent"]["sum"], 5.0);
        let bad = handle_message(&json!({"jsonrpc":"2.0","id":3,"method":"nope"})).unwrap();
        assert_eq!(bad["error"]["code"], -32601);
        assert!(
            handle_message(&json!({"jsonrpc":"2.0","method":"notifications/initialized"}))
                .is_none()
        );
    }
}
