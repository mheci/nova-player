//! Integration tests for video-only playback, audio-disabled playback
//! (monotonic wall-clock fallback), audio-only playback (WAV/PCM + FLAC + M4A),
//! runtime audio track switching with WSOLA tempo active, A-B loop, and
//! forward frame-stepping.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Once;
use std::time::{Duration, Instant};

use nova_media_playback::{
    AdapterError, ClockMode, MediaOpenOptions, MediaPlaybackSession, MediaSource, MonotonicClock,
};
use nova_playback::{AudioSource, PlaybackCore};

static TEMP_SEQ: AtomicU64 = AtomicU64::new(0);

fn mute() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| std::env::set_var("NOVA_MUTE", "1"));
}

fn media_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../nova-media/tests/data")
        .join(name)
}

fn playback_fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

fn temp_file(ext: &str, bytes: &[u8]) -> PathBuf {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let path = std::env::temp_dir().join(format!(
        "nova-media-playback-feat-{}-{seq}.{ext}",
        std::process::id()
    ));
    std::fs::write(&path, bytes).expect("write temp audio file");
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
fn monotonic_clock_advances_pauses_scales_and_seeks() {
    let t0 = Instant::now();
    let mut clock = MonotonicClock::at_instant(t0, 1.0, false);
    assert!(!clock.is_paused());
    assert!((clock.at(t0 + Duration::from_millis(500)) - 1.5).abs() < 1e-6);

    clock.set_speed(t0 + Duration::from_millis(500), 2.0);
    assert!((clock.at(t0 + Duration::from_millis(750)) - 2.0).abs() < 1e-6);

    clock.pause(t0 + Duration::from_millis(750));
    assert!(clock.is_paused());
    assert!((clock.at(t0 + Duration::from_secs(5)) - 2.0).abs() < 1e-6);

    clock.play(t0 + Duration::from_secs(5));
    assert!((clock.at(t0 + Duration::from_secs(6)) - 4.0).abs() < 1e-6);

    clock.seek(t0 + Duration::from_secs(6), 0.25);
    assert!((clock.at(t0 + Duration::from_secs(6)) - 0.25).abs() < 1e-6);
}

#[test]
fn video_only_stream_plays_with_monotonic_and_silent_clock_fallback() {
    mute();
    let path = media_fixture("small_b.mp4");

    // 1. PlaybackCore with silent-clock fallback plays through instead of ending at t=0.
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    assert!(media.is_video_only());
    assert!(!media.is_audio_only());
    assert_eq!(media.clock_mode(), ClockMode::MonotonicWall);

    let mut core = PlaybackCore::headless(
        Box::new(media.audio()) as Box<dyn AudioSource>,
        Duration::from_millis(16),
    )
    .unwrap();
    let mut video = media.video();
    let mut presented = 0usize;
    for _ in 0..20 {
        let report = core.run_for(Duration::from_millis(16)).unwrap();
        let max_pts = core.media_time() + 0.05;
        video.push_until(&mut core, max_pts);
        if core.next_video_frame(Instant::now()).is_some() {
            presented += 1;
        }
        assert!(
            !report.eof,
            "video-only 1.0s clip hit EOF prematurely at {:.3}s",
            core.media_time()
        );
    }
    assert!(
        core.media_time() >= 0.25,
        "clock did not advance: {}",
        core.media_time()
    );
    assert!(
        presented > 0,
        "no video frames presented on video-only clip"
    );

    // 2. MediaPlaybackSession drives video-only playback purely from monotonic wall clock.
    let mut session = MediaPlaybackSession::open(path.to_str().unwrap()).unwrap();
    assert_eq!(session.clock_mode(), ClockMode::MonotonicWall);
    let t0 = Instant::now();
    session.seek_at(t0, 0.0);
    let mut pts_seen = Vec::new();
    for step in 0..10 {
        let now = t0 + Duration::from_millis(step * 40);
        if let Some(frame) = session.poll_video_frame(now).unwrap() {
            pts_seen.push(frame.pts);
        }
    }
    assert!(
        pts_seen.len() >= 5,
        "expected frames from monotonic poll, got {pts_seen:?}"
    );
    for pair in pts_seen.windows(2) {
        assert!(pair[1] >= pair[0] - 1e-4);
    }
}

#[test]
fn audio_disabled_playback_runs_without_decoding_audio_and_toggles_cleanly() {
    mute();
    let path = media_fixture("multi_audio_720p.mp4");
    let media =
        MediaSource::open_with_options(path.to_str().unwrap(), MediaOpenOptions::audio_disabled())
            .unwrap();
    assert!(!media.is_audio_enabled());
    assert_eq!(media.clock_mode(), ClockMode::MonotonicWall);
    assert_eq!(media.selected_audio_track(), None);
    assert_eq!(media.stats().audio_blocks, 0);

    let mut audio = media.audio();
    let mut video = media.video();
    let mut buf = vec![0.0f32; 512 * media.channels()];
    let frames = audio.produce(&mut buf);
    assert_eq!(
        frames, 512,
        "silent clock should pace audio-disabled playback"
    );
    assert!(
        buf.iter().all(|&s| s == 0.0),
        "audio-disabled output must be silent"
    );
    assert_eq!(
        media.stats().audio_blocks,
        0,
        "no audio packets should decode when disabled"
    );
    assert!(video.next_frame_checked().unwrap().is_some());

    // Re-enable audio at runtime and verify real decoded audio resumes.
    media.set_audio_enabled(true).unwrap();
    assert!(media.is_audio_enabled());
    assert_eq!(media.clock_mode(), ClockMode::AudioMaster);
    assert!(media.selected_audio_track().is_some());
    let mut produced_real = 0usize;
    for _ in 0..32 {
        produced_real += audio.produce(&mut buf);
        if media.stats().audio_blocks > 0 && produced_real > 0 {
            break;
        }
    }
    assert!(
        media.stats().audio_blocks > 0,
        "real audio did not resume after re-enable"
    );
}

#[test]
fn audio_only_wav_flac_and_m4a_play_cleanly() {
    mute();
    // 1. WAV (PCM S16LE)
    let wav = build_wav_s16le(44_100, 2, 22_050, 440.0);
    let wav_path = temp_file("wav", &wav);
    {
        let mut session = MediaPlaybackSession::open(wav_path.to_str().unwrap()).unwrap();
        assert!(session.is_audio_only());
        assert_eq!(session.clock_mode(), ClockMode::AudioMaster);
        // Frame-stepping an audio-only file returns None immediately.
        assert!(session.step_frame_forward().unwrap().is_none());
        session.play();
        let mut out = vec![0.0f32; 512 * session.source().channels()];
        let mut total = 0usize;
        while !session.is_audio_eof() {
            let n = session.pull_audio(&mut out);
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 22_050);
    }
    let _ = std::fs::remove_file(&wav_path);

    // 2. FLAC (16-bit lossless)
    let flac = build_flac_mono(20);
    let flac_path = temp_file("flac", &flac);
    {
        let media = MediaSource::open(flac_path.to_str().unwrap()).unwrap();
        assert!(media.is_audio_only());
        assert_eq!(media.channels(), 1);
        assert_eq!(media.sample_rate(), 44_100);
        let mut audio = media.audio();
        let mut out = vec![0.0f32; 512];
        let mut total = 0usize;
        while !audio.is_eof() {
            let n = audio.produce(&mut out);
            if n == 0 {
                break;
            }
            total += n;
        }
        assert_eq!(total, 20 * 1152);
    }
    let _ = std::fs::remove_file(&flac_path);

    // 3. M4A (5.1 AAC)
    let m4a_path = playback_fixture("nova_51.m4a");
    let media = MediaSource::open(m4a_path.to_str().unwrap()).unwrap();
    assert!(media.is_audio_only());
    assert_eq!(media.channels(), 6);
    assert!(media.step_frame_forward().unwrap().is_none());
}

#[test]
fn runtime_audio_track_switch_rebuilds_active_tempo_stage_cleanly() {
    mute();
    let path = media_fixture("multi_audio_720p.mp4");
    let media = MediaSource::open(path.to_str().unwrap()).unwrap();
    let tracks = media.decodable_audio_tracks();
    assert_eq!(tracks.len(), 2);

    let mut audio = media.audio();
    audio.set_speed(1.5);
    let mut stereo_buf = vec![0.0f32; 512 * 2];
    let got_before = audio.produce(&mut stereo_buf);
    assert!(got_before > 0);

    // Switch from 2ch to 8ch while WSOLA tempo stage is active.
    media.select_audio_track(tracks[1].id).unwrap();
    assert_eq!(audio.channels(), 8);
    let mut surround_buf = vec![0.0f32; 512 * 8];
    let mut got_after = 0usize;
    for _ in 0..32 {
        got_after += audio.produce(&mut surround_buf);
        if got_after > 0 {
            break;
        }
    }
    assert!(
        got_after > 0,
        "tempo stage stalled after channel-changing track switch"
    );
    assert!(surround_buf.iter().all(|s| s.is_finite()));
}

#[test]
fn ab_loop_validates_bounds_wraps_cleanly_and_clears() {
    mute();
    let path = media_fixture("small_b.mp4");
    let mut session = MediaPlaybackSession::open(path.to_str().unwrap()).unwrap();

    // Invalid bounds rejected.
    assert!(matches!(
        session.set_ab_loop(f64::NAN, 0.5),
        Err(AdapterError::InvalidLoop(_))
    ));
    assert!(matches!(
        session.set_ab_loop(-0.1, 0.5),
        Err(AdapterError::InvalidLoop(_))
    ));
    assert!(matches!(
        session.set_ab_loop(0.5, 0.5),
        Err(AdapterError::InvalidLoop(_))
    ));
    assert!(matches!(
        session.set_ab_loop(0.6, 0.4),
        Err(AdapterError::InvalidLoop(_))
    ));
    assert!(matches!(
        session.set_ab_loop(5.0, 6.0),
        Err(AdapterError::InvalidLoop(_))
    ));

    let ab = session.set_ab_loop(0.2, 0.5).unwrap();
    assert_eq!(session.ab_loop(), Some(ab));

    // Poll past end (0.5s) -> wraps back to 0.2s.
    let t0 = Instant::now();
    session.seek_at(t0, 0.2);
    let before_wrap = session
        .poll_video_frame(t0 + Duration::from_millis(200))
        .unwrap()
        .expect("frame inside A-B loop");
    assert!(before_wrap.pts >= 0.15 && before_wrap.pts <= 0.45);
    assert_eq!(session.ab_loop_wraps(), 0);

    let after_wrap = session
        .poll_video_frame(t0 + Duration::from_millis(350))
        .unwrap()
        .expect("frame after A-B wrap");
    assert_eq!(session.ab_loop_wraps(), 1);
    assert!(
        (after_wrap.pts - 0.2).abs() < 0.08,
        "expected wrapped PTS near 0.2s, got {:.3}s",
        after_wrap.pts
    );

    // Clear A-B loop and confirm playback advances past 0.5s without wrapping.
    session.clear_ab_loop();
    assert_eq!(session.ab_loop(), None);
    let t1 = Instant::now();
    session.seek_at(t1, 0.6);
    let past_b = session
        .poll_video_frame(t1 + Duration::from_millis(50))
        .unwrap()
        .expect("frame past old B point");
    assert!(past_b.pts >= 0.55);
    assert_eq!(session.ab_loop_wraps(), 1);
}

#[test]
fn step_frame_forward_pauses_advances_single_frames_and_respects_ab_loop() {
    mute();
    let path = media_fixture("small_b.mp4");
    let mut session = MediaPlaybackSession::open(path.to_str().unwrap()).unwrap();
    assert!(!session.is_paused());

    let mut stepped_pts = Vec::new();
    for _ in 0..8 {
        let frame = session
            .step_frame_forward()
            .unwrap()
            .expect("stepped frame");
        assert!(
            session.is_paused(),
            "step_frame_forward must pause playback"
        );
        assert!(
            (session.position() - frame.pts).abs() < 1e-6,
            "session clock should snap to stepped frame PTS"
        );
        stepped_pts.push(frame.pts);
    }
    for pair in stepped_pts.windows(2) {
        assert!(
            pair[1] > pair[0],
            "forward frame step did not advance strictly: {} -> {}",
            pair[0],
            pair[1]
        );
    }

    // With an A-B loop active, stepping past B wraps back to A cleanly.
    session.set_ab_loop(0.1, 0.22).unwrap();
    session.seek(0.1);
    let mut wrapped = false;
    for _ in 0..10 {
        let frame = session.step_frame_forward().unwrap().expect("looped step");
        if session.ab_loop_wraps() > 0 {
            assert!(
                (frame.pts - 0.1).abs() < 0.08,
                "stepped A-B wrap landed at {:.3}s instead of ~0.1s",
                frame.pts
            );
            wrapped = true;
            break;
        }
    }
    assert!(
        wrapped,
        "forward frame-stepping never wrapped at A-B loop end"
    );
}
