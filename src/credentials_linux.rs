//! Per-user credential storage for Wayland builds.
//!
//! There is no Windows Credential Manager here. Secrets live in a JSON map
//! under the XDG config directory with `0600` permissions, which keeps them
//! out of world-readable files until a Secret Service backend is added.
//!
//! shortcut: plain-text `0600` file, upgrade to the Secret Service (zbus/ashpd)
//! when provider credentials need desktop keyring integration.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

pub const TARGET_PREFIX: &str = "nova-player/";
pub const MAX_SECRET_BYTES: usize = 2560;
const MAX_KEY_BYTES: usize = 512;

/// Credentials scoped to `nova-player/<key>` for the current desktop user.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CredentialStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    InvalidKey,
    SecretTooLarge {
        bytes: usize,
        limit: usize,
    },
    InvalidStoredSecret,
    NotFound,
    AccessDenied {
        code: u32,
    },
    Unavailable {
        code: u32,
    },
    Store {
        operation: &'static str,
        message: String,
    },
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str(
                "credential key must be non-empty, contain no NUL, and be at most 512 bytes",
            ),
            Self::SecretTooLarge { bytes, limit } => {
                write!(
                    f,
                    "credential secret is {bytes} bytes; the limit is {limit} bytes"
                )
            }
            Self::InvalidStoredSecret => f.write_str("stored credential is not valid UTF-8"),
            Self::NotFound => f.write_str("credential was not found"),
            Self::AccessDenied { code } => {
                write!(f, "credential file access was denied (error {code})")
            }
            Self::Unavailable { code } => {
                write!(f, "credential store is unavailable (error {code})")
            }
            Self::Store { operation, message } => {
                write!(f, "credential {operation} failed: {message}")
            }
        }
    }
}

impl std::error::Error for CredentialError {}

impl CredentialStore {
    pub fn set(&self, key: &str, secret: &str) -> Result<(), CredentialError> {
        validate_key(key)?;
        if secret.len() > MAX_SECRET_BYTES {
            return Err(CredentialError::SecretTooLarge {
                bytes: secret.len(),
                limit: MAX_SECRET_BYTES,
            });
        }
        let mut map = read_map()?;
        map.insert(format!("{TARGET_PREFIX}{key}"), secret.to_owned());
        write_map(&map)
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        validate_key(key)?;
        Ok(read_map()?.remove(&format!("{TARGET_PREFIX}{key}")))
    }

    pub fn delete(&self, key: &str) -> Result<(), CredentialError> {
        validate_key(key)?;
        let mut map = read_map()?;
        if map.remove(&format!("{TARGET_PREFIX}{key}")).is_none() {
            return Err(CredentialError::NotFound);
        }
        write_map(&map)
    }
}

fn validate_key(key: &str) -> Result<(), CredentialError> {
    if key.is_empty() || key.contains('\0') || key.len() > MAX_KEY_BYTES {
        return Err(CredentialError::InvalidKey);
    }
    Ok(())
}

fn store_path() -> PathBuf {
    crate::app_dirs::app_config_dir().join("credentials.json")
}

fn read_map() -> Result<BTreeMap<String, String>, CredentialError> {
    let path = store_path();
    match fs::read(&path) {
        Ok(bytes) => {
            serde_json::from_slice(&bytes).map_err(|_| CredentialError::InvalidStoredSecret)
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(BTreeMap::new()),
        Err(error) => Err(io_error("read", error)),
    }
}

fn write_map(map: &BTreeMap<String, String>) -> Result<(), CredentialError> {
    let path = store_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|error| io_error("create directory", error))?;
    }
    let bytes = serde_json::to_vec(map).map_err(|error| CredentialError::Store {
        operation: "encode",
        message: error.to_string(),
    })?;
    let temp = path.with_extension("json.tmp");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(0o600)
        .open(&temp)
        .map_err(|error| io_error("open", error))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| io_error("write", error))?;
    fs::rename(&temp, &path).map_err(|error| io_error("replace", error))
}

fn io_error(operation: &'static str, error: std::io::Error) -> CredentialError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => CredentialError::AccessDenied {
            code: error.raw_os_error().unwrap_or(13) as u32,
        },
        _ => CredentialError::Store {
            operation,
            message: error.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn invalid_keys_are_rejected() {
        let store = CredentialStore;
        assert_eq!(store.set("", "x"), Err(CredentialError::InvalidKey));
        assert_eq!(store.get("bad\0key"), Err(CredentialError::InvalidKey));
        assert_eq!(
            store.delete("x".repeat(MAX_KEY_BYTES + 1).as_str()),
            Err(CredentialError::InvalidKey)
        );
    }

    #[test]
    fn secrets_are_bounded() {
        let store = CredentialStore;
        assert_eq!(
            store.set("novel", &"x".repeat(MAX_SECRET_BYTES + 1)),
            Err(CredentialError::SecretTooLarge {
                bytes: MAX_SECRET_BYTES + 1,
                limit: MAX_SECRET_BYTES
            })
        );
    }
}
