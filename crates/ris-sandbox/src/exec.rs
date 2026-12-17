use crate::SandboxError;
use crate::policy::{SandboxMode, SandboxPolicy};
use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_OUTPUT_CAP: usize = 4 * 1024 * 1024;

#[derive(Clone, Debug, Default)]
pub struct ExecRequest {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    /// Unix only: replace the inherited environment entirely.
    pub clear_env: bool,
    pub timeout_ms: Option<u64>,
    pub stdin: Option<String>,
    pub max_output_bytes: Option<usize>,
}

impl ExecRequest {
    pub fn new(program: impl Into<String>) -> Self {
        Self {
            program: program.into(),
            ..Default::default()
        }
    }

    pub fn arg(mut self, arg: impl Into<String>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn env(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((key.into(), value.into()));
        self
    }

    pub fn timeout_ms(mut self, ms: u64) -> Self {
        self.timeout_ms = Some(ms);
        self
    }

    pub fn stdin(mut self, stdin: impl Into<String>) -> Self {
        self.stdin = Some(stdin.into());
        self
    }

    pub fn max_output_bytes(mut self, max: usize) -> Self {
        self.max_output_bytes = Some(max);
        self
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ExecOutput {
    /// `None` when the process was terminated by a signal or never produced a code.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub cancelled: bool,
    pub truncated: bool,
    pub duration_ms: u64,
}

impl ExecOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && !self.cancelled
    }
}

/// Read a stream to EOF, storing at most `cap` bytes, discarding the rest while
/// draining so the child never blocks on a full pipe.
pub async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, cap: usize) -> (Vec<u8>, bool) {
    let mut buf = vec![0u8; 8192];
    let mut out: Vec<u8> = Vec::new();
    let mut truncated = false;
    loop {
        match reader.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < cap {
                    let take = (cap - out.len()).min(n);
                    out.extend_from_slice(&buf[..take]);
                    if take < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(_) => break,
        }
    }
    (out, truncated)
}

/// Run a process, optionally wrapped by a sandbox launcher prefix
/// (`(program, leading_args)` prepended before the actual command).
pub async fn run_process(
    request: &ExecRequest,
    policy: &SandboxPolicy,
    launcher: Option<(&str, Vec<String>)>,
    cancel: Option<CancellationToken>,
) -> Result<ExecOutput, SandboxError> {
    let started = Instant::now();
    let mut cmd = tokio::process::Command::new(request.program.clone());
    cmd.args(&request.args);
    if let Some((program, args)) = launcher {
        let mut wrapped = tokio::process::Command::new(program);
        wrapped.args(&args);
        wrapped.arg(&request.program).args(&request.args);
        cmd = wrapped;
    }
    let cwd = request
        .cwd
        .clone()
        .unwrap_or_else(|| policy.workspace.clone());
    cmd.current_dir(&cwd);
    if request.clear_env {
        cmd.env_clear();
    }
    for (k, v) in &request.env {
        cmd.env(k, v);
    }
    cmd.stdin(if request.stdin.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    #[cfg(unix)]
    {
        // New session so the child becomes its own process-group leader; this
        // lets us terminate the whole tree on timeout/cancel.
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| SandboxError::Spawn(format!("{}: {e}", request.program)))?;
    let pid = child.id();

    if let Some(stdin_text) = &request.stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        let data = stdin_text.clone().into_bytes();
        tokio::spawn(async move {
            let _ = stdin.write_all(&data).await;
            let _ = stdin.shutdown().await;
        });
    }

    let cap = request.max_output_bytes.unwrap_or(DEFAULT_OUTPUT_CAP);
    let out_task = tokio::spawn({
        let stdout = child.stdout.take();
        async move {
            match stdout {
                Some(s) => read_capped(s, cap).await,
                None => (Vec::new(), false),
            }
        }
    });
    let err_task = tokio::spawn({
        let stderr = child.stderr.take();
        async move {
            match stderr {
                Some(s) => read_capped(s, cap).await,
                None => (Vec::new(), false),
            }
        }
    });

    let timeout_ms = request
        .timeout_ms
        .unwrap_or(DEFAULT_TIMEOUT_MS)
        .clamp(1, MAX_TIMEOUT_MS);
    let mut timed_out = false;
    let mut cancelled = false;
    let deadline = tokio::time::sleep(Duration::from_millis(timeout_ms));
    tokio::pin!(deadline);

    let status = {
        let wait = child.wait();
        tokio::pin!(wait);
        let cancel_fut = async {
            match &cancel {
                Some(tok) => tok.cancelled().await,
                None => std::future::pending::<()>().await,
            }
        };
        tokio::pin!(cancel_fut);
        tokio::select! {
            res = &mut wait => res.ok(),
            _ = &mut deadline => {
                timed_out = true;
                kill_tree(pid).await;
                (&mut wait).await.ok()
            }
            _ = &mut cancel_fut => {
                cancelled = true;
                kill_tree(pid).await;
                (&mut wait).await.ok()
            }
        }
    };

    let join_with_timeout = async {
        let a = out_task.await.unwrap_or((Vec::new(), false));
        let b = err_task.await.unwrap_or((Vec::new(), false));
        (a, b)
    };
    let ((stdout_buf, t1), (stderr_buf, t2)) =
        tokio::time::timeout(Duration::from_secs(3), join_with_timeout)
            .await
            .unwrap_or(((Vec::new(), true), (Vec::new(), true)));

    let exit_code = status.and_then(|s| s.code());
    Ok(ExecOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
        timed_out,
        cancelled,
        truncated: t1 || t2,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

#[cfg(unix)]
async fn kill_tree(pid: Option<u32>) {
    if let Some(pid) = pid {
        let pgid = pid as i32;
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
            libc::kill(pgid, libc::SIGKILL);
        }
        // Give the OS a moment to reap the process.
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

#[cfg(windows)]
async fn kill_tree(pid: Option<u32>) {
    if let Some(pid) = pid {
        // /T kills the process tree, /F forces termination.
        let _ = tokio::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .await;
    }
}

/// Convenience used by tools when choosing a shell for a platform.
pub fn platform_shell_command(command: &str) -> ExecRequest {
    #[cfg(windows)]
    {
        ExecRequest::new("cmd.exe").args(["/C", command])
    }
    #[cfg(not(windows))]
    {
        if std::path::Path::new("/bin/bash").exists() {
            ExecRequest::new("/bin/bash").args(["-lc", command])
        } else {
            ExecRequest::new("/bin/sh").args(["-c", command])
        }
    }
}

#[allow(dead_code)]
fn _assert_mode_used(m: SandboxMode) -> bool {
    m == SandboxMode::ReadOnly
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_capped_discards_beyond_cap() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (buf, truncated) = rt.block_on(read_capped(&b"abcdefghij"[..], 4));
        assert_eq!(buf, b"abcd");
        assert!(truncated);
    }

    #[tokio::test]
    async fn host_process_captures_output_and_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::danger_full_access(dir.path());
        let req = ExecRequest::new("/bin/sh").args(["-c", "echo out; echo err >&2; exit 3"]);
        let out = run_process(&req, &policy, None, None).await.unwrap();
        assert_eq!(out.exit_code, Some(3));
        assert_eq!(out.stdout.trim(), "out");
        assert_eq!(out.stderr.trim(), "err");
        assert!(!out.timed_out);
        assert!(!out.success());
    }

    #[tokio::test]
    async fn timeout_and_cancel_terminate_children() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::danger_full_access(dir.path());
        let req = ExecRequest::new("/bin/sh")
            .args(["-c", "sleep 5"])
            .timeout_ms(80);
        let out = run_process(&req, &policy, None, None).await.unwrap();
        assert!(out.timed_out);
        assert!(out.duration_ms < 3000);

        let tok = CancellationToken::new();
        let t2 = tok.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(60)).await;
            t2.cancel();
        });
        let req = ExecRequest::new("/bin/sh").args(["-c", "sleep 5"]);
        let out = run_process(&req, &policy, None, Some(tok)).await.unwrap();
        assert!(out.cancelled);
    }

    #[tokio::test]
    async fn stdin_is_delivered() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::danger_full_access(dir.path());
        let req = ExecRequest::new("/bin/sh")
            .args(["-c", "cat"])
            .stdin("hello-stdin");
        let out = run_process(&req, &policy, None, None).await.unwrap();
        assert_eq!(out.stdout, "hello-stdin");
    }
}
