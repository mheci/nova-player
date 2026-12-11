//! WebVTT (`.vtt`) subtitle parser.

use crate::model::{Event, ParseError, SubtitleFormat, Track};

/// Parse a complete WebVTT document.
///
/// Supports `WEBVTT` headers, `NOTE` / `STYLE` / `REGION` blocks, optional cue
/// identifiers, both `MM:SS.mmm` and `HH:MM:SS.mmm` timestamps, basic alignment
/// cue settings, and inline `<b>`, `<i>`, `<u>` formatting tags.
pub fn parse_vtt(input: &str) -> Result<Track, ParseError> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let lines: Vec<&str> = input
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
        .collect();
    let mut track = Track::new(SubtitleFormat::WebVtt);
    let mut cursor = 0;

    // Skip leading blank lines.
    while cursor < lines.len() && lines[cursor].trim().is_empty() {
        cursor += 1;
    }
    if cursor >= lines.len() {
        return Ok(track);
    }

    let first = lines[cursor].trim_start();
    if !first.starts_with("WEBVTT") {
        return Err(ParseError::new(
            cursor + 1,
            "WebVTT document must begin with 'WEBVTT'",
        ));
    }
    // Advance past the header block (to the first blank line).
    cursor += 1;
    while cursor < lines.len() && !lines[cursor].trim().is_empty() {
        cursor += 1;
    }

    while cursor < lines.len() {
        if lines[cursor].trim().is_empty() {
            cursor += 1;
            continue;
        }

        let trimmed = lines[cursor].trim();
        // Skip NOTE, STYLE, and REGION metadata blocks.
        if trimmed.starts_with("NOTE")
            || trimmed == "STYLE"
            || trimmed.starts_with("STYLE ")
            || trimmed == "REGION"
            || trimmed.starts_with("REGION ")
        {
            while cursor < lines.len() && !lines[cursor].trim().is_empty() {
                cursor += 1;
            }
            continue;
        }

        // Optional cue identifier line before the `-->` timing line.
        if !lines[cursor].contains("-->") {
            cursor += 1;
            if cursor >= lines.len() || lines[cursor].trim().is_empty() {
                continue;
            }
        }

        let timing_line = cursor + 1;
        let timing = lines[cursor];
        let Some((start_text, rest)) = timing.split_once("-->") else {
            return Err(ParseError::new(
                timing_line,
                "expected '-->' in WebVTT cue timing line",
            ));
        };

        let start = parse_vtt_time(start_text.trim(), timing_line)?;
        let rest_trimmed = rest.trim();
        let mut rest_parts = rest_trimmed.split_whitespace();
        let end_token = rest_parts.next().unwrap_or_default();
        let end = parse_vtt_time(end_token, timing_line)?;
        if end < start {
            return Err(ParseError::new(timing_line, "end time precedes start time"));
        }

        let settings: Vec<&str> = rest_parts.collect();
        let alignment_prefix = cue_settings_alignment(&settings);
        cursor += 1;

        let text_start = cursor;
        while cursor < lines.len() && !lines[cursor].trim().is_empty() {
            cursor += 1;
        }

        let raw_text = lines[text_start..cursor].join("\n");
        let converted = convert_vtt_markup(&raw_text);
        let text = if let Some(prefix) = alignment_prefix {
            format!("{prefix}{converted}")
        } else {
            converted
        };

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

fn cue_settings_alignment(settings: &[&str]) -> Option<&'static str> {
    let mut horiz = 2u8; // center
    let mut top = false;
    let mut any = false;

    for setting in settings {
        let Some((key, val)) = setting.split_once(':') else {
            continue;
        };
        match key {
            "align" => match val {
                "start" | "left" => {
                    horiz = 1;
                    any = true;
                }
                "end" | "right" => {
                    horiz = 3;
                    any = true;
                }
                "center" | "middle" => {
                    horiz = 2;
                    any = true;
                }
                _ => {}
            },
            "line" => {
                let num_str = val.trim_end_matches('%');
                if let Ok(v) = num_str.parse::<f32>() {
                    if (val.ends_with('%') && (0.0..=30.0).contains(&v))
                        || (!val.ends_with('%') && (0.0..=3.0).contains(&v))
                    {
                        top = true;
                        any = true;
                    }
                }
            }
            _ => {}
        }
    }

    if !any {
        return None;
    }
    Some(match (top, horiz) {
        (true, 1) => r"{\an7}",
        (true, 2) => r"{\an8}",
        (true, 3) => r"{\an9}",
        (false, 1) => r"{\an1}",
        (false, 3) => r"{\an3}",
        _ => r"{\an2}",
    })
}

fn convert_vtt_markup(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut index = 0;

    while index < input.len() {
        let rest = &input[index..];
        if rest.starts_with('<') {
            if let Some(close) = rest.find('>') {
                let tag = rest[1..close].trim();
                match tag.to_ascii_lowercase().as_str() {
                    "b" => out.push_str(r"{\b1}"),
                    "/b" => out.push_str(r"{\b0}"),
                    "i" => out.push_str(r"{\i1}"),
                    "/i" => out.push_str(r"{\i0}"),
                    "u" => out.push_str(r"{\u1}"),
                    "/u" => out.push_str(r"{\u0}"),
                    _ => {}
                }
                index += close + 1;
                continue;
            }
        }
        if rest.starts_with('&') {
            if let Some(semi) = rest.find(';') {
                if semi <= 8 {
                    let entity = &rest[1..semi];
                    let replacement = match entity {
                        "amp" => Some("&"),
                        "lt" => Some("<"),
                        "gt" => Some(">"),
                        "nbsp" => Some("\u{a0}"),
                        "lrm" => Some("\u{200e}"),
                        "rlm" => Some("\u{200f}"),
                        _ => None,
                    };
                    if let Some(rep) = replacement {
                        out.push_str(rep);
                        index += semi + 1;
                        continue;
                    }
                }
            }
        }
        if let Some(ch) = rest.chars().next() {
            out.push(ch);
            index += ch.len_utf8();
        } else {
            break;
        }
    }

    out
}

fn parse_vtt_time(token: &str, line: usize) -> Result<f64, ParseError> {
    let parts: Vec<&str> = token.split(':').collect();
    let (hours, minutes, sec_field) = match parts.len() {
        2 => (0u32, parse_u32(parts[0], line, "minutes")?, parts[1]),
        3 => (
            parse_u32(parts[0], line, "hours")?,
            parse_u32(parts[1], line, "minutes")?,
            parts[2],
        ),
        _ => {
            return Err(ParseError::new(
                line,
                format!("invalid WebVTT timestamp '{token}'"),
            ));
        }
    };

    let (seconds_text, fraction_text) = sec_field
        .split_once('.')
        .or_else(|| sec_field.split_once(','))
        .ok_or_else(|| ParseError::new(line, format!("timestamp '{token}' has no milliseconds")))?;

    let seconds = parse_u32(seconds_text, line, "seconds")?;
    if minutes > 59 || seconds > 59 {
        return Err(ParseError::new(
            line,
            format!("timestamp '{token}' has out-of-range minutes or seconds"),
        ));
    }
    if fraction_text.is_empty()
        || fraction_text.len() > 3
        || !fraction_text.chars().all(|c| c.is_ascii_digit())
    {
        return Err(ParseError::new(
            line,
            format!("invalid milliseconds in timestamp '{token}'"),
        ));
    }
    let millis =
        fraction_text.parse::<u32>().unwrap_or(0) * 10u32.pow(3 - fraction_text.len() as u32);

    Ok(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds as f64 + millis as f64 / 1000.0)
}

fn parse_u32(value: &str, line: usize, name: &str) -> Result<u32, ParseError> {
    value.parse::<u32>().map_err(|_| {
        ParseError::new(
            line,
            format!("invalid {name} component '{value}' in WebVTT timestamp"),
        )
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const VTT_SAMPLE: &str = "\u{feff}WEBVTT - Sample Track

NOTE This is a comment
spanning two lines.

STYLE
::cue { color: white; }

cue-1
00:01.250 --> 00:03.500 align:start line:10%
<b>Hello</b> &amp; <i>welcome</i>

00:00:04.000 --> 00:00:06.000
<v Speaker>Second line
";

    #[test]
    fn parses_webvtt_cues_settings_and_markup() {
        let track = parse_vtt(VTT_SAMPLE).unwrap();
        assert_eq!(track.format(), SubtitleFormat::WebVtt);
        assert_eq!(track.events().len(), 2);

        let first = &track.events()[0];
        assert!((first.start - 1.25).abs() < 1e-6);
        assert!((first.end - 3.5).abs() < 1e-6);
        assert_eq!(first.text, r"{\an7}{\b1}Hello{\b0} & {\i1}welcome{\i0}");

        let second = &track.events()[1];
        assert!((second.start - 4.0).abs() < 1e-6);
        assert_eq!(second.text, "Second line");
    }

    #[test]
    fn rejects_missing_webvtt_header() {
        let err = parse_vtt("00:01.000 --> 00:02.000\nHi\n").unwrap_err();
        assert_eq!(err.line(), 1);
    }
}
