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
/// Default maximum micro-resample drift percentage (MPV `video-sync-max-video-change`).
pub const DEFAULT_DISPLAY_SYNC_MAX_DRIFT_PCT: f64 = 5.0;

/// Configuration for MPV-style `display-resample` smooth cadence matching.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplaySyncConfig {
    /// Whether display-synced micro-resampling is active.
    pub enabled: bool,
    /// Display refresh rate numerator (e.g. `60`, `120`, `144`, or `60_000` for 59.94 Hz).
    pub display_hz_num: u32,
    /// Display refresh rate denominator (e.g. `1`, or `1001` for 59.94 Hz).
    pub display_hz_den: u32,
    /// Maximum allowed speed adjustment in percent (e.g. `5.0` = ±5%).
    pub max_drift_pct: f64,
}

impl Default for DisplaySyncConfig {
    fn default() -> Self {
        Self::disabled()
    }
}

impl DisplaySyncConfig {
    /// Disabled display-sync configuration (ratio always `1.0`).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            display_hz_num: 60,
            display_hz_den: 1,
            max_drift_pct: DEFAULT_DISPLAY_SYNC_MAX_DRIFT_PCT,
        }
    }

    /// Enabled display-sync configuration with rational refresh rate and drift cap.
    pub fn new(display_hz_num: u32, display_hz_den: u32, max_drift_pct: f64) -> Self {
        Self {
            enabled: true,
            display_hz_num,
            display_hz_den,
            max_drift_pct,
        }
    }

    /// Enabled display-sync configuration for an integer refresh rate in Hz.
    pub fn hz(hz: u32) -> Self {
        Self::new(hz, 1, DEFAULT_DISPLAY_SYNC_MAX_DRIFT_PCT)
    }

    /// Resolved display refresh rate in Hz, or `None` if numerator/denominator is zero.
    pub fn refresh_hz(&self) -> Option<f64> {
        if self.display_hz_num == 0 || self.display_hz_den == 0 {
            return None;
        }
        Some(f64::from(self.display_hz_num) / f64::from(self.display_hz_den))
    }

    /// Compute the micro-resample speed ratio for `video_fps`, or `1.0` when disabled.
    pub fn ratio_for_fps(&self, video_fps: f64) -> f64 {
        if !self.enabled {
            return 1.0;
        }
        display_sync_ratio(
            video_fps,
            self.display_hz_num,
            self.display_hz_den,
            self.max_drift_pct,
        )
    }
}

/// Compute the MPV-style `display-resample` micro-resample speed multiplier for
/// matching `video_fps` to a display refresh rate of `display_hz_num / display_hz_den`.
///
/// Prefers exact integer frame-repeat cadences (`display_hz / k`, e.g. 23.976 ->
/// 120 Hz at 5x or 144 Hz at 6x -> `1.001`) and falls back to 3:2 pulldown
/// half-integer cadences (`2 * display_hz / odd_m`, e.g. 23.976 -> 60 Hz at 5/2
/// -> `1.001`) when no integer cadence lies within `max_drift_pct`. Returns
/// `1.0` when inputs are invalid or no clean cadence fits within `max_drift_pct`.
pub fn display_sync_ratio(
    video_fps: f64,
    display_hz_num: u32,
    display_hz_den: u32,
    max_drift_pct: f64,
) -> f64 {
    if !video_fps.is_finite()
        || video_fps <= 0.0
        || display_hz_num == 0
        || display_hz_den == 0
        || !max_drift_pct.is_finite()
        || max_drift_pct <= 0.0
    {
        return 1.0;
    }

    let display_hz = f64::from(display_hz_num) / f64::from(display_hz_den);
    let max_drift = max_drift_pct / 100.0;

    // Tier 1: integer repeat/drop ratio (k >= 1).
    let mut best_int: Option<(f64, f64)> = None;
    if display_hz >= video_fps {
        let approx = (display_hz / video_fps).round().max(1.0);
        for delta in [-1.0, 0.0, 1.0] {
            let k = (approx + delta).max(1.0);
            let target_fps = display_hz / k;
            let ratio = target_fps / video_fps;
            let drift = (ratio - 1.0).abs();
            if drift <= max_drift && best_int.is_none_or(|(_, best_drift)| drift < best_drift) {
                best_int = Some((ratio, drift));
            }
        }
    } else {
        let approx = (video_fps / display_hz).round().max(1.0);
        for delta in [-1.0, 0.0, 1.0] {
            let k = (approx + delta).max(1.0);
            let target_fps = display_hz * k;
            let ratio = target_fps / video_fps;
            let drift = (ratio - 1.0).abs();
            if drift <= max_drift && best_int.is_none_or(|(_, best_drift)| drift < best_drift) {
                best_int = Some((ratio, drift));
            }
        }
    }
    if let Some((ratio, _)) = best_int {
        return ratio;
    }

    // Tier 2: half-integer 3:2 pulldown cadence (2 * display_hz / odd_m, m >= 3).
    if display_hz > video_fps {
        let approx_m = (2.0 * display_hz / video_fps).round().max(3.0) as u64;
        let mut best_half: Option<(f64, f64)> = None;
        for candidate in [
            approx_m.saturating_sub(2),
            approx_m.saturating_sub(1),
            approx_m,
            approx_m.saturating_add(1),
            approx_m.saturating_add(2),
        ] {
            if candidate < 3 || candidate % 2 == 0 {
                continue;
            }
            let target_fps = (2.0 * display_hz) / (candidate as f64);
            let ratio = target_fps / video_fps;
            let drift = (ratio - 1.0).abs();
            if drift <= max_drift && best_half.is_none_or(|(_, best_drift)| drift < best_drift) {
                best_half = Some((ratio, drift));
            }
        }
        if let Some((ratio, _)) = best_half {
            return ratio;
        }
    }

    1.0
}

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

    /// Pair these open options with a [`DisplaySyncConfig`] for
    /// [`MediaPlaybackSession::open_session`].
    pub fn with_display_sync(self, display_sync: DisplaySyncConfig) -> MediaSessionOptions {
        MediaSessionOptions {
            open: self,
            display_sync,
        }
    }
}

/// Combined open + display-sync options for [`MediaPlaybackSession::open_session`].
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MediaSessionOptions {
    pub open: MediaOpenOptions,
    pub display_sync: DisplaySyncConfig,
}

impl MediaSessionOptions {
    pub fn with_display_sync(display_sync: DisplaySyncConfig) -> Self {
        Self {
            open: MediaOpenOptions::default(),
            display_sync,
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
/// audio-only, A-B loop, forward frame-step, display-resample cadence pacing,
/// dual subtitles, and runtime track switching.
pub struct MediaPlaybackSession {
    source: MediaSource,
    video: MediaVideoSource,
    audio: MediaAudioSource,
    clock: MonotonicClock,
    user_speed: f64,
    display_sync: DisplaySyncConfig,
    video_fps_override: Option<f64>,
    peeked_video: Option<VideoFrame>,
    ab_loop_wraps: u64,
}

impl MediaPlaybackSession {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        Self::open_with_options(path, MediaOpenOptions::default())
    }

    pub fn open_with_options(path: &str, options: MediaOpenOptions) -> Result<Self, MediaError> {
        Self::open_with_display_sync(path, options, DisplaySyncConfig::disabled())
    }

    /// Open a local file with explicit [`MediaOpenOptions`] and [`DisplaySyncConfig`].
    pub fn open_with_display_sync(
        path: &str,
        options: MediaOpenOptions,
        display_sync: DisplaySyncConfig,
    ) -> Result<Self, MediaError> {
        let source = MediaSource::open_with_options(path, options)?;
        Ok(Self::from_source(source, display_sync))
    }

    /// Open a local file using combined [`MediaSessionOptions`].
    pub fn open_session(path: &str, options: MediaSessionOptions) -> Result<Self, MediaError> {
        Self::open_with_display_sync(path, options.open, options.display_sync)
    }

    /// Wrap an already-opened [`MediaSource`] with optional display-sync pacing.
    pub fn from_source(source: MediaSource, display_sync: DisplaySyncConfig) -> Self {
        let video = source.video();
        let audio = source.audio();
        let mut session = Self {
            source,
            video,
            audio,
            clock: MonotonicClock::new(0.0),
            user_speed: 1.0,
            display_sync,
            video_fps_override: None,
            peeked_video: None,
            ab_loop_wraps: 0,
        };
        session.apply_effective_speed(Instant::now());
        session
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

    /// User-configured playback speed (independent of display-sync micro-resampling).
    pub fn speed(&self) -> f64 {
        self.user_speed
    }

    /// Effective playback speed applied to the clock and audio pipeline
    /// (`user_speed * display_sync_ratio`).
    pub fn effective_speed(&self) -> f64 {
        self.clock.speed()
    }

    pub fn set_speed(&mut self, speed: f64) {
        self.set_speed_at(Instant::now(), speed);
    }

    pub fn set_speed_at(&mut self, now: Instant, speed: f64) {
        if !speed.is_finite() || speed <= 0.0 {
            return;
        }
        self.user_speed = speed.clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
        self.apply_effective_speed(now);
    }

    /// Current display-sync configuration.
    pub fn display_sync(&self) -> DisplaySyncConfig {
        self.display_sync
    }

    /// Update display-sync configuration and immediately reapply micro-resample pacing.
    pub fn set_display_sync(&mut self, config: DisplaySyncConfig) {
        self.set_display_sync_at(Instant::now(), config);
    }

    pub fn set_display_sync_at(&mut self, now: Instant, config: DisplaySyncConfig) {
        self.display_sync = config;
        self.apply_effective_speed(now);
    }

    /// Override or clear the detected video frame rate used for display-sync
    /// cadence calculations (useful when container SPS timing is absent).
    pub fn set_video_fps_hint(&mut self, fps: Option<f64>) {
        self.video_fps_override = fps.filter(|f| f.is_finite() && *f > 0.0);
        self.apply_effective_speed(Instant::now());
    }

    /// Effective video frame rate used for display-sync calculations.
    pub fn video_fps(&self) -> Option<f64> {
        self.video_fps_override.or_else(|| self.source.video_fps())
    }

    /// Active micro-resample ratio computed from [`Self::display_sync`] and
    /// [`Self::video_fps`]. Returns `1.0` when disabled or when FPS is unknown.
    pub fn display_sync_ratio(&self) -> f64 {
        if !self.display_sync.enabled {
            return 1.0;
        }
        let Some(fps) = self.video_fps() else {
            return 1.0;
        };
        self.display_sync.ratio_for_fps(fps * self.user_speed)
    }

    fn apply_effective_speed(&mut self, now: Instant) {
        let effective = (self.user_speed * self.display_sync_ratio())
            .clamp(MIN_PLAYBACK_SPEED, MAX_PLAYBACK_SPEED);
        self.clock.set_speed(now, effective);
        self.audio.set_speed(effective);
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

    pub fn selected_subtitle_track(&self) -> Option<u32> {
        self.source.selected_subtitle_track()
    }

    /// Select a secondary embedded subtitle track for dual-subtitle display
    /// (or `None` to disable the secondary track).
    pub fn select_secondary_subtitle_track(&mut self, id: Option<u32>) -> Result<(), MediaError> {
        self.source.select_secondary_subtitle_track(id)
    }

    pub fn selected_secondary_subtitle_track(&self) -> Option<u32> {
        self.source.selected_secondary_subtitle_track()
    }

    /// Extract the active primary and secondary subtitle tracks (when selected).
    pub fn extract_dual_subtitles(
        &self,
    ) -> Result<(Option<SubtitleTrack>, Option<SubtitleTrack>), MediaError> {
        self.source.extract_dual_subtitles()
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
