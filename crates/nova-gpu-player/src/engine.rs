//! Decode & audio worker: `MediaSource` -> WASAPI/cpal `AudioOutput` + `Feeder`
//! + `DspControls` / `MonotonicClock` -> bounded video frame queue.
//!
//! Supports:
//! - Windows 11 native WASAPI Shared / Exclusive and `cpal` fallback via
//!   `nova_audio::AudioOutput::open_with_config`
//! - Real-time lock-free `DspControls` (10-band EQ, ReplayGain/limiter, A/V delay)
//!   and live `AudioTelemetry` snapshots for the `Shift+I` HUD
//! - Video-only / audio-disabled playback on `MonotonicClock`
//! - Audio-only playback
//! - A-B loop (`SetAbLoop` / `ClearAbLoop`), forward frame-step (`StepForward`),
//!   and runtime audio track switching (`SelectAudioTrack` / `CycleAudioTrack`).
//!
//! No pixel data is converted on the CPU here; YUV420p planes go directly to
//! the GPU presenter.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nova_audio::{
    AudioConfig, AudioOutput, AudioOutputMode, AudioTelemetry, BufferPolicy, DspControls, Feeder,
    EQ_BAND_COUNT,
};
use nova_media::{Track, TrackKind};
use nova_media_playback::{
    ClockMode, MediaAudioSource, MediaOpenOptions, MediaSource, MediaVideoSource, MonotonicClock,
};
use nova_playback::{AudioSource, PlaybackState, VideoFrame};

const QUEUE_LEAD_FRAMES: usize = 12;
const LATE_DROP_SECONDS: f64 = 0.080;
const EVENT_CAPACITY: usize = 32;
const MAX_DECODE_SAMPLES: usize = 4096;
const CHUNK_FRAMES: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Seek(f64),
    StepForward,
    SetAbLoop(f64, f64),
    ClearAbLoop,
    SelectAudioTrack(u32),
    CycleAudioTrack,
    SetVolume(f32),
    SetMute(bool),
    Quit,
}

#[derive(Debug, Clone)]
pub struct ReadyInfo {
    pub headless: bool,
    pub device: String,
    pub channels: u16,
    pub sample_rate: u32,
    pub audio_mode: AudioOutputMode,
}

#[derive(Debug)]
pub enum PlayerEvent {
    Ready(ReadyInfo),
    Frame { frame: VideoFrame, generation: u64 },
    Seeked(u64),
    State(PlaybackState),
    AudioTrackChanged(u32),
    AbLoopWrapped(f64),
    Ended,
    Error(String),
}

/// Configuration for [`Player::open_with_config`].
#[derive(Clone)]
pub struct PlayerOpenConfig {
    pub refresh_hz: f64,
    pub audio_mode: AudioOutputMode,
    pub open_options: MediaOpenOptions,
    pub dsp: Arc<DspControls>,
}

impl PlayerOpenConfig {
    pub fn default_for_refresh(refresh_hz: f64) -> Self {
        Self {
            refresh_hz,
            audio_mode: AudioConfig::default().mode,
            open_options: MediaOpenOptions::default(),
            dsp: DspControls::new_arc(),
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PlaybackInfo {
    pub duration_seconds: Option<f64>,
    pub video_size: Option<(u32, u32)>,
    pub video_codec: Option<String>,
    pub audio_channels: usize,
    pub audio_sample_rate: u32,
    pub audio_codec: Option<String>,
    pub clock_mode: Option<ClockMode>,
    pub audio_tracks: Vec<Track>,
    pub selected_audio_track: Option<u32>,
    pub is_video_only: bool,
    pub is_audio_only: bool,
}

impl PlaybackInfo {
    fn from_media(media: &MediaSource) -> Self {
        let tracks = media.tracks();
        let video = tracks
            .iter()
            .find(|track| matches!(track.kind, TrackKind::Video));
        let selected_audio = media.selected_audio_track();
        let audio = selected_audio
            .and_then(|id| tracks.iter().find(|t| t.id == id))
            .or_else(|| {
                tracks
                    .iter()
                    .find(|track| matches!(track.kind, TrackKind::Audio))
            });
        Self {
            duration_seconds: media.duration_seconds(),
            video_size: video.and_then(video_size),
            video_codec: video.map(codec),
            audio_channels: media.channels(),
            audio_sample_rate: media.sample_rate(),
            audio_codec: audio.map(codec),
            clock_mode: Some(media.clock_mode()),
            audio_tracks: media.decodable_audio_tracks(),
            selected_audio_track: selected_audio,
            is_video_only: media.is_video_only(),
            is_audio_only: media.is_audio_only(),
        }
    }
}

fn video_size(track: &Track) -> Option<(u32, u32)> {
    Some((u32::from(track.width?), u32::from(track.height?)))
}

fn codec(track: &Track) -> String {
    track.codec.clone()
}

#[derive(Debug, Clone, Copy, Default)]
pub struct Counters {
    pub sent: u64,
    pub dropped: u64,
    pub late: u64,
    pub superseded: u64,
    pub selected: u64,
    pub media_frames: u64,
    pub ended: bool,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct DecodeStats {
    pub samples: usize,
    pub p50_us: u64,
    pub p99_us: u64,
}

struct SharedStats {
    media_time_bits: AtomicU64,
    generation: AtomicU64,
    sent: AtomicU64,
    dropped: AtomicU64,
    late: AtomicU64,
    superseded: AtomicU64,
    selected: AtomicU64,
    media_frames: AtomicU64,
    ended: AtomicBool,
    active_audio_track: AtomicU32,
    has_audio_track: AtomicBool,
    clock_is_audio_master: AtomicBool,
    decode_us: Mutex<VecDeque<u64>>,
    audio_telemetry: Mutex<Option<AudioTelemetry>>,
}

impl Default for SharedStats {
    fn default() -> Self {
        Self {
            media_time_bits: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            dropped: AtomicU64::new(0),
            late: AtomicU64::new(0),
            superseded: AtomicU64::new(0),
            selected: AtomicU64::new(0),
            media_frames: AtomicU64::new(0),
            ended: AtomicBool::new(false),
            active_audio_track: AtomicU32::new(0),
            has_audio_track: AtomicBool::new(false),
            clock_is_audio_master: AtomicBool::new(false),
            decode_us: Mutex::new(VecDeque::new()),
            audio_telemetry: Mutex::new(None),
        }
    }
}

impl SharedStats {
    fn media_time(&self) -> f64 {
        f64::from_bits(self.media_time_bits.load(Ordering::Relaxed))
    }

    fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    fn record_decode(&self, elapsed: Duration) {
        let micros = elapsed.as_micros().min(u128::from(u64::MAX)) as u64;
        let mut samples = self
            .decode_us
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if samples.len() == MAX_DECODE_SAMPLES {
            samples.pop_front();
        }
        samples.push_back(micros);
    }

    fn decode_stats(&self) -> DecodeStats {
        let samples = self
            .decode_us
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if samples.is_empty() {
            return DecodeStats::default();
        }
        let mut sorted: Vec<u64> = samples.iter().copied().collect();
        sorted.sort_unstable();
        DecodeStats {
            samples: sorted.len(),
            p50_us: sorted[(sorted.len() - 1) * 50 / 100],
            p99_us: sorted[(sorted.len() - 1) * 99 / 100],
        }
    }

    fn counters(&self) -> Counters {
        Counters {
            sent: self.sent.load(Ordering::Relaxed),
            dropped: self.dropped.load(Ordering::Relaxed),
            late: self.late.load(Ordering::Relaxed),
            superseded: self.superseded.load(Ordering::Relaxed),
            selected: self.selected.load(Ordering::Relaxed),
            media_frames: self.media_frames.load(Ordering::Relaxed),
            ended: self.ended.load(Ordering::Relaxed),
        }
    }

    fn set_audio_track(&self, id: Option<u32>) {
        match id {
            Some(track_id) => {
                self.active_audio_track.store(track_id, Ordering::Relaxed);
                self.has_audio_track.store(true, Ordering::Relaxed);
            }
            None => self.has_audio_track.store(false, Ordering::Relaxed),
        }
    }

    fn audio_track(&self) -> Option<u32> {
        if self.has_audio_track.load(Ordering::Relaxed) {
            Some(self.active_audio_track.load(Ordering::Relaxed))
        } else {
            None
        }
    }

    fn publish_audio_telemetry(&self, telemetry: Option<AudioTelemetry>) {
        let mut guard = self
            .audio_telemetry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = telemetry;
    }

    fn audio_telemetry(&self) -> Option<AudioTelemetry> {
        self.audio_telemetry
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// Owns the decode worker. Dropping it stops and joins the worker.
pub struct Player {
    commands: Sender<Command>,
    events: Receiver<PlayerEvent>,
    shared: Arc<SharedStats>,
    dsp: Arc<DspControls>,
    join: Option<JoinHandle<()>>,
    info: PlaybackInfo,
}

impl Player {
    pub fn open(path: &str, refresh_hz: f64) -> Result<Self, String> {
        Self::open_with_config(path, PlayerOpenConfig::default_for_refresh(refresh_hz))
    }

    /// Open media with explicit WASAPI/cpal audio mode, `MediaOpenOptions`
    /// (video-only / audio-disabled / audio-only), and shared real-time
    /// [`DspControls`].
    pub fn open_with_config(path: &str, config: PlayerOpenConfig) -> Result<Self, String> {
        let media = MediaSource::open_with_options(path, config.open_options)
            .map_err(|error| error.to_string())?;
        let info = PlaybackInfo::from_media(&media);
        let duration = info.duration_seconds;
        let audio = media.audio();
        let video = media.video();
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::sync_channel(EVENT_CAPACITY);
        let shared = Arc::new(SharedStats::default());
        shared.set_audio_track(media.selected_audio_track());
        shared.clock_is_audio_master.store(
            media.clock_mode() == ClockMode::AudioMaster,
            Ordering::Relaxed,
        );
        let period = Duration::from_secs_f64(1.0 / config.refresh_hz.clamp(1.0, 1000.0));
        let dsp = Arc::clone(&config.dsp);
        let worker_dsp = Arc::clone(&dsp);
        let worker_shared = Arc::clone(&shared);
        let audio_mode = config.audio_mode;
        let has_video = media.has_video();

        let join = thread::Builder::new()
            .name("nova-gpu-decode".into())
            .spawn(move || {
                let worker = Worker::new(
                    media,
                    audio,
                    video,
                    audio_mode,
                    worker_dsp,
                    command_rx,
                    event_tx,
                    worker_shared,
                    period,
                    duration,
                    has_video,
                );
                worker.emit_ready();
                worker.run();
            })
            .map_err(|error| error.to_string())?;

        Ok(Self {
            commands,
            events,
            shared,
            dsp,
            join: Some(join),
            info,
        })
    }

    pub fn info(&self) -> &PlaybackInfo {
        &self.info
    }

    /// Shared lock-free real-time DSP parameter bank synced to the active audio
    /// output stream.
    pub fn dsp(&self) -> Arc<DspControls> {
        Arc::clone(&self.dsp)
    }

    /// Live audio engine telemetry snapshot for the `Shift+I` HUD.
    pub fn audio_telemetry(&self) -> Option<AudioTelemetry> {
        self.shared.audio_telemetry()
    }

    /// Currently active audio track ID, if any.
    pub fn active_audio_track(&self) -> Option<u32> {
        self.shared.audio_track()
    }

    /// Active master clock mode (`AudioMaster` or `MonotonicWall`).
    pub fn clock_mode(&self) -> ClockMode {
        if self.shared.clock_is_audio_master.load(Ordering::Relaxed) {
            ClockMode::AudioMaster
        } else {
            ClockMode::MonotonicWall
        }
    }

    pub fn media_time(&self) -> f64 {
        self.shared.media_time()
    }

    pub fn generation(&self) -> u64 {
        self.shared.generation()
    }

    pub fn counters(&self) -> Counters {
        self.shared.counters()
    }

    pub fn decode_stats(&self) -> DecodeStats {
        self.shared.decode_stats()
    }

    pub fn try_recv(&self) -> Option<PlayerEvent> {
        self.events.try_recv().ok()
    }

    pub fn send(&self, command: Command) -> Result<(), String> {
        self.commands
            .send(command)
            .map_err(|_| "decode worker is gone".to_owned())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Quit);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

struct Worker {
    media: MediaSource,
    audio: MediaAudioSource,
    video: MediaVideoSource,
    feeder: Option<Feeder>,
    audio_mode: AudioOutputMode,
    control_dsp: Arc<DspControls>,
    synced_dsp_gen: u64,
    clock: MonotonicClock,
    audio_base_time: f64,
    audio_base_written_samples: u64,
    state: PlaybackState,
    generation: u64,
    video_queue: VecDeque<VideoFrame>,
    commands: Receiver<Command>,
    events: SyncSender<PlayerEvent>,
    shared: Arc<SharedStats>,
    period: Duration,
    duration: Option<f64>,
    has_video: bool,
    headless: bool,
    ended: bool,
}

impl Worker {
    #[allow(clippy::too_many_arguments)]
    fn new(
        media: MediaSource,
        audio: MediaAudioSource,
        video: MediaVideoSource,
        audio_mode: AudioOutputMode,
        control_dsp: Arc<DspControls>,
        commands: Receiver<Command>,
        events: SyncSender<PlayerEvent>,
        shared: Arc<SharedStats>,
        period: Duration,
        duration: Option<f64>,
        has_video: bool,
    ) -> Self {
        let uses_audio_output = media.clock_mode() == ClockMode::AudioMaster;
        let policy = BufferPolicy::default();
        let output = if uses_audio_output {
            let audio_cfg = AudioConfig::with_policy(policy)
                .with_mode(audio_mode)
                .with_preferred_format(media.sample_rate(), media.channels().max(1) as u16);
            AudioOutput::open_with_config(audio_cfg)
                .unwrap_or_else(|_| AudioOutput::open_headless_with_policy(policy))
        } else {
            AudioOutput::open_headless_with_policy(policy)
        };
        let headless = output.is_headless() || !uses_audio_output;
        let base_written = output.ring().written_samples();
        let feeder = Feeder::new(
            output,
            media.sample_rate().max(1),
            media.channels().max(1),
            CHUNK_FRAMES,
            policy,
        )
        .ok();
        let mut worker = Self {
            media,
            audio,
            video,
            feeder,
            audio_mode,
            control_dsp,
            synced_dsp_gen: 0,
            clock: MonotonicClock::new(0.0),
            audio_base_time: 0.0,
            audio_base_written_samples: base_written,
            state: PlaybackState::Playing,
            generation: 0,
            video_queue: VecDeque::new(),
            commands,
            events,
            shared,
            period,
            duration,
            has_video,
            headless,
            ended: false,
        };
        worker.sync_dsp();
        worker
    }

    fn emit_ready(&self) {
        let ready = if let Some(feeder) = &self.feeder {
            let telemetry = feeder.output.telemetry();
            self.shared.publish_audio_telemetry(Some(telemetry.clone()));
            ReadyInfo {
                headless: self.headless,
                device: telemetry.device_name,
                channels: telemetry.channels,
                sample_rate: telemetry.sample_rate,
                audio_mode: telemetry.active_mode,
            }
        } else {
            self.shared.publish_audio_telemetry(None);
            ReadyInfo {
                headless: true,
                device: "silent".into(),
                channels: self.media.channels().max(1) as u16,
                sample_rate: self.media.sample_rate(),
                audio_mode: self.audio_mode,
            }
        };
        let _ = self.events.try_send(PlayerEvent::Ready(ready));
        let _ = self.events.try_send(PlayerEvent::State(self.state));
    }

    fn run(mut self) {
        loop {
            match self.commands.recv_timeout(self.period) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
            }

            self.sync_dsp();

            let playing = self.state == PlaybackState::Playing;
            if playing {
                if self.has_video {
                    self.select_due();
                }
                self.pump_audio();
                if self.has_video {
                    self.fill_lead();
                    self.select_due();
                }
                self.check_ab_loop();
            }

            self.snapshot();

            if !self.ended
                && self
                    .duration
                    .is_some_and(|seconds| self.current_media_time() >= seconds)
            {
                self.finish();
            }
        }
    }

    fn sync_dsp(&mut self) {
        let gen = self.control_dsp.generation();
        if gen == self.synced_dsp_gen {
            return;
        }
        if let Some(feeder) = &self.feeder {
            let dst = feeder.output.dsp();
            copy_dsp_controls(&self.control_dsp, &dst);
        }
        self.synced_dsp_gen = gen;
    }

    fn current_media_time(&self) -> f64 {
        if self.headless || self.media.clock_mode() == ClockMode::MonotonicWall {
            return self.clock.position();
        }
        let Some(feeder) = &self.feeder else {
            return self.clock.position();
        };
        if self.state != PlaybackState::Playing {
            return self.clock.position();
        }
        let written = feeder.output.ring().written_samples();
        let delta_samples = written.saturating_sub(self.audio_base_written_samples);
        let ch = usize::from(feeder.output.channels()).max(1) as f64;
        let rate = f64::from(feeder.output.sample_rate().max(1));
        let audio_pos = self.audio_base_time + (delta_samples as f64 / ch) / rate;
        if delta_samples == 0 {
            self.clock.position()
        } else {
            audio_pos
        }
    }

    fn pump_audio(&mut self) {
        if self.headless || self.media.clock_mode() == ClockMode::MonotonicWall {
            return;
        }
        let Some(feeder) = self.feeder.as_mut() else {
            return;
        };
        let audio = &mut self.audio;
        let channels = audio.channels().max(1);
        let mut scratch = vec![0.0f32; CHUNK_FRAMES * channels];
        let target = feeder.fill_target();
        let result = feeder.fill_eof(target, || {
            let frames = audio.produce(&mut scratch);
            if frames == 0 && audio.is_eof() {
                None
            } else {
                Some(scratch[..frames * channels].to_vec())
            }
        });
        if let Err(error) = result {
            self.error(format!("audio feed error: {error}"));
        }
    }

    fn check_ab_loop(&mut self) {
        let pos = self.current_media_time();
        if let Some(loop_start) = self.media.check_ab_loop(pos) {
            self.perform_seek(loop_start);
            let _ = self.events.try_send(PlayerEvent::AbLoopWrapped(loop_start));
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Quit => {}
            Command::Play => {
                self.state = PlaybackState::Playing;
                self.clock.play(Instant::now());
                if let Some(feeder) = self.feeder.as_mut() {
                    let _ = feeder.output.resume();
                    self.audio_base_time = self.clock.position();
                    self.audio_base_written_samples = feeder.output.ring().written_samples();
                }
                let _ = self.events.try_send(PlayerEvent::State(self.state));
            }
            Command::Pause => {
                let pos = self.current_media_time();
                let now = Instant::now();
                self.clock.seek(now, pos);
                self.clock.pause(now);
                self.state = PlaybackState::Paused;
                if let Some(feeder) = self.feeder.as_mut() {
                    feeder.output.pause();
                }
                let _ = self.events.try_send(PlayerEvent::State(self.state));
            }
            Command::Seek(position) => {
                if !position.is_finite() {
                    self.error("seek position is not finite");
                    return;
                }
                self.perform_seek(position.max(0.0));
            }
            Command::StepForward => {
                let now = Instant::now();
                if self.state == PlaybackState::Playing {
                    let pos = self.current_media_time();
                    self.clock.seek(now, pos);
                    self.clock.pause(now);
                    self.state = PlaybackState::Paused;
                    if let Some(feeder) = self.feeder.as_mut() {
                        feeder.output.pause();
                    }
                    let _ = self.events.try_send(PlayerEvent::State(self.state));
                }
                if !self.has_video {
                    return;
                }
                let next_frame = if let Some(queued) = self.video_queue.pop_front() {
                    Ok(Some(queued))
                } else {
                    self.media.step_frame_forward()
                };
                match next_frame {
                    Ok(Some(frame)) => {
                        self.clock.seek(now, frame.pts);
                        self.audio_base_time = frame.pts;
                        self.shared
                            .media_time_bits
                            .store(frame.pts.to_bits(), Ordering::Relaxed);
                        self.shared.selected.fetch_add(1, Ordering::Relaxed);
                        if self
                            .events
                            .try_send(PlayerEvent::Frame {
                                frame,
                                generation: self.generation,
                            })
                            .is_ok()
                        {
                            self.shared.sent.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Ok(None) => self.finish(),
                    Err(error) => self.error(format!("frame step failed: {error}")),
                }
            }
            Command::SetAbLoop(start, end) => {
                if let Err(error) = self.media.set_ab_loop(start, end) {
                    self.error(error.to_string());
                }
            }
            Command::ClearAbLoop => {
                self.media.clear_ab_loop();
            }
            Command::SelectAudioTrack(id) => self.switch_audio_track(id),
            Command::CycleAudioTrack => {
                let tracks = self.media.decodable_audio_tracks();
                if tracks.len() < 2 {
                    return;
                }
                let current = self.media.selected_audio_track();
                let next_idx = current
                    .and_then(|id| tracks.iter().position(|t| t.id == id))
                    .map(|idx| (idx + 1) % tracks.len())
                    .unwrap_or(0);
                let next_id = tracks[next_idx].id;
                self.switch_audio_track(next_id);
            }
            Command::SetVolume(vol) => {
                if let Some(feeder) = &self.feeder {
                    feeder.output.set_volume(vol.clamp(0.0, 2.0));
                }
            }
            Command::SetMute(muted) => {
                if let Some(feeder) = &self.feeder {
                    feeder.output.set_mute(muted);
                }
            }
        }
    }

    fn perform_seek(&mut self, target: f64) {
        let was_playing = self.state == PlaybackState::Playing;
        if let Some(feeder) = self.feeder.as_mut() {
            feeder.output.pause();
            let _ = feeder.clear();
        }
        self.media.seek(target);
        self.video_queue.clear();
        self.generation = self.generation.wrapping_add(1);
        self.shared
            .generation
            .store(self.generation, Ordering::Relaxed);
        let now = Instant::now();
        self.clock.seek(now, target);
        self.audio_base_time = target;
        if let Some(feeder) = self.feeder.as_mut() {
            self.audio_base_written_samples = feeder.output.ring().written_samples();
            if was_playing {
                let _ = feeder.output.resume();
            }
        }
        self.ended = false;
        self.shared.ended.store(false, Ordering::Relaxed);
        let _ = self.events.try_send(PlayerEvent::Seeked(self.generation));
    }

    fn switch_audio_track(&mut self, id: u32) {
        if let Err(error) = self.media.select_audio_track(id) {
            self.error(format!("audio track switch failed: {error}"));
            return;
        }
        self.shared.set_audio_track(Some(id));
        self.shared.clock_is_audio_master.store(
            self.media.clock_mode() == ClockMode::AudioMaster,
            Ordering::Relaxed,
        );
        let was_playing = self.state == PlaybackState::Playing;
        if let Some(mut old_feeder) = self.feeder.take() {
            old_feeder.output.pause();
            old_feeder.output.ring().clear();
            let policy = old_feeder.output.buffer_policy();
            let pos = self.current_media_time();
            self.audio_base_time = pos;
            self.audio_base_written_samples = old_feeder.output.ring().written_samples();
            match Feeder::new(
                old_feeder.output,
                self.media.sample_rate().max(1),
                self.media.channels().max(1),
                CHUNK_FRAMES,
                policy,
            ) {
                Ok(mut rebuilt) => {
                    if was_playing {
                        let _ = rebuilt.output.resume();
                    }
                    self.feeder = Some(rebuilt);
                }
                Err(error) => self.error(format!("audio resampler rebuild failed: {error}")),
            }
        }
        let _ = self.events.try_send(PlayerEvent::AudioTrackChanged(id));
    }

    fn finish(&mut self) {
        if !self.ended {
            self.ended = true;
            self.state = PlaybackState::Ended;
            self.clock.pause(Instant::now());
            if let Some(feeder) = self.feeder.as_mut() {
                feeder.output.pause();
            }
            self.shared.ended.store(true, Ordering::Relaxed);
            let _ = self
                .events
                .try_send(PlayerEvent::State(PlaybackState::Ended));
            let _ = self.events.try_send(PlayerEvent::Ended);
        }
    }

    fn fill_lead(&mut self) {
        if self.video_queue.len() >= QUEUE_LEAD_FRAMES {
            return;
        }
        let started = Instant::now();
        if let Ok(Some(frame)) = self.video.next_frame_checked() {
            self.shared.record_decode(started.elapsed());
            self.video_queue.push_back(frame);
        }
    }

    fn select_due(&mut self) {
        let now_media = self.current_media_time();
        let generation = self.generation;
        let mut latest = None;
        while let Some(front) = self.video_queue.front() {
            if front.pts > now_media + self.period.as_secs_f64() {
                break;
            }
            let frame = self.video_queue.pop_front().expect("checked front");
            if now_media - frame.pts > LATE_DROP_SECONDS {
                self.shared.late.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            self.shared.selected.fetch_add(1, Ordering::Relaxed);
            if let Some(superseded) = latest.replace(frame) {
                drop(superseded);
                self.shared.superseded.fetch_add(1, Ordering::Relaxed);
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
        let Some(frame) = latest else {
            return;
        };
        match self
            .events
            .try_send(PlayerEvent::Frame { frame, generation })
        {
            Ok(()) => {
                self.shared.sent.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_)) | Err(TrySendError::Disconnected(_)) => {
                self.shared.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    fn snapshot(&mut self) {
        let media = self.media.stats();
        self.shared
            .media_frames
            .store(media.video_frames, Ordering::Relaxed);
        self.shared
            .media_time_bits
            .store(self.current_media_time().to_bits(), Ordering::Relaxed);
        if let Some(feeder) = &self.feeder {
            self.shared
                .publish_audio_telemetry(Some(feeder.output.telemetry()));
        }
    }

    fn error(&mut self, message: impl Into<String>) {
        let _ = self.events.try_send(PlayerEvent::Error(message.into()));
    }
}

fn copy_dsp_controls(src: &DspControls, dst: &DspControls) {
    dst.set_bypass(src.is_bypassed());
    dst.set_eq_enabled(src.is_eq_enabled());
    for i in 0..EQ_BAND_COUNT {
        if let Some(band) = src.eq_band(i) {
            dst.set_eq_band(i, band);
        }
    }
    dst.set_preamp_db(src.preamp_db());
    dst.set_replay_gain(src.replay_gain_db(), src.replay_gain_peak());
    dst.set_limiter(src.limiter());
    dst.set_delay_ms(src.delay_ms());
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn playback_info_reads_video_and_audio_tracks() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../nova-media/tests/data/small_b.mp4");
        let media = MediaSource::open(path.to_str().expect("path")).expect("open");
        let info = PlaybackInfo::from_media(&media);
        assert!(info.video_size.is_some());
        assert!(info.duration_seconds.is_some());
        assert!(info.audio_channels > 0);
        // small_b.mp4 is video-only, so it selects MonotonicWall clock cleanly.
        assert_eq!(info.clock_mode, Some(ClockMode::MonotonicWall));
    }

    #[test]
    fn playback_info_detects_audio_master_for_av_clip() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../nova-app-engine/tests/data/h264_aac_720p_3s.mp4");
        let media = MediaSource::open(path.to_str().expect("path")).expect("open");
        let info = PlaybackInfo::from_media(&media);
        assert!(info.video_size.is_some());
        assert!(!info.audio_tracks.is_empty());
        assert_eq!(info.clock_mode, Some(ClockMode::AudioMaster));
    }

    #[test]
    fn audio_disabled_mode_uses_monotonic_wall_clock() {
        let path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../nova-media/tests/data/small_b.mp4");
        let mut cfg = PlayerOpenConfig::default_for_refresh(60.0);
        cfg.open_options = MediaOpenOptions::audio_disabled();
        let player = Player::open_with_config(path.to_str().expect("path"), cfg).expect("open");
        assert_eq!(player.clock_mode(), ClockMode::MonotonicWall);
        // Step forward while paused produces a decoded frame cleanly.
        player.send(Command::StepForward).expect("step");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut got_frame = false;
        while Instant::now() < deadline {
            if let Some(PlayerEvent::Frame { frame, .. }) = player.try_recv() {
                assert!(frame.width > 0 && frame.height > 0);
                got_frame = true;
                break;
            }
            thread::sleep(Duration::from_millis(5));
        }
        assert!(got_frame, "StepForward must emit a decoded frame");
    }

    #[test]
    fn decode_stats_percentiles_are_nearest_rank() {
        let shared = SharedStats::default();
        for value in 1..=100 {
            shared.record_decode(Duration::from_micros(value));
        }
        let stats = shared.decode_stats();
        assert_eq!(stats.samples, 100);
        assert_eq!(stats.p50_us, 50);
        assert_eq!(stats.p99_us, 99);
    }

    #[test]
    fn decode_sample_ring_is_bounded() {
        let shared = SharedStats::default();
        for value in 0..(MAX_DECODE_SAMPLES as u64 + 10) {
            shared.record_decode(Duration::from_micros(value));
        }
        assert_eq!(shared.decode_stats().samples, MAX_DECODE_SAMPLES);
    }
}
