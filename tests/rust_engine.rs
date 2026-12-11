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
    assert!(
        playback::apply_speed(&mut playback, &mut settings, 2.0).is_none(),
        "2x is inside the Rust tempo range"
    );
    assert_eq!(settings.speed, 2.0, "host persisted the applied speed");
    assert_eq!(playback.speed(), 2.0, "the Rust backend must honor 2x");
    let notice = playback::apply_speed(&mut playback, &mut settings, 4.0)
        .expect("out-of-range speed notice for the Rust backend");
    assert!(notice.contains("0.5x-2x"), "{notice}");
    assert_eq!(settings.speed, 2.0, "out-of-range speed must clamp");
    assert_eq!(playback.speed(), 2.0);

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
fn two_x_chaptered_session_stays_on_the_rust_backend() {
    let _serial = serial();
    default_env();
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
        Playback::open(&path, &settings, None, None).expect("open 2x chaptered Rust playback");
    assert_eq!(
        playback.backend(),
        "Rust",
        "the Rust engine now serves local 2x sessions"
    );
    assert_eq!(playback.speed(), 2.0);
}

#[test]
fn forced_ffmpeg_and_audio_disabled_rust_sessions_route_correctly() {
    let _serial = serial();
    default_env();
    let path = fixture("h264_aac_720p_3s.mp4");

    // Audio-disabled local playback now runs natively on Rust without FFmpeg.
    let before = ffmpeg_processes();
    let audio_off = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: false,
        },
    )
    .expect("open audio-disabled local playback on Rust");
    assert_eq!(audio_off.backend_label(), "Rust");
    assert!(audio_off.info.has_video);
    assert!(!audio_off.info.has_audio);
    assert_eq!(
        audio_off.clock_mode(),
        Some(nova_app_engine::ClockMode::MonotonicWall)
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_frame = false;
    while Instant::now() < deadline {
        if let Some(frame) = audio_off.try_recv_frame() {
            assert!(frame.width > 0 && frame.height > 0);
            audio_off.recycle_frame(frame);
            got_frame = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        got_frame,
        "audio-disabled Rust playback delivered no frames"
    );
    assert!(
        ffmpeg_processes() <= before,
        "FFmpeg spawned during audio-disabled Rust playback"
    );
    drop(audio_off);

    if !playback::native_available() {
        eprintln!("skipping forced-FFmpeg check: FFmpeg/ffprobe unavailable");
        return;
    }
    std::env::set_var("NOVA_ENGINE", "ffmpeg");
    assert!(playback::backend_label().contains("FFmpeg"));
    let forced = Playback::open(&path, &Settings::default(), None, None)
        .expect("open forced-FFmpeg local playback");
    assert_eq!(forced.backend(), "FFmpeg");
    drop(forced);
    default_env();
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

#[test]
fn rust_engine_supports_track_switching_embedded_subtitles_ab_loop_frame_step_and_dsp() {
    let _serial = serial();
    default_env();
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("crates/nova-media/tests/data/multi_audio_720p.mp4");
    assert!(path.is_file(), "missing multi_audio_720p.mp4");

    let before = ffmpeg_processes();
    let mut engine = Engine::open(
        &path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    )
    .expect("open multi-track clip on Rust");
    assert_eq!(engine.backend_label(), "Rust");
    assert_eq!(engine.audio_tracks().len(), 2);
    assert_eq!(engine.subtitle_tracks().len(), 2);

    // Runtime audio track switch on Rust without FFmpeg.
    let second_audio = engine.audio_tracks()[1].index;
    engine
        .select_audio_track(nova_player::engine::TrackSelection::Stream(second_audio))
        .expect("select second audio track on Rust");
    assert_eq!(
        engine.selected_audio_track(),
        nova_player::engine::TrackSelection::Stream(second_audio)
    );

    // Pure-Rust embedded subtitle extraction directly on Engine (zero FFmpeg).
    let first_sub = engine.subtitle_tracks()[0].index;
    engine
        .select_subtitle_track(nova_player::engine::TrackSelection::Stream(first_sub))
        .expect("select embedded subtitle track on Rust");
    let sub_path = engine
        .subtitle_asset_path()
        .expect("pure-Rust subtitle extraction did not produce an asset path");
    let content = std::fs::read_to_string(sub_path).expect("read extracted SRT");
    assert!(
        content.contains("First English cue"),
        "unexpected SRT: {content}"
    );
    drop(engine);

    // A-B loop, forward frame-step, DSP controls, and telemetry on Rust Engine.
    let mut engine2 = Engine::open(
        &fixture("h264_aac_720p_3s.mp4"),
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    )
    .expect("open 3s clip on Rust");
    let ab = engine2.set_ab_loop(0.2, 1.0).expect("set A-B loop");
    assert_eq!(engine2.ab_loop(), Some(ab));
    engine2.clear_ab_loop();
    assert_eq!(engine2.ab_loop(), None);

    let dsp = engine2.dsp_controls().expect("DSP controls on Rust");
    dsp.set_eq_enabled(true);
    dsp.set_eq_band_gain_db(2, 3.0);
    let telemetry = engine2.audio_telemetry().expect("audio telemetry on Rust");
    assert!(!telemetry.dsp_bypassed);

    engine2.step_frame_forward().expect("step frame forward");
    assert!(
        ffmpeg_processes() <= before,
        "FFmpeg spawned during pure-Rust track/subtitle/DSP/frame-step operations"
    );
}

#[test]
fn video_only_and_audio_only_wav_files_play_on_rust_without_ffmpeg() {
    let _serial = serial();
    default_env();
    let before = ffmpeg_processes();

    // 1. Video-only MP4 plays on Rust with MonotonicWall clock.
    let video_only =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("crates/nova-media/tests/data/small_b.mp4");
    let engine = Engine::open(
        &video_only,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    )
    .expect("open video-only clip on Rust");
    assert_eq!(engine.backend_label(), "Rust");
    assert!(engine.info.has_video);
    assert!(!engine.info.has_audio);
    assert_eq!(
        engine.clock_mode(),
        Some(nova_app_engine::ClockMode::MonotonicWall)
    );
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut got_frame = false;
    while Instant::now() < deadline {
        if let Some(frame) = engine.try_recv_frame() {
            engine.recycle_frame(frame);
            got_frame = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_frame, "video-only Rust playback delivered no frames");
    drop(engine);

    // 2. Audio-only WAV (PCM S16LE) plays on Rust without FFmpeg.
    let sample_rate: u32 = 44_100;
    let frames: usize = 22_050;
    let data_bytes = (frames * 4) as u32;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16u32.to_le_bytes());
    wav.extend_from_slice(&1u16.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes());
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&(sample_rate * 4).to_le_bytes());
    wav.extend_from_slice(&4u16.to_le_bytes());
    wav.extend_from_slice(&16u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let s = (((i as f64 / f64::from(sample_rate)) * 440.0 * std::f64::consts::TAU).sin()
            * 0.4
            * 32767.0)
            .round() as i16;
        wav.extend_from_slice(&s.to_le_bytes());
        wav.extend_from_slice(&s.to_le_bytes());
    }
    let wav_path = std::env::temp_dir().join(format!(
        "nova-rust-engine-audio-only-{}.wav",
        std::process::id()
    ));
    std::fs::write(&wav_path, &wav).expect("write temp wav");
    let audio_only = Engine::open(
        &wav_path,
        EngineConfig {
            hwdec: false,
            video: true,
            audio: true,
        },
    )
    .expect("open audio-only WAV on Rust");
    assert_eq!(audio_only.backend_label(), "Rust");
    assert!(!audio_only.info.has_video);
    assert!(audio_only.info.has_audio);
    assert_eq!(audio_only.info.audio_codec, "pcm_s16le");
    assert_eq!(
        audio_only.clock_mode(),
        Some(nova_app_engine::ClockMode::AudioMaster)
    );
    drop(audio_only);
    let _ = std::fs::remove_file(&wav_path);

    assert!(
        ffmpeg_processes() <= before,
        "FFmpeg spawned during video-only / audio-only Rust playback"
    );
}

#[test]
fn engine_pure_rust_http_streaming_probing_and_auto_profiles() {
    use std::io::{BufRead, BufReader, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    let _serial = serial();
    default_env();

    let path = fixture("h264_aac_720p_3s.mp4");
    let before = ffmpeg_processes();

    // 1. Pure-Rust probe_rust_media_info without spawning ffprobe.
    let probed = Engine::probe_rust_media_info(&path).expect("probe_rust_media_info");
    assert_eq!(probed.container_format, "mp4");
    assert!(probed.duration_seconds.unwrap_or(0.0) > 2.0);
    assert_eq!(probed.video_streams.len(), 1);
    assert_eq!(probed.video_streams[0].width, Some(1280));
    assert_eq!(probed.video_streams[0].height, Some(720));

    // 2. Local loopback HTTP range stream opens natively on Rust without FFmpeg.
    let data = Arc::new(std::fs::read(&path).expect("read fixture"));
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind loopback");
    listener.set_nonblocking(true).expect("nonblocking");
    let addr = listener.local_addr().expect("addr");
    let stop = Arc::new(AtomicBool::new(false));
    let stop_flag = Arc::clone(&stop);
    let served = Arc::clone(&data);
    let server_thread = std::thread::spawn(move || {
        while !stop_flag.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    let _ = stream.set_nonblocking(false);
                    let served = Arc::clone(&served);
                    std::thread::spawn(move || {
                        let Ok(clone) = stream.try_clone() else {
                            return;
                        };
                        let mut reader = BufReader::new(clone);
                        let mut first = String::new();
                        if reader.read_line(&mut first).unwrap_or(0) == 0 {
                            return;
                        }
                        let method = first.split_whitespace().next().unwrap_or("GET");
                        let mut range = None;
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                break;
                            }
                            let trimmed = line.trim();
                            if trimmed.is_empty() {
                                break;
                            }
                            if let Some((k, v)) = trimmed.split_once(':') {
                                if k.eq_ignore_ascii_case("range") {
                                    range = Some(v.trim().to_owned());
                                }
                            }
                        }
                        if method == "HEAD" {
                            let resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\nConnection: close\r\n\r\n",
                                served.len()
                            );
                            let _ = stream.write_all(resp.as_bytes());
                            return;
                        }
                        if let Some(r) =
                            range.and_then(|v| v.strip_prefix("bytes=").map(str::to_owned))
                        {
                            if let Some((s, e)) = r.split_once('-') {
                                if let Ok(start) = s.trim().parse::<usize>() {
                                    let end = e
                                        .trim()
                                        .parse::<usize>()
                                        .unwrap_or_else(|_| served.len().saturating_sub(1))
                                        .min(served.len().saturating_sub(1));
                                    if start < served.len() && start <= end {
                                        let slice = &served[start..=end];
                                        let hdr = format!(
                                            "HTTP/1.1 206 Partial Content\r\nContent-Range: bytes {start}-{end}/{}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                            served.len(),
                                            slice.len()
                                        );
                                        let _ = stream.write_all(hdr.as_bytes());
                                        let _ = stream.write_all(slice);
                                        return;
                                    }
                                }
                            }
                        }
                        let hdr = format!(
                            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                            served.len()
                        );
                        let _ = stream.write_all(hdr.as_bytes());
                        let _ = stream.write_all(&served);
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break,
            }
        }
    });

    let url = format!("http://{addr}/private/movie.mp4?token=TOP_SECRET_ENGINE");
    let mut engine = Engine::open_url(&url, EngineConfig::default()).expect("Engine::open_url");
    assert_eq!(engine.backend_label(), "Rust");
    assert!(engine.info.has_video);
    assert!(
        !engine
            .info
            .title
            .as_deref()
            .unwrap_or_default()
            .contains("TOP_SECRET_ENGINE"),
        "remote title leaked query token: {:?}",
        engine.info.title
    );

    // Auto-profile & display-sync hooks work cleanly on Engine.
    let profile_engine = nova_app_engine::AutoProfileEngine::with_builtins();
    assert!(engine.evaluate_auto_profiles(&profile_engine).is_some());
    engine.set_display_sync(nova_app_engine::DisplaySyncConfig::hz(120));
    assert!(engine.display_sync().enabled);

    let deadline = Instant::now() + Duration::from_secs(6);
    let mut got_frame = false;
    while Instant::now() < deadline {
        if let Some(frame) = engine.try_recv_frame() {
            engine.recycle_frame(frame);
            got_frame = true;
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(got_frame, "Engine::open_url delivered no BGRA frames");
    drop(engine);

    stop.store(true, Ordering::Relaxed);
    let _ = server_thread.join();

    // 3. URL credential redaction on Engine::open_url error.
    let bad_err = Engine::open_url(
        "https://bob:SECRET_PW@127.0.0.1:1/vault/secret.mp4?auth=TOKEN123",
        EngineConfig::default(),
    )
    .err()
    .expect("bad URL must fail");
    for forbidden in ["bob", "SECRET_PW", "/vault/", "secret.mp4", "TOKEN123"] {
        assert!(
            !bad_err.contains(forbidden),
            "Engine::open_url error leaked {forbidden:?}: {bad_err}"
        );
    }

    assert!(
        ffmpeg_processes() <= before,
        "FFmpeg spawned during pure-Rust HTTP streaming/probing"
    );
}
