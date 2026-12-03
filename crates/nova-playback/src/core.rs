//! Playback timeline: transport + audio-master clock over the audio feeder.

use crate::source::AudioSource;
use nova_audio::{AudioError, AudioOutput, BufferPolicy, Feeder, RingBuffer};
use nova_engine::{
    Command as EngineCommand, Event as EngineEvent, PlaybackClock, PlaybackState, PresentAction,
    PresentationScheduler, Transport,
};
use std::sync::Arc;
use std::time::{Duration, Instant};

const CHUNK_FRAMES: usize = 512;
const LEAD: Duration = Duration::from_millis(2);
const LATE_DROP: Duration = Duration::from_millis(10);

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlaybackCommand {
    Play,
    Pause,
    Seek(f64),
    /// Async completion token from `SeekRequested`. Stale generations are ignored.
    CompleteSeek(u64),
    SetSpeed(f64),
    SetVolume(f64),
    SetMute(bool),
    /// EOF from the next media unit.
    Finish,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum PlaybackEvent {
    State(PlaybackState),
    SeekRequested(f64, u64),
    SeekCompleted,
    Ended,
    Failed(i32),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct AudioCounters {
    pub underruns: u64,
    pub overruns: u64,
    pub resyncs: u64,
}

#[derive(Debug, Clone)]
pub struct RunReport {
    pub media_time: f64,
    /// Media frames accounted to the clock including atempo.
    pub played_frames: u64,
    /// Frames queued before the device started; never part of a normal run.
    pub prefill_frames: u64,
    /// Frames the device actually popped during this run (0 when headless).
    pub written_frames: u64,
    pub resyncs: u64,
    pub eof: bool,
    /// `None` in headless mode: with no device consumer, under/overruns do not apply.
    pub counters: Option<AudioCounters>,
    pub events: Vec<PlaybackEvent>,
}

/// Owns the playback timeline end to end for a synthetic/PCM source.
pub struct PlaybackCore {
    transport: Transport,
    clock: PlaybackClock,
    presentation: PresentationScheduler,
    feeder: Feeder,
    source: Box<dyn AudioSource>,
    src_rate: u32,
    src_channels: usize,
    speed: f64,
    /// Media frames played since the current seek epoch (atempo included).
    played_media_frames: f64,
    headless: bool,
}

impl PlaybackCore {
    /// Open the platform device, or the headless path when `NOVA_MUTE=1`.
    /// `refresh_period` is required: the integrated path must supply the
    /// renderer's measured period rather than inherit a silent default.
    pub fn new(source: Box<dyn AudioSource>, refresh_period: Duration) -> Result<Self, AudioError> {
        let output = AudioOutput::open()?;
        Self::with_output(source, output, refresh_period)
    }

    /// Explicit headless construction; never touches an audio device.
    pub fn headless(
        source: Box<dyn AudioSource>,
        refresh_period: Duration,
    ) -> Result<Self, AudioError> {
        Self::with_output(
            source,
            AudioOutput::open_headless_with_policy(BufferPolicy::default()),
            refresh_period,
        )
    }

    fn with_output(
        source: Box<dyn AudioSource>,
        output: AudioOutput,
        refresh_period: Duration,
    ) -> Result<Self, AudioError> {
        let src_rate = source.sample_rate();
        let src_channels = source.channels();
        if src_rate == 0 || src_channels == 0 {
            return Err(AudioError::InvalidConfig(
                "audio source needs channels and sample_rate > 0".into(),
            ));
        }
        let policy = output.buffer_policy();
        let headless = output.is_headless();
        let feeder = Feeder::new(output, src_rate, src_channels, CHUNK_FRAMES, policy)?;
        let now = Instant::now();
        let mut transport = Transport::new();
        transport.handle(EngineCommand::Play);
        Ok(Self {
            transport,
            clock: PlaybackClock::new(now, 0.0, 1.0, true),
            presentation: PresentationScheduler::new(refresh_period, LEAD, LATE_DROP),
            feeder,
            source,
            src_rate,
            src_channels,
            speed: 1.0,
            played_media_frames: 0.0,
            headless,
        })
    }

    /// Replace the presentation phase with the renderer's measured period.
    pub fn set_refresh_period(&mut self, refresh_period: Duration) {
        let origin = self.presentation.origin();
        self.presentation = PresentationScheduler::with_origin(
            origin,
            refresh_period,
            self.presentation.pre_present_lead(),
            self.presentation.late_drop(),
        );
    }

    /// Apply a transport command. Events are returned to the caller verbatim.
    pub fn command(&mut self, cmd: PlaybackCommand) -> Vec<PlaybackEvent> {
        let mut out = Vec::new();
        match cmd {
            PlaybackCommand::Play => {
                for event in self.transport.handle(EngineCommand::Play) {
                    self.translate(event, &mut out);
                }
                self.clock
                    .set_paused(Instant::now(), self.media_time(), false);
                let _ = self.feeder.output.resume();
            }
            PlaybackCommand::Pause => {
                for event in self.transport.handle(EngineCommand::Pause) {
                    self.translate(event, &mut out);
                }
                self.clock
                    .set_paused(Instant::now(), self.media_time(), true);
                self.feeder.output.pause();
            }
            PlaybackCommand::Seek(position) => {
                for event in self.transport.handle(EngineCommand::Seek {
                    position_seconds: position,
                }) {
                    self.translate(event, &mut out);
                }
                // Stop audible pre-seek audio while the worker seeks. The
                // ring is cleared only when a live generation completes.
                self.feeder.output.pause();
            }
            PlaybackCommand::CompleteSeek(generation) => {
                let target = self.transport.seek_target();
                let events = self
                    .transport
                    .handle(EngineCommand::MarkSeeked { generation });
                let completed = events
                    .iter()
                    .any(|event| matches!(event, EngineEvent::SeekCompleted));
                // Only a live completion may rebase the clock, reset the
                // audio epoch and clear the queued pre-seek audio.
                if completed {
                    self.apply_seek(target.unwrap_or(0.0), &mut out);
                }
                for event in events {
                    self.translate(event, &mut out);
                }
            }
            PlaybackCommand::SetSpeed(speed) => {
                for event in self.transport.handle(EngineCommand::SetSpeed(speed)) {
                    self.translate(event, &mut out);
                }
                let speed = self.transport.speed();
                self.clock.set_speed(Instant::now(), speed);
                self.source.set_speed(speed);
                self.speed = speed;
            }
            PlaybackCommand::SetVolume(volume) => {
                for event in self.transport.handle(EngineCommand::SetVolume(volume)) {
                    self.translate(event, &mut out);
                }
                self.feeder.output.set_volume(volume as f32);
            }
            PlaybackCommand::SetMute(mute) => self.feeder.output.set_mute(mute),
            PlaybackCommand::Finish => {
                for event in self.transport.handle(EngineCommand::MarkEnded) {
                    self.translate(event, &mut out);
                }
                self.feeder.output.pause();
            }
        }
        out
    }

    fn translate(&self, event: EngineEvent, out: &mut Vec<PlaybackEvent>) {
        let event = match event {
            EngineEvent::StateChanged(state) => PlaybackEvent::State(state),
            EngineEvent::SeekRequested(position, generation) => {
                PlaybackEvent::SeekRequested(position, generation)
            }
            EngineEvent::SeekCompleted => PlaybackEvent::SeekCompleted,
            EngineEvent::Ended => PlaybackEvent::Ended,
            EngineEvent::Failed { code } => PlaybackEvent::Failed(code),
            EngineEvent::Loaded | EngineEvent::SpeedChanged(_) | EngineEvent::VolumeChanged(_) => {
                return;
            }
        };
        out.push(event);
    }

    fn apply_seek(&mut self, position: f64, out: &mut Vec<PlaybackEvent>) {
        // The callback must be stopped before the ring is reset.
        self.feeder.output.pause();
        if self.feeder.clear().is_err() {
            for event in self
                .transport
                .handle(EngineCommand::MarkFailed { code: -2 })
            {
                self.translate(event, out);
            }
            return;
        }
        self.played_media_frames = 0.0;
        self.source.seek(position);
        let now = Instant::now();
        self.clock.rebase(now, position, self.speed, true);
        // set_played_samples ignores reports while paused. Reset the counter
        // directly so a seek from Paused does not swallow the first report
        // after resume.
        self.clock.reset_audio_epoch();
        if self.transport.state() == PlaybackState::Playing {
            let _ = self.feeder.output.resume();
        }
    }

    /// The clock divides played samples by both rate and speed; because the
    /// source counter already advances at `speed`, hand it the atempo-adjusted
    /// rate so media time advances at the transport speed.
    fn clock_rate(&self) -> u32 {
        (f64::from(self.src_rate) / self.speed).round().max(1.0) as u32
    }

    /// Feed audio for `duration`. Pause/seek/terminal states stop feeding;
    /// media time freezes with them. Commands take effect between calls.
    pub fn run_for(&mut self, duration: Duration) -> Result<RunReport, AudioError> {
        let mut events = Vec::new();
        if self.transport.state() != PlaybackState::Playing || self.feeder.output.is_lost() {
            self.mark_lost(&mut events);
            return Ok(self.report(0, 0, 0, false, events));
        }

        let mut buffer = vec![0.0f32; CHUNK_FRAMES * self.src_channels];
        let channels = self.src_channels;
        let speed = self.speed;
        let source = &mut self.source;
        let feed = self.feeder.run_eof(duration, || {
            if source.is_eof() {
                return None;
            }
            let frames = source.produce(&mut buffer);
            Some(buffer[..frames * channels].to_vec())
        })?;

        // Prefill is queued, not played, so it never enters the clock on a
        // normal run. At EOF all queued frames will be played and no more
        // arrive, so they count. A device reports frames it actually popped;
        // headless has no consumer and uses frames fed after prefill.
        let frames = if feed.eof {
            feed.prefill_frames + feed.played_frames
        } else if self.headless {
            feed.played_frames
        } else {
            feed.written_frames
        };
        self.played_media_frames += frames as f64 * speed;
        let _ = self.clock.set_played_samples(
            Instant::now(),
            self.played_media_frames.round() as u64,
            self.clock_rate(),
        );
        if feed.eof {
            for event in self.transport.handle(EngineCommand::MarkEnded) {
                self.translate(event, &mut events);
            }
            self.feeder.output.pause();
        }
        self.mark_lost(&mut events);
        Ok(self.report(
            feed.resyncs,
            feed.prefill_frames,
            feed.written_frames,
            feed.eof,
            events,
        ))
    }

    fn mark_lost(&mut self, events: &mut Vec<PlaybackEvent>) {
        if self.feeder.output.is_lost() {
            for event in self
                .transport
                .handle(EngineCommand::MarkFailed { code: -1 })
            {
                self.translate(event, events);
            }
        }
    }

    fn report(
        &self,
        resyncs: u64,
        prefill_frames: u64,
        written_frames: u64,
        eof: bool,
        events: Vec<PlaybackEvent>,
    ) -> RunReport {
        let counters = if self.headless {
            None
        } else {
            Some(AudioCounters {
                underruns: self.feeder.output.underruns(),
                overruns: self.feeder.output.overruns(),
                resyncs,
            })
        };
        RunReport {
            media_time: self.media_time(),
            played_frames: self.played_media_frames.round() as u64,
            prefill_frames,
            written_frames,
            resyncs,
            eof,
            counters,
            events,
        }
    }

    pub fn media_time(&self) -> f64 {
        self.clock.at(Instant::now())
    }

    pub fn state(&self) -> PlaybackState {
        self.transport.state()
    }

    pub fn seek_generation(&self) -> u64 {
        self.transport.seek_generation()
    }

    pub fn is_headless(&self) -> bool {
        self.headless
    }

    pub fn device_name(&self) -> String {
        self.feeder.output.device_name()
    }

    pub fn sample_rate(&self) -> u32 {
        self.feeder.output.sample_rate()
    }

    pub fn channels(&self) -> u16 {
        self.feeder.output.channels()
    }

    pub fn volume(&self) -> f32 {
        self.feeder.output.volume()
    }

    pub fn is_mute(&self) -> bool {
        self.feeder.output.is_mute()
    }

    pub fn source_speed(&self) -> f64 {
        self.source.speed()
    }

    pub fn clock(&self) -> &PlaybackClock {
        &self.clock
    }

    pub fn presentation(&self) -> &PresentationScheduler {
        &self.presentation
    }

    pub fn ring(&self) -> Arc<RingBuffer> {
        self.feeder.output.ring()
    }

    pub fn ring_capacity(&self) -> usize {
        self.ring().capacity()
    }

    pub fn ring_available(&self) -> usize {
        self.ring().available()
    }

    pub fn is_playing(&self) -> bool {
        self.feeder.output.is_playing()
    }

    /// Wall deadline for a media PTS, or `None` for an invalid/out-of-range PTS.
    pub fn frame_deadline(&self, pts: f64) -> Option<Instant> {
        self.clock.deadline(pts)
    }

    /// Present decision for a frame carrying `pts` at `now`.
    pub fn present_decision(&self, now: Instant, pts: f64) -> PresentAction {
        match self.frame_deadline(pts) {
            Some(deadline) => self.presentation.present_decision(now, deadline),
            None => PresentAction::Drop,
        }
    }
}
