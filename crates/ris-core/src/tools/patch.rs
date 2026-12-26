//! Multi-file atomic patch tool (`apply_patch`).
//!
//! Supports the Codex / Mote patch envelope (`*** Begin Patch` ... `*** End Patch`)
//! with `*** Add File:`, `*** Update File:`, `*** Move to:`, and `*** Delete File:`
//! operations. Every file operation validates workspace boundaries, blocks `.git`
//! metadata, checks `FileStateCache` read-before-edit invariants, writes via
//! `SafeWorkspace` (`O_NOFOLLOW`), and returns `FileMutationData` so `/rewind`
//! can undo all changes atomically.

use crate::provider::ToolSpec;
use crate::safe_fs::{FileOps, SafeWorkspace};
use crate::tools::fs::{
    diff_texts, resolve_workspace_path, safe_remove_workspace, safe_write_workspace,
};
use crate::tools::{
    FileMutationData, PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, parse_args,
};
use async_trait::async_trait;
use ris_wire::{ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};
use std::path::PathBuf;

pub struct ApplyPatchTool;

#[derive(Deserialize)]
struct ApplyPatchArgs {
    patch: String,
}

#[derive(Debug, Clone)]
enum PatchOp {
    Add {
        path: String,
        content: String,
    },
    Delete {
        path: String,
    },
    Update {
        path: String,
        move_to: Option<String>,
        hunks: Vec<Hunk>,
    },
}

#[derive(Debug, Clone)]
struct Hunk {
    old_lines: Vec<String>,
    new_lines: Vec<String>,
}

fn parse_patch(raw: &str) -> Result<Vec<PatchOp>, String> {
    let lines: Vec<&str> = raw.lines().collect();
    let mut i = 0;
    // Allow optional leading whitespace/preamble before `*** Begin Patch`.
    while i < lines.len() && lines[i].trim() != "*** Begin Patch" {
        i += 1;
    }
    if i >= lines.len() {
        return Err("patch must start with `*** Begin Patch`".into());
    }
    i += 1;

    let mut ops = Vec::new();
    let mut saw_end = false;
    while i < lines.len() {
        let line = lines[i];
        if line.trim() == "*** End Patch" {
            saw_end = true;
            break;
        }
        if let Some(path) = line.strip_prefix("*** Add File:") {
            let path = path.trim().to_string();
            if path.is_empty() {
                return Err("`*** Add File:` missing file path".into());
            }
            i += 1;
            let mut body = Vec::new();
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i];
                if let Some(rest) = l.strip_prefix('+') {
                    body.push(rest);
                } else {
                    return Err(format!(
                        "`*** Add File: {path}` expects `+`-prefixed lines, found: `{l}`"
                    ));
                }
                i += 1;
            }
            let mut content = body.join("\n");
            if !content.is_empty() {
                content.push('\n');
            }
            ops.push(PatchOp::Add { path, content });
        } else if let Some(path) = line.strip_prefix("*** Delete File:") {
            let path = path.trim().to_string();
            if path.is_empty() {
                return Err("`*** Delete File:` missing file path".into());
            }
            i += 1;
            ops.push(PatchOp::Delete { path });
        } else if let Some(path) = line.strip_prefix("*** Update File:") {
            let path = path.trim().to_string();
            if path.is_empty() {
                return Err("`*** Update File:` missing file path".into());
            }
            i += 1;
            let mut move_to = None;
            if i < lines.len()
                && let Some(dest) = lines[i].strip_prefix("*** Move to:")
            {
                let dest = dest.trim().to_string();
                if dest.is_empty() {
                    return Err("`*** Move to:` missing destination path".into());
                }
                move_to = Some(dest);
                i += 1;
            }
            let mut hunks = Vec::new();
            let mut cur_old: Vec<String> = Vec::new();
            let mut cur_new: Vec<String> = Vec::new();
            let mut in_hunk = false;
            while i < lines.len() && !lines[i].starts_with("*** ") {
                let l = lines[i];
                if l.starts_with("@@") {
                    if in_hunk && (!cur_old.is_empty() || !cur_new.is_empty()) {
                        hunks.push(Hunk {
                            old_lines: std::mem::take(&mut cur_old),
                            new_lines: std::mem::take(&mut cur_new),
                        });
                    }
                    in_hunk = true;
                } else if l == "\\ No newline at end of file" {
                    // Handled by final newline preservation.
                } else if let Some(rest) = l.strip_prefix(' ') {
                    in_hunk = true;
                    cur_old.push(rest.to_string());
                    cur_new.push(rest.to_string());
                } else if let Some(rest) = l.strip_prefix('-') {
                    in_hunk = true;
                    cur_old.push(rest.to_string());
                } else if let Some(rest) = l.strip_prefix('+') {
                    in_hunk = true;
                    cur_new.push(rest.to_string());
                } else if l.is_empty() && in_hunk {
                    // Bare empty context line.
                    cur_old.push(String::new());
                    cur_new.push(String::new());
                } else {
                    return Err(format!(
                        "unexpected line inside `*** Update File: {path}`: `{l}`"
                    ));
                }
                i += 1;
            }
            if in_hunk && (!cur_old.is_empty() || !cur_new.is_empty()) {
                hunks.push(Hunk {
                    old_lines: cur_old,
                    new_lines: cur_new,
                });
            }
            if hunks.is_empty() && move_to.is_none() {
                return Err(format!(
                    "`*** Update File: {path}` contains no hunks and no `*** Move to:`"
                ));
            }
            ops.push(PatchOp::Update {
                path,
                move_to,
                hunks,
            });
        } else if line.trim().is_empty() {
            i += 1;
        } else {
            return Err(format!("unexpected patch header line: `{line}`"));
        }
    }
    if !saw_end {
        return Err("patch must end with `*** End Patch`".into());
    }
    if ops.is_empty() {
        return Err("patch contains no file operations".into());
    }
    Ok(ops)
}

fn apply_hunks(rel: &str, original: &str, hunks: &[Hunk]) -> Result<String, String> {
    let had_crlf = original.contains("\r\n");
    let had_trailing_nl = original.ends_with('\n');
    let normalized = original.replace("\r\n", "\n");
    let mut lines: Vec<String> = if normalized.is_empty() {
        Vec::new()
    } else {
        normalized
            .strip_suffix('\n')
            .unwrap_or(&normalized)
            .split('\n')
            .map(str::to_string)
            .collect()
    };

    let mut search_from = 0usize;
    for (idx, hunk) in hunks.iter().enumerate() {
        if hunk.old_lines.is_empty() {
            // Pure insertion at end.
            lines.extend(hunk.new_lines.iter().cloned());
            search_from = lines.len();
            continue;
        }
        let needle_len = hunk.old_lines.len();
        let pos = find_subslice(&lines, &hunk.old_lines, search_from)
            .or_else(|| find_subslice(&lines, &hunk.old_lines, 0))
            .or_else(|| find_subslice_trimmed(&lines, &hunk.old_lines, search_from))
            .or_else(|| find_subslice_trimmed(&lines, &hunk.old_lines, 0));
        let Some(pos) = pos else {
            return Err(format!(
                "hunk #{} for `{rel}` did not match file content; re-read `{rel}` and retry",
                idx + 1
            ));
        };
        lines.splice(pos..pos + needle_len, hunk.new_lines.iter().cloned());
        search_from = pos + hunk.new_lines.len();
    }

    let mut out = lines.join("\n");
    if had_trailing_nl || !out.is_empty() {
        out.push('\n');
    }
    if had_crlf {
        out = out.replace('\n', "\r\n");
    }
    Ok(out)
}

fn find_subslice(haystack: &[String], needle: &[String], start: usize) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() || start > haystack.len() - needle.len() {
        return None;
    }
    (start..=haystack.len() - needle.len()).find(|&i| haystack[i..i + needle.len()] == needle[..])
}

fn find_subslice_trimmed(haystack: &[String], needle: &[String], start: usize) -> Option<usize> {
    if needle.is_empty() || needle.len() > haystack.len() || start > haystack.len() - needle.len() {
        return None;
    }
    (start..=haystack.len() - needle.len()).find(|&i| {
        haystack[i..i + needle.len()]
            .iter()
            .zip(needle.iter())
            .all(|(a, b)| a.trim_end() == b.trim_end())
    })
}

pub(crate) fn extract_patch_targets(patch: &str) -> Vec<String> {
    let mut targets = Vec::new();
    for line in patch.lines() {
        for prefix in [
            "*** Update File:",
            "*** Add File:",
            "*** Delete File:",
            "*** Move to:",
        ] {
            if let Some(rest) = line.strip_prefix(prefix) {
                let p = rest.trim();
                if !p.is_empty() && !targets.iter().any(|t| t == p) {
                    targets.push(p.to_string());
                }
            }
        }
    }
    targets
}

#[async_trait]
impl Tool for ApplyPatchTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "Apply a multi-file patch atomically using `*** Begin Patch` / `*** Update File:` / `*** Add File:` / `*** Delete File:` / `*** Move to:` / `*** End Patch` format. Existing files must be read first. All changes are journaled for `/rewind`.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "patch": {
                        "type": "string",
                        "description": "Patch text wrapped in `*** Begin Patch` and `*** End Patch`."
                    }
                },
                "required": ["patch"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let patch = args.get("patch").and_then(|v| v.as_str()).unwrap_or("");
        let targets = extract_patch_targets(patch);
        // Surface any protected `.git` target directly so PolicyEngine catches it up front.
        let primary = targets
            .iter()
            .find(|t| crate::shell_classify::is_git_metadata_path(t))
            .or_else(|| targets.first())
            .cloned();
        let summary = if targets.is_empty() {
            "Apply patch".to_string()
        } else {
            format!("Apply patch ({})", targets.join(", "))
        };
        PermissionDescriptor {
            effect: ToolEffect::WorkspaceWrite,
            summary,
            target: primary,
            preview: None,
        }
    }

    fn extra_permission_targets(&self, args: &Value) -> Vec<String> {
        let patch = args.get("patch").and_then(|v| v.as_str()).unwrap_or("");
        extract_patch_targets(patch)
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ApplyPatchArgs = parse_args(&args)?;
        let ops = parse_patch(&args.patch).map_err(ToolError::InvalidArgs)?;

        // Stage 1: Validate every file, read-before-edit state, and compute new bytes before touching disk.
        enum StagedWrite {
            Write {
                full: PathBuf,
                rel: String,
                before: Option<Vec<u8>>,
                after: Vec<u8>,
                added: u32,
                removed: u32,
                diff: String,
            },
            Delete {
                full: PathBuf,
                rel: String,
                before: Vec<u8>,
                removed: u32,
            },
        }

        let mut staged: Vec<StagedWrite> = Vec::new();
        for op in ops {
            match op {
                PatchOp::Add { path, content } => {
                    let (full, rel) = resolve_workspace_path(&ctx.workspace, &path)?;
                    if crate::shell_classify::is_git_metadata_path(&rel) {
                        return Err(ToolError::Failed(
                            "writing inside `.git` metadata is blocked".into(),
                        ));
                    }
                    if full.exists() {
                        return Err(ToolError::Failed(format!(
                            "`{rel}` already exists; use `*** Update File:` instead of `*** Add File:`"
                        )));
                    }
                    let (diff, added, removed) = diff_texts(&rel, "", &content);
                    staged.push(StagedWrite::Write {
                        full,
                        rel,
                        before: None,
                        after: content.into_bytes(),
                        added,
                        removed,
                        diff,
                    });
                }
                PatchOp::Delete { path } => {
                    let (full, rel) = resolve_workspace_path(&ctx.workspace, &path)?;
                    if crate::shell_classify::is_git_metadata_path(&rel) {
                        return Err(ToolError::Failed(
                            "modifying `.git` metadata is blocked".into(),
                        ));
                    }
                    if !full.exists() {
                        return Err(ToolError::Failed(format!("file not found: `{rel}`")));
                    }
                    if full.is_dir() {
                        return Err(ToolError::Failed(format!("`{rel}` is a directory")));
                    }
                    let before = std::fs::read(&full)
                        .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
                    if let Some(cache) = &ctx.file_state_cache {
                        cache.check_can_overwrite(&full, &rel, &before)?;
                    }
                    let removed = String::from_utf8_lossy(&before).lines().count() as u32;
                    staged.push(StagedWrite::Delete {
                        full,
                        rel,
                        before,
                        removed,
                    });
                }
                PatchOp::Update {
                    path,
                    move_to,
                    hunks,
                } => {
                    let (full, rel) = resolve_workspace_path(&ctx.workspace, &path)?;
                    if crate::shell_classify::is_git_metadata_path(&rel) {
                        return Err(ToolError::Failed(
                            "writing inside `.git` metadata is blocked".into(),
                        ));
                    }
                    if !full.exists() {
                        return Err(ToolError::Failed(format!("file not found: `{rel}`")));
                    }
                    if full.is_dir() {
                        return Err(ToolError::Failed(format!("`{rel}` is a directory")));
                    }
                    let before = std::fs::read(&full)
                        .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
                    if let Some(cache) = &ctx.file_state_cache {
                        cache.check_can_edit(&full, &rel, &before)?;
                    }
                    let original = String::from_utf8(before.clone()).map_err(|_| {
                        ToolError::Failed(format!("`{rel}` is not valid UTF-8 text"))
                    })?;
                    let updated = if hunks.is_empty() {
                        original.clone()
                    } else {
                        apply_hunks(&rel, &original, &hunks).map_err(ToolError::Failed)?
                    };
                    if let Some(dest) = move_to {
                        let (dest_full, dest_rel) = resolve_workspace_path(&ctx.workspace, &dest)?;
                        if crate::shell_classify::is_git_metadata_path(&dest_rel) {
                            return Err(ToolError::Failed(
                                "writing inside `.git` metadata is blocked".into(),
                            ));
                        }
                        if dest_rel == rel {
                            return Err(ToolError::InvalidArgs(format!(
                                "cannot move `{rel}` onto itself"
                            )));
                        }
                        if dest_full.is_dir() {
                            return Err(ToolError::Failed(format!(
                                "destination `{dest_rel}` is a directory"
                            )));
                        }
                        let dest_before = SafeWorkspace::new(&ctx.workspace)
                            .and_then(|fs| fs.read(&dest_rel))
                            .map_err(ToolError::Failed)?;
                        if let Some(existing) = &dest_before
                            && let Some(cache) = &ctx.file_state_cache
                        {
                            cache.check_can_overwrite(&dest_full, &dest_rel, existing)?;
                        }
                        let dest_base = dest_before
                            .as_deref()
                            .map(|b| String::from_utf8_lossy(b).into_owned())
                            .unwrap_or_else(|| original.clone());
                        let (diff, added, removed) = diff_texts(&dest_rel, &dest_base, &updated);
                        let src_removed = original.lines().count() as u32;
                        staged.push(StagedWrite::Write {
                            full: dest_full,
                            rel: dest_rel,
                            before: dest_before,
                            after: updated.into_bytes(),
                            added,
                            removed,
                            diff,
                        });
                        staged.push(StagedWrite::Delete {
                            full,
                            rel,
                            before,
                            removed: src_removed,
                        });
                    } else {
                        let (diff, added, removed) = diff_texts(&rel, &original, &updated);
                        staged.push(StagedWrite::Write {
                            full,
                            rel,
                            before: Some(before),
                            after: updated.into_bytes(),
                            added,
                            removed,
                            diff,
                        });
                    }
                }
            }
        }

        // Stage 2: Execute validated mutations via SafeWorkspace and update FileStateCache.
        let mut mutations = Vec::with_capacity(staged.len());
        let mut diffs = Vec::new();
        let mut summaries = Vec::new();
        let mut total_added = 0u32;
        let mut total_removed = 0u32;

        for step in staged {
            match step {
                StagedWrite::Write {
                    full,
                    rel,
                    before,
                    after,
                    added,
                    removed,
                    diff,
                } => {
                    safe_write_workspace(&ctx.workspace, &rel, &after)?;
                    if let Some(cache) = &ctx.file_state_cache {
                        let canon = full.canonicalize().unwrap_or_else(|_| full.clone());
                        let mtime = std::fs::metadata(&canon)
                            .ok()
                            .and_then(|m| m.modified().ok());
                        cache.record_write(canon, rel.clone(), &after, mtime);
                    }
                    total_added = total_added.saturating_add(added);
                    total_removed = total_removed.saturating_add(removed);
                    if !diff.is_empty() {
                        diffs.push(diff);
                    }
                    summaries.push(format!("{rel} (+{added} -{removed})"));
                    mutations.push(FileMutationData {
                        path: rel,
                        before,
                        after: Some(after),
                        added,
                        removed,
                    });
                }
                StagedWrite::Delete {
                    full,
                    rel,
                    before,
                    removed,
                } => {
                    safe_remove_workspace(&ctx.workspace, &rel)?;
                    if let Some(cache) = &ctx.file_state_cache {
                        cache.invalidate(&full);
                    }
                    total_removed = total_removed.saturating_add(removed);
                    summaries.push(format!("{rel} (deleted)"));
                    mutations.push(FileMutationData {
                        path: rel,
                        before: Some(before),
                        after: None,
                        added: 0,
                        removed,
                    });
                }
            }
        }

        let title = format!("Apply patch ({} file(s))", summaries.len());
        let mut pres = ToolPresentation::new(ToolKind::Edit, title)
            .with_summary(format!("+{total_added} -{total_removed}"));
        if !diffs.is_empty() {
            pres = pres.with_diff(diffs.join("\n"));
        }
        Ok(ToolOutcome::ok(
            format!("Applied patch:\n- {}", summaries.join("\n- ")),
            pres,
        )
        .with_mutations(mutations))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_applies_multi_file_patch_hunks() {
        let patch = r#"*** Begin Patch
*** Update File: src/lib.rs
@@
 fn greet() -> &'static str {
-    "hi"
+    "hello"
 }
*** Add File: src/new.rs
+pub fn x() -> i32 { 42 }
*** Delete File: src/old.rs
*** End Patch"#;
        let ops = parse_patch(patch).unwrap();
        assert_eq!(ops.len(), 3);
        if let PatchOp::Update { hunks, .. } = &ops[0] {
            let out = apply_hunks(
                "src/lib.rs",
                "fn greet() -> &'static str {\n    \"hi\"\n}\n",
                hunks,
            )
            .unwrap();
            assert!(out.contains("\"hello\""), "{out}");
        } else {
            panic!("expected update op");
        }
    }

    #[tokio::test]
    async fn move_to_rejects_self_move_and_preserves_existing_dest_before_bytes() {
        use crate::sandbox::{SandboxPolicy, create_sandbox};
        use crate::skills::SkillRegistry;
        use crate::tools::{SubagentRequest, ToolContext, ToolHost};
        use ris_wire::{CallId, SessionId, TodoItem, TurnId};
        use std::sync::Arc;
        use tokio_util::sync::CancellationToken;

        struct NoopHost;
        #[async_trait]
        impl ToolHost for NoopHost {
            async fn set_todos(&self, _: Vec<TodoItem>) -> Result<(), String> {
                Ok(())
            }
            async fn spawn_subagent(
                &self,
                _: SubagentRequest,
                _: crate::tools::ProgressFn,
                _: CancellationToken,
            ) -> Result<String, String> {
                Err("nope".into())
            }
            async fn ask_user(&self, _: String, _: Vec<String>) -> Result<String, String> {
                Err("nope".into())
            }
            async fn spill(&self, _: &str, _: &[u8]) -> Result<String, String> {
                Err("nope".into())
            }
        }

        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("a.txt"), "from a\n").unwrap();
        std::fs::write(ws.path().join("b.txt"), "original b\n").unwrap();

        let ctx = ToolContext {
            workspace: ws.path().to_path_buf(),
            cwd: ws.path().to_path_buf(),
            session_id: SessionId::parse("sess_patch").unwrap(),
            call_id: CallId::from("call_patch"),
            turn_id: TurnId::from("turn_patch"),
            cancel: CancellationToken::new(),
            sandbox: create_sandbox(SandboxPolicy::workspace_write(ws.path())),
            skills: Arc::new(SkillRegistry::default()),
            host: Arc::new(NoopHost),
            progress: Arc::new(|_| {}),
            depth: 0,
            allow_private_network: false,
            spill_dir: None,
            file_state_cache: None,
            bg_shells: None,
            browser_domains: Vec::new(),
        };

        // Self-move must fail without deleting a.txt.
        let self_move = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: a.txt\n@@\n-from a\n+changed\n*** End Patch";
        assert!(
            ApplyPatchTool
                .execute(json!({"patch": self_move}), &ctx)
                .await
                .is_err()
        );
        assert!(ws.path().join("a.txt").is_file());

        // Overwriting existing destination must record its prior `before` bytes for rewind.
        let overwrite = "*** Begin Patch\n*** Update File: a.txt\n*** Move to: b.txt\n@@\n-from a\n+moved a\n*** End Patch";
        let outcome = ApplyPatchTool
            .execute(json!({"patch": overwrite}), &ctx)
            .await
            .unwrap();
        let dst_mut = outcome
            .mutations
            .iter()
            .find(|m| m.path == "b.txt")
            .expect("destination mutation");
        assert_eq!(dst_mut.before.as_deref(), Some(b"original b\n".as_slice()));
        assert_eq!(dst_mut.after.as_deref(), Some(b"moved a\n".as_slice()));
    }
}
