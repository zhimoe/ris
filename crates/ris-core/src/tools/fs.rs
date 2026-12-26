use super::{
    FileMutationData, PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, parse_args,
};
use crate::provider::ToolSpec;
use crate::safe_fs::{FileOps, SafeWorkspace};
use crate::skills::SkillRegistry;
use crate::store::sha256_hex;
use async_trait::async_trait;
use globset::{GlobBuilder, GlobMatcher};
use ignore::WalkBuilder;
use regex::RegexBuilder;
use ris_wire::{InputImage, ToolEffect, ToolKind, ToolPresentation};
use serde::Deserialize;
use serde_json::{Value, json};
use similar::{ChangeTag, TextDiff};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

const MAX_READ_LINES: usize = 2000;
const MAX_READ_BYTES: usize = 50_000;
const MAX_FILE_BYTES: u64 = 20 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_GREP_FILE_BYTES: u64 = 8 * 1024 * 1024;

// ---------------------------------------------------------------------------
// FileStateCache
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CachedFileState {
    pub canonical_path: PathBuf,
    pub rel_path: String,
    pub sha256: String,
    pub mtime_ns: Option<u128>,
    pub is_partial: bool,
    pub is_image: bool,
    pub last_touched_seq: u64,
}

/// Session-scoped thread-safe map tracking read and edited files to enforce
/// Read-Before-Edit, Read-Before-Overwrite, external-modification staleness
/// detection, and post-compaction hot-file restoration.
#[derive(Default, Debug)]
pub struct FileStateCache {
    entries: Mutex<HashMap<PathBuf, CachedFileState>>,
    seq: AtomicU64,
}

fn mtime_to_ns(mtime: Option<SystemTime>) -> Option<u128> {
    mtime.and_then(|t| t.duration_since(UNIX_EPOCH).ok().map(|d| d.as_nanos()))
}

impl FileStateCache {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clone_snapshot(&self) -> Self {
        let map = self.entries.lock().unwrap().clone();
        let cur = self.seq.load(Ordering::Relaxed);
        Self {
            entries: Mutex::new(map),
            seq: AtomicU64::new(cur),
        }
    }

    pub fn clear(&self) {
        self.entries.lock().unwrap().clear();
    }

    pub fn record_read(
        &self,
        canonical_path: PathBuf,
        rel_path: String,
        bytes: &[u8],
        mtime: Option<SystemTime>,
        is_partial: bool,
        is_image: bool,
    ) {
        let sha256 = sha256_hex(bytes);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut map = self.entries.lock().unwrap();
        let keep_full = map
            .get(&canonical_path)
            .is_some_and(|prev| !prev.is_partial && prev.sha256 == sha256);
        map.insert(
            canonical_path.clone(),
            CachedFileState {
                canonical_path,
                rel_path,
                sha256,
                mtime_ns: mtime_to_ns(mtime),
                is_partial: is_partial && !keep_full,
                is_image,
                last_touched_seq: seq,
            },
        );
    }

    pub fn record_write(
        &self,
        canonical_path: PathBuf,
        rel_path: String,
        bytes: &[u8],
        mtime: Option<SystemTime>,
    ) {
        let sha256 = sha256_hex(bytes);
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(
                canonical_path.clone(),
                CachedFileState {
                    canonical_path,
                    rel_path,
                    sha256,
                    mtime_ns: mtime_to_ns(mtime),
                    is_partial: false,
                    is_image: false,
                    last_touched_seq: seq,
                },
            );
    }

    pub fn invalidate(&self, canonical_path: &Path) {
        self.entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(canonical_path);
    }

    pub fn check_can_edit(
        &self,
        canonical_path: &Path,
        rel: &str,
        current_bytes: &[u8],
    ) -> Result<(), ToolError> {
        let cached = self.entries.lock().unwrap().get(canonical_path).cloned();
        let Some(state) = cached else {
            return Err(ToolError::Failed(format!(
                "`{rel}` has not been read yet in this session; call `read` on `{rel}` before editing it"
            )));
        };
        let current_sha = sha256_hex(current_bytes);
        if current_sha != state.sha256 {
            return Err(ToolError::Failed(format!(
                "`{rel}` was modified externally since it was last read; call `read` on `{rel}` again before editing"
            )));
        }
        Ok(())
    }

    pub fn check_can_overwrite(
        &self,
        canonical_path: &Path,
        rel: &str,
        current_bytes: &[u8],
    ) -> Result<(), ToolError> {
        let cached = self.entries.lock().unwrap().get(canonical_path).cloned();
        let Some(state) = cached else {
            return Err(ToolError::Failed(format!(
                "`{rel}` already exists and has not been read in this session; call `read` on `{rel}` before overwriting it with `write` (or use `edit` after reading)"
            )));
        };
        let current_sha = sha256_hex(current_bytes);
        if current_sha != state.sha256 {
            return Err(ToolError::Failed(format!(
                "`{rel}` was modified externally since it was last read; call `read` on `{rel}` again before overwriting"
            )));
        }
        Ok(())
    }

    /// Return up to `max_files` most recently read/edited workspace text files.
    pub fn recent_hot_files(&self, workspace: &Path, max_files: usize) -> Vec<CachedFileState> {
        let ws = workspace
            .canonicalize()
            .unwrap_or_else(|_| workspace.to_path_buf());
        let mut items: Vec<CachedFileState> = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .filter(|e| !e.is_image && e.canonical_path.starts_with(&ws))
            .cloned()
            .collect();
        items.sort_by_key(|a| std::cmp::Reverse(a.last_touched_seq));
        items.truncate(max_files);
        items
    }

    /// Create an isolated snapshot copy of the current cache entries (for child
    /// subagents or forked sessions so mutations/reads do not race).
    pub fn snapshot_clone(&self) -> Self {
        let entries = self
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        let seq = self.seq.load(Ordering::Relaxed);
        Self {
            entries: Mutex::new(entries),
            seq: AtomicU64::new(seq),
        }
    }
}

// ---------------------------------------------------------------------------
// Path safety
// ---------------------------------------------------------------------------

use crate::policy::lexical_normalize;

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
fn resolve_skill_read_path(
    skills: &SkillRegistry,
    input: &str,
    allow_dir: bool,
) -> Option<(PathBuf, String)> {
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
    if !canon.is_file() && !(allow_dir && canon.is_dir()) {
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

/// Allow read-only access (`read` and `grep`) to session spill files emitted by
/// `shell` (`[full output: <path>]`). Canonicalized first so symlinks or `..`
/// cannot escape `spill_dir`.
fn resolve_spill_read_path(
    spill_dir: Option<&Path>,
    input: &str,
    allow_dir: bool,
) -> Option<(PathBuf, String)> {
    let root = spill_dir?.canonicalize().ok()?;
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
    if !canon.starts_with(&root) {
        return None;
    }
    if !canon.is_file() && !(allow_dir && canon.is_dir()) {
        return None;
    }
    let rel = canon
        .strip_prefix(&root)
        .map(|r| r.to_string_lossy().replace('\\', "/"))
        .unwrap_or_default();
    let label = if rel.is_empty() {
        "spill:".to_string()
    } else {
        format!("spill:{rel}")
    };
    Some((canon, label))
}

/// Resolve a read path inside the workspace, a loaded skill bundle, or the
/// session's read-only spill directory. Returns `(full_path, label, in_workspace)`.
fn resolve_read_path(ctx: &ToolContext, input: &str) -> Result<(PathBuf, String, bool), ToolError> {
    match resolve_workspace_path(&ctx.workspace, input) {
        Ok((full, rel)) => Ok((full, rel, true)),
        Err(workspace_err) => resolve_skill_read_path(&ctx.skills, input, false)
            .or_else(|| resolve_spill_read_path(ctx.spill_dir.as_deref(), input, false))
            .map(|(full, label)| (full, label, false))
            .ok_or(workspace_err),
    }
}

fn resolve_grep_path(ctx: &ToolContext, input: &str) -> Result<(PathBuf, String), ToolError> {
    match resolve_workspace_path(&ctx.workspace, input) {
        Ok(path) => Ok(path),
        Err(workspace_err) => resolve_skill_read_path(&ctx.skills, input, true)
            .or_else(|| resolve_spill_read_path(ctx.spill_dir.as_deref(), input, true))
            .ok_or(workspace_err),
    }
}

fn detect_image_media_type(path: &Path) -> Option<&'static str> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    match ext.as_str() {
        "png" => Some("image/png"),
        "jpg" | "jpeg" => Some("image/jpeg"),
        "gif" => Some("image/gif"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Read an image file (PNG/JPEG/GIF/WebP, max 10 MiB) into a base64 `InputImage`
/// suitable for `SubmitRequest.images`.
pub fn load_input_image(path: &Path) -> Result<InputImage, String> {
    let media_type = detect_image_media_type(path).ok_or_else(|| {
        format!(
            "unsupported image extension for `{}` (expected png, jpg, jpeg, gif, or webp)",
            path.display()
        )
    })?;
    let bytes =
        std::fs::read(path).map_err(|e| format!("cannot read image `{}`: {e}", path.display()))?;
    if bytes.is_empty() {
        return Err(format!("image `{}` is empty", path.display()));
    }
    if bytes.len() as u64 > MAX_IMAGE_BYTES {
        return Err(format!(
            "image `{}` exceeds {} bytes limit",
            path.display(),
            MAX_IMAGE_BYTES
        ));
    }
    Ok(InputImage::from_bytes(media_type, &bytes))
}

fn parse_image_dimensions(media_type: &str, bytes: &[u8]) -> Option<(u32, u32)> {
    match media_type {
        "image/png" if bytes.len() >= 24 && &bytes[..8] == b"\x89PNG\r\n\x1a\n" => {
            let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
            let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
            Some((w, h))
        }
        "image/gif"
            if bytes.len() >= 10 && (&bytes[..6] == b"GIF87a" || &bytes[..6] == b"GIF89a") =>
        {
            let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
            let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
            Some((w, h))
        }
        _ => None,
    }
}

pub(crate) fn safe_write_workspace(
    workspace: &Path,
    rel: &str,
    data: &[u8],
) -> Result<(), ToolError> {
    if crate::shell_classify::is_git_metadata_path(rel) {
        return Err(ToolError::Failed(
            "writing inside `.git` metadata is blocked".into(),
        ));
    }
    use crate::safe_fs::{FileOps, SafeWorkspace};
    let ws = SafeWorkspace::new(workspace).map_err(ToolError::Failed)?;
    ws.write(rel, data).map_err(ToolError::Failed)
}

pub(crate) fn safe_remove_workspace(workspace: &Path, rel: &str) -> Result<(), ToolError> {
    if crate::shell_classify::is_git_metadata_path(rel) {
        return Err(ToolError::Failed(
            "modifying `.git` metadata is blocked".into(),
        ));
    }
    use crate::safe_fs::{FileOps, SafeWorkspace};
    let ws = SafeWorkspace::new(workspace).map_err(ToolError::Failed)?;
    ws.remove(rel).map_err(ToolError::Failed)
}

pub(crate) fn diff_texts(rel: &str, old: &str, new: &str) -> (String, u32, u32) {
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
            description: "Read a text file or image (.png, .jpg, .jpeg, .gif, .webp) from the workspace (or a loaded skill's resources or a session spill file). Text files include line numbers; use offset (1-based line) and limit to page through large files, or `select` on JSON files. Always read an existing file before editing or overwriting it. Do NOT re-read a file after edit or write to verify — edit/write fails on error and tracks file state for you.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Path relative to the workspace root (or an absolute path inside the workspace, a loaded skill's directory, or a session spill file)."},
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
        let (full, rel, in_workspace) = resolve_read_path(ctx, &args.path)?;
        if full.is_dir() {
            return Err(ToolError::Failed(format!(
                "`{rel}` is a directory; use the ls tool"
            )));
        }
        let meta = std::fs::metadata(&full)
            .map_err(|_| ToolError::Failed(format!("file not found: `{rel}`")))?;

        // Multimodal image inspection (.png, .jpg, .jpeg, .gif, .webp).
        if let Some(media_type) = detect_image_media_type(&full) {
            if meta.len() > MAX_IMAGE_BYTES {
                return Err(ToolError::Failed(format!(
                    "image `{rel}` is too large ({} bytes; max 8 MiB)",
                    meta.len()
                )));
            }
            let bytes = std::fs::read(&full)
                .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
            if in_workspace && let Some(cache) = &ctx.file_state_cache {
                cache.record_read(
                    full.clone(),
                    rel.clone(),
                    &bytes,
                    meta.modified().ok(),
                    false,
                    true,
                );
            }
            let dims = parse_image_dimensions(media_type, &bytes)
                .map(|(w, h)| format!("{w}x{h}, "))
                .unwrap_or_default();
            let img = InputImage::from_bytes(media_type, &bytes);
            let caption = format!(
                "Read image `{rel}` ({media_type}, {dims}{} bytes).",
                bytes.len()
            );
            let pres = ToolPresentation::new(ToolKind::Read, format!("Read {rel}"))
                .with_summary(format!("{media_type} ({} bytes)", bytes.len()));
            return Ok(ToolOutcome::ok(caption, pres).with_images(vec![img]));
        }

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
            if in_workspace && let Some(cache) = &ctx.file_state_cache {
                cache.record_read(
                    full.clone(),
                    rel.clone(),
                    &bytes,
                    meta.modified().ok(),
                    true,
                    false,
                );
            }
            let Some(selected) = super::json_select::select_json_path(&root, sel) else {
                let structure = super::json_select::describe_json_structure(&root);
                let mut msg =
                    format!("JSON selector `{sel}` did not match. Structure: {structure}");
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
            if in_workspace && let Some(cache) = &ctx.file_state_cache {
                cache.record_read(full, rel, &bytes, meta.modified().ok(), false, false);
            }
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
        for (i, line) in lines.iter().enumerate().skip(start).take(limit) {
            let display_line = ris_wire::truncate_chars(line, 2000);
            let formatted = format!("{:>5}| {}\n", i + 1, display_line);
            if out.len() + formatted.len() > MAX_READ_BYTES && shown > 0 {
                break;
            }
            out.push_str(&formatted);
            shown += 1;
        }
        let shown_end = start + shown;
        let more = shown_end < total
            || lines
                .iter()
                .skip(start)
                .take(shown)
                .any(|l| l.chars().count() > 2000);
        let is_partial = offset > 1 || more;
        if in_workspace && let Some(cache) = &ctx.file_state_cache {
            cache.record_read(
                full.clone(),
                rel.clone(),
                &bytes,
                meta.modified().ok(),
                is_partial,
                false,
            );
        }
        if shown_end < total {
            out.push_str(&format!(
                "[{} lines shown of {}; use offset={} to continue]",
                shown,
                total,
                shown_end + 1
            ));
        }
        if more {
            let trimmed_start = bytes.iter().copied().find(|b| !b.is_ascii_whitespace());
            let looks_json = rel.to_ascii_lowercase().ends_with(".json")
                || matches!(trimmed_start, Some(b'{' | b'['));
            if looks_json && let Ok(root) = serde_json::from_slice::<Value>(&bytes) {
                let structure = super::json_select::describe_json_structure(&root);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
                out.push_str(&format!(
                    "[JSON structure: {structure}; pass `select` to extract specific fields or slices]"
                ));
            }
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
            description: "Create a new file or overwrite an existing file with the given content. Parent directories are created. Existing files MUST be read first with `read` before overwriting; prefer `edit` for small changes to existing files. Do NOT re-read a file after edit or write to verify — edit/write fails on error and tracks file state for you.".into(),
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
            let existing = std::fs::read(&full)
                .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
            if let Some(cache) = &ctx.file_state_cache {
                cache.check_can_overwrite(&full, &rel, &existing)?;
            }
            Some(existing)
        } else {
            None
        };
        let after = args.content.as_bytes().to_vec();
        if before.as_deref() == Some(after.as_slice()) {
            if let Some(cache) = &ctx.file_state_cache {
                let mtime = std::fs::metadata(&full)
                    .ok()
                    .and_then(|m| m.modified().ok());
                cache.record_write(full, rel.clone(), &after, mtime);
            }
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
        safe_write_workspace(&ctx.workspace, &rel, &after)?;
        if let Some(cache) = &ctx.file_state_cache {
            let canon = full.canonicalize().unwrap_or_else(|_| full.clone());
            let mtime = std::fs::metadata(&canon)
                .ok()
                .and_then(|m| m.modified().ok());
            cache.record_write(canon, rel.clone(), &after, mtime);
        }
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
            description: "Replace exact text in an existing file (must have been read first with `read`). Provide path plus either old_text/new_text or an edits array of {old_text,new_text} applied in order. Each old_text must match uniquely unless replace_all is true. Returns a diff. Do NOT re-read a file after edit or write to verify — edit/write fails on error and tracks file state for you.".into(),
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
        if let Some(cache) = &ctx.file_state_cache {
            cache.check_can_edit(&full, &rel, &before)?;
        }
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
            if let Some(cache) = &ctx.file_state_cache {
                let mtime = std::fs::metadata(&full)
                    .ok()
                    .and_then(|m| m.modified().ok());
                cache.record_write(full, rel.clone(), &before, mtime);
            }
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
        safe_write_workspace(&ctx.workspace, &rel, &after)?;
        if let Some(cache) = &ctx.file_state_cache {
            let canon = full.canonicalize().unwrap_or_else(|_| full.clone());
            let mtime = std::fs::metadata(&canon)
                .ok()
                .and_then(|m| m.modified().ok());
            cache.record_write(canon, rel.clone(), &after, mtime);
        }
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
// delete_file
// ---------------------------------------------------------------------------

pub struct DeleteFileTool;

#[derive(Deserialize)]
struct DeleteFileArgs {
    path: String,
}

#[async_trait]
impl Tool for DeleteFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delete_file".into(),
            description: "Delete a regular file inside the workspace (must have been read first if tracked). Recorded in rewind snapshots so `/rewind` can restore deleted files.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "Workspace-relative file path to delete."}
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
            summary: format!("Delete {path}"),
            target: Some(path),
            preview: None,
        }
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: DeleteFileArgs = parse_args(&args)?;
        let (full, rel) = resolve_workspace_path(&ctx.workspace, &args.path)?;
        if !full.exists() {
            return Err(ToolError::Failed(format!("file not found: `{rel}`")));
        }
        if full.is_dir() {
            return Err(ToolError::Failed(format!(
                "`{rel}` is a directory; delete_file only removes regular files"
            )));
        }
        let before = std::fs::read(&full)
            .map_err(|e| ToolError::Failed(format!("cannot read `{rel}`: {e}")))?;
        if let Some(cache) = &ctx.file_state_cache {
            cache.check_can_overwrite(&full, &rel, &before)?;
        }
        let removed = String::from_utf8_lossy(&before).lines().count() as u32;
        safe_remove_workspace(&ctx.workspace, &rel)?;
        if let Some(cache) = &ctx.file_state_cache {
            cache.invalidate(&full);
        }
        let pres = ToolPresentation::new(ToolKind::Edit, format!("Delete {rel}"))
            .with_summary(format!("-{removed}"));
        let mutation = FileMutationData {
            path: rel.clone(),
            before: Some(before),
            after: None,
            added: 0,
            removed,
        };
        Ok(ToolOutcome::ok(format!("Deleted `{rel}`."), pres).with_mutations(vec![mutation]))
    }
}

// ---------------------------------------------------------------------------
// move_file
// ---------------------------------------------------------------------------

pub struct MoveFileTool;

#[derive(Deserialize)]
struct MoveFileArgs {
    #[serde(alias = "source", alias = "from")]
    src: String,
    #[serde(alias = "destination", alias = "to")]
    dst: String,
}

#[async_trait]
impl Tool for MoveFileTool {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "move_file".into(),
            description: "Move or rename a regular file inside the workspace. Recorded in rewind snapshots so `/rewind` can undo the move.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "src": {"type": "string", "description": "Source workspace-relative file path."},
                    "dst": {"type": "string", "description": "Destination workspace-relative file path."}
                },
                "required": ["src", "dst"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let src = args
            .get("src")
            .or_else(|| args.get("source"))
            .or_else(|| args.get("from"))
            .and_then(|p| p.as_str())
            .unwrap_or("?");
        let dst = args
            .get("dst")
            .or_else(|| args.get("destination"))
            .or_else(|| args.get("to"))
            .and_then(|p| p.as_str())
            .unwrap_or("?");
        let target = if crate::shell_classify::is_git_metadata_path(src) {
            src.to_string()
        } else {
            dst.to_string()
        };
        PermissionDescriptor {
            effect: ToolEffect::WorkspaceWrite,
            summary: format!("Move {src} -> {dst}"),
            target: Some(target),
            preview: None,
        }
    }

    fn extra_permission_targets(&self, args: &Value) -> Vec<String> {
        let mut out = Vec::new();
        for key in ["src", "source", "from", "dst", "destination", "to"] {
            if let Some(p) = args.get(key).and_then(|v| v.as_str())
                && !p.is_empty()
                && !out.iter().any(|existing| existing == p)
            {
                out.push(p.to_string());
            }
        }
        out
    }

    fn concurrency_safe(&self, _args: &Value) -> bool {
        false
    }

    async fn execute(&self, args: Value, ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: MoveFileArgs = parse_args(&args)?;
        let (src_full, src_rel) = resolve_workspace_path(&ctx.workspace, &args.src)?;
        let (dst_full, dst_rel) = resolve_workspace_path(&ctx.workspace, &args.dst)?;
        if crate::shell_classify::is_git_metadata_path(&src_rel)
            || crate::shell_classify::is_git_metadata_path(&dst_rel)
        {
            return Err(ToolError::Failed(
                "moving to or from `.git` metadata is blocked".into(),
            ));
        }
        if src_rel == dst_rel {
            return Err(ToolError::InvalidArgs(
                "source and destination paths are identical".into(),
            ));
        }
        if src_full.is_dir() {
            return Err(ToolError::Failed(format!(
                "`{src_rel}` is a directory; move_file only moves regular files"
            )));
        }
        if dst_full.is_dir() {
            return Err(ToolError::Failed(format!(
                "destination `{dst_rel}` is a directory"
            )));
        }
        let safe_ws = SafeWorkspace::new(&ctx.workspace).map_err(ToolError::Failed)?;
        let src_bytes = safe_ws
            .read(&src_rel)
            .map_err(ToolError::Failed)?
            .ok_or_else(|| ToolError::Failed(format!("file not found: `{src_rel}`")))?;
        let dst_before = safe_ws.read(&dst_rel).map_err(ToolError::Failed)?;
        if let Some(existing) = &dst_before
            && let Some(cache) = &ctx.file_state_cache
        {
            cache.check_can_overwrite(&dst_full, &dst_rel, existing)?;
        }
        let line_count = String::from_utf8_lossy(&src_bytes).lines().count() as u32;
        safe_write_workspace(&ctx.workspace, &dst_rel, &src_bytes)?;
        safe_remove_workspace(&ctx.workspace, &src_rel)?;
        if let Some(cache) = &ctx.file_state_cache {
            cache.invalidate(&src_full);
            let canon = dst_full.canonicalize().unwrap_or_else(|_| dst_full.clone());
            let mtime = std::fs::metadata(&canon)
                .ok()
                .and_then(|m| m.modified().ok());
            cache.record_write(canon, dst_rel.clone(), &src_bytes, mtime);
        }
        let pres = ToolPresentation::new(ToolKind::Edit, format!("Move {src_rel} -> {dst_rel}"))
            .with_summary("moved");
        let mutations = vec![
            FileMutationData {
                path: dst_rel.clone(),
                before: dst_before,
                after: Some(src_bytes.clone()),
                added: line_count,
                removed: 0,
            },
            FileMutationData {
                path: src_rel.clone(),
                before: Some(src_bytes),
                after: None,
                added: 0,
                removed: line_count,
            },
        ];
        Ok(
            ToolOutcome::ok(format!("Moved `{src_rel}` to `{dst_rel}`."), pres)
                .with_mutations(mutations),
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
            description: "Search file contents (in the workspace, loaded skills, or session spill files) with a regular expression. Returns `path:line: text` matches, respecting .gitignore. Filter files with the optional glob parameter.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "pattern": {"type": "string", "description": "Regular expression to search for."},
                    "path": {"type": "string", "description": "Directory or file to search (default workspace root; also accepts session spill file paths)."},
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
        let (base, rel_base) = resolve_grep_path(ctx, args.path.as_deref().unwrap_or("."))?;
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
            format!("Grep {}", ris_wire::truncate_chars(&args.pattern, 40)),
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
            if meta.len() > MAX_GREP_FILE_BYTES || meta.len() == 0 {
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
                    let shown = ris_wire::truncate_chars(line.trim_end(), 300);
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
    use crate::sandbox::{SandboxPolicy, create_sandbox};
    use crate::skills::SkillRegistry;
    use crate::tools::{ProgressFn, SubagentRequest, ToolHost};
    use ris_wire::{CallId, SessionId, TodoItem, TurnId};
    use std::sync::Arc;
    use tokio_util::sync::CancellationToken;

    struct NullHost {
        spill_dir: Option<PathBuf>,
    }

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
        async fn spill(&self, name: &str, data: &[u8]) -> Result<String, String> {
            let dir = self.spill_dir.clone().unwrap_or_else(std::env::temp_dir);
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let p = dir.join(name);
            std::fs::write(&p, data).map_err(|e| e.to_string())?;
            Ok(p.display().to_string())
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
            host: Arc::new(NullHost { spill_dir: None }),
            progress: Arc::new(|_| {}),
            depth: 0,
            allow_private_network: false,
            spill_dir: None,
            file_state_cache: None,
            bg_shells: None,
            browser_domains: Vec::new(),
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
    async fn file_state_cache_enforces_read_before_edit_overwrite_and_staleness() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::write(ws.path().join("existing.txt"), "alpha\nbeta\n").unwrap();
        let mut c = ctx(ws.path());
        c.file_state_cache = Some(Arc::new(FileStateCache::new()));

        // 1. Editing an unread existing file is rejected.
        let err = EditTool
            .execute(
                json!({"path": "existing.txt", "old_text": "alpha", "new_text": "ALPHA"}),
                &c,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("has not been read"), "{err}");

        // 2. Overwriting an unread existing file with `write` is rejected.
        let err = WriteTool
            .execute(json!({"path": "existing.txt", "content": "clobber\n"}), &c)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");

        // 3. Creating a brand-new file with `write` succeeds directly AND updates cache!
        WriteTool
            .execute(json!({"path": "new.txt", "content": "v1\n"}), &c)
            .await
            .unwrap();
        // Immediate edit on newly created file succeeds without redundant re-read!
        EditTool
            .execute(
                json!({"path": "new.txt", "old_text": "v1", "new_text": "v2"}),
                &c,
            )
            .await
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(ws.path().join("new.txt")).unwrap(),
            "v2\n"
        );

        // 4. Reading `existing.txt` unlocks `edit`, and chained edits continue working.
        ReadTool
            .execute(json!({"path": "existing.txt"}), &c)
            .await
            .unwrap();
        EditTool
            .execute(
                json!({"path": "existing.txt", "old_text": "alpha", "new_text": "ALPHA"}),
                &c,
            )
            .await
            .unwrap();
        EditTool
            .execute(
                json!({"path": "existing.txt", "old_text": "beta", "new_text": "BETA"}),
                &c,
            )
            .await
            .unwrap();

        // 5. External modification on disk triggers staleness protection until re-read.
        std::fs::write(ws.path().join("existing.txt"), "externally changed\n").unwrap();
        let stale_edit = EditTool
            .execute(
                json!({"path": "existing.txt", "old_text": "externally", "new_text": "NO"}),
                &c,
            )
            .await
            .unwrap_err();
        assert!(
            stale_edit.to_string().contains("modified externally"),
            "{stale_edit}"
        );
        let stale_write = WriteTool
            .execute(json!({"path": "existing.txt", "content": "clobber\n"}), &c)
            .await
            .unwrap_err();
        assert!(
            stale_write.to_string().contains("modified externally"),
            "{stale_write}"
        );
    }

    #[tokio::test]
    async fn shell_spill_output_is_readable_and_greppable_but_never_writable() {
        let ws = tempfile::tempdir().unwrap();
        let spill_tmp = tempfile::tempdir().unwrap();
        let mut c = ctx(ws.path());
        c.spill_dir = Some(spill_tmp.path().to_path_buf());
        c.host = Arc::new(NullHost {
            spill_dir: Some(spill_tmp.path().to_path_buf()),
        });

        let shell_out = crate::tools::shell::ShellTool
            .execute(
                json!({"command": "for i in $(seq 1 3000); do echo \"spill-row-$i-payload-xxxxxxxxxxxx\"; done"}),
                &c,
            )
            .await
            .unwrap();
        assert!(!shell_out.output.is_error);
        let marker = "[full output: ";
        let pos = shell_out
            .output
            .content
            .find(marker)
            .expect("expected [full output: <path>] in spilled shell output");
        let after = &shell_out.output.content[pos + marker.len()..];
        let spill_path = after.split(']').next().unwrap().trim().to_string();

        // `read` with offset & limit reads the spilled log outside the workspace!
        let page = ReadTool
            .execute(json!({"path": spill_path, "offset": 1500, "limit": 5}), &c)
            .await
            .unwrap();
        assert!(
            page.output.content.contains("spill-row-1500-payload"),
            "{}",
            page.output.content
        );

        // `grep` searches the spilled log outside the workspace!
        let grep = GrepTool
            .execute(
                json!({"pattern": "spill-row-1502-payload", "path": spill_path}),
                &c,
            )
            .await
            .unwrap();
        assert!(
            grep.output
                .content
                .contains(":1502: spill-row-1502-payload"),
            "{}",
            grep.output.content
        );

        // `write` and `edit` MUST reject the spill path as outside the workspace!
        let write_err = WriteTool
            .execute(json!({"path": spill_path, "content": "tamper"}), &c)
            .await
            .unwrap_err();
        assert!(write_err.to_string().contains("outside the workspace"));
        let edit_err = EditTool
            .execute(
                json!({"path": spill_path, "old_text": "spill-row-1", "new_text": "tamper"}),
                &c,
            )
            .await
            .unwrap_err();
        assert!(edit_err.to_string().contains("outside the workspace"));
    }

    #[tokio::test]
    async fn read_returns_multimodal_base64_image_blocks_for_supported_formats() {
        let ws = tempfile::tempdir().unwrap();
        let c = ctx(ws.path());
        // Minimal valid 1x1 PNG header + IEND
        let png_bytes: &[u8] = &[
            0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, // signature
            0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D', b'R', // IHDR len + type
            0x00, 0x00, 0x00, 0x02, // width = 2
            0x00, 0x00, 0x00, 0x03, // height = 3
            0x08, 0x02, 0x00, 0x00, 0x00,
        ];
        std::fs::write(ws.path().join("shot.png"), png_bytes).unwrap();
        let out = ReadTool
            .execute(json!({"path": "shot.png"}), &c)
            .await
            .unwrap();
        assert!(!out.output.is_error);
        assert!(out.output.content.contains("image/png"));
        assert!(out.output.content.contains("2x3"));
        assert_eq!(out.output.images.len(), 1);
        assert_eq!(out.output.images[0].media_type, "image/png");
        assert!(!out.output.images[0].data.is_empty());
    }

    #[tokio::test]
    async fn read_truncated_json_appends_top_level_structure_summary() {
        let ws = tempfile::tempdir().unwrap();
        let c = ctx(ws.path());
        let items: Vec<Value> = (0..120)
            .map(|i| json!({"id": i, "title": format!("Item {i}"), "status": "active"}))
            .collect();
        let body = serde_json::to_string_pretty(&json!({"total": 120, "records": items})).unwrap();
        std::fs::write(ws.path().join("large.json"), body).unwrap();
        let out = ReadTool
            .execute(json!({"path": "large.json", "limit": 20}), &c)
            .await
            .unwrap();
        assert!(
            out.output.content.contains("[JSON structure: object {"),
            "{}",
            out.output.content
        );
        assert!(out.output.content.contains("records (array[120]"));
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
