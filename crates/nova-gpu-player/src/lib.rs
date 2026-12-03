#![forbid(unsafe_code)]
//! GPU-only video presentation path.
//!
//! Frames arrive as YUV420p planes from the decode worker. The persistent
//! [`nova_render::GpuVideoSurface`] uploads them to R8 luma and Rg8 chroma
//! textures, converts limited-range BT.709 and scales on the GPU, and presents
//! with Fifo at the display refresh. The player path never converts, scales or
//! reads back pixels on the CPU.

pub mod engine;
pub mod gpu;
pub mod pacing;

pub use engine::{Command, Counters, DecodeStats, PlaybackInfo, Player, PlayerEvent, ReadyInfo};
pub use gpu::SurfaceRenderer;
pub use pacing::{latest_due, summarize, PacingSummary};
