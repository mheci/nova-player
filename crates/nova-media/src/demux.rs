use std::collections::VecDeque;
use std::fs::File;
use std::path::Path;

use symphonia::core::codecs::CodecParameters;
use symphonia::core::errors::Error as SymError;
use symphonia::core::formats::{probe::Hint, FormatOptions, FormatReader, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;
use symphonia::core::units::Time;

use crate::bitstream::{self, BitstreamFormat, NalLengthSize, NalSyntax};
use crate::error::MediaError;
use crate::packet::Packet;
use crate::track::{Track, TrackKind};

/// A demux seek lands at a packet, not at a frame. H.264/HEVC need a keyframe
/// before the target so a reset decoder can reconstruct the target frame.
const SEEK_PREROLL_SECONDS: f64 = 16.0;
/// Guard against a demuxer that keeps returning packets without advancing.
const MAX_SEEK_PACKETS: usize = 200_000;
const SEEK_EPSILON_SECONDS: f64 = 1e-4;

/// What `MediaFile::seek` actually landed on. `actual_seconds` is the first
/// packet handed back after the seek (a keyframe at or before the target);
/// packets from there to the target are retained so decoders can preroll.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SeekOutcome {
    pub target_seconds: f64,
    pub actual_seconds: f64,
    pub track_id: u32,
    pub packets_discarded: usize,
    pub packets_after_seek: usize,
}

pub struct MediaFile {
    path: String,
    format: Box<dyn FormatReader>,
    tracks: Vec<Track>,
    duration_seconds: Option<f64>,
    pending: VecDeque<Packet>,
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
        let duration_seconds = media_duration(&*format);
        let mut tracks = Vec::new();
        for t in format.tracks() {
            tracks.push(build_track(t));
        }
        Ok(Self {
            path: path.to_owned(),
            format,
            tracks,
            duration_seconds,
            pending: VecDeque::new(),
        })
    }

    pub fn tracks(&self) -> &[Track] {
        &self.tracks
    }

    /// Duration in seconds when the container declares one.
    pub fn duration_seconds(&self) -> Option<f64> {
        self.duration_seconds
    }

    pub fn next_packet(&mut self) -> Result<Option<Packet>, MediaError> {
        if let Some(p) = self.pending.pop_front() {
            return Ok(Some(p));
        }
        match self.format.next_packet() {
            Ok(Some(p)) => Ok(Some(Packet {
                track_id: p.track_id,
                pts: p.pts.get(),
                data: p.data.into_vec(),
            })),
            Ok(None) => Ok(None),
            Err(e) => Err(map_container_error(&e)),
        }
    }

    /// Seek to `position_seconds`. Rejects NaN, infinite, negative and
    /// out-of-range positions. No packet older than `SeekOutcome::actual_seconds`
    /// is returned after this call.
    ///
    /// Decoders are owned by the caller: reset each `VideoDecoder` and
    /// `AudioDecoder` after a successful seek so stale DPB/reorder/AAC state
    /// cannot emit pre-seek frames.
    pub fn seek(&mut self, position_seconds: f64) -> Result<SeekOutcome, MediaError> {
        if !position_seconds.is_finite() || position_seconds < 0.0 {
            return Err(MediaError::Seek(format!(
                "invalid position {position_seconds}"
            )));
        }
        if let Some(duration) = self.duration_seconds {
            if position_seconds > duration + SEEK_EPSILON_SECONDS {
                return Err(MediaError::Seek(format!(
                    "position {position_seconds} exceeds duration {duration}"
                )));
            }
        }
        if let Ok(outcome) = self.seek_inner(position_seconds) {
            return Ok(outcome);
        }
        // Symphonia's isomp4 reader can lose atom sync after end-of-stream.
        // Rebuild the reader once, then repeat the same accurate seek.
        self.reopen()?;
        self.seek_inner(position_seconds)
    }

    fn reopen(&mut self) -> Result<(), MediaError> {
        let fresh = MediaFile::open(&self.path)?;
        self.format = fresh.format;
        self.tracks = fresh.tracks;
        self.duration_seconds = fresh.duration_seconds;
        self.pending.clear();
        Ok(())
    }

    fn seek_inner(&mut self, position_seconds: f64) -> Result<SeekOutcome, MediaError> {
        let time = Time::try_from_secs_f64(position_seconds)
            .ok_or_else(|| MediaError::Seek("position out of range".into()))?;
        self.pending.clear();

        // Accurate seek to the requested target, as required by the demuxer API.
        let target_seek = self
            .format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time,
                    track_id: None,
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;

        // Symphonia readers (notably MKV) cannot seek backwards from the
        // current read position. Rebuild the reader so the preroll seek always
        // starts at the beginning of the stream.
        self.reopen()?;
        let preroll = (position_seconds - SEEK_PREROLL_SECONDS).max(0.0);
        let preroll_time = Time::try_from_secs_f64(preroll)
            .ok_or_else(|| MediaError::Seek("preroll position out of range".into()))?;
        self.format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: preroll_time,
                    track_id: Some(target_seek.track_id),
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;
        if let Some(outcome) = self.collect_seek_packets(target_seek.track_id, position_seconds)? {
            return Ok(outcome);
        }
        // No keyframe inside the preroll window (long GOP): restart at 0.
        self.reopen()?;
        self.format
            .seek(
                SeekMode::Accurate,
                SeekTo::Time {
                    time: Time::ZERO,
                    track_id: Some(target_seek.track_id),
                },
            )
            .map_err(|e| MediaError::Seek(e.to_string()))?;
        let outcome = self.collect_seek_packets(target_seek.track_id, position_seconds)?;
        outcome.ok_or_else(|| MediaError::Seek("no keyframe before target".into()))
    }

    /// Drain packets until the target. Buffered packets start at the first
    /// keyframe at/before the target; everything older is discarded.
    fn collect_seek_packets(
        &mut self,
        seek_track_id: u32,
        target_seconds: f64,
    ) -> Result<Option<SeekOutcome>, MediaError> {
        let tracks = &self.tracks;
        let format = &mut self.format;
        let mut buffered = VecDeque::new();
        let mut discarded = 0usize;
        let mut actual_seconds = None;

        for _ in 0..MAX_SEEK_PACKETS {
            let p = match format.next_packet() {
                Ok(Some(p)) => p,
                Ok(None) => break,
                Err(e) => return Err(map_container_error(&e)),
            };
            let seconds = packet_seconds(p.track_id, p.pts.get(), tracks);
            let is_seek_track = p.track_id == seek_track_id;
            if actual_seconds.is_none() {
                if is_seek_track
                    && seconds <= target_seconds + SEEK_EPSILON_SECONDS
                    && is_seek_keyframe(p.track_id, &p.data, tracks)
                {
                    actual_seconds = Some(seconds);
                    buffered.push_back(Packet {
                        track_id: p.track_id,
                        pts: p.pts.get(),
                        data: p.data.into_vec(),
                    });
                } else {
                    discarded += 1;
                }
                continue;
            }
            if seconds < actual_seconds.unwrap() - SEEK_EPSILON_SECONDS {
                discarded += 1;
                continue;
            }
            buffered.push_back(Packet {
                track_id: p.track_id,
                pts: p.pts.get(),
                data: p.data.into_vec(),
            });
            if is_seek_track && seconds >= target_seconds - SEEK_EPSILON_SECONDS {
                break;
            }
        }

        let Some(actual) = actual_seconds else {
            return Ok(None);
        };
        let count = buffered.len();
        self.pending = buffered;
        Ok(Some(SeekOutcome {
            target_seconds,
            actual_seconds: actual,
            track_id: seek_track_id,
            packets_discarded: discarded,
            packets_after_seek: count,
        }))
    }
}

fn packet_seconds(track_id: u32, pts: i64, tracks: &[Track]) -> f64 {
    tracks
        .iter()
        .find(|t| t.id == track_id)
        .and_then(|t| t.time_base)
        .map(|(n, d)| pts as f64 * (n as f64) / (d as f64))
        .unwrap_or(0.0)
}

fn is_seek_keyframe(track_id: u32, data: &[u8], tracks: &[Track]) -> bool {
    let Some(track) = tracks.iter().find(|t| t.id == track_id) else {
        return true;
    };
    if !matches!(track.kind, TrackKind::Video) {
        return true;
    }
    let syntax = match track.codec.as_str() {
        "h264" => NalSyntax::H264,
        "hevc" => NalSyntax::H265,
        _ => return true,
    };
    let format = track.bitstream_format.unwrap_or(BitstreamFormat::AnnexB);
    bitstream::is_keyframe_packet(data, format, syntax)
}

fn media_duration(format: &dyn FormatReader) -> Option<f64> {
    let info = format.media_info();
    if let (Some(tb), Some(duration)) = (info.time_base, info.duration) {
        if let Some(time) = tb.calc_duration(duration) {
            return Some(time.as_secs_f64());
        }
    }
    format
        .tracks()
        .iter()
        .filter_map(|t| {
            let tb = t.time_base?;
            let duration = t.duration?;
            tb.calc_duration(duration).map(|d| d.as_secs_f64())
        })
        .fold(None::<f64>, |best, seconds| {
            Some(best.map_or(seconds, |b| b.max(seconds)))
        })
}

fn map_container_error(e: &SymError) -> MediaError {
    match e {
        SymError::IoError(_)
        | SymError::LimitError(_)
        | SymError::Unsupported(_)
        | SymError::ResetRequired => MediaError::ContainerFatal(e.to_string()),
        _ => MediaError::Container(e.to_string()),
    }
}

fn video_bitstream_format(
    codec: &symphonia::core::codecs::video::VideoCodecParameters,
    extra: Option<&[u8]>,
) -> Option<BitstreamFormat> {
    let data = extra?;
    if crate::bitstream::contains_start_code(data) {
        return Some(BitstreamFormat::AnnexB);
    }
    let length = if codec.codec == symphonia::core::codecs::video::well_known::CODEC_ID_H264 {
        crate::bitstream::parse_avcc(data).ok()?.0
    } else if codec.codec == symphonia::core::codecs::video::well_known::CODEC_ID_HEVC {
        crate::bitstream::parse_hvcc(data).ok()?.0
    } else {
        return None;
    };
    Some(BitstreamFormat::LengthPrefixed(
        NalLengthSize::from_bytes(length).ok()?,
    ))
}

fn build_track(t: &symphonia::core::formats::Track) -> Track {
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
    let bitstream_format = if matches!(kind, TrackKind::Video) {
        match &t.codec_params {
            Some(CodecParameters::Video(v)) => video_bitstream_format(v, extra_data.as_deref()),
            _ => None,
        }
    } else {
        None
    };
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
        bitstream_format,
    }
}
