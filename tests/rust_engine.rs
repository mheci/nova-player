//! Headless local-file playback through the `NOVA_ENGINE=rust` selection.
//! No window, no display, no FFmpeg child process.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Once;
use std::time::{Duration, Instant};

use nova_player::engine::{Engine, EngineConfig};
use nova_player::playback::{self, Playback};
use nova_player::settings::Settings;

fn rust_env() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        std::env::set_var("NOVA_MUTE", "1");
        std::env::set_var("NOVA_ENGINE", "rust");
    });
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/nova-app-engine/tests/data")
        .join(name)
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
    rust_env();

    let path = fixture("h264_aac_720p_10s.mp4");
    assert!(path.is_file(), "missing fixture {}", path.display());
    assert!(
        playback::probe_duration(&path) > 9.0,
        "Rust demuxer did not report the resume duration"
    );
    assert!(
        !playback::resume_allowed(&path, 9.5),
        "a near-EOF resume position must be rejected"
    );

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
    let smoothing = playback
        .take_notice()
        .expect("motion smoothing notice for the Rust backend");
    assert!(smoothing.contains("smoothing"), "{smoothing}");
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
                playback.recycle_frame(frame);
                frames += 1;
                if frames.is_multiple_of(10) {
                    peak = peak.max(ffmpeg_processes());
                }
            }
            None => std::thread::sleep(Duration::from_millis(5)),
        }
    }
    assert!(frames >= 30, "only {frames} BGRA frames were delivered");
    let pool = playback
        .frame_pool_stats()
        .expect("Rust frame pool accounting");
    assert!(
        pool.recycles >= 30,
        "pool did not see recycled frames: {pool:?}"
    );
    assert!(
        pool.allocations <= 16,
        "pool allocated a buffer per frame instead of recycling: {pool:?}"
    );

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

    let mut settings = Settings::default();
    let notice = playback::apply_speed(&mut playback, &mut settings, 2.0)
        .expect("host speed notice for the Rust backend");
    assert!(notice.contains("speed"), "{notice}");
    assert_eq!(settings.speed, 1.0, "host persisted the rejected speed");
    assert_eq!(playback.speed(), 1.0, "the Rust backend must stay at 1x");
    assert!(
        playback
            .take_notice()
            .is_some_and(|notice| notice.contains("speed")),
        "engine speed notice missing"
    );

    let after = ffmpeg_processes();
    assert!(
        after <= before && peak <= before,
        "FFmpeg processes appeared during Rust playback: {before} -> {after} (peak {peak})"
    );
}

#[test]
fn seek_back_after_eof_rebases_position_and_delivers_frames() {
    rust_env();
    let path = fixture("h264_aac_720p_3s.mp4");
    let mut playback =
        Playback::open(&path, &Settings::default(), None, None).expect("open Rust playback");

    let deadline = Instant::now() + Duration::from_secs(8);
    while Instant::now() < deadline && !playback.eof_reached() {
        if let Some(frame) = playback.try_recv_frame() {
            playback.recycle_frame(frame);
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(playback.eof_reached(), "fixture never reached EOF");
    assert!(
        (playback.position() - playback.duration()).abs() < 0.2,
        "EOF position {} vs duration {}",
        playback.position(),
        playback.duration()
    );

    playback.seek(1.0);
    assert!(
        !playback.eof_reached(),
        "EOF stayed sticky after seeking back"
    );
    let mut frames = 0;
    let deadline = Instant::now() + Duration::from_secs(3);
    while frames < 3 && Instant::now() < deadline {
        if let Some(frame) = playback.try_recv_frame() {
            playback.recycle_frame(frame);
            frames += 1;
        } else {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    assert!(frames >= 3, "no frames after seek-back: {frames}");
    assert!(
        (1.0..3.0).contains(&playback.position()),
        "post-seek position {}",
        playback.position()
    );
    assert!(!playback.eof_reached());
}

#[test]
fn rust_engine_forwards_video_disabled_config() {
    rust_env();
    let path = fixture("h264_aac_720p_3s.mp4");
    let engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: false,
            audio: true,
        },
    )
    .expect("open video-disabled Rust playback");
    assert_eq!(engine.backend_label(), "Rust");
    assert!(!engine.info.has_video);
    assert!(engine.info.has_audio);
    std::thread::sleep(Duration::from_millis(100));
    assert_eq!(engine.frames_sent(), 0, "video-disabled sent frames");
}

#[test]
fn rust_resume_guard_uses_the_container_duration() {
    rust_env();
    let path = fixture("h264_aac_720p_10s.mp4");
    assert!(
        playback::probe_duration(&path) > 9.0,
        "probe_duration returned 0 for a Rust-selected file"
    );
    assert!(!playback::resume_allowed(&path, 9.5));
    assert!(!playback::resume_allowed(&path, 4.0));
}
