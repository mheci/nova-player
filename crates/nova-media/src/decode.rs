use crate::bitstream;
use crate::error::MediaError;
use crate::packet::Packet;

pub enum VideoCodec {
    H264,
    H265,
}

pub struct VideoDecoder {
    codec: VideoCodec,
    h264: Option<rusty_h264_decoder::Decoder>,
    h265: Option<rusty_h265::Decoder>,
    param_sets: Vec<u8>,
    length_size: usize,
}

impl VideoDecoder {
    pub fn new(codec: VideoCodec, extra_data: Option<&[u8]>) -> Result<Self, MediaError> {
        let mut length_size = 4usize;
        let mut param_sets = Vec::new();
        match codec {
            VideoCodec::H264 => {
                if let Some(d) = extra_data {
                    let (ls, _sps, _pps) = bitstream::parse_avcc(d)?;
                    length_size = ls;
                    param_sets = bitstream::avcc_param_sets(d)?;
                }
            }
            VideoCodec::H265 => {
                if let Some(d) = extra_data {
                    let (ls, _v, _s, _p) = bitstream::parse_hvcc(d)?;
                    length_size = ls;
                    param_sets = bitstream::hvcc_param_sets(d)?;
                }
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
            length_size,
        })
    }

    pub fn flush(&mut self) -> usize {
        match self.codec {
            VideoCodec::H264 => 0,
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
        let annexb = bitstream::to_annexb(&packet.data, self.length_size)?;
        let mut buf = Vec::with_capacity(self.param_sets.len() + annexb.len());
        buf.extend_from_slice(&self.param_sets);
        buf.extend_from_slice(&annexb);
        match self.codec {
            VideoCodec::H264 => {
                let dec = self.h264.as_mut().expect("h264 decoder");
                match dec.decode(&buf) {
                    Ok(Some(_)) => Ok(1),
                    Ok(None) => Ok(0),
                    Err(e) => Err(MediaError::Decode(e.to_string())),
                }
            }
            VideoCodec::H265 => {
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
}

impl AudioDecoder {
    pub fn new(extra_data: Option<&[u8]>) -> Result<Self, MediaError> {
        let aac = match extra_data {
            Some(d) => rusty_aac::AacDecoder::with_config_bytes(d)
                .map_err(|e| MediaError::Unsupported(e.to_string()))?,
            None => rusty_aac::AacDecoder::new(),
        };
        Ok(Self { aac })
    }

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<usize, MediaError> {
        match self.aac.decode(&packet.data, Some(packet.pts)) {
            Ok(decoded) => Ok(decoded.frames()),
            Err(rusty_aac::Error::Again) => Ok(0),
            Err(e) => Err(MediaError::Decode(e.to_string())),
        }
    }
}
