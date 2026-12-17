use super::{Tool, ToolContext, ToolError, ToolOutcome};
use async_trait::async_trait;
use ris_mcp::{McpManager, RegisteredMcpTool};
use ris_protocol::{PermissionDescriptor, ToolEffect, ToolKind, ToolPresentation, ToolSpec};
use serde_json::Value;
use std::sync::Arc;

const MAX_MCP_OUTPUT: usize = 50_000;

/// Wraps one remote MCP tool in the ordinary tool contract so it shares the
/// policy, approval, cancellation and presentation pipeline.
pub struct McpToolAdapter {
    pub registered: RegisteredMcpTool,
    pub manager: Arc<McpManager>,
}

#[async_trait]
impl Tool for McpToolAdapter {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.registered.qualified_name.clone(),
            description: self.registered.description.clone(),
            input_schema: self.registered.input_schema.clone(),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let preview = serde_json::to_string_pretty(args)
            .ok()
            .map(|s| ris_protocol::truncate_chars(&s, 1500));
        PermissionDescriptor {
            effect: ToolEffect::External,
            summary: format!(
                "MCP {}/{}",
                self.registered.server, self.registered.remote_name
            ),
            target: Some(self.registered.qualified_name.clone()),
            preview,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        self.registered.read_only_hint
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let call = self
            .manager
            .call_tool(&self.registered.qualified_name, args);
        let result = tokio::select! {
            r = call => r.map_err(|e| ToolError::Failed(format!("MCP call failed: {e}")))?,
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        let text = ris_protocol::truncate_chars(&result.to_text(), MAX_MCP_OUTPUT);
        let pres = ToolPresentation::new(
            ToolKind::Mcp,
            format!("{}/{}", self.registered.server, self.registered.remote_name),
        );
        if result.is_error {
            Ok(ToolOutcome::error(text, pres))
        } else {
            Ok(ToolOutcome::ok(text, pres))
        }
    }
}
