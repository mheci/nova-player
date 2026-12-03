//! Embedded text subtitles extracted through Symphonia's demuxer.
//!
//! Symphonia exposes subtitle samples as raw packets; this module turns those
//! packets into `nova_subtitle::Event`s using the container's own timing. It
//! opens its own reader, so extraction never disturbs playback state.

use nova_subtitle::{parse_srt, Event};
use std::collections::HashMap;

use crate::demux::MediaFile;
use crate::error::MediaError;
use crate::track::TrackKind;

/// One text subtitle track and its cues in presentation order.
#[derive(Clone, Debug)]
pub struct SubtitleTrack {
    pub id: u32,
    pub language: Option<String>,
    pub codec: String,
    pub cues: Vec<Event>,
}

/// Extract every text subtitle track from a container (MP4 mov_text, Matroska
/// SRT/ASS/UTF-8). Bitmap subtitle tracks are rejected with a clear error
/// instead of being mistaken for text.
pub fn extract_subtitles(path: &str) -> Result<Vec<SubtitleTrack>, MediaError> {
    let mut media = MediaFile::open(path)?;
    let mut tracks: Vec<SubtitleTrack> = Vec::new();
    let mut ticks = HashMap::new();
    for track in media.tracks() {
        if !matches!(track.kind, TrackKind::Subtitle) {
            continue;
        }
        reject_bitmap(track.id, &track.codec)?;
        ticks.insert(
            track.id,
            track
                .time_base
                .map(|(n, d)| if d == 0 { 0.0 } else { n as f64 / d as f64 })
                .unwrap_or(0.0),
        );
        tracks.push(SubtitleTrack {
            id: track.id,
            language: track.language.clone(),
            codec: track.codec.clone(),
            cues: Vec::new(),
        });
    }
    if tracks.is_empty() {
        return Ok(tracks);
    }

    while let Some(packet) = media.next_packet()? {
        let Some(index) = tracks.iter().position(|t| t.id == packet.track_id) else {
            continue;
        };
        let text = decode_text_packet(&tracks[index].codec, &packet.data)?;
        let tick = ticks[&packet.track_id];
        let start = packet.pts as f64 * tick;
        let end = (packet.pts.saturating_add(packet.duration as i64)) as f64 * tick;
        tracks[index]
            .cues
            .extend(cues_from_packet(&text, start, end));
    }
    for track in &mut tracks {
        track.cues.sort_by(|a, b| a.start.total_cmp(&b.start));
    }
    Ok(tracks)
}

fn reject_bitmap(id: u32, codec: &str) -> Result<(), MediaError> {
    if matches!(codec, "bmp" | "vobsub" | "dvbsub" | "hdmv_pgs") {
        return Err(MediaError::Unsupported(format!(
            "bitmap subtitle track {id} ({codec}) is not supported"
        )));
    }
    Ok(())
}

/// mov_text samples carry a 2-byte big-endian UTF-8 length prefix; Matroska
/// text subtitles are already plain UTF-8.
// shortcut: ASS override tags and mov_text style boxes stay in the cue text;
// upgrade with a styled-text decoder when the renderer consumes styling.
fn decode_text_packet(codec: &str, data: &[u8]) -> Result<String, MediaError> {
    let text = if codec == "mov_text" {
        if data.len() < 2 {
            return Ok(String::new());
        }
        let length = u16::from_be_bytes([data[0], data[1]]) as usize;
        let end = 2 + length.min(data.len() - 2);
        String::from_utf8_lossy(&data[2..end])
    } else if matches!(codec, "srt" | "utf8" | "ass" | "ssa" | "webvtt") {
        String::from_utf8_lossy(data)
    } else {
        return Err(MediaError::Unsupported(format!(
            "subtitle codec {codec} is not supported"
        )));
    };
    Ok(text.trim_matches(['\r', '\n']).to_string())
}

/// Some muxers store a whole SRT cue (with its own timestamps) in one packet;
/// others store just the text and leave timing to the container.
fn cues_from_packet(text: &str, start: f64, end: f64) -> Vec<Event> {
    if text.contains("-->") {
        if let Ok(track) = parse_srt(text) {
            return track.events().to_vec();
        }
    }
    if text.is_empty() {
        return Vec::new();
    }
    vec![Event {
        layer: 0,
        start,
        end: end.max(start),
        text: text.to_string(),
        style: "Default".into(),
        margin_l: None,
        margin_r: None,
        margin_v: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mov_text_length_prefix_is_stripped() {
        let packet = [0, 3, b'h', b'i', b'!', b'x'];
        assert_eq!(decode_text_packet("mov_text", &packet).unwrap(), "hi!");
        assert_eq!(decode_text_packet("srt", b"hello\n").unwrap(), "hello");
        assert!(decode_text_packet("mov_text", &[0]).unwrap().is_empty());
    }

    #[test]
    fn bitmap_subtitles_are_rejected_by_name() {
        let error = reject_bitmap(4, "hdmv_pgs").unwrap_err();
        assert!(matches!(error, MediaError::Unsupported(_)));
        assert!(error.to_string().contains("bitmap subtitle track 4"));
        assert!(reject_bitmap(3, "mov_text").is_ok());
    }

    #[test]
    fn packet_timing_and_embedded_srt_timing_both_map_to_events() {
        let cues = cues_from_packet("hello", 1.0, 2.0);
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].start, cues[0].end), (1.0, 2.0));
        assert_eq!(cues[0].text, "hello");

        let cues = cues_from_packet("1\n00:00:02,000 --> 00:00:03,000\nworld", 0.0, 9.0);
        assert_eq!(cues.len(), 1);
        assert_eq!((cues[0].start, cues[0].end), (2.0, 3.0));
        assert_eq!(cues[0].text, "world");
        assert!(cues_from_packet("", 0.0, 1.0).is_empty());
    }
}
