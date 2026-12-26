use super::SandboxError;
use super::policy::SandboxPolicy;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

const DEFAULT_TIMEOUT_MS: u64 = 120_000;
const MAX_TIMEOUT_MS: u64 = 600_000;
const DEFAULT_OUTPUT_CAP: usize = 4 * 1024 * 1024;
const BG_BUFFER_CAP: usize = 2 * 1024 * 1024;

/// Provider API keys and Ris auth tokens stripped from child process environments
/// by default on Unix, macOS, and Windows.
const STRIPPED_SECRET_ENV_KEYS: &[&str] = &[
    "OPENAI_API_KEY",
    "ANTHROPIC_API_KEY",
    "ANTHROPIC_AUTH_TOKEN",
    "CLAUDE_API_KEY",
    "DEEPSEEK_API_KEY",
    "GEMINI_API_KEY",
    "GOOGLE_API_KEY",
    "GOOGLE_GENERATIVE_AI_API_KEY",
    "OPENROUTER_API_KEY",
    "XAI_API_KEY",
    "MOONSHOT_API_KEY",
    "KIMI_API_KEY",
    "GROQ_API_KEY",
    "MISTRAL_API_KEY",
    "TOGETHER_API_KEY",
    "FIREWORKS_API_KEY",
    "PERPLEXITY_API_KEY",
    "COHERE_API_KEY",
    "CEREBRAS_API_KEY",
    "SILICONFLOW_API_KEY",
    "DASHSCOPE_API_KEY",
    "ZHIPU_API_KEY",
    "MINIMAX_API_KEY",
    "ARK_API_KEY",
    "AZURE_OPENAI_API_KEY",
    "RIS_API_KEY",
    "RIS_TOKEN",
    "RIS_SERVER_TOKEN",
];

pub fn is_stripped_secret_env(key: &str) -> bool {
    STRIPPED_SECRET_ENV_KEYS
        .iter()
        .any(|secret| key.eq_ignore_ascii_case(secret))
}

#[derive(Clone, Debug, Default)]
pub struct ExecRequest {
    pub pty: bool,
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
    /// Non-empty when reading stdout/stderr failed (distinct from truncation).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_error: Option<String>,
    pub duration_ms: u64,
}

impl ExecOutput {
    pub fn success(&self) -> bool {
        self.exit_code == Some(0) && !self.timed_out && !self.cancelled
    }
}

/// Read a stream to EOF, storing at most `cap` bytes, discarding the rest while
/// draining so the child never blocks on a full pipe.
///
/// Returns `(bytes, truncated, read_error)`; `read_error` distinguishes a
/// failed read from intentional truncation.
pub async fn read_capped_checked<R: AsyncRead + Unpin>(
    mut reader: R,
    cap: usize,
) -> (Vec<u8>, bool, Option<String>) {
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
            Err(e) => return (out, truncated, Some(e.to_string())),
        }
    }
    (out, truncated, None)
}

/// Backwards-compatible wrapper returning `(bytes, truncated)`.
pub async fn read_capped<R: AsyncRead + Unpin>(reader: R, cap: usize) -> (Vec<u8>, bool) {
    let (out, truncated, _) = read_capped_checked(reader, cap).await;
    (out, truncated)
}

fn build_tokio_command(
    request: &ExecRequest,
    policy: &SandboxPolicy,
    launcher: Option<(&str, Vec<String>)>,
    default_env: &[(&str, String)],
) -> tokio::process::Command {
    let mut cmd = tokio::process::Command::new(request.program.clone());
    #[cfg(windows)]
    {
        if request.program.eq_ignore_ascii_case("cmd.exe")
            && request.args.len() == 2
            && request.args[0].eq_ignore_ascii_case("/C")
        {
            // cmd.exe /C parses its own command line and does NOT unescape MSVC
            // CRT `\"` / `\\` quoting; pass the command verbatim via raw_arg.
            cmd.arg("/C");
            cmd.raw_arg(&request.args[1]);
        } else {
            cmd.args(&request.args);
        }
    }
    #[cfg(not(windows))]
    {
        cmd.args(&request.args);
    }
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
    #[cfg(windows)]
    let cwd = strip_windows_verbatim_path(&cwd);
    cmd.current_dir(&cwd);
    if request.clear_env {
        cmd.env_clear();
    } else {
        // Strip provider API keys and secret tokens from inherited child environment.
        for (k, _) in std::env::vars_os() {
            if let Some(ks) = k.to_str()
                && is_stripped_secret_env(ks)
            {
                cmd.env_remove(&k);
            }
        }
    }
    for (k, v) in default_env {
        if !request.env.iter().any(|(rk, _)| rk.eq_ignore_ascii_case(k)) {
            cmd.env(k, v);
        }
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
    cmd
}

/// Run a process, optionally wrapped by a sandbox launcher prefix
/// (`(program, leading_args)` prepended before the actual command).
pub(crate) async fn run_process(
    request: &ExecRequest,
    policy: &SandboxPolicy,
    launcher: Option<(&str, Vec<String>)>,
    cancel: Option<CancellationToken>,
) -> Result<ExecOutput, SandboxError> {
    run_process_with_env(request, policy, launcher, &[], cancel).await
}

pub(crate) async fn run_process_with_env(
    request: &ExecRequest,
    policy: &SandboxPolicy,
    launcher: Option<(&str, Vec<String>)>,
    default_env: &[(&str, String)],
    cancel: Option<CancellationToken>,
) -> Result<ExecOutput, SandboxError> {
    let started = Instant::now();
    let mut cmd = build_tokio_command(request, policy, launcher, default_env);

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
    let mut out_task = tokio::spawn({
        let stdout = child.stdout.take();
        async move {
            match stdout {
                Some(s) => read_capped_checked(s, cap).await,
                None => (Vec::new(), false, None),
            }
        }
    });
    let mut err_task = tokio::spawn({
        let stderr = child.stderr.take();
        async move {
            match stderr {
                Some(s) => read_capped_checked(s, cap).await,
                None => (Vec::new(), false, None),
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
                // Explicitly reap with a bound; dropping the wait future and
                // child applies kill_on_drop if the process refuses to exit.
                match tokio::time::timeout(Duration::from_secs(2), &mut wait).await {
                    Ok(r) => r.ok(),
                    Err(_) => None,
                }
            }
            _ = &mut cancel_fut => {
                cancelled = true;
                kill_tree(pid).await;
                match tokio::time::timeout(Duration::from_secs(2), &mut wait).await {
                    Ok(r) => r.ok(),
                    Err(_) => None,
                }
            }
        }
    };

    let read_both = async {
        let a = (&mut out_task).await;
        let b = (&mut err_task).await;
        (a, b)
    };
    let ((stdout_buf, t1, e1), (stderr_buf, t2, e2)) =
        match tokio::time::timeout(Duration::from_secs(3), read_both).await {
            Ok((a, b)) => (
                a.unwrap_or((Vec::new(), true, Some("stdout reader task failed".into()))),
                b.unwrap_or((Vec::new(), true, Some("stderr reader task failed".into()))),
            ),
            Err(_) => {
                // Descendants may still hold the pipes open: abort and reap
                // the reader tasks instead of detaching them.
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
    let read_error = match (e1, e2) {
        (None, None) => None,
        (a, b) => Some([a, b].into_iter().flatten().collect::<Vec<_>>().join("; ")),
    };

    let exit_code = status.and_then(|s| s.code());
    Ok(ExecOutput {
        exit_code,
        stdout: String::from_utf8_lossy(&stdout_buf).into_owned(),
        stderr: String::from_utf8_lossy(&stderr_buf).into_owned(),
        timed_out,
        cancelled,
        truncated: t1 || t2,
        read_error,
        duration_ms: started.elapsed().as_millis() as u64,
    })
}

// ---------------------------------------------------------------------------
// Background processes
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct BgOutputSnapshot {
    pub running: bool,
    pub exit_code: Option<i32>,
    pub killed: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub duration_ms: u64,
}

struct StreamRing {
    buf: Vec<u8>,
    /// Absolute byte offset corresponding to `buf[0]`.
    base_offset: usize,
    /// Current consumer cursor (absolute offset).
    read_cursor: usize,
    truncated: bool,
}

impl StreamRing {
    fn new() -> Self {
        Self {
            buf: Vec::new(),
            base_offset: 0,
            read_cursor: 0,
            truncated: false,
        }
    }

    fn push(&mut self, chunk: &[u8]) {
        if chunk.is_empty() {
            return;
        }
        if chunk.len() >= BG_BUFFER_CAP {
            let drop_before = chunk.len() - BG_BUFFER_CAP;
            self.base_offset += self.buf.len() + drop_before;
            self.buf.clear();
            self.buf.extend_from_slice(&chunk[drop_before..]);
            self.truncated = true;
        } else {
            if self.buf.len() + chunk.len() > BG_BUFFER_CAP {
                let overflow = self.buf.len() + chunk.len() - BG_BUFFER_CAP;
                self.buf.drain(..overflow);
                self.base_offset += overflow;
                self.truncated = true;
            }
            self.buf.extend_from_slice(chunk);
        }
        if self.read_cursor < self.base_offset {
            self.read_cursor = self.base_offset;
        }
    }

    fn has_unread(&self) -> bool {
        self.read_cursor < self.base_offset + self.buf.len()
    }

    fn take_string(&mut self, from_start: bool) -> String {
        let start_abs = if from_start {
            self.base_offset
        } else {
            self.read_cursor.max(self.base_offset)
        };
        let rel_start = start_abs
            .saturating_sub(self.base_offset)
            .min(self.buf.len());
        self.read_cursor = self.base_offset + self.buf.len();
        String::from_utf8_lossy(&self.buf[rel_start..]).into_owned()
    }
}

struct BgState {
    stdout: StreamRing,
    stderr: StreamRing,
    finished: bool,
    killed: bool,
    exit_code: Option<i32>,
    started: Instant,
    finished_at: Option<Instant>,
}

pub struct BackgroundProcess {
    #[cfg(unix)]
    terminal: Option<super::pty::Master>,
    pid: Option<u32>,
    state: Arc<Mutex<BgState>>,
    notify: Arc<Notify>,
    cancel: CancellationToken,
}

impl BackgroundProcess {
    #[cfg(unix)]
    pub(crate) async fn write_terminal(&self, bytes: &[u8]) -> Result<(), String> {
        let master = self.terminal.as_ref().ok_or("not a PTY task")?;
        if !self.is_running() {
            return Err("terminal closed".into());
        }
        tokio::time::timeout(Duration::from_secs(3), super::pty::write(master, bytes))
            .await
            .map_err(|_| "terminal input timed out; input may have been partially delivered")?
            .map_err(|e| e.to_string())
    }
    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_running(&self) -> bool {
        !self.state.lock().unwrap().finished
    }

    pub fn snapshot(&self, from_start: bool) -> BgOutputSnapshot {
        let mut st = self.state.lock().unwrap();
        let stdout = st.stdout.take_string(from_start);
        let stderr = st.stderr.take_string(from_start);
        let truncated = st.stdout.truncated || st.stderr.truncated;
        let elapsed = st
            .finished_at
            .unwrap_or_else(Instant::now)
            .saturating_duration_since(st.started)
            .as_millis() as u64;
        BgOutputSnapshot {
            running: !st.finished,
            exit_code: st.exit_code,
            killed: st.killed,
            stdout,
            stderr,
            truncated,
            duration_ms: elapsed,
        }
    }

    pub async fn wait_and_snapshot(&self, wait_ms: u64, from_start: bool) -> BgOutputSnapshot {
        if wait_ms > 0 {
            let deadline = Instant::now() + Duration::from_millis(wait_ms);
            loop {
                let notified = self.notify.notified();
                {
                    let st = self.state.lock().unwrap();
                    if st.finished
                        || (!from_start && (st.stdout.has_unread() || st.stderr.has_unread()))
                    {
                        break;
                    }
                }
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                if tokio::time::timeout(deadline - now, notified)
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        self.snapshot(from_start)
    }

    pub async fn kill(&self) {
        {
            let mut st = self.state.lock().unwrap();
            if st.finished {
                return;
            }
            st.killed = true;
        }
        self.cancel.cancel();
        kill_tree(self.pid).await;
        // Wait briefly for reaper task to record terminal status.
        let _ = tokio::time::timeout(Duration::from_millis(500), async {
            loop {
                let notified = self.notify.notified();
                if self.state.lock().unwrap().finished {
                    break;
                }
                notified.await;
            }
        })
        .await;
    }
}

impl Drop for BackgroundProcess {
    fn drop(&mut self) {
        self.cancel.cancel();
        let should_kill = !self.state.lock().unwrap().finished;
        if should_kill {
            kill_tree_sync(self.pid);
        }
    }
}

pub(crate) async fn spawn_background_with_env(
    request: &ExecRequest,
    policy: &SandboxPolicy,
    launcher: Option<(&str, Vec<String>)>,
    default_env: &[(&str, String)],
) -> Result<BackgroundProcess, SandboxError> {
    let mut cmd = build_tokio_command(request, policy, launcher, default_env);
    #[cfg(unix)]
    let terminal = if request.pty {
        Some(super::pty::attach(&mut cmd).map_err(|e| SandboxError::Spawn(format!("PTY: {e}")))?)
    } else {
        None
    };
    #[cfg(not(unix))]
    if request.pty {
        return Err(SandboxError::Spawn("PTY requires Unix".into()));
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

    let state = Arc::new(Mutex::new(BgState {
        stdout: StreamRing::new(),
        stderr: StreamRing::new(),
        finished: false,
        killed: false,
        exit_code: None,
        started: Instant::now(),
        finished_at: None,
    }));
    let notify = Arc::new(Notify::new());
    let cancel = CancellationToken::new();

    #[cfg(unix)]
    if let Some(master) = terminal.clone() {
        let state = state.clone();
        let notify = notify.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut buf = [0; 8192];
            loop {
                tokio::select! {
                    _=cancel.cancelled()=>break,
                    result=super::pty::read(&master,&mut buf)=>match result{
                        Ok(0)|Err(_)=>break,
                        Ok(n)=>{state.lock().unwrap().stdout.push(&buf[..n]);notify.notify_waiters();}
                    }
                }
            }
        });
    }
    if let Some(mut stdout) = child.stdout.take() {
        let state = state.clone();
        let notify = notify.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = stdout.read(&mut buf) => match r {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            state.lock().unwrap().stdout.push(&buf[..n]);
                            notify.notify_waiters();
                        }
                    }
                }
            }
        });
    }
    if let Some(mut stderr) = child.stderr.take() {
        let state = state.clone();
        let notify = notify.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            loop {
                tokio::select! {
                    _ = cancel.cancelled() => break,
                    r = stderr.read(&mut buf) => match r {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            state.lock().unwrap().stderr.push(&buf[..n]);
                            notify.notify_waiters();
                        }
                    }
                }
            }
        });
    }

    {
        let state = state.clone();
        let notify = notify.clone();
        let cancel = cancel.clone();
        tokio::spawn(async move {
            let status = tokio::select! {
                res = child.wait() => res.ok(),
                _ = cancel.cancelled() => {
                    kill_tree(pid).await;
                    tokio::time::timeout(Duration::from_secs(2), child.wait())
                        .await
                        .ok()
                        .and_then(|r| r.ok())
                }
            };
            {
                let mut st = state.lock().unwrap();
                st.exit_code = status.and_then(|s| s.code());
                st.finished = true;
                st.finished_at = Some(Instant::now());
            }
            notify.notify_waiters();
        });
    }

    Ok(BackgroundProcess {
        #[cfg(unix)]
        terminal,
        pid,
        state,
        notify,
        cancel,
    })
}

#[cfg(unix)]
fn kill_tree_sync(pid: Option<u32>) {
    if let Some(pid) = pid {
        let pgid = pid as i32;
        unsafe {
            libc::kill(-pgid, libc::SIGKILL);
            libc::kill(pgid, libc::SIGKILL);
        }
    }
}

#[cfg(windows)]
fn kill_tree_sync(pid: Option<u32>) {
    if let Some(pid) = pid {
        let _ = std::process::Command::new("taskkill")
            .args(["/PID", &pid.to_string(), "/T", "/F"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

#[cfg(unix)]
async fn kill_tree(pid: Option<u32>) {
    if let Some(pid) = pid {
        kill_tree_sync(Some(pid));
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

/// Strip the Windows verbatim path prefix (`\\?\`) so child tools (`cmd.exe`,
/// `ast-grep`, `agent-browser`) accept normalized paths without UNC errors.
pub fn strip_windows_verbatim_path(path: &std::path::Path) -> PathBuf {
    #[cfg(windows)]
    {
        let raw = path.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
            PathBuf::from(format!(r"\\{rest}"))
        } else if let Some(rest) = raw.strip_prefix(r"\\?\") {
            PathBuf::from(rest)
        } else {
            path.to_path_buf()
        }
    }
    #[cfg(not(windows))]
    {
        path.to_path_buf()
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
    async fn strips_provider_api_keys_from_child_environment() {
        assert!(is_stripped_secret_env("OPENAI_API_KEY"));
        assert!(is_stripped_secret_env("openai_api_key"));
        assert!(is_stripped_secret_env("ANTHROPIC_API_KEY"));
        assert!(is_stripped_secret_env("GEMINI_API_KEY"));
        assert!(is_stripped_secret_env("DEEPSEEK_API_KEY"));
        assert!(is_stripped_secret_env("OPENROUTER_API_KEY"));
        assert!(is_stripped_secret_env("XAI_API_KEY"));
        assert!(is_stripped_secret_env("MOONSHOT_API_KEY"));
        assert!(is_stripped_secret_env("RIS_API_KEY"));
        assert!(is_stripped_secret_env("RIS_SERVER_TOKEN"));
        assert!(!is_stripped_secret_env("PATH"));
        assert!(!is_stripped_secret_env("RIS_WORKSPACE"));

        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::danger_full_access(dir.path());
        // Spawn a parent shell with secret env vars set, which in turn runs our test binary?
        // Even simpler: verify `build_tokio_command` env overrides remove keys present in std::env,
        // and verify explicit `request.env` still passes non-secret variables cleanly.
        unsafe {
            std::env::set_var("OPENAI_API_KEY", "sk-should-never-leak-to-child");
            std::env::set_var("ANTHROPIC_API_KEY", "sk-ant-should-never-leak");
            std::env::set_var("RIS_API_KEY", "ris-secret-should-never-leak");
        }
        let req = ExecRequest::new("/bin/sh")
            .args([
                "-c",
                "printf '%s|%s|%s|%s' \"$OPENAI_API_KEY\" \"$ANTHROPIC_API_KEY\" \"$RIS_API_KEY\" \"$SAFE_VAR\"",
            ])
            .env("SAFE_VAR", "kept");
        let out = run_process(&req, &policy, None, None).await.unwrap();
        unsafe {
            std::env::remove_var("OPENAI_API_KEY");
            std::env::remove_var("ANTHROPIC_API_KEY");
            std::env::remove_var("RIS_API_KEY");
        }
        assert_eq!(out.stdout, "|||kept");
    }

    #[tokio::test]
    async fn background_process_streams_incrementally_and_kills_tree() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::danger_full_access(dir.path());
        let req =
            ExecRequest::new("/bin/sh").args(["-c", "echo line1; sleep 0.2; echo line2; sleep 10"]);
        let bg = spawn_background_with_env(&req, &policy, None, &[])
            .await
            .unwrap();
        let snap1 = bg.wait_and_snapshot(1500, false).await;
        assert!(snap1.running);
        assert!(snap1.stdout.contains("line1"), "snap1: {snap1:?}");

        let snap2 = bg.wait_and_snapshot(1500, false).await;
        // Incremental read does not repeat line1 if line2 arrived separately; full read has both.
        let full = bg.snapshot(true);
        assert!(
            full.stdout.contains("line1") && full.stdout.contains("line2"),
            "full: {full:?}"
        );
        let _ = snap2;

        bg.kill().await;
        assert!(!bg.is_running());
        let final_snap = bg.snapshot(false);
        assert!(final_snap.killed);
        assert!(!final_snap.running);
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
        let ready = dir.path().join("ready.txt");
        let pid_file = dir.path().join("child.pid");
        let ready_for_task = ready.clone();
        let cancel_task = tokio::spawn(async move {
            let started = Instant::now();
            while !ready_for_task.exists() {
                if started.elapsed() > Duration::from_secs(2) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            t2.cancel();
        });
        let req = ExecRequest::new("/bin/sh").args([
            "-c",
            "echo $$ > child.pid; echo ready > ready.txt; sleep 20",
        ]);
        let out = run_process(&req, &policy, None, Some(tok)).await.unwrap();
        cancel_task.await.unwrap();
        assert!(ready.exists(), "child must be running before cancel");
        assert!(out.cancelled);
        assert!(
            out.duration_ms < 4000,
            "cancel should be prompt: {}ms",
            out.duration_ms
        );
        #[cfg(unix)]
        {
            if let Ok(pid_s) = std::fs::read_to_string(&pid_file) {
                let pid: i32 = pid_s.trim().parse().unwrap();
                let gone = Instant::now();
                loop {
                    let alive = unsafe { libc::kill(pid, 0) } == 0;
                    if !alive {
                        break;
                    }
                    assert!(
                        gone.elapsed() < Duration::from_secs(2),
                        "cancelled child {pid} still alive"
                    );
                    tokio::time::sleep(Duration::from_millis(20)).await;
                }
            }
        }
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

    #[tokio::test]
    async fn read_capped_checked_distinguishes_read_errors_from_truncation() {
        struct FailingReader;
        impl AsyncRead for FailingReader {
            fn poll_read(
                self: std::pin::Pin<&mut Self>,
                _cx: &mut std::task::Context<'_>,
                _buf: &mut tokio::io::ReadBuf<'_>,
            ) -> std::task::Poll<std::io::Result<()>> {
                std::task::Poll::Ready(Err(std::io::Error::other("boom")))
            }
        }
        let (data, truncated, err) = read_capped_checked(FailingReader, 16).await;
        assert!(data.is_empty());
        assert!(!truncated);
        assert!(err.as_deref().unwrap_or("").contains("boom"));
    }

    #[tokio::test]
    async fn timeout_reaps_descendants_holding_pipes() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::danger_full_access(dir.path());
        let req = ExecRequest::new("/bin/sh")
            .args(["-c", "(sleep 20) & sleep 20"])
            .timeout_ms(80);
        let started = Instant::now();
        let out = run_process(&req, &policy, None, None).await.unwrap();
        assert!(out.timed_out);
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "elapsed {:?}",
            started.elapsed()
        );
    }
}

#[cfg(all(test, unix))]
#[tokio::test]
async fn terminal_roundtrip() {
    let ws = tempfile::tempdir().unwrap();
    let mut req = ExecRequest::new("/bin/sh").args([
        "-c",
        "test -t 0 && test -t 1 && echo READY && read word && echo GOT-$word && sleep 5",
    ]);
    req.pty = true;
    let bg = spawn_background_with_env(
        &req,
        &SandboxPolicy::danger_full_access(ws.path()),
        None,
        &[],
    )
    .await
    .unwrap();
    assert!(
        bg.wait_and_snapshot(1500, false)
            .await
            .stdout
            .contains("READY")
    );
    bg.write_terminal(b"hello\n").await.unwrap();
    for _ in 0..8 {
        bg.wait_and_snapshot(200, false).await;
        if bg.snapshot(true).stdout.contains("GOT-hello") {
            break;
        }
    }
    assert!(bg.snapshot(true).stdout.contains("GOT-hello"));
    bg.kill().await;
    assert!(!bg.is_running());
}
