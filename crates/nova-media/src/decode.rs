use std::sync::Arc;

use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::error::MediaError;
use crate::frame::{AudioBlock, VideoFrame, VideoPicture};
use crate::packet::Packet;
use rusty_h264_common::YuvFrame;
use rusty_h264_decoder::Sps;
use symphonia::core::codecs::audio::{
    well_known as audio_ids, AudioCodecId, AudioCodecParameters,
    AudioDecoder as SymphoniaAudioDecoder, AudioDecoderOptions,
};
use symphonia::core::errors::Error as SymError;
use symphonia::core::packet::{Packet as SymPacket, PacketRef};
use symphonia::core::units::{Duration as SymDuration, Timestamp as SymTimestamp};

/// H.264 DPB ceiling for the levels this spike targets. The actual buffer is
/// derived from the SPS and never exceeds this.
const MAX_REORDER: usize = 16;

/// Maximum coded frame width or height accepted by the pure-Rust video decoders (8K DCI).
pub const MAX_VIDEO_DIMENSION: u32 = 8192;

/// Maximum coded luma pixel area accepted per video frame (8192 x 4320, ~53 MiB YUV420p).
pub const MAX_VIDEO_PIXELS: u64 = 8192 * 4320;

pub(crate) fn validate_video_dimensions(width: u32, height: u32) -> Result<(), MediaError> {
    if width == 0
        || height == 0
        || width > MAX_VIDEO_DIMENSION
        || height > MAX_VIDEO_DIMENSION
        || (width as u64) * (height as u64) > MAX_VIDEO_PIXELS
    {
        return Err(MediaError::Unsupported(format!(
            "video dimensions {width}x{height} exceed 8K safety cap ({MAX_VIDEO_DIMENSION} max edge, {MAX_VIDEO_PIXELS} max pixels)"
        )));
    }
    Ok(())
}

fn validate_annexb_sps_dimensions(annexb: &[u8], codec: VideoCodec) -> Result<(), MediaError> {
    let mut i = 0usize;
    while i + 3 < annexb.len() {
        let sc_len = if annexb[i] == 0 && annexb[i + 1] == 0 && annexb[i + 2] == 1 {
            3
        } else if i + 4 < annexb.len()
            && annexb[i] == 0
            && annexb[i + 1] == 0
            && annexb[i + 2] == 0
            && annexb[i + 3] == 1
        {
            4
        } else {
            i += 1;
            continue;
        };
        let start = i + sc_len;
        let mut end = start;
        while end + 2 < annexb.len() {
            if annexb[end] == 0
                && annexb[end + 1] == 0
                && (annexb[end + 2] == 1
                    || (end + 3 < annexb.len() && annexb[end + 2] == 0 && annexb[end + 3] == 1))
            {
                break;
            }
            end += 1;
        }
        if end + 2 >= annexb.len() {
            end = annexb.len();
        }
        let nal = &annexb[start..end];
        if !nal.is_empty() {
            match codec {
                VideoCodec::H264 if (nal[0] & 0x1f) == 7 => {
                    if let Some(sps) = crate::probe::parse_h264_sps(nal) {
                        if let (Some(w), Some(h)) = (sps.width, sps.height) {
                            validate_video_dimensions(w, h)?;
                        }
                    }
                }
                VideoCodec::H265 if nal.len() >= 2 && ((nal[0] >> 1) & 0x3f) == 33 => {
                    if let Some(sps) = crate::probe::parse_hevc_sps(nal) {
                        if let (Some(w), Some(h)) = (sps.width, sps.height) {
                            validate_video_dimensions(w, h)?;
                        }
                    }
                }
                _ => {}
            }
        }
        i = end;
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

/// POC, picture, PTS and duration in the packet's timebase units.
type ReorderEntry = (i32, YuvFrame, i64, u64);

pub struct VideoDecoder {
    codec: VideoCodec,
    h264: Option<rusty_h264_decoder::Decoder>,
    h265: Option<rusty_h265::Decoder>,
    param_sets: Vec<u8>,
    format: BitstreamFormat,
    reorder_capacity: usize,
    reorder: Vec<ReorderEntry>,
}

fn format_from_config(
    codec: VideoCodec,
    extra_data: Option<&[u8]>,
) -> Result<BitstreamFormat, MediaError> {
    let Some(data) = extra_data else {
        return Ok(BitstreamFormat::AnnexB);
    };
    let length = match codec {
        VideoCodec::H264 => bitstream::parse_avcc(data)?.0,
        VideoCodec::H265 => bitstream::parse_hvcc(data)?.0,
    };
    Ok(BitstreamFormat::LengthPrefixed(NalLengthSize::from_bytes(
        length,
    )?))
}

/// Remove emulation-prevention bytes from an SPS NAL body.
fn rbsp(nal: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(nal.len());
    let mut zeros = 0usize;
    for &b in nal {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        out.push(b);
        zeros = if b == 0 { zeros + 1 } else { 0 };
    }
    out
}

fn reorder_capacity(extra_data: Option<&[u8]>) -> usize {
    let Some(data) = extra_data else {
        return MAX_REORDER;
    };
    let Ok((_, sps_list, _)) = bitstream::parse_avcc(data) else {
        return MAX_REORDER;
    };
    for sps in sps_list {
        if sps.is_empty() {
            continue;
        }
        if let Ok(parsed) = Sps::parse(&rbsp(&sps[1..])) {
            return (parsed.max_num_ref_frames as usize + 2).clamp(4, MAX_REORDER);
        }
    }
    MAX_REORDER
}

fn h264_frame(entry: ReorderEntry) -> VideoFrame {
    let (_, picture, pts, duration) = entry;
    VideoFrame {
        track_id: 0,
        pts,
        duration,
        width: picture.width,
        height: picture.height,
        picture: VideoPicture::H264(picture),
    }
}

fn hevc_frame(frame: rusty_h265::Frame, fallback_pts: i64) -> VideoFrame {
    VideoFrame {
        track_id: 0,
        pts: frame.pts.unwrap_or(fallback_pts),
        duration: 0,
        width: frame.width,
        height: frame.height,
        picture: VideoPicture::Hevc(Arc::new(frame)),
    }
}

fn emit_earliest(reorder: &mut Vec<ReorderEntry>, sink: &mut impl FnMut(VideoFrame)) {
    let Some(idx) = reorder
        .iter()
        .enumerate()
        .min_by_key(|(_, entry)| entry.0)
        .map(|(idx, _)| idx)
    else {
        return;
    };
    // PTS values belong to display order, not decode order. Give the earliest
    // picture the earliest packet PTS currently waiting in the reorder buffer.
    if let Some(pts_idx) = reorder
        .iter()
        .enumerate()
        .min_by_key(|(_, entry)| entry.2)
        .map(|(i, _)| i)
    {
        if pts_idx != idx {
            reorder.swap(idx, pts_idx);
        }
        let entry = reorder.remove(pts_idx);
        sink(h264_frame(entry));
        return;
    }
    let entry = reorder.remove(idx);
    sink(h264_frame(entry));
}

fn drain_reorder(reorder: &mut Vec<ReorderEntry>, sink: &mut impl FnMut(VideoFrame)) {
    reorder.sort_by_key(|(poc, _, _, _)| *poc);
    let mut pts: Vec<(i64, u64)> = reorder.iter().map(|(_, _, p, d)| (*p, *d)).collect();
    pts.sort_by_key(|(p, _)| *p);
    for (entry, (pts, duration)) in reorder.drain(..).zip(pts) {
        sink(h264_frame((entry.0, entry.1, pts, duration)));
    }
}

impl VideoDecoder {
    /// Infer the bitstream format from avcC/hvcC codec configuration. Prefer
    /// [`Self::with_format`] when the demuxer exposes it explicitly.
    pub fn new(codec: VideoCodec, extra_data: Option<&[u8]>) -> Result<Self, MediaError> {
        let format = format_from_config(codec, extra_data)?;
        Self::with_format(codec, extra_data, format)
    }

    pub fn with_format(
        codec: VideoCodec,
        extra_data: Option<&[u8]>,
        format: BitstreamFormat,
    ) -> Result<Self, MediaError> {
        let mut param_sets = Vec::new();
        if let Some(data) = extra_data {
            let sps_info = match codec {
                VideoCodec::H264 => crate::probe::parse_h264_sps_from_extra_data(data),
                VideoCodec::H265 => crate::probe::parse_hevc_sps_from_extra_data(data),
            };
            if let Some(sps) = sps_info {
                if let (Some(w), Some(h)) = (sps.width, sps.height) {
                    validate_video_dimensions(w, h)?;
                }
            }
            match codec {
                VideoCodec::H264 => param_sets = bitstream::avcc_param_sets(data)?,
                VideoCodec::H265 => param_sets = bitstream::hvcc_param_sets(data)?,
            }
            validate_annexb_sps_dimensions(&param_sets, codec)?;
        }
        let (h264, h265) = match codec {
            VideoCodec::H264 => (Some(rusty_h264_decoder::Decoder::new()), None),
            VideoCodec::H265 => (None, Some(rusty_h265::Decoder::new())),
        };
        Ok(Self {
            codec,
            h264,
            h265,
            param_sets,
            format,
            reorder_capacity: if codec == VideoCodec::H264 {
                reorder_capacity(extra_data)
            } else {
                0
            },
            reorder: Vec::new(),
        })
    }

    /// Drop DPB/POC/CABAC and reorder state after a demux seek. Parameter sets
    /// and bitstream format are static config and stay in place.
    pub fn reset(&mut self) -> Result<(), MediaError> {
        match self.codec {
            VideoCodec::H264 => self.h264 = Some(rusty_h264_decoder::Decoder::new()),
            VideoCodec::H265 => self.h265 = Some(rusty_h265::Decoder::new()),
        }
        self.reorder.clear();
        Ok(())
    }

    /// Decode one packet into frames carrying packet PTS in display order.
    pub fn decode_video(&mut self, packet: &Packet) -> Result<Vec<VideoFrame>, MediaError> {
        match self.codec {
            VideoCodec::H264 => self.decode_video_h264(packet),
            VideoCodec::H265 => self.decode_video_h265(packet),
        }
    }

    fn decode_video_h264(&mut self, packet: &Packet) -> Result<Vec<VideoFrame>, MediaError> {
        let annexb =
            bitstream::to_annexb_with_format(&packet.data, self.format, self.nal_syntax())?;
        validate_annexb_sps_dimensions(&annexb, VideoCodec::H264)?;
        let mut buf = Vec::with_capacity(self.param_sets.len() + annexb.len());
        buf.extend_from_slice(&self.param_sets);
        buf.extend_from_slice(&annexb);

        let mut out = Vec::new();
        let capacity = self.reorder_capacity;
        let reorder = &mut self.reorder;
        let dec = self.h264.as_mut().expect("h264 decoder");
        // Decode every access unit: one packet may carry more than one picture.
        for au in rusty_h264_decoder::split_access_units(&buf) {
            if rusty_h264_decoder::au_is_idr(au) {
                // An IDR ends the current GOP; POC restarts at zero.
                drain_reorder(reorder, &mut |frame| out.push(frame));
            }
            let frame = dec
                .decode(au)
                .map_err(|e| MediaError::Decode(e.to_string()))?;
            if let Some(frame) = frame {
                if reorder.len() >= capacity {
                    emit_earliest(reorder, &mut |frame| out.push(frame));
                }
                reorder.push((dec.last_poc(), frame, packet.pts, packet.duration));
            }
        }
        Ok(out)
    }

    fn decode_video_h265(&mut self, packet: &Packet) -> Result<Vec<VideoFrame>, MediaError> {
        let annexb =
            bitstream::to_annexb_with_format(&packet.data, self.format, self.nal_syntax())?;
        validate_annexb_sps_dimensions(&annexb, VideoCodec::H265)?;
        let mut buf = Vec::with_capacity(self.param_sets.len() + annexb.len());
        buf.extend_from_slice(&self.param_sets);
        buf.extend_from_slice(&annexb);
        let dec = self.h265.as_mut().expect("h265 decoder");
        dec.push_annexb(&buf, Some(packet.pts))
            .map_err(|e| MediaError::Decode(e.to_string()))?;
        let mut out = Vec::new();
        while let Ok(frame) = dec.next_frame() {
            out.push(hevc_frame(frame, packet.pts));
        }
        for frame in &mut out {
            frame.duration = packet.duration;
        }
        Ok(out)
    }

    /// Decode one H.264 packet, returning pictures in display order. Frames
    /// delayed by B-reordering come out on a later call or on `flush`.
    pub fn decode_h264(&mut self, packet: &Packet) -> Result<Vec<YuvFrame>, MediaError> {
        Ok(self
            .decode_video_h264(packet)?
            .into_iter()
            .map(|frame| match frame.picture {
                VideoPicture::H264(picture) => picture,
                VideoPicture::Hevc(_) => unreachable!("h264 decoder produced HEVC frame"),
            })
            .collect())
    }

    /// Drain the H.264 reorder buffer in display order, with PTS.
    pub fn flush_video(&mut self) -> Vec<VideoFrame> {
        let mut out = Vec::new();
        match self.codec {
            VideoCodec::H264 => drain_reorder(&mut self.reorder, &mut |frame| out.push(frame)),
            VideoCodec::H265 => {
                if let Some(dec) = self.h265.as_mut() {
                    dec.flush();
                    while let Ok(frame) = dec.next_frame() {
                        out.push(hevc_frame(frame, 0));
                    }
                }
            }
        }
        out
    }

    /// Drain the H.264 reorder buffer in display order.
    pub fn flush_h264(&mut self) -> Vec<YuvFrame> {
        self.flush_video()
            .into_iter()
            .map(|frame| match frame.picture {
                VideoPicture::H264(picture) => picture,
                VideoPicture::Hevc(_) => unreachable!("h264 decoder produced HEVC frame"),
            })
            .collect()
    }

    fn nal_syntax(&self) -> NalSyntax {
        match self.codec {
            VideoCodec::H264 => NalSyntax::H264,
            VideoCodec::H265 => NalSyntax::H265,
        }
    }

    pub fn flush(&mut self) -> usize {
        self.flush_video().len()
    }

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<usize, MediaError> {
        Ok(self.decode_video(packet)?.len())
    }
}

/// High-level audio codec classification for pure-Rust audio decoders.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioCodec {
    Aac,
    Flac,
    Mp1,
    Mp2,
    Mp3,
    Vorbis,
    Pcm,
    Alac,
    Adpcm,
    Other,
}

impl AudioCodec {
    pub fn from_codec_id(id: AudioCodecId) -> Self {
        match id {
            audio_ids::CODEC_ID_AAC => Self::Aac,
            audio_ids::CODEC_ID_FLAC => Self::Flac,
            audio_ids::CODEC_ID_MP1 => Self::Mp1,
            audio_ids::CODEC_ID_MP2 => Self::Mp2,
            audio_ids::CODEC_ID_MP3 => Self::Mp3,
            audio_ids::CODEC_ID_VORBIS => Self::Vorbis,
            audio_ids::CODEC_ID_ALAC => Self::Alac,
            id if is_pcm_codec(id) => Self::Pcm,
            id if is_adpcm_codec(id) => Self::Adpcm,
            _ => Self::Other,
        }
    }
}

pub(crate) fn is_pcm_codec(id: AudioCodecId) -> bool {
    matches!(
        id,
        audio_ids::CODEC_ID_PCM_S32LE
            | audio_ids::CODEC_ID_PCM_S32LE_PLANAR
            | audio_ids::CODEC_ID_PCM_S32BE
            | audio_ids::CODEC_ID_PCM_S32BE_PLANAR
            | audio_ids::CODEC_ID_PCM_S24LE
            | audio_ids::CODEC_ID_PCM_S24LE_PLANAR
            | audio_ids::CODEC_ID_PCM_S24BE
            | audio_ids::CODEC_ID_PCM_S24BE_PLANAR
            | audio_ids::CODEC_ID_PCM_S16LE
            | audio_ids::CODEC_ID_PCM_S16LE_PLANAR
            | audio_ids::CODEC_ID_PCM_S16BE
            | audio_ids::CODEC_ID_PCM_S16BE_PLANAR
            | audio_ids::CODEC_ID_PCM_S8
            | audio_ids::CODEC_ID_PCM_S8_PLANAR
            | audio_ids::CODEC_ID_PCM_U32LE
            | audio_ids::CODEC_ID_PCM_U32LE_PLANAR
            | audio_ids::CODEC_ID_PCM_U32BE
            | audio_ids::CODEC_ID_PCM_U32BE_PLANAR
            | audio_ids::CODEC_ID_PCM_U24LE
            | audio_ids::CODEC_ID_PCM_U24LE_PLANAR
            | audio_ids::CODEC_ID_PCM_U24BE
            | audio_ids::CODEC_ID_PCM_U24BE_PLANAR
            | audio_ids::CODEC_ID_PCM_U16LE
            | audio_ids::CODEC_ID_PCM_U16LE_PLANAR
            | audio_ids::CODEC_ID_PCM_U16BE
            | audio_ids::CODEC_ID_PCM_U16BE_PLANAR
            | audio_ids::CODEC_ID_PCM_U8
            | audio_ids::CODEC_ID_PCM_U8_PLANAR
            | audio_ids::CODEC_ID_PCM_F32LE
            | audio_ids::CODEC_ID_PCM_F32LE_PLANAR
            | audio_ids::CODEC_ID_PCM_F32BE
            | audio_ids::CODEC_ID_PCM_F32BE_PLANAR
            | audio_ids::CODEC_ID_PCM_F64LE
            | audio_ids::CODEC_ID_PCM_F64LE_PLANAR
            | audio_ids::CODEC_ID_PCM_F64BE
            | audio_ids::CODEC_ID_PCM_F64BE_PLANAR
            | audio_ids::CODEC_ID_PCM_ALAW
            | audio_ids::CODEC_ID_PCM_MULAW
    )
}

pub(crate) fn is_adpcm_codec(id: AudioCodecId) -> bool {
    matches!(
        id,
        audio_ids::CODEC_ID_ADPCM_G722
            | audio_ids::CODEC_ID_ADPCM_G726
            | audio_ids::CODEC_ID_ADPCM_G726LE
            | audio_ids::CODEC_ID_ADPCM_MS
            | audio_ids::CODEC_ID_ADPCM_IMA_WAV
            | audio_ids::CODEC_ID_ADPCM_IMA_QT
    )
}

enum AudioBackend {
    RustyAac {
        decoder: Box<rusty_aac::AacDecoder>,
        extra_data: Option<Vec<u8>>,
    },
    Symphonia {
        decoder: Box<dyn SymphoniaAudioDecoder>,
        fallback_sample_rate: u32,
        fallback_channels: u16,
    },
}

/// Unified pure-Rust audio decoder dispatcher.
///
/// AAC streams use `rusty_aac` as the primary decoder (preserving 5.1/7.1
/// surround support). All other pure-Rust codecs supported by Symphonia
/// (FLAC, MP1/MP2/MP3, Vorbis, PCM, ALAC, ADPCM) are dispatched through
/// Symphonia's codec registry and normalized to interleaved `f32` samples.
pub struct AudioDecoder {
    codec: AudioCodec,
    backend: AudioBackend,
}

impl AudioDecoder {
    /// Construct an AAC decoder backed by `rusty_aac` (backwards-compatible entry point).
    pub fn new(extra_data: Option<&[u8]>) -> Result<Self, MediaError> {
        let decoder = Box::new(make_aac(extra_data)?);
        Ok(Self {
            codec: AudioCodec::Aac,
            backend: AudioBackend::RustyAac {
                decoder,
                extra_data: extra_data.map(|d| d.to_vec()),
            },
        })
    }

    /// Construct an audio decoder for any supported Symphonia codec parameters.
    ///
    /// Keeps `rusty_aac` as the primary AAC decoder (with Symphonia fallback
    /// only if `rusty_aac` rejects the AudioSpecificConfig), and routes FLAC,
    /// MP1/MP2/MP3, Vorbis, PCM, ALAC, and ADPCM through Symphonia.
    pub fn from_codec_params(params: &AudioCodecParameters) -> Result<Self, MediaError> {
        let codec = AudioCodec::from_codec_id(params.codec);
        if params.codec == audio_ids::CODEC_ID_AAC {
            match make_aac(params.extra_data.as_deref()) {
                Ok(decoder) => {
                    return Ok(Self {
                        codec,
                        backend: AudioBackend::RustyAac {
                            decoder: Box::new(decoder),
                            extra_data: params.extra_data.as_deref().map(|d| d.to_vec()),
                        },
                    });
                }
                Err(aac_err) => {
                    // Fall back to Symphonia's AAC decoder only if rusty_aac
                    // cannot parse the configuration.
                    if let Ok(sym) = make_symphonia_audio(params) {
                        return Ok(Self {
                            codec,
                            backend: sym,
                        });
                    }
                    return Err(aac_err);
                }
            }
        }
        let backend = make_symphonia_audio(params)?;
        Ok(Self { codec, backend })
    }

    /// Returns `true` when this crate has a pure-Rust decoder for `params`.
    pub fn supports_codec_params(params: &AudioCodecParameters) -> bool {
        if params.codec == audio_ids::CODEC_ID_AAC {
            return true;
        }
        symphonia::default::get_codecs()
            .get_audio_decoder(params.codec)
            .is_some()
    }

    pub fn codec(&self) -> AudioCodec {
        self.codec
    }

    /// Name of the active pure-Rust decoding backend (`"rusty_aac"` or `"symphonia"`).
    pub fn backend_name(&self) -> &'static str {
        match &self.backend {
            AudioBackend::RustyAac { .. } => "rusty_aac",
            AudioBackend::Symphonia { .. } => "symphonia",
        }
    }

    /// Drop decoder delay/overlap state after a demux seek or track switch.
    pub fn reset(&mut self) -> Result<(), MediaError> {
        match &mut self.backend {
            AudioBackend::RustyAac {
                decoder,
                extra_data,
            } => {
                **decoder = make_aac(extra_data.as_deref())?;
            }
            AudioBackend::Symphonia { decoder, .. } => {
                decoder.reset();
            }
        }
        Ok(())
    }

    pub fn decode_block(&mut self, packet: &Packet) -> Result<Option<AudioBlock>, MediaError> {
        match &mut self.backend {
            AudioBackend::RustyAac { decoder, .. } => {
                decode_rusty_aac(decoder, &packet.data, packet.pts)
            }
            AudioBackend::Symphonia {
                decoder,
                fallback_sample_rate,
                fallback_channels,
            } => {
                let sym_pkt = PacketRef::new(
                    packet.track_id,
                    SymTimestamp::new(packet.pts),
                    SymDuration::new(packet.duration),
                    &packet.data,
                );
                decode_symphonia_ref(
                    decoder.as_mut(),
                    &sym_pkt,
                    packet.pts,
                    *fallback_sample_rate,
                    *fallback_channels,
                )
            }
        }
    }

    /// Decode directly from a Symphonia packet, preserving gapless `trim_start`
    /// and `trim_end` metadata for Symphonia-backed codecs.
    pub(crate) fn decode_symphonia_packet(
        &mut self,
        packet: &SymPacket,
    ) -> Result<Option<AudioBlock>, MediaError> {
        match &mut self.backend {
            AudioBackend::RustyAac { decoder, .. } => {
                decode_rusty_aac(decoder, &packet.data, packet.pts.get())
            }
            AudioBackend::Symphonia {
                decoder,
                fallback_sample_rate,
                fallback_channels,
            } => decode_symphonia_ref(
                decoder.as_mut(),
                &packet.as_packet_ref(),
                packet.pts.get(),
                *fallback_sample_rate,
                *fallback_channels,
            ),
        }
    }

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<usize, MediaError> {
        Ok(self.decode_block(packet)?.map_or(0, |b| b.frames))
    }
}

fn decode_rusty_aac(
    decoder: &mut rusty_aac::AacDecoder,
    data: &[u8],
    pts: i64,
) -> Result<Option<AudioBlock>, MediaError> {
    match decoder.decode(data, Some(pts)) {
        Ok(decoded) => {
            let frames = decoded.frames();
            if frames == 0 {
                return Ok(None);
            }
            Ok(Some(AudioBlock {
                track_id: 0,
                pts: decoded.pts.unwrap_or(pts),
                frames,
                channels: decoded.channels,
                sample_rate: decoded.sample_rate,
                samples: decoded.samples,
            }))
        }
        Err(rusty_aac::Error::Again) => Ok(None),
        Err(e) => Err(MediaError::Decode(e.to_string())),
    }
}

fn decode_symphonia_ref(
    decoder: &mut dyn SymphoniaAudioDecoder,
    packet: &PacketRef<'_>,
    pts: i64,
    fallback_sample_rate: u32,
    fallback_channels: u16,
) -> Result<Option<AudioBlock>, MediaError> {
    match decoder.decode_ref(packet) {
        Ok(decoded) => {
            let frames = decoded.frames();
            if frames == 0 {
                return Ok(None);
            }
            let spec = decoded.spec().clone();
            let channels = (spec.channels().count() as u16)
                .max(decoded.num_planes() as u16)
                .max(fallback_channels)
                .max(1);
            let mut samples = Vec::with_capacity(frames * usize::from(channels));
            decoded.copy_to_vec_interleaved::<f32>(&mut samples);
            let sample_rate = if spec.rate() > 0 {
                spec.rate()
            } else {
                decoder
                    .codec_params()
                    .sample_rate
                    .unwrap_or(fallback_sample_rate)
            };
            let actual_channels = if frames > 0 && samples.len().is_multiple_of(frames) {
                (samples.len() / frames).max(1) as u16
            } else {
                channels
            };
            Ok(Some(AudioBlock {
                track_id: 0,
                pts,
                frames,
                channels: actual_channels,
                sample_rate,
                samples,
            }))
        }
        Err(SymError::ResetRequired) => {
            decoder.reset();
            Ok(None)
        }
        Err(SymError::IoError(err)) if err.kind() == std::io::ErrorKind::UnexpectedEof => Ok(None),
        Err(SymError::Unsupported(reason)) => Err(MediaError::Unsupported(reason.to_string())),
        Err(e) => Err(MediaError::Decode(e.to_string())),
    }
}

fn make_symphonia_audio(params: &AudioCodecParameters) -> Result<AudioBackend, MediaError> {
    let decoder = symphonia::default::get_codecs()
        .make_audio_decoder(params, &AudioDecoderOptions::default())
        .map_err(|e| match e {
            SymError::Unsupported(reason) => MediaError::Unsupported(reason.to_string()),
            other => MediaError::Decode(other.to_string()),
        })?;
    let fallback_sample_rate = params.sample_rate.unwrap_or(0);
    let fallback_channels = params
        .channels
        .as_ref()
        .map(|c| c.count() as u16)
        .unwrap_or(0);
    Ok(AudioBackend::Symphonia {
        decoder,
        fallback_sample_rate,
        fallback_channels,
    })
}

fn make_aac(extra_data: Option<&[u8]>) -> Result<rusty_aac::AacDecoder, MediaError> {
    match extra_data {
        Some(d) => rusty_aac::AacDecoder::with_config_bytes(d)
            .map_err(|e| MediaError::Unsupported(e.to_string())),
        None => Ok(rusty_aac::AacDecoder::new()),
    }
}
