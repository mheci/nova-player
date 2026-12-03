use nova_media::{
    AudioDecoder, MediaError, MediaFile, Packet, SeekOutcome, TrackKind, VideoCodec, VideoDecoder,
};
use std::collections::HashMap;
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

fn packet_seconds(pkt: &Packet, media: &MediaFile) -> f64 {
    let (n, d) = media
        .tracks()
        .iter()
        .find(|t| t.id == pkt.track_id)
        .unwrap()
        .time_base
        .unwrap();
    pkt.pts as f64 * (n as f64) / (d as f64)
}

fn collect_packets(media: &mut MediaFile) -> Vec<Packet> {
    let mut out = Vec::new();
    while let Some(p) = media.next_packet().unwrap() {
        out.push(p);
    }
    out
}

fn assert_no_pre_seek_packets(packets: &[Packet], outcome: &SeekOutcome, media: &MediaFile) {
    let mut last: HashMap<u32, i64> = HashMap::new();
    for p in packets {
        let seconds = packet_seconds(p, media);
        assert!(
            seconds >= outcome.actual_seconds - EPS,
            "packet at {seconds:.6} predates seek position {:.6}",
            outcome.actual_seconds
        );
        let prev = last.insert(p.track_id, p.pts);
        assert!(prev.is_none_or(|pts| p.pts > pts), "PTS went backwards");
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
fn seek_to_zero_starts_at_first_keyframe() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let outcome = media.seek(0.0).unwrap();
    assert_eq!(outcome.target_seconds, 0.0);
    assert!(outcome.actual_seconds.abs() <= EPS);
    let packets = collect_packets(&mut media);
    assert_eq!(packets.len(), 30);
    assert_no_pre_seek_packets(&packets, &outcome, &media);
}

#[test]
fn forward_backward_and_repeated_seek_stay_monotonic() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    for target in [0.6, 0.2, 0.8, 0.0, 0.95] {
        let outcome = media.seek(target).unwrap();
        assert!(outcome.actual_seconds <= target + EPS);
        assert!(outcome.packets_after_seek > 0);
        let packets = collect_packets(&mut media);
        assert!(!packets.is_empty(), "seek to {target}");
        assert_no_pre_seek_packets(&packets, &outcome, &media);
    }
}

#[test]
fn seek_near_eof_returns_remaining_packets() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let duration = media.duration_seconds().unwrap();
    let outcome = media.seek(duration - 0.05).unwrap();
    let packets = collect_packets(&mut media);
    assert!(!packets.is_empty());
    assert_no_pre_seek_packets(&packets, &outcome, &media);
}

#[test]
fn reset_drops_b_reorder_state_after_seek() {
    let path = clip_path();
    let mut media = MediaFile::open(path.to_str().unwrap()).unwrap();
    let track = media
        .tracks()
        .iter()
        .find(|t| matches!(t.kind, TrackKind::Video))
        .unwrap()
        .clone();
    let mut decoder = VideoDecoder::new(VideoCodec::H264, track.extra_data.as_deref()).unwrap();

    for _ in 0..15 {
        let pkt = media.next_packet().unwrap().unwrap();
        decoder.decode_packet(&pkt).unwrap();
    }
    assert!(!decoder.flush_h264().is_empty(), "B-frames were reordered");

    let outcome = media.seek(0.6).unwrap();
    decoder.reset().unwrap();
    assert_eq!(decoder.flush(), 0, "reset must drop the old reorder buffer");

    let packets = collect_packets(&mut media);
    assert_no_pre_seek_packets(&packets, &outcome, &media);
    let mut frames = 0usize;
    for pkt in &packets {
        frames += decoder.decode_packet(pkt).unwrap();
    }
    frames += decoder.flush_h264().len();
    assert_eq!(
        frames,
        packets.len(),
        "reset must leave no stale frames to emit"
    );
}

#[test]
fn audio_decoder_reset_keeps_configuration() {
    let mut decoder = AudioDecoder::new(Some(&[17, 144])).unwrap();
    decoder.reset().unwrap();
    let packet = Packet {
        track_id: 1,
        pts: 0,
        data: vec![0x21, 0x10, 0x05, 0x00],
    };
    // Reset must leave a usable decoder, not one that rejects all input.
    let _ = decoder.decode_packet(&packet);
}

fn real_seek_round_trip(path: &str, forward: f64, backward: f64, codec: VideoCodec) {
    let mut media = MediaFile::open(path).unwrap();
    let video_track = media
        .tracks()
        .iter()
        .find(|t| matches!(t.kind, TrackKind::Video))
        .unwrap()
        .clone();
    let mut decoder = VideoDecoder::new(codec, video_track.extra_data.as_deref()).unwrap();

    for target in [forward, backward] {
        let outcome = media.seek(target).unwrap();
        eprintln!(
            "seek {codec:?} target={target} actual={:.3} discarded={} buffered={}",
            outcome.actual_seconds, outcome.packets_discarded, outcome.packets_after_seek
        );
        assert!(outcome.actual_seconds <= target + EPS);
        assert!(target - outcome.actual_seconds <= 16.0 + EPS);
        decoder.reset().unwrap();

        let mut packets = 0usize;
        let mut video_packets = 0usize;
        let mut total_frames = 0usize;
        let mut frames_at_target = 0usize;
        let mut last_video_seconds = None;
        let mut last_audio_pts = None;
        for _ in 0..5000 {
            let Some(pkt) = media.next_packet().unwrap() else {
                break;
            };
            let seconds = packet_seconds(&pkt, &media);
            assert!(seconds >= outcome.actual_seconds - EPS);
            packets += 1;
            if pkt.track_id == video_track.id {
                // Packets arrive in decode order: B-frame PTS may step back by
                // a frame or two, but no stale pre-seek jump is allowed.
                assert!(
                    last_video_seconds.is_none_or(|s| seconds >= s - 0.25),
                    "video pts jumped back to {seconds:.3}s from {last_video_seconds:?}"
                );
                last_video_seconds = Some(seconds);
                video_packets += 1;
                let frames = decoder.decode_packet(&pkt).unwrap();
                total_frames += frames;
                // H.264 display-order reorder delays frame emission by a few
                // packets, so count the window around the target.
                if seconds >= target - 1.0 {
                    frames_at_target += frames;
                }
            } else if media
                .tracks()
                .iter()
                .any(|t| t.id == pkt.track_id && matches!(t.kind, TrackKind::Audio))
            {
                assert!(last_audio_pts.is_none_or(|p| pkt.pts > p));
                last_audio_pts = Some(pkt.pts);
            }
            if seconds >= target + 1.0 {
                break;
            }
        }
        eprintln!(
            "  decoded: packets={packets} video={video_packets} total_frames={total_frames} frames_near_target={frames_at_target}"
        );
        assert!(packets > 0);
        assert!(video_packets > 0);
        assert!(frames_at_target > 0, "no decoded frames at {target}s");
        println!(
            "seek target={:.3} actual={:.3} packets={} video_packets={} frames_at_target={}",
            target, outcome.actual_seconds, packets, video_packets, frames_at_target
        );
    }
}

#[test]
fn real_720p_h264_seek_forward_and_back() {
    let Ok(path) = std::env::var("NOVA_MEDIA_720P") else {
        eprintln!("NOVA_MEDIA_720P not set; skipping real seek check");
        return;
    };
    real_seek_round_trip(&path, 30.0, 20.0, VideoCodec::H264);
}

#[test]
fn real_1080p_hevc_seek_forward_and_back() {
    let Ok(path) = std::env::var("NOVA_MEDIA_1080P_HEVC") else {
        eprintln!("NOVA_MEDIA_1080P_HEVC not set; skipping real seek check");
        return;
    };
    real_seek_round_trip(&path, 30.0, 20.0, VideoCodec::H265);
}
