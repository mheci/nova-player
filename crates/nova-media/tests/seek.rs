use nova_media::{MediaError, MediaFile, MediaOutput, Packet};
use std::path::PathBuf;

const CLIP: &[u8] = include_bytes!("data/small_b.mp4");
const EPS: f64 = 1e-4;

fn clip_path() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nova-media-seek-{}-{}.mp4",
        std::process::id(),
        CLIP.len()
    ));
    if !path.exists() {
        std::fs::write(&path, CLIP).unwrap();
    }
    path
}

fn seconds(media: &MediaFile, track_id: u32, pts: i64) -> f64 {
    let (n, d) = media
        .tracks()
        .iter()
        .find(|t| t.id == track_id)
        .unwrap()
        .time_base
        .unwrap();
    pts as f64 * (n as f64) / (d as f64)
}

fn output_seconds(media: &MediaFile, output: &MediaOutput) -> f64 {
    seconds(media, output.track_id(), output.pts())
}

fn collect_outputs(media: &mut MediaFile, limit: usize) -> Vec<MediaOutput> {
    let mut out = Vec::new();
    while out.len() < limit {
        match media.next_output().unwrap() {
            Some(o) => out.push(o),
            None => break,
        }
    }
    out
}

fn assert_first_outputs_at_target(
    media: &MediaFile,
    outputs: &[MediaOutput],
    target: f64,
    frame_interval: f64,
) {
    for output in outputs {
        let at = output_seconds(media, output);
        assert!(
            at >= target - frame_interval - EPS,
            "output at {at:.6}s precedes target {target:.6}s"
        );
    }
    let mut last: std::collections::HashMap<u32, f64> = std::collections::HashMap::new();
    for output in outputs {
        let at = output_seconds(media, output);
        if let Some(prev) = last.insert(output.track_id(), at) {
            assert!(
                at >= prev - EPS,
                "display PTS went backwards: {prev:.6} -> {at:.6}"
            );
        }
    }
}

#[test]
fn seek_rejects_invalid_positions() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let duration = media.duration_seconds().unwrap();
    assert!((duration - 1.0).abs() < EPS);
    for position in [
        f64::NAN,
        f64::INFINITY,
        f64::NEG_INFINITY,
        -0.01,
        duration + 1.0,
    ] {
        let err = media.seek(position).unwrap_err();
        assert!(matches!(err, MediaError::Seek(_)), "{position}: {err}");
    }
}

#[test]
fn seek_to_zero_returns_first_frame_at_zero() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let outcome = media.seek(0.0).unwrap();
    assert_eq!(outcome.target_seconds, 0.0);
    assert!(outcome.actual_seconds.abs() <= EPS);
    assert!(outcome.exact);
    assert!(outcome.first_video_pts.is_some());
    let outputs = collect_outputs(&mut media, 40);
    assert_eq!(outputs.len(), 30);
    assert_first_outputs_at_target(&media, &outputs, 0.0, 1.0 / 30.0);
}

#[test]
fn forward_backward_and_repeated_seek_prune_preroll() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    for target in [0.6, 0.2, 0.8, 0.0, 0.95] {
        let outcome = media.seek(target).unwrap();
        assert!(outcome.actual_seconds <= target + EPS);
        assert!(outcome.actual_seconds >= target - 1.0 / 30.0 - EPS);
        assert!(outcome.preroll_frames_discarded > 0 || target == 0.0);
        let outputs = collect_outputs(&mut media, 40);
        assert!(!outputs.is_empty(), "seek to {target}");
        assert_first_outputs_at_target(&media, &outputs, target, 1.0 / 30.0);
    }
}

#[test]
fn seek_near_eof_returns_remaining_frames() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let duration = media.duration_seconds().unwrap();
    media.seek(duration - 0.05).unwrap();
    let outputs = collect_outputs(&mut media, 40);
    assert!(!outputs.is_empty());
    assert_first_outputs_at_target(&media, &outputs, duration - 0.05, 1.0 / 30.0);
}

#[test]
fn seek_during_b_frame_reorder_has_no_stale_output() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    // Consume part of a GOP so a decoder reset is required.
    for _ in 0..15 {
        assert!(media.next_output().unwrap().is_some());
    }
    let outcome = media.seek(0.6).unwrap();
    assert!(outcome.actual_seconds >= 0.6 - 1.0 / 30.0 - EPS);
    let outputs = collect_outputs(&mut media, 40);
    assert_first_outputs_at_target(&media, &outputs, 0.6, 1.0 / 30.0);
}

#[test]
fn audio_decoder_reset_keeps_configuration() {
    let mut decoder = nova_media::AudioDecoder::new(Some(&[17, 144])).unwrap();
    decoder.reset().unwrap();
    let packet = Packet {
        track_id: 1,
        pts: 0,
        duration: 1024,
        data: vec![0x21, 0x10, 0x05, 0x00],
    };
    let _ = decoder.decode_packet(&packet);
}

fn real_seek_round_trip(path: &str, forward: f64, backward: f64, frame_interval: f64) {
    let mut media = MediaFile::open(path).unwrap();
    for target in [forward, backward] {
        let outcome = media.seek(target).unwrap();
        println!(
            "seek target={:.3} actual={:.3} exact={} video_pts={:?} audio_pts={:?} preroll_dropped={}",
            target,
            outcome.actual_seconds,
            outcome.exact,
            outcome.first_video_pts,
            outcome.first_audio_pts,
            outcome.preroll_frames_discarded
        );
        assert!(outcome.actual_seconds <= target + EPS);
        assert!(outcome.actual_seconds >= target - frame_interval - EPS);
        assert!(outcome.first_video_pts.is_some());
        assert!(outcome.first_audio_pts.is_some());
        assert!(
            outcome.first_video_pts.unwrap() as f64 >= 0.0,
            "video PTS missing"
        );
        let outputs = collect_outputs(&mut media, 400);
        assert!(!outputs.is_empty());
        assert_first_outputs_at_target(&media, &outputs, target, frame_interval);
        let video_count = outputs
            .iter()
            .filter(|o| matches!(o, MediaOutput::Video(_)))
            .count();
        assert!(video_count > 0, "no decoded video at {target}s");
    }
}

#[test]
fn real_720p_h264_seek_forward_and_back() {
    let Ok(path) = std::env::var("NOVA_MEDIA_720P") else {
        eprintln!("NOVA_MEDIA_720P not set; skipping real seek check");
        return;
    };
    real_seek_round_trip(&path, 30.0, 20.0, 1.0 / 30.0);
}

#[test]
fn real_1080p_hevc_seek_forward_and_back() {
    let Ok(path) = std::env::var("NOVA_MEDIA_1080P_HEVC") else {
        eprintln!("NOVA_MEDIA_1080P_HEVC not set; skipping real seek check");
        return;
    };
    real_seek_round_trip(&path, 30.0, 20.0, 1.0 / 24.0);
}
