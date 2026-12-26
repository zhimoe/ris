//! Agent Client Protocol (ACP v1) stdio JSON-RPC 2.0 server for Ris,
//! with a versioned dispatch seam reserving ACP v2 (`v2.rs`) for future work.

mod client;
mod protocol;
mod v1;
mod v2;

#[cfg(test)]
mod tests;

use protocol::{
    AcpError, ClientCapabilities, ClientInfo, ERR_INVALID_REQUEST, ERR_PARSE, McpServerConfig,
    ProtocolVersion, RpcError, RpcFrame,
};
use ris_core::AgentRuntime;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, oneshot};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

type BoxWriter = Box<dyn AsyncWrite + Unpin + Send>;

#[derive(Default)]
struct ServerState {
    protocol_version: Option<ProtocolVersion>,
    client_info: ClientInfo,
    client_caps: ClientCapabilities,
    session_cwd: HashMap<String, String>,
    session_mcp: HashMap<String, Vec<McpServerConfig>>,
    session_cancels: HashMap<String, CancellationToken>,
}

pub(crate) struct AcpServer {
    runtime: Arc<AgentRuntime>,
    writer: AsyncMutex<BoxWriter>,
    pending: StdMutex<HashMap<String, oneshot::Sender<RpcFrame>>>,
    next_id: AtomicI64,
    state: StdMutex<ServerState>,
    conn_cancel: CancellationToken,
    v1: v1::V1Handler,
    pub(crate) v2: v2::V2Handler,
}

impl AcpServer {
    pub(crate) fn new<W>(runtime: Arc<AgentRuntime>, writer: W) -> Arc<Self>
    where
        W: AsyncWrite + Unpin + Send + 'static,
    {
        Arc::new(Self {
            runtime,
            writer: AsyncMutex::new(Box::new(writer)),
            pending: StdMutex::new(HashMap::new()),
            next_id: AtomicI64::new(0),
            state: StdMutex::new(ServerState::default()),
            conn_cancel: CancellationToken::new(),
            v1: v1::V1Handler,
            v2: v2::V2Handler,
        })
    }

    pub(crate) fn runtime(&self) -> &Arc<AgentRuntime> {
        &self.runtime
    }

    pub(crate) fn conn_cancel(&self) -> &CancellationToken {
        &self.conn_cancel
    }

    pub(crate) fn protocol_version(&self) -> ProtocolVersion {
        self.state
            .lock()
            .unwrap()
            .protocol_version
            .unwrap_or(ProtocolVersion::V1)
    }

    pub(crate) fn client_capabilities(&self) -> ClientCapabilities {
        self.state.lock().unwrap().client_caps.clone()
    }

    pub(crate) fn record_initialize(
        &self,
        version: ProtocolVersion,
        info: ClientInfo,
        caps: ClientCapabilities,
    ) {
        let mut st = self.state.lock().unwrap();
        st.protocol_version = Some(version);
        st.client_info = info;
        st.client_caps = caps;
    }

    pub(crate) fn set_session_meta(
        &self,
        sid: &str,
        cwd: Option<String>,
        mcp: Option<Vec<McpServerConfig>>,
    ) {
        let mut st = self.state.lock().unwrap();
        if let Some(c) = cwd {
            st.session_cwd.insert(sid.to_string(), c);
        }
        if let Some(m) = mcp {
            st.session_mcp.insert(sid.to_string(), m);
        }
    }

    pub(crate) fn session_cwd(&self, sid: &str) -> Option<String> {
        self.state.lock().unwrap().session_cwd.get(sid).cloned()
    }

    pub(crate) fn register_session_cancel(&self, sid: &str) -> CancellationToken {
        let token = self.conn_cancel.child_token();
        self.state
            .lock()
            .unwrap()
            .session_cancels
            .insert(sid.to_string(), token.clone());
        token
    }

    pub(crate) fn clear_session_cancel(&self, sid: &str) {
        self.state.lock().unwrap().session_cancels.remove(sid);
    }

    pub(crate) fn cancel_session(&self, sid: &str) {
        let token = self.state.lock().unwrap().session_cancels.get(sid).cloned();
        if let Some(t) = token {
            t.cancel();
        }
    }

    pub(crate) async fn send_frame(&self, frame: &RpcFrame) -> std::io::Result<()> {
        let mut line = serde_json::to_string(frame)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        line.push('\n');
        let mut w = self.writer.lock().await;
        w.write_all(line.as_bytes()).await?;
        w.flush().await
    }

    pub(crate) async fn send_update(&self, session_id: &str, update: Value) -> std::io::Result<()> {
        let frame = RpcFrame::notification(
            "session/update",
            json!({
                "sessionId": session_id,
                "update": update,
            }),
        );
        self.send_frame(&frame).await
    }

    pub(crate) async fn reply_result(&self, id: Option<Value>, result: Value) {
        if let Some(id) = id {
            let _ = self.send_frame(&RpcFrame::response(id, result)).await;
        }
    }

    pub(crate) async fn reply_error(&self, id: Option<Value>, err: AcpError) {
        if id.is_some() {
            let _ = self
                .send_frame(&RpcFrame::error(id, err.into_rpc_error()))
                .await;
        }
    }

    pub(crate) async fn call_client(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<RpcFrame, AcpError> {
        struct PendingGuard<'a> {
            pending: &'a std::sync::Mutex<HashMap<String, oneshot::Sender<RpcFrame>>>,
            key: String,
        }
        impl Drop for PendingGuard<'_> {
            fn drop(&mut self) {
                self.pending.lock().unwrap().remove(&self.key);
            }
        }

        let id_str = format!("acp-{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id_str.clone(), tx);
        let _guard = PendingGuard {
            pending: &self.pending,
            key: id_str.clone(),
        };

        if let Err(e) = self
            .send_frame(&RpcFrame::request(
                Value::String(id_str.clone()),
                method,
                params,
            ))
            .await
        {
            return Err(AcpError::internal(format!(
                "failed to write ACP frame: {e}"
            )));
        }

        tokio::select! {
            resp = rx => resp.map_err(|_| AcpError::internal("ACP client response channel closed")),
            _ = cancel.cancelled() => Err(AcpError::internal("ACP request cancelled")),
            _ = self.conn_cancel.cancelled() => Err(AcpError::internal("ACP connection closed")),
        }
    }

    pub(crate) async fn dispatch(self: &Arc<Self>, req: RpcFrame) {
        if req.method.as_deref() == Some("initialize") {
            self.v1.handle(self, req).await;
            return;
        }
        match self.protocol_version() {
            ProtocolVersion::V1 => self.v1.handle(self, req).await,
            ProtocolVersion::V2 => self.v2.handle(self, req).await,
        }
    }

    pub(crate) async fn serve<R>(self: &Arc<Self>, reader: R) -> std::io::Result<()>
    where
        R: AsyncBufRead + Unpin,
    {
        let mut lines = reader.lines();
        let mut tasks = JoinSet::new();

        while let Some(line) = lines.next_line().await? {
            // Reap finished background prompt tasks so long editor sessions never leak JoinSet entries.
            while tasks.try_join_next().is_some() {}

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let frame: RpcFrame = match serde_json::from_str(trimmed) {
                Ok(f) => f,
                Err(_) => {
                    let _ = self
                        .send_frame(&RpcFrame::error(
                            None,
                            RpcError {
                                code: ERR_PARSE,
                                message: "parse error".to_string(),
                                data: None,
                            },
                        ))
                        .await;
                    continue;
                }
            };

            if frame.method.is_none() {
                if let Some(id) = &frame.id
                    && (frame.result.is_some() || frame.error.is_some())
                {
                    let key = id_key(id);
                    let tx = self.pending.lock().unwrap().remove(&key);
                    if let Some(tx) = tx {
                        let _ = tx.send(frame);
                    }
                } else if frame.id.is_some() {
                    let _ = self
                        .send_frame(&RpcFrame::error(
                            frame.id,
                            RpcError {
                                code: ERR_INVALID_REQUEST,
                                message: "method is required".to_string(),
                                data: None,
                            },
                        ))
                        .await;
                }
                continue;
            }

            // Execute fast state/control methods inline in wire order so pipelined
            // `initialize`, `session/set_mode`, `session/set_config_option`, and
            // `session/cancel` never race ahead of or behind `session/prompt`.
            let method = frame.method.as_deref().unwrap_or_default();
            if matches!(method, "session/prompt") {
                let srv = Arc::clone(self);
                tasks.spawn(async move {
                    srv.dispatch(frame).await;
                });
            } else {
                self.dispatch(frame).await;
            }
        }

        self.conn_cancel.cancel();
        self.pending.lock().unwrap().clear();
        while tasks.join_next().await.is_some() {}
        Ok(())
    }
}

fn id_key(id: &Value) -> String {
    match id {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

/// Entrypoint for `ris acp`: runs the ACP v1 JSON-RPC 2.0 server over stdio.
pub(crate) async fn run_stdio(runtime: Arc<AgentRuntime>) -> std::io::Result<()> {
    let server = AcpServer::new(runtime, tokio::io::stdout());
    let reader = BufReader::new(tokio::io::stdin());
    server.serve(reader).await
}
