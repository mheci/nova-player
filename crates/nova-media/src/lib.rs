#![forbid(unsafe_code)]

pub mod bitstream;
pub mod chapter;
pub mod decode;
pub mod demux;
pub mod error;
pub mod frame;
pub mod packet;
pub mod probe;
pub mod subtitle;
pub mod track;

pub use bitstream::{
    avcc_param_sets, hvcc_param_sets, is_keyframe_packet, parse_avcc, parse_hvcc, to_annexb,
    to_annexb_with_format, BitstreamFormat, NalLengthSize, NalSyntax,
};
pub use chapter::MediaChapter;
pub use decode::{
    AudioCodec, AudioDecoder, VideoCodec, VideoDecoder, MAX_VIDEO_DIMENSION, MAX_VIDEO_PIXELS,
};
pub use demux::{MediaFile, MediaSession, SeekOutcome};
pub use error::MediaError;
pub use frame::{AudioBlock, MediaDecoders, MediaOutput, VideoFrame, VideoPicture};
pub use packet::Packet;
pub use probe::{
    media_info_from_file, parse_h264_sps, parse_h264_sps_from_extra_data, parse_hevc_sps,
    parse_hevc_sps_from_extra_data, probe_media_info, probe_media_info_arc,
    probe_media_info_source, AudioStreamInfo, ChromaSubsampling, ColorMetadata, ColorPrimaries,
    MatrixCoefficients, MediaInfo, SpsInfo, SubtitleStreamInfo, TransferCharacteristics,
    VideoStreamInfo,
};
pub use subtitle::{
    extract_subtitle_track, extract_subtitles, extract_text_subtitles, SubtitleTrack,
};
pub use symphonia::core::io::MediaSource;
pub use track::{Track, TrackKind};
