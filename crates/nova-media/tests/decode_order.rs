use nova_media::{
    avcc_param_sets, parse_avcc, to_annexb, MediaFile, Packet, TrackKind, VideoCodec, VideoDecoder,
};
use rusty_h264_common::YuvFrame;
use rusty_h264_decoder::Decoder as H264;
use std::path::PathBuf;

const CLIP: &[u8] = include_bytes!("data/small_b.mp4");

fn signature(frame: &YuvFrame) -> u64 {
    frame
        .y
        .iter()
        .copied()
        .fold(0u64, |a, b| a.wrapping_mul(31).wrapping_add(b as u64))
}

fn signatures(frames: &[YuvFrame]) -> Vec<u64> {
    frames.iter().map(signature).collect()
}

fn clip_path() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nova-media-small-b-{}-{}.mp4",
        std::process::id(),
        CLIP.len()
    ));
    if !path.exists() {
        std::fs::write(&path, CLIP).unwrap();
    }
    path
}

fn video_packets(path: &str, max: usize) -> (Vec<Packet>, Vec<u8>) {
    let mut media = MediaFile::open(path).unwrap();
    let track = media
        .tracks()
        .iter()
        .find(|t| matches!(t.kind, TrackKind::Video))
        .unwrap()
        .clone();
    let extra = track.extra_data.clone().unwrap();
    let mut packets = Vec::new();
    while packets.len() < max {
        match media.next_packet().unwrap() {
            Some(p) if p.track_id == track.id => packets.push(p),
            Some(_) => {}
            None => break,
        }
    }
    (packets, extra)
}

fn annexb(packet: &Packet, extra: &[u8]) -> Vec<u8> {
    to_annexb(&packet.data, parse_avcc(extra).unwrap().0).unwrap()
}

fn decode_ours(packets: &[Packet], extra: &[u8]) -> Vec<u64> {
    let mut decoder = VideoDecoder::new(VideoCodec::H264, Some(extra)).unwrap();
    let mut out = Vec::new();
    for packet in packets {
        for frame in decoder.decode_h264(packet).unwrap() {
            out.push(signature(&frame));
        }
    }
    for frame in decoder.flush_h264() {
        out.push(signature(&frame));
    }
    out
}

fn decode_reference(packets: &[Packet], extra: &[u8]) -> Vec<u64> {
    let mut stream = avcc_param_sets(extra).unwrap();
    for packet in packets {
        stream.extend_from_slice(&annexb(packet, extra));
    }
    let frames = H264::new().decode_stream(&stream).unwrap();
    signatures(&frames)
}

fn decode_order(packets: &[Packet], extra: &[u8]) -> Vec<u64> {
    let mut decoder = H264::new();
    let mut out = Vec::new();
    for (i, packet) in packets.iter().enumerate() {
        let mut buf = if i == 0 {
            avcc_param_sets(extra).unwrap()
        } else {
            Vec::new()
        };
        buf.extend_from_slice(&annexb(packet, extra));
        if let Some(frame) = decoder.decode(&buf).unwrap() {
            out.push(signature(&frame));
        }
    }
    out
}

#[test]
fn b_frame_display_order_matches_decode_stream() {
    let path = clip_path();
    let (packets, extra) = video_packets(path.to_str().unwrap(), 15);
    assert_eq!(packets.len(), 15);
    let ours = decode_ours(&packets, &extra);
    let reference = decode_reference(&packets, &extra);
    assert_eq!(ours.len(), 15);
    assert_eq!(ours, reference);
    // The fixture really has B-frames: decode order differs from display order.
    assert_ne!(decode_order(&packets, &extra), reference);
}

#[test]
fn reorder_across_idr_and_end_of_stream_flush() {
    let path = clip_path();
    let (mut packets, extra) = video_packets(path.to_str().unwrap(), 30);
    assert_eq!(packets.len(), 30);
    // Two GOPs: the second copy starts again with an IDR / POC 0.
    let second: Vec<Packet> = packets
        .iter()
        .map(|p| Packet {
            track_id: p.track_id,
            pts: p.pts + 30_000,
            duration: p.duration,
            data: p.data.clone(),
        })
        .collect();
    packets.extend(second);

    let ours = decode_ours(&packets, &extra);
    let reference = decode_reference(&packets, &extra);
    assert_eq!(ours.len(), 60);
    assert_eq!(ours, reference);

    // End of stream drains what is left; a second flush is empty.
    let mut decoder = VideoDecoder::new(VideoCodec::H264, Some(&extra)).unwrap();
    for packet in &packets {
        decoder.decode_h264(packet).unwrap();
    }
    assert!(!decoder.flush_h264().is_empty());
    assert_eq!(decoder.flush(), 0);
}

#[test]
fn multi_access_unit_packet_decodes_all_frames() {
    let path = clip_path();
    let (packets, extra) = video_packets(path.to_str().unwrap(), 2);
    // Length-prefixed container payload: two access units in one packet.
    let mut merged = packets[0].data.clone();
    merged.extend_from_slice(&packets[1].data);
    let packet = Packet {
        track_id: packets[0].track_id,
        pts: packets[0].pts,
        duration: packets[0].duration,
        data: merged.clone(),
    };

    let mut decoder = VideoDecoder::new(VideoCodec::H264, Some(&extra)).unwrap();
    let mut out: Vec<u64> = decoder
        .decode_h264(&packet)
        .unwrap()
        .iter()
        .map(signature)
        .collect();
    for frame in decoder.flush_h264() {
        out.push(signature(&frame));
    }

    let mut stream = avcc_param_sets(&extra).unwrap();
    stream.extend_from_slice(&annexb(&packets[0], &extra));
    stream.extend_from_slice(&annexb(&packets[1], &extra));
    let reference = signatures(&H264::new().decode_stream(&stream).unwrap());
    assert_eq!(reference.len(), 2);
    assert_eq!(out, reference);
}

#[test]
fn real_720p_slice_display_order_matches_decode_stream() {
    let Ok(path) = std::env::var("NOVA_MEDIA_720P") else {
        eprintln!("NOVA_MEDIA_720P not set; skipping real-file check");
        return;
    };
    let (packets, extra) = video_packets(&path, 1000);
    assert_eq!(packets.len(), 1000);
    let ours = decode_ours(&packets, &extra);
    let reference = decode_reference(&packets, &extra);
    println!(
        "720p slice: frames={} ours={} reference={}",
        ours.len(),
        ours.len(),
        reference.len()
    );
    assert_eq!(ours.len(), 1000);
    assert_eq!(ours, reference);
}
