//! High-level playback helpers for `nova-media-playback`:
//! - `ClockMode` and `MonotonicClock` (wall-clock fallback for video-only streams
//!   and audio-disabled playback),
//! - `AbLoop` (validated A-B loop range),
//! - `MediaOpenOptions` (open with audio/video toggles),
//! - `MediaPlaybackSession` (composable controller tying together video-only,
//!   audio-disabled, audio-only, A-B loop, forward frame-stepping, and runtime
//!   track switching without requiring an audio hardware device).

use std::time::Instant;

use nova_media::{MediaChapter, MediaError, SubtitleTrack, Track};
use nova_playback::{AudioSource, VideoFrame};

use crate::{AdapterError, MediaAudioSource, MediaSource, MediaVideoSource};

/// Minimum playback rate supported by `MonotonicClock`.
pub const MIN_PLAYBACK_SPEED: f64 = 0.25;
/// Maximum playback rate supported by `MonotonicClock`.
pub const MAX_PLAYBACK_SPEED: f64 = 4.0;

/// Active master clock source for a `MediaSource` or `MediaPlaybackSession`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClockMode {
    /// Decoded audio playback drives the timeline.
    AudioMaster,
    /// Monotonic wall clock drives the timeline (video-only streams or
    /// audio-disabled playback).
    MonotonicWall,
}

/// Options controlling how [`MediaSource::open_with_options`] opens a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MediaOpenOptions {
    pub audio_enabled: bool,
    pub video_enabled: bool,
}

impl Default for MediaOpenOptions {
    fn default() -> Self {
        Self {
            audio_enabled: true,
            video_enabled: true,
        }
    }
}

impl MediaOpenOptions {
    /// Open with audio decoding disabled (uses monotonic wall-clock pacing).
    pub fn audio_disabled() -> Self {
        Self {
            audio_enabled: false,
            video_enabled: true,
        }
    }

    /// Open with video decoding disabled (audio-only mode).
    pub fn audio_only() -> Self {
        Self {
            audio_enabled: true,
            video_enabled: false,
        }
    }
}

/// Validated A-B loop points in media seconds (`0.0 <= start < end`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AbLoop {
    pub start: f64,
    pub end: f64,
}

impl AbLoop {
    pub fn new(start: f64, end: f64) -> Result<Self, AdapterError> {
        if !start.is_finite() || !end.is_finite() {
            return Err(AdapterError::InvalidLoop(
                "A-B loop bounds must be finite".into(),
            ));
        }
        if start < 0.0 {
            return Err(AdapterError::InvalidLoop(format!(
                "A-B loop start {start} must be non-negative"
            )));
        }
        if end <= start {
            return Err(AdapterError::InvalidLoop(format!(
                "A-B loop end {end} must be greater than start {start}"
            )));
        }
        Ok(Self { start, end })
    }

    pub fn contains(&self, position: f64) -> bool {
        position >= self.start && position < self.end
    }

    pub fn should_wrap(&self, position: f64) -> bool {
        position.is_finite() && position >= self.end
    }
}

/// Pure-Rust monotonic wall-clock fallback for video-only streams and
/// audio-disabled playback.
#[derive(Debug, Clone)]
pub struct MonotonicClock {
    anchor: Instant,
    base_position: f64,
    speed: f64,
    paused: bool,
}

impl MonotonicClock {
    pub fn new(start_position: f64) -> Self {
        Self::at_instant(Instant::now(), start_position, false)
    }

    pub fn new_paused(start_position: f64) -> Self {
        Self::at_instant(Instant::now(), start_position, true)
    }

    pub fn at_instant(now: Instant, start_position: f64, paused: bool) -> Self {
        let base_position = if start_position.is_finite() {
            start_position.max(0.0)
        } else {
            0.0
        };
        Self {
            anchor: now,
            base_position,
            speed: 1.0,
            paused,
        }
    }

    pub fn position(&self) -> f64 {
        self.at(Instant::now())
    }

    pub fn at(&self, now: Instant) -> f64 {
        if self.paused {
            return self.base_position;
        }
        let elapsed = now.saturating_duration_since(self.anchor).as_secs_f64();
        self.base_position + elapsed * self.speed
    }

    pub fn play(&mut self, now: Instant) {
        if self.paused {
            self.anchor = now;
            self.paused = false;
        }
    }

    pub fn pause(&mut self, now: Instant) {
        if !self.paused {
            self.base_position = self.at(now);
            self.anchor = now;
            self.paused = true;
        }
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn set_speed(&mut self, now: Instant, speed: f64) {
        if !speed.is_finite() || speed <= 0.0 {
            return;
        }
        self.base_position = self.at(now);
        self.anchor = now;
        self.speed = speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
    }

    pub fn seek(&mut self, now: Instant, position: f64) {
        self.base_position = if position.is_finite() {
            position.max(0.0)
        } else {
            0.0
        };
        self.anchor = now;
    }
}

/// High-level playback session supporting video-only, audio-disabled,
/// audio-only, A-B loop, forward frame-step, and runtime track switching.
pub struct MediaPlaybackSession {
    source: MediaSource,
    video: MediaVideoSource,
    audio: MediaAudioSource,
    clock: MonotonicClock,
    peeked_video: Option<VideoFrame>,
    ab_loop_wraps: u64,
}

impl MediaPlaybackSession {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        Self::open_with_options(path, MediaOpenOptions::default())
    }

    pub fn open_with_options(path: &str, options: MediaOpenOptions) -> Result<Self, MediaError> {
        let source = MediaSource::open_with_options(path, options)?;
        let video = source.video();
        let audio = source.audio();
        Ok(Self {
            source,
            video,
            audio,
            clock: MonotonicClock::new(0.0),
            peeked_video: None,
            ab_loop_wraps: 0,
        })
    }

    pub fn source(&self) -> &MediaSource {
        &self.source
    }

    pub fn clock_mode(&self) -> ClockMode {
        self.source.clock_mode()
    }

    pub fn is_video_only(&self) -> bool {
        self.source.is_video_only()
    }

    pub fn is_audio_only(&self) -> bool {
        self.source.is_audio_only()
    }

    pub fn position(&self) -> f64 {
        self.clock.position()
    }

    pub fn position_at(&self, now: Instant) -> f64 {
        self.clock.at(now)
    }

    pub fn play(&mut self) {
        self.clock.play(Instant::now());
    }

    pub fn play_at(&mut self, now: Instant) {
        self.clock.play(now);
    }

    pub fn pause(&mut self) {
        self.clock.pause(Instant::now());
    }

    pub fn pause_at(&mut self, now: Instant) {
        self.clock.pause(now);
    }

    pub fn is_paused(&self) -> bool {
        self.clock.is_paused()
    }

    pub fn speed(&self) -> f64 {
        self.clock.speed()
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.set_speed_at(Instant::now(), speed);
    }

    pub fn set_speed_at(&mut self, now: Instant, speed: f64) {
        self.clock.set_speed(now, speed);
        self.audio.set_speed(speed);
    }

    pub fn seek(&mut self, position: f64) {
        self.seek_at(Instant::now(), position);
    }

    pub fn seek_at(&mut self, now: Instant, position: f64) {
        self.peeked_video = None;
        self.audio.seek(position);
        self.clock.seek(now, position);
    }

    pub fn set_ab_loop(&mut self, start: f64, end: f64) -> Result<AbLoop, AdapterError> {
        self.source.set_ab_loop(start, end)
    }

    pub fn clear_ab_loop(&mut self) {
        self.source.clear_ab_loop();
    }

    pub fn ab_loop(&self) -> Option<AbLoop> {
        self.source.ab_loop()
    }

    /// Number of times A-B loop wrapped playback back to `start`.
    pub fn ab_loop_wraps(&self) -> u64 {
        self.ab_loop_wraps
    }

    pub fn set_audio_enabled(&mut self, enabled: bool) -> Result<(), MediaError> {
        self.source.set_audio_enabled(enabled)
    }

    pub fn is_audio_enabled(&self) -> bool {
        self.source.is_audio_enabled()
    }

    pub fn tracks(&self) -> Vec<Track> {
        self.source.tracks()
    }

    pub fn video_tracks(&self) -> Vec<Track> {
        self.source.video_tracks()
    }

    pub fn audio_tracks(&self) -> Vec<Track> {
        self.source.audio_tracks()
    }

    pub fn decodable_audio_tracks(&self) -> Vec<Track> {
        self.source.decodable_audio_tracks()
    }

    pub fn subtitle_tracks(&self) -> Vec<Track> {
        self.source.subtitle_tracks()
    }

    pub fn chapters(&self) -> Vec<MediaChapter> {
        self.source.chapters()
    }

    pub fn select_audio_track(&mut self, id: u32) -> Result<(), MediaError> {
        self.source.select_audio_track(id)
    }

    pub fn select_video_track(&mut self, id: u32) -> Result<(), MediaError> {
        self.peeked_video = None;
        self.source.select_video_track(id)
    }

    pub fn select_subtitle_track(&mut self, id: Option<u32>) -> Result<(), MediaError> {
        self.source.select_subtitle_track(id)
    }

    pub fn extract_subtitles(&self) -> Result<Vec<SubtitleTrack>, MediaError> {
        self.source.extract_subtitles()
    }

    pub fn extract_subtitle_track(&self, id: u32) -> Result<SubtitleTrack, MediaError> {
        self.source.extract_subtitle_track(id)
    }

    /// Pause playback and advance by exactly one decoded video frame in display
    /// order, updating the session clock to the stepped frame's PTS.
    ///
    /// When an A-B loop is active and the next frame's PTS reaches or passes
    /// `end`, wraps cleanly back to `start` and returns the first frame there.
    pub fn step_frame_forward(&mut self) -> Result<Option<VideoFrame>, AdapterError> {
        self.step_frame_forward_at(Instant::now())
    }

    pub fn step_frame_forward_at(
        &mut self,
        now: Instant,
    ) -> Result<Option<VideoFrame>, AdapterError> {
        self.clock.pause(now);
        let next = if let Some(frame) = self.peeked_video.take() {
            Some(frame)
        } else {
            self.video.step_frame_forward()?
        };
        let Some(frame) = next else {
            return Ok(None);
        };
        if let Some(loop_start) = self.source.check_ab_loop(frame.pts) {
            self.ab_loop_wraps += 1;
            self.seek_at(now, loop_start);
            let wrapped = self.video.step_frame_forward()?;
            if let Some(ref f) = wrapped {
                self.clock.seek(now, f.pts);
            }
            return Ok(wrapped);
        }
        self.clock.seek(now, frame.pts);
        Ok(Some(frame))
    }

    /// Poll the next due video frame at `now` using the monotonic wall clock.
    /// Enforces A-B loop wrapping automatically when `position >= loop.end`.
    pub fn poll_video_frame(&mut self, now: Instant) -> Result<Option<VideoFrame>, AdapterError> {
        if self.clock.is_paused() || !self.source.has_video() {
            return Ok(None);
        }
        let mut target = self.clock.at(now);
        if let Some(loop_start) = self.source.check_ab_loop(target) {
            self.ab_loop_wraps += 1;
            self.seek_at(now, loop_start);
            target = loop_start;
        }
        let mut due: Option<VideoFrame> = None;
        loop {
            let candidate = if let Some(frame) = self.peeked_video.take() {
                frame
            } else {
                match self.video.step_frame_forward()? {
                    Some(frame) => frame,
                    None => break,
                }
            };
            if candidate.pts <= target + 1e-4 {
                due = Some(candidate);
            } else {
                self.peeked_video = Some(candidate);
                break;
            }
        }
        Ok(due)
    }

    /// Pull decoded audio frames (useful for audio-only playback or custom audio
    /// sinks), honoring A-B loop wrapping when active.
    pub fn pull_audio(&mut self, out: &mut [f32]) -> usize {
        if let Some(last_pts) = self.source.stats().last_audio_pts {
            if let Some(loop_start) = self.source.check_ab_loop(last_pts) {
                self.ab_loop_wraps += 1;
                self.seek(loop_start);
            }
        }
        let frames = self.audio.produce(out);
        if frames > 0 && !self.clock.is_paused() {
            if let Some(last_pts) = self.source.stats().last_audio_pts {
                self.clock.seek(Instant::now(), last_pts);
            }
        }
        frames
    }

    pub fn is_audio_eof(&self) -> bool {
        self.audio.is_eof()
    }
}
