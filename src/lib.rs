//! Nova Player library — Windows 11 native player; Rust rewrite of the mpv player core.

#![cfg(windows)]

pub mod app;
pub mod diag;
pub mod engine;
pub mod mpv;
pub mod mpv_options;
pub mod mpv_scripts;
pub mod playback;
pub mod player;
pub mod probe;
pub mod runtime;
pub mod settings;
pub mod subs;
pub mod theme;
pub mod url_ui;
pub mod ytdlp;

#[cfg(windows)]
pub mod win32;
