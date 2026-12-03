//! Headless local-file playback through the default Rust selection. No window,
//! no display, and no FFmpeg child process for supported local files.

use std::path::PathBuf;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use nova_player::engine::{Engine, EngineConfig};
use nova_player::playback::{self, Playback};
use nova_player::settings::Settings;

/// Environment variables are process-global; real-file tests run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|error| error.into_inner())
}

fn default_env() {
    std::env::set_var("NOVA_MUTE", "1");
    std::env::remove_var("NOVA_ENGINE");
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
fn default_local_playback_uses_rust_without_ffmpeg() {
    let _serial = serial();
    default_env();

    let path = fixture("h264_aac_720p_10s.mp4");
    assert!(path.is_file(), "missing fixture {}", path.display());
    assert!(
        playback::probe_duration(&path, &Settings::default()) > 9.0,
        "Rust demuxer did not report the resume duration"
    );
    assert!(
        !playback::resume_allowed(&path, 9.5, &Settings::default()),
        "a near-EOF resume position must be rejected"
    );

    let before = ffmpeg_processes();
    assert!(
        playback::backend_label().contains("Rust"),
        "backend label must reflect the default local backend: {}",
        playback::backend_label()
    );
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
    let _serial = serial();
    default_env();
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
    let _serial = serial();
    default_env();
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
fn chaptered_local_file_reports_and_seeks_chapters_on_rust() {
    let _serial = serial();
    default_env();
    let path = fixture("h264_aac_720p_3s_chapters.mp4");
    let mut playback = Playback::open(&path, &Settings::default(), None, None)
        .expect("open chaptered Rust playback");
    assert_eq!(playback.backend(), "Rust");
    let chapters = playback
        .native()
        .expect("native engine")
        .chapters()
        .to_vec();
    assert_eq!(chapters.len(), 2, "chapters were silently dropped");
    assert_eq!(chapters[0].start, 0.0);
    assert!((chapters[1].start - 1.5).abs() < 0.01);
    assert_eq!(chapters[0].title.as_deref(), Some("One"));
    assert_eq!(chapters[1].title.as_deref(), Some("Two"));

    playback.seek(chapters[1].start);
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        let position = playback.position();
        if (position - 1.5).abs() <= 0.15 {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        (playback.position() - 1.5).abs() <= 0.15,
        "chapter seek did not land at 1.5 s: {}",
        playback.position()
    );
    assert_eq!(playback.native().unwrap().chapter_state().current, Some(1));
}

#[test]
fn two_x_chaptered_session_uses_the_effective_ffmpeg_backend() {
    let _serial = serial();
    default_env();
    if !playback::native_available() {
        eprintln!("skipping 2x chaptered check: FFmpeg/ffprobe unavailable");
        return;
    }
    let path = fixture("h264_aac_720p_3s_chapters.mp4");
    let settings = Settings {
        speed: 2.0,
        ..Settings::default()
    };
    assert!(
        playback::probe_duration(&path, &settings) > 2.5,
        "effective-backend duration probe failed for a 2x chaptered session"
    );
    let playback =
        Playback::open(&path, &settings, None, None).expect("open 2x chaptered playback on FFmpeg");
    assert_eq!(
        playback.backend(),
        "FFmpeg",
        "a 2x chaptered session must use the effective FFmpeg backend"
    );
}

#[test]
fn ffmpeg_serves_forced_speed_gap_and_audio_disabled_sessions() {
    let _serial = serial();
    default_env();
    if !playback::native_available() {
        eprintln!("skipping FFmpeg selection checks: FFmpeg/ffprobe unavailable");
        return;
    }
    let path = fixture("h264_aac_720p_3s.mp4");

    std::env::set_var("NOVA_ENGINE", "ffmpeg");
    assert!(playback::backend_label().contains("FFmpeg"));
    let forced = Playback::open(&path, &Settings::default(), None, None)
        .expect("open forced-FFmpeg local playback");
    assert_eq!(forced.backend(), "FFmpeg");
    drop(forced);

    default_env();
    let settings = Settings {
        speed: 2.0,
        ..Settings::default()
    };
    let speed = Playback::open(&path, &settings, None, None)
        .expect("open speed-2x local playback on FFmpeg");
    assert_eq!(
        speed.backend(),
        "FFmpeg",
        "speed != 1x is a named Rust gap and must route to FFmpeg"
    );
    assert_eq!(speed.speed(), 2.0);
    drop(speed);

    let audio_off = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open audio-disabled local playback on FFmpeg");
    assert_eq!(
        audio_off.backend_label(),
        "FFmpeg",
        "audio-disabled playback is a named Rust gap and must route to FFmpeg"
    );
}

#[test]
fn local_rust_open_failure_returns_the_rust_error_unless_auto() {
    let _serial = serial();
    default_env();
    let missing = std::env::temp_dir().join("nova-missing-rust-open.mp4");
    let _ = std::fs::remove_file(&missing);

    let error = Playback::open(&missing, &Settings::default(), None, None)
        .err()
        .expect("a missing local file must fail on the default Rust path");
    assert!(
        error.contains("Rust engine could not open"),
        "default must return the Rust error, got: {error}"
    );

    std::env::set_var("NOVA_ENGINE", "auto");
    let error = Playback::open(&missing, &Settings::default(), None, None)
        .err()
        .expect("a missing local file still fails after the fallback");
    let lower = error.to_ascii_lowercase();
    assert!(
        lower.contains("ffprobe") || lower.contains("ffmpeg"),
        "NOVA_ENGINE=auto must return an FFmpeg-path error, got: {error}"
    );
    default_env();
}

#[test]
fn rust_resume_guard_uses_the_container_duration() {
    let _serial = serial();
    default_env();
    let path = fixture("h264_aac_720p_10s.mp4");
    assert!(
        playback::probe_duration(&path, &Settings::default()) > 9.0,
        "probe_duration returned 0 for a Rust-selected file"
    );
    assert!(!playback::resume_allowed(&path, 9.5, &Settings::default()));
    assert!(!playback::resume_allowed(&path, 4.0, &Settings::default()));
}
