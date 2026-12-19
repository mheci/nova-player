#![forbid(unsafe_code)]
//! App-facing native playback engine.
//!
//! `RustPlayer::open` opens a local media file, creates a headless/device audio
//! master clock and moves everything to one decode worker. The worker pulls
//! decoded audio to pace time, selects the frame due at that time, converts
//! YUV420p to BGRA in Rust and offers the result on a bounded channel. A slow
//! consumer causes frames to be dropped, never an unbounded queue. There is no
//! second wgpu instance, device or readback in the player path.
//!
//! Speed changes run through a pitch-preserving WSOLA stage in the audio
//! source; the transport clock and the video frame deadlines share the same
//! speed. Exactly 1x bypasses the stretcher and stays bit-identical.
//!
//! No FFmpeg, mpv, window, surface or display handle is involved. `NOVA_MUTE=1`
//! selects `nova-audio`'s headless output; otherwise the device path is used.

mod stream_source;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{
    sync_channel, Receiver, RecvError, RecvTimeoutError, SyncSender, TryRecvError, TrySendError,
};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use wide::{i16x16, u16x16, u8x16};

pub use nova_audio::{
    AudioConfig, AudioOutputMode, AudioSampleFormat, AudioTelemetry, DownmixConfig, DspControls,
    EqBandConfig, LimiterConfig, EQ_BAND_COUNT, EQ_BAND_FREQS,
};
pub use nova_engine::auto_profiles::{
    AutoProfile, AutoProfileEngine, MediaContext, ProfileEvaluation, ResolvedOverrides,
};
pub use nova_media::{
    AudioStreamInfo, ChromaSubsampling, ColorMetadata, ColorPrimaries, MatrixCoefficients,
    MediaInfo as RustMediaInfo, SpsInfo, SubtitleStreamInfo, SubtitleTrack,
    TransferCharacteristics, VideoStreamInfo,
};
pub use nova_media_playback::{display_sync_ratio, AbLoop, ClockMode, DisplaySyncConfig};
pub use nova_source::redact::redact_url;
pub use nova_source::{
    BufferedByteSource, BufferedConfig, ByteSource, FileSource, GrowingConfig, GrowingFileSource,
    HlsConfig, HlsSegmentSource, HttpConfig, HttpRangeSource, SourceError,
};
pub use nova_subtitle::{
    discover_external_subtitles, DiscoveredSubtitle, SubtitleAtlasFrame, SubtitleCompositor,
    SubtitleDocument, SubtitleRenderOptions, SubtitleSlot,
};

use nova_audio::DspProcessor;
use nova_media::{MediaChapter, MediaError, Track as MediaTrack, TrackKind as MediaTrackKind};
use nova_media_playback::{MediaOpenOptions, MediaSource, MediaStats, MediaVideoSource};
pub use nova_playback::AudioDsp;
use nova_playback::{
    AudioError, AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PlaybackState,
    PresentAction, VideoFrame as VideoFrameYuv, VideoQueueLimits, VideoSource,
};
use stream_source::{open_url_byte_source, url_extension_hint, StreamMedia, StreamVideoSource};

const COMMAND_CAPACITY: usize = 16;
const EVENT_CAPACITY: usize = 256;
const EVENT_POSITION_INTERVAL: Duration = Duration::from_millis(100);
const VIDEO_LEAD: f64 = 0.05;
const POOL_EXTRA: usize = 4;
const MAX_LATENCY_SAMPLES: usize = 4096;
/// Same 16 M luma sample cap as the removed offscreen path: a 4K frame fits,
/// while a malformed frame cannot drive an unbounded BGRA allocation.
const MAX_PIXELS: usize = 16 * 1024 * 1024;
/// WSOLA is tuned and tested for this range. Values outside are rejected so
/// the clock and the audio tempo can never disagree.
pub const MIN_SPEED: f64 = 0.5;
pub const MAX_SPEED: f64 = 2.0;

/// Errors surfaced by construction, commands and the worker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: Arc<str>,
}

impl Error {
    fn new(message: impl Into<Arc<str>>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

impl From<MediaError> for Error {
    fn from(error: MediaError) -> Self {
        Self::new(error.to_string())
    }
}

impl From<AudioError> for Error {
    fn from(error: AudioError) -> Self {
        Self::new(error.to_string())
    }
}

impl From<io::Error> for Error {
    fn from(error: io::Error) -> Self {
        Self::new(error.to_string())
    }
}

impl From<SourceError> for Error {
    fn from(error: SourceError) -> Self {
        Self::new(error.to_string())
    }
}

impl From<TrySendError<Command>> for Error {
    fn from(error: TrySendError<Command>) -> Self {
        match error {
            TrySendError::Full(command) => Self::new(format!("command queue full: {command:?}")),
            TrySendError::Disconnected(_) => Self::new("playback worker is gone"),
        }
    }
}

/// Convert one YUV420p frame into tightly packed, top-down BGRA8 (four bytes
/// per pixel, alpha 255). Chroma is bilinearly sampled at pixel centers with
/// clamp-to-edge, matching the removed shader's linear sampler. BT.709 limited
/// coefficients are fixed-point (1/32) in 16-lane SIMD. `out` is resized to exactly
/// `width * height * 4` so a pooled allocation can be reused.
pub fn yuv420p_to_bgra(frame: &VideoFrameYuv, out: &mut Vec<u8>) -> Result<(), Error> {
    convert_yuv420p_bgra(
        frame.width,
        frame.height,
        frame.stride,
        &frame.y,
        &frame.u,
        &frame.v,
        out,
    )
}

/// Lower-level form of [`yuv420p_to_bgra`], for callers that already hold the
/// planes. `stride` is the luma row pitch; chroma is tightly packed at
/// `width.div_ceil(2)` bytes per row. Frames above [`MAX_PIXELS`] are rejected
/// before any output allocation.
pub fn convert_yuv420p_bgra(
    width: usize,
    height: usize,
    stride: usize,
    y: &[u8],
    u: &[u8],
    v: &[u8],
    out: &mut Vec<u8>,
) -> Result<(), Error> {
    if width == 0 || height == 0 {
        return Err(Error::new("frame dimensions must be non-zero"));
    }
    if stride < width {
        return Err(Error::new("stride is smaller than the frame width"));
    }
    let pixels = width
        .checked_mul(height)
        .ok_or_else(|| Error::new("frame size overflows usize"))?;
    if pixels > MAX_PIXELS {
        return Err(Error::new("frame exceeds the 16M pixel limit"));
    }
    let needed = pixels
        .checked_mul(4)
        .ok_or_else(|| Error::new("BGRA size overflows usize"))?;
    let luma = stride
        .checked_mul(height)
        .ok_or_else(|| Error::new("luma plane size overflows usize"))?;
    if y.len() < luma {
        return Err(Error::new("luma plane is too small"));
    }
    let uv_width = width.div_ceil(2);
    let uv_height = height.div_ceil(2);
    let chroma = uv_width
        .checked_mul(uv_height)
        .ok_or_else(|| Error::new("chroma size overflows usize"))?;
    if u.len() < chroma || v.len() < chroma {
        return Err(Error::new("chroma plane is too small"));
    }

    let (left, right, h_weight) = sample_axis(width, uv_width);
    let (top, bottom, v_weight) = sample_axis(height, uv_height);
    let mut h_u = vec![0u16; width];
    let mut h_v = vec![0u16; width];
    let mut next_u = vec![0u16; width];
    let mut next_v = vec![0u16; width];
    let mut cached_top = usize::MAX;
    let mut cached_bottom = usize::MAX;

    // Every byte is overwritten below, so a pooled buffer of the same size
    // is reused without a second zero-filled pass.
    out.try_reserve_exact(needed)
        .map_err(|error| Error::new(error.to_string()))?;
    out.resize(needed, 0);

    let zero: i16x16 = 0.into();
    let opaque: i16x16 = 255.into();
    for row in 0..height {
        let top_row = top[row];
        let bottom_row = bottom[row];
        let weight = u32::from(v_weight[row]);
        if top_row != cached_top {
            if top_row == cached_bottom {
                std::mem::swap(&mut h_u, &mut next_u);
                std::mem::swap(&mut h_v, &mut next_v);
            } else {
                blend_chroma_row(u, top_row, uv_width, &left, &right, &h_weight, &mut h_u);
                blend_chroma_row(v, top_row, uv_width, &left, &right, &h_weight, &mut h_v);
            }
            cached_top = top_row;
        }
        if bottom_row != cached_bottom {
            blend_chroma_row(
                u,
                bottom_row,
                uv_width,
                &left,
                &right,
                &h_weight,
                &mut next_u,
            );
            blend_chroma_row(
                v,
                bottom_row,
                uv_width,
                &left,
                &right,
                &h_weight,
                &mut next_v,
            );
            cached_bottom = bottom_row;
        }
        let y_row = row * stride;
        let out_row = row * width;
        // Vertical bilinear blend weights are quantized to 1/16, so the
        // horizontal blends are in 1/16-byte units and this yields bytes.
        let inv_weight: u16x16 = (16 - weight as u16).into();
        let blend_weight: u16x16 = (weight as u16).into();
        let rounding: u16x16 = 128u16.into();
        let mut col = 0;
        // 16 pixels per vector. Coefficients fold the 255/219 luma and
        // 255/224 chroma normalization into a 1/32 fixed-point scale, small
        // enough for i16 lanes without overflow at the limited-range limits.
        while col + 16 <= width {
            let luma: i16x16 = u8x16::from(&y[y_row + col..y_row + col + 16]).into();
            let u_hi: u16x16 = (&h_u[col..col + 16] as &[u16]).into();
            let u_lo: u16x16 = (&next_u[col..col + 16] as &[u16]).into();
            let v_hi: u16x16 = (&h_v[col..col + 16] as &[u16]).into();
            let v_lo: u16x16 = (&next_v[col..col + 16] as &[u16]).into();
            let u_bytes = ((u_hi * inv_weight + u_lo * blend_weight + rounding) >> 8i32)
                .to_array()
                .map(|value| value as u8);
            let v_bytes = ((v_hi * inv_weight + v_lo * blend_weight + rounding) >> 8i32)
                .to_array()
                .map(|value| value as u8);
            let uu: i16x16 = u8x16::new(u_bytes).into();
            let vv: i16x16 = u8x16::new(v_bytes).into();
            let base: i16x16 = (luma - 16i16) * 37i16;
            let cb: i16x16 = uu - 128i16;
            let cr: i16x16 = vv - 128i16;
            let blue = ((base + cb * 68i16 + 16i16) >> 5i32)
                .min(opaque)
                .max(zero)
                .to_array();
            let green = ((base - cb * 7i16 - cr * 17i16 + 16i16) >> 5i32)
                .min(opaque)
                .max(zero)
                .to_array();
            let red = ((base + cr * 57i16 + 16i16) >> 5i32)
                .min(opaque)
                .max(zero)
                .to_array();
            for lane in 0..16 {
                let index = (out_row + col + lane) * 4;
                let packed = (blue[lane] as u32)
                    | ((green[lane] as u32) << 8)
                    | ((red[lane] as u32) << 16)
                    | 0xFF00_0000;
                out[index..index + 4].copy_from_slice(&packed.to_le_bytes());
            }
            col += 16;
        }
        while col < width {
            let base = (i32::from(y[y_row + col]) - 16) * 37;
            let blended_u =
                ((16 - weight) * u32::from(h_u[col]) + 128 + weight * u32::from(next_u[col])) >> 8;
            let blended_v =
                ((16 - weight) * u32::from(h_v[col]) + 128 + weight * u32::from(next_v[col])) >> 8;
            let cb = blended_u as i32 - 128;
            let cr = blended_v as i32 - 128;
            let index = (out_row + col) * 4;
            let packed = (((base + cb * 68 + 16) >> 5).clamp(0, 255) as u32)
                | ((((base - cb * 7 - cr * 17 + 16) >> 5).clamp(0, 255) as u32) << 8)
                | (((base + cr * 57 + 16) >> 5).clamp(0, 255) as u32) << 16
                | 0xFF00_0000;
            out[index..index + 4].copy_from_slice(&packed.to_le_bytes());
            col += 1;
        }
    }
    Ok(())
}

/// Nearest-neighbour sample points of one 1-D axis, quantized to 1/16. The
/// shader's clamp-to-edge linear filter samples at `(i + 0.5) * texels / size
/// - 0.5`, so odd sizes also get a correct (non 3:1) weight.
fn sample_axis(size: usize, texels: usize) -> (Vec<usize>, Vec<usize>, Vec<u16>) {
    let mut left = vec![0usize; size];
    let mut right = vec![0usize; size];
    let mut weight = vec![0u16; size];
    for i in 0..size {
        let position =
            ((i as f64 + 0.5) * texels as f64 / size as f64 - 0.5).clamp(0.0, (texels - 1) as f64);
        let lower = position.floor() as usize;
        left[i] = lower;
        right[i] = (lower + 1).min(texels - 1);
        weight[i] = ((position - lower as f64) * 16.0).round() as u16;
    }
    (left, right, weight)
}

/// Horizontal linear blend of one chroma row into 1/16-byte units.
#[allow(clippy::too_many_arguments)]
fn blend_chroma_row(
    plane: &[u8],
    row: usize,
    uv_width: usize,
    left: &[usize],
    right: &[usize],
    weight: &[u16],
    out: &mut [u16],
) {
    if out.len().is_multiple_of(2) {
        blend_chroma_row_even(plane, row, uv_width, out);
        return;
    }
    let base = row * uv_width;
    for col in 0..out.len() {
        let w = u32::from(weight[col]);
        out[col] = ((16 - w) * u32::from(plane[base + left[col]])
            + w * u32::from(plane[base + right[col]])) as u16;
    }
}

/// Fast path for even widths, where the sample weights are exactly 1:3 or
/// 3:1 per pixel pair. A 16-byte window is swizzled into the two neighbour
/// vectors instead of gathering each neighbour with a scalar load.
fn blend_chroma_row_even(plane: &[u8], row: usize, uv_width: usize, out: &mut [u16]) {
    const LEFT: u8x16 = u8x16::new([0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8]);
    const RIGHT: u8x16 = u8x16::new([1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9]);
    const LEFT_W: u16x16 = u16x16::new([4, 12, 4, 12, 4, 12, 4, 12, 4, 12, 4, 12, 4, 12, 4, 12]);
    const RIGHT_W: u16x16 = u16x16::new([12, 4, 12, 4, 12, 4, 12, 4, 12, 4, 12, 4, 12, 4, 12, 4]);
    let base = row * uv_width;
    let last = uv_width - 1;
    let mut col = 0;
    while col + 16 <= out.len() {
        let chroma = col / 2;
        let mut window = [0u8; 16];
        if chroma > 0 && chroma + 10 <= uv_width {
            // window[k] is chroma[chroma - 1 + k]; only the first chunk of a
            // row needs saturating/clamped indices.
            let first = chroma - 1;
            window[..10].copy_from_slice(&plane[base + first..base + first + 10]);
        } else {
            for (offset, slot) in window.iter_mut().enumerate().take(10) {
                *slot = plane[base + (chroma + offset).saturating_sub(1).min(last)];
            }
        }
        let samples = u8x16::new(window);
        let left: u16x16 = samples.swizzle_relaxed(LEFT).into();
        let right: u16x16 = samples.swizzle_relaxed(RIGHT).into();
        out[col..col + 16].copy_from_slice(&(left * LEFT_W + right * RIGHT_W).to_array());
        col += 16;
    }
    while col < out.len() {
        let chroma = col / 2;
        let even = col.is_multiple_of(2);
        let w = if even { 12u32 } else { 4 };
        let left = if even {
            chroma.saturating_sub(1)
        } else {
            chroma
        };
        let right = if even { chroma } else { (chroma + 1).min(last) };
        out[col] =
            ((16 - w) * u32::from(plane[base + left]) + w * u32::from(plane[base + right])) as u16;
        col += 1;
    }
}

/// Explicit worker settings. 240/180 Hz are the supported high-refresh values;
/// 60 Hz is the ordinary default. When `audio` is `false` (or the file is
/// video-only), playback runs on the monotonic wall-clock fallback without
/// opening an audio hardware device.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub refresh_hz: u32,
    pub frame_capacity: usize,
    pub start_paused: bool,
    pub video: bool,
    pub audio: bool,
}

/// Extended audio backend and DSP configuration for [`RustPlayer::open_with_options`].
#[derive(Debug, Clone)]
pub struct PlayerOptions {
    /// Audio output mode (Win11 WASAPI Shared / Exclusive / `cpal` fallback)
    /// and buffer policy.
    pub audio_config: AudioConfig,
    /// ITU-R BS.775 5.1/7.1 -> 2.0 downmix configuration (LFE mix, dialogue boost).
    pub downmix: DownmixConfig,
}

impl Default for PlayerOptions {
    fn default() -> Self {
        Self {
            audio_config: AudioConfig::default(),
            downmix: DownmixConfig::itu_bs775(),
        }
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            refresh_hz: 60,
            frame_capacity: 3,
            start_paused: false,
            video: true,
            audio: true,
        }
    }
}

impl Config {
    fn validated(self) -> Result<Self, Error> {
        if self.refresh_hz == 0 || self.refresh_hz > 1000 {
            return Err(Error::new("refresh_hz must be in 1..=1000"));
        }
        if self.frame_capacity == 0 || self.frame_capacity > 64 {
            return Err(Error::new("frame_capacity must be in 1..=64"));
        }
        Ok(self)
    }

    fn period(self) -> Duration {
        Duration::from_secs_f64(1.0 / f64::from(self.refresh_hz))
    }
}

/// Transport commands. `seek` is a media position in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Seek(f64),
    SetSpeed(f64),
    SetVolume(f64),
    SetMute(bool),
    /// Switch to an audio track ID, or `None` to disable audio at runtime.
    SelectAudioTrack(Option<u32>),
    /// Select an embedded subtitle track ID, or `None` to disable subtitles.
    SelectSubtitleTrack(Option<u32>),
    /// Select a secondary embedded subtitle track ID for dual subtitles, or `None`.
    SelectSecondarySubtitleTrack(Option<u32>),
    /// Configure an active A-B loop range in seconds.
    SetAbLoop {
        start: f64,
        end: f64,
    },
    /// Clear the active A-B loop.
    ClearAbLoop,
    /// Pause playback and advance by exactly one decoded video frame.
    StepFrameForward,
    /// Live-update the native EQ/processing chain in the audio feeder.
    SetAudioDsp(AudioDsp),
    Stop,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackInfo {
    pub id: u32,
    pub kind: TrackKind,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub is_default: bool,
    pub is_forced: bool,
}

impl From<MediaTrack> for TrackInfo {
    fn from(track: MediaTrack) -> Self {
        let kind = match track.kind {
            MediaTrackKind::Video => TrackKind::Video,
            MediaTrackKind::Audio => TrackKind::Audio,
            MediaTrackKind::Subtitle => TrackKind::Subtitle,
            MediaTrackKind::Other => TrackKind::Other,
        };
        Self {
            id: track.id,
            kind,
            codec: track.codec,
            language: track.language,
            title: track.title,
            width: track.width,
            height: track.height,
            sample_rate: track.sample_rate,
            channels: track.channels,
            is_default: track.is_default,
            is_forced: track.is_forced,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChapterInfo {
    pub start: f64,
    pub end: f64,
    pub title: Option<String>,
}

impl From<MediaChapter> for ChapterInfo {
    fn from(chapter: MediaChapter) -> Self {
        Self {
            start: chapter.start,
            end: chapter.end.unwrap_or(chapter.start),
            title: chapter.title,
        }
    }
}

/// Events emitted by the worker. Position is throttled to 10 Hz. Position and
/// Ended carry the seek generation so a host can drop events queued before a
/// seek.
#[derive(Debug, Clone)]
pub enum Event {
    State(PlaybackState),
    Position(f64, u64),
    Duration(f64),
    Tracks(Vec<TrackInfo>),
    Chapters(Vec<ChapterInfo>),
    Ended(u64),
    Error(Error),
}

/// One BGRA frame. `bgra` is tightly packed, four bytes per pixel, top-down.
/// `generation` changes on every accepted seek.
#[derive(Debug, Clone, PartialEq)]
pub struct VideoFrame {
    pub bgra: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub pts: f64,
    pub generation: u64,
}

impl VideoFrame {
    pub fn byte_len(&self) -> usize {
        self.bgra.len()
    }
}

/// Cloneable command producer. Sends block while the bounded queue is full so
/// transport state cannot advance past a dropped command. The stop flag makes
/// a send return immediately once shutdown starts.
#[derive(Clone)]
pub struct Commands {
    requests: SyncSender<Command>,
    stop: Arc<AtomicBool>,
}

impl Commands {
    pub fn send(&self, command: Command) -> Result<(), Error> {
        if self.stop.load(Ordering::Acquire) {
            return Err(Error::new("playback worker is gone"));
        }
        self.requests
            .send(command)
            .map_err(|_| Error::new("playback worker is gone"))
    }
}

#[derive(Clone)]
struct Pool {
    buffers: Arc<Mutex<Vec<Vec<u8>>>>,
    limit: usize,
    allocations: Arc<AtomicU64>,
    recycled: Arc<AtomicU64>,
}

impl Pool {
    fn take(&self) -> Vec<u8> {
        match self
            .buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .pop()
        {
            Some(buffer) => buffer,
            None => {
                self.allocations.fetch_add(1, Ordering::Relaxed);
                Vec::new()
            }
        }
    }

    fn give(&self, buffer: Vec<u8>) {
        self.recycled.fetch_add(1, Ordering::Relaxed);
        let mut buffers = self
            .buffers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if buffers.len() < self.limit {
            buffers.push(buffer);
        }
    }

    fn stats(&self) -> PoolStats {
        PoolStats {
            allocations: self.allocations.load(Ordering::Relaxed),
            recycles: self.recycled.load(Ordering::Relaxed),
            available: self
                .buffers
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .len(),
            limit: self.limit,
        }
    }
}

/// Frame pool accounting. `allocations` counts full BGRA buffers created when
/// the pool was empty; `recycles` counts buffers returned.
#[derive(Debug, Clone, Copy, Default)]
pub struct PoolStats {
    pub allocations: u64,
    pub recycles: u64,
    pub available: usize,
    pub limit: usize,
}

/// Frame receiver with an explicit recycle step: call `recycle` after the
/// texture upload so the worker can reuse the same BGRA allocation.
pub struct FrameReceiver {
    frames: Receiver<VideoFrame>,
    pool: Pool,
}

impl FrameReceiver {
    pub fn recv(&self) -> Result<VideoFrame, RecvError> {
        self.frames.recv()
    }

    pub fn recv_timeout(&self, timeout: Duration) -> Result<VideoFrame, RecvTimeoutError> {
        self.frames.recv_timeout(timeout)
    }

    pub fn try_recv(&self) -> Result<VideoFrame, TryRecvError> {
        self.frames.try_recv()
    }

    pub fn recycle(&self, frame: VideoFrame) {
        self.pool.give(frame.bgra);
    }

    /// Return only the pixel buffer, for hosts whose frame wrapper owns the
    /// metadata separately.
    pub fn recycle_buffer(&self, bgra: Vec<u8>) {
        self.pool.give(bgra);
    }

    pub fn stats(&self) -> PoolStats {
        self.pool.stats()
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Stats {
    pub frames_sent: u64,
    pub frames_dropped: u64,
    pub errors: u64,
    pub video_pushed: u64,
    pub video_selected: u64,
    pub video_late: u64,
    pub video_superseded: u64,
    /// Media position at the end event, for wall-clock diagnostics.
    pub ended_media: f64,
    pub media_video_frames: u64,
    pub media_dropped_video: u64,
    pub media_queue_full: u64,
    /// Device callback underrun samples (0 on the headless path).
    pub audio_underruns: u64,
    pub audio_overruns: u64,
    pub audio_resyncs: u64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Timing {
    pub samples: usize,
    /// p50 of worker-side decode + convert time, in microseconds.
    pub p50_us: u64,
    /// p99 of the same measurement.
    pub p99_us: u64,
}

#[derive(Default)]
struct Counters {
    frames_sent: Arc<AtomicU64>,
    frames_dropped: AtomicU64,
    errors: AtomicU64,
    video_pushed: AtomicU64,
    video_selected: AtomicU64,
    video_late: AtomicU64,
    video_superseded: AtomicU64,
    ended_media_bits: AtomicU64,
    media_video_frames: AtomicU64,
    media_dropped_video: AtomicU64,
    media_queue_full: AtomicU64,
    audio_underruns: AtomicU64,
    audio_overruns: AtomicU64,
    audio_resyncs: AtomicU64,
    /// Bounded sample set, so a long playback cannot grow memory without limit.
    latencies: Mutex<Vec<u64>>,
}

impl Counters {
    fn record_latency(&self, elapsed: Duration) {
        let micros = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        let mut samples = self
            .latencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if samples.len() == MAX_LATENCY_SAMPLES {
            samples.remove(0);
        }
        samples.push(micros);
    }

    fn timing(&self) -> Timing {
        let samples = self
            .latencies
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if samples.is_empty() {
            return Timing::default();
        }
        let mut sorted = samples.clone();
        sorted.sort_unstable();
        let percentile = |fraction: usize| -> u64 {
            let index = sorted.len().saturating_sub(1) * fraction / 100;
            sorted[index]
        };
        Timing {
            samples: sorted.len(),
            p50_us: percentile(50),
            p99_us: percentile(99),
        }
    }
}

/// Real-time `AudioSource` adapter that runs `nova-audio`'s lock-free
/// `DspProcessor` (10-band EQ, ReplayGain/preamp, soft-knee limiter, A/V delay)
/// and adapts channel count via ITU-R BS.775 downmix if a runtime audio track
/// switch changes the stream's channel count relative to `PlaybackCore`'s
/// initialized channel count.
struct DspAudioSource<S: AudioSource> {
    inner: S,
    output_channels: usize,
    dsp_controls: Arc<DspControls>,
    dsp: DspProcessor,
    downmix: Arc<Mutex<DownmixConfig>>,
    scratch: Vec<f32>,
}

impl<S: AudioSource> DspAudioSource<S> {
    fn new(inner: S, dsp_controls: Arc<DspControls>, downmix: Arc<Mutex<DownmixConfig>>) -> Self {
        let output_channels = inner.channels().max(1);
        let sample_rate = inner.sample_rate().max(1);
        let dsp = DspProcessor::new(dsp_controls.clone(), sample_rate, output_channels);
        Self {
            inner,
            output_channels,
            dsp_controls,
            dsp,
            downmix,
            scratch: Vec::new(),
        }
    }

    fn ensure_dsp_format(&mut self, sample_rate: u32, channels: usize) {
        let rate = sample_rate.max(1);
        let ch = channels.max(1);
        if self.dsp.sample_rate() != rate || self.dsp.channels() != ch {
            self.dsp = DspProcessor::new(self.dsp_controls.clone(), rate, ch);
        }
    }
}

impl<S: AudioSource> AudioSource for DspAudioSource<S> {
    fn channels(&self) -> usize {
        self.output_channels
    }

    fn sample_rate(&self) -> u32 {
        self.inner.sample_rate()
    }

    fn speed_range(&self) -> std::ops::RangeInclusive<f64> {
        self.inner.speed_range()
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        let src_channels = self.inner.channels().max(1);
        let src_rate = self.inner.sample_rate().max(1);
        let out_ch = self.output_channels.max(1);
        let req_frames = out.len() / out_ch;
        if req_frames == 0 {
            return 0;
        }
        if src_channels == out_ch {
            let frames = self.inner.produce(out);
            if frames > 0 {
                self.ensure_dsp_format(src_rate, src_channels);
                self.dsp.process_interleaved(&mut out[..frames * out_ch]);
            }
            return frames;
        }
        // Runtime audio track switch changed channel count (e.g., 2ch -> 6ch/8ch):
        // decode into scratch, apply DSP, then adapt channels with BS.775 downmix.
        let needed = req_frames * src_channels;
        if self.scratch.len() < needed {
            self.scratch.resize(needed, 0.0);
        }
        let frames = self.inner.produce(&mut self.scratch[..needed]);
        if frames == 0 {
            return 0;
        }
        let valid = frames * src_channels;
        self.ensure_dsp_format(src_rate, src_channels);
        self.dsp.process_interleaved(&mut self.scratch[..valid]);
        let cfg = *self
            .downmix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let adapted = nova_audio::to_output_channels_with_config(
            &self.scratch[..valid],
            src_channels,
            out_ch,
            cfg,
        );
        let copy_len = adapted.len().min(frames * out_ch);
        out[..copy_len].copy_from_slice(&adapted[..copy_len]);
        copy_len / out_ch
    }

    fn set_speed(&mut self, speed: f64) {
        self.inner.set_speed(speed);
    }

    fn seek(&mut self, media_seconds: f64) {
        self.inner.seek(media_seconds);
        self.dsp.reset();
    }

    fn is_eof(&self) -> bool {
        self.inner.is_eof()
    }

    fn speed(&self) -> f64 {
        self.inner.speed()
    }
}

enum MediaBackend {
    File(MediaSource),
    Stream(StreamMedia),
}

enum VideoBackend {
    File(MediaVideoSource),
    Stream(StreamVideoSource),
}

impl MediaBackend {
    fn duration_seconds(&self) -> Option<f64> {
        match self {
            Self::File(m) => m.duration_seconds(),
            Self::Stream(m) => m.duration_seconds(),
        }
    }

    fn tracks(&self) -> Vec<MediaTrack> {
        match self {
            Self::File(m) => m.tracks(),
            Self::Stream(m) => m.tracks(),
        }
    }

    fn chapters(&self) -> Vec<MediaChapter> {
        match self {
            Self::File(m) => m.chapters(),
            Self::Stream(m) => m.chapters(),
        }
    }

    fn is_video_only(&self) -> bool {
        match self {
            Self::File(m) => m.is_video_only(),
            Self::Stream(m) => m.is_video_only(),
        }
    }

    fn is_audio_only(&self) -> bool {
        match self {
            Self::File(m) => m.is_audio_only(),
            Self::Stream(m) => m.is_audio_only(),
        }
    }

    fn clock_mode(&self) -> ClockMode {
        match self {
            Self::File(m) => m.clock_mode(),
            Self::Stream(m) => m.clock_mode(),
        }
    }

    fn selected_audio_track(&self) -> Option<u32> {
        match self {
            Self::File(m) => m.selected_audio_track(),
            Self::Stream(m) => m.selected_audio_track(),
        }
    }

    fn selected_subtitle_track(&self) -> Option<u32> {
        match self {
            Self::File(m) => m.selected_subtitle_track(),
            Self::Stream(m) => m.selected_subtitle_track(),
        }
    }

    fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        match self {
            Self::File(m) => m.selected_secondary_subtitle_track(),
            Self::Stream(m) => m.selected_secondary_subtitle_track(),
        }
    }

    fn select_audio_track(&self, id: u32) -> Result<(), MediaError> {
        match self {
            Self::File(m) => m.select_audio_track(id),
            Self::Stream(m) => m.select_audio_track(id),
        }
    }

    fn set_audio_enabled(&self, enabled: bool) -> Result<(), MediaError> {
        match self {
            Self::File(m) => m.set_audio_enabled(enabled),
            Self::Stream(m) => m.set_audio_enabled(enabled),
        }
    }

    fn select_subtitle_track(&self, id: Option<u32>) -> Result<(), MediaError> {
        match self {
            Self::File(m) => m.select_subtitle_track(id),
            Self::Stream(m) => m.select_subtitle_track(id),
        }
    }

    fn select_secondary_subtitle_track(&self, id: Option<u32>) -> Result<(), MediaError> {
        match self {
            Self::File(m) => m.select_secondary_subtitle_track(id),
            Self::Stream(m) => m.select_secondary_subtitle_track(id),
        }
    }

    fn set_ab_loop(&self, start: f64, end: f64) -> Result<AbLoop, Error> {
        match self {
            Self::File(m) => m
                .set_ab_loop(start, end)
                .map_err(|e| Error::new(e.to_string())),
            Self::Stream(m) => m.set_ab_loop(start, end),
        }
    }

    fn clear_ab_loop(&self) {
        match self {
            Self::File(m) => m.clear_ab_loop(),
            Self::Stream(m) => m.clear_ab_loop(),
        }
    }

    fn check_ab_loop(&self, position: f64) -> Option<f64> {
        match self {
            Self::File(m) => m.check_ab_loop(position),
            Self::Stream(m) => m.check_ab_loop(position),
        }
    }

    fn stats(&self) -> MediaStats {
        match self {
            Self::File(m) => m.stats(),
            Self::Stream(m) => m.stats(),
        }
    }

    fn video_fps(&self) -> Option<f64> {
        match self {
            Self::File(m) => m.video_fps(),
            Self::Stream(m) => m.video_fps(),
        }
    }

    fn cancel(&self) {
        if let Self::Stream(m) = self {
            m.cancel();
        }
    }
}

impl VideoBackend {
    fn push_until(&mut self, core: &mut PlaybackCore, max_pts: f64) -> usize {
        match self {
            Self::File(v) => v.push_until(core, max_pts),
            Self::Stream(v) => v.push_until(core, max_pts),
        }
    }

    fn step_frame_forward(&mut self) -> Result<Option<VideoFrameYuv>, Error> {
        match self {
            Self::File(v) => v
                .step_frame_forward()
                .map_err(|e| Error::new(e.to_string())),
            Self::Stream(v) => v.step_frame_forward(),
        }
    }
}

enum SourceOrigin {
    LocalPath(String),
    ByteSource {
        source: Arc<dyn ByteSource>,
        hint: Option<String>,
        is_network: bool,
    },
}

/// Shared state read by `RustPlayer` handle methods without blocking the UI on
/// the worker loop.
struct SharedControlState {
    tracks: Vec<TrackInfo>,
    selected_audio_track: Mutex<Option<u32>>,
    selected_subtitle_track: Mutex<Option<u32>>,
    selected_secondary_subtitle_track: Mutex<Option<u32>>,
    clock_mode: Mutex<ClockMode>,
    ab_loop: Mutex<Option<AbLoop>>,
    display_sync: Mutex<DisplaySyncConfig>,
    video_fps: Option<f64>,
    audio_telemetry: Mutex<AudioTelemetry>,
    audio_config: AudioConfig,
    downmix: Arc<Mutex<DownmixConfig>>,
    dsp_controls: Arc<DspControls>,
    origin: SourceOrigin,
    media_info: Option<RustMediaInfo>,
    duration: Option<f64>,
    is_video_only: bool,
    is_audio_only: bool,
}

/// Owns the worker. Dropping requests shutdown; `shutdown` also joins.
pub struct RustPlayer {
    commands: Commands,
    events: Receiver<Event>,
    frames: FrameReceiver,
    join: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    control: Arc<SharedControlState>,
    /// Set on drop/shutdown so a full command queue cannot keep the worker alive.
    stop: Arc<AtomicBool>,
    headless: bool,
}

impl RustPlayer {
    /// Open a local file and start the decode worker.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Result<Self, Error> {
        Self::open_with_options(path, config, PlayerOptions::default())
    }

    /// Open a local file with explicit audio backend (`AudioConfig`) and
    /// ITU-R BS.775 downmix (`DownmixConfig`) options.
    pub fn open_with_options(
        path: impl AsRef<Path>,
        config: Config,
        options: PlayerOptions,
    ) -> Result<Self, Error> {
        let config = config.validated()?;
        options.audio_config.buffer_policy.validate()?;
        if !config.video && !config.audio {
            return Err(Error::new(
                "cannot start playback with both audio and video disabled",
            ));
        }
        let path: PathBuf = path.as_ref().to_owned();
        let source = path
            .to_str()
            .ok_or_else(|| Error::new("media path is not valid UTF-8"))?;
        let open_opts = MediaOpenOptions {
            audio_enabled: config.audio,
            video_enabled: config.video,
        };
        let media = MediaSource::open_with_options(source, open_opts)?;
        let media_info = nova_media::probe_media_info(source).ok();
        let dsp_controls = DspControls::new_arc();
        let downmix = Arc::new(Mutex::new(options.downmix));
        let audio = Box::new(DspAudioSource::new(
            media.audio(),
            dsp_controls.clone(),
            downmix.clone(),
        )) as Box<dyn AudioSource>;
        let video = VideoBackend::File(media.video());
        Self::start_worker(
            MediaBackend::File(media),
            video,
            audio,
            dsp_controls,
            downmix,
            SourceOrigin::LocalPath(source.to_owned()),
            media_info,
            config,
            options,
        )
    }

    /// Open a remote HTTP/HTTPS or HLS (`.m3u8`) URL in pure Rust with
    /// bounded-memory buffering and strict URL redaction in all errors/logs.
    pub fn open_url(url: &str, config: Config) -> Result<Self, Error> {
        Self::open_url_with_options(
            url,
            config,
            PlayerOptions::default(),
            HttpConfig::default(),
            HlsConfig::default(),
            BufferedConfig::default(),
        )
    }

    /// Open a remote HTTP/HTTPS or HLS (`.m3u8`) URL with explicit transport,
    /// HLS, cache, and audio DSP options.
    pub fn open_url_with_options(
        url: &str,
        config: Config,
        options: PlayerOptions,
        http: HttpConfig,
        hls: HlsConfig,
        buffered: BufferedConfig,
    ) -> Result<Self, Error> {
        let (byte_source, hint) = open_url_byte_source(url, http, hls, buffered)?;
        Self::open_arc_source_inner(byte_source, hint.as_deref(), true, config, options)
    }

    /// Open an append-only growing file (such as an active torrent download).
    ///
    /// Uses `GrowingFileSource`'s built-in bounded sparse cache directly so
    /// unfinalized growing tails do not trigger oversized read-ahead stalls.
    pub fn open_growing_file(
        path: impl AsRef<Path>,
        config: Config,
        growing: GrowingConfig,
    ) -> Result<Self, Error> {
        Self::open_growing_file_with_options(path, config, PlayerOptions::default(), growing)
    }

    /// Open an append-only growing file with explicit audio options.
    pub fn open_growing_file_with_options(
        path: impl AsRef<Path>,
        config: Config,
        options: PlayerOptions,
        growing: GrowingConfig,
    ) -> Result<Self, Error> {
        let path_ref = path.as_ref();
        let hint = path_ref
            .extension()
            .and_then(|e| e.to_str())
            .map(str::to_ascii_lowercase);
        let source: Arc<dyn ByteSource> = Arc::new(GrowingFileSource::open(path_ref, growing)?);
        Self::open_arc_source_inner(source, hint.as_deref(), false, config, options)
    }

    /// Open a caller-owned [`GrowingFileSource`] handle so a downloader thread
    /// can continue appending bytes and call [`GrowingFileSource::finalize`] or
    /// [`GrowingFileSource::finalize_at`] during playback.
    pub fn open_growing_source(
        source: Arc<GrowingFileSource>,
        hint: Option<&str>,
        config: Config,
    ) -> Result<Self, Error> {
        Self::open_arc_source_inner(source, hint, false, config, PlayerOptions::default())
    }

    /// Open any shared seekable [`nova_source::ByteSource`].
    pub fn open_arc_source(
        source: Arc<dyn ByteSource>,
        hint: Option<&str>,
        config: Config,
    ) -> Result<Self, Error> {
        Self::open_arc_source_inner(source, hint, false, config, PlayerOptions::default())
    }

    /// Open any seekable pure-Rust [`nova_source::ByteSource`]
    /// (`HttpRangeSource`, `BufferedByteSource`, `GrowingFileSource`,
    /// `HlsSegmentSource`, `FileSource`, or custom in-memory source).
    pub fn open_source(
        source: Box<dyn ByteSource>,
        hint: Option<&str>,
        config: Config,
    ) -> Result<Self, Error> {
        Self::open_source_with_options(source, hint, config, PlayerOptions::default())
    }

    /// Open any seekable [`nova_source::ByteSource`] with explicit audio options.
    pub fn open_source_with_options(
        source: Box<dyn ByteSource>,
        hint: Option<&str>,
        config: Config,
        options: PlayerOptions,
    ) -> Result<Self, Error> {
        Self::open_arc_source_inner(Arc::from(source), hint, false, config, options)
    }

    fn open_arc_source_inner(
        byte_source: Arc<dyn ByteSource>,
        hint: Option<&str>,
        is_network: bool,
        config: Config,
        options: PlayerOptions,
    ) -> Result<Self, Error> {
        let config = config.validated()?;
        options.audio_config.buffer_policy.validate()?;
        if !config.video && !config.audio {
            return Err(Error::new(
                "cannot start playback with both audio and video disabled",
            ));
        }
        let open_opts = MediaOpenOptions {
            audio_enabled: config.audio,
            video_enabled: config.video,
        };
        let media = StreamMedia::open(Arc::clone(&byte_source), hint, open_opts)?;
        let media_info = nova_media::probe_media_info_arc(Arc::clone(&byte_source), hint).ok();
        let dsp_controls = DspControls::new_arc();
        let downmix = Arc::new(Mutex::new(options.downmix));
        let audio = Box::new(DspAudioSource::new(
            media.audio(),
            dsp_controls.clone(),
            downmix.clone(),
        )) as Box<dyn AudioSource>;
        let video = VideoBackend::Stream(media.video());
        Self::start_worker(
            MediaBackend::Stream(media),
            video,
            audio,
            dsp_controls,
            downmix,
            SourceOrigin::ByteSource {
                source: byte_source,
                hint: hint.map(str::to_owned),
                is_network,
            },
            media_info,
            config,
            options,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn start_worker(
        media: MediaBackend,
        video: VideoBackend,
        audio: Box<dyn AudioSource>,
        dsp_controls: Arc<DspControls>,
        downmix: Arc<Mutex<DownmixConfig>>,
        origin: SourceOrigin,
        media_info: Option<RustMediaInfo>,
        config: Config,
        options: PlayerOptions,
    ) -> Result<Self, Error> {
        let duration = media.duration_seconds();
        let tracks: Vec<TrackInfo> = media.tracks().into_iter().map(TrackInfo::from).collect();
        let chapters: Vec<ChapterInfo> = media
            .chapters()
            .into_iter()
            .map(ChapterInfo::from)
            .collect();
        let is_video_only = media.is_video_only();
        let is_audio_only = media.is_audio_only();
        let initial_clock_mode = media.clock_mode();
        let initial_audio_track = media.selected_audio_track();
        let initial_subtitle_track = media.selected_subtitle_track();
        let initial_secondary_subtitle_track = media.selected_secondary_subtitle_track();
        let video_fps = media.video_fps().or_else(|| {
            media_info
                .as_ref()
                .and_then(|i| i.primary_video())
                .and_then(|v| v.fps)
        });

        // Audio-disabled and video-only streams use the monotonic/silent clock
        // fallback without touching any audio hardware device.
        let mut core = if !config.audio || is_video_only {
            PlaybackCore::headless_with_video_limits(
                audio,
                config.period(),
                VideoQueueLimits::default(),
            )?
        } else {
            PlaybackCore::new_with_video_limits_or_headless(
                audio,
                config.period(),
                VideoQueueLimits::default(),
            )?
        };
        // One headless audio chunk moves the clock ~10.6 ms; 50 ms keeps a
        // 24 fps frame alive until its own due time instead of retiring it.
        core.set_late_drop(Duration::from_millis(50));
        let headless = core.is_headless();

        let requested_mode = options.audio_config.mode;
        let active_mode = if headless {
            AudioOutputMode::CpalFallback
        } else {
            requested_mode
        };
        let initial_telemetry = AudioTelemetry {
            backend_name: if headless {
                "headless".into()
            } else {
                active_mode.backend_name().into()
            },
            device_name: core.device_name(),
            requested_mode,
            active_mode,
            exclusive_fallback: false,
            sample_rate: core.sample_rate(),
            channels: core.channels(),
            sample_format: AudioSampleFormat::F32,
            bit_depth: AudioSampleFormat::F32.bit_depth(),
            buffer_latency_ms: f64::from(options.audio_config.buffer_policy.prefill_ms),
            underrun_count: 0,
            overrun_count: 0,
            device_recoveries: 0,
            dsp_bypassed: dsp_controls.is_effectively_bypassed(),
        };

        let (request_tx, request_rx) = sync_channel(COMMAND_CAPACITY);
        let (event_tx, event_rx) = sync_channel(EVENT_CAPACITY);
        let (frame_tx, frame_rx) = sync_channel(config.frame_capacity);
        let pool = Pool {
            buffers: Arc::new(Mutex::new(Vec::with_capacity(
                config.frame_capacity + POOL_EXTRA,
            ))),
            limit: config.frame_capacity + POOL_EXTRA,
            allocations: Arc::new(AtomicU64::new(0)),
            recycled: Arc::new(AtomicU64::new(0)),
        };
        let counters = Arc::new(Counters::default());
        let stop = Arc::new(AtomicBool::new(false));
        let control = Arc::new(SharedControlState {
            tracks: tracks.clone(),
            selected_audio_track: Mutex::new(initial_audio_track),
            selected_subtitle_track: Mutex::new(initial_subtitle_track),
            selected_secondary_subtitle_track: Mutex::new(initial_secondary_subtitle_track),
            clock_mode: Mutex::new(initial_clock_mode),
            ab_loop: Mutex::new(None),
            display_sync: Mutex::new(DisplaySyncConfig::disabled()),
            video_fps,
            audio_telemetry: Mutex::new(initial_telemetry),
            audio_config: options.audio_config,
            downmix,
            dsp_controls,
            origin,
            media_info,
            duration,
            is_video_only,
            is_audio_only,
        });

        if config.start_paused {
            emit_playback_events(&event_tx, core.command(PlaybackCommand::Pause), 0);
        }
        let _ = event_tx.try_send(Event::State(core.state()));
        if let Some(seconds) = duration.filter(|seconds| seconds.is_finite() && *seconds >= 0.0) {
            let _ = event_tx.try_send(Event::Duration(seconds));
        }
        let _ = event_tx.try_send(Event::Tracks(tracks));
        let _ = event_tx.try_send(Event::Chapters(chapters));

        let worker = Worker {
            media,
            video,
            core,
            requests: request_rx,
            events: event_tx,
            frames: frame_tx,
            video_enabled: config.video,
            generation: 0,
            pool: pool.clone(),
            counters: counters.clone(),
            control: control.clone(),
            stop: stop.clone(),
            period: config.period(),
            next_position: Instant::now() + EVENT_POSITION_INTERVAL,
            last_error: None,
            duration,
        };
        let join = thread::Builder::new()
            .name("nova-app-engine".into())
            .spawn(move || worker.run())?;

        Ok(Self {
            commands: Commands {
                requests: request_tx,
                stop: stop.clone(),
            },
            events: event_rx,
            frames: FrameReceiver {
                frames: frame_rx,
                pool,
            },
            join: Some(join),
            counters,
            control,
            stop,
            headless,
        })
    }

    pub fn commands(&self) -> Commands {
        self.commands.clone()
    }

    /// Apply a new EQ/processing config to the running feeder. The worker
    /// picks it up on its next tick; filter history is preserved.
    pub fn set_audio_dsp(&self, dsp: AudioDsp) -> Result<(), Error> {
        self.commands.send(Command::SetAudioDsp(dsp))
    }

    pub fn events(&self) -> &Receiver<Event> {
        &self.events
    }

    pub fn frames(&self) -> &FrameReceiver {
        &self.frames
    }

    /// True when `nova-audio` is using its headless output (no device).
    pub fn is_headless(&self) -> bool {
        self.headless
    }

    /// Active clock mode (`AudioMaster` vs `MonotonicWall` for video-only or
    /// audio-disabled playback).
    pub fn clock_mode(&self) -> ClockMode {
        *self
            .control
            .clock_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_video_only(&self) -> bool {
        self.control.is_video_only
    }

    pub fn is_audio_only(&self) -> bool {
        self.control.is_audio_only
    }

    /// Lock-free real-time audio DSP parameter bank (10-band graphic/parametric
    /// EQ, ReplayGain/preamp, soft-knee peak limiter, A/V audio delay offset).
    pub fn dsp_controls(&self) -> Arc<DspControls> {
        self.control.dsp_controls.clone()
    }

    /// Update ITU-R BS.775 5.1/7.1 -> 2.0 downmix parameters at runtime.
    pub fn set_downmix_config(&self, config: DownmixConfig) {
        *self
            .control
            .downmix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
    }

    pub fn downmix_config(&self) -> DownmixConfig {
        *self
            .control
            .downmix
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn audio_config(&self) -> AudioConfig {
        self.control.audio_config
    }

    /// Live snapshot of audio backend, output mode, sample rate, channels,
    /// underrun/overrun counts, and DSP bypass state.
    pub fn audio_telemetry(&self) -> AudioTelemetry {
        let mut snap = self
            .control
            .audio_telemetry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        snap.dsp_bypassed = self.control.dsp_controls.is_effectively_bypassed();
        snap
    }

    pub fn tracks(&self) -> Vec<TrackInfo> {
        self.control.tracks.clone()
    }

    pub fn selected_audio_track(&self) -> Option<u32> {
        *self
            .control
            .selected_audio_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Switch runtime audio track (`Some(id)`) or disable audio (`None`).
    pub fn select_audio_track(&self, track_id: Option<u32>) -> Result<(), Error> {
        if let Some(id) = track_id {
            if !self
                .control
                .tracks
                .iter()
                .any(|t| t.id == id && t.kind == TrackKind::Audio)
            {
                return Err(Error::new(format!("audio track {id} does not exist")));
            }
        }
        self.commands.send(Command::SelectAudioTrack(track_id))?;
        *self
            .control
            .selected_audio_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = track_id;
        *self
            .control
            .clock_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = if track_id.is_some() {
            ClockMode::AudioMaster
        } else {
            ClockMode::MonotonicWall
        };
        Ok(())
    }

    pub fn selected_subtitle_track(&self) -> Option<u32> {
        *self
            .control
            .selected_subtitle_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Select an embedded subtitle track (`Some(id)`) or disable subtitles (`None`).
    pub fn select_subtitle_track(&self, track_id: Option<u32>) -> Result<(), Error> {
        if let Some(id) = track_id {
            if !self
                .control
                .tracks
                .iter()
                .any(|t| t.id == id && t.kind == TrackKind::Subtitle)
            {
                return Err(Error::new(format!("subtitle track {id} does not exist")));
            }
        }
        self.commands.send(Command::SelectSubtitleTrack(track_id))?;
        *self
            .control
            .selected_subtitle_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = track_id;
        Ok(())
    }

    /// Active secondary embedded subtitle track selection (for dual subtitles).
    pub fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        *self
            .control
            .selected_secondary_subtitle_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Select a secondary embedded subtitle track (`Some(id)`) for dual
    /// subtitles, or `None` to disable it.
    pub fn select_secondary_subtitle_track(&self, track_id: Option<u32>) -> Result<(), Error> {
        if let Some(id) = track_id {
            if !self
                .control
                .tracks
                .iter()
                .any(|t| t.id == id && t.kind == TrackKind::Subtitle)
            {
                return Err(Error::new(format!("subtitle track {id} does not exist")));
            }
        }
        self.commands
            .send(Command::SelectSecondarySubtitleTrack(track_id))?;
        *self
            .control
            .selected_secondary_subtitle_track
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = track_id;
        Ok(())
    }

    /// Pure-Rust probed [`RustMediaInfo`] (including H.264/HEVC SPS/VUI HDR
    /// metadata) captured when this player opened.
    pub fn media_info(&self) -> Option<RustMediaInfo> {
        self.control.media_info.clone()
    }

    /// Current display-sync configuration.
    pub fn display_sync(&self) -> DisplaySyncConfig {
        *self
            .control
            .display_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Update display-sync configuration (used for MPV-style display-resample
    /// cadence calculation).
    pub fn set_display_sync(&self, config: DisplaySyncConfig) {
        *self
            .control
            .display_sync
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
    }

    /// Active display-sync micro-resample speed multiplier for this stream.
    pub fn display_sync_ratio(&self) -> f64 {
        let cfg = self.display_sync();
        let Some(fps) = self.control.video_fps else {
            return 1.0;
        };
        cfg.ratio_for_fps(fps)
    }

    /// Evaluate conditional [`AutoProfileEngine`] rules against this player's
    /// probed media metadata.
    pub fn evaluate_auto_profiles(&self, engine: &AutoProfileEngine) -> ProfileEvaluation {
        let is_network = matches!(
            self.control.origin,
            SourceOrigin::ByteSource {
                is_network: true,
                ..
            }
        );
        match self.control.media_info.as_ref() {
            Some(info) => evaluate_auto_profiles(engine, info, is_network, false),
            None => ProfileEvaluation::default(),
        }
    }

    /// Discover matching external subtitle files (`.ass`/`.ssa`/`.srt`/`.vtt`/`.sup`)
    /// next to the opened local file. Returns empty for remote/byte sources.
    pub fn discover_external_subtitles(&self) -> Vec<DiscoveredSubtitle> {
        match &self.control.origin {
            SourceOrigin::LocalPath(path) => discover_external_subtitles(Path::new(path)),
            SourceOrigin::ByteSource { .. } => Vec::new(),
        }
    }

    /// Construct a fresh pure-Rust [`SubtitleCompositor`] for dual-subtitle and
    /// HDR-scaled overlay rendering.
    pub fn new_subtitle_compositor(&self) -> SubtitleCompositor {
        SubtitleCompositor::new()
    }

    /// Extract all embedded text subtitle tracks in pure Rust without disturbing playback.
    pub fn extract_subtitles(&self) -> Result<Vec<SubtitleTrack>, Error> {
        match &self.control.origin {
            SourceOrigin::LocalPath(path) => Ok(nova_media::extract_subtitles(path)?),
            SourceOrigin::ByteSource { source, hint, .. } => {
                let session =
                    nova_media::MediaSession::open_arc_source(Arc::clone(source), hint.as_deref())?;
                Ok(session.extract_all_subtitles()?)
            }
        }
    }

    /// Extract one embedded text subtitle track by ID in pure Rust without disturbing playback.
    pub fn extract_subtitle_track(&self, track_id: u32) -> Result<SubtitleTrack, Error> {
        match &self.control.origin {
            SourceOrigin::LocalPath(path) => {
                Ok(nova_media::extract_subtitle_track(path, track_id)?)
            }
            SourceOrigin::ByteSource { source, hint, .. } => {
                let session =
                    nova_media::MediaSession::open_arc_source(Arc::clone(source), hint.as_deref())?;
                Ok(session.extract_subtitle_track(track_id)?)
            }
        }
    }

    /// Configure an A-B loop (`0.0 <= start < end`).
    pub fn set_ab_loop(&self, start: f64, end: f64) -> Result<AbLoop, Error> {
        let ab = AbLoop::new(start, end).map_err(|e| Error::new(e.to_string()))?;
        if let Some(duration) = self.control.duration {
            if duration.is_finite() && start >= duration {
                return Err(Error::new(format!(
                    "A-B loop start {start} exceeds duration {duration}"
                )));
            }
        }
        *self
            .control
            .ab_loop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ab);
        self.commands.send(Command::SetAbLoop { start, end })?;
        Ok(ab)
    }

    /// Clear the active A-B loop.
    pub fn clear_ab_loop(&self) {
        *self
            .control
            .ab_loop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let _ = self.commands.send(Command::ClearAbLoop);
    }

    pub fn ab_loop(&self) -> Option<AbLoop> {
        *self
            .control
            .ab_loop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Pause playback and advance by exactly one decoded video frame.
    pub fn step_frame_forward(&self) -> Result<(), Error> {
        self.commands.send(Command::StepFrameForward)
    }

    pub fn stats(&self) -> Stats {
        Stats {
            frames_sent: self.counters.frames_sent.load(Ordering::Relaxed),
            frames_dropped: self.counters.frames_dropped.load(Ordering::Relaxed),
            errors: self.counters.errors.load(Ordering::Relaxed),
            video_pushed: self.counters.video_pushed.load(Ordering::Relaxed),
            video_selected: self.counters.video_selected.load(Ordering::Relaxed),
            video_late: self.counters.video_late.load(Ordering::Relaxed),
            video_superseded: self.counters.video_superseded.load(Ordering::Relaxed),
            ended_media: f64::from_bits(self.counters.ended_media_bits.load(Ordering::Relaxed)),
            media_video_frames: self.counters.media_video_frames.load(Ordering::Relaxed),
            media_dropped_video: self.counters.media_dropped_video.load(Ordering::Relaxed),
            media_queue_full: self.counters.media_queue_full.load(Ordering::Relaxed),
            audio_underruns: self.counters.audio_underruns.load(Ordering::Relaxed),
            audio_overruns: self.counters.audio_overruns.load(Ordering::Relaxed),
            audio_resyncs: self.counters.audio_resyncs.load(Ordering::Relaxed),
        }
    }

    pub fn timing(&self) -> Timing {
        self.counters.timing()
    }

    /// Shared counter bumped by the worker whenever a frame is offered. Hosts
    /// use it to redraw on decoded frames instead of every compositor tick.
    pub fn frame_counter(&self) -> Arc<AtomicU64> {
        self.counters.frames_sent.clone()
    }

    /// Frame pool accounting, for hosts that recycle buffers after upload.
    pub fn pool_stats(&self) -> PoolStats {
        self.frames.stats()
    }

    /// Request shutdown off the UI thread and join the worker.
    pub fn shutdown(mut self) {
        self.stop.store(true, Ordering::Release);
        if let SourceOrigin::ByteSource { source, .. } = &self.control.origin {
            source.cancel();
        }
        let _ = self.commands.requests.send(Command::Stop);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for RustPlayer {
    fn drop(&mut self) {
        // The flag is authoritative: a full command queue must not leave a
        // worker decoding after the host dropped its handles.
        self.stop.store(true, Ordering::Release);
        if let SourceOrigin::ByteSource { source, .. } = &self.control.origin {
            source.cancel();
        }
        let _ = self.commands.requests.try_send(Command::Stop);
    }
}

struct Worker {
    media: MediaBackend,
    video: VideoBackend,
    core: PlaybackCore,
    requests: Receiver<Command>,
    events: SyncSender<Event>,
    frames: SyncSender<VideoFrame>,
    video_enabled: bool,
    /// Bumped on every accepted seek; tags positions and frames so the host
    /// can drop anything queued before the seek.
    generation: u64,
    pool: Pool,
    counters: Arc<Counters>,
    control: Arc<SharedControlState>,
    stop: Arc<AtomicBool>,
    period: Duration,
    next_position: Instant,
    /// Coalesce repeated worker errors: the event queue is bounded and one
    /// failing stage must not flood it every refresh.
    last_error: Option<String>,
    /// Container duration, used to end wall-paced playback even when a slow
    /// (debug) decoder leaves audio behind the media clock.
    duration: Option<f64>,
}

/// Longest wall interval a headless refresh may make up after a stall. A slow
/// debug decode or a busy machine can block one refresh for seconds; media
/// must still catch up to wall time, as the audio device would have played.
const MAX_CATCHUP: Duration = Duration::from_secs(5);

impl Worker {
    fn run(mut self) {
        let mut next_tick = Instant::now();
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            match self.requests.try_recv() {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return,
                Ok(command) => self.handle(command),
                Err(TryRecvError::Empty) => {}
            }

            // Headless has no audio consumer pacing the clock: feed the wall
            // time the previous refresh actually took, then sleep to the next
            // deadline. A coarse OS sleep therefore cannot slow media time.
            let playing = self.core.state() == PlaybackState::Playing;
            let step = if self.core.is_headless() && playing {
                let late = Instant::now()
                    .saturating_duration_since(next_tick)
                    .min(MAX_CATCHUP);
                self.period + late
            } else {
                self.period
            };
            let report = match self.core.run_for(step) {
                Ok(report) => report,
                Err(error) => {
                    self.error(error.to_string());
                    thread::sleep(self.period);
                    continue;
                }
            };
            if self.core.is_headless() {
                if playing {
                    // `run_for` slept the step; keep the schedule instead of
                    // rebasing it, so a sleep/decode overshoot is fed back as
                    // catch-up in the next step rather than lost.
                    next_tick += step;
                } else {
                    next_tick = Instant::now() + self.period;
                }
            }
            emit_playback_events(&self.events, report.events, self.generation);
            if let Some(counters) = report.counters {
                self.counters
                    .audio_underruns
                    .store(counters.underruns, Ordering::Relaxed);
                self.counters
                    .audio_overruns
                    .store(counters.overruns, Ordering::Relaxed);
                self.counters
                    .audio_resyncs
                    .store(counters.resyncs, Ordering::Relaxed);
                let mut telemetry = self
                    .control
                    .audio_telemetry
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                telemetry.underrun_count = counters.underruns;
                telemetry.overrun_count = counters.overruns;
                telemetry.dsp_bypassed = self.control.dsp_controls.is_effectively_bypassed();
            }

            // Enforce A-B loop wrap before EOF check so looping near the end of
            // a clip wraps smoothly back to A without prematurely ending.
            if self.core.state() == PlaybackState::Playing {
                if let Some(loop_start) = self.media.check_ab_loop(self.core.media_time()) {
                    self.perform_seek(loop_start, false);
                    emit_playback_events(
                        &self.events,
                        self.core.command(PlaybackCommand::Play),
                        self.generation,
                    );
                }
            }

            // Wall pacing reaches the container duration before a headless
            // audio source necessarily drains. End on the timeline; with no
            // declared duration, fall back to the audio EOF report.
            let should_finish = self.core.state() == PlaybackState::Playing
                && match self.duration {
                    Some(duration) => self.core.media_time() >= duration,
                    None => report.eof,
                };
            if should_finish {
                self.counters
                    .ended_media_bits
                    .store(self.core.media_time().to_bits(), Ordering::Relaxed);
                emit_playback_events(
                    &self.events,
                    self.core.command(PlaybackCommand::Finish),
                    self.generation,
                );
            }
            // #45's headless core ends at source EOF by itself; record the
            // media end for hosts/tests even when no explicit Finish ran.
            if self.core.state() == PlaybackState::Ended {
                self.counters
                    .ended_media_bits
                    .store(self.core.media_time().to_bits(), Ordering::Relaxed);
            }

            if self.video_enabled
                && self.core.state() == PlaybackState::Playing
                && !self.core.clock().paused()
            {
                let max_pts = self.core.media_time() + VIDEO_LEAD;
                let mut started = Instant::now();
                self.video.push_until(&mut self.core, max_pts);
                loop {
                    let now = Instant::now();
                    let Some(frame) = self.core.next_video_frame(now) else {
                        break;
                    };
                    // `WaitUntil` is a compositor-phase hint, not a reason to
                    // discard the only frame due at this refresh. The UI
                    // presents on its next draw, so hand it over now.
                    if matches!(
                        self.core.video_present_decision(now, &frame),
                        PresentAction::Drop
                    ) {
                        continue;
                    }
                    match self.render_and_send(frame) {
                        SendOutcome::Sent => {
                            self.counters.frames_sent.fetch_add(1, Ordering::Relaxed);
                        }
                        SendOutcome::Dropped => {
                            self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        SendOutcome::Stopped => return,
                    }
                    self.counters.record_latency(started.elapsed());
                    started = Instant::now();
                }
            }

            let video = self.core.video_counters();
            self.counters
                .video_pushed
                .store(video.pushed, Ordering::Relaxed);
            self.counters
                .video_selected
                .store(video.selected, Ordering::Relaxed);
            self.counters
                .video_late
                .store(video.late, Ordering::Relaxed);
            self.counters
                .video_superseded
                .store(video.superseded, Ordering::Relaxed);
            let media = self.media.stats();
            self.counters
                .media_video_frames
                .store(media.video_frames, Ordering::Relaxed);
            self.counters
                .media_dropped_video
                .store(media.dropped_video_frames, Ordering::Relaxed);
            self.counters
                .media_queue_full
                .store(media.queue_full, Ordering::Relaxed);

            let now = Instant::now();
            if now >= self.next_position {
                let _ = self
                    .events
                    .try_send(Event::Position(self.core.media_time(), self.generation));
                self.next_position = now + EVENT_POSITION_INTERVAL;
            }
            if !matches!(self.core.state(), PlaybackState::Playing) || report.eof {
                thread::sleep(self.period);
            }
        }
    }

    /// Count and coalesce worker errors so a failing stage cannot flood the
    /// bounded event queue at refresh rate.
    fn error(&mut self, message: impl Into<String>) {
        let message = message.into();
        self.counters.errors.fetch_add(1, Ordering::Relaxed);
        if self.last_error.as_deref() == Some(message.as_str()) {
            return;
        }
        self.last_error = Some(message.clone());
        let _ = self.events.try_send(Event::Error(Error::new(message)));
    }

    fn perform_seek(&mut self, position: f64, bump_generation: bool) {
        if !position.is_finite() {
            self.error("seek position is not finite");
            return;
        }
        if bump_generation {
            self.generation = self.generation.wrapping_add(1);
        }
        let target = position.max(0.0);
        let requested = self.core.command(PlaybackCommand::Seek(target));
        let generation = requested.iter().find_map(|event| match event {
            PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
            _ => None,
        });
        let completed = generation
            .map(|generation| self.core.command(PlaybackCommand::CompleteSeek(generation)))
            .unwrap_or_default();
        emit_playback_events(&self.events, requested, self.generation);
        emit_playback_events(&self.events, completed, self.generation);
        if generation.is_none() {
            self.error("seek was not accepted");
        } else {
            // Rebase the host's position immediately; the 10 Hz tick
            // may still be one refresh away.
            let _ = self
                .events
                .try_send(Event::Position(target, self.generation));
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Stop => {
                self.media.cancel();
            }
            Command::Play => emit_playback_events(
                &self.events,
                self.core.command(PlaybackCommand::Play),
                self.generation,
            ),
            Command::Pause => emit_playback_events(
                &self.events,
                self.core.command(PlaybackCommand::Pause),
                self.generation,
            ),
            Command::Seek(position) => self.perform_seek(position, true),
            // The WSOLA stage and the clock are updated by the same core
            // command, so audio content, media time and frame deadlines share
            // one speed. Out-of-range values keep the current speed.
            Command::SetSpeed(speed) => {
                if !speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&speed) {
                    self.error(format!(
                        "speed {speed} is outside the supported {MIN_SPEED}x..={MAX_SPEED}x range"
                    ));
                    return;
                }
                emit_playback_events(
                    &self.events,
                    self.core.command(PlaybackCommand::SetSpeed(speed)),
                    self.generation,
                );
            }
            Command::SetVolume(volume) => emit_playback_events(
                &self.events,
                self.core.command(PlaybackCommand::SetVolume(volume)),
                self.generation,
            ),
            Command::SetMute(mute) => emit_playback_events(
                &self.events,
                self.core.command(PlaybackCommand::SetMute(mute)),
                self.generation,
            ),
            Command::SelectAudioTrack(track_id) => {
                let result = match track_id {
                    Some(id) => self.media.select_audio_track(id),
                    None => self.media.set_audio_enabled(false),
                };
                match result {
                    Ok(()) => {
                        *self
                            .control
                            .selected_audio_track
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            self.media.selected_audio_track();
                        *self
                            .control
                            .clock_mode
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            self.media.clock_mode();
                    }
                    Err(error) => self.error(error.to_string()),
                }
            }
            Command::SelectSubtitleTrack(track_id) => {
                match self.media.select_subtitle_track(track_id) {
                    Ok(()) => {
                        *self
                            .control
                            .selected_subtitle_track
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            self.media.selected_subtitle_track();
                    }
                    Err(error) => self.error(error.to_string()),
                }
            }
            Command::SelectSecondarySubtitleTrack(track_id) => {
                match self.media.select_secondary_subtitle_track(track_id) {
                    Ok(()) => {
                        *self
                            .control
                            .selected_secondary_subtitle_track
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
                            self.media.selected_secondary_subtitle_track();
                    }
                    Err(error) => self.error(error.to_string()),
                }
            }
            Command::SetAbLoop { start, end } => match self.media.set_ab_loop(start, end) {
                Ok(ab) => {
                    *self
                        .control
                        .ab_loop
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(ab);
                }
                Err(error) => self.error(error.to_string()),
            },
            Command::ClearAbLoop => {
                self.media.clear_ab_loop();
                *self
                    .control
                    .ab_loop
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
            }
            Command::StepFrameForward => {
                if self.core.state() == PlaybackState::Playing {
                    emit_playback_events(
                        &self.events,
                        self.core.command(PlaybackCommand::Pause),
                        self.generation,
                    );
                }
                if !self.video_enabled {
                    return;
                }
                let next = match self.video.step_frame_forward() {
                    Ok(Some(frame)) => {
                        if let Some(loop_start) = self.media.check_ab_loop(frame.pts) {
                            self.perform_seek(loop_start, false);
                            self.video.step_frame_forward().ok().flatten()
                        } else {
                            Some(frame)
                        }
                    }
                    Ok(None) => None,
                    Err(error) => {
                        self.error(error.to_string());
                        None
                    }
                };
                if let Some(frame) = next {
                    let pts = frame.pts;
                    let _ = self.events.try_send(Event::Position(pts, self.generation));
                    match self.render_and_send(frame) {
                        SendOutcome::Sent => {
                            self.counters.frames_sent.fetch_add(1, Ordering::Relaxed);
                        }
                        SendOutcome::Dropped => {
                            self.counters.frames_dropped.fetch_add(1, Ordering::Relaxed);
                        }
                        SendOutcome::Stopped => {}
                    }
                }
            }
            Command::SetAudioDsp(dsp) => {
                self.core.command(PlaybackCommand::SetAudioDsp(dsp));
            }
        }
    }

    fn render_and_send(&mut self, frame: VideoFrameYuv) -> SendOutcome {
        let width = match u32::try_from(frame.width) {
            Ok(width) => width,
            Err(_) => return SendOutcome::Dropped,
        };
        let height = match u32::try_from(frame.height) {
            Ok(height) => height,
            Err(_) => return SendOutcome::Dropped,
        };
        let mut bgra = self.pool.take();
        if let Err(error) = yuv420p_to_bgra(&frame, &mut bgra) {
            self.error(error.to_string());
            self.pool.give(bgra);
            return SendOutcome::Dropped;
        }
        let frame = VideoFrame {
            bgra,
            width,
            height,
            pts: frame.pts,
            generation: self.generation,
        };
        match self.frames.try_send(frame) {
            Ok(()) => SendOutcome::Sent,
            Err(TrySendError::Full(frame)) => {
                self.pool.give(frame.bgra);
                SendOutcome::Dropped
            }
            Err(TrySendError::Disconnected(frame)) => {
                self.pool.give(frame.bgra);
                SendOutcome::Stopped
            }
        }
    }
}

enum SendOutcome {
    Sent,
    Dropped,
    Stopped,
}

fn emit_playback_events(events: &SyncSender<Event>, playback: Vec<PlaybackEvent>, generation: u64) {
    for event in playback {
        match event {
            PlaybackEvent::State(state) => {
                let _ = events.try_send(Event::State(state));
            }
            PlaybackEvent::Ended => {
                let _ = events.try_send(Event::Ended(generation));
            }
            PlaybackEvent::Failed(code) => {
                let _ = events.try_send(Event::Error(Error::new(format!(
                    "playback failed with code {code}"
                ))));
            }
            PlaybackEvent::SeekRequested(_, _) | PlaybackEvent::SeekCompleted => {}
        }
    }
}

/// Read the container duration without opening an audio device, renderer or
/// decode worker. Hosts use it for the resume guard.
pub fn probe_duration(path: impl AsRef<Path>) -> Result<Option<f64>, Error> {
    let path = path.as_ref();
    let source = path
        .to_str()
        .ok_or_else(|| Error::new("media path is not valid UTF-8"))?;
    let media = MediaSource::open(source)?;
    Ok(media
        .duration_seconds()
        .filter(|seconds| seconds.is_finite() && *seconds >= 0.0))
}

/// Probe full container, track, chapter, and H.264/HEVC SPS/VUI HDR metadata
/// from a local file in pure Rust (zero `ffprobe`).
pub fn probe_media_info(path: impl AsRef<Path>) -> Result<RustMediaInfo, Error> {
    let path = path.as_ref();
    let source = path
        .to_str()
        .ok_or_else(|| Error::new("media path is not valid UTF-8"))?;
    Ok(nova_media::probe_media_info(source)?)
}

/// Probe full container, track, chapter, and H.264/HEVC SPS/VUI HDR metadata
/// from any seekable [`ByteSource`] in pure Rust.
pub fn probe_media_info_source(
    source: Box<dyn ByteSource>,
    hint: Option<&str>,
) -> Result<RustMediaInfo, Error> {
    Ok(nova_media::probe_media_info_source(source, hint)?)
}

/// Probe full metadata from a remote HTTP/HTTPS or HLS (`.m3u8`) URL in pure
/// Rust with strict URL redaction in all errors.
pub fn probe_media_info_url(url: &str) -> Result<RustMediaInfo, Error> {
    let (byte_source, hint) = open_url_byte_source(
        url,
        HttpConfig::default(),
        HlsConfig::default(),
        BufferedConfig::default(),
    )?;
    let label = redact_url(url);
    nova_media::probe_media_info_arc(byte_source, hint.as_deref())
        .map_err(|e| Error::new(format!("probe {label}: {e}")))
}

/// Build an [`AutoProfileEngine`] [`MediaContext`] from pure-Rust
/// [`RustMediaInfo`].
pub fn media_context_from_info(
    info: &RustMediaInfo,
    is_network: bool,
    on_battery: bool,
) -> MediaContext {
    let video = info.primary_video();
    let audio = info.primary_audio();
    MediaContext {
        width: video.and_then(|v| v.width).unwrap_or(0),
        height: video.and_then(|v| v.height).unwrap_or(0),
        fps: video.and_then(|v| v.fps).unwrap_or(0.0),
        is_hdr: info.has_hdr(),
        bit_depth: video.and_then(|v| v.bit_depth).unwrap_or(8),
        codec: video.map(|v| v.codec.clone()).unwrap_or_default(),
        audio_channels: audio
            .and_then(|a| a.channels)
            .map(|c| c.min(u16::from(u8::MAX)) as u8)
            .unwrap_or(2),
        file_ext: info.container_format.clone(),
        is_network,
        on_battery,
    }
}

/// Evaluate [`AutoProfileEngine`] rules directly against pure-Rust
/// [`RustMediaInfo`].
pub fn evaluate_auto_profiles(
    engine: &AutoProfileEngine,
    info: &RustMediaInfo,
    is_network: bool,
    on_battery: bool,
) -> ProfileEvaluation {
    let ctx = media_context_from_info(info, is_network, on_battery);
    engine.evaluate(&ctx)
}

/// Extract a container extension hint from a URL path without reading query
/// parameters or fragments (never returns secrets).
pub fn url_container_hint(url: &str) -> Option<String> {
    url_extension_hint(url)
}

/// Decode one BGRA frame from a local file at `timestamp`, without an audio
/// device, renderer or subprocess. Thumbnail callers use this instead of an
/// FFmpeg extraction command.
pub fn extract_frame(path: impl AsRef<Path>, timestamp: f64) -> Result<VideoFrame, Error> {
    let path = path.as_ref();
    let source = path
        .to_str()
        .ok_or_else(|| Error::new("media path is not valid UTF-8"))?;
    let media = MediaSource::open(source)?;
    let rotation = media.rotation();
    media.seek(timestamp);
    let mut video = media.video();
    let frame = video
        .next_frame()
        .map_err(|error| Error::new(error.to_string()))?
        .ok_or_else(|| Error::new("no decodable video frame at the requested timestamp"))?;
    let mut bgra = Vec::new();
    yuv420p_to_bgra(&frame, &mut bgra)?;
    let (bgra, width, height) = rotate_bgra(&bgra, frame.width, frame.height, rotation)
        .ok_or_else(|| Error::new("video frame is too large to rotate"))?;
    let width = u32::try_from(width)
        .map_err(|_| Error::new("video frame width is too large for a thumbnail"))?;
    let height = u32::try_from(height)
        .map_err(|_| Error::new("video frame height is too large for a thumbnail"))?;
    Ok(VideoFrame {
        bgra,
        width,
        height,
        pts: timestamp,
        generation: 0,
    })
}

/// Rotate tightly packed BGRA pixels by a container display rotation. This is
/// only for one-shot thumbnails; the live player keeps its own frame path.
fn rotate_bgra(
    input: &[u8],
    width: usize,
    height: usize,
    degrees: i32,
) -> Option<(Vec<u8>, usize, usize)> {
    let turn = degrees.rem_euclid(360);
    if turn == 0 {
        return Some((input.to_vec(), width, height));
    }
    let pixels = width.checked_mul(height)?;
    if input.len() < pixels.saturating_mul(4) {
        return None;
    }
    let quarter = turn == 90 || turn == 270;
    let (out_width, out_height) = if quarter {
        (height, width)
    } else {
        (width, height)
    };
    let mut out = vec![0u8; pixels.checked_mul(4)?];
    for y in 0..height {
        for x in 0..width {
            let from = (y * width + x) * 4;
            let (dx, dy) = match turn {
                90 => (height - 1 - y, x),
                180 => (width - 1 - x, height - 1 - y),
                270 => (y, width - 1 - x),
                _ => unreachable!(),
            };
            let to = (dy * out_width + dx) * 4;
            out[to..to + 4].copy_from_slice(&input[from..from + 4]);
        }
    }
    Some((out, out_width, out_height))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Limited-range BT.709 luma/chroma for the five check colors.
    fn solid(yuv: [u8; 3], width: usize, height: usize) -> VideoFrameYuv {
        let chroma = width.div_ceil(2) * height.div_ceil(2);
        VideoFrameYuv {
            y: vec![yuv[0]; width * height],
            u: vec![yuv[1]; chroma],
            v: vec![yuv[2]; chroma],
            width,
            height,
            stride: width,
            pts: 0.0,
        }
    }

    fn assert_pixel(out: &[u8], pixel: usize, expected: [u8; 3]) {
        let base = pixel * 4;
        for (channel, want) in expected.iter().enumerate() {
            assert!(
                out[base + channel].abs_diff(*want) <= 3,
                "pixel {pixel} channel {channel}: expected {want}, got {}",
                out[base + channel]
            );
        }
        assert_eq!(out[base + 3], 255, "alpha must be opaque");
    }

    #[test]
    fn known_bt709_colors_convert_to_bgra() {
        let mut out = Vec::new();
        for (yuv, bgra) in [
            ([16, 128, 128], [0, 0, 0]),
            ([235, 128, 128], [255, 255, 255]),
            ([63, 102, 240], [0, 0, 255]),
            ([173, 42, 26], [0, 255, 0]),
            ([32, 240, 118], [255, 0, 0]),
        ] {
            let frame = solid(yuv, 2, 2);
            yuv420p_to_bgra(&frame, &mut out).expect("conversion");
            assert_eq!(out.len(), 16);
            assert_pixel(&out, 0, bgra);
            assert_pixel(&out, 3, bgra);
        }
    }

    #[test]
    fn odd_dimensions_reuse_the_output_buffer_and_keep_exact_length() {
        let frame = solid([32, 240, 118], 5, 3);
        let mut out = vec![7u8; 1024];
        yuv420p_to_bgra(&frame, &mut out).expect("conversion");
        assert_eq!(out.len(), 5 * 3 * 4);
        for pixel in 0..15 {
            assert_pixel(&out, pixel, [255, 0, 0]);
        }
        // A second frame fully overwrites the reused allocation.
        yuv420p_to_bgra(&solid([235, 128, 128], 5, 3), &mut out).expect("conversion");
        assert_eq!(out.len(), 60);
        for pixel in 0..15 {
            assert_pixel(&out, pixel, [255, 255, 255]);
        }
    }

    #[test]
    fn padded_luma_stride_and_chroma_subsampling_are_correct() {
        let (width, height, stride) = (4usize, 4usize, 8usize);
        let mut y = vec![16u8; stride * height];
        for row in 0..height {
            y[row * stride..row * stride + width].fill(235);
        }
        let frame = VideoFrameYuv {
            y,
            u: vec![128; 2 * 2],
            v: vec![128; 2 * 2],
            width,
            height,
            stride,
            pts: 0.0,
        };
        let mut out = Vec::new();
        yuv420p_to_bgra(&frame, &mut out).expect("conversion");
        assert_eq!(out.len(), width * height * 4);
        for pixel in 0..width * height {
            assert_pixel(&out, pixel, [255, 255, 255]);
        }
    }

    #[test]
    fn invalid_planes_return_errors_without_panicking() {
        let frame = solid([16, 128, 128], 2, 2);
        let mut out = Vec::new();
        assert!(convert_yuv420p_bgra(0, 2, 0, &frame.y, &frame.u, &frame.v, &mut out).is_err());
        assert!(convert_yuv420p_bgra(2, 0, 2, &frame.y, &frame.u, &frame.v, &mut out).is_err());
        assert!(convert_yuv420p_bgra(2, 2, 1, &frame.y, &frame.u, &frame.v, &mut out).is_err());
        assert!(
            convert_yuv420p_bgra(2, 2, 2, &frame.y[..3], &frame.u, &frame.v, &mut out).is_err()
        );
        assert!(
            convert_yuv420p_bgra(2, 2, 2, &frame.y, &frame.u[..0], &frame.v, &mut out).is_err()
        );
        assert!(
            convert_yuv420p_bgra(2, 2, 2, &frame.y, &frame.u, &frame.v[..0], &mut out).is_err()
        );
        assert!(convert_yuv420p_bgra(
            usize::MAX,
            usize::MAX,
            usize::MAX,
            &frame.y,
            &frame.u,
            &frame.v,
            &mut out,
        )
        .is_err());
    }

    #[test]
    fn pixel_cap_rejects_oversized_frames_before_allocating() {
        let y = [16u8; 4];
        let uv = [128u8; 1];
        let mut out = Vec::new();
        // 4096 * 4098 exceeds 16M; the planes are tiny so only the cap can reject it.
        let error = convert_yuv420p_bgra(4096, 4098, 4096, &y, &uv, &uv, &mut out).unwrap_err();
        assert!(error.to_string().contains("16M"), "{error}");
        assert!(out.is_empty(), "output was allocated before the pixel cap");
        // Exactly 16M is not over the cap: the short planes are the error.
        let error = convert_yuv420p_bgra(4096, 4096, 4096, &y, &uv, &uv, &mut out).unwrap_err();
        assert!(!error.to_string().contains("16M"), "{error}");
    }

    #[test]
    fn bilinear_chroma_blends_across_block_boundaries() {
        let blue = |width, height, u: Vec<u8>, v: Vec<u8>| -> Vec<u8> {
            let y = vec![128u8; width * height];
            let mut out = Vec::new();
            yuv420p_to_bgra(
                &VideoFrameYuv {
                    y,
                    u,
                    v,
                    width,
                    height,
                    stride: width,
                    pts: 0.0,
                },
                &mut out,
            )
            .expect("conversion");
            out.as_chunks::<4>()
                .0
                .iter()
                .map(|pixel| pixel[0])
                .collect()
        };

        // Horizontal: a chroma step is spread over four luma pixels. Nearest
        // chroma would make pixels 0 and 1 identical.
        let row = blue(4, 2, vec![128, 240], vec![128; 2]);
        assert!(
            row[0] < row[1] && row[1] < row[2] && row[2] <= row[3],
            "horizontal chroma edge was not interpolated: {row:?}"
        );
        assert!(row[1] > row[0] + 20, "chroma looks nearest: {row:?}");

        // Vertical: the two chroma rows blend into the middle luma rows.
        let column = blue(2, 4, vec![128, 240, 240, 128], vec![128; 4]);
        let left = [column[0], column[2], column[4], column[6]];
        assert!(
            left[0] < left[1] && left[1] < left[2] && left[2] <= left[3],
            "vertical chroma edge was not interpolated: {left:?}"
        );

        // A frame wide enough for the SIMD path: the left edge must clamp to
        // chroma texel 0, and the next two pixels interpolate the step.
        let mut wide_u = vec![128u8; 16];
        wide_u[1..].fill(240);
        let wide = blue(32, 2, wide_u, vec![128; 16]);
        assert!(
            (125..=133).contains(&wide[0]),
            "leftmost pixel did not clamp: {}",
            wide[0]
        );
        assert!(
            wide[0] < wide[1] && wide[1] < wide[2] && wide[2] <= wide[3],
            "SIMD chroma edge was not interpolated: {:?}",
            &wide[..4]
        );
        assert_eq!(wide[31], wide[3]);
    }

    fn benchmark_conversion(label: &str, width: usize, height: usize) {
        let frame = solid([235, 128, 128], width, height);
        let mut out = Vec::with_capacity(width * height * 4);
        for _ in 0..3 {
            yuv420p_to_bgra(&frame, &mut out).expect("conversion");
        }
        let mut micros = Vec::with_capacity(30);
        for _ in 0..30 {
            let started = Instant::now();
            yuv420p_to_bgra(&frame, &mut out).expect("conversion");
            micros.push(started.elapsed().as_micros() as u64);
        }
        let total: u64 = micros.iter().sum();
        micros.sort_unstable();
        let p50 = micros[micros.len() / 2];
        let p99 = micros[micros.len() * 99 / 100];
        let bytes = (width * height * 4) as f64;
        let throughput = (30.0 * bytes) / (total as f64 / 1_000_000.0) / 1e6;
        // Report only: timing depends on the machine and current load.
        eprintln!("yuv420p->bgra {label}: p50 {p50}us p99 {p99}us throughput {throughput:.1} MB/s");
    }

    #[test]
    #[ignore = "manual conversion benchmark"]
    fn benchmark_1080p_conversion() {
        benchmark_conversion("1920x1080", 1920, 1080);
    }

    #[test]
    #[ignore = "manual conversion benchmark"]
    fn benchmark_4k_conversion() {
        benchmark_conversion("3840x2160", 3840, 2160);
    }

    #[test]
    fn config_rejects_zero_refresh_and_capacity() {
        assert!(Config {
            refresh_hz: 0,
            ..Config::default()
        }
        .validated()
        .is_err());
        assert!(Config {
            frame_capacity: 0,
            ..Config::default()
        }
        .validated()
        .is_err());
        assert!(Config {
            refresh_hz: 240,
            frame_capacity: 3,
            ..Config::default()
        }
        .validated()
        .is_ok());
        assert_eq!(
            Config::default().period(),
            Duration::from_secs_f64(1.0 / 60.0)
        );
    }

    #[test]
    fn full_command_queue_blocks_until_the_worker_drains() {
        let (requests, receiver) = sync_channel(1);
        let stop = Arc::new(AtomicBool::new(false));
        let commands = Commands {
            requests,
            stop: stop.clone(),
        };
        commands.send(Command::Pause).expect("first command fits");

        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let blocked = commands.clone();
        let worker = thread::spawn(move || {
            let _ = done_tx.send(blocked.send(Command::Play).is_ok());
        });
        assert!(
            done_rx.recv_timeout(Duration::from_millis(50)).is_err(),
            "send must block while the queue is full"
        );
        assert_eq!(receiver.recv().unwrap(), Command::Pause);
        assert!(done_rx.recv_timeout(Duration::from_secs(1)).unwrap());
        worker.join().unwrap();

        stop.store(true, Ordering::Release);
        assert!(
            commands.send(Command::Stop).is_err(),
            "a stopped worker must reject immediately"
        );

        let (full_tx, _held) = sync_channel(1);
        let full_stop = Arc::new(AtomicBool::new(false));
        let full = Commands {
            requests: full_tx,
            stop: full_stop.clone(),
        };
        full.send(Command::Pause).expect("fill the queue");
        full_stop.store(true, Ordering::Release);
        assert!(
            full.send(Command::Stop).is_err(),
            "stop must not block on a full queue"
        );
    }

    #[test]
    fn rotate_bgra_turns_thumbnail_pixels_clockwise() {
        // 2x3 source: column 0 red, column 1 blue. A 90-degree display turn
        // makes the first destination row all red.
        let mut input = Vec::new();
        for _ in 0..3 {
            input.extend_from_slice(&[0, 0, 255, 255]);
            input.extend_from_slice(&[255, 0, 0, 255]);
        }
        let (out, width, height) = rotate_bgra(&input, 2, 3, 90).expect("rotate 90");
        assert_eq!((width, height), (3, 2));
        for x in 0..3 {
            assert_eq!(&out[x * 4..x * 4 + 4], &[0, 0, 255, 255]);
            assert_eq!(&out[(3 + x) * 4..(3 + x) * 4 + 4], &[255, 0, 0, 255]);
        }
        let (back, w, h) = rotate_bgra(&out, width, height, 270).expect("rotate back");
        assert_eq!((w, h), (2, 3));
        assert_eq!(back, input);
    }
}
