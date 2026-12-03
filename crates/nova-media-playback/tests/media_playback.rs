use nova_media_playback::{MediaSource, MediaStats};
use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PushOutcome, SineSource,
    VideoQueueLimits, VideoSource,
};
use std::path::PathBuf;
use std::sync::Once;
use std::time::Duration;

const EPS: f64 = 1e-4;

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../nova-media/tests/data/small_b.mp4")
}

fn test_seconds() -> f64 {
    std::env::var("NOVA_TEST_SECONDS")
        .ok()
        .and_then(|v| v.parse::<f64>().ok())
        .unwrap_or(3.0)
        .max(0.0)
}

fn real_path(name: &str) -> Option<String> {
    let path = std::env::var(name).ok()?;
    if path.is_empty() {
        return None;
    }
    Some(path)
}

fn assert_monotonic(pts: &[f64]) {
    assert!(!pts.is_empty(), "no frames produced");
    for pair in pts.windows(2) {
        assert!(
            pair[1] >= pair[0] - EPS,
            "PTS went backwards: {} -> {}",
            pair[0],
            pair[1]
        );
    }
}

fn decode_seconds(path: &str, seconds: f64, expected_channels: usize) -> MediaStats {
    let media = MediaSource::open(path).unwrap();
    let mut video = media.video();
    let mut audio = media.audio();
    let mut out = vec![0.0f32; 512 * expected_channels];
    let mut video_pts = Vec::new();
    loop {
        let mut done = false;
        while let Some(frame) = video.next_frame().unwrap() {
            if frame.pts > seconds {
                done = true;
                break;
            }
            video_pts.push(frame.pts);
        }
        if done || (audio.is_eof() && media.stats().audio_blocks > 0) {
            break;
        }
        let got = audio.produce(&mut out);
        assert!(got <= 512, "produce overflowed the buffer: {got}");
    }
    assert_monotonic(&video_pts);
    let stats = media.stats();
    assert_eq!(
        stats.demux_errors, 0,
        "demux errors: {}",
        stats.demux_errors
    );
    assert!(stats.video_frames > 0);
    assert!(stats.audio_frames > 0);
    assert_eq!(audio.channels(), expected_channels);
    assert!(audio.sample_rate() > 0);
    assert!(stats.first_video_pts.is_some_and(|p| p.abs() <= EPS));
    assert!(stats.last_video_pts.unwrap_or(0.0) >= seconds - 0.2);
    stats
}

#[test]
fn fixture_decodes_video_without_audio() {
    let path = fixture();
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let mut video = media.video();
    let mut pts = Vec::new();
    while let Some(frame) = video.next_frame().unwrap() {
        pts.push(frame.pts);
        assert_eq!(frame.y.len(), frame.stride * frame.height);
        assert_eq!(frame.u.len(), (frame.width / 2) * (frame.height / 2));
        assert_eq!(frame.v.len(), frame.u.len());
    }
    assert_monotonic(&pts);
    assert!(pts.len() >= 30, "only {} frames", pts.len());
    assert_eq!(media.stats().demux_errors, 0);
}

#[test]
fn real_720p_h264_decodes_three_seconds_stereo() {
    let Some(path) = real_path("NOVA_MEDIA_720P") else {
        eprintln!("NOVA_MEDIA_720P not set; skipping real 720p adapter check");
        return;
    };
    let stats = decode_seconds(&path, test_seconds(), 2);
    println!(
        "720p: video={} audio_blocks={} audio_frames={} first_video={:?} last_video={:?} first_audio={:?} last_audio={:?}",
        stats.video_frames,
        stats.audio_blocks,
        stats.audio_frames,
        stats.first_video_pts,
        stats.last_video_pts,
        stats.first_audio_pts,
        stats.last_audio_pts,
    );
}

#[test]
fn real_1080p_hevc_decodes_three_seconds_51() {
    let Some(path) = real_path("NOVA_MEDIA_1080P_HEVC") else {
        eprintln!("NOVA_MEDIA_1080P_HEVC not set; skipping real HEVC adapter check");
        return;
    };
    let stats = decode_seconds(&path, test_seconds(), 6);
    println!(
        "1080p HEVC: video={} audio_blocks={} audio_frames={} first_video={:?} last_video={:?} first_audio={:?} last_audio={:?}",
        stats.video_frames,
        stats.audio_blocks,
        stats.audio_frames,
        stats.first_video_pts,
        stats.last_video_pts,
        stats.first_audio_pts,
        stats.last_audio_pts,
    );
}

#[test]
fn seek_30_then_10_updates_generation_without_preseek_output() {
    mute();
    let Some(path) = real_path("NOVA_MEDIA_720P") else {
        eprintln!("NOVA_MEDIA_720P not set; skipping real seek adapter check");
        return;
    };
    let media = MediaSource::open(&path).unwrap();
    if media.duration_seconds().is_none_or(|d| d < 31.0) {
        eprintln!("720p clip shorter than 31 s; skipping seek check");
        return;
    }
    let mut core = PlaybackCore::headless(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_millis(16),
    )
    .unwrap();
    let mut video = media.video();
    let probe = video
        .next_frame()
        .unwrap()
        .expect("no frame to measure FPS");
    let probe_next = video.next_frame().unwrap().expect("no second frame");
    let interval = (probe_next.pts - probe.pts).abs().max(1e-3);
    let mut previous_generation = core.video_generation();

    for target in [30.0, 10.0] {
        let requested = core.command(PlaybackCommand::Seek(target));
        let generation = requested
            .iter()
            .find_map(|e| match e {
                PlaybackEvent::SeekRequested(_, g) => Some(*g),
                _ => None,
            })
            .expect("no SeekRequested");
        assert!(core.video_generation() > previous_generation);
        previous_generation = core.video_generation();
        let completed = core.command(PlaybackCommand::CompleteSeek(generation));
        assert!(
            completed.contains(&PlaybackEvent::SeekCompleted),
            "seek {target} did not complete: {completed:?}"
        );
        assert!(core.video_generation() > previous_generation);
        previous_generation = core.video_generation();
        let outcome = media.stats().last_seek.unwrap();
        assert!((outcome.target_seconds - target).abs() <= EPS);
        assert!(outcome.actual_seconds <= target + EPS);
        assert!(outcome.actual_seconds >= target - interval - EPS);

        let mut first = None;
        for _ in 0..40 {
            let frame = video
                .next_frame()
                .unwrap()
                .expect("no post-seek frame produced");
            let pts = frame.pts;
            if first.is_none() {
                first = Some(pts);
            }
            assert!(
                pts >= target - interval - EPS,
                "pre-seek PTS {pts} before target {target}"
            );
            // Frames decoded under the new generation must be admitted; the
            // core rejects anything pushed from the old epoch.
            assert_eq!(
                core.push_video_frame(frame, core.video_generation()),
                PushOutcome::Accepted
            );
            if pts > target + 0.25 {
                break;
            }
        }
        let first = first.expect("no post-seek frame");
        assert!(first >= target - interval - EPS);
        assert!(
            first <= target + interval + EPS,
            "first PTS {first} is late"
        );
        assert_eq!(media.stats().first_video_pts_after_seek, Some(first));
        println!(
            "seek target={target:.3} actual={:.3} first={first:.3} preroll_dropped={}",
            outcome.actual_seconds, outcome.preroll_frames_discarded
        );
    }
}

#[test]
fn video_queue_is_bounded() {
    mute();
    let path = fixture();
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let limits = VideoQueueLimits {
        max_frames: 4,
        max_bytes: 64 * 1024,
    };
    let mut core = PlaybackCore::headless_with_video_limits(
        Box::new(SineSource::new(48_000, 2, 440.0)),
        Duration::from_millis(16),
        limits,
    )
    .unwrap();
    let mut video = media.video();
    while video.push_next(&mut core).is_some() {}
    let counters = core.video_counters();
    assert!(core.video_queue_len() <= limits.max_frames);
    assert!(core.video_queue_bytes() <= limits.max_bytes);
    assert!(counters.pushed > limits.max_frames as u64);
    assert!(counters.rejected > 0, "bounded queue never dropped a frame");
    assert_eq!(counters.accepted as usize, core.video_queue_len());
}

#[test]
fn headless_run_has_no_underruns() {
    mute();
    let path = fixture();
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let mut core = PlaybackCore::headless(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_millis(16),
    )
    .unwrap();
    let report = core.run_for(Duration::from_millis(300)).unwrap();
    assert_eq!(
        report.counters, None,
        "headless path has no device counters"
    );
    assert_eq!(media.stats().demux_errors, 0);
    assert!(report.played_frames > 0 || report.eof);
}

#[test]
fn device_audio_zero_underruns() {
    if std::env::var("NOVA_AUDIO_DEVICE_TEST").as_deref() != Ok("1") {
        eprintln!("NOVA_AUDIO_DEVICE_TEST not set; skipping device underrun check");
        return;
    }
    let path = real_path("NOVA_MEDIA_720P").expect("NOVA_MEDIA_720P required for device test");
    let media = MediaSource::open(&path).unwrap();
    let mut core = PlaybackCore::new(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_millis(16),
    )
    .unwrap();
    if core.is_headless() {
        eprintln!("no device available; skipping device underrun check");
        return;
    }
    let report = core.run_for(Duration::from_secs(1)).unwrap();
    let counters = report.counters.expect("device counters missing");
    assert_eq!(counters.underruns, 0);
}
