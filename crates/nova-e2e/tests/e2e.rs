use nova_e2e::{first_frame_rgba, run_probe, ProbeError, ProbeOptions, ProbeReport, RenderedFrame};
use nova_render::gpu::RenderError;
use std::path::PathBuf;
use std::sync::{Mutex, Once};

static PROBE_LOCK: Mutex<()> = Mutex::new(());

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn gpu_required() -> bool {
    std::env::var("NOVA_E2E_REQUIRE_GPU").as_deref() == Ok("1")
}

fn skip_no_gpu(name: &str) {
    eprintln!(
        "SKIP: {name}: no GPU adapter; set NOVA_E2E_REQUIRE_GPU=1 to fail instead of skipping"
    );
    assert!(
        !gpu_required(),
        "{name}: NOVA_E2E_REQUIRE_GPU=1 and no GPU adapter is available"
    );
}

fn probe_or_skip(name: &str, options: &ProbeOptions) -> Option<ProbeReport> {
    mute();
    let _guard = PROBE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let path = fixture(name);
    match run_probe(path.to_str().expect("fixture path is UTF-8"), options) {
        Ok(report) => Some(report),
        Err(ProbeError::Render(RenderError::NoAdapter)) => {
            skip_no_gpu(name);
            None
        }
        Err(error) => panic!("{name}: {error}"),
    }
}

fn first_frame_or_skip(name: &str) -> Option<RenderedFrame> {
    mute();
    let _guard = PROBE_LOCK.lock().unwrap_or_else(|error| error.into_inner());
    let path = fixture(name);
    match first_frame_rgba(path.to_str().expect("fixture path is UTF-8")) {
        Ok(frame) => Some(frame),
        Err(ProbeError::Render(RenderError::NoAdapter)) => {
            skip_no_gpu(name);
            None
        }
        Err(error) => panic!("{name}: {error}"),
    }
}

fn assert_clean(name: &str, report: &ProbeReport) {
    assert_eq!(report.errors, 0, "{name}: errors");
    assert_eq!(
        report.rendered_frames, report.selected_frames,
        "{name}: every selected frame must be rendered"
    );
    assert_eq!(
        report.video.selected, report.selected_frames,
        "{name}: core selected counter differs"
    );
    assert_eq!(
        report.present + report.wait + report.decision_drops,
        report.selected_frames,
        "{name}: decision count differs"
    );
    assert_eq!(report.decision_drops, 0, "{name}: selected frame dropped");
    assert!(report.readbacks > 0, "{name}: no pixel-check readback");
    assert_eq!(
        report.pixel_checks, report.readbacks,
        "{name}: every readback must be pixel-checked"
    );
    assert!(report.video_frames > 0, "{name}: no video decoded");
    assert!(report.audio_blocks > 0, "{name}: no audio decoded");
    assert!(report.selected_frames > 0, "{name}: no frame selected");
    assert!(
        report.media_time > 0.0,
        "{name}: media time did not advance"
    );
    assert_eq!(report.audio_gap_frames, 0, "{name}: audio feed gap");
    assert_eq!(
        report.rgba_len,
        report.width as usize * report.height as usize * 4,
        "{name}: RGBA length"
    );
    assert_eq!(report.media.demux_errors, 0, "{name}: demux errors");
    assert_eq!(report.media.fatal_errors, 0, "{name}: fatal errors");
    assert_eq!(report.media.seek_errors, 0, "{name}: seek errors");
    assert_eq!(report.media.queue_full, 0, "{name}: queue full");
    assert_eq!(
        report.media.dropped_video_frames, 0,
        "{name}: dropped video"
    );
    assert_eq!(
        report.media.dropped_audio_blocks, 0,
        "{name}: dropped audio"
    );
    assert_eq!(report.video.rejected, 0, "{name}: rejected frames");
    println!(
        "{name}: wall={:.3}s media={:.3}s drift={:+.1}ms selected={} rendered={} readbacks={} late={} superseded={} p50={:.1}ms p99={:.1}ms rgba={}x{}x{}",
        report.loop_wall,
        report.media_time,
        report.drift_ms,
        report.selected_frames,
        report.rendered_frames,
        report.readbacks,
        report.video.late,
        report.video.superseded,
        report.p50_ms,
        report.p99_ms,
        report.width,
        report.height,
        report.rgba_len,
    );
}

fn assert_pacing(name: &str, report: &ProbeReport, seconds: f64) {
    assert_clean(name, report);
    let min_selected = if seconds >= 10.0 { 220 } else { 60 };
    assert!(
        report.selected_frames >= min_selected,
        "{name}: selected {} < {min_selected}",
        report.selected_frames
    );
    assert!(
        report.p50_ms <= 50.0,
        "{name}: p50 {:.1}ms > 50ms",
        report.p50_ms
    );
    let late_limit = (report.video_frames as f64 * 0.10).max(1.0);
    assert!(
        (report.video.late as f64) <= late_limit,
        "{name}: late {} exceeds 10% of {} decoded",
        report.video.late,
        report.video_frames
    );
    let drift_limit = seconds * 1000.0 * 0.01;
    assert!(
        report.drift_ms.abs() < drift_limit,
        "{name}: drift {:+.1}ms exceeds 1% of {seconds}s",
        report.drift_ms
    );
    println!(
        "{name}: pacing ok (selected {}, p50 {:.1}ms, drift {:+.1}ms, late {})",
        report.selected_frames, report.p50_ms, report.drift_ms, report.video.late
    );
}

fn run_pacing(name: &str, file: &str, seconds: f64, refresh_hz: f64) {
    let options = ProbeOptions {
        seconds,
        refresh_hz,
        seeks: Vec::new(),
    };
    let Some(report) = probe_or_skip(file, &options) else {
        return;
    };
    assert_pacing(
        &format!("{name} {seconds:.0}s @ {refresh_hz:.0}Hz"),
        &report,
        seconds,
    );
}

#[test]
fn h264_three_seconds_240_hz_meets_pacing() {
    run_pacing("h264", "h264_32s.mp4", 3.0, 240.0);
}

#[test]
fn h264_three_seconds_180_hz_meets_pacing() {
    run_pacing("h264", "h264_32s.mp4", 3.0, 180.0);
}

#[test]
fn hevc_three_seconds_240_hz_meets_pacing() {
    run_pacing("hevc", "hevc_32s.mp4", 3.0, 240.0);
}

#[test]
fn hevc_three_seconds_180_hz_meets_pacing() {
    run_pacing("hevc", "hevc_32s.mp4", 3.0, 180.0);
}

#[test]
fn h264_ten_seconds_240_hz_meets_pacing() {
    run_pacing("h264", "h264_32s.mp4", 10.0, 240.0);
}

#[test]
fn hevc_ten_seconds_240_hz_meets_pacing() {
    run_pacing("hevc", "hevc_32s.mp4", 10.0, 240.0);
}

#[test]
fn h264_1080p_three_seconds_240_hz_meets_pacing() {
    run_pacing("h264 1080p", "h264_1080p_3s.mp4", 3.0, 240.0);
}

#[test]
fn fixture_1080p_first_frames_have_expected_pixels() {
    for (name, expected) in [
        ("h264_1080p_3s.mp4", [0u8, 161, 0]),
        ("hevc_1080p_3s.mp4", [0, 161, 0]),
    ] {
        let Some(frame) = first_frame_or_skip(name) else {
            return;
        };
        assert!(frame.pts.abs() < 1e-6, "{name}: first pts {}", frame.pts);
        assert_eq!(frame.width, 1920, "{name}: width");
        assert_eq!(frame.height, 1080, "{name}: height");
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4,
            "{name}: RGBA length"
        );
        assert!(
            frame
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255),
            "{name}: alpha must be opaque"
        );
        assert!(
            frame.rgba.iter().any(|byte| *byte != 0),
            "{name}: rendered frame is all zero"
        );
        // 20 px into the blue block, away from the chroma edge at center.
        let center =
            ((frame.height as usize / 2) * frame.width as usize + frame.width as usize / 2 + 20)
                * 4;
        let got = &frame.rgba[center..center + 3];
        println!("{name}: center pixel {got:?} expected {expected:?}");
        for (channel, want) in expected.iter().enumerate() {
            assert!(
                got[channel].abs_diff(*want) <= 16,
                "{name}: center channel {channel}: expected {want}, got {}",
                got[channel]
            );
        }
    }
}

#[test]
fn fixture_first_frames_have_expected_pixels() {
    for (name, expected) in [
        ("h264_32s.mp4", [0u8, 0, 255]),
        ("hevc_32s.mp4", [5, 0, 252]),
    ] {
        let Some(frame) = first_frame_or_skip(name) else {
            return;
        };
        assert!(frame.pts.abs() < 1e-6, "{name}: first pts {}", frame.pts);
        assert_eq!(frame.width, 320, "{name}: width");
        assert_eq!(frame.height, 240, "{name}: height");
        assert_eq!(
            frame.rgba.len(),
            frame.width as usize * frame.height as usize * 4,
            "{name}: RGBA length"
        );
        assert!(
            frame
                .rgba
                .as_chunks::<4>()
                .0
                .iter()
                .all(|pixel| pixel[3] == 255),
            "{name}: alpha must be opaque"
        );
        assert!(
            frame.rgba.iter().any(|byte| *byte != 0),
            "{name}: rendered frame is all zero"
        );
        // 20 px into the blue block, away from the yellow/blue chroma edge at
        // the exact center of this testsrc2 frame.
        let center =
            ((frame.height as usize / 2) * frame.width as usize + frame.width as usize / 2 + 20)
                * 4;
        let got = &frame.rgba[center..center + 3];
        println!("{name}: center pixel {got:?} expected {expected:?}");
        for (channel, want) in expected.iter().enumerate() {
            assert!(
                got[channel].abs_diff(*want) <= 16,
                "{name}: center channel {channel}: expected {want}, got {}",
                got[channel]
            );
        }
    }
}

#[test]
fn fixture_seek_reports_target_pts_and_clears_queue_at_180_hz() {
    let options = ProbeOptions {
        seconds: 0.5,
        refresh_hz: 180.0,
        seeks: vec![1.5],
    };
    let Some(report) = probe_or_skip("h264_32s.mp4", &options) else {
        return;
    };
    assert_clean("h264 seek", &report);
    assert_eq!(report.seeks.len(), 1);
    let seek = &report.seeks[0];
    assert_eq!(seek.target, 1.5);
    assert!(
        seek.first_video_pts.is_some_and(|pts| pts >= 1.4),
        "first video pts {:?}",
        seek.first_video_pts
    );
    assert!(
        seek.first_audio_pts.is_some_and(|pts| pts >= 1.4),
        "first audio pts {:?}",
        seek.first_audio_pts
    );
    assert!(seek.queue_cleared, "video queue was not cleared");
    assert!(
        seek.generation_after > seek.generation_before,
        "generation did not advance"
    );
    assert_eq!(seek.pre_seek_frames, 0, "pre-seek frame was decoded");
    assert!(seek.selected > 0, "no post-seek frame selected");
    assert_eq!(
        seek.rendered, seek.selected,
        "post-seek render count differs"
    );
    println!(
        "seek: first_video={:?} first_audio={:?} gen={}->{} queue_cleared={} selected={}",
        seek.first_video_pts,
        seek.first_audio_pts,
        seek.generation_before,
        seek.generation_after,
        seek.queue_cleared,
        seek.selected
    );
}
