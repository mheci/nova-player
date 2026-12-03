//! ASS/SSA parsing (script info, style table, events).

use crate::model::{Alignment, Event, ParseError, Rgba, Style, SubtitleFormat, Track};

#[cfg(test)]
use crate::fuzz_harness as harness;

const ASS_STYLE_FORMAT: &str = "Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding";
const SSA_STYLE_FORMAT: &str = "Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding";
const EVENT_FORMAT: &str =
    "Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    None,
    ScriptInfo,
    Styles,
    Events,
}

/// Parse a complete ASS or SSA document.
pub fn parse_ass(input: &str) -> Result<Track, ParseError> {
    let input = input.strip_prefix('\u{feff}').unwrap_or(input);
    let mut track = Track::new(SubtitleFormat::Ass);
    track.styles.clear();

    let mut section = Section::None;
    let mut ass_v4_plus = true;
    let mut style_format = parse_format(ASS_STYLE_FORMAT);
    let mut event_format = parse_format(EVENT_FORMAT);

    for (index, raw_line) in input.lines().enumerate() {
        let line_number = index + 1;
        let line = raw_line.strip_suffix('\r').unwrap_or(raw_line);
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with(';') {
            continue;
        }

        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            let header = trimmed.to_ascii_lowercase();
            section = if header.contains("script info") {
                Section::ScriptInfo
            } else if header.contains("styles") {
                if header.contains("v4+") {
                    ass_v4_plus = true;
                    style_format = parse_format(ASS_STYLE_FORMAT);
                } else if header.contains("v4") {
                    ass_v4_plus = false;
                    style_format = parse_format(SSA_STYLE_FORMAT);
                }
                Section::Styles
            } else if header.contains("events") {
                Section::Events
            } else {
                Section::None
            };
            continue;
        }

        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let key = key.trim().to_ascii_lowercase();

        match section {
            Section::ScriptInfo => match key.as_str() {
                "scripttype" => {
                    ass_v4_plus = value.trim().ends_with('+');
                }
                "playresx" => {
                    if let Ok(width) = value.trim().parse::<f32>() {
                        if width > 0.0 {
                            track.play_res_x = width;
                        }
                    }
                }
                "playresy" => {
                    if let Ok(height) = value.trim().parse::<f32>() {
                        if height > 0.0 {
                            track.play_res_y = height;
                        }
                    }
                }
                _ => {}
            },
            Section::Styles => match key.as_str() {
                "format" => style_format = parse_format(value),
                "style" => {
                    let style = parse_style(value, &style_format, line_number, ass_v4_plus)?;
                    track.styles.push(style);
                }
                _ => {}
            },
            Section::Events => match key.as_str() {
                "format" => event_format = parse_format(value),
                "dialogue" => {
                    let event = parse_event(value, &event_format, line_number)?;
                    track.events.push(event);
                }
                _ => {}
            },
            Section::None => {}
        }
    }

    track.ensure_default_style();
    Ok(track)
}

fn parse_format(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|field| field.trim().to_ascii_lowercase().replace(' ', ""))
        .collect()
}

fn split_fields(value: &str, count: usize) -> Vec<&str> {
    if count == 0 {
        return Vec::new();
    }
    value.splitn(count, ',').collect()
}

fn parse_style(
    value: &str,
    format: &[String],
    line: usize,
    ass_v4_plus: bool,
) -> Result<Style, ParseError> {
    let mut style = if ass_v4_plus {
        Style::fallback()
    } else {
        Style {
            underline: false,
            strikeout: false,
            ..Style::fallback()
        }
    };

    for (field, raw) in format.iter().zip(split_fields(value, format.len())) {
        let raw = raw.trim();
        if raw.is_empty() {
            continue;
        }
        match field.as_str() {
            "name" => style.name = raw.to_string(),
            "fontname" | "font" => style.font_name = raw.to_string(),
            "fontsize" => style.font_size = number(raw, line, "Fontsize")?,
            "primarycolour" | "primarycolor" => {
                style.primary_colour = colour(raw, line, "PrimaryColour")?
            }
            "secondarycolour" | "secondarycolor" => {
                style.secondary_colour = colour(raw, line, "SecondaryColour")?
            }
            "outlinecolour" | "outlinecolor" | "tertiarycolour" | "tertiarycolor" => {
                style.outline_colour = colour(raw, line, "OutlineColour")?
            }
            "backcolour" | "backcolor" => style.back_colour = colour(raw, line, "BackColour")?,
            "bold" => style.bold = flag(raw, line, "Bold")?,
            "italic" => style.italic = flag(raw, line, "Italic")?,
            "underline" => style.underline = flag(raw, line, "Underline")?,
            "strikeout" => style.strikeout = flag(raw, line, "StrikeOut")?,
            "outline" => style.outline = number(raw, line, "Outline")?,
            "shadow" => style.shadow = number(raw, line, "Shadow")?,
            "alignment" => {
                let value = number(raw, line, "Alignment")? as u8;
                style.alignment = Alignment::new(value).ok_or_else(|| {
                    ParseError::new(line, format!("Alignment must be 1..=9, got {value}"))
                })?;
            }
            "marginl" => style.margin_l = number(raw, line, "MarginL")?,
            "marginr" => style.margin_r = number(raw, line, "MarginR")?,
            "marginv" => style.margin_v = number(raw, line, "MarginV")?,
            _ => {}
        }
    }

    if style.name.is_empty() {
        return Err(ParseError::new(line, "style has an empty name"));
    }
    Ok(style)
}

fn parse_event(value: &str, format: &[String], line: usize) -> Result<Event, ParseError> {
    let mut event = Event {
        layer: 0,
        start: 0.0,
        end: 0.0,
        text: String::new(),
        style: "Default".into(),
        margin_l: None,
        margin_r: None,
        margin_v: None,
    };
    let mut have_start = false;
    let mut have_end = false;

    for (field, raw) in format.iter().zip(split_fields(value, format.len())) {
        match field.as_str() {
            "layer" | "marked" => {
                let layer = raw.trim().trim_start_matches("Marked=").trim();
                event.layer = layer.parse::<i32>().unwrap_or(0);
            }
            "start" => {
                event.start = ass_time(raw.trim(), line)?;
                have_start = true;
            }
            "end" => {
                event.end = ass_time(raw.trim(), line)?;
                have_end = true;
            }
            "style" => {
                let name = raw.trim();
                event.style = if name.is_empty() {
                    "Default".into()
                } else {
                    name.to_string()
                };
            }
            "marginl" => event.margin_l = margin(raw, line, "MarginL")?,
            "marginr" => event.margin_r = margin(raw, line, "MarginR")?,
            "marginv" => event.margin_v = margin(raw, line, "MarginV")?,
            "text" => event.text = raw.to_string(),
            _ => {}
        }
    }

    if !have_start || !have_end {
        return Err(ParseError::new(
            line,
            "Dialogue line is missing a Start or End field",
        ));
    }
    if event.end < event.start {
        return Err(ParseError::new(line, "end time precedes start time"));
    }
    Ok(event)
}

fn number(value: &str, line: usize, field: &str) -> Result<f32, ParseError> {
    let parsed = value
        .trim()
        .parse::<f32>()
        .map_err(|_| ParseError::new(line, format!("invalid {field} value '{}'", value.trim())))?;
    if !parsed.is_finite() {
        return Err(ParseError::new(
            line,
            format!("{field} must be finite, got '{}'", value.trim()),
        ));
    }
    Ok(parsed)
}

fn flag(value: &str, line: usize, field: &str) -> Result<bool, ParseError> {
    value
        .trim()
        .parse::<i32>()
        .map(|number| number != 0)
        .map_err(|_| ParseError::new(line, format!("invalid {field} value '{}'", value.trim())))
}

fn colour(value: &str, line: usize, field: &str) -> Result<Rgba, ParseError> {
    Rgba::from_ass(value)
        .ok_or_else(|| ParseError::new(line, format!("invalid {field} colour '{}'", value.trim())))
}

fn margin(value: &str, line: usize, field: &str) -> Result<Option<f32>, ParseError> {
    let value = number(value, line, field)?;
    Ok((value != 0.0).then_some(value))
}

fn ass_time(value: &str, line: usize) -> Result<f64, ParseError> {
    let token = value.split_whitespace().next().unwrap_or_default();
    let parts: Vec<&str> = token.split(':').collect();
    if parts.len() != 3 {
        return Err(ParseError::new(
            line,
            format!("invalid ASS timestamp '{token}'"),
        ));
    }

    let hours = parts[0]
        .parse::<u32>()
        .map_err(|_| ParseError::new(line, format!("invalid hours in timestamp '{token}'")))?;
    let minutes = parts[1]
        .parse::<u32>()
        .map_err(|_| ParseError::new(line, format!("invalid minutes in timestamp '{token}'")))?;
    let (seconds_text, fraction_text) = parts[2].split_once('.').unwrap_or((parts[2], ""));
    let seconds = seconds_text
        .parse::<u32>()
        .map_err(|_| ParseError::new(line, format!("invalid seconds in timestamp '{token}'")))?;

    if minutes > 59 || seconds > 59 {
        return Err(ParseError::new(
            line,
            format!("timestamp '{token}' has out-of-range minutes or seconds"),
        ));
    }

    let fraction = if fraction_text.is_empty() {
        0
    } else if fraction_text.chars().all(|c| c.is_ascii_digit()) {
        let digits = &fraction_text[..fraction_text.len().min(3)];
        let value = digits.parse::<u32>().unwrap_or(0);
        value * 10u32.pow(3 - digits.len() as u32)
    } else {
        return Err(ParseError::new(
            line,
            format!("invalid fraction in timestamp '{token}'"),
        ));
    };

    Ok(hours as f64 * 3600.0 + minutes as f64 * 60.0 + seconds as f64 + fraction as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ASS_SAMPLE: &str = r#"[Script Info]
ScriptType: v4.00+
PlayResX: 1920
PlayResY: 1080

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,60,&H00FFFFFF,&H000000FF,&H00000000,&H64000000,0,0,0,0,100,100,0,0,1,3,1,2,60,60,45,1
Style: Banner,Verdana,72,&H000000FF,&H00FFFFFF,&H00000000,&H00000000,-1,0,1,0,100,100,0,0,1,2,2,8,20,30,40,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:01.00,0:00:04.00,Default,,0,0,0,,Hello
Dialogue: 1,0:00:02.00,0:00:06.00,Banner,,10,20,30,,Overlap
Dialogue: 0,0:00:07.00,0:00:09.00,Missing,,0,0,0,,Fallback style
"#;

    #[test]
    fn parses_script_info_styles_and_events() {
        let track = parse_ass(ASS_SAMPLE).unwrap();
        assert_eq!(track.play_res(), (1920.0, 1080.0));
        assert_eq!(track.events().len(), 3);

        let banner = track.style("Banner").unwrap();
        assert_eq!(banner.font_name, "Verdana");
        assert_eq!(banner.font_size, 72.0);
        assert_eq!(banner.primary_colour, Rgba::rgb(255, 0, 0));
        assert!(banner.bold);
        assert!(banner.underline);
        assert_eq!(banner.alignment, Alignment::new(8).unwrap());
        assert_eq!(banner.margin_l, 20.0);
        assert_eq!(banner.margin_r, 30.0);
        assert_eq!(banner.margin_v, 40.0);

        let event = &track.events()[1];
        assert_eq!(event.layer, 1);
        assert_eq!(event.start, 2.0);
        assert_eq!(event.style, "Banner");
        assert_eq!(event.margin_l, Some(10.0));
        assert_eq!(event.margin_r, Some(20.0));
        assert_eq!(event.margin_v, Some(30.0));
        assert_eq!(track.style_for(event).font_size, 72.0);
    }

    #[test]
    fn unknown_styles_fall_back_to_default() {
        let track = parse_ass(ASS_SAMPLE).unwrap();
        let event = track
            .events()
            .iter()
            .find(|event| event.style == "Missing")
            .unwrap();
        assert_eq!(track.style_for(event).name, "Default");
    }

    #[test]
    fn overlapping_events_are_layer_sorted() {
        let track = parse_ass(ASS_SAMPLE).unwrap();
        let active = track.active_at(3.0);
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].text, "Hello");
        assert_eq!(active[1].text, "Overlap");
    }

    #[test]
    fn parses_ssa_v4_styles() {
        let sample = r#"[Script Info]
ScriptType: v4.00

[V4 Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, TertiaryColour, BackColour, Bold, Italic, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, AlphaLevel, Encoding
Style: Default,Times,42,&H00FFFFFF,&H000000FF,&H0000FF00,&H00000000,-1,0,1,1,0,2,40,40,20,0,1

[Events]
Format: Marked, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: Marked=0,0:00:00.50,0:00:02.00,Default,,0,0,0,,SSA
"#;
        let track = parse_ass(sample).unwrap();
        let style = track.style("Default").unwrap();
        assert_eq!(style.outline_colour, Rgba::rgb(0, 255, 0));
        assert!(style.bold);
        assert!(!style.underline);
        assert_eq!(track.events()[0].layer, 0);
        assert_eq!(track.events()[0].start, 0.5);
    }

    #[test]
    fn rejects_bad_times_numbers_and_missing_fields() {
        let bad_time = parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:xx.00,0:00:02.00,Default,,0,0,0,,Hi\n",
        )
        .unwrap_err();
        assert_eq!(bad_time.line(), 3);

        let bad_size =
            parse_ass("[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Arial,big\n")
                .unwrap_err();
        assert_eq!(bad_size.line(), 3);

        let nan_size =
            parse_ass("[V4+ Styles]\nFormat: Name, Fontname, Fontsize\nStyle: Default,Arial,NaN\n")
                .unwrap_err();
        assert!(nan_size.message().contains("finite"));

        let missing_end = parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,Default,,0,0,0,,Hi\n",
        )
        .unwrap_err();
        assert_eq!(missing_end.line(), 3);
    }

    #[test]
    fn dialogue_text_may_contain_commas() {
        let track = parse_ass(
            "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hello, world, again\n",
        )
        .unwrap();
        assert_eq!(track.events()[0].text, "Hello, world, again");
    }

    #[test]
    fn malformed_documents_never_panic_or_oversize() {
        std::env::set_var("NOVA_MUTE", "1");
        let mut saw_events = false;
        for &seed in harness::SEEDS {
            for &len in harness::LENGTHS {
                let input = harness::text(seed, len);
                if let Ok(track) = parse_ass(&input) {
                    let lines = input.lines().count();
                    assert!(track.events().len() <= lines);
                    // parse_ass clears the default style and restores one.
                    assert!(track.styles().len() <= lines + 1);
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
        assert!(saw_events, "corpus must exercise non-empty ASS documents");
    }
}
