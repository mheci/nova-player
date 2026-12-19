#![forbid(unsafe_code)]
//! Headless playback timeline for audio-only/synthetic sources.
//!
//! Composes the `nova-engine` transport and audio-master clock with the
//! `nova-audio` output/feeder. No codec, no device-specific code and no app
//! changes: the next media/render units supply decoded audio and video frames.
//!
//! `#![forbid(unsafe_code)]` is explicit here because this crate is the
//! integration seam the rest of the engine will build on.

mod core;
mod source;
mod video;

pub use core::{AudioCounters, PlaybackCommand, PlaybackCore, PlaybackEvent, RunReport};
pub use nova_audio::{AudioDsp, AudioError};
pub use nova_engine::{PlaybackState, PresentAction, PresentationScheduler, PushOutcome};
pub use source::{AudioSource, SineSource};
pub use video::{
    SyntheticVideoSource, VideoCounters, VideoFrame, VideoFrameError, VideoQueueLimits, VideoSource,
};
