//! Real-device 30 s A/V sync run. Gated by `NOVA_AUDIO_DEVICE_TEST=1`.
//!
//! Measures the device-written audio clock against wall time, the media source
//! position and selected video PTS, and checks that pause, resume and seek do
//! not lose or duplicate audio. The first round is a 44.1 kHz 5.1 source on the
//! device's 48 kHz stereo output (resample + downmix); the second is 48 kHz
//! stereo. No frame is rendered: synthetic YUV frames only feed the PTS queue.

use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, VideoFrame, VideoQueueLimits,
    VideoSource,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

const ROUND_SECONDS: f64 = 30.0;
const REFRESH_HZ: f64 = 60.0;
const VIDEO_FPS: f64 = 24.0;

fn enabled() -> bool {
    std::env::var("NOVA_AUDIO_DEVICE_TEST").as_deref() == Ok("1")
}

fn period() -> Duration {
    Duration::from_secs_f64(1.0 / REFRESH_HZ)
}

/// Continuous multichannel tone; `position` is shared so the test can compare
/// produced source time with the device clock.
struct ToneSource {
    rate: u32,
    channels: usize,
    total: u64,
    position: u64,
    produced: Arc<AtomicU64>,
}

impl ToneSource {
    fn new(rate: u32, channels: usize, seconds: f64) -> (Self, Arc<AtomicU64>) {
        let produced = Arc::new(AtomicU64::new(0));
        (
            Self {
                rate,
                channels,
                total: (seconds * f64::from(rate)).round() as u64,
                position: 0,
                produced: produced.clone(),
            },
            produced,
        )
    }
}

impl AudioSource for ToneSource {
    fn channels(&self) -> usize {
        self.channels
    }

    fn sample_rate(&self) -> u32 {
        self.rate
    }

    fn produce(&mut self, out: &mut [f32]) -> usize {
        let want = out.len() / self.channels;
        let frames = want.min(self.total.saturating_sub(self.position) as usize);
        for frame in 0..frames {
            let t = (self.position + frame as u64) as f64 / f64::from(self.rate);
            for channel in 0..self.channels {
                let frequency = 220.0 + 110.0 * channel as f64;
                out[frame * self.channels + channel] =
                    (t * frequency * std::f64::consts::TAU).sin() as f32 * 0.05;
            }
        }
        self.position += frames as u64;
        self.produced.store(self.position, Ordering::Relaxed);
        frames
    }

    fn seek(&mut self, media_seconds: f64) {
        let seconds = media_seconds.max(0.0);
        self.position = (seconds * f64::from(self.rate)).round() as u64;
        self.produced.store(self.position, Ordering::Relaxed);
    }

    fn is_eof(&self) -> bool {
        self.position >= self.total
    }
}

#[derive(Default)]
struct Round {
    label: String,
    wall: f64,
    media: f64,
    source_lead: f64,
    drift_ppm: f64,
    underruns: u64,
    overruns: u64,
    selected: u64,
    av_p50_ms: f64,
    av_p99_ms: f64,
    av_max_ms: f64,
    paused_delta_ms: f64,
    seek_error_ms: f64,
}

fn percentile(sorted: &[f64], fraction: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let index = ((sorted.len() - 1) as f64 * fraction).round() as usize;
    sorted[index]
}

fn slope(samples: &[(f64, f64)]) -> f64 {
    let (Some(first), Some(last)) = (samples.first(), samples.last()) else {
        return 1.0;
    };
    let wall = last.0 - first.0;
    if wall <= 0.0 {
        return 1.0;
    }
    (last.1 - first.1) / wall
}

fn round_seconds() -> f64 {
    std::env::var("NOVA_DEVICE_SECONDS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(ROUND_SECONDS)
}

fn run_round(rate: u32, channels: usize) -> Round {
    let seconds = round_seconds();
    let (source, produced) = ToneSource::new(rate, channels, seconds);
    let mut core = PlaybackCore::new_with_video_limits(
        Box::new(source),
        period(),
        VideoQueueLimits::default(),
    )
    .expect("open audio device");
    assert!(
        !core.is_headless(),
        "NOVA_AUDIO_DEVICE_TEST requires a device; unset NOVA_MUTE"
    );
    core.set_late_drop(Duration::from_millis(50));

    let mut round = Round {
        label: format!(
            "{:.1} kHz {}ch -> {} Hz {}ch",
            rate as f64 / 1000.0,
            channels,
            core.sample_rate(),
            core.channels()
        ),
        ..Round::default()
    };
    let mut video =
        nova_playback::SyntheticVideoSource::new(64, 36, VIDEO_FPS).with_duration(seconds + 2.0);
    let mut pending: Option<VideoFrame> = None;
    let mut av: Vec<f64> = Vec::new();
    let mut segments: Vec<Vec<(f64, f64)>> = Vec::new();
    let mut segment: Vec<(f64, f64)> = Vec::new();
    let started = Instant::now();
    let wall = || started.elapsed().as_secs_f64();

    let mut pause_done = false;
    let mut seek_done = false;
    let mut paused_delta_ms = 0.0f64;
    let mut seek_error_ms = 0.0f64;
    let mut last_counter = None;
    // Skip each phase's startup offset (prefill, device buffer, seek pause).
    let mut collect_after = 1.0f64;

    while wall() < seconds {
        let report = core.run_for(period()).expect("run");
        let now = Instant::now();
        let wall_now = wall();
        let media = core.media_time();
        if let Some(counters) = report.counters {
            last_counter = Some(counters);
        }

        // Feed synthetic frames slightly ahead, then select the one due.
        let max_pts = media + 0.1;
        loop {
            let frame = match pending.take() {
                Some(frame) => frame,
                None => match video.next_frame() {
                    Ok(Some(frame)) => frame,
                    Ok(None) | Err(_) => break,
                },
            };
            if frame.pts > max_pts {
                pending = Some(frame);
                break;
            }
            let generation = core.video_generation();
            core.push_video_frame(frame, generation);
        }
        if let Some(frame) = core.next_video_frame(now) {
            av.push((frame.pts - media) * 1000.0);
            round.selected += 1;
        }

        if !pause_done && wall_now >= seconds / 3.0 {
            segments.push(std::mem::take(&mut segment));
            core.command(PlaybackCommand::Pause);
            let before = core.media_time();
            std::thread::sleep(Duration::from_millis(400));
            let after = core.media_time();
            paused_delta_ms = (after - before).abs() * 1000.0;
            core.command(PlaybackCommand::Play);
            pause_done = true;
            collect_after = wall() + 1.0;
            continue;
        }
        if pause_done && !seek_done && wall_now >= seconds * 2.0 / 3.0 {
            segments.push(std::mem::take(&mut segment));
            let events = core.command(PlaybackCommand::Seek(5.0));
            let generation = events
                .iter()
                .find_map(|event| match event {
                    PlaybackEvent::SeekRequested(_, generation) => Some(*generation),
                    _ => None,
                })
                .expect("seek accepted");
            core.command(PlaybackCommand::CompleteSeek(generation));
            seek_error_ms = (core.media_time() - 5.0).abs() * 1000.0;
            // The video source is a separate producer: it must follow the
            // audio seek or it would keep pushing 20 s PTS into a 5 s epoch.
            video.seek(5.0);
            pending = None;
            seek_done = true;
            collect_after = wall() + 1.0;
            continue;
        }
        // Skip each phase's startup transient; everything else is steady state.
        if wall_now >= collect_after {
            segment.push((wall_now, media));
        }
    }

    segments.push(segment);
    let final_media = core.media_time();
    round.wall = wall();
    round.media = final_media;
    for (index, samples) in segments.iter().enumerate() {
        eprintln!(
            "segment {index}: {} points, slope {:.6}",
            samples.len(),
            slope(samples)
        );
    }
    let max_drift = segments
        .iter()
        .map(|samples| (slope(samples) - 1.0).abs())
        .fold(0.0f64, f64::max);
    round.drift_ppm = max_drift * 1e6;
    let source_seconds = produced.load(Ordering::Relaxed) as f64 / f64::from(rate);
    round.source_lead = source_seconds - final_media;
    if let Some(counters) = last_counter {
        round.underruns = counters.underruns;
        round.overruns = counters.overruns;
    }
    round.paused_delta_ms = paused_delta_ms;
    round.seek_error_ms = seek_error_ms;
    av.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    round.av_p50_ms = percentile(&av, 0.50);
    round.av_p99_ms = percentile(&av, 0.99);
    round.av_max_ms = av.iter().fold(0.0f64, |max, offset| max.max(offset.abs()));
    core.command(PlaybackCommand::Finish);
    round
}

#[test]
fn device_30s_av_sync_and_underruns() {
    if !enabled() {
        eprintln!("NOVA_AUDIO_DEVICE_TEST not set; skipping real-device 30 s A/V test");
        return;
    }
    for (rate, channels) in [(44_100, 6), (48_000, 2)] {
        let round = run_round(rate, channels);
        println!(
            "{}: wall {:.3}s end_media {:.3}s drift {:+.1} ppm underruns {} overruns {} \
             source_lead {:+.3}s selected {} A/V p50 {:.1}ms p99 {:.1}ms max {:.1}ms \
             pause_drift {:.1}ms seek_err {:.1}ms",
            round.label,
            round.wall,
            round.media,
            round.drift_ppm,
            round.underruns,
            round.overruns,
            round.source_lead,
            round.selected,
            round.av_p50_ms,
            round.av_p99_ms,
            round.av_max_ms,
            round.paused_delta_ms,
            round.seek_error_ms,
        );
        assert!(
            round.drift_ppm < 10_000.0,
            "{}: clock drift {:+.1} ppm exceeds 1%",
            round.label,
            round.drift_ppm
        );
        assert_eq!(round.underruns, 0, "{}: device underruns", round.label);
        assert!(
            round.paused_delta_ms < 1.0,
            "{}: media moved {:.1}ms while paused",
            round.label,
            round.paused_delta_ms
        );
        assert!(
            round.seek_error_ms < 1.0,
            "{}: seek landed {:.1}ms off target",
            round.label,
            round.seek_error_ms
        );
        assert!(
            round.av_p99_ms.abs() < 60.0 && round.av_max_ms < 100.0,
            "{}: A/V offset p99 {:.1}ms max {:.1}ms",
            round.label,
            round.av_p99_ms,
            round.av_max_ms
        );
        assert!(
            (-0.2..=0.6).contains(&round.source_lead),
            "{}: source lead {:+.3}s is outside the ring budget",
            round.label,
            round.source_lead
        );
        // Pause and the seek rebase remove some playable seconds, and a loaded
        // machine selects fewer frames than the 24 fps source; assert progress.
        let min_selected = (round_seconds() * VIDEO_FPS * 0.2) as u64;
        assert!(
            round.selected > min_selected,
            "{}: only {} frames selected in {:.0}s",
            round.label,
            round.selected,
            round_seconds()
        );
    }
}
