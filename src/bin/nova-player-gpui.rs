//! GPUI application entry point.

#![cfg(windows)]
#![cfg_attr(windows, windows_subsystem = "windows")]

fn main() {
    nova_player::gpui_app::run();
}
