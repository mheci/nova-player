//! Pure scheduling and pacing math. No GPU, no window, no display required.

use std::time::{Duration, Instant};

/// The source cadence this probe presents.
pub const SOURCE_FPS: f64 = 24.0;

/// A point between two source frames: `index` is the frame that has started,
/// `next` is the one after it, and `blend` is the wall-clock fraction between
/// them in `[0, 1]`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SourceFrame {
    pub index: u64,
    pub next: u64,
    pub blend: f32,
}

/// Map wall-clock time onto a 24 fps source timeline.
///
/// Values within one microsecond of an exact frame boundary snap to that
/// boundary, so a probe that starts at t = 0 does not report a blend of
/// 0.9999999 on the frame where the next source frame begins. `Duration`
/// quantizes to nanoseconds, which is why the tolerance is wider than 1e-9.
pub fn source_frame(elapsed: Duration, fps: f64) -> SourceFrame {
    let fps = valid_rate(fps);
    let position = snap_boundary(elapsed.as_secs_f64() * fps);
    let base = position.floor();
    let index = base as u64;
    SourceFrame {
        index,
        next: index + 1,
        blend: ((position - base) as f32).clamp(0.0, 1.0),
    }
}

fn snap_boundary(position: f64) -> f64 {
    let nearest = position.round();
    if (position - nearest).abs() <= 1e-6 {
        nearest
    } else {
        position
    }
}

fn valid_rate(hz: f64) -> f64 {
    if hz.is_finite() && hz > 0.0 {
        hz
    } else {
        60.0
    }
}

/// When display frame `frame` should be presented, measured from `start`.
pub fn present_deadline(start: Instant, frame: u64, refresh_hz: f64) -> Instant {
    start + Duration::from_secs_f64(frame as f64 / valid_rate(refresh_hz))
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct DurationStats {
    pub p50: Duration,
    pub p99: Duration,
    pub max: Duration,
}

/// Nearest-rank percentiles. `p99` is the 99th percentile, not an average of
/// the last two samples.
pub fn duration_stats(values: &[Duration]) -> DurationStats {
    if values.is_empty() {
        return DurationStats::default();
    }
    let mut sorted = values.to_vec();
    sorted.sort_unstable();
    DurationStats {
        p50: percentile(&sorted, 0.50),
        p99: percentile(&sorted, 0.99),
        max: *sorted.last().expect("non-empty"),
    }
}

fn percentile(sorted: &[Duration], p: f64) -> Duration {
    debug_assert!(!sorted.is_empty());
    let rank = (p.clamp(0.0, 1.0) * sorted.len() as f64).ceil() as usize;
    sorted[rank.saturating_sub(1).min(sorted.len() - 1)]
}

/// Present-interval summary for one probe run.
#[derive(Clone, Copy, Debug)]
pub struct PacingSummary {
    /// Number of intervals, i.e. presented frames minus one.
    pub intervals: usize,
    pub elapsed: Duration,
    pub achieved_fps: f64,
    pub expected: Duration,
    pub p50: Duration,
    pub p99: Duration,
    pub max: Duration,
    /// Intervals longer than 1.5x the expected display interval.
    pub late_frames: usize,
    /// Refresh slots missed by late intervals: ceil(interval / expected) - 1.
    pub dropped_frames: usize,
}

pub fn summarize(intervals: &[Duration], refresh_hz: f64) -> PacingSummary {
    let refresh_hz = valid_rate(refresh_hz);
    let expected = Duration::from_secs_f64(1.0 / refresh_hz);
    if intervals.is_empty() {
        return PacingSummary {
            intervals: 0,
            elapsed: Duration::ZERO,
            achieved_fps: 0.0,
            expected,
            p50: Duration::ZERO,
            p99: Duration::ZERO,
            max: Duration::ZERO,
            late_frames: 0,
            dropped_frames: 0,
        };
    }

    let elapsed: Duration = intervals.iter().copied().sum();
    let elapsed_secs = elapsed.as_secs_f64();
    let late_threshold = expected.mul_f64(1.5);
    let mut late_frames = 0;
    let mut dropped_frames = 0;
    for &interval in intervals {
        if interval > late_threshold {
            late_frames += 1;
            let slots = (interval.as_secs_f64() / expected.as_secs_f64()).ceil() as u64;
            dropped_frames += slots.saturating_sub(1) as usize;
        }
    }

    let stats = duration_stats(intervals);
    PacingSummary {
        intervals: intervals.len(),
        elapsed,
        achieved_fps: if elapsed_secs > 0.0 {
            intervals.len() as f64 / elapsed_secs
        } else {
            0.0
        },
        expected,
        p50: stats.p50,
        p99: stats.p99,
        max: stats.max,
        late_frames,
        dropped_frames,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(value: f64) -> Duration {
        Duration::from_secs_f64(value / 1000.0)
    }

    #[test]
    fn source_starts_on_frame_zero() {
        let frame = source_frame(Duration::ZERO, SOURCE_FPS);
        assert_eq!(frame.index, 0);
        assert_eq!(frame.next, 1);
        assert_eq!(frame.blend, 0.0);
    }

    #[test]
    fn source_halfway_blends() {
        let frame = source_frame(Duration::from_secs_f64(1.0 / 48.0), SOURCE_FPS);
        assert_eq!(frame.index, 0);
        assert_eq!(frame.next, 1);
        assert!((frame.blend - 0.5).abs() < 1e-6, "blend {}", frame.blend);
    }

    #[test]
    fn source_advances_on_the_boundary() {
        let frame = source_frame(Duration::from_secs_f64(1.0 / 24.0), SOURCE_FPS);
        assert_eq!(frame.index, 1);
        assert_eq!(frame.next, 2);
        assert_eq!(frame.blend, 0.0);
    }

    #[test]
    fn source_wraps_at_one_second() {
        let frame = source_frame(Duration::from_secs(1), SOURCE_FPS);
        assert_eq!(frame.index, 24);
        assert_eq!(frame.blend, 0.0);
    }

    #[test]
    fn blend_stays_in_unit_range() {
        for step in 0..10_000 {
            let seconds = step as f64 / 997.0;
            let frame = source_frame(Duration::from_secs_f64(seconds), SOURCE_FPS);
            assert!(
                (0.0..=1.0).contains(&frame.blend),
                "blend {} at {}",
                frame.blend,
                seconds
            );
            assert_eq!(frame.next, frame.index + 1);
        }
    }

    #[test]
    fn nearest_rank_percentiles() {
        let values: Vec<Duration> = (1..=100).map(Duration::from_millis).collect();
        let stats = duration_stats(&values);
        assert_eq!(stats.p50, Duration::from_millis(50));
        assert_eq!(stats.p99, Duration::from_millis(99));
        assert_eq!(stats.max, Duration::from_millis(100));
    }

    #[test]
    fn single_sample_is_all_percentiles() {
        let stats = duration_stats(&[Duration::from_millis(7)]);
        assert_eq!(stats.p50, Duration::from_millis(7));
        assert_eq!(stats.p99, Duration::from_millis(7));
        assert_eq!(stats.max, Duration::from_millis(7));
    }

    #[test]
    fn empty_inputs_are_zero() {
        assert_eq!(duration_stats(&[]), DurationStats::default());
        let summary = summarize(&[], 240.0);
        assert_eq!(summary.intervals, 0);
        assert_eq!(summary.achieved_fps, 0.0);
        assert_eq!(summary.expected, ms(1000.0 / 240.0));
    }

    #[test]
    fn clean_run_hits_the_refresh_rate() {
        let expected = Duration::from_secs_f64(1.0 / 240.0);
        let intervals = vec![expected; 2400];
        let summary = summarize(&intervals, 240.0);
        assert_eq!(summary.intervals, 2400);
        assert_eq!(summary.late_frames, 0);
        assert_eq!(summary.dropped_frames, 0);
        assert!((summary.achieved_fps - 240.0).abs() < 1e-3);
        assert_eq!(summary.p50, Duration::from_secs_f64(1.0 / 240.0));
    }

    #[test]
    fn jitter_below_threshold_is_not_late() {
        let expected = Duration::from_secs_f64(1.0 / 240.0);
        let intervals = vec![expected.mul_f64(1.4); 100];
        let summary = summarize(&intervals, 240.0);
        assert_eq!(summary.late_frames, 0);
        assert_eq!(summary.dropped_frames, 0);
    }

    #[test]
    fn late_interval_counts_missed_refresh_slots() {
        let expected = Duration::from_secs_f64(1.0 / 240.0);
        let mut intervals = vec![expected; 99];
        intervals.push(expected.mul_f64(3.1));
        let summary = summarize(&intervals, 240.0);
        assert_eq!(summary.intervals, 100);
        assert_eq!(summary.late_frames, 1);
        assert_eq!(summary.dropped_frames, 3);
        assert!((summary.achieved_fps - 100.0 / summary.elapsed.as_secs_f64()).abs() < 1e-9);
    }

    #[test]
    fn deadline_scales_with_refresh() {
        let start = Instant::now();
        assert_eq!(
            present_deadline(start, 240, 240.0).duration_since(start),
            Duration::from_secs(1)
        );
        assert_eq!(
            present_deadline(start, 60, 60.0).duration_since(start),
            Duration::from_secs(1)
        );
    }
}
