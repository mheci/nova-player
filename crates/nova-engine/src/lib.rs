//! Pure-Rust playback engine core for Nova.
//!
//! This crate owns the playback timeline, presentation scheduling, bounded
//! frame queue, transport state machine and codec traits. It has no runtime
//! dependencies and no concrete codec or FFmpeg coupling.

#![forbid(unsafe_code)]

pub mod clock;
pub mod codec;
pub mod frame_queue;
pub mod presentation;
pub mod state;

pub use clock::{samples_to_media, FrameAction, PlaybackClock};
pub use codec::{AudioDecoder, CodecError, Decoder, Demuxer, MediaFrame, MediaPacket};
pub use frame_queue::{FrameMeta, FrameQueue, PushOutcome};
pub use presentation::{PresentAction, PresentationScheduler, ReleaseAction};
pub use state::{Command, Event, PlaybackState, Transport};
