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
//! No FFmpeg, mpv, window, surface or display handle is involved. `NOVA_MUTE=1`
//! selects `nova-audio`'s headless output; otherwise the device path is used.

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

use nova_media::{MediaChapter, MediaError, Track as MediaTrack, TrackKind as MediaTrackKind};
use nova_media_playback::{MediaSource, MediaVideoSource};
use nova_playback::{
    AudioError, AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PlaybackState,
    PresentAction, VideoFrame as VideoFrameYuv, VideoQueueLimits,
};

const COMMAND_CAPACITY: usize = 16;
const EVENT_CAPACITY: usize = 256;
const EVENT_POSITION_INTERVAL: Duration = Duration::from_millis(100);
const VIDEO_LEAD: f64 = 0.05;
const POOL_EXTRA: usize = 4;
const MAX_LATENCY_SAMPLES: usize = 4096;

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

impl From<TrySendError<Command>> for Error {
    fn from(error: TrySendError<Command>) -> Self {
        match error {
            TrySendError::Full(command) => Self::new(format!("command queue full: {command:?}")),
            TrySendError::Disconnected(_) => Self::new("playback worker is gone"),
        }
    }
}

/// Convert one YUV420p frame into tightly packed, top-down BGRA8 (four bytes
/// per pixel, alpha 255). Chroma is sampled once per 2x2 luma block and shared
/// by its pixels; BT.709 limited-range coefficients are fixed-point (1/1024).
/// Odd dimensions use a ceil-half chroma grid. `out` is resized to exactly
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
/// `width.div_ceil(2)` bytes per row.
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

    out.clear();
    out.try_reserve_exact(needed)
        .map_err(|error| Error::new(error.to_string()))?;
    out.resize(needed, 0);

    for block_row in 0..uv_height {
        let chroma_row = block_row * uv_width;
        for block_col in 0..uv_width {
            let cb = i32::from(u[chroma_row + block_col]) - 128;
            let cr = i32::from(v[chroma_row + block_col]) - 128;
            // Coefficients fold in 255/224 chroma normalization and the
            // 1024 fixed-point scale, matching the BT.709 limited shader.
            let cb_g = -cb * 218;
            let cr_g = -cr * 546;
            let cr_r = cr * 1835;
            let cb_b = cb * 2163;
            for row in [block_row * 2, block_row * 2 + 1] {
                if row >= height {
                    continue;
                }
                let y_row = row * stride;
                for col in [block_col * 2, block_col * 2 + 1] {
                    if col >= width {
                        continue;
                    }
                    let base = (i32::from(y[y_row + col]) - 16) * 1192;
                    let index = (row * width + col) * 4;
                    out[index] = clamp_byte((base + cb_b + 512) >> 10);
                    out[index + 1] = clamp_byte((base + cb_g + cr_g + 512) >> 10);
                    out[index + 2] = clamp_byte((base + cr_r + 512) >> 10);
                    out[index + 3] = 255;
                }
            }
        }
    }
    Ok(())
}

#[inline]
fn clamp_byte(value: i32) -> u8 {
    value.clamp(0, 255) as u8
}

/// Explicit worker settings. 240/180 Hz are the supported high-refresh values;
/// 60 Hz is the ordinary default. `audio` is required by the master clock;
/// disabling it returns an explicit error so the host can choose FFmpeg.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    pub refresh_hz: u32,
    pub frame_capacity: usize,
    pub start_paused: bool,
    pub video: bool,
    pub audio: bool,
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
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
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
            width: track.width,
            height: track.height,
            sample_rate: track.sample_rate,
            channels: track.channels,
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

/// Owns the worker. Dropping requests shutdown; `shutdown` also joins.
pub struct RustPlayer {
    commands: Commands,
    events: Receiver<Event>,
    frames: FrameReceiver,
    join: Option<JoinHandle<()>>,
    counters: Arc<Counters>,
    /// Set on drop/shutdown so a full command queue cannot keep the worker alive.
    stop: Arc<AtomicBool>,
    headless: bool,
}

impl RustPlayer {
    /// Open a local file and start the decode worker.
    pub fn open(path: impl AsRef<Path>, config: Config) -> Result<Self, Error> {
        let config = config.validated()?;
        if !config.audio {
            return Err(Error::new(
                "the Rust engine needs the audio clock; audio-disabled playback stays on FFmpeg",
            ));
        }
        let path: PathBuf = path.as_ref().to_owned();
        let source = path
            .to_str()
            .ok_or_else(|| Error::new("media path is not valid UTF-8"))?;
        let media = MediaSource::open(source)?;
        let duration = media.duration_seconds();
        let tracks: Vec<TrackInfo> = media.tracks().into_iter().map(TrackInfo::from).collect();
        let chapters: Vec<ChapterInfo> = media
            .chapters()
            .into_iter()
            .map(ChapterInfo::from)
            .collect();
        let audio = Box::new(media.audio()) as Box<dyn AudioSource>;
        let video = media.video();
        let mut core = PlaybackCore::new_with_video_limits_or_headless(
            audio,
            config.period(),
            VideoQueueLimits::default(),
        )?;
        // One headless audio chunk moves the clock ~10.6 ms; 50 ms keeps a
        // 24 fps frame alive until its own due time instead of retiring it.
        core.set_late_drop(Duration::from_millis(50));
        let headless = core.is_headless();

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
            stop,
            headless,
        })
    }

    pub fn commands(&self) -> Commands {
        self.commands.clone()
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
        let _ = self.commands.requests.try_send(Command::Stop);
    }
}

struct Worker {
    media: MediaSource,
    video: MediaVideoSource,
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

impl Worker {
    fn run(mut self) {
        loop {
            if self.stop.load(Ordering::Acquire) {
                return;
            }
            match self.requests.try_recv() {
                Ok(Command::Stop) | Err(TryRecvError::Disconnected) => return,
                Ok(command) => self.handle(command),
                Err(TryRecvError::Empty) => {}
            }

            let report = match self.core.run_for(self.period) {
                Ok(report) => report,
                Err(error) => {
                    self.error(error.to_string());
                    thread::sleep(self.period);
                    continue;
                }
            };
            emit_playback_events(&self.events, report.events, self.generation);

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

    fn handle(&mut self, command: Command) {
        match command {
            Command::Stop => {}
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
            Command::Seek(position) => {
                if !position.is_finite() {
                    self.error("seek position is not finite");
                    return;
                }
                self.generation = self.generation.wrapping_add(1);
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
            // MediaAudioSource has no tempo path. Applying speed to the clock
            // alone would leave audio at 1x, so reject it explicitly instead
            // of silently desynchronising.
            Command::SetSpeed(speed) => {
                if (speed - 1.0).abs() > 1e-6 {
                    self.error(
                        "audio tempo change is not supported; keeping 1x to avoid A/V desync",
                    );
                }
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
    #[ignore = "manual 1080p conversion benchmark"]
    fn benchmark_1080p_conversion() {
        let (width, height) = (1920usize, 1080usize);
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
        eprintln!(
            "yuv420p->bgra 1920x1080: p50 {p50}us p99 {p99}us throughput {throughput:.1} MB/s"
        );
        if !cfg!(debug_assertions) {
            assert!(p50 < 41_667, "1080p24 frame budget missed: p50 {p50}us");
        }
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
}
