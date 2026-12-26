use crate::tools::PermissionDescriptor;
use globset::{GlobBuilder, GlobMatcher};
use ris_wire::{PermissionMode, PermissionProvenance, ToolEffect};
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
    home_dir: Option<PathBuf>,
    xdg_config_home: Option<PathBuf>,
    data_dir: PathBuf,
    protected_roots: Vec<PathBuf>,
    ris_config_roots: Vec<PathBuf>,
    sensitive_read_roots: Vec<PathBuf>,
    sensitive_read_files: Vec<PathBuf>,
    pub warnings: Vec<String>,
}

impl PolicyEngine {
    pub fn new(mode: PermissionMode, allow: &[String], deny: &[String], workspace: &Path) -> Self {
        let xdg_config_home = std::env::var_os("XDG_CONFIG_HOME")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from);
        Self::new_with_dirs(
            mode,
            allow,
            deny,
            workspace,
            crate::config::home_dir(),
            xdg_config_home,
            crate::config::config_home_dir(),
            crate::config::default_data_dir(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_dirs(
        mode: PermissionMode,
        allow: &[String],
        deny: &[String],
        workspace: &Path,
        home_dir: Option<PathBuf>,
        xdg_config_home: Option<PathBuf>,
        config_home: PathBuf,
        data_dir: PathBuf,
    ) -> Self {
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
        let mut ris_config_roots = Vec::new();
        let mut sensitive_read_roots = Vec::new();
        let mut sensitive_read_files = Vec::new();
        if let Some(home) = &home_dir {
            for rel in [
                ".ssh",
                ".aws",
                ".gnupg",
                ".kube",
                ".netrc",
                ".ris",
                ".config/ris",
                ".config/gh",
            ] {
                push_path_variants(&mut protected_roots, &home.join(rel));
            }
            push_path_variants(&mut ris_config_roots, &home.join(".config/ris"));
            for rel in [".ssh", ".aws", ".gnupg", ".kube"] {
                push_path_variants(&mut sensitive_read_roots, &home.join(rel));
            }
            for rel in [".netrc", ".config/ris/auth.json", ".ris/auth.json"] {
                push_path_variants(&mut sensitive_read_files, &home.join(rel));
            }
        }
        push_path_variants(&mut protected_roots, &config_home);
        push_path_variants(&mut ris_config_roots, &config_home);
        push_path_variants(&mut protected_roots, &data_dir);
        push_path_variants(&mut sensitive_read_files, &config_home.join("auth.json"));
        push_path_variants(&mut sensitive_read_files, &data_dir.join("auth.json"));
        Self {
            mode,
            allow: allow_rules,
            deny: deny_rules,
            workspace,
            home_dir,
            xdg_config_home,
            data_dir,
            protected_roots,
            ris_config_roots,
            sensitive_read_roots,
            sensitive_read_files,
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
        self.evaluate_with_context(tool, desc, &[], tool == "write_stdin", session_granted)
    }

    pub fn evaluate_with_context(
        &self,
        tool: &str,
        desc: &PermissionDescriptor,
        extra_targets: &[String],
        requires_explicit_approval: bool,
        session_granted: bool,
    ) -> PolicyDecision {
        let mut all_targets: Vec<&str> = Vec::new();
        if let Some(primary) = desc.target.as_deref() {
            all_targets.push(primary);
        }
        for extra in extra_targets {
            if !all_targets.contains(&extra.as_str()) {
                all_targets.push(extra.as_str());
            }
        }
        let primary_or_summary = desc.target.as_deref().unwrap_or(desc.summary.as_str());
        let rule_targets: Vec<&str> = if all_targets.is_empty() {
            vec![primary_or_summary]
        } else {
            all_targets.clone()
        };

        // 1. Plan mode is a hard read-only boundary.
        if self.mode == PermissionMode::Plan && !desc.effect.is_read_only() {
            return PolicyDecision::new(
                Decision::Deny,
                "plan_boundary",
                Some("plan_mode"),
                Some("Plan mode is read-only; switch mode to run this tool."),
            );
        }
        // 2a. Sensitive credential paths (~/.ssh, ~/.aws, ~/.gnupg, ~/.kube,
        // ~/.netrc, Ris auth.json): blocked for BOTH reads and writes across
        // shell commands and file tools.
        let sensitive_reason = match desc.effect {
            ToolEffect::Exec => self.shell_sensitive_credential_reason(&desc.summary),
            _ => all_targets
                .iter()
                .find_map(|target| self.sensitive_credential_path_reason(target)),
        };
        if let Some(reason) = sensitive_reason {
            return PolicyDecision::new(
                Decision::Deny,
                "protected_path",
                Some("sensitive_credential"),
                Some(&reason),
            );
        }

        // 2b. Write-protected paths. File tools describe concrete target paths;
        // shell commands are scanned for write-like operations that target a
        // protected path (read-only commands mentioning `.git/` stay allowed).
        if !desc.effect.is_read_only() {
            let reason = match desc.effect {
                ToolEffect::Exec => self.shell_protected_write_reason(&desc.summary),
                _ => all_targets
                    .iter()
                    .find_map(|target| self.protected_path_reason(target)),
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
        // 4. Explicit deny rules always win (even in yolo). Any matching target denies the call.
        for target in &rule_targets {
            if let Some(rule) = self.deny.iter().find(|r| r.matches(tool, Some(target))) {
                return PolicyDecision::new(
                    Decision::Deny,
                    "deny_rule",
                    Some(&rule.raw),
                    Some("matched an explicit deny rule"),
                );
            }
        }
        // 5a. Interactive PTY sessions and `write_stdin` cannot be statically
        // classified across chunked keystrokes or stateful REPLs, so they
        // require explicit approval in non-yolo modes unless granted for this
        // exact call.
        if (requires_explicit_approval || tool == "write_stdin")
            && self.mode != PermissionMode::Yolo
            && !session_granted
        {
            return PolicyDecision::new(
                Decision::Ask,
                "interactive_pty",
                Some("interactive_pty"),
                Some("interactive PTY session or terminal input requires explicit approval"),
            );
        }
        // 5b. Destructive shell commands (e.g. git reset --hard, force-push) ask
        // in auto mode unless granted in session. Yolo bypasses this prompt.
        if desc.effect == ToolEffect::Exec
            && self.mode != PermissionMode::Yolo
            && !session_granted
            && let Some(reason) = destructive_command_reason(&desc.summary)
        {
            return PolicyDecision::new(
                Decision::Ask,
                "destructive_command",
                Some("destructive_command"),
                Some(reason),
            );
        }
        // 6. Explicit allow rules. Multi-target calls require every target to match an allow rule.
        if let Some(first_rule) = self
            .allow
            .iter()
            .find(|r| r.matches(tool, Some(rule_targets[0])))
            && rule_targets
                .iter()
                .skip(1)
                .all(|t| self.allow.iter().any(|r| r.matches(tool, Some(t))))
        {
            return PolicyDecision::new(Decision::Allow, "allow_rule", Some(&first_rule.raw), None);
        }
        // 7. Session grant for this exact call.
        if session_granted {
            return PolicyDecision::new(
                Decision::Allow,
                "session_grant",
                Some("allow_session"),
                None,
            );
        }
        // 8. Mode defaults:
        // - Plan: hard read-only.
        // - Default (auto): allows ordinary workspace writes, shell, network, external
        //   (destructive git commands & taint re-approval still prompt).
        // - AcceptEdits: auto-allows workspace writes, asks for shell, network, external.
        // - Yolo: bypasses approvals (still bound by plan/protected/dangerous/deny).
        let (decision, detail) = match desc.effect {
            ToolEffect::ReadOnly => (Decision::Allow, "read-only tools are allowed"),
            ToolEffect::WorkspaceWrite => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Default | PermissionMode::AcceptEdits => {
                    (Decision::Allow, "workspace edits are allowed in this mode")
                }
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
            },
            ToolEffect::Exec => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
                PermissionMode::Default => {
                    (Decision::Allow, "shell execution is allowed in auto mode")
                }
                PermissionMode::AcceptEdits => (
                    Decision::Ask,
                    "shell execution requires approval in accept-edits mode",
                ),
            },
            ToolEffect::Network => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
                PermissionMode::Default => {
                    (Decision::Allow, "network access is allowed in auto mode")
                }
                PermissionMode::AcceptEdits => (
                    Decision::Ask,
                    "network access requires approval in accept-edits mode",
                ),
            },
            ToolEffect::External => match self.mode {
                PermissionMode::Plan => (Decision::Deny, "plan mode"),
                PermissionMode::Yolo => (Decision::Allow, "yolo mode"),
                PermissionMode::Default => {
                    (Decision::Allow, "external tools are allowed in auto mode")
                }
                PermissionMode::AcceptEdits => (
                    Decision::Ask,
                    "external tools require approval in accept-edits mode",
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

    /// Taint-aware re-approval check once untrusted external content has entered
    /// the current turn.
    ///
    /// - `web_search` skips taint re-approval (keeps turn tainted).
    /// - `ReadOnly` tools and pure local workspace edits are unaffected.
    /// - `Network` (`web_fetch`) and `External` (non-read-only MCP) require
    ///   re-approval in `Default`/`AcceptEdits` unless granted in session.
    /// - `Exec` requires re-approval only when the shell command has network
    ///   egress or sensitive-env access risk (sandboxed local tests pass).
    pub fn taint_reapproval_reason(
        &self,
        tool: &str,
        desc: &PermissionDescriptor,
        session_granted: bool,
        sandbox_no_network: bool,
    ) -> Option<&'static str> {
        self.taint_reapproval_reason_with_context(
            tool,
            desc,
            tool == "write_stdin",
            session_granted,
            sandbox_no_network,
        )
    }

    pub fn taint_reapproval_reason_with_context(
        &self,
        tool: &str,
        desc: &PermissionDescriptor,
        requires_explicit_approval: bool,
        session_granted: bool,
        sandbox_no_network: bool,
    ) -> Option<&'static str> {
        if self.mode == PermissionMode::Yolo || session_granted {
            return None;
        }
        if tool == "web_search" {
            return None;
        }
        if requires_explicit_approval || tool == "write_stdin" {
            return Some("tainted turn: interactive terminal session/input requires confirmation");
        }
        match desc.effect {
            ToolEffect::ReadOnly | ToolEffect::WorkspaceWrite => None,
            ToolEffect::Network => {
                Some("tainted turn: external network fetch requires confirmation")
            }
            ToolEffect::External => {
                Some("tainted turn: mutating external tool requires confirmation")
            }
            ToolEffect::Exec => {
                crate::shell_classify::classify_shell_taint_risk(&desc.summary, sandbox_no_network)
            }
        }
    }

    /// Reject any shell command that references sensitive credential stores
    /// (`~/.ssh`, `~/.aws`, `~/.gnupg`, `~/.kube`, `~/.netrc`, Ris `auth.json`),
    /// whether reading (`cat`, `<`, `grep`, `python`) or writing.
    fn shell_sensitive_credential_reason(&self, command: &str) -> Option<String> {
        for sub in crate::shell_classify::extract_shell_subcommands(command) {
            let toks = crate::shell_classify::lex_shell_command(&sub);
            for tok in &toks {
                if tok.op {
                    continue;
                }
                if let Some(reason) = self.shell_token_sensitive_reason(&tok.text) {
                    return Some(reason);
                }
            }
            for segment in sub.split([';', '&', '|', '\n']) {
                for tok in segment.split_whitespace() {
                    if let Some(reason) = self.shell_token_sensitive_reason(tok) {
                        return Some(reason);
                    }
                    // Also inspect input/output redirection targets glued to `<` or `>`.
                    let stripped = tok
                        .trim_start_matches(|c: char| c.is_ascii_digit())
                        .trim_start_matches(['<', '>', '|']);
                    if stripped != tok
                        && !stripped.is_empty()
                        && let Some(reason) = self.shell_token_sensitive_reason(stripped)
                    {
                        return Some(reason);
                    }
                }
            }
        }
        None
    }

    fn shell_token_sensitive_reason(&self, token: &str) -> Option<String> {
        let cleaned = clean_shell_path_token(token)?;
        self.sensitive_credential_path_reason(cleaned)
    }

    fn sensitive_credential_path_reason(&self, raw_target: &str) -> Option<String> {
        let trimmed = raw_target.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Check explicit home/env-variable patterns independent of current $HOME.
        let slash_norm = trimmed.replace('\\', "/");
        let lower = slash_norm.to_ascii_lowercase();
        for prefix in ["~/", "$home/", "${home}/"] {
            if let Some(rest) = lower.strip_prefix(prefix) {
                let first = rest.split('/').next().unwrap_or("");
                if matches!(first, ".ssh" | ".aws" | ".gnupg" | ".kube" | ".netrc") {
                    return Some(format!(
                        "accessing sensitive credential path `~/{first}` is blocked"
                    ));
                }
                if rest == ".config/ris/auth.json"
                    || rest == ".ris/auth.json"
                    || rest.ends_with("/ris/auth.json")
                {
                    return Some(
                        "accessing Ris credential store `auth.json` is blocked".to_string(),
                    );
                }
            }
        }
        if matches!(
            lower.as_str(),
            "~/.ssh"
                | "~/.aws"
                | "~/.gnupg"
                | "~/.kube"
                | "~/.netrc"
                | "$home/.ssh"
                | "$home/.aws"
                | "$home/.gnupg"
                | "$home/.kube"
                | "$home/.netrc"
                | "${home}/.ssh"
                | "${home}/.aws"
                | "${home}/.gnupg"
                | "${home}/.kube"
                | "${home}/.netrc"
        ) {
            return Some(format!(
                "accessing sensitive credential path `{trimmed}` is blocked"
            ));
        }
        if lower.ends_with("/.config/ris/auth.json")
            || lower.ends_with("/.ris/auth.json")
            || lower.ends_with("/ris/auth.json")
            || matches!(
                lower.as_str(),
                "$xdg_config_home/ris/auth.json"
                    | "${xdg_config_home}/ris/auth.json"
                    | "$ris_home/auth.json"
                    | "${ris_home}/auth.json"
            )
        {
            return Some("accessing Ris credential store `auth.json` is blocked".to_string());
        }

        let expanded = self.expand_path_token(trimmed);
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            self.workspace.join(expanded)
        };
        let norm = lexical_normalize(&abs);
        if let Some(reason) = self.match_sensitive_path(&norm) {
            return Some(reason);
        }
        if let Ok(canon) = abs.canonicalize()
            && let Some(reason) = self.match_sensitive_path(&canon)
        {
            return Some(reason);
        } else if let Some(resolved) = resolve_existing_ancestor(&abs)
            && let Some(reason) = self.match_sensitive_path(&resolved)
        {
            return Some(reason);
        }
        None
    }

    fn match_sensitive_path(&self, path: &Path) -> Option<String> {
        for root in &self.sensitive_read_roots {
            if path.starts_with(root) {
                return Some(format!(
                    "accessing sensitive credential path `{}` is blocked",
                    root.display()
                ));
            }
        }
        for file in &self.sensitive_read_files {
            if path == file {
                return Some(format!(
                    "accessing sensitive credential file `{}` is blocked",
                    file.display()
                ));
            }
        }
        None
    }

    fn match_protected_root(&self, path: &Path) -> Option<String> {
        for root in &self.protected_roots {
            if path.starts_with(root) {
                if self.ris_config_roots.iter().any(|r| r == root) {
                    return Some(format!(
                        "writing under protected path `{}` is blocked; use `/model default [provider/model]`, `ris models default <provider/model>`, or `ris auth login` to update Ris settings safely",
                        root.display()
                    ));
                }
                return Some(format!(
                    "writing under protected path `{}` is blocked",
                    root.display()
                ));
            }
        }
        None
    }

    /// Shell-aware protected path check: reject commands that perform a
    /// write-like operation (redirection, mutating command, `sed -i`, `-delete`,
    /// `git config` writes, `sh -c`/`eval` nesting, interpreter writes)
    /// touching `.git` or a protected home/config directory. Commands like
    /// `cat .git/HEAD`, `git status`, `git config --list`, and
    /// `cat ~/.config/ris/config.toml` remain allowed.
    fn shell_protected_write_reason(&self, command: &str) -> Option<String> {
        if let Some(reason) = crate::shell_classify::classify_protected_git_command(command) {
            return Some(reason.to_string());
        }
        crate::shell_classify::classify_protected_write_command(command, |word| {
            self.shell_word_protected_reason(word)
        })
    }

    fn shell_word_protected_reason(&self, word: &str) -> Option<String> {
        if let Some(reason) = self.shell_token_protected_reason(word) {
            return Some(reason);
        }
        // Inspect embedded path literals inside inline scripts (e.g.
        // `python3 -c "open('~/.config/ris/config.toml','w').write('x')"`).
        for fragment in word.split(['\'', '"', '`', '(', ')', ',', ';', '\n', '\r', '\t', ' ']) {
            if fragment.is_empty() || fragment == word {
                continue;
            }
            if let Some(reason) = self.shell_token_protected_reason(fragment) {
                return Some(reason);
            }
        }
        None
    }

    fn shell_token_protected_reason(&self, token: &str) -> Option<String> {
        let path_part = clean_shell_path_token(token)?;
        if let Some(reason) = self.protected_path_reason(path_part) {
            return Some(reason);
        }
        let expanded = self.expand_path_token(path_part);
        if expanded.is_absolute() {
            let norm = lexical_normalize(&expanded);
            if let Some(reason) = self.match_protected_root(&norm) {
                return Some(reason);
            }
        }
        None
    }

    pub fn protected_path_reason(&self, target: &str) -> Option<String> {
        if crate::shell_classify::is_git_metadata_path(target) {
            return Some("writing inside `.git` metadata is blocked".into());
        }
        let expanded = self.expand_path_token(target);
        let abs = if expanded.is_absolute() {
            expanded
        } else {
            self.workspace.join(expanded)
        };
        let norm = lexical_normalize(&abs);
        if crate::shell_classify::is_git_metadata_path(&norm.to_string_lossy()) {
            return Some("writing inside `.git` metadata is blocked".into());
        }
        // Defeat workspace-internal symlinks targeting `.git/...` or protected roots,
        // including newly created files whose parent (or deeper ancestor) is a symlink.
        if let Ok(canon) = abs.canonicalize() {
            if crate::shell_classify::is_git_metadata_path(&canon.to_string_lossy()) {
                return Some("writing through symlink into `.git` metadata is blocked".into());
            }
            if let Some(reason) = self.match_protected_root(&canon) {
                return Some(reason);
            }
        } else if let Some(resolved) = resolve_existing_ancestor(&abs) {
            if crate::shell_classify::is_git_metadata_path(&resolved.to_string_lossy()) {
                return Some("writing through symlink into `.git` metadata is blocked".into());
            }
            if let Some(reason) = self.match_protected_root(&resolved) {
                return Some(reason);
            }
        }
        self.match_protected_root(&norm)
    }

    fn expand_path_token(&self, path_part: &str) -> PathBuf {
        if let Some(home) = &self.home_dir {
            if path_part == "~" || path_part == "$HOME" || path_part == "${HOME}" {
                return home.clone();
            }
            if let Some(rest) = path_part
                .strip_prefix("~/")
                .or_else(|| path_part.strip_prefix("$HOME/"))
                .or_else(|| path_part.strip_prefix("${HOME}/"))
            {
                return home.join(rest);
            }
        }
        if let Some(xdg) = &self.xdg_config_home {
            if path_part == "$XDG_CONFIG_HOME" || path_part == "${XDG_CONFIG_HOME}" {
                return xdg.clone();
            }
            if let Some(rest) = path_part
                .strip_prefix("$XDG_CONFIG_HOME/")
                .or_else(|| path_part.strip_prefix("${XDG_CONFIG_HOME}/"))
            {
                return xdg.join(rest);
            }
        }
        if path_part == "$RIS_HOME" || path_part == "${RIS_HOME}" {
            return self.data_dir.clone();
        }
        if let Some(rest) = path_part
            .strip_prefix("$RIS_HOME/")
            .or_else(|| path_part.strip_prefix("${RIS_HOME}/"))
        {
            return self.data_dir.join(rest);
        }
        PathBuf::from(path_part)
    }
}

fn push_unique_path(list: &mut Vec<PathBuf>, path: PathBuf) {
    if !list.iter().any(|existing| existing == &path) {
        list.push(path);
    }
}

fn push_path_variants(list: &mut Vec<PathBuf>, path: &Path) {
    push_unique_path(list, lexical_normalize(path));
    if let Ok(canon) = path.canonicalize() {
        push_unique_path(list, canon);
    } else if let Some(resolved) = resolve_existing_ancestor(path) {
        push_unique_path(list, lexical_normalize(&resolved));
    }
}

fn resolve_existing_ancestor(path: &Path) -> Option<PathBuf> {
    let mut cur = path;
    let mut suffix = Vec::new();
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            suffix.push(name.to_os_string());
        }
        if let Ok(canon) = parent.canonicalize() {
            let mut resolved = canon;
            for part in suffix.into_iter().rev() {
                resolved.push(part);
            }
            return Some(resolved);
        }
        cur = parent;
    }
    None
}

fn clean_shell_path_token(token: &str) -> Option<&str> {
    let cleaned = token.trim_matches(|c: char| {
        matches!(
            c,
            '\'' | '"' | '`' | '(' | ')' | ';' | ',' | ':' | '[' | ']'
        )
    });
    if cleaned.is_empty() {
        return None;
    }
    let path_part = cleaned
        .rsplit_once('=')
        .map(|(_, rhs)| rhs.trim_matches(|c: char| matches!(c, '\'' | '"' | '`')))
        .unwrap_or(cleaned);
    if path_part.is_empty() {
        None
    } else {
        Some(path_part)
    }
}

pub(crate) fn lexical_normalize(p: &Path) -> PathBuf {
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
    for sub in crate::shell_classify::extract_shell_subcommands(command) {
        if let Some(reason) = dangerous_command_reason_single(&sub) {
            return Some(reason);
        }
    }
    None
}

fn dangerous_command_reason_single(command: &str) -> Option<&'static str> {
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

/// Detect destructive shell commands (e.g. `git reset --hard`, `git clean -f`,
/// `git push --force`, `git checkout -- .`) that require confirmation in `auto`
/// mode but are bypassed in `yolo` mode.
pub fn destructive_command_reason(command: &str) -> Option<&'static str> {
    for sub in crate::shell_classify::extract_shell_subcommands(command) {
        if let Some(reason) = destructive_command_reason_single(&sub) {
            return Some(reason);
        }
    }
    None
}

fn destructive_command_reason_single(command: &str) -> Option<&'static str> {
    let lower = command.to_ascii_lowercase();
    for seg in lower.split([';', '&', '|', '\n']) {
        let tokens: Vec<&str> = seg.split_whitespace().collect();
        let Some(git_pos) = tokens
            .iter()
            .position(|t| *t == "git" || t.ends_with("/git"))
        else {
            continue;
        };
        // Skip global git flags like `-C <dir>` or `-c <k=v>` to find the subcommand.
        let mut i = git_pos + 1;
        while i < tokens.len() {
            let t = tokens[i];
            if matches!(t, "-c" | "-C" | "--git-dir" | "--work-tree") {
                i += 2;
            } else if t.starts_with('-') {
                i += 1;
            } else {
                break;
            }
        }
        let Some(&sub) = tokens.get(i) else {
            continue;
        };
        let rest = &tokens[i + 1..];
        match sub {
            "reset" if rest.contains(&"--hard") => {
                return Some("destructive git reset --hard requires approval in auto mode");
            }
            "clean"
                if rest.iter().any(|t| {
                    *t == "--force"
                        || (t.starts_with('-') && !t.starts_with("--") && t.contains('f'))
                }) =>
            {
                return Some("destructive git clean -f requires approval in auto mode");
            }
            "push"
                if rest.iter().any(|t| {
                    matches!(*t, "-f" | "--force" | "--force-with-lease")
                        || t.starts_with("--force-with-lease=")
                }) =>
            {
                return Some("destructive git push --force requires approval in auto mode");
            }
            "checkout" if rest.windows(2).any(|w| w == ["--", "."]) => {
                return Some("destructive git checkout -- . requires approval in auto mode");
            }
            _ => {}
        }
    }
    None
}

/// Stable signature of an exact tool call.
pub fn call_signature(tool: &str, args: &Value) -> String {
    let canonical = serde_json::to_string(args).unwrap_or_else(|_| "null".into());
    let input = format!("{tool}\n{canonical}");
    crate::store::sha256_hex(input.as_bytes())
}

/// Scoped session-grant key used for `AllowSession`.
///
/// Instead of binding a session grant to every exact argument byte (so changing
/// `limit=10` to `limit=5` or `max_chars` re-prompts), grants are scoped to the
/// resource and operation boundary the user understands while keeping risky or
/// credentialed operations exact:
/// - Public HTTPS read-only network fetches (`web_fetch`): scoped to the HTTPS origin(s).
/// - Workspace file reads/writes: scoped to the tool + target parent directory.
/// - Shell commands: high-risk/destructive or chained commands stay exact; simple
///   commands scope to program (+ git/cargo subcommand).
/// - External/MCP tools: scoped to server + tool name.
pub fn session_grant_key(tool: &str, args: &Value, desc: &PermissionDescriptor) -> String {
    if matches!(tool, "browser" | "write_stdin") || (tool == "shell" && args["pty"] == true) {
        return call_signature(tool, args);
    }
    match desc.effect {
        ToolEffect::Network => {
            if let Some(origin) = public_https_origin(args) {
                return format!("net_origin:{tool}:{origin}");
            }
            call_signature(tool, args)
        }
        ToolEffect::ReadOnly => {
            if let Some(dir) = target_scope_dir(desc.target.as_deref()) {
                return format!("read:{tool}:{dir}");
            }
            format!("read:{tool}")
        }
        ToolEffect::WorkspaceWrite => {
            if let Some(dir) = target_scope_dir(desc.target.as_deref()) {
                return format!("write:{tool}:{dir}");
            }
            call_signature(tool, args)
        }
        ToolEffect::Exec => {
            let cmd = desc.summary.trim();
            if dangerous_command_reason(cmd).is_some()
                || destructive_command_reason(cmd).is_some()
                || has_shell_metacharacters(cmd)
            {
                return call_signature(tool, args);
            }
            if let Some(prefix) = safe_shell_scope(cmd) {
                return format!("exec:{prefix}");
            }
            call_signature(tool, args)
        }
        ToolEffect::External => {
            format!("ext:{tool}")
        }
    }
}

fn parse_single_public_https_origin(raw_url: &str) -> Option<String> {
    let trimmed = raw_url.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    if parsed.scheme() != "https" {
        return None;
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return None;
    }
    let host = parsed.host_str()?.to_ascii_lowercase();
    if crate::tools::web::is_private_host(&host) {
        return None;
    }
    match parsed.port() {
        Some(port) => Some(format!("https://{host}:{port}")),
        None => Some(format!("https://{host}")),
    }
}

fn public_https_origin(args: &Value) -> Option<String> {
    // Reject non-GET/HEAD methods or custom headers/auth from origin-wide reuse.
    if let Some(method) = args.get("method").and_then(|v| v.as_str())
        && !matches!(method.to_ascii_uppercase().as_str(), "GET" | "HEAD")
    {
        return None;
    }
    if args.get("headers").is_some()
        || args.get("authorization").is_some()
        || args.get("cookie").is_some()
        || args.get("cookies").is_some()
    {
        return None;
    }
    let mut origins: Vec<String> = Vec::new();
    if let Some(u_val) = args.get("url")
        && !u_val.is_null()
    {
        let raw = u_val.as_str()?.trim();
        if !raw.is_empty() {
            origins.push(parse_single_public_https_origin(raw)?);
        }
    }
    if let Some(urls_val) = args.get("urls")
        && !urls_val.is_null()
    {
        let arr = urls_val.as_array()?;
        for item in arr {
            let raw = item.as_str()?.trim();
            if raw.is_empty() {
                continue;
            }
            origins.push(parse_single_public_https_origin(raw)?);
        }
    }
    if origins.is_empty() {
        return None;
    }
    origins.sort();
    origins.dedup();
    Some(origins.join(","))
}

fn target_scope_dir(target: Option<&str>) -> Option<String> {
    let raw = target?.trim();
    if raw.is_empty() {
        return None;
    }
    let p = Path::new(raw);
    let parent = p.parent().unwrap_or(Path::new("."));
    let s = parent.to_string_lossy().replace('\\', "/");
    if s.is_empty() {
        Some(".".to_string())
    } else {
        Some(s)
    }
}

fn has_shell_metacharacters(cmd: &str) -> bool {
    cmd.contains(';')
        || cmd.contains('&')
        || cmd.contains('|')
        || cmd.contains('>')
        || cmd.contains('<')
        || cmd.contains('`')
        || cmd.contains("$(")
        || cmd.contains('\n')
}

fn safe_shell_scope(cmd: &str) -> Option<String> {
    let mut tokens = cmd.split_whitespace();
    let prog = tokens.next()?;
    let bin = prog.rsplit('/').next().unwrap_or(prog);
    if bin.is_empty() {
        return None;
    }
    if matches!(
        bin,
        "git" | "cargo" | "npm" | "pnpm" | "yarn" | "go" | "zig" | "docker"
    ) && let Some(sub) = tokens.next()
        && !sub.starts_with('-')
    {
        return Some(format!("{bin} {sub}"));
    }
    Some(bin.to_string())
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

        let auto = PolicyEngine::new(PermissionMode::Default, &[], &[], ws.path());
        assert!(matches!(
            auto.evaluate("write", &write, false).decision,
            Decision::Allow
        ));
        assert!(matches!(
            auto.evaluate("shell", &exec, false).decision,
            Decision::Allow
        ));
        let destructive = desc(ToolEffect::Exec, "git reset --hard");
        assert!(matches!(
            auto.evaluate("shell", &destructive, false).decision,
            Decision::Ask
        ));
        assert!(matches!(
            auto.evaluate("shell", &destructive, true).decision,
            Decision::Allow
        ));

        let yolo = PolicyEngine::new(PermissionMode::Yolo, &[], &[], ws.path());
        assert!(matches!(
            yolo.evaluate("shell", &exec, false).decision,
            Decision::Allow
        ));
        assert!(matches!(
            yolo.evaluate("shell", &destructive, false).decision,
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
    fn shell_protected_paths_allow_git_reads_but_block_writes_and_credential_reads() {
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
            "git config core.hooksPath /tmp/evil",
            "sh -c 'echo x > .git/config'",
            "python3 -c \"open('.git/hooks/pre-commit','w').write('x')\"",
        ] {
            let d = p.evaluate("shell", &desc(ToolEffect::Exec, cmd), false);
            assert!(
                matches!(d.decision, Decision::Deny),
                "protected write should be denied: {cmd} -> {d:?}"
            );
            assert_eq!(d.provenance.stage, "protected_path", "{cmd}");
        }

        // Sensitive credential reads via shell AND read tool are blocked even in Auto & Yolo!
        let auto = PolicyEngine::new(PermissionMode::Default, &[], &[], ws.path());
        for cmd in [
            "cat ~/.ssh/id_rsa",
            "head -n 5 $HOME/.aws/credentials",
            "cat ${HOME}/.gnupg/secring.gpg",
            "cat ~/.kube/config",
            "cat ~/.netrc",
            "cat ~/.config/ris/auth.json",
            "cat ~/.ris/auth.json",
            "grep api_key <~/.config/ris/auth.json",
        ] {
            for engine in [&auto, &p] {
                let d = engine.evaluate("shell", &desc(ToolEffect::Exec, cmd), true);
                assert!(
                    matches!(d.decision, Decision::Deny),
                    "credential read via shell must be denied: {cmd} -> {d:?}"
                );
                assert_eq!(d.provenance.stage, "protected_path", "{cmd}");
            }
        }
        for target in [
            "~/.ssh/id_rsa",
            "~/.aws/credentials",
            "~/.gnupg/trustdb.gpg",
            "~/.kube/config",
            "~/.netrc",
            "~/.config/ris/auth.json",
        ] {
            let d = auto.evaluate("read", &desc(ToolEffect::ReadOnly, target), true);
            assert!(
                matches!(d.decision, Decision::Deny),
                "credential read via read tool must be denied: {target} -> {d:?}"
            );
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

    #[test]
    fn session_grant_key_scopes_https_origin_for_url_and_urls_and_keeps_risky_calls_exact() {
        let net_desc = desc(
            ToolEffect::Network,
            "https://api.zhihu.com/topstory/hot-lists/total?limit=10",
        );
        let k1 = session_grant_key(
            "web_fetch",
            &serde_json::json!({"url": "https://api.zhihu.com/topstory/hot-lists/total?limit=10", "max_chars": 6000}),
            &net_desc,
        );
        let k2 = session_grant_key(
            "web_fetch",
            &serde_json::json!({"url": "https://api.zhihu.com/topstory/hot-lists/total?limit=5", "max_chars": 20000}),
            &net_desc,
        );
        let k_urls_same_origin = session_grant_key(
            "web_fetch",
            &serde_json::json!({"urls": ["https://api.zhihu.com/a", "https://api.zhihu.com/b"], "select": "data[0]"}),
            &net_desc,
        );
        assert_eq!(k1, k2);
        assert_eq!(k1, k_urls_same_origin);

        // Multi-origin `urls` produces a deterministic order-independent HTTPS origin grant key.
        let k_multi_a = session_grant_key(
            "web_fetch",
            &serde_json::json!({"urls": ["https://b.example.com/1", "https://a.example.com/2"]}),
            &net_desc,
        );
        let k_multi_b = session_grant_key(
            "web_fetch",
            &serde_json::json!({"urls": ["https://a.example.com/other", "https://b.example.com/other"], "max_chars": 5000}),
            &net_desc,
        );
        assert_eq!(k_multi_a, k_multi_b);
        assert!(
            k_multi_a
                .starts_with("net_origin:web_fetch:https://a.example.com,https://b.example.com")
        );

        // Any HTTP or private host in `urls` falls back to exact call signature.
        let k_mixed_http = session_grant_key(
            "web_fetch",
            &serde_json::json!({"urls": ["https://a.example.com/1", "http://b.example.com/2"]}),
            &net_desc,
        );
        assert!(!k_mixed_http.starts_with("net_origin:"));

        let k_other_origin = session_grant_key(
            "web_fetch",
            &serde_json::json!({"url": "https://example.com/api"}),
            &desc(ToolEffect::Network, "https://example.com/api"),
        );
        let k_auth = session_grant_key(
            "web_fetch",
            &serde_json::json!({"url": "https://api.zhihu.com/me", "headers": {"Authorization": "Bearer x"}}),
            &net_desc,
        );
        assert_ne!(k1, k_other_origin);
        assert_ne!(k1, k_auth);

        // Destructive shell commands keep exact call scope.
        let d1 = session_grant_key(
            "shell",
            &serde_json::json!({"command": "git reset --hard HEAD~1"}),
            &desc(ToolEffect::Exec, "git reset --hard HEAD~1"),
        );
        let d2 = session_grant_key(
            "shell",
            &serde_json::json!({"command": "git reset --hard HEAD~2"}),
            &desc(ToolEffect::Exec, "git reset --hard HEAD~2"),
        );
        assert_ne!(d1, d2);

        // Simple non-destructive shell commands share program+subcommand scope.
        let s1 = session_grant_key(
            "shell",
            &serde_json::json!({"command": "cargo test -p ris-core"}),
            &desc(ToolEffect::Exec, "cargo test -p ris-core"),
        );
        let s2 = session_grant_key(
            "shell",
            &serde_json::json!({"command": "cargo test -p ris-tui"}),
            &desc(ToolEffect::Exec, "cargo test -p ris-tui"),
        );
        assert_eq!(s1, s2);
    }

    #[test]
    fn ris_config_writes_are_deeply_blocked_with_hint_while_reads_stay_allowed() {
        let ws = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let xdg = fake_home.path().join("custom-xdg");
        let config_home = xdg.join("ris");
        let data_dir = fake_home.path().join("custom-ris-home");
        std::fs::create_dir_all(&config_home).unwrap();
        std::fs::create_dir_all(&data_dir).unwrap();

        let p = PolicyEngine::new_with_dirs(
            PermissionMode::Yolo,
            &[],
            &[],
            ws.path(),
            Some(fake_home.path().to_path_buf()),
            Some(xdg.clone()),
            config_home.clone(),
            data_dir.clone(),
        );

        let cfg_file = config_home.join("config.toml");
        let cfg_str = cfg_file.to_string_lossy().to_string();
        let data_file = data_dir.join("trusted_projects.json");
        let data_str = data_file.to_string_lossy().to_string();

        // Reading config.toml (via shell or python) stays allowed.
        for cmd in [
            "cat ~/.config/ris/config.toml".to_string(),
            format!("cat {cfg_str}"),
            format!("python3 -c \"print(open('{cfg_str}').read())\""),
        ] {
            let d = p.evaluate("shell", &desc(ToolEffect::Exec, &cmd), false);
            assert!(
                matches!(d.decision, Decision::Allow),
                "read-only config access should be allowed: {cmd} -> {d:?}"
            );
        }

        // Direct writes, wrapped writes, sh -c / eval, find -exec, awk -i, and interpreter writes
        // targeting ~/.config/ris, custom XDG_CONFIG_HOME/ris, or RIS_HOME are all blocked in YOLO.
        for cmd in [
            "printf 'model = {}' > ~/.config/ris/config.toml".to_string(),
            "sh -c 'printf x > ~/.config/ris/config.toml'".to_string(),
            "eval \"echo x > ~/.config/ris/config.toml\"".to_string(),
            "python3 -c \"open('~/.config/ris/config.toml','w').write('x')\"".to_string(),
            format!("node -e \"require('fs').writeFileSync('{cfg_str}', 'x')\""),
            "echo x > $XDG_CONFIG_HOME/ris/config.toml".to_string(),
            "echo x > $RIS_HOME/trusted_projects.json".to_string(),
            format!("awk -i inplace '{{print}}' {cfg_str}"),
            format!(
                "find {} -name config.toml -exec rm {{}} +",
                config_home.display()
            ),
            format!("env tee {data_str}"),
        ] {
            let d = p.evaluate("shell", &desc(ToolEffect::Exec, &cmd), false);
            assert!(
                matches!(d.decision, Decision::Deny),
                "protected write should be denied in yolo: {cmd} -> {d:?}"
            );
            assert_eq!(d.provenance.stage, "protected_path", "{cmd}");
        }

        // Blocking writes under Ris config root includes actionable safe-settings guidance.
        let direct = p.evaluate("write", &desc(ToolEffect::WorkspaceWrite, &cfg_str), false);
        assert!(matches!(direct.decision, Decision::Deny));
        let detail = direct.provenance.detail.unwrap_or_default();
        assert!(
            detail.contains("/model default") && detail.contains("ris models default"),
            "expected actionable Ris settings hint, got: {detail}"
        );

        // Custom XDG/RIS_HOME auth.json reads remain blocked too.
        for cmd in [
            "cat $XDG_CONFIG_HOME/ris/auth.json",
            "cat $RIS_HOME/auth.json",
        ] {
            let d = p.evaluate("shell", &desc(ToolEffect::Exec, cmd), false);
            assert!(
                matches!(d.decision, Decision::Deny),
                "custom auth.json read should be denied: {cmd} -> {d:?}"
            );
            assert_eq!(d.provenance.stage, "protected_path", "{cmd}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn symlink_to_protected_root_blocks_creating_new_files() {
        let ws = tempfile::tempdir().unwrap();
        let fake_home = tempfile::tempdir().unwrap();
        let config_home = fake_home.path().join(".config").join("ris");
        std::fs::create_dir_all(&config_home).unwrap();
        let link = ws.path().join("ris_cfg_link");
        std::os::unix::fs::symlink(&config_home, &link).unwrap();

        let p = PolicyEngine::new_with_dirs(
            PermissionMode::Yolo,
            &[],
            &[],
            ws.path(),
            Some(fake_home.path().to_path_buf()),
            None,
            config_home,
            fake_home.path().join(".ris"),
        );

        for target in ["ris_cfg_link/new.toml", "ris_cfg_link/nested/new.toml"] {
            let d = p.evaluate("write", &desc(ToolEffect::WorkspaceWrite, target), false);
            assert!(
                matches!(d.decision, Decision::Deny),
                "new file through symlink to protected root must be denied: {target} -> {d:?}"
            );
            assert_eq!(d.provenance.stage, "protected_path", "{target}");
        }
    }

    #[test]
    fn interactive_pty_multi_target_and_substitution_hardening() {
        let ws = tempfile::tempdir().unwrap();
        let p = PolicyEngine::new(
            PermissionMode::Default,
            &[],
            &["*(**/.env)".to_string()],
            ws.path(),
        );

        // Interactive PTY and write_stdin must always prompt in Default mode and under taint.
        let pty_desc = desc(ToolEffect::Exec, "sh");
        let d_pty = p.evaluate_with_context("shell", &pty_desc, &[], true, false);
        assert!(matches!(d_pty.decision, Decision::Ask), "{d_pty:?}");
        assert_eq!(d_pty.provenance.stage, "interactive_pty");

        let ws_desc = desc(ToolEffect::Exec, "rm -rf .git\n");
        let d_ws = p.evaluate("write_stdin", &ws_desc, false);
        assert!(matches!(d_ws.decision, Decision::Deny), "{d_ws:?}");
        let benign_stdin = desc(ToolEffect::Exec, "print(42)\n");
        let d_stdin = p.evaluate("write_stdin", &benign_stdin, false);
        assert!(matches!(d_stdin.decision, Decision::Ask), "{d_stdin:?}");
        assert!(
            p.taint_reapproval_reason_with_context("shell", &pty_desc, true, false, true)
                .is_some()
        );

        // Command substitution inside double quotes is caught by dangerous/destructive checks.
        assert!(dangerous_command_reason(r#"echo "$(rm -rf /)""#).is_some());
        assert!(destructive_command_reason(r#"echo "$(git reset --hard)""#).is_some());

        // Secondary target in extra_targets cannot bypass deny rules or `.git` protection.
        let multi = desc(ToolEffect::WorkspaceWrite, "src/ok.rs");
        let d_deny = p.evaluate_with_context(
            "apply_patch",
            &multi,
            &["src/ok.rs".into(), "sub/.env".into()],
            false,
            false,
        );
        assert!(matches!(d_deny.decision, Decision::Deny), "{d_deny:?}");
        assert_eq!(d_deny.provenance.stage, "deny_rule");

        let d_git = p.evaluate_with_context(
            "move_file",
            &multi,
            &[".git/config".into(), "public.txt".into()],
            false,
            false,
        );
        assert!(matches!(d_git.decision, Decision::Deny), "{d_git:?}");
        assert_eq!(d_git.provenance.stage, "protected_path");
    }
}
