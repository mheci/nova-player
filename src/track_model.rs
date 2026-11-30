//! UI-free track and chapter selection state machine.
//!
//! Holds a snapshot of probe metadata, the current selections, and a queue of
//! backend-neutral commands. It never touches GPUI, the engine, or global
//! settings: language preferences arrive as plain per-call parameters.

use std::collections::BTreeMap;

use crate::engine::{EngineCommand, TrackSelection};
use crate::probe::{ChapterInfo, MediaInfo, TrackInfo};

/// A subtitle candidate outside the container (sidecar file, URL, provider).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalSubtitle {
    pub id: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub forced: bool,
}

/// Subtitle selection intent. Embedded tracks use absolute stream indices,
/// external candidates use their id, and `Off` is part of the cycle.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum SubtitleChoice {
    #[default]
    Off,
    Embedded(u32),
    External(String),
}

/// Caller-supplied preferences. Borrowed strings keep this copyable and free
/// of global state; an empty preference is treated as absent.
#[derive(Debug, Clone, Copy, Default)]
pub struct LanguagePreferences<'a> {
    pub preferred_audio_language: Option<&'a str>,
    pub preferred_subtitle_language: Option<&'a str>,
    /// Prefer a forced track/candidate when several languages match.
    pub forced_subtitles: bool,
}

/// What gets remembered per file for later restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileSelection {
    pub audio: TrackSelection,
    pub subtitle: SubtitleChoice,
}

/// Output of the state machine. Engine commands can be forwarded unchanged;
/// the other two represent intent the native engine does not execute itself.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackCommand {
    Engine(EngineCommand),
    ExternalSubtitle(String),
    /// Absolute seek target in seconds, derived from a chapter fraction.
    SeekSeconds(f64),
}

#[derive(Debug, Default)]
pub struct CommandQueue {
    pending: Vec<TrackCommand>,
}

impl CommandQueue {
    pub fn push(&mut self, command: TrackCommand) {
        self.pending.push(command);
    }

    pub fn drain(&mut self) -> Vec<TrackCommand> {
        std::mem::take(&mut self.pending)
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
}

struct SubtitleEntry<'a> {
    choice: SubtitleChoice,
    language: Option<&'a str>,
    forced: bool,
}

#[derive(Debug)]
pub struct TrackModel {
    pub audio_tracks: Vec<TrackInfo>,
    pub subtitle_tracks: Vec<TrackInfo>,
    pub external_subtitles: Vec<ExternalSubtitle>,
    /// Sorted by start time, as in `MediaInfo`.
    pub chapters: Vec<ChapterInfo>,
    pub audio: TrackSelection,
    pub subtitle: SubtitleChoice,
    pub chapter: Option<usize>,
    /// Last non-off subtitle, so `toggle_subtitle` can restore it.
    pub previous_subtitle: Option<SubtitleChoice>,
    pub saved: BTreeMap<String, FileSelection>,
    current_key: Option<String>,
    commands: CommandQueue,
}

impl Default for TrackModel {
    fn default() -> Self {
        Self {
            audio_tracks: Vec::new(),
            subtitle_tracks: Vec::new(),
            external_subtitles: Vec::new(),
            chapters: Vec::new(),
            audio: TrackSelection::Auto,
            subtitle: SubtitleChoice::Off,
            chapter: None,
            previous_subtitle: None,
            saved: BTreeMap::new(),
            current_key: None,
            commands: CommandQueue::default(),
        }
    }
}

impl TrackModel {
    /// Replace the current media snapshot. The previous file's selections are
    /// remembered under its key, then validated against the new tracks.
    pub fn load_media(
        &mut self,
        info: &MediaInfo,
        external_subtitles: Vec<ExternalSubtitle>,
        key: &str,
        prefs: LanguagePreferences<'_>,
    ) {
        if let Some(previous_key) = self.current_key.take() {
            self.saved.insert(
                previous_key,
                FileSelection {
                    audio: self.audio,
                    subtitle: self.subtitle.clone(),
                },
            );
        }
        self.audio_tracks = info.audio_tracks.clone();
        self.subtitle_tracks = info.subtitle_tracks.clone();
        self.chapters = info.chapters.clone();
        self.external_subtitles = external_subtitles;
        self.chapter = None;
        self.previous_subtitle = None;

        let saved = self.saved.get(key).cloned();
        self.audio = self.validated_audio(saved.as_ref().map(|s| s.audio), prefs);
        self.subtitle = self.validated_subtitle(saved.as_ref().map(|s| &s.subtitle), prefs);
        self.current_key = Some(key.to_owned());

        // A fresh file restarts the pipelines, so emit even unchanged intent.
        self.commands
            .push(TrackCommand::Engine(EngineCommand::SelectAudioTrack(
                self.audio,
            )));
        let subtitle = self.subtitle.clone();
        self.push_subtitle_command(&subtitle);
    }

    /// Explicitly save the current selections under `key` (no media change).
    pub fn remember(&mut self, key: impl Into<String>) {
        let key = key.into();
        self.saved.insert(
            key.clone(),
            FileSelection {
                audio: self.audio,
                subtitle: self.subtitle.clone(),
            },
        );
        self.current_key = Some(key);
    }

    pub fn drain_commands(&mut self) -> Vec<TrackCommand> {
        self.commands.drain()
    }

    fn push_subtitle_command(&mut self, choice: &SubtitleChoice) {
        let selection = match choice {
            SubtitleChoice::Off => TrackSelection::Disabled,
            SubtitleChoice::Embedded(index) => TrackSelection::Stream(*index),
            SubtitleChoice::External(_) => TrackSelection::Disabled,
        };
        self.commands
            .push(TrackCommand::Engine(EngineCommand::SelectSubtitleTrack(
                selection,
            )));
        if let SubtitleChoice::External(id) = choice {
            self.commands
                .push(TrackCommand::ExternalSubtitle(id.clone()));
        }
    }

    fn set_audio(&mut self, selection: TrackSelection) {
        if self.audio == selection {
            return;
        }
        self.audio = selection;
        self.commands
            .push(TrackCommand::Engine(EngineCommand::SelectAudioTrack(
                selection,
            )));
    }

    fn set_subtitle(&mut self, choice: SubtitleChoice) {
        if self.subtitle == choice {
            return;
        }
        self.subtitle = choice.clone();
        if choice != SubtitleChoice::Off {
            self.previous_subtitle = Some(choice.clone());
        }
        self.push_subtitle_command(&choice);
    }

    // ---- audio ---------------------------------------------------------

    fn audio_position(&self) -> Option<usize> {
        match self.audio {
            TrackSelection::Stream(index) => self
                .audio_tracks
                .iter()
                .position(|track| track.index == index),
            _ => None,
        }
    }

    /// Next audio track, wrapping. `Auto`, `Disabled` and stale indices start
    /// from the first track. No tracks means no change and no command.
    pub fn next_audio(&mut self) {
        if self.audio_tracks.is_empty() {
            return;
        }
        let len = self.audio_tracks.len();
        let position = match self.audio_position() {
            Some(position) => (position + 1) % len,
            None => 0,
        };
        self.set_audio(TrackSelection::Stream(self.audio_tracks[position].index));
    }

    /// Previous audio track, wrapping. `Auto`, `Disabled` and stale indices
    /// start from the last track.
    pub fn previous_audio(&mut self) {
        if self.audio_tracks.is_empty() {
            return;
        }
        let len = self.audio_tracks.len();
        let position = match self.audio_position() {
            Some(0) | None => len - 1,
            Some(position) => position - 1,
        };
        self.set_audio(TrackSelection::Stream(self.audio_tracks[position].index));
    }

    /// Select an absolute stream index. Invalid indices change nothing.
    pub fn select_audio_stream(&mut self, index: u32) -> bool {
        if !self.audio_tracks.iter().any(|track| track.index == index) {
            return false;
        }
        self.set_audio(TrackSelection::Stream(index));
        true
    }

    pub fn select_audio_off(&mut self) {
        self.set_audio(TrackSelection::Disabled);
    }

    /// Requested language, then configured preference, then the first track.
    /// Duplicate language tags resolve to the first track in source order.
    pub fn select_audio_language(&mut self, language: &str, prefs: LanguagePreferences<'_>) {
        let chosen = self
            .find_audio(language)
            .or_else(|| {
                prefs
                    .preferred_audio_language
                    .and_then(|preferred| self.find_audio(preferred))
            })
            .map(TrackSelection::Stream)
            .unwrap_or_else(|| {
                self.audio_tracks
                    .first()
                    .map(|track| TrackSelection::Stream(track.index))
                    .unwrap_or(TrackSelection::Auto)
            });
        self.set_audio(chosen);
    }

    fn find_audio(&self, language: &str) -> Option<u32> {
        let language = language.trim();
        if language.is_empty() {
            return None;
        }
        self.audio_tracks
            .iter()
            .find(|track| {
                track
                    .language
                    .as_deref()
                    .is_some_and(|tag| tag.eq_ignore_ascii_case(language))
            })
            .map(|track| track.index)
    }

    fn default_audio(&self, prefs: LanguagePreferences<'_>) -> TrackSelection {
        prefs
            .preferred_audio_language
            .and_then(|language| self.find_audio(language))
            .map(TrackSelection::Stream)
            .or_else(|| {
                self.audio_tracks
                    .first()
                    .map(|track| TrackSelection::Stream(track.index))
            })
            .unwrap_or(TrackSelection::Auto)
    }

    fn validated_audio(
        &self,
        saved: Option<TrackSelection>,
        prefs: LanguagePreferences<'_>,
    ) -> TrackSelection {
        match saved {
            Some(TrackSelection::Stream(index))
                if self.audio_tracks.iter().any(|track| track.index == index) =>
            {
                TrackSelection::Stream(index)
            }
            Some(selection @ (TrackSelection::Auto | TrackSelection::Disabled)) => selection,
            _ => self.default_audio(prefs),
        }
    }

    // ---- subtitles -----------------------------------------------------

    fn subtitle_entries(&self) -> Vec<SubtitleEntry<'_>> {
        let mut entries =
            Vec::with_capacity(self.subtitle_tracks.len() + self.external_subtitles.len());
        for track in &self.subtitle_tracks {
            entries.push(SubtitleEntry {
                choice: SubtitleChoice::Embedded(track.index),
                language: track.language.as_deref(),
                forced: is_forced_title(track.title.as_deref()),
            });
        }
        for subtitle in &self.external_subtitles {
            entries.push(SubtitleEntry {
                choice: SubtitleChoice::External(subtitle.id.clone()),
                language: subtitle.language.as_deref(),
                forced: subtitle.forced,
            });
        }
        entries
    }

    fn choice_valid(&self, choice: &SubtitleChoice) -> bool {
        match choice {
            SubtitleChoice::Off => true,
            _ => self
                .subtitle_entries()
                .iter()
                .any(|entry| &entry.choice == choice),
        }
    }

    fn find_subtitle(&self, language: &str, prefer_forced: bool) -> Option<SubtitleChoice> {
        let language = language.trim();
        if language.is_empty() {
            return None;
        }
        let entries = self.subtitle_entries();
        let matches_language = |entry: &SubtitleEntry<'_>| {
            entry
                .language
                .is_some_and(|tag| tag.eq_ignore_ascii_case(language))
        };
        if prefer_forced {
            if let Some(entry) = entries
                .iter()
                .find(|entry| entry.forced && matches_language(entry))
            {
                return Some(entry.choice.clone());
            }
        }
        entries
            .iter()
            .find(|entry| matches_language(entry))
            .map(|entry| entry.choice.clone())
    }

    fn first_forced(&self) -> Option<SubtitleChoice> {
        self.subtitle_entries()
            .into_iter()
            .find(|entry| entry.forced)
            .map(|entry| entry.choice)
    }

    /// Cycle is Off -> embedded tracks -> external candidates -> Off.
    pub fn next_subtitle(&mut self) {
        let entries = self.subtitle_entries();
        let next = match entries
            .iter()
            .position(|entry| entry.choice == self.subtitle)
        {
            None => entries.first().map(|entry| entry.choice.clone()),
            Some(index) if index + 1 < entries.len() => Some(entries[index + 1].choice.clone()),
            Some(_) => Some(SubtitleChoice::Off),
        }
        .unwrap_or(SubtitleChoice::Off);
        self.set_subtitle(next);
    }

    pub fn previous_subtitle(&mut self) {
        let entries = self.subtitle_entries();
        let previous = match entries
            .iter()
            .position(|entry| entry.choice == self.subtitle)
        {
            None => entries.last().map(|entry| entry.choice.clone()),
            Some(0) => Some(SubtitleChoice::Off),
            Some(index) => Some(entries[index - 1].choice.clone()),
        }
        .unwrap_or(SubtitleChoice::Off);
        self.set_subtitle(previous);
    }

    /// Toggle subtitles off, or restore the last non-off choice. Falls back to
    /// the first available subtitle when the remembered one is gone.
    pub fn toggle_subtitle(&mut self) {
        if self.subtitle != SubtitleChoice::Off {
            self.previous_subtitle = Some(self.subtitle.clone());
            self.set_subtitle(SubtitleChoice::Off);
            return;
        }
        let entries = self.subtitle_entries();
        let restored = self
            .previous_subtitle
            .clone()
            .filter(|choice| {
                choice != &SubtitleChoice::Off && entries.iter().any(|e| &e.choice == choice)
            })
            .or_else(|| entries.first().map(|entry| entry.choice.clone()))
            .unwrap_or(SubtitleChoice::Off);
        self.set_subtitle(restored);
    }

    pub fn select_subtitle_stream(&mut self, index: u32) -> bool {
        let choice = SubtitleChoice::Embedded(index);
        if !self.choice_valid(&choice) {
            return false;
        }
        self.set_subtitle(choice);
        true
    }

    pub fn select_external_subtitle(&mut self, id: &str) -> bool {
        let choice = SubtitleChoice::External(id.to_owned());
        if !self.choice_valid(&choice) {
            return false;
        }
        self.set_subtitle(choice);
        true
    }

    pub fn select_subtitle_off(&mut self) {
        self.set_subtitle(SubtitleChoice::Off);
    }

    /// Requested language, then configured preference, then a forced subtitle
    /// (when preferred), otherwise Off. Duplicate tags resolve to the first
    /// entry in source order, with forced entries winning when requested.
    pub fn select_subtitle_language(&mut self, language: &str, prefs: LanguagePreferences<'_>) {
        let chosen = self
            .find_subtitle(language, prefs.forced_subtitles)
            .or_else(|| {
                prefs
                    .preferred_subtitle_language
                    .and_then(|preferred| self.find_subtitle(preferred, prefs.forced_subtitles))
            })
            .or_else(|| {
                prefs
                    .forced_subtitles
                    .then(|| self.first_forced())
                    .flatten()
            })
            .unwrap_or(SubtitleChoice::Off);
        self.set_subtitle(chosen);
    }

    fn default_subtitle(&self, prefs: LanguagePreferences<'_>) -> SubtitleChoice {
        prefs
            .preferred_subtitle_language
            .and_then(|language| self.find_subtitle(language, prefs.forced_subtitles))
            .or_else(|| {
                prefs
                    .forced_subtitles
                    .then(|| self.first_forced())
                    .flatten()
            })
            .unwrap_or(SubtitleChoice::Off)
    }

    fn validated_subtitle(
        &self,
        saved: Option<&SubtitleChoice>,
        prefs: LanguagePreferences<'_>,
    ) -> SubtitleChoice {
        match saved {
            Some(choice) if self.choice_valid(choice) => choice.clone(),
            _ => self.default_subtitle(prefs),
        }
    }

    // ---- chapters ------------------------------------------------------

    /// First chapter with the given container id; invalid ids change nothing.
    pub fn select_chapter_by_id(&mut self, id: i64) -> bool {
        let Some(index) = self
            .chapters
            .iter()
            .position(|chapter| chapter.id == Some(id))
        else {
            return false;
        };
        self.select_chapter(index)
    }

    pub fn select_chapter(&mut self, index: usize) -> bool {
        if index >= self.chapters.len() {
            return false;
        }
        self.chapter = Some(index);
        self.commands
            .push(TrackCommand::Engine(EngineCommand::SeekChapter(index)));
        true
    }

    /// From no chapter, select the first; at the last chapter, do nothing.
    pub fn next_chapter(&mut self) -> bool {
        let next = match self.chapter {
            Some(index) if index + 1 < self.chapters.len() => index + 1,
            Some(_) => return false,
            None if self.chapters.is_empty() => return false,
            None => 0,
        };
        self.select_chapter(next)
    }

    /// From no chapter, select the last; at the first chapter, do nothing.
    pub fn previous_chapter(&mut self) -> bool {
        let previous = match self.chapter {
            Some(index) if index > 0 => index - 1,
            Some(_) => return false,
            None if self.chapters.is_empty() => return false,
            None => self.chapters.len() - 1,
        };
        self.select_chapter(previous)
    }

    /// Update the current chapter from a playback position in seconds. Uses
    /// inclusive starts and exclusive ends, like `MediaInfo::chapter_at`.
    pub fn sync_position(&mut self, position: f64) {
        if !position.is_finite() {
            return;
        }
        self.chapter = self
            .chapters
            .iter()
            .enumerate()
            .rev()
            .find(|(_, chapter)| chapter.start <= position && chapter.end > position)
            .map(|(index, _)| index);
    }

    /// Seek to `fraction` (0..=1) inside a chapter. Out-of-range values clamp;
    /// non-finite values act as zero. Invalid indices change nothing.
    pub fn seek_chapter_fraction(&mut self, index: usize, fraction: f64) -> bool {
        let Some(chapter) = self.chapters.get(index) else {
            return false;
        };
        let fraction = if fraction.is_finite() {
            fraction.clamp(0.0, 1.0)
        } else {
            0.0
        };
        let target = chapter.start + (chapter.end - chapter.start) * fraction;
        self.chapter = Some(index);
        self.commands.push(TrackCommand::SeekSeconds(target));
        true
    }

    pub fn seek_current_chapter_fraction(&mut self, fraction: f64) -> bool {
        match self.chapter {
            Some(index) => self.seek_chapter_fraction(index, fraction),
            None => false,
        }
    }
}

fn is_forced_title(title: Option<&str>) -> bool {
    title.is_some_and(|title| title.to_ascii_lowercase().contains("forced"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track(index: u32, language: Option<&str>, title: Option<&str>) -> TrackInfo {
        TrackInfo {
            index,
            codec: "aac".into(),
            language: language.map(str::to_owned),
            title: title.map(str::to_owned),
        }
    }

    fn chapter(id: Option<i64>, start: f64, end: f64) -> ChapterInfo {
        ChapterInfo {
            id,
            start,
            end,
            title: None,
        }
    }

    fn media(
        audio: Vec<TrackInfo>,
        subtitles: Vec<TrackInfo>,
        chapters: Vec<ChapterInfo>,
    ) -> MediaInfo {
        MediaInfo {
            duration: 100.0,
            audio_tracks: audio,
            subtitle_tracks: subtitles,
            chapters,
            ..MediaInfo::default()
        }
    }

    fn external(id: &str, language: Option<&str>, forced: bool) -> ExternalSubtitle {
        ExternalSubtitle {
            id: id.into(),
            language: language.map(str::to_owned),
            title: None,
            forced,
        }
    }

    fn new_model(info: &MediaInfo, externals: Vec<ExternalSubtitle>) -> TrackModel {
        let mut model = TrackModel::default();
        model.load_media(info, externals, "a.mkv", LanguagePreferences::default());
        model.drain_commands();
        model
    }

    fn audio_commands(commands: &[TrackCommand]) -> Vec<TrackSelection> {
        commands
            .iter()
            .filter_map(|command| match command {
                TrackCommand::Engine(EngineCommand::SelectAudioTrack(selection)) => {
                    Some(*selection)
                }
                _ => None,
            })
            .collect()
    }

    fn subtitle_commands(commands: &[TrackCommand]) -> Vec<TrackSelection> {
        commands
            .iter()
            .filter_map(|command| match command {
                TrackCommand::Engine(EngineCommand::SelectSubtitleTrack(selection)) => {
                    Some(*selection)
                }
                _ => None,
            })
            .collect()
    }

    #[test]
    fn load_applies_language_preferences_and_emits_both_selections() {
        let info = media(
            vec![track(1, Some("eng"), None), track(2, Some("fra"), None)],
            vec![track(3, Some("eng"), None), track(4, Some("fra"), None)],
            vec![],
        );
        let mut model = TrackModel::default();
        model.load_media(
            &info,
            vec![],
            "a.mkv",
            LanguagePreferences {
                preferred_audio_language: Some("FRA"),
                preferred_subtitle_language: Some("eng"),
                forced_subtitles: false,
            },
        );
        assert_eq!(model.audio, TrackSelection::Stream(2));
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(3));
        assert_eq!(
            audio_commands(&model.drain_commands()),
            vec![TrackSelection::Stream(2)]
        );
    }

    #[test]
    fn missing_and_duplicate_languages_fall_back_deterministically() {
        let info = media(
            vec![
                track(1, Some("eng"), None),
                track(2, Some("eng"), None),
                track(3, None, None),
            ],
            vec![track(4, Some("eng"), None), track(5, Some("eng"), None)],
            vec![],
        );
        let mut model = new_model(&info, vec![]);
        model.select_audio_language(
            "ENG",
            LanguagePreferences {
                preferred_audio_language: Some("fre"),
                ..LanguagePreferences::default()
            },
        );
        assert_eq!(
            model.audio,
            TrackSelection::Stream(1),
            "first duplicate wins"
        );
        model.select_subtitle_language(
            "zzz",
            LanguagePreferences {
                preferred_subtitle_language: Some("eng"),
                ..LanguagePreferences::default()
            },
        );
        assert_eq!(
            model.subtitle,
            SubtitleChoice::Embedded(4),
            "preference fallback"
        );

        let mut bare = new_model(&info, vec![]);
        bare.select_audio_language(
            "zzz",
            LanguagePreferences {
                preferred_audio_language: Some("none"),
                ..LanguagePreferences::default()
            },
        );
        assert_eq!(
            bare.audio,
            TrackSelection::Stream(1),
            "first track fallback"
        );
        bare.select_subtitle_language("zzz", LanguagePreferences::default());
        assert_eq!(bare.subtitle, SubtitleChoice::Off, "no subtitle fallback");
    }

    #[test]
    fn forced_preference_prefers_forced_tracks_and_candidates() {
        let info = media(
            vec![track(1, Some("eng"), None)],
            vec![
                track(3, Some("eng"), None),
                track(4, Some("eng"), Some("English [Forced]")),
            ],
            vec![],
        );
        let externals = vec![external("ext-forced", Some("eng"), true)];
        let mut loaded = TrackModel::default();
        loaded.load_media(
            &info,
            externals.clone(),
            "a.mkv",
            LanguagePreferences {
                preferred_subtitle_language: Some("eng"),
                forced_subtitles: true,
                ..LanguagePreferences::default()
            },
        );
        assert_eq!(loaded.subtitle, SubtitleChoice::Embedded(4));

        let mut model = new_model(&info, externals);
        model.select_subtitle_language(
            "eng",
            LanguagePreferences {
                forced_subtitles: true,
                ..LanguagePreferences::default()
            },
        );
        assert_eq!(
            model.subtitle,
            SubtitleChoice::Embedded(4),
            "forced wins before external"
        );
        model.subtitle_tracks.clear();
        model.select_subtitle_language(
            "ger",
            LanguagePreferences {
                forced_subtitles: true,
                ..LanguagePreferences::default()
            },
        );
        assert_eq!(
            model.subtitle,
            SubtitleChoice::External("ext-forced".into())
        );
    }

    #[test]
    fn next_and_previous_audio_wrap_without_spamming_single_tracks() {
        let info = media(
            vec![
                track(10, None, None),
                track(20, None, None),
                track(30, None, None),
            ],
            vec![],
            vec![],
        );
        let mut model = new_model(&info, vec![]);
        assert_eq!(model.audio, TrackSelection::Stream(10));
        model.next_audio();
        assert_eq!(model.audio, TrackSelection::Stream(20));
        model.previous_audio();
        assert_eq!(model.audio, TrackSelection::Stream(10));
        model.previous_audio();
        assert_eq!(model.audio, TrackSelection::Stream(30), "wraps backwards");
        model.next_audio();
        assert_eq!(model.audio, TrackSelection::Stream(10));
        assert_eq!(audio_commands(&model.drain_commands()).len(), 4);

        let single = media(vec![track(7, None, None)], vec![], vec![]);
        let mut one = new_model(&single, vec![]);
        one.next_audio();
        one.previous_audio();
        assert_eq!(one.audio, TrackSelection::Stream(7));
        assert!(one.drain_commands().is_empty(), "single track is a no-op");
    }

    #[test]
    fn audio_cycle_starts_from_auto_disabled_and_stale_indices() {
        let info = media(
            vec![track(1, None, None), track(2, None, None)],
            vec![],
            vec![],
        );
        let mut model = new_model(&info, vec![]);
        model.audio = TrackSelection::Auto;
        model.next_audio();
        assert_eq!(model.audio, TrackSelection::Stream(1));
        model.select_audio_off();
        assert_eq!(model.audio, TrackSelection::Disabled);
        model.previous_audio();
        assert_eq!(model.audio, TrackSelection::Stream(2));
        model.audio = TrackSelection::Stream(999);
        model.next_audio();
        assert_eq!(model.audio, TrackSelection::Stream(1));
        assert_eq!(
            audio_commands(&model.drain_commands()),
            vec![
                TrackSelection::Stream(1),
                TrackSelection::Disabled,
                TrackSelection::Stream(2),
                TrackSelection::Stream(1),
            ]
        );
    }

    #[test]
    fn select_audio_stream_rejects_invalid_indices() {
        let info = media(vec![track(1, None, None)], vec![], vec![]);
        let mut model = new_model(&info, vec![]);
        assert!(!model.select_audio_stream(999));
        assert_eq!(model.audio, TrackSelection::Stream(1));
        assert!(model.drain_commands().is_empty());
        assert!(model.select_audio_stream(1));
        assert_eq!(model.audio, TrackSelection::Stream(1));
        assert!(
            model.drain_commands().is_empty(),
            "unchanged selections emit nothing"
        );
    }

    #[test]
    fn subtitle_cycle_includes_off_and_external_candidates() {
        let info = media(
            vec![],
            vec![track(3, None, None), track(4, None, None)],
            vec![],
        );
        let mut model = new_model(&info, vec![external("sidecar.srt", Some("eng"), false)]);
        assert_eq!(model.subtitle, SubtitleChoice::Off);
        model.next_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(3));
        model.next_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(4));
        model.next_subtitle();
        assert_eq!(
            model.subtitle,
            SubtitleChoice::External("sidecar.srt".into())
        );
        model.next_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Off, "wraps through Off");
        model.previous_subtitle();
        assert_eq!(
            model.subtitle,
            SubtitleChoice::External("sidecar.srt".into())
        );
        model.previous_subtitle();
        model.previous_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(3));
        model.previous_subtitle();
        assert_eq!(
            model.subtitle,
            SubtitleChoice::Off,
            "Off is first in the cycle"
        );
        let commands = model.drain_commands();
        assert_eq!(subtitle_commands(&commands).len(), 8);
        assert_eq!(
            commands
                .iter()
                .filter(|command| matches!(command, TrackCommand::ExternalSubtitle(_)))
                .count(),
            2
        );
    }

    #[test]
    fn toggle_subtitle_restores_and_recovers_from_removed_entries() {
        let info = media(
            vec![],
            vec![track(3, None, None), track(4, None, None)],
            vec![],
        );
        let mut model = new_model(&info, vec![]);
        model.select_subtitle_stream(4);
        model.toggle_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Off);
        assert_eq!(model.previous_subtitle, Some(SubtitleChoice::Embedded(4)));
        model.toggle_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(4));
        model.drain_commands();

        model.subtitle_tracks.clear();
        model.toggle_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Off);
        model.drain_commands();
        model.toggle_subtitle();
        assert_eq!(
            model.subtitle,
            SubtitleChoice::Off,
            "no valid restore target"
        );
        assert!(model.drain_commands().is_empty());
    }

    #[test]
    fn subtitle_and_external_selections_reject_unknown_ids() {
        let info = media(vec![], vec![track(3, None, None)], vec![]);
        let mut model = new_model(&info, vec![external("ext", Some("eng"), false)]);
        assert!(!model.select_subtitle_stream(999));
        assert!(!model.select_external_subtitle("missing.srt"));
        assert_eq!(model.subtitle, SubtitleChoice::Off);
        assert!(model.drain_commands().is_empty());
        assert!(model.select_subtitle_stream(3));
        assert!(model.select_external_subtitle("ext"));
        assert_eq!(
            model.drain_commands(),
            vec![
                TrackCommand::Engine(EngineCommand::SelectSubtitleTrack(TrackSelection::Stream(
                    3
                ))),
                TrackCommand::Engine(EngineCommand::SelectSubtitleTrack(TrackSelection::Disabled)),
                TrackCommand::ExternalSubtitle("ext".into()),
            ]
        );
        model.select_subtitle_off();
        assert_eq!(model.subtitle, SubtitleChoice::Off);
    }

    #[test]
    fn stale_subtitle_index_enters_cycle_from_the_edges() {
        let info = media(
            vec![],
            vec![track(3, None, None), track(4, None, None)],
            vec![],
        );
        let mut model = new_model(&info, vec![]);
        model.subtitle = SubtitleChoice::Embedded(999);
        model.next_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(3));
        model.subtitle = SubtitleChoice::Embedded(999);
        model.previous_subtitle();
        assert_eq!(model.subtitle, SubtitleChoice::Embedded(4));
    }

    #[test]
    fn chapter_navigation_handles_ids_bounds_and_position_sync() {
        let info = media(
            vec![],
            vec![],
            vec![
                chapter(Some(10), 0.0, 10.0),
                chapter(Some(20), 10.0, 20.0),
                chapter(Some(20), 20.0, 30.0),
            ],
        );
        let mut model = new_model(&info, vec![]);
        assert_eq!(model.chapter, None);
        assert!(model.next_chapter());
        assert_eq!(model.chapter, Some(0));
        assert!(!model.previous_chapter(), "first chapter has no previous");
        assert_eq!(model.chapter, Some(0));
        model.chapter = None;
        assert!(model.previous_chapter(), "no chapter starts at the last");
        assert_eq!(model.chapter, Some(2));
        assert!(model.select_chapter_by_id(20), "first duplicate id wins");
        assert_eq!(model.chapter, Some(1));
        assert!(!model.select_chapter_by_id(999));
        assert!(!model.select_chapter(usize::MAX));
        assert_eq!(model.chapter, Some(1));
        assert!(model.next_chapter());
        assert!(!model.next_chapter(), "last chapter has no next");
        model.sync_position(25.0);
        assert_eq!(model.chapter, Some(2));
        model.sync_position(f64::NAN);
        assert_eq!(model.chapter, Some(2), "non-finite position is ignored");
        model.sync_position(10.0);
        assert_eq!(
            model.chapter,
            Some(1),
            "exact start selects the new chapter"
        );
        assert_eq!(
            model.drain_commands(),
            vec![
                TrackCommand::Engine(EngineCommand::SeekChapter(0)),
                TrackCommand::Engine(EngineCommand::SeekChapter(2)),
                TrackCommand::Engine(EngineCommand::SeekChapter(1)),
                TrackCommand::Engine(EngineCommand::SeekChapter(2)),
            ]
        );
    }

    #[test]
    fn chapter_fraction_seeks_clamp_and_validate() {
        let info = media(vec![], vec![], vec![chapter(Some(1), 10.0, 20.0)]);
        let mut model = new_model(&info, vec![]);
        assert!(
            !model.seek_current_chapter_fraction(0.5),
            "no current chapter"
        );
        assert!(!model.seek_chapter_fraction(1, 0.5));
        assert!(model.select_chapter(0));
        model.drain_commands();
        assert!(model.seek_chapter_fraction(0, 0.25));
        assert_eq!(
            model.drain_commands(),
            vec![TrackCommand::SeekSeconds(12.5)]
        );
        assert!(model.seek_current_chapter_fraction(2.0));
        assert_eq!(
            model.drain_commands(),
            vec![TrackCommand::SeekSeconds(20.0)]
        );
        assert!(model.seek_chapter_fraction(0, -1.0));
        assert_eq!(
            model.drain_commands(),
            vec![TrackCommand::SeekSeconds(10.0)]
        );
        assert!(model.seek_chapter_fraction(0, f64::NAN));
        assert_eq!(
            model.drain_commands(),
            vec![TrackCommand::SeekSeconds(10.0)]
        );
    }

    #[test]
    fn per_file_restore_validates_stale_indices_and_languages() {
        let first = media(
            vec![track(1, Some("eng"), None), track(2, Some("fra"), None)],
            vec![track(3, Some("eng"), None), track(4, Some("fra"), None)],
            vec![],
        );
        let mut model = TrackModel::default();
        model.load_media(
            &first,
            vec![external("a.srt", Some("fra"), false)],
            "first.mkv",
            LanguagePreferences::default(),
        );
        model.drain_commands();
        model.select_audio_stream(2);
        model.select_external_subtitle("a.srt");
        model.drain_commands();

        let second = media(
            vec![track(8, Some("eng"), None)],
            vec![track(9, Some("eng"), None)],
            vec![],
        );
        let prefs = LanguagePreferences {
            preferred_audio_language: Some("eng"),
            preferred_subtitle_language: Some("eng"),
            ..LanguagePreferences::default()
        };
        model.load_media(&second, vec![], "second.mkv", prefs);
        assert_eq!(
            model.audio,
            TrackSelection::Stream(8),
            "fallback for stale audio index"
        );
        assert_eq!(
            model.subtitle,
            SubtitleChoice::Embedded(9),
            "fallback for stale external id"
        );
        assert_eq!(
            model.saved.get("first.mkv"),
            Some(&FileSelection {
                audio: TrackSelection::Stream(2),
                subtitle: SubtitleChoice::External("a.srt".into()),
            })
        );
        model.drain_commands();

        model.load_media(
            &first,
            vec![external("a.srt", Some("fra"), false)],
            "first.mkv",
            prefs,
        );
        assert_eq!(model.audio, TrackSelection::Stream(2));
        assert_eq!(model.subtitle, SubtitleChoice::External("a.srt".into()));
        model.remember("snapshot");
        assert_eq!(
            model.saved.get("snapshot").map(|s| s.audio),
            Some(TrackSelection::Stream(2))
        );
    }

    #[test]
    fn empty_media_is_inert() {
        let info = media(vec![], vec![], vec![]);
        let mut model = new_model(&info, vec![]);
        model.next_audio();
        model.previous_audio();
        model.next_subtitle();
        model.previous_subtitle();
        model.toggle_subtitle();
        model.select_audio_off();
        model.select_audio_language("eng", LanguagePreferences::default());
        model.select_subtitle_language("eng", LanguagePreferences::default());
        assert!(!model.select_audio_stream(0));
        assert!(!model.select_subtitle_stream(0));
        assert!(!model.select_external_subtitle("none"));
        assert!(!model.next_chapter());
        assert!(!model.previous_chapter());
        assert!(!model.select_chapter(0));
        assert!(!model.select_chapter_by_id(1));
        model.sync_position(1.0);
        assert!(!model.seek_current_chapter_fraction(0.5));
        assert_eq!(model.audio, TrackSelection::Auto);
        assert_eq!(model.subtitle, SubtitleChoice::Off);
        assert_eq!(model.chapter, None);
        assert_eq!(
            model.drain_commands(),
            vec![
                TrackCommand::Engine(EngineCommand::SelectAudioTrack(TrackSelection::Disabled)),
                TrackCommand::Engine(EngineCommand::SelectAudioTrack(TrackSelection::Auto)),
            ],
            "only explicit selections emit commands"
        );
    }

    #[test]
    fn command_queue_drains_without_replaying() {
        let info = media(
            vec![track(1, None, None)],
            vec![],
            vec![chapter(Some(1), 0.0, 5.0)],
        );
        let mut model = TrackModel::default();
        model.load_media(&info, vec![], "a.mkv", LanguagePreferences::default());
        assert!(!model.commands.is_empty());
        let first = model.drain_commands();
        assert_eq!(first.len(), 2);
        assert!(model.commands.is_empty());
        assert!(model.drain_commands().is_empty());
        assert!(model.next_chapter());
        assert_eq!(
            model.drain_commands(),
            vec![TrackCommand::Engine(EngineCommand::SeekChapter(0))]
        );
    }
}
