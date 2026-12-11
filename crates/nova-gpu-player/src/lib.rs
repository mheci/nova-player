#![forbid(unsafe_code)]
//! GPU-only video presentation path with multi-renderer controls, Windows 11
//! WASAPI/DSP audio integration, MPV-style `Shift+I` telemetry HUD, and
//! D3D11VA hardware-decode capability probing.

pub mod cli;
pub mod controls;
pub mod engine;
pub mod gpu;
pub mod hud;
pub mod pacing;

pub use cli::{parse_args_from, usage, CliArgs, CliOutcome};
pub use controls::{AbLoopState, ControlAction, ControlState, EqPreset, Hotkey};
pub use engine::{
    Command, Counters, DecodeStats, PlaybackInfo, Player, PlayerEvent, PlayerOpenConfig, ReadyInfo,
};
pub use gpu::SurfaceRenderer;
pub use hud::{draw_hud, format_hud_lines, format_hw_probe_report, HudSnapshot, HwProbeSummary};
pub use pacing::{latest_due, summarize, PacingSummary};
