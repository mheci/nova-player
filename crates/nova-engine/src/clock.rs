//! Media clock for PTS-based A/V pacing.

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
    audio_media_base: f64,
    audio_sample_baseline: u64,
    audio_played_samples: u64,
    audio_sample_rate: u32,
    /// Bumped on every media-base change; a seek restarts the audio counter.
    audio_epoch: u64,
    /// Whether the current audio epoch has received a sample report yet.
    audio_epoch_has_report: bool,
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
            audio_media_base: origin_media,
            audio_sample_baseline: 0,
            audio_played_samples: 0,
            audio_sample_rate: 48_000,
            audio_epoch: 0,
            audio_epoch_has_report: false,
        }
    }

    /// Continuous rebase: move the origin but keep the played-sample progress
    /// by snapshotting the current count as the new baseline.
    fn rebase_continuous(
        &mut self,
        now: Instant,
        media_at_now: f64,
        speed: f64,
        audio_master: bool,
    ) {
        let paused = self.paused;
        let speed = if speed.is_finite() && speed > 0.0 {
            speed.clamp(0.05, 16.0)
        } else {
            self.speed
        };
        let origin_media = if media_at_now.is_finite() {
            media_at_now.max(0.0)
        } else {
            self.origin_media
        };
        self.origin_wall = now;
        self.origin_media = origin_media;
        self.speed = speed;
        self.audio_master = audio_master;
        self.paused = paused;
        self.audio_media_base = origin_media;
        self.audio_sample_baseline = self.audio_played_samples;
    }

    /// Media-base change (seek/load): start a new audio epoch. The first report
    /// in this epoch may restart the sample counter from zero; a continuing
    /// counter is still measured against the previous count.
    pub fn rebase(&mut self, now: Instant, media_at_now: f64, speed: f64, audio_master: bool) {
        self.rebase_continuous(now, media_at_now, speed, audio_master);
        self.audio_epoch = self.audio_epoch.saturating_add(1);
        self.audio_epoch_has_report = false;
    }

    pub fn set_speed(&mut self, now: Instant, speed: f64) {
        let media = self.at(now);
        let paused = self.paused;
        self.rebase_continuous(now, media, speed, self.audio_master);
        self.paused = paused;
    }

    pub fn set_paused(&mut self, now: Instant, media_at_now: f64, paused: bool) {
        let audio_master = self.audio_master;
        self.rebase_continuous(now, media_at_now, self.speed, audio_master);
        self.paused = paused;
    }

    /// Reset the played-sample counter for a new media epoch. Unlike
    /// `set_played_samples`, this works while paused: a seek from Paused must
    /// not leave the old count as the baseline and swallow the first report
    /// after resume.
    pub fn reset_audio_epoch(&mut self) {
        self.audio_played_samples = 0;
        self.audio_sample_baseline = 0;
        self.audio_epoch_has_report = true;
    }

    pub fn set_played_samples(&mut self, now: Instant, played_samples: u64, rate: u32) -> bool {
        if !self.audio_master || self.paused {
            return false;
        }
        if rate == 0 {
            return false;
        }
        // Only the first report of a new epoch may restart the counter. Later
        // decreases mid-epoch are real rewinds and are rejected.
        let counter_reset =
            !self.audio_epoch_has_report && played_samples < self.audio_sample_baseline;
        if played_samples < self.audio_sample_baseline && !counter_reset {
            return false;
        }
        let delta_samples = if counter_reset {
            0
        } else {
            played_samples - self.audio_sample_baseline
        };
        let delta_media = samples_to_media(delta_samples, rate, self.speed);
        let new_media = self.audio_media_base + delta_media;
        self.audio_played_samples = played_samples;
        self.audio_sample_rate = rate;
        self.audio_epoch_has_report = true;
        self.rebase_continuous(now, new_media, self.speed, true);
        true
    }

    pub fn at(&self, now: Instant) -> f64 {
        if self.paused {
            return self.origin_media;
        }
        if self.audio_master {
            let delta_samples = self
                .audio_played_samples
                .saturating_sub(self.audio_sample_baseline);
            let delta_media = samples_to_media(delta_samples, self.audio_sample_rate, self.speed);
            return self.audio_media_base + delta_media;
        }
        let elapsed = now
            .saturating_duration_since(self.origin_wall)
            .as_secs_f64();
        self.origin_media + elapsed * self.speed
    }

    pub fn deadline(&self, pts: f64) -> Option<Instant> {
        if !pts.is_finite() {
            return None;
        }
        if self.paused {
            if !pts.is_finite() {
                return None;
            }
            if pts >= self.origin_media - 0.000_5 && pts <= self.origin_media + 0.000_5 {
                return Some(self.origin_wall);
            }
            if pts > self.origin_media {
                return self.origin_wall.checked_add(Duration::from_secs(3600));
            }
            let delta = (pts - self.origin_media) / self.speed;
            if !delta.is_finite() {
                return None;
            }
            let dur = Duration::try_from_secs_f64(-delta).ok()?;
            return self.origin_wall.checked_sub(dur);
        }
        let delta = (pts - self.origin_media) / self.speed;
        if !delta.is_finite() {
            return None;
        }
        if delta >= 0.0 {
            let dur = Duration::try_from_secs_f64(delta).ok()?;
            self.origin_wall.checked_add(dur)
        } else {
            let dur = Duration::try_from_secs_f64(-delta).ok()?;
            self.origin_wall.checked_sub(dur)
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

    pub fn played_samples(&self) -> u64 {
        self.audio_played_samples
    }

    pub fn sample_rate(&self) -> u32 {
        self.audio_sample_rate
    }

    pub fn audio_epoch(&self) -> u64 {
        self.audio_epoch
    }
}

/// Converts played samples to media seconds. Rate 0 is invalid and is rejected
/// by returning NaN; callers must validate the rate before using the result.
pub fn samples_to_media(played_samples: u64, rate: u32, speed: f64) -> f64 {
    if rate == 0 {
        return f64::NAN;
    }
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

    #[test]
    fn audio_master_zero_samples_does_not_advance() {
        let zero = Instant::now();
        let clock = PlaybackClock::new(zero, 0.0, 1.0, true);
        assert!((clock.at(zero + Duration::from_secs(1)) - 0.0).abs() < 1e-9);
    }

    #[test]
    fn samples_to_media_rejects_rate_zero() {
        assert!(samples_to_media(0, 0, 1.0).is_nan());
        assert!(samples_to_media(48_000, 0, 2.0).is_nan());
    }

    #[test]
    fn rebase_accepts_audio_counter_reset_once() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 0.0, 1.0, true);
        assert!(clock.set_played_samples(zero, 48_000, 48_000));
        let epoch = clock.audio_epoch();
        clock.rebase(zero, 100.0, 1.0, true);
        assert!(clock.audio_epoch() > epoch);
        assert!((clock.at(zero) - 100.0).abs() < 1e-9);
        assert!(clock.set_played_samples(zero, 0, 48_000));
        assert!((clock.at(zero) - 100.0).abs() < 1e-9);
        assert!(clock.set_played_samples(zero, 48_000, 48_000));
        assert!((clock.at(zero) - 101.0).abs() < 1e-9);
        // A decrease after the reset report is a real rewind.
        assert!(!clock.set_played_samples(zero, 24_000, 48_000));
        assert!((clock.at(zero) - 101.0).abs() < 1e-9);
    }

    #[test]
    fn reset_audio_epoch_works_while_paused() {
        let t0 = Instant::now();
        let mut clock = PlaybackClock::new(t0, 0.0, 1.0, true);
        assert!(clock.set_played_samples(t0, 9_728, 48_000));
        clock.set_paused(t0, 0.2, true);
        clock.rebase(t0, 5.0, 1.0, true);
        assert!(clock.paused());

        clock.reset_audio_epoch();
        assert_eq!(clock.played_samples(), 0);
        assert!((clock.at(t0) - 5.0).abs() < 1e-9);

        // Resume and report a short run: it must be measured from zero rather
        // than swallowed as a counter reset against the pre-seek count.
        clock.set_paused(t0, 5.0, false);
        assert!(clock.set_played_samples(t0 + Duration::from_millis(200), 9_600, 48_000));
        assert!((clock.at(t0 + Duration::from_millis(200)) - 5.2).abs() < 1e-9);
    }

    #[test]
    fn monotonic_rebase_keeps_sample_progress() {
        let zero = Instant::now();
        let mut clock = PlaybackClock::new(zero, 0.0, 1.0, true);
        assert!(clock.set_played_samples(zero, 48_000, 48_000));
        clock.rebase(zero, 2.0, 1.0, true);
        assert!((clock.at(zero) - 2.0).abs() < 1e-9);
        // Continuing counter after the media-base change advances, no rewind.
        assert!(clock.set_played_samples(zero, 96_000, 48_000));
        assert!((clock.at(zero) - 3.0).abs() < 1e-9);
        assert!(!clock.set_played_samples(zero, 24_000, 48_000));
        assert!((clock.at(zero) - 3.0).abs() < 1e-9);
    }
}
