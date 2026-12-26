use std::path::{Path, PathBuf};

const CANDIDATES: [&str; 4] = ["AGENTS.override.md", "AGENTS.md", "RIS.md", "CLAUDE.md"];
const MAX_SINGLE_FILE: usize = 64 * 1024;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InstructionFile {
    pub path: PathBuf,
    pub content: String,
}

/// Discover instruction files from the workspace root down to `cwd` (one file
/// per directory, nearest last). Files outside the workspace are ignored.
pub fn discover_instructions(workspace: &Path, cwd: &Path) -> Vec<InstructionFile> {
    let ws = workspace
        .canonicalize()
        .unwrap_or_else(|_| workspace.to_path_buf());
    let cwd_c = cwd.canonicalize().unwrap_or_else(|_| cwd.to_path_buf());
    let Ok(safe) = crate::safe_fs::SafeWorkspace::new(&ws) else {
        return Vec::new();
    };
    use crate::safe_fs::FileOps;
    let rel = match cwd_c.strip_prefix(&ws) {
        Ok(r) => r.to_path_buf(),
        Err(_) => return Vec::new(),
    };

    let mut dirs: Vec<PathBuf> = vec![ws.clone()];
    let mut current = ws.clone();
    for comp in rel.components() {
        current.push(comp);
        dirs.push(current.clone());
    }

    let mut out = Vec::new();
    for dir in dirs {
        for name in CANDIDATES {
            let p = dir.join(name);
            if let Ok(meta) = std::fs::metadata(&p) {
                if !meta.is_file() {
                    continue;
                }
                if let Ok(rel) = p.strip_prefix(&ws)
                    && let Some(rel) = rel.to_str()
                    && let Ok(Some(bytes)) = safe.read(&rel.replace(std::path::MAIN_SEPARATOR, "/"))
                    && let Ok(text) = String::from_utf8(bytes)
                {
                    let trimmed = if text.len() > MAX_SINGLE_FILE {
                        let mut end = MAX_SINGLE_FILE;
                        while !text.is_char_boundary(end) && end > 0 {
                            end -= 1;
                        }
                        format!("{}\n\n[... truncated ...]", &text[..end])
                    } else {
                        text
                    };
                    if !trimmed.trim().is_empty() {
                        out.push(InstructionFile {
                            path: p,
                            content: trimmed.trim().to_string(),
                        });
                    }
                }
                break;
            }
        }
    }
    out
}

/// Assemble instruction files into prompt text within an approximate byte budget.
pub fn assemble_instructions(files: &[InstructionFile], max_bytes: usize) -> String {
    if files.is_empty() {
        return String::new();
    }
    let mut out = String::new();
    let mut truncated = false;
    for (i, f) in files.iter().enumerate() {
        let header = format!("## Instructions from `{}`\n", display_path(&f.path));
        let block_len = header.len() + f.content.len() + 2;
        if out.len() + block_len > max_bytes && i > 0 {
            truncated = true;
            break;
        }
        out.push_str(&header);
        if out.len() + f.content.len() + 2 > max_bytes {
            let remaining = max_bytes.saturating_sub(out.len() + 2);
            let mut end = remaining.min(f.content.len());
            while end > 0 && !f.content.is_char_boundary(end) {
                end -= 1;
            }
            out.push_str(&f.content[..end]);
            out.push_str("\n\n");
            truncated = true;
            break;
        }
        out.push_str(&f.content);
        out.push_str("\n\n");
    }
    if truncated {
        out.push_str("[additional instructions truncated to fit the context budget]\n");
    }
    out.trim_end().to_string()
}

fn display_path(p: &Path) -> String {
    p.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn discovers_hierarchy_root_to_cwd_with_override_precedence() {
        let ws = tempfile::tempdir().unwrap();
        fs::create_dir_all(ws.path().join("a/b")).unwrap();
        fs::write(ws.path().join("AGENTS.md"), "root instructions").unwrap();
        fs::write(ws.path().join("a/RIS.md"), "a instructions").unwrap();
        fs::write(ws.path().join("a/CLAUDE.md"), "ignored in a").unwrap();
        fs::write(ws.path().join("a/b/CLAUDE.md"), "b instructions").unwrap();
        let files = discover_instructions(ws.path(), &ws.path().join("a/b"));
        let contents: Vec<&str> = files.iter().map(|f| f.content.as_str()).collect();
        assert_eq!(
            contents,
            vec!["root instructions", "a instructions", "b instructions"]
        );
        let prompt = assemble_instructions(&files, 10_000);
        assert!(prompt.contains("AGENTS.md"));
        assert!(prompt.contains("a/RIS.md"));
        assert!(prompt.find("root instructions").unwrap() < prompt.find("b instructions").unwrap());
    }

    #[test]
    fn assemble_respects_budget_without_splitting_utf8() {
        let files = vec![
            InstructionFile {
                path: PathBuf::from("a/AGENTS.md"),
                content: "中文内容".repeat(30),
            },
            InstructionFile {
                path: PathBuf::from("a/b/AGENTS.md"),
                content: "second".into(),
            },
        ];
        let prompt = assemble_instructions(&files, 120);
        assert!(prompt.len() <= 220);
        assert!(prompt.contains("truncated"));
        assert!(std::str::from_utf8(prompt.as_bytes()).is_ok());
    }
}
