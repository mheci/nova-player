#![forbid(unsafe_code)]
//! GPU-only video presentation path with multi-renderer controls, Windows 11
//! WASAPI/DSP audio integration, MPV-style `Shift+I` telemetry HUD, and
//! D3D11VA hardware-decode capability probing.

pub mod cli;
pub mod controls;
pub mod engine;
pub mod gpu;
pub mod hud;
pub mod hw_pipeline;
pub mod pacing;
pub mod power;
pub mod subtitle_overlay;

pub use cli::{parse_args_from, usage, CliArgs, CliOutcome};
pub use controls::{AbLoopState, ControlAction, ControlState, EqPreset, Hotkey};
pub use engine::{
    Command, Counters, DecodeStats, PlaybackInfo, Player, PlayerEvent, PlayerOpenConfig, ReadyInfo,
};
pub use gpu::{SurfaceOptions, SurfaceRenderer};
pub use hud::{
    draw_hud, format_hud_lines, format_hw_probe_report, format_hw_probe_report_with_display,
    HudSnapshot, HwProbeSummary,
};
pub use hw_pipeline::{DecodeBackendStatus, HwDecodeMode, HwDecodePipeline};
pub use pacing::{latest_due, summarize, PacingSummary};
pub use power::{
    apply_profile_overrides, capture_hq_screenshot_png, dispatch_ipc_command,
    evaluate_auto_profiles, is_hls_url, is_remote_url, media_context_from_info,
    open_remote_media_session, redacted_display_name, save_rgba_png,
};
pub use subtitle_overlay::{LoadedSubtitleTrack, SubtitleController, SubtitleOverlayPass};
