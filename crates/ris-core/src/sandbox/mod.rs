//! Process isolation for shell execution.
//!
//! Backends:
//! - macOS: Seatbelt via `sandbox-exec` (real filesystem-write / credential-read / network isolation).
//! - Linux: bubblewrap (`bwrap`) when available, otherwise a declared fallback.
//! - Windows: a deliberately simple, *not* OS-isolated version (workspace cwd,
//!   sanitized environment, timeout, process-tree kill); `SandboxInfo.enforced`
//!   reports `false` honestly.
//! - Host: no isolation (`DangerFullAccess`).

mod exec;
mod policy;
#[cfg(unix)]
mod pty;

pub use exec::{
    BackgroundProcess, BgOutputSnapshot, ExecOutput, ExecRequest, is_stripped_secret_env,
    platform_shell_command, read_capped, read_capped_checked, strip_windows_verbatim_path,
};
pub use policy::{SandboxMode, SandboxPolicy};

use async_trait::async_trait;
use std::path::{Path, PathBuf};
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
    /// Optional isolated scratch directory writable by sandboxed tools without
    /// touching the workspace tree.
    fn scratch_dir(&self) -> Option<PathBuf> {
        None
    }
    async fn execute(
        &self,
        request: ExecRequest,
        cancel: Option<CancellationToken>,
    ) -> Result<ExecOutput, SandboxError>;
    async fn spawn_background(
        &self,
        request: ExecRequest,
    ) -> Result<BackgroundProcess, SandboxError>;
}

/// Build the strongest available backend for the policy.
pub fn create_sandbox(policy: SandboxPolicy) -> Arc<dyn Sandbox> {
    #[cfg(all(target_os = "windows", feature = "local-sandbox"))]
    {
        if policy.mode == SandboxMode::DangerFullAccess {
            Arc::new(HostSandbox::new(policy))
        } else {
            Arc::new(windows_basic::WindowsSandbox::new(policy))
        }
    }
    #[cfg(not(all(target_os = "windows", feature = "local-sandbox")))]
    {
        if policy.mode == SandboxMode::DangerFullAccess {
            return Arc::new(HostSandbox::new(policy));
        }
        #[cfg(all(target_os = "macos", feature = "local-sandbox"))]
        {
            if Path::new("/usr/bin/sandbox-exec").exists() {
                return Arc::new(seatbelt::SeatbeltSandbox::new(policy));
            }
        }
        #[cfg(all(target_os = "linux", feature = "local-sandbox"))]
        {
            if which("bwrap").is_some() {
                return Arc::new(linux::BwrapSandbox::new(policy));
            }
        }
        Arc::new(HostSandbox::new(policy))
    }
}

/// Sensitive credential directories and files under the user's home/config directories
/// that sandboxed shell commands must not read.
#[cfg(feature = "local-sandbox")]
pub(crate) fn sensitive_credential_targets() -> (Vec<PathBuf>, Vec<PathBuf>) {
    let mut dirs = Vec::new();
    let mut files = Vec::new();
    if let Some(home) = std::env::var_os("HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        for d in [".ssh", ".aws", ".gnupg", ".kube"] {
            dirs.push(home.join(d));
        }
        files.push(home.join(".netrc"));
        files.push(home.join(".config").join("ris").join("auth.json"));
        files.push(home.join(".ris").join("auth.json"));
    }
    if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        files.push(xdg.join("ris").join("auth.json"));
    }
    if let Some(ris_home) = std::env::var_os("RIS_HOME")
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
    {
        files.push(ris_home.join("auth.json"));
    }
    (dirs, files)
}

/// Returns `true` only when `temp_root` is NOT equal to or an ancestor of `workspace`.
///
/// When `workspace` lives inside `/tmp` or `$TMPDIR` (common in Cloud ephemeral
/// sandboxes, benchmarks, and `tempfile::tempdir()` runs), granting write access
/// to `(subpath <temp_root>)` would allow escaping into sibling directories!
pub fn temp_root_allowed(temp_root: &Path, ws_canon: &Path, ws_raw: &Path) -> bool {
    let root_canon = temp_root
        .canonicalize()
        .unwrap_or_else(|_| temp_root.to_path_buf());
    !(ws_canon.starts_with(&root_canon)
        || ws_canon.starts_with(temp_root)
        || ws_raw.starts_with(&root_canon)
        || ws_raw.starts_with(temp_root))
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

    async fn spawn_background(
        &self,
        request: ExecRequest,
    ) -> Result<BackgroundProcess, SandboxError> {
        exec::spawn_background_with_env(&request, &self.policy, None, &[]).await
    }
}

#[cfg(all(target_os = "linux", feature = "local-sandbox"))]
fn which(program: &str) -> Option<PathBuf> {
    let path = std::env::var_os("PATH")?;
    std::env::split_paths(&path)
        .map(|dir| dir.join(program))
        .find(|p| p.is_file())
}

#[cfg(all(target_os = "macos", feature = "local-sandbox"))]
pub mod seatbelt {
    use super::*;
    use std::collections::HashSet;
    use std::sync::atomic::{AtomicU64, Ordering};

    static SCRATCH_SEQ: AtomicU64 = AtomicU64::new(1);

    pub struct SeatbeltSandbox {
        policy: SandboxPolicy,
        scratch_dir: PathBuf,
    }

    impl SeatbeltSandbox {
        pub fn new(policy: SandboxPolicy) -> Self {
            let scratch_dir = allocate_scratch_dir();
            Self {
                policy,
                scratch_dir,
            }
        }

        pub fn scratch_dir(&self) -> &Path {
            &self.scratch_dir
        }

        fn ensure_scratch_dir(&self) -> Option<PathBuf> {
            if self.policy.mode == SandboxMode::ReadOnly {
                return None;
            }
            if std::fs::create_dir_all(&self.scratch_dir).is_ok() {
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    let _ = std::fs::set_permissions(
                        &self.scratch_dir,
                        std::fs::Permissions::from_mode(0o700),
                    );
                }
                Some(self.scratch_dir.clone())
            } else {
                None
            }
        }
    }

    impl Drop for SeatbeltSandbox {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.scratch_dir);
        }
    }

    fn allocate_scratch_dir() -> PathBuf {
        let base = darwin_user_temp_dir()
            .unwrap_or_else(std::env::temp_dir)
            .canonicalize()
            .unwrap_or_else(|_| PathBuf::from("/private/tmp"));
        let seq = SCRATCH_SEQ.fetch_add(1, Ordering::Relaxed);
        base.join(format!("ris-tmp-{}-{seq}", std::process::id()))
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

    fn append_credential_read_denials(s: &mut String, ws_canon: &Path) {
        let (cred_dirs, cred_files) = sensitive_credential_targets();
        let mut clauses: Vec<String> = Vec::new();
        let mut seen: HashSet<PathBuf> = HashSet::new();
        for dir in cred_dirs {
            let canon = dir.canonicalize().unwrap_or_else(|_| dir.clone());
            if ws_canon.starts_with(&canon) || ws_canon.starts_with(&dir) {
                continue;
            }
            if seen.insert(canon.clone()) {
                clauses.push(format!("(subpath \"{}\")", sbpl_escape(&canon)));
            }
            if dir != canon && seen.insert(dir.clone()) {
                clauses.push(format!("(subpath \"{}\")", sbpl_escape(&dir)));
            }
        }
        for file in cred_files {
            let canon = file.canonicalize().unwrap_or_else(|_| file.clone());
            if ws_canon.starts_with(&canon) || ws_canon.starts_with(&file) {
                continue;
            }
            if seen.insert(canon.clone()) {
                clauses.push(format!("(literal \"{}\")", sbpl_escape(&canon)));
            }
            if file != canon && seen.insert(file.clone()) {
                clauses.push(format!("(literal \"{}\")", sbpl_escape(&file)));
            }
        }
        if !clauses.is_empty() {
            s.push_str(&format!("(deny file-read* {})\n", clauses.join(" ")));
        }
    }

    /// Generate the Seatbelt profile for a policy without a pre-allocated scratch directory.
    pub fn build_profile(policy: &SandboxPolicy) -> String {
        build_profile_with_scratch(policy, None)
    }

    /// Generate the Seatbelt profile for a policy with an optional dedicated scratch directory.
    pub fn build_profile_with_scratch(
        policy: &SandboxPolicy,
        scratch_dir: Option<&Path>,
    ) -> String {
        let mut s = String::from("(version 1)\n(allow default)\n");
        let workspace = policy
            .workspace
            .canonicalize()
            .unwrap_or_else(|_| policy.workspace.clone());
        let raw_ws = &policy.workspace;

        append_credential_read_denials(&mut s, &workspace);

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
        let mut added_subpaths: HashSet<PathBuf> = HashSet::new();
        let mut push_subpath = |allow: &mut String, p: &Path| {
            if added_subpaths.insert(p.to_path_buf()) {
                if !allow.is_empty() {
                    allow.push(' ');
                }
                allow.push_str(&format!("(subpath \"{}\")", sbpl_escape(p)));
            }
        };

        push_subpath(&mut allow, &workspace);
        if raw_ws != &workspace {
            push_subpath(&mut allow, raw_ws);
        }
        for p in &policy.extra_writable {
            let c = p.canonicalize().unwrap_or_else(|_| p.clone());
            push_subpath(&mut allow, &c);
            if p != &c {
                push_subpath(&mut allow, p);
            }
        }

        // Dedicated isolated scratch directory for this sandbox (always safe:
        // never an ancestor of `workspace`).
        if let Some(scratch) = scratch_dir {
            let scratch_c = scratch
                .canonicalize()
                .unwrap_or_else(|_| scratch.to_path_buf());
            push_subpath(&mut allow, &scratch_c);
            if scratch != scratch_c {
                push_subpath(&mut allow, scratch);
            }
        }

        // System/user temp roots: ONLY allow a temp root when it is NOT an
        // ancestor of `workspace`, preventing sibling-directory sandbox escapes
        // when workspaces live under `/tmp` or `$TMPDIR`.
        let mut candidate_temps: Vec<PathBuf> =
            ["/tmp", "/private/tmp", "/var/tmp", "/private/var/tmp"]
                .into_iter()
                .map(PathBuf::from)
                .collect();
        candidate_temps.push(std::env::temp_dir());
        if let Some(darwin_tmp) = darwin_user_temp_dir() {
            candidate_temps.push(darwin_tmp);
        }
        for cand in candidate_temps {
            if temp_root_allowed(&cand, &workspace, raw_ws) {
                let cand_c = cand.canonicalize().unwrap_or_else(|_| cand.clone());
                push_subpath(&mut allow, &cand_c);
                if cand != cand_c {
                    push_subpath(&mut allow, &cand);
                }
            }
        }
        // When DARWIN_USER_TEMP_DIR is skipped because `workspace` lives inside it,
        // still allow `xcrun_db` literal so Apple toolchain shims (`cc`, `xcrun`) work
        // without granting write access to any sibling directories.
        if let Some(darwin_tmp) = darwin_user_temp_dir()
            && !temp_root_allowed(&darwin_tmp, &workspace, raw_ws)
        {
            let darwin_c = darwin_tmp
                .canonicalize()
                .unwrap_or_else(|_| darwin_tmp.clone());
            allow.push_str(&format!(
                " (literal \"{}/xcrun_db\")",
                sbpl_escape(&darwin_c)
            ));
        }

        // Device sinks and file descriptors required by ordinary tools.
        allow.push_str(" (literal \"/dev/null\") (literal \"/dev/tty\") (literal \"/dev/stdout\") (literal \"/dev/stderr\") (subpath \"/dev/fd\")");
        s.push_str(&format!("(allow file-write* {allow})\n"));

        // Protect Git metadata config & hooks even inside the writable workspace
        // (Seatbelt last-match wins, so these denials override the workspace allow).
        let mut git_denies: Vec<String> = Vec::new();
        for ws_root in [workspace.as_path(), raw_ws.as_path()] {
            let dot_git = ws_root.join(".git");
            git_denies.push(format!(
                "(literal \"{}\")",
                sbpl_escape(&dot_git.join("config"))
            ));
            git_denies.push(format!(
                "(literal \"{}\")",
                sbpl_escape(&dot_git.join("config.worktree"))
            ));
            git_denies.push(format!(
                "(subpath \"{}\")",
                sbpl_escape(&dot_git.join("hooks"))
            ));
        }
        if let Some(home) = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
        {
            let home_c = home.canonicalize().unwrap_or_else(|_| home.clone());
            for h in [home, home_c] {
                git_denies.push(format!(
                    "(literal \"{}\")",
                    sbpl_escape(&h.join(".gitconfig"))
                ));
                git_denies.push(format!(
                    "(subpath \"{}\")",
                    sbpl_escape(&h.join(".config").join("git"))
                ));
            }
        }
        git_denies.sort();
        git_denies.dedup();
        if !git_denies.is_empty() {
            s.push_str(&format!("(deny file-write* {})\n", git_denies.join(" ")));
        }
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

        fn scratch_dir(&self) -> Option<PathBuf> {
            self.ensure_scratch_dir()
        }

        async fn execute(
            &self,
            request: ExecRequest,
            cancel: Option<CancellationToken>,
        ) -> Result<ExecOutput, SandboxError> {
            let scratch = self.ensure_scratch_dir();
            let profile = build_profile_with_scratch(&self.policy, scratch.as_deref());
            let mut default_env = Vec::new();
            if let Some(dir) = &scratch {
                let s = dir.display().to_string();
                default_env.push(("TMPDIR", s.clone()));
                default_env.push(("TEMP", s.clone()));
                default_env.push(("TMP", s));
            }
            // Pass the profile inline; no temporary file needed.
            exec::run_process_with_env(
                &request,
                &self.policy,
                Some(("sandbox-exec", vec!["-p".into(), profile, "--".into()])),
                &default_env,
                cancel,
            )
            .await
        }

        async fn spawn_background(
            &self,
            request: ExecRequest,
        ) -> Result<BackgroundProcess, SandboxError> {
            let scratch = self.ensure_scratch_dir();
            let profile = build_profile_with_scratch(&self.policy, scratch.as_deref());
            let mut default_env = Vec::new();
            if let Some(dir) = &scratch {
                let s = dir.display().to_string();
                default_env.push(("TMPDIR", s.clone()));
                default_env.push(("TEMP", s.clone()));
                default_env.push(("TMP", s));
            }
            exec::spawn_background_with_env(
                &request,
                &self.policy,
                Some(("sandbox-exec", vec!["-p".into(), profile, "--".into()])),
                &default_env,
            )
            .await
        }
    }
}

#[cfg(all(target_os = "linux", feature = "local-sandbox"))]
pub mod linux {
    use super::*;

    pub struct BwrapSandbox {
        policy: SandboxPolicy,
    }

    impl BwrapSandbox {
        pub fn new(policy: SandboxPolicy) -> Self {
            Self { policy }
        }

        fn build_prefix(&self, for_pty: bool) -> Vec<String> {
            let ws = self
                .policy
                .workspace
                .canonicalize()
                .unwrap_or_else(|_| self.policy.workspace.clone());
            let mut prefix: Vec<String> = vec!["--die-with-parent".into()];
            // For dedicated ris-owned PTYs (`request.pty == true`), `pty::attach`
            // already calls `setsid()` + `ioctl(0, TIOCSCTTY, 0)` on the fresh
            // slave descriptor (never the user's host TTY). Passing `--new-session`
            // would call `setsid()` a second time inside bwrap and detach the
            // child from its controlling terminal.
            if !for_pty {
                prefix.push("--new-session".into());
            }
            prefix.extend([
                "--ro-bind".into(),
                "/".into(),
                "/".into(),
                "--dev".into(),
                "/dev".into(),
                "--proc".into(),
                "/proc".into(),
                "--tmpfs".into(),
                "/tmp".into(),
            ]);
            // Mask sensitive user credential directories and files inside bwrap.
            let (cred_dirs, cred_files) = sensitive_credential_targets();
            for dir in cred_dirs {
                if let Ok(canon) = dir.canonicalize()
                    && canon.is_dir()
                    && !ws.starts_with(&canon)
                {
                    prefix.push("--tmpfs".into());
                    prefix.push(canon.to_string_lossy().to_string());
                }
            }
            for file in cred_files {
                if let Ok(canon) = file.canonicalize()
                    && canon.is_file()
                    && !ws.starts_with(&canon)
                {
                    prefix.push("--ro-bind".into());
                    prefix.push("/dev/null".into());
                    prefix.push(canon.to_string_lossy().to_string());
                }
            }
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
                // Re-bind `.git/config`, `.git/config.worktree`, and `.git/hooks` read-only.
                for rel in [".git/config", ".git/config.worktree", ".git/hooks"] {
                    let p = ws.join(rel);
                    if p.exists() {
                        prefix.push("--ro-bind".into());
                        prefix.push(p.to_string_lossy().to_string());
                        prefix.push(p.to_string_lossy().to_string());
                    }
                }
            }
            prefix.push("--".into());
            prefix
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

        fn scratch_dir(&self) -> Option<PathBuf> {
            self.ensure_scratch_dir()
        }

        async fn execute(
            &self,
            request: ExecRequest,
            cancel: Option<CancellationToken>,
        ) -> Result<ExecOutput, SandboxError> {
            let prefix = self.build_prefix(request.pty);
            exec::run_process(&request, &self.policy, Some(("bwrap", prefix)), cancel).await
        }

        async fn spawn_background(
            &self,
            request: ExecRequest,
        ) -> Result<BackgroundProcess, SandboxError> {
            let prefix = self.build_prefix(request.pty);
            exec::spawn_background_with_env(&request, &self.policy, Some(("bwrap", prefix)), &[])
                .await
        }
    }
}

#[cfg(all(target_os = "windows", feature = "local-sandbox"))]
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
            "TEMP",
            "TMP",
        ];
        let mut env: Vec<(String, String)> = Vec::new();
        for k in keep {
            if !exec::is_stripped_secret_env(k)
                && let Ok(v) = std::env::var(k)
            {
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

        fn scratch_dir(&self) -> Option<PathBuf> {
            self.ensure_scratch_dir()
        }

        async fn execute(
            &self,
            mut request: ExecRequest,
            cancel: Option<CancellationToken>,
        ) -> Result<ExecOutput, SandboxError> {
            let env = sanitized_env(&request.env);
            request.env = env;
            request.clear_env = true;
            exec::run_process(&request, &self.policy, None, cancel).await
        }

        async fn spawn_background(
            &self,
            mut request: ExecRequest,
        ) -> Result<BackgroundProcess, SandboxError> {
            let env = sanitized_env(&request.env);
            request.env = env;
            request.clear_env = true;
            exec::spawn_background_with_env(&request, &self.policy, None, &[]).await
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

    #[cfg(all(target_os = "macos", feature = "local-sandbox"))]
    #[test]
    fn seatbelt_profile_skips_ancestor_temp_roots_for_tmp_vs_users_workspaces() {
        // 1. Workspace under /tmp: /tmp and /private/tmp MUST NOT be granted as
        // writable subpaths, while /private/var/tmp and dedicated scratch dir ARE allowed.
        let tmp_ws = PathBuf::from("/private/tmp/ris-bench-ws-1");
        let scratch = PathBuf::from("/private/tmp/ris-tmp-99999-1");
        let tmp_profile = seatbelt::build_profile_with_scratch(
            &SandboxPolicy::workspace_write(&tmp_ws),
            Some(&scratch),
        );
        assert!(
            tmp_profile.contains("(subpath \"/private/tmp/ris-bench-ws-1\")"),
            "workspace itself must be writable: {tmp_profile}"
        );
        assert!(
            tmp_profile.contains("(subpath \"/private/tmp/ris-tmp-99999-1\")"),
            "dedicated scratch dir must be writable: {tmp_profile}"
        );
        assert!(
            !tmp_profile.contains("(subpath \"/tmp\")"),
            "/tmp ancestor must NOT be granted when workspace is under /tmp: {tmp_profile}"
        );
        assert!(
            !tmp_profile.contains("(subpath \"/private/tmp\")"),
            "/private/tmp ancestor must NOT be granted when workspace is under /tmp: {tmp_profile}"
        );

        // 2. Workspace under /Users/...: /private/tmp AND DARWIN_USER_TEMP_DIR ARE allowed.
        let users_ws = PathBuf::from("/Users/example-dev/project");
        let users_profile = seatbelt::build_profile_with_scratch(
            &SandboxPolicy::workspace_write(&users_ws),
            Some(&scratch),
        );
        assert!(
            users_profile.contains("(subpath \"/private/tmp\")"),
            "/private/tmp should be writable for /Users workspace: {users_profile}"
        );
        if let Some(darwin_tmp) = seatbelt::darwin_user_temp_dir() {
            let darwin_c = darwin_tmp
                .canonicalize()
                .unwrap_or_else(|_| darwin_tmp.clone());
            assert!(
                users_profile.contains(&format!("(subpath \"{}\")", darwin_c.display())),
                "DARWIN_USER_TEMP_DIR should be writable for /Users workspace: {users_profile}"
            );

            // 3. Workspace under DARWIN_USER_TEMP_DIR (e.g. tempfile::tempdir()):
            // DARWIN_USER_TEMP_DIR ancestor must NOT be granted!
            let darwin_ws = darwin_c.join("ephemeral-cloud-ws");
            let darwin_profile = seatbelt::build_profile_with_scratch(
                &SandboxPolicy::workspace_write(&darwin_ws),
                Some(&scratch),
            );
            assert!(
                !darwin_profile.contains(&format!("(subpath \"{}\")", darwin_c.display())),
                "DARWIN_USER_TEMP_DIR ancestor must NOT be granted when workspace lives inside it: {darwin_profile}"
            );
        }

        // 4. Sensitive credential read denials are included in Seatbelt profile.
        if std::env::var_os("HOME").is_some() {
            assert!(
                users_profile.contains("(deny file-read*"),
                "Seatbelt profile should deny reading sensitive credential paths: {users_profile}"
            );
            assert!(
                users_profile.contains(".ssh"),
                "Seatbelt profile should deny reading ~/.ssh: {users_profile}"
            );
        }
    }

    #[cfg(all(target_os = "macos", feature = "local-sandbox"))]
    #[tokio::test]
    async fn seatbelt_blocks_sibling_tempdir_escape_and_provides_isolated_scratch_tmpdir() {
        // Both `ws` and `sibling` live under the same system temp root!
        let ws = tempfile::tempdir().unwrap();
        let sibling = tempfile::tempdir().unwrap();
        let policy = SandboxPolicy::workspace_write(ws.path());
        let sb = seatbelt::SeatbeltSandbox::new(policy);
        assert!(sb.info().enforced);

        // Attempting to write to a sibling directory under the same temp root MUST fail!
        let sibling_target = sibling.path().join("escaped.txt");
        let cmd = format!("echo pwned > '{}'", sibling_target.display());
        let out = sb
            .execute(ExecRequest::new("/bin/sh").args(["-c", &cmd]), None)
            .await
            .unwrap();
        assert_ne!(
            out.exit_code,
            Some(0),
            "sibling tempdir escape must be blocked by Seatbelt! stdout={} stderr={}",
            out.stdout,
            out.stderr
        );
        assert!(!sibling_target.exists(), "sibling file must not be created");

        // Meanwhile, `$TMPDIR` (`mktemp -p "$TMPDIR"`, compilers, Python/Rust/Go tempdirs)
        // inside the sandboxed command works seamlessly via the dedicated per-sandbox scratch dir!
        let out = sb
            .execute(
                ExecRequest::new("/bin/sh").args([
                    "-c",
                    "f=$(mktemp \"$TMPDIR/ris.XXXXXX\") && echo scratch-ok > \"$f\" && cat \"$f\"",
                ]),
                None,
            )
            .await
            .unwrap();
        assert_eq!(
            out.exit_code,
            Some(0),
            "mktemp via isolated TMPDIR must succeed: stderr={}",
            out.stderr
        );
        assert_eq!(out.stdout.trim(), "scratch-ok");

        // Writing outside workspace (e.g. target dir) is also denied.
        let outside_dir = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&outside_dir).unwrap();
        let outside = outside_dir.join(format!("seatbelt_escape_{}.txt", std::process::id()));
        let cmd = format!("echo escape > '{}'", outside.display());
        let out = sb
            .execute(ExecRequest::new("/bin/sh").args(["-c", &cmd]), None)
            .await
            .unwrap();
        assert_ne!(out.exit_code, Some(0));
        assert!(!outside.exists());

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

        // When workspace is outside DARWIN_USER_TEMP_DIR (e.g. under CARGO_MANIFEST_DIR/target),
        // DARWIN_USER_TEMP_DIR remains directly writable for xcrun/Apple shims.
        let non_tmp_ws = outside_dir.join(format!("seatbelt_ws_{}", std::process::id()));
        std::fs::create_dir_all(&non_tmp_ws).unwrap();
        let darwin_tmp = seatbelt::darwin_user_temp_dir().expect("DARWIN_USER_TEMP_DIR");
        let darwin_c = darwin_tmp
            .canonicalize()
            .unwrap_or_else(|_| darwin_tmp.clone());
        let non_tmp_sb =
            seatbelt::SeatbeltSandbox::new(SandboxPolicy::workspace_write(&non_tmp_ws));
        let probe = darwin_c.join(format!(
            "ris-seatbelt-tmp-probe-{}-{}.txt",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let cmd = format!("echo ok > '{}'", probe.display());
        let out = non_tmp_sb
            .execute(ExecRequest::new("/bin/sh").args(["-c", &cmd]), None)
            .await
            .unwrap();
        let written = std::fs::read_to_string(&probe).unwrap_or_default();
        let _ = std::fs::remove_file(&probe);
        let _ = std::fs::remove_dir_all(&non_tmp_ws);
        assert_eq!(
            written.trim(),
            "ok",
            "darwin temp dir should be writable when workspace is outside it: stdout={} stderr={}",
            out.stdout,
            out.stderr
        );
    }
}
