//! Nova Player library — Windows 11 native player; Rust rewrite of the mpv player core.

#![cfg(windows)]

pub mod ass;
pub mod desktop_core;
pub mod diag;
pub mod engine;
pub mod gpui_app;
pub mod library;
pub mod library_group;
pub mod media_tools;
pub mod mpv;
pub mod mpv_options;
pub mod mpv_scripts;
pub mod net_upnp;
pub mod net_webdav;
pub mod playback;
pub mod player;
pub mod probe;
pub mod runtime;
pub mod settings;
pub mod settings_editor;
pub mod subs;
pub mod torrent;
pub mod ytdlp;

#[cfg(windows)]
pub mod win32;
#[cfg(windows)]
pub mod win32_message;
