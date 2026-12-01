//! GPUI application entry point.
//!
//! Windows uses the native Win32 host; Wayland/X11 use the Linux host.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    nova_player::gpui_app::run();
}

#[cfg(not(windows))]
fn main() {
    nova_player::gpui_app_linux::run();
}
