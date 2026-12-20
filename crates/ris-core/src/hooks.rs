use regex::Regex;
use ris_protocol::SessionId;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;

fn default_timeout() -> u64 {
    10_000
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq)]
pub struct HookConfig {
    pub event: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub matcher: Option<String>,
    pub command: String,
    #[serde(default = "default_timeout")]
    pub timeout_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HookResult {
    pub blocked: bool,
    pub reason: Option<String>,
    pub additional_context: Option<String>,
    pub warning: Option<String>,
}

impl HookResult {
    fn merge(&mut self, other: HookResult) {
        if other.blocked {
            self.blocked = true;
            if self.reason.is_none() {
                self.reason = other.reason;
            }
        }
        if let Some(c) = other.additional_context {
            match &mut self.additional_context {
                Some(existing) => {
                    existing.push('\n');
                    existing.push_str(&c);
                }
                None => self.additional_context = Some(c),
            }
        }
        if let Some(w) = other.warning {
            match &mut self.warning {
                Some(existing) => {
                    existing.push_str("; ");
                    existing.push_str(&w);
                }
                None => self.warning = Some(w),
            }
        }
    }
}

#[derive(Clone, Debug)]
struct CompiledHook {
    cfg: HookConfig,
    matcher: Option<Regex>,
}

#[derive(Clone, Debug, Default)]
pub struct HookEngine {
    hooks: Vec<CompiledHook>,
    workspace: PathBuf,
}

impl HookEngine {
    pub fn new(configs: Vec<HookConfig>, workspace: &Path) -> Self {
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let mut hooks = Vec::new();
        for cfg in configs {
            if cfg.command.trim().is_empty() {
                continue;
            }
            let matcher = match &cfg.matcher {
                Some(m) if !m.trim().is_empty() => match Regex::new(m) {
                    Ok(r) => Some(r),
                    Err(e) => {
                        tracing::warn!(hook = %cfg.event, "invalid hook matcher `{m}`: {e}");
                        continue;
                    }
                },
                _ => None,
            };
            hooks.push(CompiledHook { cfg, matcher });
        }
        Self { hooks, workspace }
    }

    pub fn is_empty(&self) -> bool {
        self.hooks.is_empty()
    }

    pub fn count(&self, event: &str) -> usize {
        self.hooks.iter().filter(|h| h.cfg.event == event).count()
    }

    /// Run all hooks for `event`. `fields` must be a JSON object; session
    /// metadata fields are added automatically.
    pub async fn run(&self, event: &str, session_id: &SessionId, mut fields: Value) -> HookResult {
        let mut result = HookResult::default();
        if self.hooks.is_empty() {
            return result;
        }
        if !fields.is_object() {
            fields = json!({});
        }
        let obj = fields.as_object_mut().unwrap();
        obj.insert("hook_event_name".into(), json!(event));
        obj.insert("session_id".into(), json!(session_id.as_str()));
        obj.insert("cwd".into(), json!(self.workspace.to_string_lossy()));
        obj.insert("workspace".into(), json!(self.workspace.to_string_lossy()));
        let payload = Value::Object(obj.clone());

        for hook in self.hooks.iter().filter(|h| h.cfg.event == event) {
            if let Some(re) = &hook.matcher {
                let subject = payload
                    .get("tool_name")
                    .and_then(|v| v.as_str())
                    .unwrap_or(event);
                if !re.is_match(subject) {
                    continue;
                }
            }
            let outcome = self.run_one(hook, &payload).await;
            let blocked = outcome.blocked;
            result.merge(outcome);
            if blocked {
                break;
            }
        }
        result
    }

    async fn run_one(&self, hook: &CompiledHook, payload: &Value) -> HookResult {
        const OUTPUT_CAP: usize = 256 * 1024;
        let mut cmd = shell_command(&hook.cfg.command);
        cmd.current_dir(&self.workspace);
        cmd.env_clear();
        for key in [
            "PATH",
            "HOME",
            "TMPDIR",
            "TEMP",
            "TMP",
            "SYSTEMROOT",
            "WINDIR",
            "COMSPEC",
            "USER",
            "LANG",
            "LC_ALL",
        ] {
            if let Ok(v) = std::env::var(key) {
                cmd.env(key, v);
            }
        }
        cmd.env("RIS_HOOK_EVENT", &hook.cfg.event);
        cmd.env(
            "RIS_WORKSPACE",
            self.workspace.to_string_lossy().to_string(),
        );
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        unsafe {
            // Hook runs in its own process group so timeouts can reap the
            // whole tree.
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return HookResult {
                    warning: Some(format!("hook `{}` failed to start: {e}", hook.cfg.event)),
                    ..Default::default()
                };
            }
        };
        let stdin_task = child.stdin.take().map(|mut stdin| {
            let data = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
            tokio::spawn(async move {
                let _ = stdin.write_all(&data).await;
                let _ = stdin.shutdown().await;
            })
        });
        let mut out_task = tokio::spawn({
            let stdout = child.stdout.take();
            async move {
                match stdout {
                    Some(s) => ris_sandbox::read_capped_checked(s, OUTPUT_CAP).await,
                    None => (Vec::new(), false, None),
                }
            }
        });
        let mut err_task = tokio::spawn({
            let stderr = child.stderr.take();
            async move {
                match stderr {
                    Some(s) => ris_sandbox::read_capped_checked(s, OUTPUT_CAP).await,
                    None => (Vec::new(), false, None),
                }
            }
        });
        let timeout = Duration::from_millis(hook.cfg.timeout_ms.clamp(50, 600_000));
        let wait_res = tokio::select! {
            biased;
            r = child.wait() => Some(r),
            _ = tokio::time::sleep(timeout) => None,
        };
        let timed_out = wait_res.is_none();
        if timed_out {
            kill_process_group(child.id());
            let _ = tokio::time::timeout(Duration::from_secs(2), child.wait()).await;
        }
        if let Some(task) = &stdin_task {
            task.abort();
        }
        let read_both = async {
            let a = (&mut out_task).await;
            let b = (&mut err_task).await;
            (a, b)
        };
        let ((out_buf, out_trunc, out_err), (err_buf, err_trunc, err_err)) =
            match tokio::time::timeout(Duration::from_secs(2), read_both).await {
                Ok((a, b)) => (
                    a.unwrap_or((Vec::new(), true, Some("stdout reader task failed".into()))),
                    b.unwrap_or((Vec::new(), true, Some("stderr reader task failed".into()))),
                ),
                Err(_) => {
                    out_task.abort();
                    err_task.abort();
                    let _ = out_task.await;
                    let _ = err_task.await;
                    (
                        (Vec::new(), true, Some("output reader timed out".into())),
                        (Vec::new(), true, Some("output reader timed out".into())),
                    )
                }
            };
        if let Some(task) = stdin_task {
            let _ = task.await;
        }
        if timed_out {
            return HookResult {
                warning: Some(format!(
                    "hook `{}` timed out after {}ms",
                    hook.cfg.event, hook.cfg.timeout_ms
                )),
                ..Default::default()
            };
        }
        let status = match wait_res.unwrap() {
            Ok(s) => s,
            Err(e) => {
                return HookResult {
                    warning: Some(format!("hook `{}` failed: {e}", hook.cfg.event)),
                    ..Default::default()
                };
            }
        };
        let read_error = [out_err, err_err]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join("; ");
        let stdout = String::from_utf8_lossy(&out_buf).trim().to_string();
        let stderr = String::from_utf8_lossy(&err_buf).trim().to_string();
        let code = status.code();
        let truncated = out_trunc || err_trunc;

        if code == Some(2) {
            let reason = if !stderr.is_empty() {
                stderr
            } else if !stdout.is_empty() {
                stdout
            } else {
                "blocked by hook".into()
            };
            return HookResult {
                blocked: true,
                reason: Some(reason),
                ..Default::default()
            };
        }
        if code != Some(0) {
            return HookResult {
                warning: Some(format!(
                    "hook `{}` exited with {:?}{}",
                    hook.cfg.event,
                    code,
                    if stderr.is_empty() {
                        String::new()
                    } else {
                        format!(": {}", ris_protocol::truncate_chars(&stderr, 200))
                    }
                )),
                ..Default::default()
            };
        }
        if let Some(err) = (!read_error.is_empty()).then_some(read_error) {
            return HookResult {
                warning: Some(format!(
                    "hook `{}` output read failed: {}",
                    hook.cfg.event,
                    ris_protocol::truncate_chars(&err, 200)
                )),
                ..Default::default()
            };
        }
        if truncated {
            return HookResult {
                warning: Some(format!(
                    "hook `{}` output exceeded {OUTPUT_CAP} bytes and was truncated",
                    hook.cfg.event
                )),
                ..Default::default()
            };
        }
        // Exit 0: optionally parse structured stdout.
        if stdout.starts_with('{')
            && let Ok(v) = serde_json::from_str::<Value>(&stdout)
        {
            let decision = v.get("decision").and_then(|d| d.as_str()).unwrap_or("");
            if decision == "block" || decision == "deny" {
                let reason = v
                    .get("reason")
                    .and_then(|r| r.as_str())
                    .unwrap_or("blocked by hook")
                    .to_string();
                return HookResult {
                    blocked: true,
                    reason: Some(reason),
                    ..Default::default()
                };
            }
            let context = v
                .get("additional_context")
                .or_else(|| v.get("additionalContext"))
                .and_then(|c| c.as_str())
                .map(|s| s.to_string());
            return HookResult {
                additional_context: context,
                ..Default::default()
            };
        }
        HookResult::default()
    }
}

#[cfg(unix)]
fn kill_process_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        let pgid = pid as i32;
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
            libc::kill(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
fn kill_process_group(pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn shell_command(command: &str) -> tokio::process::Command {
    #[cfg(windows)]
    {
        let mut c = tokio::process::Command::new("cmd.exe");
        c.args(["/C", command]);
        c
    }
    #[cfg(not(windows))]
    {
        let mut c = tokio::process::Command::new("/bin/sh");
        c.args(["-c", command]);
        c
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(event: &str, matcher: Option<&str>, command: &str, timeout_ms: u64) -> HookConfig {
        HookConfig {
            event: event.into(),
            matcher: matcher.map(str::to_string),
            command: command.into(),
            timeout_ms,
        }
    }

    #[tokio::test]
    async fn blocks_via_json_and_injects_context() {
        let ws = tempfile::tempdir().unwrap();
        let engine = HookEngine::new(
            vec![
                cfg(
                    "pre_tool_use",
                    Some("shell"),
                    r#"printf '{"decision":"block","reason":"no shell here"}'"#,
                    2000,
                ),
                cfg(
                    "user_prompt_submit",
                    None,
                    r#"printf '{"additional_context":"remember the style guide"}'"#,
                    2000,
                ),
            ],
            ws.path(),
        );
        let sid = SessionId::parse("sess_test").unwrap();
        let res = engine
            .run(
                "pre_tool_use",
                &sid,
                json!({"tool_name":"shell","tool_input":{"command":"ls"}}),
            )
            .await;
        assert!(res.blocked);
        assert_eq!(res.reason.as_deref(), Some("no shell here"));

        // Matcher excludes non-matching tools.
        let res = engine
            .run("pre_tool_use", &sid, json!({"tool_name":"read"}))
            .await;
        assert!(!res.blocked);

        let res = engine
            .run("user_prompt_submit", &sid, json!({"prompt":"hi"}))
            .await;
        assert!(!res.blocked);
        assert_eq!(
            res.additional_context.as_deref(),
            Some("remember the style guide")
        );
    }

    #[tokio::test]
    async fn exit_code_two_blocks_and_timeout_warns() {
        let ws = tempfile::tempdir().unwrap();
        let engine = HookEngine::new(
            vec![
                cfg("stop", None, "echo 'not done yet' >&2; exit 2", 2000),
                cfg("post_tool_use", None, "sleep 10", 100),
            ],
            ws.path(),
        );
        let sid = SessionId::parse("sess_test").unwrap();
        let res = engine.run("stop", &sid, json!({})).await;
        assert!(res.blocked);
        assert_eq!(res.reason.as_deref(), Some("not done yet"));
        let res = engine
            .run("post_tool_use", &sid, json!({"tool_name":"read"}))
            .await;
        assert!(!res.blocked);
        assert!(res.warning.as_deref().unwrap_or("").contains("timed out"));
    }

    #[tokio::test]
    async fn stdin_carries_event_payload() {
        let ws = tempfile::tempdir().unwrap();
        let engine = HookEngine::new(
            vec![cfg(
                "pre_tool_use",
                None,
                "grep -q '\"tool_name\":\"shell\"' && printf '{\"decision\":\"block\",\"reason\":\"saw shell\"}'",
                2000,
            )],
            ws.path(),
        );
        let sid = SessionId::parse("sess_x").unwrap();
        let res = engine
            .run(
                "pre_tool_use",
                &sid,
                json!({"tool_name":"shell","tool_input":{"command":"echo hi"}}),
            )
            .await;
        assert!(res.blocked);
        assert_eq!(res.reason.as_deref(), Some("saw shell"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn caps_output_and_reaps_timed_out_process_tree() {
        let ws = tempfile::tempdir().unwrap();
        let engine = HookEngine::new(
            vec![
                cfg(
                    "post_tool_use",
                    None,
                    "head -c 400000 /dev/zero | tr '\\0' a",
                    5000,
                ),
                cfg("stop", None, "(sleep 20) & sleep 20", 100),
            ],
            ws.path(),
        );
        let sid = SessionId::parse("sess_test").unwrap();
        let res = engine
            .run("post_tool_use", &sid, json!({"tool_name": "read"}))
            .await;
        assert!(
            res.warning.as_deref().unwrap_or("").contains("truncated"),
            "{res:?}"
        );
        let started = std::time::Instant::now();
        let res = engine.run("stop", &sid, json!({})).await;
        assert!(res.warning.as_deref().unwrap_or("").contains("timed out"));
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "timed out hook must return promptly: {:?}",
            started.elapsed()
        );
    }
}
