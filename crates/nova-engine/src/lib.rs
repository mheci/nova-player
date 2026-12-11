//! Pure-Rust playback engine core for Nova.
//!
//! This crate owns the playback timeline, presentation scheduling, bounded
//! frame queue, transport state machine and codec traits. It has no runtime
//! dependencies and no concrete codec or FFmpeg coupling.

#![forbid(unsafe_code)]

pub mod auto_profiles;
pub mod clock;
pub mod codec;
pub mod display_sync;
pub mod frame_queue;
pub mod ipc;
pub mod keymap;
pub mod presentation;
pub mod state;

pub use auto_profiles::{
    AutoProfile, AutoProfileEngine, CmpOp, MediaContext, ProfileAction, ProfileCondition,
    ProfileEvaluation, ProfileParseError, ResolvedOverrides, StrCmpOp,
};
pub use clock::{samples_to_media, FrameAction, PlaybackClock};
pub use codec::{AudioDecoder, CodecError, Decoder, Demuxer, MediaFrame, MediaPacket};
pub use display_sync::{
    CadencePattern, CadenceRatio, DisplaySyncConfig, DisplaySyncMode, DisplaySyncPacer,
    DisplaySyncStats, FrameTimingOutcome, RefreshRate,
};
pub use frame_queue::{FrameMeta, FrameQueue, PushOutcome};
pub use ipc::{
    redact_sensitive, IpcCommand, IpcError, IpcRequest, IpcResponse, IpcValue, LoadFileMode,
    ScreenshotMode, MAX_IPC_LINE_BYTES, MAX_JSON_DEPTH,
};
pub use keymap::{
    KeyChord, KeyConflict, KeyModifiers, Keymap, KeymapError, KeymapPreset, PlayerAction,
};
pub use presentation::{PresentAction, PresentationScheduler, ReleaseAction};
pub use state::{Command, Event, PlaybackState, Transport};
