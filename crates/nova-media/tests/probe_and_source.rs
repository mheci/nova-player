//! Integration tests for pure-Rust `MediaInfo` probing (including H.264 & HEVC
//! SPS/VUI HDR10/HLG/SDR detection) and `MediaSession::open_source` over
//! `nova_source::ByteSource` (`FileSource`, `BufferedByteSource`, in-memory).

use nova_media::{
    parse_h264_sps, parse_hevc_sps, probe_media_info, probe_media_info_source, ChromaSubsampling,
    ColorPrimaries, MatrixCoefficients, MediaOutput, MediaSession, TransferCharacteristics,
};
use nova_source::{BufferedByteSource, BufferedConfig, ByteSource, FileSource, SourceError};
use std::path::PathBuf;
use std::sync::Arc;

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/data")
        .join(name)
}

/// Simple MSB-first bitstream writer for constructing spec-accurate synthetic
/// H.264 / HEVC SPS NAL units in unit tests.
struct BitWriter {
    bytes: Vec<u8>,
    cur: u8,
    bits: u8,
}

impl BitWriter {
    fn new() -> Self {
        Self {
            bytes: Vec::new(),
            cur: 0,
            bits: 0,
        }
    }

    fn write_bit(&mut self, bit: u8) {
        self.cur = (self.cur << 1) | (bit & 1);
        self.bits += 1;
        if self.bits == 8 {
            self.bytes.push(self.cur);
            self.cur = 0;
            self.bits = 0;
        }
    }

    fn write_bits(&mut self, value: u32, count: u8) {
        for shift in (0..count).rev() {
            self.write_bit(((value >> shift) & 1) as u8);
        }
    }

    fn write_ue(&mut self, value: u32) {
        let code = u64::from(value) + 1;
        let bit_len = 64 - code.leading_zeros();
        let leading_zeros = bit_len - 1;
        for _ in 0..leading_zeros {
            self.write_bit(0);
        }
        for shift in (0..bit_len).rev() {
            self.write_bit(((code >> shift) & 1) as u8);
        }
    }

    fn finish_rbsp(mut self) -> Vec<u8> {
        // RBSP trailing stop bit + zero padding.
        self.write_bit(1);
        while self.bits != 0 {
            self.write_bit(0);
        }
        // Insert emulation prevention byte 0x03 after any 0x00 0x00 followed by 0x00..=0x03.
        let mut out = Vec::with_capacity(self.bytes.len() + 8);
        let mut zeros = 0u8;
        for b in self.bytes {
            if zeros >= 2 && b <= 0x03 {
                out.push(0x03);
                zeros = 0;
            }
            out.push(b);
            if b == 0x00 {
                zeros = zeros.saturating_add(1);
            } else {
                zeros = 0;
            }
        }
        out
    }
}

struct H264SpsSpec {
    profile_idc: u8,
    level_idc: u8,
    bit_depth: u8,
    width_mbs: u32,
    height_mbs: u32,
    crop_bottom: u32,
    full_range: bool,
    primaries: u8,
    transfer: u8,
    matrix: u8,
    timing: Option<(u32, u32)>,
}

fn build_h264_sps_nal(spec: &H264SpsSpec) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(u32::from(spec.profile_idc), 8);
    w.write_bits(0, 8); // constraint flags
    w.write_bits(u32::from(spec.level_idc), 8);
    w.write_ue(0); // sps_id

    if matches!(spec.profile_idc, 100 | 110 | 122 | 244) {
        w.write_ue(1); // chroma_format_idc = 4:2:0
        w.write_ue(u32::from(spec.bit_depth - 8)); // bit_depth_luma_minus8
        w.write_ue(u32::from(spec.bit_depth - 8)); // bit_depth_chroma_minus8
        w.write_bit(0); // qpprime_y_zero_transform_bypass_flag
        w.write_bit(0); // seq_scaling_matrix_present_flag
    }

    w.write_ue(0); // log2_max_frame_num_minus4
    w.write_ue(0); // pic_order_cnt_type
    w.write_ue(0); // log2_max_pic_order_cnt_lsb_minus4
    w.write_ue(2); // max_num_ref_frames
    w.write_bit(0); // gaps_in_frame_num_value_allowed_flag
    w.write_ue(spec.width_mbs - 1);
    w.write_ue(spec.height_mbs - 1);
    w.write_bit(1); // frame_mbs_only_flag
    w.write_bit(1); // direct_8x8_inference_flag
    if spec.crop_bottom > 0 {
        w.write_bit(1); // frame_cropping_flag
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(0);
        w.write_ue(spec.crop_bottom);
    } else {
        w.write_bit(0);
    }

    // VUI parameters
    w.write_bit(1); // vui_parameters_present_flag
    w.write_bit(0); // aspect_ratio_info_present_flag
    w.write_bit(0); // overscan_info_present_flag
    w.write_bit(1); // video_signal_type_present_flag
    w.write_bits(5, 3); // video_format = unspecified
    w.write_bit(u8::from(spec.full_range));
    w.write_bit(1); // colour_description_present_flag
    w.write_bits(u32::from(spec.primaries), 8);
    w.write_bits(u32::from(spec.transfer), 8);
    w.write_bits(u32::from(spec.matrix), 8);
    w.write_bit(0); // chroma_loc_info_present_flag
    if let Some((num_units, time_scale)) = spec.timing {
        w.write_bit(1); // timing_info_present_flag
        w.write_bits(num_units, 32);
        w.write_bits(time_scale, 32);
        w.write_bit(1); // fixed_frame_rate_flag
    } else {
        w.write_bit(0);
    }

    let mut nal = vec![0x67]; // H.264 SPS NAL header (type 7)
    nal.extend_from_slice(&w.finish_rbsp());
    nal
}

struct HevcSpsSpec {
    profile_idc: u8,
    level_idc: u8,
    width: u32,
    height: u32,
    bit_depth: u8,
    full_range: bool,
    primaries: u8,
    transfer: u8,
    matrix: u8,
    timing: Option<(u32, u32)>,
}

fn build_hevc_sps_nal(spec: &HevcSpsSpec) -> Vec<u8> {
    let mut w = BitWriter::new();
    w.write_bits(0, 4); // sps_video_parameter_set_id
    w.write_bits(0, 3); // sps_max_sub_layers_minus1 = 0
    w.write_bit(1); // sps_temporal_id_nesting_flag

    // profile_tier_level(1, 0)
    w.write_bits(0, 2); // general_profile_space
    w.write_bit(0); // general_tier_flag
    w.write_bits(u32::from(spec.profile_idc), 5);
    w.write_bits(0, 32); // general_profile_compatibility_flag
    w.write_bits(0, 32); // constraint flags hi
    w.write_bits(0, 16); // constraint flags lo
    w.write_bits(u32::from(spec.level_idc), 8);

    w.write_ue(0); // sps_seq_parameter_set_id
    w.write_ue(1); // chroma_format_idc = 4:2:0
    w.write_ue(spec.width);
    w.write_ue(spec.height);
    w.write_bit(0); // conformance_window_flag
    w.write_ue(u32::from(spec.bit_depth - 8)); // bit_depth_luma_minus8
    w.write_ue(u32::from(spec.bit_depth - 8)); // bit_depth_chroma_minus8
    w.write_ue(4); // log2_max_pic_order_cnt_lsb_minus4
    w.write_bit(0); // sps_sub_layer_ordering_info_present_flag
    w.write_ue(1);
    w.write_ue(0);
    w.write_ue(0);
    // 6 coding/transform block size fields
    for _ in 0..6 {
        w.write_ue(0);
    }
    w.write_bit(0); // scaling_list_enabled_flag
    w.write_bit(1); // amp_enabled_flag
    w.write_bit(1); // sample_adaptive_offset_enabled_flag
    w.write_bit(0); // pcm_enabled_flag
    w.write_ue(0); // num_short_term_ref_pic_sets = 0
    w.write_bit(0); // long_term_ref_pics_present_flag
    w.write_bit(1); // sps_temporal_mvp_enabled_flag
    w.write_bit(1); // strong_intra_smoothing_enabled_flag

    // VUI parameters
    w.write_bit(1); // vui_parameters_present_flag
    w.write_bit(0); // aspect_ratio_info_present_flag
    w.write_bit(0); // overscan_info_present_flag
    w.write_bit(1); // video_signal_type_present_flag
    w.write_bits(5, 3); // video_format
    w.write_bit(u8::from(spec.full_range));
    w.write_bit(1); // colour_description_present_flag
    w.write_bits(u32::from(spec.primaries), 8);
    w.write_bits(u32::from(spec.transfer), 8);
    w.write_bits(u32::from(spec.matrix), 8);
    w.write_bit(0); // chroma_loc_info_present_flag
    w.write_bit(0); // neutral_chroma_indication_flag
    w.write_bit(0); // field_seq_flag
    w.write_bit(0); // frame_field_info_present_flag
    w.write_bit(0); // default_display_window_flag
    if let Some((num_units, time_scale)) = spec.timing {
        w.write_bit(1); // vui_timing_info_present_flag
        w.write_bits(num_units, 32);
        w.write_bits(time_scale, 32);
    } else {
        w.write_bit(0);
    }

    // HEVC SPS NAL header: forbidden=0, type=33 (0x42), layer_id=0, tid=1 (0x01)
    let mut nal = vec![0x42, 0x01];
    nal.extend_from_slice(&w.finish_rbsp());
    nal
}

#[test]
fn h264_sps_vui_detects_hdr10_and_sdr_metadata() {
    // 1920x1080 (120x68 MBs = 1920x1088, crop_bottom=4 -> 4*2 = 8px cropped -> 1080)
    let hdr_nal = build_h264_sps_nal(&H264SpsSpec {
        profile_idc: 110, // High 10
        level_idc: 41,    // Level 4.1
        bit_depth: 10,
        width_mbs: 120,
        height_mbs: 68,
        crop_bottom: 4,
        full_range: false,
        primaries: 9, // BT.2020
        transfer: 16, // PQ (SMPTE ST 2084)
        matrix: 9,    // BT.2020 NCL
        timing: Some((1001, 48_000)),
    });
    let sps = parse_h264_sps(&hdr_nal).expect("parse H.264 HDR10 SPS");
    assert_eq!(sps.profile_name, "High 10");
    assert_eq!(sps.level_str, "4.1");
    assert_eq!(sps.width, Some(1920));
    assert_eq!(sps.height, Some(1080));
    assert_eq!(sps.bit_depth_luma, 10);
    assert_eq!(sps.bit_depth_chroma, 10);
    assert_eq!(sps.chroma_subsampling, ChromaSubsampling::Yuv420);
    assert_eq!(sps.color.primaries, ColorPrimaries::Bt2020);
    assert_eq!(sps.color.transfer, TransferCharacteristics::Pq);
    assert_eq!(sps.color.matrix, MatrixCoefficients::Bt2020Ncl);
    assert!(!sps.color.full_range);
    assert!(sps.is_hdr);
    assert!(sps.color.is_hdr10());
    assert!((sps.fps.unwrap() - 23.976024).abs() < 0.001);

    let sdr_nal = build_h264_sps_nal(&H264SpsSpec {
        profile_idc: 100, // High
        level_idc: 40,    // Level 4.0
        bit_depth: 8,
        width_mbs: 80,  // 1280
        height_mbs: 45, // 720
        crop_bottom: 0,
        full_range: true,
        primaries: 1, // BT.709
        transfer: 1,  // BT.709 SDR
        matrix: 1,    // BT.709
        timing: Some((1, 60)),
    });
    let sdr = parse_h264_sps(&sdr_nal).expect("parse H.264 SDR SPS");
    assert_eq!(sdr.profile_name, "High");
    assert_eq!(sdr.level_str, "4.0");
    assert_eq!(sdr.width, Some(1280));
    assert_eq!(sdr.height, Some(720));
    assert_eq!(sdr.bit_depth_luma, 8);
    assert_eq!(sdr.color.primaries, ColorPrimaries::Bt709);
    assert_eq!(sdr.color.transfer, TransferCharacteristics::Sdr);
    assert_eq!(sdr.color.matrix, MatrixCoefficients::Bt709);
    assert!(sdr.color.full_range);
    assert!(!sdr.is_hdr);
    assert!((sdr.fps.unwrap() - 30.0).abs() < 1e-6);
}

#[test]
fn hevc_sps_vui_detects_bt2020_pq_hdr10_and_hlg() {
    let hdr10_nal = build_hevc_sps_nal(&HevcSpsSpec {
        profile_idc: 2, // Main 10
        level_idc: 153, // Level 5.1 (153/30 = 5, (153%30)/3 = 1)
        width: 3840,
        height: 2160,
        bit_depth: 10,
        full_range: false,
        primaries: 9, // BT.2020
        transfer: 16, // PQ
        matrix: 9,    // BT.2020 NCL
        timing: Some((1001, 24_000)),
    });
    let info = parse_hevc_sps(&hdr10_nal).expect("parse HEVC HDR10 SPS");
    assert_eq!(info.profile_name, "Main 10");
    assert_eq!(info.level_str, "5.1");
    assert_eq!(info.width, Some(3840));
    assert_eq!(info.height, Some(2160));
    assert_eq!(info.bit_depth_luma, 10);
    assert_eq!(info.bit_depth_chroma, 10);
    assert_eq!(info.chroma_subsampling, ChromaSubsampling::Yuv420);
    assert_eq!(info.color.primaries, ColorPrimaries::Bt2020);
    assert_eq!(info.color.transfer, TransferCharacteristics::Pq);
    assert_eq!(info.color.matrix, MatrixCoefficients::Bt2020Ncl);
    assert!(!info.color.full_range);
    assert!(info.is_hdr);
    assert!(info.color.is_hdr10());
    assert!((info.fps.unwrap() - 23.976024).abs() < 0.001);

    // HLG stream with full range enabled and Annex-B start code prefix.
    let mut hlg_annexb = vec![0, 0, 0, 1];
    hlg_annexb.extend_from_slice(&build_hevc_sps_nal(&HevcSpsSpec {
        profile_idc: 2,
        level_idc: 150, // Level 5.0
        width: 3840,
        height: 2160,
        bit_depth: 10,
        full_range: true,
        primaries: 9, // BT.2020
        transfer: 18, // HLG
        matrix: 9,    // BT.2020 NCL
        timing: Some((1, 60)),
    }));
    let hlg = parse_hevc_sps(&hlg_annexb).expect("parse HEVC HLG SPS");
    assert_eq!(hlg.level_str, "5.0");
    assert_eq!(hlg.color.transfer, TransferCharacteristics::Hlg);
    assert!(hlg.color.full_range);
    assert!(hlg.is_hdr);
    assert!(!hlg.color.is_hdr10());
    assert!((hlg.fps.unwrap() - 60.0).abs() < 1e-6);
}

#[test]
fn probe_media_info_matches_between_file_and_buffered_byte_source() {
    let mp4_path = fixture("multi_audio_720p.mp4");
    let from_path = probe_media_info(mp4_path.to_str().unwrap()).expect("probe mp4 by path");
    assert_eq!(from_path.container_format, "mp4");
    assert!(from_path.file_size.unwrap_or(0) > 0);
    assert!(from_path.duration_seconds.unwrap_or(0.0) > 0.0);
    assert!(from_path.overall_bitrate_bps.unwrap_or(0) > 0);
    assert_eq!(from_path.video_streams.len(), 1);
    assert!(!from_path.audio_streams.is_empty());

    let video = &from_path.video_streams[0];
    assert_eq!(video.codec, "h264");
    assert_eq!(video.width, Some(1280));
    assert_eq!(video.height, Some(720));
    assert!(video.profile.is_some());
    assert!(video.level.is_some());
    assert_eq!(video.bit_depth, Some(8));

    let buffered = BufferedByteSource::with_default_config(Arc::new(
        FileSource::open(&mp4_path).expect("open file source"),
    ));
    let from_source =
        probe_media_info_source(Box::new(buffered), Some("mp4")).expect("probe mp4 by ByteSource");
    assert_eq!(from_source, from_path);

    // Also probe the HEVC MKV fixture!
    let mkv_path = fixture("multi_1080p_hevc.mkv");
    let mkv_info = probe_media_info(mkv_path.to_str().unwrap()).expect("probe hevc mkv");
    assert_eq!(mkv_info.container_format, "mkv");
    assert_eq!(mkv_info.video_streams.len(), 1);
    assert_eq!(mkv_info.video_streams[0].codec, "hevc");
    assert_eq!(mkv_info.video_streams[0].width, Some(1920));
    assert_eq!(mkv_info.video_streams[0].height, Some(1080));
    assert!(mkv_info.video_streams[0].profile.is_some());
    assert!(mkv_info.video_streams[0].bit_depth.is_some());
}

struct InMemoryByteSource(Vec<u8>);

impl ByteSource for InMemoryByteSource {
    fn len(&self) -> Option<u64> {
        Some(self.0.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        let start = usize::try_from(offset).map_err(|_| SourceError::OffsetOverflow)?;
        if start >= self.0.len() || buf.is_empty() {
            return Ok(0);
        }
        let n = (self.0.len() - start).min(buf.len());
        buf[..n].copy_from_slice(&self.0[start..start + n]);
        Ok(n)
    }
}

#[test]
fn media_session_open_source_decodes_seeks_and_extracts_subtitles() {
    let bytes = std::fs::read(fixture("small_b.mp4")).expect("read small_b.mp4");
    let buffered = BufferedByteSource::new(
        Arc::new(InMemoryByteSource(bytes)),
        BufferedConfig {
            chunk_size: 4096,
            max_cache_bytes: 256 * 1024,
            read_ahead_chunks: 2,
        },
    );

    let mut session = MediaSession::open_source(Box::new(buffered), Some("mp4"))
        .expect("open MediaSession from BufferedByteSource");
    assert!(session.has_video());

    let mut video_frames = 0usize;
    while video_frames < 5 {
        match session.next_output().expect("decode output") {
            Some(MediaOutput::Video(_)) => video_frames += 1,
            Some(MediaOutput::Audio(_)) => {}
            None => break,
        }
    }
    assert_eq!(video_frames, 5);

    // Accurate seek rebuilds the FormatReader over the same ByteSource cleanly.
    let outcome = session.seek(0.5).expect("seek on ByteSource");
    assert!(outcome.actual_seconds >= 0.45);
    let after = session
        .next_output()
        .expect("post-seek output")
        .expect("expected output after seek");
    assert!(after.pts() >= 0);

    // Subtitle extraction and secondary subtitle selection over ByteSource.
    let mkv_bytes = std::fs::read(fixture("ass_cues.mkv")).expect("read ass_cues.mkv");
    let mut sub_session =
        MediaSession::open_source(Box::new(InMemoryByteSource(mkv_bytes)), Some("mkv"))
            .expect("open ass_cues.mkv via ByteSource");
    let sub_tracks = sub_session.subtitle_tracks();
    assert!(!sub_tracks.is_empty());
    let first_id = sub_tracks[0].id;
    sub_session
        .select_secondary_subtitle_track(Some(first_id))
        .expect("select secondary subtitle");
    assert_eq!(
        sub_session.selected_secondary_subtitle_track(),
        Some(first_id)
    );
    let extracted = sub_session
        .extract_all_subtitles()
        .expect("extract subtitles from ByteSource");
    assert!(!extracted.is_empty());
    assert!(!extracted[0].cues.is_empty());
}
