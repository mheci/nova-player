//! Pure-Rust media metadata & HDR probe (`MediaInfo`), eliminating `ffprobe`
//! for local files and seekable [`nova_source::ByteSource`] streams.
//!
//! Includes spec-compliant H.264 (ITU-T H.264) and HEVC (ITU-T H.265) SPS +
//! VUI bitstream parsing for exact profile, level, bit depth, chroma
//! subsampling, color primaries, transfer characteristics (SDR / PQ / HLG),
//! matrix coefficients, full-range flag, and HDR10 detection.

use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use nova_source::ByteSource;

use crate::bitstream::{parse_avcc, parse_hvcc};
use crate::chapter::MediaChapter;
use crate::demux::MediaFile;
use crate::error::MediaError;
use crate::track::{Track, TrackKind};

/// ISO/IEC 23091-4 / ITU-T H.273 colour primaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ColorPrimaries {
    #[default]
    Unknown,
    Bt709,
    Bt470M,
    Bt470Bg,
    Bt601,
    Film,
    Bt2020,
    Smpte428,
    DciP3,
    DisplayP3,
    Other(u8),
}

impl ColorPrimaries {
    pub fn from_iso_code(code: u8) -> Self {
        match code {
            0 | 2 => Self::Unknown,
            1 => Self::Bt709,
            4 => Self::Bt470M,
            5 => Self::Bt470Bg,
            6 | 7 => Self::Bt601,
            8 => Self::Film,
            9 => Self::Bt2020,
            10 => Self::Smpte428,
            11 => Self::DciP3,
            12 => Self::DisplayP3,
            other => Self::Other(other),
        }
    }
}

/// ISO/IEC 23091-4 / ITU-T H.273 transfer characteristics.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TransferCharacteristics {
    #[default]
    Unknown,
    Sdr,
    Bt470M,
    Bt470Bg,
    Linear,
    Srgb,
    Pq,
    Hlg,
    Other(u8),
}

impl TransferCharacteristics {
    pub fn from_iso_code(code: u8) -> Self {
        match code {
            0 | 2 => Self::Unknown,
            1 | 6 | 7 | 14 | 15 => Self::Sdr,
            4 => Self::Bt470M,
            5 => Self::Bt470Bg,
            8 => Self::Linear,
            13 => Self::Srgb,
            16 => Self::Pq,
            18 => Self::Hlg,
            other => Self::Other(other),
        }
    }

    /// True for HDR transfer functions (SMPTE ST 2084 PQ or ARIB STD-B67 HLG).
    pub fn is_hdr(self) -> bool {
        matches!(self, Self::Pq | Self::Hlg)
    }
}

/// ISO/IEC 23091-4 / ITU-T H.273 matrix coefficients.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MatrixCoefficients {
    #[default]
    Unknown,
    Identity,
    Bt709,
    Fcc,
    Bt470Bg,
    Bt601,
    YCgCo,
    Bt2020Ncl,
    Bt2020Cl,
    ICtCp,
    Other(u8),
}

impl MatrixCoefficients {
    pub fn from_iso_code(code: u8) -> Self {
        match code {
            0 => Self::Identity,
            1 => Self::Bt709,
            2 => Self::Unknown,
            4 => Self::Fcc,
            5 => Self::Bt470Bg,
            6 | 7 => Self::Bt601,
            8 => Self::YCgCo,
            9 => Self::Bt2020Ncl,
            10 => Self::Bt2020Cl,
            14 => Self::ICtCp,
            other => Self::Other(other),
        }
    }
}

/// Video chroma subsampling layout.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChromaSubsampling {
    #[default]
    Unknown,
    Monochrome,
    Yuv420,
    Yuv422,
    Yuv444,
}

impl ChromaSubsampling {
    fn from_idc(idc: u32) -> Self {
        match idc {
            0 => Self::Monochrome,
            1 => Self::Yuv420,
            2 => Self::Yuv422,
            3 => Self::Yuv444,
            _ => Self::Unknown,
        }
    }
}

/// Colorimetry and HDR metadata extracted from SPS VUI parameters.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ColorMetadata {
    pub primaries: ColorPrimaries,
    pub transfer: TransferCharacteristics,
    pub matrix: MatrixCoefficients,
    pub full_range: bool,
}

impl ColorMetadata {
    /// True when the transfer function is HDR (PQ or HLG).
    pub fn is_hdr(&self) -> bool {
        self.transfer.is_hdr()
    }

    /// True for HDR10 signaling (BT.2020 primaries + SMPTE ST 2084 PQ transfer).
    pub fn is_hdr10(&self) -> bool {
        self.primaries == ColorPrimaries::Bt2020 && self.transfer == TransferCharacteristics::Pq
    }
}

/// Parsed H.264 or HEVC Sequence Parameter Set + VUI metadata.
#[derive(Clone, Debug, PartialEq)]
pub struct SpsInfo {
    pub profile_idc: u8,
    pub profile_name: String,
    pub level_idc: u8,
    pub level_str: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub bit_depth_luma: u8,
    pub bit_depth_chroma: u8,
    pub chroma_subsampling: ChromaSubsampling,
    pub fps: Option<f64>,
    pub color: ColorMetadata,
    pub is_hdr: bool,
}

/// Detailed metadata for one video stream.
#[derive(Clone, Debug, PartialEq)]
pub struct VideoStreamInfo {
    pub track_id: u32,
    pub codec: String,
    pub profile: Option<String>,
    pub level: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    pub bit_depth: Option<u8>,
    pub chroma_subsampling: ChromaSubsampling,
    pub color: ColorMetadata,
    pub is_hdr: bool,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub time_base: Option<(u32, u32)>,
}

/// Detailed metadata for one audio stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AudioStreamInfo {
    pub track_id: u32,
    pub codec: String,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub bits_per_sample: Option<u32>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_commentary: bool,
    pub is_hearing_impaired: bool,
    pub time_base: Option<(u32, u32)>,
}

/// Detailed metadata for one subtitle stream.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubtitleStreamInfo {
    pub track_id: u32,
    pub codec: String,
    pub is_text: bool,
    pub language: Option<String>,
    pub title: Option<String>,
    pub is_default: bool,
    pub is_forced: bool,
    pub is_hearing_impaired: bool,
}

/// Full container, stream, chapter, and HDR metadata returned by
/// [`probe_media_info`] and [`probe_media_info_source`].
#[derive(Clone, Debug, PartialEq)]
pub struct MediaInfo {
    pub container_format: String,
    pub file_size: Option<u64>,
    pub duration_seconds: Option<f64>,
    pub overall_bitrate_bps: Option<u64>,
    pub chapters: Vec<MediaChapter>,
    pub video_streams: Vec<VideoStreamInfo>,
    pub audio_streams: Vec<AudioStreamInfo>,
    pub subtitle_streams: Vec<SubtitleStreamInfo>,
}

impl MediaInfo {
    /// True if any video stream signals HDR (PQ or HLG).
    pub fn has_hdr(&self) -> bool {
        self.video_streams.iter().any(|v| v.is_hdr)
    }

    /// Default (or first) video stream.
    pub fn primary_video(&self) -> Option<&VideoStreamInfo> {
        self.video_streams
            .iter()
            .find(|v| v.is_default)
            .or_else(|| self.video_streams.first())
    }

    /// Default (or first) audio stream.
    pub fn primary_audio(&self) -> Option<&AudioStreamInfo> {
        self.audio_streams
            .iter()
            .find(|a| a.is_default)
            .or_else(|| self.audio_streams.first())
    }
}

/// Probe container, streams, chapters, and H.264/HEVC SPS/VUI HDR metadata
/// from a local file without spawning `ffprobe`.
pub fn probe_media_info(path: &str) -> Result<MediaInfo, MediaError> {
    let mut header = [0u8; 64];
    let (file_size, header_len) = {
        let mut file = File::open(path)?;
        let len = file.metadata().ok().map(|m| m.len());
        let n = file.read(&mut header).unwrap_or(0);
        (len, n)
    };
    let ext = Path::new(path).extension().and_then(|e| e.to_str());
    let container_format = detect_container_format(&header[..header_len], ext);
    let media = MediaFile::open(path)?;
    Ok(build_media_info(&media, container_format, file_size))
}

/// Probe container, streams, chapters, and H.264/HEVC SPS/VUI HDR metadata
/// from any boxed [`nova_source::ByteSource`].
pub fn probe_media_info_source(
    source: Box<dyn ByteSource>,
    hint: Option<&str>,
) -> Result<MediaInfo, MediaError> {
    probe_media_info_arc(Arc::from(source), hint)
}

/// Probe container, streams, chapters, and H.264/HEVC SPS/VUI HDR metadata
/// from a shared [`nova_source::ByteSource`].
pub fn probe_media_info_arc(
    source: Arc<dyn ByteSource>,
    hint: Option<&str>,
) -> Result<MediaInfo, MediaError> {
    let mut header = [0u8; 64];
    let header_len = source.read_at(0, &mut header).unwrap_or(0);
    let file_size = source.len();
    let container_format = detect_container_format(&header[..header_len], hint);
    let media = MediaFile::open_arc_source(source, hint)?;
    Ok(build_media_info(&media, container_format, file_size))
}

/// Build [`MediaInfo`] from an already-open [`MediaFile`].
pub fn media_info_from_file(
    media: &MediaFile,
    container_format: String,
    file_size: Option<u64>,
) -> MediaInfo {
    build_media_info(media, container_format, file_size)
}

fn build_media_info(
    media: &MediaFile,
    container_format: String,
    file_size: Option<u64>,
) -> MediaInfo {
    let duration_seconds = media.duration_seconds();
    let overall_bitrate_bps = match (file_size, duration_seconds) {
        (Some(bytes), Some(dur)) if dur.is_finite() && dur > 0.0 => {
            Some(((bytes as f64 * 8.0) / dur).round() as u64)
        }
        _ => None,
    };

    let mut video_streams = Vec::new();
    let mut audio_streams = Vec::new();
    let mut subtitle_streams = Vec::new();

    for track in media.tracks() {
        match track.kind {
            TrackKind::Video => video_streams.push(build_video_stream_info(track)),
            TrackKind::Audio => audio_streams.push(build_audio_stream_info(track)),
            TrackKind::Subtitle => subtitle_streams.push(build_subtitle_stream_info(track)),
            TrackKind::Other => {}
        }
    }

    MediaInfo {
        container_format,
        file_size,
        duration_seconds,
        overall_bitrate_bps,
        chapters: media.chapters().to_vec(),
        video_streams,
        audio_streams,
        subtitle_streams,
    }
}

fn build_video_stream_info(track: &Track) -> VideoStreamInfo {
    let sps = track
        .extra_data
        .as_deref()
        .and_then(|extra| match track.codec.as_str() {
            "h264" => parse_h264_sps_from_extra_data(extra),
            "hevc" => parse_hevc_sps_from_extra_data(extra),
            _ => None,
        });

    let width = sps
        .as_ref()
        .and_then(|s| s.width)
        .or_else(|| track.width.map(u32::from));
    let height = sps
        .as_ref()
        .and_then(|s| s.height)
        .or_else(|| track.height.map(u32::from));
    let color = sps.as_ref().map(|s| s.color).unwrap_or_default();
    let is_hdr = sps.as_ref().is_some_and(|s| s.is_hdr);

    VideoStreamInfo {
        track_id: track.id,
        codec: track.codec.clone(),
        profile: sps.as_ref().map(|s| s.profile_name.clone()),
        level: sps.as_ref().map(|s| s.level_str.clone()),
        width,
        height,
        fps: sps.as_ref().and_then(|s| s.fps),
        bit_depth: sps.as_ref().map(|s| s.bit_depth_luma),
        chroma_subsampling: sps
            .as_ref()
            .map(|s| s.chroma_subsampling)
            .unwrap_or_default(),
        color,
        is_hdr,
        language: track.language.clone(),
        title: track.title.clone(),
        is_default: track.is_default,
        is_forced: track.is_forced,
        time_base: track.time_base,
    }
}

fn build_audio_stream_info(track: &Track) -> AudioStreamInfo {
    AudioStreamInfo {
        track_id: track.id,
        codec: track.codec.clone(),
        sample_rate: track.sample_rate,
        channels: track.channels,
        bits_per_sample: track.bits_per_sample,
        language: track.language.clone(),
        title: track.title.clone(),
        is_default: track.is_default,
        is_forced: track.is_forced,
        is_commentary: track.is_commentary,
        is_hearing_impaired: track.is_hearing_impaired,
        time_base: track.time_base,
    }
}

fn build_subtitle_stream_info(track: &Track) -> SubtitleStreamInfo {
    let is_text = matches!(
        track.codec.as_str(),
        "mov_text" | "srt" | "utf8" | "ass" | "ssa" | "webvtt"
    );
    SubtitleStreamInfo {
        track_id: track.id,
        codec: track.codec.clone(),
        is_text,
        language: track.language.clone(),
        title: track.title.clone(),
        is_default: track.is_default,
        is_forced: track.is_forced,
        is_hearing_impaired: track.is_hearing_impaired,
    }
}

fn detect_container_format(header: &[u8], hint: Option<&str>) -> String {
    if header.len() >= 12 && &header[4..8] == b"ftyp" {
        let brand = &header[8..12];
        if brand == b"qt  " {
            return "mov".to_owned();
        }
        return "mp4".to_owned();
    }
    if header.len() >= 4 && header[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        if header.windows(4).any(|w| w == b"webm") {
            return "webm".to_owned();
        }
        return "mkv".to_owned();
    }
    if header.len() >= 4 && &header[..4] == b"fLaC" {
        return "flac".to_owned();
    }
    if header.len() >= 12 && &header[..4] == b"RIFF" && &header[8..12] == b"WAVE" {
        return "wav".to_owned();
    }
    if header.len() >= 4 && &header[..4] == b"OggS" {
        return "ogg".to_owned();
    }
    if header.len() >= 3 && &header[..3] == b"ID3" {
        return "mp3".to_owned();
    }
    if header.len() >= 2 && header[0] == 0xFF && (header[1] & 0xE0) == 0xE0 {
        if (header[1] & 0x06) == 0 {
            return "aac".to_owned();
        }
        return "mp3".to_owned();
    }
    if !header.is_empty() && header[0] == 0x47 {
        return "mpegts".to_owned();
    }
    hint.map(|h| h.trim_start_matches('.').to_ascii_lowercase())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "unknown".to_owned())
}

/// Extract and parse the first H.264 SPS from `avcC` or Annex-B extra data.
pub fn parse_h264_sps_from_extra_data(extra: &[u8]) -> Option<SpsInfo> {
    if let Ok((_, sps_list, _)) = parse_avcc(extra) {
        if let Some(sps) = sps_list.first() {
            if let Some(info) = parse_h264_sps(sps) {
                return Some(info);
            }
        }
    }
    for nal in iter_annexb_nals(extra) {
        if !nal.is_empty() && (nal[0] & 0x1f) == 7 {
            if let Some(info) = parse_h264_sps(nal) {
                return Some(info);
            }
        }
    }
    None
}

/// Extract and parse the first HEVC SPS from `hvcC` or Annex-B extra data.
pub fn parse_hevc_sps_from_extra_data(extra: &[u8]) -> Option<SpsInfo> {
    if let Ok((_, _, sps_list, _)) = parse_hvcc(extra) {
        if let Some(sps) = sps_list.first() {
            if let Some(info) = parse_hevc_sps(sps) {
                return Some(info);
            }
        }
    }
    for nal in iter_annexb_nals(extra) {
        if nal.len() >= 2 && ((nal[0] >> 1) & 0x3f) == 33 {
            if let Some(info) = parse_hevc_sps(nal) {
                return Some(info);
            }
        }
    }
    None
}

/// Parse an H.264 SPS NAL unit (raw NAL starting with `0x67`/type 7, or
/// Annex-B start-code prefixed) including VUI colorimetry and timing info.
pub fn parse_h264_sps(nal: &[u8]) -> Option<SpsInfo> {
    let nal = strip_start_code(nal);
    if nal.len() < 4 || (nal[0] & 0x80) != 0 || (nal[0] & 0x1f) != 7 {
        return None;
    }
    let rbsp = strip_emulation_prevention(&nal[1..]);
    let mut r = BitReader::new(&rbsp);

    let profile_idc = r.read_bits(8)? as u8;
    let constraint_flags = r.read_bits(8)? as u8;
    let level_idc = r.read_bits(8)? as u8;
    let _sps_id = r.read_ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = false;
    let mut bit_depth_luma = 8u8;
    let mut bit_depth_chroma = 8u8;

    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = r.read_ue()?;
        if chroma_format_idc > 3 {
            return None;
        }
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = r.read_bit()? != 0;
        }
        let bd_luma_minus8 = r.read_ue()?;
        let bd_chroma_minus8 = r.read_ue()?;
        if bd_luma_minus8 > 8 || bd_chroma_minus8 > 8 {
            return None;
        }
        bit_depth_luma = 8 + bd_luma_minus8 as u8;
        bit_depth_chroma = 8 + bd_chroma_minus8 as u8;
        let _qpprime_bypass = r.read_bit()?;
        let seq_scaling_matrix_present = r.read_bit()? != 0;
        if seq_scaling_matrix_present {
            let count = if chroma_format_idc != 3 { 8 } else { 12 };
            for i in 0..count {
                if r.read_bit()? != 0 {
                    let size = if i < 6 { 16 } else { 64 };
                    skip_h264_scaling_list(&mut r, size)?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = r.read_ue()?;
    let pic_order_cnt_type = r.read_ue()?;
    match pic_order_cnt_type {
        0 => {
            let _log2_max_poc_lsb_minus4 = r.read_ue()?;
        }
        1 => {
            let _delta_pic_order_always_zero = r.read_bit()?;
            let _offset_for_non_ref_pic = r.read_se()?;
            let _offset_for_top_to_bottom_field = r.read_se()?;
            let num_ref_frames_in_poc_cycle = r.read_ue()?;
            if num_ref_frames_in_poc_cycle > 256 {
                return None;
            }
            for _ in 0..num_ref_frames_in_poc_cycle {
                let _ = r.read_se()?;
            }
        }
        2 => {}
        _ => return None,
    }

    let _max_num_ref_frames = r.read_ue()?;
    let _gaps_in_frame_num_allowed = r.read_bit()?;
    let pic_width_in_mbs_minus1 = r.read_ue()?;
    let pic_height_in_map_units_minus1 = r.read_ue()?;
    let frame_mbs_only_flag = r.read_bit()? as u32;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field = r.read_bit()?;
    }
    let _direct_8x8_inference = r.read_bit()?;

    let mut crop_left = 0u32;
    let mut crop_right = 0u32;
    let mut crop_top = 0u32;
    let mut crop_bottom = 0u32;
    if r.read_bit()? != 0 {
        crop_left = r.read_ue()?;
        crop_right = r.read_ue()?;
        crop_top = r.read_ue()?;
        crop_bottom = r.read_ue()?;
    }

    let raw_w = pic_width_in_mbs_minus1.checked_add(1)?.checked_mul(16)?;
    let raw_h = (2 - frame_mbs_only_flag)
        .checked_mul(pic_height_in_map_units_minus1.checked_add(1)?)?
        .checked_mul(16)?;
    let chroma_array_type = if separate_colour_plane_flag {
        0
    } else {
        chroma_format_idc
    };
    let (crop_unit_x, crop_unit_y) = match chroma_array_type {
        0 => (1u32, 2 - frame_mbs_only_flag),
        1 => (2u32, 2 * (2 - frame_mbs_only_flag)),
        2 => (2u32, 2 - frame_mbs_only_flag),
        3 => (1u32, 2 - frame_mbs_only_flag),
        _ => (1u32, 1u32),
    };
    let width = raw_w
        .checked_sub(
            crop_left
                .saturating_add(crop_right)
                .saturating_mul(crop_unit_x),
        )
        .filter(|&w| w > 0);
    let height = raw_h
        .checked_sub(
            crop_top
                .saturating_add(crop_bottom)
                .saturating_mul(crop_unit_y),
        )
        .filter(|&h| h > 0);

    let mut color = ColorMetadata::default();
    let mut fps = None;

    if r.read_bit() == Some(1) {
        parse_h264_vui(&mut r, &mut color, &mut fps);
    }

    let profile_name = h264_profile_name(profile_idc, constraint_flags);
    let level_str = h264_level_str(profile_idc, constraint_flags, level_idc);
    let is_hdr = color.is_hdr();

    Some(SpsInfo {
        profile_idc,
        profile_name,
        level_idc,
        level_str,
        width,
        height,
        bit_depth_luma,
        bit_depth_chroma,
        chroma_subsampling: ChromaSubsampling::from_idc(chroma_format_idc),
        fps,
        color,
        is_hdr,
    })
}

fn parse_h264_vui(r: &mut BitReader<'_>, color: &mut ColorMetadata, fps: &mut Option<f64>) {
    let Some(aspect_present) = r.read_bit() else {
        return;
    };
    if aspect_present != 0 {
        let Some(idc) = r.read_bits(8) else { return };
        if idc == 255 && r.skip_bits(32).is_none() {
            return;
        }
    }
    let Some(overscan_present) = r.read_bit() else {
        return;
    };
    if overscan_present != 0 && r.read_bit().is_none() {
        return;
    }
    let Some(video_signal_present) = r.read_bit() else {
        return;
    };
    if video_signal_present != 0 {
        if r.skip_bits(3).is_none() {
            return;
        }
        let Some(full_range) = r.read_bit() else {
            return;
        };
        color.full_range = full_range != 0;
        let Some(colour_desc_present) = r.read_bit() else {
            return;
        };
        if colour_desc_present != 0 {
            let (Some(prim), Some(trc), Some(mat)) =
                (r.read_bits(8), r.read_bits(8), r.read_bits(8))
            else {
                return;
            };
            color.primaries = ColorPrimaries::from_iso_code(prim as u8);
            color.transfer = TransferCharacteristics::from_iso_code(trc as u8);
            color.matrix = MatrixCoefficients::from_iso_code(mat as u8);
        }
    }
    let Some(chroma_loc_present) = r.read_bit() else {
        return;
    };
    if chroma_loc_present != 0 && (r.read_ue().is_none() || r.read_ue().is_none()) {
        return;
    }
    let Some(timing_present) = r.read_bit() else {
        return;
    };
    if timing_present != 0 {
        if let (Some(num_units_in_tick), Some(time_scale), Some(_fixed)) =
            (r.read_bits(32), r.read_bits(32), r.read_bit())
        {
            if num_units_in_tick > 0 && time_scale > 0 {
                let candidate = f64::from(time_scale) / (2.0 * f64::from(num_units_in_tick));
                if candidate.is_finite() && candidate > 0.0 && candidate <= 1000.0 {
                    *fps = Some(candidate);
                }
            }
        }
    }
}

fn skip_h264_scaling_list(r: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta = r.read_se()?;
            next_scale = (last_scale + delta + 256) % 256;
        }
        if next_scale != 0 {
            last_scale = next_scale;
        }
    }
    Some(())
}

fn h264_profile_name(profile_idc: u8, constraint_flags: u8) -> String {
    match profile_idc {
        66 if (constraint_flags & 0x40) != 0 => "Constrained Baseline".to_owned(),
        66 => "Baseline".to_owned(),
        77 => "Main".to_owned(),
        88 => "Extended".to_owned(),
        100 => "High".to_owned(),
        110 => "High 10".to_owned(),
        122 => "High 4:2:2".to_owned(),
        244 => "High 4:4:4 Predictive".to_owned(),
        44 => "CAVLC 4:4:4 Intra".to_owned(),
        other => format!("Profile {other}"),
    }
}

fn h264_level_str(profile_idc: u8, constraint_flags: u8, level_idc: u8) -> String {
    if level_idc == 11 && (constraint_flags & 0x10) != 0 && matches!(profile_idc, 66 | 77 | 88) {
        return "1b".to_owned();
    }
    format!("{}.{}", level_idc / 10, level_idc % 10)
}

/// Parse an HEVC (H.265) SPS NAL unit (raw NAL starting with 2-byte header of
/// type 33, or Annex-B start-code prefixed) including VUI colorimetry (BT.2020,
/// PQ/HDR10, HLG, full range) and timing info.
pub fn parse_hevc_sps(nal: &[u8]) -> Option<SpsInfo> {
    let nal = strip_start_code(nal);
    if nal.len() < 4 || (nal[0] & 0x80) != 0 || ((nal[0] >> 1) & 0x3f) != 33 {
        return None;
    }
    let rbsp = strip_emulation_prevention(&nal[2..]);
    let mut r = BitReader::new(&rbsp);

    let _vps_id = r.read_bits(4)?;
    let max_sub_layers_minus1 = r.read_bits(3)? as usize;
    if max_sub_layers_minus1 > 6 {
        return None;
    }
    let _temporal_id_nesting_flag = r.read_bit()?;

    // profile_tier_level(1, sps_max_sub_layers_minus1)
    let _general_profile_space = r.read_bits(2)?;
    let _general_tier_flag = r.read_bit()?;
    let general_profile_idc = r.read_bits(5)? as u8;
    r.skip_bits(32)?; // general_profile_compatibility_flag[32]
    r.skip_bits(48)?; // general_constraint_indicator_flags
    let general_level_idc = r.read_bits(8)? as u8;

    let mut sub_layer_profile_present = [false; 7];
    let mut sub_layer_level_present = [false; 7];
    for i in 0..max_sub_layers_minus1 {
        sub_layer_profile_present[i] = r.read_bit()? != 0;
        sub_layer_level_present[i] = r.read_bit()? != 0;
    }
    if max_sub_layers_minus1 > 0 {
        r.skip_bits((8 - max_sub_layers_minus1) * 2)?;
    }
    for i in 0..max_sub_layers_minus1 {
        if sub_layer_profile_present[i] {
            r.skip_bits(88)?;
        }
        if sub_layer_level_present[i] {
            r.skip_bits(8)?;
        }
    }

    let _sps_id = r.read_ue()?;
    let chroma_format_idc = r.read_ue()?;
    if chroma_format_idc > 3 {
        return None;
    }
    if chroma_format_idc == 3 {
        let _separate_colour_plane = r.read_bit()?;
    }
    let pic_width = r.read_ue()?;
    let pic_height = r.read_ue()?;
    let mut crop_left = 0u32;
    let mut crop_right = 0u32;
    let mut crop_top = 0u32;
    let mut crop_bottom = 0u32;
    if r.read_bit()? != 0 {
        crop_left = r.read_ue()?;
        crop_right = r.read_ue()?;
        crop_top = r.read_ue()?;
        crop_bottom = r.read_ue()?;
    }
    let (sub_width_c, sub_height_c) = match chroma_format_idc {
        1 => (2u32, 2u32),
        2 => (2u32, 1u32),
        _ => (1u32, 1u32),
    };
    let width = pic_width
        .checked_sub(
            crop_left
                .saturating_add(crop_right)
                .saturating_mul(sub_width_c),
        )
        .filter(|&w| w > 0);
    let height = pic_height
        .checked_sub(
            crop_top
                .saturating_add(crop_bottom)
                .saturating_mul(sub_height_c),
        )
        .filter(|&h| h > 0);

    let bd_luma_minus8 = r.read_ue()?;
    let bd_chroma_minus8 = r.read_ue()?;
    if bd_luma_minus8 > 8 || bd_chroma_minus8 > 8 {
        return None;
    }
    let bit_depth_luma = 8 + bd_luma_minus8 as u8;
    let bit_depth_chroma = 8 + bd_chroma_minus8 as u8;

    let log2_max_poc_lsb_minus4 = r.read_ue()?;
    if log2_max_poc_lsb_minus4 > 12 {
        return None;
    }

    let mut color = ColorMetadata::default();
    let mut fps = None;

    // Parse the remaining SPS fields up to VUI; if an optional tail is
    // truncated on a minimal SPS, we still return the core profile/depth/size.
    let _ = parse_hevc_sps_tail(
        &mut r,
        max_sub_layers_minus1,
        log2_max_poc_lsb_minus4,
        &mut color,
        &mut fps,
    );

    let profile_name = hevc_profile_name(general_profile_idc);
    let level_str = hevc_level_str(general_level_idc);
    let is_hdr = color.is_hdr();

    Some(SpsInfo {
        profile_idc: general_profile_idc,
        profile_name,
        level_idc: general_level_idc,
        level_str,
        width,
        height,
        bit_depth_luma,
        bit_depth_chroma,
        chroma_subsampling: ChromaSubsampling::from_idc(chroma_format_idc),
        fps,
        color,
        is_hdr,
    })
}

fn parse_hevc_sps_tail(
    r: &mut BitReader<'_>,
    max_sub_layers_minus1: usize,
    log2_max_poc_lsb_minus4: u32,
    color: &mut ColorMetadata,
    fps: &mut Option<f64>,
) -> Option<()> {
    let sub_layer_ordering_present = r.read_bit()? != 0;
    let start_layer = if sub_layer_ordering_present {
        0
    } else {
        max_sub_layers_minus1
    };
    for _ in start_layer..=max_sub_layers_minus1 {
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
    }

    // 6 coding / transform block size parameters.
    for _ in 0..6 {
        let _ = r.read_ue()?;
    }

    let scaling_list_enabled = r.read_bit()? != 0;
    if scaling_list_enabled && r.read_bit()? != 0 {
        skip_hevc_scaling_list_data(r)?;
    }

    let _amp_enabled = r.read_bit()?;
    let _sao_enabled = r.read_bit()?;
    if r.read_bit()? != 0 {
        // pcm_enabled_flag
        r.skip_bits(8)?; // pcm_sample_bit_depth_luma/chroma_minus1
        let _ = r.read_ue()?;
        let _ = r.read_ue()?;
        let _ = r.read_bit()?;
    }

    let num_short_term_rps = r.read_ue()? as usize;
    if num_short_term_rps > 64 {
        return None;
    }
    let mut num_delta_pocs = Vec::with_capacity(num_short_term_rps);
    for idx in 0..num_short_term_rps {
        let count = skip_hevc_st_ref_pic_set(r, idx, &num_delta_pocs)?;
        num_delta_pocs.push(count);
    }

    if r.read_bit()? != 0 {
        // long_term_ref_pics_present_flag
        let num_lt = r.read_ue()? as usize;
        if num_lt > 32 {
            return None;
        }
        let poc_bits = (log2_max_poc_lsb_minus4 + 4) as usize;
        for _ in 0..num_lt {
            r.skip_bits(poc_bits + 1)?;
        }
    }

    let _sps_temporal_mvp = r.read_bit()?;
    let _strong_intra_smoothing = r.read_bit()?;

    if r.read_bit()? != 0 {
        parse_hevc_vui(r, color, fps);
    }
    Some(())
}

fn skip_hevc_scaling_list_data(r: &mut BitReader<'_>) -> Option<()> {
    for size_id in 0..4usize {
        let step = if size_id == 3 { 3 } else { 1 };
        let mut matrix_id = 0usize;
        while matrix_id < 6 {
            if r.read_bit()? == 0 {
                let _delta_id = r.read_ue()?;
            } else {
                let coef_num = (1usize << (4 + (size_id << 1))).min(64);
                if size_id > 1 {
                    let _dc_coef = r.read_se()?;
                }
                for _ in 0..coef_num {
                    let _delta_coef = r.read_se()?;
                }
            }
            matrix_id += step;
        }
    }
    Some(())
}

/// ITU-T H.265 Section 7.3.7 `st_ref_pic_set(stRpsIdx)`.
/// Returns `NumDeltaPocs[stRpsIdx]`.
fn skip_hevc_st_ref_pic_set(
    r: &mut BitReader<'_>,
    idx: usize,
    prev_num_delta_pocs: &[usize],
) -> Option<usize> {
    let inter_pred = if idx != 0 { r.read_bit()? != 0 } else { false };
    if inter_pred {
        let delta_idx_minus1 = 0usize; // inside SPS, stRpsIdx < num_short_term_ref_pic_sets
        let ref_idx = idx.checked_sub(delta_idx_minus1 + 1)?;
        let ref_num_delta = *prev_num_delta_pocs.get(ref_idx)?;
        let _delta_rps_sign = r.read_bit()?;
        let _abs_delta_rps_minus1 = r.read_ue()?;
        let mut num_delta = 0usize;
        for _ in 0..=ref_num_delta {
            let used = r.read_bit()? != 0;
            if used {
                num_delta += 1;
            } else if r.read_bit()? != 0 {
                // use_delta_flag[j]
                num_delta += 1;
            }
        }
        Some(num_delta)
    } else {
        let num_neg = r.read_ue()? as usize;
        let num_pos = r.read_ue()? as usize;
        if num_neg > 64 || num_pos > 64 {
            return None;
        }
        for _ in 0..num_neg {
            let _ = r.read_ue()?;
            let _ = r.read_bit()?;
        }
        for _ in 0..num_pos {
            let _ = r.read_ue()?;
            let _ = r.read_bit()?;
        }
        Some(num_neg + num_pos)
    }
}

fn parse_hevc_vui(r: &mut BitReader<'_>, color: &mut ColorMetadata, fps: &mut Option<f64>) {
    let Some(aspect_present) = r.read_bit() else {
        return;
    };
    if aspect_present != 0 {
        let Some(idc) = r.read_bits(8) else { return };
        if idc == 255 && r.skip_bits(32).is_none() {
            return;
        }
    }
    let Some(overscan_present) = r.read_bit() else {
        return;
    };
    if overscan_present != 0 && r.read_bit().is_none() {
        return;
    }
    let Some(video_signal_present) = r.read_bit() else {
        return;
    };
    if video_signal_present != 0 {
        if r.skip_bits(3).is_none() {
            return;
        }
        let Some(full_range) = r.read_bit() else {
            return;
        };
        color.full_range = full_range != 0;
        let Some(colour_desc_present) = r.read_bit() else {
            return;
        };
        if colour_desc_present != 0 {
            let (Some(prim), Some(trc), Some(mat)) =
                (r.read_bits(8), r.read_bits(8), r.read_bits(8))
            else {
                return;
            };
            color.primaries = ColorPrimaries::from_iso_code(prim as u8);
            color.transfer = TransferCharacteristics::from_iso_code(trc as u8);
            color.matrix = MatrixCoefficients::from_iso_code(mat as u8);
        }
    }
    let Some(chroma_loc_present) = r.read_bit() else {
        return;
    };
    if chroma_loc_present != 0 && (r.read_ue().is_none() || r.read_ue().is_none()) {
        return;
    }
    if r.skip_bits(3).is_none() {
        // neutral_chroma_indication_flag, field_seq_flag, frame_field_info_present_flag
        return;
    }
    let Some(default_display_window) = r.read_bit() else {
        return;
    };
    if default_display_window != 0 {
        for _ in 0..4 {
            if r.read_ue().is_none() {
                return;
            }
        }
    }
    let Some(timing_present) = r.read_bit() else {
        return;
    };
    if timing_present != 0 {
        if let (Some(num_units_in_tick), Some(time_scale)) = (r.read_bits(32), r.read_bits(32)) {
            if num_units_in_tick > 0 && time_scale > 0 {
                let candidate = f64::from(time_scale) / f64::from(num_units_in_tick);
                if candidate.is_finite() && candidate > 0.0 && candidate <= 1000.0 {
                    *fps = Some(candidate);
                }
            }
        }
    }
}

fn hevc_profile_name(profile_idc: u8) -> String {
    match profile_idc {
        1 => "Main".to_owned(),
        2 => "Main 10".to_owned(),
        3 => "Main Still Picture".to_owned(),
        4 => "Format Range Extensions".to_owned(),
        5 => "High Throughput".to_owned(),
        other => format!("Profile {other}"),
    }
}

fn hevc_level_str(level_idc: u8) -> String {
    format!("{}.{}", level_idc / 30, (level_idc % 30) / 3)
}

fn strip_start_code(nal: &[u8]) -> &[u8] {
    if let Some(rest) = nal.strip_prefix(&[0, 0, 0, 1]) {
        rest
    } else if let Some(rest) = nal.strip_prefix(&[0, 0, 1]) {
        rest
    } else {
        nal
    }
}

fn iter_annexb_nals(data: &[u8]) -> Vec<&[u8]> {
    let mut nals = Vec::new();
    let mut pos = 0usize;
    while pos + 2 < data.len() {
        if data[pos] == 0 && data[pos + 1] == 0 && data[pos + 2] == 1 {
            let start = pos + 3;
            let mut end = start;
            while end + 2 < data.len()
                && !(data[end] == 0 && data[end + 1] == 0 && data[end + 2] == 1)
            {
                end += 1;
            }
            let mut trim_end = end;
            while trim_end > start && data[trim_end - 1] == 0 {
                trim_end -= 1;
            }
            if trim_end > start {
                nals.push(&data[start..trim_end]);
            }
            pos = end;
        } else {
            pos += 1;
        }
    }
    nals
}

fn strip_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0u8;
    for &byte in data {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        if byte == 0x00 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit_pos: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit_pos: 0 }
    }

    fn total_bits(&self) -> usize {
        self.data.len().saturating_mul(8)
    }

    fn read_bit(&mut self) -> Option<u8> {
        if self.bit_pos >= self.total_bits() {
            return None;
        }
        let byte = self.data[self.bit_pos >> 3];
        let shift = 7 - (self.bit_pos & 7);
        self.bit_pos += 1;
        Some((byte >> shift) & 1)
    }

    fn read_bits(&mut self, n: u8) -> Option<u32> {
        let count = n as usize;
        if count == 0 {
            return Some(0);
        }
        if count > 32 || self.bit_pos.checked_add(count)? > self.total_bits() {
            return None;
        }
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Some(value)
    }

    fn skip_bits(&mut self, count: usize) -> Option<()> {
        let next = self.bit_pos.checked_add(count)?;
        if next > self.total_bits() {
            return None;
        }
        self.bit_pos = next;
        Some(())
    }

    fn read_ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        while self.read_bit()? == 0 {
            leading_zeros += 1;
            if leading_zeros > 31 {
                return None;
            }
        }
        if leading_zeros == 0 {
            return Some(0);
        }
        let suffix = u64::from(self.read_bits(leading_zeros as u8)?);
        let value = ((1u64 << leading_zeros) - 1) + suffix;
        u32::try_from(value).ok()
    }

    fn read_se(&mut self) -> Option<i32> {
        let code = self.read_ue()?;
        let mag = i64::from(code.div_ceil(2));
        let signed = if code % 2 == 1 { mag } else { -mag };
        i32::try_from(signed).ok()
    }
}
