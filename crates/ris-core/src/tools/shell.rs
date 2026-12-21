use super::{Tool, ToolContext, ToolError, ToolOutcome, head_tail_bytes, parse_args};
use async_trait::async_trait;
use ris_protocol::{PermissionDescriptor, ToolEffect, ToolKind, ToolPresentation, ToolSpec};
use ris_sandbox::{ExecRequest, platform_shell_command};
use serde::Deserialize;
use serde_json::{Value, json};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MODEL_OUTPUT_BUDGET: usize = 32_000;

pub struct ShellTool;

#[derive(Deserialize)]
struct ShellArgs {
    command: String,
    #[serde(default, alias = "timeoutMs")]
    timeout_ms: Option<u64>,
    #[serde(default)]
    cwd: Option<String>,
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a shell command in the workspace inside the configured sandbox. Returns exit code, stdout and stderr (bounded; full output is saved to a spill file when truncated). Use for builds, tests, git, and other commands. Commands run non-interactively; do not use for long-running servers. For commands that may hang, pass timeout_ms (default 120000, max 600000); timeouts terminate the process tree.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command to execute."},
                    "timeout_ms": {"type": "integer", "description": "Timeout in milliseconds (default 120000, max 600000).", "minimum": 100, "maximum": 600000},
                    "cwd": {"type": "string", "description": "Working directory relative to the workspace root (default workspace root)."}
                },
                "required": ["command"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let command = args
            .get("command")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        let preview = Some(format!(
            "Sandbox: {} | network: {}\n$ {}",
            self.sandbox_label(),
            "policy",
            command
        ));
        PermissionDescriptor {
            effect: ToolEffect::Exec,
            summary: command.clone(),
            target: Some(command),
            preview,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ShellArgs = parse_args(&args)?;
        let command = args.command.trim().to_string();
        if command.is_empty() {
            return Err(ToolError::InvalidArgs("command must not be empty".into()));
        }
        if ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }
        let cwd = match &args.cwd {
            Some(c) => {
                let (full, rel) = super::fs::resolve_workspace_path(&ctx.workspace, c)?;
                if !full.is_dir() {
                    return Err(ToolError::Failed(format!("cwd `{rel}` is not a directory")));
                }
                full
            }
            None => ctx.cwd.clone(),
        };
        let timeout_ms = args
            .timeout_ms
            .unwrap_or(DEFAULT_TIMEOUT_MS)
            .clamp(100, MAX_TIMEOUT_MS);
        let mut req: ExecRequest = platform_shell_command(&command);
        req.cwd = Some(cwd);
        req.timeout_ms = Some(timeout_ms);
        req.max_output_bytes = Some(4 * 1024 * 1024);
        req.env
            .push(("RIS_SESSION_ID".into(), ctx.session_id.to_string()));
        req.env
            .push(("RIS_WORKSPACE".into(), ctx.workspace.display().to_string()));

        let info = ctx.sandbox.info();
        let output = ctx
            .sandbox
            .execute(req, Some(ctx.cancel.clone()))
            .await
            .map_err(|e| ToolError::Failed(format!("failed to run command: {e}")))?;
        if output.cancelled || ctx.is_cancelled() {
            return Err(ToolError::Cancelled);
        }

        let exit = output.exit_code;
        let mut full = String::new();
        if !output.stdout.is_empty() {
            full.push_str(output.stdout.trim_end_matches('\n'));
            full.push('\n');
        }
        if !output.stderr.is_empty() {
            if !full.is_empty() {
                full.push_str("\n[stderr]\n");
            } else {
                full.push_str("[stderr]\n");
            }
            full.push_str(output.stderr.trim_end_matches('\n'));
            full.push('\n');
        }
        let mut status_line = match exit {
            Some(code) => format!("exit_code: {code}"),
            None => "exit_code: (terminated by signal)".to_string(),
        };
        if output.timed_out {
            status_line.push_str(&format!(" | timed out after {timeout_ms}ms"));
        }
        if output.truncated {
            status_line.push_str(" | process output exceeded capture limit");
        }
        status_line.push_str(&format!(" | {:.2}s", output.duration_ms as f64 / 1000.0));
        status_line.push_str(&format!(
            " | sandbox: {} ({})",
            info.backend,
            if info.enforced {
                "enforced"
            } else {
                "not enforced"
            }
        ));

        let (body, omitted) = head_tail_bytes(&full, MODEL_OUTPUT_BUDGET);
        let mut content = format!("{status_line}\n{body}");
        if omitted > 0 {
            let spill_name = format!("{}.log", ctx.call_id.0);
            match ctx.host.spill(&spill_name, full.as_bytes()).await {
                Ok(path) => content.push_str(&format!("\n[full output: {path}]")),
                Err(e) => content.push_str(&format!("\n[could not save full output: {e}]")),
            }
        }
        let is_error = exit != Some(0) || output.timed_out;
        let sandbox_network = ctx.sandbox.policy().network;
        if let Some(hint) = recovery_hint(
            output.timed_out,
            exit,
            timeout_ms,
            info.enforced,
            sandbox_network,
            &full,
        ) {
            content.push_str(&format!("\n[hint] {hint}"));
        }
        let presentation = ToolPresentation::new(ToolKind::Exec, "Shell")
            .with_summary(ris_protocol::truncate_chars(&command, 100))
            .with_exit_code(exit);
        Ok(ToolOutcome {
            output: ris_protocol::ToolOutput {
                content,
                is_error,
                presentation: Some(presentation),
            },
            mutations: Vec::new(),
        })
    }
}

impl ShellTool {
    fn sandbox_label(&self) -> &'static str {
        "configured"
    }
}

/// Actionable next steps appended to failed shell results so the model can
/// adjust instead of repeating the same failing command unchanged.
fn recovery_hint(
    timed_out: bool,
    exit: Option<i32>,
    timeout_ms: u64,
    sandbox_enforced: bool,
    sandbox_network: bool,
    output: &str,
) -> Option<String> {
    if timed_out {
        return Some(format!(
            "Command timed out after {timeout_ms}ms and its process tree was terminated. Narrow the command (for tests, run one test or package), split it into smaller steps, or pass a larger timeout_ms (max 600000)."
        ));
    }
    if exit == Some(127) {
        return Some(
            "Command not found (exit 127). Verify the executable is installed and on PATH, or use an available alternative tool."
                .to_string(),
        );
    }
    if exit == Some(126) {
        return Some(
            "Command could not be executed (exit 126). Check permissions or invoke it through an interpreter."
                .to_string(),
        );
    }
    if exit != Some(0)
        && sandbox_enforced
        && !sandbox_network
        && (matches!(exit, Some(6 | 7))
            || output.contains("Operation not permitted")
            || output.contains("Could not resolve host")
            || output.contains("Network is unreachable")
            || output.contains("nodename nor servname"))
    {
        return Some(
            "Outbound network access is disabled in the shell sandbox. Use the authorized `web_fetch` tool instead of shell networking (curl/python urllib)."
                .to_string(),
        );
    }
    if exit != Some(0)
        && sandbox_enforced
        && (output.contains("Operation not permitted") || output.contains("Read-only file system"))
    {
        return Some(
            "The sandbox denied a filesystem write. Write outputs inside the workspace, TMPDIR, or configure [sandbox].extra_writable."
                .to_string(),
        );
    }
    if exit != Some(0)
        && (output.contains("HTTP/1.1 401")
            || output.contains("HTTP/1.1 403")
            || output.contains("HTTP/2 401")
            || output.contains("HTTP/2 403"))
    {
        return Some(
            "Endpoint returned HTTP 401/403 (unauthorized/forbidden). Try another legitimate public source instead of retrying the same URL."
                .to_string(),
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ProgressFn, SubagentRequest, ToolHost};
    use ris_protocol::{CallId, SessionId, TodoItem, TurnId};
    use ris_sandbox::{SandboxPolicy, create_sandbox};
    use ris_skills::SkillRegistry;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct TestHost;
    #[async_trait]
    impl ToolHost for TestHost {
        async fn set_todos(&self, _: Vec<TodoItem>) -> Result<(), String> {
            Ok(())
        }
        async fn spawn_subagent(
            &self,
            _: SubagentRequest,
            _: ProgressFn,
            _: CancellationToken,
        ) -> Result<String, String> {
            Ok(String::new())
        }
        async fn ask_user(&self, _: String, _: Vec<String>) -> Result<String, String> {
            Ok(String::new())
        }
        async fn spill(&self, name: &str, data: &[u8]) -> Result<String, String> {
            let p = std::env::temp_dir().join(format!("ris-test-{name}"));
            std::fs::write(&p, data).map_err(|e| e.to_string())?;
            Ok(p.display().to_string())
        }
    }

    fn ctx(ws: &std::path::Path) -> ToolContext {
        ToolContext {
            workspace: ws.to_path_buf(),
            cwd: ws.to_path_buf(),
            session_id: SessionId::parse("sess_t").unwrap(),
            call_id: CallId::from("call_shell"),
            turn_id: TurnId::from("turn_t"),
            cancel: CancellationToken::new(),
            sandbox: create_sandbox(SandboxPolicy::workspace_write(ws)),
            skills: Arc::new(SkillRegistry::default()),
            host: Arc::new(TestHost),
            progress: Arc::new(|_| {}),
            depth: 0,
            allow_private_network: false,
        }
    }

    #[tokio::test]
    async fn runs_command_captures_exit_and_marks_errors() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let out = ShellTool
            .execute(
                json!({"command": "echo hello; echo oops >&2; exit 4"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.output.is_error);
        assert!(out.output.content.contains("exit_code: 4"));
        assert!(out.output.content.contains("hello"));
        assert!(out.output.content.contains("oops"));
        assert_eq!(
            out.output.presentation.as_ref().unwrap().kind,
            ToolKind::Exec
        );
    }

    #[tokio::test]
    async fn spills_large_output_and_keeps_tail() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let out = ShellTool.execute(json!({"command": "for i in $(seq 1 6000); do echo line-$i-xxxxxxxxxxxxxxxxxxxxxxxxxxxx; done"}), &ctx).await.unwrap();
        assert!(out.output.content.contains("bytes omitted"));
        assert!(out.output.content.contains("full output:"));
        assert!(out.output.content.contains("line-6000-"));
    }

    #[tokio::test]
    async fn timeout_marks_error() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let out = ShellTool
            .execute(json!({"command": "sleep 3", "timeout_ms": 100}), &ctx)
            .await
            .unwrap();
        assert!(out.output.is_error);
        assert!(out.output.content.contains("timed out"));
        assert!(out.output.content.contains("[hint]"));
        assert!(out.output.content.contains("timeout_ms"));
    }

    #[tokio::test]
    async fn failure_hints_cover_missing_command() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let out = ShellTool
            .execute(
                json!({"command": "ris-definitely-not-a-real-command-xyz"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(out.output.is_error);
        assert!(out.output.content.contains("[hint]"));
        assert!(out.output.content.contains("127"));
    }

    #[test]
    fn recovery_hint_explains_sandbox_network_disabled_and_403() {
        let net_hint = recovery_hint(
            false,
            Some(7),
            10_000,
            true,
            false,
            "curl: (7) Failed to connect",
        )
        .unwrap();
        assert!(net_hint.contains("web_fetch"), "{net_hint}");

        let auth_hint =
            recovery_hint(false, Some(22), 10_000, true, true, "HTTP/2 403 Forbidden").unwrap();
        assert!(auth_hint.contains("401/403"), "{auth_hint}");
    }
}
