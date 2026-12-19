//! UI-free audio processing / normalization model.
//!
//! One validated configuration drives both backends: it maps to native audio
//! properties and to plain values the native engine can consume. The caller
//! decides how to deliver them (IPC `set_property`, launch options or engine
//! fields); this module never touches GPUI, settings files, devices or playback.
//!
//! native owns ReplayGain tag reading, so the native side gets one precomputed
//! gain (preamp plus the fallback gain when tags are absent, plus the user
//! boost) because the native engine has no tag reader.

#[cfg(test)]
use std::collections::BTreeMap;
use std::fmt;

use nova_app_engine::AudioDsp;
use serde::{Deserialize, Serialize};

use crate::audio_device::sanitize_name;

/// Bounds for the preamp and absent-tag fallback gains (dB).
pub const PREAMP_MIN_DB: f32 = -20.0;
pub const PREAMP_MAX_DB: f32 = 20.0;
pub const FALLBACK_MIN_DB: f32 = -20.0;
pub const FALLBACK_MAX_DB: f32 = 12.0;
/// User boost never exceeds +12 dB (about 398% linear amplitude).
pub const BOOST_MAX_DB: f32 = 12.0;
pub const MIN_SAMPLE_RATE: u32 = 8_000;
pub const MAX_SAMPLE_RATE: u32 = 192_000;
pub const MAX_CROSSFADE_SECS: f32 = 10.0;
const MAX_LABEL_CHARS: usize = 64;
const MIN_GAIN_DB: f32 = PREAMP_MIN_DB + BOOST_MAX_DB;
const MAX_GAIN_DB: f32 = PREAMP_MAX_DB + BOOST_MAX_DB;

#[derive(Debug, Clone, PartialEq)]
pub enum AudioProcessingError {
    InvalidChoice {
        field: &'static str,
        value: String,
    },
    NonFinite {
        field: &'static str,
    },
    OutOfRange {
        field: &'static str,
        value: f32,
        min: f32,
        max: f32,
    },
    InvalidSampleRate(u32),
}

impl fmt::Display for AudioProcessingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidChoice { field, value } => write!(f, "invalid {field}: {value:?}"),
            Self::NonFinite { field } => write!(f, "{field} must be finite"),
            Self::OutOfRange {
                field,
                value,
                min,
                max,
            } => write!(f, "{field} {value} is outside {min}..={max}"),
            Self::InvalidSampleRate(hz) => write!(
                f,
                "sample rate {hz} Hz is outside {MIN_SAMPLE_RATE}..={MAX_SAMPLE_RATE}"
            ),
        }
    }
}

impl std::error::Error for AudioProcessingError {}

/// `no` / `track` / `album` as native's `replaygain` expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReplayGainMode {
    #[default]
    Off,
    Track,
    Album,
}

impl ReplayGainMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "no",
            Self::Track => "track",
            Self::Album => "album",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Track => "Track",
            Self::Album => "Album",
        }
    }

    pub fn parse(value: &str) -> Result<Self, AudioProcessingError> {
        let clean = sanitize_label(value).to_ascii_lowercase();
        match clean.as_str() {
            "" | "no" | "off" | "none" | "disabled" => Ok(Self::Off),
            "track" => Ok(Self::Track),
            "album" => Ok(Self::Album),
            _ => Err(AudioProcessingError::InvalidChoice {
                field: "replay gain mode",
                value: clean,
            }),
        }
    }
}

impl fmt::Display for ReplayGainMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

impl std::str::FromStr for ReplayGainMode {
    type Err = AudioProcessingError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// `auto` keeps the source layout; the other choices downmix.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ChannelPolicy {
    Stereo,
    Mono,
    #[default]
    Passthrough,
}

impl ChannelPolicy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stereo => "stereo",
            Self::Mono => "mono",
            Self::Passthrough => "auto",
        }
    }

    /// Native channel count: 0 means "keep the engine default" (passthrough).
    pub fn native_channels(self) -> u16 {
        match self {
            Self::Stereo => 2,
            Self::Mono => 1,
            Self::Passthrough => 0,
        }
    }

    pub fn is_passthrough(self) -> bool {
        self == Self::Passthrough
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Stereo => "Stereo",
            Self::Mono => "Mono",
            Self::Passthrough => "Passthrough",
        }
    }

    pub fn parse(value: &str) -> Result<Self, AudioProcessingError> {
        let clean = sanitize_label(value).to_ascii_lowercase();
        match clean.as_str() {
            "stereo" | "2" => Ok(Self::Stereo),
            "mono" | "1" => Ok(Self::Mono),
            "passthrough" | "auto" | "source" | "0" => Ok(Self::Passthrough),
            _ => Err(AudioProcessingError::InvalidChoice {
                field: "channel layout",
                value: clean,
            }),
        }
    }
}

impl fmt::Display for ChannelPolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// `0` is native's "keep source/device rate"; a fixed rate is bounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SampleRatePolicy {
    #[default]
    Auto,
    Fixed(u32),
}

impl SampleRatePolicy {
    pub fn parse(value: &str) -> Result<Self, AudioProcessingError> {
        let clean = sanitize_label(value).to_ascii_lowercase();
        match clean.as_str() {
            "" | "auto" | "source" | "passthrough" | "0" => Ok(Self::Auto),
            _ => clean.parse::<u32>().map(Self::Fixed).map_err(|_| {
                AudioProcessingError::InvalidChoice {
                    field: "sample rate",
                    value: clean,
                }
            }),
        }
    }

    pub fn as_str(self) -> String {
        match self {
            Self::Auto => "0".into(),
            Self::Fixed(hz) => hz.to_string(),
        }
    }

    /// Native rate: 0 means "keep the engine default", as with native's `0`.
    pub fn native_rate(self) -> u32 {
        match self {
            Self::Auto => 0,
            Self::Fixed(hz) if (MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&hz) => hz,
            Self::Fixed(_) => 0,
        }
    }

    pub fn is_passthrough(self) -> bool {
        self == Self::Auto
    }

    pub fn validate(self) -> Result<(), AudioProcessingError> {
        match self {
            Self::Fixed(hz) if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&hz) => {
                Err(AudioProcessingError::InvalidSampleRate(hz))
            }
            _ => Ok(()),
        }
    }

    pub fn label(self) -> String {
        match self {
            Self::Auto => "Auto".into(),
            Self::Fixed(hz) => format!("{hz} Hz"),
        }
    }
}

impl fmt::Display for SampleRatePolicy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    Off,
    #[default]
    Normal,
    Night,
    Boost,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Normal => "normal",
            Self::Night => "night",
            Self::Boost => "boost",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => "Off",
            Self::Normal => "Normal",
            Self::Night => "Night",
            Self::Boost => "Boost",
        }
    }

    pub fn parse(value: &str) -> Result<Self, AudioProcessingError> {
        let clean = sanitize_label(value).to_ascii_lowercase();
        match clean.as_str() {
            "off" => Ok(Self::Off),
            "normal" | "default" => Ok(Self::Normal),
            "night" => Ok(Self::Night),
            "boost" => Ok(Self::Boost),
            _ => Err(AudioProcessingError::InvalidChoice {
                field: "audio preset",
                value: clean,
            }),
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
pub struct AudioProcessing {
    #[serde(default = "default_replay_gain")]
    pub replay_gain: ReplayGainMode,
    /// dB added to the computed ReplayGain value (or its fallback).
    pub preamp_db: f32,
    /// native's clipping prevention: soft-limit peaks instead of hard clipping.
    #[serde(default = "default_clipping")]
    pub clipping_prevention: bool,
    /// Gain used when ReplayGain is on but the file has no tags.
    #[serde(default = "default_fallback_db")]
    pub fallback_db: f32,
    /// User boost ceiling in dB; never above [`BOOST_MAX_DB`].
    pub boost_db: f32,
    pub channels: ChannelPolicy,
    pub sample_rate: SampleRatePolicy,
    #[serde(default = "default_gapless")]
    pub gapless: bool,
    /// Native-side transition overlap in seconds; bounded to [`MAX_CROSSFADE_SECS`].
    pub crossfade_secs: f32,
}

impl Default for AudioProcessing {
    fn default() -> Self {
        Self::preset(Preset::Normal)
    }
}

// A partial saved object must still mean the documented Normal preset, not an
// Off-like mix of type defaults that happens to pass validation.
fn default_replay_gain() -> ReplayGainMode {
    ReplayGainMode::Track
}

fn default_clipping() -> bool {
    true
}

fn default_fallback_db() -> f32 {
    -6.0
}

fn default_gapless() -> bool {
    true
}

/// Plain values the native engine can consume. No engine field or settings
/// schema changes are implied: these are handoff values. The current engine
/// hardcodes two channels at 48 kHz, so `channels`/`sample_rate` are currently
/// advisory until the decoder uses them.
#[derive(Debug, Clone, PartialEq)]
pub struct NativeAudio {
    /// Linear volume after the mute-safe clamp (0..=1; zero when muted).
    pub volume: f32,
    /// Preamp plus fallback (when tags are absent) plus boost, in dB.
    pub gain_db: f32,
    /// 1 = mono, 2 = stereo, 0 = keep the source layout.
    pub channels: u16,
    /// Bounded Hz value, or 0 to keep the engine default.
    pub sample_rate: u32,
    pub limiter: bool,
    pub gapless: bool,
    pub crossfade_secs: f32,
}

impl AudioProcessing {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn preset(preset: Preset) -> Self {
        let mut audio = Self {
            replay_gain: ReplayGainMode::Off,
            preamp_db: 0.0,
            clipping_prevention: false,
            fallback_db: 0.0,
            boost_db: 0.0,
            channels: ChannelPolicy::Passthrough,
            sample_rate: SampleRatePolicy::Auto,
            gapless: false,
            crossfade_secs: 0.0,
        };
        match preset {
            Preset::Off => {}
            Preset::Normal => {
                audio.replay_gain = ReplayGainMode::Track;
                audio.clipping_prevention = true;
                audio.fallback_db = -6.0;
                audio.gapless = true;
            }
            Preset::Night => {
                audio.replay_gain = ReplayGainMode::Track;
                audio.preamp_db = -6.0;
                audio.clipping_prevention = true;
                audio.fallback_db = -10.0;
                audio.gapless = true;
            }
            Preset::Boost => {
                audio.replay_gain = ReplayGainMode::Album;
                audio.preamp_db = 3.0;
                audio.clipping_prevention = true;
                audio.fallback_db = -6.0;
                audio.boost_db = BOOST_MAX_DB;
                audio.channels = ChannelPolicy::Stereo;
                audio.gapless = true;
                audio.crossfade_secs = 0.25;
            }
        }
        audio
    }

    pub fn apply_preset(&mut self, preset: Preset) {
        *self = Self::preset(preset);
    }

    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn validate(&self) -> Result<(), AudioProcessingError> {
        range(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB, "preamp")?;
        range(
            self.fallback_db,
            FALLBACK_MIN_DB,
            FALLBACK_MAX_DB,
            "fallback gain",
        )?;
        range(self.boost_db, 0.0, BOOST_MAX_DB, "boost")?;
        range(self.crossfade_secs, 0.0, MAX_CROSSFADE_SECS, "crossfade")?;
        self.sample_rate.validate()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// All audio properties, ordered by option name with no duplicates.
    pub fn options(&self) -> Vec<(&'static str, String)> {
        self.mapped_options().into_iter().collect()
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// Insert these properties into an existing option table. Existing keys are
    /// overwritten once, so the result stays deduped.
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
        let crossfade = normalize(self.crossfade_secs, 0.0, MAX_CROSSFADE_SECS);
        // native has no crossfade length; `weak` keeps transitions smooth when
        // stream formats differ, and precise overlap stays native-side.
        let gapless = if !self.gapless {
            "no"
        } else if crossfade > 0.0 {
            "weak"
        } else {
            "yes"
        };
        let mut options = BTreeMap::new();
        options.insert("audio-channels", self.channels.as_str().to_owned());
        options.insert("audio-samplerate", self.sample_rate.as_str());
        options.insert("gapless-audio", gapless.to_owned());
        options.insert("replaygain", self.replay_gain.as_str().to_owned());
        options.insert(
            "replaygain-clip",
            yes_no(self.clipping_prevention).to_owned(),
        );
        options.insert(
            "replaygain-fallback",
            fmt_db(normalize(
                self.fallback_db,
                FALLBACK_MIN_DB,
                FALLBACK_MAX_DB,
            )),
        );
        options.insert(
            "replaygain-preamp",
            fmt_db(normalize(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB)),
        );
        options.insert("volume-max", fmt_db(self.volume_max_percent()));
        options
    }

    /// native's `volume-max` is a percentage ceiling (100..1000).
    #[cfg(test)]
    fn volume_max_percent(&self) -> f32 {
        let boost = normalize(self.boost_db, 0.0, BOOST_MAX_DB);
        (100.0 * 10.0_f32.powf(boost / 20.0)).clamp(100.0, 1000.0)
    }

    /// Effective gain for the native engine, which has no ReplayGain tags.
    /// Without tags the fallback replaces the tag gain; the preamp always adds.
    pub fn effective_gain_db(&self, tags_present: bool) -> f32 {
        if self.replay_gain == ReplayGainMode::Off {
            return normalize(self.boost_db, 0.0, BOOST_MAX_DB);
        }
        let preamp = normalize(self.preamp_db, PREAMP_MIN_DB, PREAMP_MAX_DB);
        let fallback = if tags_present {
            0.0
        } else {
            normalize(self.fallback_db, FALLBACK_MIN_DB, FALLBACK_MAX_DB)
        };
        (preamp + fallback + normalize(self.boost_db, 0.0, BOOST_MAX_DB))
            .clamp(MIN_GAIN_DB, MAX_GAIN_DB)
    }

    /// Native handoff values. Muting always wins: volume becomes zero so no
    /// gain or boost can make a muted player audible.
    pub fn to_native(&self, volume: f32, muted: bool, tags_present: bool) -> NativeAudio {
        NativeAudio {
            volume: clamp_volume(volume, muted),
            gain_db: self.effective_gain_db(tags_present),
            channels: self.channels.native_channels(),
            sample_rate: self.sample_rate.native_rate(),
            limiter: self.clipping_prevention,
            gapless: self.gapless,
            crossfade_secs: normalize(self.crossfade_secs, 0.0, MAX_CROSSFADE_SECS),
        }
    }

    /// Copy normalization gain and clipping prevention into the native
    /// feeder's DSP config. The engine has no ReplayGain tag reader, so the
    /// absent-tag fallback is used.
    pub fn apply_to_dsp(&self, dsp: &mut AudioDsp, volume: f32) {
        let native = self.to_native(volume, false, false);
        dsp.gain_db = native.gain_db;
        dsp.limiter = native.limiter;
    }

    /// Short, sanitized, profile-independent label (no device names).
    pub fn display_label(&self) -> String {
        let rate = self.sample_rate.label();
        let boost = format!("{:+.0} dB", normalize(self.boost_db, 0.0, BOOST_MAX_DB));
        sanitize_label(&format!(
            "{} / {} / {} / {}",
            self.replay_gain.label(),
            self.channels.label(),
            rate,
            boost
        ))
    }

    /// Pure transition: never mutates `self`; invalid commands return `Err`.
    pub fn apply(&self, command: AudioCommand) -> Result<Self, AudioProcessingError> {
        let mut next = self.clone();
        match command {
            AudioCommand::SetReplayGain(mode) => next.replay_gain = mode,
            AudioCommand::SetReplayGainText(text) => {
                next.replay_gain = ReplayGainMode::parse(&text)?
            }
            AudioCommand::SetPreampDb(db) => {
                next.preamp_db = finite(db, PREAMP_MIN_DB, PREAMP_MAX_DB, "preamp")?;
            }
            AudioCommand::SetFallbackDb(db) => {
                next.fallback_db = finite(db, FALLBACK_MIN_DB, FALLBACK_MAX_DB, "fallback gain")?;
            }
            AudioCommand::SetBoostDb(db) => {
                next.boost_db = finite(db, 0.0, BOOST_MAX_DB, "boost")?;
            }
            AudioCommand::SetClipping(on) => next.clipping_prevention = on,
            AudioCommand::ToggleClipping => next.clipping_prevention = !self.clipping_prevention,
            AudioCommand::SetChannels(channels) => next.channels = channels,
            AudioCommand::SetChannelsText(text) => next.channels = ChannelPolicy::parse(&text)?,
            AudioCommand::SetSampleRate(rate) => {
                rate.validate()?;
                next.sample_rate = rate;
            }
            AudioCommand::SetSampleRateHz(0) => next.sample_rate = SampleRatePolicy::Auto,
            AudioCommand::SetSampleRateHz(hz) => {
                next.sample_rate = SampleRatePolicy::Fixed(hz);
                next.sample_rate.validate()?;
            }
            AudioCommand::SetGapless(on) => next.gapless = on,
            AudioCommand::ToggleGapless => next.gapless = !self.gapless,
            AudioCommand::SetCrossfadeSecs(secs) => {
                next.crossfade_secs = finite(secs, 0.0, MAX_CROSSFADE_SECS, "crossfade")?;
            }
            AudioCommand::ApplyPreset(preset) => next = Self::preset(preset),
            AudioCommand::Reset => next = Self::default(),
        }
        Ok(next)
    }
}

/// Muted, non-finite and out-of-range inputs all land on a safe linear volume.
pub fn clamp_volume(volume: f32, muted: bool) -> f32 {
    if muted || !volume.is_finite() {
        0.0
    } else {
        volume.clamp(0.0, 1.0)
    }
}

/// Drop control/bidi characters, collapse whitespace and cap display length.
fn sanitize_label(raw: &str) -> String {
    sanitize_name(raw).chars().take(MAX_LABEL_CHARS).collect()
}

#[cfg(test)]
fn yes_no(on: bool) -> &'static str {
    if on {
        "yes"
    } else {
        "no"
    }
}

fn finite(
    value: f32,
    min: f32,
    max: f32,
    field: &'static str,
) -> Result<f32, AudioProcessingError> {
    if !value.is_finite() {
        return Err(AudioProcessingError::NonFinite { field });
    }
    Ok(value.clamp(min, max))
}

fn range(value: f32, min: f32, max: f32, field: &'static str) -> Result<(), AudioProcessingError> {
    if !value.is_finite() {
        return Err(AudioProcessingError::NonFinite { field });
    }
    if !(min..=max).contains(&value) {
        return Err(AudioProcessingError::OutOfRange {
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
        value.clamp(min, max)
    } else {
        0.0
    }
}

#[cfg(test)]
fn fmt_db(value: f32) -> String {
    format!("{value:.1}")
}

#[derive(Debug, Clone, PartialEq)]
pub enum AudioCommand {
    SetReplayGain(ReplayGainMode),
    SetReplayGainText(String),
    SetPreampDb(f32),
    SetFallbackDb(f32),
    SetBoostDb(f32),
    SetClipping(bool),
    ToggleClipping,
    SetChannels(ChannelPolicy),
    SetChannelsText(String),
    SetSampleRate(SampleRatePolicy),
    SetSampleRateHz(u32),
    SetGapless(bool),
    ToggleGapless,
    SetCrossfadeSecs(f32),
    ApplyPreset(Preset),
    Reset,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn options(audio: &AudioProcessing) -> Vec<(&'static str, String)> {
        audio.options()
    }

    fn option<'a>(opts: &'a [(&'static str, String)], key: &str) -> &'a str {
        opts.iter()
            .find(|(name, _)| *name == key)
            .map(|(_, value)| value.as_str())
            .unwrap_or_else(|| panic!("missing option {key}"))
    }

    #[test]
    fn defaults_match_normal_preset() {
        let audio = AudioProcessing::default();
        assert_eq!(audio, AudioProcessing::preset(Preset::Normal));
        assert_eq!(audio.replay_gain, ReplayGainMode::Track);
        assert!(audio.clipping_prevention);
        assert_eq!(audio.fallback_db, -6.0);
        assert!(audio.sample_rate.is_passthrough());
        audio.validate().unwrap();
    }

    #[test]
    fn every_native_property_maps_once_in_stable_order() {
        let opts = options(&AudioProcessing::default());
        assert_eq!(
            opts,
            vec![
                ("audio-channels", "auto".into()),
                ("audio-samplerate", "0".into()),
                ("gapless-audio", "yes".into()),
                ("replaygain", "track".into()),
                ("replaygain-clip", "yes".into()),
                ("replaygain-fallback", "-6.0".into()),
                ("replaygain-preamp", "0.0".into()),
                ("volume-max", "100.0".into()),
            ]
        );
        let keys: Vec<_> = opts.iter().map(|(name, _)| *name).collect();
        let unique: std::collections::BTreeSet<_> = keys.iter().copied().collect();
        assert_eq!(keys.len(), unique.len());
        assert_eq!(AudioProcessing::default().args().len(), opts.len());
    }

    #[test]
    fn replay_gain_modes_map_to_native() {
        for (mode, native, label) in [
            (ReplayGainMode::Off, "no", "Off"),
            (ReplayGainMode::Track, "track", "Track"),
            (ReplayGainMode::Album, "album", "Album"),
        ] {
            let audio = AudioProcessing::default()
                .apply(AudioCommand::SetReplayGain(mode))
                .unwrap();
            assert_eq!(option(&options(&audio), "replaygain"), native);
            assert_eq!(mode.label(), label);
            assert_eq!(ReplayGainMode::parse(native).unwrap(), mode);
        }
        assert_eq!(ReplayGainMode::parse("off").unwrap(), ReplayGainMode::Off);
        assert_eq!(
            "album".parse::<ReplayGainMode>().unwrap(),
            ReplayGainMode::Album
        );
    }

    #[test]
    fn db_values_map_and_clamp() {
        let audio = AudioProcessing::default()
            .apply(AudioCommand::SetPreampDb(99.0))
            .unwrap()
            .apply(AudioCommand::SetFallbackDb(-99.0))
            .unwrap();
        let opts = options(&audio);
        assert_eq!(option(&opts, "replaygain-preamp"), "20.0");
        assert_eq!(option(&opts, "replaygain-fallback"), "-20.0");
        let audio = audio
            .apply(AudioCommand::SetPreampDb(-99.0))
            .unwrap()
            .apply(AudioCommand::SetFallbackDb(99.0))
            .unwrap();
        let opts = options(&audio);
        assert_eq!(option(&opts, "replaygain-preamp"), "-20.0");
        assert_eq!(option(&opts, "replaygain-fallback"), "12.0");

        // Raw out-of-band values (e.g. from older JSON) stay safe in mappings.
        let raw = AudioProcessing {
            preamp_db: f32::NAN,
            fallback_db: f32::INFINITY,
            ..Default::default()
        };
        let opts = options(&raw);
        assert_eq!(option(&opts, "replaygain-preamp"), "0.0");
        assert_eq!(option(&opts, "replaygain-fallback"), "0.0");
    }

    #[test]
    fn boost_maps_to_a_bounded_volume_max_ceiling() {
        let base = AudioProcessing::default();
        assert_eq!(option(&options(&base), "volume-max"), "100.0");
        let boosted = base.apply(AudioCommand::SetBoostDb(BOOST_MAX_DB)).unwrap();
        let percent = option(&options(&boosted), "volume-max")
            .parse::<f32>()
            .unwrap();
        assert!((percent - 398.1).abs() < 0.1);
        assert!((100.0..=1000.0).contains(&percent));
        let over = base.apply(AudioCommand::SetBoostDb(99.0)).unwrap();
        assert_eq!(
            option(&options(&over), "volume-max"),
            option(&options(&boosted), "volume-max")
        );
        let mut raw = base.clone();
        raw.boost_db = f32::NAN;
        assert_eq!(option(&options(&raw), "volume-max"), "100.0");
    }

    #[test]
    fn channel_policies_and_passthrough_rules() {
        for (policy, expected, native_channels, passthrough) in [
            (ChannelPolicy::Stereo, "stereo", 2, false),
            (ChannelPolicy::Mono, "mono", 1, false),
            (ChannelPolicy::Passthrough, "auto", 0, true),
        ] {
            let audio = AudioProcessing::default()
                .apply(AudioCommand::SetChannels(policy))
                .unwrap();
            assert_eq!(option(&options(&audio), "audio-channels"), expected);
            let native_settings = audio.to_native(1.0, false, true);
            assert_eq!(native_settings.channels, native_channels);
            assert_eq!(policy.is_passthrough(), passthrough);
        }
        // Passthrough plus Auto rate forces no downmix and no resample.
        let passthrough = AudioProcessing::preset(Preset::Off)
            .apply(AudioCommand::SetChannelsText("source".into()))
            .unwrap();
        let native = passthrough.to_native(1.0, false, false);
        assert_eq!(native.channels, 0);
        assert_eq!(native.sample_rate, 0);
        assert_eq!(
            ChannelPolicy::parse("weird").unwrap_err().to_string(),
            "invalid channel layout: \"weird\""
        );
    }

    #[test]
    fn sample_rate_policy_maps_and_validates() {
        let audio = AudioProcessing::default()
            .apply(AudioCommand::SetSampleRateHz(48_000))
            .unwrap();
        assert_eq!(option(&options(&audio), "audio-samplerate"), "48000");
        assert_eq!(audio.to_native(1.0, false, true).sample_rate, 48_000);
        assert_eq!(
            SampleRatePolicy::parse("96khz").unwrap_err().to_string(),
            "invalid sample rate: \"96khz\""
        );
        assert_eq!(
            SampleRatePolicy::parse("0").unwrap(),
            SampleRatePolicy::Auto
        );
        let audio = audio.apply(AudioCommand::SetSampleRateHz(0)).unwrap();
        assert_eq!(option(&options(&audio), "audio-samplerate"), "0");
        assert_eq!(
            SampleRatePolicy::Fixed(u32::MAX).validate().unwrap_err(),
            AudioProcessingError::InvalidSampleRate(u32::MAX)
        );
        assert!(AudioProcessing::default()
            .apply(AudioCommand::SetSampleRate(SampleRatePolicy::Fixed(7_999)))
            .is_err());
        // A raw invalid rate stays safe in mappings and native handoff.
        let raw = AudioProcessing {
            sample_rate: SampleRatePolicy::Fixed(300_000),
            ..Default::default()
        };
        assert_eq!(option(&options(&raw), "audio-samplerate"), "300000");
        assert_eq!(raw.to_native(1.0, false, true).sample_rate, 0);
    }

    #[test]
    fn gapless_and_crossfade_map_within_bounds() {
        let audio = AudioProcessing::default()
            .apply(AudioCommand::SetCrossfadeSecs(0.25))
            .unwrap();
        assert_eq!(option(&options(&audio), "gapless-audio"), "weak");
        assert_eq!(audio.to_native(1.0, false, true).crossfade_secs, 0.25);
        let off = audio.apply(AudioCommand::SetGapless(false)).unwrap();
        assert_eq!(option(&options(&off), "gapless-audio"), "no");
        let clamped = off
            .apply(AudioCommand::SetCrossfadeSecs(99.0))
            .unwrap()
            .apply(AudioCommand::SetGapless(true))
            .unwrap();
        assert_eq!(option(&options(&clamped), "gapless-audio"), "weak");
        assert_eq!(
            clamped.to_native(1.0, false, true).crossfade_secs,
            MAX_CROSSFADE_SECS
        );
        let raw = AudioProcessing {
            crossfade_secs: f32::NAN,
            ..Default::default()
        };
        assert_eq!(option(&options(&raw), "gapless-audio"), "yes");
        assert_eq!(raw.to_native(1.0, false, true).crossfade_secs, 0.0);
    }

    #[test]
    fn applying_to_an_existing_option_table_dedupes_and_preserves_unrelated_keys() {
        let audio = AudioProcessing::preset(Preset::Boost);
        let mut table = BTreeMap::new();
        table.insert("volume".to_owned(), "50".to_owned());
        table.insert("replaygain".to_owned(), "stale".to_owned());
        table.insert("audio-channels".to_owned(), "stale".to_owned());
        audio.apply_to_options(&mut table);

        assert_eq!(table["volume"], "50");
        assert_eq!(table["replaygain"], "album");
        assert_eq!(table["audio-channels"], "stereo");
        assert_eq!(table.len(), 9, "8 audio keys plus the untouched volume key");
        let keys: Vec<_> = table.keys().cloned().collect();
        let mut sorted = keys.clone();
        sorted.sort();
        assert_eq!(keys, sorted, "BTreeMap order is stable");
        let args = audio.args();
        assert_eq!(args[0], "--audio-channels=stereo");
        assert_eq!(args[7], "--volume-max=398.1");
        assert_eq!(args.len(), options(&audio).len());
    }

    #[test]
    fn presets_and_reset_are_valid_and_pure() {
        let normal = AudioProcessing::preset(Preset::Normal);
        let night = AudioProcessing::preset(Preset::Night);
        let boost = AudioProcessing::preset(Preset::Boost);
        let off = AudioProcessing::preset(Preset::Off);
        for preset in [normal.clone(), night.clone(), boost.clone(), off.clone()] {
            preset.validate().unwrap();
            assert_eq!(preset.options().len(), 8);
        }
        assert_eq!(off.replay_gain, ReplayGainMode::Off);
        assert!(!off.clipping_prevention);
        assert_eq!(night.preamp_db, -6.0);
        assert_eq!(boost.boost_db, BOOST_MAX_DB);
        assert_eq!(boost.crossfade_secs, 0.25);

        let mut audio = boost.clone();
        audio.apply_preset(Preset::Off);
        assert_eq!(audio, off);
        audio.apply_preset(Preset::Night);
        assert_eq!(audio, night);
        audio.reset();
        assert_eq!(audio, normal);
        assert_eq!(
            boost,
            AudioProcessing::preset(Preset::Boost),
            "apply must be pure"
        );

        for (text, preset) in [
            ("off", Preset::Off),
            ("normal", Preset::Normal),
            ("night", Preset::Night),
            ("boost", Preset::Boost),
        ] {
            assert_eq!(Preset::parse(text).unwrap(), preset);
            assert_eq!(preset.to_string(), text);
        }
        assert!(Preset::parse("nope").is_err());
    }

    #[test]
    fn invalid_values_are_typed_errors() {
        let base = AudioProcessing::default();
        assert_eq!(
            base.apply(AudioCommand::SetPreampDb(f32::NAN)).unwrap_err(),
            AudioProcessingError::NonFinite { field: "preamp" }
        );
        assert!(base.apply(AudioCommand::SetBoostDb(f32::INFINITY)).is_err());
        assert!(base
            .apply(AudioCommand::SetCrossfadeSecs(f32::NEG_INFINITY))
            .is_err());
        assert!(base
            .apply(AudioCommand::SetReplayGainText("loud".into()))
            .is_err());
        assert!(matches!(
            base.apply(AudioCommand::SetReplayGainText("loud".into()))
                .unwrap_err(),
            AudioProcessingError::InvalidChoice { .. }
        ));

        let mut raw = base.clone();
        raw.boost_db = 99.0;
        assert_eq!(
            raw.validate().unwrap_err(),
            AudioProcessingError::OutOfRange {
                field: "boost",
                value: 99.0,
                min: 0.0,
                max: BOOST_MAX_DB
            }
        );
        raw = base.clone();
        raw.crossfade_secs = 99.0;
        assert!(matches!(
            raw.validate().unwrap_err(),
            AudioProcessingError::OutOfRange {
                field: "crossfade",
                ..
            }
        ));
        raw = base.clone();
        raw.preamp_db = f32::NAN;
        assert!(matches!(
            raw.validate().unwrap_err(),
            AudioProcessingError::NonFinite { .. }
        ));
        assert!(!AudioProcessingError::InvalidSampleRate(1)
            .to_string()
            .is_empty());
    }

    #[test]
    fn absent_tag_fallback_and_mute_safe_clamping() {
        let audio = AudioProcessing::default()
            .apply(AudioCommand::SetBoostDb(6.0))
            .unwrap();
        assert_eq!(audio.effective_gain_db(false), 0.0 - 6.0 + 6.0);
        assert_eq!(audio.effective_gain_db(true), 6.0);
        assert_eq!(audio.to_native(1.0, false, false).gain_db, 0.0);

        let off = audio
            .apply(AudioCommand::SetReplayGain(ReplayGainMode::Off))
            .unwrap();
        assert_eq!(off.effective_gain_db(false), 6.0);
        assert_eq!(off.effective_gain_db(true), 6.0);

        let native = audio.to_native(2.0, false, true);
        assert_eq!(native.volume, 1.0);
        let muted = audio.to_native(1.0, true, true);
        assert_eq!(muted.volume, 0.0);
        assert_eq!(clamp_volume(f32::NAN, false), 0.0);
        assert_eq!(clamp_volume(-1.0, false), 0.0);
        assert_eq!(clamp_volume(0.5, false), 0.5);
        assert_eq!(clamp_volume(1.0, true), 0.0);

        let mut dsp = AudioDsp::default();
        AudioProcessing::default().apply_to_dsp(&mut dsp, 1.0);
        assert_eq!(dsp.gain_db, -6.0, "absent-tag fallback reaches the DSP");
        assert!(dsp.limiter, "clipping prevention becomes the peak limiter");
    }

    #[test]
    fn display_labels_are_bounded_and_profile_independent() {
        let audio = AudioProcessing::preset(Preset::Boost);
        let label = audio.display_label();
        assert!(!label.chars().any(char::is_control));
        assert!(label.chars().count() <= MAX_LABEL_CHARS);
        assert!(!label.contains("Boost"));
        assert!(label.contains("Album"));
        assert!(label.contains("Stereo"));

        let dirty = format!("\u{202e}Tr\u{7f}ack\u{2066} {}", "x".repeat(200));
        let clean = sanitize_label(&dirty);
        assert!(!clean.chars().any(char::is_control));
        assert!(!clean.contains('\u{202e}'));
        assert!(clean.chars().count() <= MAX_LABEL_CHARS);
        assert!(ReplayGainMode::parse(&dirty).is_err());
        assert_eq!(
            ReplayGainMode::parse("\u{202e}Tr\u{7f}ack\u{2066}").unwrap(),
            ReplayGainMode::Track
        );
    }
}
