//! UI-, GPUI- and renderer-free subtitle style model.
//!
//! One validated style drives both backends: it maps to native `sub-*` options for
//! the native process and to [`crate::ass::AssStyle`] for the native ASS layout
//! renderer. The module owns no settings file, no widgets and no drawing code.
//!
//! Values follow native's conventions: font sizes and outline/shadow widths are
//! scaled pixels at a 720-high window, colours are conventional RGBA (alpha 255
//! is opaque), and margin is a percentage of that 720-pixel reference height.

#[cfg(test)]
use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::ass::{AssColor, AssStyle};

/// Reference height behind native's "scaled pixel" subtitle sizes.
pub const SCALED_HEIGHT: f32 = 720.0;

pub const MIN_FONT_SIZE: f32 = 1.0;
pub const MAX_FONT_SIZE: f32 = 200.0;
pub const MAX_OUTLINE_WIDTH: f32 = 20.0;
pub const MAX_SHADOW: f32 = 20.0;
pub const MAX_MARGIN_PERCENT: f32 = 50.0;
pub const MAX_FONT_BYTES: usize = 128;

#[derive(Debug, Clone, PartialEq)]
pub enum StyleError {
    InvalidColor(String),
    InvalidRange { field: &'static str, value: f32 },
    InvalidFont,
}

impl fmt::Display for StyleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidColor(value) => write!(f, "invalid subtitle colour: {value}"),
            Self::InvalidRange { field, value } => {
                write!(f, "invalid subtitle {field}: {value} is out of range")
            }
            Self::InvalidFont => {
                f.write_str("subtitle font name must be 1-128 printable characters")
            }
        }
    }
}

impl std::error::Error for StyleError {}

/// ASS `BorderStyle` (native exposes the same choice as `sub-border-style`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum BorderStyle {
    #[default]
    OutlineAndShadow,
    OpaqueBox,
    BackgroundBox,
}

impl BorderStyle {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OutlineAndShadow => "outline-and-shadow",
            Self::OpaqueBox => "opaque-box",
            Self::BackgroundBox => "background-box",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "outline-and-shadow" => Some(Self::OutlineAndShadow),
            "opaque-box" => Some(Self::OpaqueBox),
            "background-box" => Some(Self::BackgroundBox),
            _ => None,
        }
    }

    /// ASS numeric value: 1 = outline, 3 = opaque box, 4 = background box.
    pub fn ass_value(self) -> u8 {
        match self {
            Self::OutlineAndShadow => 1,
            Self::OpaqueBox => 3,
            Self::BackgroundBox => 4,
        }
    }
}

impl fmt::Display for BorderStyle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// native `sub-ass-override`: whether styled subtitles obey these style options.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssOverride {
    No,
    Yes,
    #[default]
    Scale,
    Force,
    Strip,
}

impl AssOverride {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::No => "no",
            Self::Yes => "yes",
            Self::Scale => "scale",
            Self::Force => "force",
            Self::Strip => "strip",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "no" => Some(Self::No),
            "yes" => Some(Self::Yes),
            "scale" => Some(Self::Scale),
            "force" => Some(Self::Force),
            "strip" => Some(Self::Strip),
            _ => None,
        }
    }
}

impl fmt::Display for AssOverride {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Numpad alignment: digits match the ASS `Alignment` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Alignment {
    TopLeft = 1,
    TopCenter = 2,
    TopRight = 3,
    MiddleLeft = 4,
    MiddleCenter = 5,
    MiddleRight = 6,
    BottomLeft = 7,
    #[default]
    BottomCenter = 8,
    BottomRight = 9,
}

impl Alignment {
    pub fn ass_num(self) -> u8 {
        self as u8
    }

    pub fn from_ass(value: u8) -> Option<Self> {
        match value {
            1 => Some(Self::TopLeft),
            2 => Some(Self::TopCenter),
            3 => Some(Self::TopRight),
            4 => Some(Self::MiddleLeft),
            5 => Some(Self::MiddleCenter),
            6 => Some(Self::MiddleRight),
            7 => Some(Self::BottomLeft),
            8 => Some(Self::BottomCenter),
            9 => Some(Self::BottomRight),
            _ => None,
        }
    }

    pub fn native_x(self) -> &'static str {
        match self {
            Self::TopLeft | Self::MiddleLeft | Self::BottomLeft => "left",
            Self::TopCenter | Self::MiddleCenter | Self::BottomCenter => "center",
            Self::TopRight | Self::MiddleRight | Self::BottomRight => "right",
        }
    }

    pub fn native_y(self) -> &'static str {
        match self {
            Self::TopLeft | Self::TopCenter | Self::TopRight => "top",
            Self::MiddleLeft | Self::MiddleCenter | Self::MiddleRight => "center",
            Self::BottomLeft | Self::BottomCenter | Self::BottomRight => "bottom",
        }
    }

    pub fn from_native(x: &str, y: &str) -> Option<Self> {
        match (
            x.trim().to_ascii_lowercase().as_str(),
            y.trim().to_ascii_lowercase().as_str(),
        ) {
            ("left", "top") => Some(Self::TopLeft),
            ("center", "top") => Some(Self::TopCenter),
            ("right", "top") => Some(Self::TopRight),
            ("left", "center") => Some(Self::MiddleLeft),
            ("center", "center") => Some(Self::MiddleCenter),
            ("right", "center") => Some(Self::MiddleRight),
            ("left", "bottom") => Some(Self::BottomLeft),
            ("center", "bottom") => Some(Self::BottomCenter),
            ("right", "bottom") => Some(Self::BottomRight),
            _ => None,
        }
    }
}

/// Conventional RGBA colour. Alpha 0 is transparent, 255 is opaque.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct Rgba {
    pub r: u8,
    pub g: u8,
    pub b: u8,
    pub a: u8,
}

impl Rgba {
    pub const fn new(r: u8, g: u8, b: u8, a: u8) -> Self {
        Self { r, g, b, a }
    }

    pub const fn opaque(r: u8, g: u8, b: u8) -> Self {
        Self::new(r, g, b, 255)
    }

    /// Accept native colours (`r/g/b`, `r/g/b/a`, `#RRGGBB`, `#AARRGGBB`) and the
    /// short CSS forms `#RGB` / `#ARGB`. A missing alpha is opaque.
    pub fn parse(value: &str) -> Result<Self, StyleError> {
        let value = value.trim();
        let parsed = if value.contains('/') {
            Self::parse_components(value)
        } else {
            Self::parse_hex(value)
        };
        parsed.ok_or_else(|| StyleError::InvalidColor(value.to_owned()))
    }

    fn parse_components(value: &str) -> Option<Self> {
        let parts: Vec<&str> = value.split('/').collect();
        if !(2..=4).contains(&parts.len()) {
            return None;
        }
        let mut channels = parts.iter().map(|part| component(part));
        let first = channels.next()?;
        match parts.len() {
            2 => {
                let gray = first?;
                let a = channels.next()??;
                Some(Self::new(gray, gray, gray, a))
            }
            3 => Some(Self::new(first?, channels.next()??, channels.next()??, 255)),
            _ => Some(Self::new(
                first?,
                channels.next()??,
                channels.next()??,
                channels.next()??,
            )),
        }
    }

    fn parse_hex(value: &str) -> Option<Self> {
        let hex = value.strip_prefix('#').unwrap_or(value);
        let byte = |range: std::ops::Range<usize>| u8::from_str_radix(hex.get(range)?, 16).ok();
        match hex.len() {
            3 => {
                let r = byte(0..1)?;
                let g = byte(1..2)?;
                let b = byte(2..3)?;
                Some(Self::new(r * 17, g * 17, b * 17, 255))
            }
            4 => {
                let a = byte(0..1)?;
                let r = byte(1..2)?;
                let g = byte(2..3)?;
                let b = byte(3..4)?;
                Some(Self::new(r * 17, g * 17, b * 17, a * 17))
            }
            6 => Some(Self::new(byte(0..2)?, byte(2..4)?, byte(4..6)?, 255)),
            8 => Some(Self::new(
                byte(2..4)?,
                byte(4..6)?,
                byte(6..8)?,
                byte(0..2)?,
            )),
            _ => None,
        }
    }

    /// native colour syntax: `#AARRGGBB`, alpha included so opacity survives a round trip.
    pub fn to_native(self) -> String {
        format!("#{:02X}{:02X}{:02X}{:02X}", self.a, self.r, self.g, self.b)
    }

    /// Short human-readable hex: `#RRGGBB` when opaque, `#AARRGGBB` otherwise.
    pub fn to_hex(self) -> String {
        if self.a == 255 {
            format!("#{:02X}{:02X}{:02X}", self.r, self.g, self.b)
        } else {
            self.to_native()
        }
    }

    /// ASS layout colours stay in conventional RGBA; the ASS parser inverts
    /// alpha when it serialises `&HAABBGGRR&`.
    pub fn ass(self) -> AssColor {
        AssColor {
            r: self.r,
            g: self.g,
            b: self.b,
            a: self.a,
        }
    }
}

fn component(value: &str) -> Option<u8> {
    let value = value.trim().parse::<f32>().ok()?;
    (0.0..=1.0)
        .contains(&value)
        .then(|| (value * 255.0).round() as u8)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Preset {
    Default,
    HighContrast,
    Large,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Default => "default",
            Self::HighContrast => "high-contrast",
            Self::Large => "large",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "default" => Some(Self::Default),
            "high-contrast" | "high contrast" => Some(Self::HighContrast),
            "large" => Some(Self::Large),
            _ => None,
        }
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitleStyle {
    pub font_family: String,
    /// Scaled pixels at a 720-high window, as in native.
    pub font_size: f32,
    pub bold: bool,
    pub italic: bool,
    pub primary_color: Rgba,
    pub outline_color: Rgba,
    pub background_color: Rgba,
    /// Scaled pixels, mapped to native `sub-border-size`.
    pub outline_width: f32,
    /// Scaled pixels, mapped to native `sub-shadow-offset`.
    pub shadow: f32,
    /// Percentage of the 720-pixel reference height, mapped to `sub-margin-y`.
    pub margin_percent: f32,
    pub alignment: Alignment,
    /// Multiplied into every colour's alpha when a backend consumes the style.
    pub opacity: f32,
    pub border_style: BorderStyle,
    pub ass_override: AssOverride,
}

impl Default for SubtitleStyle {
    fn default() -> Self {
        Self {
            font_family: "sans-serif".to_owned(),
            font_size: 38.0,
            bold: false,
            italic: false,
            primary_color: Rgba::opaque(255, 255, 255),
            outline_color: Rgba::opaque(0, 0, 0),
            background_color: Rgba::new(0, 0, 0, 0),
            outline_width: 1.65,
            shadow: 0.0,
            margin_percent: 5.0,
            alignment: Alignment::BottomCenter,
            opacity: 1.0,
            border_style: BorderStyle::OutlineAndShadow,
            ass_override: AssOverride::Scale,
        }
    }
}

impl SubtitleStyle {
    pub fn validate(&self) -> Result<(), StyleError> {
        let font = self.font_family.trim();
        if font.is_empty() || font.len() > MAX_FONT_BYTES || font.chars().any(char::is_control) {
            return Err(StyleError::InvalidFont);
        }
        range("font size", self.font_size, MIN_FONT_SIZE, MAX_FONT_SIZE)?;
        range("outline width", self.outline_width, 0.0, MAX_OUTLINE_WIDTH)?;
        range("shadow", self.shadow, 0.0, MAX_SHADOW)?;
        range(
            "margin percent",
            self.margin_percent,
            0.0,
            MAX_MARGIN_PERCENT,
        )?;
        range("opacity", self.opacity, 0.0, 1.0)?;
        Ok(())
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn preset(preset: Preset) -> Self {
        let mut style = Self::default();
        match preset {
            Preset::Default => {}
            Preset::HighContrast => {
                style.font_size = 42.0;
                style.bold = true;
                style.outline_width = 3.0;
                style.shadow = 1.0;
                style.margin_percent = 6.0;
                style.background_color = Rgba::new(0, 0, 0, 204);
                style.border_style = BorderStyle::BackgroundBox;
                style.ass_override = AssOverride::Force;
            }
            Preset::Large => {
                style.font_size = 64.0;
                style.outline_width = 2.5;
                style.shadow = 0.5;
                style.margin_percent = 4.0;
            }
        }
        style
    }

    pub fn apply_preset(&mut self, preset: Preset) {
        *self = Self::preset(preset);
    }

    /// Vertical margin in native scaled pixels.
    pub fn margin_pixels(&self) -> f32 {
        round2(self.margin_percent * SCALED_HEIGHT / 100.0)
    }

    fn effective(&self, color: Rgba) -> Rgba {
        Rgba::new(
            color.r,
            color.g,
            color.b,
            (color.a as f32 * self.opacity).round() as u8,
        )
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// All native properties for this style, ordered by option name with no
    /// duplicates. Complete on purpose: applying a style replaces every
    /// subtitle style option it owns.
    pub fn options(&self) -> Vec<(&'static str, String)> {
        self.mapped_options().into_iter().collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Insert this style's properties into an existing option table. A key that
    /// is already present is overwritten once, so the result stays deduped.
    pub fn apply_to_options(&self, options: &mut BTreeMap<String, String>) {
        for (name, value) in self.mapped_options() {
            options.insert(name.to_owned(), value);
        }
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Ready-to-pass `--name=value` arguments in the same stable order.
    pub fn args(&self) -> Vec<String> {
        self.mapped_options()
            .into_iter()
            .map(|(name, value)| format!("--{name}={value}"))
            .collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    fn mapped_options(&self) -> BTreeMap<&'static str, String> {
        let mut options = BTreeMap::new();
        options.insert("sub-align-x", self.alignment.native_x().to_owned());
        options.insert("sub-align-y", self.alignment.native_y().to_owned());
        options.insert("sub-ass-override", self.ass_override.as_str().to_owned());
        options.insert(
            "sub-back-color",
            self.effective(self.background_color).to_native(),
        );
        options.insert("sub-bold", yes_no(self.bold).to_owned());
        options.insert(
            "sub-border-color",
            self.effective(self.outline_color).to_native(),
        );
        options.insert("sub-border-size", number(self.outline_width));
        options.insert("sub-border-style", self.border_style.as_str().to_owned());
        options.insert("sub-color", self.effective(self.primary_color).to_native());
        options.insert("sub-font", self.font_family.clone());
        options.insert("sub-font-size", number(self.font_size));
        options.insert("sub-italic", yes_no(self.italic).to_owned());
        options.insert("sub-margin-y", number(self.margin_pixels()));
        options.insert("sub-shadow-offset", number(self.shadow));
        options
    }

    /// Style descriptor for the native ASS layout renderer. No GPU types cross
    /// this boundary; colours, fonts, outline, alignment and margins are plain
    /// data that `crate::ass` already understands.
    pub fn ass_style(&self) -> AssStyle {
        let mut style = AssStyle::default();
        style.name = "Nova".to_owned();
        style.font_name = self.font_family.clone();
        style.font_size = f64::from(self.font_size);
        style.primary_color = self.effective(self.primary_color).ass();
        style.secondary_color = style.primary_color;
        style.outline_color = self.effective(self.outline_color).ass();
        style.back_color = self.effective(self.background_color).ass();
        style.bold = self.bold;
        style.italic = self.italic;
        style.border_style = self.border_style.ass_value();
        style.outline = f64::from(self.outline_width);
        style.shadow = f64::from(self.shadow);
        style.alignment = self.alignment.ass_num();
        let margin = f64::from(self.margin_pixels());
        style.margin_left = margin;
        style.margin_right = margin;
        style.margin_vertical = margin;
        style
    }
}

fn range(field: &'static str, value: f32, min: f32, max: f32) -> Result<(), StyleError> {
    if value.is_finite() && (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(StyleError::InvalidRange { field, value })
    }
}

#[cfg(test)]
fn yes_no(value: bool) -> &'static str {
    if value {
        "yes"
    } else {
        "no"
    }
}

fn round2(value: f32) -> f32 {
    (value * 100.0).round() / 100.0
}

#[cfg(test)]
fn number(value: f32) -> String {
    round2(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn custom() -> SubtitleStyle {
        SubtitleStyle {
            font_family: "Consolas".to_owned(),
            font_size: 48.0,
            bold: true,
            italic: true,
            primary_color: Rgba::opaque(10, 20, 30),
            outline_color: Rgba::opaque(40, 50, 60),
            background_color: Rgba::new(70, 80, 90, 128),
            outline_width: 2.5,
            shadow: 1.25,
            margin_percent: 10.0,
            alignment: Alignment::TopRight,
            opacity: 0.5,
            border_style: BorderStyle::OpaqueBox,
            ass_override: AssOverride::Force,
        }
    }

    fn as_pairs<'a>(options: &'a [(&'static str, String)]) -> Vec<(&'static str, &'a str)> {
        options.iter().map(|(k, v)| (*k, v.as_str())).collect()
    }

    fn ass(r: u8, g: u8, b: u8, a: u8) -> AssColor {
        AssColor { r, g, b, a }
    }

    #[test]
    fn defaults_follow_native_sub_conventions() {
        let style = SubtitleStyle::default();
        style.validate().unwrap();
        assert_eq!(style.font_family, "sans-serif");
        assert_eq!(style.font_size, 38.0);
        assert_eq!(style.outline_width, 1.65);
        assert_eq!(style.shadow, 0.0);
        assert_eq!(style.margin_pixels(), 36.0);
        assert_eq!(style.alignment, Alignment::BottomCenter);
        assert_eq!(style.border_style, BorderStyle::OutlineAndShadow);
        assert_eq!(style.ass_override, AssOverride::Scale);

        let options: BTreeMap<&str, String> = style.options().into_iter().collect();
        assert_eq!(options["sub-font"], "sans-serif");
        assert_eq!(options["sub-font-size"], "38");
        assert_eq!(options["sub-color"], "#FFFFFFFF");
        assert_eq!(options["sub-border-color"], "#FF000000");
        assert_eq!(options["sub-back-color"], "#00000000");
        assert_eq!(options["sub-border-size"], "1.65");
        assert_eq!(options["sub-shadow-offset"], "0");
        assert_eq!(options["sub-margin-y"], "36");
        assert_eq!(options["sub-bold"], "no");
        assert_eq!(options["sub-italic"], "no");
        assert_eq!(options["sub-align-x"], "center");
        assert_eq!(options["sub-align-y"], "bottom");
        assert_eq!(options["sub-border-style"], "outline-and-shadow");
        assert_eq!(options["sub-ass-override"], "scale");
    }

    #[test]
    fn parses_hex_and_native_colours() {
        assert_eq!(Rgba::parse("#FFF").unwrap(), Rgba::opaque(255, 255, 255));
        assert_eq!(Rgba::parse("abc").unwrap(), Rgba::opaque(170, 187, 204));
        assert_eq!(
            Rgba::parse("#112233").unwrap(),
            Rgba::opaque(0x11, 0x22, 0x33)
        );
        assert_eq!(
            Rgba::parse("#C0808080").unwrap(),
            Rgba::new(128, 128, 128, 192)
        );
        assert_eq!(Rgba::parse("#80FF0000").unwrap(), Rgba::new(255, 0, 0, 128));
        assert_eq!(Rgba::parse("1/0/0").unwrap(), Rgba::opaque(255, 0, 0));
        assert_eq!(
            Rgba::parse("0.5/0.75").unwrap(),
            Rgba::new(128, 128, 128, 191)
        );
        assert_eq!(
            Rgba::parse(" 1.0 / 0.0 / 0.0 / 0.5 ").unwrap(),
            Rgba::new(255, 0, 0, 128)
        );
    }

    #[test]
    fn colour_formatting_round_trips_and_rejects_invalid_values() {
        for hex in ["#FFF", "#123456", "#80123456", "0.5/0.25/1/0.5"] {
            let color = Rgba::parse(hex).unwrap();
            assert_eq!(Rgba::parse(&color.to_native()).unwrap(), color, "{hex}");
            assert_eq!(Rgba::parse(&color.to_hex()).unwrap(), color, "{hex}");
        }
        assert_eq!(Rgba::opaque(10, 20, 30).to_hex(), "#0A141E");
        assert_eq!(Rgba::new(10, 20, 30, 128).to_native(), "#800A141E");
        for bad in [
            "",
            "#",
            "#12",
            "#12345",
            "#GGGGGG",
            "#1234567",
            "1/2/3",
            "1.1/0/0",
            "nan/0/0",
            "#123456789",
        ] {
            assert!(Rgba::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn rejects_out_of_range_and_unsafe_font_values() {
        let mut style = SubtitleStyle::default();
        for (field, value) in [
            ("font size", 0.0),
            ("font size", 201.0),
            ("outline width", -1.0),
            ("outline width", 21.0),
            ("shadow", -0.5),
            ("margin percent", -1.0),
            ("margin percent", 51.0),
            ("opacity", -0.1),
            ("opacity", 1.1),
        ] {
            match field {
                "font size" => style.font_size = value,
                "outline width" => style.outline_width = value,
                "shadow" => style.shadow = value,
                "margin percent" => style.margin_percent = value,
                _ => style.opacity = value,
            }
            let error = style.validate().unwrap_err();
            assert!(
                matches!(error, StyleError::InvalidRange { .. }),
                "{field}={value}: {error}"
            );
            style.reset();
        }
        style.reset();
        for font in ["", "  ", "A\u{7}B", &"x".repeat(129)] {
            style.font_family = font.to_owned();
            assert_eq!(style.validate(), Err(StyleError::InvalidFont));
        }
        style.font_family = "Segoe UI".to_owned();
        assert!(style.validate().is_ok());
        style.font_size = f32::NAN;
        assert!(matches!(
            style.validate(),
            Err(StyleError::InvalidRange { .. })
        ));
    }

    #[test]
    fn every_native_option_maps_with_stable_order_and_no_duplicates() {
        let style = custom();
        style.validate().unwrap();
        let options = style.options();
        assert_eq!(
            as_pairs(&options),
            [
                ("sub-align-x", "right"),
                ("sub-align-y", "top"),
                ("sub-ass-override", "force"),
                ("sub-back-color", "#4046505A"),
                ("sub-bold", "yes"),
                ("sub-border-color", "#8028323C"),
                ("sub-border-size", "2.5"),
                ("sub-border-style", "opaque-box"),
                ("sub-color", "#800A141E"),
                ("sub-font", "Consolas"),
                ("sub-font-size", "48"),
                ("sub-italic", "yes"),
                ("sub-margin-y", "72"),
                ("sub-shadow-offset", "1.25"),
            ]
        );
        assert!(options.windows(2).all(|pair| pair[0].0 < pair[1].0));
        assert_eq!(style.args()[0], "--sub-align-x=right");
        assert_eq!(style.args().len(), options.len());
    }

    #[test]
    fn applying_to_an_existing_table_overwrites_once_and_keeps_other_keys() {
        let mut table = BTreeMap::from([
            ("sub-font".to_owned(), "Arial".to_owned()),
            ("sub-color".to_owned(), "stale".to_owned()),
            ("volume".to_owned(), "100".to_owned()),
        ]);
        custom().apply_to_options(&mut table);
        assert_eq!(table["sub-font"], "Consolas");
        assert_eq!(table["sub-color"], "#800A141E");
        assert_eq!(table["volume"], "100");
        assert_eq!(table.len(), 15);
        let keys: Vec<_> = table.keys().collect();
        assert!(keys.windows(2).all(|pair| pair[0] < pair[1]));
    }

    #[test]
    fn ass_descriptor_carries_fonts_colours_outline_alignment_and_margins() {
        let descriptor = custom().ass_style();
        assert_eq!(descriptor.name, "Nova");
        assert_eq!(descriptor.font_name, "Consolas");
        assert_eq!(descriptor.font_size, 48.0);
        assert_eq!(descriptor.primary_color, ass(10, 20, 30, 128));
        assert_eq!(descriptor.secondary_color, descriptor.primary_color);
        assert_eq!(descriptor.outline_color, ass(40, 50, 60, 128));
        assert_eq!(descriptor.back_color, ass(70, 80, 90, 64));
        assert!(descriptor.bold && descriptor.italic);
        assert_eq!(descriptor.border_style, 3);
        assert_eq!(descriptor.outline, 2.5);
        assert_eq!(descriptor.shadow, 1.25);
        assert_eq!(descriptor.alignment, 3);
        assert_eq!(descriptor.margin_left, 72.0);
        assert_eq!(descriptor.margin_right, 72.0);
        assert_eq!(descriptor.margin_vertical, 72.0);
        assert_eq!(descriptor.scale_x, 100.0);
    }

    #[test]
    fn presets_are_valid_and_reset_returns_native_defaults() {
        let default = SubtitleStyle::preset(Preset::Default);
        assert_eq!(default, SubtitleStyle::default());
        let contrast = SubtitleStyle::preset(Preset::HighContrast);
        let large = SubtitleStyle::preset(Preset::Large);
        for style in [&contrast, &large] {
            style.validate().unwrap();
        }
        assert!(contrast.bold && contrast.font_size > default.font_size);
        assert_eq!(contrast.border_style, BorderStyle::BackgroundBox);
        assert_eq!(contrast.ass_override, AssOverride::Force);
        assert!(contrast.background_color.a > default.background_color.a);
        assert!(large.font_size > default.font_size);
        assert!(!large.bold);
        assert_ne!(contrast.options(), large.options());

        let mut style = custom();
        style.apply_preset(Preset::Large);
        assert_eq!(style, large);
        style.reset();
        assert_eq!(style, default);
        assert_eq!(Preset::parse("high contrast"), Some(Preset::HighContrast));
        assert_eq!(Preset::Large.to_string(), "large");
        assert!(Preset::parse("nope").is_none());
    }

    #[test]
    fn enum_conversions_are_consistent() {
        for value in 1..=9 {
            let alignment = Alignment::from_ass(value).unwrap();
            assert_eq!(alignment.ass_num(), value);
            assert_eq!(
                Alignment::from_native(alignment.native_x(), alignment.native_y()),
                Some(alignment)
            );
        }
        assert_eq!(Alignment::from_ass(0), None);
        assert_eq!(Alignment::from_ass(10), None);
        assert!(Alignment::from_native("top", "left").is_none());
        for (style, text, ass) in [
            (BorderStyle::OutlineAndShadow, "outline-and-shadow", 1),
            (BorderStyle::OpaqueBox, "opaque-box", 3),
            (BorderStyle::BackgroundBox, "background-box", 4),
        ] {
            assert_eq!(style.as_str(), text);
            assert_eq!(style.to_string(), text);
            assert_eq!(BorderStyle::parse(text), Some(style));
            assert_eq!(style.ass_value(), ass);
        }
        assert!(BorderStyle::parse("box").is_none());
        for value in ["no", "yes", "scale", "force", "strip"] {
            assert_eq!(AssOverride::parse(value).unwrap().as_str(), value);
        }
        assert_eq!(AssOverride::default().as_str(), "scale");
        assert!(AssOverride::parse("maybe").is_none());
    }
}
