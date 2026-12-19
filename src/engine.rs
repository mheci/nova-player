//! Native playback engine: a Rust path for supported local files and an FFmpeg
//! subprocess path for remote URLs and the named parity gaps.
//! Video frames are decoded to BGRA and streamed over a channel; audio is decoded
//! to f32 PCM and fed to a rodio sink. Playlist, seeking, speed, pause, volume,
//! loop and option mapping are reimplemented here in Rust.
//!
//! Video frames carry PTS from the decoder (`showinfo`) and are presented
//! against the played-sample audio clock when audio exists, or a wall-clock
//! PTS clock otherwise. Without PTS (for example a filter that hides them),
//! pacing falls back to the probed frame rate.
//!
//! The display's current refresh sets the pre-present lead, the late-frame
//! window and the maximum target frame rate. Presentation itself stays on the
//! content cadence, so a VRR panel can follow the source instead of the panel
//! being used as a metronome.

use std::collections::VecDeque;
use std::fs;
use std::io::{self, BufRead, BufReader, Read};
use std::num::NonZero;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{channel, sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use ffmpeg_sidecar::child::FfmpegChild;
use ffmpeg_sidecar::command::FfmpegCommand;
use nova_app_engine::{
    AudioDsp, ChapterInfo as RustChapterInfo, Command as RustCommand, Config as RustConfig,
    Event as RustEvent, RustPlayer, TrackInfo as RustTrackInfo, TrackKind as RustTrackKind,
    MAX_SPEED, MIN_SPEED,
};

use crate::clock::{
    frame_action, samples_to_media, FrameAction, PlaybackClock, PACE_CHECK, STARTUP_PREROLL,
};
use crate::display::{self, SmoothMotion};
use crate::probe::{
    check_ffmpeg, classify_source, ffmpeg_available as ffmpeg_tools_available, normalize_source,
    probe_checked_ffprobe, redact_urls_in_text, source_display, ChapterInfo, MediaInfo,
    NormalizedSource, ProbeError, ProbeErrorKind, SourceProtocol, TrackInfo,
};

pub const AUDIO_RATE: u32 = 48_000;
pub const AUDIO_CHANNELS: u16 = 2;
/// Keep at most this many decoded audio chunks queued (~0.34 s): low latency, still
/// immune to scheduling hitches.
const AUDIO_QUEUE_LIMIT: usize = 8;
/// The native path copies every decoded frame through a BGRA pipe and a UI
/// texture upload. Capping the height keeps 4K sources real-time; the native
/// backend is the full-resolution path.
const NATIVE_MAX_HEIGHT: u32 = 1080;
const MAX_FRAME_BYTES: usize = 512 * 1024 * 1024;
const PIPELINE_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const PIPELINE_EXIT_GRACE: Duration = Duration::from_secs(5);
const AUDIO_DRAIN_TIMEOUT: Duration = Duration::from_secs(5);
const CHILD_TERMINATE_TIMEOUT: Duration = Duration::from_millis(500);
const READER_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(500);
const MAX_ERROR_BYTES: usize = 8192;

/// Headless test/QA runs set NOVA_MUTE so native audio never reaches the device.
fn headless_muted() -> bool {
    std::env::var_os("NOVA_MUTE").is_some()
}

/// The Rust audio path supports WSOLA tempo in this range; the FFmpeg path
/// keeps its wider 0.05x-16x atempo support.
fn clamp_rust_speed(speed: f32) -> f32 {
    if speed.is_finite() {
        speed.clamp(MIN_SPEED as f32, MAX_SPEED as f32)
    } else {
        1.0
    }
}

/// `NOVA_ENGINE=ffmpeg`/`0` forces FFmpeg, `rust` forces Rust for local files,
/// and `auto` allows the FFmpeg fallback when Rust cannot open. Unset means the
/// Rust backend for supported local files.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum EnginePreference {
    Default,
    Rust,
    RustWithFallback,
    Ffmpeg,
}

fn engine_preference(engine: Option<&str>) -> EnginePreference {
    match engine
        .map(str::trim)
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("ffmpeg") | Some("0") => EnginePreference::Ffmpeg,
        Some("rust") => EnginePreference::Rust,
        Some("auto") => EnginePreference::RustWithFallback,
        _ => EnginePreference::Default,
    }
}

/// Local sessions still served by FFmpeg until the Rust path reaches parity.
/// Remove an entry only when nova-app-engine supports it end to end.
pub const FFMPEG_GAPS: &[&str] = &[];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum BackendChoice {
    Rust,
    Ffmpeg { gap: Option<&'static str> },
}

impl BackendChoice {
    fn is_rust(self) -> bool {
        matches!(self, Self::Rust)
    }
}

fn select_backend(engine: Option<&str>, path: &Path, _audio: bool) -> BackendChoice {
    if classify_source(path) != SourceProtocol::Local {
        return BackendChoice::Ffmpeg { gap: None };
    }
    match engine_preference(engine) {
        EnginePreference::Ffmpeg => BackendChoice::Ffmpeg { gap: None },
        EnginePreference::Rust | EnginePreference::Default | EnginePreference::RustWithFallback => {
            BackendChoice::Rust
        }
    }
}

/// Explicit `NOVA_ENGINE=auto` allows an FFmpeg retry when Rust cannot open a
/// local file. The default and `rust` return the Rust error instead.
fn ffmpeg_fallback_allowed(engine: Option<&str>) -> bool {
    engine_preference(engine) == EnginePreference::RustWithFallback
}

/// Effective decision for a session, including the audio gap.
pub(crate) fn rust_backend_selected_for(path: &Path, audio: bool) -> bool {
    select_backend(std::env::var("NOVA_ENGINE").ok().as_deref(), path, audio).is_rust()
}

pub(crate) fn local_backend_label(engine: Option<&str>) -> &'static str {
    if engine_preference(engine) == EnginePreference::Ffmpeg {
        "native (FFmpeg)"
    } else {
        "native (Rust for local files; FFmpeg for remote and unsupported)"
    }
}

/// True when the effective local choice is the built-in Rust engine. An
/// explicit `NOVA_ENGINE=ffmpeg` opt-out makes the native choice unavailable.
pub(crate) fn rust_local_available(engine: Option<&str>) -> bool {
    engine_preference(engine) != EnginePreference::Ffmpeg
}

/// Host-facing notices for features the Rust backend cannot do yet.
pub const RUST_SPEED_NOTICE: &str =
    "Playback speed on the Rust engine is limited to 0.5x-2x; using the nearest supported speed.";
pub const RUST_SMOOTH_MOTION_NOTICE: &str =
    "Motion smoothing is not available on the Rust engine; using off.";
const MAX_SUBTITLE_ASSET_BYTES: u64 = 20 * 1024 * 1024;
const SUBTITLE_EXTRACT_TIMEOUT: Duration = Duration::from_secs(30);
const ENGINE_COMMAND_CAPACITY: usize = 16;
/// PTS values are queued alongside decoded frames; capacity bounds memory while
/// still absorbing stderr/stdout scheduling jitter.
const PTS_QUEUE_CAPACITY: usize = 256;
/// If played samples stop for this long, pacing falls back to the PTS clock
/// rather than freezing video forever, and a recoverable underrun is reported.
const AUDIO_UNDERRUN_LIMIT: Duration = Duration::from_millis(400);
const AUDIO_CLOCK_POLL: Duration = Duration::from_millis(10);
static NEXT_ENGINE_ID: AtomicU64 = AtomicU64::new(0);

pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

/// Decoder-affecting options. Settings re-applies them and relies on the next
/// speed call to respawn ffmpeg; snapshot them so only real changes restart.
#[derive(PartialEq)]
struct SpawnConfig {
    hwdec: bool,
    video: bool,
    audio: bool,
    audio_track: Option<u32>,
    video_filters: Vec<String>,
    audio_filters: Vec<String>,
    extra_args: Vec<String>,
    smooth_motion: SmoothMotion,
}

#[derive(Debug, Clone, Copy)]
pub struct EngineConfig {
    pub hwdec: bool,
    pub video: bool,
    pub audio: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        EngineConfig {
            hwdec: true,
            video: true,
            audio: true,
        }
    }
}

/// Track selection uses absolute FFmpeg stream indices from `MediaInfo`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackSelection {
    Auto,
    Disabled,
    Stream(u32),
}

/// Map a UI track id to an engine selection. The Off row passes `None`, which
/// must disable the stream rather than fall back to automatic selection.
pub fn track_selection_from_id(id: Option<i64>) -> TrackSelection {
    match id {
        None => TrackSelection::Disabled,
        Some(index) => TrackSelection::Stream(index as u32),
    }
}

impl TrackSelection {
    fn from_stream_index(index: Option<u32>) -> Self {
        match index {
            None => Self::Auto,
            Some(u32::MAX) => Self::Disabled,
            Some(index) => Self::Stream(index),
        }
    }
}

/// Backend-neutral commands executed by the native engine thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineCommand {
    SelectAudioTrack(TrackSelection),
    SelectSubtitleTrack(TrackSelection),
    /// Index into `MediaInfo::chapters`, sorted by start time.
    SeekChapter(usize),
    NextChapter,
    PreviousChapter,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChapterState {
    pub current: Option<usize>,
    pub next: Option<usize>,
    pub previous: Option<usize>,
}

#[derive(Debug, Clone)]
pub enum EngineReply {
    Command {
        generation: u64,
        result: Result<(), EngineError>,
    },
    MediaChanged {
        generation: u64,
        result: Result<MediaInfo, EngineError>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorSeverity {
    Fatal,
    Recoverable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EngineErrorKind {
    Dependency,
    Io,
    Unsupported,
    NoStreams,
    Corrupt,
    AudioOutput,
    Decode,
    Read,
    SeekRestart,
    Duration,
    VideoGeometry,
    Timeout,
    Pipeline,
    UrlExpired,
    HttpNotFound,
    Network,
    Tls,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EngineError {
    pub severity: EngineErrorSeverity,
    pub kind: EngineErrorKind,
    pub message: Arc<str>,
}

impl EngineError {
    fn new(
        severity: EngineErrorSeverity,
        kind: EngineErrorKind,
        message: impl Into<Arc<str>>,
    ) -> Self {
        Self {
            severity,
            kind,
            message: message.into(),
        }
    }

    fn fatal(kind: EngineErrorKind, message: impl Into<Arc<str>>) -> Self {
        Self::new(EngineErrorSeverity::Fatal, kind, message)
    }

    fn recoverable(kind: EngineErrorKind, message: impl Into<Arc<str>>) -> Self {
        Self::new(EngineErrorSeverity::Recoverable, kind, message)
    }
}

impl std::fmt::Display for EngineError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for EngineError {}

impl From<ProbeError> for EngineError {
    fn from(error: ProbeError) -> Self {
        let kind = match error.kind {
            ProbeErrorKind::Dependency => EngineErrorKind::Dependency,
            ProbeErrorKind::Spawn | ProbeErrorKind::Io => EngineErrorKind::Io,
            ProbeErrorKind::Timeout => EngineErrorKind::Timeout,
            ProbeErrorKind::InvalidMedia | ProbeErrorKind::InvalidMetadata => {
                EngineErrorKind::Corrupt
            }
            ProbeErrorKind::NoStreams => EngineErrorKind::NoStreams,
            ProbeErrorKind::Unsupported => EngineErrorKind::Unsupported,
            ProbeErrorKind::VideoGeometry => EngineErrorKind::VideoGeometry,
            ProbeErrorKind::HttpForbidden => EngineErrorKind::UrlExpired,
            ProbeErrorKind::HttpNotFound => EngineErrorKind::HttpNotFound,
            ProbeErrorKind::Network => EngineErrorKind::Network,
            ProbeErrorKind::Tls => EngineErrorKind::Tls,
        };
        Self::fatal(kind, error.message)
    }
}

#[derive(Debug)]
enum EngineRequest {
    Command {
        generation: u64,
        command: EngineCommand,
        reply: SyncSender<EngineReply>,
    },
    ExternalSubtitle {
        generation: u64,
        path: PathBuf,
        reply: SyncSender<EngineReply>,
    },
    Open {
        path: PathBuf,
        config: EngineConfig,
        headers: Vec<(String, String)>,
        reply: SyncSender<EngineReply>,
    },
    Shutdown,
}

/// Cloneable, non-blocking producer for an engine-owned command queue.
#[derive(Clone)]
pub struct EngineCommands {
    requests: SyncSender<EngineRequest>,
    generation: Arc<AtomicU64>,
}

impl EngineCommands {
    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    pub fn send(
        &self,
        command: EngineCommand,
    ) -> Result<Receiver<EngineReply>, TrySendError<EngineCommand>> {
        let generation = self.generation();
        let (reply, receiver) = sync_channel(1);
        let request = EngineRequest::Command {
            generation,
            command,
            reply,
        };
        match self.requests.try_send(request) {
            Ok(()) => Ok(receiver),
            Err(TrySendError::Full(_)) => Err(TrySendError::Full(command)),
            Err(TrySendError::Disconnected(_)) => Err(TrySendError::Disconnected(command)),
        }
    }

    pub fn select_external_subtitle(
        &self,
        path: &Path,
    ) -> Result<Receiver<EngineReply>, TrySendError<PathBuf>> {
        let path = path.to_owned();
        let (reply, receiver) = sync_channel(1);
        let request = EngineRequest::ExternalSubtitle {
            generation: self.generation(),
            path: path.clone(),
            reply,
        };
        match self.requests.try_send(request) {
            Ok(()) => Ok(receiver),
            Err(TrySendError::Full(_)) => Err(TrySendError::Full(path)),
            Err(TrySendError::Disconnected(_)) => Err(TrySendError::Disconnected(path)),
        }
    }

    /// Queue a media replacement. Commands already queued for the old media are
    /// rejected after the replacement succeeds.
    pub fn replace_media(
        &self,
        path: &Path,
        config: EngineConfig,
        headers: Vec<(String, String)>,
    ) -> Result<Receiver<EngineReply>, TrySendError<PathBuf>> {
        let path = path.to_owned();
        let (reply, receiver) = sync_channel(1);
        let request = EngineRequest::Open {
            path: path.clone(),
            config,
            headers,
            reply,
        };
        match self.requests.try_send(request) {
            Ok(()) => Ok(receiver),
            Err(TrySendError::Full(_)) => Err(TrySendError::Full(path)),
            Err(TrySendError::Disconnected(_)) => Err(TrySendError::Disconnected(path)),
        }
    }
}

/// Owns the native engine thread. Dropping the queue detaches after requesting
/// shutdown, so a UI drop never waits for FFmpeg or subtitle extraction.
pub struct EngineCommandQueue {
    commands: EngineCommands,
    join: Option<JoinHandle<()>>,
}

impl EngineCommandQueue {
    pub fn commands(&self) -> &EngineCommands {
        &self.commands
    }

    /// Explicit worker-side shutdown. Call this off the UI thread when a join is
    /// required; ordinary drops do not block.
    pub fn shutdown(&mut self) {
        let _ = self.commands.requests.send(EngineRequest::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for EngineCommandQueue {
    fn drop(&mut self) {
        let _ = self.commands.requests.try_send(EngineRequest::Shutdown);
    }
}

fn stale_command_error(generation: u64, current: u64) -> EngineError {
    EngineError::recoverable(
        EngineErrorKind::Unsupported,
        format!(
            "stale engine command rejected: media generation {generation} was replaced by {current}"
        ),
    )
}

fn run_engine_commands(
    mut engine: Engine,
    requests: Receiver<EngineRequest>,
    generation: Arc<AtomicU64>,
) {
    let mut current_generation = 1;
    while let Ok(request) = requests.recv() {
        match request {
            EngineRequest::Command {
                generation: requested,
                command,
                reply,
            } => {
                let result = if requested == current_generation {
                    engine.apply_command(command)
                } else {
                    Err(stale_command_error(requested, current_generation))
                };
                let _ = reply.send(EngineReply::Command {
                    generation: current_generation,
                    result,
                });
            }
            EngineRequest::ExternalSubtitle {
                generation: requested,
                path,
                reply,
            } => {
                let result = if requested == current_generation {
                    engine.select_external_subtitle(path)
                } else {
                    Err(stale_command_error(requested, current_generation))
                };
                let _ = reply.send(EngineReply::Command {
                    generation: current_generation,
                    result,
                });
            }
            EngineRequest::Open {
                path,
                config,
                headers,
                reply,
            } => {
                let result = normalize_source(&path)
                    .map_err(EngineError::from)
                    .and_then(|source| {
                        Engine::open_inner(source, config, headers, None, SmoothMotion::Off, 1.0)
                    })
                    .map(|opened| {
                        engine = opened;
                        current_generation += 1;
                        generation.store(current_generation, Ordering::Release);
                        engine.info.clone()
                    });
                let _ = reply.send(EngineReply::MediaChanged {
                    generation: current_generation,
                    result,
                });
            }
            EngineRequest::Shutdown => break,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SubtitleAssetFormat {
    Srt,
    Ass,
}

impl SubtitleAssetFormat {
    fn ffmpeg_name(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
        }
    }

    fn extension(self) -> &'static str {
        self.ffmpeg_name()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pipeline {
    Video,
    Audio,
}

impl Pipeline {
    fn index(self) -> usize {
        match self {
            Self::Video => 0,
            Self::Audio => 1,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
        }
    }
}

struct Shared {
    stop: AtomicBool,
    paused: AtomicBool,
    speed_bits: AtomicU64,  // f32 speed
    volume_bits: AtomicU64, // f32 volume 0..1
    muted: AtomicBool,
    pending: AtomicUsize,
    ended: AtomicBool,
    ended_position: AtomicU64, // f64 bits
    stderr: Mutex<Option<EngineError>>,
    readers_done: Mutex<Vec<(Pipeline, Receiver<()>)>>,
    progress: [AtomicU64; 2],
    pipeline_stop: [AtomicBool; 2],
    pipeline_generation: [AtomicU64; 2],
    finished: [AtomicBool; 2],
    /// Maps media PTS to wall time. Rebased on seek/speed/pause and, while
    /// audio plays, on each sample-clock poll.
    clock: Mutex<PlaybackClock>,
    /// Frames handed to the audio sink; the played count is accumulated from
    /// completed chunks plus the current chunk position.
    audio_appended_samples: AtomicU64,
    /// Media position where the current audio pipeline started (seek base).
    audio_base_media_bits: AtomicU64,
    /// Wall time of the last audio append, for underrun detection.
    last_audio_append_nanos: AtomicU64,
    /// Whether an audio pipeline is producing samples.
    audio_present: AtomicBool,
    /// Audio player used to estimate queued (unplayed) samples.
    audio_player: Mutex<Option<Arc<rodio::Player>>>,
    /// `Player::get_pos()` is per appended source, so completed chunk sizes are
    /// accumulated here instead of treating it as total playback position.
    audio_clock: Mutex<AudioClockState>,
}

#[derive(Default)]
struct AudioClockState {
    pending: VecDeque<u64>,
    completed_frames: u64,
}

fn advance_played_frames(
    state: &mut AudioClockState,
    queued_sounds: usize,
    current_frames: u64,
) -> u64 {
    let completed = state.pending.len().saturating_sub(queued_sounds);
    for _ in 0..completed {
        if let Some(frames) = state.pending.pop_front() {
            state.completed_frames = state.completed_frames.saturating_add(frames);
        }
    }
    let current_limit = state.pending.front().copied().unwrap_or(0);
    state
        .completed_frames
        .saturating_add(current_frames.min(current_limit))
}

impl Shared {
    fn new(paused: bool, speed: f32, volume: f32, muted: bool, pending: usize) -> Self {
        Shared {
            stop: AtomicBool::new(false),
            paused: AtomicBool::new(paused),
            speed_bits: AtomicU64::new(speed.to_bits() as u64),
            volume_bits: AtomicU64::new(volume.to_bits() as u64),
            muted: AtomicBool::new(muted),
            pending: AtomicUsize::new(pending),
            ended: AtomicBool::new(false),
            ended_position: AtomicU64::new(0.0f64.to_bits()),
            stderr: Mutex::new(None),
            readers_done: Mutex::new(Vec::new()),
            progress: std::array::from_fn(|_| AtomicU64::new(0)),
            pipeline_stop: std::array::from_fn(|_| AtomicBool::new(false)),
            pipeline_generation: std::array::from_fn(|_| AtomicU64::new(0)),
            finished: std::array::from_fn(|_| AtomicBool::new(false)),
            clock: Mutex::new(PlaybackClock::new(Instant::now(), 0.0, speed as f64, false)),
            audio_appended_samples: AtomicU64::new(0),
            audio_base_media_bits: AtomicU64::new(0.0f64.to_bits()),
            last_audio_append_nanos: AtomicU64::new(0),
            audio_present: AtomicBool::new(false),
            audio_player: Mutex::new(None),
            audio_clock: Mutex::new(AudioClockState::default()),
        }
    }

    fn clock_snapshot(&self) -> PlaybackClock {
        *self.clock.lock().unwrap_or_else(|error| error.into_inner())
    }

    fn rebase_clock(&self, now: Instant, media: f64, speed: f64, audio_master: bool) {
        if let Ok(mut clock) = self.clock.lock() {
            clock.rebase(now, media, speed, audio_master);
        }
    }

    fn audio_base_media(&self) -> f64 {
        f64::from_bits(self.audio_base_media_bits.load(Ordering::SeqCst))
    }

    fn set_audio_base_media(&self, at: f64) {
        self.audio_base_media_bits
            .store(at.to_bits(), Ordering::SeqCst);
    }

    fn audio_played_media(&self, speed: f64) -> Option<f64> {
        let player = self
            .audio_player
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()?;
        let queued_sounds = player.len();
        let current_frames = if queued_sounds > 0 {
            let seconds = player.get_pos().as_secs_f64();
            if seconds.is_finite() && seconds > 0.0 {
                (seconds * f64::from(AUDIO_RATE)).round() as u64
            } else {
                0
            }
        } else {
            0
        };
        let played_frames = {
            let mut state = self
                .audio_clock
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            advance_played_frames(&mut state, queued_sounds, current_frames)
        };
        let played_frames = played_frames.min(self.audio_appended_samples.load(Ordering::SeqCst));
        let media = self.audio_base_media() + samples_to_media(played_frames, AUDIO_RATE, speed);
        Some(if media.is_finite() {
            media.max(0.0)
        } else {
            0.0
        })
    }

    fn sync_audio_clock(&self, now: Instant, speed: f64) -> bool {
        if !self.audio_present.load(Ordering::SeqCst) {
            return false;
        }
        let Some(media) = self.audio_played_media(speed) else {
            return false;
        };
        self.rebase_clock(now, media, speed, true);
        true
    }
}

type ChildSlot = Arc<Mutex<Option<Box<FfmpegChild>>>>;

pub struct Engine {
    pub info: MediaInfo,
    pub path: PathBuf,
    source_protocol: SourceProtocol,
    frame_rx: Receiver<VideoFrame>,
    frame_tx: SyncSender<VideoFrame>,
    video_child: ChildSlot,
    audio_child: ChildSlot,
    shared: Arc<Shared>,
    audio: Option<Box<AudioOut>>,
    audio_volume: Option<AudioVolume>,
    audio_issue: Option<String>,
    http_headers: Box<[(String, String)]>,
    spawn_config: SpawnConfig,
    started_at: Instant,
    paused_accum: f64,  // seconds accumulated before the current pause
    position_base: f64, // seconds at last (re)start
    pub speed: f32,
    pub volume: f32,
    pub muted: bool,
    pub paused: bool,
    pub video_enabled: bool,
    pub audio_enabled: bool,
    // playback knobs applied from settings
    pub hwdec: bool,
    pub audio_track: Option<u32>, // absolute stream index; u32::MAX disables audio
    pub subtitle_track: Option<u32>, // absolute stream index; u32::MAX disables embedded subtitles
    subtitle_path: Option<PathBuf>,
    subtitle_cache: PathBuf,
    pub video_filters: Vec<String>, // ffmpeg -vf chain entries
    pub audio_filters: Vec<String>, // ffmpeg -af chain entries
    pub extra_args: Vec<String>,    // raw extra ffmpeg args (currently unused by Settings)
    pub loop_file: bool,
    pub native_fps: f64,
    /// Native motion smoothing target. Read when a video pipeline is spawned.
    pub smooth_motion: SmoothMotion,
    /// Refresh rate of the window's monitor; `None` when it cannot be read.
    display_hz: Option<f64>,
    /// Advanced for every decoded frame handed to the UI; drives the redraw
    /// pump so presentation follows content cadence, not the compositor.
    frames_sent: Arc<AtomicU64>,
    /// Bumped on every pipeline (re)spawn; helper threads tagged with a stale
    /// generation cannot report errors or finish pipelines on a newer generation.
    generation: u64,
    chapter: Option<usize>,
    /// Present when the selection chose the Rust local-file backend.
    rust: Option<RustBackend>,
}

struct AudioOut {
    _stream: rodio::MixerDeviceSink,
    player: Arc<rodio::Player>,
}

struct VolumeState {
    bits: u64,
    stop: bool,
}

/// Keeps rodio's short-lived volume mutex off the UI thread. If rodio panics
/// (for example after an audio-thread failure poisons that mutex), only this
/// worker is affected; volume/mute controls remain responsive.
struct AudioVolume {
    state: Arc<(Mutex<VolumeState>, Condvar)>,
    worker: Option<JoinHandle<()>>,
}

impl AudioVolume {
    fn start(player: Arc<rodio::Player>, volume: f32) -> Self {
        let state = Arc::new((
            Mutex::new(VolumeState {
                bits: volume.to_bits() as u64,
                stop: false,
            }),
            Condvar::new(),
        ));
        let worker_state = state.clone();
        let worker = std::thread::Builder::new()
            .name("nova-audio-volume".into())
            .spawn(move || {
                let mut applied = u64::MAX;
                loop {
                    let mut guard = worker_state.0.lock().unwrap_or_else(|e| e.into_inner());
                    if guard.stop {
                        break;
                    }
                    let bits = guard.bits;
                    if bits == applied {
                        guard = worker_state
                            .1
                            .wait(guard)
                            .unwrap_or_else(|e| e.into_inner());
                        continue;
                    }
                    // Drop our lock before calling rodio: the audio callback must
                    // not wait on it while the device mutex is held.
                    drop(guard);
                    // rodio 0.23 only copies a float under this mutex; its audio
                    // callback does not hold the lock across device I/O.
                    player.set_volume(f32::from_bits(bits as u32));
                    applied = bits;
                }
            })
            .ok();
        if worker.is_none() {
            eprintln!("nova: could not start audio volume worker; updates will apply on the next decoded chunk");
        }
        Self { state, worker }
    }

    fn set(&self, volume: f32) {
        let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.bits = volume.to_bits() as u64;
        self.state.1.notify_all();
    }

    fn stop(&mut self) {
        let mut guard = self.state.0.lock().unwrap_or_else(|e| e.into_inner());
        guard.stop = true;
        self.state.1.notify_all();
        // Detach: the worker wakes immediately and owns only Arcs. Joining here
        // could turn an audio-thread mutex problem into a UI shutdown stall.
        self.worker.take();
    }
}

/// State for the optional Rust decode backend. All transport state lives here;
/// FFmpeg-only fields on `Engine` stay at their inert defaults.
struct RustBackend {
    player: RustPlayer,
    position_bits: AtomicU64,
    ended: AtomicBool,
    /// Incremented on every seek the host sends. Position events and frames
    /// carrying an older value are stale and dropped.
    seek_generation: AtomicU64,
    error: Mutex<Option<Arc<str>>>,
    notice: Mutex<Option<Arc<str>>>,
}

impl RustBackend {
    fn open(
        source: &NormalizedSource,
        display_hz: Option<f64>,
        video: bool,
        audio: bool,
    ) -> Result<(Self, MediaInfo), EngineError> {
        let player = RustPlayer::open(&source.path, rust_player_config(display_hz, video, audio))
            .map_err(|error| {
            EngineError::fatal(
                EngineErrorKind::Pipeline,
                format!("Rust engine could not open: {error}"),
            )
        })?;
        Ok(Self::from_player(source, player))
    }

    fn open_url(
        source: &NormalizedSource,
        display_hz: Option<f64>,
        video: bool,
        audio: bool,
    ) -> Result<(Self, MediaInfo), EngineError> {
        let raw = source.path.to_string_lossy();
        let player = RustPlayer::open_url(&raw, rust_player_config(display_hz, video, audio))
            .map_err(|error| {
                EngineError::fatal(
                    EngineErrorKind::Pipeline,
                    format!(
                        "Rust engine could not open remote stream: {}",
                        redact_urls_in_text(&error.to_string())
                    ),
                )
            })?;
        Ok(Self::from_player(source, player))
    }

    fn open_growing_file(
        source: &NormalizedSource,
        growing: nova_app_engine::GrowingConfig,
        display_hz: Option<f64>,
        video: bool,
        audio: bool,
    ) -> Result<(Self, MediaInfo), EngineError> {
        let player = RustPlayer::open_growing_file(
            &source.path,
            rust_player_config(display_hz, video, audio),
            growing,
        )
        .map_err(|error| {
            EngineError::fatal(
                EngineErrorKind::Pipeline,
                format!("Rust engine could not open growing file: {error}"),
            )
        })?;
        Ok(Self::from_player(source, player))
    }

    fn open_source(
        source_obj: Box<dyn nova_app_engine::ByteSource>,
        hint: Option<&str>,
        display_hz: Option<f64>,
        video: bool,
        audio: bool,
    ) -> Result<(Self, MediaInfo), EngineError> {
        let player = RustPlayer::open_source(
            source_obj,
            hint,
            rust_player_config(display_hz, video, audio),
        )
        .map_err(|error| {
            EngineError::fatal(
                EngineErrorKind::Pipeline,
                format!("Rust engine could not open byte source: {error}"),
            )
        })?;
        let synthetic = NormalizedSource {
            path: PathBuf::from("<byte-source>"),
            protocol: SourceProtocol::Local,
        };
        Ok(Self::from_player(&synthetic, player))
    }

    fn from_player(source: &NormalizedSource, player: RustPlayer) -> (Self, MediaInfo) {
        let probed_fps = player
            .media_info()
            .and_then(|info| info.primary_video().and_then(|v| v.fps));
        let backend = Self {
            player,
            position_bits: AtomicU64::new(0.0f64.to_bits()),
            ended: AtomicBool::new(false),
            seek_generation: AtomicU64::new(0),
            error: Mutex::new(None),
            notice: Mutex::new(None),
        };
        let mut duration = 0.0;
        let mut tracks = Vec::new();
        let mut chapters = Vec::new();
        while let Ok(event) = backend.player.events().try_recv() {
            match event {
                RustEvent::Duration(seconds) => {
                    if seconds.is_finite() && seconds > 0.0 {
                        duration = seconds;
                    }
                }
                RustEvent::Tracks(list) => tracks = list,
                RustEvent::Chapters(list) => chapters = list,
                RustEvent::Position(seconds, generation) => {
                    if generation == 0 {
                        backend.store_position(seconds);
                    }
                }
                RustEvent::Ended(generation) => {
                    if generation == 0 {
                        backend.ended.store(true, Ordering::Release);
                    }
                }
                RustEvent::Error(error) => backend.set_error(error.to_string()),
                RustEvent::State(_) => {}
            }
        }
        let mut info = rust_media_info(source, duration, &tracks, &chapters);
        if let Some(fps) = probed_fps.filter(|fps| fps.is_finite() && *fps > 0.0) {
            info.fps = fps;
        }
        (backend, info)
    }

    fn refresh(&self) {
        let generation = self.seek_generation.load(Ordering::Acquire);
        while let Ok(event) = self.player.events().try_recv() {
            match event {
                RustEvent::Position(seconds, event_generation)
                    if event_generation == generation =>
                {
                    self.store_position(seconds);
                }
                RustEvent::Ended(event_generation) if event_generation == generation => {
                    self.ended.store(true, Ordering::Release);
                }
                RustEvent::Error(error) => self.set_error(error.to_string()),
                RustEvent::State(_)
                | RustEvent::Duration(_)
                | RustEvent::Tracks(_)
                | RustEvent::Chapters(_)
                | RustEvent::Position(_, _)
                | RustEvent::Ended(_) => {}
            }
        }
    }

    fn seek(&self, target: f64) {
        self.ended.store(false, Ordering::Release);
        self.seek_generation.fetch_add(1, Ordering::AcqRel);
        self.store_position(target);
        self.send(RustCommand::Seek(target));
    }

    fn store_position(&self, seconds: f64) {
        if seconds.is_finite() {
            self.position_bits
                .store(seconds.max(0.0).to_bits(), Ordering::Release);
        }
    }

    fn set_error(&self, message: impl Into<Arc<str>>) {
        let message = message.into();
        let changed = {
            let slot = self.error.lock().unwrap_or_else(|error| error.into_inner());
            slot.as_deref() != Some(&*message)
        };
        if changed {
            crate::diag::warn(format_args!("Rust playback: {message}"));
        }
        *self.error.lock().unwrap_or_else(|error| error.into_inner()) = Some(message);
    }

    fn error_snapshot(&self) -> Option<Arc<str>> {
        self.error
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }

    fn notice(&self, message: impl Into<Arc<str>>) {
        *self
            .notice
            .lock()
            .unwrap_or_else(|error| error.into_inner()) = Some(message.into());
    }

    fn take_notice(&self) -> Option<Arc<str>> {
        self.notice
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .take()
    }

    fn position(&self, duration: f64) -> f64 {
        self.refresh();
        let raw = f64::from_bits(self.position_bits.load(Ordering::Acquire));
        let value = if self.ended.load(Ordering::Acquire) && duration > 0.0 {
            duration
        } else {
            raw
        };
        if duration > 0.0 {
            value.clamp(0.0, duration)
        } else {
            value.max(0.0)
        }
    }

    fn eof_reached(&self, duration: f64) -> bool {
        self.refresh();
        self.ended.load(Ordering::Acquire)
            || (duration > 0.0
                && f64::from_bits(self.position_bits.load(Ordering::Acquire)) + 0.05 >= duration)
    }

    fn send(&self, command: RustCommand) {
        // Transport commands are best-effort and the queue is bounded; the
        // worker reports real decode/seek failures as events.
        if let Err(error) = self.player.commands().send(command) {
            crate::diag::warn(format_args!("Rust playback command dropped: {error}"));
        }
    }
}

fn rust_player_config(display_hz: Option<f64>, video: bool, audio: bool) -> RustConfig {
    let refresh_hz = display_hz
        .filter(|hz| hz.is_finite())
        .map(|hz| hz.round().clamp(1.0, 1000.0) as u32)
        .unwrap_or(60);
    RustConfig {
        refresh_hz,
        frame_capacity: 3,
        start_paused: false,
        video,
        audio,
    }
}

fn rust_media_info(
    source: &NormalizedSource,
    duration: f64,
    tracks: &[RustTrackInfo],
    chapters: &[RustChapterInfo],
) -> MediaInfo {
    let title = if source.protocol.is_remote() {
        Some(nova_app_engine::redact_url(&source.path.to_string_lossy()))
    } else {
        source
            .path
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
    };
    let mut info = MediaInfo {
        duration,
        title,
        ..MediaInfo::default()
    };
    for track in tracks {
        match track.kind {
            RustTrackKind::Video => {
                info.has_video = true;
                info.width = info.width.max(u32::from(track.width.unwrap_or(0)));
                info.height = info.height.max(u32::from(track.height.unwrap_or(0)));
                if info.video_codec.is_empty() {
                    info.video_codec = track.codec.clone();
                }
            }
            RustTrackKind::Audio => {
                info.has_audio = true;
                if info.audio_codec.is_empty() {
                    info.audio_codec = track.codec.clone();
                }
                info.audio_tracks.push(rust_track_info(track));
            }
            RustTrackKind::Subtitle => info.subtitle_tracks.push(rust_track_info(track)),
            RustTrackKind::Other => {}
        }
    }
    info.chapters = chapters
        .iter()
        .enumerate()
        .map(|(index, chapter)| ChapterInfo {
            id: Some(index as i64),
            start: chapter.start,
            end: chapter.end,
            title: chapter.title.clone(),
        })
        .collect();
    info
}

fn rust_track_info(track: &RustTrackInfo) -> TrackInfo {
    TrackInfo {
        index: track.id,
        codec: track.codec.clone(),
        language: track.language.clone(),
        title: track
            .title
            .clone()
            .or_else(|| (!track.codec.is_empty()).then(|| track.codec.clone())),
    }
}

impl Engine {
    /// Open a remote HTTP/HTTPS or HLS (`.m3u8`) stream directly on the pure-Rust
    /// engine (`HttpRangeSource` / `HlsSegmentSource` + `BufferedByteSource`),
    /// strictly redacting full URLs and credentials in all errors and logs.
    pub fn open_url(url: &str, cfg: EngineConfig) -> Result<Engine, String> {
        let source = normalize_source(Path::new(url)).map_err(|error| error.to_string())?;
        if !matches!(
            source.protocol,
            SourceProtocol::Http | SourceProtocol::Https
        ) {
            return Err("only http and https URLs are supported by Engine::open_url".into());
        }
        Self::open_rust_url(&source, cfg, None, SmoothMotion::Off, 1.0)
            .map_err(|error| error.message.to_string())
    }

    /// Open a growing local file (such as an active magnet download) through
    /// the pure-Rust engine with bounded-memory buffering.
    pub fn open_growing_file(
        path: &Path,
        cfg: EngineConfig,
        growing: nova_app_engine::GrowingConfig,
    ) -> Result<Engine, String> {
        let source = normalize_source(path).map_err(|error| error.to_string())?;
        let (backend, info) =
            RustBackend::open_growing_file(&source, growing, None, cfg.video, cfg.audio)
                .map_err(|error| error.message.to_string())?;
        Self::finish_rust_engine(&source, backend, info, cfg, None, SmoothMotion::Off, 1.0)
            .map_err(|error| error.message.to_string())
    }

    /// Open any seekable pure-Rust [`nova_app_engine::ByteSource`] directly on
    /// the Rust playback engine.
    pub fn open_rust_source(
        source_obj: Box<dyn nova_app_engine::ByteSource>,
        hint: Option<&str>,
        cfg: EngineConfig,
    ) -> Result<Engine, String> {
        let (backend, info) =
            RustBackend::open_source(source_obj, hint, None, cfg.video, cfg.audio)
                .map_err(|error| error.message.to_string())?;
        let synthetic = NormalizedSource {
            path: PathBuf::from("<byte-source>"),
            protocol: SourceProtocol::Local,
        };
        Self::finish_rust_engine(&synthetic, backend, info, cfg, None, SmoothMotion::Off, 1.0)
            .map_err(|error| error.message.to_string())
    }

    /// Probe full container, stream, chapter, and H.264/HEVC SPS/VUI HDR10
    /// metadata from a local file in pure Rust without spawning `ffprobe`.
    pub fn probe_rust_media_info(path: &Path) -> Result<nova_app_engine::RustMediaInfo, String> {
        probe_rust_media_info(path)
    }

    /// Probe full pure-Rust metadata from any seekable [`nova_app_engine::ByteSource`].
    pub fn probe_rust_media_info_source(
        source: Box<dyn nova_app_engine::ByteSource>,
        hint: Option<&str>,
    ) -> Result<nova_app_engine::RustMediaInfo, String> {
        nova_app_engine::probe_media_info_source(source, hint).map_err(|e| e.to_string())
    }

    /// Probe full pure-Rust metadata from a remote HTTP/HTTPS or HLS URL with
    /// strict URL redaction in any error.
    pub fn probe_rust_media_info_url(url: &str) -> Result<nova_app_engine::RustMediaInfo, String> {
        nova_app_engine::probe_media_info_url(url)
            .map_err(|e| redact_urls_in_text(&e.to_string()).into_owned())
    }

    /// Opens media synchronously, including probe and decoder startup.
    /// Call this from a worker thread rather than directly from the UI paint loop.
    pub fn open(path: &Path, cfg: EngineConfig) -> Result<Engine, String> {
        Self::open_with_headers(path, cfg, Vec::new())
    }

    /// URL-aware entry point. HTTP(S), including normalized WebDAV, reuses headers
    /// for every decoder restart. Other sources ignore them. Headers never reach diagnostics.
    pub fn open_with_headers(
        path: &Path,
        cfg: EngineConfig,
        http_headers: Vec<(String, String)>,
    ) -> Result<Engine, String> {
        let source = normalize_source(path).map_err(|error| error.to_string())?;
        Self::open_normalized(&source, cfg, http_headers)
    }

    pub(crate) fn open_normalized(
        source: &NormalizedSource,
        cfg: EngineConfig,
        http_headers: Vec<(String, String)>,
    ) -> Result<Engine, String> {
        Self::open_normalized_with_display(source, cfg, http_headers, None, SmoothMotion::Off, 1.0)
    }

    /// Display-aware entry point used by playback, where the host window, the
    /// user's smoothing choice and the requested speed are known.
    pub(crate) fn open_normalized_with_display(
        source: &NormalizedSource,
        cfg: EngineConfig,
        http_headers: Vec<(String, String)>,
        display_hz: Option<f64>,
        smooth_motion: SmoothMotion,
        speed: f32,
    ) -> Result<Engine, String> {
        Self::open_inner(
            source.clone(),
            cfg,
            http_headers,
            display_hz,
            smooth_motion,
            speed,
        )
        .map_err(|error| error.message.to_string())
    }

    fn open_inner(
        source: NormalizedSource,
        cfg: EngineConfig,
        http_headers: Vec<(String, String)>,
        display_hz: Option<f64>,
        smooth_motion: SmoothMotion,
        speed: f32,
    ) -> Result<Engine, EngineError> {
        let env_engine = std::env::var("NOVA_ENGINE").ok();
        let pref = engine_preference(env_engine.as_deref());
        let backend = select_backend(env_engine.as_deref(), &source.path, cfg.audio);
        if backend.is_rust() {
            match Self::open_rust(&source, cfg, display_hz, smooth_motion, speed) {
                Ok(engine) => {
                    crate::diag::info("playback backend: Rust (local file, no FFmpeg process)");
                    return Ok(engine);
                }
                Err(error) if ffmpeg_fallback_allowed(env_engine.as_deref()) => {
                    crate::diag::warn(format_args!(
                        "Rust engine could not open {}; NOVA_ENGINE=auto allows the FFmpeg fallback: {error}",
                        source_display(&source.path)
                    ));
                }
                Err(error) => return Err(error),
            }
        } else if matches!(
            source.protocol,
            SourceProtocol::Http | SourceProtocol::Https
        ) && http_headers.is_empty()
            && pref != EnginePreference::Ffmpeg
        {
            match Self::open_rust_url(&source, cfg, display_hz, smooth_motion, speed) {
                Ok(engine) => {
                    crate::diag::info(
                        "playback backend: Rust (remote HTTP/HLS stream, no FFmpeg process)",
                    );
                    return Ok(engine);
                }
                Err(error) if pref == EnginePreference::Rust => return Err(error),
                Err(error) => {
                    crate::diag::warn(format_args!(
                        "Rust streaming engine could not open {}; falling back to FFmpeg: {}",
                        source_display(&source.path),
                        redact_urls_in_text(&error.message)
                    ));
                }
            }
        } else if let BackendChoice::Ffmpeg { gap: Some(gap) } = backend {
            crate::diag::info(format_args!(
                "playback backend: FFmpeg ({gap} is a named Rust gap until parity)"
            ));
        }
        check_ffmpeg()?;
        let http_headers = if source.protocol.is_http_family() {
            http_headers.into_boxed_slice()
        } else {
            Vec::new().into_boxed_slice()
        };
        let info = probe_checked_ffprobe(&source, &http_headers)?;
        let video = cfg.video && info.has_video;
        let audio = cfg.audio && info.has_audio;
        if !video && !audio {
            return Err(EngineError::fatal(
                EngineErrorKind::NoStreams,
                format!(
                    "no playable streams enabled in {} (audio/video may be disabled in Settings)",
                    source_display(&source.path)
                ),
            ));
        }
        if video {
            video_frame_size(info.width, info.height)?;
        }

        let mut audio_issue = None;
        let audio_out = if audio {
            match spawn_audio_output() {
                Ok(output) => Some(output),
                Err(error) if video => {
                    audio_issue = Some(format!(
                        "audio output unavailable for {}: {error}; continuing with video only",
                        source_display(&source.path)
                    ));
                    None
                }
                Err(error) => {
                    return Err(EngineError::fatal(
                        EngineErrorKind::AudioOutput,
                        format!(
                            "cannot play audio-only file {}: {error}",
                            source_display(&source.path)
                        ),
                    ));
                }
            }
        } else {
            None
        };

        let (frame_tx, frame_rx) = sync_channel::<VideoFrame>(2);
        let native_fps = if info.fps.is_finite() && info.fps > 1.0 {
            info.fps
        } else {
            30.0
        };
        let initial_volume = if headless_muted() { 0.0 } else { 1.0 };
        let shared = Arc::new(Shared::new(false, 1.0, initial_volume, false, 0));
        let audio_volume = audio_out
            .as_ref()
            .map(|output| AudioVolume::start(output.player.clone(), initial_volume));

        let mut engine = Engine {
            info,
            path: source.path,
            source_protocol: source.protocol,
            frame_rx,
            frame_tx,
            video_child: Arc::new(Mutex::new(None)),
            audio_child: Arc::new(Mutex::new(None)),
            shared,
            audio: audio_out,
            audio_volume,
            audio_issue,
            http_headers,
            spawn_config: SpawnConfig {
                hwdec: cfg.hwdec,
                video: cfg.video,
                audio: cfg.audio,
                audio_track: None,
                video_filters: Vec::new(),
                audio_filters: Vec::new(),
                extra_args: Vec::new(),
                smooth_motion,
            },
            started_at: Instant::now(),
            paused_accum: 0.0,
            position_base: 0.0,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            paused: false,
            video_enabled: cfg.video,
            audio_enabled: cfg.audio,
            hwdec: cfg.hwdec,
            audio_track: None,
            subtitle_track: None,
            subtitle_path: None,
            subtitle_cache: create_subtitle_cache_dir(),
            video_filters: Vec::new(),
            audio_filters: Vec::new(),
            extra_args: Vec::new(),
            loop_file: false,
            native_fps,
            smooth_motion,
            display_hz,
            frames_sent: Arc::new(AtomicU64::new(0)),
            generation: 0,
            chapter: None,
            rust: None,
        };
        engine.spawn_pipelines(0.0)?;
        Ok(engine)
    }

    /// Build an inactive-collector Engine around a Rust decode worker. FFmpeg
    /// fields are inert; every public transport method dispatches on `rust`.
    fn open_rust(
        source: &NormalizedSource,
        cfg: EngineConfig,
        display_hz: Option<f64>,
        smooth_motion: SmoothMotion,
        requested_speed: f32,
    ) -> Result<Engine, EngineError> {
        let (backend, info) = RustBackend::open(source, display_hz, cfg.video, cfg.audio)?;
        Self::finish_rust_engine(
            source,
            backend,
            info,
            cfg,
            display_hz,
            smooth_motion,
            requested_speed,
        )
    }

    fn open_rust_url(
        source: &NormalizedSource,
        cfg: EngineConfig,
        display_hz: Option<f64>,
        smooth_motion: SmoothMotion,
        requested_speed: f32,
    ) -> Result<Engine, EngineError> {
        let (backend, info) = RustBackend::open_url(source, display_hz, cfg.video, cfg.audio)?;
        Self::finish_rust_engine(
            source,
            backend,
            info,
            cfg,
            display_hz,
            smooth_motion,
            requested_speed,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_rust_engine(
        source: &NormalizedSource,
        backend: RustBackend,
        mut info: MediaInfo,
        cfg: EngineConfig,
        display_hz: Option<f64>,
        smooth_motion: SmoothMotion,
        requested_speed: f32,
    ) -> Result<Engine, EngineError> {
        let speed = clamp_rust_speed(requested_speed);
        if (speed - 1.0).abs() > 1e-6 {
            backend.send(RustCommand::SetSpeed(f64::from(speed)));
        }
        if !cfg.video {
            info.has_video = false;
            info.width = 0;
            info.height = 0;
        }
        if !cfg.audio {
            info.has_audio = false;
        }
        if !info.has_video && !info.has_audio {
            return Err(EngineError::fatal(
                EngineErrorKind::NoStreams,
                format!(
                    "no playable streams enabled in {} (audio/video may be disabled in Settings)",
                    source_display(&source.path)
                ),
            ));
        }
        if smooth_motion != SmoothMotion::Off {
            backend.notice(RUST_SMOOTH_MOTION_NOTICE);
        }
        let (frame_tx, frame_rx) = sync_channel::<VideoFrame>(2);
        let native_fps = if info.fps.is_finite() && info.fps > 1.0 {
            info.fps
        } else {
            30.0
        };
        let frames_sent = backend.player.frame_counter();
        let initial_volume = if headless_muted() { 0.0 } else { 1.0 };
        let shared = Arc::new(Shared::new(false, 1.0, initial_volume, false, 0));
        Ok(Engine {
            info,
            path: source.path.clone(),
            source_protocol: source.protocol,
            frame_rx,
            frame_tx,
            video_child: Arc::new(Mutex::new(None)),
            audio_child: Arc::new(Mutex::new(None)),
            shared,
            audio: None,
            audio_volume: None,
            audio_issue: None,
            http_headers: Vec::new().into_boxed_slice(),
            spawn_config: SpawnConfig {
                hwdec: cfg.hwdec,
                video: cfg.video,
                audio: cfg.audio,
                audio_track: None,
                video_filters: Vec::new(),
                audio_filters: Vec::new(),
                extra_args: Vec::new(),
                smooth_motion,
            },
            started_at: Instant::now(),
            paused_accum: 0.0,
            position_base: 0.0,
            speed,
            volume: initial_volume,
            muted: false,
            paused: false,
            video_enabled: cfg.video,
            audio_enabled: cfg.audio,
            hwdec: cfg.hwdec,
            audio_track: None,
            subtitle_track: None,
            subtitle_path: None,
            subtitle_cache: create_subtitle_cache_dir(),
            video_filters: Vec::new(),
            audio_filters: Vec::new(),
            extra_args: Vec::new(),
            loop_file: false,
            native_fps,
            smooth_motion,
            display_hz,
            frames_sent,
            generation: 0,
            chapter: None,
            rust: Some(backend),
        })
    }

    /// Backend handling decode for this engine.
    pub fn backend_label(&self) -> &'static str {
        if self.rust.is_some() {
            "Rust"
        } else {
            "FFmpeg"
        }
    }

    /// Move this engine onto a dedicated command thread. Submission and reply
    /// polling are non-blocking; FFmpeg restarts and extraction stay off the UI.
    pub fn spawn_command_queue(self) -> io::Result<EngineCommandQueue> {
        let (request_tx, request_rx) = sync_channel(ENGINE_COMMAND_CAPACITY);
        let generation = Arc::new(AtomicU64::new(1));
        let worker_generation = generation.clone();
        let join = thread::Builder::new()
            .name("nova-engine-commands".into())
            .spawn(move || run_engine_commands(self, request_rx, worker_generation))?;
        Ok(EngineCommandQueue {
            commands: EngineCommands {
                requests: request_tx,
                generation,
            },
            join: Some(join),
        })
    }

    /// Apply a backend-neutral command on the engine thread. Each command
    /// reports its own error and never blocks the submitting caller.
    fn apply_command(&mut self, command: EngineCommand) -> Result<(), EngineError> {
        match command {
            EngineCommand::SelectAudioTrack(selection) => self.select_audio_track(selection),
            EngineCommand::SelectSubtitleTrack(selection) => self.select_subtitle_track(selection),
            EngineCommand::SeekChapter(index) => self.seek_chapter(index),
            EngineCommand::NextChapter => self.step_chapter(true),
            EngineCommand::PreviousChapter => self.step_chapter(false),
        }
    }

    pub fn select_audio_track(&mut self, selection: TrackSelection) -> Result<(), EngineError> {
        if let Some(rust) = &self.rust {
            let (target_slot, track_id) = match selection {
                TrackSelection::Auto => {
                    let first = self.info.audio_tracks.first().map(|track| track.index);
                    (None, first)
                }
                TrackSelection::Disabled => (Some(u32::MAX), None),
                TrackSelection::Stream(index) => {
                    if !self
                        .info
                        .audio_tracks
                        .iter()
                        .any(|track| track.index == index)
                    {
                        return Err(EngineError::recoverable(
                            EngineErrorKind::Unsupported,
                            format!(
                                "audio stream {index} is not present in {}",
                                source_display(&self.path)
                            ),
                        ));
                    }
                    (Some(index), Some(index))
                }
            };
            rust.player.select_audio_track(track_id).map_err(|error| {
                EngineError::recoverable(EngineErrorKind::Unsupported, error.to_string())
            })?;
            self.audio_track = target_slot;
            return Ok(());
        }
        let target = match selection {
            TrackSelection::Auto => None,
            TrackSelection::Disabled => Some(u32::MAX),
            TrackSelection::Stream(index) => {
                if !self
                    .info
                    .audio_tracks
                    .iter()
                    .any(|track| track.index == index)
                {
                    return Err(EngineError::recoverable(
                        EngineErrorKind::Unsupported,
                        format!(
                            "audio stream {index} is not present in {}",
                            source_display(&self.path)
                        ),
                    ));
                }
                Some(index)
            }
        };
        if target == self.audio_track {
            return Ok(());
        }
        let previous = self.audio_track;
        let at = self.position();
        self.audio_track = target;
        if let Err(error) = self.restart_at(at, "audio track change") {
            self.audio_track = previous;
            if let Err(rollback) = self.restart_at(at, "audio track rollback") {
                return Err(EngineError::new(
                    error.severity,
                    error.kind,
                    format!("{error}; rollback also failed: {rollback}"),
                ));
            }
            return Err(error);
        }
        Ok(())
    }

    fn seek_chapter(&mut self, index: usize) -> Result<(), EngineError> {
        let Some(chapter) = self.info.chapters.get(index) else {
            return Err(EngineError::recoverable(
                EngineErrorKind::SeekRestart,
                format!(
                    "chapter {index} does not exist in {} ({} chapters available)",
                    source_display(&self.path),
                    self.info.chapters.len()
                ),
            ));
        };
        // Chapter starts are absolute positions; the index is never used as a time.
        let start = chapter.start;
        if self.rust.is_some() {
            self.seek(start);
            self.chapter = Some(index);
            return Ok(());
        }
        self.restart_at(start, "chapter seek")?;
        self.chapter = Some(index);
        Ok(())
    }

    fn step_chapter(&mut self, forward: bool) -> Result<(), EngineError> {
        match chapter_step(self.chapter, self.info.chapters.len(), forward) {
            Some(index) => self.seek_chapter(index),
            None => Ok(()), // boundary: no wrap
        }
    }

    /// Current/next/previous chapter indices, with no wrap at either boundary.
    pub fn chapter_state(&self) -> ChapterState {
        chapter_state_at(self.chapter, self.info.chapters.len())
    }

    /// Extract and select an embedded text track. Uses pure-Rust extraction on
    /// the Rust backend; FFmpeg performs extraction on the FFmpeg backend.
    pub fn select_subtitle_track(&mut self, selection: TrackSelection) -> Result<(), EngineError> {
        if self.rust.is_some() {
            let index = match selection {
                TrackSelection::Auto => {
                    if let Some(rust) = &self.rust {
                        let _ = rust.player.select_subtitle_track(None);
                    }
                    self.subtitle_track = None;
                    self.clear_subtitle_asset();
                    return Ok(());
                }
                TrackSelection::Disabled => {
                    if let Some(rust) = &self.rust {
                        let _ = rust.player.select_subtitle_track(None);
                    }
                    self.subtitle_track = Some(u32::MAX);
                    self.clear_subtitle_asset();
                    return Ok(());
                }
                TrackSelection::Stream(index) => index,
            };
            let Some(track) = self
                .info
                .subtitle_tracks
                .iter()
                .find(|track| track.index == index)
            else {
                return Err(EngineError::recoverable(
                    EngineErrorKind::Unsupported,
                    format!(
                        "subtitle stream {index} is not present in {}",
                        source_display(&self.path)
                    ),
                ));
            };
            if subtitle_asset_format(&track.codec).is_none() {
                return Err(EngineError::recoverable(
                    EngineErrorKind::Unsupported,
                    format!(
                        "subtitle stream {index} uses bitmap codec '{}'; the native engine can only extract text subtitles",
                        track.codec
                    ),
                ));
            }
            let extracted = {
                let rust = self.rust.as_ref().expect("rust backend");
                rust.player
                    .select_subtitle_track(Some(index))
                    .map_err(|error| {
                        EngineError::recoverable(EngineErrorKind::Unsupported, error.to_string())
                    })?;
                rust.player.extract_subtitle_track(index).map_err(|error| {
                    EngineError::recoverable(EngineErrorKind::Unsupported, error.to_string())
                })?
            };
            let path = self.write_rust_subtitle_asset(index, &extracted)?;
            if self.subtitle_path.as_deref() != Some(path.as_path()) {
                self.clear_subtitle_asset();
            }
            self.subtitle_track = Some(index);
            self.subtitle_path = Some(path);
            return Ok(());
        }
        let index = match selection {
            TrackSelection::Auto => {
                self.subtitle_track = None;
                self.clear_subtitle_asset();
                return Ok(());
            }
            TrackSelection::Disabled => {
                self.subtitle_track = Some(u32::MAX);
                self.clear_subtitle_asset();
                return Ok(());
            }
            TrackSelection::Stream(index) => index,
        };
        let Some(track) = self
            .info
            .subtitle_tracks
            .iter()
            .find(|track| track.index == index)
        else {
            return Err(EngineError::recoverable(
                EngineErrorKind::Unsupported,
                format!(
                    "subtitle stream {index} is not present in {}",
                    source_display(&self.path)
                ),
            ));
        };
        let Some(format) = subtitle_asset_format(&track.codec) else {
            return Err(EngineError::recoverable(
                EngineErrorKind::Unsupported,
                format!(
                    "subtitle stream {index} uses bitmap codec '{}'; the native engine can only extract text subtitles",
                    track.codec
                ),
            ));
        };
        let path = self.extract_subtitle_asset(index, format)?;
        if self.subtitle_path.as_deref() != Some(path.as_path()) {
            self.clear_subtitle_asset();
        }
        self.subtitle_track = Some(index);
        self.subtitle_path = Some(path);
        Ok(())
    }

    fn clear_subtitle_asset(&mut self) {
        if let Some(previous) = self.subtitle_path.take() {
            // Only engine-created cache files are ours to delete; an external
            // subtitle path belongs to the user.
            if previous.starts_with(&self.subtitle_cache) {
                let _ = fs::remove_file(previous);
            }
        }
    }

    /// Write pure-Rust extracted embedded subtitle cues into the engine-owned
    /// cache as a standard SRT asset under `MAX_SUBTITLE_ASSET_BYTES`.
    fn write_rust_subtitle_asset(
        &self,
        index: u32,
        track: &nova_app_engine::SubtitleTrack,
    ) -> Result<PathBuf, EngineError> {
        let mut content = String::new();
        for (i, cue) in track.cues.iter().enumerate() {
            let start = format_srt_timestamp(cue.start);
            let end = format_srt_timestamp(cue.end.max(cue.start));
            content.push_str(&format!("{}\n{start} --> {end}\n{}\n\n", i + 1, cue.text));
            if content.len() as u64 > MAX_SUBTITLE_ASSET_BYTES {
                return Err(EngineError::recoverable(
                    EngineErrorKind::Pipeline,
                    format!(
                        "extracted subtitle stream {index} exceeds the {MAX_SUBTITLE_ASSET_BYTES}-byte limit"
                    ),
                ));
            }
        }
        let target = self.subtitle_cache.join(format!("stream-{index}.srt"));
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(|error| {
                EngineError::recoverable(
                    EngineErrorKind::Io,
                    format!("could not create subtitle cache: {error}"),
                )
            })?;
        }
        fs::write(&target, content).map_err(|error| {
            EngineError::recoverable(
                EngineErrorKind::Io,
                format!("could not write extracted subtitle stream {index}: {error}"),
            )
        })?;
        Ok(target)
    }

    /// Extract a text subtitle stream into the engine-owned cache under a hard
    /// byte cap and wall-clock budget; ffmpeg performs the format conversion.
    fn extract_subtitle_asset(
        &self,
        index: u32,
        format: SubtitleAssetFormat,
    ) -> Result<PathBuf, EngineError> {
        let path = self
            .subtitle_cache
            .join(format!("stream-{index}.{}", format.extension()));
        let limit = u32::try_from(MAX_SUBTITLE_ASSET_BYTES)
            .unwrap_or(u32::MAX)
            .to_string();
        let mut cmd = FfmpegCommand::new();
        cmd.args(["-v", "error", "-nostdin", "-y"]);
        if let Some(headers) = self.source_protocol.http_headers_arg(&self.http_headers) {
            cmd.args(["-headers", &headers]);
        }
        if self.source_protocol.is_http_family() {
            cmd.args(["-rw_timeout", "15000000"]);
        }
        cmd.arg("-i").arg(&self.path);
        cmd.args([
            "-map",
            &format!("0:{index}"),
            "-an",
            "-vn",
            "-dn",
            "-c:s",
            format.ffmpeg_name(),
        ]);
        cmd.args(["-fs", &limit]);
        cmd.arg(&path);
        let mut child = cmd
            .spawn()
            .map_err(|error| ffmpeg_spawn_error("subtitle extraction", &self.path, error))?;
        let diagnostics = child.take_stderr().map(|stderr| {
            let (tx, rx) = channel();
            let _ = thread::Builder::new()
                .name("nova-subtitle-stderr".into())
                .spawn(move || {
                    let mut reader = BufReader::new(stderr);
                    let mut line = String::new();
                    let mut text = String::new();
                    while matches!(
                        read_bounded_line(&mut reader, &mut line, MAX_ERROR_BYTES),
                        Ok(count) if count > 0
                    ) {
                        text.push_str(&line);
                        if text.len() >= MAX_ERROR_BYTES {
                            break;
                        }
                    }
                    let _ = tx.send(text);
                });
            rx
        });
        let status = wait_child_bounded(
            &mut child,
            SUBTITLE_EXTRACT_TIMEOUT,
            "subtitle extraction",
            &self.path,
        );
        let detail = diagnostics
            .and_then(|rx| rx.recv_timeout(Duration::from_secs(1)).ok())
            .unwrap_or_default();
        let status = match status {
            Ok(status) => status,
            Err(error) => {
                let _ = fs::remove_file(&path);
                return Err(error);
            }
        };
        if !status.success() {
            let _ = fs::remove_file(&path);
            let suffix = if detail.trim().is_empty() {
                String::new()
            } else {
                format!(": {}", redact_urls_in_text(&detail).trim())
            };
            return Err(EngineError::recoverable(
                EngineErrorKind::Decode,
                format!(
                    "could not extract subtitle stream {index} from {}{suffix}",
                    source_display(&self.path)
                ),
            ));
        }
        let size = fs::metadata(&path)
            .map(|meta| meta.len())
            .unwrap_or(u64::MAX);
        if size > MAX_SUBTITLE_ASSET_BYTES {
            let _ = fs::remove_file(&path);
            return Err(EngineError::recoverable(
                EngineErrorKind::Decode,
                format!(
                    "extracted subtitle stream {index} exceeds the {MAX_SUBTITLE_ASSET_BYTES}-byte limit"
                ),
            ));
        }
        Ok(path)
    }

    /// Select an already-resolved external subtitle file. This records the
    /// path; text rendering belongs to the subtitle layer, not the decoder.
    fn select_external_subtitle(&mut self, path: PathBuf) -> Result<(), EngineError> {
        if path.as_os_str().is_empty() {
            return Err(EngineError::recoverable(
                EngineErrorKind::Io,
                "external subtitle path is empty",
            ));
        }
        self.subtitle_track = None;
        self.clear_subtitle_asset();
        self.subtitle_path = Some(path);
        Ok(())
    }

    /// Cached text subtitle asset currently selected, if any.
    pub fn subtitle_asset_path(&self) -> Option<&Path> {
        self.subtitle_path.as_deref()
    }

    fn spawn_pipelines(&mut self, at: f64) -> Result<(), EngineError> {
        let want_video = self.info.has_video && self.video_enabled;
        let audio_player = self.audio.as_ref().map(|output| output.player.clone());
        let want_audio = self.info.has_audio
            && self.audio_enabled
            && self.audio_track != Some(u32::MAX)
            && audio_player.is_some();
        if !want_video && !want_audio {
            return Err(EngineError::fatal(
                EngineErrorKind::NoStreams,
                "no playable pipelines remain (check audio/video track settings)",
            ));
        }

        // A fresh generation prevents an old reader from observing stop=false after a seek.
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let speed = if self.speed.is_finite() {
            self.speed.clamp(0.05, 16.0)
        } else {
            1.0
        };
        let pending = usize::from(want_video) + usize::from(want_audio);
        let shared = Arc::new(Shared::new(
            self.paused,
            speed,
            self.volume,
            self.muted,
            pending,
        ));
        for pipeline in [Pipeline::Video, Pipeline::Audio] {
            shared.pipeline_generation[pipeline.index()].store(generation, Ordering::SeqCst);
        }
        shared.audio_present.store(false, Ordering::SeqCst);
        shared.audio_appended_samples.store(0, Ordering::SeqCst);
        shared.last_audio_append_nanos.store(0, Ordering::SeqCst);
        shared.set_audio_base_media(at);
        if let Ok(mut player) = shared.audio_player.lock() {
            *player = None;
        }
        self.shared = shared.clone();
        shared.rebase_clock(Instant::now(), at, speed as f64, false);
        if self.paused {
            if let Ok(mut clock) = shared.clock.lock() {
                clock.set_paused(Instant::now(), at, true);
            }
        }
        if !self.info.duration.is_finite() || self.info.duration <= 0.0 {
            let source_kind = if self.source_protocol.allows_unknown_duration() {
                "live source "
            } else {
                ""
            };
            set_error(
                &shared,
                &EngineError::recoverable(
                    EngineErrorKind::Duration,
                    format!(
                        "duration is unknown for {source_kind}{}; seek limits and end-of-file position estimates are unavailable",
                        source_display(&self.path)
                    ),
                ),
            );
        }
        let audio_issue = self.audio_issue.as_ref().filter(|_| {
            want_video
                && self.info.has_audio
                && self.audio_enabled
                && self.audio_track != Some(u32::MAX)
                && self.audio.is_none()
        });
        if let Some(issue) = audio_issue {
            set_error(
                &shared,
                &EngineError::recoverable(EngineErrorKind::AudioOutput, issue.clone()),
            );
        }
        let seek = format!("{at:.3}");
        let mut failures = Vec::new();
        let mut video_running = false;
        let mut audio_running = false;

        if want_video {
            let (video_width, video_height) = render_dimensions(self.info.width, self.info.height);
            let result = match video_frame_size(video_width, video_height) {
                Ok(frame_size) => self.spawn_video_pipeline(&seek, frame_size, shared.clone()),
                Err(error) => Err(error),
            };
            match result {
                Ok(()) => video_running = true,
                Err(error) => {
                    finish_pipeline(&shared, Pipeline::Video);
                    failures.push(error.message.clone());
                    if want_audio {
                        set_error(
                            &shared,
                            &EngineError::recoverable(
                                error.kind,
                                format!("{}; continuing with audio only", error.message),
                            ),
                        );
                    } else {
                        return Err(error);
                    }
                }
            }
        }

        if want_audio {
            let player = match audio_player {
                Some(player) => player,
                None => {
                    return Err(EngineError::fatal(
                        EngineErrorKind::AudioOutput,
                        "audio output disappeared while starting playback",
                    ));
                }
            };
            let manage_volume = !self
                .audio_volume
                .as_ref()
                .is_some_and(|volume| volume.worker.is_some());
            match self.spawn_audio_pipeline(&seek, speed, player, shared.clone(), manage_volume) {
                Ok(()) => {
                    audio_running = true;
                    if let Some(audio) = &self.audio {
                        if let Ok(mut slot) = shared.audio_player.lock() {
                            *slot = Some(audio.player.clone());
                        }
                        shared.audio_present.store(true, Ordering::SeqCst);
                    }
                }
                Err(error) => {
                    finish_pipeline(&shared, Pipeline::Audio);
                    failures.push(error.message.clone());
                    if video_running {
                        set_error(
                            &shared,
                            &EngineError::recoverable(
                                error.kind,
                                format!("{}; continuing with video only", error.message),
                            ),
                        );
                    }
                }
            }
        }

        if !video_running && !audio_running {
            self.kill_children();
            return Err(EngineError::fatal(
                EngineErrorKind::Pipeline,
                format!(
                    "could not start any playable pipeline for {}: {}",
                    source_display(&self.path),
                    failures.join("; ")
                ),
            ));
        }

        self.finish_spawn(at);
        self.spawn_config = self.current_spawn_config();
        Ok(())
    }

    fn current_spawn_config(&self) -> SpawnConfig {
        SpawnConfig {
            hwdec: self.hwdec,
            video: self.video_enabled,
            audio: self.audio_enabled,
            audio_track: self.audio_track,
            video_filters: self.video_filters.clone(),
            audio_filters: self.audio_filters.clone(),
            extra_args: self.extra_args.clone(),
            smooth_motion: self.smooth_motion,
        }
    }

    fn spawn_video_pipeline(
        &mut self,
        seek: &str,
        frame_size: usize,
        shared: Arc<Shared>,
    ) -> Result<(), EngineError> {
        let generation = shared.pipeline_generation[Pipeline::Video.index()].load(Ordering::SeqCst);
        let (pts_tx, pts_rx) = sync_channel(PTS_QUEUE_CAPACITY);
        let (w, h) = render_dimensions(self.info.width, self.info.height);
        let mut cmd = FfmpegCommand::new();
        // showinfo logs at info level; keep ffmpeg's level prefix so the
        // diagnostics reader can separate frame timestamps from errors.
        cmd.args(["-v", "level+info", "-nostdin", "-hide_banner"]);
        if let Some(headers) = self.source_protocol.http_headers_arg(&self.http_headers) {
            cmd.args(["-headers", &headers]);
        }
        if self.source_protocol.is_http_family() {
            cmd.args(["-rw_timeout", "15000000"]);
        }
        if self.hwdec {
            cmd.args(["-hwaccel", "auto"]); // ffmpeg falls back to software automatically
        }
        cmd.args(["-ss", seek]);
        cmd.arg("-i").arg(&self.path);
        cmd.args(["-map", "0:v:0", "-an", "-sn", "-dn"]);
        // rawvideo carries no timestamps or dimensions. Autorotation plus this
        // final scale guarantees the probed (possibly swapped) canvas size.
        let speed = f64::from(self.speed);
        let smooth_fps =
            display::smoothing_fps(self.smooth_motion, self.native_fps, speed, self.display_hz);
        let filters = video_filter_chain(
            &self.video_filters,
            self.native_fps,
            speed,
            self.display_hz,
            smooth_fps,
            w,
            h,
        );
        for a in &self.extra_args {
            cmd.arg(a);
        }
        cmd.args(["-vf", &filters.join(",")]);
        cmd.args([
            "-f",
            "rawvideo",
            "-pix_fmt",
            "bgra",
            "-fps_mode",
            "passthrough",
            "pipe:1",
        ]);
        let mut child = cmd
            .spawn()
            .map_err(|e| ffmpeg_spawn_error("video decoding", &self.path, e))?;
        let Some(stdout) = child.take_stdout() else {
            terminate_handle(Box::new(child));
            return Err(EngineError::fatal(
                EngineErrorKind::Pipeline,
                format!(
                    "ffmpeg did not pipe video output for {}",
                    source_display(&self.path)
                ),
            ));
        };
        if let Some(stderr) = child.take_stderr() {
            spawn_stderr_reader(
                stderr,
                shared.clone(),
                Pipeline::Video,
                &self.path,
                generation,
                Some(pts_tx.clone()),
            );
        }

        let slot = Arc::new(Mutex::new(None));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(child));
        self.video_child = slot.clone();
        spawn_watchdog(
            slot.clone(),
            shared.clone(),
            Pipeline::Video,
            &self.path,
            generation,
        );

        let fps = smooth_fps.unwrap_or(self.native_fps);
        let lead = display::present_lead(self.display_hz);
        let late_limit = display::late_limit(self.display_hz, fps, speed);
        let frames_sent = self.frames_sent.clone();
        let tx = self.frame_tx.clone();
        let reader_shared = shared.clone();
        let path = self.path.clone();
        let (done_tx, done_rx) = sync_channel(1);
        shared
            .readers_done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((Pipeline::Video, done_rx));
        let worker = std::thread::Builder::new()
            .name("nova-video-reader".into())
            .spawn(move || {
                video_reader(
                    stdout,
                    VideoFormat {
                        width: w,
                        height: h,
                        frame_size,
                        fps,
                        lead,
                        late_limit,
                        generation,
                        pts: Some(pts_rx),
                        frames_sent,
                    },
                    reader_shared,
                    tx,
                    path,
                );
                let _ = done_tx.send(());
            });
        if let Err(e) = worker {
            terminate_child(&slot);
            finish_pipeline(&shared, Pipeline::Video);
            return Err(EngineError::fatal(
                EngineErrorKind::Io,
                format!(
                    "could not start video reader for {}: {e}",
                    source_display(&self.path)
                ),
            ));
        }
        Ok(())
    }

    fn spawn_audio_pipeline(
        &mut self,
        seek: &str,
        speed: f32,
        player: Arc<rodio::Player>,
        shared: Arc<Shared>,
        manage_volume: bool,
    ) -> Result<(), EngineError> {
        let generation = shared.pipeline_generation[Pipeline::Audio.index()].load(Ordering::SeqCst);
        let mut cmd = FfmpegCommand::new();
        cmd.args(["-v", "error", "-nostdin", "-hide_banner"]);
        if let Some(headers) = self.source_protocol.http_headers_arg(&self.http_headers) {
            cmd.args(["-headers", &headers]);
        }
        if self.source_protocol.is_http_family() {
            cmd.args(["-rw_timeout", "15000000"]);
        }
        cmd.args(["-ss", seek]);
        cmd.arg("-i").arg(&self.path);
        cmd.args(["-vn", "-sn", "-dn"]);
        if let Some(track) = self.audio_track {
            cmd.args(["-map", &format!("0:{track}")]);
        } else {
            cmd.args(["-map", "0:a:0"]);
        }
        let mut af = atempo_filters(speed);
        af.extend(self.audio_filters.iter().cloned());
        if !af.is_empty() {
            cmd.args(["-af", &af.join(",")]);
        }
        let rate = AUDIO_RATE.to_string();
        let channels = AUDIO_CHANNELS.to_string();
        cmd.args([
            "-f",
            "f32le",
            "-acodec",
            "pcm_f32le",
            "-ar",
            &rate,
            "-ac",
            &channels,
            "pipe:1",
        ]);
        let mut child = cmd
            .spawn()
            .map_err(|e| ffmpeg_spawn_error("audio decoding", &self.path, e))?;
        let Some(stdout) = child.take_stdout() else {
            terminate_handle(Box::new(child));
            return Err(EngineError::fatal(
                EngineErrorKind::Pipeline,
                format!(
                    "ffmpeg did not pipe audio output for {}",
                    source_display(&self.path)
                ),
            ));
        };
        if let Some(stderr) = child.take_stderr() {
            spawn_stderr_reader(
                stderr,
                shared.clone(),
                Pipeline::Audio,
                &self.path,
                generation,
                None,
            );
        }

        let slot = Arc::new(Mutex::new(None));
        *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(child));
        self.audio_child = slot.clone();
        spawn_watchdog(
            slot.clone(),
            shared.clone(),
            Pipeline::Audio,
            &self.path,
            generation,
        );

        let reader_shared = shared.clone();
        let path = self.path.clone();
        let (done_tx, done_rx) = sync_channel(1);
        shared
            .readers_done
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push((Pipeline::Audio, done_rx));
        let worker = std::thread::Builder::new()
            .name("nova-audio-reader".into())
            .spawn(move || {
                audio_reader(
                    stdout,
                    player,
                    reader_shared,
                    path,
                    manage_volume,
                    generation,
                );
                let _ = done_tx.send(());
            });
        if let Err(e) = worker {
            terminate_child(&slot);
            finish_pipeline(&shared, Pipeline::Audio);
            return Err(EngineError::fatal(
                EngineErrorKind::Io,
                format!(
                    "could not start audio reader for {}: {e}",
                    source_display(&self.path)
                ),
            ));
        }
        Ok(())
    }

    fn finish_spawn(&mut self, at: f64) {
        self.position_base = at;
        self.paused_accum = 0.0;
        self.started_at = Instant::now();
        if let Some(audio) = &self.audio {
            if self.paused {
                audio.player.pause();
            } else {
                // Queue reset pauses; a running seek/speed change must resume it.
                audio.player.play();
            }
        }
    }

    pub fn seek(&mut self, to: f64) {
        if let Some(rust) = &self.rust {
            if !to.is_finite() {
                rust.set_error("seek failed: position must be a finite number of seconds");
                return;
            }
            let at = if self.info.duration > 0.0 {
                to.clamp(0.0, self.info.duration)
            } else {
                to.max(0.0)
            };
            rust.seek(at);
            if !self.paused {
                // FFmpeg restarts its pipelines and resumes; mirror that so a
                // seek after natural EOF continues from the new position.
                rust.send(RustCommand::Play);
            }
            self.chapter = self.info.chapter_at(at).map(|(index, _)| index);
            return;
        }
        if let Err(e) = self.restart_at(to, "seek") {
            eprintln!("nova: {e}");
        } else {
            // Keep next/previous chapter relative to where the seek landed.
            self.chapter = self.info.chapter_at(to).map(|(index, _)| index);
        }
    }

    fn restart_at(&mut self, to: f64, operation: &str) -> Result<(), EngineError> {
        if !to.is_finite() {
            let error = EngineError::recoverable(
                EngineErrorKind::SeekRestart,
                format!("{operation} failed: position must be a finite number of seconds"),
            );
            set_error(&self.shared, &error);
            return Err(error);
        }
        let previous = self.position();
        self.kill_children();
        while let Ok(frame) = self.frame_rx.try_recv() {
            drop(frame);
        }
        if let Some(audio) = &self.audio {
            if let Err(error) = clear_audio_queue(&audio.player) {
                let error = EngineError::new(
                    EngineErrorSeverity::Fatal,
                    EngineErrorKind::AudioOutput,
                    format!("{operation} failed: could not reset the audio queue: {error}"),
                );
                set_error(&self.shared, &error);
                self.mark_ended(previous);
                return Err(error);
            }
        }
        let at = if self.info.duration > 0.0 {
            to.clamp(0.0, self.info.duration)
        } else {
            to.max(0.0)
        };
        if let Err(error) = self.spawn_pipelines(at) {
            self.kill_children();
            let error = EngineError::new(
                error.severity,
                error.kind,
                format!("{operation} failed at {at:.3}s: {}", error.message),
            );
            set_error(&self.shared, &error);
            self.mark_ended(previous);
            return Err(error);
        }
        Ok(())
    }

    pub fn set_speed(&mut self, speed: f32) {
        if let Some(rust) = &self.rust {
            if !speed.is_finite() {
                rust.set_error("speed change ignored: speed must be a finite number");
                return;
            }
            let speed = clamp_rust_speed(speed);
            // Settings re-applies speed after open; skip a redundant command
            // so the tempo stage is not rebuilt for the same rate.
            if (speed - self.speed).abs() <= 1e-6 {
                return;
            }
            rust.send(RustCommand::SetSpeed(f64::from(speed)));
            self.speed = speed;
            return;
        }
        if !speed.is_finite() {
            set_error(
                &self.shared,
                &EngineError::recoverable(
                    EngineErrorKind::SeekRestart,
                    "speed change ignored: speed must be a finite number",
                ),
            );
            return;
        }
        let clamped = speed.clamp(0.05, 16.0);
        // Skip only truly redundant restarts: settings callers rely on set_speed
        // to apply changed decoder options even when the speed value is unchanged.
        if clamped == self.speed && self.spawn_config == self.current_spawn_config() {
            return;
        }
        let previous_speed = self.speed;
        let at = self.position();
        self.speed = clamped;
        if let Err(e) = self.restart_at(at, "speed change") {
            self.speed = previous_speed;
            eprintln!("nova: {e}");
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        if paused == self.paused {
            return;
        }
        if let Some(rust) = &self.rust {
            rust.send(if paused {
                RustCommand::Pause
            } else {
                RustCommand::Play
            });
            self.paused = paused;
            return;
        }
        let now = Instant::now();
        let pos = self.position();
        if paused {
            self.paused_accum = self.position() - self.position_base;
            self.shared.paused.store(true, Ordering::SeqCst);
            if let Some(audio) = &self.audio {
                audio.player.pause();
            }
            if let Ok(mut clock) = self.shared.clock.lock() {
                clock.set_paused(now, pos, true);
            }
        } else {
            self.position_base += self.paused_accum; // fold paused time back in
            self.paused_accum = 0.0;
            self.started_at = Instant::now();
            self.shared.paused.store(false, Ordering::SeqCst);
            if let Some(audio) = &self.audio {
                audio.player.play();
            }
            if let Ok(mut clock) = self.shared.clock.lock() {
                clock.set_paused(now, pos, false);
            }
        }
        self.paused = paused;
    }

    pub fn set_volume(&mut self, volume: f32) {
        if !volume.is_finite() {
            return;
        }
        if let Some(rust) = &self.rust {
            self.volume = if headless_muted() {
                0.0
            } else {
                volume.clamp(0.0, 1.0)
            };
            rust.send(RustCommand::SetVolume(f64::from(self.volume)));
            return;
        }
        self.volume = if headless_muted() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        self.shared
            .volume_bits
            .store(self.volume.to_bits() as u64, Ordering::SeqCst);
        self.update_audio_volume();
    }

    /// Push a new EQ/processing config to the native audio feeder. No-op on
    /// the FFmpeg backend, which keeps its own filter arguments.
    pub fn set_audio_dsp(&mut self, dsp: AudioDsp) {
        if let Some(rust) = &self.rust {
            rust.send(RustCommand::SetAudioDsp(dsp));
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        if let Some(rust) = &self.rust {
            self.muted = muted;
            rust.send(RustCommand::SetMute(muted));
            return;
        }
        self.muted = muted;
        self.shared.muted.store(muted, Ordering::SeqCst);
        self.update_audio_volume();
    }

    fn update_audio_volume(&self) {
        if let Some(volume) = &self.audio_volume {
            volume.set(if self.muted { 0.0 } else { self.volume });
        }
    }

    pub fn audio_tracks(&self) -> &[TrackInfo] {
        &self.info.audio_tracks
    }

    pub fn subtitle_tracks(&self) -> &[TrackInfo] {
        &self.info.subtitle_tracks
    }

    pub fn chapters(&self) -> &[ChapterInfo] {
        &self.info.chapters
    }

    pub fn selected_audio_track(&self) -> TrackSelection {
        TrackSelection::from_stream_index(self.audio_track)
    }

    /// Selection intent only. Native embedded-subtitle extraction and rendering
    /// are not implemented, so this does not imply a visible subtitle stream.
    pub fn selected_subtitle_track(&self) -> TrackSelection {
        TrackSelection::from_stream_index(self.subtitle_track)
    }

    pub fn chapter_at(&self, at_time: f64) -> Option<(usize, &ChapterInfo)> {
        self.info.chapter_at(at_time)
    }

    pub fn next_chapter(&self, at_time: f64) -> Option<(usize, &ChapterInfo)> {
        self.info.next_chapter(at_time)
    }

    pub fn previous_chapter(&self, at_time: f64) -> Option<(usize, &ChapterInfo)> {
        self.info.previous_chapter(at_time)
    }

    /// Current playback position in seconds (wall-clock estimate).
    pub fn position(&self) -> f64 {
        if let Some(rust) = &self.rust {
            return rust.position(self.info.duration);
        }
        self.reap_children();
        if self.shared.ended.load(Ordering::SeqCst) {
            return f64::from_bits(self.shared.ended_position.load(Ordering::SeqCst));
        }
        let speed = if self.speed.is_finite() {
            self.speed.clamp(0.05, 16.0) as f64
        } else {
            1.0
        };
        let wall_raw = if self.shared.paused.load(Ordering::SeqCst) {
            self.position_base + self.paused_accum
        } else {
            self.position_base + self.started_at.elapsed().as_secs_f64() * speed + self.paused_accum
        };
        let raw = if self.shared.audio_present.load(Ordering::SeqCst) {
            if let Some(media) = self.shared.audio_played_media(speed) {
                let stalled = !self.shared.paused.load(Ordering::SeqCst)
                    && self.started_at.elapsed() > Duration::from_secs(1)
                    && (media <= self.shared.audio_base_media() + 0.01 || media + 0.5 < wall_raw);
                if stalled {
                    wall_raw
                } else {
                    if !self.shared.paused.load(Ordering::SeqCst) {
                        self.shared.sync_audio_clock(Instant::now(), speed);
                    }
                    media
                }
            } else {
                wall_raw
            }
        } else {
            wall_raw
        };
        let position = self.clamp_position(raw);
        let pending = self.shared.pending.load(Ordering::SeqCst);
        if pending == 0
            && !self.shared.stop.load(Ordering::SeqCst)
            && self.info.duration > 0.0
            && raw < self.info.duration - 1.0
        {
            set_error(
                &self.shared,
                &EngineError::recoverable(
                    EngineErrorKind::Corrupt,
                    format!(
                        "decoded streams for {} ended at {raw:.3}s before the reported {:.3}s duration; the file may be truncated",
                        source_display(&self.path),
                        self.info.duration
                    ),
                ),
            );
        }
        if pending == 0 || (self.info.duration > 0.0 && raw >= self.info.duration) {
            self.shared.ended.store(true, Ordering::SeqCst);
            self.shared
                .ended_position
                .store(position.to_bits(), Ordering::SeqCst);
            self.stop_children();
        }
        position
    }

    pub fn eof_reached(&self) -> bool {
        if let Some(rust) = &self.rust {
            return rust.eof_reached(self.info.duration);
        }
        let position = self.position();
        self.shared.ended.load(Ordering::SeqCst)
            || (self.info.duration > 0.0 && position >= self.info.duration)
    }

    /// Allocation-free error snapshot for per-frame polling.
    pub fn error_snapshot(&self) -> Option<Arc<str>> {
        if let Some(rust) = &self.rust {
            rust.refresh();
            return rust.error_snapshot();
        }
        self.shared
            .stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .map(|error| Arc::clone(&error.message))
    }

    /// Last FFmpeg/runtime error, if any. This compatibility accessor allocates;
    /// prefer `error_snapshot()` or `error_detail()` in per-frame code.
    /// Spawn failures that abort opening are returned directly.
    pub fn error(&self) -> Option<String> {
        self.error_snapshot().as_deref().map(ToString::to_string)
    }

    /// Owned-string compatibility alias for `error()`.
    pub fn error_string(&self) -> Option<String> {
        self.error()
    }

    /// Structured form of the first error; fatal errors take precedence over fallback warnings.
    /// Cloning is allocation-free because the message is `Arc`-backed.
    pub fn error_detail(&self) -> Option<EngineError> {
        if let Some(rust) = &self.rust {
            rust.refresh();
            return rust.error_snapshot().map(|message| {
                EngineError::recoverable(EngineErrorKind::Pipeline, message.to_string())
            });
        }
        self.shared
            .stderr
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    pub fn try_recv_frame(&self) -> Option<VideoFrame> {
        if let Some(rust) = &self.rust {
            rust.refresh();
            let generation = rust.seek_generation.load(Ordering::Acquire);
            let frames = rust.player.frames();
            let mut latest = None;
            while let Ok(frame) = frames.try_recv() {
                if frame.generation != generation {
                    frames.recycle(frame);
                    continue;
                }
                if let Some(previous) = latest.replace(frame) {
                    frames.recycle(previous);
                }
            }
            let latest = latest?;
            return Some(VideoFrame {
                width: latest.width,
                height: latest.height,
                bgra: latest.bgra,
            });
        }
        let mut latest = self.frame_rx.try_recv().ok()?;
        for _ in 0..8 {
            let Ok(frame) = self.frame_rx.try_recv() else {
                break;
            };
            latest = frame; // keep only the newest frame; drop stale ones
        }
        Some(latest)
    }

    /// Return a consumed Rust-backend frame buffer to its pool. FFmpeg frames
    /// are not pooled, so this is a no-op there.
    pub fn recycle_frame(&self, frame: VideoFrame) {
        if let Some(rust) = &self.rust {
            rust.player.frames().recycle_buffer(frame.bgra);
        }
    }

    /// Frame pool accounting for the Rust backend, if selected.
    pub fn frame_pool_stats(&self) -> Option<nova_app_engine::PoolStats> {
        self.rust.as_ref().map(|rust| rust.player.pool_stats())
    }

    /// Configure an A-B loop on the Rust engine (`0.0 <= start < end`).
    pub fn set_ab_loop(
        &mut self,
        start: f64,
        end: f64,
    ) -> Result<nova_app_engine::AbLoop, EngineError> {
        let Some(rust) = &self.rust else {
            return Err(EngineError::recoverable(
                EngineErrorKind::Unsupported,
                "A-B loop control requires the Rust engine",
            ));
        };
        rust.player.set_ab_loop(start, end).map_err(|error| {
            EngineError::recoverable(EngineErrorKind::Unsupported, error.to_string())
        })
    }

    /// Clear the active A-B loop on the Rust engine.
    pub fn clear_ab_loop(&mut self) {
        if let Some(rust) = &self.rust {
            rust.player.clear_ab_loop();
        }
    }

    pub fn ab_loop(&self) -> Option<nova_app_engine::AbLoop> {
        self.rust.as_ref().and_then(|rust| rust.player.ab_loop())
    }

    /// Pause playback and advance by exactly one decoded video frame on the Rust engine.
    pub fn step_frame_forward(&mut self) -> Result<(), EngineError> {
        let Some(rust) = &self.rust else {
            return Err(EngineError::recoverable(
                EngineErrorKind::Unsupported,
                "forward frame-step requires the Rust engine",
            ));
        };
        self.paused = true;
        rust.player
            .step_frame_forward()
            .map_err(|error| EngineError::recoverable(EngineErrorKind::Pipeline, error.to_string()))
    }

    /// Lock-free real-time audio DSP controls (10-band EQ, ReplayGain/preamp,
    /// soft-knee limiter, A/V audio delay) when using the Rust engine.
    pub fn dsp_controls(&self) -> Option<Arc<nova_app_engine::DspControls>> {
        self.rust.as_ref().map(|rust| rust.player.dsp_controls())
    }

    /// Live audio engine telemetry snapshot when using the Rust engine.
    pub fn audio_telemetry(&self) -> Option<nova_app_engine::AudioTelemetry> {
        self.rust.as_ref().map(|rust| rust.player.audio_telemetry())
    }

    /// Active master clock mode (`AudioMaster` vs `MonotonicWall`) when using the Rust engine.
    pub fn clock_mode(&self) -> Option<nova_app_engine::ClockMode> {
        self.rust.as_ref().map(|rust| rust.player.clock_mode())
    }

    /// Rich pure-Rust probed [`nova_app_engine::RustMediaInfo`] (including
    /// H.264/HEVC SPS/VUI HDR10 metadata) when running on the Rust engine.
    pub fn rust_media_info(&self) -> Option<nova_app_engine::RustMediaInfo> {
        self.rust.as_ref().and_then(|rust| rust.player.media_info())
    }

    /// Evaluate conditional auto-profile rules against this engine's probed
    /// media metadata.
    pub fn evaluate_auto_profiles(
        &self,
        engine: &nova_app_engine::AutoProfileEngine,
    ) -> Option<nova_app_engine::ProfileEvaluation> {
        self.rust
            .as_ref()
            .map(|rust| rust.player.evaluate_auto_profiles(engine))
    }

    /// Update MPV-style display-resample configuration on the Rust engine.
    pub fn set_display_sync(&mut self, config: nova_app_engine::DisplaySyncConfig) {
        if let Some(rust) = &self.rust {
            rust.player.set_display_sync(config);
        }
    }

    /// Current display-sync configuration.
    pub fn display_sync(&self) -> nova_app_engine::DisplaySyncConfig {
        self.rust
            .as_ref()
            .map(|rust| rust.player.display_sync())
            .unwrap_or_else(nova_app_engine::DisplaySyncConfig::disabled)
    }

    /// Active micro-resample ratio for the current video FPS and display-sync config.
    pub fn display_sync_ratio(&self) -> f64 {
        self.rust
            .as_ref()
            .map(|rust| rust.player.display_sync_ratio())
            .unwrap_or(1.0)
    }

    /// Select a secondary embedded subtitle track for dual-subtitle display.
    pub fn select_secondary_subtitle_track(
        &mut self,
        selection: TrackSelection,
    ) -> Result<(), EngineError> {
        let Some(rust) = &self.rust else {
            return Err(EngineError::recoverable(
                EngineErrorKind::Unsupported,
                "dual subtitle selection requires the Rust engine",
            ));
        };
        let target = match selection {
            TrackSelection::Disabled | TrackSelection::Auto => None,
            TrackSelection::Stream(id) => Some(id),
        };
        rust.player
            .select_secondary_subtitle_track(target)
            .map_err(|error| {
                EngineError::recoverable(EngineErrorKind::Unsupported, error.to_string())
            })
    }

    /// Currently selected secondary embedded subtitle track.
    pub fn selected_secondary_subtitle_track(&self) -> TrackSelection {
        match self
            .rust
            .as_ref()
            .and_then(|rust| rust.player.selected_secondary_subtitle_track())
        {
            Some(id) => TrackSelection::Stream(id),
            None => TrackSelection::Disabled,
        }
    }

    /// Discover sidecar external subtitles (`.ass`/`.ssa`/`.srt`/`.vtt`/`.sup`)
    /// next to a local media file.
    pub fn discover_external_subtitles(&self) -> Vec<nova_app_engine::DiscoveredSubtitle> {
        if self.source_protocol.is_remote() {
            return Vec::new();
        }
        nova_app_engine::discover_external_subtitles(&self.path)
    }

    /// Construct a fresh pure-Rust [`nova_app_engine::SubtitleCompositor`] for
    /// dual-subtitle and HDR-aware overlay compositing.
    pub fn new_subtitle_compositor(&self) -> nova_app_engine::SubtitleCompositor {
        nova_app_engine::SubtitleCompositor::new()
    }

    /// One-shot host notice from the Rust backend (unsupported speed, smoothing).
    pub fn take_notice(&self) -> Option<String> {
        self.rust
            .as_ref()
            .and_then(RustBackend::take_notice)
            .map(|message| message.to_string())
    }

    /// Frames handed to the UI since this engine was opened.
    pub fn frames_sent(&self) -> u64 {
        self.frames_sent.load(Ordering::Acquire)
    }

    /// Shared counter for the UI redraw pump. It only ever increases.
    pub fn frame_counter(&self) -> Arc<AtomicU64> {
        self.frames_sent.clone()
    }

    fn clamp_position(&self, at: f64) -> f64 {
        if self.info.duration > 0.0 {
            at.clamp(0.0, self.info.duration)
        } else {
            at.max(0.0)
        }
    }

    fn mark_ended(&self, at: f64) {
        let at = self.clamp_position(at);
        self.shared.ended.store(true, Ordering::SeqCst);
        self.shared
            .ended_position
            .store(at.to_bits(), Ordering::SeqCst);
        self.stop_children();
    }

    fn reap_child(slot: &ChildSlot, shared: &Shared, pipeline: Pipeline, path: &Path) {
        let status = {
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_mut() {
                Some(child) => match child.as_inner_mut().try_wait() {
                    Ok(status) => status,
                    Err(error) => {
                        set_error(
                            shared,
                            &pipeline_error(
                                shared,
                                pipeline,
                                path,
                                EngineErrorKind::Io,
                                format!("could not check decoder status: {error}"),
                            ),
                        );
                        None
                    }
                },
                None => None,
            }
        };
        if let Some(status) = status {
            *slot.lock().unwrap_or_else(|e| e.into_inner()) = None;
            if !status.success() {
                set_error(
                    shared,
                    &pipeline_error(
                        shared,
                        pipeline,
                        path,
                        EngineErrorKind::Corrupt,
                        format!(
                            "decoder exited with {status}; the media may be corrupt or unsupported"
                        ),
                    ),
                );
            }
        }
    }

    fn reap_children(&self) {
        Self::reap_child(&self.video_child, &self.shared, Pipeline::Video, &self.path);
        Self::reap_child(&self.audio_child, &self.shared, Pipeline::Audio, &self.path);
    }

    fn stop_children(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        for slot in [&self.video_child, &self.audio_child] {
            terminate_child(slot);
        }
        let readers = {
            let mut slots = self
                .shared
                .readers_done
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            std::mem::take(&mut *slots)
        };
        for (_pipeline, reader) in readers {
            // shortcut: std pipe reads are not cancellable; killing the direct child normally closes them, and the timeout prevents an indefinite UI wait.
            if reader.recv_timeout(READER_SHUTDOWN_TIMEOUT).is_err() {
                set_error(
                    &self.shared,
                    &EngineError::fatal(
                        EngineErrorKind::Timeout,
                        "a decoder reader did not shut down with its pipeline generation",
                    ),
                );
            }
        }
    }

    pub fn kill_children(&mut self) {
        self.stop_children();
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(volume) = &mut self.audio_volume {
            volume.stop();
        }
        self.kill_children();
    }
}

struct ReadChunk {
    filled: usize,
    eof: bool,
    error: Option<String>,
}

struct VideoFormat {
    width: u32,
    height: u32,
    frame_size: usize,
    /// Fallback frame rate when the decoder supplies no PTS.
    fps: f64,
    /// How early a frame must be queued for the refresh nearest its deadline.
    lead: Duration,
    /// Drop a frame later than this instead of showing it one refresh late.
    late_limit: Duration,
    generation: u64,
    /// PTS in seconds, one per decoded frame, captured from `showinfo`.
    pts: Option<Receiver<f64>>,
    /// Counts frames handed to the UI; the redraw pump watches it.
    frames_sent: Arc<AtomicU64>,
}

fn video_reader(
    mut stdout: impl Read,
    format: VideoFormat,
    shared: Arc<Shared>,
    tx: SyncSender<VideoFrame>,
    path: PathBuf,
) {
    let VideoFormat {
        width: w,
        height: h,
        frame_size,
        fps: native_fps,
        lead,
        late_limit,
        generation,
        pts: pts_rx,
        frames_sent,
    } = format;
    let report = |shared: &Shared, error: &EngineError| {
        if generation_current(shared, Pipeline::Video, generation) {
            set_error(shared, error);
        }
    };
    let finish = |shared: &Shared| {
        if generation_current(shared, Pipeline::Video, generation) {
            finish_pipeline(shared, Pipeline::Video);
        }
    };
    let mut last = Instant::now();
    let mut last_audio_sync = Instant::now();
    let mut last_audio_advance = Instant::now();
    let mut last_audio_media = f64::NAN;
    let mut audio_master_active = false;
    let mut no_pts_fallback = pts_rx.is_none();
    let mut pts_offset: Option<f64> = None;
    let mut prerolled = !shared.audio_present.load(Ordering::SeqCst);

    while !shared.stop.load(Ordering::SeqCst) && !shared.pipeline_stop[0].load(Ordering::SeqCst) {
        if shared.paused.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(10));
            last = Instant::now();
            continue;
        }

        let mut bgra = Vec::new();
        if bgra.try_reserve_exact(frame_size).is_err() {
            report(
                &shared,
                &pipeline_error(
                    &shared,
                    Pipeline::Video,
                    &path,
                    EngineErrorKind::VideoGeometry,
                    format!("could not allocate a {frame_size}-byte decoded frame"),
                ),
            );
            finish(&shared);
            return;
        }
        bgra.resize(frame_size, 0);
        let chunk = read_chunk(&mut stdout, &mut bgra);
        if chunk.filled > 0 {
            shared.progress[0].fetch_add(1, Ordering::SeqCst);
        }
        if chunk.eof || chunk.error.is_some() {
            if let Some(error) = chunk.error {
                report(
                    &shared,
                    &pipeline_error(
                        &shared,
                        Pipeline::Video,
                        &path,
                        EngineErrorKind::Read,
                        format!("could not read decoded video: {error}"),
                    ),
                );
            }
            if chunk.filled > 0 {
                report(
                    &shared,
                    &pipeline_error(
                        &shared,
                        Pipeline::Video,
                        &path,
                        EngineErrorKind::Corrupt,
                        format!(
                            "decoder ended with a partial video frame ({} of {} bytes); trailing frame skipped",
                            chunk.filled, frame_size
                        ),
                    ),
                );
            }
            break;
        }

        let raw_speed = f32::from_bits(shared.speed_bits.load(Ordering::SeqCst) as u32) as f64;
        let speed = if raw_speed.is_finite() {
            raw_speed.clamp(0.05, 16.0)
        } else {
            1.0
        };

        let pts = if let Some(rx) = &pts_rx {
            match rx.recv_timeout(Duration::from_millis(200)) {
                Ok(pts) if pts.is_finite() => Some(pts),
                Ok(_) => None,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if shared.stop.load(Ordering::SeqCst)
                        || shared.pipeline_stop[0].load(Ordering::SeqCst)
                    {
                        break;
                    }
                    None
                }
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    no_pts_fallback = true;
                    None
                }
            }
        } else {
            None
        };

        let presented = false;
        if !no_pts_fallback {
            if let Some(raw_pts) = pts {
                let base = *pts_offset.get_or_insert(raw_pts);
                let media_pts = shared.audio_base_media() + (raw_pts - base).max(0.0);
                // Sync audio master clock periodically or when starting.
                let now = Instant::now();
                if shared.audio_present.load(Ordering::SeqCst)
                    && (!audio_master_active
                        || now.duration_since(last_audio_sync) >= AUDIO_CLOCK_POLL)
                {
                    if let Some(m) = shared.audio_played_media(speed) {
                        let advanced =
                            last_audio_media.is_nan() || (m - last_audio_media).abs() > 0.0005;
                        if advanced {
                            last_audio_media = m;
                            last_audio_advance = now;
                        }
                        if advanced || !audio_master_active {
                            shared.rebase_clock(now, m, speed, true);
                            audio_master_active = true;
                            last_audio_sync = now;
                        }
                        if !advanced
                            && now.duration_since(last_audio_advance) >= AUDIO_UNDERRUN_LIMIT
                        {
                            let clock = shared.clock_snapshot();
                            shared.rebase_clock(now, clock.at(now), speed, false);
                            audio_master_active = false;
                            last_audio_sync = now;
                        }
                    } else if audio_master_active
                        && now.duration_since(last_audio_sync) >= AUDIO_UNDERRUN_LIMIT
                    {
                        let clock = shared.clock_snapshot();
                        shared.rebase_clock(now, clock.at(now), speed, false);
                        audio_master_active = false;
                        last_audio_sync = now;
                    }
                } else if !shared.audio_present.load(Ordering::SeqCst) {
                    audio_master_active = false;
                }

                if !prerolled {
                    prerolled = true;
                    if shared.audio_present.load(Ordering::SeqCst) {
                        std::thread::sleep(STARTUP_PREROLL);
                    }
                }
                let mut dropped_late = false;
                loop {
                    if shared.stop.load(Ordering::SeqCst)
                        || shared.pipeline_stop[0].load(Ordering::SeqCst)
                    {
                        finish(&shared);
                        return;
                    }
                    if shared.paused.load(Ordering::SeqCst) {
                        std::thread::sleep(Duration::from_millis(10));
                        last = Instant::now();
                        continue;
                    }
                    // Refresh audio master while waiting.
                    let now = Instant::now();
                    if shared.audio_present.load(Ordering::SeqCst)
                        && now.duration_since(last_audio_sync) >= AUDIO_CLOCK_POLL
                    {
                        if let Some(m) = shared.audio_played_media(speed) {
                            let advanced =
                                last_audio_media.is_nan() || (m - last_audio_media).abs() > 0.0005;
                            if advanced {
                                last_audio_media = m;
                                last_audio_advance = now;
                            }
                            if advanced || !audio_master_active {
                                shared.rebase_clock(now, m, speed, true);
                                audio_master_active = true;
                                last_audio_sync = now;
                            }
                            if !advanced
                                && now.duration_since(last_audio_advance) >= AUDIO_UNDERRUN_LIMIT
                            {
                                let clock = shared.clock_snapshot();
                                shared.rebase_clock(now, clock.at(now), speed, false);
                                audio_master_active = false;
                                last_audio_sync = now;
                            }
                        } else if audio_master_active
                            && now.duration_since(last_audio_sync) >= AUDIO_UNDERRUN_LIMIT
                        {
                            let clock = shared.clock_snapshot();
                            shared.rebase_clock(now, clock.at(now), speed, false);
                            audio_master_active = false;
                            last_audio_sync = now;
                        }
                    }
                    let clock = shared.clock_snapshot();
                    match frame_action(&clock, Instant::now(), media_pts, lead, late_limit) {
                        FrameAction::Show => break,
                        FrameAction::Wait(d) => std::thread::sleep(d.min(PACE_CHECK)),
                        FrameAction::Drop => {
                            // The decoder is behind the wall clock (slow 4K
                            // source or a stall). Re-anchor a video-only clock
                            // to this frame so playback continues at the
                            // achievable rate instead of dropping forever.
                            if !shared.audio_present.load(Ordering::SeqCst) {
                                shared.rebase_clock(Instant::now(), media_pts, speed, false);
                            }
                            dropped_late = true;
                            break;
                        }
                    }
                }
                if dropped_late {
                    continue;
                }
                last = Instant::now();
                let mut frame = VideoFrame {
                    width: w,
                    height: h,
                    bgra,
                };
                loop {
                    match tx.try_send(frame) {
                        Ok(()) => break,
                        Err(TrySendError::Full(returned)) => frame = returned,
                        Err(TrySendError::Disconnected(_)) => {
                            finish(&shared);
                            return;
                        }
                    }
                    if shared.stop.load(Ordering::SeqCst)
                        || shared.pipeline_stop[0].load(Ordering::SeqCst)
                    {
                        finish(&shared);
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                frames_sent.fetch_add(1, Ordering::Release);
                continue;
            }
        }

        if !presented {
            // Fallback: pace frames to real time at native fps / speed.
            let fps = if native_fps.is_finite() {
                native_fps.max(1.0)
            } else {
                30.0
            };
            let frame_dt = 1.0 / fps / speed;
            let elapsed = last.elapsed().as_secs_f64();
            if elapsed < frame_dt {
                std::thread::sleep(Duration::from_secs_f64(frame_dt - elapsed));
            }
            last = Instant::now();
            let mut frame = VideoFrame {
                width: w,
                height: h,
                bgra,
            };
            loop {
                match tx.try_send(frame) {
                    Ok(()) => break,
                    Err(TrySendError::Full(returned)) => frame = returned,
                    Err(TrySendError::Disconnected(_)) => {
                        finish(&shared);
                        return;
                    }
                }
                if shared.stop.load(Ordering::SeqCst)
                    || shared.pipeline_stop[0].load(Ordering::SeqCst)
                {
                    finish(&shared);
                    return;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            frames_sent.fetch_add(1, Ordering::Release);
        }
    }
    finish(&shared);
}

fn audio_reader(
    mut stdout: impl Read,
    player: Arc<rodio::Player>,
    shared: Arc<Shared>,
    path: PathBuf,
    manage_volume: bool,
    generation: u64,
) {
    let report = |shared: &Shared, error: &EngineError| {
        if generation_current(shared, Pipeline::Audio, generation) {
            set_error(shared, error);
        }
    };
    let finish = |shared: &Shared| {
        if generation_current(shared, Pipeline::Audio, generation) {
            finish_pipeline(shared, Pipeline::Audio);
        }
    };
    let chunk_samples = 2048usize;
    let mut byte_buf = vec![0u8; chunk_samples * AUDIO_CHANNELS as usize * 4];
    let volume = |shared: &Shared| {
        if shared.muted.load(Ordering::SeqCst) {
            0.0
        } else {
            let value = f32::from_bits(shared.volume_bits.load(Ordering::SeqCst) as u32);
            if value.is_finite() {
                value.clamp(0.0, 1.0)
            } else {
                1.0
            }
        }
    };
    loop {
        if shared.stop.load(Ordering::SeqCst) || shared.pipeline_stop[1].load(Ordering::SeqCst) {
            break;
        }
        let chunk = read_chunk(&mut stdout, &mut byte_buf);
        if chunk.filled > 0 {
            shared.progress[1].fetch_add(1, Ordering::SeqCst);
        }
        let (samples, trailing, invalid) = decode_pcm(&byte_buf[..chunk.filled]);
        if !samples.is_empty() {
            let (Some(channels), Some(rate)) =
                (NonZero::new(AUDIO_CHANNELS), NonZero::new(AUDIO_RATE))
            else {
                report(
                    &shared,
                    &EngineError::fatal(
                        EngineErrorKind::AudioOutput,
                        "invalid audio output format constants",
                    ),
                );
                break;
            };
            if manage_volume
                && std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    player.set_volume(volume(&shared));
                }))
                .is_err()
            {
                report(
                    &shared,
                    &EngineError::recoverable(
                        EngineErrorKind::AudioOutput,
                        format!(
                            "volume control is unavailable for {}; check the audio device",
                            source_display(&path)
                        ),
                    ),
                );
            }
            let sample_count = (samples.len() / AUDIO_CHANNELS as usize) as u64;
            let source = rodio::buffer::SamplesBuffer::new(channels, rate, samples);
            if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| player.append(source)))
                .is_err()
            {
                report(
                    &shared,
                    &pipeline_error(
                        &shared,
                        Pipeline::Audio,
                        &path,
                        EngineErrorKind::AudioOutput,
                        "audio output rejected PCM data; check the audio device",
                    ),
                );
                break;
            }
            shared
                .audio_appended_samples
                .fetch_add(sample_count, Ordering::SeqCst);
            shared
                .audio_clock
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .pending
                .push_back(sample_count);
            shared.audio_present.store(true, Ordering::SeqCst);
        }
        if trailing > 0 {
            report(
                &shared,
                &pipeline_error(
                    &shared,
                    Pipeline::Audio,
                    &path,
                    EngineErrorKind::Corrupt,
                    format!("decoder ended with {trailing} incomplete PCM byte(s); trailing partial sample skipped"),
                ),
            );
        }
        if invalid > 0 {
            report(
                &shared,
                &EngineError::recoverable(
                    EngineErrorKind::Decode,
                    format!(
                        "decoder produced {invalid} non-finite audio sample(s) for {}; replaced them with silence",
                        source_display(&path)
                    ),
                ),
            );
        }
        if let Some(error) = &chunk.error {
            report(
                &shared,
                &pipeline_error(
                    &shared,
                    Pipeline::Audio,
                    &path,
                    EngineErrorKind::Read,
                    format!("could not read decoded audio: {error}"),
                ),
            );
        }
        if chunk.eof || chunk.error.is_some() {
            break;
        }
        // backpressure: cap queued audio so pause/seek stay responsive
        while player.len() > AUDIO_QUEUE_LIMIT
            && !shared.stop.load(Ordering::SeqCst)
            && !shared.pipeline_stop[1].load(Ordering::SeqCst)
        {
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    // Do not report EOF while the final ~0.34 s is still queued in rodio. A
    // paused player may legitimately hold that queue, so timeout only while running.
    let mut drain_started = None;
    while !shared.stop.load(Ordering::SeqCst)
        && !shared.pipeline_stop[1].load(Ordering::SeqCst)
        && !player.empty()
    {
        if shared.paused.load(Ordering::SeqCst) {
            drain_started = None;
            std::thread::sleep(Duration::from_millis(10));
            continue;
        }
        let started = drain_started.get_or_insert_with(Instant::now);
        if started.elapsed() >= AUDIO_DRAIN_TIMEOUT {
            report(
                &shared,
                &pipeline_error(
                    &shared,
                    Pipeline::Audio,
                    &path,
                    EngineErrorKind::Timeout,
                    "audio output did not drain the final PCM buffer; check the audio device",
                ),
            );
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    finish(&shared);
}

fn clear_audio_queue(player: &rodio::Player) -> Result<(), String> {
    // rodio's clear() waits for the audio thread and can hang on a failed device.
    // pause() is atomic and skip_one() only updates short-lived queue controls.
    player.pause();
    for _ in 0..player.len() {
        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| player.skip_one())).is_err() {
            return Err(
                "audio queue controls are unavailable after an audio-thread failure".into(),
            );
        }
    }
    Ok(())
}

fn decode_pcm(bytes: &[u8]) -> (Vec<f32>, usize, usize) {
    let channels = AUDIO_CHANNELS as usize;
    let samples = bytes.len() / 4;
    let complete_samples = samples - samples % channels;
    let used_bytes = complete_samples * 4;
    let mut decoded = Vec::with_capacity(complete_samples);
    let mut invalid = 0;
    for bytes in bytes[..used_bytes].as_chunks::<4>().0 {
        let sample = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        if sample.is_finite() {
            decoded.push(sample);
        } else {
            decoded.push(0.0);
            invalid += 1;
        }
    }
    (decoded, bytes.len() - used_bytes, invalid)
}

fn parse_showinfo_pts(line: &str) -> Option<f64> {
    let idx = line.find("pts_time:")?;
    let rest = &line[idx + "pts_time:".len()..];
    let end = rest
        .find(|c: char| c.is_whitespace() || c == ']')
        .unwrap_or(rest.len());
    rest[..end].trim().parse().ok()
}

fn finish_pipeline(shared: &Shared, pipeline: Pipeline) {
    let index = pipeline.index();
    if shared.finished[index].swap(true, Ordering::SeqCst) {
        return;
    }
    shared.pipeline_stop[index].store(true, Ordering::SeqCst);
    let _ = shared
        .pending
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |pending| {
            Some(pending.saturating_sub(1))
        });
}

fn read_chunk(r: &mut impl Read, buf: &mut [u8]) -> ReadChunk {
    let mut filled = 0;
    while filled < buf.len() {
        match r.read(&mut buf[filled..]) {
            Ok(0) => {
                return ReadChunk {
                    filled,
                    eof: true,
                    error: None,
                }
            }
            Ok(n) => filled += n,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => {
                return ReadChunk {
                    filled,
                    eof: false,
                    error: Some(e.to_string()),
                }
            }
        }
    }
    ReadChunk {
        filled,
        eof: false,
        error: None,
    }
}

fn spawn_stderr_reader(
    stderr: impl Read + Send + 'static,
    shared: Arc<Shared>,
    pipeline: Pipeline,
    path: &Path,
    generation: u64,
    pts_tx: Option<SyncSender<f64>>,
) {
    let role = pipeline.label();
    let path = path.to_owned();
    if std::thread::Builder::new()
        .name(format!("nova-{role}-stderr"))
        .spawn(move || stderr_reader(stderr, shared, role, &path, generation, pts_tx))
        .is_err()
    {
        eprintln!("nova: could not start {role} stderr reader; diagnostics will be unavailable");
    }
}

fn stderr_reader(
    stderr: impl Read,
    shared: Arc<Shared>,
    role: &str,
    path: &Path,
    generation: u64,
    pts_tx: Option<SyncSender<f64>>,
) {
    // ffmpeg-sidecar enables level-prefixed info logs; `-v error` normally
    // removes them, but ignore any that still appear and retain all error-level lines.
    let mut stderr = BufReader::new(stderr);
    let mut error = String::new();
    let mut line = String::new();
    loop {
        match read_bounded_line(&mut stderr, &mut line, MAX_ERROR_BYTES) {
            Ok(0) => break,
            Ok(_) => {}
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => {
                eprintln!("nova: could not read {role} ffmpeg diagnostics: {e}");
                break;
            }
        }
        let line = redact_urls_in_text(&line);
        if let Some(tx) = &pts_tx {
            if let Some(pts) = parse_showinfo_pts(&line) {
                let _ = tx.try_send(pts);
            }
        }
        let trimmed = line.trim_start();
        let info_level = trimmed.starts_with("[info]")
            || trimmed.starts_with("[debug]")
            || trimmed.starts_with("[warning]")
            || trimmed.starts_with("[verbose]")
            || trimmed.contains("] [info]")
            || trimmed.contains("] [debug]")
            || trimmed.contains("] [warning]")
            || trimmed.contains("] [verbose]");
        if trimmed.is_empty() || info_level || error.len() >= MAX_ERROR_BYTES {
            continue;
        }
        let remaining = MAX_ERROR_BYTES - error.len();
        let end = line.floor_char_boundary(remaining.min(line.len()));
        error.push_str(&line[..end]);
    }
    if error.is_empty() {
        return;
    }
    let kind = classify_ffmpeg_error(&error);
    let pipeline = match role {
        "video" => Pipeline::Video,
        _ => Pipeline::Audio,
    };
    let mut detail = error.trim_end().to_owned();
    if kind == EngineErrorKind::UrlExpired {
        detail.push_str(
            "; the resolved URL expired or access was denied; re-resolve the URL/quality and retry",
        );
    } else if kind == EngineErrorKind::HttpNotFound {
        detail.push_str("; the media URL no longer exists; re-resolve the URL/quality and retry");
    }
    let error = pipeline_error(&shared, pipeline, path, kind, detail);
    if generation_current(&shared, pipeline, generation) {
        set_error(&shared, &error);
        eprintln!("nova: {role}: {}", error.message);
    }
}

/// Reads one diagnostic line with a hard memory cap, discarding the tail of an
/// overlong line so a noisy decoder cannot stall on a full stderr pipe.
fn read_bounded_line<R: BufRead>(
    reader: &mut R,
    line: &mut String,
    cap: usize,
) -> io::Result<usize> {
    line.clear();
    let read = {
        let mut limited = reader.take((cap + 1) as u64);
        limited.read_line(line)?
    };
    if read <= cap || line.ends_with('\n') {
        return Ok(read);
    }
    // Consume exactly through the newline: discarding a whole buffered chunk
    // here would also swallow the next diagnostic line.
    loop {
        let available = match reader.fill_buf() {
            Ok(buf) => buf,
            Err(ref e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Ok(read),
        };
        if available.is_empty() {
            return Ok(read);
        }
        let ended = available.contains(&b'\n');
        let advance = available
            .iter()
            .position(|&byte| byte == b'\n')
            .map_or(available.len(), |position| position + 1);
        reader.consume(advance);
        if ended {
            return Ok(read);
        }
    }
}

fn classify_ffmpeg_error(message: &str) -> EngineErrorKind {
    let lower = message.to_ascii_lowercase();
    if lower.contains("403") || lower.contains("forbidden") {
        EngineErrorKind::UrlExpired
    } else if lower.contains("404") || lower.contains("not found") {
        EngineErrorKind::HttpNotFound
    } else if lower.contains("tls")
        || lower.contains("ssl")
        || lower.contains("certificate")
        || lower.contains("handshake")
    {
        EngineErrorKind::Tls
    } else if lower.contains("timed out") || lower.contains("timeout") {
        EngineErrorKind::Timeout
    } else if lower.contains("could not resolve")
        || lower.contains("failed to resolve")
        || lower.contains("name or service not known")
        || lower.contains("network is unreachable")
        || lower.contains("connection refused")
        || lower.contains("connection reset")
    {
        EngineErrorKind::Network
    } else if lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("no such file")
    {
        EngineErrorKind::Io
    } else if lower.contains("unknown decoder")
        || lower.contains("unsupported codec")
        || lower.contains("decoder not found")
    {
        EngineErrorKind::Unsupported
    } else if lower.contains("invalid data")
        || lower.contains("corrupt")
        || lower.contains("error while decoding")
    {
        EngineErrorKind::Corrupt
    } else {
        EngineErrorKind::Decode
    }
}

fn pipeline_error(
    shared: &Shared,
    pipeline: Pipeline,
    path: &Path,
    kind: EngineErrorKind,
    detail: impl Into<String>,
) -> EngineError {
    let detail = detail.into();
    if shared.pending.load(Ordering::SeqCst) > 1 {
        EngineError::recoverable(
            kind,
            format!(
                "{} decoder for {}: {detail}; continuing with the other pipeline",
                pipeline.label(),
                source_display(path)
            ),
        )
    } else {
        EngineError::fatal(
            kind,
            format!(
                "{} decoder for {}: {detail}; playback stopped",
                pipeline.label(),
                source_display(path)
            ),
        )
    }
}

fn spawn_watchdog(
    slot: ChildSlot,
    shared: Arc<Shared>,
    pipeline: Pipeline,
    path: &Path,
    generation: u64,
) {
    let path = path.to_owned();
    if std::thread::Builder::new()
        .name(format!("nova-{}-watchdog", pipeline.label()))
        .spawn({
            let shared = shared.clone();
            move || watchdog(slot, shared, pipeline, &path, generation)
        })
        .is_err()
    {
        set_error(
            &shared,
            &EngineError::recoverable(
                EngineErrorKind::Timeout,
                format!(
                    "could not start {} decoder watchdog; stall detection is unavailable",
                    pipeline.label()
                ),
            ),
        );
    }
}

fn watchdog(
    slot: ChildSlot,
    shared: Arc<Shared>,
    pipeline: Pipeline,
    path: &Path,
    generation: u64,
) {
    let index = pipeline.index();
    let report = |shared: &Shared, error: &EngineError| {
        if generation_current(shared, pipeline, generation) {
            set_error(shared, error);
        }
    };
    let mut last_count = 0;
    let mut last_progress = Instant::now();
    let mut exited_at = None;
    loop {
        std::thread::sleep(Duration::from_millis(250));
        if shared.stop.load(Ordering::SeqCst)
            || shared.pipeline_stop[index].load(Ordering::SeqCst)
            || !generation_current(&shared, pipeline, generation)
        {
            return;
        }
        if shared.paused.load(Ordering::SeqCst) {
            last_count = shared.progress[index].load(Ordering::SeqCst);
            last_progress = Instant::now();
            continue;
        }
        let count = shared.progress[index].load(Ordering::SeqCst);
        if count != last_count {
            last_count = count;
            last_progress = Instant::now();
        }
        let status = {
            let mut slot = slot.lock().unwrap_or_else(|e| e.into_inner());
            match slot.as_mut() {
                Some(child) => match child.as_inner_mut().try_wait() {
                    Ok(status) => status,
                    Err(error) => {
                        report(
                            &shared,
                            &pipeline_error(
                                &shared,
                                pipeline,
                                path,
                                EngineErrorKind::Io,
                                format!("could not check decoder status: {error}"),
                            ),
                        );
                        None
                    }
                },
                None => None,
            }
        };
        if let Some(status) = status {
            if !status.success() {
                report(
                    &shared,
                    &pipeline_error(
                        &shared,
                        pipeline,
                        path,
                        EngineErrorKind::Corrupt,
                        format!(
                            "decoder exited with {status}; the media may be corrupt or unsupported"
                        ),
                    ),
                );
            }
            exited_at.get_or_insert_with(Instant::now);
        } else {
            exited_at = None;
        }
        let stuck_after_exit = exited_at.is_some_and(|at| at.elapsed() >= PIPELINE_EXIT_GRACE);
        let idle = status.is_none() && last_progress.elapsed() >= PIPELINE_IDLE_TIMEOUT;
        if stuck_after_exit || idle {
            report(
                &shared,
                &pipeline_error(
                    &shared,
                    pipeline,
                    path,
                    EngineErrorKind::Timeout,
                    if idle {
                        format!(
                            "no decoded output for {:.0}s",
                            PIPELINE_IDLE_TIMEOUT.as_secs_f64()
                        )
                    } else {
                        "decoder exited but its output reader did not finish".to_owned()
                    },
                ),
            );
            shared.pipeline_stop[index].store(true, Ordering::SeqCst);
            terminate_child(&slot);
            if generation_current(&shared, pipeline, generation) {
                finish_pipeline(&shared, pipeline);
            };
            return;
        }
    }
}

fn set_error(shared: &Shared, error: &EngineError) {
    let mut slot = shared.stderr.lock().unwrap_or_else(|e| e.into_inner());
    match slot.as_mut() {
        Some(existing) if existing.severity == EngineErrorSeverity::Fatal => {}
        Some(existing) if error.severity == EngineErrorSeverity::Recoverable => {
            if !existing.message.contains(&*error.message) {
                let separator = if existing.message.is_empty() {
                    ""
                } else {
                    "\n"
                };
                if existing.message.len() + separator.len() + error.message.len() <= MAX_ERROR_BYTES
                {
                    let mut message = String::with_capacity(
                        existing.message.len() + separator.len() + error.message.len(),
                    );
                    message.push_str(&existing.message);
                    message.push_str(separator);
                    message.push_str(&error.message);
                    existing.message = Arc::from(message);
                }
            }
        }
        Some(existing) => *existing = error.clone(),
        None => *slot = Some(error.clone()),
    }
}

fn atempo_filters(speed: f32) -> Vec<String> {
    let mut speed = if speed.is_finite() {
        speed.clamp(0.05, 16.0)
    } else {
        1.0
    };
    if (speed - 1.0).abs() <= f32::EPSILON {
        return Vec::new();
    }
    let mut filters = Vec::new();
    while speed > 2.0 {
        filters.push("atempo=2".into());
        speed /= 2.0;
    }
    while speed < 0.5 {
        filters.push("atempo=0.5".into());
        speed *= 2.0;
    }
    filters.push(format!("atempo={speed}"));
    filters
}

fn create_subtitle_cache_dir() -> PathBuf {
    let id = NEXT_ENGINE_ID.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir().join(format!("nova-subtitles-{}-{id}", std::process::id()));
    // shortcut: an unwritable temp dir is reported when a track is actually selected.
    let _ = fs::create_dir_all(&dir);
    dir
}

/// Text subtitle codecs we can convert to srt/ass. Bitmap codecs return None
/// and are rejected with an actionable error by the selection command.
fn subtitle_asset_format(codec: &str) -> Option<SubtitleAssetFormat> {
    match codec.trim().to_ascii_lowercase().as_str() {
        "ass" | "ssa" => Some(SubtitleAssetFormat::Ass),
        "subrip" | "srt" | "text" | "mov_text" | "webvtt" | "utf8" => {
            Some(SubtitleAssetFormat::Srt)
        }
        _ => None,
    }
}

fn format_srt_timestamp(seconds: f64) -> String {
    let clamped = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let total_ms = (clamped * 1000.0).round() as u64;
    let ms = total_ms % 1000;
    let total_s = total_ms / 1000;
    let s = total_s % 60;
    let m = (total_s / 60) % 60;
    let h = total_s / 3600;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn generation_current(shared: &Shared, pipeline: Pipeline, generation: u64) -> bool {
    shared.pipeline_generation[pipeline.index()].load(Ordering::SeqCst) == generation
}

/// Pure chapter snapshot so state stays consistent across seeks and commands.
fn chapter_state_at(current: Option<usize>, len: usize) -> ChapterState {
    let current = current.filter(|&index| index < len);
    ChapterState {
        current,
        next: current
            .and_then(|index| index.checked_add(1))
            .filter(|&index| index < len),
        previous: current.and_then(|index| index.checked_sub(1)),
    }
}

/// Step without wrapping. From no chapter, first (forward) or last (backward).
fn chapter_step(current: Option<usize>, len: usize, forward: bool) -> Option<usize> {
    if len == 0 {
        return None;
    }
    match (forward, current) {
        (true, Some(index)) if index + 1 < len => Some(index + 1),
        (false, Some(index)) if index > 0 => Some(index - 1),
        (true, None) => Some(0),
        (false, None) => Some(len - 1),
        _ => None,
    }
}

/// Wait for a short-lived extraction child, killing it if it outlives the budget.
fn wait_child_bounded(
    child: &mut FfmpegChild,
    budget: Duration,
    role: &str,
    path: &Path,
) -> Result<std::process::ExitStatus, EngineError> {
    let deadline = Instant::now() + budget;
    loop {
        match child.as_inner_mut().try_wait() {
            Ok(Some(status)) => return Ok(status),
            Ok(None) if Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                let _ = child.kill();
                let stop = Instant::now() + CHILD_TERMINATE_TIMEOUT;
                while Instant::now() < stop {
                    match child.as_inner_mut().try_wait() {
                        Ok(Some(_)) | Err(_) => break,
                        Ok(None) => thread::sleep(Duration::from_millis(5)),
                    }
                }
                return Err(EngineError::recoverable(
                    EngineErrorKind::Timeout,
                    format!(
                        "{role} for {} exceeded its {}s budget",
                        source_display(path),
                        budget.as_secs()
                    ),
                ));
            }
            Err(error) => {
                return Err(EngineError::recoverable(
                    EngineErrorKind::Io,
                    format!(
                        "could not check {role} status for {}: {error}",
                        source_display(path)
                    ),
                ));
            }
        }
    }
}

/// Native audio always opens rodio's default sink. A persisted
/// `Settings::audio_device_id` has no device-specific mapping here; playback
/// behaviour is intentionally unchanged.
fn spawn_audio_output() -> Result<Box<AudioOut>, String> {
    let stream = rodio::DeviceSinkBuilder::open_default_sink().map_err(|e| {
        format!("no audio output device is available ({e}); check Windows audio output or disable audio")
    })?;
    let mixer = stream.mixer().clone();
    let player = Arc::new(rodio::Player::connect_new(&mixer));
    Ok(Box::new(AudioOut {
        _stream: stream,
        player,
    }))
}

fn ffmpeg_spawn_error(role: &str, path: &Path, error: io::Error) -> EngineError {
    let lower = error.to_string().to_ascii_lowercase();
    let (kind, hint) = if error.kind() == io::ErrorKind::NotFound {
        (
            EngineErrorKind::Dependency,
            "FFmpeg was not found; install FFmpeg (including ffprobe)",
        )
    } else if error.raw_os_error() == Some(193)
        || lower.contains("permission denied")
        || lower.contains("access is denied")
        || lower.contains("not executable")
    {
        (
            EngineErrorKind::Dependency,
            "check that FFmpeg is a valid executable and Nova has permission to run it",
        )
    } else {
        (
            EngineErrorKind::Io,
            "check the FFmpeg installation and media permissions",
        )
    };
    EngineError::fatal(
        kind,
        format!(
            "could not start FFmpeg {role} for {}: {error}; {hint}",
            source_display(path)
        ),
    )
}

/// Build the decoder filter chain. A source that produces more frames per wall
/// second than the panel can show is reduced before scaling, which also cuts
/// the BGRA pipe volume. Smoothing runs after the render-size scale, so the
/// blend cost never exceeds the decoded canvas the UI can actually show.
fn video_filter_chain(
    user_filters: &[String],
    content_fps: f64,
    speed: f64,
    display_hz: Option<f64>,
    smooth_fps: Option<f64>,
    width: u32,
    height: u32,
) -> Vec<String> {
    let mut filters = user_filters.to_vec();
    if let Some(fps) = display::fps_cap(content_fps, speed, display_hz) {
        filters.push(format!("fps={fps:.6}"));
    }
    filters.push(format!("scale={width}:{height}"));
    if let Some(fps) = smooth_fps {
        filters.push(format!("minterpolate=fps={fps:.6}:mi_mode=blend"));
    }
    // showinfo emits one pts_time line per decoded frame to stderr.
    filters.push("showinfo".to_owned());
    filters
}

/// Preserve the aspect ratio while keeping the native BGRA pipeline within
/// `NATIVE_MAX_HEIGHT`. Even dimensions avoid chroma/row alignment surprises.
fn render_dimensions(width: u32, height: u32) -> (u32, u32) {
    let w = width.max(2) & !1;
    let h = height.max(2) & !1;
    if h <= NATIVE_MAX_HEIGHT {
        return (w, h);
    }
    let scale = NATIVE_MAX_HEIGHT as f64 / h as f64;
    (
        (w as f64 * scale).round().max(2.0) as u32 & !1,
        NATIVE_MAX_HEIGHT & !1,
    )
}

fn video_frame_size(width: u32, height: u32) -> Result<usize, EngineError> {
    if width == 0 || height == 0 {
        return Err(EngineError::fatal(
            EngineErrorKind::VideoGeometry,
            format!("invalid video dimensions {width}x{height}"),
        ));
    }
    let size = width
        .checked_mul(height)
        .and_then(|pixels| pixels.checked_mul(4))
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| {
            EngineError::fatal(
                EngineErrorKind::VideoGeometry,
                format!("video dimensions {width}x{height} overflow the BGRA frame size"),
            )
        })?;
    if size > MAX_FRAME_BYTES {
        return Err(EngineError::fatal(
            EngineErrorKind::VideoGeometry,
            format!(
                "video dimensions {width}x{height} need {size} bytes per frame, above the {MAX_FRAME_BYTES}-byte safety limit"
            ),
        ));
    }
    Ok(size)
}

fn terminate_handle(mut child: Box<FfmpegChild>) {
    // shortcut: local-file ffmpeg is one process; use a Windows Job Object if protocol handlers later spawn descendants.
    let _ = child.kill();
    let deadline = Instant::now() + CHILD_TERMINATE_TIMEOUT;
    loop {
        match child.as_inner_mut().try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(None) => {
                // Never hold the UI thread on a platform/process that ignores kill.
                let _ = std::thread::Builder::new()
                    .name("nova-ffmpeg-reaper".into())
                    .spawn(move || {
                        let _ = child.kill();
                        let _ = child.wait();
                    });
                return;
            }
            Err(_) => return,
        }
    }
}

fn terminate_child(slot: &ChildSlot) {
    let child = slot.lock().unwrap_or_else(|e| e.into_inner()).take();
    if let Some(child) = child {
        terminate_handle(child);
    }
}

/// True when ffmpeg + ffprobe can be executed.
/// Probe full container, track, chapter, and H.264/HEVC SPS/VUI HDR10
/// metadata from a local file in pure Rust (zero `ffprobe`).
pub fn probe_rust_media_info(path: &Path) -> Result<nova_app_engine::RustMediaInfo, String> {
    nova_app_engine::probe_media_info(path).map_err(|e| e.to_string())
}

pub fn ffmpeg_available() -> bool {
    ffmpeg_tools_available()
}

#[cfg(test)]
mod tests {
    use super::{
        advance_played_frames, atempo_filters, chapter_state_at, chapter_step,
        create_subtitle_cache_dir, decode_pcm, ffmpeg_fallback_allowed, generation_current,
        local_backend_label, read_bounded_line, read_chunk, render_dimensions, rust_media_info,
        select_backend, set_error, stderr_reader, subtitle_asset_format, video_filter_chain,
        video_frame_size, video_reader, AudioClockState, BackendChoice, ChapterState, Engine,
        EngineCommand, EngineCommands, EngineError, EngineErrorKind, EngineErrorSeverity,
        EngineReply, EngineRequest, MediaInfo, NormalizedSource, Pipeline, RustTrackInfo,
        RustTrackKind, Shared, SourceProtocol, SpawnConfig, SubtitleAssetFormat, TrackInfo,
        TrackSelection, VideoFormat, FFMPEG_GAPS,
    };
    use std::io::{self, Cursor, Read};
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::mpsc::sync_channel;
    use std::sync::{Arc, Mutex};
    use std::thread;
    use std::time::{Duration, Instant};

    use crate::display::SmoothMotion;

    #[test]
    fn track_selection_preserves_existing_stream_index_encoding() {
        assert_eq!(
            TrackSelection::from_stream_index(None),
            TrackSelection::Auto
        );
        assert_eq!(
            TrackSelection::from_stream_index(Some(u32::MAX)),
            TrackSelection::Disabled
        );
        assert_eq!(
            TrackSelection::from_stream_index(Some(7)),
            TrackSelection::Stream(7)
        );
    }

    #[test]
    fn text_subtitle_codecs_are_extracted_and_bitmap_codecs_rejected() {
        assert_eq!(
            subtitle_asset_format("subrip"),
            Some(SubtitleAssetFormat::Srt)
        );
        assert_eq!(
            subtitle_asset_format("mov_text"),
            Some(SubtitleAssetFormat::Srt)
        );
        assert_eq!(
            subtitle_asset_format("WEBVTT"),
            Some(SubtitleAssetFormat::Srt)
        );
        assert_eq!(subtitle_asset_format("ass"), Some(SubtitleAssetFormat::Ass));
        assert_eq!(subtitle_asset_format("ssa"), Some(SubtitleAssetFormat::Ass));
        for bitmap in ["hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle", "xsub"] {
            assert_eq!(subtitle_asset_format(bitmap), None, "{bitmap}");
        }
    }

    #[test]
    fn chapter_state_and_steps_never_wrap() {
        assert_eq!(
            chapter_state_at(Some(1), 3),
            ChapterState {
                current: Some(1),
                next: Some(2),
                previous: Some(0)
            }
        );
        assert_eq!(chapter_step(Some(0), 3, false), None);
        assert_eq!(chapter_step(Some(2), 3, true), None);
        assert_eq!(chapter_step(None, 3, true), Some(0));
        assert_eq!(chapter_step(None, 3, false), Some(2));
        assert_eq!(chapter_step(None, 0, true), None);
        assert_eq!(
            chapter_state_at(Some(9), 3),
            ChapterState {
                current: None,
                next: None,
                previous: None
            }
        );
    }

    #[test]
    fn rust_backend_is_the_default_for_supported_local_files() {
        let local = Path::new("movie.mkv");
        let remote = Path::new("https://example.test/movie.mkv");
        assert_eq!(select_backend(None, local, true), BackendChoice::Rust);
        assert_eq!(
            select_backend(Some("rust"), local, true),
            BackendChoice::Rust
        );
        assert_eq!(
            select_backend(Some("ffmpeg"), local, true),
            BackendChoice::Ffmpeg { gap: None }
        );
        assert_eq!(
            select_backend(Some("0"), local, true),
            BackendChoice::Ffmpeg { gap: None }
        );
        assert_eq!(
            select_backend(None, remote, true),
            BackendChoice::Ffmpeg { gap: None },
            "remote sources stay on FFmpeg"
        );
    }

    #[test]
    fn audio_disabled_local_playback_routes_to_rust_with_no_ffmpeg_gaps() {
        let local = Path::new("movie.mkv");
        assert_eq!(select_backend(None, local, true), BackendChoice::Rust);
        assert_eq!(
            select_backend(Some("auto"), local, true),
            BackendChoice::Rust
        );
        assert_eq!(select_backend(None, local, false), BackendChoice::Rust);
        assert_eq!(
            select_backend(Some("auto"), local, false),
            BackendChoice::Rust
        );
        assert_eq!(
            select_backend(Some("rust"), local, false),
            BackendChoice::Rust
        );
        assert!(FFMPEG_GAPS.is_empty());
    }

    #[test]
    fn fallback_needs_an_explicit_auto_environment() {
        assert!(!ffmpeg_fallback_allowed(None));
        assert!(!ffmpeg_fallback_allowed(Some("rust")));
        assert!(!ffmpeg_fallback_allowed(Some("ffmpeg")));
        assert!(ffmpeg_fallback_allowed(Some("auto")));
        assert!(ffmpeg_fallback_allowed(Some(" AUTO ")));
    }

    #[test]
    fn backend_label_reflects_the_default_local_backend() {
        assert!(local_backend_label(None).contains("Rust"));
        assert!(local_backend_label(Some("rust")).contains("Rust"));
        assert!(local_backend_label(Some("auto")).contains("Rust"));
        assert_eq!(local_backend_label(Some("ffmpeg")), "native (FFmpeg)");
        assert_eq!(local_backend_label(Some("0")), "native (FFmpeg)");
    }

    #[test]
    fn rust_tracks_populate_media_info() {
        let source = NormalizedSource {
            path: PathBuf::from("movie.mkv"),
            protocol: SourceProtocol::Local,
        };
        let tracks = [
            RustTrackInfo {
                id: 0,
                kind: RustTrackKind::Video,
                codec: "h264".into(),
                language: None,
                title: None,
                width: Some(1920),
                height: Some(1080),
                sample_rate: None,
                channels: None,
                is_default: true,
                is_forced: false,
            },
            RustTrackInfo {
                id: 1,
                kind: RustTrackKind::Audio,
                codec: "aac".into(),
                language: Some("eng".into()),
                title: Some("English 2.0".into()),
                width: None,
                height: None,
                sample_rate: Some(48_000),
                channels: Some(2),
                is_default: true,
                is_forced: false,
            },
            RustTrackInfo {
                id: 2,
                kind: RustTrackKind::Subtitle,
                codec: "subrip".into(),
                language: Some("eng".into()),
                title: None,
                width: None,
                height: None,
                sample_rate: None,
                channels: None,
                is_default: false,
                is_forced: false,
            },
        ];
        let chapters = [
            nova_app_engine::ChapterInfo {
                start: 0.0,
                end: 5.0,
                title: Some("One".into()),
            },
            nova_app_engine::ChapterInfo {
                start: 5.0,
                end: 12.5,
                title: Some("Two".into()),
            },
        ];
        let info = rust_media_info(&source, 12.5, &tracks, &chapters);
        assert_eq!(info.duration, 12.5);
        assert_eq!(info.title.as_deref(), Some("movie"));
        assert!(info.has_video && info.has_audio);
        assert_eq!((info.width, info.height), (1920, 1080));
        assert_eq!(info.video_codec, "h264");
        assert_eq!(info.audio_codec, "aac");
        assert_eq!(info.audio_tracks.len(), 1);
        assert_eq!(info.audio_tracks[0].index, 1);
        assert_eq!(info.audio_tracks[0].codec, "aac");
        assert_eq!(info.subtitle_tracks.len(), 1);
        assert_eq!(info.chapters.len(), 2);
        assert_eq!(info.chapters[1].start, 5.0);
        assert_eq!(info.chapters[1].title.as_deref(), Some("Two"));
    }

    /// Engine with probe metadata but no decoder/audio devices: enough to
    /// exercise command validation paths without ffmpeg or a sound card.
    fn synthetic_engine(info: MediaInfo) -> Engine {
        let (frame_tx, frame_rx) = sync_channel(2);
        Engine {
            info,
            path: PathBuf::from("synthetic.mkv"),
            source_protocol: SourceProtocol::Local,
            frame_rx,
            frame_tx,
            video_child: Arc::new(Mutex::new(None)),
            audio_child: Arc::new(Mutex::new(None)),
            shared: Arc::new(Shared::new(false, 1.0, 1.0, false, 0)),
            audio: None,
            audio_volume: None,
            audio_issue: None,
            http_headers: Vec::new().into_boxed_slice(),
            spawn_config: SpawnConfig {
                hwdec: false,
                video: true,
                audio: true,
                audio_track: None,
                video_filters: Vec::new(),
                audio_filters: Vec::new(),
                extra_args: Vec::new(),
                smooth_motion: SmoothMotion::Off,
            },
            started_at: Instant::now(),
            paused_accum: 0.0,
            position_base: 0.0,
            speed: 1.0,
            volume: 1.0,
            muted: false,
            paused: false,
            video_enabled: true,
            audio_enabled: true,
            hwdec: false,
            audio_track: None,
            subtitle_track: None,
            subtitle_path: None,
            subtitle_cache: create_subtitle_cache_dir(),
            video_filters: Vec::new(),
            audio_filters: Vec::new(),
            extra_args: Vec::new(),
            loop_file: false,
            native_fps: 30.0,
            smooth_motion: SmoothMotion::Off,
            display_hz: None,
            frames_sent: Arc::new(AtomicU64::new(0)),
            generation: 0,
            chapter: None,
            rust: None,
        }
    }

    #[test]
    fn bitmap_subtitle_selection_is_rejected_with_a_clear_error() {
        let mut info = MediaInfo::default();
        info.subtitle_tracks.push(TrackInfo {
            index: 3,
            codec: "hdmv_pgs_subtitle".into(),
            ..TrackInfo::default()
        });
        let mut engine = synthetic_engine(info);
        let error = engine
            .apply_command(EngineCommand::SelectSubtitleTrack(TrackSelection::Stream(
                3,
            )))
            .expect_err("bitmap subtitles must be rejected");
        assert_eq!(error.kind, EngineErrorKind::Unsupported);
        assert!(error.message.contains("bitmap codec"));
        assert!(engine.subtitle_asset_path().is_none());
    }

    #[test]
    fn external_subtitle_selection_records_the_path_and_clears_embedded_track() {
        let mut engine = synthetic_engine(MediaInfo::default());
        engine.subtitle_track = Some(5);
        engine
            .select_external_subtitle(PathBuf::from("subs/extra.srt"))
            .expect("external subtitle path");
        assert_eq!(engine.subtitle_track, None);
        assert_eq!(
            engine.subtitle_asset_path(),
            Some(Path::new("subs/extra.srt"))
        );
        assert!(engine.select_external_subtitle(PathBuf::new()).is_err());
    }

    #[test]
    fn played_frames_accumulate_completed_audio_chunks() {
        let mut state = AudioClockState::default();
        state.pending.extend([100, 100, 100]);
        assert_eq!(advance_played_frames(&mut state, 3, 40), 40);
        assert_eq!(advance_played_frames(&mut state, 2, 60), 160);
        assert_eq!(advance_played_frames(&mut state, 0, 0), 300);
    }

    #[test]
    fn unknown_audio_stream_is_rejected_before_restarting() {
        let mut info = MediaInfo::default();
        info.audio_tracks.push(TrackInfo {
            index: 1,
            codec: "aac".into(),
            ..TrackInfo::default()
        });
        let mut engine = synthetic_engine(info);
        let error = engine
            .apply_command(EngineCommand::SelectAudioTrack(TrackSelection::Stream(9)))
            .expect_err("unknown audio stream must be rejected");
        assert_eq!(error.kind, EngineErrorKind::Unsupported);
        assert_eq!(engine.audio_track, None);
        // Already disabled: applying the same intent must not restart pipelines.
        engine.audio_track = Some(u32::MAX);
        engine
            .apply_command(EngineCommand::SelectAudioTrack(TrackSelection::Disabled))
            .expect("redundant disable is a no-op");
        assert_eq!(engine.audio_track, Some(u32::MAX));
    }

    #[test]
    fn stale_generation_cannot_report_pipeline_errors() {
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        shared.pipeline_generation[Pipeline::Video.index()].store(7, Ordering::SeqCst);
        assert!(generation_current(&shared, Pipeline::Video, 7));
        assert!(!generation_current(&shared, Pipeline::Video, 6));
        let output = b"[error] stale decoder failure\n";
        stderr_reader(
            Cursor::new(output),
            shared.clone(),
            "video",
            Path::new("stale.mp4"),
            6,
            None,
        );
        assert!(shared.stderr.lock().unwrap().is_none());
        stderr_reader(
            Cursor::new(output),
            shared.clone(),
            "video",
            Path::new("stale.mp4"),
            7,
            None,
        );
        assert!(shared.stderr.lock().unwrap().is_some());
    }

    #[test]
    fn subtitle_cache_dirs_are_unique_per_engine() {
        let first = create_subtitle_cache_dir();
        let second = create_subtitle_cache_dir();
        assert_ne!(first, second);
        assert!(first.is_dir() && second.is_dir());
        let _ = std::fs::remove_dir_all(first);
        let _ = std::fs::remove_dir_all(second);
    }

    #[test]
    fn commands_capture_generation_at_submission_time() {
        let (tx, rx) = sync_channel(4);
        let generation = Arc::new(AtomicU64::new(1));
        let commands = EngineCommands {
            requests: tx,
            generation: generation.clone(),
        };
        let _ = commands.send(EngineCommand::NextChapter).unwrap();
        generation.store(2, Ordering::Release);
        let _ = commands.send(EngineCommand::NextChapter).unwrap();
        for expected in [1, 2] {
            match rx.recv_timeout(Duration::from_secs(1)).unwrap() {
                EngineRequest::Command { generation, .. } => assert_eq!(generation, expected),
                other => panic!("unexpected request: {other:?}"),
            }
        }
    }

    #[test]
    fn command_submission_is_non_blocking_and_replies_on_the_queue() {
        let (tx, rx) = sync_channel(4);
        let generation = Arc::new(AtomicU64::new(1));
        let commands = EngineCommands {
            requests: tx,
            generation,
        };
        let worker = thread::Builder::new()
            .name("nova-command-test".into())
            .spawn(move || {
                while let Ok(request) = rx.recv() {
                    match request {
                        EngineRequest::Command {
                            generation, reply, ..
                        } => {
                            let _ = reply.send(EngineReply::Command {
                                generation,
                                result: Ok(()),
                            });
                        }
                        EngineRequest::Shutdown => break,
                        _ => {}
                    }
                }
            })
            .expect("spawn fake worker");
        let receiver = commands
            .send(EngineCommand::NextChapter)
            .expect("queue command");
        let reply = receiver
            .recv_timeout(Duration::from_secs(1))
            .expect("command reply");
        match reply {
            EngineReply::Command { generation, result } => {
                assert_eq!(generation, 1);
                assert_eq!(result, Ok(()));
            }
            other => panic!("unexpected reply: {other:?}"),
        }
        commands.requests.send(EngineRequest::Shutdown).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn stderr_ignores_sidecar_info_but_keeps_errors() {
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        let output = b"[info] ffmpeg banner\n[error] invalid filter\n";
        stderr_reader(
            std::io::Cursor::new(output),
            shared.clone(),
            "video",
            std::path::Path::new("video.mp4"),
            0,
            None,
        );
        let stored = shared.stderr.lock().unwrap().clone();
        assert_eq!(
            stored.as_ref().map(|error| &*error.message),
            Some("video decoder for video.mp4: [error] invalid filter; playback stopped")
        );
    }

    #[test]
    fn remote_403_is_redacted_and_requests_re_resolution() {
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        let output = b"[error] HTTP error 403 Forbidden for https://user:password@example.test/media.mp4?token=top-secret\r\n";
        stderr_reader(
            std::io::Cursor::new(output),
            shared.clone(),
            "video",
            std::path::Path::new("https://user:password@example.test/media.mp4?token=top-secret"),
            0,
            None,
        );
        let stored = shared.stderr.lock().unwrap().clone().expect("403 error");
        assert_eq!(stored.kind, EngineErrorKind::UrlExpired);
        assert!(stored.message.contains("re-resolve"));
        assert!(!stored.message.contains("password"));
        assert!(!stored.message.contains("top-secret"));
    }

    #[test]
    fn decoder_diagnostics_redact_non_http_network_urls() {
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        let url = "sftp://alice:password@media.example:22/private.mp4?token=top-secret";
        stderr_reader(
            std::io::Cursor::new(format!("[error] could not read {url}\n").into_bytes()),
            shared.clone(),
            "audio",
            Path::new(url),
            0,
            None,
        );
        let stored = shared
            .stderr
            .lock()
            .unwrap()
            .clone()
            .expect("decoder error");
        assert!(stored
            .message
            .contains("sftp://media.example:22/…?<redacted>"));
        for secret in ["alice", "password", "private.mp4", "top-secret"] {
            assert!(!stored.message.contains(secret), "{secret}");
        }
    }

    #[test]
    fn partial_reads_keep_the_final_bytes() {
        let mut input = Cursor::new([1u8, 2, 3, 4, 5]);
        let mut buffer = [0u8; 8];
        let chunk = read_chunk(&mut input, &mut buffer);
        assert_eq!(chunk.filled, 5);
        assert!(chunk.eof);
        assert!(chunk.error.is_none());
        assert_eq!(&buffer[..5], &[1, 2, 3, 4, 5]);
    }

    struct ErrorAfter(Cursor<Vec<u8>>);

    impl Read for ErrorAfter {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let read = self.0.read(buf)?;
            if read == 0 {
                Err(io::Error::new(io::ErrorKind::UnexpectedEof, "pipe failed"))
            } else {
                Ok(read)
            }
        }
    }

    #[test]
    fn read_errors_keep_partial_bytes_for_error_reporting() {
        let mut input = ErrorAfter(Cursor::new(vec![1, 2, 3, 4, 5]));
        let mut buffer = [0u8; 8];
        let chunk = read_chunk(&mut input, &mut buffer);
        assert_eq!(chunk.filled, 5);
        assert!(!chunk.eof);
        assert!(chunk
            .error
            .as_deref()
            .is_some_and(|error| error.contains("pipe failed")));
    }

    #[test]
    fn final_partial_pcm_is_truncated_to_complete_stereo_frames() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&1.0f32.to_le_bytes());
        bytes.extend_from_slice(&2.0f32.to_le_bytes());
        bytes.extend_from_slice(&3.0f32.to_le_bytes());
        bytes.push(0xff);
        let (samples, trailing, invalid) = decode_pcm(&bytes);
        assert_eq!(samples, [1.0, 2.0]);
        assert_eq!(trailing, 5);
        assert_eq!(invalid, 0);

        // A lone f32 is half a stereo frame and cannot be queued.
        let (samples, trailing, invalid) = decode_pcm(&f32::NAN.to_le_bytes());
        assert!(samples.is_empty());
        assert_eq!(trailing, 4);
        assert_eq!(invalid, 0);

        let mut non_finite = f32::NAN.to_le_bytes().to_vec();
        non_finite.extend_from_slice(&f32::NAN.to_le_bytes());
        let (samples, trailing, invalid) = decode_pcm(&non_finite);
        assert_eq!(samples, [0.0, 0.0]);
        assert_eq!(trailing, 0);
        assert_eq!(invalid, 2);
    }

    #[test]
    fn bounded_line_read_caps_memory_and_keeps_the_stream_position() {
        let mut reader = Cursor::new(b"aaaaaaaaaaaaaaaaaaaaaaaa\nnext\n".as_slice());
        let mut line = String::new();
        let first = read_bounded_line(&mut reader, &mut line, 8).expect("read bounded line");
        assert_eq!(first, 9);
        assert_eq!(line.len(), 9);
        read_bounded_line(&mut reader, &mut line, 8).expect("read next line");
        assert_eq!(line, "next\n");
    }

    #[test]
    fn video_geometry_rejects_zero_overflow_and_excessive_frames() {
        assert!(video_frame_size(0, 24).is_err());
        assert!(video_frame_size(u32::MAX, u32::MAX).is_err());
        assert!(video_frame_size(32_768, 32_768).is_err());
        assert_eq!(video_frame_size(64, 48).ok(), Some(64 * 48 * 4));
    }

    #[test]
    fn native_render_height_is_capped_and_aspect_preserved() {
        assert_eq!(render_dimensions(1920, 1080), (1920, 1080));
        assert_eq!(render_dimensions(3840, 2160), (1920, 1080));
        assert_eq!(render_dimensions(4096, 2160), (2048, 1080));
        assert_eq!(render_dimensions(2560, 1440), (1920, 1080));
        assert_eq!(render_dimensions(1920, 1200), (1728, 1080));
        assert_eq!(render_dimensions(1280, 720), (1280, 720));
        assert_eq!(render_dimensions(0, 0), (2, 2));
    }

    #[test]
    fn display_cap_is_applied_before_scaling_and_timestamp_capture() {
        let capped = video_filter_chain(&[], 120.0, 1.0, Some(60.0), None, 1920, 1080);
        assert_eq!(capped[0], "fps=60.000000");
        assert_eq!(capped[1], "scale=1920:1080");
        assert_eq!(capped[2], "showinfo");

        let untouched = video_filter_chain(&[], 24.0, 1.0, Some(60.0), None, 1920, 1080);
        assert!(!untouched.iter().any(|filter| filter.starts_with("fps=")));

        // Playback speed multiplies the wall-clock frame rate: 40 fps at 2x
        // needs 30 output frames per media second to fit a 60 Hz panel.
        let fast = video_filter_chain(&[], 40.0, 2.0, Some(60.0), None, 1280, 720);
        assert_eq!(fast[0], "fps=30.000000");
    }

    #[test]
    fn smoothing_blends_after_scaling_and_before_timestamps() {
        let chain = video_filter_chain(&[], 24.0, 1.0, Some(60.0), Some(60.0), 1920, 1080);
        assert_eq!(chain[0], "scale=1920:1080");
        assert_eq!(chain[1], "minterpolate=fps=60.000000:mi_mode=blend");
        assert_eq!(chain[2], "showinfo");

        let none = video_filter_chain(&[], 24.0, 1.0, Some(60.0), None, 1920, 1080);
        assert!(!none
            .iter()
            .any(|filter| filter.starts_with("minterpolate=")));

        // A high-fps source is reduced before the scaler and never smoothed.
        let capped = video_filter_chain(&[], 120.0, 1.0, Some(60.0), None, 1920, 1080);
        assert_eq!(capped[0], "fps=60.000000");
        assert!(!capped
            .iter()
            .any(|filter| filter.starts_with("minterpolate=")));
    }

    #[test]
    fn fatal_errors_replace_fallback_warnings() {
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        set_error(
            &shared,
            &EngineError::recoverable(EngineErrorKind::Duration, "duration unknown"),
        );
        set_error(
            &shared,
            &EngineError::fatal(EngineErrorKind::Decode, "decoder failed"),
        );
        let stored = shared.stderr.lock().unwrap().clone().expect("error stored");
        assert_eq!(stored.severity, EngineErrorSeverity::Fatal);
        assert_eq!(stored.kind, EngineErrorKind::Decode);
        assert_eq!(stored.message.as_ref(), "decoder failed");
    }

    fn chained_speed(filters: &[String]) -> f32 {
        filters
            .iter()
            .map(|filter| {
                filter
                    .strip_prefix("atempo=")
                    .unwrap()
                    .parse::<f32>()
                    .unwrap()
            })
            .product()
    }

    #[test]
    fn atempo_stays_in_supported_range() {
        for requested in [0.05, 0.1, 0.5, 1.0, 2.0, 3.0, 16.0] {
            let filters = atempo_filters(requested);
            if requested == 1.0 {
                assert!(filters.is_empty());
                continue;
            }
            assert!(!filters.is_empty());
            for filter in &filters {
                let stage = filter
                    .strip_prefix("atempo=")
                    .unwrap()
                    .parse::<f32>()
                    .unwrap();
                assert!((0.5..=2.0).contains(&stage));
            }
            assert!((chained_speed(&filters) - requested).abs() < 0.0001);
        }
    }

    #[test]
    fn frame_path_delivers_each_frame_without_stale_bytes() {
        const FRAMES: usize = 240;
        const W: u32 = 64;
        const H: u32 = 48;
        let frame_size = (W * H * 4) as usize;
        let mut bytes = vec![0x5a_u8; frame_size * FRAMES];
        for (index, frame) in bytes.chunks_exact_mut(frame_size).enumerate() {
            frame[0] = (index % 251) as u8;
        }
        let (tx, rx) = sync_channel(2);
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        let started = Instant::now();
        let worker = thread::Builder::new()
            .name("nova-frame-path-test".into())
            .spawn(move || {
                video_reader(
                    Cursor::new(bytes),
                    VideoFormat {
                        width: W,
                        height: H,
                        frame_size,
                        // Effectively no pacing: this exercises the buffer path only.
                        fps: 60_000.0,
                        lead: Duration::ZERO,
                        late_limit: Duration::from_millis(250),
                        generation: 0,
                        pts: None,
                        frames_sent: Arc::new(AtomicU64::new(0)),
                    },
                    shared,
                    tx,
                    PathBuf::from("frame-path-test"),
                );
            })
            .expect("spawn frame path reader");

        let mut received = 0;
        while let Ok(frame) = rx.recv() {
            assert_eq!((frame.width, frame.height), (W, H));
            assert_eq!(frame.bgra.len(), frame_size);
            assert_eq!(frame.bgra[0], (received % 251) as u8);
            assert!(frame.bgra[1..].iter().all(|&byte| byte == 0x5a));
            received += 1;
        }
        worker.join().expect("frame path reader");
        assert_eq!(received, FRAMES);
        let elapsed = started.elapsed();
        eprintln!("nova engine: {FRAMES} frames through the frame path in {elapsed:?}");
        if let Ok(budget) = std::env::var("NOVA_FRAME_PATH_BUDGET_MS") {
            let budget: u128 = budget.parse().expect("NOVA_FRAME_PATH_BUDGET_MS");
            assert!(
                elapsed.as_millis() <= budget,
                "frame path took {elapsed:?}, budget {budget} ms"
            );
        }
    }

    #[test]
    fn large_frame_path_timing() {
        const FRAMES: u64 = 30;
        const W: u32 = 1920;
        const H: u32 = 1080;
        let frame_size = (W * H * 4) as usize;
        let (tx, rx) = sync_channel(1);
        let shared = Arc::new(Shared::new(false, 1.0, 1.0, false, 1));
        let started = Instant::now();
        let worker = thread::Builder::new()
            .name("nova-large-frame-test".into())
            .spawn(move || {
                video_reader(
                    io::repeat(0x5a).take(frame_size as u64 * FRAMES),
                    VideoFormat {
                        width: W,
                        height: H,
                        frame_size,
                        fps: 60_000.0,
                        lead: Duration::ZERO,
                        late_limit: Duration::from_millis(250),
                        generation: 0,
                        pts: None,
                        frames_sent: Arc::new(AtomicU64::new(0)),
                    },
                    shared,
                    tx,
                    PathBuf::from("large-frame-test"),
                );
            })
            .expect("spawn large frame reader");

        let mut received = 0;
        while let Ok(frame) = rx.recv() {
            assert_eq!(frame.bgra.len(), frame_size);
            assert_eq!(frame.bgra[0], 0x5a);
            received += 1;
        }
        worker.join().expect("large frame reader");
        assert_eq!(received, FRAMES as usize);
        let elapsed = started.elapsed();
        eprintln!("nova engine: {FRAMES} {W}x{H} frames in {elapsed:?}");
        if let Ok(budget) = std::env::var("NOVA_LARGE_FRAME_BUDGET_MS") {
            let budget: u128 = budget.parse().expect("NOVA_LARGE_FRAME_BUDGET_MS");
            assert!(
                elapsed.as_millis() <= budget,
                "large frame path took {elapsed:?}, budget {budget} ms"
            );
        }
    }
}

#[cfg(test)]
mod off_track_selection_tests {
    use super::{track_selection_from_id, TrackSelection};

    #[test]
    fn off_row_disables_and_ids_select_streams() {
        assert_eq!(track_selection_from_id(None), TrackSelection::Disabled);
        assert_eq!(track_selection_from_id(Some(7)), TrackSelection::Stream(7));
    }
}
