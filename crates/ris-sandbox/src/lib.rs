//! Process isolation for shell execution.
//!
//! Backends:
//! - macOS: Seatbelt via `sandbox-exec` (real filesystem-write / network isolation).
//! - Linux: bubblewrap (`bwrap`) when available, otherwise a declared fallback.
//! - Windows: a deliberately simple, *not* OS-isolated version (workspace cwd,
//!   sanitized environment, timeout, process-tree kill); `SandboxInfo.enforced`
//!   reports `false` honestly.
//! - Host: no isolation (`DangerFullAccess`).

mod exec;
mod policy;

pub use exec::{ExecOutput, ExecRequest, platform_shell_command, read_capped, read_capped_checked};
pub use policy::{SandboxMode, SandboxPolicy};

use async_trait::async_trait;
#[cfg(target_os = "macos")]
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::sync::Arc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, thiserror::Error)]
pub enum SandboxError {
    #[error("failed to spawn process: {0}")]
    Spawn(String),
    #[error("sandbox error: {0}")]
    Other(String),
}

/// Honest description of what the active backend actually enforces.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SandboxInfo {
    pub backend: String,
    pub enforced: bool,
    pub detail: String,
}

#[async_trait]
pub trait Sandbox: Send + Sync {
    fn info(&self) -> SandboxInfo;
    fn policy(&self) -> &SandboxPolicy;
    async fn execute(
        &self,
        request: ExecRequest,
        cancel: Option<CancellationToken>,
    ) -> Result<ExecOutput, SandboxError>;
}

/// Build the strongest available backend for the policy.
pub fn create_sandbox(policy: SandboxPolicy) -> Arc<dyn Sandbox> {
    #[cfg(target_os = "windows")]
    {
        if policy.mode == SandboxMode::DangerFullAccess {
            Arc::new(HostSandbox::new(policy))
        } else {
            Arc::new(windows_basic::WindowsSandbox::new(policy))
        }
    }
    #[cfg(not(target_os = "windows"))]
    {
        if policy.mode == SandboxMode::DangerFullAccess {
            return Arc::new(HostSandbox::new(policy));
        }
        #[cfg(target_os = "macos")]
        {
            if Path::new("/usr/bin/sandbox-exec").exists() {
                return Arc::new(seatbelt::SeatbeltSandbox::new(policy));
            }
        }
        #[cfg(target_os = "linux")]
        {
            if which("bwrap").is_some() {
                return Arc::new(linux::BwrapSandbox::new(policy));
            }
        }
        Arc::new(HostSandbox::new(policy))
    }
}

/// Direct execution with no OS isolation (also the fallback when a backend is unavailable).
pub struct HostSandbox {
    policy: SandboxPolicy,
}

impl HostSandbox {
    pub fn new(policy: SandboxPolicy) -> Self {
        Self { policy }
    }
}

#[async_trait]
impl Sandbox for HostSandbox {
    fn info(&self) -> SandboxInfo {
        SandboxInfo {
            backend: "host".into(),
            enforced: false,
            detail: "no OS-level isolation (host execution)".into(),
        }
    }

    fn policy(&self) -> &SandboxPolicy {
        &self.policy
    }

    async fn execute(
        &self,
        request: ExecRequest,
        cancel: Option<CancellationToken>,
    ) -> Result<ExecOutput, SandboxError> {
        exec::run_process(&request, &self.policy, None, cancel).await
    }
}

#[cfg(target_os = "linux")]
fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

#[cfg(target_os = "macos")]
pub mod seatbelt {
    use super::*;

    pub struct SeatbeltSandbox {
        policy: SandboxPolicy,
    }

    impl SeatbeltSandbox {
        pub fn new(policy: SandboxPolicy) -> Self {
            Self { policy }
        }
    }

    fn sbpl_escape(path: &Path) -> String {
        path.to_string_lossy()
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
    }

    /// Per-user Darwin temporary directory (`getconf DARWIN_USER_TEMP_DIR`).
    /// `confstr` returns this independently of `TMPDIR`; tools such as `xcrun`
    /// and Apple's Python shim write their cache files there even when the
    /// process has a different `TMPDIR`.
    pub(super) fn darwin_user_temp_dir() -> Option<std::path::PathBuf> {
        // SAFETY: `confstr` is called with a null buffer first to query the
        // required size, then with a valid owned buffer of that size.
        unsafe {
            let needed = libc::confstr(libc::_CS_DARWIN_USER_TEMP_DIR, std::ptr::null_mut(), 0);
            if needed == 0 {
                return None;
            }
            let mut buf = vec![0u8; needed];
            let wrote = libc::confstr(
                libc::_CS_DARWIN_USER_TEMP_DIR,
                buf.as_mut_ptr().cast::<libc::c_char>(),
                buf.len(),
            );
            if wrote == 0 || wrote > buf.len() {
                return None;
            }
            let cstr = std::ffi::CStr::from_bytes_until_nul(&buf).ok()?;
            let text = cstr.to_string_lossy();
            let trimmed = text.trim_end_matches('/');
            if trimmed.is_empty() {
                None
            } else {
                Some(std::path::PathBuf::from(trimmed))
            }
        }
    }

    /// Generate the Seatbelt profile for a policy.
    pub fn build_profile(policy: &SandboxPolicy) -> String {
        let mut s = String::from("(version 1)\n(allow default)\n");
        if !policy.network {
            s.push_str("(deny network*)\n");
        }
        if policy.mode == SandboxMode::ReadOnly {
            s.push_str("(deny file-write*)\n");
            s.push_str("(allow file-write* (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/stdout\") (literal \"/dev/stderr\") (subpath \"/dev/fd\"))\n");
            return s;
        }
        // WorkspaceWrite: deny writes everywhere, then allow specific roots.
        s.push_str("(deny file-write*)\n");
        let mut allow = String::new();
        let workspace = policy
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| policy.workspace.clone());
        allow.push_str(&format!("(subpath \"{}\")", sbpl_escape(&workspace)));
        let raw_ws = &policy.workspace;
        if raw_ws != &workspace {
            allow.push_str(&format!(" (subpath \"{}\")", sbpl_escape(raw_ws)));
        }
        for p in &policy.extra_writable {
            let c = p.canonicalize().unwrap_or_else(|_| p.clone());
            allow.push_str(&format!(" (subpath \"{}\")", sbpl_escape(&c)));
        }
        for p in ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"] {
            allow.push_str(&format!(" (subpath \"{p}\")"));
        }
        let tmp = std::env::temp_dir();
        let tmp_c = tmp.canonicalize().unwrap_or(tmp.clone());
        allow.push_str(&format!(" (subpath \"{}\")", sbpl_escape(&tmp_c)));
        if tmp != tmp_c {
            allow.push_str(&format!(" (subpath \"{}\")", sbpl_escape(&tmp)));
        }
        // Always allow the Darwin per-user temp dir even when TMPDIR is
        // overridden (evaluators and tests often point TMPDIR at a workspace
        // cache); xcrun/Apple Python shims still use the system temp dir.
        if let Some(darwin_tmp) = darwin_user_temp_dir() {
            let darwin_c = darwin_tmp
                .canonicalize()
                .unwrap_or_else(|_| darwin_tmp.clone());
            allow.push_str(&format!(" (subpath \"{}\")", sbpl_escape(&darwin_c)));
            if darwin_c != darwin_tmp {
                allow.push_str(&format!(" (subpath \"{}\")", sbpl_escape(&darwin_tmp)));
            }
        }
        // Device sinks and file descriptors required by ordinary tools.
        allow.push_str(" (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/stdout\") (literal \"/dev/stderr\") (subpath \"/dev/fd\")");
        s.push_str(&format!("(allow file-write* {allow})\n"));
        s
    }

    #[async_trait]
    impl Sandbox for SeatbeltSandbox {
        fn info(&self) -> SandboxInfo {
            SandboxInfo {
                backend: "seatbelt".into(),
                enforced: true,
                detail: format!(
                    "sandbox-exec: mode={}, network={}",
                    self.policy.mode.as_str(),
                    if self.policy.network {
                        "allowed"
                    } else {
                        "denied"
                    }
                ),
            }
        }

        fn policy(&self) -> &SandboxPolicy {
            &self.policy
        }

        async fn execute(
            &self,
            request: ExecRequest,
            cancel: Option<CancellationToken>,
        ) -> Result<ExecOutput, SandboxError> {
            let profile = build_profile(&self.policy);
            // Pass the profile inline; no temporary file needed.
            exec::run_process(
                &request,
                &self.policy,
                Some(("sandbox-exec", vec!["-p".into(), profile, "--".into()])),
                cancel,
            )
            .await
        }
    }
}

#[cfg(target_os = "linux")]
pub mod linux {
    use super::*;

    pub struct BwrapSandbox {
        policy: SandboxPolicy,
    }

    impl BwrapSandbox {
        pub fn new(policy: SandboxPolicy) -> Self {
            Self { policy }
        }
    }

    #[async_trait]
    impl Sandbox for BwrapSandbox {
        fn info(&self) -> SandboxInfo {
            SandboxInfo {
                backend: "bwrap".into(),
                enforced: true,
                detail: format!(
                    "bubblewrap: mode={}, network={}",
                    self.policy.mode.as_str(),
                    if self.policy.network {
                        "allowed"
                    } else {
                        "denied"
                    }
                ),
            }
        }

        fn policy(&self) -> &SandboxPolicy {
            &self.policy
        }

        async fn execute(
            &self,
            request: ExecRequest,
            cancel: Option<CancellationToken>,
        ) -> Result<ExecOutput, SandboxError> {
            let ws = self
                .policy
                .workspace
                .canonicalize()
                .unwrap_or_else(|_| self.policy.workspace.clone());
            let mut prefix: Vec<String> = vec![
                "--die-with-parent".into(),
                "--new-session".into(),
                "--ro-bind".into(),
                "/".into(),
                "/".into(),
                "--dev".into(),
                "/dev".into(),
                "--proc".into(),
                "/proc".into(),
                "--tmpfs".into(),
                "/tmp".into(),
            ];
            if !self.policy.network {
                prefix.push("--unshare-net".into());
            }
            if self.policy.mode != SandboxMode::ReadOnly {
                prefix.push("--bind".into());
                prefix.push(ws.to_string_lossy().to_string());
                prefix.push(ws.to_string_lossy().to_string());
                for extra in &self.policy.extra_writable {
                    let c = extra.canonicalize().unwrap_or_else(|_| extra.clone());
                    prefix.push("--bind".into());
                    prefix.push(c.to_string_lossy().to_string());
                    prefix.push(c.to_string_lossy().to_string());
                }
            }
            prefix.push("--".into());
            exec::run_process(&request, &self.policy, Some(("bwrap", prefix)), cancel).await
        }
    }
}

#[cfg(target_os = "windows")]
pub mod windows_basic {
    use super::*;

    /// Simplified Windows version: no filesystem isolation. Uses a sanitized
    /// environment, explicit working directory, timeout and process-tree kill.
    pub struct WindowsSandbox {
        policy: SandboxPolicy,
    }

    impl WindowsSandbox {
        pub fn new(policy: SandboxPolicy) -> Self {
            Self { policy }
        }
    }

    pub fn sanitized_env(extra: &[(String, String)]) -> Vec<(String, String)> {
        let keep = [
            "SYSTEMROOT",
            "WINDIR",
            "COMSPEC",
            "PATH",
            "PATHEXT",
            "OS",
            "NUMBER_OF_PROCESSORS",
            "PROCESSOR_ARCHITECTURE",
            "USERPROFILE",
            "HOMEDRIVE",
            "HOMEPATH",
        ];
        let mut env: Vec<(String, String)> = Vec::new();
        for k in keep {
            if let Ok(v) = std::env::var(k) {
                env.push((k.to_string(), v));
            }
        }
        for (k, v) in extra {
            if let Some(pos) = env.iter().position(|(ek, _)| ek.eq_ignore_ascii_case(k)) {
                env[pos].1 = v.clone();
            } else {
                env.push((k.clone(), v.clone()));
            }
        }
        env
    }

    #[async_trait]
    impl Sandbox for WindowsSandbox {
        fn info(&self) -> SandboxInfo {
            SandboxInfo {
                backend: "windows-basic".into(),
                enforced: false,
                detail: "simplified Windows execution: workspace cwd, sanitized environment, timeout and process-tree termination; no filesystem isolation".into(),
            }
        }

        fn policy(&self) -> &SandboxPolicy {
            &self.policy
        }

        async fn execute(
            &self,
            mut request: ExecRequest,
            cancel: Option<CancellationToken>,
        ) -> Result<ExecOutput, SandboxError> {
            let env = sanitized_env(&request.env);
            request.env = env;
            exec::run_process(&request, &self.policy, None, cancel).await
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn host_sandbox_runs_in_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::workspace_write(dir.path());
        let sb = create_sandbox(policy.clone());
        // create_sandbox uses Seatbelt on macOS for workspace_write.
        let out = sb
            .execute(
                ExecRequest::new("/bin/sh").args(["-c", "pwd; echo hi > in.txt; cat in.txt"]),
                None,
            )
            .await
            .unwrap();
        assert!(
            out.exit_code == Some(0),
            "stderr: {} info: {:?}",
            out.stderr,
            sb.info()
        );
        assert!(out.stdout.contains("hi"));
        assert!(dir.path().join("in.txt").exists());
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn seatbelt_enforces_write_boundary_and_read_only() {
        let ws = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::workspace_write(ws.path());
        let sb = seatbelt::SeatbeltSandbox::new(policy);
        assert!(sb.info().enforced);
        // Writing outside the workspace (and outside temp dirs) is denied.
        let outside_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside = outside_dir.join(format!("seatbelt_escape_{}.txt", std::process::id()));
        let cmd = format!("echo escape > '{}'", outside.display());
        let out = sb
            .execute(ExecRequest::new("/bin/sh").args(["-c", &cmd]), None)
            .await
            .unwrap();
        assert_ne!(
            out.exit_code,
            Some(0),
            "write outside workspace should fail: stdout={} stderr={}",
            out.stdout,
            out.stderr
        );
        assert!(!outside.exists());
        let _ = std::fs::remove_file(&outside);

        // Read-only mode denies writes even inside the workspace.
        let ro = seatbelt::SeatbeltSandbox::new(SandboxPolicy::read_only(ws.path()));
        let out = ro
            .execute(
                ExecRequest::new("/bin/sh").args(["-c", "echo nope > ro.txt"]),
                None,
            )
            .await
            .unwrap();
        assert_ne!(out.exit_code, Some(0));
        assert!(!ws.path().join("ro.txt").exists());

        // Network is enabled by default in workspace_write, and denied when disabled.
        let allowed = seatbelt::build_profile(&SandboxPolicy::workspace_write(ws.path()));
        assert!(!allowed.contains("(deny network*)"));
        let denied =
            seatbelt::build_profile(&SandboxPolicy::workspace_write(ws.path()).with_network(false));
        assert!(denied.contains("(deny network*)"));

        // The Darwin per-user temp dir must be writable even if TMPDIR points
        // somewhere else (xcrun cache files live there).
        let darwin_tmp = seatbelt::darwin_user_temp_dir().expect("DARWIN_USER_TEMP_DIR");
        let darwin_c = darwin_tmp
            .canonicalize()
            .unwrap_or_else(|_| darwin_tmp.clone());
        let profile = seatbelt::build_profile(&SandboxPolicy::workspace_write(ws.path()));
        assert!(
            profile.contains(&format!("(subpath \"{}\")", darwin_c.display())),
            "profile missing darwin temp dir {}: {profile}",
            darwin_c.display()
        );
        let probe = darwin_c.join(format!(
            "ris-seatbelt-tmp-probe-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cmd = format!(
            "sh -c 'echo ok > \"{}\"' 2>&1 || echo ok > \"{}\"",
            probe.display(),
            probe.display()
        );
        let out = sb
            .execute(ExecRequest::new("/bin/sh").args(["-c", &cmd]), None)
            .await
            .unwrap();
        let written = std::fs::read_to_string(&probe).unwrap_or_default();
        let _ = std::fs::remove_file(&probe);
        assert_eq!(
            written.trim(),
            "ok",
            "darwin temp dir should be writable: stdout={} stderr={}",
            out.stdout,
            out.stderr
        );
    }
}
