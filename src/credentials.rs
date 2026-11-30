//! Per-user Windows Credential Manager storage for provider keys.

use std::fmt;
use std::ptr;
use std::slice;

use windows::core::{Error, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_CALL_NOT_IMPLEMENTED, ERROR_INVALID_FUNCTION, ERROR_LOGON_FAILURE,
    ERROR_NOT_FOUND, ERROR_NOT_READY, ERROR_NOT_SUPPORTED, ERROR_NO_SUCH_LOGON_SESSION,
    ERROR_PRIVILEGE_NOT_HELD, ERROR_PROC_NOT_FOUND, ERROR_SERVICE_DISABLED,
    ERROR_SERVICE_DOES_NOT_EXIST,
};
use windows::Win32::Security::Credentials::{
    CredDeleteW, CredFree, CredReadW, CredWriteW, CREDENTIALW, CRED_MAX_CREDENTIAL_BLOB_SIZE,
    CRED_MAX_GENERIC_TARGET_NAME_LENGTH, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC,
};

pub const TARGET_PREFIX: &str = "nova-player/";
pub const MAX_SECRET_BYTES: usize = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;

/// Generic credentials scoped to `nova-player/<key>` and persisted for the
/// current Windows user on this computer. Secret values are never logged.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct CredentialStore;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CredentialError {
    InvalidKey,
    SecretTooLarge { bytes: usize, limit: usize },
    InvalidStoredSecret,
    NotFound,
    AccessDenied { code: u32 },
    Unavailable { code: u32 },
    Windows { operation: &'static str, code: u32 },
}

impl fmt::Display for CredentialError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidKey => f.write_str(
                "credential key must be non-empty, contain no NUL, and fit Windows' target limit",
            ),
            Self::SecretTooLarge { bytes, limit } => {
                write!(
                    f,
                    "credential secret is {bytes} bytes; the limit is {limit} bytes"
                )
            }
            Self::InvalidStoredSecret => {
                f.write_str("stored credential is not a valid UTF-8 secret")
            }
            Self::NotFound => f.write_str("credential was not found"),
            Self::AccessDenied { code } => {
                write!(
                    f,
                    "Windows Credential Manager access was denied (Windows error {code})"
                )
            }
            Self::Unavailable { code } => write!(
                f,
                "Windows Credential Manager is unavailable in this session (Windows error {code})"
            ),
            Self::Windows { operation, code } => write!(
                f,
                "Windows Credential Manager {operation} failed (Windows error {code})"
            ),
        }
    }
}

impl std::error::Error for CredentialError {}

impl CredentialStore {
    pub fn set(&self, key: &str, secret: &str) -> Result<(), CredentialError> {
        if secret.len() > MAX_SECRET_BYTES {
            return Err(CredentialError::SecretTooLarge {
                bytes: secret.len(),
                limit: MAX_SECRET_BYTES,
            });
        }
        let mut target = target_name(key)?;
        let mut blob = secret.as_bytes().to_vec();
        let credential = CREDENTIALW {
            Type: CRED_TYPE_GENERIC,
            TargetName: PWSTR(target.as_mut_ptr()),
            CredentialBlobSize: blob.len() as u32,
            CredentialBlob: blob.as_mut_ptr(),
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            ..Default::default()
        };
        let result =
            unsafe { CredWriteW(&credential, 0) }.map_err(|error| win32_error("write", error));
        blob.fill(0);
        result
    }

    /// Return `None` when the credential does not exist. Callers must not log
    /// or debug-print the returned secret.
    pub fn get(&self, key: &str) -> Result<Option<String>, CredentialError> {
        let target = target_name(key)?;
        let mut raw = ptr::null_mut();
        if let Err(error) =
            unsafe { CredReadW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None, &mut raw) }
        {
            return match win32_error("read", error) {
                CredentialError::NotFound => Ok(None),
                error => Err(error),
            };
        }
        if raw.is_null() {
            return Err(CredentialError::InvalidStoredSecret);
        }

        let result = (|| {
            let credential = unsafe { &*raw };
            let bytes = credential.CredentialBlobSize as usize;
            if bytes > MAX_SECRET_BYTES {
                return Err(CredentialError::SecretTooLarge {
                    bytes,
                    limit: MAX_SECRET_BYTES,
                });
            }
            if bytes == 0 {
                return Ok(Some(String::new()));
            }
            if credential.CredentialBlob.is_null() {
                return Err(CredentialError::InvalidStoredSecret);
            }
            let blob = unsafe { slice::from_raw_parts(credential.CredentialBlob, bytes) };
            String::from_utf8(blob.to_vec())
                .map(Some)
                .map_err(|_| CredentialError::InvalidStoredSecret)
        })();
        unsafe { CredFree(raw.cast()) };
        result
    }

    pub fn delete(&self, key: &str) -> Result<(), CredentialError> {
        let target = target_name(key)?;
        unsafe { CredDeleteW(PCWSTR(target.as_ptr()), CRED_TYPE_GENERIC, None) }
            .map_err(|error| win32_error("delete", error))
    }
}

fn target_name(key: &str) -> Result<Vec<u16>, CredentialError> {
    if key.is_empty() || key.contains('\0') {
        return Err(CredentialError::InvalidKey);
    }
    let name = format!("{TARGET_PREFIX}{key}");
    if name.encode_utf16().count() > CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize {
        return Err(CredentialError::InvalidKey);
    }
    Ok(name.encode_utf16().chain(Some(0)).collect())
}

fn win32_error(operation: &'static str, error: Error) -> CredentialError {
    let code = error.code().0 as u32 & 0x0000_ffff;
    if code == ERROR_ACCESS_DENIED.0 || code == ERROR_PRIVILEGE_NOT_HELD.0 {
        CredentialError::AccessDenied { code }
    } else if code == ERROR_NOT_FOUND.0 {
        CredentialError::NotFound
    } else if [
        ERROR_INVALID_FUNCTION.0,
        ERROR_NOT_READY.0,
        ERROR_NOT_SUPPORTED.0,
        ERROR_CALL_NOT_IMPLEMENTED.0,
        ERROR_PROC_NOT_FOUND.0,
        ERROR_SERVICE_DISABLED.0,
        ERROR_SERVICE_DOES_NOT_EXIST.0,
        ERROR_NO_SUCH_LOGON_SESSION.0,
        ERROR_LOGON_FAILURE.0,
    ]
    .contains(&code)
    {
        CredentialError::Unavailable { code }
    } else {
        CredentialError::Windows { operation, code }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};
    use windows::core::HRESULT;
    use windows::Win32::Foundation::WIN32_ERROR;

    fn api_error(code: WIN32_ERROR) -> Error {
        Error::from_hresult(HRESULT::from_win32(code.0))
    }

    #[test]
    fn validates_inputs_and_maps_store_errors_without_calling_the_api() {
        let store = CredentialStore;
        assert_eq!(store.set("", "test"), Err(CredentialError::InvalidKey));
        assert_eq!(
            store.set("bad\0key", "test"),
            Err(CredentialError::InvalidKey)
        );
        assert_eq!(
            store.set(
                &"k".repeat(CRED_MAX_GENERIC_TARGET_NAME_LENGTH as usize),
                "test"
            ),
            Err(CredentialError::InvalidKey)
        );

        let oversized = "x".repeat(MAX_SECRET_BYTES + 1);
        assert_eq!(
            store.set("test", &oversized),
            Err(CredentialError::SecretTooLarge {
                bytes: MAX_SECRET_BYTES + 1,
                limit: MAX_SECRET_BYTES,
            })
        );
        assert_eq!(
            win32_error("read", api_error(ERROR_NOT_FOUND)),
            CredentialError::NotFound
        );
        assert_eq!(
            win32_error("set", api_error(ERROR_ACCESS_DENIED)),
            CredentialError::AccessDenied {
                code: ERROR_ACCESS_DENIED.0,
            }
        );
        assert_eq!(
            win32_error("set", api_error(ERROR_NO_SUCH_LOGON_SESSION)),
            CredentialError::Unavailable {
                code: ERROR_NO_SUCH_LOGON_SESSION.0,
            }
        );
    }

    #[test]
    fn generic_credential_round_trips_and_deletes() {
        let store = CredentialStore;
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let key = format!("test/{}-{unique}", std::process::id());
        match store.get(&key) {
            Ok(None) => {}
            Ok(Some(_)) => panic!("unique credential target already exists"),
            Err(CredentialError::Unavailable { .. }) => {
                eprintln!("skipping: Windows Credential Manager is unavailable in this runner");
                return;
            }
            Err(error) => panic!("credential API preflight failed: {error}"),
        }

        const TEST_SECRET: &str = "test-credential-value";
        let result = (|| {
            store.set(&key, TEST_SECRET)?;
            let stored = store.get(&key)?.ok_or(CredentialError::NotFound)?;
            if stored != TEST_SECRET {
                panic!("credential did not round-trip");
            }
            store.delete(&key)?;
            assert!(store.get(&key)?.is_none());
            assert_eq!(store.delete(&key), Err(CredentialError::NotFound));
            Ok::<_, CredentialError>(())
        })();
        let _ = store.delete(&key);
        if let Err(error @ CredentialError::Unavailable { .. }) = &result {
            eprintln!(
                "skipping: Windows Credential Manager is unavailable in this runner: {error}"
            );
            return;
        }
        result.unwrap();
    }
}
