//! SubRip (`.srt`) parsing.

use crate::model::{Event, ParseError, SubtitleFormat, Track};

#[cfg(test)]
use crate::fuzz_harness as harness;

/// Parse a complete SRT document.
///
/// Numeric cue indexes are optional. Both `,` and `.` millisecond separators
/// are accepted, as are extra SRT position fields after the end timestamp.
pub fn parse_srt(input: &str) -> Result<Track, ParseError> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let lines: Vec<&str> = input.lines().collect();
    let mut track = Track::new(SubtitleFormat::Srt);
    let mut cursor = 0;

    while cursor < lines.len() {
        if lines[cursor].trim().is_empty() {
            cursor += 1;
            continue;
        }

        let block_line = cursor + 1;
        let head = lines[cursor]
            .trim_start_matches('\u{feff}')
            .trim()
            .to_string();

        if !head.is_empty() && head.chars().all(|c| c.is_ascii_digit()) {
            cursor += 1;
        }

        let Some(timing) = lines.get(cursor) else {
            return Err(ParseError::new(block_line, "missing timestamp line"));
        };
        let timing_line = cursor + 1;
        let Some((start_text, end_text)) = timing.split_once("-->") else {
            return Err(ParseError::new(
                timing_line,
                "expected '-->' in timestamp line",
            ));
        };
        let start = parse_srt_time(start_text.trim(), timing_line)?;
        let end = parse_srt_time(end_text.trim(), timing_line)?;
        if end < start {
            return Err(ParseError::new(timing_line, "end time precedes start time"));
        }
        cursor += 1;

        let text_start = cursor;
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            cursor += 1;
        }
        let text = lines[text_start..cursor]
            .iter()
            .map(|line| line.strip_suffix('\r').unwrap_or(line))
            .collect::<Vec<_>>()
            .join("\n");

        track.events.push(Event {
            layer: 0,
            start,
            end,
            text,
            style: "Default".into(),
            margin_l: None,
            margin_r: None,
            margin_v: None,
        });
    }

    Ok(track)
}

fn parse_srt_time(value: &str, line: usize) -> Result<f64, ParseError> {
    let token = value.split_whitespace().next().unwrap_or_default();
    let parts: Vec<&str> = token.split(':').collect();
    if parts.len() != 3 {
        return Err(ParseError::new(
            line,
            format!("invalid SRT timestamp '{token}'"),
        ));
    }

    let hours = parse_component(parts[0], line, "hours")?;
    let minutes = parse_component(parts[1], line, "minutes")?;
    let seconds_part = parts[2];
    let (seconds_text, fraction_text) = seconds_part
        .split_once(',')
        .or_else(|| seconds_part.split_once('.'))
        .ok_or_else(|| ParseError::new(line, format!("timestamp '{token}' has no milliseconds")))?;

    let seconds = parse_component(seconds_text, line, "seconds")?;
    let millis = parse_fraction(fraction_text, line, token)?;
    if minutes > 59 || seconds > 59 {
        return Err(ParseError::new(
            line,
            format!("timestamp '{token}' has out-of-range minutes or seconds"),
        ));
    }

    Ok(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds as f64 + millis as f64 / 1000.0)
}

fn parse_component(value: &str, line: usize, name: &str) -> Result<u32, ParseError> {
    value.parse::<u32>().map_err(|_| {
        ParseError::new(
            line,
            format!("invalid {name} component '{value}' in timestamp"),
        )
    })
}

fn parse_fraction(value: &str, line: usize, timestamp: &str) -> Result<u32, ParseError> {
    if value.is_empty() || value.len() > 3 || !value.chars().all(|c| c.is_ascii_digit()) {
        return Err(ParseError::new(
            line,
            format!("invalid milliseconds in timestamp '{timestamp}'"),
        ));
    }
    let millis = value.parse::<u32>().map_err(|_| {
        ParseError::new(
            line,
            format!("invalid milliseconds in timestamp '{timestamp}'"),
        )
    })?;
    Ok(millis * 10u32.pow(3 - value.len() as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\u{feff}1\r\n00:00:01,000 --> 00:00:03,500\r\nHello\r\nworld\r\n\r\n2\r\n00:00:04.250 --> 00:00:06,000\r\nSecond\r\n";

    #[test]
    fn parses_cues_and_normalises_line_endings() {
        let track = parse_srt(SAMPLE).unwrap();
        assert_eq!(track.events().len(), 2);
        let first = &track.events()[0];
        assert_eq!(first.start, 1.0);
        assert_eq!(first.end, 3.5);
        assert_eq!(first.text, "Hello\nworld");
        assert_eq!(track.events()[1].start, 4.25);
        assert_eq!(track.format(), SubtitleFormat::Srt);
    }

    #[test]
    fn active_lookup_handles_gaps_and_boundaries() {
        let track = parse_srt(SAMPLE).unwrap();
        assert_eq!(track.active_at(0.5).len(), 0);
        assert_eq!(track.active_at(1.0).len(), 1);
        assert_eq!(track.active_at(3.5).len(), 0);
        assert_eq!(track.active_at(4.9).len(), 1);
    }

    #[test]
    fn rejects_missing_arrow_and_bad_times() {
        let no_arrow = parse_srt("1\n00:00:01,000 00:00:02,000\nHi\n").unwrap_err();
        assert!(no_arrow.message().contains("-->"));

        let bad_time = parse_srt("1\n00:00:xx,000 --> 00:00:02,000\nHi\n").unwrap_err();
        assert_eq!(bad_time.line(), 2);

        let reversed = parse_srt("1\n00:00:03,000 --> 00:00:02,000\nHi\n").unwrap_err();
        assert!(reversed.message().contains("precedes"));

        let no_millis = parse_srt("1\n00:00:03 --> 00:00:04\nHi\n").unwrap_err();
        assert!(no_millis.message().contains("milliseconds"));
    }

    #[test]
    fn accepts_position_fields_and_missing_index() {
        let track = parse_srt("00:00:01,000 --> 00:00:02,000 X1:1 X2:2 Y1:3 Y2:4\nHi\n").unwrap();
        assert_eq!(track.events().len(), 1);
        assert_eq!(track.events()[0].text, "Hi");
    }

    #[test]
    fn malformed_documents_never_panic_or_oversize() {
        std::env::set_var("NOVA_MUTE", "1");
        let mut saw_events = false;
        for &seed in harness::SEEDS {
            for &len in harness::LENGTHS {
                let input = harness::text(seed, len);
                if let Ok(track) = parse_srt(&input) {
                    assert!(track.events().len() <= input.lines().count());
                    if !track.events().is_empty() {
                        saw_events = true;
                    }
                    for event in track.events() {
                        assert!(event.text.len() <= input.len());
                        assert!(event.start.is_finite() && event.end.is_finite());
                        assert!(event.start <= event.end);
                    }
                }
            }
        }
        assert!(saw_events, "corpus must exercise non-empty SRT documents");
    }
}
