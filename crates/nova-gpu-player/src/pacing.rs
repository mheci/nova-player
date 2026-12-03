//! Pure pacing math: which decoded frame is due at the audio-master time, and
//! how the display intervals summarize. No window, GPU or audio device.

use std::collections::VecDeque;
use std::time::Duration;

/// Display period for a refresh rate, clamped to a sane rate.
pub fn refresh_period(refresh_hz: f64) -> Duration {
    let hz = if refresh_hz.is_finite() && refresh_hz > 0.0 {
        refresh_hz
    } else {
        60.0
    };
    Duration::from_secs_f64(1.0 / hz)
}

/// Index of the newest frame whose PTS is due at `media_time`. Future frames
/// stay in the queue; the caller drops everything older than the selection.
pub fn latest_due<T>(
    frames: &VecDeque<T>,
    media_time: f64,
    pts: impl Fn(&T) -> f64,
) -> Option<usize> {
    if !media_time.is_finite() {
        return None;
    }
    let mut best: Option<(usize, f64)> = None;
    for (index, frame) in frames.iter().enumerate() {
        let frame_pts = pts(frame);
        if frame_pts.is_finite()
            && frame_pts <= media_time
            && best.is_none_or(|(_, best_pts)| best_pts < frame_pts)
        {
            best = Some((index, frame_pts));
        }
    }
    best.map(|(index, _)| index)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PacingSummary {
    pub intervals: usize,
    pub elapsed: Duration,
    pub achieved_fps_tenths: u64,
    pub expected: Duration,
    pub p50: Duration,
    pub p99: Duration,
    pub max: Duration,
    pub late: usize,
    pub dropped: usize,
}

impl PacingSummary {
    pub fn achieved_fps(&self) -> f64 {
        self.achieved_fps_tenths as f64 / 10.0
    }
}

/// Nearest-rank interval summary against a display refresh. `late` counts
/// intervals over 1.5x the expected period; `dropped` counts the refresh slots
/// those intervals missed.
pub fn summarize(intervals: &[Duration], refresh_hz: f64) -> PacingSummary {
    let expected = refresh_period(refresh_hz);
    if intervals.is_empty() {
        return PacingSummary {
            intervals: 0,
            elapsed: Duration::ZERO,
            achieved_fps_tenths: 0,
            expected,
            p50: Duration::ZERO,
            p99: Duration::ZERO,
            max: Duration::ZERO,
            late: 0,
            dropped: 0,
        };
    }
    let elapsed: Duration = intervals.iter().copied().sum();
    let elapsed_secs = elapsed.as_secs_f64();
    let late_threshold = expected.mul_f64(1.5);
    let mut late = 0;
    let mut dropped = 0;
    for &interval in intervals {
        if interval > late_threshold {
            late += 1;
            let slots = (interval.as_secs_f64() / expected.as_secs_f64()).ceil() as u64;
            dropped += slots.saturating_sub(1) as usize;
        }
    }
    let mut sorted = intervals.to_vec();
    sorted.sort_unstable();
    let rank = |fraction: usize| -> Duration {
        let index = sorted.len().saturating_sub(1) * fraction / 100;
        sorted[index]
    };
    PacingSummary {
        intervals: sorted.len(),
        elapsed,
        achieved_fps_tenths: if elapsed_secs > 0.0 {
            (sorted.len() as f64 / elapsed_secs * 10.0).round() as u64
        } else {
            0
        },
        expected,
        p50: rank(50),
        p99: rank(99),
        max: *sorted.last().expect("non-empty"),
        late,
        dropped,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn latest_due_picks_newest_and_keeps_future_frames() {
        let mut frames: VecDeque<(f64, u32)> = VecDeque::new();
        frames.push_back((0.00, 0));
        frames.push_back((0.04, 1));
        frames.push_back((0.08, 2));
        assert_eq!(latest_due(&frames, 0.05, |f| f.0), Some(1));
        assert_eq!(latest_due(&frames, -0.1, |f| f.0), None);
        assert_eq!(latest_due(&frames, f64::NAN, |f| f.0), None);

        let selected = frames.remove(1).expect("due frame");
        frames.drain(..1);
        assert_eq!(selected.1, 1);
        assert_eq!(frames.len(), 1, "the future frame stays queued");
        assert_eq!(latest_due(&frames, 0.10, |f| f.0), Some(0));
    }

    #[test]
    fn summary_counts_late_intervals_and_missed_slots() {
        let expected = refresh_period(180.0);
        let mut intervals = vec![expected; 10];
        intervals.push(expected.mul_f64(3.0));
        let summary = summarize(&intervals, 180.0);
        assert_eq!(summary.intervals, 11);
        assert_eq!(summary.late, 1);
        assert_eq!(summary.dropped, 2);
        assert_eq!(summary.p50, expected);
        assert_eq!(summary.max, expected.mul_f64(3.0));
        let expected_fps = summary.intervals as f64 / summary.elapsed.as_secs_f64();
        assert!((summary.achieved_fps() - expected_fps).abs() < 0.2);
    }

    /// Display-sync selection at both supported high-refresh rates: a 23.976
    /// fps source has one frame selected per source frame and every frame is
    /// held for the expected number of refreshes.
    #[test]
    fn headless_display_sync_at_180_and_240() {
        for refresh_hz in [180.0f64, 240.0f64] {
            let source_fps = 24_000.0 / 1001.0;
            let seconds = 10.0f64;
            let total = (seconds * source_fps) as usize;
            let ticks = (seconds * refresh_hz).round() as usize;
            let mut queue: VecDeque<(f64, usize)> = VecDeque::new();
            let mut next = 0usize;
            let mut shown = vec![0usize; total];
            let mut selected = 0usize;
            let mut current = None;
            for tick in 0..ticks {
                let media_time = tick as f64 / refresh_hz;
                while next < total && (next as f64 / source_fps) <= media_time + 0.10 {
                    queue.push_back((next as f64 / source_fps, next));
                    next += 1;
                }
                if let Some(index) = latest_due(&queue, media_time, |frame| frame.0) {
                    let (_, frame) = queue.remove(index).expect("selected frame");
                    queue.drain(..index);
                    current = Some(frame);
                    selected += 1;
                }
                if let Some(frame) = current {
                    shown[frame] += 1;
                }
            }
            assert_eq!(selected, total, "{refresh_hz} Hz selected every frame");
            assert!(shown.iter().all(|count| *count > 0));
            // The final frame's hold is cut off by the end of the run window.
            let complete = &shown[..total - 1];
            let min = *complete.iter().min().unwrap();
            let max = *complete.iter().max().unwrap();
            if refresh_hz == 180.0 {
                assert!((7..=8).contains(&min), "180 Hz holds: {min}..{max}");
                assert!((7..=8).contains(&max), "180 Hz holds: {min}..{max}");
            } else {
                assert!((10..=11).contains(&min), "240 Hz holds: {min}..{max}");
                assert!((10..=11).contains(&max), "240 Hz holds: {min}..{max}");
            }
        }
    }
}
