//! Minimal ASS inline override-tag parser.
//!
//! Supported: `\b`, `\i`, `\u`, `\s`, `\c`/`\1c`, `\fs`, `\an`, `\pos`,
//! `\r` (reset to the event style or a named style), `\N`/`\n` line breaks and
//! `\h` non-breaking space. Everything else is ignored.

use crate::model::{Alignment, Rgba, Style};

#[cfg(test)]
#[path = "../../../tools/fuzz_harness.rs"]
mod harness;

/// A run of text with inline overrides. `None` means "inherit the style".
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TextSpan {
    pub text: String,
    pub colour: Option<Rgba>,
    pub bold: Option<bool>,
    pub italic: Option<bool>,
    pub underline: Option<bool>,
    pub strikeout: Option<bool>,
    pub font_size: Option<f32>,
}

/// The result of parsing one ASS event's text.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct StyledText {
    pub spans: Vec<TextSpan>,
    pub alignment: Option<Alignment>,
    pub position: Option<(f32, f32)>,
}

impl StyledText {
    pub fn plain(text: &str) -> Self {
        Self {
            spans: vec![TextSpan {
                text: text.to_string(),
                ..TextSpan::default()
            }],
            alignment: None,
            position: None,
        }
    }
}

#[derive(Clone, Debug, Default)]
struct Overrides {
    colour: Option<Rgba>,
    bold: Option<bool>,
    italic: Option<bool>,
    underline: Option<bool>,
    strikeout: Option<bool>,
    font_size: Option<f32>,
}

impl Overrides {
    fn from_style(style: &Style) -> Self {
        Self {
            colour: Some(style.primary_colour),
            bold: Some(style.bold),
            italic: Some(style.italic),
            underline: Some(style.underline),
            strikeout: Some(style.strikeout),
            font_size: Some(style.font_size),
        }
    }
}

/// Parse the `Text` field of an ASS/SSA event.
pub fn parse_ass_text(text: &str, style: &Style, styles: &[Style]) -> StyledText {
    let mut result = StyledText::default();
    let mut overrides = Overrides::default();
    let mut buffer = String::new();
    let mut index = 0;

    while index < text.len() {
        let byte = text.as_bytes()[index];
        match byte {
            b'{' => {
                if let Some(close) = text[index + 1..].find('}') {
                    flush_span(&mut result, &mut buffer, &overrides);
                    let block = &text[index + 1..index + 1 + close];
                    apply_block(
                        block,
                        &mut overrides,
                        &mut result,
                        &mut buffer,
                        style,
                        styles,
                    );
                    index += close + 2;
                } else {
                    buffer.push('{');
                    index += 1;
                }
            }
            b'\\' => {
                let rest = &text[index + 1..];
                if rest.starts_with('N') || rest.starts_with('n') {
                    buffer.push('\n');
                    index += 2;
                } else if rest.starts_with('h') {
                    buffer.push('\u{a0}');
                    index += 2;
                } else {
                    buffer.push('\\');
                    index += 1;
                }
            }
            _ => match text.get(index..).and_then(|rest| rest.chars().next()) {
                Some(ch) => {
                    buffer.push(ch);
                    index += ch.len_utf8();
                }
                None => break,
            },
        }
    }

    flush_span(&mut result, &mut buffer, &overrides);
    result
}

fn flush_span(result: &mut StyledText, buffer: &mut String, overrides: &Overrides) {
    if buffer.is_empty() {
        return;
    }
    result.spans.push(TextSpan {
        text: std::mem::take(buffer),
        colour: overrides.colour,
        bold: overrides.bold,
        italic: overrides.italic,
        underline: overrides.underline,
        strikeout: overrides.strikeout,
        font_size: overrides.font_size,
    });
}

fn apply_block(
    block: &str,
    overrides: &mut Overrides,
    result: &mut StyledText,
    buffer: &mut String,
    base: &Style,
    styles: &[Style],
) {
    for token in block.split('\\').skip(1) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let (name, args) = split_command(token);
        match name {
            "N" | "n" => buffer.push('\n'),
            "h" => buffer.push('\u{a0}'),
            "b" => overrides.bold = Some(parse_switch(args)),
            "i" => overrides.italic = Some(parse_switch(args)),
            "u" => overrides.underline = Some(parse_switch(args)),
            "s" => overrides.strikeout = Some(parse_switch(args)),
            "fs" => {
                if let Ok(size) = args.trim().parse::<f32>() {
                    if size > 0.0 {
                        overrides.font_size = Some(size);
                    }
                }
            }
            "an" => {
                if let Some(alignment) = args.trim().parse::<u8>().ok().and_then(Alignment::new) {
                    result.alignment = Some(alignment);
                }
            }
            "pos" => {
                let args = args.trim();
                let inner = args
                    .strip_prefix('(')
                    .and_then(|rest| rest.strip_suffix(')'))
                    .unwrap_or(args);
                let mut parts = inner.split(',').map(str::trim);
                if let (Some(x), Some(y)) = (parts.next(), parts.next()) {
                    if let (Ok(x), Ok(y)) = (x.parse::<f32>(), y.parse::<f32>()) {
                        result.position = Some((x, y));
                    }
                }
            }
            "c" | "1c" => {
                if let Some(colour) = Rgba::from_ass(args) {
                    overrides.colour = Some(colour);
                }
            }
            "r" => {
                let name = args.trim();
                *overrides = if name.is_empty() {
                    Overrides::default()
                } else {
                    styles
                        .iter()
                        .find(|style| style.name.eq_ignore_ascii_case(name))
                        .map(Overrides::from_style)
                        .unwrap_or_else(|| Overrides::from_style(base))
                };
            }
            _ => {}
        }
    }
}

/// Split `b1`, `fs48`, `pos(1,2)`, `1c&H...&` into command name and argument.
fn split_command(token: &str) -> (&str, &str) {
    // `\rStyleName` is the only supported command whose argument is alphabetic.
    if let Some(rest) = token.strip_prefix('r') {
        return ("r", rest);
    }
    if let Some(rest) = token.strip_prefix("1c") {
        return ("1c", rest);
    }
    let end = token
        .find(|c: char| !c.is_ascii_alphabetic())
        .unwrap_or(token.len());
    (&token[..end], &token[end..])
}

fn parse_switch(args: &str) -> bool {
    let args = args.trim();
    if args.is_empty() {
        return true;
    }
    args.parse::<f32>().map(|value| value > 0.0).unwrap_or(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Style;

    fn style() -> Style {
        Style::srt_default()
    }

    #[test]
    fn parses_bold_italic_colour_size_alignment_and_position() {
        let text = "{\\b1}Bold{\\b0} {\\i1}Italic{\\i0} {\\c&H0000FF&}Red{\\c&HFFFFFF&} {\\fs72}Big{\\an8}{\\pos(960,100)}";
        let parsed = parse_ass_text(text, &style(), &[style()]);
        assert_eq!(parsed.alignment, Alignment::new(8));
        assert_eq!(parsed.position, Some((960.0, 100.0)));

        let bold = parsed.spans.iter().find(|s| s.text == "Bold").unwrap();
        assert_eq!(bold.bold, Some(true));
        let italic = parsed.spans.iter().find(|s| s.text == "Italic").unwrap();
        assert_eq!(italic.italic, Some(true));
        let red = parsed.spans.iter().find(|s| s.text == "Red").unwrap();
        assert_eq!(red.colour, Some(Rgba::rgb(255, 0, 0)));
        let big = parsed.spans.iter().find(|s| s.text == "Big").unwrap();
        assert_eq!(big.font_size, Some(72.0));
    }

    #[test]
    fn line_breaks_and_unknown_tags() {
        let parsed = parse_ass_text("one\\Ntwo\\nthree {\\blur3\\t(0,100)}four", &style(), &[]);
        let joined: String = parsed.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(joined, "one\ntwo\nthree four");
        assert_eq!(parsed.spans.len(), 2);
    }

    #[test]
    fn reset_returns_to_base_or_named_style() {
        let base = style();
        let mut other = style();
        other.name = "Other".into();
        other.primary_colour = Rgba::rgb(0, 255, 0);
        other.bold = true;
        other.font_size = 90.0;

        let parsed = parse_ass_text(
            "{\\b1\\c&H0000FF&}x{\\r}y{\\rOther}z",
            &base,
            &[base.clone(), other],
        );
        let x = &parsed.spans[0];
        assert_eq!(x.colour, Some(Rgba::rgb(255, 0, 0)));
        assert_eq!(x.bold, Some(true));
        let y = &parsed.spans[1];
        assert_eq!(y.colour, None);
        assert_eq!(y.bold, None);
        let z = &parsed.spans[2];
        assert_eq!(z.colour, Some(Rgba::rgb(0, 255, 0)));
        assert_eq!(z.bold, Some(true));
        assert_eq!(z.font_size, Some(90.0));
    }

    #[test]
    fn multibyte_text_around_tag_boundaries_is_preserved() {
        for (text, expected) in [
            ("é{\\b1}ü", "éü"),
            ("日本{\\i1}語", "日本語"),
            ("😀{\\c&H00FFFF&}🎬", "😀🎬"),
            ("é{ü", "é{ü"),
        ] {
            let parsed = parse_ass_text(text, &style(), &[]);
            let joined: String = parsed.spans.iter().map(|span| span.text.as_str()).collect();
            assert_eq!(joined, expected, "input: {text}");
        }
    }

    #[test]
    fn malformed_blocks_do_not_panic_or_drop_text() {
        for text in [
            "{\\b1 unclosed",
            "{}text",
            "{\\\\}{\\",
            "a\\Nb\\\\c",
            "{\\pos(}x",
            "{\\fs}x",
        ] {
            let parsed = parse_ass_text(text, &style(), &[]);
            assert!(!parsed.spans.is_empty());
        }
    }

    #[test]
    fn malformed_tags_never_panic_or_grow_text() {
        let base = style();
        let mut named = style();
        named.name = "Other".into();
        for &seed in harness::SEEDS {
            for &len in harness::LENGTHS {
                let input = harness::text(seed, len);
                let parsed = parse_ass_text(&input, &base, &[base.clone(), named.clone()]);
                let emitted: usize = parsed.spans.iter().map(|span| span.text.len()).sum();
                // Tags are consumed, never duplicated; \N/\h fit in their source bytes.
                assert!(emitted <= input.len());
            }
        }
    }
}
