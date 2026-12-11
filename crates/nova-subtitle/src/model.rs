//! Shared subtitle model: colours, styles, events, tracks and render options.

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

    /// Return a copy of this colour with its alpha replaced by `a`.
    pub const fn with_alpha_override(self, a: u8) -> Self {
        Self { a, ..self }
    }

    /// Scale alpha by a factor in `[0.0, 1.0]`.
    pub fn scale_alpha(self, factor: f32) -> Self {
        let clamped = factor.clamp(0.0, 1.0);
        let a = (self.a as f32 * clamped).round().clamp(0.0, 255.0) as u8;
        Self { a, ..self }
    }

    /// Linearly interpolate between `self` and `other` by `t` in `[0.0, 1.0]`.
    pub fn lerp(self, other: Self, t: f32) -> Self {
        let t = t.clamp(0.0, 1.0);
        let lerp_u8 = |a: u8, b: u8| -> u8 {
            (a as f32 + (b as f32 - a as f32) * t)
                .round()
                .clamp(0.0, 255.0) as u8
        };
        Self {
            r: lerp_u8(self.r, other.r),
            g: lerp_u8(self.g, other.g),
            b: lerp_u8(self.b, other.b),
            a: lerp_u8(self.a, other.a),
        }
    }

    /// Parse an ASS/SSA colour (`&HAABBGGRR`, `&HBBGGRR` or bare hex).
    ///
    /// ASS alpha is inverted: `00` is opaque, `FF` is transparent.
    pub fn from_ass(value: &str) -> Option<Self> {
        let (colour, _has_alpha) = Self::from_ass_with_alpha_flag(value)?;
        Some(colour)
    }

    /// Parse an ASS/SSA colour, also reporting whether an explicit alpha byte
    /// was present in the hex literal (7 or 8 hex digits).
    pub(crate) fn from_ass_with_alpha_flag(value: &str) -> Option<(Self, bool)> {
        let mut hex = value.trim();
        if let Some(rest) = hex.strip_prefix("&H").or_else(|| hex.strip_prefix("&h")) {
            hex = rest;
        }
        hex = hex.trim_end_matches('&');
        if hex.is_empty() || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let number = u32::from_str_radix(hex, 16).ok()?;
        let (alpha, blue, green, red, has_alpha) = match hex.len() {
            1..=6 => (
                0,
                (number >> 16) & 0xff,
                (number >> 8) & 0xff,
                number & 0xff,
                false,
            ),
            7 | 8 => (
                (number >> 24) & 0xff,
                (number >> 16) & 0xff,
                (number >> 8) & 0xff,
                number & 0xff,
                true,
            ),
            _ => return None,
        };
        Some((
            Self {
                r: red as u8,
                g: green as u8,
                b: blue as u8,
                a: (255 - alpha) as u8,
            },
            has_alpha,
        ))
    }

    /// Parse an ASS/SSA alpha override (`&HXX&` or hex byte).
    ///
    /// ASS alpha is inverted: `00` is opaque (`255`), `FF` is transparent (`0`).
    pub fn from_ass_alpha(value: &str) -> Option<u8> {
        let mut hex = value.trim();
        if let Some(rest) = hex.strip_prefix("&H").or_else(|| hex.strip_prefix("&h")) {
            hex = rest;
        }
        hex = hex.trim_end_matches('&');
        if hex.is_empty() || hex.len() > 2 || !hex.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
        let ass_alpha = u8::from_str_radix(hex, 16).ok()?;
        Some(255 - ass_alpha)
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
    pub const TOP_CENTER: Self = Self(8);

    pub fn new(value: u8) -> Option<Self> {
        (1..=9).contains(&value).then_some(Self(value))
    }

    /// Convert legacy SSA `\a` alignment codes (1-3 bottom, 5-7 top, 9-11 middle)
    /// into modern ASS numpad alignment (`1..=9`).
    pub fn from_ssa_legacy(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self(1)),
            2 => Some(Self(2)),
            3 => Some(Self(3)),
            5 => Some(Self(7)),
            6 => Some(Self(8)),
            7 => Some(Self(9)),
            9 => Some(Self(4)),
            10 => Some(Self(5)),
            11 => Some(Self(6)),
            _ => None,
        }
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

    /// Return a copy of this alignment placed at the top row while keeping
    /// horizontal alignment intact.
    pub fn with_top_vertical(self) -> Self {
        match self.horizontal() {
            HorizontalAlignment::Left => Self(7),
            HorizontalAlignment::Center => Self(8),
            HorizontalAlignment::Right => Self(9),
        }
    }
}

impl Default for Alignment {
    fn default() -> Self {
        Self::BOTTOM_CENTER
    }
}

/// A resolved ASS style table entry (or the built-in SRT/WebVTT style).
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
            back_colour: Rgba::with_alpha(0, 0, 0, 180),
            bold: false,
            italic: false,
            underline: false,
            strikeout: false,
            outline: 2.0,
            shadow: 1.5,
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
    WebVtt,
}

/// Unified subtitle document format across text and bitmap tracks.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DocumentFormat {
    Srt,
    WebVtt,
    Ass,
    Pgs,
}

impl From<SubtitleFormat> for DocumentFormat {
    fn from(value: SubtitleFormat) -> Self {
        match value {
            SubtitleFormat::Srt => Self::Srt,
            SubtitleFormat::Ass => Self::Ass,
            SubtitleFormat::WebVtt => Self::WebVtt,
        }
    }
}

/// HDR-aware rendering and timing options for subtitles.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct SubtitleRenderOptions {
    /// Optional background fill before drawing. `None` keeps a transparent canvas.
    pub background: Option<Rgba>,
    /// Target diffuse white level for SDR graphics on HDR displays (ITU-R BT.2408: 203 nits).
    pub sdr_white_nits: f32,
    /// Display or target HDR peak luminance in nits. When `<= sdr_white_nits`,
    /// SDR identity scaling (`1.0`) is applied.
    pub hdr_peak_nits: f32,
    /// User subtitle scale factor (`1.0` = 100%). Clamped to `[0.25, 4.0]`.
    pub scale: f32,
    /// Subtitle timing delay in milliseconds. Positive values delay subtitles
    /// (they appear later in playback); negative values advance them.
    pub delay_ms: i64,
}

impl Default for SubtitleRenderOptions {
    fn default() -> Self {
        Self {
            background: None,
            sdr_white_nits: 203.0,
            hdr_peak_nits: 203.0,
            scale: 1.0,
            delay_ms: 0,
        }
    }
}

impl SubtitleRenderOptions {
    /// Linear-light luminance scale factor for SDR-over-HDR subtitle compositing.
    ///
    /// Returns `1.0` for SDR output (`hdr_peak_nits <= sdr_white_nits` or invalid values).
    /// On an HDR10 display (e.g. `sdr_white_nits = 203`, `hdr_peak_nits = 1000`),
    /// returns `~0.203` so reference white subtitles target `sdr_white_nits` instead of
    /// blinding at peak HDR brightness.
    pub fn hdr_luminance_scale(&self) -> f32 {
        if !self.sdr_white_nits.is_finite()
            || !self.hdr_peak_nits.is_finite()
            || self.sdr_white_nits <= 0.0
            || self.hdr_peak_nits <= self.sdr_white_nits
        {
            return 1.0;
        }
        (self.sdr_white_nits / self.hdr_peak_nits).clamp(0.05, 1.0)
    }

    /// Effective subtitle scale clamped to a safe range.
    pub fn effective_scale(&self) -> f32 {
        if !self.scale.is_finite() || self.scale <= 0.0 {
            1.0
        } else {
            self.scale.clamp(0.25, 4.0)
        }
    }

    /// Shift playback time `seconds` by `delay_ms` into subtitle-track time.
    pub fn track_time(&self, playback_seconds: f64) -> f64 {
        playback_seconds - (self.delay_ms as f64 / 1000.0)
    }
}

/// Convert an sRGB-encoded `[0, 1]` component into linear light.
pub fn srgb_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// Convert a linear-light `[0, 1]` component into sRGB encoding.
pub fn linear_to_srgb(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.0031308 {
        v * 12.92
    } else {
        1.055 * v.powf(1.0 / 2.4) - 0.055
    }
}

/// Scale an RGBA colour's RGB channels in linear light according to the HDR white
/// level settings in [`SubtitleRenderOptions`]. Preserves alpha and is an exact
/// identity in SDR mode (`hdr_peak_nits <= sdr_white_nits`).
pub fn scale_rgba_for_hdr(colour: Rgba, options: &SubtitleRenderOptions) -> Rgba {
    let gain = options.hdr_luminance_scale();
    if (gain - 1.0).abs() < 1e-6 {
        return colour;
    }
    let scale_ch = |c: u8| -> u8 {
        let lin = srgb_to_linear(c as f32 / 255.0) * gain;
        (linear_to_srgb(lin) * 255.0).round().clamp(0.0, 255.0) as u8
    };
    Rgba {
        r: scale_ch(colour.r),
        g: scale_ch(colour.g),
        b: scale_ch(colour.b),
        a: colour.a,
    }
}

/// Scale an in-place RGBA8 pixel buffer's RGB channels for HDR white level.
pub fn scale_rgba_buffer_for_hdr(pixels: &mut [u8], options: &SubtitleRenderOptions) {
    let gain = options.hdr_luminance_scale();
    if (gain - 1.0).abs() < 1e-6 {
        return;
    }
    let mut lut = [0u8; 256];
    for (i, slot) in lut.iter_mut().enumerate() {
        let lin = srgb_to_linear(i as f32 / 255.0) * gain;
        *slot = (linear_to_srgb(lin) * 255.0).round().clamp(0.0, 255.0) as u8;
    }
    for chunk in pixels.as_chunks_mut::<4>().0 {
        if chunk[3] > 0 {
            chunk[0] = lut[chunk[0] as usize];
            chunk[1] = lut[chunk[1] as usize];
            chunk[2] = lut[chunk[2] as usize];
        }
    }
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
            SubtitleFormat::Srt | SubtitleFormat::WebVtt => Style::srt_default(),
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

    /// Construct a track from pre-parsed events (e.g. embedded container subtitles).
    pub fn from_events(format: SubtitleFormat, events: Vec<Event>) -> Self {
        let mut track = Self::new(format);
        track.events = events;
        track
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

    /// Indices of events active at `seconds`, sorted bottom layer first.
    pub(crate) fn active_indices_at(&self, seconds: f64) -> Vec<usize> {
        let mut active: Vec<usize> = self
            .events
            .iter()
            .enumerate()
            .filter_map(|(idx, event)| event.is_active(seconds).then_some(idx))
            .collect();
        active.sort_by_key(|&idx| self.events[idx].layer);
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
                SubtitleFormat::Srt | SubtitleFormat::WebVtt => Style::srt_default(),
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

        assert_eq!(Rgba::from_ass_alpha("&H00&"), Some(255));
        assert_eq!(Rgba::from_ass_alpha("&H80&"), Some(127));
        assert_eq!(Rgba::from_ass_alpha("&HFF&"), Some(0));
        assert!(Rgba::from_ass_alpha("&HZZ&").is_none());
    }

    #[test]
    fn alignment_splits_into_axes() {
        assert_eq!(Alignment(7).horizontal(), HorizontalAlignment::Left);
        assert_eq!(Alignment(7).vertical(), VerticalAlignment::Top);
        assert_eq!(Alignment(5).horizontal(), HorizontalAlignment::Center);
        assert_eq!(Alignment(5).vertical(), VerticalAlignment::Middle);
        assert_eq!(Alignment(0).numpad(), 1);
        assert!(Alignment::new(10).is_none());
        assert_eq!(Alignment::from_ssa_legacy(6), Some(Alignment(8)));
        assert_eq!(Alignment::from_ssa_legacy(10), Some(Alignment(5)));
    }

    #[test]
    fn hdr_luminance_scaling_is_identity_for_sdr_and_attenuates_for_hdr10() {
        let sdr = SubtitleRenderOptions::default();
        assert_eq!(sdr.hdr_luminance_scale(), 1.0);
        assert_eq!(scale_rgba_for_hdr(Rgba::WHITE, &sdr), Rgba::WHITE);

        let hdr10 = SubtitleRenderOptions {
            sdr_white_nits: 203.0,
            hdr_peak_nits: 1000.0,
            ..SubtitleRenderOptions::default()
        };
        assert!((hdr10.hdr_luminance_scale() - 0.203).abs() < 1e-4);
        let scaled_white = scale_rgba_for_hdr(Rgba::WHITE, &hdr10);
        assert_eq!(scaled_white.a, 255);
        assert!(scaled_white.r < 140 && scaled_white.r > 110);
        assert_eq!(scaled_white.r, scaled_white.g);
        assert_eq!(scaled_white.g, scaled_white.b);
        assert_eq!(scale_rgba_for_hdr(Rgba::BLACK, &hdr10), Rgba::BLACK);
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
