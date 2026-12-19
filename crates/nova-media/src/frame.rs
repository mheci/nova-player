use std::collections::HashMap;
use std::sync::Arc;

use rusty_h264_common::YuvFrame;
use symphonia::core::packet::Packet as SymPacket;

use crate::decode::{AudioDecoder, VideoCodec, VideoDecoder};
use crate::error::MediaError;
use crate::packet::Packet;
use crate::track::{Track, TrackKind};

/// Decoded picture payload. H.264 frames own their planes; HEVC frames share
/// the decoder's picture, whose planes are `u16` at the coded bit depth.
#[derive(Clone, Debug)]
pub enum VideoPicture {
    H264(YuvFrame),
    Hevc(Arc<rusty_h265::Frame>),
}

/// A decoded video frame with the PTS of the access unit that produced it.
#[derive(Clone, Debug)]
pub struct VideoFrame {
    pub track_id: u32,
    /// Presentation timestamp in the track's timebase units.
    pub pts: i64,
    /// Frame duration in the track's timebase units.
    pub duration: u64,
    pub width: usize,
    pub height: usize,
    pub picture: VideoPicture,
}

/// One decoded AAC block. `pts` and `frames` use different units: `pts` is in
/// the track's timebase, `frames` is samples per channel at `sample_rate`.
#[derive(Clone, Debug)]
pub struct AudioBlock {
    pub track_id: u32,
    pub pts: i64,
    pub frames: usize,
    pub channels: u16,
    pub sample_rate: u32,
    pub samples: Vec<f32>,
}

#[derive(Clone, Debug)]
pub enum MediaOutput {
    Video(VideoFrame),
    Audio(AudioBlock),
}

impl MediaOutput {
    pub fn track_id(&self) -> u32 {
        match self {
            Self::Video(f) => f.track_id,
            Self::Audio(b) => b.track_id,
        }
    }

    pub fn pts(&self) -> i64 {
        match self {
            Self::Video(f) => f.pts,
            Self::Audio(b) => b.pts,
        }
    }
}

/// Per-track decoders owned by `MediaFile`, so a seek can reset decoder state
/// and prune preroll output before the caller ever sees a frame.
pub struct MediaDecoders {
    video: HashMap<u32, VideoDecoder>,
    audio: HashMap<u32, AudioDecoder>,
}

impl MediaDecoders {
    pub fn new(tracks: &[Track]) -> Result<Self, MediaError> {
        let mut video = HashMap::new();
        let mut audio = HashMap::new();
        for track in tracks {
            match track.kind {
                TrackKind::Video => {
                    if let (Some(w), Some(h)) = (track.width, track.height) {
                        crate::decode::validate_video_dimensions(u32::from(w), u32::from(h))?;
                    }
                    let codec = match track.codec.as_str() {
                        "h264" => VideoCodec::H264,
                        "hevc" => VideoCodec::H265,
                        _ => continue,
                    };
                    let format = track
                        .bitstream_format
                        .unwrap_or(crate::bitstream::BitstreamFormat::AnnexB);
                    video.insert(
                        track.id,
                        VideoDecoder::with_format(codec, track.extra_data.as_deref(), format)?,
                    );
                }
                TrackKind::Audio => {
                    if let Some(params) = track.audio_params.as_ref() {
                        match AudioDecoder::from_codec_params(params) {
                            Ok(decoder) => {
                                audio.insert(track.id, decoder);
                            }
                            Err(MediaError::Unsupported(_)) => {}
                            Err(err) => return Err(err),
                        }
                    } else if track.codec == "aac" {
                        audio.insert(track.id, AudioDecoder::new(track.extra_data.as_deref())?);
                    }
                }
                _ => {}
            }
        }
        Ok(Self { video, audio })
    }

    pub fn has_video(&self, track_id: u32) -> bool {
        self.video.contains_key(&track_id)
    }

    pub fn has_audio(&self, track_id: u32) -> bool {
        self.audio.contains_key(&track_id)
    }

    pub fn supported_audio_track_ids(&self) -> Vec<u32> {
        let mut ids: Vec<u32> = self.audio.keys().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Reset only video state.
    pub fn reset_video(&mut self) -> Result<(), MediaError> {
        for decoder in self.video.values_mut() {
            decoder.reset()?;
        }
        Ok(())
    }

    /// Reset only audio state. Switching audio tracks must not drop video DPB
    /// or reorder state.
    pub fn reset_audio(&mut self) -> Result<(), MediaError> {
        for decoder in self.audio.values_mut() {
            decoder.reset()?;
        }
        Ok(())
    }

    pub fn reset_all(&mut self) -> Result<(), MediaError> {
        self.reset_video()?;
        self.reset_audio()
    }

    pub fn decode_packet(&mut self, packet: &Packet) -> Result<Vec<MediaOutput>, MediaError> {
        if let Some(decoder) = self.video.get_mut(&packet.track_id) {
            return Ok(decoder
                .decode_video(packet)?
                .into_iter()
                .map(MediaOutput::Video)
                .collect());
        }
        if let Some(decoder) = self.audio.get_mut(&packet.track_id) {
            return Ok(decoder
                .decode_block(packet)?
                .map(MediaOutput::Audio)
                .into_iter()
                .collect());
        }
        Ok(Vec::new())
    }

    pub(crate) fn decode_symphonia_packet(
        &mut self,
        packet: &SymPacket,
    ) -> Result<Vec<MediaOutput>, MediaError> {
        if let Some(decoder) = self.audio.get_mut(&packet.track_id) {
            return Ok(decoder
                .decode_symphonia_packet(packet)?
                .map(MediaOutput::Audio)
                .into_iter()
                .collect());
        }
        if let Some(decoder) = self.video.get_mut(&packet.track_id) {
            let owned = Packet {
                track_id: packet.track_id,
                pts: packet.pts.get(),
                duration: packet.dur.get(),
                data: packet.data.to_vec(),
            };
            return Ok(decoder
                .decode_video(&owned)?
                .into_iter()
                .map(MediaOutput::Video)
                .collect());
        }
        Ok(Vec::new())
    }

    /// Drain decoder delay/DPB at end of stream.
    pub fn flush(&mut self) -> Vec<MediaOutput> {
        let mut out = Vec::new();
        for (&track_id, decoder) in &mut self.video {
            out.extend(decoder.flush_video().into_iter().map(|mut frame| {
                frame.track_id = track_id;
                MediaOutput::Video(frame)
            }));
        }
        out
    }
}
