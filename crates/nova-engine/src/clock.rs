//! Media clock for PTS-based A/V pacing.
//!
//! Adapted from the app's `src/clock.rs` data shapes; this crate owns the
//! reusable, dependency-free version. A frame's PTS is a media timestamp; the
//! clock maps it to a wall-clock deadline.

use std::time::{Duration, Instant};

pub const FRAME_LATE_LIMIT: Duration = Duration::from_millis(250);
pub const PACE_CHECK: Duration = Duration::from_millis(50);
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

    pub fn rebase(&mut self, now: Instant, media_at_now: f64, speed: f64, audio_master: bool) {
        let paused = self.paused;
        *self = Self::new(now, media_at_now, speed, audio_master);
        self.paused = paused;
    }

    pub fn set_speed(&mut self, now: Instant, speed: f64) {
        let media = self.at(now);
        let paused = self.paused;
        self.rebase(now, media, speed, self.audio_master);
        self.paused = paused;
    }

    pub fn set_paused(&mut self, now: Instant, media_at_now: f64, paused: bool) {
        let audio_master = self.audio_master;
        self.rebase(now, media_at_now, self.speed, audio_master);
        self.paused = paused;
    }

    pub fn at(&self, now: Instant) -> f64 {
        if self.paused {
            return self.origin_media;
        }
        let elapsed = now
            .saturating_duration_since(self.origin_wall)
            .as_secs_f64();
        self.origin_media + elapsed * self.speed
    }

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

pub fn samples_to_media(played_samples: u64, rate: u32, speed: f64) -> f64 {
    let speed = if speed.is_finite() && speed > 0.0 {
        speed.clamp(0.05, 16.0)
    } else {
        1.0
    };
    played_samples as f64 / (f64::from(rate) * speed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameAction {
    Show,
    Wait(Duration),
    Drop,
}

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
    fn wall_clock_maps_pts() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 2.0, 1.0, false);
        assert!((clock.at(zero) - 2.0).abs() < 1e-9);
        assert_eq!(clock.deadline(2.0), Some(zero));
    }

    #[test]
    fn audio_master_samples() {
        assert!((samples_to_media(48_000, 48_000, 1.0) - 1.0).abs() < 1e-9);
        assert!((samples_to_media(96_000, 48_000, 2.0) - 1.0).abs() < 1e-9);
    }

    #[test]
    fn nan_pts_drops() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 0.0, 1.0, false);
        assert_eq!(
            frame_action(&clock, zero, f64::NAN, Duration::ZERO, FRAME_LATE_LIMIT),
            FrameAction::Drop
        );
    }

    #[test]
    fn paused_clock_does_not_advance() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 1.0, 1.0, false);
        clock.set_paused(zero, 1.0, true);
        assert!((clock.at(zero + Duration::from_secs(5)) - 1.0).abs() < 1e-9);
        assert!(clock.paused());
    }

    #[test]
    fn set_speed_preserves_media_time() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 2.0, 1.0, false);
        clock.set_speed(zero, 2.0);
        assert!((clock.at(zero) - 2.0).abs() < 1e-9);
        assert!(
            (clock
                .deadline(2.5)
                .unwrap()
                .duration_since(zero)
                .as_secs_f64()
                - 0.25)
                .abs()
                < 1e-9
        );
    }

    #[test]
    fn rebase_audio_master_flag() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 0.0, 1.0, true);
        assert!(clock.audio_master());
        clock.rebase(zero, 0.5, 1.0, false);
        assert!(!clock.audio_master());
    }
}
