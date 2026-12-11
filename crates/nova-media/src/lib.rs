#![forbid(unsafe_code)]

pub mod bitstream;
pub mod chapter;
pub mod decode;
pub mod demux;
pub mod error;
pub mod frame;
pub mod packet;
pub mod subtitle;
pub mod track;

pub use bitstream::{
    avcc_param_sets, hvcc_param_sets, is_keyframe_packet, parse_avcc, parse_hvcc, to_annexb,
    to_annexb_with_format, BitstreamFormat, NalLengthSize, NalSyntax,
};
pub use chapter::MediaChapter;
pub use decode::{AudioCodec, AudioDecoder, VideoCodec, VideoDecoder};
pub use demux::{MediaFile, SeekOutcome};
pub use error::MediaError;
pub use frame::{AudioBlock, MediaDecoders, MediaOutput, VideoFrame, VideoPicture};
pub use packet::Packet;
pub use subtitle::{
    extract_subtitle_track, extract_subtitles, extract_text_subtitles, SubtitleTrack,
};
pub use track::{Track, TrackKind};
