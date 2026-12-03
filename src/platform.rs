//! Small cross-platform types shared by playback and the window hosts.

/// Native parent window passed to backends that can embed (Win32 `--wid`).
#[cfg(windows)]
pub type NativeWindow = windows::Win32::Foundation::HWND;

/// Linux backends cannot embed into a GPUI surface; native opens its own window.
#[cfg(not(windows))]
pub type NativeWindow = ();
