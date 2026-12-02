//! Per-user credential storage for Wayland builds.
//!
//! Secrets go to the desktop Secret Service over D-Bus (`keyring`), the same
//! service GNOME Keyring and KWallet expose. Sessions without a Secret Service
//! fall back to a JSON map under the XDG config directory with `0600`
//! permissions, so provider keys still work on a bare compositor.
//!
//! The fallback file is read-only history: `get` migrates a value into the
//! keyring when it can, and `set`/`delete` keep both sides in sync.

use std::collections::BTreeMap;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use keyring::Entry;

pub const TARGET_PREFIX: &str = "nova-player/";
pub const MAX_SECRET_BYTES: usize = 2560;
const MAX_KEY_BYTES: usize = 512;
const KEYRING_SERVICE: &str = "nova-player";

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
        match entry(key)?.set_password(secret) {
            Ok(()) => {
                let _ = remove_from_file(key);
                Ok(())
            }
            Err(error) if is_unavailable(&error) => {
                let mut map = read_map()?;
                map.insert(format!("{TARGET_PREFIX}{key}"), secret.to_owned());
                write_map(&map)
            }
            Err(error) => Err(keyring_error("write", error)),
        }
    }

    pub fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        validate_key(key)?;
        match entry(key)?.get_password() {
            Ok(secret) => Ok(Some(secret)),
            Err(error) if matches!(error, keyring::Error::NoEntry) => {
                let Some(secret) = read_map()?.remove(&format!("{TARGET_PREFIX}{key}")) else {
                    return Ok(None);
                };
                // Migrate the legacy file entry; keep serving it if that fails.
                if let Ok(keyring_entry) = entry(key) {
                    if keyring_entry.set_password(&secret).is_ok() {
                        let _ = remove_from_file(key);
                    }
                }
                Ok(Some(secret))
            }
            Err(error) if is_unavailable(&error) => {
                Ok(read_map()?.remove(&format!("{TARGET_PREFIX}{key}")))
            }
            Err(error) => Err(keyring_error("read", error)),
        }
    }

    pub fn delete(&self, key: &str) -> Result<(), CredentialError> {
        validate_key(key)?;
        let keyring_deleted = match entry(key)?.delete_credential() {
            Ok(()) => true,
            Err(error) if matches!(error, keyring::Error::NoEntry) => false,
            Err(error) if is_unavailable(&error) => false,
            Err(error) => return Err(keyring_error("delete", error)),
        };
        let file_deleted = remove_from_file(key)?;
        if keyring_deleted || file_deleted {
            Ok(())
        } else {
            Err(CredentialError::NotFound)
        }
    }
}

fn entry(key: &str) -> Result<Entry, CredentialError> {
    Entry::new(KEYRING_SERVICE, &format!("{TARGET_PREFIX}{key}")).map_err(|error| {
        if is_unavailable(&error) {
            CredentialError::Unavailable { code: 0 }
        } else {
            keyring_error("open", error)
        }
    })
}

fn is_unavailable(error: &keyring::Error) -> bool {
    matches!(
        error,
        keyring::Error::NoStorageAccess(_)
            | keyring::Error::PlatformFailure(_)
            | keyring::Error::NoDefaultStore
            | keyring::Error::NotSupportedByStore(_)
    )
}

fn keyring_error(operation: &'static str, error: keyring::Error) -> CredentialError {
    match error {
        keyring::Error::NoEntry => CredentialError::NotFound,
        keyring::Error::TooLong(_, _) | keyring::Error::Invalid(_, _) => {
            CredentialError::InvalidKey
        }
        keyring::Error::BadEncoding(_) | keyring::Error::BadDataFormat(_, _) => {
            CredentialError::InvalidStoredSecret
        }
        error if is_unavailable(&error) => CredentialError::Unavailable { code: 0 },
        error => CredentialError::Store {
            operation,
            message: error.to_string(),
        },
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

fn remove_from_file(key: &str) -> Result<bool, CredentialError> {
    let mut map = read_map()?;
    if map.remove(&format!("{TARGET_PREFIX}{key}")).is_none() {
        return Ok(false);
    }
    write_map(&map)?;
    Ok(true)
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

    #[test]
    fn keyring_errors_map_to_store_errors() {
        assert_eq!(
            keyring_error("read", keyring::Error::NoEntry),
            CredentialError::NotFound
        );
        assert_eq!(
            keyring_error("write", keyring::Error::TooLong("key".into(), 1)),
            CredentialError::InvalidKey
        );
        let unavailable =
            keyring::Error::PlatformFailure(Box::new(std::io::Error::other("no secret service")));
        assert!(is_unavailable(&unavailable));
        assert_eq!(
            keyring_error("write", unavailable),
            CredentialError::Unavailable { code: 0 }
        );
    }
}
