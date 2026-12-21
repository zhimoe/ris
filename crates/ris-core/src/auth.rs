//! Provider credential storage (`auth.json`) separated from `config.toml`.
//!
//! Credentials are written atomically with owner-only permissions (`0600` on
//! Unix) under `~/.config/ris/auth.json` (or alongside an explicit `--config`
//! file so tests and custom config directories remain isolated).

use crate::config::{ConfigError, config_home_dir};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const AUTH_FILE_NAME: &str = "auth.json";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ProviderCredential {
    #[serde(rename = "type", default = "default_cred_type")]
    pub cred_type: String,
    pub api_key: String,
    /// Old entries without a binding are accepted for user-configured endpoints.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub updated_at: i64,
}

fn default_cred_type() -> String {
    "api_key".to_string()
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct AuthStore {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default)]
    pub providers: BTreeMap<String, ProviderCredential>,
}

fn default_version() -> u32 {
    1
}

/// Resolve the path to `auth.json`. When an explicit `--config` file path is
/// provided, `auth.json` lives in the same directory so isolated configs and
/// tests never read or mutate the user's global credentials.
pub fn auth_file_path(config_file: Option<&Path>) -> PathBuf {
    if let Some(cfg) = config_file
        && let Some(parent) = cfg.parent()
    {
        return parent.join(AUTH_FILE_NAME);
    }
    config_home_dir().join(AUTH_FILE_NAME)
}

/// Load `auth.json` if present; missing files return an empty store.
pub fn load_auth_store(path: &Path) -> Result<AuthStore, ConfigError> {
    if !path.is_file() {
        return Ok(AuthStore {
            version: 1,
            providers: BTreeMap::new(),
        });
    }
    let raw = std::fs::read_to_string(path)
        .map_err(|e| ConfigError::Io(format!("{}: {e}", path.display())))?;
    let mut store: AuthStore = serde_json::from_str(&raw)
        .map_err(|e| ConfigError::Parse(format!("{}: {e}", path.display())))?;
    if store.version == 0 {
        store.version = 1;
    }
    Ok(store)
}

/// Atomically write `auth.json` with restrictive (`0600`) permissions on Unix.
pub fn save_auth_store(path: &Path, store: &AuthStore) -> Result<(), ConfigError> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)
            .map_err(|e| ConfigError::Io(format!("{}: {e}", parent.display())))?;
    }
    let body = serde_json::to_vec_pretty(store)
        .map_err(|e| ConfigError::Io(format!("serialize auth store: {e}")))?;
    let file_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(AUTH_FILE_NAME);
    let tmp = path.with_file_name(format!(".{file_name}.tmp-{}", std::process::id()));

    write_secret_file(&tmp, &body)?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        ConfigError::Io(format!("{}: {e}", path.display()))
    })?;
    Ok(())
}

pub(crate) fn write_secret_file(path: &Path, bytes: &[u8]) -> Result<(), ConfigError> {
    use std::io::Write;
    let mut options = std::fs::OpenOptions::new();
    options.create_new(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|e| ConfigError::Io(format!("{}: {e}", path.display())))?;
    file.write_all(bytes)
        .and_then(|_| file.sync_all())
        .map_err(|e| {
            let _ = std::fs::remove_file(path);
            ConfigError::Io(format!("{}: {e}", path.display()))
        })
}

/// Serialize edits sharing an auth store (also for different --config files).
pub(crate) fn edit_lock(path: &Path) -> Result<std::fs::File, ConfigError> {
    let lock = path.with_file_name(".ris-auth.lock");
    let acquire = || -> std::io::Result<std::fs::File> {
        if let Some(parent) = lock.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock)?;
        file.lock()?;
        Ok(file)
    };
    acquire().map_err(|e| ConfigError::Io(format!("{}: {e}", lock.display())))
}

/// Save or update an API key for `provider` in `auth.json`.
pub fn set_api_key(path: &Path, provider: &str, api_key: &str) -> Result<(), ConfigError> {
    let _lock = edit_lock(path)?;
    let mut store = load_auth_store(path)?;
    store.providers.insert(
        provider.to_string(),
        ProviderCredential {
            cred_type: "api_key".to_string(),
            api_key: api_key.to_string(),
            endpoint: None,
            updated_at: ris_protocol::now_ms(),
        },
    );
    save_auth_store(path, &store)
}

/// Remove stored credentials for `provider`. Returns `true` if an entry existed.
pub fn remove_credential(path: &Path, provider: &str) -> Result<bool, ConfigError> {
    let _lock = edit_lock(path)?;
    let mut store = load_auth_store(path)?;
    let removed = store.providers.remove(provider).is_some();
    if removed {
        save_auth_store(path, &store)?;
    }
    Ok(removed)
}

/// Mask a secret for safe terminal display (never prints the full key).
pub fn mask_secret(secret: &str) -> String {
    let chars: Vec<char> = secret.chars().collect();
    if chars.len() <= 8 {
        return "****".to_string();
    }
    let prefix: String = chars[..4].iter().collect();
    let suffix: String = chars[chars.len() - 4..].iter().collect();
    format!("{prefix}…{suffix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_credentials_and_masks_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("auth.json");
        assert!(load_auth_store(&path).unwrap().providers.is_empty());

        set_api_key(&path, "deepseek", "sk-1234567890abcdef").unwrap();
        let loaded = load_auth_store(&path).unwrap();
        assert_eq!(loaded.providers["deepseek"].api_key, "sk-1234567890abcdef");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        assert!(remove_credential(&path, "deepseek").unwrap());
        assert!(!remove_credential(&path, "deepseek").unwrap());
        assert!(load_auth_store(&path).unwrap().providers.is_empty());

        assert_eq!(mask_secret("sk-1234567890abcdef"), "sk-1…cdef");
        assert_eq!(mask_secret("short"), "****");
    }
}
