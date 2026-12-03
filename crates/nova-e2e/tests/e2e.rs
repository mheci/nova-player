use nova_e2e::{run_probe, ProbeError};
use nova_render::gpu::RenderError;
use std::path::PathBuf;
use std::sync::Once;

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// A 3 s clip with audio, or a skip when the machine has no GPU adapter.
fn probe_or_skip(name: &str) -> Option<nova_e2e::ProbeReport> {
    mute();
    let path = fixture(name);
    match run_probe(path.to_str().expect("fixture path is UTF-8"), 3.0) {
        Ok(report) => Some(report),
        Err(ProbeError::Render(RenderError::NoAdapter)) => {
            eprintln!("SKIP: no GPU adapter available for {name}");
            None
        }
        Err(error) => panic!("{name}: {error}"),
    }
}

fn assert_clean(name: &str, report: &nova_e2e::ProbeReport) {
    assert_eq!(report.errors, 0, "{name}: errors");
    assert!(report.video_frames > 0, "{name}: no video decoded");
    assert!(report.audio_blocks > 0, "{name}: no audio decoded");
    assert!(report.selected_frames > 0, "{name}: no frame selected");
    assert!(
        report.media_time > 0.0,
        "{name}: media time did not advance"
    );
    assert_eq!(
        report.rgba_len,
        report.width as usize * report.height as usize * 4,
        "{name}: RGBA length"
    );
    println!(
        "{name}: media_time={:.3}s video={} audio_blocks={} selected={} rgba={}x{}x{}",
        report.media_time,
        report.video_frames,
        report.audio_blocks,
        report.selected_frames,
        report.width,
        report.height,
        report.rgba_len,
    );
}

#[test]
fn real_h264_three_seconds_decodes_plays_and_renders() {
    let Some(report) = probe_or_skip("h264_3s.mp4") else {
        return;
    };
    assert_clean("h264", &report);
}

#[test]
fn real_hevc_three_seconds_decodes_plays_and_renders() {
    let Some(report) = probe_or_skip("hevc_3s.mp4") else {
        return;
    };
    assert_clean("hevc", &report);
}
