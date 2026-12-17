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
        obj.insert("session_id".into(), json!(session_id.0));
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

        let mut child = match cmd.spawn() {
            Ok(c) => c,
            Err(e) => {
                return HookResult {
                    warning: Some(format!("hook `{}` failed to start: {e}", hook.cfg.event)),
                    ..Default::default()
                };
            }
        };
        if let Some(mut stdin) = child.stdin.take() {
            let data = serde_json::to_vec(payload).unwrap_or_else(|_| b"{}".to_vec());
            tokio::spawn(async move {
                let _ = stdin.write_all(&data).await;
                let _ = stdin.shutdown().await;
            });
        }
        let timeout = Duration::from_millis(hook.cfg.timeout_ms.clamp(50, 600_000));
        let output = match tokio::time::timeout(timeout, child.wait_with_output()).await {
            Ok(Ok(out)) => out,
            Ok(Err(e)) => {
                return HookResult {
                    warning: Some(format!("hook `{}` failed: {e}", hook.cfg.event)),
                    ..Default::default()
                };
            }
            Err(_) => {
                return HookResult {
                    warning: Some(format!(
                        "hook `{}` timed out after {}ms",
                        hook.cfg.event, hook.cfg.timeout_ms
                    )),
                    ..Default::default()
                };
            }
        };
        let stdout = String::from_utf8_lossy(&output.stdout).trim().to_string();
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        let code = output.status.code();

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
        let sid = SessionId::from("sess_test");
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
                cfg("post_tool_use", None, "sleep 1", 100),
            ],
            ws.path(),
        );
        let sid = SessionId::from("sess_test");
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
        let sid = SessionId::from("sess_x");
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
}
