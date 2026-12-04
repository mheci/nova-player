//! UI-free 10-band graphic equalizer model.
//!
//! One validated configuration maps to a single native `af` filter chain and to
//! plain values the native engine can consume. The caller decides how to
//! deliver them (IPC `set_property`, launch options or engine fields); this
//! module never touches GPUI, settings files, devices or playback.

use std::collections::BTreeMap;
use std::fmt;

use nova_app_engine::AudioDsp;
use serde::{Deserialize, Serialize};

/// Ten octave-spaced center frequencies, in ascending band order (Hz).
pub const BAND_COUNT: usize = 10;
pub const BAND_FREQUENCIES_HZ: [u32; BAND_COUNT] =
    [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000];
pub const GAIN_MIN_DB: f32 = -12.0;
pub const GAIN_MAX_DB: f32 = 12.0;
pub const PREAMP_MIN_DB: f32 = -12.0;
pub const PREAMP_MAX_DB: f32 = 12.0;
/// native's canonical option name; `audio-filter` is an alias, never emitted too.
#[cfg(test)]
pub const AF_OPTION: &str = "af";

const FLAT: [f32; BAND_COUNT] = [0.0; BAND_COUNT];
const ROCK: [f32; BAND_COUNT] = [4.0, 3.0, -1.0, -3.0, -2.0, 1.0, 3.0, 4.0, 4.0, 3.0];
const POP: [f32; BAND_COUNT] = [-2.0, 0.0, 2.0, 4.0, 3.0, 0.0, -2.0, -3.0, -3.0, -2.0];
const JAZZ: [f32; BAND_COUNT] = [3.0, 2.0, 1.0, 2.0, -1.0, -2.0, -1.0, 1.0, 2.0, 3.0];
const CLASSICAL: [f32; BAND_COUNT] = [2.0, 1.0, 0.0, 1.0, -1.0, -2.0, -1.0, 1.0, 2.0, 3.0];
const BASS_BOOST: [f32; BAND_COUNT] = [6.0, 5.0, 4.0, 3.0, 1.0, 0.0, 0.0, 0.0, 0.0, 0.0];
const VOCAL: [f32; BAND_COUNT] = [-3.0, -2.0, 0.0, 2.0, 4.0, 5.0, 4.0, 2.0, 0.0, -2.0];

#[derive(Debug, Clone, PartialEq)]
pub enum AudioEqError {
    NonFinite {
        field: &'static str,
    },
    OutOfRange {
        field: &'static str,
        value: f32,
        min: f32,
        max: f32,
    },
    InvalidBand(usize),
    InvalidFrequency(u32),
    InvalidCustom {
        field: &'static str,
        value: String,
    },
}

impl fmt::Display for AudioEqError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite { field } => write!(f, "{field} must be finite"),
            Self::OutOfRange {
                field,
                value,
                min,
                max,
            } => write!(f, "{field} {value} is outside {min}..={max}"),
            Self::InvalidBand(index) => write!(f, "band index {index} is outside 0..{BAND_COUNT}"),
            Self::InvalidFrequency(hz) => write!(f, "invalid EQ frequency {hz} Hz"),
            Self::InvalidCustom { field, value } => {
                write!(f, "invalid custom EQ {field}: {value:?}")
            }
        }
    }
}

impl std::error::Error for AudioEqError {}

/// Built-in curves are read-only; `Custom` has no fixed curve of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EqPreset {
    #[default]
    Flat,
    Rock,
    Pop,
    Jazz,
    Classical,
    BassBoost,
    Vocal,
    Custom,
}

impl EqPreset {
    /// Every preset offered to a caller, including read-only `Custom`.
    pub const ALL: [Self; 8] = [
        Self::Flat,
        Self::Rock,
        Self::Pop,
        Self::Jazz,
        Self::Classical,
        Self::BassBoost,
        Self::Vocal,
        Self::Custom,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Flat => "flat",
            Self::Rock => "rock",
            Self::Pop => "pop",
            Self::Jazz => "jazz",
            Self::Classical => "classical",
            Self::BassBoost => "bass-boost",
            Self::Vocal => "vocal",
            Self::Custom => "custom",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Flat => "Flat",
            Self::Rock => "Rock",
            Self::Pop => "Pop",
            Self::Jazz => "Jazz",
            Self::Classical => "Classical",
            Self::BassBoost => "Bass Boost",
            Self::Vocal => "Vocal",
            Self::Custom => "Custom",
        }
    }

    /// `None` for `Custom`: its curve lives in [`AudioEq::gains_db`].
    pub fn gains(self) -> Option<&'static [f32; BAND_COUNT]> {
        match self {
            Self::Flat => Some(&FLAT),
            Self::Rock => Some(&ROCK),
            Self::Pop => Some(&POP),
            Self::Jazz => Some(&JAZZ),
            Self::Classical => Some(&CLASSICAL),
            Self::BassBoost => Some(&BASS_BOOST),
            Self::Vocal => Some(&VOCAL),
            Self::Custom => None,
        }
    }

    pub fn parse(value: &str) -> Result<Self, AudioEqError> {
        match value
            .trim()
            .to_ascii_lowercase()
            .replace(['_', ' '], "-")
            .as_str()
        {
            "flat" => Ok(Self::Flat),
            "rock" => Ok(Self::Rock),
            "pop" => Ok(Self::Pop),
            "jazz" => Ok(Self::Jazz),
            "classical" => Ok(Self::Classical),
            "bass-boost" | "bassboost" => Ok(Self::BassBoost),
            "vocal" => Ok(Self::Vocal),
            "custom" => Ok(Self::Custom),
            _ => Err(AudioEqError::InvalidCustom {
                field: "preset",
                value: value.to_owned(),
            }),
        }
    }
}

impl fmt::Display for EqPreset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AudioEq {
    /// A disabled EQ emits no filters; the curve is kept for later.
    pub enabled: bool,
    pub preset: EqPreset,
    /// Gains in dB, indexed to match [`BAND_FREQUENCIES_HZ`].
    pub gains_db: [f32; BAND_COUNT],
    pub preamp_db: f32,
}

impl Default for AudioEq {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: EqPreset::Flat,
            gains_db: FLAT,
            preamp_db: 0.0,
        }
    }
}

/// Plain values for the native engine. It has no EQ stage yet, so this is an
/// advisory descriptor, not a set of engine fields to write.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeEq {
    pub enabled: bool,
    pub preset: EqPreset,
    /// (center frequency in Hz, gain in dB) in ascending band order.
    pub bands: [(u32, f32); BAND_COUNT],
    pub preamp_db: f32,
    /// Linear amplitude for the preamp (`10^(dB/20)`).
    pub preamp_gain: f32,
    /// The native audio feeder now owns the biquad filter stage.
    pub supported: bool,
}

impl AudioEq {
    pub fn new() -> Self {
        Self::default()
    }

    /// Presets start enabled; `Custom` starts from a flat curve.
    pub fn preset(preset: EqPreset) -> Self {
        Self {
            enabled: true,
            preset,
            gains_db: *preset.gains().unwrap_or(&FLAT),
            preamp_db: 0.0,
        }
    }

    pub fn apply_preset(&mut self, preset: EqPreset) {
        *self = Self::preset(preset);
    }

    /// Back to flat and disabled; the curve is not interpolated.
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn validate(&self) -> Result<(), AudioEqError> {
        for gain in &self.gains_db {
            range(*gain, GAIN_MIN_DB, GAIN_MAX_DB, "band gain")?;
        }
        range(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB, "preamp")
    }

    /// `equalizer` bands in ascending frequency order, then the preamp volume.
    /// native's `af` accepts libavfilter names through its lavfi bridge.
    pub fn af_filter(&self) -> String {
        if !self.enabled {
            return String::new();
        }
        let mut parts = Vec::with_capacity(BAND_COUNT + 1);
        for (hz, gain) in BAND_FREQUENCIES_HZ.iter().zip(self.gains_db) {
            let gain = fmt_db(normalize(gain, GAIN_MIN_DB, GAIN_MAX_DB));
            parts.push(format!("equalizer=f={hz}:t=q:w=1:g={gain}"));
        }
        let preamp = fmt_db(normalize(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB));
        parts.push(format!("volume=volume={preamp}dB"));
        parts.join(",")
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// The single option key carrying the chain, or none when disabled.
    pub fn options(&self) -> Vec<(&'static str, String)> {
        self.mapped_options()
            .map(|chain| (AF_OPTION, chain))
            .into_iter()
            .collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Insert the chain into an existing option table, overwriting only `af`.
    /// Disabling removes a stale generated chain and leaves other keys alone.
    pub fn apply_to_options(&self, options: &mut BTreeMap<String, String>) {
        if let Some(chain) = self.mapped_options() {
            options.insert(AF_OPTION.to_owned(), chain);
        } else {
            options.remove(AF_OPTION);
        }
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Ready-to-pass `--af=<chain>` argument; empty when disabled.
    pub fn args(&self) -> Vec<String> {
        self.mapped_options()
            .map(|chain| format!("--{AF_OPTION}={chain}"))
            .into_iter()
            .collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    fn mapped_options(&self) -> Option<String> {
        let chain = self.af_filter();
        (!chain.is_empty()).then_some(chain)
    }

    /// Copy this curve into the native feeder's DSP config. The DSP stage
    /// normalizes again at its trust boundary; using `to_native()` here keeps
    /// raw out-of-band JSON from reaching the biquad coefficients.
    pub fn apply_to_dsp(&self, dsp: &mut AudioDsp) {
        let native = self.to_native();
        dsp.enabled = native.enabled;
        dsp.eq_bands_db = std::array::from_fn(|index| native.bands[index].1);
        dsp.preamp_db = native.preamp_db;
    }

    /// Clamp/normalize everything so raw out-of-band values stay harmless.
    pub fn to_native(&self) -> NativeEq {
        let bands = std::array::from_fn(|index| {
            (
                BAND_FREQUENCIES_HZ[index],
                normalize(self.gains_db[index], GAIN_MIN_DB, GAIN_MAX_DB),
            )
        });
        let preamp_db = normalize(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB);
        NativeEq {
            enabled: self.enabled,
            preset: self.preset,
            bands,
            preamp_db,
            preamp_gain: 10.0_f32.powf(preamp_db / 20.0),
            supported: true,
        }
    }

    /// Serialize the current curve as `hz:gain,...,hz:gain|preamp=<dB>`.
    pub fn format_custom(&self) -> String {
        let bands = BAND_FREQUENCIES_HZ
            .iter()
            .zip(self.gains_db)
            .map(|(hz, gain)| format!("{hz}:{}", fmt_db(normalize(gain, GAIN_MIN_DB, GAIN_MAX_DB))))
            .collect::<Vec<_>>()
            .join(",");
        format!(
            "{bands}|preamp={}",
            fmt_db(normalize(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB))
        )
    }

    /// Parse a curve written by [`Self::format_custom`], rejecting bad bands,
    /// frequencies, gains and preamps instead of silently clamping them.
    pub fn parse_custom(text: &str) -> Result<([f32; BAND_COUNT], f32), AudioEqError> {
        let (bands, preamp) =
            text.trim()
                .split_once('|')
                .ok_or_else(|| AudioEqError::InvalidCustom {
                    field: "separator",
                    value: text.to_owned(),
                })?;
        let preamp = preamp.trim();
        let raw_preamp =
            preamp
                .strip_prefix("preamp=")
                .ok_or_else(|| AudioEqError::InvalidCustom {
                    field: "preamp",
                    value: preamp.to_owned(),
                })?;
        let preamp_db = raw_preamp
            .parse::<f32>()
            .map_err(|_| AudioEqError::InvalidCustom {
                field: "preamp",
                value: raw_preamp.to_owned(),
            })?;
        range(preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB, "preamp")?;

        let parts: Vec<&str> = bands.split(',').collect();
        if parts.len() != BAND_COUNT {
            return Err(AudioEqError::InvalidCustom {
                field: "band count",
                value: parts.len().to_string(),
            });
        }
        let mut gains = [0.0; BAND_COUNT];
        let mut seen = BTreeMap::new();
        for (index, part) in parts.iter().enumerate() {
            let (raw_hz, raw_gain) =
                part.split_once(':')
                    .ok_or_else(|| AudioEqError::InvalidCustom {
                        field: "band",
                        value: (*part).to_owned(),
                    })?;
            let hz = raw_hz
                .trim()
                .parse::<u32>()
                .map_err(|_| AudioEqError::InvalidCustom {
                    field: "frequency",
                    value: raw_hz.trim().to_owned(),
                })?;
            if BAND_FREQUENCIES_HZ.get(index) != Some(&hz) || seen.insert(hz, index).is_some() {
                return Err(AudioEqError::InvalidFrequency(hz));
            }
            let gain = raw_gain
                .trim()
                .parse::<f32>()
                .map_err(|_| AudioEqError::InvalidCustom {
                    field: "gain",
                    value: raw_gain.trim().to_owned(),
                })?;
            range(gain, GAIN_MIN_DB, GAIN_MAX_DB, "band gain")?;
            gains[index] = zero_sign(gain);
        }
        Ok((gains, zero_sign(preamp_db)))
    }

    /// Pure transition: never mutates `self`; invalid commands return `Err`.
    pub fn apply(&self, command: EqCommand) -> Result<Self, AudioEqError> {
        let mut next = self.clone();
        match command {
            EqCommand::SetEnabled(on) => next.enabled = on,
            EqCommand::ToggleEnabled => next.enabled = !self.enabled,
            EqCommand::SetPreset(EqPreset::Custom) => {
                next.preset = EqPreset::Custom;
                next.enabled = true;
            }
            EqCommand::SetPreset(preset) => next = Self::preset(preset),
            EqCommand::SetPresetText(text) => {
                let preset = EqPreset::parse(&text)?;
                return self.clone().apply(EqCommand::SetPreset(preset));
            }
            EqCommand::SetBandGain { index, db } => {
                if index >= BAND_COUNT {
                    return Err(AudioEqError::InvalidBand(index));
                }
                next.gains_db[index] =
                    zero_sign(finite(db, GAIN_MIN_DB, GAIN_MAX_DB, "band gain")?);
                next.preset = EqPreset::Custom;
            }
            EqCommand::SetBandGainHz { frequency_hz, db } => {
                let index = BAND_FREQUENCIES_HZ
                    .iter()
                    .position(|&hz| hz == frequency_hz)
                    .ok_or(AudioEqError::InvalidFrequency(frequency_hz))?;
                return self.clone().apply(EqCommand::SetBandGain { index, db });
            }
            EqCommand::SetPreampDb(db) => {
                next.preamp_db = zero_sign(finite(db, PREAMP_MIN_DB, PREAMP_MAX_DB, "preamp")?);
                next.preset = EqPreset::Custom;
            }
            EqCommand::SetCustom(text) => {
                let (gains_db, preamp_db) = Self::parse_custom(&text)?;
                next.gains_db = gains_db;
                next.preamp_db = preamp_db;
                next.preset = EqPreset::Custom;
                next.enabled = true;
            }
            EqCommand::Reset => next = Self::default(),
        }
        Ok(next)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum EqCommand {
    SetEnabled(bool),
    ToggleEnabled,
    SetPreset(EqPreset),
    SetPresetText(String),
    SetBandGain { index: usize, db: f32 },
    SetBandGainHz { frequency_hz: u32, db: f32 },
    SetPreampDb(f32),
    SetCustom(String),
    Reset,
}

fn finite(value: f32, min: f32, max: f32, field: &'static str) -> Result<f32, AudioEqError> {
    if !value.is_finite() {
        return Err(AudioEqError::NonFinite { field });
    }
    Ok(value.clamp(min, max))
}

fn range(value: f32, min: f32, max: f32, field: &'static str) -> Result<(), AudioEqError> {
    if !value.is_finite() {
        return Err(AudioEqError::NonFinite { field });
    }
    if !(min..=max).contains(&value) {
        return Err(AudioEqError::OutOfRange {
            field,
            value,
            min,
            max,
        });
    }
    Ok(())
}

fn normalize(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        zero_sign(value.clamp(min, max))
    } else {
        0.0
    }
}

/// Avoid `-0.0` in native filter strings and serialized custom curves.
fn zero_sign(value: f32) -> f32 {
    if value == 0.0 {
        0.0
    } else {
        value
    }
}

fn fmt_db(value: f32) -> String {
    format!("{value:.1}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standard_bands_and_read_only_preset_definitions() {
        assert_eq!(
            BAND_FREQUENCIES_HZ,
            [31, 62, 125, 250, 500, 1000, 2000, 4000, 8000, 16000]
        );
        assert!(BAND_FREQUENCIES_HZ.windows(2).all(|pair| pair[0] < pair[1]));
        for preset in EqPreset::ALL {
            assert_eq!(EqPreset::parse(preset.as_str()).unwrap(), preset);
            assert_eq!(preset.to_string(), preset.as_str());
            if preset == EqPreset::Custom {
                assert_eq!(preset.gains(), None);
            } else {
                let gains = preset.gains().unwrap();
                assert_eq!(gains.len(), BAND_COUNT);
                assert!(gains
                    .iter()
                    .all(|g| (GAIN_MIN_DB..=GAIN_MAX_DB).contains(g)));
            }
        }
        assert_eq!(
            EqPreset::parse(" Bass Boost ").unwrap(),
            EqPreset::BassBoost
        );
        assert_eq!(EqPreset::parse("bass_boost").unwrap(), EqPreset::BassBoost);
        assert!(EqPreset::parse("nope").is_err());
    }

    #[test]
    fn af_chain_maps_every_band_in_order_then_preamp() {
        let eq = AudioEq {
            enabled: true,
            gains_db: [1.0, -2.0, 3.0, -4.0, 5.0, -6.0, 7.0, -8.0, 9.0, -10.0],
            preamp_db: -3.0,
            ..AudioEq::default()
        };
        let chain = eq.af_filter();
        let parts: Vec<&str> = chain.split(',').collect();
        assert_eq!(parts.len(), BAND_COUNT + 1);
        assert_eq!(parts[0], "equalizer=f=31:t=q:w=1:g=1.0");
        assert_eq!(parts[1], "equalizer=f=62:t=q:w=1:g=-2.0");
        assert_eq!(parts[9], "equalizer=f=16000:t=q:w=1:g=-10.0");
        assert_eq!(parts[10], "volume=volume=-3.0dB");
        for (hz, part) in BAND_FREQUENCIES_HZ.iter().zip(&parts[..BAND_COUNT]) {
            assert!(part.starts_with(&format!("equalizer=f={hz}:t=q:w=1:g=")));
        }
        assert_eq!(
            AudioEq::preset(EqPreset::BassBoost)
                .af_filter()
                .matches("equalizer=")
                .count(),
            BAND_COUNT
        );
    }

    #[test]
    fn options_args_and_existing_table_are_stable_and_deduped() {
        let eq = AudioEq::preset(EqPreset::Rock);
        let chain = eq.af_filter();
        assert_eq!(eq.options(), vec![(AF_OPTION, chain.clone())]);
        assert_eq!(eq.args(), vec![format!("--af={chain}")]);
        assert_eq!(eq.options().len(), eq.args().len());

        let mut table = BTreeMap::new();
        table.insert("volume".to_owned(), "50".to_owned());
        table.insert("af".to_owned(), "stale".to_owned());
        eq.apply_to_options(&mut table);
        assert_eq!(table["volume"], "50");
        assert_eq!(table["af"], chain);
        assert_eq!(table.len(), 2, "one EQ key, no duplicates");
        eq.apply_to_options(&mut table);
        assert_eq!(table.len(), 2, "re-applying does not add another key");
    }

    #[test]
    fn disabled_eq_emits_no_filters_and_clears_a_stale_chain() {
        let eq = AudioEq::preset(EqPreset::Vocal)
            .apply(EqCommand::SetEnabled(false))
            .unwrap();
        assert_eq!(eq.af_filter(), "");
        assert!(eq.options().is_empty());
        assert!(eq.args().is_empty());
        let mut table = BTreeMap::new();
        table.insert("af".to_owned(), "equalizer=f=31:t=q:w=1:g=5.0".to_owned());
        table.insert("volume".to_owned(), "50".to_owned());
        eq.apply_to_options(&mut table);
        assert!(!table.contains_key("af"));
        assert_eq!(table["volume"], "50");
        let on = eq.apply(EqCommand::ToggleEnabled).unwrap();
        assert_eq!(on.preset, EqPreset::Vocal);
        assert!(on.af_filter().contains("equalizer="));
    }

    #[test]
    fn commands_clamp_gains_but_reject_non_finite_and_bad_targets() {
        let eq = AudioEq::preset(EqPreset::Flat)
            .apply(EqCommand::SetBandGain { index: 0, db: 99.0 })
            .unwrap();
        assert_eq!(eq.gains_db[0], GAIN_MAX_DB);
        assert_eq!(eq.preset, EqPreset::Custom);
        assert_eq!(
            eq.af_filter().split(',').next().unwrap(),
            "equalizer=f=31:t=q:w=1:g=12.0"
        );
        let low = eq
            .apply(EqCommand::SetBandGainHz {
                frequency_hz: 16000,
                db: -99.0,
            })
            .unwrap();
        assert_eq!(low.gains_db[9], GAIN_MIN_DB);
        let preamp = low.apply(EqCommand::SetPreampDb(99.0)).unwrap();
        assert_eq!(preamp.preamp_db, PREAMP_MAX_DB);
        let preamp_chain = preamp.af_filter();
        assert_eq!(
            preamp_chain.split(',').next_back().unwrap(),
            "volume=volume=12.0dB"
        );

        let base = AudioEq::default();
        assert_eq!(
            base.clone()
                .apply(EqCommand::SetBandGain {
                    index: 0,
                    db: f32::NAN
                })
                .unwrap_err(),
            AudioEqError::NonFinite { field: "band gain" }
        );
        assert_eq!(
            base.clone()
                .apply(EqCommand::SetPreampDb(f32::INFINITY))
                .unwrap_err(),
            AudioEqError::NonFinite { field: "preamp" }
        );
        assert_eq!(
            base.clone()
                .apply(EqCommand::SetBandGain {
                    index: BAND_COUNT,
                    db: 1.0
                })
                .unwrap_err(),
            AudioEqError::InvalidBand(BAND_COUNT)
        );
        assert_eq!(
            base.clone()
                .apply(EqCommand::SetBandGainHz {
                    frequency_hz: 440,
                    db: 1.0
                })
                .unwrap_err(),
            AudioEqError::InvalidFrequency(440)
        );
        assert!(base
            .clone()
            .apply(EqCommand::SetPresetText("loud".into()))
            .is_err());
    }

    #[test]
    fn raw_out_of_band_values_stay_safe_in_mappings_and_validate() {
        let mut raw = AudioEq::preset(EqPreset::Flat);
        raw.enabled = true;
        raw.gains_db[0] = f32::NAN;
        raw.gains_db[1] = 999.0;
        raw.preamp_db = f32::NEG_INFINITY;
        let chain = raw.af_filter();
        let parts: Vec<&str> = chain.split(',').collect();
        assert_eq!(parts[0], "equalizer=f=31:t=q:w=1:g=0.0");
        assert_eq!(parts[1], "equalizer=f=62:t=q:w=1:g=12.0");
        assert_eq!(parts[10], "volume=volume=0.0dB");
        assert_eq!(raw.to_native().bands[0].1, 0.0);
        assert_eq!(raw.to_native().preamp_db, 0.0);
        assert_eq!(
            raw.validate().unwrap_err(),
            AudioEqError::NonFinite { field: "band gain" }
        );
        raw.gains_db[0] = 0.0;
        raw.preamp_db = 0.0;
        assert_eq!(
            raw.validate().unwrap_err(),
            AudioEqError::OutOfRange {
                field: "band gain",
                value: 999.0,
                min: GAIN_MIN_DB,
                max: GAIN_MAX_DB,
            }
        );
    }

    #[test]
    fn custom_preset_format_round_trips_and_presets_are_pure() {
        let eq = AudioEq::preset(EqPreset::Jazz)
            .apply(EqCommand::SetPreampDb(-4.5))
            .unwrap();
        let text = eq.format_custom();
        assert_eq!(text.split(',').count(), BAND_COUNT);
        assert!(text.ends_with("|preamp=-4.5"));
        let (gains, preamp) = AudioEq::parse_custom(&text).unwrap();
        let back = eq.apply(EqCommand::SetCustom(text.clone())).unwrap();
        assert_eq!(back.gains_db, gains);
        assert_eq!(back.preamp_db, preamp);
        assert_eq!(back, eq);
        assert_eq!(back.preset, EqPreset::Custom);
        assert!(back.enabled);
        assert_eq!(back.format_custom(), text);

        let original = eq.clone();
        let mut changed = eq.clone();
        changed.apply_preset(EqPreset::Rock);
        assert_eq!(changed, AudioEq::preset(EqPreset::Rock));
        changed.reset();
        assert_eq!(changed, AudioEq::default());
        assert_eq!(eq, original, "apply must be pure");
    }

    #[test]
    fn invalid_custom_presets_are_rejected() {
        let good = AudioEq::default().format_custom();
        for text in [
            good.replace("31:0.0", "440:0.0"),
            good.replacen("31:0.0", "31:0.0,31:0.0", 1),
            good.replace("31:0.0", "31:13.0"),
            good.replace("31:0.0", "31:NaN"),
            good.replace("preamp=0.0", "preamp=99.0"),
            good.replace("preamp=0.0", "volume=0.0"),
            good.replace("|preamp=0.0", ""),
            good.replacen(",62:0.0", "", 1),
            good.replace("31:0.0", "31"),
        ] {
            assert!(AudioEq::parse_custom(&text).is_err(), "accepted {text:?}");
        }
        assert_eq!(
            AudioEq::parse_custom(&good.replace("31:0.0", "440:0.0")).unwrap_err(),
            AudioEqError::InvalidFrequency(440)
        );
        assert_eq!(
            AudioEq::parse_custom(&good.replace("31:0.0", "31:13.0")).unwrap_err(),
            AudioEqError::OutOfRange {
                field: "band gain",
                value: 13.0,
                min: GAIN_MIN_DB,
                max: GAIN_MAX_DB,
            }
        );
    }

    #[test]
    fn native_descriptor_is_normalized() {
        let eq = AudioEq::preset(EqPreset::Rock)
            .apply(EqCommand::SetPreampDb(-6.0))
            .unwrap();
        let native = eq.to_native();
        assert!(native.enabled);
        assert_eq!(native.preset, EqPreset::Custom);
        assert_eq!(native.bands[0], (31, 4.0));
        assert_eq!(native.bands[9], (16000, 3.0));
        assert_eq!(native.preamp_db, -6.0);
        assert!((native.preamp_gain - 0.5011872).abs() < 1e-5);
        assert!(native.supported, "native feeder has a biquad EQ stage");
        let mut dsp = AudioDsp::default();
        eq.apply_to_dsp(&mut dsp);
        assert!(dsp.enabled);
        assert_eq!(dsp.eq_bands_db[0], 4.0);
        assert_eq!(dsp.eq_bands_db[9], 3.0);
        assert_eq!(dsp.preamp_db, -6.0);
        let disabled = eq.apply(EqCommand::SetEnabled(false)).unwrap().to_native();
        assert!(!disabled.enabled);
        assert_eq!(disabled.bands, native.bands, "curve survives a toggle");
    }
}
