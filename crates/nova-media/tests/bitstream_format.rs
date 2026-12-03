use nova_media::{
    to_annexb, BitstreamFormat, MediaError, MediaFile, NalLengthSize, Packet, TrackKind,
    VideoCodec, VideoDecoder,
};
use std::path::PathBuf;

const CLIP: &[u8] = include_bytes!("data/small_b.mp4");

fn clip_path() -> PathBuf {
    let path = std::env::temp_dir().join(format!(
        "nova-media-format-{}-{}.mp4",
        std::process::id(),
        CLIP.len()
    ));
    if !path.exists() {
        std::fs::write(&path, CLIP).unwrap();
    }
    path
}

#[test]
fn demuxer_exposes_explicit_length_prefixed_format() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let track = media
        .tracks()
        .iter()
        .find(|t| matches!(t.kind, TrackKind::Video))
        .unwrap()
        .clone();
    assert_eq!(
        track.bitstream_format,
        Some(BitstreamFormat::LengthPrefixed(NalLengthSize::Four))
    );
    let packet = media.next_packet().unwrap().unwrap();
    let ls = match track.bitstream_format.unwrap() {
        BitstreamFormat::LengthPrefixed(ls) => ls.bytes(),
        BitstreamFormat::AnnexB => panic!("format must be explicit"),
    };
    assert!(!nova_media::bitstream::contains_start_code(&packet.data));
    let annexb = to_annexb(&packet.data, ls).unwrap();
    assert!(nova_media::bitstream::contains_start_code(&annexb));
}

#[test]
fn explicit_annexb_decode_does_not_reinterpret_length_looking_prefix() {
    let mut media = MediaFile::open(clip_path().to_str().unwrap()).unwrap();
    let track = media
        .tracks()
        .iter()
        .find(|t| matches!(t.kind, TrackKind::Video))
        .unwrap()
        .clone();
    let packet = media.next_packet().unwrap().unwrap();
    let annexb = to_annexb(&packet.data, 4).unwrap();
    // 00 00 00 01 is both a start code and a length of one.
    assert!(annexb.starts_with(&[0, 0, 0, 1]));

    let raw = Packet {
        track_id: packet.track_id,
        pts: packet.pts,
        duration: packet.duration,
        data: annexb,
    };
    let mut decoder = VideoDecoder::with_format(
        VideoCodec::H264,
        track.extra_data.as_deref(),
        BitstreamFormat::AnnexB,
    )
    .unwrap();
    let mut frames = decoder.decode_h264(&raw).unwrap();
    frames.extend(decoder.flush_h264());
    assert_eq!(frames.len(), 1);
}

#[test]
fn ambiguous_raw_packet_is_rejected_with_a_clear_error() {
    let mut decoder =
        VideoDecoder::with_format(VideoCodec::H264, None, BitstreamFormat::AnnexB).unwrap();
    let packet = Packet {
        track_id: 1,
        pts: 0,
        duration: 0,
        data: vec![0x65, 1, 2, 3],
    };
    let err = decoder.decode_h264(&packet).unwrap_err();
    match err {
        MediaError::Bitstream(msg) => assert!(msg.contains("ambiguous"), "{msg}"),
        other => panic!("unexpected error: {other}"),
    }
}

#[test]
fn real_container_formats_are_explicit() {
    let Ok(mp4) = std::env::var("NOVA_MEDIA_720P") else {
        eprintln!("NOVA_MEDIA_720P not set; skipping real MP4 format check");
        return;
    };
    let media = MediaFile::open(&mp4).unwrap();
    let track = media
        .tracks()
        .iter()
        .find(|t| matches!(t.kind, TrackKind::Video))
        .unwrap();
    assert_eq!(
        track.bitstream_format,
        Some(BitstreamFormat::LengthPrefixed(NalLengthSize::Four))
    );

    if let Ok(mkv) = std::env::var("NOVA_MEDIA_1080P_HEVC") {
        let media = MediaFile::open(&mkv).unwrap();
        let track = media
            .tracks()
            .iter()
            .find(|t| matches!(t.kind, TrackKind::Video))
            .unwrap();
        assert_eq!(
            track.bitstream_format,
            Some(BitstreamFormat::LengthPrefixed(NalLengthSize::Four))
        );
    }
}
