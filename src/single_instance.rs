//! Windows single-instance foundation: a named mutex and discovery of the
//! primary Nova window. `gpui_app::run` owns startup wiring and handoff delivery.

#![cfg(windows)]

use std::time::Duration;

use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, GetLastError, SetLastError, ERROR_ALREADY_EXISTS, ERROR_SUCCESS, HANDLE, HWND,
    LPARAM, WAIT_ABANDONED, WAIT_FAILED, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Threading::{CreateMutexW, ReleaseMutex, WaitForSingleObject};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetClassNameW, GetPropW, GetWindowTextW, GetWindowThreadProcessId,
    IsWindowVisible, SetPropW,
};

/// Set only after the primary window has installed its message bridge.
pub const MAIN_WINDOW_PROPERTY: &str = "NovaPlayer.SingleInstance.MainWindow.v1";
const MAIN_WINDOW_TITLE: &str = "Nova Player";
const MEDIA_WINDOW_TITLE_SUFFIX: &str = " - Nova Player";

/// `Local\` scopes the mutex to the current session; different users do not
/// block each other. The scope suffix is sanitized before it is appended.
const MUTEX_NAME_PREFIX: &str = r"Local\NovaPlayer.SingleInstance.";
const MAX_SCOPE_LEN: usize = 64;

const WINDOW_PROBE_ATTEMPTS: u32 = 5;
const WINDOW_PROBE_INTERVAL_MS: u64 = 50;

/// Result of the startup single-instance check.
#[derive(Debug)]
pub enum Instance {
    /// We own the named mutex and should start normally. The previous owner may
    /// have exited without releasing it, or released it while still alive.
    First(SingleInstanceGuard),
    /// A live Nova window in another process owns the mutex.
    AlreadyRunning { window: HWND },
    /// Another process owns the mutex but has not exposed a ready window yet.
    AlreadyStarting,
}

/// Keeps the named mutex owned until dropped. Construct it only after creation
/// or `WaitForSingleObject` grants this thread ownership.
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

/// Mark the primary HWND after its message bridge is installed.
pub fn mark_main_window(hwnd: HWND) -> windows::core::Result<()> {
    let wide: Vec<u16> = MAIN_WINDOW_PROPERTY
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let marker = HANDLE(std::ptr::dangling_mut::<core::ffi::c_void>());
    unsafe { SetPropW(hwnd, PCWSTR(wide.as_ptr()), Some(marker)) }
}

fn has_main_window_property(hwnd: HWND) -> bool {
    let wide: Vec<u16> = MAIN_WINDOW_PROPERTY
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    !unsafe { GetPropW(hwnd, PCWSTR(wide.as_ptr())) }.is_invalid()
}

fn close_mutex(handle: HANDLE) {
    unsafe {
        let _ = CloseHandle(handle);
    }
}

fn try_acquire(handle: HANDLE) -> std::result::Result<bool, std::io::Error> {
    match unsafe { WaitForSingleObject(handle, 0) } {
        WAIT_OBJECT_0 | WAIT_ABANDONED => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        WAIT_FAILED => Err(std::io::Error::last_os_error()),
        status => Err(std::io::Error::other(format!(
            "unexpected mutex wait result: {status:?}"
        ))),
    }
}

/// Create (or open) the named mutex and decide whether to start or hand off.
///
/// Opening an existing mutex does not grant ownership. A live owner blocks a
/// second primary even if its window is not ready yet. An abandoned or
/// unowned mutex can be recovered by this process.
pub fn acquire(scope: &str) -> windows::core::Result<Instance> {
    let name = mutex_name(scope);
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        SetLastError(ERROR_SUCCESS);
    }
    let handle = unsafe { CreateMutexW(None, true, PCWSTR(wide.as_ptr()))? };
    if unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
        return Ok(Instance::First(SingleInstanceGuard { handle }));
    }

    let owns = match try_acquire(handle) {
        Ok(owns) => owns,
        Err(err) => {
            close_mutex(handle);
            return Err(err.into());
        }
    };
    if owns {
        return Ok(Instance::First(SingleInstanceGuard { handle }));
    }

    // Another process owns the mutex. Wait briefly for its tagged window, but
    // never mistake a missing window for a stale mutex while that owner lives.
    // shortcut: a startup slower than this bounded probe drops its open request;
    // extend the probe if two-process QA shows slow primary launches.
    for _ in 0..WINDOW_PROBE_ATTEMPTS {
        if let Some(window) = find_existing_window() {
            close_mutex(handle);
            return Ok(Instance::AlreadyRunning { window });
        }
        std::thread::sleep(Duration::from_millis(WINDOW_PROBE_INTERVAL_MS));
    }

    match try_acquire(handle) {
        Ok(true) => Ok(Instance::First(SingleInstanceGuard { handle })),
        Ok(false) => {
            close_mutex(handle);
            Ok(Instance::AlreadyStarting)
        }
        Err(err) => {
            close_mutex(handle);
            Err(err.into())
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowMatch {
    Property,
    TitleFallback,
}

/// Find a visible top-level Nova window in another process. The private
/// property is authoritative; title matching is only a compatibility fallback.
pub fn find_existing_window() -> Option<HWND> {
    find_window(WindowMatch::Property).or_else(|| {
        // shortcut: an untagged app can spoof this exact title; remove the
        // fallback when older, untagged Nova primaries are no longer supported.
        find_window(WindowMatch::TitleFallback)
    })
}

fn find_window(match_by: WindowMatch) -> Option<HWND> {
    let mut state = FindState {
        pid: std::process::id(),
        match_by,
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
    match_by: WindowMatch,
    found: Option<HWND>,
}

fn is_main_window_title(title: &str) -> bool {
    title == MAIN_WINDOW_TITLE
        || title
            .strip_suffix(MEDIA_WINDOW_TITLE_SUFFIX)
            .is_some_and(|prefix| !prefix.trim().is_empty())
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
    if state.match_by == WindowMatch::Property {
        if !has_main_window_property(hwnd) {
            return BOOL(1);
        }
        state.found = Some(hwnd);
        return BOOL(0);
    }

    let mut class = [0u16; 64];
    let class_len = unsafe { GetClassNameW(hwnd, &mut class) };
    if class_len <= 0 || String::from_utf16_lossy(&class[..class_len as usize]) != "Zed::Window" {
        return BOOL(1);
    }
    let mut title = [0u16; 256];
    let title_len = unsafe { GetWindowTextW(hwnd, &mut title) };
    if title_len <= 0 {
        return BOOL(1);
    }
    let title = String::from_utf16_lossy(&title[..title_len as usize]);
    if !is_main_window_title(&title) {
        return BOOL(1);
    }
    state.found = Some(hwnd);
    BOOL(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn main_window_property_name_is_stable() {
        assert_eq!(
            MAIN_WINDOW_PROPERTY,
            "NovaPlayer.SingleInstance.MainWindow.v1"
        );
        assert!(!MAIN_WINDOW_PROPERTY.contains(['\\', '\0']));
    }

    #[test]
    fn title_fallback_requires_the_exact_player_suffix() {
        for title in ["Nova Player", "Movie.mkv - Nova Player"] {
            assert!(is_main_window_title(title), "{title}");
        }
        for title in [
            "Nova",
            "nova player",
            "Nova Player backup",
            "Innovation Nova Player",
            "Movie - Nova Player - copy",
            " - Nova Player",
        ] {
            assert!(!is_main_window_title(title), "{title}");
        }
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
    #[ignore = "manual: spawns a second process to check primary exclusion and abandoned recovery"]
    fn manual_two_process_mutex_lifecycle() {
        use std::io::{BufRead, Write};
        use std::process::{Command, Stdio};
        use std::time::{SystemTime, UNIX_EPOCH};

        const CHILD_ENV: &str = "NOVA_PLAYER_MANUAL_MUTEX_CHILD";
        let scope = format!(
            "manual-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        if std::env::var_os(CHILD_ENV).is_some() {
            let Instance::First(_guard) = acquire(&scope).expect("child did not become primary")
            else {
                panic!("manual mutex was already owned");
            };
            println!("ready");
            std::io::stdout().flush().unwrap();
            loop {
                std::thread::park();
            }
        }

        let mut child = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "single_instance::tests::manual_two_process_mutex_lifecycle",
                "--ignored",
                "--nocapture",
            ])
            .env(CHILD_ENV, "1")
            .stdout(Stdio::piped())
            .spawn()
            .expect("could not start manual child process");
        let mut stdout = std::io::BufReader::new(child.stdout.take().unwrap());
        let mut line = String::new();
        loop {
            line.clear();
            assert!(
                stdout.read_line(&mut line).unwrap_or(0) > 0,
                "manual child exited before becoming ready"
            );
            if line.trim() == "ready" {
                break;
            }
        }

        let instance = acquire(&scope);
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(
            matches!(
                instance,
                Ok(Instance::AlreadyRunning { .. } | Instance::AlreadyStarting)
            ),
            "a second primary started while the child owned the mutex: {instance:?}"
        );
        assert!(
            matches!(acquire(&scope), Ok(Instance::First(_))),
            "abandoned mutex was not recovered"
        );
    }
}
