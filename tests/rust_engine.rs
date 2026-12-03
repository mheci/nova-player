//! Headless local-file playback through the `NOVA_ENGINE=rust` selection.
//! No window, no display, no FFmpeg child process.

use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use nova_player::playback::Playback;
use nova_player::settings::Settings;

fn fixture() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/nova-app-engine/tests/data/h264_aac_720p_10s.mp4")
}

#[cfg(windows)]
fn ffmpeg_processes() -> usize {
    let output = Command::new("tasklist")
        .args(["/FO", "CSV", "/NH"])
        .output()
        .expect("tasklist");
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter(|line| {
            let name = line
                .trim_start_matches('"')
                .split('"')
                .next()
                .unwrap_or_default()
                .to_ascii_lowercase();
            name == "ffmpeg.exe" || name == "ffprobe.exe"
        })
        .count()
}

#[cfg(not(windows))]
fn ffmpeg_processes() -> usize {
    let output = Command::new("ps")
        .args(["-eo", "comm="])
        .output()
        .expect("ps");
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .filter(|line| {
            let name = line.trim().rsplit('/').next().unwrap_or_default();
            name == "ffmpeg" || name == "ffprobe"
        })
        .count()
}

#[test]
fn rust_engine_plays_local_file_without_ffmpeg() {
    std::env::set_var("NOVA_MUTE", "1");
    std::env::set_var("NOVA_ENGINE", "rust");

    let path = fixture();
    assert!(path.is_file(), "missing fixture {}", path.display());
    let before = ffmpeg_processes();
    let mut playback =
        Playback::open(&path, &Settings::default(), None, None).expect("open Rust playback");
    assert_eq!(playback.backend(), "Rust");
    assert!(playback.has_video());
    assert!(playback.has_audio());
    assert!(
        playback.duration() > 9.0,
        "duration from the Rust player: {}",
        playback.duration()
    );
    assert!(
        !playback.info().audio_tracks.is_empty(),
        "audio tracks were not populated"
    );
    assert!(
        playback
            .native()
            .expect("native engine")
            .error_snapshot()
            .is_none(),
        "opening the Rust backend reported an error"
    );

    let deadline = Instant::now() + Duration::from_secs(15);
    let mut frames = 0usize;
    let mut peak = before;
    while frames < 30 && Instant::now() < deadline {
        match playback.try_recv_frame() {
            Some(frame) => {
                assert!(frame.width > 0 && frame.height > 0);
                assert_eq!(
                    frame.bgra.len(),
                    frame.width as usize * frame.height as usize * 4,
                    "frame is not tightly packed BGRA"
                );
                frames += 1;
                if frames.is_multiple_of(10) {
                    peak = peak.max(ffmpeg_processes());
                }
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(frames >= 30, "only {frames} BGRA frames were delivered");

    playback.set_paused(true);
    std::thread::sleep(Duration::from_millis(200));
    let paused = playback.position();
    std::thread::sleep(Duration::from_millis(250));
    let still = playback.position();
    assert!(
        (still - paused).abs() < 0.05,
        "position moved while paused: {paused} -> {still}"
    );

    playback.seek(1.0);
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut seeked = still;
    while Instant::now() < deadline {
        seeked = playback.position();
        if (seeked - 1.0).abs() <= 0.15 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        (seeked - 1.0).abs() <= 0.15,
        "seek did not land at 1 s: {seeked}"
    );

    playback.set_speed(2.0);
    assert_eq!(playback.speed(), 1.0, "the Rust backend must stay at 1x");
    let notice = playback
        .native()
        .expect("native engine")
        .error_snapshot()
        .expect("speed rejection notice");
    assert!(
        notice.contains("1x"),
        "unexpected speed rejection: {notice}"
    );

    let after = ffmpeg_processes();
    assert!(
        after <= before && peak <= before,
        "FFmpeg processes appeared during Rust playback: {before} -> {after} (peak {peak})"
    );
}
