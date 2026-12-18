use globset::{GlobBuilder, GlobMatcher};
use ris_protocol::{PermissionDescriptor, PermissionMode, PermissionProvenance, ToolEffect};
use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug)]
pub enum Decision {
    Allow,
    Ask,
    Deny,
}

#[derive(Clone, Debug)]
pub struct PolicyDecision {
    pub decision: Decision,
    pub provenance: PermissionProvenance,
}

impl PolicyDecision {
    fn new(decision: Decision, stage: &str, rule: Option<&str>, detail: Option<&str>) -> Self {
        Self {
            decision,
            provenance: PermissionProvenance::new(stage, rule, detail),
        }
    }
}

#[derive(Clone, Debug)]
struct Rule {
    raw: String,
    tool_matcher: GlobMatcher,
    target_matcher: Option<GlobMatcher>,
}

impl Rule {
    fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        if raw.is_empty() {
            return Err("empty rule".into());
        }
        let (tool_pat, target_pat) = if let Some(open) = raw.find('(') {
            if !raw.ends_with(')') {
                return Err(format!("rule `{raw}` is missing a closing `)`"));
            }
            (
                raw[..open].trim(),
                Some(raw[open + 1..raw.len() - 1].trim().to_string()),
            )
        } else {
            (raw, None)
        };
        let tool_matcher =
            build_glob(tool_pat).map_err(|e| format!("bad tool pattern in `{raw}`: {e}"))?;
        let target_matcher = match target_pat {
            Some(p) if !p.is_empty() => {
                Some(build_glob(&p).map_err(|e| format!("bad pattern in `{raw}`: {e}"))?)
            }
            _ => None,
        };
        Ok(Self {
            raw: raw.to_string(),
            tool_matcher,
            target_matcher,
        })
    }

    fn matches(&self, tool: &str, target: Option<&str>) -> bool {
        if !self.tool_matcher.is_match(tool) {
            return false;
        }
        match &self.target_matcher {
            None => true,
            Some(m) => target
                .map(|t| m.is_match(t) || m.is_match(t.trim()))
                .unwrap_or(false),
        }
    }
}

fn build_glob(pattern: &str) -> Result<GlobMatcher, String> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(false)
        .build()
        .map_err(|e| e.to_string())?
        .compile_matcher())
}

#[derive(Clone, Debug)]
pub struct PolicyEngine {
    pub mode: PermissionMode,
    allow: Vec<Rule>,
    deny: Vec<Rule>,
    workspace: PathBuf,
    protected_roots: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl PolicyEngine {
    pub fn new(mode: PermissionMode, allow: &[String], deny: &[String], workspace: &Path) -> Self {
        let mut warnings = Vec::new();
        let mut parse_rules = |rules: &[String]| -> Vec<Rule> {
            rules
                .iter()
                .filter_map(|r| match Rule::parse(r) {
                    Ok(rule) => Some(rule),
                    Err(e) => {
                        warnings.push(format!("ignoring invalid permission rule: {e}"));
                        None
                    }
                })
                .collect()
        };
        let allow_rules = parse_rules(allow);
        let deny_rules = parse_rules(deny);
        let workspace = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let mut protected_roots = Vec::new();
        if let Some(home) = crate::config::home_dir() {
            for rel in [
                ".ssh",
                ".aws",
                ".gnupg",
                ".ris",
                ".config/ris",
                ".config/gh",
            ] {
                protected_roots.push(home.join(rel));
            }
        }
        Self {
            mode,
            allow: allow_rules,
            deny: deny_rules,
            workspace,
            protected_roots,
            warnings,
        }
    }

    pub fn with_mode(&self, mode: PermissionMode) -> Self {
        let mut c = self.clone();
        c.mode = mode;
        c
    }

    pub fn evaluate(
        &self,
        tool: &str,
        desc: &PermissionDescriptor,
        session_granted: bool,
    ) -> PolicyDecision {
        // 1. Plan mode is a hard read-only boundary.
        if self.mode == PermissionMode::Plan && !desc.effect.is_read_only() {
            return PolicyDecision::new(
                Decision::Deny,
                "plan_boundary",
                Some("plan_mode"),
                Some("Plan mode is read-only; switch mode to run this tool."),
            );
        }
        // 2. Protected paths. File tools describe a concrete target path;
        // shell commands are scanned for write-like operations that target a
        // protected path (read-only commands mentioning `.git/` stay allowed).
        if !desc.effect.is_read_only() {
            let reason = match desc.effect {
                ToolEffect::Exec => self.shell_protected_write_reason(&desc.summary),
                _ => desc
                    .target
                    .as_deref()
                    .and_then(|target| self.protected_path_reason(target)),
            };
            if let Some(reason) = reason {
                return PolicyDecision::new(
                    Decision::Deny,
                    "protected_path",
                    Some("protected_path"),
                    Some(&reason),
                );
            }
        }
        let target = desc.target.as_deref().unwrap_or(desc.summary.as_str());
        // 3. Dangerous commands.
        if desc.effect == ToolEffect::Exec
            && let Some(reason) = dangerous_command_reason(&desc.summary)
        {
            return PolicyDecision::new(
                Decision::Deny,
                "dangerous_command",
                Some("dangerous_command"),
                Some(reason),
            );
        }
        // 4. Explicit deny rules always win (even in yolo).
        if let Some(rule) = self.deny.iter().find(|r| r.matches(tool, Some(target))) {
            return PolicyDecision::new(
                Decision::Deny,
                "deny_rule",
                Some(&rule.raw),
                Some("matched an explicit deny rule"),
            );
        }
        // 5. Explicit allow rules.
        if let Some(rule) = self.allow.iter().find(|r| r.matches(tool, Some(target))) {
            return PolicyDecision::new(Decision::Allow, "allow_rule", Some(&rule.raw), None);
        }
        // 6. Session grant for this exact call.
        if session_granted {
            return PolicyDecision::new(
                Decision::Allow,
                "session_grant",
                Some("allow_session"),
                None,
            );
        }
        // 7. Mode defaults.
        let (decision, detail) = match desc.effect {
            ToolEffect::ReadOnly => (Decision::Allow, "read-only tools are allowed"),
            ToolEffect::WorkspaceWrite => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Default => (Decision::Ask, "workspace writes ask in default mode"),
                PermissionMode::AcceptEdits => (
                    Decision::Allow,
                    "workspace edits are accepted in accept-edits mode",
                ),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
            },
            ToolEffect::Exec => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
                _ => (
                    Decision::Ask,
                    "shell execution requires approval in this mode",
                ),
            },
            ToolEffect::Network => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
                _ => (
                    Decision::Ask,
                    "network access requires approval in this mode",
                ),
            },
            ToolEffect::External => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
                _ => (
                    Decision::Ask,
                    "external tools require approval in this mode",
                ),
            },
        };
        PolicyDecision::new(
            decision,
            "mode_default",
            Some(self.mode.as_str()),
            Some(detail),
        )
    }

    /// Shell-aware protected path check: only reject commands that perform a
    /// write-like operation (redirection, mutating command, `sed -i`, `-delete`)
    /// touching `.git` or a protected home directory. Commands like
    /// `cat .git/HEAD` or `grep -r --exclude-dir=.git` remain allowed.
    fn shell_protected_write_reason(&self, command: &str) -> Option<String> {
        let lower = command.to_ascii_lowercase();
        for segment in lower.split([';', '&', '|', '\n']) {
            let tokens: Vec<&str> = segment.split_whitespace().collect();
            if tokens.is_empty() {
                continue;
            }
            let cmd = tokens[0].rsplit('/').next().unwrap_or(tokens[0]);
            let mutating = matches!(
                cmd,
                "rm" | "mv"
                    | "cp"
                    | "tee"
                    | "touch"
                    | "mkdir"
                    | "chmod"
                    | "chown"
                    | "truncate"
                    | "ln"
            ) || (cmd == "sed"
                && tokens.iter().any(|t| *t == "-i" || t.starts_with("-i")))
                || (cmd == "perl" && tokens.iter().any(|t| *t == "-i" || t.starts_with("-i")))
                || tokens.contains(&"-delete");
            let mut protected_reason: Option<String> = None;
            let mut redirects_to_protected = false;
            for (i, tok) in tokens.iter().enumerate() {
                let next = tokens.get(i + 1).copied();
                if let Some(reason) = self.shell_token_protected_reason(tok) {
                    protected_reason = Some(reason);
                }
                if let Some(target) = redirect_target(tok, next)
                    && let Some(reason) = self.shell_token_protected_reason(target)
                {
                    redirects_to_protected = true;
                    protected_reason = Some(reason);
                }
            }
            if redirects_to_protected || (mutating && protected_reason.is_some()) {
                return protected_reason;
            }
        }
        None
    }

    fn shell_token_protected_reason(&self, token: &str) -> Option<String> {
        let cleaned = token.trim_matches(|c: char| {
            matches!(
                c,
                '\'' | '"' | '`' | '(' | ')' | ';' | ',' | ':' | '[' | ']' | '{' | '}'
            )
        });
        if cleaned.is_empty() {
            return None;
        }
        let path_part = cleaned
            .rsplit_once('=')
            .map(|(_, rhs)| rhs)
            .unwrap_or(cleaned);
        if let Some(reason) = self.protected_path_reason(path_part) {
            return Some(reason);
        }
        // Home-relative protected roots (`~/.ssh`, `~/.aws`, `~/.config/ris`, …).
        let expanded = if let Some(rest) = path_part.strip_prefix("~/") {
            crate::config::home_dir()?.join(rest)
        } else {
            PathBuf::from(path_part)
        };
        if expanded.is_absolute() {
            let norm = lexical_normalize(&expanded);
            for root in &self.protected_roots {
                if norm.starts_with(root) {
                    return Some(format!(
                        "writing under protected path `{}` is blocked",
                        root.display()
                    ));
                }
            }
        }
        None
    }

    fn protected_path_reason(&self, target: &str) -> Option<String> {
        let rel = target.trim_start_matches("./");
        if rel == ".git"
            || rel.starts_with(".git/")
            || rel.contains("/.git/")
            || rel.ends_with("/.git")
        {
            return Some("writing inside `.git` metadata is blocked".into());
        }
        let p = Path::new(target);
        let abs = if p.is_absolute() {
            p.to_path_buf()
        } else {
            self.workspace.join(p)
        };
        let norm = lexical_normalize(&abs);
        for root in &self.protected_roots {
            if norm.starts_with(root) {
                return Some(format!(
                    "writing under protected path `{}` is blocked",
                    root.display()
                ));
            }
        }
        None
    }
}

fn redirect_target<'a>(token: &'a str, next: Option<&'a str>) -> Option<&'a str> {
    let t = token.trim_start_matches(|c: char| c.is_ascii_digit());
    if t == ">" || t == ">>" || t == ">|" {
        return next;
    }
    t.strip_prefix(">>")
        .or_else(|| t.strip_prefix(">|"))
        .or_else(|| t.strip_prefix('>'))
        .filter(|rest| !rest.is_empty())
}

fn lexical_normalize(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Detect catastrophic shell commands. Runs before allow rules and yolo, so it
/// is a hard deny in every mode.
pub fn dangerous_command_reason(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    let compact = lower.split_whitespace().collect::<Vec<_>>().join(" ");
    if compact.contains(":(){:|:&};:") || compact.contains(":(){ :|:& };:") {
        return Some("fork bomb pattern");
    }
    if compact.contains("mkfs.") || compact.contains("mkfs ") {
        return Some("filesystem formatting command");
    }
    if compact.contains("dd ") && compact.contains("of=/dev/") {
        return Some("raw write to a block device");
    }
    if compact.contains("> /dev/sd")
        || compact.contains("> /dev/nvme")
        || compact.contains("> /dev/disk")
    {
        return Some("raw redirect to a block device");
    }
    if compact.contains("chmod -r 777 /") || compact.contains("chmod -r 777 /*") {
        return Some("recursive chmod 777 on root");
    }
    for seg in compact.split([';', '&', '|', '\n']) {
        let tokens: Vec<&str> = seg.split_whitespace().collect();
        let Some(rm_pos) = tokens.iter().position(|t| *t == "rm" || t.ends_with("/rm")) else {
            continue;
        };
        let rest = &tokens[rm_pos + 1..];
        let mut recursive = false;
        let mut force = false;
        let mut targets_root = false;
        for t in rest {
            if t.starts_with('-') && !t.starts_with("--") {
                if t.contains('r') {
                    recursive = true;
                }
                if t.contains('f') {
                    force = true;
                }
            }
            if matches!(*t, "/" | "/*" | "~" | "~/*" | "/.") {
                targets_root = true;
            }
        }
        if rest.contains(&"--recursive") {
            recursive = true;
        }
        if rest.contains(&"--force") {
            force = true;
        }
        if recursive && force && targets_root {
            return Some("recursive forced delete of a root-level path");
        }
    }
    for seg in compact.split([';', '&', '|', '\n']) {
        let first = seg.split_whitespace().next().unwrap_or("");
        if matches!(first, "shutdown" | "reboot" | "poweroff" | "halt") {
            return Some("system shutdown command");
        }
    }
    None
}

/// Stable signature of an exact tool call, used for `AllowSession`.
pub fn call_signature(tool: &str, args: &Value) -> String {
    let canonical = serde_json::to_string(args).unwrap_or_else(|_| "null".into());
    let input = format!("{tool}\n{canonical}");
    ris_store::sha256_hex(input.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn desc(effect: ToolEffect, target: &str) -> PermissionDescriptor {
        PermissionDescriptor {
            effect,
            summary: target.to_string(),
            target: Some(target.to_string()),
            preview: None,
        }
    }

    #[test]
    fn mode_matrix() {
        let ws = tempfile::tempdir().unwrap();
        let write = desc(ToolEffect::WorkspaceWrite, "src/main.rs");
        let exec = desc(ToolEffect::Exec, "cargo test");
        let read = desc(ToolEffect::ReadOnly, "src/main.rs");

        let plan = PolicyEngine::new(PermissionMode::Plan, &[], &[], ws.path());
        assert!(matches!(
            plan.evaluate("read", &read, false).decision,
            Decision::Allow
        ));
        assert!(matches!(
            plan.evaluate("write", &write, true).decision,
            Decision::Deny
        ));
        assert!(matches!(
            plan.evaluate("shell", &exec, true).decision,
            Decision::Deny
        ));

        let default = PolicyEngine::new(PermissionMode::Default, &[], &[], ws.path());
        assert!(matches!(
            default.evaluate("write", &write, false).decision,
            Decision::Ask
        ));
        assert!(matches!(
            default.evaluate("shell", &exec, false).decision,
            Decision::Ask
        ));

        let edits = PolicyEngine::new(PermissionMode::AcceptEdits, &[], &[], ws.path());
        assert!(matches!(
            edits.evaluate("write", &write, false).decision,
            Decision::Allow
        ));
        assert!(matches!(
            edits.evaluate("shell", &exec, false).decision,
            Decision::Ask
        ));

        let yolo = PolicyEngine::new(PermissionMode::Yolo, &[], &[], ws.path());
        assert!(matches!(
            yolo.evaluate("shell", &exec, false).decision,
            Decision::Allow
        ));
    }

    #[test]
    fn deny_rules_and_protected_paths_override_yolo() {
        let ws = tempfile::tempdir().unwrap();
        let p = PolicyEngine::new(
            PermissionMode::Yolo,
            &["shell(cargo test*)".into()],
            &["shell(rm *)".into(), "write(**/.env)".into()],
            ws.path(),
        );
        let denied = p.evaluate("shell", &desc(ToolEffect::Exec, "rm notes.txt"), false);
        assert!(matches!(denied.decision, Decision::Deny));
        assert_eq!(denied.provenance.stage, "deny_rule");

        let allowed = p.evaluate("shell", &desc(ToolEffect::Exec, "cargo test --all"), false);
        assert!(matches!(allowed.decision, Decision::Allow));
        assert_eq!(allowed.provenance.stage, "allow_rule");

        let envfile = p.evaluate("write", &desc(ToolEffect::WorkspaceWrite, ".env"), false);
        assert!(matches!(envfile.decision, Decision::Deny));
        let nested_env = p.evaluate(
            "write",
            &desc(ToolEffect::WorkspaceWrite, "apps/api/.env"),
            false,
        );
        assert!(
            matches!(nested_env.decision, Decision::Deny),
            "glob should match nested .env"
        );

        let git = p.evaluate(
            "write",
            &desc(ToolEffect::WorkspaceWrite, ".git/config"),
            false,
        );
        assert!(matches!(git.decision, Decision::Deny));
        assert_eq!(git.provenance.stage, "protected_path");

        // Session grants never override deny rules.
        let granted = p.evaluate("shell", &desc(ToolEffect::Exec, "rm notes.txt"), true);
        assert!(matches!(granted.decision, Decision::Deny));
    }

    #[test]
    fn shell_protected_paths_allow_reads_but_block_writes() {
        let ws = tempfile::tempdir().unwrap();
        let p = PolicyEngine::new(PermissionMode::Yolo, &[], &[], ws.path());
        for cmd in [
            "cat .git/HEAD",
            "grep -rn TODO --exclude-dir=.git .",
            "git status",
            "git diff -- .gitignore",
            "ls .git/refs/heads",
            "find . -path ./.git -prune -o -type f -print",
        ] {
            let d = p.evaluate("shell", &desc(ToolEffect::Exec, cmd), false);
            assert!(
                matches!(d.decision, Decision::Allow),
                "read-only command should be allowed: {cmd} -> {d:?}"
            );
        }
        for cmd in [
            "echo x > .git/config",
            "echo x >> .git/hooks/pre-commit",
            "rm -rf .git",
            "mv .git/config .git/config.bak",
            "sed -i s/a/b/ .git/config",
            "tee .git/config",
            "find .git -type f -delete",
            "echo key >> ~/.ssh/authorized_keys",
        ] {
            let d = p.evaluate("shell", &desc(ToolEffect::Exec, cmd), false);
            assert!(
                matches!(d.decision, Decision::Deny),
                "protected write should be denied: {cmd} -> {d:?}"
            );
            assert_eq!(d.provenance.stage, "protected_path", "{cmd}");
        }
        // Ordinary redirections and normal shell writes stay allowed under Yolo.
        let d = p.evaluate(
            "shell",
            &desc(ToolEffect::Exec, "cargo test > /tmp/out.txt 2>&1"),
            false,
        );
        assert!(matches!(d.decision, Decision::Allow));
    }

    #[test]
    fn session_grant_and_allow_rule_work_in_default_mode() {
        let ws = tempfile::tempdir().unwrap();
        let p = PolicyEngine::new(PermissionMode::Default, &[], &[], ws.path());
        let exec = desc(ToolEffect::Exec, "echo hi");
        let d = p.evaluate("shell", &exec, true);
        assert!(matches!(d.decision, Decision::Allow));
        assert_eq!(d.provenance.stage, "session_grant");
    }

    #[test]
    fn dangerous_commands_are_hard_denied() {
        for cmd in [
            "rm -rf /",
            "sudo rm -rf /*",
            "rm -fr ~",
            "echo x; rm -rf /",
            "mkfs.ext4 /dev/sda1",
            "dd if=/dev/zero of=/dev/sda",
            ":(){:|:&};:",
            "shutdown -h now",
        ] {
            assert!(
                dangerous_command_reason(cmd).is_some(),
                "expected dangerous: {cmd}"
            );
        }
        for cmd in [
            "rm -rf /tmp/build",
            "rm notes.txt",
            "git status",
            "cargo test -- --nocapture",
        ] {
            assert!(
                dangerous_command_reason(cmd).is_none(),
                "expected safe: {cmd}"
            );
        }
    }

    #[test]
    fn call_signatures_are_stable() {
        let a = call_signature("shell", &serde_json::json!({"command":"echo hi"}));
        let b = call_signature("shell", &serde_json::json!({"command":"echo hi"}));
        let c = call_signature("shell", &serde_json::json!({"command":"echo bye"}));
        assert_eq!(a, b);
        assert_ne!(a, c);
    }
}
