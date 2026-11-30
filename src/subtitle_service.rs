//! UI-free subtitle service: sidecar planning, selection, bounded loading,
//! caching, delay state and style descriptors.
//!
//! `plan` and `load` are standalone so workers can run discovery on the UI
//! thread and read/parse files off-thread. `SubtitleService` owns the mutable
//! state (selection, cache, delay, saved choices) and mirrors
//! [`crate::track_model`] toggle/cycle semantics for sidecar ids.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::SystemTime;

use crate::ass::AssStyle;
use crate::settings::Settings;
use crate::subs::{self, Subtitles};
use crate::subtitle_search::{self, SubtitleCandidate as Found, SubtitleFormat, TextEncoding};
use crate::subtitle_style::{AssOverride, StyleError, SubtitleStyle, MAX_FONT_SIZE, MIN_FONT_SIZE};
use crate::track_model::SubtitleChoice;

/// Parsed cues retained per path+fingerprint.
pub const DEFAULT_CACHE_CAPACITY: usize = 8;
/// Delay is clamped to +/- ten minutes so a stray input cannot hide all cues.
pub const MAX_DELAY_SECS: f64 = 600.0;

/// A discovered sidecar with the file fingerprint needed to detect staleness.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Stable id, suitable for `track_model::ExternalSubtitle`/`SubtitleChoice`.
    pub id: String,
    pub path: PathBuf,
    pub language: Option<String>,
    pub format: SubtitleFormat,
    pub forced: bool,
    pub sdh: bool,
    pub encoding: TextEncoding,
    pub modified: SystemTime,
    pub size: u64,
}

impl Candidate {
    fn from_found(found: Found) -> Option<Self> {
        let meta = fs::metadata(&found.path).ok()?;
        if !meta.is_file() {
            return None;
        }
        Some(Self {
            id: found.path.to_string_lossy().into_owned(),
            path: found.path,
            language: found.language,
            format: found.format,
            forced: found.forced,
            sdh: found.sdh,
            encoding: found.encoding,
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.len(),
        })
    }

    /// True when the file was replaced, resized or removed since discovery.
    pub fn is_stale(&self) -> bool {
        match fs::metadata(&self.path) {
            Ok(meta) => {
                !meta.is_file()
                    || meta.len() != self.size
                    || meta.modified().map_or(true, |time| time != self.modified)
            }
            Err(_) => true,
        }
    }

    fn cache_key(&self) -> CacheKey {
        CacheKey {
            path: self.path.clone(),
            modified: self.modified,
            size: self.size,
        }
    }
}

/// Loaded cues plus the candidate they came from.
#[derive(Debug, Clone)]
pub struct Subtitle {
    pub candidate: Candidate,
    pub subtitles: Subtitles,
}

impl Subtitle {
    /// Cue at playback time `t`, shifted by a delay in seconds.
    pub fn active(&self, t: f64, delay_secs: f64) -> Option<&str> {
        self.subtitles.active(t - delay_secs)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LoadError {
    Cancelled,
    Missing(PathBuf),
    Stale(PathBuf),
    Unsupported(PathBuf, SubtitleFormat),
    /// Sanitized reason from the bounded decoder or the cue parser.
    Invalid(PathBuf, String),
}

impl fmt::Display for LoadError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Cancelled => f.write_str("subtitle load cancelled"),
            Self::Missing(path) => write!(f, "{}: subtitle is missing", path.display()),
            Self::Stale(path) => {
                write!(f, "{}: subtitle changed since discovery", path.display())
            }
            Self::Unsupported(path, format) => write!(
                f,
                "{}: .{} sidecars need the styled-ASS backend",
                path.display(),
                format.extension()
            ),
            Self::Invalid(path, reason) => write!(f, "{path}: {reason}", path = path.display()),
        }
    }
}

impl std::error::Error for LoadError {}

/// Cooperative cancellation for worker-side loads.
#[derive(Debug, Clone, Default)]
pub struct CancellationToken(Arc<AtomicBool>);

impl CancellationToken {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Release);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Acquire)
    }
}

/// Saved selection biases. An empty language list leaves discovery order alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectionPreferences {
    /// Normalized language codes in priority order, e.g. `["eng", "fra"]`.
    pub languages: Vec<String>,
    pub prefer_forced: bool,
    pub prefer_sdh: bool,
    pub format: Option<SubtitleFormat>,
}

impl SelectionPreferences {
    /// Read the persisted preferences: `preferred_subtitle_language` (or mpv
    /// `slang`), plus optional `sub-forced-only`, `sub-prefer-sdh` and the first
    /// usable `sub-auto-exts` entry from the saved mpv table.
    pub fn from(settings: &Settings) -> Self {
        let raw = if settings.preferred_subtitle_language.trim().is_empty() {
            settings
                .mpv
                .get("slang")
                .map(String::as_str)
                .unwrap_or_default()
        } else {
            settings.preferred_subtitle_language.as_str()
        };
        let mut languages: Vec<String> = raw
            .split(|ch: char| ch == ',' || ch == ';' || ch.is_whitespace())
            .filter_map(|token| subtitle_search::parse_name(token).language)
            .collect();
        languages.dedup();
        Self {
            languages,
            prefer_forced: mpv_bool(settings, "sub-forced-only").unwrap_or(false),
            prefer_sdh: mpv_bool(settings, "sub-prefer-sdh").unwrap_or(false),
            format: settings.mpv.get("sub-auto-exts").and_then(|value| {
                value
                    .split(',')
                    .find_map(|ext| match ext.trim().to_ascii_lowercase().as_str() {
                        "srt" => Some(SubtitleFormat::Srt),
                        "ass" | "ssa" => Some(SubtitleFormat::Ass),
                        "vtt" => Some(SubtitleFormat::Vtt),
                        _ => None,
                    })
            }),
        }
    }

    fn rank(&self, candidate: &Candidate) -> (usize, u8, u8, u8) {
        let language = self
            .languages
            .iter()
            .position(|code| Some(code.as_str()) == candidate.language.as_deref())
            .unwrap_or(self.languages.len());
        let forced = u8::from(!(self.prefer_forced && candidate.forced));
        let sdh = u8::from(!(self.prefer_sdh && candidate.sdh));
        let format = u8::from(self.format != Some(candidate.format));
        (language, forced, sdh, format)
    }
}

fn mpv_bool(settings: &Settings, key: &str) -> Option<bool> {
    settings
        .mpv
        .get(key)
        .and_then(|value| match value.trim().to_ascii_lowercase().as_str() {
            "yes" | "true" | "1" | "on" => Some(true),
            "no" | "false" | "0" | "off" => Some(false),
            _ => None,
        })
}

/// Discover sidecars for a just-opened media file. No global state, no I/O
/// beyond metadata and the bounded encoding prefix used by `subtitle_search`.
pub fn plan(media: &Path, settings: &Settings) -> Vec<Candidate> {
    if !settings.subtitles
        || mpv_bool(settings, "sid") == Some(false)
        || mpv_bool(settings, "sub-visibility") == Some(false)
        || settings
            .mpv
            .get("sub-auto")
            .is_some_and(|value| value.trim().eq_ignore_ascii_case("no"))
    {
        return Vec::new();
    }
    subtitle_search::discover(media)
        .into_iter()
        .filter_map(Candidate::from_found)
        .collect()
}

/// Sort best first: language order, forced, SDH, format, then discovery order.
pub fn rank(mut candidates: Vec<Candidate>, prefs: &SelectionPreferences) -> Vec<Candidate> {
    candidates.sort_by_key(|candidate| prefs.rank(candidate));
    candidates
}

/// Restore a still-valid saved choice, otherwise take the best candidate.
pub fn select(candidates: &[Candidate], saved: Option<&SubtitleChoice>) -> SubtitleChoice {
    if let Some(SubtitleChoice::External(id)) = saved {
        if candidates.iter().any(|candidate| &candidate.id == id) {
            return SubtitleChoice::External(id.clone());
        }
    }
    candidates
        .first()
        .map(|candidate| SubtitleChoice::External(candidate.id.clone()))
        .unwrap_or_default()
}

/// Load a sidecar with cooperative cancellation.
pub fn load_with(candidate: &Candidate, token: &CancellationToken) -> Result<Subtitle, LoadError> {
    load_inner(candidate, Some(token))
}

/// Worker-friendly load without cancellation.
pub fn load(candidate: &Candidate) -> Result<Subtitle, LoadError> {
    load_inner(candidate, None)
}

fn load_inner(
    candidate: &Candidate,
    token: Option<&CancellationToken>,
) -> Result<Subtitle, LoadError> {
    if token.is_some_and(CancellationToken::is_cancelled) {
        return Err(LoadError::Cancelled);
    }
    if candidate.format == SubtitleFormat::Ass {
        // subs.rs has no ASS dialogue parser; never render script lines as text.
        return Err(LoadError::Unsupported(
            candidate.path.clone(),
            candidate.format,
        ));
    }
    if !candidate.path.is_file() {
        return Err(LoadError::Missing(candidate.path.clone()));
    }
    if candidate.is_stale() {
        return Err(LoadError::Stale(candidate.path.clone()));
    }
    // Only a bounded, validated prefix is decoded; binary/oversized/UTF-32
    // files and overlong lines fail here with sanitized messages.
    // shortcut: cues beyond the sniff prefix are not parsed; use a streaming
    // reader if full-length sidecars are ever required.
    let decoded = subtitle_search::decode_prefix(&candidate.path)
        .map_err(|reason| LoadError::Invalid(candidate.path.clone(), reason))?;
    if decoded.encoding != candidate.encoding {
        return Err(LoadError::Invalid(
            candidate.path.clone(),
            "encoding changed since discovery".to_owned(),
        ));
    }
    if token.is_some_and(CancellationToken::is_cancelled) {
        return Err(LoadError::Cancelled);
    }
    let subtitles = subs::from_text(&candidate.path, &decoded.text)
        .map_err(|reason| LoadError::Invalid(candidate.path.clone(), reason))?;
    Ok(Subtitle {
        candidate: candidate.clone(),
        subtitles,
    })
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    modified: SystemTime,
    size: u64,
}

/// Bounded LRU of parsed cues keyed by path + file fingerprint.
#[derive(Debug)]
pub struct SubtitleCache {
    entries: HashMap<CacheKey, Subtitles>,
    order: VecDeque<CacheKey>,
    capacity: usize,
}

impl Default for SubtitleCache {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_CACHE_CAPACITY)
    }
}

impl SubtitleCache {
    pub fn with_capacity(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn get(&mut self, key: &CacheKey) -> Option<Subtitles> {
        let value = self.entries.get(key)?.clone();
        if let Some(index) = self.order.iter().position(|entry| entry == key) {
            let key = self.order.remove(index).expect("position just found");
            self.order.push_back(key);
        }
        Some(value)
    }

    fn insert(&mut self, key: CacheKey, value: Subtitles) {
        if let Some(index) = self.order.iter().position(|entry| entry == &key) {
            self.order.remove(index);
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

/// Clamped subtitle delay in seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Delay(f64);

impl Delay {
    pub fn seconds(&self) -> f64 {
        self.0
    }

    pub fn set(&mut self, seconds: f64) -> f64 {
        self.0 = clamp(seconds);
        self.0
    }

    pub fn add(&mut self, delta: f64) -> f64 {
        self.set(self.0 + delta)
    }

    pub fn reset(&mut self) {
        self.0 = 0.0;
    }
}

fn clamp(seconds: f64) -> f64 {
    if seconds.is_finite() {
        seconds.clamp(-MAX_DELAY_SECS, MAX_DELAY_SECS)
    } else {
        0.0
    }
}

/// Plain-data style for both backends: ASS descriptor plus the mpv override mode.
#[derive(Debug, Clone, PartialEq)]
pub struct StyleDescriptor {
    pub ass: AssStyle,
    pub ass_override: AssOverride,
}

impl StyleDescriptor {
    pub fn ass_override_str(&self) -> &'static str {
        self.ass_override.as_str()
    }
}

/// All mutable sidecar state for one playback session.
#[derive(Debug)]
pub struct SubtitleService {
    settings: Settings,
    prefs: SelectionPreferences,
    style: SubtitleStyle,
    ass_override: AssOverride,
    candidates: Vec<Candidate>,
    selected: SubtitleChoice,
    previous: Option<SubtitleChoice>,
    saved: HashMap<String, SubtitleChoice>,
    current_key: Option<String>,
    cache: SubtitleCache,
    delay: Delay,
}

impl SubtitleService {
    pub fn new(settings: &Settings) -> Self {
        let mut style = SubtitleStyle::default();
        if settings.subtitle_scale.is_finite() && settings.subtitle_scale > 0.0 {
            style.font_size =
                (style.font_size * settings.subtitle_scale).clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        }
        let ass_override = settings
            .mpv
            .get("sub-ass-override")
            .and_then(|value| AssOverride::parse(value))
            .unwrap_or(style.ass_override);
        Self {
            settings: settings.clone(),
            prefs: SelectionPreferences::from(settings),
            style,
            ass_override,
            candidates: Vec::new(),
            selected: SubtitleChoice::Off,
            previous: None,
            saved: HashMap::new(),
            current_key: None,
            cache: SubtitleCache::default(),
            delay: Delay::default(),
        }
    }

    /// Search sidecars after a media open, restore that file's saved choice and
    /// reset the delay. Returns the number of usable candidates.
    pub fn open_media(&mut self, media: &Path, key: &str) -> usize {
        if let Some(previous_key) = self.current_key.take() {
            self.saved.insert(previous_key, self.selected.clone());
        }
        self.delay.reset();
        self.previous = None;
        self.candidates = rank(plan(media, &self.settings), &self.prefs);
        let saved = self.saved.get(key).cloned();
        self.selected = select(&self.candidates, saved.as_ref());
        self.current_key = Some(key.to_owned());
        self.candidates.len()
    }

    pub fn set_preferences(&mut self, prefs: SelectionPreferences) {
        self.prefs = prefs;
        self.candidates = rank(std::mem::take(&mut self.candidates), &self.prefs);
    }

    pub fn set_style(&mut self, style: SubtitleStyle) -> Result<(), StyleError> {
        style.validate()?;
        self.style = style;
        Ok(())
    }

    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    pub fn selection(&self) -> &SubtitleChoice {
        &self.selected
    }

    pub fn selected_candidate(&self) -> Option<&Candidate> {
        match &self.selected {
            SubtitleChoice::External(id) => {
                self.candidates.iter().find(|candidate| &candidate.id == id)
            }
            _ => None,
        }
    }

    pub fn select(&mut self, id: &str) -> bool {
        if !self.candidates.iter().any(|candidate| candidate.id == id) {
            return false;
        }
        self.set_selection(SubtitleChoice::External(id.to_owned()));
        true
    }

    pub fn select_off(&mut self) {
        self.set_selection(SubtitleChoice::Off);
    }

    /// Cycle Off -> candidates -> Off, matching `TrackModel::next_subtitle`.
    pub fn next(&mut self) {
        let next =
            match self.candidates.iter().position(|candidate| {
                SubtitleChoice::External(candidate.id.clone()) == self.selected
            }) {
                None => self
                    .candidates
                    .first()
                    .map(|candidate| SubtitleChoice::External(candidate.id.clone())),
                Some(index) if index + 1 < self.candidates.len() => Some(SubtitleChoice::External(
                    self.candidates[index + 1].id.clone(),
                )),
                Some(_) => Some(SubtitleChoice::Off),
            }
            .unwrap_or_default();
        self.set_selection(next);
    }

    /// Cycle candidates -> Off -> last candidate, matching `TrackModel::previous_subtitle`.
    pub fn previous(&mut self) {
        let previous =
            match self.candidates.iter().position(|candidate| {
                SubtitleChoice::External(candidate.id.clone()) == self.selected
            }) {
                None => self
                    .candidates
                    .last()
                    .map(|candidate| SubtitleChoice::External(candidate.id.clone())),
                Some(0) => Some(SubtitleChoice::Off),
                Some(index) => Some(SubtitleChoice::External(
                    self.candidates[index - 1].id.clone(),
                )),
            }
            .unwrap_or_default();
        self.set_selection(previous);
    }

    /// Toggle off, then restore the last non-off choice (or the first candidate).
    pub fn toggle(&mut self) {
        if self.selected != SubtitleChoice::Off {
            self.previous = Some(self.selected.clone());
            self.set_selection(SubtitleChoice::Off);
            return;
        }
        let restored = self
            .previous
            .clone()
            .filter(|choice| {
                choice != &SubtitleChoice::Off
                    && match choice {
                        SubtitleChoice::External(id) => {
                            self.candidates.iter().any(|candidate| &candidate.id == id)
                        }
                        _ => false,
                    }
            })
            .or_else(|| {
                self.candidates
                    .first()
                    .map(|candidate| SubtitleChoice::External(candidate.id.clone()))
            })
            .unwrap_or_default();
        self.set_selection(restored);
    }

    fn set_selection(&mut self, choice: SubtitleChoice) {
        if self.selected == choice {
            return;
        }
        self.selected = choice.clone();
        if choice != SubtitleChoice::Off {
            self.previous = Some(choice);
        }
    }

    /// Persist the current choice under `key` without a media change.
    pub fn remember(&mut self, key: impl Into<String>) {
        let key = key.into();
        self.saved.insert(key.clone(), self.selected.clone());
        self.current_key = Some(key);
    }

    /// Load the selected sidecar, using the bounded LRU when the file is unchanged.
    pub fn load_selected(
        &mut self,
        token: &CancellationToken,
    ) -> Result<Option<Subtitle>, LoadError> {
        let Some(candidate) = self.selected_candidate().cloned() else {
            return Ok(None);
        };
        if token.is_cancelled() {
            return Err(LoadError::Cancelled);
        }
        let key = candidate.cache_key();
        if let Some(subtitles) = self.cache.get(&key) {
            return Ok(Some(Subtitle {
                candidate,
                subtitles,
            }));
        }
        let subtitle = load_inner(&candidate, Some(token))?;
        self.cache.insert(key, subtitle.subtitles.clone());
        Ok(Some(subtitle))
    }

    pub fn cache_len(&self) -> usize {
        self.cache.len()
    }

    pub fn delay(&self) -> f64 {
        self.delay.seconds()
    }

    pub fn set_delay(&mut self, seconds: f64) -> f64 {
        self.delay.set(seconds)
    }

    pub fn add_delay(&mut self, delta: f64) -> f64 {
        self.delay.add(delta)
    }

    pub fn reset_delay(&mut self) {
        self.delay.reset();
    }

    pub fn active<'a>(&self, subtitle: &'a Subtitle, t: f64) -> Option<&'a str> {
        subtitle.active(t, self.delay.seconds())
    }

    pub fn style_descriptor(&self) -> StyleDescriptor {
        StyleDescriptor {
            ass: self.style.ass_style(),
            ass_override: self.ass_override,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs::File;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-sub-service-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(e) => panic!("create temp directory: {e}"),
                }
            }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    const SRT: &str = "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n";
    const VTT: &str = "WEBVTT\n\n00:00:03.000 --> 00:00:04.000\nWorld\n";
    const ASS: &str =
        "[Script Info]\nTitle: Test\n\nDialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,Hi\n";

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn media(temp: &TempDir) -> PathBuf {
        temp.join("movie.mkv")
    }

    fn planned(temp: &TempDir) -> Vec<Candidate> {
        plan(&media(temp), &Settings::default())
    }

    fn candidate_at(temp: &TempDir, name: &str) -> Candidate {
        let path = temp.join(name);
        planned(temp)
            .into_iter()
            .find(|candidate| candidate.path == path)
            .unwrap_or_else(|| panic!("no candidate for {name}"))
    }

    fn synthetic(path: &Path) -> Candidate {
        let meta = fs::metadata(path).ok();
        Candidate {
            id: path.to_string_lossy().into_owned(),
            path: path.to_owned(),
            language: None,
            format: SubtitleFormat::Srt,
            forced: false,
            sdh: false,
            encoding: TextEncoding::Utf8,
            modified: meta
                .as_ref()
                .and_then(|meta| meta.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            size: meta.as_ref().map_or(0, |meta| meta.len()),
        }
    }

    #[test]
    fn plan_discovers_srt_vtt_ass_and_skips_removed_files() {
        let temp = TempDir::new("plan");
        write(&temp.join("movie.srt"), SRT.as_bytes());
        write(&temp.join("movie.en.vtt"), VTT.as_bytes());
        write(&temp.join("movie.fr.ass"), ASS.as_bytes());
        write(&temp.join("notes.txt"), b"not a subtitle");

        let found = planned(&temp);
        assert_eq!(found.len(), 3);
        assert!(found.iter().any(|candidate| {
            candidate.path == temp.join("movie.srt")
                && candidate.format == SubtitleFormat::Srt
                && candidate.language.is_none()
                && candidate.encoding == TextEncoding::Utf8
        }));
        assert_eq!(
            candidate_at(&temp, "movie.en.vtt").language.as_deref(),
            Some("eng")
        );
        assert_eq!(
            candidate_at(&temp, "movie.fr.ass").format,
            SubtitleFormat::Ass
        );

        fs::remove_file(temp.join("movie.en.vtt")).unwrap();
        assert_eq!(planned(&temp).len(), 2);
    }

    #[test]
    fn plan_respects_saved_disable_switches() {
        let temp = TempDir::new("disabled");
        write(&temp.join("movie.srt"), SRT.as_bytes());
        let mut settings = Settings {
            subtitles: false,
            ..Settings::default()
        };
        assert!(plan(&media(&temp), &settings).is_empty());
        settings.subtitles = true;
        settings.mpv.insert("sub-auto".into(), "no".into());
        assert!(plan(&media(&temp), &settings).is_empty());
        settings.mpv.remove("sub-auto");
        settings.mpv.insert("sid".into(), "no".into());
        assert!(plan(&media(&temp), &settings).is_empty());
    }

    #[test]
    fn load_parses_srt_and_vtt_and_rejects_ass() {
        let temp = TempDir::new("load");
        write(&temp.join("movie.srt"), SRT.as_bytes());
        write(&temp.join("movie.en.vtt"), VTT.as_bytes());
        write(&temp.join("movie.fr.ass"), ASS.as_bytes());

        let srt = load(&candidate_at(&temp, "movie.srt")).unwrap();
        assert_eq!(srt.subtitles.cues[0].text, "Hello");
        assert_eq!(srt.active(1.5, 0.0), Some("Hello"));
        assert_eq!(srt.active(1.5, -1.0), None);

        let vtt = load(&candidate_at(&temp, "movie.en.vtt")).unwrap();
        assert_eq!(vtt.subtitles.cues[0].text, "World");

        assert_eq!(
            load(&candidate_at(&temp, "movie.fr.ass")).unwrap_err(),
            LoadError::Unsupported(temp.join("movie.fr.ass"), SubtitleFormat::Ass)
        );
    }

    #[test]
    fn encoding_variants_load_with_the_detected_encoding() {
        let variants: Vec<(&str, Vec<u8>, &str, TextEncoding)> = vec![
            (
                "utf8bom",
                {
                    let mut bytes = vec![0xEF, 0xBB, 0xBF];
                    bytes.extend_from_slice(SRT.as_bytes());
                    bytes
                },
                "Hello",
                TextEncoding::Utf8Bom,
            ),
            (
                "utf16le",
                {
                    let mut bytes = vec![0xFF, 0xFE];
                    for unit in SRT.encode_utf16() {
                        bytes.extend_from_slice(&unit.to_le_bytes());
                    }
                    bytes
                },
                "Hello",
                TextEncoding::Utf16Le,
            ),
            (
                "utf16be",
                {
                    let mut bytes = vec![0xFE, 0xFF];
                    for unit in SRT.encode_utf16() {
                        bytes.extend_from_slice(&unit.to_be_bytes());
                    }
                    bytes
                },
                "Hello",
                TextEncoding::Utf16Be,
            ),
            (
                "win1252",
                b"1\n00:00:01,000 --> 00:00:02,000\nCaf\xe9\n\n".to_vec(),
                "Café",
                TextEncoding::Windows1252,
            ),
        ];
        for (label, bytes, expected, encoding) in variants {
            let temp = TempDir::new(label);
            write(&temp.join("movie.srt"), &bytes);
            let candidate = candidate_at(&temp, "movie.srt");
            assert_eq!(candidate.encoding, encoding, "{label}");
            let subtitle = load(&candidate).unwrap();
            assert!(
                subtitle.subtitles.cues[0].text.contains(expected),
                "{label}: {}",
                subtitle.subtitles.cues[0].text
            );
        }
    }

    #[test]
    fn binary_oversized_and_missing_files_are_rejected_safely() {
        let temp = TempDir::new("reject");
        let path = temp.join("movie.srt");
        write(&path, &[0, 1, 2, 0xFF, 0xFE]);
        let candidate = synthetic(&path);
        let error = load(&candidate).unwrap_err();
        assert!(matches!(error, LoadError::Invalid(_, _)), "{error}");
        assert!(error.to_string().contains("binary"), "{error}");

        let huge = temp.join("huge.srt");
        let file = File::create(&huge).unwrap();
        file.set_len(20 * 1024 * 1024 + 1).unwrap();
        drop(file);
        let candidate = synthetic(&huge);
        let error = load(&candidate).unwrap_err();
        assert!(matches!(error, LoadError::Invalid(_, _)));
        assert!(error.to_string().contains("exceeds"), "{error}");

        let missing = temp.join("missing.srt");
        let candidate = synthetic(&missing);
        assert_eq!(load(&candidate).unwrap_err(), LoadError::Missing(missing));
    }

    #[test]
    fn language_forced_sdh_and_format_bias_rank_candidates() {
        let temp = TempDir::new("ranking");
        for (name, text) in [
            ("movie.eng.srt", SRT),
            ("movie.fra.srt", SRT),
            ("movie.eng.forced.srt", SRT),
            ("movie.eng.sdh.vtt", VTT),
            ("movie.ita.ass", ASS),
        ] {
            write(&temp.join(name), text.as_bytes());
        }
        let found = planned(&temp);
        assert_eq!(found.len(), 5);

        let languages = SelectionPreferences {
            languages: vec!["fra".into(), "eng".into()],
            ..SelectionPreferences::default()
        };
        assert_eq!(
            rank(found.clone(), &languages)[0].language.as_deref(),
            Some("fra")
        );

        let forced = SelectionPreferences {
            languages: vec!["eng".into()],
            prefer_forced: true,
            ..SelectionPreferences::default()
        };
        assert!(rank(found.clone(), &forced)[0].forced);

        let sdh = SelectionPreferences {
            languages: vec!["eng".into()],
            prefer_sdh: true,
            ..SelectionPreferences::default()
        };
        assert!(rank(found.clone(), &sdh)[0].sdh);

        let format = SelectionPreferences {
            format: Some(SubtitleFormat::Ass),
            ..SelectionPreferences::default()
        };
        assert_eq!(rank(found, &format)[0].format, SubtitleFormat::Ass);
    }

    #[test]
    fn preferences_are_read_from_saved_settings() {
        let mut settings = Settings {
            preferred_subtitle_language: "pt-BR, en".into(),
            ..Settings::default()
        };
        settings.mpv.insert("sub-forced-only".into(), "yes".into());
        settings.mpv.insert("sub-prefer-sdh".into(), "true".into());
        settings
            .mpv
            .insert("sub-auto-exts".into(), "srt,vtt".into());
        let prefs = SelectionPreferences::from(&settings);
        assert_eq!(prefs.languages, ["por", "eng"]);
        assert!(prefs.prefer_forced && prefs.prefer_sdh);
        assert_eq!(prefs.format, Some(SubtitleFormat::Srt));

        settings.preferred_subtitle_language.clear();
        settings.mpv.insert("slang".into(), "ger".into());
        assert_eq!(SelectionPreferences::from(&settings).languages, ["deu"]);
    }

    #[test]
    fn toggle_and_cycle_match_track_model() {
        let temp = TempDir::new("cycle");
        write(&temp.join("movie.en.srt"), SRT.as_bytes());
        write(&temp.join("movie.fr.srt"), SRT.as_bytes());
        let first =
            SubtitleChoice::External(temp.join("movie.en.srt").to_string_lossy().into_owned());
        let second =
            SubtitleChoice::External(temp.join("movie.fr.srt").to_string_lossy().into_owned());

        let mut service = SubtitleService::new(&Settings::default());
        assert_eq!(service.open_media(&media(&temp), "movie"), 2);
        assert_eq!(service.selection(), &first);

        service.select_off();
        service.next();
        assert_eq!(service.selection(), &first);
        service.next();
        assert_eq!(service.selection(), &second);
        service.next();
        assert_eq!(service.selection(), &SubtitleChoice::Off);
        service.previous();
        assert_eq!(service.selection(), &second);
        service.previous();
        assert_eq!(service.selection(), &first);
        service.previous();
        assert_eq!(service.selection(), &SubtitleChoice::Off);

        assert!(service.select(match &second {
            SubtitleChoice::External(id) => id,
            _ => unreachable!(),
        }));
        service.toggle();
        assert_eq!(service.selection(), &SubtitleChoice::Off);
        service.toggle();
        assert_eq!(service.selection(), &second);
        assert!(!service.select("missing.srt"));
    }

    #[test]
    fn saved_choice_survives_reopen_and_stale_choice_falls_back() {
        let temp = TempDir::new("saved");
        let en = temp.join("movie.en.srt");
        let fr = temp.join("movie.fr.srt");
        write(&en, SRT.as_bytes());
        write(&fr, SRT.as_bytes());
        let fr_id = fr.to_string_lossy().into_owned();

        let mut service = SubtitleService::new(&Settings::default());
        service.open_media(&media(&temp), "movie");
        assert!(service.select(&fr_id));
        service.remember("movie");
        service.open_media(&media(&temp), "movie");
        assert_eq!(
            service.selection(),
            &SubtitleChoice::External(fr_id.clone())
        );

        fs::remove_file(&fr).unwrap();
        service.open_media(&media(&temp), "movie");
        assert_eq!(
            service.selection().clone(),
            SubtitleChoice::External(en.to_string_lossy().into_owned())
        );
    }

    #[test]
    fn delay_clamps_adds_resets_and_is_cleared_on_open() {
        let mut service = SubtitleService::new(&Settings::default());
        assert_eq!(service.set_delay(1000.0), MAX_DELAY_SECS);
        assert_eq!(service.add_delay(-700.0), -100.0);
        assert_eq!(service.set_delay(f64::NAN), 0.0);
        assert_eq!(service.set_delay(2.5), 2.5);
        let temp = TempDir::new("delay");
        write(&temp.join("movie.srt"), SRT.as_bytes());
        service.open_media(&media(&temp), "movie");
        assert_eq!(service.delay(), 0.0);
        service.set_delay(1.0);
        let subtitle = service
            .load_selected(&CancellationToken::default())
            .unwrap()
            .unwrap();
        assert_eq!(service.active(&subtitle, 1.5), None);
        assert_eq!(service.active(&subtitle, 2.5), Some("Hello"));
        service.reset_delay();
        assert_eq!(service.active(&subtitle, 1.5), Some("Hello"));
        assert_eq!(service.delay(), 0.0);
    }

    #[test]
    fn style_descriptor_maps_ass_and_sub_ass_override() {
        let mut settings = Settings {
            subtitle_scale: 1.5,
            ..Settings::default()
        };
        settings
            .mpv
            .insert("sub-ass-override".into(), "force".into());
        let service = SubtitleService::new(&settings);
        let descriptor = service.style_descriptor();
        assert_eq!(descriptor.ass.name, "Nova");
        assert_eq!(descriptor.ass.font_size, 57.0);
        assert_eq!(descriptor.ass_override, AssOverride::Force);
        assert_eq!(descriptor.ass_override_str(), "force");

        let default = SubtitleService::new(&Settings::default()).style_descriptor();
        assert_eq!(default.ass_override, AssOverride::Scale);
        assert_eq!(default.ass.font_size, 38.0);
    }

    #[test]
    fn cache_reuses_entries_and_evicts_least_recently_used() {
        let temp = TempDir::new("cache");
        write(&temp.join("movie.srt"), SRT.as_bytes());

        let mut service = SubtitleService::new(&Settings::default());
        service.open_media(&media(&temp), "movie");
        let token = CancellationToken::default();
        let first = service.load_selected(&token).unwrap().unwrap();
        let second = service.load_selected(&token).unwrap().unwrap();
        assert_eq!(service.cache_len(), 1);
        assert_eq!(first.subtitles.cues[0].text, second.subtitles.cues[0].text);

        let key = |name: &str| CacheKey {
            path: temp.join(name),
            modified: SystemTime::UNIX_EPOCH,
            size: 1,
        };
        let mut cache = SubtitleCache::with_capacity(2);
        let cues = subs::from_text(Path::new("a.srt"), SRT).unwrap();
        cache.insert(key("a.srt"), cues.clone());
        cache.insert(key("b.srt"), cues.clone());
        assert!(cache.get(&key("a.srt")).is_some());
        cache.insert(key("c.srt"), cues);
        assert_eq!(cache.len(), 2);
        assert!(cache.get(&key("b.srt")).is_none());
        assert!(cache.get(&key("a.srt")).is_some());
    }

    #[test]
    fn stale_file_is_rejected_and_a_new_candidate_reloads() {
        let temp = TempDir::new("stale");
        let path = temp.join("movie.srt");
        write(&path, SRT.as_bytes());
        let candidate = candidate_at(&temp, "movie.srt");
        let original = load(&candidate).unwrap();
        assert_eq!(original.subtitles.cues[0].text, "Hello");

        write(
            &path,
            b"1\n00:00:01,000 --> 00:00:02,000\nA much longer replacement line\n\n",
        );
        assert_eq!(
            load(&candidate).unwrap_err(),
            LoadError::Stale(path.clone())
        );

        let refreshed = candidate_at(&temp, "movie.srt");
        assert_ne!(refreshed.size, candidate.size);
        let updated = load(&refreshed).unwrap();
        assert_eq!(
            updated.subtitles.cues[0].text,
            "A much longer replacement line"
        );
    }

    #[test]
    fn cancellation_aborts_worker_loads() {
        let temp = TempDir::new("cancel");
        write(&temp.join("movie.srt"), SRT.as_bytes());
        let token = CancellationToken::default();
        let candidate = candidate_at(&temp, "movie.srt");
        assert!(load_with(&candidate, &token).is_ok());
        token.cancel();
        assert_eq!(
            load_with(&candidate, &token).unwrap_err(),
            LoadError::Cancelled
        );

        let mut service = SubtitleService::new(&Settings::default());
        service.open_media(&media(&temp), "movie");
        assert_eq!(
            service.load_selected(&token).err(),
            Some(LoadError::Cancelled)
        );
        assert_eq!(service.cache_len(), 0);
    }
}
