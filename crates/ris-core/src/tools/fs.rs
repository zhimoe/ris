use super::{FileMutationData, Tool, ToolContext, ToolError, ToolOutcome, parse_args};
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use ris_protocol::{PermissionDescriptor, ToolEffect, ToolKind, ToolPresentation, ToolSpec};
use ris_skills::SkillRegistry;
use serde::Deserialize;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use std::path::{Component, Path, PathBuf};

const MAX_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 50_000;
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;

// ---------------------------------------------------------------------------
// Path safety
// ---------------------------------------------------------------------------

fn lexical_normalize(p: &Path) -> PathBuf {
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

/// Resolve a user-supplied path inside the workspace, defeating `..`, escaping
/// symlinks, and absolute paths outside the workspace. Returns the canonical-ish
/// absolute path and its workspace-relative form (`/` separators, "." for root).
pub fn resolve_workspace_path(
    workspace: &Path,
    input: &str,
) -> Result<(PathBuf, String), ToolError> {
    let ws = workspace
        .canonicalize()
        .map_err(|e| ToolError::Failed(format!("workspace unavailable: {e}")))?;
    let raw = input.trim();
    if raw.contains('\0') {
        return Err(ToolError::InvalidArgs("path contains a NUL byte".into()));
    }
    let raw = if raw.is_empty() { "." } else { raw };
    let raw_path = Path::new(raw);
    let abs = if raw_path.is_absolute() {
        raw_path.to_path_buf()
    } else {
        ws.join(raw_path)
    };
    let normalized = lexical_normalize(&abs);

    // Find the deepest existing ancestor and canonicalize it. This resolves
    // symlinks in any existing prefix and checks it stays inside the workspace.
    let mut probe = normalized.clone();
    let mut suffix: Vec<std::ffi::OsString> = Vec::new();
    while !probe.exists() {
        match probe.file_name() {
            Some(name) => {
                suffix.push(name.to_os_string());
                if !probe.pop() {
                    break;
                }
            }
            None => {
                if !probe.pop() {
                    break;
                }
            }
        }
    }
    let base = if probe.exists() {
        probe
            .canonicalize()
            .map_err(|e| ToolError::Failed(format!("cannot resolve path `{input}`: {e}")))?
    } else {
        ws.clone()
    };
    if !base.starts_with(&ws) {
        return Err(ToolError::Failed(format!(
            "path `{input}` resolves outside the workspace (workspace: {})",
            ws.display()
        )));
    }
    let mut full = base;
    for part in suffix.into_iter().rev() {
        full.push(part);
    }
    if full.exists() {
        let canon = full
            .canonicalize()
            .map_err(|e| ToolError::Failed(format!("cannot resolve path `{input}`: {e}")))?;
        if !canon.starts_with(&ws) {
            return Err(ToolError::Failed(format!(
                "path `{input}` resolves outside the workspace"
            )));
        }
        full = canon;
    }
    if !full.starts_with(&ws) {
        return Err(ToolError::Failed(format!(
            "path `{input}` resolves outside the workspace"
        )));
    }
    let rel = full
        .strip_prefix(&ws)
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let rel = if rel.is_empty() { ".".to_string() } else { rel };
    Ok((full, rel))
}

/// Allow read-only access to files bundled inside a discovered skill's
/// directory (references, scripts, assets). Paths are canonicalized first, so
/// `..` and symlinks escaping the skill directory are still rejected.
fn resolve_skill_read_path(skills: &SkillRegistry, input: &str) -> Option<(PathBuf, String)> {
    let raw = input.trim();
    if raw.is_empty() || raw.contains('\0') {
        return None;
    }
    let candidate = if let Some(rest) = raw.strip_prefix("~/") {
        crate::config::home_dir()?.join(rest)
    } else {
        PathBuf::from(raw)
    };
    if !candidate.is_absolute() {
        return None;
    }
    let canon = candidate.canonicalize().ok()?;
    if !canon.is_file() {
        return None;
    }
    for skill in skills.skills() {
        let Some(dir) = skill.path.parent() else {
            continue;
        };
        let Ok(root) = dir.canonicalize() else {
            continue;
        };
        if canon.starts_with(&root) {
            let rel = canon
                .strip_prefix(&root)
                .map(|r| r.to_string_lossy().replace('\\', "/"))
                .unwrap_or_default();
            let label = if rel.is_empty() {
                format!("skill:{}/", skill.name)
            } else {
                format!("skill:{}/{}", skill.name, rel)
            };
            return Some((canon, label));
        }
    }
    None
}

/// Resolve a read path inside the workspace or inside a loaded skill bundle.
fn resolve_read_path(ctx: &ToolContext, input: &str) -> Result<(PathBuf, String), ToolError> {
    match resolve_workspace_path(&ctx.workspace, input) {
        Ok(path) => Ok(path),
        Err(workspace_err) => resolve_skill_read_path(&ctx.skills, input).ok_or(workspace_err),
    }
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), ToolError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| {
            ToolError::Failed(format!("cannot create directory {}: {e}", parent.display()))
        })?;
    }
    let tmp = path.with_file_name(format!(
        ".{}.ris-tmp-{}",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("file"),
        uuid::Uuid::new_v4().simple()
    ));
    std::fs::write(&tmp, data).map_err(|e| ToolError::Failed(format!("write failed: {e}")))?;
    #[cfg(windows)]
    {
        if path.exists() {
            let _ = std::fs::remove_file(path);
        }
    }
    match std::fs::rename(&tmp, path) {
        Ok(()) => Ok(()),
        Err(e) => {
            let _ = std::fs::remove_file(&tmp);
            Err(ToolError::Failed(format!("atomic rename failed: {e}")))
        }
    }
}

fn diff_texts(rel: &str, old: &str, new: &str) -> (String, u32, u32) {
    let diff = TextDiff::from_lines(old, new);
    let mut added = 0u32;
    let mut removed = 0u32;
    for change in diff.iter_all_changes() {
        match change.tag() {
            ChangeTag::Insert => added += 1,
            ChangeTag::Delete => removed += 1,
            ChangeTag::Equal => {}
        }
    }
    let unified = diff
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{rel}"), &format!("b/{rel}"))
        .to_string();
    (unified, added, removed)
}

fn line_number_at(text: &str, byte_idx: usize) -> usize {
    let end = byte_idx.min(text.len());
    text[..end].bytes().filter(|&b| b == b'\n').count() + 1
}

fn format_numbered_excerpt(text: &str, start_line: usize, end_line: usize) -> String {
    const MAX_SHOWN: usize = 30;
    const HEAD: usize = 20;
    const TAIL: usize = 6;
    let lines: Vec<&str> = text.split('\n').collect();
    let start = start_line.max(1).min(lines.len().max(1));
    let end = end_line.min(lines.len()).max(start);
    let count = end - start + 1;
    let mut out = String::new();
    let push_line = |out: &mut String, idx: usize| {
        if idx < lines.len() {
            out.push_str(&format!("{:>5}| {}\n", idx + 1, lines[idx]));
        }
    };
    if count <= MAX_SHOWN {
        for idx in (start - 1)..end {
            push_line(&mut out, idx);
        }
    } else {
        for idx in (start - 1)..(start - 1 + HEAD).min(end) {
            push_line(&mut out, idx);
        }
        out.push_str(&format!(
            "      ... ({} lines omitted) ...\n",
            count - HEAD - TAIL
        ));
        for idx in (end - TAIL)..end {
            push_line(&mut out, idx);
        }
    }
    out.trim_end().to_string()
}

struct NormalizedHint {
    description: &'static str,
    start_line: usize,
    end_line: usize,
}

fn normalize_lines_keeping_newlines(text: &str, mode: u8) -> String {
    let mut out = String::with_capacity(text.len());
    for part in text.split_inclusive('\n') {
        let (line, newline) = match part.strip_suffix('\n') {
            Some(l) => (l, "\n"),
            None => (part, ""),
        };
        let line = line.strip_suffix('\r').unwrap_or(line);
        let cleaned = match mode {
            0 => line,
            1 => line.trim_end_matches([' ', '\t']),
            _ => line.trim(),
        };
        out.push_str(cleaned);
        out.push_str(newline);
    }
    out
}

/// When exact matching fails, detect whether `old_text` matches after
/// normalizing line endings or whitespace so the error can point to the exact
/// region and explain the difference.
fn find_normalized_hint(current: &str, old: &str) -> Option<NormalizedHint> {
    if old.is_empty() {
        return None;
    }
    for (mode, description) in [
        (0u8, "CRLF line endings"),
        (1u8, "trailing whitespace"),
        (2u8, "indentation or surrounding whitespace"),
    ] {
        let cur_norm = normalize_lines_keeping_newlines(current, mode);
        let old_norm = normalize_lines_keeping_newlines(old, mode);
        if old_norm.trim().is_empty() {
            continue;
        }
        if let Some(pos) = cur_norm.find(&old_norm) {
            let start_line = line_number_at(&cur_norm, pos);
            let span = old_norm.trim_end_matches('\n').matches('\n').count() + 1;
            let end_line = (start_line + span - 1).max(start_line);
            return Some(NormalizedHint {
                description,
                start_line,
                end_line,
            });
        }
    }
    None
}

/// Best block of `old_text` lines found in `current` by line similarity.
fn closest_line_match(current: &str, old: &str) -> Option<(usize, usize, usize)> {
    let lines: Vec<&str> = current.lines().collect();
    let old_lines: Vec<&str> = old.lines().collect();
    if lines.is_empty() || old_lines.is_empty() {
        return None;
    }
    let norm = |s: &str| s.trim().to_string();
    let old_norm: Vec<String> = old_lines.iter().map(|l| norm(l)).collect();
    if old_norm.iter().all(|l| l.is_empty()) {
        return None;
    }
    if old_norm.len() == 1 {
        let needle = old_norm[0].as_str();
        return lines
            .iter()
            .position(|l| norm(l) == needle)
            .map(|idx| (idx, 1, 1));
    }
    let window = old_norm.len().min(lines.len());
    let mut best: Option<(usize, usize, usize)> = None;
    for start in 0..=lines.len().saturating_sub(window) {
        let mut matched = 0usize;
        let compare = old_norm.len().min(lines.len() - start);
        for offset in 0..compare {
            if !old_norm[offset].is_empty() && norm(lines[start + offset]) == old_norm[offset] {
                matched += 1;
            }
        }
        let non_empty_old = old_norm.iter().filter(|l| !l.is_empty()).count().max(1);
        let good_enough = matched >= 2 || (old_norm.len() <= 2 && matched >= 1);
        if !good_enough || matched * 2 < non_empty_old {
            continue;
        }
        if best.is_none_or(|(_, _, best_matched)| matched > best_matched) {
            best = Some((start, window, matched));
        }
    }
    best
}

// ---------------------------------------------------------------------------
// read
// ---------------------------------------------------------------------------

pub struct ReadTool;

#[derive(Deserialize)]
struct ReadArgs {
    select: Option<String>,
    path: String,
    #[serde(default)]
    offset: Option<usize>,
    #[serde(default)]
    limit: Option<usize>,
}

#[async_trait]
impl Tool for ReadTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read".into(),
            description: "Read a text file from the workspace (or a loaded skill's bundled resources) with line numbers. Use offset (1-based line) and limit to page through large files. Always read a file before editing it.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root (or an absolute path inside the workspace or a loaded skill's directory)."},
                    "select": {"type":"string","description":"Extract JSON by path, slice, or projection (e.g. '[4].title', 'a,b', 'data[0:5].[a,b]', or 'data[0:5].{alias:path}') instead of line ranges."},
                    "offset": {"type": "integer", "description": "1-based first line to return.", "minimum": 1},
                    "limit": {"type": "integer", "description": "Maximum number of lines (default 2000).", "minimum": 1}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let path = args
            .get("path")
            .and_then(|p| p.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Read {path}"),
            target: Some(path),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: ReadArgs = parse_args(&args)?;
        let (full, rel) = resolve_read_path(ctx, &args.path)?;
        if full.is_dir() {
            return Err(ToolError::Failed(format!(
                "`{rel}` is a directory; use the ls tool"
            )));
        }
        let meta = std::fs::metadata(&full)
            .map_err(|_| ToolError::Failed(format!("file not found: `{rel}`")))?;
        if meta.len() > MAX_FILE_BYTES {
            return Err(ToolError::Failed(format!(
                "file `{rel}` is too large ({} bytes)",
                meta.len()
            )));
        }
        let bytes = std::fs::read(&full)
            .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
        if bytes.iter().take(8192).any(|b| *b == 0) {
            return Err(ToolError::Failed(format!(
                "`{rel}` appears to be a binary file ({} bytes); refusing to read as text",
                bytes.len()
            )));
        }
        if let Some(sel) = args
            .select
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if args.limit.is_some() || args.offset.is_some() {
                return Err(ToolError::Failed(
                    "use select without offset or limit".into(),
                ));
            }
            let root: Value = serde_json::from_slice(&bytes)
                .map_err(|e| ToolError::Failed(format!("invalid JSON in {rel}: {e}")))?;
            let Some(selected) = super::web::select_json_path(&root, sel) else {
                let structure = super::web::describe_json_structure(&root);
                let mut msg = format!("JSON selector `{sel}` did not match. Structure: {structure}");
                if bytes.len() <= 1024 {
                    let compact = serde_json::to_string(&root).unwrap_or_default();
                    msg.push_str(&format!(". Content: {compact}"));
                }
                return Err(ToolError::Failed(msg));
            };
            let out = selected.to_string();
            if out.len() > MAX_READ_BYTES {
                return Err(ToolError::Failed(
                    "JSON result too large. Select a narrower slice or field".into(),
                ));
            }
            return Ok(ToolOutcome::ok(
                out,
                ToolPresentation::new(ToolKind::Read, format!("Read {rel}"))
                    .with_summary(format!("JSON field {sel}")),
            ));
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        let total = lines.len();
        let presentation = ToolPresentation::new(ToolKind::Read, format!("Read {rel}"));
        if total == 0 {
            return Ok(ToolOutcome::ok(
                "(empty file)",
                presentation.with_summary("empty"),
            ));
        }
        let offset = args.offset.unwrap_or(1).max(1);
        let limit = args.limit.unwrap_or(MAX_READ_LINES).clamp(1, 5000);
        if offset > total {
            return Err(ToolError::Failed(format!(
                "offset {offset} is past the end of `{rel}` ({total} lines)"
            )));
        }
        let start = offset - 1;
        let mut out = String::new();
        let mut shown = 0usize;
        let mut truncated_by_bytes = false;
        for (i, line) in lines.iter().enumerate().skip(start).take(limit) {
            let display_line = ris_protocol::truncate_chars(line, 2000);
            let formatted = format!("{:>5}| {}\n", i + 1, display_line);
            if out.len() + formatted.len() > MAX_READ_BYTES && shown > 0 {
                truncated_by_bytes = true;
                break;
            }
            out.push_str(&formatted);
            shown += 1;
        }
        let shown_end = start + shown;
        let more = shown_end < total;
        if more {
            let reason = if truncated_by_bytes {
                "byte limit"
            } else {
                "line limit"
            };
            out.push_str(&format!(
                "[{} lines shown of {}; use offset={} to continue]",
                shown,
                total,
                shown_end + 1
            ));
            let _ = reason;
        }
        let summary = format!("lines {}-{} of {}", start + 1, shown_end, total);
        Ok(ToolOutcome::ok(
            out.trim_end(),
            presentation.with_summary(summary),
        ))
    }
}

// ---------------------------------------------------------------------------
// write
// ---------------------------------------------------------------------------

pub struct WriteTool;

#[derive(Deserialize)]
struct WriteArgs {
    path: String,
    content: String,
}

#[async_trait]
impl Tool for WriteTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write".into(),
            description: "Create or overwrite a file with the given content. Parent directories are created. Prefer edit for small changes to existing files.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root."},
                    "content": {"type": "string", "description": "Full file content."}
                },
                "required": ["path", "content"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let path = args
            .get("path")
            .and_then(|p| p.as_str())
            .unwrap_or("?")
            .to_string();
        let content_len = args
            .get("content")
            .and_then(|c| c.as_str())
            .map(|c| c.len())
            .unwrap_or(0);
        PermissionDescriptor {
            effect: ToolEffect::WorkspaceWrite,
            summary: format!("Write {path} ({content_len} bytes)"),
            target: Some(path),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: WriteArgs = parse_args(&args)?;
        let (full, rel) = resolve_workspace_path(&ctx.workspace, &args.path)?;
        if full.is_dir() {
            return Err(ToolError::Failed(format!("`{rel}` is a directory")));
        }
        let before: Option<Vec<u8>> = if full.exists() {
            Some(
                std::fs::read(&full)
                    .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?,
            )
        } else {
            None
        };
        let after = args.content.as_bytes().to_vec();
        if before.as_deref() == Some(after.as_slice()) {
            let pres = ToolPresentation::new(ToolKind::Edit, format!("Write {rel}"))
                .with_summary("unchanged");
            return Ok(ToolOutcome::ok(
                format!("`{rel}` already has exactly this content; no changes written."),
                pres,
            ));
        }
        let old_text = before
            .as_deref()
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .unwrap_or_default();
        let (diff, added, removed) = diff_texts(&rel, &old_text, &args.content);
        atomic_write(&full, &after)?;
        let pres = ToolPresentation::new(ToolKind::Edit, format!("Write {rel}"))
            .with_summary(format!("+{added} -{removed}"))
            .with_diff(diff);
        let mutation = FileMutationData {
            path: rel.clone(),
            before,
            after: Some(after),
            added,
            removed,
        };
        Ok(ToolOutcome::ok(
            format!(
                "Wrote `{rel}` ({} bytes, +{added} -{removed} lines).",
                args.content.len()
            ),
            pres,
        )
        .with_mutations(vec![mutation]))
    }
}

// ---------------------------------------------------------------------------
// edit
// ---------------------------------------------------------------------------

pub struct EditTool;

#[derive(Deserialize)]
struct EditOpArgs {
    #[serde(alias = "oldText")]
    old_text: String,
    #[serde(alias = "newText")]
    new_text: String,
    #[serde(default, alias = "replaceAll")]
    replace_all: Option<bool>,
}

#[derive(Deserialize)]
struct EditArgs {
    path: String,
    #[serde(default, alias = "oldText")]
    old_text: Option<String>,
    #[serde(default, alias = "newText")]
    new_text: Option<String>,
    #[serde(default)]
    edits: Option<Vec<EditOpArgs>>,
    #[serde(default, alias = "replaceAll")]
    replace_all: Option<bool>,
}

#[async_trait]
impl Tool for EditTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "edit".into(),
            description: "Replace exact text in an existing file. Provide path plus either old_text/new_text or an edits array of {old_text,new_text} applied in order. Each old_text must match uniquely unless replace_all is true. Returns a diff.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root."},
                    "old_text": {"type": "string", "description": "Exact text to replace."},
                    "new_text": {"type": "string", "description": "Replacement text."},
                    "edits": {
                        "type": "array",
                        "description": "Multiple replacements applied in order.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "old_text": {"type": "string"},
                                "new_text": {"type": "string"},
                                "replace_all": {"type": "boolean"}
                            },
                            "required": ["old_text", "new_text"]
                        }
                    },
                    "replace_all": {"type": "boolean", "description": "Replace every occurrence of old_text (default false)."}
                },
                "required": ["path"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let path = args
            .get("path")
            .and_then(|p| p.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::WorkspaceWrite,
            summary: format!("Edit {path}"),
            target: Some(path),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: EditArgs = parse_args(&args)?;
        let (full, rel) = resolve_workspace_path(&ctx.workspace, &args.path)?;
        if !full.exists() {
            return Err(ToolError::Failed(format!(
                "file not found: `{rel}`; use write to create it"
            )));
        }
        if full.is_dir() {
            return Err(ToolError::Failed(format!("`{rel}` is a directory")));
        }
        let before = std::fs::read(&full)
            .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
        let original = String::from_utf8(before.clone())
            .map_err(|_| ToolError::Failed(format!("`{rel}` is not valid UTF-8 text")))?;

        let mut ops: Vec<(String, String, bool)> = Vec::new();
        if let Some(edits) = &args.edits {
            for e in edits {
                ops.push((
                    e.old_text.clone(),
                    e.new_text.clone(),
                    e.replace_all.unwrap_or(false),
                ));
            }
        }
        if let (Some(old), Some(new)) = (&args.old_text, &args.new_text)
            && ops.is_empty()
        {
            ops.push((old.clone(), new.clone(), args.replace_all.unwrap_or(false)));
        }
        if ops.is_empty() {
            return Err(ToolError::InvalidArgs(
                "provide old_text and new_text, or a non-empty edits array".into(),
            ));
        }
        let mut current = original.clone();
        for (n, (old, new, replace_all)) in ops.iter().enumerate() {
            if old.is_empty() {
                return Err(ToolError::InvalidArgs(format!(
                    "edit #{} has empty old_text",
                    n + 1
                )));
            }
            if old == new {
                continue;
            }
            let mut old = old.clone();
            let mut new = new.clone();
            let mut count = current.matches(old.as_str()).count();
            // Tolerate line-ending style mismatches by converting the search
            // and replacement text to the file's dominant line ending.
            if count == 0 && old.contains('\n') {
                if current.contains("\r\n") && !old.contains("\r\n") {
                    let crlf_old = old.replace("\r\n", "\n").replace('\n', "\r\n");
                    if current.contains(&crlf_old) {
                        old = crlf_old;
                        new = new.replace("\r\n", "\n").replace('\n', "\r\n");
                        count = current.matches(old.as_str()).count();
                    }
                } else if !current.contains("\r\n") && old.contains("\r\n") {
                    let lf_old = old.replace("\r\n", "\n");
                    if current.contains(&lf_old) {
                        old = lf_old;
                        new = new.replace("\r\n", "\n");
                        count = current.matches(old.as_str()).count();
                    }
                }
            }
            if count == 0 {
                if let Some(hint) = find_normalized_hint(&current, &old) {
                    let excerpt = format_numbered_excerpt(&current, hint.start_line, hint.end_line);
                    return Err(ToolError::Failed(format!(
                        "edit #{} failed: old_text was not found in `{rel}`, but it matches lines {}-{} after ignoring {}. Copy the exact text below into old_text:\n{}",
                        n + 1,
                        hint.start_line,
                        hint.end_line,
                        hint.description,
                        excerpt
                    )));
                }
                if let Some((start, window, matched)) = closest_line_match(&current, &old) {
                    let excerpt = format_numbered_excerpt(&current, start + 1, start + window);
                    return Err(ToolError::Failed(format!(
                        "edit #{} failed: old_text was not found in `{rel}`. Closest match is lines {}-{} ({} of {} lines match); check whitespace/content and copy the exact text:\n{}",
                        n + 1,
                        start + 1,
                        start + window,
                        matched,
                        old.lines().count().max(1),
                        excerpt
                    )));
                }
                return Err(ToolError::Failed(format!(
                    "edit #{} failed: old_text was not found in `{rel}` (file has {} lines). Read the file and copy the exact text.",
                    n + 1,
                    current.lines().count()
                )));
            }
            if count > 1 && !*replace_all {
                let mut lines: Vec<String> = current
                    .match_indices(old.as_str())
                    .take(5)
                    .map(|(idx, _)| line_number_at(&current, idx).to_string())
                    .collect();
                let more = count.saturating_sub(lines.len());
                let suffix = if more > 0 {
                    format!(", and {more} more")
                } else {
                    String::new()
                };
                if lines.is_empty() {
                    lines.push("?".into());
                }
                return Err(ToolError::Failed(format!(
                    "edit #{} failed: old_text matches {count} times in `{rel}` (lines {}{suffix}). Include more surrounding context, or set replace_all=true.",
                    n + 1,
                    lines.join(", ")
                )));
            }
            current = if *replace_all {
                current.replace(old.as_str(), new.as_str())
            } else {
                current.replacen(old.as_str(), new.as_str(), 1)
            };
        }
        if current == original {
            let pres = ToolPresentation::new(ToolKind::Edit, format!("Edit {rel}"))
                .with_summary("unchanged");
            return Ok(ToolOutcome::ok(
                format!(
                    "No changes were made to `{rel}`: the replacement text is identical to the existing text."
                ),
                pres,
            ));
        }
        let (diff, added, removed) = diff_texts(&rel, &original, &current);
        let after = current.into_bytes();
        atomic_write(&full, &after)?;
        let pres = ToolPresentation::new(ToolKind::Edit, format!("Edit {rel}"))
            .with_summary(format!("+{added} -{removed}"))
            .with_diff(diff);
        let mutation = FileMutationData {
            path: rel.clone(),
            before: Some(before),
            after: Some(after),
            added,
            removed,
        };
        Ok(
            ToolOutcome::ok(format!("Edited `{rel}` (+{added} -{removed} lines)."), pres)
                .with_mutations(vec![mutation]),
        )
    }
}

// ---------------------------------------------------------------------------
// ls
// ---------------------------------------------------------------------------

pub struct LsTool;

#[derive(Deserialize)]
struct LsArgs {
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    depth: Option<usize>,
}

fn walker(root: &Path, depth: usize) -> ignore::Walk {
    let mut b = WalkBuilder::new(root);
    b.hidden(false)
        .git_ignore(true)
        .git_global(false)
        .git_exclude(true)
        .parents(true)
        .max_depth(Some(depth.max(1)));
    b.filter_entry(|e| e.file_name() != ".git");
    b.build()
}

#[async_trait]
impl Tool for LsTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "ls".into(),
            description: "List files and directories under a path, respecting .gitignore. Directories are shown with a trailing slash.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Directory relative to the workspace root (default '.')."},
                    "depth": {"type": "integer", "description": "How many levels deep to list (default 2, max 5).", "minimum": 1, "maximum": 5}
                }
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let path = args
            .get("path")
            .and_then(|p| p.as_str())
            .unwrap_or(".")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("List {path}"),
            target: Some(path),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: LsArgs = parse_args(&args)?;
        let (dir, rel) =
            resolve_workspace_path(&ctx.workspace, args.path.as_deref().unwrap_or("."))?;
        if !dir.is_dir() {
            return Err(ToolError::Failed(format!("`{rel}` is not a directory")));
        }
        let depth = args.depth.unwrap_or(2).clamp(1, 5);
        let mut entries: Vec<String> = Vec::new();
        let mut truncated = false;
        for result in walker(&dir, depth).skip(1) {
            if ctx.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let Ok(entry) = result else { continue };
            let p = entry.path();
            let Ok(r) = p.strip_prefix(&dir) else {
                continue;
            };
            let mut s = r.to_string_lossy().replace('\\', "/");
            if entry.file_type().map(|t| t.is_dir()).unwrap_or(false) {
                s.push('/');
            }
            entries.push(s);
            if entries.len() >= 400 {
                truncated = true;
                break;
            }
        }
        entries.sort();
        let presentation = ToolPresentation::new(ToolKind::Read, format!("List {rel}"));
        if entries.is_empty() {
            return Ok(ToolOutcome::ok(
                "(empty directory)",
                presentation.with_summary("empty"),
            ));
        }
        let mut out = entries.join("\n");
        if truncated {
            out.push_str("\n[listing truncated at 400 entries]");
        }
        Ok(ToolOutcome::ok(
            out,
            presentation.with_summary(format!("{} entries", entries.len())),
        ))
    }
}

// ---------------------------------------------------------------------------
// glob
// ---------------------------------------------------------------------------

pub struct GlobTool;

#[derive(Deserialize)]
struct GlobArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
}

fn compile_glob(pattern: &str) -> Result<GlobMatcher, ToolError> {
    Ok(GlobBuilder::new(pattern)
        .literal_separator(false)
        .backslash_escape(false)
        .build()
        .map_err(|e| ToolError::InvalidArgs(format!("invalid glob `{pattern}`: {e}")))?
        .compile_matcher())
}

#[async_trait]
impl Tool for GlobTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "glob".into(),
            description: "Find files matching a glob pattern (e.g. `**/*.rs`, `src/**/mod.rs`). Returns paths relative to the search root, sorted by modification time as a hint of recency.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Glob pattern, e.g. `**/*.rs`."},
                    "path": {"type": "string", "description": "Directory to search (default workspace root)."}
                },
                "required": ["pattern"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let pattern = args
            .get("pattern")
            .and_then(|p| p.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Find files: {pattern}"),
            target: Some(pattern),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: GlobArgs = parse_args(&args)?;
        let (dir, rel) =
            resolve_workspace_path(&ctx.workspace, args.path.as_deref().unwrap_or("."))?;
        if !dir.is_dir() {
            return Err(ToolError::Failed(format!("`{rel}` is not a directory")));
        }
        let matcher = compile_glob(&args.pattern)?;
        let mut matches: Vec<(std::time::SystemTime, String)> = Vec::new();
        let mut truncated = false;
        for result in walker(&dir, 64).skip(1) {
            if ctx.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let Ok(entry) = result else { continue };
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let p = entry.path();
            let Ok(r) = p.strip_prefix(&dir) else {
                continue;
            };
            let rel_match = r.to_string_lossy().replace('\\', "/");
            if matcher.is_match(&rel_match) {
                let mtime = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(std::time::UNIX_EPOCH);
                matches.push((mtime, rel_match));
                if matches.len() >= 500 {
                    truncated = true;
                    break;
                }
            }
        }
        matches.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let paths: Vec<String> = matches.into_iter().map(|(_, p)| p).collect();
        let pres = ToolPresentation::new(ToolKind::Search, format!("Glob {}", args.pattern));
        if paths.is_empty() {
            return Ok(ToolOutcome::ok(
                format!("No files matched `{}` under `{rel}`.", args.pattern),
                pres.with_summary("0 files"),
            ));
        }
        let mut out = paths.join("\n");
        if truncated {
            out.push_str("\n[results truncated at 500 files]");
        }
        Ok(ToolOutcome::ok(
            out,
            pres.with_summary(format!("{} files", paths.len())),
        ))
    }
}

// ---------------------------------------------------------------------------
// grep
// ---------------------------------------------------------------------------

pub struct GrepTool;

#[derive(Deserialize)]
struct GrepArgs {
    pattern: String,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    glob: Option<String>,
    #[serde(default, alias = "caseInsensitive")]
    case_insensitive: Option<bool>,
    #[serde(default, alias = "maxResults")]
    max_results: Option<usize>,
}

#[async_trait]
impl Tool for GrepTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "grep".into(),
            description: "Search file contents with a regular expression. Returns `path:line: text` matches, respecting .gitignore. Filter files with the optional glob parameter.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression to search for."},
                    "path": {"type": "string", "description": "Directory or file to search (default workspace root)."},
                    "glob": {"type": "string", "description": "Only search files matching this glob, e.g. `*.rs` or `**/*.ts`."},
                    "case_insensitive": {"type": "boolean", "description": "Case-insensitive search (default false)."},
                    "max_results": {"type": "integer", "description": "Maximum matching lines to return (default 200, max 500).", "minimum": 1, "maximum": 500}
                },
                "required": ["pattern"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let pattern = args
            .get("pattern")
            .and_then(|p| p.as_str())
            .unwrap_or("?")
            .to_string();
        PermissionDescriptor {
            effect: ToolEffect::ReadOnly,
            summary: format!("Search: {pattern}"),
            target: Some(pattern),
            preview: None,
        }
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: GrepArgs = parse_args(&args)?;
        let (base, rel_base) =
            resolve_workspace_path(&ctx.workspace, args.path.as_deref().unwrap_or("."))?;
        if !base.exists() {
            return Err(ToolError::Failed(format!("path not found: `{rel_base}`")));
        }
        let re = RegexBuilder::new(&args.pattern)
            .case_insensitive(args.case_insensitive.unwrap_or(false))
            .build()
            .map_err(|e| ToolError::InvalidArgs(format!("invalid regex: {e}")))?;
        let file_glob = match &args.glob {
            Some(g) if !g.trim().is_empty() => Some(compile_glob(g.trim())?),
            _ => None,
        };
        let max_results = args.max_results.unwrap_or(200).clamp(1, 500);
        let mut out: Vec<String> = Vec::new();
        let mut files_with_matches = 0usize;
        let mut truncated = false;
        let presentation = ToolPresentation::new(
            ToolKind::Search,
            format!("Grep {}", ris_protocol::truncate_chars(&args.pattern, 40)),
        );

        let search_file = |path: &Path,
                           display: String,
                           out: &mut Vec<String>,
                           files_with_matches: &mut usize,
                           truncated: &mut bool|
         -> Result<bool, ToolError> {
            if ctx.is_cancelled() {
                return Err(ToolError::Cancelled);
            }
            let Ok(meta) = std::fs::metadata(path) else {
                return Ok(true);
            };
            if meta.len() > 2 * 1024 * 1024 || meta.len() == 0 {
                return Ok(true);
            }
            if let Some(m) = &file_glob {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if !m.is_match(&display) && !m.is_match(name) {
                    return Ok(true);
                }
            }
            let Ok(bytes) = std::fs::read(path) else {
                return Ok(true);
            };
            if bytes.iter().take(8192).any(|b| *b == 0) {
                return Ok(true);
            }
            let text = String::from_utf8_lossy(&bytes);
            let mut found_here = false;
            for (i, line) in text.lines().enumerate() {
                if re.is_match(line) {
                    if !found_here {
                        found_here = true;
                        *files_with_matches += 1;
                    }
                    let shown = ris_protocol::truncate_chars(line.trim_end(), 300);
                    out.push(format!("{display}:{}: {shown}", i + 1));
                    if out.len() >= max_results {
                        *truncated = true;
                        return Ok(false);
                    }
                }
            }
            Ok(true)
        };

        if base.is_file() {
            let files = std::fs::read_dir(base.parent().unwrap_or(&base)).ok();
            drop(files);
            let display = base
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
                .to_string();
            let _ = search_file(
                &base,
                display,
                &mut out,
                &mut files_with_matches,
                &mut truncated,
            )?;
        } else {
            for result in walker(&base, 64).skip(1) {
                let Ok(entry) = result else { continue };
                if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                    continue;
                }
                let p = entry.path();
                let Ok(r) = p.strip_prefix(&base) else {
                    continue;
                };
                let display = r.to_string_lossy().replace('\\', "/");
                if !search_file(
                    p,
                    display,
                    &mut out,
                    &mut files_with_matches,
                    &mut truncated,
                )? {
                    break;
                }
            }
        }
        if out.is_empty() {
            return Ok(ToolOutcome::ok(
                format!("No matches for `{}` under `{rel_base}`.", args.pattern),
                presentation.with_summary("0 matches"),
            ));
        }
        let mut text = out.join("\n");
        if truncated {
            text.push_str(&format!(
                "\n[results truncated at {max_results} matches; narrow the pattern, glob, or path]"
            ));
        }
        Ok(ToolOutcome::ok(
            text,
            presentation.with_summary(format!(
                "{} matches in {} files",
                out.len(),
                files_with_matches
            )),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::{ProgressFn, SubagentRequest, ToolHost};
    use ris_protocol::{CallId, SessionId, TodoItem, TurnId};
    use ris_sandbox::{SandboxPolicy, create_sandbox};
    use ris_skills::SkillRegistry;
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct NullHost;
    #[async_trait]
    impl ToolHost for NullHost {
        async fn set_todos(&self, _todos: Vec<TodoItem>) -> Result<(), String> {
            Ok(())
        }
        async fn spawn_subagent(
            &self,
            _req: SubagentRequest,
            _p: ProgressFn,
            _c: CancellationToken,
        ) -> Result<String, String> {
            Ok(String::new())
        }
        async fn ask_user(&self, _q: String, _o: Vec<String>) -> Result<String, String> {
            Ok(String::new())
        }
        async fn spill(&self, name: &str, _d: &[u8]) -> Result<String, String> {
            Ok(format!("/tmp/{name}"))
        }
    }

    fn ctx(ws: &Path) -> ToolContext {
        ToolContext {
            workspace: ws.to_path_buf(),
            cwd: ws.to_path_buf(),
            session_id: SessionId::parse("sess_test").unwrap(),
            call_id: CallId::from("call_test"),
            turn_id: TurnId::from("turn_test"),
            cancel: CancellationToken::new(),
            sandbox: create_sandbox(SandboxPolicy::workspace_write(ws)),
            skills: Arc::new(SkillRegistry::default()),
            host: Arc::new(NullHost),
            progress: Arc::new(|_| {}),
            depth: 0,
            allow_private_network: false,
        }
    }

    #[tokio::test]
    async fn write_read_edit_roundtrip_with_diff_and_mutations() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let out = WriteTool
            .execute(json!({"path": "src/a.txt", "content": "one\ntwo\n"}), &ctx)
            .await
            .unwrap();
        assert!(!out.output.is_error);
        assert_eq!(out.mutations.len(), 1);
        assert!(out.mutations[0].before.is_none());
        assert!(out.mutations[0].after.is_some());
        assert!(
            out.output
                .presentation
                .as_ref()
                .unwrap()
                .diff
                .as_ref()
                .unwrap()
                .contains("+one")
        );

        let read = ReadTool
            .execute(json!({"path": "src/a.txt"}), &ctx)
            .await
            .unwrap();
        let content = &read.output.content;
        assert!(content.contains("1| one"));
        assert!(content.contains("2| two"));

        let edit = EditTool
            .execute(
                json!({"path": "src/a.txt", "old_text": "two", "new_text": "three"}),
                &ctx,
            )
            .await
            .unwrap();
        let diff = edit
            .output
            .presentation
            .as_ref()
            .unwrap()
            .diff
            .as_ref()
            .unwrap();
        assert!(diff.contains("-two"));
        assert!(diff.contains("+three"));
        assert_eq!(
            std::fs::read_to_string(ws.path().join("src/a.txt")).unwrap(),
            "one\nthree\n"
        );

        // Non-unique match is rejected with guidance.
        WriteTool
            .execute(json!({"path": "dup.txt", "content": "x x\n"}), &ctx)
            .await
            .unwrap();
        let err = EditTool
            .execute(
                json!({"path": "dup.txt", "old_text": "x", "new_text": "y"}),
                &ctx,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("matches 2 times"));
        let ok = EditTool
            .execute(
                json!({"path": "dup.txt", "old_text": "x", "new_text": "y", "replace_all": true}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(ok.output.content.contains("Edited"));
        assert_eq!(
            std::fs::read_to_string(ws.path().join("dup.txt")).unwrap(),
            "y y\n"
        );
    }

    #[tokio::test]
    async fn read_pages_with_offset_and_reports_truncation() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        let content: String = (1..=10).map(|i| format!("line {i}\n")).collect();
        WriteTool
            .execute(json!({"path": "big.txt", "content": content}), &ctx)
            .await
            .unwrap();
        let out = ReadTool
            .execute(json!({"path": "big.txt", "offset": 4, "limit": 3}), &ctx)
            .await
            .unwrap();
        assert!(out.output.content.contains("4| line 4"));
        assert!(out.output.content.contains("6| line 6"));
        assert!(!out.output.content.contains("7| line 7"));
        assert!(out.output.content.contains("offset=7"));
    }

    #[tokio::test]
    async fn paths_cannot_escape_via_dotdot_or_symlink() {
        let outer = tempfile::tempdir().unwrap();
        let ws = outer.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let ctx = ctx(&ws);
        let err = WriteTool
            .execute(json!({"path": "../escape.txt", "content": "x"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the workspace"));
        let err = ReadTool
            .execute(json!({"path": "/etc/hosts"}), &ctx)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the workspace"));

        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(outer.path(), ws.join("link")).unwrap();
            let err = WriteTool
                .execute(json!({"path": "link/escape2.txt", "content": "x"}), &ctx)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("outside the workspace"));
            assert!(!outer.path().join("escape2.txt").exists());
        }
    }

    #[tokio::test]
    async fn ls_glob_grep_respect_limits_and_gitignore() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        WriteTool.execute(json!({"path": "src/main.rs", "content": "fn main() {\n    println!(\"hello\");\n}\n"}), &ctx).await.unwrap();
        WriteTool.execute(json!({"path": "src/lib.rs", "content": "pub fn hello() -> &'static str { \"hello\" }\n"}), &ctx).await.unwrap();
        WriteTool
            .execute(
                json!({"path": "notes.txt", "content": "hello notes\n"}),
                &ctx,
            )
            .await
            .unwrap();
        std::fs::write(ws.path().join(".gitignore"), "ignored/\n").unwrap();
        std::fs::create_dir_all(ws.path().join("ignored")).unwrap();
        std::fs::write(ws.path().join("ignored/x.rs"), "hello ignored\n").unwrap();
        let _ = std::fs::create_dir_all(ws.path().join(".git"));
        std::fs::write(ws.path().join(".git/config"), "hello git\n").unwrap();

        let ls = LsTool
            .execute(json!({"path": ".", "depth": 2}), &ctx)
            .await
            .unwrap();
        assert!(ls.output.content.contains("src/main.rs"));
        assert!(!ls.output.content.contains("ignored/"));
        assert!(
            !ls.output
                .content
                .lines()
                .any(|l| l == ".git/" || l.starts_with(".git/"))
        );

        let glob = GlobTool
            .execute(json!({"pattern": "**/*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(glob.output.content.contains("src/main.rs"));
        assert!(glob.output.content.contains("src/lib.rs"));
        assert!(!glob.output.content.contains("ignored/x.rs"));

        let grep = GrepTool
            .execute(json!({"pattern": "hello", "glob": "*.rs"}), &ctx)
            .await
            .unwrap();
        assert!(grep.output.content.contains("src/main.rs:2:"));
        assert!(grep.output.content.contains("src/lib.rs:1:"));
        assert!(!grep.output.content.contains("notes.txt"));
        assert!(!grep.output.content.contains("ignored/x.rs"));
        let limited = GrepTool
            .execute(json!({"pattern": "hello", "max_results": 1}), &ctx)
            .await
            .unwrap();
        assert!(limited.output.content.contains("truncated"));
    }
    #[tokio::test]
    async fn read_allows_loaded_skill_resources_and_blocks_other_home_files() {
        let ws = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let skill_dir = home.path().join(".ris/skills/release-notes");
        std::fs::create_dir_all(skill_dir.join("references")).unwrap();
        std::fs::create_dir_all(skill_dir.join("scripts")).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: release-notes\ndescription: Compile release notes\n---\nSee references/guide.md and scripts/run.py.",
        )
        .unwrap();
        std::fs::write(skill_dir.join("references/guide.md"), "release guide").unwrap();
        std::fs::write(skill_dir.join("scripts/run.py"), "print('hi')").unwrap();
        std::fs::write(home.path().join("secret.txt"), "top secret").unwrap();

        let mut c = ctx(ws.path());
        c.skills = Arc::new(SkillRegistry::discover(ws.path(), Some(home.path()), &[]));

        let guide = skill_dir.join("references/guide.md");
        let out = ReadTool
            .execute(json!({"path": guide.display().to_string()}), &c)
            .await
            .unwrap();
        assert!(out.output.content.contains("release guide"));
        assert!(
            out.output
                .presentation
                .as_ref()
                .unwrap()
                .title
                .contains("skill:release-notes/references/guide.md")
        );

        let script = skill_dir.join("scripts/run.py");
        let out = ReadTool
            .execute(json!({"path": script.display().to_string()}), &c)
            .await
            .unwrap();
        assert!(out.output.content.contains("print('hi')"));

        let secret = home.path().join("secret.txt");
        let err = ReadTool
            .execute(json!({"path": secret.display().to_string()}), &c)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("outside the workspace"), "{err}");
    }
    #[tokio::test]
    async fn read_json_field_without_dumping_body() {
        let ws = tempfile::tempdir().unwrap();
        let c = ctx(ws.path());
        std::fs::write(
            ws.path().join("rows.json"),
            r#"[{"title":"海风","body":"ignored"}]"#,
        )
        .unwrap();
        let out = ReadTool
            .execute(json!({"path":"rows.json","select":"[0].title"}), &c)
            .await
            .unwrap();
        assert_eq!(out.output.content, r#""海风""#);
        for sel in ["[1]", "[0:1].missing"] {
            assert!(
                ReadTool
                    .execute(json!({"path":"rows.json","select":sel}), &c)
                    .await
                    .is_err()
            );
        }
    }
    #[tokio::test]
    async fn edit_reports_actionable_diagnostics_and_handles_crlf_and_noop() {
        let ws = tempfile::tempdir().unwrap();
        let ctx = ctx(ws.path());
        WriteTool
            .execute(
                json!({"path": "diag.txt", "content": "alpha\n  beta: 1\n  gamma: 2\ndelta\n"}),
                &ctx,
            )
            .await
            .unwrap();

        // Missing text with a nearby candidate shows line numbers and context.
        let err = EditTool
            .execute(
                json!({"path": "diag.txt", "old_text": "  beta: 1\n  gamma: 3", "new_text": "x"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("Closest match") && err.contains("lines 2-3"),
            "{err}"
        );
        assert!(err.contains("2|   beta: 1"), "{err}");
        assert!(err.contains("3|   gamma: 2"), "{err}");

        // Trailing-whitespace-only differences explain how to recover.
        WriteTool
            .execute(json!({"path": "ws.txt", "content": "one   \ntwo\n"}), &ctx)
            .await
            .unwrap();
        let err = EditTool
            .execute(
                json!({"path": "ws.txt", "old_text": "one\ntwo", "new_text": "x"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("trailing whitespace"), "{err}");
        assert!(err.contains("1| one"), "{err}");

        // Ambiguous matches report the line numbers.
        WriteTool
            .execute(json!({"path": "dup2.txt", "content": "x\ny\nx\n"}), &ctx)
            .await
            .unwrap();
        let err = EditTool
            .execute(
                json!({"path": "dup2.txt", "old_text": "x", "new_text": "z"}),
                &ctx,
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("matches 2 times") && err.contains("lines 1, 3"),
            "{err}"
        );

        // Identical replacement is a benign no-op, not an error.
        let noop = EditTool
            .execute(
                json!({"path": "diag.txt", "old_text": "alpha", "new_text": "alpha"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!noop.output.is_error);
        assert!(noop.output.content.contains("No changes") && noop.mutations.is_empty());

        // CRLF files accept LF old_text/new_text while preserving CRLF.
        std::fs::write(ws.path().join("crlf.txt"), "first\r\nsecond\r\n").unwrap();
        let crlf = EditTool
            .execute(
                json!({"path": "crlf.txt", "old_text": "first\nsecond", "new_text": "first\nchanged"}),
                &ctx,
            )
            .await
            .unwrap();
        assert!(!crlf.output.is_error);
        assert_eq!(
            std::fs::read_to_string(ws.path().join("crlf.txt")).unwrap(),
            "first\r\nchanged\r\n"
        );
    }
}
