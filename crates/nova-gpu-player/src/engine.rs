//! Decode worker: MediaSource -> PlaybackCore audio-master clock -> frame queue.
//!
//! The worker owns the demuxer, decoders, audio feeder and timeline. It sends
//! selected YUV frames to the render thread, tagged with the seek generation.
//! No pixel data is converted here; the render thread uploads the planes.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use nova_media::{Track, TrackKind};
use nova_media_playback::{MediaSource, MediaVideoSource};
use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PlaybackState, PresentAction,
    VideoFrame, VideoQueueLimits,
};

/// Keep about half a second of decoded video queued. The worker also feeds the
/// audio ring on the same thread; a catch-up feed can block for tens of
/// milliseconds, so frames must already be queued before they are due. The
/// core caps the queue at 16 frames, so 12 leaves room for selection.
const QUEUE_LEAD_FRAMES: usize = 12;
/// A device audio callback hands the clock whole buffers at a time. Keep
/// frames alive across a buffer plus a feed burst instead of retiring them at
/// the 10 ms default.
const LATE_DROP: Duration = Duration::from_millis(80);
const EVENT_CAPACITY: usize = 32;
const MAX_DECODE_SAMPLES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Command {
    Play,
    Pause,
    Seek(f64),
    Quit,
}

#[derive(Debug, Clone)]
pub struct ReadyInfo {
    pub headless: bool,
    pub device: String,
    pub channels: u16,
    pub sample_rate: u32,
}

#[derive(Debug)]
pub enum PlayerEvent {
    Ready(ReadyInfo),
    Frame { frame: VideoFrame, generation: u64 },
    Seeked(u64),
    State(PlaybackState),
    Ended,
    Error(String),
}

#[derive(Debug, Clone, Default)]
pub struct PlaybackInfo {
    pub duration_seconds: Option<f64>,
    pub video_size: Option<(u32, u32)>,
    pub video_codec: Option<String>,
    pub audio_channels: usize,
    pub audio_sample_rate: u32,
    pub audio_codec: Option<String>,
}

impl PlaybackInfo {
    fn from_media(media: &MediaSource) -> Self {
        let tracks = media.tracks();
        let video = tracks
            .iter()
            .find(|track| matches!(track.kind, TrackKind::Video));
        let audio = tracks
            .iter()
            .find(|track| matches!(track.kind, TrackKind::Audio));
        Self {
            duration_seconds: media.duration_seconds(),
            video_size: video.and_then(video_size),
            video_codec: video.map(codec),
            audio_channels: media.channels(),
            audio_sample_rate: media.sample_rate(),
            audio_codec: audio.map(codec),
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

#[derive(Default)]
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
    decode_us: Mutex<VecDeque<u64>>,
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
}

/// Owns the decode worker. Dropping it stops and joins the worker.
pub struct Player {
    commands: Sender<Command>,
    events: Receiver<PlayerEvent>,
    shared: Arc<SharedStats>,
    join: Option<JoinHandle<()>>,
    info: PlaybackInfo,
}

impl Player {
    pub fn open(path: &str, refresh_hz: f64) -> Result<Self, String> {
        let media = MediaSource::open(path).map_err(|error| error.to_string())?;
        let info = PlaybackInfo::from_media(&media);
        let duration = info.duration_seconds;
        let audio = Box::new(media.audio()) as Box<dyn AudioSource>;
        let video = media.video();
        let (commands, command_rx) = mpsc::channel();
        let (event_tx, events) = mpsc::sync_channel(EVENT_CAPACITY);
        let shared = Arc::new(SharedStats::default());
        let period = Duration::from_secs_f64(1.0 / refresh_hz.clamp(1.0, 1000.0));

        let worker_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("nova-gpu-decode".into())
            .spawn(move || {
                let mut core = match PlaybackCore::new_with_video_limits_or_headless(
                    audio,
                    period,
                    VideoQueueLimits::default(),
                ) {
                    Ok(core) => core,
                    Err(error) => {
                        let _ = event_tx.try_send(PlayerEvent::Error(error.to_string()));
                        return;
                    }
                };
                core.set_late_drop(LATE_DROP);
                let ready = ReadyInfo {
                    headless: core.is_headless(),
                    device: core.device_name(),
                    channels: core.channels(),
                    sample_rate: core.sample_rate(),
                };
                let _ = event_tx.try_send(PlayerEvent::Ready(ready));
                let headless = core.is_headless();
                let worker = Worker {
                    core,
                    video,
                    media,
                    commands: command_rx,
                    events: event_tx,
                    shared: worker_shared,
                    period,
                    duration,
                    ended: false,
                    headless,
                };
                worker.run();
            })
            .map_err(|error| error.to_string())?;

        Ok(Self {
            commands,
            events,
            shared,
            join: Some(join),
            info,
        })
    }

    pub fn info(&self) -> &PlaybackInfo {
        &self.info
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
    core: PlaybackCore,
    video: MediaVideoSource,
    media: MediaSource,
    commands: Receiver<Command>,
    events: SyncSender<PlayerEvent>,
    shared: Arc<SharedStats>,
    period: Duration,
    duration: Option<f64>,
    ended: bool,
    headless: bool,
}

impl Worker {
    fn run(mut self) {
        loop {
            match self.commands.recv_timeout(self.period) {
                Ok(Command::Quit) | Err(RecvTimeoutError::Disconnected) => return,
                Ok(command) => self.handle(command),
                Err(RecvTimeoutError::Timeout) => {}
            }

            let playing = self.core.state() == PlaybackState::Playing;
            if playing && !self.core.clock().paused() {
                // Select due frames before a potentially long audio feed.
                self.select_due();
            }

            // Headless has no device consumer; the initial prefill is enough.
            // Running the feeder for a full period every loop would decode
            // audio nobody hears and starve video selection on a slow machine.
            let feed_duration = if self.headless {
                Duration::ZERO
            } else {
                self.period
            };
            let report = match self.core.run_for(feed_duration) {
                Ok(report) => report,
                Err(error) => {
                    self.error(error.to_string());
                    return;
                }
            };
            for event in report.events {
                self.translate(event);
            }

            if playing && !self.core.clock().paused() {
                self.fill_lead();
                self.select_due();
            }
            self.snapshot();

            if !self.ended
                && self
                    .duration
                    .is_some_and(|seconds| self.core.media_time() >= seconds)
            {
                self.finish();
            }
        }
    }

    fn handle(&mut self, command: Command) {
        match command {
            Command::Quit => {}
            Command::Play => {
                for event in self.core.command(PlaybackCommand::Play) {
                    self.translate(event);
                }
            }
            Command::Pause => {
                for event in self.core.command(PlaybackCommand::Pause) {
                    self.translate(event);
                }
            }
            Command::Seek(position) => {
                if !position.is_finite() {
                    self.error("seek position is not finite");
                    return;
                }
                let requested = self.core.command(PlaybackCommand::Seek(position.max(0.0)));
                let generation = requested.iter().find_map(|event| match event {
                    PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
                    _ => None,
                });
                for event in requested {
                    self.translate(event);
                }
                let Some(generation) = generation else {
                    self.error("seek was not accepted");
                    return;
                };
                for event in self.core.command(PlaybackCommand::CompleteSeek(generation)) {
                    self.translate(event);
                }
                let generation = self.core.video_generation();
                self.shared.generation.store(generation, Ordering::Relaxed);
                let _ = self.events.try_send(PlayerEvent::Seeked(generation));
            }
        }
    }

    fn translate(&mut self, event: PlaybackEvent) {
        match event {
            PlaybackEvent::State(state) => {
                let _ = self.events.try_send(PlayerEvent::State(state));
            }
            PlaybackEvent::Ended => {
                if !self.ended {
                    self.ended = true;
                    self.shared.ended.store(true, Ordering::Relaxed);
                    let _ = self.events.try_send(PlayerEvent::Ended);
                }
            }
            PlaybackEvent::Failed(code) => {
                self.error(format!("playback failed with code {code}"));
            }
            PlaybackEvent::SeekRequested(_, _) | PlaybackEvent::SeekCompleted => {}
        }
    }

    fn finish(&mut self) {
        for event in self.core.command(PlaybackCommand::Finish) {
            self.translate(event);
        }
        if !self.ended {
            self.ended = true;
            self.shared.ended.store(true, Ordering::Relaxed);
            let _ = self.events.try_send(PlayerEvent::Ended);
        }
    }

    /// Decode at most one frame per loop. Decoding the whole 0.5 s lead in one
    /// call makes a slow machine drop everything due during that burst.
    fn fill_lead(&mut self) {
        if self.core.video_queue_len() >= QUEUE_LEAD_FRAMES {
            return;
        }
        let started = Instant::now();
        let pushed = self.video.push_next(&mut self.core).is_some();
        if pushed {
            self.shared.record_decode(started.elapsed());
        }
    }

    /// Send the newest frames due at the audio-master time. Called before and
    /// after the audio feed so a long feed cannot delay selection.
    fn select_due(&mut self) {
        let now = Instant::now();
        let generation = self.core.video_generation();
        let mut latest = None;
        while let Some(frame) = self.core.next_video_frame(now) {
            if matches!(
                self.core.video_present_decision(now, &frame),
                PresentAction::Drop
            ) {
                continue;
            }
            if let Some(superseded) = latest.replace(frame) {
                drop(superseded);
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
        let video = self.core.video_counters();
        self.shared.late.store(video.late, Ordering::Relaxed);
        self.shared
            .superseded
            .store(video.superseded, Ordering::Relaxed);
        self.shared
            .selected
            .store(video.selected, Ordering::Relaxed);
        let media = self.media.stats();
        self.shared
            .media_frames
            .store(media.video_frames, Ordering::Relaxed);
        self.shared
            .media_time_bits
            .store(self.core.media_time().to_bits(), Ordering::Relaxed);
    }

    fn error(&mut self, message: impl Into<String>) {
        let _ = self.events.try_send(PlayerEvent::Error(message.into()));
    }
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
