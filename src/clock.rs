//! Media clock for PTS-based A/V pacing.
//!
//! A frame's PTS is a media timestamp; the clock maps it to a wall-clock
//! deadline. Audio playback is the master when samples are actually being
//! consumed: played samples divided by rate and speed give media time, so a
//! video frame is shown when the audio clock reaches its PTS. Without audio,
//! the same mapping advances by wall time (the PTS clock).

use std::time::{Duration, Instant};

/// Frames later than this are dropped instead of being shown in a burst.
pub const FRAME_LATE_LIMIT: Duration = Duration::from_millis(250);
/// Upper bound on a single poll, so pause/seek/speed changes stay responsive.
pub const PACE_CHECK: Duration = Duration::from_millis(50);
/// Small startup lead so the first frame is not presented before the decoder
/// and (when present) the audio device have queued initial data.
pub const STARTUP_PREROLL: Duration = Duration::from_millis(40);

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PlaybackClock {
    origin_wall: Instant,
    origin_media: f64,
    speed: f64,
    audio_master: bool,
    paused: bool,
}

impl PlaybackClock {
    /// Build a clock whose `media_at_now` is true at `now`.
    pub fn new(now: Instant, media_at_now: f64, speed: f64, audio_master: bool) -> Self {
        let speed = if speed.is_finite() && speed > 0.0 {
            speed.clamp(0.05, 16.0)
        } else {
            1.0
        };
        let origin_media = if media_at_now.is_finite() {
            media_at_now.max(0.0)
        } else {
            0.0
        };
        Self {
            origin_wall: now,
            origin_media,
            speed,
            audio_master,
            paused: false,
        }
    }

    /// Re-anchor without changing the media time currently being presented.
    pub fn rebase(&mut self, now: Instant, media_at_now: f64, speed: f64, audio_master: bool) {
        let paused = self.paused;
        *self = Self::new(now, media_at_now, speed, audio_master);
        self.paused = paused;
    }

    /// Change speed in place: media time at `now` is preserved, future media
    /// time advances at the new rate.
    pub fn set_speed(&mut self, now: Instant, speed: f64) {
        let media = self.at(now);
        let paused = self.paused;
        self.rebase(now, media, speed, self.audio_master);
        self.paused = paused;
    }

    /// Freeze at the given media time (pause) or restart from it (resume).
    pub fn set_paused(&mut self, now: Instant, media_at_now: f64, paused: bool) {
        let audio_master = self.audio_master;
        self.rebase(now, media_at_now, self.speed, audio_master);
        self.paused = paused;
    }

    /// Estimated media time at `now`.
    pub fn at(&self, now: Instant) -> f64 {
        if self.paused {
            return self.origin_media;
        }
        let elapsed = now
            .saturating_duration_since(self.origin_wall)
            .as_secs_f64();
        self.origin_media + elapsed * self.speed
    }

    /// Wall instant at which a frame carrying `pts` should be presented.
    pub fn deadline(&self, pts: f64) -> Option<Instant> {
        if self.paused {
            return if pts <= self.origin_media + 0.000_5 {
                Some(self.origin_wall)
            } else {
                self.origin_wall.checked_add(Duration::from_secs(3600))
            };
        }
        let delta = (pts - self.origin_media) / self.speed;
        if !delta.is_finite() {
            return None;
        }
        if delta >= 0.0 {
            self.origin_wall.checked_add(Duration::from_secs_f64(delta))
        } else {
            self.origin_wall
                .checked_sub(Duration::from_secs_f64(-delta))
        }
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn audio_master(&self) -> bool {
        self.audio_master
    }

    pub fn paused(&self) -> bool {
        self.paused
    }
}

/// Convert *played* audio samples (not appended ones) to media seconds.
/// `atempo` produces `speed` seconds of output per second of media, so the
/// sample count must be divided by both the output rate and the speed.
pub fn samples_to_media(played_samples: u64, rate: u32, speed: f64) -> f64 {
    let speed = if speed.is_finite() && speed > 0.0 {
        speed.clamp(0.05, 16.0)
    } else {
        1.0
    };
    played_samples as f64 / (f64::from(rate) * speed)
}

/// What the video reader should do with a frame carrying `pts`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameAction {
    /// Present now (or at most `PACE_CHECK` from now).
    Show,
    /// Sleep this long, then re-check the clock before presenting.
    Wait(Duration),
    /// Too late to be useful; skip it so playback does not drift into a burst.
    Drop,
}

/// Decide when a PTS-bearing frame becomes visible. Re-checking instead of
/// sleeping until the exact deadline keeps pause/seek/speed changes responsive.
/// `lead` is how early the frame must be queued for the upload and compositor
/// pass; releasing it any earlier shows it on the wrong refresh.
pub fn frame_action(
    clock: &PlaybackClock,
    now: Instant,
    pts: f64,
    lead: Duration,
    late_limit: Duration,
) -> FrameAction {
    let Some(deadline) = clock.deadline(pts) else {
        return FrameAction::Drop;
    };
    let ahead = deadline.saturating_duration_since(now);
    if ahead > lead {
        FrameAction::Wait((ahead - lead).min(PACE_CHECK))
    } else if now.saturating_duration_since(deadline) > late_limit {
        FrameAction::Drop
    } else {
        FrameAction::Show
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wall_clock_maps_pts_to_wall_deadlines() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 2.0, 1.0, false);
        assert!((clock.at(zero) - 2.0).abs() < 1e-9);
        assert_eq!(clock.deadline(2.0), Some(zero));
        assert_eq!(clock.deadline(2.5), Some(zero + Duration::from_millis(500)));
        assert_eq!(clock.deadline(1.5), Some(zero - Duration::from_millis(500)));

        let mut clock = clock;
        clock.set_speed(zero, 2.0);
        assert!((clock.at(zero) - 2.0).abs() < 1e-9);
        assert_eq!(clock.deadline(2.5), Some(zero + Duration::from_millis(250)));
    }

    #[test]
    fn audio_master_uses_played_samples_and_speed() {
        // 48000 output samples at 2x are one second of media.
        assert!((samples_to_media(48_000, 48_000, 1.0) - 1.0).abs() < 1e-9);
        assert!((samples_to_media(96_000, 48_000, 2.0) - 1.0).abs() < 1e-9);
        // Appended-but-unplayed samples must not advance the clock.
        assert!((samples_to_media(0, 48_000, 1.0)).abs() < 1e-9);

        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 0.0, 1.0, true);
        let media = samples_to_media(24_000, 48_000, 1.0);
        clock.rebase(zero + Duration::from_millis(500), media, 1.0, true);
        assert!((clock.at(zero + Duration::from_millis(500)) - 0.5).abs() < 1e-9);
    }

    #[test]
    fn vfr_deadlines_follow_pts_not_frame_index() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 0.0, 1.0, false);
        let pts = [0.0_f64, 0.1, 0.3, 0.35, 0.8];
        let mut previous = zero;
        for (index, at) in pts.iter().enumerate() {
            let deadline = clock.deadline(*at).expect("finite PTS deadline");
            if index > 0 {
                let gap = deadline.duration_since(previous);
                assert!(gap < Duration::from_millis(1_000), "gap {gap:?}");
            }
            previous = deadline;
        }
        assert_eq!(clock.deadline(0.3), Some(zero + Duration::from_millis(300)));
        assert_eq!(
            clock.deadline(0.35),
            Some(zero + Duration::from_millis(350))
        );
    }

    #[test]
    fn seek_pause_and_resume_keep_media_time_bounded() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 0.25, 1.0, false);
        clock.rebase(zero + Duration::from_millis(100), 2.0, 1.0, false);
        assert!((clock.at(zero + Duration::from_millis(100)) - 2.0).abs() < 1e-9);

        let paused_at = clock.at(zero + Duration::from_millis(150));
        clock.set_paused(zero + Duration::from_millis(150), paused_at, true);
        // While paused, wall time does not advance media.
        clock.set_paused(zero + Duration::from_millis(350), paused_at, true);
        assert!((clock.at(zero + Duration::from_millis(350)) - paused_at).abs() < 1e-9);
        clock.set_paused(zero + Duration::from_millis(400), paused_at, false);
        assert!((clock.at(zero + Duration::from_millis(450)) - (paused_at + 0.05)).abs() < 1e-9);
    }

    #[test]
    fn underrun_falls_back_to_wall_clock_and_resyncs() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 1.0, 1.0, true);
        // Audio stops advancing at media 1.0; a wall-clock rebase lets video
        // continue instead of freezing forever.
        let stalled = 1.0;
        clock.rebase(zero + Duration::from_millis(400), stalled, 1.0, false);
        assert!(!clock.audio_master());
        assert!((clock.at(zero + Duration::from_millis(900)) - 1.5).abs() < 1e-9);
        // Audio samples resume a little behind the wall clock; rebasing pulls
        // video back by a bounded amount.
        let resumed = samples_to_media(60_000, 48_000, 1.0);
        clock.rebase(zero + Duration::from_millis(900), resumed, 1.0, true);
        assert!(clock.audio_master());
        assert!((clock.at(zero + Duration::from_millis(900)) - 1.25).abs() < 1e-9);
    }

    #[test]
    fn drift_stays_bounded_over_thirty_seconds() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 0.0, 1.0, true);
        // Simulate 30s of played samples with up to 20ms of per-poll jitter.
        for tick in 0..3_000u64 {
            let jitter = ((tick * 7) % 21) as f64 / 1_000.0;
            let now = zero + Duration::from_millis(tick * 10);
            let media = samples_to_media(tick * 480 + (jitter * 48_000.0) as u64, 48_000, 1.0);
            if tick > 0 {
                clock.rebase(now, media, 1.0, true);
                let expected = tick as f64 / 100.0;
                assert!(
                    (clock.at(now) - expected).abs() <= 0.02,
                    "drift at {expected}s"
                );
            }
        }
        assert!((clock.at(zero + Duration::from_secs(30)) - 30.0).abs() < 0.02);
    }

    #[test]
    fn frames_are_not_released_before_their_presentation_window() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 0.0, 1.0, false);
        // 10 ms before the deadline the frame must still wait: releasing it on
        // a 50 ms poll boundary shows it one or more refreshes too early.
        assert_eq!(
            frame_action(
                &clock,
                zero + Duration::from_millis(90),
                0.1,
                Duration::ZERO,
                FRAME_LATE_LIMIT
            ),
            FrameAction::Wait(Duration::from_millis(10))
        );
        // An 8 ms lead queues the same frame for the refresh nearest its
        // deadline instead of waiting for the last moment.
        assert_eq!(
            frame_action(
                &clock,
                zero + Duration::from_millis(92),
                0.1,
                Duration::from_millis(8),
                FRAME_LATE_LIMIT
            ),
            FrameAction::Show
        );
    }

    #[test]
    fn late_frames_are_dropped_and_early_frames_wait() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 0.0, 1.0, false);
        assert_eq!(
            frame_action(&clock, zero, 1.0, Duration::ZERO, FRAME_LATE_LIMIT),
            FrameAction::Wait(PACE_CHECK)
        );
        assert_eq!(
            frame_action(
                &clock,
                zero + Duration::from_millis(20),
                0.0,
                Duration::ZERO,
                FRAME_LATE_LIMIT
            ),
            FrameAction::Show
        );
        assert_eq!(
            frame_action(
                &clock,
                zero + Duration::from_secs(1),
                0.0,
                Duration::ZERO,
                FRAME_LATE_LIMIT
            ),
            FrameAction::Drop
        );
        assert_eq!(
            frame_action(&clock, zero, f64::NAN, Duration::ZERO, FRAME_LATE_LIMIT),
            FrameAction::Drop
        );
    }
}
