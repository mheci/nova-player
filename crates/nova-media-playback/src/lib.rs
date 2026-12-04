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

use nova_media::{
    AudioBlock, MediaChapter, MediaError, MediaFile, MediaOutput, SeekOutcome, Track, TrackKind,
    VideoFrame as MediaVideoFrame, VideoPicture,
};
use nova_playback::{
    AudioSource, PlaybackCore, PushOutcome, VideoFrame, VideoFrameError, VideoSource,
};
use std::collections::VecDeque;
use std::fmt;
use std::sync::{Arc, Mutex, MutexGuard};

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
    no_audio: bool,
    eof: bool,
    video_error: Option<AdapterError>,
    last_error: Option<AdapterError>,
    stats: MediaStats,
}

impl Shared {
    fn open(path: &str) -> Result<Self, MediaError> {
        Self::from_media(MediaFile::open(path)?)
    }

    fn from_media(media: MediaFile) -> Result<Self, MediaError> {
        let video_track = media
            .tracks()
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Video))
            .map(|t| t.id);
        // nova-media picks the first audio track it can actually decode. Using
        // the first container audio track here would select an unsupported
        // codec (e.g. AC3) and leave the source silent.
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
            no_audio: audio_track.is_none(),
            eof: false,
            video_error: None,
            last_error: None,
            stats: MediaStats::default(),
        };
        shared.probe_audio_config(true)?;
        Ok(shared)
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
        self.probe_audio_config(false)?;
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
                if self.video_track.is_some_and(|id| id != frame.track_id) {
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
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared::open(path)?)),
        })
    }

    /// Open a demuxer built from a non-path source, such as a growing file
    /// that is still downloading.
    pub fn from_media(media: MediaFile) -> Result<Self, MediaError> {
        Ok(Self {
            shared: Arc::new(Mutex::new(Shared::from_media(media)?)),
        })
    }

    /// The `AudioSource` half. Its `seek` performs the real demux seek.
    pub fn audio(&self) -> MediaAudioSource {
        MediaAudioSource {
            shared: Arc::clone(&self.shared),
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

    /// Audio tracks with language, channel and sample-rate metadata.
    pub fn audio_tracks(&self) -> Vec<Track> {
        lock(&self.shared).media.audio_tracks()
    }

    /// Select which audio track feeds `MediaAudioSource`. Video and seek
    /// state are unaffected; queued audio from the old track is discarded.
    pub fn select_audio_track(&self, id: u32) -> Result<(), MediaError> {
        lock(&self.shared).select_audio_track(id)
    }

    /// Container chapter metadata, copied for the app engine event stream.
    pub fn chapters(&self) -> Vec<MediaChapter> {
        lock(&self.shared).media.chapters().to_vec()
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
pub struct MediaAudioSource {
    shared: Arc<Mutex<Shared>>,
}

impl AudioSource for MediaAudioSource {
    fn channels(&self) -> usize {
        lock(&self.shared).channels
    }

    fn sample_rate(&self) -> u32 {
        lock(&self.shared).sample_rate
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        let mut shared = lock(&self.shared);
        if shared.no_audio {
            return 0;
        }
        let channels = shared.channels;
        let capacity = out.len() / channels;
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

    fn seek(&mut self, media_seconds: f64) {
        lock(&self.shared).seek(media_seconds);
    }

    fn is_eof(&self) -> bool {
        let shared = lock(&self.shared);
        shared.no_audio || (shared.eof && shared.audio_pending.is_empty())
    }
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
}
