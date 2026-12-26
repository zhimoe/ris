//! Bounded snapshots for synchronous shell commands. Never infer a creation
//! from a missing snapshot entry unless the pre-command scan was complete.
use crate::safe_fs::{FileOps, SafeWorkspace};
use crate::tools::{FileMutationData, ToolOutcome};
use std::{collections::BTreeMap, path::PathBuf};
type Files = BTreeMap<String, Vec<u8>>;
pub(crate) struct Checkpoint {
    root: PathBuf,
    data: PathBuf,
    files: Result<Files, String>,
}
impl Checkpoint {
    pub(crate) async fn start(root: PathBuf, data: PathBuf) -> Self {
        let files = scan(root.clone(), data.clone()).await;
        Self { root, data, files }
    }
    pub(crate) async fn finish(self, out: &mut ToolOutcome) {
        match self.changes().await {
            Ok(changes) => out.mutations.extend(changes),
            Err(e) => out
                .output
                .content
                .push_str(&format!("\n[Rewind unavailable for this command: {e}]")),
        }
    }
    async fn changes(self) -> Result<Vec<FileMutationData>, String> {
        let mut before = self.files?;
        let after = scan(self.root.clone(), self.data).await?;
        let mut changes = Vec::new();
        for (path, bytes) in after {
            let old = before.remove(&path);
            if old.as_ref() == Some(&bytes) {
                continue;
            }
            changes.push(change(path, old, Some(bytes)));
        }
        for (path, bytes) in before {
            if self
                .root
                .join(&path)
                .symlink_metadata()
                .is_err_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                changes.push(change(path, Some(bytes), None));
            } else {
                return Err("snapshot coverage changed".into());
            }
        }
        Ok(changes)
    }
}
fn change(path: String, before: Option<Vec<u8>>, after: Option<Vec<u8>>) -> FileMutationData {
    let lines = |b: &Option<Vec<u8>>| {
        b.as_ref()
            .map_or(0, |v| v.split_inclusive(|c| *c == b'\n').count() as u32)
    };
    let (added, removed) = match (before.as_deref(), after.as_deref()) {
        (Some(old), Some(new)) if old.len() + new.len() <= 128 * 1024 => {
            let (_, added, removed) = crate::tools::fs::diff_texts(
                &path,
                &String::from_utf8_lossy(old),
                &String::from_utf8_lossy(new),
            );
            (added, removed)
        }
        _ => (lines(&after), lines(&before)),
    };
    FileMutationData {
        added,
        removed,
        path,
        before,
        after,
    }
}
async fn scan(root: PathBuf, data: PathBuf) -> Result<Files, String> {
    tokio::task::spawn_blocking(move || {
        let fs = SafeWorkspace::new(&root)?;
        let data = data.canonicalize().unwrap_or(data);
        let mut files = Files::new();
        let mut budget = 32 * 1024 * 1024usize;
        let walk = ignore::WalkBuilder::new(&root)
            .standard_filters(false)
            .filter_entry(move |e| {
                e.depth() == 0
                    || (!e.path().starts_with(&data)
                        && !matches!(
                            e.file_name()
                                .to_string_lossy()
                                .to_ascii_lowercase()
                                .as_str(),
                            ".git"
                                | ".ris"
                                | ".ris-data"
                                | "node_modules"
                                | "target"
                                | ".venv"
                                | "dist"
                                | "build"
                                | ".cache"
                                | ".ssh"
                                | ".aws"
                                | ".gnupg"
                                | ".netrc"
                                | "auth.json"
                        )
                        && !e
                            .file_name()
                            .to_string_lossy()
                            .to_ascii_lowercase()
                            .starts_with(".env"))
            })
            .build();
        for ent in walk {
            let ent = ent.map_err(|e| e.to_string())?;
            if !ent.file_type().is_some_and(|t| t.is_file()) {
                continue;
            }
            let Some(path) = ent.path().strip_prefix(&root).ok().and_then(|p| p.to_str()) else {
                continue;
            };
            let path = path.replace(std::path::MAIN_SEPARATOR, "/");
            let size = ent.metadata().map_err(|e| e.to_string())?.len();
            if size > 4 * 1024 * 1024 || size > budget as u64 || files.len() >= 10000 {
                return Err("workspace snapshot limit exceeded".into());
            }
            let bytes = fs.read(&path)?.ok_or("workspace changed during scan")?;
            budget = budget
                .checked_sub(bytes.len())
                .ok_or("snapshot budget exceeded")?;
            files.insert(path, bytes);
        }
        Ok(files)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn excludes_metadata_and_credentials() {
        let root = tempfile::tempdir().unwrap();
        let fs = SafeWorkspace::new(root.path()).unwrap();
        for name in [".GiT/config", ".ENV.local", "visible.txt"] {
            fs.write(name, b"sample").unwrap();
        }
        let files = scan(root.path().into(), root.path().join("state"))
            .await
            .unwrap();
        assert_eq!(files.keys().collect::<Vec<_>>(), ["visible.txt"]);
    }
}
