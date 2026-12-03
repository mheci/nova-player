//! Codec boundary traits. No concrete decoder or FFmpeg dependency.

#[derive(Debug, Clone, PartialEq)]
pub struct MediaPacket {
    pub stream_index: usize,
    pub pts: f64,
    pub dts: f64,
    pub byte_len: usize,
    pub keyframe: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MediaFrame {
    pub pts: f64,
    pub byte_len: usize,
    pub is_video: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodecError {
    pub code: i32,
    pub message: String,
}

impl CodecError {
    pub fn new(code: i32, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
        }
    }
}

pub trait Demuxer {
    fn read_packet(&mut self) -> Result<Option<MediaPacket>, CodecError>;
}

pub trait Decoder {
    type Packet;
    type Frame;
    fn decode(&mut self, packet: &Self::Packet) -> Result<Option<Self::Frame>, CodecError>;
    fn flush(&mut self) -> Result<(), CodecError>;
}

pub trait VideoDecoder: Decoder<Packet = MediaPacket, Frame = MediaFrame> {}

pub trait AudioDecoder: Decoder<Packet = MediaPacket, Frame = MediaFrame> {}
