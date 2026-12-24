//! Workspace `@file` / `@"path with spaces"` mention parsing, expansion, and
//! candidate listing for CLI and TUI autocomplete.

use crate::tools::fs::resolve_workspace_path;
use std::path::Path;

const MAX_MENTION_FILE_BYTES: usize = 32 * 1024;
const MAX_MENTION_TOTAL_BYTES: usize = 96 * 1024;
const MAX_MENTION_DIR_ENTRIES: usize = 60;

/// Extract unique `@path` and `@"path with spaces"` references from user text.
/// Ignores email addresses (`foo@bar.com`) by requiring `@` to be preceded by
/// start-of-string, whitespace, or an opening delimiter (`(`, `[`, `{`, `,`).
pub fn parse_mentions(input: &str) -> Vec<String> {
    let chars: Vec<char> = input.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '@' {
            let boundary_ok = i == 0
                || chars[i - 1].is_whitespace()
                || matches!(chars[i - 1], '(' | '[' | '{' | ',' | '"' | '\'');
            if boundary_ok && i + 1 < chars.len() {
                let mut candidate = String::new();
                if chars[i + 1] == '"' {
                    i += 2;
                    while i < chars.len() && chars[i] != '"' {
                        candidate.push(chars[i]);
                        i += 1;
                    }
                } else {
                    i += 1;
                    while i < chars.len()
                        && !chars[i].is_whitespace()
                        && !matches!(chars[i], ')' | ']' | '}' | ',' | ';' | '>' | '<')
                    {
                        candidate.push(chars[i]);
                        i += 1;
                    }
                    // Strip sentence-ending punctuation without breaking `.rs` or `./foo`.
                    while candidate.ends_with(['.', ':', '!', '?']) && candidate.len() > 1 {
                        candidate.pop();
                    }
                }
                let trimmed = candidate.trim();
                if !trimmed.is_empty() && !out.iter().any(|x| x == trimmed) {
                    out.push(trimmed.to_string());
                }
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Resolve valid workspace `@file` mentions in `input` and render a bounded
/// `<mentioned_files>` block for model context. Unknown tokens (e.g. `@handle`,
/// Rust attributes) are silently skipped.
pub fn expand_mentions(workspace: &Path, input: &str) -> Option<(String, Vec<String>)> {
    let mentions = parse_mentions(input);
    if mentions.is_empty() {
        return None;
    }
    let mut blocks = Vec::new();
    let mut resolved_paths = Vec::new();
    let mut total_bytes = 0usize;

    for raw in mentions {
        if total_bytes >= MAX_MENTION_TOTAL_BYTES {
            break;
        }
        let Ok((full, rel)) = resolve_workspace_path(workspace, &raw) else {
            continue;
        };
        if !full.exists() {
            continue;
        }
        if crate::shell_classify::is_git_metadata_path(&rel) {
            continue;
        }
        if full.is_dir() {
            let Ok(rd) = std::fs::read_dir(&full) else {
                continue;
            };
            let mut entries: Vec<String> = rd
                .filter_map(|e| e.ok())
                .map(|e| {
                    let mut name = e.file_name().to_string_lossy().to_string();
                    if e.file_type().is_ok_and(|t| t.is_dir()) {
                        name.push('/');
                    }
                    name
                })
                .filter(|n| n != ".git")
                .collect();
            entries.sort();
            let extra = entries.len().saturating_sub(MAX_MENTION_DIR_ENTRIES);
            entries.truncate(MAX_MENTION_DIR_ENTRIES);
            let mut body = entries.join("\n");
            if extra > 0 {
                body.push_str(&format!("\n... (+{extra} more entries)"));
            }
            let block = format!("<mentioned_dir path=\"{rel}\">\n{body}\n</mentioned_dir>");
            total_bytes += block.len();
            blocks.push(block);
            resolved_paths.push(rel);
        } else if full.is_file() {
            let Ok(bytes) = std::fs::read(&full) else {
                continue;
            };
            if bytes.iter().take(4096).any(|&b| b == 0) {
                // Skip binary files.
                continue;
            }
            let remaining = MAX_MENTION_TOTAL_BYTES.saturating_sub(total_bytes);
            let budget = MAX_MENTION_FILE_BYTES.min(remaining);
            if budget < 64 {
                break;
            }
            let text = String::from_utf8_lossy(&bytes);
            let (clipped, omitted) = crate::tools::head_tail_bytes(text.trim_end(), budget);
            let note = if omitted > 0 {
                format!(" truncated=\"true\" omitted_bytes=\"{omitted}\"")
            } else {
                String::new()
            };
            let block =
                format!("<mentioned_file path=\"{rel}\"{note}>\n{clipped}\n</mentioned_file>");
            total_bytes += block.len();
            blocks.push(block);
            resolved_paths.push(rel);
        }
    }

    if blocks.is_empty() {
        None
    } else {
        Some((
            format!(
                "<mentioned_files>\n{}\n</mentioned_files>",
                blocks.join("\n\n")
            ),
            resolved_paths,
        ))
    }
}

const SKIP_DIRS: &[&str] = &[
    ".git",
    "target",
    "node_modules",
    ".venv",
    "venv",
    "__pycache__",
    "dist",
    "build",
    ".next",
    ".cache",
];

/// List workspace files matching `query` (case-insensitive substring/subsequence)
/// for TUI `@file` autocomplete.
pub fn list_mention_candidates(workspace: &Path, query: &str, limit: usize) -> Vec<String> {
    let mut files = Vec::new();
    walk_workspace(workspace, workspace, 0, &mut files);
    let q = query.trim().to_ascii_lowercase();
    let mut scored: Vec<(u8, String)> = files
        .into_iter()
        .filter_map(|rel| {
            if q.is_empty() {
                return Some((0, rel));
            }
            let lower = rel.to_ascii_lowercase();
            let base = lower.rsplit('/').next().unwrap_or(&lower);
            if base.starts_with(&q) {
                Some((0, rel))
            } else if lower.starts_with(&q) {
                Some((1, rel))
            } else if base.contains(&q) {
                Some((2, rel))
            } else if lower.contains(&q) {
                Some((3, rel))
            } else {
                None
            }
        })
        .collect();
    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    scored.into_iter().take(limit).map(|(_, p)| p).collect()
}

fn walk_workspace(root: &Path, dir: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 6 || out.len() >= 2_000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    let mut entries: Vec<_> = rd.filter_map(|e| e.ok()).collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        if out.len() >= 2_000 {
            return;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        let path = entry.path();
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() {
            continue;
        }
        if ft.is_dir() {
            if SKIP_DIRS.contains(&name_str.as_ref()) {
                continue;
            }
            walk_workspace(root, &path, depth + 1, out);
        } else if ft.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().replace('\\', "/"));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_quoted_mentions_ignoring_emails() {
        let m = parse_mentions(
            "Compare @src/main.rs and @\"docs/my guide.md\", ignore foo@bar.com and @README.md.",
        );
        assert_eq!(m, vec!["src/main.rs", "docs/my guide.md", "README.md"]);
    }

    #[test]
    fn expands_workspace_files_and_skips_missing_or_git() {
        let ws = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(ws.path().join("src")).unwrap();
        std::fs::create_dir_all(ws.path().join(".git")).unwrap();
        std::fs::write(ws.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
        std::fs::write(ws.path().join(".git/config"), "[core]\n").unwrap();

        let (block, paths) =
            expand_mentions(ws.path(), "Check @src/lib.rs @.git/config @missing.rs").unwrap();
        assert_eq!(paths, vec!["src/lib.rs"]);
        assert!(block.contains("pub fn ok()"));
        assert!(!block.contains("[core]"));

        let cands = list_mention_candidates(ws.path(), "lib", 10);
        assert_eq!(cands, vec!["src/lib.rs"]);
    }
}
