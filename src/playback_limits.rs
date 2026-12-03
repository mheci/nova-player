//! UI-, process- and network-free playback quality and bandwidth policy.
//!
//! This module only decides which advertised format belongs to a stream and
//! which launch options express that decision. It never opens a socket, spawns
//! yt-dlp/native, or reads a file: callers supply already-parsed `YtFormat`s and
//! an HLS [`MasterPlaylist`], then apply the returned arguments. Local sources
//! get no bandwidth limits because their bytes never cross a network.

use std::cmp::Ordering;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::hls::{MasterPlaylist, Variant};
use crate::ytdlp::YtFormat;

const MAX_HEIGHT: u32 = 16_384;
const MAX_RATE_BPS: u64 = 1_000_000_000;
const MAX_SPEED_BYTES: u64 = 1_000_000_000;
const MAX_BUFFER_SECS: f32 = 300.0;
const MAX_TOKEN_LEN: usize = 32;
const METERED_HEIGHT: u32 = 480;
const METERED_BPS: u64 = 800_000;
const CELLULAR_HEIGHT: u32 = 360;
const CELLULAR_BPS: u64 = 400_000;
#[cfg(test)]
const MIN_CACHE_BYTES: u64 = 1024 * 1024;
#[cfg(test)]
const MAX_CACHE_BYTES: u64 = 256 * 1024 * 1024;
#[cfg(test)]
const UNKNOWN_STREAM_BPS: u64 = 5_000_000;

/// How the target quality is chosen. A fixed height is a preference, not a
/// hard requirement: an unavailable height goes through the configured
/// [`Fallback`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum QualityMode {
    #[default]
    Auto,
    FixedHeight(u32),
}

impl QualityMode {
    pub fn height(self) -> Option<u32> {
        match self {
            Self::FixedHeight(height) => Some(height),
            Self::Auto => None,
        }
    }
}

impl fmt::Display for QualityMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::FixedHeight(height) => write!(f, "fixed {height}p"),
        }
    }
}

/// What to do when no candidate fits the effective limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Fallback {
    #[default]
    Lowest,
    Highest,
    Error,
}

/// Network context supplied by the caller (Windows does not need to be queried
/// here). Hints tighten limits; they never loosen them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct NetworkHints {
    pub metered: bool,
    pub cellular: bool,
    /// Maximum download speed in **bytes per second**; `None` means uncapped.
    /// This is the value yt-dlp receives as `--limit-rate`.
    pub max_download_bps: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Preset {
    Auto,
    DataSaver,
    Balanced,
    Best,
}

impl Preset {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "auto" => Some(Self::Auto),
            "data_saver" | "data-saver" | "datasaver" => Some(Self::DataSaver),
            "balanced" => Some(Self::Balanced),
            "best" => Some(Self::Best),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::DataSaver => "data_saver",
            Self::Balanced => "balanced",
            Self::Best => "best",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Auto",
            Self::DataSaver => "Data saver",
            Self::Balanced => "Balanced",
            Self::Best => "Best",
        }
    }
}

impl fmt::Display for Preset {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Persisted policy. Heights are pixels, bitrates are bits per second, the
/// download cap and cache sizes are bytes, and the buffer target is seconds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlaybackLimits {
    pub quality_mode: QualityMode,
    pub data_saver: bool,
    pub max_height: Option<u32>,
    pub max_bitrate_bps: Option<u64>,
    /// Video codec family, e.g. `h264`, `av01`, `vp9`; a soft preference.
    pub preferred_video_codec: Option<String>,
    /// BCP-47 language tag, e.g. `en` or `en-US`; used for HLS audio renditions.
    pub preferred_audio_language: Option<String>,
    pub buffer_target_secs: f32,
    pub fallback: Fallback,
    pub network: NetworkHints,
}

impl Default for PlaybackLimits {
    fn default() -> Self {
        Self::preset(Preset::Auto)
    }
}

impl PlaybackLimits {
    pub fn preset(preset: Preset) -> Self {
        let (data_saver, max_height, max_bitrate_bps, buffer_target_secs) = match preset {
            Preset::Auto => (false, None, None, 15.0),
            Preset::DataSaver => (true, Some(480), Some(800_000), 8.0),
            Preset::Balanced => (false, Some(1080), Some(5_000_000), 20.0),
            Preset::Best => (false, None, None, 30.0),
        };
        Self {
            quality_mode: QualityMode::Auto,
            data_saver,
            max_height,
            max_bitrate_bps,
            preferred_video_codec: None,
            preferred_audio_language: None,
            buffer_target_secs,
            fallback: Fallback::Lowest,
            network: NetworkHints::default(),
        }
    }

    /// Reject persisted values that could produce absurd selectors, cache
    /// allocations, or injected option text. No I/O and no process is involved.
    pub fn validate(&self) -> Result<(), String> {
        for (label, height) in [
            ("max_height", self.max_height),
            ("quality_mode.fixed_height", self.quality_mode.height()),
        ] {
            if height.is_some_and(|height| !(16..=MAX_HEIGHT).contains(&height)) {
                return Err(format!(
                    "invalid {label}: use a height between 16 and {MAX_HEIGHT}"
                ));
            }
        }
        if let (Some(fixed), Some(max)) = (self.quality_mode.height(), self.max_height) {
            if fixed > max {
                return Err("invalid quality_mode: fixed height exceeds max_height".into());
            }
        }
        if self
            .max_bitrate_bps
            .is_some_and(|rate| rate == 0 || rate > MAX_RATE_BPS)
        {
            return Err(format!(
                "invalid max_bitrate_bps: use a nonzero rate of at most {MAX_RATE_BPS}"
            ));
        }
        if self
            .network
            .max_download_bps
            .is_some_and(|rate| rate == 0 || rate > MAX_SPEED_BYTES)
        {
            return Err(format!(
                "invalid network.max_download_bps: use a nonzero speed of at most {MAX_SPEED_BYTES} bytes per second"
            ));
        }
        if !self.buffer_target_secs.is_finite()
            || !(0.0..=MAX_BUFFER_SECS).contains(&self.buffer_target_secs)
        {
            return Err(format!(
                "invalid buffer_target_secs: use a value between 0 and {MAX_BUFFER_SECS}"
            ));
        }
        if let Some(codec) = &self.preferred_video_codec {
            validate_token(codec, "preferred_video_codec")?;
        }
        if let Some(language) = &self.preferred_audio_language {
            validate_token(language, "preferred_audio_language")?;
        }
        Ok(())
    }

    /// Short, fixed-vocabulary summary safe for logs and UI rows. No URLs,
    /// paths, headers or credential-bearing values are included.
    pub fn display_label(&self) -> String {
        let mut parts = vec![self.quality_mode.to_string()];
        if self.data_saver {
            parts.push("data saver".to_owned());
        }
        if let Some(height) = self.max_height {
            parts.push(format!("≤{height}p"));
        }
        if let Some(rate) = self.max_bitrate_bps {
            parts.push(format!("≤{} kbps", rate / 1000));
        }
        if self.network.cellular {
            parts.push("cellular".to_owned());
        } else if self.network.metered {
            parts.push("metered".to_owned());
        }
        parts.join(" · ")
    }

    /// Effective limits for one source. Local files are deliberately returned
    /// unconstrained, even when a policy or network hint is set.
    fn effective(&self, source: &Path) -> Effective {
        if !crate::probe::classify_source(source).is_remote() {
            return Effective {
                max_height: None,
                max_bitrate_bps: None,
                data_saver: false,
                speed_bytes: None,
                local: true,
            };
        }
        let (network_height, network_bps) = if self.network.cellular {
            (Some(CELLULAR_HEIGHT), Some(CELLULAR_BPS))
        } else if self.network.metered {
            (Some(METERED_HEIGHT), Some(METERED_BPS))
        } else {
            (None, None)
        };
        let speed_bytes = self.network.max_download_bps;
        let speed_bps = speed_bytes.map(|bytes| bytes.saturating_mul(8));
        Effective {
            max_height: tighter(
                self.max_height.map(u64::from),
                network_height.map(u64::from),
            )
            .map(|height| height as u32),
            max_bitrate_bps: tighter(tighter(self.max_bitrate_bps, network_bps), speed_bps),
            data_saver: self.data_saver || self.network.metered || self.network.cellular,
            speed_bytes,
            local: false,
        }
    }

    /// Pick from yt-dlp formats only. `source` decides whether limits apply.
    pub fn choose_yt_format(&self, source: &Path, info: &crate::ytdlp::YtInfo) -> StreamSelection {
        self.select(source, &info.formats, None)
    }

    /// Pick from HLS variants only.
    pub fn choose_hls_variant(&self, source: &Path, master: &MasterPlaylist) -> StreamSelection {
        self.select(source, &[], Some(master))
    }

    /// Pick across both sources. yt-dlp formats and HLS variants share one
    /// ranking, so a cheaper HLS rendition can win under data saver while a
    /// taller yt-dlp format wins in quality mode. Ties prefer yt-dlp.
    pub fn choose_stream(
        &self,
        source: &Path,
        formats: &[YtFormat],
        master: Option<&MasterPlaylist>,
    ) -> StreamSelection {
        self.select(source, formats, master)
    }

    fn select(
        &self,
        source: &Path,
        formats: &[YtFormat],
        master: Option<&MasterPlaylist>,
    ) -> StreamSelection {
        let effective = self.effective(source);
        let mut candidates = yt_candidates(formats);
        if let Some(master) = master {
            candidates.extend(hls_candidates(
                master,
                self.preferred_audio_language.as_deref(),
            ));
        }
        if candidates.is_empty() {
            return StreamSelection::none("no yt-dlp formats or HLS variants were available");
        }

        let within: Vec<usize> = candidates
            .iter()
            .enumerate()
            .filter(|(_, candidate)| fits(candidate, &effective))
            .map(|(index, _)| index)
            .collect();
        let (mut pool, mut notes): (Vec<usize>, Vec<String>) = if within.is_empty() {
            (Vec::new(), Vec::new())
        } else {
            (within, Vec::new())
        };

        if let Some(codec) = self.preferred_video_codec.as_deref() {
            let preferred: Vec<usize> = pool
                .iter()
                .copied()
                .filter(|&index| {
                    candidates[index]
                        .video_codec
                        .is_some_and(|actual| codec_matches(codec, actual))
                })
                .collect();
            if !preferred.is_empty() {
                pool = preferred;
                notes.push(format!("preferred codec {codec}"));
            }
        }
        if let Some(language) = self.preferred_audio_language.as_deref() {
            let preferred: Vec<usize> = pool
                .iter()
                .copied()
                .filter(|&index| {
                    candidates[index]
                        .audio_language
                        .is_some_and(|actual| language_matches(language, Some(actual)))
                })
                .collect();
            if !preferred.is_empty() {
                pool = preferred;
                notes.push(format!("preferred language {language}"));
            }
        }

        let fixed = self.quality_mode.height();
        if let Some(height) = fixed {
            let exact: Vec<usize> = pool
                .iter()
                .copied()
                .filter(|&index| candidates[index].height == Some(height))
                .collect();
            if !exact.is_empty() {
                notes.push(format!("fixed {height}p"));
                return StreamSelection::from_candidate(
                    &candidates,
                    pick(&exact, &candidates, effective.data_saver),
                    SelectionOutcome::Matched,
                    notes,
                );
            }
            pool.clear();
        } else if !pool.is_empty() {
            notes.push(if effective.data_saver {
                "data saver: lowest bitrate within limits".to_owned()
            } else {
                "highest quality within limits".to_owned()
            });
            return StreamSelection::from_candidate(
                &candidates,
                pick(&pool, &candidates, effective.data_saver),
                SelectionOutcome::Matched,
                notes,
            );
        }

        match self.fallback {
            Fallback::Lowest => {
                notes.push("no match; lowest bitrate fallback".to_owned());
                let all: Vec<usize> = (0..candidates.len()).collect();
                StreamSelection::from_candidate(
                    &candidates,
                    pick(&all, &candidates, true),
                    SelectionOutcome::FallbackLowest,
                    notes,
                )
            }
            Fallback::Highest => {
                notes.push("no match; highest quality fallback".to_owned());
                let all: Vec<usize> = (0..candidates.len()).collect();
                StreamSelection::from_candidate(
                    &candidates,
                    pick(&all, &candidates, false),
                    SelectionOutcome::FallbackHighest,
                    notes,
                )
            }
            Fallback::Error => {
                notes.push("no playable format matched the limits".to_owned());
                StreamSelection::none(notes.join("; "))
            }
        }
    }

    /// Extra yt-dlp arguments. Only the speed limit is safe to inject here:
    /// an exact format ID chosen in the URL prompt always wins over policy.
    pub fn ytdlp_args(&self, source: &Path) -> Vec<String> {
        let effective = self.effective(source);
        effective
            .speed_bytes
            .map(|bytes| vec![format!("--limit-rate={bytes}")])
            .unwrap_or_default()
    }

    /// Default yt-dlp format selector when no exact prompt choice exists.
    /// Filters are numeric or validated tokens, never raw user text.
    pub fn ytdlp_format_selector(&self, source: &Path) -> Option<String> {
        let effective = self.effective(source);
        if effective.local {
            return None;
        }
        let mut filters = Vec::new();
        if let Some(height) = self.quality_mode.height() {
            filters.push(format!("height={height}"));
        } else if let Some(height) = effective.max_height {
            filters.push(format!("height<={height}"));
        }
        if let Some(rate) = effective.max_bitrate_bps {
            filters.push(format!("tbr<={}", rate / 1000));
        }
        if let Some(codec) = &self.preferred_video_codec {
            filters.push(format!("vcodec^={codec}"));
        }
        Some(if filters.is_empty() {
            "best[acodec!=none][vcodec!=none]/best".to_owned()
        } else {
            format!("best[{}]", filters.join("]["))
        })
    }

    // shortcut: option-string mapping is test-only; native playback never consumes it.
    #[cfg(test)]
    /// native launch options as `(name, value)` pairs, without the leading `--`.
    /// Cache sizing follows the effective bitrate/speed cap and buffer target.
    pub fn options(&self, source: &Path) -> Vec<(String, String)> {
        let effective = self.effective(source);
        if effective.local {
            return Vec::new();
        }
        let mut options = Vec::new();
        if self.buffer_target_secs > 0.0 {
            let bps = effective
                .max_bitrate_bps
                .or_else(|| effective.speed_bytes.map(|bytes| bytes.saturating_mul(8)))
                .unwrap_or(UNKNOWN_STREAM_BPS);
            let bytes = (bps as f64 * self.buffer_target_secs as f64 / 8.0).ceil() as u64;
            options.push(("cache".to_owned(), "yes".to_owned()));
            options.push(("cache-secs".to_owned(), self.buffer_target_secs.to_string()));
            options.push((
                "demuxer-max-bytes".to_owned(),
                bytes.clamp(MIN_CACHE_BYTES, MAX_CACHE_BYTES).to_string(),
            ));
        }
        if let Some(language) = &self.preferred_audio_language {
            options.push(("alang".to_owned(), language.clone()));
        }
        if let Some(codec) = &self.preferred_video_codec {
            options.push(("vc".to_owned(), codec.clone()));
        }
        options
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Effective {
    max_height: Option<u32>,
    max_bitrate_bps: Option<u64>,
    data_saver: bool,
    speed_bytes: Option<u64>,
    local: bool,
}

fn tighter(first: Option<u64>, second: Option<u64>) -> Option<u64> {
    match (first, second) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (Some(a), None) | (None, Some(a)) => Some(a),
        (None, None) => None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamSource {
    YtDlp,
    Hls,
}

impl StreamSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::YtDlp => "yt-dlp",
            Self::Hls => "hls",
        }
    }
}

impl fmt::Display for StreamSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelectionOutcome {
    Matched,
    FallbackLowest,
    FallbackHighest,
    NoMatch,
}

/// Where a selection came from and why. `reason` uses a fixed vocabulary (plus
/// already-validated codec/language tags), so it is safe to log or display.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamSelection {
    pub source: Option<StreamSource>,
    /// Index into the yt-dlp format list (or the HLS variant list).
    pub index: Option<usize>,
    pub outcome: SelectionOutcome,
    pub reason: String,
}

impl StreamSelection {
    fn none(reason: impl Into<String>) -> Self {
        Self {
            source: None,
            index: None,
            outcome: SelectionOutcome::NoMatch,
            reason: reason.into(),
        }
    }

    fn from_candidate(
        candidates: &[Candidate<'_>],
        index: usize,
        outcome: SelectionOutcome,
        notes: Vec<String>,
    ) -> Self {
        let candidate = candidates[index];
        let mut reason = notes;
        reason.push(format!("{} candidate", candidate.source));
        Self {
            source: Some(candidate.source),
            index: Some(candidate.source_index),
            outcome,
            reason: reason.join("; "),
        }
    }

    pub fn yt_format<'a>(&self, formats: &'a [YtFormat]) -> Option<&'a YtFormat> {
        match (self.source, self.index) {
            (Some(StreamSource::YtDlp), Some(index)) => formats.get(index),
            _ => None,
        }
    }

    pub fn hls_variant<'a>(&self, master: &'a MasterPlaylist) -> Option<&'a Variant> {
        match (self.source, self.index) {
            (Some(StreamSource::Hls), Some(index)) => master.variants.get(index),
            _ => None,
        }
    }
}

#[derive(Clone, Copy)]
struct Candidate<'a> {
    source: StreamSource,
    /// Index within this source's own list, for callers to resolve the choice.
    source_index: usize,
    height: Option<u32>,
    bitrate_bps: Option<u64>,
    video_codec: Option<&'a str>,
    audio_language: Option<&'a str>,
}

impl Candidate<'_> {
    fn cost(&self) -> u64 {
        self.bitrate_bps.unwrap_or(0)
    }

    fn rank(&self, data_saver: bool) -> (u64, u64) {
        let height = self.height.unwrap_or(0) as u64;
        if data_saver {
            (self.cost(), height)
        } else {
            (height, self.cost())
        }
    }
}

fn fits(candidate: &Candidate<'_>, effective: &Effective) -> bool {
    effective
        .max_height
        .is_none_or(|height| candidate.height.is_none_or(|actual| actual <= height))
        && effective
            .max_bitrate_bps
            .is_none_or(|rate| candidate.bitrate_bps.is_none_or(|actual| actual <= rate))
}

/// Winner by rank; equal ranks prefer yt-dlp, then document order.
fn pick(pool: &[usize], candidates: &[Candidate<'_>], data_saver: bool) -> usize {
    pool.iter()
        .copied()
        .reduce(|best, index| {
            let order = if data_saver {
                candidates[index]
                    .rank(true)
                    .cmp(&candidates[best].rank(true))
            } else {
                candidates[best]
                    .rank(false)
                    .cmp(&candidates[index].rank(false))
            };
            let earlier = candidates[index].source == candidates[best].source
                && candidates[index].source_index < candidates[best].source_index;
            if order == Ordering::Less
                || (order == Ordering::Equal
                    && (candidates[index].source == StreamSource::YtDlp
                        && candidates[best].source == StreamSource::Hls
                        || earlier))
            {
                index
            } else {
                best
            }
        })
        .expect("non-empty pool")
}

fn yt_candidates(formats: &[YtFormat]) -> Vec<Candidate<'_>> {
    let video: Vec<_> = formats
        .iter()
        .enumerate()
        .filter(|(_, format)| format.has_video)
        .collect();
    let pool = if video.is_empty() {
        formats
            .iter()
            .enumerate()
            .filter(|(_, format)| format.has_audio)
            .collect()
    } else {
        video
    };
    pool.into_iter()
        .map(|(index, format)| Candidate {
            source: StreamSource::YtDlp,
            source_index: index,
            height: format.height,
            bitrate_bps: format.tbr.and_then(|tbr| {
                (tbr.is_finite() && tbr >= 0.0).then(|| (tbr * 1000.0).ceil() as u64)
            }),
            video_codec: format.has_video.then_some(format.vcodec.as_str()),
            audio_language: None,
        })
        .collect()
}

fn hls_candidates<'a>(
    master: &'a MasterPlaylist,
    preferred_language: Option<&str>,
) -> Vec<Candidate<'a>> {
    let audio = master.audio_renditions();
    master
        .variants
        .iter()
        .enumerate()
        .map(|(index, variant)| {
            let rendition = variant
                .audio_group
                .as_deref()
                .and_then(|group| {
                    audio.iter().find(|rendition| {
                        rendition.group_id == group
                            && preferred_language.is_some_and(|language| {
                                language_matches(language, rendition.language.as_deref())
                            })
                    })
                })
                .or_else(|| {
                    variant.audio_group.as_deref().and_then(|group| {
                        audio
                            .iter()
                            .find(|rendition| rendition.group_id == group && rendition.default)
                    })
                });
            Candidate {
                source: StreamSource::Hls,
                source_index: index,
                height: variant.resolution.map(|resolution| resolution.height),
                bitrate_bps: Some(variant.bandwidth_cost()),
                video_codec: variant
                    .codecs
                    .as_deref()
                    .and_then(|codecs| codecs.split(',').next()),
                audio_language: rendition.and_then(|rendition| rendition.language.as_deref()),
            }
        })
        .collect()
}

fn fits_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_TOKEN_LEN
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_'))
}

fn validate_token(value: &str, field: &str) -> Result<(), String> {
    if fits_token(value) {
        Ok(())
    } else {
        Err(format!(
            "invalid {field}: use at most {MAX_TOKEN_LEN} ASCII letters, digits, '.', '-' or '_'"
        ))
    }
}

fn codec_family(codec: &str) -> &str {
    let lower = codec.to_ascii_lowercase();
    if lower.starts_with("avc1") || lower.starts_with("avc3") || lower == "h264" {
        "h264"
    } else if lower.starts_with("hev1") || lower.starts_with("hvc1") || lower == "h265" {
        "h265"
    } else if lower.starts_with("av01") || lower == "av1" {
        "av1"
    } else if lower.starts_with("vp09") || lower == "vp9" {
        "vp9"
    } else {
        codec
    }
}

fn codec_matches(preferred: &str, actual: &str) -> bool {
    let family = codec_family(preferred);
    let actual = codec_family(actual);
    actual.eq_ignore_ascii_case(family)
        || actual
            .to_ascii_lowercase()
            .starts_with(&family.to_ascii_lowercase())
}

fn language_matches(preferred: &str, actual: Option<&str>) -> bool {
    actual.is_some_and(|actual| {
        actual.eq_ignore_ascii_case(preferred)
            || actual
                .split('-')
                .next()
                .is_some_and(|base| base.eq_ignore_ascii_case(preferred))
            || preferred
                .split('-')
                .next()
                .is_some_and(|base| base.eq_ignore_ascii_case(actual))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hls::parse_master;
    use crate::ytdlp::YtFormat;
    use std::path::Path;

    const URL: &str = "https://example.test/master.m3u8";
    const LOCAL: &str = r"C:\media\movie.mkv";

    fn format(id: &str, height: Option<u32>, tbr_kbps: f64, vcodec: &str) -> YtFormat {
        YtFormat {
            format_id: id.to_owned(),
            height,
            width: height.map(|height| height * 16 / 9),
            vcodec: vcodec.to_owned(),
            acodec: "aac".to_owned(),
            ext: "mp4".to_owned(),
            protocol: "https".to_owned(),
            filesize: None,
            filesize_is_estimate: false,
            is_audio_only: false,
            has_video: height.is_some(),
            has_audio: true,
            url: format!("https://media.example.test/{id}.mp4"),
            http_headers: None,
            tbr: Some(tbr_kbps),
            fps: Some(30.0),
        }
    }

    fn formats() -> Vec<YtFormat> {
        vec![
            format("high", Some(1080), 4000.0, "h264"),
            format("mid", Some(720), 3000.0, "h264"),
            format("av1", Some(720), 2500.0, "av01.0"),
            format("low", Some(360), 400.0, "vp9"),
        ]
    }

    fn master() -> MasterPlaylist {
        parse_master(
            r#"#EXTM3U
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="English",LANGUAGE="en",DEFAULT=YES,URI="en.m3u8"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="aac",NAME="French",LANGUAGE="fr",URI="fr.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=4500000,RESOLUTION=1920x1080,CODECS="avc1.64001f,mp4a.40.2",AUDIO="aac"
high.m3u8
#EXT-X-STREAM-INF:BANDWIDTH=200000,RESOLUTION=640x360,CODECS="vp09.00,vorbis",AUDIO="aac"
low.m3u8
"#,
            URL,
        )
        .unwrap()
    }

    fn pick_format(limits: &PlaybackLimits, source: &Path, formats: &[YtFormat]) -> String {
        let selection = limits.choose_stream(source, formats, None);
        selection
            .yt_format(formats)
            .expect("expected a yt-dlp format")
            .format_id
            .clone()
    }

    #[test]
    fn presets_are_distinct_and_round_trip() {
        let auto = PlaybackLimits::preset(Preset::Auto);
        assert_eq!(auto.max_height, None);
        assert!(!auto.data_saver);
        assert_eq!(auto.fallback, Fallback::Lowest);
        let saver = PlaybackLimits::preset(Preset::DataSaver);
        assert!(saver.data_saver);
        assert_eq!(saver.max_height, Some(480));
        let balanced = PlaybackLimits::preset(Preset::Balanced);
        assert_eq!(balanced.max_height, Some(1080));
        assert_eq!(balanced.max_bitrate_bps, Some(5_000_000));
        let best = PlaybackLimits::preset(Preset::Best);
        assert_eq!(best.max_height, None);
        assert!(best.buffer_target_secs > balanced.buffer_target_secs);

        assert_eq!(Preset::parse(" data-saver "), Some(Preset::DataSaver));
        assert_eq!(Preset::parse("balanced"), Some(Preset::Balanced));
        assert_eq!(Preset::parse("nope"), None);
        assert_eq!(Preset::DataSaver.as_str(), "data_saver");
        assert_eq!(Preset::Best.to_string(), "Best");

        let json = serde_json::to_string(&balanced).unwrap();
        assert_eq!(
            serde_json::from_str::<PlaybackLimits>(&json).unwrap(),
            balanced
        );
        let old: PlaybackLimits = serde_json::from_str("{}").unwrap();
        assert_eq!(old, PlaybackLimits::default());
        old.validate().unwrap();
    }

    #[test]
    fn validation_rejects_unsafe_or_absurd_values() {
        PlaybackLimits::default().validate().unwrap();
        let mut limits = PlaybackLimits::preset(Preset::Balanced);
        limits.max_height = Some(0);
        assert!(limits.validate().is_err());
        limits.max_height = Some(MAX_HEIGHT + 1);
        assert!(limits.validate().is_err());
        limits.max_height = None;
        limits.quality_mode = QualityMode::FixedHeight(720);
        limits.max_height = Some(480);
        assert!(limits.validate().is_err());
        limits.max_height = None;
        assert!(limits.validate().is_ok());

        limits.max_bitrate_bps = Some(0);
        assert!(limits.validate().is_err());
        limits.max_bitrate_bps = None;
        limits.network.max_download_bps = Some(MAX_RATE_BPS + 1);
        assert!(limits.validate().is_err());
        limits.network.max_download_bps = None;

        limits.buffer_target_secs = f32::NAN;
        assert!(limits.validate().is_err());
        limits.buffer_target_secs = -1.0;
        assert!(limits.validate().is_err());
        limits.buffer_target_secs = 10.0;

        limits.preferred_video_codec = Some("h264; calc.exe".into());
        assert!(limits.validate().is_err());
        limits.preferred_video_codec = Some("av01.0".into());
        assert!(limits.validate().is_ok());
        limits.preferred_audio_language = Some("en US".into());
        assert!(limits.validate().is_err());
        limits.preferred_audio_language = Some("en-US".into());
        limits.validate().unwrap();
    }

    #[test]
    fn auto_selection_honors_height_bitrate_codec_and_language() {
        let formats = formats();
        let mut limits = PlaybackLimits::preset(Preset::Balanced);
        assert_eq!(pick_format(&limits, Path::new(URL), &formats), "high");
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.outcome, SelectionOutcome::Matched);
        assert!(selection.reason.contains("highest quality"));

        limits.max_height = Some(720);
        assert_eq!(pick_format(&limits, Path::new(URL), &formats), "mid");
        limits.max_bitrate_bps = Some(2_000_000);
        assert_eq!(pick_format(&limits, Path::new(URL), &formats), "low");

        let mut limits = PlaybackLimits::preset(Preset::Auto);
        limits.preferred_video_codec = Some("av01".into());
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.yt_format(&formats).unwrap().format_id, "av1");
        assert!(selection.reason.contains("preferred codec av01"));

        let master = master();
        let mut limits = PlaybackLimits::preset(Preset::Auto);
        limits.preferred_audio_language = Some("en-US".into());
        let selection = limits.choose_hls_variant(Path::new(URL), &master);
        assert_eq!(selection.source, Some(StreamSource::Hls));
        assert_eq!(selection.hls_variant(&master).unwrap().bandwidth, 4_500_000);
        assert!(selection.reason.contains("preferred language en-US"));

        limits.preferred_audio_language = Some("fr".into());
        let selection = limits.choose_hls_variant(Path::new(URL), &master);
        assert!(selection.reason.contains("preferred language fr"));
        // language preference is soft: yt-dlp formats carry no language tag.
    }

    #[test]
    fn fixed_height_data_saver_and_fallbacks() {
        let formats = formats();
        let mut limits = PlaybackLimits::preset(Preset::Auto);
        limits.quality_mode = QualityMode::FixedHeight(720);
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.yt_format(&formats).unwrap().format_id, "mid");
        assert_eq!(selection.outcome, SelectionOutcome::Matched);
        assert!(selection.reason.contains("fixed 720p"));

        limits.quality_mode = QualityMode::FixedHeight(1440);
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.outcome, SelectionOutcome::FallbackLowest);
        assert_eq!(selection.yt_format(&formats).unwrap().format_id, "low");

        limits.fallback = Fallback::Highest;
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.outcome, SelectionOutcome::FallbackHighest);
        assert_eq!(selection.yt_format(&formats).unwrap().format_id, "high");

        limits.fallback = Fallback::Error;
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.outcome, SelectionOutcome::NoMatch);
        assert!(selection.index.is_none());
        assert!(selection.yt_format(&formats).is_none());
        assert!(selection.reason.contains("no playable format"));

        let empty: Vec<YtFormat> = Vec::new();
        let selection = limits.choose_stream(Path::new(URL), &empty, None);
        assert_eq!(selection.outcome, SelectionOutcome::NoMatch);
        assert!(selection.reason.contains("no yt-dlp formats"));

        let mut saver = PlaybackLimits::preset(Preset::DataSaver);
        saver.max_height = Some(720);
        assert_eq!(pick_format(&saver, Path::new(URL), &formats), "low");
    }

    #[test]
    fn metered_cellular_speed_and_local_sources() {
        let formats = formats();
        let mut limits = PlaybackLimits::preset(Preset::Best);
        assert_eq!(pick_format(&limits, Path::new(URL), &formats), "high");

        limits.network.metered = true;
        let selection = limits.choose_stream(Path::new(URL), &formats, None);
        assert_eq!(selection.yt_format(&formats).unwrap().format_id, "low");
        assert!(selection.reason.contains("lowest bitrate"));
        assert!(limits.display_label().contains("metered"));

        limits.network.metered = false;
        limits.network.cellular = true;
        assert_eq!(pick_format(&limits, Path::new(URL), &formats), "low");
        assert!(limits.display_label().contains("cellular"));

        limits.network.cellular = false;
        // 60 kB/s is 480 kbps: only the 360p format fits.
        limits.network.max_download_bps = Some(60_000);
        assert_eq!(pick_format(&limits, Path::new(URL), &formats), "low");
        assert_eq!(limits.ytdlp_args(Path::new(URL)), ["--limit-rate=60000"]);

        // A local file crosses no network: no caps, no args, no cache options.
        assert_eq!(pick_format(&limits, Path::new(LOCAL), &formats), "high");
        assert!(limits.ytdlp_args(Path::new(LOCAL)).is_empty());
        assert!(limits.options(Path::new(LOCAL)).is_empty());
        assert!(limits.ytdlp_format_selector(Path::new(LOCAL)).is_none());
    }

    #[test]
    fn maps_to_safe_ytdlp_args_and_options() {
        let mut limits = PlaybackLimits::preset(Preset::Balanced);
        limits.quality_mode = QualityMode::FixedHeight(720);
        limits.max_bitrate_bps = Some(2_000_000);
        limits.preferred_video_codec = Some("av01".into());
        limits.preferred_audio_language = Some("fr".into());
        limits.buffer_target_secs = 10.0;
        limits.network.max_download_bps = Some(100_000);
        limits.validate().unwrap();

        assert_eq!(limits.ytdlp_args(Path::new(URL)), ["--limit-rate=100000"]);
        let selector = limits.ytdlp_format_selector(Path::new(URL)).unwrap();
        assert_eq!(selector, "best[height=720][tbr<=800][vcodec^=av01]");
        assert!(!selector.contains(' '));

        let options = limits.options(Path::new(URL));
        assert!(options.contains(&("cache".to_owned(), "yes".to_owned())));
        assert!(options.contains(&("cache-secs".to_owned(), "10".to_owned())));
        assert!(options.contains(&("alang".to_owned(), "fr".to_owned())));
        assert!(options.contains(&("vc".to_owned(), "av01".to_owned())));
        let cache = options
            .iter()
            .find(|(name, _)| name == "demuxer-max-bytes")
            .map(|(_, value)| value.parse::<u64>().unwrap())
            .unwrap();
        // 1 MB/s * 10 s is below the 1 MiB floor, which wins.
        assert_eq!(cache, MIN_CACHE_BYTES);
        for (name, value) in options {
            assert!(!name.is_empty() && !value.is_empty());
            assert!(!name.chars().any(char::is_control));
            assert!(!value.chars().any(char::is_control));
        }

        let uncapped = PlaybackLimits::preset(Preset::Best);
        assert_eq!(
            uncapped.ytdlp_format_selector(Path::new(URL)).as_deref(),
            Some("best[acodec!=none][vcodec!=none]/best")
        );
        assert!(uncapped.ytdlp_args(Path::new(URL)).is_empty());
    }

    #[test]
    fn hls_and_yt_dlp_candidates_share_one_ranking() {
        let formats = formats();
        let master = master();
        let limits = PlaybackLimits::preset(Preset::Balanced);
        let selection = limits.choose_stream(Path::new(URL), &formats, Some(&master));
        assert_eq!(selection.source, Some(StreamSource::Hls));
        assert_eq!(selection.hls_variant(&master).unwrap().bandwidth, 4_500_000);

        let mut capped = limits.clone();
        capped.max_height = Some(720);
        let selection = capped.choose_stream(Path::new(URL), &formats, Some(&master));
        assert_eq!(selection.source, Some(StreamSource::YtDlp));
        assert_eq!(selection.yt_format(&formats).unwrap().format_id, "mid");

        let saver = PlaybackLimits::preset(Preset::DataSaver);
        let selection = saver.choose_stream(Path::new(URL), &formats, Some(&master));
        assert_eq!(selection.source, Some(StreamSource::Hls));
        assert_eq!(selection.hls_variant(&master).unwrap().bandwidth, 200_000);

        // HLS-only and yt-dlp-only wrappers keep their own index spaces.
        assert_eq!(
            saver
                .choose_yt_format(
                    Path::new(URL),
                    &crate::ytdlp::YtInfo {
                        formats: formats.clone(),
                        ..crate::ytdlp::YtInfo::default()
                    }
                )
                .yt_format(&formats)
                .unwrap()
                .format_id,
            "low"
        );
        assert!(selection.yt_format(&formats).is_none());
    }
}
