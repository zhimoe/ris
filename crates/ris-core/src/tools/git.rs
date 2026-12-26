//! Structured read-only Git tools (`git_status`, `git_diff`, `git_log`).
//!
//! All tools are `ToolEffect::ReadOnly`, concurrency-safe, and executed inside
//! the session's `Sandbox` with bounded output so they integrate cleanly with
//! TUI `ToolCat::Git` grouping without invoking freeform shell writes.

use crate::provider::ToolSpec;
use crate::sandbox::ExecRequest;
use crate::tools::{
    PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, head_tail_bytes, parse_args,
};
use async_trait::async_trait;
use ris_wire::{ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};

const GIT_TIMEOUT_MS: u64 = 15_000;
const MAX_GIT_OUTPUT_BYTES: usize = 32_768;

async fn run_git_readonly(ctx: &ToolContext, args: Vec<String>) -> Result<String, ToolError> {
    let req = ExecRequest::new("git")
        .args([
            "--no-optional-locks",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-c",
            "diff.external=",
            "-c",
            "core.pager=cat",
        ])
        .args(args)
        .cwd(ctx.workspace.clone())
        .timeout_ms(GIT_TIMEOUT_MS)
        .max_output_bytes(MAX_GIT_OUTPUT_BYTES * 2);
    let out = ctx
        .sandbox
        .execute(req, Some(ctx.cancel.clone()))
        .await
        .map_err(|e| ToolError::Failed(format!("git failed to launch: {e}")))?;
    if out.cancelled {
        return Err(ToolError::Cancelled);
    }
    if out.timed_out {
        return Err(ToolError::Failed("git command timed out".into()));
    }
    if out.exit_code != Some(0) {
        let msg = if !out.stderr.trim().is_empty() {
            out.stderr.trim().to_string()
        } else {
            format!("git exited with {:?}", out.exit_code)
        };
        return Err(ToolError::Failed(msg));
    }
    let (clipped, omitted) = head_tail_bytes(out.stdout.trim_end(), MAX_GIT_OUTPUT_BYTES);
    if omitted > 0 {
        Ok(format!("{clipped}\n... ({omitted} bytes omitted)"))
    } else {
        Ok(clipped)
    }
}

pub struct GitStatusTool;

#[async_trait]
impl Tool for GitStatusTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_status".into(),
            description:
                "Show concise working-tree Git status (branch and modified/untracked files).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {}
            }),
        }
    }

    fn permission(&self, _args: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: "git status".into(),
            target: Some("git_status".into()),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, _args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let out = run_git_readonly(
            ctx,
            vec!["status".into(), "--short".into(), "--branch".into()],
        )
        .await?;
        let changed = out.lines().skip(1).filter(|l| !l.trim().is_empty()).count();
        let pres =
            ToolPresentation::new(ToolKind::Read, "git status").with_summary(if changed == 0 {
                "clean".into()
            } else {
                format!("{changed} changed")
            });
        Ok(ToolOutcome::ok(out, pres))
    }
}

pub struct GitDiffTool;

#[derive(Deserialize, Default)]
struct GitDiffArgs {
    #[serde(default)]
    staged: bool,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    stat: bool,
}

#[async_trait]
impl Tool for GitDiffTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_diff".into(),
            description: "Show Git diff for unstaged or staged changes, optionally scoped to a path or --stat summary.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "staged": {"type": "boolean", "description": "Inspect staged (--cached) changes."},
                    "path": {"type": "string", "description": "Optional workspace-relative path filter."},
                    "stat": {"type": "boolean", "description": "Return diffstat summary only."}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let path = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("git diff {path}"),
            target: Some(path.to_string()),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: GitDiffArgs = parse_args(&args)?;
        let mut cmd = vec![
            "diff".to_string(),
            "--no-ext-diff".into(),
            "--no-textconv".into(),
        ];
        if args.staged {
            cmd.push("--cached".into());
        }
        if args.stat {
            cmd.push("--stat".into());
        }
        if let Some(p) = args
            .path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (_, rel) = crate::tools::fs::resolve_workspace_path(&ctx.workspace, p)?;
            cmd.push("--".into());
            cmd.push(rel);
        }
        let out = run_git_readonly(ctx, cmd).await?;
        let pres =
            ToolPresentation::new(ToolKind::Read, "git diff").with_summary(if out.is_empty() {
                "no diff".into()
            } else {
                format!("{} lines", out.lines().count())
            });
        let text = if out.is_empty() {
            "No diff.".to_string()
        } else {
            out
        };
        Ok(ToolOutcome::ok(text, pres))
    }
}

pub struct GitLogTool;

#[derive(Deserialize, Default)]
struct GitLogArgs {
    #[serde(default)]
    limit: Option<usize>,
    #[serde(default)]
    path: Option<String>,
}

#[async_trait]
impl Tool for GitLogTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_log".into(),
            description: "Show recent Git commit history (concise oneline format).".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "limit": {"type": "integer", "description": "Number of commits (default 15, max 50)."},
                    "path": {"type": "string", "description": "Optional workspace-relative path filter."}
                }
            }),
        }
    }

    fn permission(&self, _args: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: "git log".into(),
            target: Some("git_log".into()),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        true
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: GitLogArgs = parse_args(&args)?;
        let limit = args.limit.unwrap_or(15).clamp(1, 50);
        let mut cmd = vec![
            "log".into(),
            format!("-n{limit}"),
            "--oneline".into(),
            "--decorate".into(),
        ];
        if let Some(p) = args
            .path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let (_, rel) = crate::tools::fs::resolve_workspace_path(&ctx.workspace, p)?;
            cmd.push("--".into());
            cmd.push(rel);
        }
        let out = run_git_readonly(ctx, cmd).await?;
        let count = out.lines().filter(|l| !l.trim().is_empty()).count();
        let pres = ToolPresentation::new(ToolKind::Read, "git log")
            .with_summary(format!("{count} commits"));
        Ok(ToolOutcome::ok(out, pres))
    }
}

/// History and review operations with fixed argv, literal paths, and no writes.
pub struct GitInspectTool;
#[async_trait]
impl Tool for GitInspectTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec{name:"git_inspect".into(),description:"Inspect branches, worktrees, a commit (show), blame for a file, changed_files, or diff_base from merge-base to HEAD. revision defaults to HEAD. Use git_status for untracked files.".into(),input_schema:json!({"type":"object","required":["action"],"properties":{"action":{"enum":["branches","worktrees","show","blame","changed_files","diff_base"],"type":"string"},"revision":{"type":"string"},"path":{"type":"string"}}})}
    }
    fn permission(&self, args: &Value) -> PermissionDescriptor {
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("git {}", args["action"]),
            target: Some(args["path"].as_str().unwrap_or(".").into()),
            preview: None,
        }
    }
    fn concurrency_safe(&self, _: &Value) -> bool {
        true
    }
    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let action = args["action"].as_str().unwrap_or_default();
        let rev = args["revision"].as_str().unwrap_or("HEAD");
        if rev.is_empty()
            || rev.starts_with('-')
            || rev.contains("..")
            || !rev
                .chars()
                .all(|c| c.is_alphanumeric() || "._-/~^".contains(c))
        {
            return Err(ToolError::InvalidArgs(
                "expected a single commit or branch name".into(),
            ));
        }
        let range = format!("{rev}...HEAD");
        let mut cmd = match action {
            "branches" => vec!["branch", "--list", "--all", "--no-color"],
            "worktrees" => vec!["worktree", "list", "--porcelain"],
            "show" => vec!["show", "--no-ext-diff", "--no-textconv", rev, "--"],
            "blame" => vec!["blame", "--no-textconv", rev, "--"],
            "changed_files" => vec![
                "diff",
                "--no-ext-diff",
                "--no-textconv",
                "--name-status",
                rev,
                "--",
            ],
            "diff_base" => vec!["diff", "--no-ext-diff", "--no-textconv", &range, "--"],
            _ => return Err(ToolError::InvalidArgs("unknown git inspection".into())),
        }
        .into_iter()
        .map(String::from)
        .collect::<Vec<_>>();
        if let Some(path) = args["path"].as_str().filter(|p| !p.is_empty()) {
            if matches!(action, "branches" | "worktrees") {
                return Err(ToolError::InvalidArgs("path not applicable".into()));
            }
            cmd.push(super::fs::resolve_workspace_path(&ctx.workspace, path)?.1);
        } else if action == "blame" {
            return Err(ToolError::InvalidArgs("blame requires path".into()));
        }
        let text = run_git_readonly(ctx, cmd).await?;
        Ok(ToolOutcome::ok(
            text,
            ToolPresentation::new(ToolKind::Read, format!("git {action}")),
        ))
    }
}
