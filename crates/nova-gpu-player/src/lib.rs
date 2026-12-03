#![forbid(unsafe_code)]
//! GPU-only video presentation path.
//!
//! Frames arrive as YUV420p planes from the decode worker, are uploaded
//! directly to R8 textures with their row strides, converted and scaled by the
//! WGSL shader, and presented with Fifo at the display refresh. The player path
//! never converts, scales or reads back pixels on the CPU.

pub mod engine;
pub mod gpu;
pub mod pacing;

pub use engine::{Command, Counters, DecodeStats, PlaybackInfo, Player, PlayerEvent, ReadyInfo};
pub use gpu::{fit_rect, SurfaceRenderer};
pub use pacing::{latest_due, summarize, PacingSummary};
