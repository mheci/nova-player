//! Nova Player library — Windows 11 native player; Rust rewrite of the mpv player core.

#![cfg(windows)]

pub mod artwork;
pub mod artwork_bridge;
pub mod artwork_scan;
pub mod ass;
pub mod audio_device;
pub mod audio_processing;
pub mod command_palette;
pub mod credentials;
pub mod desktop_core;
pub mod diag;
pub mod diagnostics_bundle;
pub mod engine;
pub mod gpui_app;
pub mod keymap;
pub mod library;
pub mod library_db;
pub mod library_group;
pub mod library_maintenance;
pub mod library_scan;
pub mod library_search;
pub mod library_sources;
pub mod library_ui;
pub mod library_worker;
pub mod match_model;
pub mod media_info_panel;
pub mod media_keys;
pub mod media_tools;
pub mod metadata;
pub mod metadata_edit;
pub mod mini_player;
pub mod mpv;
pub mod mpv_options;
pub mod mpv_scripts;
pub mod net_rtsp;
pub mod net_smb;
pub mod net_upnp;
pub mod net_upnp_fetch;
pub mod net_webdav;
pub mod network_auth;
pub mod network_source_ui;
pub mod nfo_writer;
pub mod osd;
pub mod playback;
pub mod playback_errors;
pub mod playback_session;
pub mod player;
pub mod playlist_io;
pub mod playlist_ui;
pub mod probe;
pub mod runtime;
pub mod settings;
pub mod settings_editor;
pub mod shell_integration;
pub mod single_instance;
pub mod smb_browser;
pub mod subs;
pub mod subtitle_search;
pub mod subtitle_service;
pub mod subtitle_style;
pub mod text_edit;
pub mod thumbnail_service;
pub mod torrent;
pub mod track_model;
pub mod ui_library;
pub mod update_check;
pub mod url_prompt;
pub mod video_adjust;
pub mod window_state;
pub mod ytdlp;

#[cfg(windows)]
pub mod win32;
#[cfg(windows)]
pub mod win32_message;
