//! Nova Player library - native Windows 11 and Wayland player; Rust rewrite of
//! the mpv player core with a GPUI front end.

pub mod app_dirs;
pub mod artwork;
pub mod artwork_bridge;
pub mod artwork_chooser;
pub mod artwork_fetch;
pub mod artwork_prefetch;
pub mod artwork_scan;
pub mod artwork_service;
pub mod ass;
pub mod ass_layout;
pub mod ass_service;
#[cfg(windows)]
pub mod association_apply;
pub mod audio_device;
pub mod audio_eq;
pub mod audio_processing;
pub mod autoplay_next;
pub mod battery_policy;
pub mod bookmarks;
pub mod chapter_thumbnails;
pub mod clock;
pub mod collection_db_adapter;
pub mod command_palette;
pub mod crash_recovery;
pub mod crash_store;
#[cfg(windows)]
pub mod credentials;
#[cfg(not(windows))]
#[path = "credentials_linux.rs"]
pub mod credentials;
pub mod cue_sheet;
pub mod desktop_core;
pub mod diag;
pub mod diagnostics_bundle;
pub mod display;
pub mod engine;
pub mod enrichment_prod;
pub mod enrichment_service;
pub mod file_dialogs;
pub mod first_run;
pub mod fonts;
pub mod fs_watch;
pub mod ftp_browse;
#[cfg(windows)]
pub mod gpui_app;
#[cfg(not(windows))]
pub mod gpui_app_linux;
pub mod health_check;
pub mod hls;
#[cfg(windows)]
pub mod jump_list;
pub mod keymap;
pub mod known_folders;
pub mod library;
pub mod library_backup;
pub mod library_collections;
pub mod library_db;
pub mod library_dedupe;
pub mod library_enrichment_host;
pub mod library_group;
pub mod library_maintenance;
pub mod library_merge_executor;
pub mod library_report;
pub mod library_scan;
pub mod library_search;
pub mod library_sources;
pub mod library_suggestions;
pub mod library_ui;
pub mod library_worker;
#[cfg(not(windows))]
pub mod linux_update;
pub mod magnet_ui;
pub mod match_model;
pub mod media_info_panel;
#[cfg(windows)]
pub mod media_keys;
#[cfg(not(windows))]
#[path = "media_keys_linux.rs"]
pub mod media_keys;
pub mod media_open;
pub mod media_rename;
pub mod media_tags;
pub mod media_tools;
pub mod merge_db_adapter;
pub mod metadata;
pub mod metadata_edit;
pub mod mini_player;
pub mod mouse_controls;
pub mod mpv;
pub mod mpv_events;
pub mod mpv_log;
pub mod mpv_options;
pub mod mpv_options_validate;
pub mod mpv_profiles;
pub mod mpv_scripts;
pub mod native_subtitle_bridge;
pub mod net_rtsp;
pub mod net_smb;
pub mod net_upnp;
pub mod net_upnp_browse;
pub mod net_upnp_fetch;
pub mod net_webdav;
pub mod network_auth;
pub mod network_monitor;
#[cfg(windows)]
pub mod network_monitor_win32;
pub mod network_source_ui;
pub mod nfo_writer;
pub mod osd;
pub mod palette;
pub mod platform;
pub mod playback;
pub mod playback_errors;
pub mod playback_limits;
pub mod playback_session;
pub mod playback_stats;
pub mod player;
pub mod playlist_io;
pub mod playlist_merge;
pub mod playlist_pls;
pub mod playlist_ui;
pub mod portable_mode;
pub mod probe;
pub mod probe_cache;
pub mod provider_config;
pub mod proxy_config;
pub mod rename_executor;
pub mod runtime;
pub mod scan_scheduler;
pub mod screenshot_gallery;
pub mod screenshot_service;
pub mod settings;
pub mod settings_backup;
pub mod settings_editor;
pub mod settings_migration;
pub mod settings_ui;
pub mod settings_writer;
pub mod shell_integration;
#[cfg(windows)]
pub mod single_instance;
#[cfg(not(windows))]
#[path = "single_instance_linux.rs"]
pub mod single_instance;
pub mod smart_playlist_service;
pub mod smart_playlists;
pub mod smb_browser;
#[cfg(windows)]
pub mod smtc;
#[cfg(not(windows))]
#[path = "smtc_linux.rs"]
pub mod smtc;
pub mod snapshot_service;
pub mod startup_task;
pub mod stats_store;
pub mod subs;
pub mod subtitle_position;
pub mod subtitle_provider;
pub mod subtitle_search;
pub mod subtitle_search_service;
pub mod subtitle_service;
pub mod subtitle_style;
pub mod subtitle_sync;
#[cfg(windows)]
pub mod taskbar;
pub mod text_edit;
pub mod thumbnail_gc;
pub mod thumbnail_service;
pub mod tool_install;
pub mod tool_updates;
pub mod torrent;
pub mod track_model;
pub mod ui_about;
pub mod ui_ass;
pub mod ui_auth;
pub mod ui_bookmarks;
pub mod ui_collections;
pub mod ui_command_palette;
pub mod ui_continue_watching;
pub mod ui_error_dialog;
pub mod ui_first_run;
pub mod ui_frame_pump;
pub mod ui_health;
pub mod ui_keybindings;
pub mod ui_library;
pub mod ui_library_sources;
pub mod ui_magnet;
pub mod ui_media_tools;
pub mod ui_metadata_edit;
pub mod ui_mini;
pub mod ui_open_dialog;
pub mod ui_osd;
pub mod ui_pip;
pub mod ui_playlist;
pub mod ui_playlist_save;
pub mod ui_provider_config;
pub mod ui_settings;
pub mod ui_smart_rules;
pub mod ui_smb_browser;
pub mod ui_subtitle_search;
pub mod ui_subtitle_sync;
pub mod ui_track_menu;
pub mod ui_update_banner;
pub mod ui_upnp_browser;
pub mod update_check;
pub mod update_downloader;
pub mod update_install;
pub mod update_notification;
pub mod update_transport;
pub mod updater_service;
pub mod upnp_service;
pub mod url_prompt;
pub mod video_adjust;
pub mod video_color;
pub mod watch_db_sync;
pub mod watch_service;
pub mod watch_state_ui;
pub mod watch_store;
pub mod watch_sync_host;
pub mod webdav_browse;
pub mod window_layouts;
pub mod window_state;
#[cfg(windows)]
pub mod windows_power;
pub mod ytdlp;
pub mod ytdlp_cache;

#[cfg(windows)]
pub mod win32;
#[cfg(windows)]
pub mod win32_message;
#[cfg(windows)]
pub mod win32_tray;
