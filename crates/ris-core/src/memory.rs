//! Cross-session personal memory store (`~/.config/ris/memories.json`).
//!
//! Enforces strict secret/credential rejection, 0600 file permissions on Unix,
//! per-entry size bounds (500 chars), and bounded prompt injection (30 entries /
//! 4 KiB) placed in the dynamic tail of the system prompt so static KV caches
//! remain stable.

use crate::redact::redact_secrets;
use crate::tools::{PermissionDescriptor, Tool, ToolContext, ToolError, ToolOutcome, parse_args};
use async_trait::async_trait;
use ris_wire::{ToolEffect, ToolKind, ToolPresentation, now_ms};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::{Path, PathBuf};

pub const MAX_MEMORY_ENTRY_CHARS: usize = 500;
pub const MAX_MEMORY_ENTRIES: usize = 100;
pub const MAX_INJECTED_ENTRIES: usize = 30;
pub const MAX_INJECTED_BYTES: usize = 4 * 1024;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: String,
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tags: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct MemoryFile {
    #[serde(default)]
    entries: Vec<MemoryEntry>,
}

/// Default location for user-scoped cross-session memories.
pub fn default_memory_path() -> PathBuf {
    crate::config::config_home_dir().join("memories.json")
}

/// Detect whether text appears to contain a secret, API key, password, token,
/// or OTP/verification code that must never be persisted to personal memory.
pub fn contains_secret_like_text(text: &str) -> bool {
    if redact_secrets(text) != text {
        return true;
    }
    let lower = text.to_ascii_lowercase();
    for marker in [
        "-----begin ",
        "private key",
        "aws_secret_access_key",
        "otp:",
        "verification code",
        "验证码",
        "secret_key",
        "client_secret",
    ] {
        if lower.contains(marker) {
            return true;
        }
    }
    false
}

#[derive(Clone, Debug)]
pub struct MemoryStore {
    path: PathBuf,
}

impl MemoryStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    pub fn default_store() -> Self {
        Self::new(default_memory_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn list(&self) -> Result<Vec<MemoryEntry>, String> {
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let raw = std::fs::read_to_string(&self.path)
            .map_err(|e| format!("cannot read memories `{}`: {e}", self.path.display()))?;
        if raw.trim().is_empty() {
            return Ok(Vec::new());
        }
        let file: MemoryFile = serde_json::from_str(&raw)
            .map_err(|e| format!("invalid memories file `{}`: {e}", self.path.display()))?;
        Ok(file.entries)
    }

    fn save_all(&self, entries: &[MemoryEntry]) -> Result<(), String> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("cannot create memory dir `{}`: {e}", parent.display()))?;
        }
        let body = serde_json::to_string_pretty(&MemoryFile {
            entries: entries.to_vec(),
        })
        .map_err(|e| format!("cannot serialize memories: {e}"))?;
        let tmp = self
            .path
            .with_extension(format!("json.tmp-{}", uuid::Uuid::new_v4().simple()));
        std::fs::write(&tmp, body.as_bytes())
            .map_err(|e| format!("cannot write memories temp file: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        #[cfg(windows)]
        {
            if self.path.exists() {
                let _ = std::fs::remove_file(&self.path);
            }
        }
        std::fs::rename(&tmp, &self.path).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            format!("cannot commit memories file: {e}")
        })?;
        Ok(())
    }

    pub fn add(&self, content: &str, tags: Vec<String>) -> Result<MemoryEntry, String> {
        let trimmed = content.trim();
        if trimmed.is_empty() {
            return Err("memory content cannot be empty".into());
        }
        if trimmed.chars().count() > MAX_MEMORY_ENTRY_CHARS {
            return Err(format!(
                "memory entry exceeds {MAX_MEMORY_ENTRY_CHARS} characters"
            ));
        }
        if contains_secret_like_text(trimmed) {
            return Err(
                "refusing to save memory: text appears to contain a secret, credential, or verification code"
                    .into(),
            );
        }
        let mut entries = self.list()?;
        let now = now_ms();
        let clean_tags: Vec<String> = tags
            .into_iter()
            .map(|t| t.trim().to_ascii_lowercase())
            .filter(|t| !t.is_empty())
            .collect();
        // Deduplicate identical content by updating timestamps/tags in place.
        if let Some(existing) = entries
            .iter_mut()
            .find(|e| e.content.eq_ignore_ascii_case(trimmed))
        {
            existing.updated_at = now;
            if !clean_tags.is_empty() {
                existing.tags = clean_tags;
            }
            let updated = existing.clone();
            self.save_all(&entries)?;
            return Ok(updated);
        }
        let entry = MemoryEntry {
            id: format!("mem_{}", &uuid::Uuid::new_v4().simple().to_string()[..8]),
            content: trimmed.to_string(),
            tags: clean_tags,
            created_at: now,
            updated_at: now,
        };
        entries.push(entry.clone());
        if entries.len() > MAX_MEMORY_ENTRIES {
            let drop_n = entries.len() - MAX_MEMORY_ENTRIES;
            entries.drain(0..drop_n);
        }
        self.save_all(&entries)?;
        Ok(entry)
    }

    pub fn delete(&self, id_or_prefix: &str) -> Result<MemoryEntry, String> {
        let needle = id_or_prefix.trim();
        if needle.is_empty() {
            return Err("provide a memory id to delete".into());
        }
        let mut entries = self.list()?;
        let Some(pos) = entries
            .iter()
            .position(|e| e.id == needle || e.id.starts_with(needle))
        else {
            return Err(format!("memory `{needle}` not found"));
        };
        let removed = entries.remove(pos);
        self.save_all(&entries)?;
        Ok(removed)
    }

    pub fn clear(&self) -> Result<usize, String> {
        let entries = self.list()?;
        let count = entries.len();
        if count > 0 {
            self.save_all(&[])?;
        }
        Ok(count)
    }

    /// Format bounded `<personal_memory>` section for dynamic system prompt injection.
    pub fn prompt_section(&self) -> Option<String> {
        let entries = self.list().ok()?;
        if entries.is_empty() {
            return None;
        }
        let mut out = String::from("<personal_memory>\n");
        let mut used = out.len();
        let mut count = 0usize;
        // Most recently updated entries first.
        let mut ordered = entries;
        ordered.sort_by_key(|e| std::cmp::Reverse(e.updated_at));
        for e in ordered.into_iter().take(MAX_INJECTED_ENTRIES) {
            if contains_secret_like_text(&e.content) {
                continue;
            }
            let tags = if e.tags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", e.tags.join(", "))
            };
            let line = format!("- ({}){} {}\n", e.id, tags, e.content);
            if used + line.len() + 20 > MAX_INJECTED_BYTES {
                break;
            }
            out.push_str(&line);
            used += line.len();
            count += 1;
        }
        if count == 0 {
            return None;
        }
        out.push_str("</personal_memory>");
        Some(out)
    }
}

/// Built-in `memory` tool exposing list / save / delete over the user's cross-session
/// personal memory store.
pub struct MemoryTool {
    store: MemoryStore,
}

impl MemoryTool {
    pub fn new(store: MemoryStore) -> Self {
        Self { store }
    }

    pub fn default_tool() -> Self {
        Self::new(MemoryStore::default_store())
    }
}

#[derive(Deserialize)]
struct MemoryArgs {
    action: String,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    id: Option<String>,
}

#[async_trait]
impl Tool for MemoryTool {
    fn spec(&self) -> crate::provider::ToolSpec {
        crate::provider::ToolSpec {
            name: "memory".into(),
            description: "Manage cross-session user preferences and durable notes (`action`: `list`, `save`, or `delete`). Never store secrets, API keys, passwords, or transient task scratchpad data.".into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "save", "delete"],
                        "description": "Operation to perform."
                    },
                    "content": {
                        "type": "string",
                        "description": "Concise note to remember (for action=save, max 500 chars)."
                    },
                    "tags": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Optional short tags (for action=save)."
                    },
                    "id": {
                        "type": "string",
                        "description": "Memory ID (for action=delete)."
                    }
                },
                "required": ["action"]
            }),
        }
    }

    fn permission(&self, args: &Value) -> PermissionDescriptor {
        let action = args
            .get("action")
            .and_then(|v| v.as_str())
            .unwrap_or("list");
        let effect = if action.eq_ignore_ascii_case("list") {
            ToolEffect::ReadOnly
        } else {
            ToolEffect::WorkspaceWrite
        };
        PermissionDescriptor {
            effect,
            summary: format!("memory {action}"),
            target: Some(format!("memory:{action}")),
            preview: None,
        }
    }

    fn concurrency_safe(&self, args: &Value) -> bool {
        args.get("action")
            .and_then(|v| v.as_str())
            .is_some_and(|a| a.eq_ignore_ascii_case("list"))
    }

    async fn execute(&self, args: Value, _ctx: &ToolContext) -> Result<ToolOutcome, ToolError> {
        let args: MemoryArgs = parse_args(&args)?;
        match args.action.to_ascii_lowercase().as_str() {
            "list" => {
                let entries = self.store.list().map_err(ToolError::Failed)?;
                let pres = ToolPresentation::new(ToolKind::Other, "Memory list")
                    .with_summary(format!("{} entries", entries.len()));
                if entries.is_empty() {
                    return Ok(ToolOutcome::ok("No saved personal memories.", pres));
                }
                let lines: Vec<String> = entries
                    .iter()
                    .map(|e| {
                        let tags = if e.tags.is_empty() {
                            String::new()
                        } else {
                            format!(" [{}]", e.tags.join(", "))
                        };
                        format!("- {}{} {}", e.id, tags, e.content)
                    })
                    .collect();
                Ok(ToolOutcome::ok(lines.join("\n"), pres))
            }
            "save" => {
                let content = args.content.as_deref().ok_or_else(|| {
                    ToolError::InvalidArgs("`content` is required for save".into())
                })?;
                let entry = self
                    .store
                    .add(content, args.tags)
                    .map_err(ToolError::Failed)?;
                let pres = ToolPresentation::new(ToolKind::Other, "Saved memory")
                    .with_summary(ris_wire::preview_text(&entry.content, 60));
                Ok(ToolOutcome::ok(
                    format!("Saved memory `{}`: {}", entry.id, entry.content),
                    pres,
                ))
            }
            "delete" => {
                let id = args
                    .id
                    .as_deref()
                    .ok_or_else(|| ToolError::InvalidArgs("`id` is required for delete".into()))?;
                let removed = self.store.delete(id).map_err(ToolError::Failed)?;
                let pres = ToolPresentation::new(ToolKind::Other, "Deleted memory")
                    .with_summary(removed.id.clone());
                Ok(ToolOutcome::ok(
                    format!("Deleted memory `{}`.", removed.id),
                    pres,
                ))
            }
            other => Err(ToolError::InvalidArgs(format!(
                "unknown memory action `{other}`; expected list, save, or delete"
            ))),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_store_roundtrip_and_secret_rejection() {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::new(dir.path().join("memories.json"));
        let saved = store
            .add("Prefer concise Rust unit tests.", vec!["style".into()])
            .unwrap();
        assert_eq!(store.list().unwrap().len(), 1);
        let section = store.prompt_section().unwrap();
        assert!(section.contains("<personal_memory>"));
        assert!(section.contains("Prefer concise Rust unit tests."));

        // Rejects API keys and passwords.
        assert!(store.add("api_key = sk-supersecret123456", vec![]).is_err());
        assert!(
            store
                .add("My OTP verification code is 123456", vec![])
                .is_err()
        );

        let deleted = store.delete(&saved.id).unwrap();
        assert_eq!(deleted.id, saved.id);
        assert!(store.list().unwrap().is_empty());
    }
}
