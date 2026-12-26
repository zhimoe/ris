//! Full ACP v1 (`protocolVersion: 1`) handler backed by `ris_core::AgentRuntime`.

use super::AcpServer;
use super::protocol::{
    AcpError, AgentInfo, AuthMethod, AvailableCommand, ClientCapabilities, ClientInfo,
    McpServerConfig, PermissionOption, PermissionOutcome, PlanEntry, ProtocolVersion, RpcFrame,
    SessionConfigOption, SessionConfigSelectOption, SessionInfo, SessionMode, SessionModeState,
    ToolCallLocation, negotiate_protocol_version,
};
use base64::Engine;
use ris_core::redact::redact_secrets;
use ris_wire::*;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;

const MAX_ACP_PROMPT_IMAGES: usize = 4;
const MAX_ACP_PROMPT_IMAGE_BYTES: usize = 20 << 20;
const SESSION_LIST_PAGE_SIZE: usize = 50;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct V1Handler;

impl V1Handler {
    pub(crate) fn initialize_result(&self, _client_caps: &ClientCapabilities) -> Value {
        json!({
            "protocolVersion": ProtocolVersion::V1.as_u64(),
            "agentInfo": AgentInfo {
                name: "ris".to_string(),
                title: Some("Ris".to_string()),
                version: env!("CARGO_PKG_VERSION").to_string(),
            },
            "agentCapabilities": {
                "loadSession": true,
                "promptCapabilities": {
                    "image": true,
                    "audio": false,
                    "embeddedContext": true,
                },
                "mcpCapabilities": {
                    "http": false,
                    "sse": false,
                },
                "sessionCapabilities": {
                    "list": {},
                    "resume": {},
                },
            },
            "authMethods": Vec::<AuthMethod>::new(),
        })
    }

    pub(crate) async fn handle(&self, server: &Arc<AcpServer>, req: RpcFrame) {
        let method = req.method.as_deref().unwrap_or_default();
        let params = req.params.unwrap_or_else(|| json!({}));

        match method {
            "initialize" => self.handle_initialize(server, req.id, &params).await,
            "authenticate" => self.handle_authenticate(server, req.id, &params).await,
            "session/new" => self.handle_session_new(server, req.id, &params).await,
            "session/list" => self.handle_session_list(server, req.id, &params).await,
            "session/load" => {
                self.handle_session_load(server, req.id, &params, true)
                    .await
            }
            "session/resume" => {
                self.handle_session_load(server, req.id, &params, false)
                    .await
            }
            "session/set_mode" => self.handle_set_mode(server, req.id, &params).await,
            "session/set_config_option" => {
                self.handle_set_config_option(server, req.id, &params).await
            }
            "session/cancel" => self.handle_session_cancel(server, req.id, &params).await,
            "session/prompt" => self.handle_session_prompt(server, req.id, &params).await,
            "_ris/audit" => self.handle_ris_audit(server, req.id, &params).await,
            "_ris/rewind" => self.handle_ris_rewind(server, req.id, &params).await,
            "_ris/doctor" => self.handle_ris_doctor(server, req.id).await,
            other => {
                server
                    .reply_error(req.id, AcpError::method_not_found(other))
                    .await;
            }
        }
    }

    async fn handle_initialize(&self, server: &Arc<AcpServer>, id: Option<Value>, params: &Value) {
        let ver = match negotiate_protocol_version(params.get("protocolVersion")) {
            Ok(v) => v,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        let client_info: ClientInfo = params
            .get("clientInfo")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        let client_caps: ClientCapabilities = params
            .get("clientCapabilities")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default();
        server.record_initialize(ver, client_info, client_caps.clone());
        let res = match ver {
            ProtocolVersion::V1 => self.initialize_result(&client_caps),
            ProtocolVersion::V2 => server
                .v2
                .initialize_result(&client_caps)
                .unwrap_or_else(|| self.initialize_result(&client_caps)),
        };
        server.reply_result(id, res).await;
    }

    async fn handle_authenticate(
        &self,
        server: &Arc<AcpServer>,
        id: Option<Value>,
        params: &Value,
    ) {
        let method_id = str_field(params, "methodId").trim().to_string();
        if method_id.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("methodId is required"))
                .await;
            return;
        }
        match method_id.as_str() {
            "none" | "env" | "configured" => {
                server.reply_result(id, json!({})).await;
            }
            other => {
                server
                    .reply_error(
                        id,
                        AcpError::invalid_params(format!("unsupported auth method `{other}`")),
                    )
                    .await;
            }
        }
    }

    async fn handle_session_new(&self, server: &Arc<AcpServer>, id: Option<Value>, params: &Value) {
        let cwd = match validate_optional_cwd(str_field(params, "cwd")) {
            Ok(c) => c,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        let mcp_servers = match parse_mcp_servers(params.get("mcpServers")) {
            Ok(m) => m,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        let title = {
            let t = str_field(params, "title").trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };
        let req = CreateSessionRequest {
            title,
            cwd: cwd.clone(),
            ..Default::default()
        };
        let snap = match server.runtime().create_session(req).await {
            Ok(s) => s,
            Err(e) => {
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };
        let sid = snap.meta.id.as_str().to_string();
        server.set_session_meta(
            &sid,
            cwd.or_else(|| Some(snap.meta.cwd.clone())),
            mcp_servers,
        );
        let modes = session_mode_state(snap.meta.mode);
        let config_options = session_config_options(server, &snap.meta);
        server
            .reply_result(
                id,
                json!({
                    "sessionId": sid,
                    "modes": modes,
                    "configOptions": config_options,
                }),
            )
            .await;
        emit_available_commands(server, &sid).await;
    }

    async fn handle_session_list(
        &self,
        server: &Arc<AcpServer>,
        id: Option<Value>,
        params: &Value,
    ) {
        let cwd_filter = match validate_optional_cwd(str_field(params, "cwd")) {
            Ok(Some(c)) => Some(canonical_cwd(&c)),
            Ok(None) => None,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        let offset = match str_field(params, "cursor").trim() {
            "" => 0usize,
            raw => match raw.parse::<usize>() {
                Ok(n) => n,
                Err(_) => {
                    server
                        .reply_error(id, AcpError::invalid_params("invalid cursor"))
                        .await;
                    return;
                }
            },
        };
        let raw_sessions = match server.runtime().list_sessions().await {
            Ok(list) => list,
            Err(e) => {
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };
        let mut filtered = Vec::with_capacity(raw_sessions.len());
        for sess in raw_sessions {
            let sid = sess.id.as_str().to_string();
            let cwd = server.session_cwd(&sid).unwrap_or_else(|| sess.cwd.clone());
            if let Some(ref want) = cwd_filter
                && canonical_cwd(&cwd) != *want
            {
                continue;
            }
            let updated_at =
                chrono::DateTime::<chrono::Utc>::from_timestamp_millis(sess.updated_at)
                    .map(|dt| dt.to_rfc3339());
            let title = if sess.title.is_empty() {
                None
            } else {
                Some(sess.title)
            };
            filtered.push(SessionInfo {
                session_id: sid,
                cwd,
                title,
                updated_at,
            });
        }
        let start = offset.min(filtered.len());
        let end = (start + SESSION_LIST_PAGE_SIZE).min(filtered.len());
        let page = filtered[start..end].to_vec();
        let mut result = json!({ "sessions": page });
        if end < filtered.len() {
            result["nextCursor"] = Value::String(end.to_string());
        }
        server.reply_result(id, result).await;
    }

    async fn handle_session_load(
        &self,
        server: &Arc<AcpServer>,
        id: Option<Value>,
        params: &Value,
        replay_history: bool,
    ) {
        let sid_raw = first_non_empty(params, &["sessionId", "session_id"]);
        if sid_raw.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("sessionId is required"))
                .await;
            return;
        }
        let cwd = match validate_optional_cwd(str_field(params, "cwd")) {
            Ok(c) => c,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        let mcp_servers = match parse_mcp_servers(params.get("mcpServers")) {
            Ok(m) => m,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        let sid = match SessionId::parse(sid_raw) {
            Ok(s) => s,
            Err(_) => {
                server
                    .reply_error(
                        id,
                        AcpError::resource_not_found(format!("session `{sid_raw}` not found")),
                    )
                    .await;
                return;
            }
        };
        let snap = match server.runtime().snapshot(&sid).await {
            Ok(s) => s,
            Err(e) => {
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };
        if let Some(requested_cwd) = &cwd
            && canonical_cwd(requested_cwd) != canonical_cwd(&snap.meta.cwd)
        {
            server
                .reply_error(
                    id,
                    AcpError::invalid_params(format!(
                        "cwd `{requested_cwd}` does not match session workspace `{}`",
                        snap.meta.cwd
                    )),
                )
                .await;
            return;
        }
        let sid_str = snap.meta.id.as_str().to_string();
        server.set_session_meta(&sid_str, Some(snap.meta.cwd.clone()), mcp_servers);

        if replay_history {
            replay_snapshot_history(server, &sid_str, &snap).await;
        }

        let modes = session_mode_state(snap.meta.mode);
        let config_options = session_config_options(server, &snap.meta);
        server
            .reply_result(
                id,
                json!({
                    "sessionId": sid_str,
                    "modes": modes,
                    "configOptions": config_options,
                }),
            )
            .await;
        emit_available_commands(server, &sid_str).await;
    }

    async fn handle_set_mode(&self, server: &Arc<AcpServer>, id: Option<Value>, params: &Value) {
        let sid_raw = first_non_empty(params, &["sessionId", "session_id"]);
        if sid_raw.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("sessionId is required"))
                .await;
            return;
        }
        let mode_raw = first_non_empty(params, &["modeId", "mode"]);
        if mode_raw.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("modeId is required"))
                .await;
            return;
        }
        let Some(mode) = PermissionMode::parse(mode_raw) else {
            server
                .reply_error(
                    id,
                    AcpError::invalid_params(format!("invalid modeId `{mode_raw}`")),
                )
                .await;
            return;
        };
        let sid = match SessionId::parse(sid_raw) {
            Ok(s) => s,
            Err(_) => {
                server
                    .reply_error(
                        id,
                        AcpError::resource_not_found(format!("session `{sid_raw}` not found")),
                    )
                    .await;
                return;
            }
        };
        if let Err(e) = server.runtime().set_mode(&sid, mode).await {
            server.reply_error(id, map_runtime_err(e)).await;
            return;
        }
        let snap = server.runtime().snapshot(&sid).await.ok();
        let mode_str = mode.as_str();
        server.reply_result(id, json!({ "modeId": mode_str })).await;
        let _ = server
            .send_update(
                sid.as_str(),
                json!({
                    "sessionUpdate": "current_mode_update",
                    "currentModeId": mode_str,
                }),
            )
            .await;
        if let Some(s) = snap {
            let opts = session_config_options(server, &s.meta);
            let _ = server
                .send_update(
                    sid.as_str(),
                    json!({
                        "sessionUpdate": "config_option_update",
                        "configOptions": opts,
                    }),
                )
                .await;
        }
    }

    async fn handle_set_config_option(
        &self,
        server: &Arc<AcpServer>,
        id: Option<Value>,
        params: &Value,
    ) {
        let sid_raw = first_non_empty(params, &["sessionId", "session_id"]);
        if sid_raw.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("sessionId is required"))
                .await;
            return;
        }
        let config_id = first_non_empty(params, &["configId", "id"]).trim();
        let value = str_field(params, "value").trim();
        if config_id.is_empty() || value.is_empty() {
            server
                .reply_error(
                    id,
                    AcpError::invalid_params("configId and value are required"),
                )
                .await;
            return;
        }
        let sid = match SessionId::parse(sid_raw) {
            Ok(s) => s,
            Err(_) => {
                server
                    .reply_error(
                        id,
                        AcpError::resource_not_found(format!("session `{sid_raw}` not found")),
                    )
                    .await;
                return;
            }
        };

        let mut mode_changed: Option<&'static str> = None;
        match config_id {
            "mode" => {
                let Some(mode) = PermissionMode::parse(value) else {
                    server
                        .reply_error(
                            id,
                            AcpError::invalid_params(format!("invalid mode `{value}`")),
                        )
                        .await;
                    return;
                };
                if let Err(e) = server.runtime().set_mode(&sid, mode).await {
                    server.reply_error(id, map_runtime_err(e)).await;
                    return;
                }
                mode_changed = Some(mode.as_str());
            }
            "model" => {
                let snap = match server.runtime().snapshot(&sid).await {
                    Ok(s) => s,
                    Err(e) => {
                        server.reply_error(id, map_runtime_err(e)).await;
                        return;
                    }
                };
                let catalog = server.runtime().model_catalog();
                let known = |id: &str| catalog.iter().any(|p| p.id == id);
                let (prov_opt, model) = split_model_ref(value, known);
                let provider = prov_opt.unwrap_or(&snap.meta.provider);
                if let Err(e) = server.runtime().set_model(&sid, provider, model).await {
                    server.reply_error(id, map_runtime_err(e)).await;
                    return;
                }
            }
            "thought_level" => {
                if let Err(e) = server
                    .runtime()
                    .set_effort(&sid, Some(value.to_string()))
                    .await
                {
                    server.reply_error(id, map_runtime_err(e)).await;
                    return;
                }
            }
            other => {
                server
                    .reply_error(
                        id,
                        AcpError::invalid_params(format!("unsupported configId `{other}`")),
                    )
                    .await;
                return;
            }
        }

        let snap = match server.runtime().snapshot(&sid).await {
            Ok(s) => s,
            Err(e) => {
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };
        let opts = session_config_options(server, &snap.meta);
        server
            .reply_result(id, json!({ "configOptions": opts }))
            .await;
        if let Some(m) = mode_changed {
            let _ = server
                .send_update(
                    sid.as_str(),
                    json!({
                        "sessionUpdate": "current_mode_update",
                        "currentModeId": m,
                    }),
                )
                .await;
        }
        let _ = server
            .send_update(
                sid.as_str(),
                json!({
                    "sessionUpdate": "config_option_update",
                    "configOptions": opts,
                }),
            )
            .await;
    }

    async fn handle_session_cancel(
        &self,
        server: &Arc<AcpServer>,
        id: Option<Value>,
        params: &Value,
    ) {
        let sid_raw = first_non_empty(params, &["sessionId", "session_id"]);
        if sid_raw.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("sessionId is required"))
                .await;
            return;
        }
        server.cancel_session(sid_raw);
        if let Ok(sid) = SessionId::parse(sid_raw) {
            let _ = server.runtime().cancel(&sid).await;
        }
        if id.is_some() {
            server.reply_result(id, json!({})).await;
        }
    }

    async fn handle_session_prompt(
        &self,
        server: &Arc<AcpServer>,
        id: Option<Value>,
        params: &Value,
    ) {
        let sid_raw = first_non_empty(params, &["sessionId", "session_id"]);
        if sid_raw.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("sessionId is required"))
                .await;
            return;
        }
        let (prompt_text, images) = match parse_acp_prompt(params.get("prompt")) {
            Ok(parsed) => parsed,
            Err(e) => {
                server.reply_error(id, e).await;
                return;
            }
        };
        if prompt_text.trim().is_empty() && images.is_empty() {
            server
                .reply_error(id, AcpError::invalid_params("prompt is required"))
                .await;
            return;
        }
        let sid = match SessionId::parse(sid_raw) {
            Ok(s) => s,
            Err(_) => {
                server
                    .reply_error(
                        id,
                        AcpError::resource_not_found(format!("session `{sid_raw}` not found")),
                    )
                    .await;
                return;
            }
        };

        // Handle advertised built-in slash commands directly instead of forwarding them as LLM prompts.
        if images.is_empty()
            && let Some(handled_msg) =
                try_handle_slash_command(server, &sid, prompt_text.trim()).await
        {
            match handled_msg {
                Ok(text) => {
                    let _ = server
                        .send_update(
                            sid.as_str(),
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": text },
                            }),
                        )
                        .await;
                    server
                        .reply_result(id, json!({ "stopReason": "end_turn" }))
                        .await;
                }
                Err(e) => server.reply_error(id, e).await,
            }
            return;
        }

        // Register cancellation token before async snapshot/subscribe/submit so an
        // early `session/cancel` cannot race past an unregistered prompt.
        let cancel = server.register_session_cancel(sid.as_str());

        let snap = match server.runtime().snapshot(&sid).await {
            Ok(s) => s,
            Err(e) => {
                server.clear_session_cancel(sid.as_str());
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };
        let mut sub = match server.runtime().subscribe(&sid, Some(snap.last_seq)).await {
            Ok(s) => s,
            Err(e) => {
                server.clear_session_cancel(sid.as_str());
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };

        if cancel.is_cancelled() {
            server.clear_session_cancel(sid.as_str());
            server
                .reply_result(id, json!({ "stopReason": "cancelled" }))
                .await;
            return;
        }

        let output_schema = params
            .get("output_schema")
            .or_else(|| params.get("_meta").and_then(|m| m.get("output_schema")))
            .filter(|v| !v.is_null())
            .cloned();

        let outcome = match server
            .runtime()
            .submit(
                &sid,
                SubmitRequest {
                    text: prompt_text,
                    images,
                    mode: SubmitMode::StartOrReject,
                    output_schema,
                    ..Default::default()
                },
            )
            .await
        {
            Ok(o) => o,
            Err(e) => {
                server.clear_session_cancel(sid.as_str());
                server.reply_error(id, map_runtime_err(e)).await;
                return;
            }
        };
        let turn_id = match outcome {
            SubmitOutcome::Started { turn_id } => turn_id,
            SubmitOutcome::Rejected { reason } => {
                server.clear_session_cancel(sid.as_str());
                server
                    .reply_error(id, AcpError::internal(format!("turn rejected: {reason}")))
                    .await;
                return;
            }
            _ => {
                server.clear_session_cancel(sid.as_str());
                server
                    .reply_error(id, AcpError::internal("unexpected submit outcome"))
                    .await;
                return;
            }
        };

        if cancel.is_cancelled() {
            let _ = server.runtime().cancel(&sid).await;
        }

        let mut streamed_items: HashSet<ItemId> = HashSet::new();
        let mut tool_calls_by_item: HashMap<ItemId, String> = HashMap::new();
        let mut requested_approvals: HashSet<RequestId> = HashSet::new();
        let mut pending_approvals: Vec<tokio::task::JoinHandle<()>> = Vec::new();

        let stop_result: Result<&'static str, AcpError> = loop {
            let next_ev = if let Some(ev) = sub.next_replay() {
                Some(ev)
            } else {
                tokio::select! {
                    ev = sub.recv() => ev,
                    _ = server.conn_cancel().cancelled() => {
                        let _ = server.runtime().cancel(&sid).await;
                        break Ok("cancelled");
                    }
                }
            };
            let Some(ev) = next_ev else {
                break if cancel.is_cancelled() {
                    Ok("cancelled")
                } else {
                    Err(AcpError::internal(
                        "session event stream closed before turn completed",
                    ))
                };
            };

            let for_this_turn = ev.turn_id.as_ref() == Some(&turn_id);

            match ev.payload {
                EventPayload::ItemStarted { item } if for_this_turn => {
                    if let ItemKind::ToolCall {
                        call_id,
                        name,
                        arguments,
                        presentation,
                        ..
                    } = item.kind
                    {
                        let cid = call_id.as_str().to_string();
                        tool_calls_by_item.insert(item.id, cid.clone());
                        let title = presentation
                            .as_ref()
                            .map(|p| p.title.clone())
                            .filter(|t| !t.is_empty())
                            .unwrap_or_else(|| name.clone());
                        let kind = presentation
                            .as_ref()
                            .map(|p| map_wire_tool_kind(p.kind))
                            .unwrap_or_else(|| infer_tool_kind(&name));
                        let mut redacted_args = arguments;
                        redact_value(&mut redacted_args);
                        let locations = extract_tool_locations(&redacted_args);
                        let mut upd = json!({
                            "sessionUpdate": "tool_call",
                            "toolCallId": cid,
                            "title": redact_secrets(&title),
                            "kind": kind,
                            "status": "in_progress",
                            "rawInput": redacted_args,
                        });
                        if !locations.is_empty() {
                            upd["locations"] = json!(locations);
                        }
                        let _ = server.send_update(sid.as_str(), upd).await;
                    }
                }
                EventPayload::ItemDelta { item_id, delta } if for_this_turn => match delta {
                    ItemDelta::Text { delta } if !delta.is_empty() => {
                        streamed_items.insert(item_id);
                        let _ = server
                            .send_update(
                                sid.as_str(),
                                json!({
                                    "sessionUpdate": "agent_message_chunk",
                                    "content": { "type": "text", "text": delta },
                                }),
                            )
                            .await;
                    }
                    ItemDelta::Thinking { delta } if !delta.is_empty() => {
                        streamed_items.insert(item_id);
                        let _ = server
                            .send_update(
                                sid.as_str(),
                                json!({
                                    "sessionUpdate": "agent_thought_chunk",
                                    "content": { "type": "text", "text": delta },
                                }),
                            )
                            .await;
                    }
                    _ => {}
                },
                EventPayload::ItemProgress { item_id, message } if for_this_turn => {
                    if let Some(cid) = tool_calls_by_item.get(&item_id)
                        && !message.is_empty()
                    {
                        let _ = server
                            .send_update(
                                sid.as_str(),
                                json!({
                                    "sessionUpdate": "tool_call_update",
                                    "toolCallId": cid,
                                    "status": "in_progress",
                                    "content": [{
                                        "type": "content",
                                        "content": { "type": "text", "text": message },
                                    }],
                                }),
                            )
                            .await;
                    }
                }
                EventPayload::ItemCompleted { item } if for_this_turn => match item.kind {
                    ItemKind::AgentMessage { text } => {
                        if !streamed_items.contains(&item.id) && !text.is_empty() {
                            let _ = server
                                .send_update(
                                    sid.as_str(),
                                    json!({
                                        "sessionUpdate": "agent_message_chunk",
                                        "content": { "type": "text", "text": text },
                                    }),
                                )
                                .await;
                        }
                    }
                    ItemKind::Reasoning { text, .. } => {
                        if !streamed_items.contains(&item.id) && !text.is_empty() {
                            let _ = server
                                .send_update(
                                    sid.as_str(),
                                    json!({
                                        "sessionUpdate": "agent_thought_chunk",
                                        "content": { "type": "text", "text": text },
                                    }),
                                )
                                .await;
                        }
                    }
                    ItemKind::ToolCall {
                        call_id,
                        output,
                        is_error,
                        presentation,
                        ..
                    } => {
                        let status = if is_error
                            || matches!(item.status, ItemStatus::Failed | ItemStatus::Cancelled)
                        {
                            "failed"
                        } else {
                            "completed"
                        };
                        let mut upd = json!({
                            "sessionUpdate": "tool_call_update",
                            "toolCallId": call_id.as_str(),
                            "status": status,
                        });
                        let mut content_blocks = Vec::new();
                        if let Some(diff) = presentation
                            .as_ref()
                            .and_then(|p| p.diff.as_deref())
                            .filter(|d| !d.is_empty())
                        {
                            content_blocks.push(json!({
                                "type": "content",
                                "content": { "type": "text", "text": diff },
                            }));
                        }
                        if let Some(out) = output.as_deref().filter(|o| !o.is_empty()) {
                            content_blocks.push(json!({
                                "type": "content",
                                "content": { "type": "text", "text": out },
                            }));
                            upd["rawOutput"] = json!({
                                "content": out,
                                "is_error": is_error,
                            });
                        }
                        if !content_blocks.is_empty() {
                            upd["content"] = Value::Array(content_blocks);
                        }
                        let _ = server.send_update(sid.as_str(), upd).await;
                    }
                    _ => {}
                },
                EventPayload::PlanUpdated { todos } if for_this_turn => {
                    emit_plan_update(server, sid.as_str(), &todos).await;
                }
                EventPayload::ApprovalRequested { request } if for_this_turn => {
                    if !requested_approvals.insert(request.request_id.clone()) {
                        continue;
                    }
                    let srv = Arc::clone(server);
                    let sid_clone = sid.clone();
                    let turn_cancel = cancel.clone();
                    pending_approvals.push(tokio::spawn(async move {
                        let mut redacted_args = request.arguments.clone();
                        redact_value(&mut redacted_args);
                        let mut tool_call = json!({
                            "toolCallId": request.call_id.as_str(),
                            "title": redact_secrets(&request.summary),
                            "kind": infer_tool_kind(&request.tool),
                            "status": "pending",
                            "rawInput": redacted_args,
                        });
                        let locs = extract_tool_locations(&redacted_args);
                        if !locs.is_empty() {
                            tool_call["locations"] = json!(locs);
                        }
                        if let Some(preview) = request.preview.as_deref().filter(|p| !p.is_empty())
                        {
                            tool_call["content"] = json!([{
                                "type": "content",
                                "content": { "type": "text", "text": redact_secrets(preview) },
                            }]);
                        }
                        let options = [
                            PermissionOption {
                                option_id: "allow_once".to_string(),
                                name: "Allow once".to_string(),
                                kind: "allow_once".to_string(),
                            },
                            PermissionOption {
                                option_id: "allow_always".to_string(),
                                name: "Allow for this session".to_string(),
                                kind: "allow_always".to_string(),
                            },
                            PermissionOption {
                                option_id: "reject_once".to_string(),
                                name: "Reject".to_string(),
                                kind: "reject_once".to_string(),
                            },
                        ];
                        let choice = match srv
                            .request_permission(
                                sid_clone.as_str(),
                                tool_call,
                                &options,
                                &turn_cancel,
                            )
                            .await
                        {
                            Ok(PermissionOutcome::Selected { option_id }) => {
                                match option_id.as_str() {
                                    "allow_once" => ApprovalChoice::AllowOnce,
                                    "allow_always" => ApprovalChoice::AllowSession,
                                    _ => ApprovalChoice::Deny,
                                }
                            }
                            Ok(PermissionOutcome::Cancelled) | Err(_) => ApprovalChoice::Deny,
                        };
                        let _ = srv
                            .runtime()
                            .approve(&sid_clone, request.request_id, choice)
                            .await;
                    }));
                }
                EventPayload::QuestionRequested { request } if for_this_turn => {
                    let _ = server
                        .runtime()
                        .answer_question(
                            &sid,
                            request.request_id,
                            "Interactive questions are unavailable over ACP; proceed with best judgment."
                                .to_string(),
                        )
                        .await;
                }
                EventPayload::TurnCompleted(info) if for_this_turn => {
                    break map_turn_status(
                        info.status,
                        info.error.as_deref(),
                        cancel.is_cancelled(),
                    );
                }
                EventPayload::ResyncRequired { .. } => {
                    // Recover cleanly when EventHub lagged past the backlog so we never
                    // hang forever waiting on a dropped TurnCompleted or ApprovalRequested.
                    if let Ok(runs) = server.runtime().runs(&sid).await
                        && let Some(run) = runs.into_iter().find(|r| r.turn_id == turn_id)
                    {
                        match run.status {
                            RunStatus::Completed => break Ok("end_turn"),
                            RunStatus::Cancelled => break Ok("cancelled"),
                            RunStatus::Failed | RunStatus::Interrupted => {
                                break map_turn_status(
                                    TurnStatus::Failed,
                                    run.error.as_deref(),
                                    cancel.is_cancelled(),
                                );
                            }
                            RunStatus::Queued | RunStatus::Running | RunStatus::Waiting => {}
                        }
                    }
                    if let Ok(fresh) = server.runtime().snapshot(&sid).await {
                        for request in fresh.pending.approvals {
                            if !requested_approvals.insert(request.request_id.clone()) {
                                continue;
                            }
                            let srv = Arc::clone(server);
                            let sid_clone = sid.clone();
                            let turn_cancel = cancel.clone();
                            pending_approvals.push(tokio::spawn(async move {
                                let mut redacted_args = request.arguments.clone();
                                redact_value(&mut redacted_args);
                                let tool_call = json!({
                                    "toolCallId": request.call_id.as_str(),
                                    "title": redact_secrets(&request.summary),
                                    "kind": infer_tool_kind(&request.tool),
                                    "status": "pending",
                                    "rawInput": redacted_args,
                                });
                                let options = [
                                    PermissionOption {
                                        option_id: "allow_once".to_string(),
                                        name: "Allow once".to_string(),
                                        kind: "allow_once".to_string(),
                                    },
                                    PermissionOption {
                                        option_id: "allow_always".to_string(),
                                        name: "Allow for this session".to_string(),
                                        kind: "allow_always".to_string(),
                                    },
                                    PermissionOption {
                                        option_id: "reject_once".to_string(),
                                        name: "Reject".to_string(),
                                        kind: "reject_once".to_string(),
                                    },
                                ];
                                let choice = match srv
                                    .request_permission(
                                        sid_clone.as_str(),
                                        tool_call,
                                        &options,
                                        &turn_cancel,
                                    )
                                    .await
                                {
                                    Ok(PermissionOutcome::Selected { option_id }) => {
                                        match option_id.as_str() {
                                            "allow_once" => ApprovalChoice::AllowOnce,
                                            "allow_always" => ApprovalChoice::AllowSession,
                                            _ => ApprovalChoice::Deny,
                                        }
                                    }
                                    Ok(PermissionOutcome::Cancelled) | Err(_) => {
                                        ApprovalChoice::Deny
                                    }
                                };
                                let _ = srv
                                    .runtime()
                                    .approve(&sid_clone, request.request_id, choice)
                                    .await;
                            }));
                        }
                    }
                }
                _ => {}
            }
        };

        server.clear_session_cancel(sid.as_str());
        for handle in pending_approvals {
            handle.abort();
        }

        match stop_result {
            Ok(stop_reason) => {
                server
                    .reply_result(id, json!({ "stopReason": stop_reason }))
                    .await;
            }
            Err(e) => {
                server.reply_error(id, e).await;
            }
        }
    }

    async fn handle_ris_audit(&self, server: &Arc<AcpServer>, id: Option<Value>, params: &Value) {
        let limit = params
            .get("limit")
            .and_then(Value::as_u64)
            .map(|n| n as usize)
            .unwrap_or(100);
        let session_filter = first_non_empty(params, &["sessionId", "session_id"]);
        let entries = match server.runtime().read_audit_entries() {
            Ok(mut list) => {
                if !session_filter.is_empty() {
                    list.retain(|e| e.session_id == session_filter);
                }
                if limit > 0 && list.len() > limit {
                    list = list.split_off(list.len() - limit);
                }
                list
            }
            Err(_) => Vec::new(),
        };
        server
            .reply_result(id, json!({ "audit_events": entries }))
            .await;
    }

    async fn handle_ris_rewind(&self, server: &Arc<AcpServer>, id: Option<Value>, params: &Value) {
        let sid_raw = first_non_empty(params, &["sessionId", "session_id"]);
        let entry_raw = first_non_empty(params, &["entryId", "messageId", "entry_id"]);
        if sid_raw.is_empty() || entry_raw.is_empty() {
            server
                .reply_error(
                    id,
                    AcpError::invalid_params("sessionId and entryId are required"),
                )
                .await;
            return;
        }
        let sid = match SessionId::parse(sid_raw) {
            Ok(s) => s,
            Err(_) => {
                server
                    .reply_error(
                        id,
                        AcpError::resource_not_found(format!("session `{sid_raw}` not found")),
                    )
                    .await;
                return;
            }
        };
        let entry_id = EntryId::from(entry_raw);
        match server.runtime().rewind(&sid, entry_id).await {
            Ok(snap) => {
                server
                    .reply_result(id, json!({ "sessionId": snap.meta.id.as_str() }))
                    .await;
            }
            Err(e) => {
                server.reply_error(id, map_runtime_err(e)).await;
            }
        }
    }

    async fn handle_ris_doctor(&self, server: &Arc<AcpServer>, id: Option<Value>) {
        let diag = server.runtime().diagnostics().await;
        server
            .reply_result(id, serde_json::to_value(diag).unwrap_or_else(|_| json!({})))
            .await;
    }
}

async fn replay_snapshot_history(server: &Arc<AcpServer>, sid: &str, snap: &SessionSnapshot) {
    for item in &snap.items {
        match &item.kind {
            ItemKind::UserMessage { text, images } => {
                if !text.is_empty() {
                    let _ = server
                        .send_update(
                            sid,
                            json!({
                                "sessionUpdate": "user_message_chunk",
                                "content": { "type": "text", "text": text },
                            }),
                        )
                        .await;
                }
                for img in images {
                    let _ = server
                        .send_update(
                            sid,
                            json!({
                                "sessionUpdate": "user_message_chunk",
                                "content": {
                                    "type": "image",
                                    "mimeType": img.media_type,
                                    "data": img.data,
                                },
                            }),
                        )
                        .await;
                }
            }
            ItemKind::Reasoning { text, .. } => {
                if !text.is_empty() {
                    let _ = server
                        .send_update(
                            sid,
                            json!({
                                "sessionUpdate": "agent_thought_chunk",
                                "content": { "type": "text", "text": text },
                            }),
                        )
                        .await;
                }
            }
            ItemKind::AgentMessage { text } => {
                if !text.is_empty() {
                    let _ = server
                        .send_update(
                            sid,
                            json!({
                                "sessionUpdate": "agent_message_chunk",
                                "content": { "type": "text", "text": text },
                            }),
                        )
                        .await;
                }
            }
            ItemKind::ToolCall {
                call_id,
                name,
                arguments,
                output,
                is_error,
                presentation,
                ..
            } => {
                let title = presentation
                    .as_ref()
                    .map(|p| p.title.as_str())
                    .filter(|t| !t.is_empty())
                    .unwrap_or(name.as_str());
                let kind = presentation
                    .as_ref()
                    .map(|p| map_wire_tool_kind(p.kind))
                    .unwrap_or_else(|| infer_tool_kind(name));
                let mut redacted_args = arguments.clone();
                redact_value(&mut redacted_args);
                let locs = extract_tool_locations(&redacted_args);
                let mut start_upd = json!({
                    "sessionUpdate": "tool_call",
                    "toolCallId": call_id.as_str(),
                    "title": redact_secrets(title),
                    "kind": kind,
                    "status": "in_progress",
                    "rawInput": redacted_args,
                });
                if !locs.is_empty() {
                    start_upd["locations"] = json!(locs);
                }
                let _ = server.send_update(sid, start_upd).await;

                let status = if *is_error
                    || matches!(item.status, ItemStatus::Failed | ItemStatus::Cancelled)
                {
                    "failed"
                } else {
                    "completed"
                };
                let mut done_upd = json!({
                    "sessionUpdate": "tool_call_update",
                    "toolCallId": call_id.as_str(),
                    "status": status,
                });
                let mut content_blocks = Vec::new();
                if let Some(diff) = presentation
                    .as_ref()
                    .and_then(|p| p.diff.as_deref())
                    .filter(|d| !d.is_empty())
                {
                    content_blocks.push(json!({
                        "type": "content",
                        "content": { "type": "text", "text": diff },
                    }));
                }
                if let Some(out) = output.as_deref().filter(|o| !o.is_empty()) {
                    content_blocks.push(json!({
                        "type": "content",
                        "content": { "type": "text", "text": out },
                    }));
                    done_upd["rawOutput"] = json!({ "content": out, "is_error": is_error });
                }
                if !content_blocks.is_empty() {
                    done_upd["content"] = Value::Array(content_blocks);
                }
                let _ = server.send_update(sid, done_upd).await;
            }
            _ => {}
        }
    }
    if !snap.meta.todos.is_empty() {
        emit_plan_update(server, sid, &snap.meta.todos).await;
    }
}

async fn emit_plan_update(server: &Arc<AcpServer>, sid: &str, todos: &[TodoItem]) {
    let entries: Vec<PlanEntry> = todos
        .iter()
        .map(|t| PlanEntry {
            content: t.content.clone(),
            priority: "medium".to_string(),
            status: match t.status {
                TodoStatus::Pending => "pending",
                TodoStatus::InProgress => "in_progress",
                TodoStatus::Completed => "completed",
            }
            .to_string(),
        })
        .collect();
    let _ = server
        .send_update(
            sid,
            json!({
                "sessionUpdate": "plan",
                "entries": entries,
            }),
        )
        .await;
}

async fn try_handle_slash_command(
    server: &Arc<AcpServer>,
    sid: &SessionId,
    trimmed: &str,
) -> Option<Result<String, AcpError>> {
    match trimmed {
        "/plan" => {
            if let Err(e) = server.runtime().set_mode(sid, PermissionMode::Plan).await {
                return Some(Err(map_runtime_err(e)));
            }
            let _ = server
                .send_update(
                    sid.as_str(),
                    json!({
                        "sessionUpdate": "current_mode_update",
                        "currentModeId": "plan",
                    }),
                )
                .await;
            Some(Ok("Switched session mode to plan (read-only).".to_string()))
        }
        "/compact" => match server.runtime().compact(sid).await {
            Ok(()) => Some(Ok("Compaction completed.".to_string())),
            Err(e) => Some(Err(map_runtime_err(e))),
        },
        "/changes" => match server.runtime().session_changes(sid).await {
            Ok(changes) if changes.is_empty() => Some(Ok(
                "No workspace file changes recorded in this session.".to_string(),
            )),
            Ok(changes) => {
                let lines: Vec<String> = changes
                    .iter()
                    .map(|c| format!("- {} (+{} -{})", c.path, c.added, c.removed))
                    .collect();
                Some(Ok(format!("Session file changes:\n{}", lines.join("\n"))))
            }
            Err(e) => Some(Err(map_runtime_err(e))),
        },
        _ => None,
    }
}

async fn emit_available_commands(server: &Arc<AcpServer>, sid: &str) {
    let mut cmds = vec![
        AvailableCommand {
            name: "plan".to_string(),
            description: "Switch to read-only planning and review mode".to_string(),
            input: None,
        },
        AvailableCommand {
            name: "compact".to_string(),
            description: "Compact conversation history to free context window".to_string(),
            input: None,
        },
        AvailableCommand {
            name: "changes".to_string(),
            description: "Review file changes made in this session".to_string(),
            input: None,
        },
    ];
    let registry = server.runtime().discover_skills();
    for sk in registry.skills() {
        if sk.name.is_empty() || sk.disable_model_invocation {
            continue;
        }
        cmds.push(AvailableCommand {
            name: sk.name.clone(),
            description: if sk.description.is_empty() {
                format!("Run skill {}", sk.name)
            } else {
                sk.description.clone()
            },
            input: None,
        });
    }
    let _ = server
        .send_update(
            sid,
            json!({
                "sessionUpdate": "available_commands_update",
                "availableCommands": cmds,
            }),
        )
        .await;
}

fn session_mode_state(current: PermissionMode) -> SessionModeState {
    let modes = vec![
        SessionMode {
            id: "auto".to_string(),
            name: "Auto".to_string(),
            description: Some(
                "Allow workspace reads/writes and ordinary shell commands; prompt on destructive or tainted actions."
                    .to_string(),
            ),
        },
        SessionMode {
            id: "plan".to_string(),
            name: "Plan".to_string(),
            description: Some("Read-only planning and review mode.".to_string()),
        },
        SessionMode {
            id: "accept-edits".to_string(),
            name: "Accept Edits".to_string(),
            description: Some(
                "Auto-approve workspace file edits; prompt on shell and network actions."
                    .to_string(),
            ),
        },
        SessionMode {
            id: "yolo".to_string(),
            name: "Yolo".to_string(),
            description: Some("Bypass approvals while retaining hard security blocks.".to_string()),
        },
    ];
    SessionModeState {
        current_mode_id: current.as_str().to_string(),
        available_modes: modes,
    }
}

fn session_config_options(server: &AcpServer, meta: &SessionMeta) -> Vec<SessionConfigOption> {
    let mode_state = session_mode_state(meta.mode);
    let mode_opts: Vec<SessionConfigSelectOption> = mode_state
        .available_modes
        .into_iter()
        .map(|m| SessionConfigSelectOption {
            value: m.id,
            name: m.name,
            description: m.description,
        })
        .collect();
    let mut opts = vec![SessionConfigOption {
        id: "mode".to_string(),
        name: "Mode".to_string(),
        description: Some("Permission and execution mode".to_string()),
        category: Some("mode".to_string()),
        kind: "select".to_string(),
        current_value: mode_state.current_mode_id,
        options: mode_opts,
    }];

    let current_model = format!("{}/{}", meta.provider, meta.model);
    let mut seen = HashSet::new();
    let mut model_opts = Vec::new();
    for prov in server.runtime().model_catalog() {
        for m in prov.models {
            let val = format!("{}/{}", prov.id, m.id);
            if seen.insert(val.clone()) {
                model_opts.push(SessionConfigSelectOption {
                    value: val.clone(),
                    name: m.display_name.unwrap_or(val),
                    description: Some(prov.id.clone()),
                });
            }
        }
    }
    if seen.insert(current_model.clone()) {
        model_opts.insert(
            0,
            SessionConfigSelectOption {
                value: current_model.clone(),
                name: current_model.clone(),
                description: None,
            },
        );
    }
    if !model_opts.is_empty() {
        opts.push(SessionConfigOption {
            id: "model".to_string(),
            name: "Model".to_string(),
            description: Some("Active LLM model".to_string()),
            category: Some("model".to_string()),
            kind: "select".to_string(),
            current_value: current_model,
            options: model_opts,
        });
    }

    let current_effort = meta.effort.clone().unwrap_or_else(|| "default".to_string());
    let mut levels = vec![
        "default".to_string(),
        "off".to_string(),
        "low".to_string(),
        "medium".to_string(),
        "high".to_string(),
        "max".to_string(),
    ];
    if !levels.contains(&current_effort) {
        levels.push(current_effort.clone());
    }
    let effort_opts = levels
        .into_iter()
        .map(|lvl| SessionConfigSelectOption {
            name: capitalize(&lvl),
            value: lvl,
            description: None,
        })
        .collect();
    opts.push(SessionConfigOption {
        id: "thought_level".to_string(),
        name: "Thought Level".to_string(),
        description: Some("Reasoning effort level".to_string()),
        category: Some("thought_level".to_string()),
        kind: "select".to_string(),
        current_value: current_effort,
        options: effort_opts,
    });

    opts
}

pub(crate) fn parse_acp_prompt(raw: Option<&Value>) -> Result<(String, Vec<InputImage>), AcpError> {
    match raw {
        None | Some(Value::Null) => Ok((String::new(), Vec::new())),
        Some(Value::String(s)) => Ok((s.clone(), Vec::new())),
        Some(Value::Array(blocks)) => {
            let mut texts = Vec::new();
            let mut images = Vec::new();
            let mut total_bytes = 0usize;
            for (idx, item) in blocks.iter().enumerate() {
                let Some(obj) = item.as_object() else {
                    return Err(AcpError::invalid_params(format!(
                        "prompt block {} must be an object",
                        idx + 1
                    )));
                };
                let block_type = obj.get("type").and_then(Value::as_str).unwrap_or("");
                match block_type {
                    "" | "text" => {
                        if let Some(t) = obj.get("text").and_then(Value::as_str)
                            && !t.is_empty()
                        {
                            texts.push(t.to_string());
                        }
                    }
                    "image" => {
                        let mime = obj
                            .get("mimeType")
                            .or_else(|| obj.get("mime_type"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        let data = obj.get("data").and_then(Value::as_str).unwrap_or("").trim();
                        let (img, bytes) =
                            decode_image_data(mime, data, images.len(), total_bytes)?;
                        total_bytes += bytes;
                        images.push(img);
                    }
                    "resource" => {
                        let Some(res) = obj.get("resource").and_then(Value::as_object) else {
                            return Err(AcpError::invalid_params(format!(
                                "prompt block {} resource must be an object",
                                idx + 1
                            )));
                        };
                        let uri = res.get("uri").and_then(Value::as_str).unwrap_or("");
                        if let Some(text) = res
                            .get("text")
                            .and_then(Value::as_str)
                            .filter(|t| !t.is_empty())
                        {
                            if uri.is_empty() {
                                texts.push(text.to_string());
                            } else {
                                texts.push(format!("<context uri={uri:?}>\n{text}\n</context>"));
                            }
                        } else if let Some(blob) = res
                            .get("blob")
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|b| !b.is_empty())
                        {
                            let mime = res
                                .get("mimeType")
                                .or_else(|| res.get("mime_type"))
                                .and_then(Value::as_str)
                                .unwrap_or("");
                            if !mime.starts_with("image/") {
                                return Err(AcpError::invalid_params(format!(
                                    "unsupported embedded resource blob mimeType `{mime}`"
                                )));
                            }
                            let (img, bytes) =
                                decode_image_data(mime, blob, images.len(), total_bytes)?;
                            total_bytes += bytes;
                            images.push(img);
                        } else {
                            return Err(AcpError::invalid_params(format!(
                                "prompt block {} resource requires text or blob",
                                idx + 1
                            )));
                        }
                    }
                    "resource_link" => {
                        let uri = obj.get("uri").and_then(Value::as_str).unwrap_or("");
                        if uri.is_empty() {
                            return Err(AcpError::invalid_params(format!(
                                "prompt block {} resource_link requires uri",
                                idx + 1
                            )));
                        }
                        let name = obj
                            .get("title")
                            .or_else(|| obj.get("name"))
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .unwrap_or(uri);
                        let desc = obj.get("description").and_then(Value::as_str).unwrap_or("");
                        if desc.is_empty() {
                            texts.push(format!("[Resource: {name} ({uri})]"));
                        } else {
                            texts.push(format!("[Resource: {name} ({uri}) — {desc}]"));
                        }
                    }
                    "audio" => {
                        return Err(AcpError::invalid_params(
                            "audio content blocks are not supported",
                        ));
                    }
                    other => {
                        return Err(AcpError::invalid_params(format!(
                            "unsupported ACP prompt content block type `{other}`"
                        )));
                    }
                }
            }
            Ok((texts.join("\n"), images))
        }
        _ => Err(AcpError::invalid_params("invalid ACP prompt")),
    }
}

fn decode_image_data(
    mime: &str,
    data: &str,
    current_count: usize,
    total_bytes: usize,
) -> Result<(InputImage, usize), AcpError> {
    if current_count >= MAX_ACP_PROMPT_IMAGES {
        return Err(AcpError::invalid_params(format!(
            "at most {MAX_ACP_PROMPT_IMAGES} images are supported"
        )));
    }
    if !mime.starts_with("image/") || mime.len() == "image/".len() {
        return Err(AcpError::invalid_params(
            "image block requires an image/* mimeType",
        ));
    }
    if data.is_empty() {
        return Err(AcpError::invalid_params("image block requires base64 data"));
    }
    let decoded = base64::engine::general_purpose::STANDARD
        .decode(data)
        .map_err(|_| AcpError::invalid_params("image block has invalid base64 data"))?;
    if total_bytes + decoded.len() > MAX_ACP_PROMPT_IMAGE_BYTES {
        return Err(AcpError::invalid_params(format!(
            "image attachments exceed {} MiB",
            MAX_ACP_PROMPT_IMAGE_BYTES >> 20
        )));
    }
    let normalized = base64::engine::general_purpose::STANDARD.encode(&decoded);
    Ok((
        InputImage {
            media_type: mime.to_string(),
            data: normalized,
        },
        decoded.len(),
    ))
}

fn validate_optional_cwd(raw: &str) -> Result<Option<String>, AcpError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(AcpError::invalid_params("cwd must be an absolute path"));
    }
    Ok(Some(trimmed.to_string()))
}

fn canonical_cwd(raw: &str) -> PathBuf {
    let p = Path::new(raw);
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

fn parse_mcp_servers(raw: Option<&Value>) -> Result<Option<Vec<McpServerConfig>>, AcpError> {
    let Some(val) = raw else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let Some(arr) = val.as_array() else {
        return Err(AcpError::invalid_params("mcpServers must be an array"));
    };
    let mut out = Vec::with_capacity(arr.len());
    for (idx, item) in arr.iter().enumerate() {
        let Some(obj) = item.as_object() else {
            return Err(AcpError::invalid_params(format!(
                "mcpServers[{idx}] must be an object"
            )));
        };
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        if name.is_empty() {
            return Err(AcpError::invalid_params(format!(
                "mcpServers[{idx}].name is required"
            )));
        }
        let kind = obj
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let command = obj
            .get("command")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let url = obj
            .get("url")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        match kind.as_deref() {
            None | Some("stdio") => {
                if command.is_none() {
                    return Err(AcpError::invalid_params(format!(
                        "mcpServers[{idx}].command is required for stdio server"
                    )));
                }
            }
            Some("http") | Some("sse") => {
                return Err(AcpError::invalid_params(format!(
                    "mcpServers[{idx}] type `{}` is not advertised as supported (mcpCapabilities.http/sse = false)",
                    kind.as_deref().unwrap_or("")
                )));
            }
            Some(other) => {
                return Err(AcpError::invalid_params(format!(
                    "mcpServers[{idx}] has unsupported type `{other}`"
                )));
            }
        }
        out.push(McpServerConfig {
            kind,
            name,
            command,
            url,
        });
    }
    Ok(Some(out))
}

fn map_wire_tool_kind(kind: ToolKind) -> &'static str {
    match kind {
        ToolKind::Read => "read",
        ToolKind::Edit => "edit",
        ToolKind::Exec => "execute",
        ToolKind::Search => "search",
        ToolKind::Fetch => "fetch",
        ToolKind::Plan => "think",
        ToolKind::Task | ToolKind::Skill | ToolKind::Mcp | ToolKind::Other => "other",
    }
}

fn infer_tool_kind(name: &str) -> &'static str {
    match name.to_ascii_lowercase().as_str() {
        "read" | "read_file" | "list_dir" | "list_files" => "read",
        "write" | "write_file" | "edit" | "edit_file" | "apply_patch" => "edit",
        "delete_file" | "remove_file" => "delete",
        "move_file" | "rename_file" => "move",
        "grep" | "glob" | "search" | "web_search" => "search",
        "bash" | "shell" | "run_command" | "exec" => "execute",
        "web_fetch" | "fetch" => "fetch",
        "todo_write" | "update_plan" => "think",
        _ => "other",
    }
}

fn extract_tool_locations(args: &Value) -> Vec<ToolCallLocation> {
    let Some(obj) = args.as_object() else {
        return Vec::new();
    };
    let path = ["path", "file_path", "target_path", "file"]
        .into_iter()
        .find_map(|k| obj.get(k).and_then(Value::as_str))
        .filter(|s| !s.is_empty());
    let Some(path) = path else {
        return Vec::new();
    };
    let line = ["line", "start_line", "offset"]
        .into_iter()
        .find_map(|k| obj.get(k).and_then(Value::as_u64))
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0);
    vec![ToolCallLocation {
        path: path.to_string(),
        line,
    }]
}

fn map_turn_status(
    status: TurnStatus,
    err: Option<&str>,
    cancelled: bool,
) -> Result<&'static str, AcpError> {
    if cancelled {
        return Ok("cancelled");
    }
    match status {
        TurnStatus::Completed => Ok("end_turn"),
        TurnStatus::Cancelled => Ok("cancelled"),
        TurnStatus::MaxSteps | TurnStatus::BudgetExceeded => Ok("max_turn_requests"),
        TurnStatus::Failed | TurnStatus::Interrupted => {
            let msg = err.unwrap_or("turn failed");
            let lower = msg.to_ascii_lowercase();
            if lower.contains("refusal") || lower.contains("content_filter") {
                Ok("refusal")
            } else if lower.contains("max_tokens") || lower.contains("context length") {
                Ok("max_tokens")
            } else {
                Err(AcpError::internal(msg))
            }
        }
    }
}

fn map_runtime_err(err: ris_core::RuntimeError) -> AcpError {
    match &err {
        ris_core::RuntimeError::NotFound(_) => AcpError::resource_not_found(err.to_string()),
        ris_core::RuntimeError::InvalidInput(_) => AcpError::invalid_params(err.to_string()),
        ris_core::RuntimeError::Config(_) => AcpError::invalid_params(err.to_string()),
        _ => AcpError::internal(err.to_string()),
    }
}

fn redact_value(value: &mut Value) {
    match value {
        Value::String(s) => *s = redact_secrets(s),
        Value::Array(items) => {
            for it in items {
                redact_value(it);
            }
        }
        Value::Object(map) => {
            for v in map.values_mut() {
                redact_value(v);
            }
        }
        _ => {}
    }
}

fn str_field<'a>(params: &'a Value, key: &str) -> &'a str {
    params.get(key).and_then(Value::as_str).unwrap_or("")
}

fn first_non_empty<'a>(params: &'a Value, keys: &[&str]) -> &'a str {
    for k in keys {
        let v = str_field(params, k);
        if !v.is_empty() {
            return v;
        }
    }
    ""
}

fn capitalize(s: &str) -> String {
    let mut chars = s.chars();
    match chars.next() {
        None => String::new(),
        Some(c) => c.to_uppercase().collect::<String>() + chars.as_str(),
    }
}
