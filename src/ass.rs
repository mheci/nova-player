//! Dependency-free ASS parsing and static style resolution.
//!
//! This covers Script Info, V4+ styles, Dialogue events and common inline style
//! overrides. Static overrides support `\b`, `\i`, `\u`, `\s`, `\fn`, `\fs`,
//! `\c`/`\1c`-`\4c`, `\alpha`/`\1a`-`\4a`, `\an`, `\pos`, `\fscx`, `\fscy`,
//! `\fsp`, `\frz`, `\bord`, `\shad` and `\r`, plus `\N`, `\n`, `\h` and `\\`.
//! Bold is stored as a boolean; font weights, relative values and decimal colours
//! are outside this subset. It does not shape or draw text, and it does not
//! evaluate timed transforms, karaoke, vector drawings or positioning animations.

/// Parsed ASS document. Events are sorted by start time, preserving source order
/// for equal starts. Malformed records are skipped without discarding later records.
#[derive(Debug, Clone, Default)]
pub struct AssDocument {
    pub script_info: AssScriptInfo,
    pub styles: Vec<AssStyle>,
    pub events: Vec<AssEvent>,
}

impl AssDocument {
    /// Look up a style by name. ASS style lookup is ASCII case-insensitive;
    /// the last definition wins when a file defines the same name more than once.
    pub fn style(&self, name: &str) -> Option<&AssStyle> {
        self.styles
            .iter()
            .rev()
            .find(|style| style.name.eq_ignore_ascii_case(name))
    }

    /// All events active at `at_time`, in start-time/source order. Starts are
    /// inclusive, ends are exclusive, and overlapping events are all returned.
    /// Non-finite times return an empty iterator.
    pub fn active(&self, at_time: f64) -> impl Iterator<Item = &AssEvent> {
        let limit = if at_time.is_finite() {
            self.events.partition_point(|event| event.start <= at_time)
        } else {
            0
        };
        self.events[..limit]
            .iter()
            .filter(move |event| event.end > at_time)
    }

    pub fn is_empty(&self) -> bool {
        self.events.is_empty()
    }
}

/// Script-level metadata used by ASS layout.
#[derive(Debug, Clone, PartialEq)]
pub struct AssScriptInfo {
    pub title: Option<String>,
    pub script_type: Option<String>,
    pub play_res_x: f64,
    pub play_res_y: f64,
    pub wrap_style: u8,
    pub scaled_border_and_shadow: bool,
    pub ycbcr_matrix: Option<String>,
}

impl Default for AssScriptInfo {
    fn default() -> Self {
        Self {
            title: None,
            script_type: None,
            play_res_x: 384.0,
            play_res_y: 288.0,
            wrap_style: 0,
            scaled_border_and_shadow: false,
            ycbcr_matrix: None,
        }
    }
}

/// ASS colours use BGR byte order and inverted alpha. This representation uses
/// conventional RGBA, where alpha 0 is transparent and 255 is opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AssColor {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl AssColor {
    fn opaque(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }
}

/// A resolved V4+ style. Distances are in script pixels and scales are percentages.
#[derive(Debug, Clone, PartialEq)]
pub struct AssStyle {
    pub name: String,
    pub font_name: String,
    pub font_size: f64,
    pub primary_color: AssColor,
    pub secondary_color: AssColor,
    pub outline_color: AssColor,
    pub back_color: AssColor,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strike_out: bool,
    pub scale_x: f64,
    pub scale_y: f64,
    pub spacing: f64,
    pub angle: f64,
    pub border_style: u8,
    pub outline: f64,
    pub shadow: f64,
    /// ASS numpad alignment, 1 through 9.
    pub alignment: u8,
    pub margin_left: f64,
    pub margin_right: f64,
    pub margin_vertical: f64,
    pub encoding: i32,
}

impl Default for AssStyle {
    fn default() -> Self {
        let white = AssColor::opaque(255, 255, 255);
        let black = AssColor::opaque(0, 0, 0);
        Self {
            name: "Default".into(),
            font_name: "Segoe UI".into(),
            font_size: 48.0,
            primary_color: white,
            secondary_color: white,
            outline_color: black,
            back_color: black,
            bold: false,
            italic: false,
            underline: false,
            strike_out: false,
            scale_x: 100.0,
            scale_y: 100.0,
            spacing: 0.0,
            angle: 0.0,
            border_style: 1,
            outline: 2.0,
            shadow: 0.0,
            alignment: 2,
            margin_left: 10.0,
            margin_right: 10.0,
            margin_vertical: 10.0,
            encoding: 1,
        }
    }
}

/// One Dialogue event. Empty margins inherit the referenced style.
#[derive(Debug, Clone, PartialEq)]
pub struct AssEvent {
    pub layer: i32,
    pub start: f64,
    pub end: f64,
    pub style: String,
    pub actor: String,
    pub margin_left: Option<f64>,
    pub margin_right: Option<f64>,
    pub margin_vertical: Option<f64>,
    pub effect: String,
    /// Original Dialogue text, retained for timed tags and karaoke support later.
    pub text: String,
    /// Statically resolved text runs. Unsupported override tags are ignored.
    pub runs: Vec<AssRun>,
}

/// Text with a fully resolved style. A position applies from this run onward
/// until another `\pos` override or the end of the event.
#[derive(Debug, Clone, PartialEq)]
pub struct AssRun {
    pub text: String,
    pub style: AssStyle,
    pub position: Option<(f64, f64)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Section {
    Other,
    ScriptInfo,
    Styles,
    Events,
}

/// Parse ASS text. The caller owns byte decoding; a leading UTF-8 BOM is accepted.
pub fn parse(text: &str) -> AssDocument {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let mut document = AssDocument::default();
    let mut section = Section::Other;
    let mut style_columns = Vec::new();
    let mut event_columns = Vec::new();

    for raw_line in text.lines() {
        let line = raw_line.trim_start();
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            section = match trimmed.to_ascii_lowercase().as_str() {
                "[script info]" => Section::ScriptInfo,
                "[v4+ styles]" => Section::Styles,
                "[events]" => Section::Events,
                _ => Section::Other,
            };
            continue;
        }

        match section {
            Section::ScriptInfo => parse_script_info(line, &mut document.script_info),
            Section::Styles => {
                if let Some(value) = named_line(line, "format") {
                    style_columns = parse_columns(value);
                } else if let Some(value) = named_line(line, "style") {
                    if let Some(style) = parse_style(&style_columns, value) {
                        if let Some(existing) = document
                            .styles
                            .iter_mut()
                            .find(|old| old.name.eq_ignore_ascii_case(&style.name))
                        {
                            *existing = style;
                        } else {
                            document.styles.push(style);
                        }
                    }
                }
            }
            Section::Events => {
                if let Some(value) = named_line(line, "format") {
                    event_columns = parse_columns(value);
                } else if let Some(value) = named_line(line, "dialogue") {
                    if let Some(event) = parse_event(&event_columns, value) {
                        document.events.push(event);
                    }
                }
            }
            Section::Other => {}
        }
    }

    let events = std::mem::take(&mut document.events);
    for mut event in events {
        let base = document.style(&event.style).cloned().unwrap_or_default();
        event.runs = parse_runs(&event.text, &base, &document);
        document.events.push(event);
    }
    document
        .events
        .sort_by(|left, right| left.start.total_cmp(&right.start));
    document
}

fn parse_script_info(line: &str, info: &mut AssScriptInfo) {
    let Some((key, value)) = line.split_once(':') else {
        return;
    };
    let value = value.trim();
    match key.trim().to_ascii_lowercase().as_str() {
        "title" => info.title = (!value.is_empty()).then(|| value.to_owned()),
        "scripttype" => info.script_type = (!value.is_empty()).then(|| value.to_owned()),
        "playresx" => {
            if let Some(number) = finite_number(value).filter(|number| *number > 0.0) {
                info.play_res_x = number;
            }
        }
        "playresy" => {
            if let Some(number) = finite_number(value).filter(|number| *number > 0.0) {
                info.play_res_y = number;
            }
        }
        "wrapstyle" => {
            if let Some(number) = value.parse::<u8>().ok().filter(|number| *number <= 3) {
                info.wrap_style = number;
            }
        }
        "scaledborderandshadow" => {
            info.scaled_border_and_shadow = match value.to_ascii_lowercase().as_str() {
                "yes" | "true" | "1" => Some(true),
                "no" | "false" | "0" => Some(false),
                _ => None,
            }
            .unwrap_or(info.scaled_border_and_shadow);
        }
        "ycbcr matrix" | "ycbcrmatrix" => {
            info.ycbcr_matrix = (!value.is_empty()).then(|| value.to_owned())
        }
        _ => {}
    }
}

fn named_line<'a>(line: &'a str, name: &str) -> Option<&'a str> {
    let (prefix, value) = line.split_once(':')?;
    prefix.trim().eq_ignore_ascii_case(name).then_some(value)
}

fn parse_columns(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|column| column.trim().to_ascii_lowercase())
        .collect()
}

fn field<'a>(columns: &[String], values: &'a [&'a str], name: &str) -> Option<&'a str> {
    let index = columns.iter().position(|column| column == name)?;
    values.get(index).copied()
}

fn parse_style(columns: &[String], line: &str) -> Option<AssStyle> {
    if columns.is_empty() {
        return None;
    }
    let values: Vec<&str> = line.split(',').collect();
    let name = field(columns, &values, "name")?.trim().to_owned();
    if name.is_empty() {
        return None;
    }
    let mut style = AssStyle {
        name,
        ..AssStyle::default()
    };
    if let Some(value) = field(columns, &values, "fontname") {
        style.font_name = value.trim().to_owned();
    }
    if let Some(value) = field(columns, &values, "fontsize") {
        style.font_size = nonnegative_number(value)?;
    }
    if let Some(value) = field(columns, &values, "primarycolour") {
        style.primary_color = parse_color(value)?;
    }
    if let Some(value) = field(columns, &values, "secondarycolour") {
        style.secondary_color = parse_color(value)?;
    }
    if let Some(value) = field(columns, &values, "outlinecolour") {
        style.outline_color = parse_color(value)?;
    }
    if let Some(value) = field(columns, &values, "backcolour") {
        style.back_color = parse_color(value)?;
    }
    for (name, target) in [
        ("bold", &mut style.bold),
        ("italic", &mut style.italic),
        ("underline", &mut style.underline),
        ("strikeout", &mut style.strike_out),
    ] {
        if let Some(value) = field(columns, &values, name) {
            *target = parse_style_bool(value)?;
        }
    }
    if let Some(value) = field(columns, &values, "scalex") {
        style.scale_x = finite_number(value)?;
    }
    if let Some(value) = field(columns, &values, "scaley") {
        style.scale_y = finite_number(value)?;
    }
    if let Some(value) = field(columns, &values, "spacing") {
        style.spacing = finite_number(value)?;
    }
    if let Some(value) = field(columns, &values, "angle") {
        style.angle = finite_number(value)?;
    }
    if let Some(value) = field(columns, &values, "borderstyle") {
        style.border_style = match value.trim().parse::<u8>().ok()? {
            1 => 1,
            3 => 3,
            _ => return None,
        };
    }
    if let Some(value) = field(columns, &values, "outline") {
        style.outline = nonnegative_number(value)?;
    }
    if let Some(value) = field(columns, &values, "shadow") {
        style.shadow = nonnegative_number(value)?;
    }
    if let Some(value) = field(columns, &values, "alignment") {
        style.alignment = value
            .trim()
            .parse::<u8>()
            .ok()
            .filter(|alignment| (1..=9).contains(alignment))?;
    }
    for (name, target) in [
        ("marginl", &mut style.margin_left),
        ("marginr", &mut style.margin_right),
        ("marginv", &mut style.margin_vertical),
    ] {
        if let Some(value) = field(columns, &values, name) {
            *target = nonnegative_number(value)?;
        }
    }
    if let Some(value) = field(columns, &values, "encoding") {
        style.encoding = value.trim().parse().ok()?;
    }
    Some(style)
}

fn parse_style_bool(value: &str) -> Option<bool> {
    match value.trim().parse::<i32>().ok()? {
        0 => Some(false),
        -1 | 1 => Some(true),
        _ => None,
    }
}

fn parse_event(columns: &[String], line: &str) -> Option<AssEvent> {
    if columns.is_empty() || columns.last().map(String::as_str) != Some("text") {
        return None;
    }
    let values: Vec<&str> = line.splitn(columns.len(), ',').collect();
    let start = parse_timestamp(field(columns, &values, "start")?)?;
    let end = parse_timestamp(field(columns, &values, "end")?)?;
    if end <= start {
        return None;
    }
    let style = field(columns, &values, "style")
        .map(str::trim)
        .filter(|style| !style.is_empty())
        .unwrap_or("Default")
        .to_owned();
    Some(AssEvent {
        layer: field(columns, &values, "layer")?.trim().parse().ok()?,
        start,
        end,
        style,
        actor: field(columns, &values, "name")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        margin_left: optional_nonnegative(field(columns, &values, "marginl"))?,
        margin_right: optional_nonnegative(field(columns, &values, "marginr"))?,
        margin_vertical: optional_nonnegative(field(columns, &values, "marginv"))?,
        effect: field(columns, &values, "effect")
            .unwrap_or_default()
            .trim()
            .to_owned(),
        text: field(columns, &values, "text")?.trim().to_owned(),
        runs: Vec::new(),
    })
}

fn optional_nonnegative(value: Option<&str>) -> Option<Option<f64>> {
    match value.map(str::trim) {
        None | Some("") => Some(None),
        Some(value) => nonnegative_number(value).map(Some),
    }
}

/// ASS timestamps are `H:MM:SS.cc`. One-to-three fractional digits are accepted
/// so millisecond timestamps also load; minutes and seconds must be below 60.
fn parse_timestamp(value: &str) -> Option<f64> {
    let mut parts = value.trim().split(':');
    let hours = parts.next()?;
    let minutes = parts.next()?;
    let seconds = parts.next()?;
    if parts.next().is_some()
        || !hours.bytes().all(|byte| byte.is_ascii_digit())
        || !minutes.bytes().all(|byte| byte.is_ascii_digit())
    {
        return None;
    }
    let hours = hours.parse::<u64>().ok()?;
    let minutes = minutes.parse::<u64>().ok()?;
    if minutes >= 60 {
        return None;
    }
    let (seconds, fraction) = seconds.split_once('.')?;
    if !seconds.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let seconds = seconds.parse::<u64>().ok()?;
    if seconds >= 60
        || fraction.is_empty()
        || fraction.len() > 3
        || !fraction.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let milliseconds = match fraction.len() {
        1 => fraction.parse::<u64>().ok()? * 100,
        2 => fraction.parse::<u64>().ok()? * 10,
        _ => fraction.parse::<u64>().ok()?,
    };
    let total = hours as f64 * 3600.0
        + minutes as f64 * 60.0
        + seconds as f64
        + milliseconds as f64 / 1000.0;
    total.is_finite().then_some(total)
}

fn parse_runs(text: &str, base: &AssStyle, document: &AssDocument) -> Vec<AssRun> {
    let mut style = base.clone();
    let mut position = None;
    let mut runs = Vec::new();
    let mut literal = String::new();
    let mut rest = text;

    while !rest.is_empty() {
        let Some(offset) = rest.find(['{', '\\']) else {
            literal.push_str(rest);
            break;
        };
        literal.push_str(&rest[..offset]);
        rest = &rest[offset..];

        if rest.starts_with('{') {
            if let Some(end) = rest[1..].find('}') {
                push_run(&mut runs, &literal, &style, position);
                literal.clear();
                apply_overrides(&rest[1..1 + end], &mut style, &mut position, document);
                rest = &rest[end + 2..];
            } else {
                literal.push('{');
                rest = &rest[1..];
            }
            continue;
        }

        let escaped = if rest.starts_with("\\N") || rest.starts_with("\\n") {
            Some(("\n", 2))
        } else if rest.starts_with("\\h") {
            Some(("\u{a0}", 2))
        } else if rest.starts_with("\\\\") {
            Some(("\\", 2))
        } else {
            None
        };
        if let Some((replacement, length)) = escaped {
            literal.push_str(replacement);
            rest = &rest[length..];
        } else {
            literal.push('\\');
            rest = &rest[1..];
        }
    }
    push_run(&mut runs, &literal, &style, position);
    runs
}

fn push_run(runs: &mut Vec<AssRun>, text: &str, style: &AssStyle, position: Option<(f64, f64)>) {
    if text.is_empty() {
        return;
    }
    if let Some(last) = runs.last_mut() {
        if last.style == *style && last.position == position {
            last.text.push_str(text);
            return;
        }
    }
    runs.push(AssRun {
        text: text.to_owned(),
        style: style.clone(),
        position,
    });
}

fn apply_overrides(
    block: &str,
    style: &mut AssStyle,
    position: &mut Option<(f64, f64)>,
    document: &AssDocument,
) {
    let mut rest = block;
    while let Some((raw_tag, remaining)) = next_override(rest) {
        rest = remaining;
        let raw_tag = raw_tag.strip_prefix('*').unwrap_or(raw_tag);
        let (name, arguments) = split_override_tag(raw_tag);
        let name = name.to_ascii_lowercase();
        let arguments = arguments.trim();
        match name.as_str() {
            "b" => {
                if let Some(value) = override_bool(arguments) {
                    style.bold = value;
                }
            }
            "i" => {
                if let Some(value) = override_bool(arguments) {
                    style.italic = value;
                }
            }
            "u" => {
                if let Some(value) = override_bool(arguments) {
                    style.underline = value;
                }
            }
            "s" => {
                if let Some(value) = override_bool(arguments) {
                    style.strike_out = value;
                }
            }
            "fn" => {
                if !arguments.is_empty() {
                    style.font_name = arguments.to_owned();
                }
            }
            "fs" => {
                if let Some(value) = finite_number(arguments).filter(|value| *value >= 0.0) {
                    style.font_size = value;
                }
            }
            "c" | "1c" | "2c" | "3c" | "4c" => {
                if let Some(color) = parse_color(arguments) {
                    let target = match name.as_str() {
                        "c" | "1c" => &mut style.primary_color,
                        "2c" => &mut style.secondary_color,
                        "3c" => &mut style.outline_color,
                        _ => &mut style.back_color,
                    };
                    *target = color;
                }
            }
            "alpha" | "1a" | "2a" | "3a" | "4a" => {
                if let Some(transparency) = parse_alpha(arguments) {
                    let alpha = 255 - transparency;
                    let target = match name.as_str() {
                        "alpha" => None,
                        "1a" => Some(&mut style.primary_color),
                        "2a" => Some(&mut style.secondary_color),
                        "3a" => Some(&mut style.outline_color),
                        _ => Some(&mut style.back_color),
                    };
                    if let Some(target) = target {
                        target.a = alpha;
                    } else {
                        style.primary_color.a = alpha;
                        style.secondary_color.a = alpha;
                        style.outline_color.a = alpha;
                        style.back_color.a = alpha;
                    }
                }
            }
            "an" => {
                if let Some(alignment) = arguments
                    .parse::<u8>()
                    .ok()
                    .filter(|alignment| (1..=9).contains(alignment))
                {
                    style.alignment = alignment;
                }
            }
            "pos" => {
                if let Some(point) = parse_position(arguments) {
                    *position = Some(point);
                }
            }
            "fscx" => {
                if let Some(value) = finite_number(arguments) {
                    style.scale_x = value;
                }
            }
            "fscy" => {
                if let Some(value) = finite_number(arguments) {
                    style.scale_y = value;
                }
            }
            "fsp" => {
                if let Some(value) = finite_number(arguments) {
                    style.spacing = value;
                }
            }
            "frz" => {
                if let Some(value) = finite_number(arguments) {
                    style.angle = value;
                }
            }
            "bord" => {
                if let Some(value) = finite_number(arguments).filter(|value| *value >= 0.0) {
                    style.outline = value;
                }
            }
            "shad" => {
                if let Some(value) = finite_number(arguments).filter(|value| *value >= 0.0) {
                    style.shadow = value;
                }
            }
            "r" => {
                let name = if arguments.is_empty() {
                    "Default"
                } else {
                    arguments
                };
                *style = document.style(name).cloned().unwrap_or_default();
            }
            _ => {}
        }
    }
}

const OVERRIDE_NAMES: &[&str] = &[
    "alpha", "fscx", "fscy", "fsp", "frz", "bord", "shad", "fn", "fs", "pos", "an", "r", "b", "i",
    "u", "s", "c", "1c", "2c", "3c", "4c", "1a", "2a", "3a", "4a",
];

fn split_override_tag(tag: &str) -> (&str, &str) {
    if let Some(name) = OVERRIDE_NAMES.iter().find(|name| {
        tag.get(..name.len())
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(name))
    }) {
        return (&tag[..name.len()], &tag[name.len()..]);
    }
    let name_length = tag.bytes().take_while(u8::is_ascii_alphabetic).count();
    tag.split_at(name_length)
}

/// Split at the next override outside parentheses. This keeps nested tags in
/// unsupported timed transforms from leaking into the static style.
fn next_override(block: &str) -> Option<(&str, &str)> {
    let start = block.find('\\')? + 1;
    let (_, arguments) = split_override_tag(&block[start..]);
    let arguments_start = start + block[start..].len() - arguments.len();
    let parenthesized = block[arguments_start..].trim_start().starts_with('(');
    let mut depth = 0u32;
    for (offset, character) in block[arguments_start..].char_indices() {
        match character {
            '(' if parenthesized => depth = depth.saturating_add(1),
            ')' if parenthesized => depth = depth.saturating_sub(1),
            '\\' if depth == 0 => {
                let end = arguments_start + offset;
                return Some((&block[start..end], &block[end..]));
            }
            _ => {}
        }
    }
    Some((&block[start..], ""))
}

fn override_bool(value: &str) -> Option<bool> {
    if value.is_empty() {
        return Some(true);
    }
    finite_number(value).map(|value| value != 0.0)
}

fn parse_position(value: &str) -> Option<(f64, f64)> {
    let value = value.strip_prefix('(')?.strip_suffix(')')?;
    let (x, y) = value.split_once(',')?;
    let x = finite_number(x)?;
    let y = finite_number(y)?;
    Some((x, y))
}

fn parse_color(value: &str) -> Option<AssColor> {
    let hex = hex_value(value)?;
    let value = match hex.len() {
        6 => u32::from_str_radix(hex, 16).ok()?,
        8 => {
            let color = u32::from_str_radix(hex, 16).ok()?;
            let [transparency, b, g, r] = color.to_be_bytes();
            return Some(AssColor {
                r,
                g,
                b,
                a: 255 - transparency,
            });
        }
        _ => return None,
    };
    Some(AssColor {
        r: (value >> 16) as u8,
        g: (value >> 8) as u8,
        b: value as u8,
        a: 255,
    })
}

fn parse_alpha(value: &str) -> Option<u8> {
    u8::from_str_radix(hex_value(value)?, 16).ok()
}

fn hex_value(value: &str) -> Option<&str> {
    let value = value.trim().strip_prefix('&')?;
    let value = value
        .strip_prefix('H')
        .or_else(|| value.strip_prefix('h'))?;
    value.strip_suffix('&')
}

fn finite_number(value: &str) -> Option<f64> {
    value
        .trim()
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
}

fn nonnegative_number(value: &str) -> Option<f64> {
    finite_number(value).filter(|value| *value >= 0.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    const HEADER: &str = concat!(
        "[Script Info]\n",
        "Title: Example\n",
        "ScriptType: v4.00+\n",
        "PlayResX: 1920\n",
        "PlayResY: 1080\n",
        "WrapStyle: 2\n",
        "ScaledBorderAndShadow: yes\n",
        "YCbCr Matrix: TV.709\n",
        "[V4+ Styles]\n",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
        "Style: Default,Arial,48,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n",
        "[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
    );

    #[test]
    fn parses_metadata_styles_timings_and_text_commas() {
        let text = format!(
            "{HEADER}Dialogue: 0,0:00:01.20,0:00:03.00,Default,Alice,0,0,0,,Hello, world\\Nagain\n"
        );
        let document = parse(&text);
        assert_eq!(document.script_info.title.as_deref(), Some("Example"));
        assert_eq!(document.script_info.script_type.as_deref(), Some("v4.00+"));
        assert_eq!(document.script_info.play_res_x, 1920.0);
        assert_eq!(document.script_info.play_res_y, 1080.0);
        assert_eq!(document.script_info.wrap_style, 2);
        assert!(document.script_info.scaled_border_and_shadow);
        assert_eq!(document.script_info.ycbcr_matrix.as_deref(), Some("TV.709"));
        assert_eq!(document.styles.len(), 1);
        assert_eq!(
            document.styles[0].primary_color,
            AssColor::opaque(255, 255, 255)
        );
        assert_eq!(document.events.len(), 1);
        assert_eq!(document.events[0].text, "Hello, world\\Nagain");
        assert_eq!(document.events[0].actor, "Alice");
        assert_eq!(document.events[0].runs[0].text, "Hello, world\nagain");
        assert_eq!(document.active(1.2).count(), 1);
        assert_eq!(document.active(2.999).count(), 1);
        assert_eq!(document.active(3.0).count(), 0);
        assert_eq!(document.active(f64::NAN).count(), 0);
        assert_eq!(document.active(f64::INFINITY).count(), 0);
    }

    #[test]
    fn overlapping_events_are_all_active_in_deterministic_order() {
        let text = format!(
            "{HEADER}\
             Dialogue: 3,0:00:00.00,0:00:10.00,Default,,0,0,0,,long\n\
             Dialogue: 1,0:00:01.00,0:00:02.00,Default,,0,0,0,,short\n\
             Dialogue: 2,0:00:01.00,0:00:04.00,Default,,0,0,0,,tie\n"
        );
        let document = parse(&text);
        let active: Vec<_> = document
            .active(1.5)
            .map(|event| event.text.as_str())
            .collect();
        assert_eq!(active, ["long", "short", "tie"]);
        let active: Vec<_> = document
            .active(3.0)
            .map(|event| event.text.as_str())
            .collect();
        assert_eq!(active, ["long", "tie"]);
        assert_eq!(document.active(10.0).count(), 0);
    }

    #[test]
    fn static_overrides_resolve_and_style_reset_restores_defaults() {
        let header = HEADER.replace(
            "[Events]",
            "Style: Loud,Arial,60,&H000000FF&,&H000000FF&,&H00000000&,&H00000000&,-1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1\n[Events]",
        );
        let text = format!(
            "{header}Dialogue: 0,0:00:00.00,0:00:01.00,Loud,,0,0,0,,A{{\\i1\\b\\fnTimes New Roman\\fs24\\1c&H0000FF00&\\an8\\pos(10,20)}}B{{\\rDefault}}C\n"
        );
        let document = parse(&text);
        let runs = &document.events[0].runs;
        assert_eq!(runs.len(), 3);
        assert_eq!(runs[0].text, "A");
        assert_eq!(runs[0].style.font_name, "Arial");
        assert_eq!(runs[1].text, "B");
        assert!(runs[1].style.bold);
        assert!(runs[1].style.italic);
        assert_eq!(runs[1].style.font_name, "Times New Roman");
        assert_eq!(runs[1].style.font_size, 24.0);
        assert_eq!(runs[1].style.primary_color, AssColor::opaque(0, 255, 0));
        assert_eq!(runs[1].style.alignment, 8);
        assert_eq!(runs[1].position, Some((10.0, 20.0)));
        assert_eq!(runs[2].text, "C");
        assert_eq!(runs[2].style.name, "Default");
        assert!(!runs[2].style.bold);
        assert_eq!(runs[2].position, Some((10.0, 20.0)));
    }

    #[test]
    fn colour_alpha_and_text_escapes_use_renderer_friendly_values() {
        let text = format!(
            "{HEADER}Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{{\\c&H80FF0000&\\4a&H40&}}A\\hB {{ignored}} C\\nD\n"
        );
        let document = parse(&text);
        let runs = &document.events[0].runs;
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].text, "A\u{a0}B  C\nD");
        assert_eq!(
            runs[0].style.primary_color,
            AssColor {
                r: 0,
                g: 0,
                b: 255,
                a: 127
            }
        );
        assert_eq!(runs[0].style.back_color.a, 191);
    }

    #[test]
    fn geometry_and_decoration_overrides_resolve_without_rendering() {
        let text = format!(
            "{HEADER}Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{{\\u1\\s1\\fscx90\\fscy110\\fsp2\\frz15\\bord3\\shad4\\alpha&H20&}}styled\n"
        );
        let document = parse(&text);
        let style = &document.events[0].runs[0].style;
        assert!(style.underline);
        assert!(style.strike_out);
        assert_eq!(style.scale_x, 90.0);
        assert_eq!(style.scale_y, 110.0);
        assert_eq!(style.spacing, 2.0);
        assert_eq!(style.angle, 15.0);
        assert_eq!(style.outline, 3.0);
        assert_eq!(style.shadow, 4.0);
        assert_eq!(style.primary_color.a, 223);
        assert_eq!(style.secondary_color.a, 223);
        assert_eq!(style.outline_color.a, 223);
        assert_eq!(style.back_color.a, 223);
    }

    #[test]
    fn font_names_with_parentheses_do_not_swallow_the_next_override() {
        let text = format!(
            "{HEADER}Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{{\\fnArial (Bold)\\i1}}styled\n"
        );
        let document = parse(&text);
        let run = &document.events[0].runs[0];
        assert_eq!(run.style.font_name, "Arial (Bold)");
        assert!(run.style.italic);
    }

    #[test]
    fn malformed_records_and_unknown_tags_do_not_hide_later_valid_events() {
        let text = format!(
            "{HEADER}\
             Style: Broken,Arial,NaN,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n\
             Dialogue: 0,0:00:02.00,0:00:01.00,Default,,0,0,0,,backwards\n\
             Dialogue: nope,0:00:00.00,0:00:01.00,Default,,0,0,0,,bad layer\n\
             Dialogue: 0,0:00:60.00,0:00:61.00,Default,,0,0,0,,bad time\n\
             Dialogue: 0,0:00:01.00,0:00:02.00,Missing,,0,0,0,,{{\\t(0,500,\\fs90)\\k20}}valid\n"
        );
        let document = parse(&text);
        assert_eq!(document.styles.len(), 1);
        assert_eq!(document.events.len(), 1);
        assert_eq!(document.events[0].style, "Missing");
        assert_eq!(document.events[0].runs[0].style.name, "Default");
        assert_eq!(document.events[0].runs[0].style.font_size, 48.0);
        assert_eq!(document.events[0].runs[0].text, "valid");
    }

    #[test]
    fn format_fields_are_named_and_bom_crlf_are_accepted() {
        let text = "\u{feff}[V4+ Styles]\r\nFormat: Fontsize, Name, Fontname\r\nStyle: 20, Small, Verdana\r\n[Events]\r\nFormat: Layer, Start, End, Style, Text\r\nDialogue: 0,0:00:00.000,0:00:01.000,Small,Hi\r\n";
        let document = parse(text);
        assert_eq!(document.styles[0].font_name, "Verdana");
        assert_eq!(document.styles[0].font_size, 20.0);
        assert_eq!(document.events[0].runs[0].style.name, "Small");
    }

    #[test]
    fn active_lookup_matches_brute_force_for_overlaps_and_boundaries() {
        let mut text = HEADER.to_owned();
        for index in 0..100 {
            let start = index % 20;
            let end = start + 1 + index % 7;
            text.push_str(&format!(
                "Dialogue: {index},0:00:{start:02}.00,0:00:{end:02}.00,Default,,0,0,0,,event-{index}\n"
            ));
        }
        let document = parse(&text);
        for step in 0..=80 {
            let at = step as f64 / 2.0;
            let actual: Vec<_> = document
                .active(at)
                .map(|event| event.text.as_str())
                .collect();
            let expected: Vec<_> = document
                .events
                .iter()
                .filter(|event| event.start <= at && event.end > at)
                .map(|event| event.text.as_str())
                .collect();
            assert_eq!(actual, expected, "at {at}");
        }
    }
}
