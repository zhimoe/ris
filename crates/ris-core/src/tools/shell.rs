use super::{
    PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, ToolOutput, head_tail_bytes,
    parse_args,
};
use crate::provider::ToolSpec;
use crate::sandbox::{
    BackgroundProcess, BgOutputSnapshot, ExecRequest, Sandbox, platform_shell_command,
};
use async_trait::async_trait;
use ris_wire::{ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const MODEL_OUTPUT_BUDGET: usize = 32_000;
const MAX_BG_TASKS_PER_SESSION: usize = 12;

// ---------------------------------------------------------------------------
// Session-scoped BackgroundShellManager
// ---------------------------------------------------------------------------

struct BgTaskEntry {
    command: String,
    proc: Arc<BackgroundProcess>,
}

#[derive(Default)]
pub struct BackgroundShellManager {
    tasks: Mutex<BTreeMap<String, BgTaskEntry>>,
    next_id: AtomicU64,
    browser_session: Mutex<Option<String>>,
}

impl BackgroundShellManager {
    pub fn new() -> Self {
        Self::default()
    }

    pub(crate) fn mark_browser_session(&self, session: &str) {
        *self.browser_session.lock().unwrap() = Some(session.to_string());
    }

    pub(crate) fn clear_browser_session(&self) {
        *self.browser_session.lock().unwrap() = None;
    }

    pub async fn spawn(
        &self,
        command: String,
        req: ExecRequest,
        sandbox: &Arc<dyn Sandbox>,
    ) -> Result<(String, BgOutputSnapshot), ToolError> {
        {
            let map = self.tasks.lock().unwrap();
            let active = map.values().filter(|t| t.proc.is_running()).count();
            if active >= MAX_BG_TASKS_PER_SESSION {
                return Err(ToolError::Failed(format!(
                    "maximum concurrent background shell tasks ({MAX_BG_TASKS_PER_SESSION}) reached; terminate finished or unneeded tasks with `shell_kill` first"
                )));
            }
        }
        let proc = Arc::new(
            sandbox
                .spawn_background(req)
                .await
                .map_err(|e| ToolError::Failed(format!("failed to start background task: {e}")))?,
        );
        let id = format!("bg_{}", self.next_id.fetch_add(1, Ordering::Relaxed) + 1);
        self.tasks.lock().unwrap().insert(
            id.clone(),
            BgTaskEntry {
                command,
                proc: proc.clone(),
            },
        );
        // Wait briefly (up to 150ms) to capture immediate startup errors or banner output.
        let snap = proc.wait_and_snapshot(150, false).await;
        Ok((id, snap))
    }

    pub async fn poll(
        &self,
        task_id: &str,
        wait_ms: u64,
        from_start: bool,
    ) -> Result<(String, BgOutputSnapshot), ToolError> {
        let (cmd, proc) = {
            let map = self.tasks.lock().unwrap();
            let entry = map.get(task_id).ok_or_else(|| {
                let known: Vec<&str> = map.keys().map(String::as_str).collect();
                let hint = if known.is_empty() {
                    "no background tasks in this session".to_string()
                } else {
                    format!("known task_ids: {}", known.join(", "))
                };
                ToolError::Failed(format!("unknown background task `{task_id}` ({hint})"))
            })?;
            (entry.command.clone(), entry.proc.clone())
        };
        let snap = proc.wait_and_snapshot(wait_ms, from_start).await;
        Ok((cmd, snap))
    }

    pub async fn kill(&self, task_id: &str) -> Result<(String, BgOutputSnapshot), ToolError> {
        let (cmd, proc) = {
            let map = self.tasks.lock().unwrap();
            let entry = map
                .get(task_id)
                .ok_or_else(|| ToolError::Failed(format!("unknown background task `{task_id}`")))?;
            (entry.command.clone(), entry.proc.clone())
        };
        proc.kill().await;
        let snap = proc.snapshot(false);
        Ok((cmd, snap))
    }

    pub async fn kill_all(&self) {
        let procs: Vec<Arc<BackgroundProcess>> = {
            let mut map = self.tasks.lock().unwrap();
            let list = map.values().map(|e| e.proc.clone()).collect();
            map.clear();
            list
        };
        for p in procs {
            p.kill().await;
        }
        let browser_sess = self.browser_session.lock().unwrap().take();
        if let Some(sess) = browser_sess {
            let mut cmd = tokio::process::Command::new("agent-browser");
            cmd.args(["--session", &sess, "close"])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .kill_on_drop(true);
            let _ = tokio::time::timeout(std::time::Duration::from_secs(2), cmd.status()).await;
        }
    }

    /// Active (currently running) background task summaries: `(task_id, status, command)`.
    pub fn active_task_summaries(&self) -> Vec<(String, String, String)> {
        let map = self.tasks.lock().unwrap();
        let mut out = Vec::new();
        for (id, entry) in map.iter() {
            if entry.proc.is_running() {
                out.push((
                    id.clone(),
                    "running".to_string(),
                    ris_wire::truncate_chars(&entry.command, 120),
                ));
            }
        }
        out
    }
}

fn format_bg_snapshot(task_id: &str, command: &str, snap: &BgOutputSnapshot) -> String {
    let status = if snap.running {
        "running".to_string()
    } else if snap.killed {
        "killed".to_string()
    } else {
        match snap.exit_code {
            Some(c) => format!("exited ({c})"),
            None => "terminated".to_string(),
        }
    };
    let mut full = String::new();
    if !snap.stdout.is_empty() {
        full.push_str(snap.stdout.trim_end_matches('\n'));
        full.push('\n');
    }
    if !snap.stderr.is_empty() {
        if !full.is_empty() {
            full.push_str("\n[stderr]\n");
        } else {
            full.push_str("[stderr]\n");
        }
        full.push_str(snap.stderr.trim_end_matches('\n'));
        full.push('\n');
    }
    let (body, _) = head_tail_bytes(&full, MODEL_OUTPUT_BUDGET);
    let header = format!(
        "task_id: {task_id} | status: {status} | {:.2}s | command: {}",
        snap.duration_ms as f64 / 1000.0,
        ris_wire::truncate_chars(command, 100)
    );
    if body.trim().is_empty() {
        format!("{header}\n(no new output)")
    } else {
        format!("{header}\n{body}")
    }
}

// ---------------------------------------------------------------------------
// shell
// ---------------------------------------------------------------------------

pub struct ShellTool;

#[derive(Deserialize)]
struct ShellArgs {
    #[serde(default)]
    pty: bool,
    command: String,
    #[serde(default, alias = "timeoutMs")]
    timeout_ms: Option<u64>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, alias = "runInBackground")]
    run_in_background: Option<bool>,
}

#[async_trait]
impl Tool for ShellTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell".into(),
            description: "Run a shell command in the workspace inside the configured sandbox. Returns exit code, stdout and stderr (bounded; full output is saved to a spill file readable by `read`/`grep` when truncated). Use for builds, tests, git, and CLI commands. For dev servers, file watchers, or long background builds, set `run_in_background: true` and manage the task with `shell_output` and `shell_kill`. For foreground commands that may hang, pass `timeout_ms` (default 120000, max 600000); timeouts terminate the process tree.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string", "description": "Shell command to execute."},
                    "timeout_ms": {"type": "integer", "description": "Foreground timeout in milliseconds (default 120000, max 600000).", "minimum": 100, "maximum": 600000},
                    "cwd": {"type": "string", "description": "Working directory relative to the workspace root (default workspace root)."},
                    "pty":{"type":"boolean","description":"Unix interactive background terminal. Use write_stdin for input and shell_output for output."},
                    "run_in_background": {"type": "boolean", "description": "Start the command in the background and return a `task_id` immediately. Inspect output with `shell_output` and stop with `shell_kill`."}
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
        let bg = args
            .get("run_in_background")
            .or_else(|| args.get("runInBackground"))
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        let pty = args.get("pty").and_then(|v| v.as_bool()).unwrap_or(false);
        let mode_note = match (bg, pty) {
            (_, true) => " (interactive PTY)",
            (true, false) => " (background)",
            (false, false) => "",
        };
        let preview = Some(format!(
            "Sandbox: {} | network: {}{mode_note}\n$ {}",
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

    fn requires_explicit_approval(&self, args: &Value) -> bool {
        args.get("pty").and_then(|v| v.as_bool()).unwrap_or(false)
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

        req.pty = args.pty;
        if args.pty || args.run_in_background.unwrap_or(false) {
            let mgr = ctx.bg_shells.as_ref().ok_or_else(|| {
                ToolError::Failed(
                    "background shell manager is not available in this context".into(),
                )
            })?;
            let (task_id, snap) = mgr.spawn(command.clone(), req, &ctx.sandbox).await?;
            let content = format!(
                "{}\n[Background changes are outside foreground rewind coverage.]",
                format_bg_snapshot(&task_id, &command, &snap)
            );
            let is_error = !snap.running && snap.exit_code != Some(0);
            let pres =
                ToolPresentation::new(ToolKind::Exec, format!("Background shell ({task_id})"))
                    .with_summary(ris_wire::truncate_chars(&command, 90))
                    .with_exit_code(snap.exit_code);
            return Ok(ToolOutcome {
                output: ToolOutput {
                    content,
                    is_error,
                    presentation: Some(pres),
                    images: Vec::new(),
                },
                mutations: Vec::new(),
            });
        }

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
            .with_summary(ris_wire::truncate_chars(&command, 100))
            .with_exit_code(exit);
        Ok(ToolOutcome {
            output: ToolOutput {
                content,
                is_error,
                presentation: Some(presentation),
                images: Vec::new(),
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

// ---------------------------------------------------------------------------
// shell_output
// ---------------------------------------------------------------------------

pub struct ShellOutputTool;

#[derive(Deserialize)]
struct ShellOutputArgs {
    #[serde(alias = "taskId")]
    task_id: String,
    #[serde(default, alias = "waitMs")]
    wait_ms: Option<u64>,
    #[serde(default, alias = "fromStart")]
    from_start: Option<bool>,
}

#[async_trait]
impl Tool for ShellOutputTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_output".into(),
            description: "Read incremental stdout/stderr and status of a background shell task started with `shell(run_in_background=true)`. Pass `wait_ms` to wait briefly for new output or completion, or `from_start: true` to inspect buffered output from the beginning.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "string", "description": "Background task ID returned by `shell` (e.g. `bg_1`)."},
                    "wait_ms": {"type": "integer", "description": "Optional wait time in milliseconds for new output or exit (default 0, max 30000).", "minimum": 0, "maximum": 30000},
                    "from_start": {"type": "boolean", "description": "Return buffered output from the start instead of only output since the last `shell_output` call (default false)."}
                },
                "required": ["task_id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let tid = args
            .get("task_id")
            .or_else(|| args.get("taskId"))
            .and_then(|t| t.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Read background shell {tid}"),
            target: Some(tid),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ShellOutputArgs = parse_args(&args)?;
        let mgr = ctx
            .bg_shells
            .as_ref()
            .ok_or_else(|| ToolError::Failed("background shell manager is not available".into()))?;
        let wait_ms = args.wait_ms.unwrap_or(0).min(30_000);
        let from_start = args.from_start.unwrap_or(false);
        let tid = args.task_id.trim();
        let (cmd, snap) = tokio::select! {
            r = mgr.poll(tid, wait_ms, from_start) => r?,
            _ = ctx.cancel.cancelled() => return Err(ToolError::Cancelled),
        };
        let content = format_bg_snapshot(tid, &cmd, &snap);
        let summary = if snap.running {
            "running".to_string()
        } else {
            format!("exited ({:?})", snap.exit_code)
        };
        let pres = ToolPresentation::new(ToolKind::Exec, format!("Shell output ({tid})"))
            .with_summary(summary)
            .with_exit_code(snap.exit_code);
        Ok(ToolOutcome::ok(content, pres))
    }
}

// ---------------------------------------------------------------------------
// shell_kill
// ---------------------------------------------------------------------------

pub struct ShellKillTool;

#[derive(Deserialize)]
struct ShellKillArgs {
    #[serde(alias = "taskId")]
    task_id: String,
}

#[async_trait]
impl Tool for ShellKillTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "shell_kill".into(),
            description: "Terminate a background shell task (and its child process tree) started with `shell(run_in_background=true)`, returning any remaining buffered output.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "task_id": {"type": "string", "description": "Background task ID to terminate (e.g. `bg_1`)."}
                },
                "required": ["task_id"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let tid = args
            .get("task_id")
            .or_else(|| args.get("taskId"))
            .and_then(|t| t.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::Exec,
            summary: format!("Kill background shell {tid}"),
            target: Some(tid),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ShellKillArgs = parse_args(&args)?;
        let mgr = ctx
            .bg_shells
            .as_ref()
            .ok_or_else(|| ToolError::Failed("background shell manager is not available".into()))?;
        let tid = args.task_id.trim();
        let (cmd, snap) = mgr.kill(tid).await?;
        let content = format_bg_snapshot(tid, &cmd, &snap);
        let pres = ToolPresentation::new(ToolKind::Exec, format!("Kill shell ({tid})"))
            .with_summary("terminated");
        Ok(ToolOutcome::ok(content, pres))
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
            "Command timed out after {timeout_ms}ms and its process tree was terminated. Narrow the command (for tests, run one test or package), split it into smaller steps, pass a larger timeout_ms (max 600000), or use run_in_background=true for servers/watchers."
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

#[cfg(unix)]
pub struct WriteStdinTool;
#[cfg(unix)]
#[async_trait]
impl Tool for WriteStdinTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec{name:"write_stdin".into(),description:"Send input to a running shell(pty=true) task. Include a newline to submit a line. Never send secrets. Read via shell_output.".into(),input_schema:json!({"type":"object","required":["task_id","chars"],"properties":{"task_id":{"type":"string"},"chars":{"type":"string","maxLength":8192}}})}
    }
    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let chars = args["chars"].as_str().unwrap_or_default().to_owned();
        let tid = args["task_id"].as_str().unwrap_or_default().trim();
        PermissionDescriptor {
            effect: ToolEffect::Exec,
            summary: chars.clone(),
            target: Some(chars.clone()),
            preview: Some(format!("Terminal {tid} input: {chars:?}")),
        }
    }
    fn requires_explicit_approval(&self, _args: &Value) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let tid = args["task_id"].as_str().unwrap_or_default().trim();
        let chars = args["chars"]
            .as_str()
            .filter(|s| !s.is_empty() && s.len() <= 8192)
            .ok_or_else(|| ToolError::InvalidArgs("expected 1..8192 bytes".into()))?;
        let mgr = ctx
            .bg_shells
            .as_ref()
            .ok_or_else(|| ToolError::Failed("no session shell manager".into()))?;
        let proc = mgr
            .tasks
            .lock()
            .unwrap()
            .get(tid)
            .ok_or_else(|| ToolError::Failed("unknown terminal".into()))?
            .proc
            .clone();
        tokio::select! {
            biased;
            _=ctx.cancel.cancelled()=>return Err(ToolError::Cancelled),
            r=proc.write_terminal(chars.as_bytes())=>r.map_err(ToolError::Failed)?,
        }
        Ok(ToolOutcome::ok(
            "Input sent. Use shell_output to read the response.",
            ToolPresentation::new(ToolKind::Exec, format!("Terminal {tid}")),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sandbox::{SandboxPolicy, create_sandbox};
    use crate::skills::SkillRegistry;
    use crate::tools::{ProgressFn, SubagentRequest, ToolHost};
    use ris_wire::{CallId, SessionId, TodoItem, TurnId};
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
            spill_dir: None,
            file_state_cache: None,
            bg_shells: Some(Arc::new(BackgroundShellManager::new())),
            browser_domains: Vec::new(),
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
    async fn background_shell_spawns_streams_output_and_terminates_cleanly() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let start = ShellTool
            .execute(
                json!({
                    "command": "echo server-ready; sleep 0.25; echo tick-1; sleep 15",
                    "run_in_background": true
                }),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!start.output.is_error);
        assert!(
            start.output.content.contains("task_id: bg_1"),
            "{}",
            start.output.content
        );
        assert_eq!(
            ctx.bg_shells
                .as_ref()
                .unwrap()
                .active_task_summaries()
                .len(),
            1
        );

        let polled = ShellOutputTool
            .execute(
                json!({"task_id": "bg_1", "wait_ms": 1500, "from_start": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(
            polled.output.content.contains("server-ready"),
            "{}",
            polled.output.content
        );

        let killed = ShellKillTool
            .execute(json!({"task_id": "bg_1"}), &ctx)
            .await
            .unwrap();
        assert!(
            killed.output.content.contains("status: killed"),
            "{}",
            killed.output.content
        );
        assert!(
            ctx.bg_shells
                .as_ref()
                .unwrap()
                .active_task_summaries()
                .is_empty()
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
