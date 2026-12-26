use super::client::TerminalCreateRequest;
use super::protocol::{
    ClientCapabilities, ClientFsCapabilities, ClientInfo, ERR_INVALID_PARAMS, ERR_METHOD_NOT_FOUND,
    ERR_RESOURCE_NOT_FOUND, PermissionOption, PermissionOutcome, ProtocolVersion, RpcFrame,
};
use super::v1::parse_acp_prompt;
use super::*;
use base64::Engine;
use ris_core::provider::mock::{MockProvider, ScriptedTurn};
use ris_core::{AgentRuntime, RuntimeBuilder, RuntimeConfig};
use serde_json::{Value, json};
use std::sync::Arc;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio_util::sync::CancellationToken;

async fn test_runtime(provider: Arc<MockProvider>) -> (TempDir, Arc<AgentRuntime>) {
    let dir = TempDir::new().unwrap();
    let ws = dir.path().join("ws");
    let data = dir.path().join("data");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::create_dir_all(&data).unwrap();
    let overrides = ris_core::CliOverrides {
        data_dir: Some(data.to_string_lossy().to_string()),
        model: Some("mock/mock".to_string()),
        ..Default::default()
    };
    let mut cfg = RuntimeConfig::load(&ws, &overrides).unwrap();
    cfg.paths.data_dir = data;
    let rt = RuntimeBuilder::new(cfg)
        .provider(provider)
        .interactive_questions(false)
        .connect_mcp(false)
        .discover_local_skills(false)
        .discover_local_instructions(false)
        .build()
        .await
        .unwrap();
    (dir, rt)
}

async fn send_line(w: &mut tokio::io::DuplexStream, frame: &Value) {
    let mut line = serde_json::to_string(frame).unwrap();
    line.push('\n');
    w.write_all(line.as_bytes()).await.unwrap();
    w.flush().await.unwrap();
}

async fn recv_frame(r: &mut tokio::io::Lines<BufReader<tokio::io::DuplexStream>>) -> RpcFrame {
    let line = tokio::time::timeout(std::time::Duration::from_secs(5), r.next_line())
        .await
        .expect("timed out waiting for ACP frame")
        .unwrap()
        .expect("ACP stream closed unexpectedly");
    serde_json::from_str(&line).unwrap()
}

#[tokio::test]
async fn initialize_negotiates_v1_and_reserves_v2_seam() {
    let prov = Arc::new(MockProvider::standard());
    let (_dir, rt) = test_runtime(prov).await;
    let (client_in, server_out) = tokio::io::duplex(64 * 1024);
    let (server_in, mut client_out) = tokio::io::duplex(64 * 1024);
    let server = AcpServer::new(rt.clone(), server_out);
    let srv_clone = Arc::clone(&server);
    let serve_task = tokio::spawn(async move { srv_clone.serve(BufReader::new(server_in)).await });
    let mut reader = BufReader::new(client_in).lines();

    // v2-capable client negotiates cleanly down to v1.
    send_line(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "initialize",
            "params": {
                "protocolVersion": 2,
                "clientInfo": { "name": "zed", "version": "1.0.0" },
                "clientCapabilities": {
                    "fs": { "readTextFile": true, "writeTextFile": true },
                    "terminal": true
                }
            }
        }),
    )
    .await;

    let resp = recv_frame(&mut reader).await;
    assert!(resp.error.is_none(), "unexpected error: {:?}", resp.error);
    let res = resp.result.unwrap();
    assert_eq!(res["protocolVersion"], 1);
    assert_eq!(res["agentInfo"]["name"], "ris");
    assert_eq!(res["agentCapabilities"]["loadSession"], true);
    assert_eq!(
        res["agentCapabilities"]["promptCapabilities"]["image"],
        true
    );
    assert_eq!(
        res["agentCapabilities"]["promptCapabilities"]["embeddedContext"],
        true
    );
    assert!(res["agentCapabilities"]["sessionCapabilities"]["list"].is_object());
    assert!(res["agentCapabilities"]["sessionCapabilities"]["resume"].is_object());
    assert_eq!(server.protocol_version(), ProtocolVersion::V1);
    assert!(server.client_capabilities().fs.read_text_file);
    assert!(server.client_capabilities().fs.write_text_file);
    assert!(server.client_capabilities().terminal);

    // Invalid protocolVersion rejected with -32602.
    send_line(
        &mut client_out,
        &json!({
            "jsonrpc": "2.0",
            "id": 2,
            "method": "initialize",
            "params": { "protocolVersion": 0 }
        }),
    )
    .await;
    let err_resp = recv_frame(&mut reader).await;
    assert_eq!(err_resp.error.unwrap().code, ERR_INVALID_PARAMS);

    // Reserved v2 seam returns -32601 if invoked directly.
    server
        .v2
        .handle(
            &server,
            RpcFrame::request(json!(99), "session/new", json!({})),
        )
        .await;
    let v2_resp = recv_frame(&mut reader).await;
    assert_eq!(v2_resp.error.unwrap().code, ERR_METHOD_NOT_FOUND);

    drop(client_out);
    serve_task.await.unwrap().unwrap();
    rt.shutdown().await;
}

#[tokio::test]
async fn authenticate_and_session_lifecycle_and_history_replay() {
    let prov = Arc::new(MockProvider::standard());
    prov.push_turn(
        ScriptedTurn::new()
            .with_thinking("let me inspect")
            .with_tool("read", json!({ "path": "hello.txt" })),
    );
    prov.push_turn(ScriptedTurn::text("Read hello.txt successfully."));

    let (dir, rt) = test_runtime(prov).await;
    let ws = dir.path().join("ws");
    std::fs::write(ws.join("hello.txt"), "world\n").unwrap();

    let (client_in, server_out) = tokio::io::duplex(256 * 1024);
    let (server_in, mut client_out) = tokio::io::duplex(256 * 1024);
    let server = AcpServer::new(rt.clone(), server_out);
    let srv_clone = Arc::clone(&server);
    let serve_task = tokio::spawn(async move { srv_clone.serve(BufReader::new(server_in)).await });
    let mut reader = BufReader::new(client_in).lines();

    // authenticate
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":1,"method":"authenticate","params":{"methodId":"configured"}}),
    )
    .await;
    assert!(recv_frame(&mut reader).await.error.is_none());

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":2,"method":"authenticate","params":{"methodId":"nope"}}),
    )
    .await;
    assert_eq!(
        recv_frame(&mut reader).await.error.unwrap().code,
        ERR_INVALID_PARAMS
    );

    // session/new rejects relative cwd and invalid mcpServers
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":3,"method":"session/new","params":{"cwd":"relative/dir"}}),
    )
    .await;
    assert_eq!(
        recv_frame(&mut reader).await.error.unwrap().code,
        ERR_INVALID_PARAMS
    );

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":4,"method":"session/new","params":{"cwd":ws.to_string_lossy(),"mcpServers":[{"name":"broken"}]}}),
    )
    .await;
    assert_eq!(
        recv_frame(&mut reader).await.error.unwrap().code,
        ERR_INVALID_PARAMS
    );

    // valid session/new
    send_line(
        &mut client_out,
        &json!({
            "jsonrpc":"2.0",
            "id":5,
            "method":"session/new",
            "params":{
                "cwd": ws.to_string_lossy(),
                "title": "ACP Demo",
                "mcpServers": [{"name":"fs","command":"/bin/echo"}]
            }
        }),
    )
    .await;
    let new_resp = recv_frame(&mut reader).await;
    assert!(new_resp.error.is_none(), "{:?}", new_resp.error);
    let sid = new_resp.result.as_ref().unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(new_resp.result.as_ref().unwrap()["configOptions"].is_array());
    // available_commands_update notification follows session/new
    let cmd_notif = recv_frame(&mut reader).await;
    assert_eq!(cmd_notif.method.as_deref(), Some("session/update"));
    assert_eq!(
        cmd_notif.params.unwrap()["update"]["sessionUpdate"],
        "available_commands_update"
    );

    // session/set_mode
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":6,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"yolo"}}),
    )
    .await;
    assert!(recv_frame(&mut reader).await.error.is_none());
    let mode_upd = recv_frame(&mut reader).await;
    assert_eq!(
        mode_upd.params.unwrap()["update"]["sessionUpdate"],
        "current_mode_update"
    );
    let cfg_upd = recv_frame(&mut reader).await;
    assert_eq!(
        cfg_upd.params.unwrap()["update"]["sessionUpdate"],
        "config_option_update"
    );

    // session/set_config_option (thought_level)
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":7,"method":"session/set_config_option","params":{"sessionId":sid,"configId":"thought_level","value":"high"}}),
    )
    .await;
    let cfg_resp = recv_frame(&mut reader).await;
    assert!(cfg_resp.error.is_none());
    assert!(cfg_resp.result.unwrap()["configOptions"].is_array());
    let _ = recv_frame(&mut reader).await; // config_option_update

    // session/prompt streaming thinking + tool_call + tool_call_update + agent_message_chunk
    send_line(
        &mut client_out,
        &json!({
            "jsonrpc":"2.0",
            "id":8,
            "method":"session/prompt",
            "params":{
                "sessionId": sid,
                "prompt": [{"type":"text","text":"Read hello.txt"}]
            }
        }),
    )
    .await;
    let mut updates = Vec::new();
    let prompt_resp = loop {
        let f = recv_frame(&mut reader).await;
        if f.id.is_some() {
            break f;
        }
        if f.method.as_deref() == Some("session/update") {
            updates.push(
                f.params.unwrap()["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
    };
    assert!(prompt_resp.error.is_none(), "{:?}", prompt_resp.error);
    assert_eq!(prompt_resp.result.unwrap()["stopReason"], "end_turn");
    for want in [
        "agent_thought_chunk",
        "tool_call",
        "tool_call_update",
        "agent_message_chunk",
    ] {
        assert!(
            updates.iter().any(|u| u == want),
            "missing update {want} in {updates:?}"
        );
    }

    // session/load replays full history including user_message_chunk & tool calls
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":9,"method":"session/load","params":{"sessionId":sid}}),
    )
    .await;
    let mut replay_updates = Vec::new();
    loop {
        let f = recv_frame(&mut reader).await;
        if f.id.is_some() {
            assert!(f.error.is_none());
            break;
        }
        if f.method.as_deref() == Some("session/update") {
            replay_updates.push(
                f.params.unwrap()["update"]["sessionUpdate"]
                    .as_str()
                    .unwrap()
                    .to_string(),
            );
        }
    }
    let _ = recv_frame(&mut reader).await; // available_commands_update
    for want in [
        "user_message_chunk",
        "agent_thought_chunk",
        "tool_call",
        "tool_call_update",
        "agent_message_chunk",
    ] {
        assert!(
            replay_updates.iter().any(|u| u == want),
            "missing replay update {want} in {replay_updates:?}"
        );
    }

    // session/load on unknown session returns -32002
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":10,"method":"session/load","params":{"sessionId":"sess_missing"}}),
    )
    .await;
    assert_eq!(
        recv_frame(&mut reader).await.error.unwrap().code,
        ERR_RESOURCE_NOT_FOUND
    );

    // session/list with cwd filter returns ACP SessionInfo
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":11,"method":"session/list","params":{"cwd":ws.to_string_lossy()}}),
    )
    .await;
    let list_resp = recv_frame(&mut reader).await;
    assert!(list_resp.error.is_none());
    let sessions = list_resp.result.unwrap()["sessions"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(sessions.len(), 1);
    assert_eq!(sessions[0]["sessionId"], sid);
    assert!(sessions[0]["updatedAt"].as_str().is_some());

    // _ris/doctor & _ris/audit extensions
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":12,"method":"_ris/doctor","params":{}}),
    )
    .await;
    assert!(recv_frame(&mut reader).await.error.is_none());

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":13,"method":"_ris/audit","params":{"sessionId":sid}}),
    )
    .await;
    let audit_resp = recv_frame(&mut reader).await;
    assert!(audit_resp.error.is_none());
    assert!(audit_resp.result.unwrap()["audit_events"].is_array());

    drop(client_out);
    serve_task.await.unwrap().unwrap();
    rt.shutdown().await;
}

#[tokio::test]
async fn prompt_parsing_supports_embedded_resources_images_and_rejects_audio() {
    let raw_png = base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\nsecret");
    let (text, imgs) = parse_acp_prompt(Some(&json!([
        {"type": "text", "text": "Inspect"},
        {
            "type": "resource",
            "resource": {
                "uri": "file:///tmp/a.rs",
                "mimeType": "text/rust",
                "text": "fn main() {}"
            }
        },
        {
            "type": "resource",
            "resource": {
                "uri": "file:///tmp/img.png",
                "mimeType": "image/png",
                "blob": raw_png
            }
        },
        {
            "type": "resource_link",
            "uri": "file:///tmp/README.md",
            "name": "README.md",
            "description": "Docs"
        }
    ])))
    .unwrap();
    assert!(text.contains("fn main() {}"));
    assert!(text.contains("file:///tmp/README.md"));
    assert_eq!(imgs.len(), 1);
    assert_eq!(imgs[0].media_type, "image/png");

    // Reject audio with -32602
    let audio_err =
        parse_acp_prompt(Some(&json!([{"type": "audio", "data": "AA=="}]))).unwrap_err();
    assert_eq!(audio_err.code, ERR_INVALID_PARAMS);

    // Invalid base64 must not leak secret payload
    let bad_err = parse_acp_prompt(Some(&json!([
        {"type": "image", "mimeType": "image/png", "data": format!("!!{raw_png}!!")}
    ])))
    .unwrap_err();
    assert_eq!(bad_err.code, ERR_INVALID_PARAMS);
    assert!(!bad_err.message.contains(&raw_png));
}

#[tokio::test]
async fn session_cancel_notification_cancels_in_flight_prompt() {
    let prov = Arc::new(MockProvider::standard());
    prov.push_turn(ScriptedTurn::text("slow response").with_delay(3_000));
    let (_dir, rt) = test_runtime(prov).await;

    let (client_in, server_out) = tokio::io::duplex(64 * 1024);
    let (server_in, mut client_out) = tokio::io::duplex(64 * 1024);
    let server = AcpServer::new(rt.clone(), server_out);
    let srv_clone = Arc::clone(&server);
    let serve_task = tokio::spawn(async move { srv_clone.serve(BufReader::new(server_in)).await });
    let mut reader = BufReader::new(client_in).lines();

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{}}),
    )
    .await;
    let sid = recv_frame(&mut reader).await.result.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = recv_frame(&mut reader).await; // available_commands_update

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"go"}}),
    )
    .await;

    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    // Send session/cancel as notification (no id)
    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":sid}}),
    )
    .await;

    let prompt_resp = loop {
        let f = recv_frame(&mut reader).await;
        if f.id == Some(json!(2)) {
            break f;
        }
    };
    assert!(prompt_resp.error.is_none(), "{:?}", prompt_resp.error);
    assert_eq!(prompt_resp.result.unwrap()["stopReason"], "cancelled");

    drop(client_out);
    serve_task.await.unwrap().unwrap();
    rt.shutdown().await;
}

#[tokio::test]
async fn client_capability_reverse_rpcs_and_gating() {
    let prov = Arc::new(MockProvider::standard());
    let (_dir, rt) = test_runtime(prov).await;
    let (client_in, server_out) = tokio::io::duplex(64 * 1024);
    let (server_in, mut client_out) = tokio::io::duplex(64 * 1024);
    let server = AcpServer::new(rt.clone(), server_out);
    let cancel = CancellationToken::new();

    // Unadvertised capabilities are gated.
    assert_eq!(
        server
            .read_text_file("s1", "/a.txt", None, None, &cancel)
            .await
            .unwrap_err()
            .code,
        ERR_METHOD_NOT_FOUND
    );
    assert_eq!(
        server
            .create_terminal(
                TerminalCreateRequest {
                    session_id: "s1".into(),
                    command: "echo".into(),
                    ..Default::default()
                },
                &cancel
            )
            .await
            .unwrap_err()
            .code,
        ERR_METHOD_NOT_FOUND
    );

    server.record_initialize(
        ProtocolVersion::V1,
        ClientInfo::default(),
        ClientCapabilities {
            fs: ClientFsCapabilities {
                read_text_file: true,
                write_text_file: true,
            },
            terminal: true,
        },
    );

    let srv_clone = Arc::clone(&server);
    let serve_task = tokio::spawn(async move { srv_clone.serve(BufReader::new(server_in)).await });

    // Fake editor responding to agent reverse-RPC calls.
    let editor_task = tokio::spawn(async move {
        let mut reader = BufReader::new(client_in).lines();
        while let Ok(Some(line)) = reader.next_line().await {
            let req: RpcFrame = serde_json::from_str(&line).unwrap();
            let result = match req.method.as_deref().unwrap_or("") {
                "fs/read_text_file" => json!({"content": "editor content"}),
                "fs/write_text_file" => json!({}),
                "terminal/create" => json!({"terminalId": "term-1"}),
                "terminal/output" => {
                    json!({"output": "ok\n", "truncated": false, "exitStatus": {"exitCode": 0}})
                }
                "terminal/wait_for_exit" => json!({"exitCode": 0}),
                "terminal/kill" | "terminal/release" => json!({}),
                "session/request_permission" => {
                    json!({"outcome": {"outcome": "selected", "optionId": "allow_once"}})
                }
                _ => json!({}),
            };
            send_line(
                &mut client_out,
                &json!({"jsonrpc": "2.0", "id": req.id, "result": result}),
            )
            .await;
        }
    });

    assert_eq!(
        server
            .read_text_file("s1", "/a.txt", Some(1), Some(10), &cancel)
            .await
            .unwrap(),
        "editor content"
    );
    server
        .write_text_file("s1", "/a.txt", "updated", &cancel)
        .await
        .unwrap();
    let tid = server
        .create_terminal(
            TerminalCreateRequest {
                session_id: "s1".into(),
                command: "echo".into(),
                args: vec!["ok".into()],
                ..Default::default()
            },
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(tid, "term-1");
    let out = server.terminal_output("s1", &tid, &cancel).await.unwrap();
    assert_eq!(out.output, "ok\n");
    assert_eq!(out.exit_status.unwrap().exit_code, Some(0));
    let exit = server
        .wait_for_terminal_exit("s1", &tid, &cancel)
        .await
        .unwrap();
    assert_eq!(exit.exit_code, Some(0));
    server.kill_terminal("s1", &tid, &cancel).await.unwrap();
    server.release_terminal("s1", &tid, &cancel).await.unwrap();
    let perm = server
        .request_permission(
            "s1",
            json!({"toolCallId": "c1"}),
            &[PermissionOption {
                option_id: "allow_once".into(),
                name: "Allow".into(),
                kind: "allow_once".into(),
            }],
            &cancel,
        )
        .await
        .unwrap();
    assert_eq!(
        perm,
        PermissionOutcome::Selected {
            option_id: "allow_once".into()
        }
    );

    editor_task.abort();
    server.conn_cancel().cancel();
    serve_task.abort();
    rt.shutdown().await;
}

#[tokio::test]
async fn session_prompt_approval_round_trip() {
    let prov = Arc::new(MockProvider::standard());
    // In `accept-edits` mode, shell execution requires explicit approval.
    prov.push_turn(
        ScriptedTurn::new().with_tool("shell", json!({ "command": "echo approved-via-acp" })),
    );
    prov.push_turn(ScriptedTurn::text("Command completed"));

    let (dir, rt) = test_runtime(prov).await;
    let ws = dir.path().join("ws");
    let (client_in, server_out) = tokio::io::duplex(64 * 1024);
    let (server_in, mut client_out) = tokio::io::duplex(64 * 1024);
    let server = AcpServer::new(rt.clone(), server_out);
    let srv_clone = Arc::clone(&server);
    let serve_task = tokio::spawn(async move { srv_clone.serve(BufReader::new(server_in)).await });
    let mut reader = BufReader::new(client_in).lines();

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":1,"method":"session/new","params":{"cwd":ws.to_string_lossy()}}),
    )
    .await;
    let sid = recv_frame(&mut reader).await.result.unwrap()["sessionId"]
        .as_str()
        .unwrap()
        .to_string();
    let _ = recv_frame(&mut reader).await; // available_commands_update

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":10,"method":"session/set_mode","params":{"sessionId":sid,"modeId":"accept-edits"}}),
    )
    .await;
    assert!(recv_frame(&mut reader).await.error.is_none());
    let _ = recv_frame(&mut reader).await; // current_mode_update
    let _ = recv_frame(&mut reader).await; // config_option_update

    send_line(
        &mut client_out,
        &json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":sid,"prompt":"run echo"}}),
    )
    .await;

    let mut saw_permission_request = false;
    let mut saw_tool_output = false;
    let prompt_resp = loop {
        let f = recv_frame(&mut reader).await;
        if f.method.as_deref() == Some("session/request_permission") {
            let params = f.params.as_ref().unwrap();
            assert_eq!(params["toolCall"]["kind"], "execute");
            saw_permission_request = true;
            send_line(
                &mut client_out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": f.id,
                    "result": {
                        "outcome": {
                            "outcome": "selected",
                            "optionId": "allow_once"
                        }
                    }
                }),
            )
            .await;
            continue;
        }
        if f.method.as_deref() == Some("session/update") {
            let upd = &f.params.as_ref().unwrap()["update"];
            if upd["sessionUpdate"] == "tool_call_update"
                && upd["status"] == "completed"
                && upd.to_string().contains("approved-via-acp")
            {
                saw_tool_output = true;
            }
        }
        if f.id == Some(json!(2)) {
            break f;
        }
    };
    assert!(
        saw_permission_request,
        "expected session/request_permission"
    );
    assert!(saw_tool_output, "expected approved tool output");
    assert!(prompt_resp.error.is_none(), "{:?}", prompt_resp.error);
    assert_eq!(prompt_resp.result.unwrap()["stopReason"], "end_turn");

    drop(client_out);
    serve_task.await.unwrap().unwrap();
    rt.shutdown().await;
}
