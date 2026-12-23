//! M4 Mote `/api/v1` compatibility layer tests:
//! - Bearer auth enforced on `/api/v1/*`
//! - `/api/v1/capabilities` reports supported features
//! - Mote `auto` maps to `PermissionMode::Default` (never `Yolo`)
//! - Mote omitted submit mode defaults to busy-reject (`409`), NOT RIS steer
//! - Mote `mode: "enqueue"` maps to durable `SubmitMode::Enqueue` (survives cancel)

use ris_core::AgentRuntime;
use ris_core::config::{CliOverrides, RuntimeConfig};
use ris_core::provider::{MockProvider, ScriptedTurn, StopReason};
use ris_server::{run_with_listener, server_state};
use ris_wire::*;
use serde_json::{Value, json};
use std::sync::Arc;
use std::time::Duration;

#[tokio::test]
async fn m4_mote_compat_auth_permissions_busy_reject_and_durable_enqueue() {
    let ws = tempfile::tempdir().unwrap();
    let no_cfg = ws.path().join("none.toml");
    let mut cfg = RuntimeConfig::load(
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
    cfg.sandbox.mode = ris_core::sandbox::SandboxMode::DangerFullAccess;

    let mock = Arc::new(MockProvider::with_models(
        "mock",
        vec![ModelInfo::simple("mock", 128_000)],
    ));
    mock.push_turns(vec![
        ScriptedTurn::new()
            .with_tool(
                "shell",
                json!({"command": "echo first || git reset --hard"}),
            )
            .with_stop(StopReason::ToolUse),
        ScriptedTurn::text("durable enqueue ran"),
    ]);

    let rt = AgentRuntime::new_with_providers(cfg.clone(), vec![mock])
        .await
        .unwrap();
    let state = server_state(
        rt.clone(),
        Some("mote-token".into()),
        cfg.workspace.clone(),
        None,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let _ = run_with_listener(state, listener).await;
    });
    let base = format!("http://{addr}");
    let http = reqwest::Client::new();

    // 1. Auth enforced on /api/v1/*.
    let unauth = http
        .get(format!("{base}/api/v1/capabilities"))
        .send()
        .await
        .unwrap();
    assert_eq!(unauth.status().as_u16(), 401);

    let caps: Value = http
        .get(format!("{base}/api/v1/capabilities"))
        .bearer_auth("mote-token")
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(caps["engine"], "ris");
    assert_eq!(caps["capabilities"]["durable_enqueue"], true);
    assert_eq!(caps["capabilities"]["artifacts"], true);

    // 2. Mote `auto` maps to `default` (NOT `yolo`).
    let created: SessionSnapshot = http
        .post(format!("{base}/api/v1/sessions"))
        .bearer_auth("mote-token")
        .json(&json!({"permission_mode": "auto"}))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(created.meta.mode, PermissionMode::Default);
    let sid = created.meta.id;

    // 3. Start a turn that waits on shell approval.
    let start_resp = http
        .post(format!("{base}/api/v1/sessions/{sid}/messages"))
        .bearer_auth("mote-token")
        .header("Idempotency-Key", "mote-k1")
        .json(&json!({"text": "run shell"}))
        .send()
        .await
        .unwrap();
    assert_eq!(start_resp.status().as_u16(), 200);

    // Wait until waiting for approval.
    for _ in 0..100 {
        let st: Value = http
            .get(format!("{base}/api/v1/sessions/{sid}/state"))
            .bearer_auth("mote-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["pending"]["approvals"]
            .as_array()
            .is_some_and(|a| !a.is_empty())
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    // 4. Omitting `mode` on Mote `/api/v1/.../messages` while busy returns 409 Conflict!
    let busy_resp = http
        .post(format!("{base}/api/v1/sessions/{sid}/messages"))
        .bearer_auth("mote-token")
        .json(&json!({"text": "should reject"}))
        .send()
        .await
        .unwrap();
    assert_eq!(
        busy_resp.status().as_u16(),
        409,
        "Mote omitted mode must reject when busy"
    );

    // 5. `mode: "enqueue"` maps to durable Enqueue and survives cancelling turn 1!
    let enq_resp = http
        .post(format!("{base}/api/v1/sessions/{sid}/messages"))
        .bearer_auth("mote-token")
        .json(&json!({"text": "run after cancel", "mode": "enqueue"}))
        .send()
        .await
        .unwrap();
    assert_eq!(enq_resp.status().as_u16(), 202);

    http.post(format!("{base}/api/v1/sessions/{sid}/cancel"))
        .bearer_auth("mote-token")
        .send()
        .await
        .unwrap();

    // Wait until durable enqueue completes.
    let mut completed = false;
    for _ in 0..150 {
        let st: Value = http
            .get(format!("{base}/api/v1/sessions/{sid}/state"))
            .bearer_auth("mote-token")
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        if st["running"] == false
            && st["runs"]
                .as_array()
                .is_some_and(|r| r.len() >= 2 && r[1]["status"] == "completed")
        {
            completed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(completed, "Mote enqueue must survive cancellation");

    task.abort();
    rt.shutdown().await;
}
