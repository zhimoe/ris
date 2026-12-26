use super::config::McpServerConfig;
use super::error::{McpError, rpc_error_from_value};
use async_trait::async_trait;
use futures::StreamExt;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

pub type NotificationSink = Arc<dyn Fn(&str) + Send + Sync>;

#[async_trait]
pub trait Transport: Send + Sync {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError>;
    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError>;
    fn set_protocol_version(&self, _version: &str) {}
    async fn close(&self);
}

pub(crate) fn expand_env_refs(s: &str) -> String {
    if !s.contains("${") {
        return s.to_string();
    }
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if i + 2 < bytes.len()
            && bytes[i] == b'$'
            && bytes[i + 1] == b'{'
            && let Some(rel_end) = s[i + 2..].find('}')
        {
            let name = &s[i + 2..i + 2 + rel_end];
            if is_env_name(name)
                && let Ok(val) = std::env::var(name)
            {
                out.push_str(&val);
                i += 2 + rel_end + 1;
                continue;
            }
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

fn is_env_name(s: &str) -> bool {
    let mut chars = s.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    if !(first == '_' || first.is_ascii_alphabetic()) {
        return false;
    }
    chars.all(|c| c == '_' || c.is_ascii_alphanumeric())
}

// ---------------------------------------------------------------------------
// stdio
// ---------------------------------------------------------------------------

type PendingReplies = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, McpError>>>>>;

pub struct StdioTransport {
    server: String,
    stdin: Arc<AsyncMutex<tokio::process::ChildStdin>>,
    child: Arc<AsyncMutex<tokio::process::Child>>,
    pending: PendingReplies,
    next_id: AtomicU64,
}

impl StdioTransport {
    pub fn spawn(server: &str, cfg: &McpServerConfig) -> Result<Self, McpError> {
        Self::spawn_with_notifications(server, cfg, None)
    }

    pub fn spawn_with_notifications(
        server: &str,
        cfg: &McpServerConfig,
        notifications: Option<NotificationSink>,
    ) -> Result<Self, McpError> {
        let command = cfg
            .command
            .as_deref()
            .ok_or_else(|| McpError::Spawn(format!("server `{server}` has no command")))?;
        let mut cmd = tokio::process::Command::new(command);
        cmd.args(&cfg.args);
        cmd.envs(cfg.env.iter().map(|(k, v)| (k, expand_env_refs(v))));
        if let Some(cwd) = &cfg.cwd {
            cmd.current_dir(cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd
            .spawn()
            .map_err(|e| McpError::Spawn(format!("{command}: {e}")))?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| McpError::Spawn("no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| McpError::Spawn("no stdout".into()))?;
        let stderr = child.stderr.take();

        let pending: PendingReplies = Arc::new(Mutex::new(HashMap::new()));
        let stdin = Arc::new(AsyncMutex::new(stdin));

        if let Some(stderr) = stderr {
            let server_name = server.to_string();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "ris_mcp::stderr", server = %server_name, "{line}");
                }
            });
        }

        let pending_reader = pending.clone();
        let stdin_reader = stdin.clone();
        let server_name = server.to_string();
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                    tracing::warn!(server = %server_name, "ignoring non-JSON stdout line from MCP server");
                    continue;
                };
                let id = v.get("id").and_then(|i| i.as_u64());
                let is_request_from_server = v.get("method").is_some();
                if is_request_from_server {
                    let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
                    if let Some(id_val) = v.get("id").cloned() {
                        // The server is calling us (ping, roots/list, sampling...).
                        // Respond to `ping` and politely reject everything else.
                        let resp = if method == "ping" {
                            json!({"jsonrpc": "2.0", "id": id_val, "result": {}})
                        } else {
                            json!({"jsonrpc": "2.0", "id": id_val, "error": {"code": -32601, "message": format!("client does not support {method}")}})
                        };
                        let mut line = resp.to_string();
                        line.push('\n');
                        let mut w = stdin_reader.lock().await;
                        let _ = w.write_all(line.as_bytes()).await;
                        let _ = w.flush().await;
                    } else if let Some(sink) = &notifications
                        && !method.is_empty()
                    {
                        sink(method);
                    }
                    continue;
                }
                let Some(id) = id else {
                    // Notification; ignore.
                    continue;
                };
                let Some(sender) = pending_reader.lock().unwrap().remove(&id) else {
                    continue;
                };
                if let Some(err) = v.get("error") {
                    let _ = sender.send(Err(rpc_error_from_value(err)));
                } else {
                    let _ = sender.send(Ok(v.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
            // EOF: fail all outstanding requests.
            let mut map = pending_reader.lock().unwrap();
            for (_, sender) in map.drain() {
                let _ = sender.send(Err(McpError::TransportClosed(server_name.clone())));
            }
        });

        Ok(Self {
            server: server.to_string(),
            stdin,
            child: Arc::new(AsyncMutex::new(child)),
            pending,
            next_id: AtomicU64::new(1),
        })
    }

    async fn write_json(&self, v: &Value) -> Result<(), McpError> {
        let mut line = serde_json::to_string(v)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| McpError::TransportClosed(format!("{}: {e}", self.server)))?;
        stdin
            .flush()
            .await
            .map_err(|e| McpError::TransportClosed(format!("{}: {e}", self.server)))?;
        Ok(())
    }
}

#[async_trait]
impl Transport for StdioTransport {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().unwrap().insert(id, tx);
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        if let Err(e) = self.write_json(&msg).await {
            self.pending.lock().unwrap().remove(&id);
            return Err(e);
        }
        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(McpError::TransportClosed(self.server.clone())),
            Err(_) => {
                self.pending.lock().unwrap().remove(&id);
                Err(McpError::Timeout(method.to_string()))
            }
        }
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let mut msg = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            msg["params"] = p;
        }
        self.write_json(&msg).await
    }

    async fn close(&self) {
        let mut child = self.child.lock().await;
        let _ = child.kill().await;
        let _ = child.wait().await;
    }
}

// ---------------------------------------------------------------------------
// Streamable HTTP
// ---------------------------------------------------------------------------

pub struct HttpTransport {
    server: String,
    url: String,
    headers: Vec<(String, String)>,
    client: reqwest::Client,
    session_id: Mutex<Option<String>>,
    protocol_version: Mutex<Option<String>>,
    notifications: Option<NotificationSink>,
    next_id: AtomicU64,
}

impl HttpTransport {
    pub fn new(server: &str, cfg: &McpServerConfig) -> Result<Self, McpError> {
        Self::new_with_notifications(server, cfg, None)
    }

    pub fn new_with_notifications(
        server: &str,
        cfg: &McpServerConfig,
        notifications: Option<NotificationSink>,
    ) -> Result<Self, McpError> {
        let url = cfg
            .url
            .clone()
            .ok_or_else(|| McpError::Http(format!("server `{server}` has no url")))?;
        let client = crate::provider::default_http_client();
        Ok(Self {
            server: server.to_string(),
            url,
            headers: cfg
                .headers
                .iter()
                .map(|(k, v)| (k.clone(), expand_env_refs(v)))
                .collect(),
            client,
            session_id: Mutex::new(None),
            protocol_version: Mutex::new(None),
            notifications,
            next_id: AtomicU64::new(1),
        })
    }

    fn apply_headers(&self, mut req: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        req = req.header("content-type", "application/json");
        req = req.header("accept", "application/json, text/event-stream");
        if let Some(sid) = self.session_id.lock().unwrap().clone() {
            req = req.header("mcp-session-id", sid);
        }
        if let Some(ver) = self.protocol_version.lock().unwrap().clone() {
            req = req.header("mcp-protocol-version", ver);
        }
        for (k, v) in &self.headers {
            req = req.header(k.as_str(), v.as_str());
        }
        req
    }

    fn capture_session(&self, resp: &reqwest::Response) {
        if let Some(sid) = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            && !sid.is_empty()
        {
            *self.session_id.lock().unwrap() = Some(sid.to_string());
        }
    }
}

#[async_trait]
impl Transport for HttpTransport {
    async fn request(
        &self,
        method: &str,
        params: Value,
        timeout: Duration,
    ) -> Result<Value, McpError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let body = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        let fut = async move {
            let resp = self
                .apply_headers(self.client.post(&self.url))
                .json(&body)
                .send()
                .await
                .map_err(|e| McpError::Http(format!("{}: {e}", self.server)))?;
            self.capture_session(&resp);
            let status = resp.status();
            if !status.is_success() {
                let text = resp.text().await.unwrap_or_default();
                return Err(McpError::Http(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    text.chars().take(400).collect::<String>()
                )));
            }
            let is_sse = resp
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                .map(|ct| ct.contains("text/event-stream"))
                .unwrap_or(false);
            if is_sse {
                let mut decoder = SseBuffer::default();
                let mut stream = resp.bytes_stream();
                let mut saw_any = false;
                while let Some(chunk) = stream.next().await {
                    let chunk = chunk.map_err(|e| McpError::Http(e.to_string()))?;
                    saw_any = true;
                    for data in decoder.push(&chunk) {
                        let trimmed = data.trim();
                        if trimmed.is_empty() || trimmed == "[DONE]" {
                            continue;
                        }
                        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                            continue;
                        };
                        if v.get("id").is_none()
                            && let Some(notif_method) = v.get("method").and_then(|m| m.as_str())
                            && let Some(sink) = &self.notifications
                        {
                            sink(notif_method);
                            continue;
                        }
                        // Ignore server-initiated JSON-RPC requests (`method` present) even if
                        // their numeric `id` collides with our outgoing client request `id`.
                        if v.get("method").is_none()
                            && v.get("id").and_then(|i| i.as_u64()) == Some(id)
                        {
                            if let Some(err) = v.get("error") {
                                return Err(rpc_error_from_value(err));
                            }
                            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                        }
                    }
                }
                for data in decoder.finish() {
                    if let Ok(v) = serde_json::from_str::<Value>(data.trim()) {
                        if v.get("id").is_none()
                            && let Some(notif_method) = v.get("method").and_then(|m| m.as_str())
                            && let Some(sink) = &self.notifications
                        {
                            sink(notif_method);
                            continue;
                        }
                        if v.get("method").is_none()
                            && v.get("id").and_then(|i| i.as_u64()) == Some(id)
                        {
                            if let Some(err) = v.get("error") {
                                return Err(rpc_error_from_value(err));
                            }
                            return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                        }
                    }
                }
                if saw_any {
                    return Err(McpError::Protocol(format!(
                        "SSE stream ended without a response to `{method}`"
                    )));
                }
                return Err(McpError::Protocol("empty SSE response".into()));
            }
            let text = resp
                .text()
                .await
                .map_err(|e| McpError::Http(e.to_string()))?;
            if text.trim().is_empty() {
                return Err(McpError::Protocol(format!("empty response to `{method}`")));
            }
            let v: Value = serde_json::from_str(&text)?;
            if let Some(arr) = v.as_array() {
                for item in arr {
                    if item.get("method").is_none()
                        && item.get("id").and_then(|i| i.as_u64()) == Some(id)
                    {
                        if let Some(err) = item.get("error") {
                            return Err(rpc_error_from_value(err));
                        }
                        return Ok(item.get("result").cloned().unwrap_or(Value::Null));
                    }
                }
                return Err(McpError::Protocol(format!("no response matching id {id}")));
            }
            if v.get("method").is_some()
                || (v.get("id").is_some() && v.get("id").and_then(|i| i.as_u64()) != Some(id))
            {
                return Err(McpError::Protocol(format!(
                    "unexpected JSON-RPC message in response to `{method}`"
                )));
            }
            if let Some(err) = v.get("error") {
                return Err(rpc_error_from_value(err));
            }
            Ok(v.get("result").cloned().unwrap_or(Value::Null))
        };
        tokio::time::timeout(timeout, fut)
            .await
            .map_err(|_| McpError::Timeout(method.to_string()))?
    }

    async fn notify(&self, method: &str, params: Option<Value>) -> Result<(), McpError> {
        let mut body = json!({"jsonrpc": "2.0", "method": method});
        if let Some(p) = params {
            body["params"] = p;
        }
        let fut = async {
            let resp = self
                .apply_headers(self.client.post(&self.url))
                .json(&body)
                .send()
                .await
                .map_err(|e| McpError::Http(format!("{}: {e}", self.server)))?;
            self.capture_session(&resp);
            let status = resp.status();
            if status.is_success() {
                Ok(())
            } else {
                let text = resp.text().await.unwrap_or_default();
                Err(McpError::Http(format!(
                    "HTTP {}: {}",
                    status.as_u16(),
                    text.chars().take(300).collect::<String>()
                )))
            }
        };
        tokio::time::timeout(Duration::from_secs(15), fut)
            .await
            .map_err(|_| McpError::Timeout(method.to_string()))?
    }

    fn set_protocol_version(&self, version: &str) {
        if !version.is_empty() {
            *self.protocol_version.lock().unwrap() = Some(version.to_string());
        }
    }

    async fn close(&self) {
        let sid = self.session_id.lock().unwrap().take();
        if let Some(sid) = sid {
            let mut req = self.client.delete(&self.url).header("mcp-session-id", sid);
            if let Some(ver) = self.protocol_version.lock().unwrap().clone() {
                req = req.header("mcp-protocol-version", ver);
            }
            for (k, v) in &self.headers {
                req = req.header(k.as_str(), v.as_str());
            }
            let _ = tokio::time::timeout(Duration::from_secs(5), req.send()).await;
        }
    }
}

/// Tiny SSE frame accumulator for HTTP responses.
#[derive(Default)]
struct SseBuffer {
    buf: Vec<u8>,
}

impl SseBuffer {
    fn push(&mut self, chunk: &[u8]) -> Vec<String> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        loop {
            let mut boundary = None;
            let mut i = 0;
            while i < self.buf.len() {
                if self.buf[i] == b'\n' {
                    if i + 1 < self.buf.len() && self.buf[i + 1] == b'\n' {
                        boundary = Some((i, i + 2));
                        break;
                    }
                    if i + 2 < self.buf.len()
                        && self.buf[i + 1] == b'\r'
                        && self.buf[i + 2] == b'\n'
                    {
                        boundary = Some((i, i + 3));
                        break;
                    }
                }
                i += 1;
            }
            let Some((end, next)) = boundary else { break };
            let raw = String::from_utf8_lossy(&self.buf[..end]).into_owned();
            self.buf.drain(..next);
            if let Some(data) = parse_sse_data(&raw) {
                out.push(data);
            }
        }
        out
    }

    fn finish(&mut self) -> Vec<String> {
        if self.buf.is_empty() {
            return Vec::new();
        }
        let raw = String::from_utf8_lossy(&std::mem::take(&mut self.buf)).into_owned();
        parse_sse_data(&raw).into_iter().collect()
    }
}

fn parse_sse_data(raw: &str) -> Option<String> {
    let mut lines = Vec::new();
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(v) = line.strip_prefix("data:") {
            lines.push(v.strip_prefix(' ').unwrap_or(v));
        }
    }
    if lines.is_empty() {
        None
    } else {
        Some(lines.join("\n"))
    }
}
