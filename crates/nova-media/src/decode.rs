use std::sync::Arc;

use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::error::MediaError;
use crate::frame::{AudioBlock, VideoFrame, VideoPicture};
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

    pub fn decode_block(&mut self, packet: &Packet) -> Result<Option<AudioBlock>, MediaError> {
        match self.aac.decode(&packet.data, Some(packet.pts)) {
            Ok(decoded) => {
                let frames = decoded.frames();
                if frames == 0 {
                    return Ok(None);
                }
                Ok(Some(AudioBlock {
                    track_id: 0,
                    pts: decoded.pts.unwrap_or(packet.pts),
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

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<usize, MediaError> {
        Ok(self.decode_block(packet)?.map_or(0, |b| b.frames))
    }
}

fn make_aac(extra_data: Option<&[u8]>) -> Result<rusty_aac::AacDecoder, MediaError> {
    match extra_data {
        Some(d) => rusty_aac::AacDecoder::with_config_bytes(d)
            .map_err(|e| MediaError::Unsupported(e.to_string())),
        None => Ok(rusty_aac::AacDecoder::new()),
    }
}
