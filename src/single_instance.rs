//! Windows single-instance foundation: a named mutex plus a bounded UTF-8
//! WM_COPYDATA hand-off to an already-running Nova window.
//!
//! This module is deliberately self-contained: it owns no startup wiring.
//! See the integration notes in the commit message / lead hand-off for how to
//! call `acquire`, `send_payload` and `receive_payload` from `gpui_app::run`.

#![cfg(windows)]

use std::time::Duration;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, ERROR_ALREADY_EXISTS, HANDLE, HWND, LPARAM, WPARAM,
};
use windows::Win32::System::DataExchange::COPYDATASTRUCT;
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
    RegisterWindowMessageW, SendMessageTimeoutW, SMTO_ABORTIFHUNG, SMTO_BLOCK,
};

/// Upper bound for a hand-off payload, in UTF-8 bytes. Oversized input is
/// rejected outright, never truncated, on both the send and receive paths.
pub const MAX_PAYLOAD_BYTES: usize = 32 * 1024;

/// Identifies our COPYDATASTRUCT so unrelated WM_COPYDATA traffic is ignored.
const PAYLOAD_TAG: usize = 0x4E4F_5641; // "NOVA"

/// Both processes derive the same runtime message id from this name.
const MESSAGE_NAME: &str = "NovaPlayer.SingleInstance.CopyData.v1";

/// `Local\` scopes the mutex to the current session; different users do not
/// block each other. The scope suffix is sanitized before it is appended.
const MUTEX_NAME_PREFIX: &str = r"Local\NovaPlayer.SingleInstance.";
const MAX_SCOPE_LEN: usize = 64;

const SEND_TIMEOUT_MS: u32 = 2000;
const STALE_PROBE_ATTEMPTS: u32 = 5;
const STALE_PROBE_INTERVAL_MS: u64 = 50;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PayloadError {
    TooLarge { len: usize, max: usize },
    InvalidUtf8,
    NullData,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IpcError {
    MessageRegistrationFailed,
    Payload(PayloadError),
}

/// Result of the startup single-instance check.
#[derive(Debug)]
pub enum Instance {
    /// We hold the named mutex and should start normally. This may be a
    /// recovered stale mutex (previous owner had no live window).
    First(SingleInstanceGuard),
    /// A live Nova window in another process owns the mutex.
    AlreadyRunning { window: HWND },
}

/// Keeps the named mutex alive for the lifetime of the process. The handle is
/// not `Send`/`Sync` on purpose: keep it outside the GPUI `run` closure.
#[derive(Debug)]
pub struct SingleInstanceGuard {
    handle: HANDLE,
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = ReleaseMutex(self.handle);
            let _ = CloseHandle(self.handle);
        }
    }
}

/// Build a kernel object name from an arbitrary scope string. Anything outside
/// `[A-Za-z0-9._-]` becomes `_` so a scope cannot inject `\`/`/`/`:` and escape
/// the `Local\` namespace, and the result is capped to `MAX_SCOPE_LEN`.
pub fn mutex_name(scope: &str) -> String {
    let mut suffix: String = scope
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.') {
                c
            } else {
                '_'
            }
        })
        .take(MAX_SCOPE_LEN)
        .collect();
    if suffix.is_empty() {
        suffix.push_str("default");
    }
    format!("{MUTEX_NAME_PREFIX}{suffix}")
}

/// Create (or open) the named mutex and decide whether to start or hand off.
///
/// A mutex with no live Nova window is treated as stale: we keep its handle as
/// our guard and start normally rather than sending to a dead process.
pub fn acquire(scope: &str) -> windows::core::Result<Instance> {
    let name = mutex_name(scope);
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(wide.as_ptr()))? };
    let guard = SingleInstanceGuard { handle };

    // The API returns a valid handle both when it creates and when it merely
    // opens the mutex, so the "already exists" signal is only in last-error.
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return Ok(Instance::First(guard));
    }

    // Another process created the mutex. It may have crashed before showing a
    // window; only hand off if a window actually turns up.
    // shortcut: bounded probe, still races a very slow second startup; upgrade
    // to a longer wait if we observe double-start during QA.
    for _ in 0..STALE_PROBE_ATTEMPTS {
        if let Some(window) = find_existing_window() {
            return Ok(Instance::AlreadyRunning { window });
        }
        std::thread::sleep(Duration::from_millis(STALE_PROBE_INTERVAL_MS));
    }
    Ok(Instance::First(guard))
}

/// Find a visible top-level GPUI window whose title names Nova, in another
/// process. Our own windows are skipped so we never send to ourselves.
pub fn find_existing_window() -> Option<HWND> {
    let mut state = FindState {
        pid: std::process::id(),
        found: None,
    };
    unsafe {
        let _ = EnumWindows(
            Some(find_window_proc),
            LPARAM(&mut state as *mut FindState as isize),
        );
    }
    state.found
}

struct FindState {
    pid: u32,
    found: Option<HWND>,
}

unsafe extern "system" fn find_window_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    if lparam.0 == 0 {
        return BOOL(0);
    }
    let state = unsafe { &mut *(lparam.0 as *mut FindState) };
    if state.found.is_some() || unsafe { !IsWindowVisible(hwnd).as_bool() } {
        return BOOL(1);
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
    }
    if pid == state.pid {
        return BOOL(1);
    }
    let mut class = [0u16; 64];
    let class_len = unsafe { GetClassNameW(hwnd, &mut class) };
    if class_len <= 0 {
        return BOOL(1);
    }
    if String::from_utf16_lossy(&class[..class_len as usize]) != "Zed::Window" {
        return BOOL(1);
    }
    let mut title = [0u16; 256];
    let title_len = unsafe { GetWindowTextW(hwnd, &mut title) };
    if title_len <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title[..title_len as usize]);
    if !title.to_ascii_lowercase().contains("nova") {
        return BOOL(1);
    }
    state.found = Some(hwnd);
    BOOL(0)
}

/// Runtime id of our registered message, or `None` if registration failed.
pub fn registered_message() -> Option<u32> {
    let wide: Vec<u16> = MESSAGE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let id = unsafe { RegisterWindowMessageW(PCWSTR(wide.as_ptr())) };
    (id != 0).then_some(id)
}

pub fn encode_payload(payload: &str) -> Result<Vec<u8>, PayloadError> {
    let bytes = payload.as_bytes();
    if bytes.len() > MAX_PAYLOAD_BYTES {
        return Err(PayloadError::TooLarge {
            len: bytes.len(),
            max: MAX_PAYLOAD_BYTES,
        });
    }
    Ok(bytes.to_vec())
}

pub fn decode_payload(bytes: &[u8]) -> Result<String, PayloadError> {
    if bytes.len() > MAX_PAYLOAD_BYTES {
        return Err(PayloadError::TooLarge {
            len: bytes.len(),
            max: MAX_PAYLOAD_BYTES,
        });
    }
    String::from_utf8(bytes.to_vec()).map_err(|_| PayloadError::InvalidUtf8)
}

/// Send a payload to `hwnd` with a bounded wait so a hung target cannot freeze
/// startup. Delivery is best-effort: WM_COPYDATA receivers commonly return 0,
/// so the LRESULT is not a success signal and is intentionally ignored.
pub fn send_payload(hwnd: HWND, payload: &str) -> Result<(), IpcError> {
    let msg = registered_message().ok_or(IpcError::MessageRegistrationFailed)?;
    let bytes = encode_payload(payload).map_err(IpcError::Payload)?;
    let mut data = COPYDATASTRUCT {
        dwData: PAYLOAD_TAG,
        cbData: bytes.len() as u32,
        lpData: bytes.as_ptr() as *mut core::ffi::c_void,
    };
    unsafe {
        let _ = SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(0),
            LPARAM(&mut data as *mut COPYDATASTRUCT as isize),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            SEND_TIMEOUT_MS,
            None,
        );
    }
    Ok(())
}

/// Decode the `lParam` of our registered message in a window procedure.
/// `None` means "not our message"; `Some(Err(..))` means a malformed payload
/// that the caller should ignore.
///
/// # Safety
///
/// Call only for the registered message id, while the synchronous send is
/// still in progress: `lParam` must point to a valid `COPYDATASTRUCT` whose
/// `lpData` is readable for `cbData` bytes.
pub unsafe fn receive_payload(lparam: LPARAM) -> Option<Result<String, PayloadError>> {
    if lparam.0 == 0 {
        return None;
    }
    let data = unsafe { &*(lparam.0 as *const COPYDATASTRUCT) };
    if data.dwData != PAYLOAD_TAG {
        return None;
    }
    if data.cbData == 0 {
        return Some(Ok(String::new()));
    }
    if data.cbData as usize > MAX_PAYLOAD_BYTES {
        return Some(Err(PayloadError::TooLarge {
            len: data.cbData as usize,
            max: MAX_PAYLOAD_BYTES,
        }));
    }
    if data.lpData.is_null() {
        return Some(Err(PayloadError::NullData));
    }
    let bytes =
        unsafe { std::slice::from_raw_parts(data.lpData as *const u8, data.cbData as usize) };
    Some(decode_payload(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_round_trips_utf8_including_multibyte() {
        let text = "C:\\媒体\\clip 🎬.mkv\nsecond\tline";
        let bytes = encode_payload(text).unwrap();
        assert_eq!(bytes, text.as_bytes());
        assert_eq!(decode_payload(&bytes).unwrap(), text);
        assert_eq!(decode_payload(&[]).unwrap(), "");
    }

    #[test]
    fn payload_enforces_byte_limit_not_char_count() {
        let exact = "🎬".repeat(MAX_PAYLOAD_BYTES / 4);
        assert_eq!(exact.len(), MAX_PAYLOAD_BYTES);
        assert!(encode_payload(&exact).is_ok());
        let over = format!("{exact}x");
        assert_eq!(
            encode_payload(&over),
            Err(PayloadError::TooLarge {
                len: MAX_PAYLOAD_BYTES + 1,
                max: MAX_PAYLOAD_BYTES,
            })
        );
        let raw = vec![b'x'; MAX_PAYLOAD_BYTES + 1];
        assert!(matches!(
            decode_payload(&raw),
            Err(PayloadError::TooLarge { .. })
        ));
    }

    #[test]
    fn decode_rejects_invalid_utf8() {
        assert_eq!(
            decode_payload(&[0xF0, 0x28, 0x8C, 0x28]),
            Err(PayloadError::InvalidUtf8)
        );
        assert_eq!(
            decode_payload(&[0xFF, 0xFE]),
            Err(PayloadError::InvalidUtf8)
        );
    }

    #[test]
    fn mutex_name_sanitizes_and_stays_in_local_namespace() {
        assert_eq!(
            mutex_name(r"..\Global\Nova:Player*?"),
            format!("{MUTEX_NAME_PREFIX}.._Global_Nova_Player__")
        );
        let name = mutex_name("bad/name\0with\u{1}control");
        let suffix = &name[MUTEX_NAME_PREFIX.len()..];
        assert!(suffix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.')));
        assert!(mutex_name("").ends_with("default"));
        assert!(mutex_name("!!!").ends_with("___"));
    }

    #[test]
    fn mutex_name_is_capped_and_stable() {
        let long = "a".repeat(MAX_SCOPE_LEN + 100);
        let name = mutex_name(&long);
        assert_eq!(name.len(), MUTEX_NAME_PREFIX.len() + MAX_SCOPE_LEN);
        assert_eq!(name, mutex_name(&long));
    }

    #[test]
    #[ignore = "manual: requires a second live Nova window on this desktop"]
    fn manual_send_to_existing_window() {
        let hwnd = find_existing_window().expect("no existing Nova window found");
        send_payload(hwnd, "C:\\media\\clip.mkv").expect("WM_COPYDATA send failed");
    }
}
