#![cfg(windows)]

//! Hardware-gated D3D11VA tests. On a machine without a D3D11VA decoder the
//! probe returns Unsupported and the test skips; on a supported GPU it verifies
//! capability probing, H.264 / HEVC Main / HEVC Main10 (P010), dynamic
//! resolution reconfiguration, and zero-copy shared NT handle + fence export.

use nova_hwdecode::{Codec, HwDecoder, OutputFormat};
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
    assert_eq!(
        info.texture_width % 64,
        0,
        "texture width must be 64-aligned"
    );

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
                assert_eq!(frame.format, OutputFormat::Nv12);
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
fn probes_hardware_decode_capabilities_cleanly() {
    let caps = match HwDecoder::probe_capabilities() {
        Ok(caps) => caps,
        Err(error) => {
            eprintln!("skipping capability probe: {error}");
            return;
        }
    };
    assert!(!caps.adapter.is_empty());
    assert!(caps.reported_profile_count > 0);
    assert_eq!(caps.h264.profile_name, "H264_VLD_NOFGT");
    assert_eq!(caps.hevc_main.profile_name, "HEVC_VLD_MAIN");
    assert_eq!(caps.hevc_main10.profile_name, "HEVC_VLD_MAIN10");
    assert_eq!(caps.vp9_profile0.profile_name, "VP9_VLD_PROFILE0");
    assert_eq!(caps.vp9_profile2.profile_name, "VP9_VLD_10BIT_PROFILE2");
    assert_eq!(caps.av1_profile0.profile_name, "AV1_VLD_PROFILE0");
    assert_eq!(caps.av1_profile1.profile_name, "AV1_VLD_PROFILE1");
    eprintln!(
        "D3D11VA caps on {}: profiles={} h264={} hevc8={} hevc10={} vp9={} av1={} shared_nv12={} shared_p010={}",
        caps.adapter,
        caps.reported_profile_count,
        caps.supports(Codec::H264, OutputFormat::Nv12),
        caps.supports(Codec::Hevc, OutputFormat::Nv12),
        caps.supports_hevc_main10(),
        caps.supports_vp9(),
        caps.supports_av1(),
        caps.shared_nv12_supported,
        caps.shared_p010_supported
    );
}

#[test]
fn probes_hevc_main10_p010_profile() {
    let info = match HwDecoder::probe_with_format(Codec::Hevc, OutputFormat::P010, 1920, 1080) {
        Ok(info) => info,
        Err(error) => {
            eprintln!("skipping HEVC Main10 P010 probe: {error}");
            return;
        }
    };
    assert!(info.decoder_created);
    assert!(info.p010_supported, "HEVC Main10 must report P010 support");
    assert_eq!(info.output_format, OutputFormat::P010);
    assert_eq!(info.profile, "HEVC_VLD_MAIN10");
    assert_eq!(info.texture_width % 64, 0);

    // Non-64-aligned 854x480 P010 probe must align texture width to 896.
    let cropped = HwDecoder::probe_with_format(Codec::Hevc, OutputFormat::P010, 854, 480)
        .expect("HEVC Main10 854x480 probe");
    assert_eq!(cropped.texture_width, 896);
    assert_eq!(cropped.texture_height, 480);
    assert!(cropped.decoder_created);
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
    assert!(error.requires_reconfigure());
    let req = error
        .reconfigure_request()
        .expect("reconfigure request metadata");
    assert_eq!(req.old_coded_width, 1920);
    assert_eq!(req.new_coded_width, 1280);
    assert_eq!(req.new_display_height, 720);

    // Calling reconfigure() tears down the 1080p decoder cleanly so the 720p AU
    // decodes without recreating the D3D11 device.
    decoder.reconfigure().expect("reconfigure");
    let frame = decoder
        .decode_access_unit(&param_sets, 1)
        .expect("decode after reconfigure")
        .expect("720p frame");
    assert_eq!(frame.width, 1280);
    assert_eq!(frame.height, 720);
    let luma = decoder.read_luma(&frame).expect("720p luma");
    assert!(luma.max - luma.min > 32, "reconfigured 720p luma blank");
}

#[test]
fn exports_decoded_frame_zero_copy_with_fence_metadata() {
    let mut media = MediaFile::open("../nova-e2e/tests/data/hevc_1080p_3s.mp4").expect("open");
    let track = media
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("video track");
    let width = track.width.expect("width") as u32;
    let height = track.height.expect("height") as u32;
    if let Err(error) = HwDecoder::probe(Codec::Hevc, width, height) {
        eprintln!("skipping zero-copy export test: {error}");
        return;
    }

    let mut decoder =
        HwDecoder::new(Codec::Hevc, width, height, track.extra_data.as_deref()).expect("decoder");
    let format = track.bitstream_format.expect("format");
    let mut aus = Vec::new();
    while aus.len() < 2 {
        let packet = media.next_packet().expect("packet").expect("eof");
        if packet.track_id == track.id {
            aus.push(
                to_annexb_with_format(&packet.data, format, nova_media::NalSyntax::H265)
                    .expect("annex b"),
            );
        }
    }

    // Hot path: decode and export with zero CPU readback (read_luma never called).
    let frame0 = decoder
        .decode_access_unit(&aus[0], 100)
        .expect("decode 0")
        .expect("frame 0");
    let surface_meta = decoder
        .surface_export()
        .expect("surface export metadata available");
    assert_ne!(surface_meta.shared_handle, 0);
    assert_eq!(surface_meta.texture_width % 64, 0);
    assert_eq!(surface_meta.display_width, 1920);
    assert_eq!(surface_meta.display_height, 1080);

    let export0 = decoder
        .export_frame_zero_copy(&frame0)
        .expect("export frame 0");
    assert_eq!(export0.pts, 100);
    assert_eq!(export0.format, OutputFormat::Nv12);
    assert_ne!(export0.shared_handle, 0);
    assert!(export0.fence_shared_handle.is_some_and(|h| h != 0));
    assert_eq!(export0.fence_value, 1);
    assert_eq!(export0.texture_width % 64, 0);

    // Queue consumer fence wait and export second frame; fence value advances monotonically.
    decoder
        .wait_for_consumer_fence(export0.fence_value)
        .expect("wait fence");
    let frame1 = decoder
        .decode_access_unit(&aus[1], 200)
        .expect("decode 1")
        .expect("frame 1");
    let export1 = decoder
        .export_frame_zero_copy(&frame1)
        .expect("export frame 1");
    assert_eq!(export1.pts, 200);
    assert_eq!(export1.fence_value, 2);
    assert_eq!(export1.shared_handle, export0.shared_handle);
}

#[test]
fn hw_decode_session_live_zero_copy_and_monotonic_consumer_fence() {
    let mut media = MediaFile::open("../nova-e2e/tests/data/hevc_1080p_3s.mp4").expect("open");
    let track = media
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("video track");
    let width = track.width.expect("width") as u32;
    let height = track.height.expect("height") as u32;
    if let Err(error) = HwDecoder::probe(Codec::Hevc, width, height) {
        eprintln!("skipping HwDecodeSession test: {error}");
        return;
    }

    let mut session = nova_hwdecode::HwDecodeSession::open(
        Codec::Hevc,
        width,
        height,
        track.extra_data.as_deref(),
    )
    .expect("HwDecodeSession::open");
    let format = track.bitstream_format.expect("format");
    let mut aus = Vec::new();
    while aus.len() < 2 {
        let packet = media.next_packet().expect("packet").expect("eof");
        if packet.track_id == track.id {
            aus.push(
                to_annexb_with_format(&packet.data, format, nova_media::NalSyntax::H265)
                    .expect("annex b"),
            );
        }
    }

    let zf0 = session
        .decode_access_unit_zero_copy(&aus[0], 1000)
        .expect("decode zero copy 0")
        .expect("frame 0");
    assert_eq!(zf0.pts(), 1000);
    assert_eq!(zf0.format(), OutputFormat::Nv12);
    assert!(!zf0.reconfigured());
    assert_eq!(zf0.export().fence_value, 1);
    let first_fence = zf0.export().fence_value;
    drop(zf0);

    session
        .notify_consumer_released(first_fence)
        .expect("notify consumer released");

    let zf1 = session
        .decode_access_unit_zero_copy(&aus[1], 2000)
        .expect("decode zero copy 1")
        .expect("frame 1");
    assert_eq!(zf1.pts(), 2000);
    assert_eq!(zf1.export().fence_value, 2);
    assert_eq!(session.stats().frames_decoded, 2);
    assert_eq!(session.fallback_reason(), None);
}

#[test]
fn hw_decode_session_recovers_from_resolution_change_automatically() {
    let mut main = MediaFile::open("../nova-e2e/tests/data/h264_1080p_3s.mp4").expect("open 1080p");
    let track = main
        .tracks()
        .iter()
        .find(|track| matches!(track.kind, TrackKind::Video))
        .cloned()
        .expect("video track");
    let width = track.width.expect("width") as u32;
    let height = track.height.expect("height") as u32;
    if let Err(error) = HwDecoder::probe(Codec::H264, width, height) {
        eprintln!("skipping H264 session reconfigure test: {error}");
        return;
    }

    let mut session = nova_hwdecode::HwDecodeSession::open(
        Codec::H264,
        width,
        height,
        track.extra_data.as_deref(),
    )
    .expect("session");
    let format = track.bitstream_format.expect("format");
    let packet = loop {
        let packet = main.next_packet().expect("packet").expect("eof");
        if packet.track_id == track.id {
            break packet;
        }
    };
    let au =
        to_annexb_with_format(&packet.data, format, nova_media::NalSyntax::H264).expect("annex b");
    let f0 = session
        .decode_access_unit_zero_copy(&au, 10)
        .expect("first 1080p zero-copy")
        .expect("1080p frame");
    assert!(!f0.reconfigured());
    assert_eq!(f0.display_size(), (1920, 1080));
    drop(f0);

    // Feed a 720p H.264 access unit with inline SPS/PPS; HwDecodeSession must
    // automatically recover from ReconfigureRequired and export a 720p surface.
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

    let f1 = session
        .decode_access_unit_zero_copy(&param_sets, 20)
        .expect("auto-reconfigure 720p zero-copy")
        .expect("720p frame");
    assert!(f1.reconfigured());
    assert_eq!(f1.display_size(), (1280, 720));
    assert_eq!(session.reconfigure_count(), 1);
    assert_eq!(session.stats().frames_decoded, 2);
}
