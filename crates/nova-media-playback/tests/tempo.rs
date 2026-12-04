//! Tempo/speed checks over the real media adapter. No display, no FFmpeg:
//! `MediaSource` decodes with the pure-Rust stack and WSOLA stretches audio.

use nova_media_playback::{MediaSource, MAX_AUDIO_PENDING_BLOCKS, MAX_AUDIO_PENDING_BYTES};
use nova_playback::{AudioSource, PlaybackCommand, PlaybackCore};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn data(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn app_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../nova-app-engine/tests/data")
        .join(name)
}

fn open(path: &Path) -> MediaSource {
    MediaSource::open(path.to_str().unwrap()).expect("open media")
}

#[test]
fn one_x_is_bit_identical_to_the_default_path() {
    let path = data("nova_stereo.m4a");
    let plain_media = open(&path);
    let explicit_media = open(&path);
    let mut plain = plain_media.audio();
    let mut explicit = explicit_media.audio();
    explicit.set_speed(1.0);
    assert_eq!(plain.speed(), 1.0);
    assert_eq!(explicit.speed(), 1.0);

    let channels = plain.channels();
    assert_eq!(explicit.channels(), channels);
    let mut a = vec![0.0f32; 512 * channels];
    let mut b = vec![0.0f32; 512 * channels];
    let mut compared = 0usize;
    while compared < 40 {
        let na = plain.produce(&mut a);
        let nb = explicit.produce(&mut b);
        assert_eq!(na, nb, "1x frame counts diverged");
        assert_eq!(
            &a[..na * channels],
            &b[..nb * channels],
            "1x samples are not bit-identical"
        );
        if na == 0 {
            break;
        }
        compared += 1;
    }
    assert!(compared > 0, "no audio compared");
    // 1x must leave the WSOLA path unused; decoded frames equal output frames.
    assert_eq!(
        plain_media.stats().audio_frames,
        explicit_media.stats().audio_frames
    );
}

#[test]
fn full_file_output_frames_track_speed() {
    let path = data("nova_stereo.m4a");
    for speed in [0.5, 2.0] {
        let media = open(&path);
        let rate = media.sample_rate();
        let channels = media.channels();
        let mut audio = media.audio();
        audio.set_speed(speed);

        let started = Instant::now();
        let mut out = vec![0.0f32; 512 * channels];
        let mut produced = 0u64;
        while !audio.is_eof() {
            let frames = audio.produce(&mut out);
            assert!(frames <= 512, "produce overflowed its buffer");
            assert!(
                frames > 0 || audio.is_eof(),
                "tempo producer stalled before EOF"
            );
            produced += frames as u64;
            assert!(produced < 4 * 48_000, "tempo producer never reached EOF");
        }
        let stats = media.stats();
        let expected = stats.audio_frames as f64 / speed;
        let error = (produced as f64 - expected).abs() / expected;
        println!(
            "{speed}x full file: media_frames={} output_frames={produced} expected={expected:.0} error={:.3}% elapsed={:?} channels={channels} rate={rate}",
            stats.audio_frames,
            error * 100.0,
            started.elapsed()
        );
        // The WSOLA tail adds at most one synthesis hop (15 ms) beyond the
        // ideal ratio; longer files converge on the exact 1/speed ratio.
        let tolerance = 800.0 + expected * 0.01;
        assert!(
            (produced as f64 - expected).abs() <= tolerance,
            "{speed}x output {produced} vs expected {expected:.0} ({:.2}%)",
            error * 100.0
        );
        assert_eq!(stats.demux_errors, 0);
    }
}

#[test]
fn three_second_window_consumes_media_in_ratio_and_stays_bounded() {
    let path = data("nova_stall.m4a");
    for speed in [0.5, 2.0] {
        let media = open(&path);
        let rate = media.sample_rate();
        let channels = media.channels();
        let mut audio = media.audio();
        audio.set_speed(speed);
        let target = u64::from(rate) * 3;
        let mut out = vec![0.0f32; 512 * channels];
        let mut produced = 0u64;
        let started = Instant::now();
        while produced < target {
            let frames = audio.produce(&mut out);
            assert!(frames <= 512, "produce overflowed its buffer");
            assert!(frames > 0, "tempo producer stalled");
            produced += frames as u64;
        }
        let stats = media.stats();
        let expected_media = produced as f64 * speed;
        let error = (stats.audio_frames as f64 - expected_media).abs() / expected_media;
        let (queued, bytes, _, _) = media.pending();
        println!(
            "{speed}x 3 s output: output_frames={produced} media_frames={} media_seconds={:.3} expected_media_frames={expected_media:.0} error={:.3}% elapsed={:?}",
            stats.audio_frames,
            stats.audio_frames as f64 / f64::from(rate),
            error * 100.0,
            started.elapsed()
        );
        // `audio_frames` counts one refill block and the WSOLA input/output
        // lookahead as already decoded; that fixed buffer is not a rate error.
        // The full-file test checks the end-to-end ratio.
        let lookahead = 2.0 * 4096.0;
        assert!(
            (stats.audio_frames as f64) >= expected_media * 0.98
                && (stats.audio_frames as f64) <= expected_media + lookahead,
            "{speed}x consumed {} media frames, expected {expected_media:.0} (+ lookahead)",
            stats.audio_frames
        );
        assert!(queued <= MAX_AUDIO_PENDING_BLOCKS, "audio queue {queued}");
        assert!(bytes <= MAX_AUDIO_PENDING_BYTES, "audio bytes {bytes}");
        assert_eq!(stats.demux_errors, 0);
    }
}

#[test]
fn core_clock_tracks_requested_tempo_at_half_and_double_speed() {
    let path = data("nova_stall.m4a");
    for speed in [0.5, 1.5, 2.0] {
        let media = open(&path);
        let mut core =
            PlaybackCore::headless(Box::new(media.audio()), Duration::from_millis(4)).unwrap();
        assert!(core.is_headless());
        core.command(PlaybackCommand::SetSpeed(speed));
        let started = Instant::now();
        let mut calls = 0u32;
        let mut media_time = core.media_time();
        while started.elapsed() < Duration::from_millis(800) {
            let report = core.run_for(Duration::from_millis(10)).unwrap();
            media_time = report.media_time;
            calls += 1;
        }
        let wall = started.elapsed().as_secs_f64();
        // #45's headless clock advances by the requested interval per call
        // (then sleeps out the remainder), so the media clock is tied to the
        // calls that actually ran, not the sampling instant's wall time.
        let expected = f64::from(calls) * 0.010 * speed;
        println!(
            "{speed}x clock: calls={calls} wall={wall:.3}s media={media_time:.3}s expected={expected:.3}s error={:.1}ms",
            (media_time - expected).abs() * 1000.0
        );
        assert!(
            (media_time - expected).abs() <= 0.03,
            "{speed}x media {media_time:.3}s for {calls} calls, expected {expected:.3}s"
        );
        assert!(
            (wall - f64::from(calls) * 0.010).abs() <= 0.15,
            "{speed}x run_for calls were not paced: {calls} calls in {wall:.3}s"
        );
    }
}

#[test]
fn core_clamps_speed_to_the_source_tempo_range() {
    let path = data("nova_stereo.m4a");
    let media = open(&path);
    let mut core =
        PlaybackCore::headless(Box::new(media.audio()), Duration::from_millis(16)).unwrap();
    assert_eq!(core.source_speed(), 1.0);
    core.command(PlaybackCommand::SetSpeed(16.0));
    assert!(
        (core.clock().speed() - 4.0).abs() < 1e-9,
        "clock not clamped"
    );
    assert!(
        (core.source_speed() - 4.0).abs() < 1e-9,
        "source not clamped"
    );
    core.command(PlaybackCommand::SetSpeed(0.0));
    assert!(
        (core.clock().speed() - 4.0).abs() < 1e-9,
        "zero speed applied"
    );
}

#[test]
fn seek_resets_tempo_and_decodes_from_the_new_position() {
    let path = data("nova_stall.m4a");
    let media = open(&path);
    let channels = media.channels();
    let mut audio = media.audio();
    audio.set_speed(2.0);
    let mut out = vec![0.0f32; 512 * channels];
    let mut produced = 0u64;
    while produced < 48_000 {
        let frames = audio.produce(&mut out);
        assert!(frames > 0, "tempo producer stalled before seek");
        produced += frames as u64;
    }

    audio.seek(4.0);
    let seek = media.stats().last_seek.expect("seek was not recorded");
    assert!((seek.target_seconds - 4.0).abs() < 1e-6);
    assert!(
        (seek.actual_seconds - 4.0).abs() <= 0.05,
        "seek landed at {}",
        seek.actual_seconds
    );

    produced = 0;
    while produced < 24_000 {
        let frames = audio.produce(&mut out);
        assert!(frames > 0, "tempo producer stalled after seek");
        produced += frames as u64;
    }
    let stats = media.stats();
    let last_pts = stats.last_audio_pts.expect("no post-seek audio");
    println!(
        "2x seek: target=4.000 actual={:.3} post_seek_output_frames={produced} last_audio_pts={last_pts:.3}",
        seek.actual_seconds
    );
    assert!(
        last_pts >= 3.9,
        "post-seek audio started before the target: {last_pts}"
    );
    assert_eq!(stats.seek_errors, 0);
    assert_eq!(stats.demux_errors, 0);
}

/// The real-file 3 s app fixture is used for the engine-level wall test; this
/// check reports the audio half feeding the tempo stage at 0.5x and 2x.
#[test]
fn app_fixture_audio_feeds_tempo() {
    let path = app_fixture("h264_aac_720p_3s.mp4");
    if !path.exists() {
        eprintln!("app fixture missing; skipping");
        return;
    }
    for speed in [0.5, 1.5, 2.0] {
        let media = open(&path);
        let rate = media.sample_rate();
        let channels = media.channels();
        let mut audio = media.audio();
        audio.set_speed(speed);
        let mut out = vec![0.0f32; 512 * channels];
        let mut produced = 0u64;
        let started = Instant::now();
        while !audio.is_eof() {
            let frames = audio.produce(&mut out);
            assert!(frames > 0, "app fixture audio stalled at {speed}x");
            produced += frames as u64;
            assert!(produced < 400_000, "app fixture never reached EOF");
        }
        let stats = media.stats();
        let expected = stats.audio_frames as f64 / speed;
        let error = (produced as f64 - expected).abs() / expected;
        println!(
            "app 3 s fixture {speed}x: output_frames={produced} output_seconds={:.3} media_frames={} media_seconds={:.3} expected_output={expected:.0} error={:.3}% elapsed={:?}",
            produced as f64 / f64::from(rate),
            stats.audio_frames,
            stats.audio_frames as f64 / f64::from(rate),
            error * 100.0,
            started.elapsed()
        );
        assert!(
            error <= 0.03,
            "app 3 s fixture {speed}x output {produced}, expected {expected:.0}"
        );
        assert_eq!(stats.demux_errors, 0);
    }
}
