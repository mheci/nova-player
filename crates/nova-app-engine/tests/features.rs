//! Focused integration tests for `nova-app-engine` parity features:
//! - Video-only playback (`ClockMode::MonotonicWall`)
//! - Audio-only multi-codec playback (WAV/PCM + FLAC)
//! - Runtime audio track switching & embedded subtitle extraction
//! - A-B loop & forward frame-stepping
//! - Real-time `DspControls`, `DownmixConfig`, `AudioConfig`/`AudioOutputMode`, and `AudioTelemetry`

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, Once};
use std::time::{Duration, Instant};

use nova_app_engine::{
    AudioConfig, AudioOutputMode, ClockMode, Config, DownmixConfig, Event, LimiterConfig,
    PlayerOptions, RustPlayer, TrackKind,
};
use nova_playback::PlaybackState;

static SERIAL: Mutex<()> = Mutex::new(());
static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn media_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../nova-media/tests/data")
        .join(name)
}

fn app_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn temp_file(ext: &str, bytes: &[u8]) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nova-app-engine-feat-{}-{seq}.{ext}",
        std::process::id()
    ));
    std::fs::write(&path, bytes).expect("write temp fixture");
    path
}

fn build_wav_s16le(sample_rate: u32, channels: u16, frames: usize, freq_hz: f64) -> Vec<u8> {
    let block_align = channels * 2;
    let byte_rate = sample_rate * u32::from(block_align);
    let data_bytes = (frames * usize::from(block_align)) as u32;
    let riff_size = 36 + data_bytes;

    let mut out = Vec::with_capacity(44 + data_bytes as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes());
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for i in 0..frames {
        let t = i as f64 / f64::from(sample_rate);
        let s = ((t * freq_hz * std::f64::consts::TAU).sin() * 0.4 * 32767.0).round() as i16;
        for _ in 0..channels {
            out.extend_from_slice(&s.to_le_bytes());
        }
    }
    out
}

fn flac_crc8(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for &b in data {
        crc ^= b;
        for _ in 0..8 {
            crc = if (crc & 0x80) != 0 {
                (crc << 1) ^ 0x07
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn flac_crc16(data: &[u8]) -> u16 {
    let mut crc = 0u16;
    for &b in data {
        crc ^= u16::from(b) << 8;
        for _ in 0..8 {
            crc = if (crc & 0x8000) != 0 {
                (crc << 1) ^ 0x8005
            } else {
                crc << 1
            };
        }
    }
    crc
}

fn build_flac_mono(blocks: usize) -> Vec<u8> {
    const SAMPLE_RATE: u32 = 44_100;
    const BLOCK_SIZE: usize = 1152;
    let total_samples = (blocks * BLOCK_SIZE) as u64;
    let mut out = Vec::new();
    out.extend_from_slice(b"fLaC");
    out.push(0x80);
    out.extend_from_slice(&[0x00, 0x00, 34]);
    let mut si = [0u8; 34];
    si[0..2].copy_from_slice(&(BLOCK_SIZE as u16).to_be_bytes());
    si[2..4].copy_from_slice(&(BLOCK_SIZE as u16).to_be_bytes());
    let packed: u64 =
        (u64::from(SAMPLE_RATE) << 44) | (15u64 << 36) | (total_samples & 0x0F_FFFF_FFFF);
    si[10..18].copy_from_slice(&packed.to_be_bytes());
    out.extend_from_slice(&si);
    for block_idx in 0..blocks {
        let frame_start = out.len();
        out.push(0xFF);
        out.push(0xF8);
        out.push(0x39);
        out.push(0x08);
        out.push(block_idx as u8);
        out.push(flac_crc8(&out[frame_start..]));
        out.push(0x02);
        for i in 0..BLOCK_SIZE {
            let t = (block_idx * BLOCK_SIZE + i) as f64 / f64::from(SAMPLE_RATE);
            let s = ((t * 440.0 * std::f64::consts::TAU).sin() * 0.4 * 32767.0).round() as i16;
            out.extend_from_slice(&s.to_be_bytes());
        }
        out.extend_from_slice(&flac_crc16(&out[frame_start..]).to_be_bytes());
    }
    out
}

#[test]
fn video_only_stream_plays_on_monotonic_clock_and_reaches_eof() {
    let _serial = serial();
    mute();
    let player = RustPlayer::open(media_fixture("small_b.mp4"), Config::default())
        .expect("open video-only clip");
    assert!(player.is_video_only());
    assert!(!player.is_audio_only());
    assert!(player.is_headless());
    assert_eq!(player.clock_mode(), ClockMode::MonotonicWall);

    let deadline = Instant::now() + Duration::from_secs(4);
    let mut frames = 0usize;
    let mut ended = false;
    while Instant::now() < deadline && !ended {
        while let Ok(event) = player.events().try_recv() {
            match event {
                Event::Ended(_) => ended = true,
                Event::Error(err) => panic!("unexpected video-only error: {err}"),
                _ => {}
            }
        }
        if let Ok(frame) = player.frames().recv_timeout(Duration::from_millis(15)) {
            assert_eq!(
                frame.bgra.len(),
                frame.width as usize * frame.height as usize * 4
            );
            player.frames().recycle(frame);
            frames += 1;
        }
    }
    assert!(
        frames >= 5,
        "expected video frames on video-only clip, got {frames}"
    );
    assert!(ended, "video-only clip did not reach Ended");
    player.shutdown();
}

#[test]
fn audio_only_wav_and_flac_play_to_eof_without_errors() {
    let _serial = serial();
    mute();

    let wav_path = temp_file("wav", &build_wav_s16le(44_100, 2, 16_000, 440.0));
    let flac_path = temp_file("flac", &build_flac_mono(16));

    for (label, path, expected_codec) in [
        ("wav", &wav_path, "pcm_s16le"),
        ("flac", &flac_path, "flac"),
    ] {
        let player = RustPlayer::open(path, Config::default()).expect("open audio-only");
        assert!(player.is_audio_only(), "{label} should be audio-only");
        assert!(!player.is_video_only());
        assert_eq!(player.clock_mode(), ClockMode::AudioMaster);
        let tracks = player.tracks();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].kind, TrackKind::Audio);
        assert_eq!(tracks[0].codec, expected_codec);

        let deadline = Instant::now() + Duration::from_secs(4);
        let mut ended = false;
        while Instant::now() < deadline && !ended {
            while let Ok(event) = player.events().try_recv() {
                match event {
                    Event::Ended(_) => ended = true,
                    Event::Error(err) => panic!("{label} playback error: {err}"),
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(ended, "{label} audio-only file did not reach Ended");
        assert_eq!(player.stats().frames_sent, 0);
        player.shutdown();
    }

    let _ = std::fs::remove_file(&wav_path);
    let _ = std::fs::remove_file(&flac_path);
}

#[test]
fn runtime_audio_track_switch_and_embedded_subtitle_extraction_work() {
    let _serial = serial();
    mute();
    let player = RustPlayer::open(media_fixture("multi_audio_720p.mp4"), Config::default())
        .expect("open multi-track clip");

    let audio_tracks: Vec<_> = player
        .tracks()
        .into_iter()
        .filter(|t| t.kind == TrackKind::Audio)
        .collect();
    let sub_tracks: Vec<_> = player
        .tracks()
        .into_iter()
        .filter(|t| t.kind == TrackKind::Subtitle)
        .collect();
    assert_eq!(audio_tracks.len(), 2);
    assert_eq!(sub_tracks.len(), 2);

    // Switch from stereo track to 8ch track at runtime (DspAudioSource adapts channels cleanly).
    player
        .select_audio_track(Some(audio_tracks[1].id))
        .expect("switch to surround track");
    assert_eq!(player.selected_audio_track(), Some(audio_tracks[1].id));

    // Disable audio at runtime -> switches cleanly to MonotonicWall clock.
    player.select_audio_track(None).expect("disable audio");
    assert_eq!(player.selected_audio_track(), None);
    assert_eq!(player.clock_mode(), ClockMode::MonotonicWall);

    // Re-enable first track.
    player
        .select_audio_track(Some(audio_tracks[0].id))
        .expect("re-enable stereo track");
    assert_eq!(player.clock_mode(), ClockMode::AudioMaster);

    // Embedded subtitle selection & pure-Rust extraction.
    player
        .select_subtitle_track(Some(sub_tracks[1].id))
        .expect("select spanish subtitle");
    assert_eq!(player.selected_subtitle_track(), Some(sub_tracks[1].id));
    let sub = player
        .extract_subtitle_track(sub_tracks[1].id)
        .expect("extract spanish subtitle");
    assert_eq!(sub.cues.len(), 3);
    assert_eq!(sub.cues[0].text, "Primer subtítulo");

    let all_subs = player.extract_subtitles().expect("extract all subtitles");
    assert_eq!(all_subs.len(), 2);

    // Wait briefly and verify zero worker errors across all runtime switches.
    std::thread::sleep(Duration::from_millis(120));
    while let Ok(event) = player.events().try_recv() {
        if let Event::Error(err) = event {
            panic!("worker error during track/subtitle switches: {err}");
        }
    }
    player.shutdown();
}

#[test]
fn ab_loop_wraps_playback_and_step_frame_forward_pauses_and_advances() {
    let _serial = serial();
    mute();

    // 1. Forward frame-stepping while paused on small_b.mp4.
    let player = RustPlayer::open(
        media_fixture("small_b.mp4"),
        Config {
            start_paused: true,
            ..Config::default()
        },
    )
    .expect("open paused clip");

    let mut stepped_pts = Vec::new();
    for _ in 0..5 {
        player.step_frame_forward().expect("step frame forward");
        let frame = player
            .frames()
            .recv_timeout(Duration::from_secs(2))
            .expect("stepped BGRA frame");
        stepped_pts.push(frame.pts);
        player.frames().recycle(frame);
    }
    for pair in stepped_pts.windows(2) {
        assert!(
            pair[1] > pair[0],
            "frame-step did not advance strictly: {} -> {}",
            pair[0],
            pair[1]
        );
    }

    // 2. A-B loop validation & wrapping while playing.
    assert!(player.set_ab_loop(0.5, 0.2).is_err());
    let ab = player.set_ab_loop(0.1, 0.35).expect("set A-B loop");
    assert_eq!(player.ab_loop(), Some(ab));
    player
        .commands()
        .send(nova_app_engine::Command::Play)
        .unwrap();

    // Run for ~700 ms (longer than the 0.25s loop window, shorter than full 1s EOF
    // only if it actually wraps and never finishes).
    let deadline = Instant::now() + Duration::from_millis(750);
    let mut saw_state_paused_or_ended = false;
    let mut positions = Vec::new();
    while Instant::now() < deadline {
        while let Ok(event) = player.events().try_recv() {
            match event {
                Event::Position(pos, _) => positions.push(pos),
                Event::Ended(_) => saw_state_paused_or_ended = true,
                Event::State(PlaybackState::Ended) => saw_state_paused_or_ended = true,
                _ => {}
            }
        }
        if let Ok(frame) = player.frames().try_recv() {
            player.frames().recycle(frame);
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(
        !saw_state_paused_or_ended,
        "A-B loop ended instead of wrapping"
    );
    assert!(
        positions.iter().all(|&p| p < 0.75),
        "position escaped A-B loop: {positions:?}"
    );

    player.clear_ab_loop();
    assert_eq!(player.ab_loop(), None);
    player.shutdown();
}

#[test]
fn dsp_controls_wasapi_config_and_audio_telemetry_forward_cleanly() {
    let _serial = serial();
    mute();
    let options = PlayerOptions {
        audio_config: AudioConfig::default().with_mode(AudioOutputMode::WasapiExclusive),
        downmix: DownmixConfig {
            lfe_mix: 0.25,
            dialogue_boost_db: 2.0,
            normalize: true,
            ..DownmixConfig::itu_bs775()
        },
    };
    let player = RustPlayer::open_with_options(
        app_fixture("h264_aac_720p_3s.mp4"),
        Config::default(),
        options,
    )
    .expect("open with options");

    assert_eq!(player.audio_config().mode, AudioOutputMode::WasapiExclusive);
    assert!((player.downmix_config().lfe_mix - 0.25).abs() < 1e-6);

    let initial = player.audio_telemetry();
    assert_eq!(initial.requested_mode, AudioOutputMode::WasapiExclusive);
    assert!(initial.sample_rate > 0);
    assert!(initial.channels > 0);
    // Protective soft-knee limiter is enabled by default; explicit bypass flips telemetry live.
    assert!(!initial.dsp_bypassed);
    let dsp = player.dsp_controls();
    dsp.set_bypass(true);
    assert!(player.audio_telemetry().dsp_bypassed);
    dsp.set_bypass(false);

    // Mutate lock-free DSP controls: 10-band EQ + ReplayGain + limiter + A/V delay.
    dsp.set_eq_enabled(true);
    dsp.set_eq_band_gain_db(0, 4.5);
    dsp.set_replay_gain(-3.0, 0.95);
    dsp.set_limiter(LimiterConfig {
        enabled: true,
        threshold_db: -1.0,
        knee_db: 6.0,
        release_ms: 40.0,
        ..LimiterConfig::default()
    });
    dsp.set_delay_ms(15.0);

    let updated = player.audio_telemetry();
    assert!(
        !updated.dsp_bypassed,
        "enabling EQ/ReplayGain/delay must clear dsp_bypassed in telemetry"
    );

    player.set_downmix_config(DownmixConfig::itu_bs775());
    assert_eq!(player.downmix_config().lfe_mix, 0.0);

    std::thread::sleep(Duration::from_millis(120));
    player.shutdown();
}
