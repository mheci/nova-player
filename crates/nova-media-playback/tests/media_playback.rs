use nova_media_playback::{
    AdapterError, MediaSource, MediaStats, MAX_AUDIO_PENDING_BLOCKS, MAX_VIDEO_PENDING_FRAMES,
};
use nova_playback::{
    AudioSource, PlaybackCommand, PlaybackCore, PlaybackEvent, PushOutcome, SineSource,
    VideoQueueLimits, VideoSource,
};
use std::path::PathBuf;
use std::sync::{Arc, Barrier, Once};
use std::time::{Duration, Instant};

const EPS: f64 = 1e-4;

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../nova-media/tests/data/small_b.mp4")
}

fn data_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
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

/// AAC in MP4/M4A commonly has `ch=None`; the decoded block is authoritative.
fn assert_channel_fixture(name: &str, expected_channels: usize) {
    mute();
    let path = data_path(name);
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    if let Some(declared) = media.declared_channels() {
        assert_eq!(
            declared as usize, expected_channels,
            "{name} declared channels"
        );
    }
    assert_eq!(
        media.channels(),
        expected_channels,
        "{name} resolved channels"
    );
    assert_eq!(media.sample_rate(), 48_000, "{name} sample rate");

    let mut audio = media.audio();
    let mut out = vec![0.0f32; 512 * expected_channels];
    let mut produced = 0u64;
    while !audio.is_eof() {
        let frames = audio.produce(&mut out) as u64;
        assert!(frames <= 512, "{name}: produce overflowed: {frames}");
        produced += frames;
        assert!(produced < 100_000, "{name}: producer never reached EOF");
    }
    let stats = media.stats();
    assert_eq!(stats.demux_errors, 0, "{name}: demux errors");
    assert!(stats.audio_frames >= 47_000, "{name}: {stats:?}");
    assert_eq!(
        produced, stats.audio_frames,
        "{name}: produced frames differ from decoded frames"
    );
    println!(
        "{name}: declared={:?} channels={} rate={} audio_blocks={} audio_frames={}",
        media.declared_channels(),
        media.channels(),
        media.sample_rate(),
        stats.audio_blocks,
        stats.audio_frames,
    );
}

#[test]
fn m4a_fixtures_keep_their_decoded_channel_counts() {
    assert_channel_fixture("nova_71.m4a", 8);
    assert_channel_fixture("nova_51.m4a", 6);
    assert_channel_fixture("nova_stereo.m4a", 2);
    assert_channel_fixture("nova_mono.m4a", 1);
}

#[test]
fn seventy_one_mp4_keeps_eight_channels_and_the_clock() {
    mute();
    let path = data_path("nova_71.mp4");
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    assert_eq!(media.declared_channels(), None);
    assert_eq!(media.channels(), 8);

    let core_started = Instant::now();
    let mut core = PlaybackCore::headless(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_millis(16),
    )
    .unwrap();
    // The headless clock is wall-paced: it advances by the wall time between
    // refreshes, not during one long `run_for`. Drive it at the renderer's
    // cadence and bound the wait so a stalled decoder fails with a diagnostic.
    let started = Instant::now();
    let deadline = started + Duration::from_secs(5);
    let mut played = 0u64;
    let mut prefill = 0u64;
    let mut written = 0u64;
    let mut ticks = 0u32;
    let mut charged_calls = 0.0f64;
    let mut source_frames_at_prefill = None;
    while core.media_time() < 0.5 && Instant::now() < deadline {
        let before = core.media_time();
        let call_started = Instant::now();
        let report = core.run_for(Duration::from_millis(16)).unwrap();
        // The core charges the wall time of the feeder call, not just its
        // requested duration; measure the same quantity for the upper bound.
        charged_calls += call_started.elapsed().as_secs_f64();
        let after = core.media_time();
        assert!(
            after >= before - EPS,
            "headless clock went backwards: {before:.3}s -> {after:.3}s"
        );
        // played_frames is cumulative in headless mode; the other two are
        // per-run deltas.
        played = report.played_frames;
        prefill += report.prefill_frames;
        written += report.written_frames;
        if source_frames_at_prefill.is_none() {
            source_frames_at_prefill = Some(media.stats().audio_frames);
        }
        ticks += 1;
    }
    let clock = core.media_time();
    let wall = started.elapsed().as_secs_f64();
    let core_elapsed = core_started.elapsed().as_secs_f64();
    // The core charges each call's wall interval plus the feeder call itself,
    // so the clock may legitimately lead the loop's own stopwatch. Its epoch
    // starts at construction: wall since then plus the measured call durations
    // bounds the charge. The 0.1 s slack covers scheduling jitter.
    let charged_limit = core_elapsed + charged_calls + 0.1;
    let stats = media.stats();
    println!(
        "7.1 mp4: channels={} clock={clock:.3}s wall={wall:.3}s core_elapsed={core_elapsed:.3} charged={charged_calls:.3} limit={charged_limit:.3} ticks={ticks} played_frames={played} written_frames={written} prefill_frames={prefill} audio_frames={} video_frames={}",
        media.channels(),
        stats.audio_frames,
        stats.video_frames,
    );
    assert!(
        clock >= 0.45 && clock <= charged_limit,
        "clock {clock:.3}s outside [0.450, {charged_limit:.3}] after {wall:.3}s loop wall / {core_elapsed:.3}s core wall / {ticks} refreshes; played={played} prefill={prefill} audio_frames={}",
        stats.audio_frames
    );
    assert!(prefill > 0 && stats.audio_frames > 0, "no audio progress");
    // The 8-channel guard: prefill reads whole source frames until the ring is
    // full. At 8 channels one source frame is one feeder frame; reading the
    // interleaved stream as stereo would need four times as many source frames
    // for the same ring fill. Reconcile at prefill, not against `played_frames`:
    // headless `played_frames` is a clock-derived diagnostic (clock * rate), so
    // a loaded decoder cannot make it track decoded frames.
    let source_at_prefill = source_frames_at_prefill.expect("no refresh ran");
    assert!(
        (source_at_prefill as f64 - prefill as f64).abs() <= 2_048.0,
        "prefill source frames={source_at_prefill} vs feeder prefill={prefill} (8 ch expected)"
    );
    assert!(
        stats.audio_frames >= source_at_prefill,
        "audio decoder went backwards"
    );
    assert!(stats.video_frames > 0);
    assert_eq!(stats.demux_errors, 0);
}

#[test]
fn video_consumer_stall_is_bounded_and_reported() {
    mute();
    let path = data_path("nova_71.mp4");
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let mut audio = media.audio();
    let mut out = vec![0.0f32; 8 * 512];
    // Never drain video_pending: the audio pull keeps decoding video frames.
    for _ in 0..400 {
        audio.produce(&mut out);
        // Reaching a cap is not itself a drop: keep pulling until the next
        // video frame is rejected and the error is recorded.
        if media.stats().queue_full > 0 {
            break;
        }
    }
    let (_, _, queued, bytes) = media.pending();
    assert!(media.is_stalled(), "producer never signalled backpressure");
    assert!(queued <= MAX_VIDEO_PENDING_FRAMES, "video queue: {queued}");
    assert!(media.stats().queue_full > 0);
    assert_eq!(
        media.last_error(),
        Some(AdapterError::QueueFull {
            queue: "video",
            limit: MAX_VIDEO_PENDING_FRAMES
        })
    );
    assert_eq!(bytes, queued * 320 * 240 * 3 / 2, "byte accounting drift");
    println!(
        "video stall: queued={queued}/{MAX_VIDEO_PENDING_FRAMES} bytes={bytes} queue_full={}",
        media.stats().queue_full
    );

    // Draining the video half clears the stall; decoding can resume.
    let mut video = media.video();
    assert!(video.next_frame_checked().unwrap().is_some());
    assert!(
        !media.is_stalled(),
        "draining one frame did not resume decoding"
    );
}

#[test]
fn handles_move_to_a_decode_worker_and_seek() {
    mute();
    let path = data_path("nova_71.mp4");
    let (tx, rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let media = MediaSource::open(path.to_str().unwrap()).unwrap();
        let mut audio = media.audio();
        let mut video = media.video();
        let mut out = vec![0.0f32; 512 * audio.channels()];
        let mut pts = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline {
            while let Some(frame) = video.next_frame_checked().unwrap() {
                pts.push(frame.pts);
            }
            if audio.is_eof() {
                break;
            }
            audio.produce(&mut out);
        }
        assert_monotonic(&pts);

        // Seek through the audio handle: this is the path PlaybackCore uses.
        audio.seek(0.4);
        let first = video
            .next_frame_checked()
            .unwrap()
            .expect("no post-seek frame");
        assert!(
            first.pts >= 0.4 - 1.0 / 24.0 - EPS,
            "pre-seek PTS {}",
            first.pts
        );
        tx.send((media.stats(), pts.len(), first.pts)).unwrap();
    });
    let (stats, frames, first) = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("decode worker deadlocked");
    worker.join().expect("decode worker panicked");
    assert_eq!(stats.demux_errors, 0);
    assert_eq!(stats.seek_errors, 0);
    assert!(stats.last_seek.is_some());
    assert!(frames > 0);
    println!(
        "worker: frames={frames} first_after_seek={first:.3} video={} audio={}",
        stats.video_frames, stats.audio_frames
    );
}

#[test]
fn concurrent_pulls_are_safe_but_order_is_unspecified() {
    // Documented in lib.rs: one worker per source. Two threads may pull at
    // once without a data race or deadlock, but demux/route order is arbitrary.
    mute();
    let media = Arc::new(MediaSource::open(data_path("nova_71.mp4").to_str().unwrap()).unwrap());
    let barrier = Arc::new(Barrier::new(2));
    let workers: Vec<_> = (0..2)
        .map(|_| {
            let media = Arc::clone(&media);
            let barrier = Arc::clone(&barrier);
            std::thread::spawn(move || {
                barrier.wait();
                let mut audio = media.audio();
                let mut video = media.video();
                let mut out = vec![0.0f32; 512 * audio.channels()];
                for _ in 0..200 {
                    audio.produce(&mut out);
                    let _ = video.next_frame_checked().unwrap();
                }
                media.stats()
            })
        })
        .collect();
    for worker in workers {
        let stats = worker.join().expect("concurrent pull panicked");
        assert_eq!(stats.demux_errors, 0);
    }
}

#[test]
fn audio_consumer_stall_is_bounded_and_reported() {
    mute();
    let path = data_path("nova_stall.m4a");
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let mut video = media.video();
    // Never drain audio_pending: the video pull keeps decoding audio blocks.
    for _ in 0..600 {
        if video.next_frame_checked().unwrap().is_none() {
            break;
        }
    }
    let (queued, bytes, _, _) = media.pending();
    assert!(media.is_stalled(), "producer never signalled backpressure");
    assert!(queued <= MAX_AUDIO_PENDING_BLOCKS, "audio queue: {queued}");
    assert!(media.stats().queue_full > 0);
    assert_eq!(
        media.last_error(),
        Some(AdapterError::QueueFull {
            queue: "audio",
            limit: MAX_AUDIO_PENDING_BLOCKS
        })
    );
    assert_eq!(bytes, queued * 1024 * 2 * 4, "byte accounting drift");
    println!(
        "audio stall: queued={queued}/{MAX_AUDIO_PENDING_BLOCKS} bytes={bytes} queue_full={}",
        media.stats().queue_full
    );

    // Draining audio_pending clears the stall.
    let mut audio = media.audio();
    let mut out = vec![0.0f32; 8 * 512];
    for _ in 0..600 {
        if audio.produce(&mut out) == 0 {
            break;
        }
    }
    assert!(
        !media.is_stalled(),
        "draining audio did not resume decoding"
    );
}
