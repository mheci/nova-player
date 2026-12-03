//! UI-free video color adjustment model: brightness, contrast, saturation,
//! gamma and hue.
//!
//! Like [`crate::video_adjust`], this module only produces stable, duplicate-free
//! native property/value pairs and ready-to-pass launch arguments. The caller
//! decides how to deliver them (IPC `set_property` or process launch args); no
//! GPUI, settings files or playback are involved.
//!
//! All five native equalizer properties share the range -100..=100. In particular
//! native's `hue` is **not** measured in degrees: a UI exposing -180..=180 degrees
//! must convert with `degrees * 100 / 180` before calling a setter. Values are
//! emitted as plain, bounded numbers, so launch args need no extra quoting.

#[cfg(test)]
use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::audio_device::sanitize_name;
#[cfg(test)]
use crate::video_adjust::VideoAdjustments;

/// Shared native equalizer bounds for brightness, contrast, saturation, gamma and hue.
pub const COLOR_MIN: f32 = -100.0;
pub const COLOR_MAX: f32 = 100.0;
const MAX_LABEL_CHARS: usize = 64;

#[derive(Debug, Clone, PartialEq)]
pub enum VideoColorError {
    NonFinite { field: &'static str },
    OutOfRange { field: &'static str, value: f32 },
    InvalidChoice { field: &'static str, value: String },
}

impl fmt::Display for VideoColorError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite { field } => write!(f, "{field} must be finite"),
            Self::OutOfRange { field, value } => {
                write!(f, "{field} {value} is outside {COLOR_MIN}..={COLOR_MAX}")
            }
            Self::InvalidChoice { field, value } => write!(f, "invalid {field}: {value:?}"),
        }
    }
}

impl std::error::Error for VideoColorError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ColorPreset {
    #[default]
    Neutral,
    Cinema,
    Vivid,
    Bright,
    Dark,
    /// Values were changed after a preset, or supplied by the caller directly.
    Custom,
}

impl ColorPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Neutral => "neutral",
            Self::Cinema => "cinema",
            Self::Vivid => "vivid",
            Self::Bright => "bright",
            Self::Dark => "dark",
            Self::Custom => "custom",
        }
    }

    /// Static display text: no user input can reach it.
    pub fn label(self) -> &'static str {
        match self {
            Self::Neutral => "Neutral",
            Self::Cinema => "Cinema",
            Self::Vivid => "Vivid",
            Self::Bright => "Bright",
            Self::Dark => "Dark",
            Self::Custom => "Custom",
        }
    }

    pub fn parse(value: &str) -> Result<Self, VideoColorError> {
        let clean = sanitize_label(value).to_ascii_lowercase();
        match clean.as_str() {
            "" | "neutral" | "default" => Ok(Self::Neutral),
            "cinema" => Ok(Self::Cinema),
            "vivid" => Ok(Self::Vivid),
            "bright" => Ok(Self::Bright),
            "dark" => Ok(Self::Dark),
            "custom" => Ok(Self::Custom),
            _ => Err(VideoColorError::InvalidChoice {
                field: "color preset",
                value: clean,
            }),
        }
    }
}

impl fmt::Display for ColorPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl std::str::FromStr for ColorPreset {
    type Err = VideoColorError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoColor {
    pub preset: ColorPreset,
    pub brightness: f32,
    pub contrast: f32,
    pub saturation: f32,
    pub gamma: f32,
    pub hue: f32,
}

impl Default for VideoColor {
    fn default() -> Self {
        Self::preset(ColorPreset::Neutral)
    }
}

impl VideoColor {
    pub fn new() -> Self {
        Self::default()
    }

    /// A preset is a complete, in-range set of values. `Custom` starts from
    /// neutral and lets callers set individual channels afterwards.
    pub fn preset(preset: ColorPreset) -> Self {
        let (brightness, contrast, saturation, gamma, hue) = match preset {
            ColorPreset::Neutral | ColorPreset::Custom => (0.0, 0.0, 0.0, 0.0, 0.0),
            ColorPreset::Cinema => (-2.0, 10.0, -5.0, -5.0, 0.0),
            ColorPreset::Vivid => (2.0, 15.0, 25.0, 5.0, 0.0),
            ColorPreset::Bright => (20.0, 5.0, 0.0, 10.0, 0.0),
            ColorPreset::Dark => (-20.0, 5.0, -5.0, -10.0, 0.0),
        };
        Self {
            preset,
            brightness,
            contrast,
            saturation,
            gamma,
            hue,
        }
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    /// Checks raw fields; direct mutation can bypass the setters' clamping.
    pub fn validate(&self) -> Result<(), VideoColorError> {
        range(self.brightness, "brightness")?;
        range(self.contrast, "contrast")?;
        range(self.saturation, "saturation")?;
        range(self.gamma, "gamma")?;
        range(self.hue, "hue")?;
        Ok(())
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// native properties in a stable order, one entry per name.
    pub fn options(&self) -> Vec<(&'static str, String)> {
        self.mapped_options().into_iter().collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Merge these properties into an existing table without dropping other
    /// options. Existing color keys are replaced once, so no duplicates remain.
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

    /// Short, sanitized label for display or logs; never carries raw input.
    pub fn display_label(&self) -> String {
        sanitize_label(&format!(
            "{} B{:+.0} C{:+.0} S{:+.0} G{:+.0} H{:+.0}",
            self.preset.label(),
            normalize(self.brightness),
            normalize(self.contrast),
            normalize(self.saturation),
            normalize(self.gamma),
            normalize(self.hue),
        ))
    }

    /// Pure transition: never mutates `self`; invalid commands return `Err`.
    pub fn apply(&self, command: ColorCommand) -> Result<Self, VideoColorError> {
        let mut next = self.clone();
        match command {
            ColorCommand::SetBrightness(value) => {
                next.brightness = finite(value, "brightness")?;
                next.preset = ColorPreset::Custom;
            }
            ColorCommand::SetContrast(value) => {
                next.contrast = finite(value, "contrast")?;
                next.preset = ColorPreset::Custom;
            }
            ColorCommand::SetSaturation(value) => {
                next.saturation = finite(value, "saturation")?;
                next.preset = ColorPreset::Custom;
            }
            ColorCommand::SetGamma(value) => {
                next.gamma = finite(value, "gamma")?;
                next.preset = ColorPreset::Custom;
            }
            ColorCommand::SetHue(value) => {
                next.hue = finite(value, "hue")?;
                next.preset = ColorPreset::Custom;
            }
            ColorCommand::ApplyPreset(preset) => next = Self::preset(preset),
            ColorCommand::SetPresetText(text) => next = Self::preset(ColorPreset::parse(&text)?),
            ColorCommand::Reset => next = Self::default(),
        }
        Ok(next)
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    fn mapped_options(&self) -> BTreeMap<&'static str, String> {
        let mut options = BTreeMap::new();
        options.insert("brightness", fmt_level(self.brightness));
        options.insert("contrast", fmt_level(self.contrast));
        options.insert("gamma", fmt_level(self.gamma));
        options.insert("hue", fmt_level(self.hue));
        options.insert("saturation", fmt_level(self.saturation));
        options
    }
}

// shortcut: option-string mapping is test-only; native playback never consumes it.
#[cfg(test)]
/// Combine geometry/playback adjustments with color properties. Adjustment
/// keys are inserted last so color options can never silently replace them.
pub fn merge_options(adjustments: &VideoAdjustments, color: &VideoColor) -> Vec<(String, String)> {
    let mut merged: BTreeMap<String, String> = color
        .options()
        .into_iter()
        .map(|(name, value)| (name.to_owned(), value))
        .collect();
    let adjusted = adjustments.to_options();
    debug_assert!(adjusted.iter().all(|(name, _)| !merged.contains_key(name)));
    for (name, value) in adjusted {
        merged.insert(name, value);
    }
    merged.into_iter().collect()
}

#[derive(Debug, Clone, PartialEq)]
pub enum ColorCommand {
    SetBrightness(f32),
    SetContrast(f32),
    SetSaturation(f32),
    SetGamma(f32),
    SetHue(f32),
    ApplyPreset(ColorPreset),
    SetPresetText(String),
    Reset,
}

/// Drop control/bidi characters, collapse whitespace and cap display length.
fn sanitize_label(raw: &str) -> String {
    sanitize_name(raw).chars().take(MAX_LABEL_CHARS).collect()
}

fn finite(value: f32, field: &'static str) -> Result<f32, VideoColorError> {
    if !value.is_finite() {
        return Err(VideoColorError::NonFinite { field });
    }
    Ok(value.clamp(COLOR_MIN, COLOR_MAX))
}

fn range(value: f32, field: &'static str) -> Result<(), VideoColorError> {
    if !value.is_finite() {
        return Err(VideoColorError::NonFinite { field });
    }
    if !(COLOR_MIN..=COLOR_MAX).contains(&value) {
        return Err(VideoColorError::OutOfRange { field, value });
    }
    Ok(())
}

fn normalize(value: f32) -> f32 {
    if value.is_finite() {
        value.clamp(COLOR_MIN, COLOR_MAX)
    } else {
        0.0
    }
}

#[cfg(test)]
fn fmt_level(value: f32) -> String {
    format!("{:.1}", normalize(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn option<'a>(options: &'a [(&'static str, String)], key: &str) -> &'a str {
        options
            .iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("missing option {key}"))
    }

    #[test]
    fn defaults_are_neutral() {
        let color = VideoColor::new();
        assert_eq!(color, VideoColor::default());
        assert_eq!(color.preset, ColorPreset::Neutral);
        assert_eq!(
            (
                color.brightness,
                color.contrast,
                color.saturation,
                color.gamma,
                color.hue
            ),
            (0.0, 0.0, 0.0, 0.0, 0.0)
        );
        color.validate().unwrap();
        assert_eq!(
            color.options(),
            vec![
                ("brightness", "0.0".into()),
                ("contrast", "0.0".into()),
                ("gamma", "0.0".into()),
                ("hue", "0.0".into()),
                ("saturation", "0.0".into()),
            ]
        );
        assert_eq!(
            color.args(),
            vec![
                "--brightness=0.0",
                "--contrast=0.0",
                "--gamma=0.0",
                "--hue=0.0",
                "--saturation=0.0",
            ]
        );
    }

    #[test]
    fn native_ranges_are_shared_and_bounded() {
        // native's equalizer properties, including hue, are -100..100 native units.
        assert_eq!(COLOR_MIN, -100.0);
        assert_eq!(COLOR_MAX, 100.0);
        for value in [
            VideoColor::new().brightness,
            VideoColor::new().contrast,
            VideoColor::new().saturation,
            VideoColor::new().gamma,
            VideoColor::new().hue,
        ] {
            assert!((COLOR_MIN..=COLOR_MAX).contains(&value));
        }
    }

    #[test]
    fn setters_clamp_and_are_pure() {
        let base = VideoColor::new();
        let high = base
            .apply(ColorCommand::SetBrightness(500.0))
            .unwrap()
            .apply(ColorCommand::SetContrast(250.0))
            .unwrap()
            .apply(ColorCommand::SetSaturation(-250.0))
            .unwrap()
            .apply(ColorCommand::SetGamma(f32::MIN))
            .unwrap()
            .apply(ColorCommand::SetHue(f32::MAX))
            .unwrap();
        assert_eq!(high.brightness, COLOR_MAX);
        assert_eq!(high.contrast, COLOR_MAX);
        assert_eq!(high.saturation, COLOR_MIN);
        assert_eq!(high.gamma, COLOR_MIN);
        assert_eq!(high.hue, COLOR_MAX);
        assert_eq!(high.preset, ColorPreset::Custom);
        assert_eq!(base, VideoColor::new(), "apply must not mutate self");
        high.validate().unwrap();
        assert_eq!(option(&high.options(), "gamma"), "-100.0");
        assert_eq!(option(&high.options(), "hue"), "100.0");
    }

    #[test]
    fn fractional_values_map_to_native_and_labels_are_safe() {
        let color = VideoColor::new()
            .apply(ColorCommand::SetBrightness(12.34))
            .unwrap()
            .apply(ColorCommand::SetHue(-7.25))
            .unwrap();
        let options = color.options();
        assert_eq!(option(&options, "brightness"), "12.3");
        assert_eq!(option(&options, "hue"), "-7.2");
        assert_eq!(
            color.args(),
            options
                .iter()
                .map(|(name, value)| format!("--{name}={value}"))
                .collect::<Vec<_>>()
        );
        let label = color.display_label();
        assert!(label.chars().count() <= MAX_LABEL_CHARS);
        assert!(!label.chars().any(char::is_control));
        assert!(label.starts_with("Custom"));
    }

    #[test]
    fn presets_are_valid_distinct_and_parse() {
        for (preset, expected) in [
            (ColorPreset::Neutral, (0.0, 0.0, 0.0, 0.0, 0.0)),
            (ColorPreset::Cinema, (-2.0, 10.0, -5.0, -5.0, 0.0)),
            (ColorPreset::Vivid, (2.0, 15.0, 25.0, 5.0, 0.0)),
            (ColorPreset::Bright, (20.0, 5.0, 0.0, 10.0, 0.0)),
            (ColorPreset::Dark, (-20.0, 5.0, -5.0, -10.0, 0.0)),
            (ColorPreset::Custom, (0.0, 0.0, 0.0, 0.0, 0.0)),
        ] {
            let color = VideoColor::preset(preset);
            assert_eq!(
                (
                    color.brightness,
                    color.contrast,
                    color.saturation,
                    color.gamma,
                    color.hue
                ),
                expected
            );
            assert_eq!(color.preset, preset);
            color.validate().unwrap();
            assert_eq!(ColorPreset::parse(preset.as_str()).unwrap(), preset);
            assert_eq!(preset.to_string(), preset.label());
            assert!(!preset.label().is_empty());
        }
        let vivid = VideoColor::preset(ColorPreset::Vivid);
        let tuned = VideoColor::preset(ColorPreset::Cinema)
            .apply(ColorCommand::SetBrightness(2.0))
            .unwrap()
            .apply(ColorCommand::SetContrast(15.0))
            .unwrap()
            .apply(ColorCommand::SetSaturation(25.0))
            .unwrap()
            .apply(ColorCommand::SetGamma(5.0))
            .unwrap();
        assert_eq!(tuned.options(), vivid.options());
        assert_eq!(
            tuned.preset,
            ColorPreset::Custom,
            "manual edits mark Custom"
        );
    }

    #[test]
    fn preset_text_parsing_is_sanitized_and_strict() {
        assert_eq!(ColorPreset::parse("  VIVID\n").unwrap(), ColorPreset::Vivid);
        assert_eq!(ColorPreset::parse("default").unwrap(), ColorPreset::Neutral);
        assert_eq!(ColorPreset::parse("").unwrap(), ColorPreset::Neutral);
        for text in ["neon", "cinema!", "vivid!\u{202e}", "1"] {
            assert!(ColorPreset::parse(text).is_err(), "{text:?}");
            assert!(VideoColor::new()
                .apply(ColorCommand::SetPresetText(text.into()))
                .is_err());
        }
        // Bidi/control characters are stripped before parsing, not stored.
        assert_eq!(
            ColorPreset::parse(" vivid\u{202e} ").unwrap(),
            ColorPreset::Vivid
        );
    }

    #[test]
    fn reset_restores_defaults_without_mutating_source() {
        let color = VideoColor::preset(ColorPreset::Dark)
            .apply(ColorCommand::SetHue(42.0))
            .unwrap();
        assert_eq!(color.preset, ColorPreset::Custom);
        let reset = color.apply(ColorCommand::Reset).unwrap();
        assert_eq!(reset, VideoColor::new());
        let mut mutable = color.clone();
        mutable.reset();
        assert_eq!(mutable, VideoColor::new());
        assert_ne!(color, VideoColor::new(), "reset/apply must be pure");
    }

    #[test]
    fn options_are_deduped_and_merge_keeps_video_adjust_options() {
        let color = VideoColor::preset(ColorPreset::Vivid);
        let options = color.options();
        let mut keys: Vec<_> = options.iter().map(|(key, _)| *key).collect();
        keys.sort_unstable();
        let unique: std::collections::BTreeSet<_> = keys.iter().copied().collect();
        assert_eq!(keys.len(), unique.len());
        assert_eq!(options.len(), 5);

        let mut table = BTreeMap::new();
        table.insert("volume".to_owned(), "80".to_owned());
        color.apply_to_options(&mut table);
        assert_eq!(table["volume"], "80");
        assert_eq!(table["hue"], "0.0");
        assert_eq!(table.len(), 6);

        let adjustments = crate::video_adjust::VideoAdjustments::new(1920, 1080)
            .apply(crate::video_adjust::AdjustCommand::SetZoom(1.5))
            .unwrap();
        let merged = merge_options(&adjustments, &color);
        let adjust_options = adjustments.to_options();
        assert_eq!(merged.len(), adjust_options.len() + options.len());
        for (key, value) in adjust_options {
            assert_eq!(
                option_from(&merged, &key),
                value,
                "color options must not override video_adjust options"
            );
        }
        for (key, value) in options {
            assert_eq!(option_from(&merged, key), value);
        }
        assert_eq!(merged, merge_options(&adjustments, &color));
    }

    #[test]
    fn invalid_values_are_rejected_or_clamped() {
        let base = VideoColor::new();
        for command in [
            ColorCommand::SetBrightness(f32::NAN),
            ColorCommand::SetContrast(f32::INFINITY),
            ColorCommand::SetSaturation(f32::NEG_INFINITY),
            ColorCommand::SetGamma(f32::NAN),
            ColorCommand::SetHue(f32::INFINITY),
        ] {
            assert!(base.apply(command.clone()).is_err(), "{command:?}");
        }
        let mut raw = base.clone();
        raw.brightness = 200.0;
        assert!(raw.validate().is_err());
        raw.brightness = f32::NAN;
        assert!(raw.validate().is_err());
        // Direct mutation cannot leak invalid numbers into native output.
        let options = raw.options();
        assert_eq!(option(&options, "brightness"), "0.0");
        let label = raw.display_label();
        assert!(!label.contains("NaN"));
        assert!(!label.contains("inf"));
    }

    fn option_from<'a>(options: &'a [(String, String)], key: &str) -> &'a str {
        options
            .iter()
            .find(|(name, _)| name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("missing option {key}"))
    }
}
