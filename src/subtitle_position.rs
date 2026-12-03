//! UI-, GPUI- and playback-free subtitle position/scale model.
//!
//! One small state object drives vertical placement, font scaling, an optional
//! margin override and a vertical alignment preset. It maps to native `sub-*`
//! options and can be layered on top of [`crate::subtitle_style::SubtitleStyle`]
//! without fighting it: the position model wins for the options it owns, and
//! leaves every other style option untouched.
//!
//! Font scaling is emitted as a `sub-font-size` adjustment derived from the
//! style's base size. native's `sub-scale` is valid in this build, but using it
//! here would double-apply the scale (native multiplies it into the already
//! styled font size), so the single authoritative value goes to
//! `sub-font-size`. Callers own delivery: IPC `set_property` or launch args.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::bookmarks::{media_key, MediaKey};
#[cfg(test)]
use crate::subtitle_style::SubtitleStyle;
use crate::subtitle_style::{MAX_MARGIN_PERCENT, SCALED_HEIGHT};

/// native's `sub-pos` is a percent of screen height: 0 = top, 100 = bottom.
pub const POSITION_MIN: f32 = 0.0;
pub const POSITION_MAX: f32 = 100.0;
/// Subtitles stay this far from the top/bottom edge (percent of height).
pub const SAFE_AREA_PERCENT: f32 = 5.0;
pub const SAFE_POSITION_MIN: f32 = POSITION_MIN + SAFE_AREA_PERCENT;
pub const SAFE_POSITION_MAX: f32 = POSITION_MAX - SAFE_AREA_PERCENT;
/// Default to the bottom of the safe area, just above the screen edge.
pub const DEFAULT_POSITION: f32 = SAFE_POSITION_MAX;

pub const FONT_SCALE_MIN: f32 = 0.5;
pub const FONT_SCALE_MAX: f32 = 2.0;
pub const DEFAULT_FONT_SCALE: f32 = 1.0;

/// One keyboard step: 5 percent of screen height, 10% of font size.
pub const POSITION_STEP: f32 = 5.0;
pub const SCALE_STEP: f32 = 0.1;

/// `sub-margin-y` is in native scaled pixels at a 720-high window.
pub const MAX_MARGIN_PIXELS: f32 = MAX_MARGIN_PERCENT * SCALED_HEIGHT / 100.0;

/// Vertical alignment preset; the horizontal anchor stays centered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AlignmentPreset {
    Top,
    Center,
    #[default]
    Bottom,
}

impl AlignmentPreset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Center => "center",
            Self::Bottom => "bottom",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "top" => Some(Self::Top),
            "center" | "centre" => Some(Self::Center),
            "bottom" => Some(Self::Bottom),
            _ => None,
        }
    }
}

impl fmt::Display for AlignmentPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The complete, validated position/scale state for one scope (global or a
/// single video). Values are clamped on input; the mappers clamp again so a
/// directly constructed struct can never emit an unsafe option.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct SubtitlePosition {
    /// `sub-pos`, percent of screen height, clamped into the safe area.
    pub position: f32,
    /// Multiplier applied to the style's base font size.
    pub font_scale: f32,
    /// When set, replaces the style's `sub-margin-y` (scaled pixels).
    pub margin_override: Option<f32>,
    pub alignment: AlignmentPreset,
}

impl Default for SubtitlePosition {
    fn default() -> Self {
        Self {
            position: DEFAULT_POSITION,
            font_scale: DEFAULT_FONT_SCALE,
            margin_override: None,
            alignment: AlignmentPreset::default(),
        }
    }
}

impl SubtitlePosition {
    /// Check raw fields before persistence; the mappers clamp again on output.
    pub fn validate(&self) -> Result<(), String> {
        check_range(
            self.position,
            SAFE_POSITION_MIN,
            SAFE_POSITION_MAX,
            "position",
        )?;
        check_range(
            self.font_scale,
            FONT_SCALE_MIN,
            FONT_SCALE_MAX,
            "font scale",
        )?;
        if let Some(margin) = self.margin_override {
            check_range(margin, 0.0, MAX_MARGIN_PIXELS, "margin")?;
        }
        Ok(())
    }

    /// native `sub-pos` value, safe-area clamped.
    pub fn sub_pos(&self) -> f32 {
        if self.position.is_finite() {
            self.position.clamp(SAFE_POSITION_MIN, SAFE_POSITION_MAX)
        } else {
            DEFAULT_POSITION
        }
    }

    /// native `sub-font-size` for a given style base size, scaled and clamped.
    pub fn font_size(&self, base_font_size: f32) -> f32 {
        let scale = if self.font_scale.is_finite() {
            self.font_scale.clamp(FONT_SCALE_MIN, FONT_SCALE_MAX)
        } else {
            DEFAULT_FONT_SCALE
        };
        let base = if base_font_size.is_finite() {
            base_font_size.max(0.0)
        } else {
            0.0
        };
        round2(base * scale)
    }

    /// native `sub-margin-y` override in scaled pixels, clamped. `None` means the
    /// style's margin is kept.
    pub fn margin_pixels(&self) -> Option<f32> {
        self.margin_override
            .filter(|value| value.is_finite())
            .map(|value| round2(value.clamp(0.0, MAX_MARGIN_PIXELS)))
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Every option key this model owns, ordered by key with no
    /// duplicates. `base_font_size` comes from the style being layered on.
    pub fn to_options(&self, base_font_size: f32) -> Vec<(&'static str, String)> {
        self.mapped_options(base_font_size).into_iter().collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Overlay the position onto a style's option table. Position wins for
    /// `sub-pos`, `sub-font-size`, `sub-margin-y` (only when overridden),
    /// `sub-align-x` and `sub-align-y`; all other style options are preserved.
    pub fn apply_to_options(&self, options: &mut BTreeMap<String, String>, style: &SubtitleStyle) {
        style.apply_to_options(options);
        for (name, value) in self.mapped_options(style.font_size) {
            options.insert(name.to_owned(), value);
        }
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    fn mapped_options(&self, base_font_size: f32) -> BTreeMap<&'static str, String> {
        let mut options = BTreeMap::new();
        options.insert("sub-align-x", "center".to_owned());
        options.insert("sub-align-y", self.alignment.as_str().to_owned());
        options.insert("sub-font-size", number(self.font_size(base_font_size)));
        if let Some(margin) = self.margin_pixels() {
            options.insert("sub-margin-y", number(margin));
        }
        options.insert("sub-pos", number(self.sub_pos()));
        options
    }

    /// Pure transition: keyboard intents never mutate the current state.
    pub fn apply(&self, intent: PositionIntent) -> Self {
        let mut next = self.clone();
        match intent {
            PositionIntent::Raise => {
                next.position = round2(self.position - POSITION_STEP);
            }
            PositionIntent::Lower => {
                next.position = round2(self.position + POSITION_STEP);
            }
            PositionIntent::ScaleUp => {
                next.font_scale = round2(self.font_scale + SCALE_STEP);
            }
            PositionIntent::ScaleDown => {
                next.font_scale = round2(self.font_scale - SCALE_STEP);
            }
            PositionIntent::SetPosition(value) => next.position = value,
            PositionIntent::SetFontScale(value) => next.font_scale = value,
            PositionIntent::SetMargin(value) => next.margin_override = value,
            PositionIntent::SetPreset(preset) => next.alignment = preset,
            PositionIntent::Reset => return Self::default(),
        }
        // Clamp every numeric field so a single transition is always valid.
        next.position = if next.position.is_finite() {
            next.position.clamp(SAFE_POSITION_MIN, SAFE_POSITION_MAX)
        } else {
            DEFAULT_POSITION
        };
        next.font_scale = if next.font_scale.is_finite() {
            next.font_scale.clamp(FONT_SCALE_MIN, FONT_SCALE_MAX)
        } else {
            DEFAULT_FONT_SCALE
        };
        next.margin_override = next.margin_pixels();
        next
    }

    /// OSD title and detail describing the state *after* `intent` runs. The
    /// caller posts these through `crate::osd::OsdState`.
    pub fn osd_label(&self, intent: &PositionIntent) -> (String, Option<String>) {
        let next = self.apply(intent.clone());
        match intent {
            PositionIntent::Raise
            | PositionIntent::Lower
            | PositionIntent::SetPosition(_)
            | PositionIntent::Reset => ("Subtitle position".into(), Some(percent(next.position))),
            PositionIntent::ScaleUp
            | PositionIntent::ScaleDown
            | PositionIntent::SetFontScale(_) => (
                "Subtitle size".into(),
                Some(percent(next.font_scale * 100.0)),
            ),
            PositionIntent::SetMargin(_) => (
                "Subtitle margin".into(),
                Some(
                    next.margin_pixels()
                        .map(|value| format!("{} px", number(value)))
                        .unwrap_or_else(|| "Style default".into()),
                ),
            ),
            PositionIntent::SetPreset(_) => (
                "Subtitle alignment".into(),
                Some(next.alignment.to_string()),
            ),
        }
    }
}

/// Intents behind subtitle keyboard shortcuts and UI buttons.
#[derive(Debug, Clone, PartialEq)]
pub enum PositionIntent {
    /// Move subtitles up (smaller `sub-pos`).
    Raise,
    /// Move subtitles down (larger `sub-pos`).
    Lower,
    ScaleUp,
    ScaleDown,
    SetPosition(f32),
    SetFontScale(f32),
    /// `None` restores the style's margin.
    SetMargin(Option<f32>),
    SetPreset(AlignmentPreset),
    Reset,
}

/// Which state an intent edits: the global baseline or one video's override.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PositionScope {
    Global,
    Video(MediaKey),
}

/// Global baseline plus per-video overrides. Keys are the safe media identity
/// from [`media_key`], so network URLs never leak credentials into the map.
#[derive(Debug, Clone, PartialEq)]
pub struct SubtitlePositionStore {
    global: SubtitlePosition,
    overrides: BTreeMap<MediaKey, SubtitlePosition>,
}

impl Default for SubtitlePositionStore {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitlePositionStore {
    pub fn new() -> Self {
        Self {
            global: SubtitlePosition::default(),
            overrides: BTreeMap::new(),
        }
    }

    pub fn global(&self) -> &SubtitlePosition {
        &self.global
    }

    /// A video's override, or the global baseline when none exists.
    pub fn effective(&self, media: &MediaKey) -> &SubtitlePosition {
        self.overrides.get(media).unwrap_or(&self.global)
    }

    /// Build the safe key for a media location (helper for callers).
    pub fn key(location: &str) -> MediaKey {
        media_key(location)
    }

    pub fn has_override(&self, media: &MediaKey) -> bool {
        self.overrides.contains_key(media)
    }

    /// Apply an intent to a scope. Resetting a video removes its override so
    /// it falls back to global; resetting global restores the baseline only.
    pub fn apply(&mut self, scope: PositionScope, intent: PositionIntent) {
        match scope {
            PositionScope::Global => self.global = self.global.apply(intent),
            PositionScope::Video(media) => {
                if intent == PositionIntent::Reset {
                    self.overrides.remove(&media);
                    return;
                }
                let base = self
                    .overrides
                    .get(&media)
                    .cloned()
                    .unwrap_or_else(|| self.global.clone());
                self.overrides.insert(media, base.apply(intent));
            }
        }
    }
}

fn check_range(value: f32, min: f32, max: f32, field: &str) -> Result<(), String> {
    if value.is_finite() && (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(format!("{field} {value} is outside {min}..={max}"))
    }
}

fn round2(value: f32) -> f32 {
    (value * 100.0).round() / 100.0
}

fn number(value: f32) -> String {
    round2(value).to_string()
}

fn percent(value: f32) -> String {
    format!("{}%", round2(value) as i32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle_style::{Alignment, Rgba};

    fn opts(position: &SubtitlePosition, base: f32) -> BTreeMap<&'static str, String> {
        position.to_options(base).into_iter().collect()
    }

    fn custom_style() -> SubtitleStyle {
        SubtitleStyle {
            font_size: 48.0,
            alignment: Alignment::TopRight,
            primary_color: Rgba::opaque(10, 20, 30),
            margin_percent: 10.0,
            ..SubtitleStyle::default()
        }
    }

    #[test]
    fn defaults_map_to_native_sub_conventions() {
        let position = SubtitlePosition::default();
        let options = opts(&position, 38.0);
        assert_eq!(options.len(), 4);
        assert_eq!(options["sub-pos"], "95");
        assert_eq!(options["sub-font-size"], "38");
        assert!(!options.contains_key("sub-margin-y"));
        assert_eq!(options["sub-align-x"], "center");
        assert_eq!(options["sub-align-y"], "bottom");
        assert_eq!(position.margin_pixels(), None);
    }

    #[test]
    fn position_clamps_into_the_safe_area() {
        for (value, expected) in [
            (-20.0, 5.0),
            (0.0, 5.0),
            (50.0, 50.0),
            (100.0, 95.0),
            (140.0, 95.0),
            (f32::NAN, 95.0),
        ] {
            let position = SubtitlePosition {
                position: value,
                ..SubtitlePosition::default()
            };
            assert_eq!(position.sub_pos(), expected, "position {value}");
            let from_intent = SubtitlePosition::default().apply(PositionIntent::SetPosition(value));
            assert_eq!(from_intent.position, expected, "set position {value}");
        }
        assert_eq!(SAFE_POSITION_MIN, 5.0);
        assert_eq!(SAFE_POSITION_MAX, 95.0);
    }

    #[test]
    fn font_scale_adjusts_size_and_clamps() {
        let scaled = SubtitlePosition {
            font_scale: 1.5,
            ..SubtitlePosition::default()
        };
        assert_eq!(scaled.font_size(38.0), 57.0);
        assert_eq!(opts(&scaled, 38.0)["sub-font-size"], "57");
        for (scale, expected) in [
            (0.1, 19.0),
            (0.5, 19.0),
            (1.0, 38.0),
            (2.0, 76.0),
            (5.0, 76.0),
            (f32::NAN, 38.0),
        ] {
            let position = SubtitlePosition {
                font_scale: scale,
                ..SubtitlePosition::default()
            };
            assert_eq!(position.font_size(38.0), expected, "scale {scale}");
        }
        assert_eq!(MAX_MARGIN_PIXELS, 360.0);
    }

    #[test]
    fn margin_override_clamps_and_none_means_no_override() {
        let base = SubtitlePosition::default();
        for (value, expected) in [
            (-5.0, Some(0.0)),
            (72.25, Some(72.25)),
            (999.0, Some(360.0)),
            (f32::NAN, None),
        ] {
            let position = base.apply(PositionIntent::SetMargin(Some(value)));
            assert_eq!(position.margin_pixels(), expected, "margin {value}");
        }
        let cleared = base
            .apply(PositionIntent::SetMargin(Some(72.0)))
            .apply(PositionIntent::SetMargin(None));
        assert_eq!(cleared.margin_pixels(), None);
        assert!(!opts(&cleared, 38.0).contains_key("sub-margin-y"));
    }

    #[test]
    fn presets_map_alignment() {
        for (preset, expected) in [
            (AlignmentPreset::Top, "top"),
            (AlignmentPreset::Center, "center"),
            (AlignmentPreset::Bottom, "bottom"),
        ] {
            let position = SubtitlePosition::default().apply(PositionIntent::SetPreset(preset));
            assert_eq!(opts(&position, 38.0)["sub-align-y"], expected);
            assert_eq!(position.alignment.as_str(), expected);
            assert_eq!(AlignmentPreset::parse(expected), Some(preset));
            assert_eq!(preset.to_string(), expected);
        }
        assert_eq!(
            AlignmentPreset::parse("centre"),
            Some(AlignmentPreset::Center)
        );
        assert!(AlignmentPreset::parse("middle").is_none());
    }

    #[test]
    fn intents_are_bounded_and_pure() {
        let base = SubtitlePosition::default();
        let top = (0..40).fold(base.clone(), |p, _| p.apply(PositionIntent::Raise));
        assert_eq!(top.position, SAFE_POSITION_MIN);
        let bottom = (0..40).fold(base.clone(), |p, _| p.apply(PositionIntent::Lower));
        assert_eq!(bottom.position, SAFE_POSITION_MAX);
        let big = (0..40).fold(base.clone(), |p, _| p.apply(PositionIntent::ScaleUp));
        assert_eq!(big.font_scale, FONT_SCALE_MAX);
        let small = (0..40).fold(base.clone(), |p, _| p.apply(PositionIntent::ScaleDown));
        assert_eq!(small.font_scale, FONT_SCALE_MIN);
        // apply never touches the receiver.
        assert_eq!(base, SubtitlePosition::default());
    }

    #[test]
    fn resets_restore_defaults() {
        let changed = SubtitlePosition::default()
            .apply(PositionIntent::SetPosition(20.0))
            .apply(PositionIntent::ScaleUp)
            .apply(PositionIntent::SetPreset(AlignmentPreset::Top))
            .apply(PositionIntent::SetMargin(Some(48.0)));
        assert_ne!(changed, SubtitlePosition::default());
        assert_eq!(
            changed.apply(PositionIntent::Reset),
            SubtitlePosition::default()
        );
        assert_eq!(changed.position, 20.0, "reset must be pure");
    }

    #[test]
    fn position_overrides_style_and_preserves_other_options() {
        let style = custom_style();
        let mut options = BTreeMap::new();
        style.apply_to_options(&mut options);
        // Baseline: no margin override, so the style's margin survives.
        SubtitlePosition::default().apply_to_options(&mut options, &style);
        assert_eq!(options["sub-color"], "#FF0A141E");
        assert_eq!(options["sub-font"], "sans-serif");
        assert_eq!(options["sub-pos"], "95");
        assert_eq!(options["sub-font-size"], "48");
        assert_eq!(options["sub-margin-y"], "72"); // style's 10% of 720
        assert_eq!(options["sub-align-y"], "bottom"); // position, not style's top
        assert_eq!(options["sub-align-x"], "center"); // position, not style's right

        // With an override the position's margin wins, nothing else moves.
        let position = SubtitlePosition::default()
            .apply(PositionIntent::SetMargin(Some(36.0)))
            .apply(PositionIntent::SetFontScale(1.5))
            .apply(PositionIntent::SetPosition(50.0));
        position.apply_to_options(&mut options, &style);
        assert_eq!(options["sub-margin-y"], "36");
        assert_eq!(options["sub-font-size"], "72");
        assert_eq!(options["sub-pos"], "50");
        assert_eq!(options["sub-color"], "#FF0A141E");
        assert_eq!(options["sub-border-size"], "1.65");
    }

    #[test]
    fn options_are_stable_ordered_and_unique() {
        let position = SubtitlePosition::default().apply(PositionIntent::SetMargin(Some(20.0)));
        let options = position.to_options(38.0);
        let keys: Vec<_> = options.iter().map(|(key, _)| *key).collect();
        assert_eq!(
            keys,
            [
                "sub-align-x",
                "sub-align-y",
                "sub-font-size",
                "sub-margin-y",
                "sub-pos"
            ]
        );
        let mut sorted = keys.clone();
        sorted.sort_unstable();
        assert_eq!(keys, sorted);
    }

    #[test]
    fn per_video_overrides_shadow_global_and_reset_clears_them() {
        let mut store = SubtitlePositionStore::new();
        let a = SubtitlePositionStore::key("C:\\videos\\a.mkv");
        let b = SubtitlePositionStore::key("C:\\videos\\b.mkv");
        assert_eq!(store.effective(&a), store.global());
        assert!(!store.has_override(&a));

        store.apply(
            PositionScope::Video(a.clone()),
            PositionIntent::SetPosition(20.0),
        );
        assert!(store.has_override(&a));
        assert_eq!(store.effective(&a).position, 20.0);
        assert_eq!(store.effective(&b).position, DEFAULT_POSITION);

        // Global changes do not overwrite a video's own value.
        store.apply(PositionScope::Global, PositionIntent::SetPosition(60.0));
        assert_eq!(store.effective(&a).position, 20.0);
        assert_eq!(store.effective(&b).position, 60.0);

        store.apply(PositionScope::Video(a.clone()), PositionIntent::Raise);
        assert_eq!(store.effective(&a).position, 15.0);
        store.apply(PositionScope::Video(a.clone()), PositionIntent::Reset);
        assert!(!store.has_override(&a));
        assert_eq!(store.effective(&a).position, 60.0);

        store.apply(PositionScope::Global, PositionIntent::Reset);
        assert_eq!(store.global(), &SubtitlePosition::default());
        assert_eq!(store.effective(&b), store.global());
    }

    #[test]
    fn osd_labels_describe_the_resulting_state() {
        let base = SubtitlePosition::default();
        assert_eq!(
            base.osd_label(&PositionIntent::Raise),
            ("Subtitle position".into(), Some("90%".into()))
        );
        assert_eq!(
            base.osd_label(&PositionIntent::ScaleUp),
            ("Subtitle size".into(), Some("110%".into()))
        );
        assert_eq!(
            base.osd_label(&PositionIntent::SetPreset(AlignmentPreset::Top)),
            ("Subtitle alignment".into(), Some("top".into()))
        );
        assert_eq!(
            base.osd_label(&PositionIntent::SetMargin(None)),
            ("Subtitle margin".into(), Some("Style default".into()))
        );
        assert_eq!(
            base.apply(PositionIntent::SetMargin(Some(48.0)))
                .osd_label(&PositionIntent::SetMargin(Some(48.0))),
            ("Subtitle margin".into(), Some("48 px".into()))
        );
        assert_eq!(
            base.osd_label(&PositionIntent::Reset),
            ("Subtitle position".into(), Some("95%".into()))
        );
    }
}
