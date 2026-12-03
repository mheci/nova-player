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
    let mut formats = HashMap::new();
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
        formats.insert(
            track.id,
            track
                .extra_data
                .as_deref()
                .and_then(ass_event_format)
                .unwrap_or_else(default_ass_format),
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
        let cues = if matches!(tracks[index].codec.as_str(), "ass" | "ssa") {
            cues_from_ass_packet(&text, &formats[&packet.track_id], start, end)
        } else {
            cues_from_packet(&text, start, end)
        };
        tracks[index].cues.extend(cues);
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

/// Matroska S_TEXT/ASS blocks carry 9 fields (no Start/End — timing comes from
/// the block). This order is the fallback when CodecPrivate has no usable
/// `Format:` line, or when that line describes full ASS script dialogue.
const MATROSKA_ASS_FIELDS: [&str; 9] = [
    "readorder",
    "layer",
    "style",
    "name",
    "marginl",
    "marginr",
    "marginv",
    "effect",
    "text",
];

fn default_ass_format() -> Vec<String> {
    MATROSKA_ASS_FIELDS
        .iter()
        .map(|field| (*field).to_string())
        .collect()
}

/// Matroska stores the whole ASS script header as CodecPrivate. Pick the
/// `Format:` line that declares `Text`; the style block has one too.
fn ass_event_format(extra_data: &[u8]) -> Option<Vec<String>> {
    let header = String::from_utf8_lossy(extra_data);
    for line in header.lines() {
        let line = line.trim().trim_start_matches('\u{feff}');
        let lower = line.to_ascii_lowercase();
        let Some(value) = lower.strip_prefix("format:") else {
            continue;
        };
        let fields: Vec<String> = value
            .split(',')
            .map(|field| {
                field
                    .trim()
                    .trim_matches('\r')
                    .to_ascii_lowercase()
                    .replace(' ', "")
            })
            .collect();
        if fields.iter().any(|field| field == "text") {
            return Some(fields);
        }
    }
    None
}

/// Extract one ASS `Dialogue:` line or Matroska `S_TEXT/ASS` block. The field
/// order comes from the CodecPrivate `Format:` line, never from how many
/// commas happen to appear in the block. Matroska blocks omit the script label
/// and carry timing outside the block, so a full ASS `Format:` (with Start and
/// End) does not describe them; the standard 9-field block order is used then.
/// The raw Text — commas and `{\...}` override blocks included — is kept for
/// `nova_subtitle`'s renderer to style with `parse_ass_text`.
fn cues_from_ass_packet(line: &str, format: &[String], start: f64, end: f64) -> Vec<Event> {
    if line
        .get(..8)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("comment:"))
    {
        return Vec::new();
    }
    let labelled = line
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("dialogue:"));
    let value = if labelled { &line[9..] } else { line };

    let full_script = format.iter().any(|f| f == "start") && format.iter().any(|f| f == "end");
    let resolved: Vec<String> = if !labelled && full_script {
        default_ass_format()
    } else if format.iter().any(|f| f == "text") {
        format.to_vec()
    } else {
        default_ass_format()
    };
    let text_index = resolved
        .iter()
        .position(|field| field == "text")
        .unwrap_or_else(|| resolved.len() - 1);
    let trailing = resolved.len() - text_index - 1;
    let parts: Vec<&str> = value.split(',').collect();
    // splitn leaves every comma belonging to Text in its final field. When a
    // custom Format puts fields after Text, strip those from the right first.
    let raw = if trailing == 0 {
        value
            .splitn(text_index + 1, ',')
            .nth(text_index)
            .unwrap_or("")
            .to_string()
    } else {
        let text_end = parts.len().saturating_sub(trailing);
        if text_end > text_index {
            parts[text_index..text_end].join(",")
        } else {
            String::new()
        }
    };
    let raw = raw.trim_end_matches(['\r', '\n']);
    let text = raw.replace("\\N", "\n").replace("\\n", "\n");
    if text.is_empty() {
        return Vec::new();
    }
    let style = resolved
        .iter()
        .position(|field| field == "style")
        .and_then(|index| parts.get(index))
        .map(|name| name.trim())
        .filter(|name| !name.is_empty())
        .unwrap_or("Default");
    vec![Event {
        layer: 0,
        start,
        end: end.max(start),
        text,
        style: style.to_string(),
        margin_l: None,
        margin_r: None,
        margin_v: None,
    }]
}

#[cfg(test)]
mod tests {
    use super::*;
    use nova_subtitle::{parse_ass_text, Style};

    fn script_format() -> Vec<String> {
        ass_event_format(
            b"Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        )
        .unwrap()
    }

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

    #[test]
    fn ass_event_format_comes_from_codec_private() {
        let header = b"[Events]\r\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\r\n";
        let format = ass_event_format(header).unwrap();
        assert_eq!(format[0], "layer");
        assert_eq!(format.last().map(String::as_str), Some("text"));

        // A style-block Format has no Text field and must not be picked.
        assert!(ass_event_format(b"Format: Name, Fontname, Fontsize").is_none());
        assert_eq!(
            ass_event_format(b"no format here")
                .unwrap_or_else(default_ass_format)
                .len(),
            MATROSKA_ASS_FIELDS.len()
        );
    }

    #[test]
    fn matroska_nine_field_blocks_use_the_fallback_order() {
        // CodecPrivate declares the full ASS format, but Matroska stores only
        // ReadOrder, Layer, Style, Name, MarginL/R/V, Effect, Text in a block.
        let cues = cues_from_ass_packet(
            "0,0,Default,,0,0,0,,First ASS cue",
            &script_format(),
            0.0,
            1.0,
        );
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "First ASS cue");
        assert_eq!(cues[0].style, "Default");
        let cues = cues_from_ass_packet(
            "1,0,Default,,0,0,0,,{\\i1}Second{\\i0} ASS cue",
            &script_format(),
            1.0,
            2.0,
        );
        assert_eq!(cues[0].text, "{\\i1}Second{\\i0} ASS cue");
    }

    #[test]
    fn ass_text_index_comes_from_format_not_comma_count() {
        let script = script_format();
        // A comma in Text must not move Text to the next split field.
        let cues = cues_from_ass_packet(
            "1,0,Default,,0,0,0,,Hello, world {\\i1}styled{\\i0}",
            &script,
            1.0,
            2.0,
        );
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "Hello, world {\\i1}styled{\\i0}");
        assert_eq!(cues[0].style, "Default");

        // Commas inside an override block must not shift the Text field.
        let cues = cues_from_ass_packet(
            "2,0,Default,,0,0,0,,{\\pos(10,20)}styled",
            &script,
            2.0,
            3.0,
        );
        assert_eq!(cues[0].text, "{\\pos(10,20)}styled");

        // A declared 9-field CodecPrivate format is used as-is.
        let block_format = ass_event_format(
            b"Format: ReadOrder, Layer, Style, Name, MarginL, MarginR, MarginV, Effect, Text",
        )
        .unwrap();
        let cues = cues_from_ass_packet("3,0,Other,,0,0,0,,Hello, world", &block_format, 3.0, 4.0);
        assert_eq!(cues[0].text, "Hello, world");
        assert_eq!(cues[0].style, "Other");

        // Without any Format line the standard Matroska 9-field order applies.
        let cues = cues_from_ass_packet("4,0,Default,,0,0,0,,Hello, world", &[], 4.0, 5.0);
        assert_eq!(cues[0].text, "Hello, world");
    }

    #[test]
    fn ass_text_before_a_trailing_field_is_isolated() {
        // ASS allows reordered event formats; Text need not be the last field.
        let format = ass_event_format(
            b"Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Text, Effect",
        )
        .unwrap();
        let cues = cues_from_ass_packet(
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,Hello, world,Tail",
            &format,
            0.0,
            1.0,
        );
        assert_eq!(cues[0].text, "Hello, world");
        assert_eq!(cues[0].style, "Default");
    }

    #[test]
    fn ass_dialogue_keeps_the_text_field_and_its_override_tags() {
        let format = script_format();
        let cues = cues_from_ass_packet(
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,First ASS cue",
            &format,
            0.0,
            1.0,
        );
        assert_eq!(cues.len(), 1);
        assert_eq!(cues[0].text, "First ASS cue");
        assert_eq!(cues[0].style, "Default");
        assert_eq!((cues[0].start, cues[0].end), (0.0, 1.0));

        let cues = cues_from_ass_packet(
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,{\\i1}Second{\\i0} ASS cue",
            &format,
            1.0,
            2.0,
        );
        assert_eq!(cues[0].text, "{\\i1}Second{\\i0} ASS cue");
        // The renderer feeds this text to parse_ass_text, which applies spans.
        let styled = parse_ass_text(&cues[0].text, &Style::srt_default(), &[]);
        let joined: String = styled.spans.iter().map(|span| span.text.as_str()).collect();
        assert_eq!(joined, "Second ASS cue");
        assert!(styled.spans.iter().any(|span| span.italic == Some(true)));
    }

    #[test]
    fn ass_commas_in_text_and_custom_field_order_are_preserved() {
        let format = script_format();
        let cues = cues_from_ass_packet(
            "Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,hello, world",
            &format,
            0.0,
            1.0,
        );
        assert_eq!(cues[0].text, "hello, world");

        let custom: Vec<String> = ["end", "start", "text"]
            .iter()
            .map(|f| (*f).into())
            .collect();
        let cues = cues_from_ass_packet(
            "Dialogue: 0:00:02.00,0:00:01.00,hello, world",
            &custom,
            1.0,
            2.0,
        );
        assert_eq!(cues[0].text, "hello, world");
        assert!(cues_from_ass_packet(
            "Comment: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,ignored",
            &format,
            0.0,
            1.0,
        )
        .is_empty());
        assert!(cues_from_ass_packet(
            "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,one\\Ntwo",
            &format,
            0.0,
            1.0,
        )[0]
        .text
        .contains('\n'));
    }
}
