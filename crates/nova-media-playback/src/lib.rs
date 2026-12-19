//! Bridge from `nova-media` decoded output to the `nova-playback` sources.
//!
//! One `MediaFile` is shared by an audio handle and a video handle. Either
//! handle pulls decoded output; frames produced by an audio pull wait in a
//! bounded queue and vice versa. The `Feeder` still owns channel downmix and
//! resampling, so decoded multichannel audio is passed through unchanged.
//!
//! # Threading contract
//!
//! `MediaSource` and both handles are `Send`: open on one thread, then move
//! them to a dedicated decode worker. Use **one** worker per source; that
//! worker owns the source and its handles and drives audio/video pulls
//! sequentially. The source remains the shared owner of the demuxer, so any
//! pull can advance the demuxer and refill either hand-off queue.
//!
//! All shared state sits behind one short-lived mutex guard. The guard covers
//! `MediaFile::next_output()` (demux plus decode of the shared decoder state,
//! which cannot be split out without changing `nova-media`) and the matching
//! queue/stat bookkeeping. It is dropped before returning to the caller; no
//! lock is held between pulls. Concurrent pulls from two threads are memory
//! safe but unsupported: they would interleave demux steps and scramble output
//! order. Keep checks (`stats`, `pending`, `last_error`) on the worker or after
//! it has stopped pulling.

#![forbid(unsafe_code)]

mod session;

pub use session::{
    display_sync_ratio, AbLoop, ClockMode, DisplaySyncConfig, MediaOpenOptions,
    MediaPlaybackSession, MediaSessionOptions, MonotonicClock, DEFAULT_DISPLAY_SYNC_MAX_DRIFT_PCT,
    MAX_PLAYBACK_SPEED, MIN_PLAYBACK_SPEED,
};

use nova_media::{
    parse_h264_sps_from_extra_data, parse_hevc_sps_from_extra_data, AudioBlock, MediaChapter,
    MediaError, MediaFile, MediaOutput, SeekOutcome, SubtitleTrack, Track,
    VideoFrame as MediaVideoFrame, VideoPicture,
};
use nova_playback::{
    AudioSource, PlaybackCore, PushOutcome, VideoFrame, VideoFrameError, VideoSource,
};
use std::collections::VecDeque;
use std::fmt;
use std::num::{NonZeroU16, NonZeroU32};
use std::sync::{Arc, Mutex, MutexGuard};
use wsola::TimeStretch;

/// Backpressure caps for the two hand-off queues. A consumer that stops
/// pulling must not let the producer decode the whole file into memory.
pub const MAX_AUDIO_PENDING_BLOCKS: usize = 256;
pub const MAX_AUDIO_PENDING_BYTES: usize = 8 * 1024 * 1024;
pub const MAX_VIDEO_PENDING_FRAMES: usize = 16;
pub const MAX_VIDEO_PENDING_BYTES: usize = 64 * 1024 * 1024;
/// Outputs inspected at open to learn the decoder's real audio config. MP4/AAC
/// often reports `ch=None`, so the first audio block is authoritative.
const MAX_CONFIG_PROBE_OUTPUTS: usize = 64;
const MAX_DEMUX_ERRORS: u64 = 64;
/// Media frames pulled per tempo refill. Bounds the decode/shortest-path
/// buffer; WSOLA also compacts its own input ring.
const TEMPO_REFILL_FRAMES: usize = 4096;

/// Errors the adapter can report. `VideoSource::next_frame` is constrained to
/// `VideoFrameError`, so use `MediaVideoSource::next_frame_checked` and
/// `MediaSource::last_error` / `MediaStats` for the full detail.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AdapterError {
    /// Container metadata and the decoder disagree on channel count.
    ChannelMismatch {
        container: u16,
        decoder: u16,
    },
    /// Picture format has no mapping to the core's 8-bit YUV420p frame.
    UnsupportedVideo(String),
    /// Geometry/plane validation failed.
    InvalidFrame(String),
    /// A pending queue hit its frame/byte cap; further outputs are dropped.
    QueueFull {
        queue: &'static str,
        limit: usize,
    },
    Demux(String),
    ContainerFatal(String),
    Seek(String),
    InvalidLoop(String),
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ChannelMismatch { container, decoder } => write!(
                f,
                "audio channel mismatch: container declares {container}, decoder emits {decoder}"
            ),
            Self::UnsupportedVideo(reason) => write!(f, "unsupported video frame: {reason}"),
            Self::InvalidFrame(reason) => write!(f, "invalid video frame: {reason}"),
            Self::QueueFull { queue, limit } => {
                write!(f, "{queue} pending queue reached its cap of {limit}")
            }
            Self::Demux(reason) => write!(f, "recoverable demux error: {reason}"),
            Self::ContainerFatal(reason) => write!(f, "fatal container error: {reason}"),
            Self::Seek(reason) => write!(f, "seek error: {reason}"),
            Self::InvalidLoop(reason) => write!(f, "invalid A-B loop: {reason}"),
        }
    }
}

impl std::error::Error for AdapterError {}

/// Cumulative decoder/output counters for one `MediaSource`.
#[derive(Debug, Clone, Copy, Default)]
pub struct MediaStats {
    pub video_frames: u64,
    pub audio_blocks: u64,
    pub audio_frames: u64,
    pub first_video_pts: Option<f64>,
    pub last_video_pts: Option<f64>,
    pub first_audio_pts: Option<f64>,
    pub last_audio_pts: Option<f64>,
    /// Recoverable demux errors skipped by the pump (includes the fatal one).
    pub demux_errors: u64,
    /// Fatal container errors that ended decoding.
    pub fatal_errors: u64,
    /// Failed seeks.
    pub seek_errors: u64,
    /// Times a pending queue hit a cap and an output was dropped.
    pub queue_full: u64,
    /// Video frames dropped, with a reason in `MediaSource::last_error`.
    pub dropped_video_frames: u64,
    /// Audio blocks dropped at an audio queue cap.
    pub dropped_audio_blocks: u64,
    /// Dropped frames reported by the last `MediaFile::seek`.
    pub last_seek: Option<SeekOutcome>,
    /// First video PTS in seconds after the last seek, as actually produced.
    pub first_video_pts_after_seek: Option<f64>,
}

struct Shared {
    media: MediaFile,
    video_track: Option<u32>,
    audio_track: Option<u32>,
    preferred_audio_track: Option<u32>,
    video_tick: f64,
    audio_tick: f64,
    declared_channels: Option<u16>,
    declared_rate: Option<u32>,
    channels: usize,
    sample_rate: u32,
    video_pending: VecDeque<VideoFrame>,
    audio_pending: VecDeque<AudioBlock>,
    video_pending_bytes: usize,
    audio_pending_bytes: usize,
    audio_offset: usize,
    /// True while the most recent seek's first video frame has not been seen.
    awaiting_seek_video: bool,
    /// True when the container has no decodable audio track at all.
    no_audio: bool,
    /// Runtime audio toggle (`false` => monotonic/silent clock fallback).
    audio_enabled: bool,
    /// Runtime video toggle (`false` => skip video routing).
    video_enabled: bool,
    /// Frame counter for silent-clock pacing when `uses_silent_clock()` is true.
    silent_cursor_frames: u64,
    /// Incremented on audio track switch / audio enable toggle so active WSOLA
    /// stages rebuild for the new channel count / sample rate cleanly.
    track_generation: u64,
    /// Active A-B loop range, when configured.
    ab_loop: Option<AbLoop>,
    eof: bool,
    video_error: Option<AdapterError>,
    last_error: Option<AdapterError>,
    stats: MediaStats,
}

impl Shared {
    fn open_with_options(path: &str, options: MediaOpenOptions) -> Result<Self, MediaError> {
        Self::from_media_with_options(MediaFile::open(path)?, options)
    }

    fn from_media_with_options(
        mut media: MediaFile,
        options: MediaOpenOptions,
    ) -> Result<Self, MediaError> {
        let video_track = if options.video_enabled {
            media.selected_video_track()
        } else {
            None
        };
        let preferred_audio_track = media.selected_audio_track();
        let no_audio = preferred_audio_track.is_none();
        if !options.audio_enabled {
            media.disable_audio();
        }
        // nova-media picks the first decodable audio track. Using the first
        // container audio track here would select an unsupported codec (e.g.
        // AC3) and leave the source silent.
        let audio_track = media.selected_audio_track();
        let video_tick = video_track.map_or(0.0, |id| track_tick(&media, id));
        let audio_tick = audio_track.map_or(0.0, |id| track_tick(&media, id));
        let declared_channels = audio_track.and_then(|id| {
            media
                .tracks()
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.channels)
        });
        let declared_rate = audio_track.and_then(|id| {
            media
                .tracks()
                .iter()
                .find(|t| t.id == id)
                .and_then(|t| t.sample_rate)
        });
        // Provisional values only: the first decoded block is authoritative
        // when the container omits channel/rate metadata (common in MP4/AAC).
        let channels = declared_channels.unwrap_or(2).max(1) as usize;
        let sample_rate = declared_rate.unwrap_or(48_000).max(1);
        let mut shared = Self {
            media,
            video_track,
            audio_track,
            preferred_audio_track,
            video_tick,
            audio_tick,
            declared_channels,
            declared_rate,
            channels,
            sample_rate,
            video_pending: VecDeque::new(),
            audio_pending: VecDeque::new(),
            video_pending_bytes: 0,
            audio_pending_bytes: 0,
            audio_offset: 0,
            awaiting_seek_video: false,
            no_audio,
            audio_enabled: options.audio_enabled,
            video_enabled: options.video_enabled,
            silent_cursor_frames: 0,
            track_generation: 0,
            ab_loop: None,
            eof: false,
            video_error: None,
            last_error: None,
            stats: MediaStats::default(),
        };
        shared.probe_audio_config(true)?;
        Ok(shared)
    }

    /// True when playback should be paced by the monotonic wall / silent clock
    /// fallback (video-only containers or explicitly audio-disabled playback).
    fn uses_silent_clock(&self) -> bool {
        (self.no_audio || !self.audio_enabled)
            && (self.video_track.is_some()
                || (!self.audio_enabled && self.media.duration_seconds().is_some()))
    }

    fn clock_mode(&self) -> ClockMode {
        if self.audio_enabled && !self.no_audio && self.audio_track.is_some() {
            ClockMode::AudioMaster
        } else {
            ClockMode::MonotonicWall
        }
    }

    fn silent_total_frames(&self) -> Option<u64> {
        let duration = self.media.duration_seconds()?;
        if !duration.is_finite() || duration <= 0.0 {
            return None;
        }
        Some((duration * f64::from(self.sample_rate)).ceil() as u64)
    }

    fn is_silent_eof(&self) -> bool {
        match self.silent_total_frames() {
            Some(total) => self.silent_cursor_frames >= total,
            None => self.eof && self.video_pending.is_empty(),
        }
    }

    /// Read the decoder's real audio config before `PlaybackCore::new` builds
    /// the feeder. At open, a declared channel count that disagrees is rejected
    /// rather than silently reinterpreting the interleaved stream; after a
    /// switch the freshly decoded block is authoritative instead.
    fn probe_audio_config(&mut self, strict: bool) -> Result<(), MediaError> {
        let Some(track) = self.audio_track else {
            return Ok(());
        };
        for _ in 0..MAX_CONFIG_PROBE_OUTPUTS {
            match self.pump() {
                Some(MediaOutput::Audio(block)) if block.track_id == track => {
                    self.channels = if strict {
                        resolve_channels(self.declared_channels, block.channels)
                            .map_err(|error| MediaError::Unsupported(error.to_string()))?
                    } else {
                        block.channels.max(1) as usize
                    };
                    if self.declared_rate.is_none() && block.sample_rate > 0 {
                        self.sample_rate = block.sample_rate;
                    }
                    self.route(MediaOutput::Audio(block));
                    return Ok(());
                }
                Some(output) => self.route(output),
                None => break,
            }
        }
        // No block in the probe window: keep the declared (or documented
        // stereo/48 kHz) fallback. The audio source reports EOF if there is
        // no audio track at all.
        Ok(())
    }

    /// Switch the audio track without touching video queues, seek bookkeeping
    /// or the demuxer's read position beyond the normal probe. Buffered audio
    /// from the old track is dropped so no pre-switch samples are heard.
    fn select_audio_track(&mut self, id: u32) -> Result<(), MediaError> {
        self.media.select_audio_track(id)?;
        self.audio_track = Some(id);
        self.preferred_audio_track = Some(id);
        self.audio_enabled = true;
        self.audio_tick = track_tick(&self.media, id);
        let track = self.media.tracks().iter().find(|t| t.id == id);
        self.declared_channels = track.and_then(|t| t.channels);
        self.declared_rate = track.and_then(|t| t.sample_rate);
        self.channels = self.declared_channels.unwrap_or(2).max(1) as usize;
        self.sample_rate = self.declared_rate.unwrap_or(48_000).max(1);
        self.audio_pending.clear();
        self.audio_pending_bytes = 0;
        self.audio_offset = 0;
        self.no_audio = false;
        self.track_generation = self.track_generation.wrapping_add(1);
        self.probe_audio_config(false)?;
        Ok(())
    }

    /// Enable or disable audio decoding at runtime. Disabling audio switches
    /// the timeline cleanly to monotonic/silent clock pacing without touching
    /// video queues or seek state.
    fn set_audio_enabled(&mut self, enabled: bool) -> Result<(), MediaError> {
        if !enabled {
            self.preferred_audio_track = self.audio_track.or(self.preferred_audio_track);
            self.media.disable_audio();
            self.audio_track = None;
            self.audio_enabled = false;
            self.audio_pending.clear();
            self.audio_pending_bytes = 0;
            self.audio_offset = 0;
            if let Some(pos) = self.stats.last_audio_pts.or(self.stats.last_video_pts) {
                if pos.is_finite() && pos >= 0.0 {
                    self.silent_cursor_frames = (pos * f64::from(self.sample_rate)).round() as u64;
                }
            }
            self.track_generation = self.track_generation.wrapping_add(1);
            return Ok(());
        }
        if self.audio_enabled && self.audio_track.is_some() {
            return Ok(());
        }
        let target = self
            .preferred_audio_track
            .or_else(|| self.media.decodable_audio_tracks().first().map(|t| t.id));
        if let Some(id) = target {
            self.select_audio_track(id)?;
        } else {
            self.audio_enabled = true;
            self.no_audio = true;
        }
        Ok(())
    }

    fn select_video_track(&mut self, id: u32) -> Result<(), MediaError> {
        self.media.select_video_track(id)?;
        self.video_track = Some(id);
        self.video_enabled = true;
        self.video_tick = track_tick(&self.media, id);
        self.video_pending.clear();
        self.video_pending_bytes = 0;
        self.video_error = None;
        Ok(())
    }

    /// Pull one decoded output, counting and recording container errors.
    fn pump(&mut self) -> Option<MediaOutput> {
        loop {
            match self.media.next_output() {
                Ok(Some(output)) => return Some(output),
                Ok(None) => {
                    self.eof = true;
                    return None;
                }
                Err(MediaError::ContainerFatal(reason)) => {
                    self.stats.fatal_errors += 1;
                    self.stats.demux_errors += 1;
                    self.last_error = Some(AdapterError::ContainerFatal(reason.clone()));
                    // A fatal error ends decoding, but it is not invisible: it
                    // is counted above and exposed through `MediaSource::stats`.
                    eprintln!("nova-media-playback: fatal container error: {reason}");
                    self.eof = true;
                    return None;
                }
                Err(error) => {
                    self.stats.demux_errors += 1;
                    self.last_error = Some(AdapterError::Demux(error.to_string()));
                    eprintln!("nova-media-playback: skipped demux error: {error}");
                    if self.stats.demux_errors > MAX_DEMUX_ERRORS {
                        self.eof = true;
                        return None;
                    }
                }
            }
        }
    }

    /// A full queue drops further outputs of that kind. Pausing the shared
    /// demuxer instead would starve the other half when its consumer is idle.
    fn backpressure(&mut self, queue: &'static str, limit: usize) {
        self.stats.queue_full += 1;
        self.last_error = Some(AdapterError::QueueFull { queue, limit });
    }

    fn route(&mut self, output: MediaOutput) {
        match output {
            MediaOutput::Video(frame) => {
                if !self.video_enabled || self.video_track.is_some_and(|id| id != frame.track_id) {
                    return;
                }
                let pts = frame.pts as f64 * self.video_tick;
                self.stats.video_frames += 1;
                if self.stats.first_video_pts.is_none() {
                    self.stats.first_video_pts = Some(pts);
                }
                self.stats.last_video_pts = Some(pts);
                if self.awaiting_seek_video {
                    self.stats.first_video_pts_after_seek = Some(pts);
                    self.awaiting_seek_video = false;
                }
                match convert_video(&frame, pts) {
                    Ok(frame) => {
                        let bytes = frame.byte_len();
                        if self.video_pending.len() >= MAX_VIDEO_PENDING_FRAMES
                            || self.video_pending_bytes.saturating_add(bytes)
                                > MAX_VIDEO_PENDING_BYTES
                        {
                            let limit = if self.video_pending.len() >= MAX_VIDEO_PENDING_FRAMES {
                                MAX_VIDEO_PENDING_FRAMES
                            } else {
                                MAX_VIDEO_PENDING_BYTES
                            };
                            self.backpressure("video", limit);
                            self.stats.dropped_video_frames += 1;
                            return;
                        }
                        self.video_pending_bytes += bytes;
                        self.video_pending.push_back(frame);
                    }
                    Err(error) => {
                        self.stats.dropped_video_frames += 1;
                        self.video_error = Some(error.clone());
                        self.last_error = Some(error);
                    }
                }
            }
            MediaOutput::Audio(block) => {
                if self.audio_track.is_some_and(|id| id != block.track_id) {
                    return;
                }
                let pts = block.pts as f64 * self.audio_tick;
                self.stats.audio_blocks += 1;
                self.stats.audio_frames += block.frames as u64;
                if self.stats.first_audio_pts.is_none() {
                    self.stats.first_audio_pts = Some(pts);
                }
                self.stats.last_audio_pts = Some(pts);
                let bytes = block
                    .samples
                    .len()
                    .saturating_mul(std::mem::size_of::<f32>());
                if self.audio_pending.len() >= MAX_AUDIO_PENDING_BLOCKS
                    || self.audio_pending_bytes.saturating_add(bytes) > MAX_AUDIO_PENDING_BYTES
                {
                    let limit = if self.audio_pending.len() >= MAX_AUDIO_PENDING_BLOCKS {
                        MAX_AUDIO_PENDING_BLOCKS
                    } else {
                        MAX_AUDIO_PENDING_BYTES
                    };
                    self.backpressure("audio", limit);
                    self.stats.dropped_audio_blocks += 1;
                    return;
                }
                self.audio_pending_bytes += bytes;
                self.audio_pending.push_back(block);
            }
        }
    }

    fn seek(&mut self, position: f64) {
        self.video_pending.clear();
        self.audio_pending.clear();
        self.video_pending_bytes = 0;
        self.audio_pending_bytes = 0;
        self.audio_offset = 0;
        self.silent_cursor_frames = if position.is_finite() && position >= 0.0 {
            (position * f64::from(self.sample_rate)).round() as u64
        } else {
            0
        };
        self.eof = false;
        self.video_error = None;
        self.awaiting_seek_video = true;
        self.stats.first_video_pts_after_seek = None;
        match self.media.seek(position) {
            Ok(outcome) => {
                self.stats.last_seek = Some(outcome);
            }
            Err(error) => {
                self.stats.seek_errors += 1;
                self.last_error = Some(AdapterError::Seek(error.to_string()));
                self.eof = true;
            }
        }
    }
}

/// Reconcile container metadata with what the decoder actually emitted. A
/// container that declares a different count is rejected: treating an 8-channel
/// interleaved stream as stereo silently loses surround and runs the clock fast.
fn resolve_channels(declared: Option<u16>, decoded: u16) -> Result<usize, AdapterError> {
    let decoded = decoded.max(1);
    match declared {
        Some(container) if container != decoded => Err(AdapterError::ChannelMismatch {
            container,
            decoder: decoded,
        }),
        _ => Ok(decoded as usize),
    }
}

fn track_tick(media: &MediaFile, id: u32) -> f64 {
    media
        .tracks()
        .iter()
        .find(|t| t.id == id)
        .and_then(|t| t.time_base)
        .map_or(0.0, |(n, d)| if d == 0 { 0.0 } else { n as f64 / d as f64 })
}

/// Lock the shared demuxer. A poisoned mutex means a worker panicked mid-demux;
/// reuse the state instead of cascading that panic into the caller.
fn lock(shared: &Arc<Mutex<Shared>>) -> MutexGuard<'_, Shared> {
    shared
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Open a local file and split it into playback handles.
pub struct MediaSource {
    shared: Arc<Mutex<Shared>>,
}

impl MediaSource {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        Self::open_with_options(path, MediaOpenOptions::default())
    }

    /// Open a local file with explicit audio/video toggles (e.g. audio-disabled
    /// playback using the monotonic wall-clock fallback).
    pub fn open_with_options(path: &str, options: MediaOpenOptions) -> Result<Self, MediaError> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared::open_with_options(path, options)?)),
        })
    }

    /// Wrap an already-opened [`MediaFile`] (such as a growing stream or custom
    /// byte source) and split it into playback handles.
    pub fn from_media(media: MediaFile) -> Result<Self, MediaError> {
        Self::from_media_with_options(media, MediaOpenOptions::default())
    }

    /// Wrap an already-opened [`MediaFile`] with explicit audio/video toggles.
    pub fn from_media_with_options(
        media: MediaFile,
        options: MediaOpenOptions,
    ) -> Result<Self, MediaError> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared::from_media_with_options(media, options)?)),
        })
    }

    /// The `AudioSource` half. Its `seek` performs the real demux seek.
    pub fn audio(&self) -> MediaAudioSource {
        let track_generation = lock(&self.shared).track_generation;
        MediaAudioSource {
            shared: Arc::clone(&self.shared),
            speed: 1.0,
            tempo: None,
            seen_track_generation: track_generation,
        }
    }

    /// The `VideoSource` half.
    pub fn video(&self) -> MediaVideoSource {
        MediaVideoSource {
            shared: Arc::clone(&self.shared),
        }
    }

    /// Explicit worker seek. Prefer driving it through `AudioSource::seek`
    /// (called by `PlaybackCore` on `CompleteSeek`) so both halves reset together.
    pub fn seek(&self, position: f64) {
        lock(&self.shared).seek(position);
    }

    pub fn stats(&self) -> MediaStats {
        lock(&self.shared).stats
    }

    /// Container track metadata, copied so callers can move it to a worker.
    pub fn tracks(&self) -> Vec<Track> {
        lock(&self.shared).media.tracks().to_vec()
    }

    /// Video tracks with codec, resolution, language, title and flag metadata.
    pub fn video_tracks(&self) -> Vec<Track> {
        lock(&self.shared).media.video_tracks()
    }

    /// Audio tracks with language, channel and sample-rate metadata.
    pub fn audio_tracks(&self) -> Vec<Track> {
        lock(&self.shared).media.audio_tracks()
    }

    /// Audio tracks backed by an active pure-Rust decoder (`rusty_aac` or Symphonia).
    pub fn decodable_audio_tracks(&self) -> Vec<Track> {
        lock(&self.shared).media.decodable_audio_tracks()
    }

    /// Subtitle tracks declared by the container.
    pub fn subtitle_tracks(&self) -> Vec<Track> {
        lock(&self.shared).media.subtitle_tracks()
    }

    pub fn has_video(&self) -> bool {
        lock(&self.shared).video_track.is_some()
    }

    pub fn has_audio(&self) -> bool {
        lock(&self.shared).media.has_audio()
    }

    pub fn is_video_only(&self) -> bool {
        lock(&self.shared).media.is_video_only()
    }

    pub fn is_audio_only(&self) -> bool {
        lock(&self.shared).media.is_audio_only()
    }

    /// Active clock mode (`AudioMaster` when decoded audio is active,
    /// `MonotonicWall` for video-only streams or audio-disabled playback).
    pub fn clock_mode(&self) -> ClockMode {
        lock(&self.shared).clock_mode()
    }

    pub fn selected_video_track(&self) -> Option<u32> {
        lock(&self.shared).video_track
    }

    pub fn select_video_track(&self, id: u32) -> Result<(), MediaError> {
        lock(&self.shared).select_video_track(id)
    }

    pub fn selected_audio_track(&self) -> Option<u32> {
        lock(&self.shared).audio_track
    }

    /// Select which audio track feeds `MediaAudioSource`. Video and seek
    /// state are unaffected; queued audio from the old track is discarded.
    pub fn select_audio_track(&self, id: u32) -> Result<(), MediaError> {
        lock(&self.shared).select_audio_track(id)
    }

    /// Enable or disable audio decoding at runtime (switching cleanly to or
    /// from monotonic/silent clock pacing without disturbing video).
    pub fn set_audio_enabled(&self, enabled: bool) -> Result<(), MediaError> {
        lock(&self.shared).set_audio_enabled(enabled)
    }

    pub fn is_audio_enabled(&self) -> bool {
        lock(&self.shared).audio_enabled
    }

    pub fn selected_subtitle_track(&self) -> Option<u32> {
        lock(&self.shared).media.selected_subtitle_track()
    }

    pub fn select_subtitle_track(&self, id: Option<u32>) -> Result<(), MediaError> {
        lock(&self.shared).media.select_subtitle_track(id)
    }

    /// Active secondary embedded subtitle track selection (for dual subtitles).
    pub fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        lock(&self.shared).media.selected_secondary_subtitle_track()
    }

    /// Select a secondary embedded subtitle track (or `None` to disable).
    pub fn select_secondary_subtitle_track(&self, id: Option<u32>) -> Result<(), MediaError> {
        lock(&self.shared).media.select_secondary_subtitle_track(id)
    }

    /// Extract the selected primary and secondary embedded subtitle tracks.
    pub fn extract_dual_subtitles(
        &self,
    ) -> Result<(Option<SubtitleTrack>, Option<SubtitleTrack>), MediaError> {
        let shared = lock(&self.shared);
        let primary = match shared.media.selected_subtitle_track() {
            Some(id) => Some(shared.media.extract_subtitle_track(id)?),
            None => None,
        };
        let secondary = match shared.media.selected_secondary_subtitle_track() {
            Some(id) => Some(shared.media.extract_subtitle_track(id)?),
            None => None,
        };
        Ok((primary, secondary))
    }

    /// Video frame rate parsed from the selected video track's SPS VUI timing
    /// info, when available.
    pub fn video_fps(&self) -> Option<f64> {
        let shared = lock(&self.shared);
        let track_id = shared.video_track?;
        let track = shared.media.tracks().iter().find(|t| t.id == track_id)?;
        let extra = track.extra_data.as_deref()?;
        match track.codec.as_str() {
            "h264" => parse_h264_sps_from_extra_data(extra).and_then(|s| s.fps),
            "hevc" => parse_hevc_sps_from_extra_data(extra).and_then(|s| s.fps),
            _ => None,
        }
    }

    /// Compute the MPV-style `display-resample` ratio for this source's video
    /// stream and `config`. Returns `1.0` when disabled or when FPS is unknown.
    pub fn display_sync_ratio(&self, config: &DisplaySyncConfig) -> f64 {
        let Some(fps) = self.video_fps() else {
            return 1.0;
        };
        config.ratio_for_fps(fps)
    }

    pub fn extract_subtitles(&self) -> Result<Vec<SubtitleTrack>, MediaError> {
        lock(&self.shared).media.extract_all_subtitles()
    }

    pub fn extract_subtitle_track(&self, id: u32) -> Result<SubtitleTrack, MediaError> {
        lock(&self.shared).media.extract_subtitle_track(id)
    }

    /// Configure an A-B loop (`0.0 <= start < end`, clamped against declared
    /// duration when present if `start` exceeds duration).
    pub fn set_ab_loop(&self, start: f64, end: f64) -> Result<AbLoop, AdapterError> {
        let ab = AbLoop::new(start, end)?;
        let mut shared = lock(&self.shared);
        if let Some(duration) = shared.media.duration_seconds() {
            if duration.is_finite() && start >= duration {
                return Err(AdapterError::InvalidLoop(format!(
                    "A-B loop start {start} exceeds duration {duration}"
                )));
            }
        }
        shared.ab_loop = Some(ab);
        Ok(ab)
    }

    /// Disable the active A-B loop.
    pub fn clear_ab_loop(&self) {
        lock(&self.shared).ab_loop = None;
    }

    pub fn ab_loop(&self) -> Option<AbLoop> {
        lock(&self.shared).ab_loop
    }

    /// Returns `Some(loop.start)` when an A-B loop is active and `position`
    /// has reached or passed `loop.end`.
    pub fn check_ab_loop(&self, position: f64) -> Option<f64> {
        lock(&self.shared)
            .ab_loop
            .filter(|ab| ab.should_wrap(position))
            .map(|ab| ab.start)
    }

    /// If an A-B loop is active and `position >= loop.end`, immediately seek
    /// the shared demuxer back to `loop.start` and return `Some(loop.start)`.
    pub fn apply_ab_loop_if_due(&self, position: f64) -> Option<f64> {
        let mut shared = lock(&self.shared);
        let start = shared
            .ab_loop
            .filter(|ab| ab.should_wrap(position))
            .map(|ab| ab.start)?;
        shared.seek(start);
        Some(start)
    }

    /// Advance by exactly one decoded video frame in display order.
    pub fn step_frame_forward(&self) -> Result<Option<VideoFrame>, AdapterError> {
        let mut video = self.video();
        video.step_frame_forward()
    }

    /// Container chapter metadata, copied for the app engine event stream.
    pub fn chapters(&self) -> Vec<MediaChapter> {
        lock(&self.shared).media.chapters().to_vec()
    }

    /// Display rotation declared by the container, in degrees.
    pub fn rotation(&self) -> i32 {
        lock(&self.shared).media.rotation()
    }

    /// Last error seen by the adapter, including dropped frames and backpressure.
    pub fn last_error(&self) -> Option<AdapterError> {
        lock(&self.shared).last_error.clone()
    }

    /// True when a pending queue is at a cap. Further outputs of that kind are
    /// dropped (and counted) until a consumer drains the queue. Not the same as
    /// EOF: the other half keeps decoding.
    pub fn is_stalled(&self) -> bool {
        let shared = lock(&self.shared);
        shared.audio_pending.len() >= MAX_AUDIO_PENDING_BLOCKS
            || shared.audio_pending_bytes >= MAX_AUDIO_PENDING_BYTES
            || shared.video_pending.len() >= MAX_VIDEO_PENDING_FRAMES
            || shared.video_pending_bytes >= MAX_VIDEO_PENDING_BYTES
    }

    /// Current pending queue sizes, for backpressure diagnostics.
    pub fn pending(&self) -> (usize, usize, usize, usize) {
        let shared = lock(&self.shared);
        (
            shared.audio_pending.len(),
            shared.audio_pending_bytes,
            shared.video_pending.len(),
            shared.video_pending_bytes,
        )
    }

    /// Effective audio config resolved from the first decoded block.
    pub fn channels(&self) -> usize {
        lock(&self.shared).channels
    }

    pub fn sample_rate(&self) -> u32 {
        lock(&self.shared).sample_rate
    }

    /// Channel count declared by the container, if any.
    pub fn declared_channels(&self) -> Option<u16> {
        lock(&self.shared).declared_channels
    }

    pub fn duration_seconds(&self) -> Option<f64> {
        lock(&self.shared).media.duration_seconds()
    }

    /// Seconds per PTS tick for the selected video/audio tracks.
    pub fn video_tick(&self) -> f64 {
        lock(&self.shared).video_tick
    }

    pub fn audio_tick(&self) -> f64 {
        lock(&self.shared).audio_tick
    }
}

/// Interleaved f32 audio from the first audio track. The channel count and
/// sample rate are those of the first decoded block (container metadata when
/// present), and the `Feeder` downmixes/resamples to the device.
///
/// Speed changes run through a pure-Rust WSOLA stage (`wsola` 0.3, MIT) so the
/// pitch stays put while the media position advances at `speed`. At exactly
/// 1x the stage is bypassed: decoded frames go straight through, bit for bit.
pub struct MediaAudioSource {
    shared: Arc<Mutex<Shared>>,
    speed: f64,
    /// Present only while a non-1x speed (or a retiring 1x handoff) is active.
    tempo: Option<TempoStage>,
    /// Tracks `Shared::track_generation` so WSOLA rebuilds when channels/rate
    /// change on a runtime audio track switch.
    seen_track_generation: u64,
}

impl AudioSource for MediaAudioSource {
    fn channels(&self) -> usize {
        lock(&self.shared).channels
    }

    fn sample_rate(&self) -> u32 {
        lock(&self.shared).sample_rate
    }

    fn speed_range(&self) -> std::ops::RangeInclusive<f64> {
        f64::from(wsola::MIN_TEMPO)..=f64::from(wsola::MAX_TEMPO)
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        // Clone the Arc so the guard's borrow is local; `produce_tempo` also
        // mutates `self.tempo`.
        let shared_arc = Arc::clone(&self.shared);
        let mut shared = lock(&shared_arc);
        if self.seen_track_generation != shared.track_generation {
            self.seen_track_generation = shared.track_generation;
            if (self.speed - 1.0).abs() <= 1e-9 {
                self.tempo = None;
            } else {
                self.tempo = TempoStage::new(shared.sample_rate, shared.channels, self.speed);
            }
        }
        if self.tempo.is_some() {
            self.produce_tempo(&mut shared, out)
        } else {
            fill_audio(&mut shared, out)
        }
    }

    fn set_speed(&mut self, speed: f64) {
        if !speed.is_finite() || speed <= 0.0 {
            return;
        }
        let speed = speed.clamp(f64::from(wsola::MIN_TEMPO), f64::from(wsola::MAX_TEMPO));
        self.speed = speed;
        if (speed - 1.0).abs() <= 1e-9 {
            // Keep draining what WSOLA already read so the content position
            // does not jump; the stage is dropped once its tail is flushed.
            if let Some(stage) = self.tempo.as_mut() {
                stage.retiring = true;
                stage.stretch.set_tempo(1.0);
            }
            return;
        }
        match self.tempo.as_mut() {
            Some(stage) => stage.retarget(speed),
            None => {
                let shared = lock(&self.shared);
                self.seen_track_generation = shared.track_generation;
                self.tempo = TempoStage::new(shared.sample_rate, shared.channels, speed);
            }
        }
    }

    fn seek(&mut self, media_seconds: f64) {
        let mut shared = lock(&self.shared);
        shared.seek(media_seconds);
        if self.speed == 1.0 {
            // A retiring stage holds pre-seek input; direct playback resumes
            // from the new demux position.
            self.tempo = None;
        } else if let Some(stage) = self.tempo.as_mut() {
            stage.reset();
        }
    }

    fn is_eof(&self) -> bool {
        let shared = lock(&self.shared);
        let upstream = if shared.uses_silent_clock() {
            shared.is_silent_eof()
        } else {
            shared.no_audio || (shared.eof && shared.audio_pending.is_empty())
        };
        upstream && self.tempo.as_ref().is_none_or(|stage| stage.is_finished())
    }

    fn speed(&self) -> f64 {
        self.speed
    }
}

impl MediaAudioSource {
    /// Serve tempo output from WSOLA's hop-sized pulls, refilling from the
    /// shared demuxer only when the stretcher cannot make another hop.
    fn produce_tempo(&mut self, shared: &mut Shared, out: &mut [f32]) -> usize {
        let channels = shared.channels.max(1);
        let capacity = out.len() / channels;
        let mut written = 0usize;
        while written < capacity {
            let mut drop_stage = false;
            {
                let Some(stage) = self.tempo.as_mut() else {
                    written += fill_audio(shared, &mut out[written * channels..]);
                    break;
                };
                written += stage.copy_output(&mut out[written * channels..capacity * channels]);
                if written >= capacity {
                    break;
                }
                if stage.is_finished() {
                    if stage.retiring {
                        drop_stage = true;
                    } else {
                        break;
                    }
                } else if stage.pull_hop() {
                    // Hop queued; drain it into `out` on the next pass.
                } else if stage.is_draining() {
                    stage.mark_drained();
                } else if stage.retiring {
                    // No more input will be fed at 1x; flush what WSOLA holds.
                    stage.start_drain();
                } else {
                    let pushed = stage.refill(shared);
                    if pushed > 0 {
                        stage.feed(pushed);
                    } else if if shared.uses_silent_clock() {
                        shared.is_silent_eof()
                    } else {
                        shared.no_audio || (shared.eof && shared.audio_pending.is_empty())
                    } {
                        stage.start_drain();
                    } else {
                        break;
                    }
                }
            }
            if drop_stage {
                self.tempo = None;
            }
        }
        written
    }
}

/// One WSOLA stage. The crate emits fixed synthesis hops, so a small output
/// FIFO absorbs the difference between its hop and the feeder's 512-frame
/// chunks. Input is pulled only when a hop cannot be made, keeping both the
/// FIFO and the crate's input ring bounded.
struct TempoStage {
    stretch: TimeStretch,
    channels: usize,
    /// Interleaved stretched audio not yet returned to the caller.
    out: VecDeque<f32>,
    /// One hop, exactly `TimeStretch::min_output_buff_size()` samples.
    pull_buf: Vec<f32>,
    /// Interleaved refill scratch; never larger than `TEMPO_REFILL_FRAMES`.
    input_buf: Vec<f32>,
    draining: bool,
    drained: bool,
    /// Set when the transport returned to 1x: drain, then use the direct path.
    retiring: bool,
}

impl TempoStage {
    fn new(sample_rate: u32, channels: usize, speed: f64) -> Option<Self> {
        let rate = NonZeroU32::new(sample_rate)?;
        let channels = u16::try_from(channels).ok()?;
        let channels = NonZeroU16::new(channels)?;
        let mut stretch = TimeStretch::new(rate, channels).ok()?;
        stretch.set_tempo(speed as f32);
        let hop = stretch.min_output_buff_size();
        Some(Self {
            stretch,
            channels: channels.get() as usize,
            out: VecDeque::with_capacity(hop * 2),
            pull_buf: vec![0.0; hop],
            input_buf: vec![0.0; TEMPO_REFILL_FRAMES * channels.get() as usize],
            draining: false,
            drained: false,
            retiring: false,
        })
    }

    fn copy_output(&mut self, out: &mut [f32]) -> usize {
        let frames = (out.len() / self.channels).min(self.out.len() / self.channels);
        let samples = frames * self.channels;
        for (dst, src) in out[..samples].iter_mut().zip(self.out.drain(..samples)) {
            *dst = src;
        }
        frames
    }

    /// Pull at most one synthesis hop. `false` means the crate needs more input
    /// (or has finished draining).
    fn pull_hop(&mut self) -> bool {
        match self.stretch.pull(&mut self.pull_buf) {
            Ok(0) => false,
            Ok(written) => {
                self.out.extend(self.pull_buf[..written].iter().copied());
                true
            }
            Err(wsola::Error::NotEnoughInput) => false,
            // The buffer is exactly `min_output_buff_size`, so alignment or
            // size errors are impossible; stop rather than loop forever.
            Err(_) => {
                self.drained = true;
                false
            }
        }
    }

    fn refill(&mut self, shared: &mut Shared) -> usize {
        fill_audio(shared, &mut self.input_buf)
    }

    fn feed(&mut self, frames: usize) {
        self.stretch.push(&self.input_buf[..frames * self.channels]);
    }

    fn start_drain(&mut self) {
        if !self.draining {
            self.stretch.set_draining();
            self.draining = true;
        }
    }

    /// Apply a live tempo change. WSOLA's draining mode is terminal (the crate
    /// resets itself after flushing), so a change while the 1x retire handoff
    /// is draining or finished must rebuild the stage. The demux cursor is
    /// already past the buffered lookahead that reset discards.
    fn retarget(&mut self, speed: f64) {
        self.retiring = false;
        if self.draining || self.drained {
            self.reset();
        }
        self.stretch.set_tempo(speed as f32);
    }

    fn mark_drained(&mut self) {
        self.drained = true;
    }

    fn is_draining(&self) -> bool {
        self.draining
    }

    fn is_finished(&self) -> bool {
        self.drained && self.out.is_empty()
    }

    fn reset(&mut self) {
        self.stretch.reset();
        self.out.clear();
        self.draining = false;
        self.drained = false;
        self.retiring = false;
    }
}

/// Copy decoded frames from the shared queue into `out`, pulling the demuxer
/// until the buffer is full or audio reaches EOF. When playing a video-only
/// container or audio-disabled stream, synthesizes silent pacing frames so the
/// playback clock continues advancing smoothly until duration/EOF. Returns
/// frames written.
fn fill_audio(shared: &mut Shared, out: &mut [f32]) -> usize {
    let channels = shared.channels.max(1);
    let capacity = out.len() / channels;
    if capacity == 0 {
        return 0;
    }
    if shared.uses_silent_clock() {
        let frames = match shared.silent_total_frames() {
            Some(total) => {
                let remaining = total.saturating_sub(shared.silent_cursor_frames);
                capacity.min(remaining as usize)
            }
            None => {
                if shared.eof && shared.video_pending.is_empty() {
                    0
                } else {
                    capacity
                }
            }
        };
        if frames > 0 {
            out[..frames * channels].fill(0.0);
            shared.silent_cursor_frames = shared.silent_cursor_frames.saturating_add(frames as u64);
        }
        return frames;
    }
    if shared.no_audio {
        return 0;
    }
    let mut written = 0usize;
    while written < capacity {
        if !shared.audio_pending.is_empty() {
            let offset = shared.audio_offset;
            let block = &shared.audio_pending[0];
            let remaining = block.samples.len().saturating_sub(offset);
            if remaining == 0 {
                shared.audio_pending_bytes = shared
                    .audio_pending_bytes
                    .saturating_sub(block.samples.len() * std::mem::size_of::<f32>());
                shared.audio_pending.pop_front();
                shared.audio_offset = 0;
                continue;
            }
            let frames = (capacity - written).min(remaining / channels);
            if frames == 0 {
                break;
            }
            let end = offset + frames * channels;
            out[written * channels..(written + frames) * channels]
                .copy_from_slice(&block.samples[offset..end]);
            shared.audio_offset = end;
            written += frames;
            continue;
        }
        let Some(output) = shared.pump() else {
            break;
        };
        shared.route(output);
    }
    written
}

/// Decoded video in display order, already in seconds. Frames carry no
/// generation themselves: stamp them with `PlaybackCore::video_generation()`
/// captured at decode start (see `MediaVideoSource::push_next`).
pub struct MediaVideoSource {
    shared: Arc<Mutex<Shared>>,
}

impl MediaVideoSource {
    /// Pump one frame and hand it to the core with the generation captured
    /// before decoding. Returns `None` at EOF or when a frame was dropped.
    pub fn push_next(&mut self, core: &mut PlaybackCore) -> Option<PushOutcome> {
        let generation = core.video_generation();
        let frame = self.next_frame().ok()??;
        Some(core.push_video_frame(frame, generation))
    }

    /// Push decoded frames no later than `max_pts`, leaving later frames in
    /// the queue. This keeps decoding paced by the audio-master clock instead
    /// of draining the file as fast as the CPU allows.
    pub fn push_until(&mut self, core: &mut PlaybackCore, max_pts: f64) -> usize {
        let mut pushed = 0usize;
        loop {
            if lock(&self.shared)
                .video_pending
                .front()
                .is_some_and(|frame| frame.pts > max_pts)
            {
                break;
            }
            let generation = core.video_generation();
            let Some(frame) = self.next_frame().ok().flatten() else {
                break;
            };
            if frame.pts > max_pts {
                let mut shared = lock(&self.shared);
                shared.video_pending_bytes += frame.byte_len();
                shared.video_pending.push_front(frame);
                break;
            }
            core.push_video_frame(frame, generation);
            pushed += 1;
        }
        pushed
    }

    /// Like `VideoSource::next_frame`, but returns the explicit reason when a
    /// frame was dropped (unsupported format, bad geometry or full queue).
    /// The dropped-frame count and last error are also in `MediaSource::stats`.
    pub fn next_frame_checked(&mut self) -> Result<Option<VideoFrame>, AdapterError> {
        let mut shared = lock(&self.shared);
        while shared.video_pending.is_empty() && !shared.eof {
            let Some(output) = shared.pump() else {
                break;
            };
            shared.route(output);
        }
        if let Some(error) = shared.video_error.take() {
            return Err(error);
        }
        if let Some(frame) = shared.video_pending.pop_front() {
            shared.video_pending_bytes =
                shared.video_pending_bytes.saturating_sub(frame.byte_len());
            Ok(Some(frame))
        } else {
            Ok(None)
        }
    }

    /// Advance by exactly one decoded video frame in display order.
    ///
    /// Returns `Ok(None)` immediately for audio-only containers without
    /// draining or stalling the audio queue.
    pub fn step_frame_forward(&mut self) -> Result<Option<VideoFrame>, AdapterError> {
        if lock(&self.shared).video_track.is_none() {
            return Ok(None);
        }
        self.next_frame_checked()
    }
}

impl VideoSource for MediaVideoSource {
    fn next_frame(&mut self) -> Result<Option<VideoFrame>, VideoFrameError> {
        // The core trait has no variant for codec-format or backpressure
        // failures; the full reason is available from `next_frame_checked`
        // and `MediaSource::last_error`.
        Ok(self.next_frame_checked().ok().flatten())
    }

    fn seek(&mut self, media_seconds: f64) {
        lock(&self.shared).seek(media_seconds);
    }
}

/// Map a decoded picture to the playback core's owned 8-bit YUV420p frame.
fn convert_video(frame: &MediaVideoFrame, pts: f64) -> Result<VideoFrame, AdapterError> {
    let (width, height) = (frame.width, frame.height);
    match &frame.picture {
        VideoPicture::H264(yuv) => VideoFrame::new(
            width,
            height,
            width,
            pts,
            yuv.y.clone(),
            yuv.u.clone(),
            yuv.v.clone(),
        )
        .map_err(|error| AdapterError::InvalidFrame(error.to_string())),
        VideoPicture::Hevc(_) => convert_hevc(&frame.picture, width, height, pts),
    }
}

fn convert_hevc(
    decoded: &nova_media::VideoPicture,
    width: usize,
    height: usize,
    pts: f64,
) -> Result<VideoFrame, AdapterError> {
    // shortcut: only 4:2:0 (and monochrome) HEVC maps to nova-playback's
    // YUV420p frame; upgrade with the core when other chroma formats land.
    let nova_media::VideoPicture::Hevc(decoded) = decoded else {
        return Err(AdapterError::UnsupportedVideo(
            "picture is not an HEVC frame".into(),
        ));
    };
    let picture = &decoded.picture;
    if !matches!(picture.chroma_format_idc, 0 | 1) {
        let name = match picture.chroma_format_idc {
            2 => "4:2:2",
            3 => "4:4:4",
            other => {
                return Err(AdapterError::UnsupportedVideo(format!(
                    "chroma format idc {other} has no YUV420p mapping"
                )))
            }
        };
        return Err(AdapterError::UnsupportedVideo(format!(
            "{name} has no YUV420p mapping"
        )));
    }
    let bad_depth = |depth: u8| !(8..=16).contains(&depth);
    if bad_depth(picture.bit_depth_luma)
        || (picture.chroma_format_idc != 0 && bad_depth(picture.bit_depth_chroma))
    {
        return Err(AdapterError::UnsupportedVideo(format!(
            "bit depth {}/{} is outside the supported 8..=16 range",
            picture.bit_depth_luma, picture.bit_depth_chroma
        )));
    }
    let (cx, cy, cw, ch) = picture.crop;
    let (cw, ch) = if cw == 0 || ch == 0 {
        (width, height)
    } else {
        (cw, ch)
    };
    if cw == 0 || ch == 0 {
        return Err(AdapterError::InvalidFrame("zero video dimension".into()));
    }
    let plane = |index: usize| {
        (
            picture.planes[index].data.as_slice(),
            picture.planes[index].stride,
        )
    };
    let (data, stride) = plane(0);
    let luma = copy_plane(data, stride, cx, cy, cw, ch, picture.bit_depth_luma)?;
    let (ucw, uch) = (cw / 2, ch / 2);
    let (u, v) = if picture.chroma_format_idc == 0 {
        (vec![128; ucw * uch], vec![128; ucw * uch])
    } else {
        let bit_depth = picture.bit_depth_chroma;
        let (data, stride) = plane(1);
        let u = copy_plane(data, stride, cx / 2, cy / 2, ucw, uch, bit_depth)?;
        let (data, stride) = plane(2);
        let v = copy_plane(data, stride, cx / 2, cy / 2, ucw, uch, bit_depth)?;
        (u, v)
    };
    VideoFrame::new(cw, ch, cw, pts, luma, u, v)
        .map_err(|error| AdapterError::InvalidFrame(error.to_string()))
}

fn copy_plane(
    data: &[u16],
    stride: usize,
    x: usize,
    y: usize,
    width: usize,
    height: usize,
    bit_depth: u8,
) -> Result<Vec<u8>, AdapterError> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return Err(AdapterError::InvalidFrame(format!(
            "odd dimension {width}x{height}; YUV420p requires even dimensions"
        )));
    }
    let mut out = Vec::with_capacity(width * height);
    for row in y..y + height {
        for col in x..x + width {
            let sample = data.get(row * stride + col).copied().unwrap_or(0);
            out.push(narrow(sample, bit_depth));
        }
    }
    Ok(out)
}

fn narrow(sample: u16, bit_depth: u8) -> u8 {
    match bit_depth {
        0..=8 => (sample << (8usize.saturating_sub(bit_depth as usize))) as u8,
        _ => (sample >> (bit_depth - 8)) as u8,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::Arc;

    /// A synthetic HEVC picture, so unsupported formats can be tested without
    /// depending on an encoder producing a deliberately invalid file.
    fn hevc_frame(chroma: u8, depth: u8, width: usize, height: usize) -> MediaVideoFrame {
        let picture = rusty_h265::Picture::new(width, height, chroma, depth, depth);
        let frame = rusty_h265::Frame {
            picture: Arc::new(picture),
            poc: 0,
            pts: Some(0),
            width,
            height,
        };
        MediaVideoFrame {
            track_id: 1,
            pts: 0,
            duration: 0,
            width,
            height,
            picture: VideoPicture::Hevc(Arc::new(frame)),
        }
    }

    #[test]
    fn source_and_handles_are_send() {
        fn assert_send<T: Send>() {}
        assert_send::<MediaSource>();
        assert_send::<MediaAudioSource>();
        assert_send::<MediaVideoSource>();
    }

    #[test]
    fn decoder_channels_are_authoritative_and_mismatch_rejected() {
        // MP4/AAC often reports ch=None; the decoder's block count wins.
        assert_eq!(resolve_channels(None, 1).unwrap(), 1);
        assert_eq!(resolve_channels(None, 2).unwrap(), 2);
        assert_eq!(resolve_channels(None, 6).unwrap(), 6);
        assert_eq!(resolve_channels(None, 8).unwrap(), 8);
        assert_eq!(resolve_channels(Some(6), 6).unwrap(), 6);
        assert_eq!(resolve_channels(Some(8), 8).unwrap(), 8);
        assert_eq!(
            resolve_channels(Some(2), 8),
            Err(AdapterError::ChannelMismatch {
                container: 2,
                decoder: 8
            })
        );
    }

    #[test]
    fn unsupported_chroma_formats_name_the_actual_format() {
        let error = convert_video(&hevc_frame(2, 8, 16, 16), 0.0).unwrap_err();
        assert_eq!(
            error,
            AdapterError::UnsupportedVideo("4:2:2 has no YUV420p mapping".into())
        );
        let error = convert_video(&hevc_frame(3, 8, 16, 16), 0.0).unwrap_err();
        assert_eq!(
            error,
            AdapterError::UnsupportedVideo("4:4:4 has no YUV420p mapping".into())
        );
        assert!(!error.to_string().contains("stride"), "{error}");
    }

    #[test]
    fn odd_dimensions_and_bad_bit_depth_are_rejected() {
        let error = convert_video(&hevc_frame(1, 8, 18, 17), 0.0).unwrap_err();
        assert!(matches!(error, AdapterError::InvalidFrame(_)), "{error}");
        assert!(error.to_string().contains("odd dimension"), "{error}");

        let error = convert_video(&hevc_frame(1, 17, 16, 16), 0.0).unwrap_err();
        assert!(
            matches!(error, AdapterError::UnsupportedVideo(_)),
            "{error}"
        );
        assert!(error.to_string().contains("bit depth"), "{error}");
    }

    #[test]
    fn checked_next_frame_reports_the_drop_reason() {
        let path =
            PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../nova-media/tests/data/small_b.mp4");
        let media = MediaSource::open(path.to_str().unwrap()).unwrap();
        lock(&media.shared).video_error = Some(AdapterError::UnsupportedVideo(
            "4:2:2 has no YUV420p mapping".into(),
        ));
        let mut video = media.video();
        assert!(matches!(
            video.next_frame_checked(),
            Err(AdapterError::UnsupportedVideo(_))
        ));
        // The trait cannot carry this reason; it never returns Err, so the
        // checked API and stats are the way to see it.
        let _ = video.next_frame().unwrap();
    }

    fn sine(frames: usize, channels: usize, rate: u32, frequency: f64) -> Vec<f32> {
        let mut out = Vec::with_capacity(frames * channels);
        for frame in 0..frames {
            let value = (frame as f64 / f64::from(rate) * frequency * std::f64::consts::TAU).sin()
                as f32
                * 0.25;
            out.extend(std::iter::repeat_n(value, channels));
        }
        out
    }

    /// Drive a `TempoStage` the same way `MediaAudioSource` does: 512-frame
    /// pulls, refills only when WSOLA cannot make a hop.
    fn drive_tempo(input: &[f32], channels: usize, rate: u32, speed: f64) -> (Vec<f32>, usize) {
        let mut stage = TempoStage::new(rate, channels, speed).expect("tempo stage");
        let total_frames = input.len() / channels;
        let mut cursor = 0usize;
        let mut out = Vec::new();
        let mut chunk = vec![0.0f32; 512 * channels];
        let mut max_fifo = 0usize;
        loop {
            // One 512-frame produce() request, as the feeder issues.
            let mut filled = 0usize;
            while filled < 512 {
                let frames = stage.copy_output(&mut chunk[filled * channels..]);
                if frames == 0 {
                    break;
                }
                filled += frames;
            }
            out.extend_from_slice(&chunk[..filled * channels]);
            max_fifo = max_fifo.max(stage.out.len());
            if stage.is_finished() {
                break;
            }
            if filled == 512 {
                continue;
            }
            if stage.pull_hop() {
                continue;
            }
            if stage.is_draining() {
                stage.mark_drained();
                continue;
            }
            if cursor < total_frames {
                let take = (stage.input_buf.len() / channels).min(total_frames - cursor);
                stage.input_buf[..take * channels]
                    .copy_from_slice(&input[cursor * channels..(cursor + take) * channels]);
                stage.feed(take);
                cursor += take;
            } else {
                stage.start_drain();
            }
        }
        (out, max_fifo)
    }

    #[test]
    fn tempo_stage_output_length_matches_speed_and_stays_bounded() {
        let channels = 2;
        let rate = 48_000;
        let input = sine(rate as usize * 2, channels, rate, 440.0);
        for (speed, expected_seconds) in [(2.0, 1.0), (0.5, 4.0)] {
            let (out, max_fifo) = drive_tempo(&input, channels, rate, speed);
            let output_frames = out.len() / channels;
            let hop_frames = 720; // 15 ms synthesis hop at 48 kHz.
            assert!(
                (output_frames as f64 - expected_seconds * f64::from(rate)).abs()
                    <= (2 * hop_frames) as f64,
                "{speed}x produced {output_frames} frames, expected ~{}",
                expected_seconds * f64::from(rate)
            );
            assert!(
                max_fifo <= (hop_frames + 512) * channels,
                "{speed}x output FIFO grew to {max_fifo} samples"
            );
            assert!(out.iter().all(|sample| sample.is_finite()));
        }
    }

    /// Rising zero crossings of the middle window, after the WSOLA priming
    /// transient, estimate the frequency of the original sine.
    fn measured_frequency(out: &[f32], channels: usize, rate: u32) -> f64 {
        let frames = out.len() / channels;
        let window = (rate as usize).min(frames / 2);
        assert!(window >= rate as usize / 4, "not enough tempo output");
        let start = (frames - window) / 2;
        let mut crossings = 0usize;
        let mut previous = out[start * channels];
        for frame in start + 1..start + window {
            let sample = out[frame * channels];
            if previous <= 0.0 && sample > 0.0 {
                crossings += 1;
            }
            previous = sample;
        }
        crossings as f64 * f64::from(rate) / window as f64
    }

    #[test]
    fn tempo_stage_preserves_pitch_at_half_and_double_speed() {
        let channels = 2;
        let rate = 48_000;
        let input = sine(rate as usize * 2, channels, rate, 440.0);
        for speed in [0.5, 1.5, 2.0] {
            let (out, _) = drive_tempo(&input, channels, rate, speed);
            let measured = measured_frequency(&out, channels, rate);
            println!("{speed}x pitch: {measured:.1} Hz (source 440.0 Hz)");
            assert!(
                (measured - 440.0).abs() <= 4.0,
                "{speed}x shifted pitch to {measured:.1} Hz"
            );
        }
    }

    #[test]
    fn media_source_retargets_out_of_a_retire_drain() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/data/nova_stall.m4a");
        let media = MediaSource::open(path.to_str().unwrap()).expect("open media");
        let channels = media.channels();
        let mut source = media.audio();
        let mut out = vec![0.0f32; 512 * channels];
        source.set_speed(2.0);
        let mut trace = Vec::new();
        for _ in 0..4 {
            let frames = source.produce(&mut out);
            assert!(frames > 0, "2x priming stalled");
            trace.push(frames);
        }
        // Put the stage in the exact state the 1x retire handoff reaches just
        // before its tail is drained. A later non-1x speed must rebuild it,
        // not leave it finished with is_eof=false.
        {
            let stage = source.tempo.as_mut().expect("tempo stage");
            stage.retiring = true;
            stage.stretch.set_tempo(1.0);
            stage.start_drain();
            stage.mark_drained();
            stage.out.clear();
        }
        source.set_speed(1.5);
        let resumed = source.produce(&mut out);
        trace.push(resumed);
        println!(
            "2x -> 1x (drain) -> 1.5x: frames={trace:?} eof={}",
            source.is_eof()
        );
        assert!(
            resumed > 0,
            "output stalled after 2x -> 1x -> 1.5x: {trace:?}"
        );
        assert!(
            !source.is_eof(),
            "source reported EOF after 2x -> 1x -> 1.5x"
        );
    }

    #[test]
    fn tempo_stage_reset_drops_buffered_input_and_output() {
        let mut stage = TempoStage::new(48_000, 2, 2.0).expect("tempo stage");
        let input = sine(48_000, 2, 48_000, 440.0);
        let samples = stage.input_buf.len();
        stage.input_buf.copy_from_slice(&input[..samples]);
        let frames = samples / 2;
        stage.feed(frames);
        while stage.pull_hop() {}
        assert!(!stage.out.is_empty(), "stage buffered no output");
        stage.reset();
        assert!(stage.out.is_empty());
        assert_eq!(stage.stretch.buffered(), 0);
        assert!(!stage.is_finished(), "reset must not report EOF");
        // New input at the new position produces fresh output.
        stage.input_buf[..2048 * 2].copy_from_slice(&input[..2048 * 2]);
        stage.feed(2048);
        assert!(stage.pull_hop());
        assert!(stage.out.iter().all(|sample| sample.is_finite()));
    }
}
