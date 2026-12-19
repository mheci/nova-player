//! Playback timeline: transport + audio-master clock over the audio feeder.

use crate::source::AudioSource;
use crate::video::{VideoCounters, VideoFrame, VideoQueueLimits};
use nova_audio::{AudioDsp, AudioError, AudioOutput, BufferPolicy, Feeder, RingBuffer};
use nova_engine::{
    Command as EngineCommand, Event as EngineEvent, FrameMeta, FrameQueue, PlaybackClock,
    PlaybackState, PresentAction, PresentationScheduler, PushOutcome, Transport,
};
use std::collections::VecDeque;
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

const CHUNK_FRAMES: usize = 512;
const LEAD: Duration = Duration::from_millis(2);
const LATE_DROP: Duration = Duration::from_millis(10);
/// Device run_for tick: top up the ring at least this often so a long call
/// cannot sleep past a drained ring.
const DEVICE_TICK: Duration = Duration::from_millis(10);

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
    /// Live-update the native EQ/processing chain (no reseek required).
    SetAudioDsp(AudioDsp),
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
    /// Byte-accounted video admission; payloads live in `video_frames` in the
    /// same order as the queue's metadata.
    video_queue: FrameQueue,
    video_frames: VecDeque<VideoFrame>,
    video_counters: VideoCounters,
    /// Last device-written frame count used to advance the audio clock.
    last_written_frames: u64,
}

impl PlaybackCore {
    /// Open the platform device, or the headless path when `NOVA_MUTE=1`.
    /// `refresh_period` is required: the integrated path must supply the
    /// renderer's measured period rather than inherit a silent default.
    pub fn new(source: Box<dyn AudioSource>, refresh_period: Duration) -> Result<Self, AudioError> {
        Self::new_with_video_limits(source, refresh_period, VideoQueueLimits::default())
    }

    /// Device path with explicit video queue caps.
    pub fn new_with_video_limits(
        source: Box<dyn AudioSource>,
        refresh_period: Duration,
        video_limits: VideoQueueLimits,
    ) -> Result<Self, AudioError> {
        let output = AudioOutput::open()?;
        Self::with_output(source, output, refresh_period, video_limits)
    }

    /// Device path with explicit video queue caps, falling back to the
    /// wall-paced headless clock when no audio device can be opened. A missing
    /// or busy device must not block local video playback.
    pub fn new_with_video_limits_or_headless(
        source: Box<dyn AudioSource>,
        refresh_period: Duration,
        video_limits: VideoQueueLimits,
    ) -> Result<Self, AudioError> {
        match AudioOutput::open() {
            Ok(output) => Self::with_output(source, output, refresh_period, video_limits),
            Err(_) => Self::headless_with_video_limits(source, refresh_period, video_limits),
        }
    }

    /// Explicit headless construction; never touches an audio device.
    pub fn headless(
        source: Box<dyn AudioSource>,
        refresh_period: Duration,
    ) -> Result<Self, AudioError> {
        Self::headless_with_video_limits(source, refresh_period, VideoQueueLimits::default())
    }

    /// Headless construction with explicit video queue caps.
    pub fn headless_with_video_limits(
        source: Box<dyn AudioSource>,
        refresh_period: Duration,
        video_limits: VideoQueueLimits,
    ) -> Result<Self, AudioError> {
        Self::with_output(
            source,
            AudioOutput::open_headless_with_policy(BufferPolicy::default()),
            refresh_period,
            video_limits,
        )
    }

    fn with_output(
        source: Box<dyn AudioSource>,
        output: AudioOutput,
        refresh_period: Duration,
        video_limits: VideoQueueLimits,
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
            video_queue: FrameQueue::new(video_limits.max_frames, video_limits.max_bytes),
            video_frames: VecDeque::new(),
            video_counters: VideoCounters::default(),
            last_written_frames: 0,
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

    /// Widen the media-time lateness window. Coarse audio chunks advance the
    /// clock by a whole 512-frame block, so a narrow window retires video
    /// frames that are still within one content frame of their due time.
    pub fn set_late_drop(&mut self, late_drop: Duration) {
        let origin = self.presentation.origin();
        self.presentation = PresentationScheduler::with_origin(
            origin,
            self.presentation.refresh_period(),
            self.presentation.pre_present_lead(),
            late_drop,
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
                self.reset_clock_baseline();
                let _ = self.feeder.output.resume();
            }
            PlaybackCommand::Pause => {
                for event in self.transport.handle(EngineCommand::Pause) {
                    self.translate(event, &mut out);
                }
                // Include everything the device consumed since the last tick,
                // or the clock would rewind slightly on resume.
                let now = Instant::now();
                self.sync_device_clock(now);
                self.clock.set_paused(now, self.media_time(), true);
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
                // No pre-seek frame may be presented, and frames decoded for
                // the old position are stale even if a worker pushes them late.
                self.advance_video_generation();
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
                    self.advance_video_generation();
                }
                for event in events {
                    self.translate(event, &mut out);
                }
            }
            PlaybackCommand::SetSpeed(speed) => {
                // A time-stretching source may support a narrower range than
                // the transport. Clamp here so the clock and the rendered
                // tempo always advance at the same rate.
                let range = self.source.speed_range();
                let speed = if speed.is_finite() && speed > 0.0 {
                    speed.clamp(*range.start(), *range.end())
                } else {
                    self.transport.speed()
                };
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
            PlaybackCommand::SetAudioDsp(dsp) => self.feeder.set_dsp(dsp),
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
        // The callback must be stopped before the ring is reset. `pause()` is
        // asynchronous in cpal, so give an already-dispatched callback time to
        // finish; otherwise it pops the cleared ring and counts underruns.
        self.feeder.output.pause();
        self.settle_paused_device();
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
        self.reset_clock_baseline();
        // set_played_samples ignores reports while paused. Reset the counter
        // directly so a seek from Paused does not swallow the first report
        // after resume.
        self.clock.reset_audio_epoch();
        if self.transport.state() == PlaybackState::Playing {
            let _ = self.feeder.output.resume();
        }
    }

    /// Wait for one quiet callback window after a device pause. Headless has
    /// no callback, so this is a no-op there.
    fn settle_paused_device(&self) {
        if self.headless {
            return;
        }
        let ring = self.ring();
        let mut last = ring.callbacks();
        let deadline = Instant::now() + Duration::from_millis(30);
        loop {
            thread::sleep(Duration::from_millis(5));
            let now = ring.callbacks();
            if now == last || Instant::now() >= deadline {
                return;
            }
            last = now;
        }
    }

    fn advance_video_generation(&mut self) {
        self.video_queue.advance_generation();
        self.video_frames.clear();
    }

    /// Rebuild the accounting from the payloads that survived a selection.
    /// Frames move between containers; presenting never clones a frame.
    fn replace_video_frames(&mut self, frames: VecDeque<VideoFrame>) {
        let generation = self.video_queue.generation();
        self.video_queue.clear();
        let mut kept = VecDeque::with_capacity(frames.len());
        for frame in frames {
            let meta = FrameMeta {
                pts: frame.pts,
                byte_len: frame.byte_len(),
                generation,
            };
            if self.video_queue.push(meta) == PushOutcome::Accepted {
                kept.push_back(frame);
            }
        }
        self.video_frames = kept;
    }

    /// Admit one owned decoded frame to the bounded video queue. `generation`
    /// is the token the producer read when it started decoding: a frame from
    /// before a seek must not be presented in the new media epoch. A `Seek`
    /// advances the token once when requested and again on live completion, so
    /// workers must capture it from `video_generation()` at decode start.
    pub fn push_video_frame(&mut self, frame: VideoFrame, generation: u64) -> PushOutcome {
        self.video_counters.pushed = self.video_counters.pushed.saturating_add(1);
        if frame.validate().is_err() {
            self.video_counters.rejected = self.video_counters.rejected.saturating_add(1);
            return PushOutcome::RejectedInvalid;
        }
        let meta = FrameMeta {
            pts: frame.pts,
            byte_len: frame.byte_len(),
            generation,
        };
        let outcome = self.video_queue.push(meta);
        if outcome == PushOutcome::Accepted {
            self.video_frames.push_back(frame);
            self.video_counters.accepted = self.video_counters.accepted.saturating_add(1);
        } else {
            self.video_counters.rejected = self.video_counters.rejected.saturating_add(1);
        }
        outcome
    }

    /// Media-time lateness: wall time drifting ahead of a stalled audio clock
    /// must not retire a frame whose media time has not passed.
    fn is_video_late(&self, frame_pts: f64, media_time: f64) -> bool {
        if !frame_pts.is_finite() || frame_pts > media_time {
            return false;
        }
        let tolerance = self.presentation.late_drop().as_secs_f64() * self.clock.speed();
        media_time - frame_pts > tolerance
    }

    /// Select the newest frame due at the audio-master media time. Lateness is
    /// measured in media time, so wall/audio drift keeps future frames alive.
    /// Equal-PTS frames are superseded with the selection; future frames stay
    /// queued. Paused, seeking and terminal states select nothing.
    pub fn next_video_frame(&mut self, now: Instant) -> Option<VideoFrame> {
        if self.transport.state() != PlaybackState::Playing || self.clock.paused() {
            return None;
        }
        if self.video_frames.is_empty() {
            return None;
        }
        let media_time = self.clock.at(now);
        if !media_time.is_finite() {
            return None;
        }

        let late: Vec<bool> = self
            .video_frames
            .iter()
            .map(|frame| self.is_video_late(frame.pts, media_time))
            .collect();
        if late.iter().any(|is_late| *is_late) {
            let mut dropped = 0usize;
            let kept = std::mem::take(&mut self.video_frames)
                .into_iter()
                .zip(late)
                .filter_map(|(frame, is_late)| {
                    if is_late {
                        dropped += 1;
                        None
                    } else {
                        Some(frame)
                    }
                })
                .collect();
            self.replace_video_frames(kept);
            self.video_counters.late = self.video_counters.late.saturating_add(dropped as u64);
        }

        let mut best: Option<(usize, f64)> = None;
        for (index, frame) in self.video_frames.iter().enumerate() {
            if frame.pts <= media_time && best.is_none_or(|(_, pts)| pts < frame.pts) {
                best = Some((index, frame.pts));
            }
        }
        let (selected_index, selected_pts) = best?;

        let mut selected = None;
        let mut superseded = 0usize;
        let mut kept = VecDeque::with_capacity(self.video_frames.len().saturating_sub(1));
        for (index, frame) in std::mem::take(&mut self.video_frames)
            .into_iter()
            .enumerate()
        {
            if index == selected_index {
                selected = Some(frame);
            } else if frame.pts <= selected_pts {
                // Newer frames wait for their own media time; this selection
                // and every duplicate/older frame is consumed exactly once.
                superseded += 1;
            } else {
                kept.push_back(frame);
            }
        }
        self.replace_video_frames(kept);
        self.video_counters.selected = self.video_counters.selected.saturating_add(1);
        self.video_counters.superseded = self
            .video_counters
            .superseded
            .saturating_add(superseded as u64);
        selected
    }

    /// Advance the audio-master clock from played samples. This is the hook a
    /// media adapter uses when it knows the played sample count directly.
    pub fn report_played_samples(&mut self, now: Instant, samples: u64, rate: u32) -> bool {
        self.clock.set_played_samples(now, samples, rate)
    }

    /// Current video generation. `Seek` advances it immediately and a live
    /// `CompleteSeek` advances it once more; both clear queued frames. The
    /// double bump is intentional: it invalidates frames decoded during the
    /// seek, so workers should capture this token at decode start.
    pub fn video_generation(&self) -> u64 {
        self.video_queue.generation()
    }

    pub fn video_queue_len(&self) -> usize {
        self.video_frames.len()
    }

    pub fn video_queue_bytes(&self) -> usize {
        self.video_queue.bytes()
    }

    pub fn video_queue_limits(&self) -> VideoQueueLimits {
        VideoQueueLimits {
            max_frames: self.video_queue.max_frames(),
            max_bytes: self.video_queue.max_bytes(),
        }
    }

    pub fn video_counters(&self) -> VideoCounters {
        self.video_counters
    }

    /// Restart the device accounting after a transport change so frames that
    /// played before a pause or seek are not charged again.
    fn reset_clock_baseline(&mut self) {
        self.last_written_frames = self.ring().written_samples() / self.channels().max(1) as u64;
    }

    /// Move the audio clock to the frames the device actually consumed. The
    /// ring is written at the device rate, so the counter must always be
    /// divided by the output rate, never the source rate: a 44.1 kHz source
    /// on a 48 kHz device would otherwise run 8.8% fast.
    fn sync_device_clock(&mut self, now: Instant) -> u64 {
        if self.headless {
            return 0;
        }
        let written = self.ring().written_samples() / self.channels().max(1) as u64;
        let delta = written.saturating_sub(self.last_written_frames);
        self.last_written_frames = written;
        if delta == 0 {
            return 0;
        }
        self.played_media_frames += delta as f64 * self.speed;
        let _ = self.clock.set_played_samples(
            now,
            self.played_media_frames.round() as u64,
            self.clock_rate(),
        );
        delta
    }

    /// The clock divides played samples by both rate and speed; because the
    /// source counter already advances at `speed`, hand it the atempo-adjusted
    /// rate so media time advances at the transport speed.
    fn clock_rate(&self) -> u32 {
        (f64::from(self.sample_rate()) / self.speed)
            .round()
            .max(1.0) as u32
    }

    /// Advance one refresh. Pause/seek/terminal states stop feeding; media
    /// time freezes with them. Commands take effect between calls.
    ///
    /// Headless has no device consumer, so the audio clock is anchored to wall
    /// time; counting whole feeder chunks would advance media up to 10.7 ms
    /// per 4.17 ms refresh and end playback early. Device runs top the ring up
    /// and let the device callback drive the clock from written frames; the
    /// ring absorbs decode bursts instead of pacing production to wall time.
    pub fn run_for(&mut self, duration: Duration) -> Result<RunReport, AudioError> {
        let mut events = Vec::new();
        if self.transport.state() != PlaybackState::Playing || self.feeder.output.is_lost() {
            self.mark_lost(&mut events);
            return Ok(self.report(0, 0, 0, false, events));
        }

        let started = Instant::now();

        let mut buffer = vec![0.0f32; CHUNK_FRAMES * self.src_channels];
        let channels = self.src_channels;
        let speed = self.speed;
        let headless = self.headless;
        // In headless mode, pulling a whole 512-frame chunk per short refresh
        // decodes video faster than wall time and fills the adapter's bounded
        // video queue. Cap each pull to the audio frames that actually belong
        // to the elapsed wall interval, except while prefill needs a full ring.
        let headless_ring = if headless {
            let output = &self.feeder.output;
            let prefill = output
                .buffer_policy()
                .prefill_samples(output.sample_rate(), output.channels() as usize);
            let budget = ((duration.as_secs_f64() * f64::from(self.src_rate))
                .ceil()
                .max(1.0)) as usize;
            Some((output.ring(), prefill, budget))
        } else {
            None
        };
        let mut written_delta = 0u64;
        let mut prefill_frames = 0u64;
        let mut feed;

        if headless {
            let source = &mut self.source;
            let mut produced = 0usize;
            let mut prefill_done = false;
            feed = self.feeder.run_eof_unpaced(duration, || {
                if source.is_eof() {
                    return None;
                }
                let (ring, prefill, budget) = headless_ring.as_ref().expect("headless ring");
                let limit = if ring.available() < *prefill {
                    CHUNK_FRAMES
                } else {
                    if !prefill_done {
                        // Prefill is queued, not part of this run's wall
                        // interval; start the per-run budget from zero.
                        prefill_done = true;
                        produced = 0;
                    }
                    budget.saturating_sub(produced).min(CHUNK_FRAMES)
                };
                let frames = source.produce(&mut buffer[..limit * channels]);
                produced += frames;
                Some(buffer[..frames * channels].to_vec())
            })?;
            // Media advances by the requested interval, not by however long
            // the OS actually slept; the Worker paces the refresh. At EOF a
            // short source may have produced less, so use its duration and
            // land the clock on the source end.
            let finished = Instant::now();
            let produced = Duration::from_secs_f64(
                (feed.prefill_frames + feed.played_frames) as f64 / f64::from(self.src_rate),
            );
            let advance = if feed.eof { produced } else { duration };
            let media = self.clock.at(finished) + advance.as_secs_f64() * speed;
            self.played_media_frames +=
                advance.as_secs_f64() * speed * f64::from(self.sample_rate());
            self.clock.rebase(finished, media, speed, true);
            self.clock.reset_audio_epoch();
            prefill_frames = feed.prefill_frames;
            // Sleep out the requested interval so direct callers (and the
            // headless Worker) cannot run the media clock ahead of wall time.
            // A source that ended early must not hold the caller for the rest
            // of the interval.
            if !feed.eof {
                let deadline = started + duration;
                let now = Instant::now();
                if now < deadline {
                    thread::sleep(deadline.saturating_duration_since(now));
                }
            }
        } else {
            let target = self.feeder.fill_target();
            let deadline = started + duration;
            let tick = DEVICE_TICK.min(duration);
            loop {
                {
                    let source = &mut self.source;
                    feed = self.feeder.fill_eof(target, || {
                        if source.is_eof() {
                            return None;
                        }
                        let frames = source.produce(&mut buffer);
                        Some(buffer[..frames * channels].to_vec())
                    })?;
                }
                prefill_frames += feed.prefill_frames;
                let now = Instant::now();
                written_delta += self.sync_device_clock(now);

                if feed.eof && self.ring_available() == 0 {
                    // Everything the source produced has been handed to the
                    // device: the queued tail is drained, not cut off.
                    for event in self.transport.handle(EngineCommand::MarkEnded) {
                        self.translate(event, &mut events);
                    }
                    self.feeder.output.pause();
                    break;
                }
                if now >= deadline {
                    break;
                }
                let remaining = deadline.saturating_duration_since(now);
                if !tick.is_zero() {
                    thread::sleep(remaining.min(tick));
                } else {
                    break;
                }
            }
        }

        if feed.eof && headless {
            // A headless source has no device consumer left to drain; the
            // produced duration above is the end of the timeline.
            for event in self.transport.handle(EngineCommand::MarkEnded) {
                self.translate(event, &mut events);
            }
            self.feeder.output.pause();
        }
        self.mark_lost(&mut events);
        Ok(self.report(
            feed.resyncs,
            prefill_frames,
            written_delta,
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

    /// Media-aware present decision for a frame returned by `next_video_frame`.
    /// `present_decision` maps PTS through the clock's wall origin and can say
    /// `Drop` when wall time runs ahead of a stalled audio clock. This method
    /// anchors the deadline at `now` using the frame's remaining media distance
    /// instead, so it only returns `Present` or `WaitUntil` on a refresh phase.
    /// Renderers must use this for selected frames.
    pub fn video_present_decision(&self, now: Instant, frame: &VideoFrame) -> PresentAction {
        if !frame.pts.is_finite() {
            return PresentAction::Drop;
        }
        let media_time = self.clock.at(now);
        if !media_time.is_finite() {
            return PresentAction::Present;
        }
        let delta_media = (frame.pts - media_time) / self.clock.speed();
        let ahead = Duration::try_from_secs_f64(delta_media.max(0.0)).unwrap_or(Duration::MAX);
        let deadline = now.checked_add(ahead).unwrap_or(now);
        let present = self.presentation.present_at(deadline);
        if now < present {
            PresentAction::WaitUntil(present)
        } else {
            PresentAction::Present
        }
    }
}
