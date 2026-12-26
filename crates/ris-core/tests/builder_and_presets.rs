//! M2 acceptance tests: generic RuntimeBuilder, tool presets, non-coding
//! customer-service agent isolation, event hooks, and structured output JSON
//! Schema validation.

use async_trait::async_trait;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_core::provider::{MockProvider, ScriptedTurn, StopReason, ToolSpec};
use ris_core::tools::{PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome};
use ris_core::{RuntimeBuilder, tools::ToolRegistry};
use ris_wire::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

struct OrderLookupTool;

#[async_trait]
impl Tool for OrderLookupTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "order_lookup".into(),
            description: "Look up an order status by order_id".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "order_id": {"type": "string"}
                },
                "required": ["order_id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            target: args
                .get("order_id")
                .and_then(Value::as_str)
                .map(str::to_string),
            summary: "Look up customer order".into(),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let oid = args
            .get("order_id")
            .and_then(Value::as_str)
            .ok_or_else(|| ToolError::InvalidArgs("missing order_id".into()))?;
        let body = json!({
            "order_id": oid,
            "status": "shipped",
            "carrier": "UPS",
        })
        .to_string();
        Ok(ToolOutcome::ok(
            body,
            ToolPresentation {
                kind: ToolKind::default(),
                title: format!("order_lookup({oid})"),
                summary: Some("Order shipped".into()),
                ..Default::default()
            },
        ))
    }
}

async fn collect_turn(
    sub: &mut ris_core::shared::EventSubscription,
) -> (Vec<AgentEvent>, TurnCompletedInfo) {
    let mut events = Vec::new();
    while let Some(ev) = sub.next_replay() {
        if let EventPayload::TurnCompleted(info) = &ev.payload {
            let info = info.clone();
            events.push(ev);
            return (events, info);
        }
        events.push(ev);
    }
    loop {
        let ev = tokio::time::timeout(Duration::from_secs(10), sub.recv())
            .await
            .expect("timed out waiting for event")
            .expect("stream closed");
        if let EventPayload::TurnCompleted(info) = &ev.payload {
            let info = info.clone();
            events.push(ev);
            return (events, info);
        }
        events.push(ev);
    }
}

#[tokio::test]
async fn m2_customer_service_agent_blocks_all_coding_tools_and_local_context() {
    let ws = tempfile::tempdir().unwrap();
    // Place local coding files (AGENTS.md and .git) that must NOT leak into
    // the custom non-coding agent's prompt or tools.
    std::fs::write(ws.path().join("AGENTS.md"), "SECRET_CODING_INSTRUCTION").unwrap();
    std::fs::create_dir_all(ws.path().join(".git")).unwrap();
    std::fs::write(
        ws.path().join(".git/HEAD"),
        "ref: refs/heads/secret-branch\n",
    )
    .unwrap();

    let no_cfg = ws.path().join("none.toml");
    let cfg = RuntimeConfig::load(
        ws.path(),
        &CliOverrides {
            provider: Some("mock".into()),
            model: Some("mock".into()),
            data_dir: Some(ws.path().join(".ris-data").display().to_string()),
            config_file: Some(no_cfg.display().to_string()),
            ..Default::default()
        },
    )
    .unwrap();

    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        // Step 1: call allowed business tool AND attempt disallowed coding tool `shell`.
        ScriptedTurn::new()
            .with_tool("order_lookup", json!({"order_id": "ORD-42"}))
            .with_tool("shell", json!({"command": "whoami"}))
            .with_tool("read", json!({"path": "AGENTS.md"}))
            .with_stop(StopReason::ToolUse),
        // Step 2: final answer.
        ScriptedTurn::text("Order ORD-42 has shipped via UPS."),
    ]);

    let hook_count = Arc::new(AtomicUsize::new(0));
    let hook_counter = hook_count.clone();
    let rt = RuntimeBuilder::new(cfg)
        .provider(mock.clone())
        .tool_preset(ToolPreset::Custom)
        .tool(Arc::new(OrderLookupTool))
        .system_prompt("You are a customer support agent. Help users check order status.")
        .extra_instruction("Never disclose internal warehouse IDs.")
        .event_hook(Arc::new(move |_ev| {
            hook_counter.fetch_add(1, Ordering::Relaxed);
        }))
        .build()
        .await
        .unwrap();

    let snap = rt
        .create_session(CreateSessionRequest {
            mode: Some(PermissionMode::Yolo),
            ..Default::default()
        })
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let mut sub = rt.subscribe(&sid, None).await.unwrap();

    rt.submit(
        &sid,
        SubmitRequest {
            text: "Where is order ORD-42?".into(),
            mode: SubmitMode::StartOrReject,
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_events, done) = collect_turn(&mut sub).await;
    assert_eq!(done.status, TurnStatus::Completed, "{done:?}");

    // Verify model request only saw `order_lookup` and did NOT see local coding context.
    let reqs = mock.requests();
    assert_eq!(reqs.len(), 2);
    let tool_names: Vec<&str> = reqs[0].tools.iter().map(|t| t.name.as_str()).collect();
    assert_eq!(tool_names, vec!["order_lookup"]);
    let full_system = reqs[0].system.join("\n");
    assert!(full_system.contains("customer support agent"));
    assert!(full_system.contains("Never disclose internal warehouse IDs."));
    assert!(!full_system.contains("SECRET_CODING_INSTRUCTION"));
    assert!(!full_system.contains("secret-branch"));
    assert!(!full_system.contains("Workspace:"));

    // Verify `order_lookup` succeeded while `shell` and `read` failed as unknown tools.
    let final_snap = rt.snapshot(&sid).await.unwrap();
    let mut lookup_ok = false;
    let mut shell_rejected = false;
    let mut read_rejected = false;
    for item in &final_snap.items {
        if let ItemKind::ToolCall { name, output, .. } = &item.kind {
            match name.as_str() {
                "order_lookup" => {
                    assert_eq!(item.status, ItemStatus::Completed);
                    assert!(output.as_deref().unwrap_or("").contains("shipped"));
                    lookup_ok = true;
                }
                "shell" => {
                    assert_eq!(item.status, ItemStatus::Failed);
                    shell_rejected = true;
                }
                "read" => {
                    assert_eq!(item.status, ItemStatus::Failed);
                    read_rejected = true;
                }
                other => panic!("unexpected tool call: {other}"),
            }
        }
    }
    assert!(lookup_ok && shell_rejected && read_rejected);
    assert!(hook_count.load(Ordering::Relaxed) > 0);
    rt.shutdown().await;
}

#[test]
fn m2_tool_presets_expose_expected_capabilities() {
    assert!(
        ToolRegistry::for_preset(ToolPreset::Custom)
            .names()
            .is_empty()
    );
    assert_eq!(
        ToolRegistry::for_preset(ToolPreset::Minimal).names(),
        vec!["ask_user"]
    );
    let research = ToolRegistry::for_preset(ToolPreset::Research).names();
    assert!(research.contains(&"read".to_string()));
    assert!(research.contains(&"web_fetch".to_string()));
    assert!(research.contains(&"web_search".to_string()));
    assert!(!research.contains(&"write".to_string()));
    assert!(!research.contains(&"shell".to_string()));

    let office = ToolRegistry::for_preset(ToolPreset::Office).names();
    assert!(office.contains(&"write".to_string()));
    assert!(office.contains(&"shell".to_string()));
    assert!(office.contains(&"shell_output".to_string()));
    assert!(office.contains(&"shell_kill".to_string()));
    assert!(office.contains(&"web_fetch".to_string()));
    assert!(office.contains(&"web_search".to_string()));

    let coding = ToolRegistry::for_preset(ToolPreset::Coding).names();
    assert_eq!(coding.len(), 27 + usize::from(cfg!(unix)));
    assert_eq!(coding.iter().any(|s| s == "write_stdin"), cfg!(unix));
    for expected in [
        "apply_patch",
        "delete_file",
        "move_file",
        "git_status",
        "git_diff",
        "git_log",
        "browser",
        "git_inspect",
        "ast_search",
        "memory",
        "search_sessions",
        "publish_artifact",
    ] {
        assert!(coding.contains(&expected.to_string()), "missing {expected}");
    }
}

#[tokio::test]
async fn m2_structured_output_schema_validation_passes_and_rejects_invalid() {
    let ws = tempfile::tempdir().unwrap();
    let no_cfg = ws.path().join("none.toml");
    let cfg = RuntimeConfig::load(
        ws.path(),
        &CliOverrides {
            provider: Some("mock".into()),
            model: Some("mock".into()),
            data_dir: Some(ws.path().join(".ris-data").display().to_string()),
            config_file: Some(no_cfg.display().to_string()),
            ..Default::default()
        },
    )
    .unwrap();
    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::text(r#"{"total": 42, "currency": "USD"}"#),
        ScriptedTurn::text(r#"{"total": "not-a-number"}"#),
    ]);
    let rt = RuntimeBuilder::new(cfg)
        .provider(mock)
        .tool_preset(ToolPreset::Minimal)
        .build()
        .await
        .unwrap();
    let snap = rt
        .create_session(CreateSessionRequest::default())
        .await
        .unwrap();
    let sid = snap.meta.id.clone();
    let schema = json!({
        "type": "object",
        "required": ["total", "currency"],
        "properties": {
            "total": {"type": "integer"},
            "currency": {"type": "string"}
        }
    });

    let mut sub = rt.subscribe(&sid, None).await.unwrap();
    rt.submit(
        &sid,
        SubmitRequest {
            text: "return valid json".into(),
            mode: SubmitMode::StartOrReject,
            output_schema: Some(schema.clone()),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_, ok_done) = collect_turn(&mut sub).await;
    assert_eq!(ok_done.status, TurnStatus::Completed, "{ok_done:?}");

    rt.submit(
        &sid,
        SubmitRequest {
            text: "return invalid json".into(),
            mode: SubmitMode::StartOrReject,
            output_schema: Some(schema),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    let (_, bad_done) = collect_turn(&mut sub).await;
    assert_eq!(bad_done.status, TurnStatus::Failed);
    assert!(
        bad_done
            .error
            .as_deref()
            .unwrap_or("")
            .contains("output schema validation failed"),
        "{bad_done:?}"
    );
    rt.shutdown().await;
}
