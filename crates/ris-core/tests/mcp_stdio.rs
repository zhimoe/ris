use ris_core::mcp::{McpManager, McpServerConfig};
use serde_json::json;
use std::collections::BTreeMap;

#[tokio::test]
async fn stdio_handshake_list_call_resources_prompts() {
    let bin = env!("CARGO_BIN_EXE_ris-mcp-mock");
    let cfg = McpServerConfig {
        command: Some(bin.to_string()),
        args: vec![],
        env: BTreeMap::new(),
        cwd: None,
        url: None,
        headers: BTreeMap::new(),
        enabled: true,
        timeout_ms: Some(10_000),
        ..Default::default()
    };
    let mgr = McpManager::new();
    let warnings = mgr.connect_all(&[("mock".to_string(), cfg)]).await;
    assert!(warnings.is_empty(), "warnings: {warnings:?}");
    let tools = mgr.tools();
    assert_eq!(tools.len(), 2);
    let names: Vec<&str> = tools.iter().map(|t| t.qualified_name.as_str()).collect();
    assert!(names.contains(&"mcp__mock__echo"));
    assert!(names.contains(&"mcp__mock__add"));

    let add = mgr
        .call_tool("mcp__mock__add", json!({"a": 2, "b": 5}))
        .await
        .unwrap();
    assert!(!add.is_error);
    assert_eq!(add.structured_content.as_ref().unwrap()["sum"], 7.0);
    assert!(add.to_text().contains("sum=7"));

    let echo = mgr
        .call_tool("mcp__mock__echo", json!({"text": "hi"}))
        .await
        .unwrap();
    assert_eq!(echo.to_text(), "echo: hi");

    let res = mgr.read_resource("mock", "mock://readme").await.unwrap();
    assert_eq!(res["contents"][0]["text"], "mock resource content");
    let prompt = mgr
        .get_prompt("mock", "greet", json!({"name": "Ris"}))
        .await
        .unwrap();
    assert_eq!(prompt["messages"][0]["content"]["text"], "Hello, Ris");

    let summary = mgr.servers_summary();
    assert_eq!(summary[0].name, "mock");
    assert_eq!(summary[0].tool_count, 2);
    mgr.close_all().await;
}
