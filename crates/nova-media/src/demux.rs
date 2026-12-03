use std::fs::File;
use std::path::Path;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::formats::{probe::Hint, FormatOptions, FormatReader, Track as SymTrack};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

use crate::error::MediaError;
use crate::packet::Packet;
use crate::track::{Track, TrackKind};

pub struct MediaFile {
    format: Box<dyn FormatReader>,
    tracks: Vec<Track>,
}

impl MediaFile {
    pub fn open(path: &str) -> Result<Self, MediaError> {
        let file = File::open(path)?;
        let mss = MediaSourceStream::new(Box::new(file), Default::default());
        let mut hint = Hint::new();
        if let Some(ext) = Path::new(path).extension().and_then(|e| e.to_str()) {
            hint.with_extension(ext);
        }
        let format = symphonia::default::get_probe()
            .probe(
                &hint,
                mss,
                FormatOptions::default(),
                MetadataOptions::default(),
            )
            .map_err(|e| MediaError::Container(e.to_string()))?;
        let mut tracks = Vec::new();
        for t in format.tracks() {
            tracks.push(build_track(t));
        }
        Ok(Self { format, tracks })
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    pub fn next_packet(&mut self) -> Result<Option<Packet>, MediaError> {
        match self.format.next_packet() {
            Ok(Some(p)) => Ok(Some(Packet {
                track_id: p.track_id,
                pts: p.pts.get(),
                data: p.data.into_vec(),
            })),
            Ok(None) => Ok(None),
            Err(e) => Err(MediaError::Container(e.to_string())),
        }
    }
}

fn build_track(t: &SymTrack) -> Track {
    let mut kind = TrackKind::Other;
    let mut codec = String::new();
    let mut width = None;
    let mut height = None;
    let mut sample_rate = None;
    let mut channels = None;
    let mut extra_data = None;
    match &t.codec_params {
        Some(CodecParameters::Video(v)) => {
            kind = TrackKind::Video;
            codec = if v.codec == symphonia::core::codecs::video::well_known::CODEC_ID_H264 {
                "h264".into()
            } else if v.codec == symphonia::core::codecs::video::well_known::CODEC_ID_HEVC {
                "hevc".into()
            } else {
                format!("{:?}", v.codec)
            };
            width = v.width;
            height = v.height;
            if let Some(ed) = v.extra_data.first() {
                extra_data = Some(ed.data.to_vec());
            }
        }
        Some(CodecParameters::Audio(a)) => {
            kind = TrackKind::Audio;
            codec = if a.codec == symphonia::core::codecs::audio::well_known::CODEC_ID_AAC {
                "aac".into()
            } else {
                format!("{:?}", a.codec)
            };
            sample_rate = a.sample_rate;
            channels = a.channels.as_ref().map(|c| c.count() as u16);
            extra_data = a.extra_data.as_ref().map(|b| b.to_vec());
        }
        Some(CodecParameters::Subtitle(_)) => {
            kind = TrackKind::Subtitle;
        }
        None => {}
        _ => {}
    }
    let time_base = t.time_base.map(|tb| (tb.numer.get(), tb.denom.get()));
    Track {
        id: t.id,
        kind,
        codec,
        width,
        height,
        sample_rate,
        channels,
        time_base,
        extra_data,
    }
}
