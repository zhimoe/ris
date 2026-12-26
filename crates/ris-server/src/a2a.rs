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
const NOT_CANCELABLE: Failure = (-32002, "Task cannot be canceled");
const PUSH_UNSUPPORTED: Failure = (-32003, "Push notifications are not supported");
const CONTEXT_BUSY: Failure = (-32004, "Context is busy");
const INTERNAL: Failure = (-32603, "Runtime operation failed");
const A2A_WAIT_TIMEOUT: Duration = Duration::from_secs(300);
const A2A_CANCEL_WAIT_TIMEOUT: Duration = Duration::from_secs(3);

fn map_submit_err(e: RuntimeError) -> Failure {
    match e {
        RuntimeError::Conflict(_) | RuntimeError::InvalidInput(_) => INVALID,
        RuntimeError::Busy(_) => CONTEXT_BUSY,
        RuntimeError::NotFound(_) => MISSING,
        _ => INTERNAL,
    }
}

async fn wait_for_task_settlement(
    rt: &AgentRuntime,
    sid: &SessionId,
    turn: &TurnId,
    mut sub: ris_core::shared::EventSubscription,
    timeout: Duration,
) -> Result<Value, Failure> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let task = task_state(rt, sid, turn).await?;
        if !matches!(
            task["status"]["state"].as_str(),
            Some("TASK_STATE_SUBMITTED" | "TASK_STATE_WORKING")
        ) {
            return Ok(task);
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return Ok(task);
        }
        let next = if let Some(ev) = sub.next_replay() {
            Some(ev)
        } else {
            match tokio::time::timeout(deadline - now, sub.recv()).await {
                Ok(ev) => ev,
                Err(_) => return task_state(rt, sid, turn).await,
            }
        };
        match next {
            None => return task_state(rt, sid, turn).await,
            Some(ev) => match ev.payload {
                EventPayload::TurnCompleted(_)
                | EventPayload::ApprovalRequested { .. }
                | EventPayload::QuestionRequested { .. }
                | EventPayload::ResyncRequired { .. } => {}
                _ => continue,
            },
        }
    }
}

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
            if !p["configuration"]["taskPushNotificationConfig"].is_null() {
                return Err(PUSH_UNSUPPORTED);
            }
            if m["role"] != "ROLE_USER" || !m["taskId"].is_null() {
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
            let (sid, created_session) = if m["contextId"].is_null() {
                let id = rt
                    .create_session(CreateSessionRequest::default())
                    .await
                    .map_err(|_| INTERNAL)?
                    .meta
                    .id;
                (id, true)
            } else {
                let sid = SessionId::parse(m["contextId"].as_str().ok_or(INVALID)?)
                    .map_err(|_| INVALID)?;
                if !rt.runs(&sid).await.map_err(|_| MISSING)?.iter().any(is_a2a) {
                    return Err(MISSING);
                }
                (sid, false)
            };
            let sub = if p["configuration"]["returnImmediately"] == true {
                None
            } else {
                Some(rt.subscribe(&sid, None).await.map_err(|_| INTERNAL)?)
            };
            let result = match rt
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
            {
                Ok(r) => r,
                Err(e) => {
                    if created_session {
                        let _ = rt.delete_session(&sid).await;
                    }
                    return Err(map_submit_err(e));
                }
            };
            let Some(turn) = result.turn_id().cloned() else {
                if created_session {
                    let _ = rt.delete_session(&sid).await;
                }
                return Err(CONTEXT_BUSY);
            };
            let task = match sub {
                None => task_state(rt, &sid, &turn).await?,
                Some(s) => wait_for_task_settlement(rt, &sid, &turn, s, A2A_WAIT_TIMEOUT).await?,
            };
            Ok(json!({"task": task}))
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
            if matches!(
                task["status"]["state"].as_str(),
                Some("TASK_STATE_COMPLETED" | "TASK_STATE_CANCELED" | "TASK_STATE_FAILED")
            ) {
                return Err(NOT_CANCELABLE);
            }
            let sub = rt.subscribe(&sid, None).await.map_err(|_| INTERNAL)?;
            let cancelled_now = rt
                .load_session(&sid)
                .await
                .map_err(|_| MISSING)?
                .cancel_turn(turn.clone())
                .await
                .map_err(|_| INTERNAL)?;
            let settled =
                wait_for_task_settlement(rt, &sid, &turn, sub, A2A_CANCEL_WAIT_TIMEOUT).await?;
            if !cancelled_now && settled["status"]["state"].as_str() != Some("TASK_STATE_CANCELED")
            {
                return Err(NOT_CANCELABLE);
            }
            Ok(settled)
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
    let mut status_obj = json!({"state": state});
    if matches!(run.status, RunStatus::Failed | RunStatus::Interrupted)
        && let Some(err) = run.error.as_deref().filter(|s| !s.trim().is_empty())
    {
        status_obj["message"] = json!({"role": "ROLE_AGENT", "parts": [{"text": err}]});
    }
    let mut task = json!({"id":format!("{sid}:{turn}"),"contextId":sid,"status":status_obj});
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
