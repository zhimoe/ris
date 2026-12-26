//! Opt-in A2A 1.0 JSON-RPC binding. One task per turn, one context per session.
use super::*;
use serde_json::Value;

pub(super) fn routes(base: Option<&str>, auth: bool) -> Router<Arc<ServerState>> {
    let Some(base) = base.map(str::trim).filter(|s| !s.is_empty()) else {
        return Router::new();
    };
    let mut card = json!({"name":"Ris","description":"Workspace coding agent","version":env!("CARGO_PKG_VERSION"),
        "supportedInterfaces":[{"url":format!("{}/v1/a2a",base.trim_end_matches('/')),"protocolBinding":"JSONRPC","protocolVersion":"1.0"}],
        "capabilities":{"streaming":false,"pushNotifications":false},
        "defaultInputModes":["text/plain"],"defaultOutputModes":["text/plain"],
        "skills":[{"id":"coding","name":"Coding","description":"Inspect and change a workspace under Ris permissions","tags":["code"]}]});
    if auth {
        card["securitySchemes"] = json!({"bearer":{"httpAuthSecurityScheme":{"scheme":"bearer"}}});
        card["securityRequirements"] = json!([{"schemes":{"bearer":{"list":[]}}}]);
    }
    Router::new()
        .route(
            "/.well-known/agent-card.json",
            get(move || async move { Json(card) }),
        )
        .route("/v1/a2a", post(rpc))
}

type Failure = (i32, &'static str);
const INVALID: Failure = (
    -32602,
    "Invalid parameters: text-only A2A messages supported",
);
const MISSING: Failure = (-32001, "Task not found");
const INTERNAL: Failure = (-32603, "Runtime operation failed");
async fn rpc(State(state): State<Arc<ServerState>>, Json(req): Json<Value>) -> Json<Value> {
    let id = &req["id"];
    let result = if req["jsonrpc"] != "2.0"
        || !(id.is_string() || id.is_number())
        || !req["method"].is_string()
    {
        Err((-32600, "Invalid Request"))
    } else {
        dispatch(
            &state.runtime,
            req["method"].as_str().unwrap_or_default(),
            &req["params"],
        )
        .await
    };
    Json(match result {
        Ok(result) => json!({"jsonrpc":"2.0","id":id,"result":result}),
        Err((code, message)) => {
            json!({"jsonrpc":"2.0","id":id,"error":{"code":code,"message":message}})
        }
    })
}
async fn dispatch(rt: &AgentRuntime, method: &str, p: &Value) -> Result<Value, Failure> {
    match method {
        "SendMessage" => {
            let m = &p["message"];
            let mid = m["messageId"]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 128)
                .ok_or(INVALID)?;
            if m["role"] != "ROLE_USER"
                || !m["taskId"].is_null()
                || !p["configuration"]["taskPushNotificationConfig"].is_null()
            {
                return Err(INVALID);
            }
            let text = m["parts"]
                .as_array()
                .ok_or(INVALID)?
                .iter()
                .map(|p| p["text"].as_str().ok_or(INVALID))
                .collect::<Result<Vec<_>, _>>()?
                .join("\n");
            if text.trim().is_empty() {
                return Err(INVALID);
            }
            let sid = if m["contextId"].is_null() {
                rt.create_session(CreateSessionRequest::default())
                    .await
                    .map_err(|_| INTERNAL)?
                    .meta
                    .id
            } else {
                let sid = SessionId::parse(m["contextId"].as_str().ok_or(INVALID)?)
                    .map_err(|_| INVALID)?;
                if !rt.runs(&sid).await.map_err(|_| MISSING)?.iter().any(is_a2a) {
                    return Err(MISSING);
                }
                sid
            };
            let result = rt
                .submit(
                    &sid,
                    SubmitRequest {
                        text,
                        mode: SubmitMode::StartOrReject,
                        idempotency_key: Some(format!("a2a:{mid}")),
                        client_id: None,
                        images: vec![],
                        output_schema: None,
                    },
                )
                .await
                .map_err(|_| INTERNAL)?;
            let turn = result.turn_id().ok_or((-32003, "Context is busy"))?;
            loop {
                let task = task_state(rt, &sid, turn).await?;
                if p["configuration"]["returnImmediately"] == true
                    || !matches!(
                        task["status"]["state"].as_str(),
                        Some("TASK_STATE_SUBMITTED" | "TASK_STATE_WORKING")
                    )
                {
                    return Ok(json!({"task":task}));
                }
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
        }
        "GetTask" | "CancelTask" => {
            let (sid, tid) = p["id"]
                .as_str()
                .and_then(|s| s.split_once(':'))
                .ok_or(INVALID)?;
            let sid = SessionId::parse(sid).map_err(|_| INVALID)?;
            let turn = TurnId::from(tid);
            let task = task_state(rt, &sid, &turn).await?;
            if method == "GetTask" {
                return Ok(task);
            }
            if !rt
                .load_session(&sid)
                .await
                .map_err(|_| MISSING)?
                .cancel_turn(turn.clone())
                .await
                .map_err(|_| INTERNAL)?
            {
                return Err((-32002, "Task cannot be canceled"));
            }
            task_state(rt, &sid, &turn).await
        }
        _ => Err((-32601, "Method not found")),
    }
}
fn is_a2a(r: &RunRecord) -> bool {
    r.idempotency_key
        .as_deref()
        .is_some_and(|s| s.starts_with("a2a:"))
}
async fn task_state(rt: &AgentRuntime, sid: &SessionId, turn: &TurnId) -> Result<Value, Failure> {
    let run = rt
        .runs(sid)
        .await
        .map_err(|_| MISSING)?
        .into_iter()
        .find(|r| &r.turn_id == turn && is_a2a(r))
        .ok_or(MISSING)?;
    let snap = rt.snapshot(sid).await.map_err(|_| INTERNAL)?;
    let state = match run.status {
        RunStatus::Queued => "TASK_STATE_SUBMITTED",
        RunStatus::Running
            if snap.pending.approvals.is_empty() && snap.pending.questions.is_empty() =>
        {
            "TASK_STATE_WORKING"
        }
        RunStatus::Waiting | RunStatus::Running => "TASK_STATE_INPUT_REQUIRED",
        RunStatus::Completed => "TASK_STATE_COMPLETED",
        RunStatus::Cancelled => "TASK_STATE_CANCELED",
        RunStatus::Failed | RunStatus::Interrupted => "TASK_STATE_FAILED",
    };
    let mut task = json!({"id":format!("{sid}:{turn}"),"contextId":sid,"status":{"state":state}});
    if run.status == RunStatus::Completed
        && let Some(text) = snap.items.iter().rev().find_map(|item| match &item.kind {
            ItemKind::AgentMessage { text } if item.turn_id.as_ref() == Some(turn) => Some(text),
            _ => None,
        })
    {
        task["artifacts"] = json!([{"artifactId":turn,"parts":[{"text":text}]}]);
    }
    Ok(task)
}
