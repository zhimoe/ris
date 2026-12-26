//! Reserved implementation seam for ACP v2 (`protocolVersion: 2`).
//!
//! ACP v2 is intentionally NOT implemented yet. When v2 support is added,
//! implement the following v2 semantics here and raise
//! `ProtocolVersion::MAX_SUPPORTED` to `ProtocolVersion::V2` in `protocol.rs`:
//! - Nested v2 `AgentCapabilities` / `SessionCapabilities` object markers (e.g. `session.mcp.stdio`)
//! - Asynchronous `session/prompt` acknowledgment paired with `state_update` notifications
//! - ID-keyed upsert/patch semantics (`messageId`, `toolCallId`, `planId`; omitted = keep, null = clear)
//! - Display-only `terminal_update` notifications and strict `type: "stdio"` MCP server config
//! - Forward-compatible enum/union handling and `ResumeSessionRequest` `replayFrom` semantics

use super::AcpServer;
use super::protocol::{
    AcpError, ClientCapabilities, ERR_METHOD_NOT_FOUND, ProtocolVersion, RpcFrame,
};
use serde_json::Value;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct V2Handler;

impl V2Handler {
    #[allow(dead_code)]
    pub(crate) fn version(&self) -> ProtocolVersion {
        ProtocolVersion::V2
    }

    #[allow(dead_code)]
    pub(crate) fn initialize_result(&self, _client_caps: &ClientCapabilities) -> Option<Value> {
        // Reserved for ACP v2 capability advertisement.
        None
    }

    pub(crate) async fn handle(&self, server: &Arc<AcpServer>, req: RpcFrame) {
        server
            .reply_error(
                req.id,
                AcpError {
                    code: ERR_METHOD_NOT_FOUND,
                    message:
                        "ACP v2 is reserved and not yet implemented; negotiate protocolVersion 1"
                            .to_string(),
                    data: None,
                },
            )
            .await;
    }
}
