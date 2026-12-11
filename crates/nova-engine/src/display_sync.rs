//! Rational display-sync pacing (MPV `video-sync=display-resample` equivalent).
//!
//! Computes exact rational VBlank intervals without floating-point drift,
//! analyzes video-to-display cadence ratios (e.g. 23.976 fps onto 60/120/144 Hz),
//! derives a bounded audio micro-resample speed factor, and tracks VSync jitter
//! and mistimed-frame statistics in O(1) memory.

use std::fmt;
use std::time::{Duration, Instant};

const NANOS_PER_SEC: u128 = 1_000_000_000;

/// Exact rational refresh or frame rate expressed as `num / den` Hz.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RefreshRate {
    pub num: u32,
    pub den: u32,
}

impl RefreshRate {
    pub const NTSC_23_976: Self = Self {
        num: 24_000,
        den: 1_001,
    };
    pub const CINEMA_24: Self = Self { num: 24, den: 1 };
    pub const PAL_25: Self = Self { num: 25, den: 1 };
    pub const NTSC_29_97: Self = Self {
        num: 30_000,
        den: 1_001,
    };
    pub const HZ_30: Self = Self { num: 30, den: 1 };
    pub const PAL_50: Self = Self { num: 50, den: 1 };
    pub const NTSC_59_94: Self = Self {
        num: 60_000,
        den: 1_001,
    };
    pub const HZ_60: Self = Self { num: 60, den: 1 };
    pub const HZ_72: Self = Self { num: 72, den: 1 };
    pub const HZ_120: Self = Self { num: 120, den: 1 };
    pub const HZ_144: Self = Self { num: 144, den: 1 };
    pub const HZ_240: Self = Self { num: 240, den: 1 };

    /// Construct a reduced positive rational rate, returning `None` if either
    /// component is zero.
    pub const fn new(num: u32, den: u32) -> Option<Self> {
        if num == 0 || den == 0 {
            return None;
        }
        let g = gcd_u32(num, den);
        Some(Self {
            num: num / g,
            den: den / g,
        })
    }

    /// Construct an integer refresh rate in Hz.
    pub const fn from_hz(hz: u32) -> Option<Self> {
        Self::new(hz, 1)
    }

    /// Approximate a floating-point rate onto common broadcast rationals first,
    /// falling back to a fixed 1000-denominator rational.
    pub fn from_f64(hz: f64) -> Option<Self> {
        if !hz.is_finite() || hz <= 0.0 || hz > 10_000.0 {
            return None;
        }
        const KNOWN: &[RefreshRate] = &[
            RefreshRate::NTSC_23_976,
            RefreshRate::CINEMA_24,
            RefreshRate::PAL_25,
            RefreshRate::NTSC_29_97,
            RefreshRate::HZ_30,
            RefreshRate::PAL_50,
            RefreshRate::NTSC_59_94,
            RefreshRate::HZ_60,
            RefreshRate::HZ_72,
            RefreshRate::HZ_120,
            RefreshRate::HZ_144,
            RefreshRate::HZ_240,
        ];
        for &candidate in KNOWN {
            if (candidate.as_f64() - hz).abs() < 0.002 {
                return Some(candidate);
            }
        }
        let scaled = (hz * 1000.0).round();
        if scaled < 1.0 || scaled > f64::from(u32::MAX) {
            return None;
        }
        Self::new(scaled as u32, 1000)
    }

    pub const fn is_valid(self) -> bool {
        self.num > 0 && self.den > 0
    }

    /// Floating-point Hz value (`num / den`).
    pub fn as_f64(self) -> f64 {
        if !self.is_valid() {
            return 0.0;
        }
        f64::from(self.num) / f64::from(self.den)
    }

    /// Exact rational VBlank interval in nanoseconds as `(numerator, denominator)`,
    /// reduced by GCD: `(den * 1_000_000_000) / num`.
    pub const fn interval_nanos_rational(self) -> Option<(u128, u128)> {
        if !self.is_valid() {
            return None;
        }
        let n = (self.den as u128) * NANOS_PER_SEC;
        let d = self.num as u128;
        let g = gcd_u128(n, d);
        Some((n / g, d / g))
    }

    /// Single-interval `Duration` rounded to the nearest nanosecond.
    pub const fn interval_duration(self) -> Option<Duration> {
        let Some((n, d)) = self.interval_nanos_rational() else {
            return None;
        };
        let rounded = (n + d / 2) / d;
        let secs = rounded / NANOS_PER_SEC;
        if secs > u64::MAX as u128 {
            return None;
        }
        let nanos = (rounded % NANOS_PER_SEC) as u32;
        Some(Duration::new(secs as u64, nanos))
    }

    /// Exact drift-free nanosecond offset of the `index`-th VBlank from origin,
    /// rounded to the nearest nanosecond using integer arithmetic.
    pub const fn vblank_offset_nanos(self, index: u64) -> Option<u128> {
        let Some((n, d)) = self.interval_nanos_rational() else {
            return None;
        };
        let Some(scaled) = (index as u128).checked_mul(n) else {
            return None;
        };
        let Some(biased) = scaled.checked_add(d / 2) else {
            return None;
        };
        Some(biased / d)
    }
}

impl fmt::Display for RefreshRate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.den == 1 {
            write!(f, "{} Hz", self.num)
        } else {
            write!(f, "{:.3} Hz ({}/{})", self.as_f64(), self.num, self.den)
        }
    }
}

/// Strategy used to align video frames with display VBlanks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplaySyncMode {
    /// Audio clock is master; no VSync-driven audio resampling.
    Audio,
    /// Lock video cadence to display VBlank and micro-resample audio within bounds.
    #[default]
    DisplayResample,
    /// Snap video frames to nearest VBlank without resampling audio.
    DisplayDropFrame,
}

/// Recognized cadence pattern between display refresh and video frame rate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CadencePattern {
    /// Each video frame is displayed for an exact integer `n` VBlanks (e.g. 24->120 = 5).
    IntegerMultiple(u32),
    /// Classic 3:2 telecine pulldown (2.5 VBlanks per frame, e.g. 23.976/24 -> 60 Hz).
    Pulldown32,
    /// Non-integer / non-3:2 fractional cadence.
    Fractional { num: u64, den: u64 },
}

/// Exact rational cadence relationship `display_rate / video_rate`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CadenceRatio {
    pub num: u64,
    pub den: u64,
    pub pattern: CadencePattern,
    /// Exact video/audio speed factor required to lock cleanly to `pattern`.
    pub target_speed_factor: f64,
}

impl CadenceRatio {
    /// Compute the exact rational ratio `display / video` and target cadence lock.
    pub fn compute(display: RefreshRate, video: RefreshRate) -> Option<Self> {
        if !display.is_valid() || !video.is_valid() {
            return None;
        }
        let raw_num = u64::from(display.num) * u64::from(video.den);
        let raw_den = u64::from(display.den) * u64::from(video.num);
        let g = gcd_u64(raw_num, raw_den);
        let num = raw_num / g;
        let den = raw_den / g;
        let ratio = num as f64 / den as f64;

        // Check nearest integer multiple first, then 3:2 pulldown (2.5x).
        let nearest_int = ratio.round().max(1.0);
        let int_speed = ratio / nearest_int;
        let int_deviation = (int_speed - 1.0).abs();

        let pulldown_speed = ratio / 2.5;
        let pulldown_deviation = (pulldown_speed - 1.0).abs();

        let (pattern, target_speed_factor) = if int_deviation <= pulldown_deviation
            && int_deviation <= 0.12
            && nearest_int <= f64::from(u32::MAX)
        {
            (
                CadencePattern::IntegerMultiple(nearest_int as u32),
                int_speed,
            )
        } else if pulldown_deviation <= 0.08 {
            (CadencePattern::Pulldown32, pulldown_speed)
        } else {
            (CadencePattern::Fractional { num, den }, 1.0)
        };

        Some(Self {
            num,
            den,
            pattern,
            target_speed_factor,
        })
    }

    pub fn as_f64(self) -> f64 {
        self.num as f64 / self.den as f64
    }
}

/// Configuration for [`DisplaySyncPacer`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplaySyncConfig {
    pub mode: DisplaySyncMode,
    /// Maximum relative speed change allowed for micro-resampling (default `0.05` = ±5%).
    pub max_speed_change: f64,
    /// Fraction of a VBlank period beyond which a presented frame is counted as mistimed.
    pub mistimed_threshold_fraction: f64,
}

impl Default for DisplaySyncConfig {
    fn default() -> Self {
        Self {
            mode: DisplaySyncMode::DisplayResample,
            max_speed_change: 0.05,
            mistimed_threshold_fraction: 0.5,
        }
    }
}

impl DisplaySyncConfig {
    fn sanitized(mut self) -> Self {
        if !self.max_speed_change.is_finite() || self.max_speed_change <= 0.0 {
            self.max_speed_change = 0.05;
        } else {
            self.max_speed_change = self.max_speed_change.clamp(0.000_1, 0.25);
        }
        if !self.mistimed_threshold_fraction.is_finite() || self.mistimed_threshold_fraction <= 0.0
        {
            self.mistimed_threshold_fraction = 0.5;
        } else {
            self.mistimed_threshold_fraction = self.mistimed_threshold_fraction.clamp(0.05, 1.0);
        }
        self
    }
}

/// Classification of a presented frame relative to its target VBlank.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FrameTimingOutcome {
    OnTime { error_us: f64 },
    Mistimed { error_us: f64 },
}

/// Snapshot of VSync jitter and cadence pacing telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct DisplaySyncStats {
    pub vblanks_observed: u64,
    pub frames_presented: u64,
    pub mistimed_frames: u64,
    pub dropped_frames: u64,
    pub repeated_frames: u64,
    pub jitter_mean_us: f64,
    pub jitter_rms_us: f64,
    pub jitter_max_us: f64,
    pub last_vsync_error_us: f64,
    pub active_speed_factor: f64,
    pub resample_active: bool,
}

/// Rational VBlank pacer with bounded audio micro-resampling and jitter telemetry.
#[derive(Debug, Clone)]
pub struct DisplaySyncPacer {
    origin: Instant,
    display_rate: RefreshRate,
    video_rate: RefreshRate,
    config: DisplaySyncConfig,
    cadence: CadenceRatio,
    active_speed_factor: f64,
    resample_active: bool,
    vblanks_observed: u64,
    frames_presented: u64,
    mistimed_frames: u64,
    dropped_frames: u64,
    repeated_frames: u64,
    jitter_sum_us: f64,
    jitter_sq_sum_us: f64,
    jitter_max_us: f64,
    last_vsync_error_us: f64,
}

impl DisplaySyncPacer {
    /// Create a pacer anchored at `Instant::now()`.
    pub fn new(
        display_rate: RefreshRate,
        video_rate: RefreshRate,
        config: DisplaySyncConfig,
    ) -> Option<Self> {
        Self::with_origin(Instant::now(), display_rate, video_rate, config)
    }

    /// Create a pacer with an explicit deterministic phase origin.
    pub fn with_origin(
        origin: Instant,
        display_rate: RefreshRate,
        video_rate: RefreshRate,
        config: DisplaySyncConfig,
    ) -> Option<Self> {
        let cadence = CadenceRatio::compute(display_rate, video_rate)?;
        let config = config.sanitized();
        let (active_speed_factor, resample_active) =
            compute_bounded_speed(cadence, config.mode, config.max_speed_change);
        Some(Self {
            origin,
            display_rate,
            video_rate,
            config,
            cadence,
            active_speed_factor,
            resample_active,
            vblanks_observed: 0,
            frames_presented: 0,
            mistimed_frames: 0,
            dropped_frames: 0,
            repeated_frames: 0,
            jitter_sum_us: 0.0,
            jitter_sq_sum_us: 0.0,
            jitter_max_us: 0.0,
            last_vsync_error_us: 0.0,
        })
    }

    pub fn origin(&self) -> Instant {
        self.origin
    }

    pub fn display_rate(&self) -> RefreshRate {
        self.display_rate
    }

    pub fn video_rate(&self) -> RefreshRate {
        self.video_rate
    }

    pub fn config(&self) -> DisplaySyncConfig {
        self.config
    }

    pub fn cadence(&self) -> CadenceRatio {
        self.cadence
    }

    /// Exact rational VBlank interval in nanoseconds `(num, den)`.
    pub fn vblank_interval_exact_ns(&self) -> (u128, u128) {
        self.display_rate
            .interval_nanos_rational()
            .expect("validated display rate")
    }

    /// Rounded single VBlank `Duration`.
    pub fn vblank_interval(&self) -> Duration {
        self.display_rate
            .interval_duration()
            .expect("validated display rate")
    }

    /// Update the display refresh rate (e.g. monitor switch / VRR change).
    pub fn set_display_rate(&mut self, display_rate: RefreshRate) -> bool {
        let Some(cadence) = CadenceRatio::compute(display_rate, self.video_rate) else {
            return false;
        };
        self.display_rate = display_rate;
        self.cadence = cadence;
        let (speed, active) =
            compute_bounded_speed(cadence, self.config.mode, self.config.max_speed_change);
        self.active_speed_factor = speed;
        self.resample_active = active;
        true
    }

    /// Update the source video frame rate.
    pub fn set_video_rate(&mut self, video_rate: RefreshRate) -> bool {
        let Some(cadence) = CadenceRatio::compute(self.display_rate, video_rate) else {
            return false;
        };
        self.video_rate = video_rate;
        self.cadence = cadence;
        let (speed, active) =
            compute_bounded_speed(cadence, self.config.mode, self.config.max_speed_change);
        self.active_speed_factor = speed;
        self.resample_active = active;
        true
    }

    /// Re-anchor the VBlank phase origin (e.g. after DWM/Wayland presentation feedback).
    pub fn reanchor_origin(&mut self, origin: Instant) {
        self.origin = origin;
    }

    /// Exact drift-free timestamp of the `index`-th VBlank after `origin`.
    pub fn vblank_instant(&self, index: u64) -> Option<Instant> {
        let nanos = self.display_rate.vblank_offset_nanos(index)?;
        let dur = duration_from_u128_nanos(nanos)?;
        self.origin.checked_add(dur)
    }

    /// Return the index and timestamp of the nearest VBlank to `instant`.
    pub fn nearest_vblank(&self, instant: Instant) -> Option<(u64, Instant)> {
        if instant <= self.origin {
            return Some((0, self.origin));
        }
        let elapsed_ns = instant.duration_since(self.origin).as_nanos();
        let (period_n, period_d) = self.vblank_interval_exact_ns();
        // index = round(elapsed_ns / (period_n / period_d)) = round((elapsed_ns * period_d) / period_n)
        let scaled = elapsed_ns.checked_mul(period_d)?;
        let index_u128 = (scaled + period_n / 2) / period_n;
        let index = u64::try_from(index_u128).ok()?;
        let ts = self.vblank_instant(index)?;
        Some((index, ts))
    }

    /// Return the first VBlank strictly after `instant` (or `origin` if `instant < origin`).
    pub fn next_vblank_after(&self, instant: Instant) -> Option<(u64, Instant)> {
        if instant < self.origin {
            return Some((0, self.origin));
        }
        let elapsed_ns = instant.duration_since(self.origin).as_nanos();
        let (period_n, period_d) = self.vblank_interval_exact_ns();
        let scaled = elapsed_ns.checked_mul(period_d)?;
        let mut index = u64::try_from(scaled / period_n).ok()?;
        let mut ts = self.vblank_instant(index)?;
        while ts <= instant {
            index = index.checked_add(1)?;
            ts = self.vblank_instant(index)?;
        }
        Some((index, ts))
    }

    /// Bounded audio micro-resample speed multiplier (`1.0` when disabled or out of tolerance).
    pub fn audio_speed_factor(&self) -> f64 {
        self.active_speed_factor
    }

    /// Whether micro-resampling is actively engaged for the current cadence.
    pub fn is_resample_active(&self) -> bool {
        self.resample_active
    }

    /// Record an observed VBlank timestamp and return its signed phase error in
    /// microseconds relative to the nearest rational VBlank boundary.
    pub fn record_vblank(&mut self, observed: Instant) -> f64 {
        let error_us = match self.nearest_vblank(observed) {
            Some((_, expected)) => signed_diff_us(observed, expected),
            None => 0.0,
        };
        let abs_us = error_us.abs();
        self.vblanks_observed = self.vblanks_observed.saturating_add(1);
        self.jitter_sum_us += abs_us;
        self.jitter_sq_sum_us += error_us * error_us;
        if abs_us > self.jitter_max_us {
            self.jitter_max_us = abs_us;
        }
        self.last_vsync_error_us = error_us;
        error_us
    }

    /// Record an actual frame presentation against its scheduled VBlank timestamp.
    pub fn record_frame_present(
        &mut self,
        expected_vblank: Instant,
        actual_present: Instant,
    ) -> FrameTimingOutcome {
        let error_us = signed_diff_us(actual_present, expected_vblank);
        let threshold_us = self.vblank_interval().as_secs_f64()
            * 1_000_000.0
            * self.config.mistimed_threshold_fraction;
        self.frames_presented = self.frames_presented.saturating_add(1);
        if error_us.abs() > threshold_us {
            self.mistimed_frames = self.mistimed_frames.saturating_add(1);
            FrameTimingOutcome::Mistimed { error_us }
        } else {
            FrameTimingOutcome::OnTime { error_us }
        }
    }

    pub fn record_dropped_frame(&mut self) {
        self.dropped_frames = self.dropped_frames.saturating_add(1);
    }

    pub fn record_repeated_frame(&mut self) {
        self.repeated_frames = self.repeated_frames.saturating_add(1);
    }

    /// Snapshot current pacing and VSync jitter statistics.
    pub fn stats(&self) -> DisplaySyncStats {
        let (jitter_mean_us, jitter_rms_us) = if self.vblanks_observed > 0 {
            let n = self.vblanks_observed as f64;
            (self.jitter_sum_us / n, (self.jitter_sq_sum_us / n).sqrt())
        } else {
            (0.0, 0.0)
        };
        DisplaySyncStats {
            vblanks_observed: self.vblanks_observed,
            frames_presented: self.frames_presented,
            mistimed_frames: self.mistimed_frames,
            dropped_frames: self.dropped_frames,
            repeated_frames: self.repeated_frames,
            jitter_mean_us,
            jitter_rms_us,
            jitter_max_us: self.jitter_max_us,
            last_vsync_error_us: self.last_vsync_error_us,
            active_speed_factor: self.active_speed_factor,
            resample_active: self.resample_active,
        }
    }

    pub fn reset_stats(&mut self) {
        self.vblanks_observed = 0;
        self.frames_presented = 0;
        self.mistimed_frames = 0;
        self.dropped_frames = 0;
        self.repeated_frames = 0;
        self.jitter_sum_us = 0.0;
        self.jitter_sq_sum_us = 0.0;
        self.jitter_max_us = 0.0;
        self.last_vsync_error_us = 0.0;
    }
}

fn compute_bounded_speed(
    cadence: CadenceRatio,
    mode: DisplaySyncMode,
    max_speed_change: f64,
) -> (f64, bool) {
    if mode != DisplaySyncMode::DisplayResample {
        return (1.0, false);
    }
    match cadence.pattern {
        CadencePattern::Fractional { .. } => (1.0, false),
        CadencePattern::IntegerMultiple(_) | CadencePattern::Pulldown32 => {
            let delta = (cadence.target_speed_factor - 1.0).abs();
            if delta <= max_speed_change {
                let clamped = cadence
                    .target_speed_factor
                    .clamp(1.0 - max_speed_change, 1.0 + max_speed_change);
                (clamped, true)
            } else {
                (1.0, false)
            }
        }
    }
}

fn signed_diff_us(actual: Instant, expected: Instant) -> f64 {
    if actual >= expected {
        actual.duration_since(expected).as_secs_f64() * 1_000_000.0
    } else {
        -(expected.duration_since(actual).as_secs_f64() * 1_000_000.0)
    }
}

fn duration_from_u128_nanos(nanos: u128) -> Option<Duration> {
    let secs = nanos / NANOS_PER_SEC;
    if secs > u64::MAX as u128 {
        return None;
    }
    Some(Duration::new(secs as u64, (nanos % NANOS_PER_SEC) as u32))
}

const fn gcd_u32(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

const fn gcd_u64(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

const fn gcd_u128(mut a: u128, mut b: u128) -> u128 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refresh_rate_validation_and_reduction() {
        assert_eq!(RefreshRate::new(0, 1), None);
        assert_eq!(RefreshRate::new(60, 0), None);
        assert_eq!(
            RefreshRate::new(48_000, 2_002),
            Some(RefreshRate::NTSC_23_976)
        );
        assert_eq!(
            RefreshRate::from_f64(23.976),
            Some(RefreshRate::NTSC_23_976)
        );
        assert_eq!(RefreshRate::from_f64(59.94), Some(RefreshRate::NTSC_59_94));
        assert_eq!(RefreshRate::from_f64(144.0), Some(RefreshRate::HZ_144));
        assert_eq!(RefreshRate::from_f64(f64::NAN), None);
        assert_eq!(RefreshRate::from_f64(-60.0), None);
    }

    #[test]
    fn exact_vblank_intervals_have_zero_long_term_drift() {
        let rate = RefreshRate::NTSC_59_94; // 60000/1001 Hz
                                            // 60000 VBlanks must equal exactly 1001 seconds = 1_001_000_000_000 ns.
        assert_eq!(rate.vblank_offset_nanos(60_000), Some(1_001_000_000_000));
        let hz60 = RefreshRate::HZ_60;
        assert_eq!(hz60.interval_nanos_rational(), Some((50_000_000, 3)));
        assert_eq!(hz60.vblank_offset_nanos(60 * 3600), Some(3_600_000_000_000));
    }

    #[test]
    fn cadence_23_976_to_60_120_144_hz() {
        let origin = Instant::now();
        let cfg = DisplaySyncConfig::default();

        // 23.976 -> 60 Hz: 3:2 pulldown with 1.001x micro-resample (+0.1%)
        let p60 = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::HZ_60,
            RefreshRate::NTSC_23_976,
            cfg,
        )
        .unwrap();
        assert_eq!(p60.cadence().pattern, CadencePattern::Pulldown32);
        assert!(p60.is_resample_active());
        assert!((p60.audio_speed_factor() - 1.001).abs() < 1e-9);

        // 23.976 -> 120 Hz: exact 5:5 integer multiple with 1.001x micro-resample
        let p120 = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::HZ_120,
            RefreshRate::NTSC_23_976,
            cfg,
        )
        .unwrap();
        assert_eq!(p120.cadence().pattern, CadencePattern::IntegerMultiple(5));
        assert!(p120.is_resample_active());
        assert!((p120.audio_speed_factor() - 1.001).abs() < 1e-9);

        // 23.976 -> 144 Hz: exact 6:6 integer multiple with 1.001x micro-resample
        let p144 = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::HZ_144,
            RefreshRate::NTSC_23_976,
            cfg,
        )
        .unwrap();
        assert_eq!(p144.cadence().pattern, CadencePattern::IntegerMultiple(6));
        assert!(p144.is_resample_active());
        assert!((p144.audio_speed_factor() - 1.001).abs() < 1e-9);
    }

    #[test]
    fn micro_resample_respects_max_speed_change_and_mode() {
        let origin = Instant::now();
        // 25 fps -> 24 Hz requires -4% speed change (0.96x).
        let tight_cfg = DisplaySyncConfig {
            mode: DisplaySyncMode::DisplayResample,
            max_speed_change: 0.02,
            mistimed_threshold_fraction: 0.5,
        };
        let tight = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::CINEMA_24,
            RefreshRate::PAL_25,
            tight_cfg,
        )
        .unwrap();
        assert!(!tight.is_resample_active());
        assert!((tight.audio_speed_factor() - 1.0).abs() < 1e-12);

        let loose_cfg = DisplaySyncConfig {
            mode: DisplaySyncMode::DisplayResample,
            max_speed_change: 0.05,
            mistimed_threshold_fraction: 0.5,
        };
        let loose = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::CINEMA_24,
            RefreshRate::PAL_25,
            loose_cfg,
        )
        .unwrap();
        assert!(loose.is_resample_active());
        assert!((loose.audio_speed_factor() - 0.96).abs() < 1e-9);

        // Audio mode never resamples even for 23.976 -> 120 Hz.
        let audio_cfg = DisplaySyncConfig {
            mode: DisplaySyncMode::Audio,
            ..Default::default()
        };
        let audio = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::HZ_120,
            RefreshRate::NTSC_23_976,
            audio_cfg,
        )
        .unwrap();
        assert!(!audio.is_resample_active());
        assert!((audio.audio_speed_factor() - 1.0).abs() < 1e-12);
    }

    #[test]
    fn vsync_jitter_and_mistimed_frame_statistics() {
        let origin = Instant::now();
        let mut pacer = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::HZ_60,
            RefreshRate::CINEMA_24,
            DisplaySyncConfig::default(),
        )
        .unwrap();

        let v1 = pacer.vblank_instant(1).unwrap();
        let v2 = pacer.vblank_instant(2).unwrap();
        let v3 = pacer.vblank_instant(3).unwrap();

        let e1 = pacer.record_vblank(v1 + Duration::from_micros(200));
        let e2 = pacer.record_vblank(v2 - Duration::from_micros(400));
        let e3 = pacer.record_vblank(v3);
        assert!((e1 - 200.0).abs() < 1.0);
        assert!((e2 + 400.0).abs() < 1.0);
        assert!(e3.abs() < 1.0);

        // 60 Hz interval is ~16667 us; half is ~8333 us.
        assert!(matches!(
            pacer.record_frame_present(v1, v1 + Duration::from_millis(2)),
            FrameTimingOutcome::OnTime { .. }
        ));
        assert!(matches!(
            pacer.record_frame_present(v2, v2 + Duration::from_millis(10)),
            FrameTimingOutcome::Mistimed { .. }
        ));
        pacer.record_dropped_frame();
        pacer.record_repeated_frame();

        let stats = pacer.stats();
        assert_eq!(stats.vblanks_observed, 3);
        assert_eq!(stats.frames_presented, 2);
        assert_eq!(stats.mistimed_frames, 1);
        assert_eq!(stats.dropped_frames, 1);
        assert_eq!(stats.repeated_frames, 1);
        assert!((stats.jitter_mean_us - 200.0).abs() < 1.0);
        assert!((stats.jitter_max_us - 400.0).abs() < 1.0);
        assert!(stats.jitter_rms_us > 250.0 && stats.jitter_rms_us < 270.0);

        pacer.reset_stats();
        assert_eq!(pacer.stats().vblanks_observed, 0);
        assert_eq!(pacer.stats().mistimed_frames, 0);
    }

    #[test]
    fn next_vblank_advances_strictly_past_boundary() {
        let origin = Instant::now();
        let pacer = DisplaySyncPacer::with_origin(
            origin,
            RefreshRate::HZ_120,
            RefreshRate::CINEMA_24,
            DisplaySyncConfig::default(),
        )
        .unwrap();
        let v10 = pacer.vblank_instant(10).unwrap();
        let (next_idx, next_ts) = pacer.next_vblank_after(v10).unwrap();
        assert_eq!(next_idx, 11);
        assert!(next_ts > v10);
    }
}
