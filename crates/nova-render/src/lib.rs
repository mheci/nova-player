#![forbid(unsafe_code)]
//! Nova renderer spike: winit + wgpu + egui, GPU YUV conversion and temporal blend.
//!
//! The probe binary is the manual GPU check; everything in [`schedule`] and
//! [`synthetic`] is pure CPU math and runs headless in tests.

pub mod gpu;
pub mod offscreen;
pub mod schedule;
pub mod synthetic;
pub mod video_surface;

#[cfg(test)]
mod test_support;

pub use schedule::{
    duration_stats, source_frame, summarize, DurationStats, PacingSummary, SourceFrame,
};
pub use video_surface::{GpuVideoSurface, PoolStats, Yuv420pPlanes};
