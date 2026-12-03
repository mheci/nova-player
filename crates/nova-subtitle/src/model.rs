//! Shared subtitle model: colours, styles, events and tracks.

use std::fmt;
use std::sync::OnceLock;

/// Straight-alpha RGBA colour.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const TRANSPARENT: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 0,
    };
    pub const BLACK: Self = Self {
        r: 0,
        g: 0,
        b: 0,
        a: 255,
    };
    pub const WHITE: Self = Self {
        r: 255,
        g: 255,
        b: 255,
        a: 255,
    };

    pub const fn rgb(r: u8, g: u8, b: u8) -> Self {
        Self { r, g, b, a: 255 }
    }

    pub const fn with_alpha(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    /// Parse an ASS/SSA colour (`&HAABBGGRR`, `&HBBGGRR` or bare hex).
    ///
    /// ASS alpha is inverted: `00` is opaque, `FF` is transparent.
    pub fn from_ass(value: &str) -> Option<Self> {
        let mut hex = value.trim();
        if let Some(rest) = hex.strip_prefix("&H").or_else(|| hex.strip_prefix("&h")) {
            hex = rest;
        }
        hex = hex.trim_end_matches('&');
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let number = u32::from_str_radix(hex, 16).ok()?;
        let (alpha, blue, green, red) = match hex.len() {
            1..=6 => (
                0,
                (number >> 16) & 0xff,
                (number >> 8) & 0xff,
                number & 0xff,
            ),
            7 | 8 => (
                (number >> 24) & 0xff,
                (number >> 16) & 0xff,
                (number >> 8) & 0xff,
                number & 0xff,
            ),
            _ => return None,
        };
        Some(Self {
            r: red as u8,
            g: green as u8,
            b: blue as u8,
            a: (255 - alpha) as u8,
        })
    }
}

/// ASS numpad alignment (`\an1`..`\an9`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Alignment(pub u8);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HorizontalAlignment {
    Left,
    Center,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VerticalAlignment {
    Top,
    Middle,
    Bottom,
}

impl Alignment {
    pub const BOTTOM_CENTER: Self = Self(2);

    pub fn new(value: u8) -> Option<Self> {
        (1..=9).contains(&value).then_some(Self(value))
    }

    pub fn numpad(self) -> u8 {
        self.0.clamp(1, 9)
    }

    pub fn horizontal(self) -> HorizontalAlignment {
        match self.numpad() {
            1 | 4 | 7 => HorizontalAlignment::Left,
            3 | 6 | 9 => HorizontalAlignment::Right,
            _ => HorizontalAlignment::Center,
        }
    }

    pub fn vertical(self) -> VerticalAlignment {
        match self.numpad() {
            7..=9 => VerticalAlignment::Top,
            4..=6 => VerticalAlignment::Middle,
            _ => VerticalAlignment::Bottom,
        }
    }
}

impl Default for Alignment {
    fn default() -> Self {
        Self::BOTTOM_CENTER
    }
}

/// A resolved ASS style table entry (or the built-in SRT style).
#[derive(Clone, Debug, PartialEq)]
pub struct Style {
    pub name: String,
    pub font_name: String,
    pub font_size: f32,
    pub primary_colour: Rgba,
    pub secondary_colour: Rgba,
    pub outline_colour: Rgba,
    pub back_colour: Rgba,
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub strikeout: bool,
    pub outline: f32,
    pub shadow: f32,
    pub alignment: Alignment,
    pub margin_l: f32,
    pub margin_r: f32,
    pub margin_v: f32,
}

impl Style {
    /// Built-in SRT look: white text, black outline, bottom centre.
    pub fn srt_default() -> Self {
        Self {
            name: "Default".into(),
            font_name: String::new(),
            font_size: 48.0,
            primary_colour: Rgba::WHITE,
            secondary_colour: Rgba::WHITE,
            outline_colour: Rgba::BLACK,
            back_colour: Rgba::BLACK,
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            outline: 2.0,
            shadow: 1.0,
            alignment: Alignment::BOTTOM_CENTER,
            margin_l: 48.0,
            margin_r: 48.0,
            margin_v: 54.0,
        }
    }

    /// Fallback used when an ASS event references a style the file never defines.
    pub fn fallback() -> Self {
        Self {
            name: "Default".into(),
            font_size: 60.0,
            ..Self::srt_default()
        }
    }
}

impl Default for Style {
    fn default() -> Self {
        Self::fallback()
    }
}

/// One subtitle event.
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub layer: i32,
    pub start: f64,
    pub end: f64,
    pub text: String,
    pub style: String,
    pub margin_l: Option<f32>,
    pub margin_r: Option<f32>,
    pub margin_v: Option<f32>,
}

impl Event {
    pub fn is_active(&self, seconds: f64) -> bool {
        self.start <= seconds && seconds < self.end
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SubtitleFormat {
    Srt,
    Ass,
}

/// A parsed subtitle file. Styles are non-empty and always include `Default`.
#[derive(Clone, Debug)]
pub struct Track {
    pub(crate) format: SubtitleFormat,
    pub(crate) styles: Vec<Style>,
    pub(crate) events: Vec<Event>,
    pub(crate) play_res_x: f32,
    pub(crate) play_res_y: f32,
}

impl Track {
    pub(crate) fn new(format: SubtitleFormat) -> Self {
        let style = match format {
            SubtitleFormat::Srt => Style::srt_default(),
            SubtitleFormat::Ass => Style::fallback(),
        };
        Self {
            format,
            styles: vec![style],
            events: Vec::new(),
            play_res_x: 1920.0,
            play_res_y: 1080.0,
        }
    }

    pub fn format(&self) -> SubtitleFormat {
        self.format
    }

    pub fn styles(&self) -> &[Style] {
        &self.styles
    }

    pub fn events(&self) -> &[Event] {
        &self.events
    }

    pub fn play_res(&self) -> (f32, f32) {
        (self.play_res_x, self.play_res_y)
    }

    /// Events active at `seconds` (`start <= t < end`), drawn bottom layer first.
    pub fn active_at(&self, seconds: f64) -> Vec<&Event> {
        let mut active: Vec<&Event> = self
            .events
            .iter()
            .filter(|event| event.is_active(seconds))
            .collect();
        active.sort_by_key(|event| event.layer);
        active
    }

    pub fn style(&self, name: &str) -> Option<&Style> {
        self.styles
            .iter()
            .find(|style| style.name.eq_ignore_ascii_case(name))
    }

    pub fn default_style(&self) -> &Style {
        static FALLBACK: OnceLock<Style> = OnceLock::new();
        match self.styles.first() {
            Some(style) => style,
            None => FALLBACK.get_or_init(Style::fallback),
        }
    }

    /// Resolve the event's style, falling back to `Default` for unknown names.
    pub fn style_for(&self, event: &Event) -> &Style {
        match self.style(&event.style) {
            Some(style) => style,
            None => self.default_style(),
        }
    }

    /// Put `Default` first so unknown style references have a stable fallback.
    pub(crate) fn ensure_default_style(&mut self) {
        if let Some(index) = self
            .styles
            .iter()
            .position(|style| style.name.eq_ignore_ascii_case("Default"))
        {
            self.styles.swap(0, index);
        } else {
            let mut style = match self.format {
                SubtitleFormat::Srt => Style::srt_default(),
                SubtitleFormat::Ass => Style::fallback(),
            };
            style.name = "Default".into();
            self.styles.insert(0, style);
        }
    }
}

/// Parse failure with the 1-based source line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseError {
    line: usize,
    message: String,
}

impl ParseError {
    pub(crate) fn new(line: usize, message: impl Into<String>) -> Self {
        Self {
            line,
            message: message.into(),
        }
    }

    pub fn line(&self) -> usize {
        self.line
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "line {}: {}", self.line, self.message)
    }
}

impl std::error::Error for ParseError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ass_colour_is_bgr_and_inverts_alpha() {
        let red = Rgba::from_ass("&H0000FF&").unwrap();
        assert_eq!(red, Rgba::rgb(255, 0, 0));

        let translucent_blue = Rgba::from_ass("&H8000FF00").unwrap();
        assert_eq!(translucent_blue, Rgba::with_alpha(0, 255, 0, 127));
        assert!(Rgba::from_ass("&HGGGGGG").is_none());
    }

    #[test]
    fn alignment_splits_into_axes() {
        assert_eq!(Alignment(7).horizontal(), HorizontalAlignment::Left);
        assert_eq!(Alignment(7).vertical(), VerticalAlignment::Top);
        assert_eq!(Alignment(5).horizontal(), HorizontalAlignment::Center);
        assert_eq!(Alignment(5).vertical(), VerticalAlignment::Middle);
        assert_eq!(Alignment(0).numpad(), 1);
        assert!(Alignment::new(10).is_none());
    }

    #[test]
    fn event_activity_is_start_inclusive_end_exclusive() {
        let event = Event {
            layer: 0,
            start: 1.0,
            end: 2.0,
            text: "x".into(),
            style: "Default".into(),
            margin_l: None,
            margin_r: None,
            margin_v: None,
        };
        assert!(!event.is_active(0.999));
        assert!(event.is_active(1.0));
        assert!(event.is_active(1.999));
        assert!(!event.is_active(2.0));
    }

    #[test]
    fn default_style_is_safe_with_an_empty_style_table() {
        let mut track = Track::new(SubtitleFormat::Ass);
        assert_eq!(track.default_style().name, "Default");

        track.styles.clear();
        let fallback = track.default_style();
        assert_eq!(fallback.name, "Default");
        assert_eq!(fallback.font_size, Style::fallback().font_size);

        let event = Event {
            layer: 0,
            start: 0.0,
            end: 1.0,
            text: "x".into(),
            style: "missing".into(),
            margin_l: None,
            margin_r: None,
            margin_v: None,
        };
        assert_eq!(track.style_for(&event).name, "Default");
    }
}
