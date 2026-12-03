#![cfg(windows)]

//! Hardware-gated D3D11VA tests. On a machine without a D3D11VA decoder the
//! probe returns Unsupported and the test skips; on a supported GPU it decodes
//! the repository's real 1080p files and checks that the output is a real
//! picture, not a blank surface.

use nova_hwdecode::{Codec, HwDecoder};
use nova_media::bitstream::to_annexb_with_format;
use nova_media::{MediaFile, TrackKind};

fn decode_all(path: &str, codec: Codec, syntax: nova_media::NalSyntax, expected: usize) {
    let mut media = MediaFile::open(path).expect("open media");
    let track = media
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("video track");
    let width = track.width.expect("width") as u32;
    let height = track.height.expect("height") as u32;
    let info = match HwDecoder::probe(codec, width, height) {
        Ok(info) => info,
        Err(error) => {
            eprintln!("skipping {path}: {error}");
            return;
        }
    };
    assert!(info.decoder_created);
    assert!(info.nv12_supported, "NV12 decode must be supported");

    let mut decoder =
        HwDecoder::new(codec, width, height, track.extra_data.as_deref()).expect("create decoder");
    let format = track
        .bitstream_format
        .expect("container declares bitstream format");
    let mut frames = 0usize;
    let mut errors = Vec::new();
    let mut first = None;
    while let Some(packet) = media.next_packet().expect("packet") {
        if packet.track_id != track.id {
            continue;
        }
        let annexb = to_annexb_with_format(&packet.data, format, syntax).expect("annex b");
        match decoder.decode_access_unit(&annexb, packet.pts) {
            Ok(Some(frame)) => {
                if first.is_none() {
                    first = Some(decoder.read_luma(&frame).expect("luma readback"));
                }
                frames += 1;
            }
            Ok(None) => {}
            Err(error) => errors.push(error.to_string()),
        }
    }
    assert!(errors.is_empty(), "{path} decode errors: {errors:?}");
    assert_eq!(frames, expected, "{path} frame count");
    let luma = first.expect("first frame");
    assert!(
        luma.max - luma.min > 64,
        "{path} luma looks blank: min={} max={}",
        luma.min,
        luma.max
    );
    assert!(
        (50.0..150.0).contains(&luma.mean),
        "{path} luma mean {} is not a picture",
        luma.mean
    );
    assert_eq!(decoder.frames_decoded() as usize, expected);
}

#[test]
fn decodes_h264_1080p_gop() {
    decode_all(
        "../nova-e2e/tests/data/h264_1080p_3s.mp4",
        Codec::H264,
        nova_media::NalSyntax::H264,
        72,
    );
}

#[test]
fn decodes_hevc_1080p_gop() {
    decode_all(
        "../nova-e2e/tests/data/hevc_1080p_3s.mp4",
        Codec::Hevc,
        nova_media::NalSyntax::H265,
        72,
    );
}

#[test]
fn holds_two_frames_in_flight() {
    let mut media = MediaFile::open("../nova-e2e/tests/data/h264_1080p_3s.mp4").expect("open");
    let track = media
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("video track");
    let probe = match HwDecoder::probe(
        Codec::H264,
        track.width.unwrap() as u32,
        track.height.unwrap() as u32,
    ) {
        Ok(probe) => probe,
        Err(error) => {
            eprintln!("skipping in-flight test: {error}");
            return;
        }
    };
    assert!(probe.decoder_created);
    let mut decoder = HwDecoder::new(
        Codec::H264,
        track.width.unwrap() as u32,
        track.height.unwrap() as u32,
        track.extra_data.as_deref(),
    )
    .expect("decoder");
    let format = track.bitstream_format.expect("format");
    let mut aus = Vec::new();
    while aus.len() < 3 {
        let packet = media.next_packet().expect("packet").expect("eof");
        if packet.track_id == track.id {
            aus.push(
                to_annexb_with_format(&packet.data, format, nova_media::NalSyntax::H264)
                    .expect("annex b"),
            );
        }
    }
    let first = decoder
        .decode_access_unit(&aus[0], 0)
        .expect("first")
        .expect("frame");
    let second = decoder
        .decode_access_unit(&aus[1], 1)
        .expect("second")
        .expect("frame");
    assert_ne!(first.slot, second.slot);
    let first_luma = decoder.read_luma(&first).expect("first luma");
    assert!(first_luma.max - first_luma.min > 64);
    let third = decoder
        .decode_access_unit(&aus[2], 2)
        .expect("third")
        .expect("frame");
    assert_ne!(third.slot, first.slot);
    assert_ne!(third.slot, second.slot);
}

#[test]
fn rejects_h264_resolution_change() {
    let mut main = MediaFile::open("../nova-e2e/tests/data/h264_1080p_3s.mp4").expect("open");
    let track = main
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("video track");
    let probe = match HwDecoder::probe(
        Codec::H264,
        track.width.unwrap() as u32,
        track.height.unwrap() as u32,
    ) {
        Ok(probe) => probe,
        Err(error) => {
            eprintln!("skipping resolution test: {error}");
            return;
        }
    };
    assert!(probe.decoder_created);
    let mut decoder = HwDecoder::new(
        Codec::H264,
        track.width.unwrap() as u32,
        track.height.unwrap() as u32,
        track.extra_data.as_deref(),
    )
    .expect("decoder");
    let format = track.bitstream_format.expect("format");
    let packet = loop {
        let packet = main.next_packet().expect("packet").expect("eof");
        if packet.track_id == track.id {
            break packet;
        }
    };
    let au =
        to_annexb_with_format(&packet.data, format, nova_media::NalSyntax::H264).expect("annex b");
    decoder.decode_access_unit(&au, 0).expect("first frame");

    let mut small =
        MediaFile::open("../nova-app-engine/tests/data/h264_aac_720p_3s.mp4").expect("open small");
    let small_track = small
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("small video track");
    let mut param_sets =
        nova_media::avcc_param_sets(small_track.extra_data.as_deref().expect("avcC"))
            .expect("param sets");
    let small_format = small_track.bitstream_format.expect("format");
    let packet = loop {
        let packet = small.next_packet().expect("packet").expect("eof");
        if packet.track_id == small_track.id {
            break packet;
        }
    };
    let small_au = to_annexb_with_format(&packet.data, small_format, nova_media::NalSyntax::H264)
        .expect("annex b");
    param_sets.extend_from_slice(&small_au);
    let error = decoder
        .decode_access_unit(&param_sets, 1)
        .expect_err("resolution change must be rejected");
    assert!(
        error.to_string().contains("resolution change"),
        "unexpected error: {error}"
    );
}
