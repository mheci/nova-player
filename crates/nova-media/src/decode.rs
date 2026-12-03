use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::error::MediaError;
use crate::packet::Packet;
use rusty_h264_common::YuvFrame;
use rusty_h264_decoder::Sps;

/// H.264 DPB ceiling for the levels this spike targets. The actual buffer is
/// derived from the SPS and never exceeds this.
const MAX_REORDER: usize = 16;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VideoCodec {
    H264,
    H265,
}

pub struct VideoDecoder {
    codec: VideoCodec,
    h264: Option<rusty_h264_decoder::Decoder>,
    h265: Option<rusty_h265::Decoder>,
    param_sets: Vec<u8>,
    format: BitstreamFormat,
    reorder_capacity: usize,
    reorder: Vec<(i32, YuvFrame)>,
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

fn emit_earliest(reorder: &mut Vec<(i32, YuvFrame)>, sink: &mut impl FnMut(YuvFrame)) {
    if let Some(idx) = reorder
        .iter()
        .enumerate()
        .min_by_key(|(_, entry)| entry.0)
        .map(|(idx, _)| idx)
    {
        sink(reorder.remove(idx).1);
    }
}

fn drain_reorder(reorder: &mut Vec<(i32, YuvFrame)>, sink: &mut impl FnMut(YuvFrame)) {
    reorder.sort_by_key(|(poc, _)| *poc);
    for (_, frame) in reorder.drain(..) {
        sink(frame);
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
            match codec {
                VideoCodec::H264 => param_sets = bitstream::avcc_param_sets(data)?,
                VideoCodec::H265 => param_sets = bitstream::hvcc_param_sets(data)?,
            }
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

    /// Decode one H.264 packet, returning pictures in display order. Frames
    /// delayed by B-reordering come out on a later call or on `flush`.
    pub fn decode_h264(&mut self, packet: &Packet) -> Result<Vec<YuvFrame>, MediaError> {
        let annexb =
            bitstream::to_annexb_with_format(&packet.data, self.format, self.nal_syntax())?;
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
                drain_reorder(reorder, &mut |f| out.push(f));
            }
            let frame = dec
                .decode(au)
                .map_err(|e| MediaError::Decode(e.to_string()))?;
            if let Some(frame) = frame {
                if reorder.len() >= capacity {
                    emit_earliest(reorder, &mut |f| out.push(f));
                }
                reorder.push((dec.last_poc(), frame));
            }
        }
        Ok(out)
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

    /// Drain the H.264 reorder buffer in display order.
    pub fn flush_h264(&mut self) -> Vec<YuvFrame> {
        let mut out = Vec::new();
        if self.codec == VideoCodec::H264 {
            drain_reorder(&mut self.reorder, &mut |f| out.push(f));
        }
        out
    }

    fn nal_syntax(&self) -> NalSyntax {
        match self.codec {
            VideoCodec::H264 => NalSyntax::H264,
            VideoCodec::H265 => NalSyntax::H265,
        }
    }

    pub fn flush(&mut self) -> usize {
        match self.codec {
            VideoCodec::H264 => self.flush_h264().len(),
            VideoCodec::H265 => {
                if let Some(dec) = self.h265.as_mut() {
                    dec.flush();
                    let mut count = 0usize;
                    while dec.next_frame().is_ok() {
                        count += 1;
                    }
                    count
                } else {
                    0
                }
            }
        }
    }

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<usize, MediaError> {
        match self.codec {
            VideoCodec::H264 => Ok(self.decode_h264(packet)?.len()),
            VideoCodec::H265 => {
                let annexb =
                    bitstream::to_annexb_with_format(&packet.data, self.format, self.nal_syntax())?;
                let mut buf = Vec::with_capacity(self.param_sets.len() + annexb.len());
                buf.extend_from_slice(&self.param_sets);
                buf.extend_from_slice(&annexb);
                let dec = self.h265.as_mut().expect("h265 decoder");
                dec.push_annexb(&buf, Some(packet.pts))
                    .map_err(|e| MediaError::Decode(e.to_string()))?;
                let mut count = 0usize;
                while dec.next_frame().is_ok() {
                    count += 1;
                }
                Ok(count)
            }
        }
    }
}

pub struct AudioDecoder {
    aac: rusty_aac::AacDecoder,
    extra_data: Option<Vec<u8>>,
}

impl AudioDecoder {
    pub fn new(extra_data: Option<&[u8]>) -> Result<Self, MediaError> {
        let aac = make_aac(extra_data)?;
        Ok(Self {
            aac,
            extra_data: extra_data.map(|d| d.to_vec()),
        })
    }

    /// Drop decoder delay/overlap state after a demux seek.
    pub fn reset(&mut self) -> Result<(), MediaError> {
        self.aac = make_aac(self.extra_data.as_deref())?;
        Ok(())
    }

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<usize, MediaError> {
        match self.aac.decode(&packet.data, Some(packet.pts)) {
            Ok(decoded) => Ok(decoded.frames()),
            Err(rusty_aac::Error::Again) => Ok(0),
            Err(e) => Err(MediaError::Decode(e.to_string())),
        }
    }
}

fn make_aac(extra_data: Option<&[u8]>) -> Result<rusty_aac::AacDecoder, MediaError> {
    match extra_data {
        Some(d) => rusty_aac::AacDecoder::with_config_bytes(d)
            .map_err(|e| MediaError::Unsupported(e.to_string())),
        None => Ok(rusty_aac::AacDecoder::new()),
    }
}
