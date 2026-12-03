//! UI-free state model for the settings pages.
//!
//! A GPUI layer can render rows from [`SettingsUiState`] and feed edits back
//! through the typed setters, but this module never opens a window, writes a
//! settings file, or talks to the credential store. It snapshots [`Settings`],
//! stages edits, and reports dirty rows/validation errors for the caller.
//!
//! Two storage layers are deliberately separate:
//!  * typed settings fields use a plain before/after diff of [`Settings`];
//!  * the advanced mpv table is delegated to [`OptionEditorState`], so its
//!    reserved-name, size and choice rules stay in one place.
//!
//! Keybindings are staged as action-name -> chord maps and resolved through
//! [`Keymap`]; credential rows carry presence only, never a secret.

use std::cell::OnceCell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use crate::display::SmoothMotion;
use crate::keymap::{Action, KeyChord, Keymap};
use crate::mpv::RESERVED;
use crate::mpv_options::{MpvOption, MPV_OPTIONS};
use crate::settings::{BackendKind, Settings};
use crate::settings_editor::OptionEditorState;

/// Stable identifier of a row, e.g. `playback.volume`, `mpv.audio-buffer` or
/// `key.play_pause`. Ids are derived from field/option/action names so they do
/// not shift when a search filter hides rows.
pub type RowId = String;

/// The eight ordered settings pages.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PageId {
    General,
    Playback,
    Video,
    Audio,
    Subtitles,
    Library,
    Network,
    Advanced,
}

impl PageId {
    pub const ALL: &'static [Self] = &[
        Self::General,
        Self::Playback,
        Self::Video,
        Self::Audio,
        Self::Subtitles,
        Self::Library,
        Self::Network,
        Self::Advanced,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::General => "general",
            Self::Playback => "playback",
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Subtitles => "subtitles",
            Self::Library => "library",
            Self::Network => "network",
            Self::Advanced => "advanced",
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Playback => "Playback",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Subtitles => "Subtitles",
            Self::Library => "Library",
            Self::Network => "Network",
            Self::Advanced => "Advanced",
        }
    }

    /// Tab forward, wrapping at the last page.
    pub fn next(self) -> Self {
        let index = Self::ALL.iter().position(|p| *p == self).unwrap_or(0);
        Self::ALL[(index + 1) % Self::ALL.len()]
    }

    /// Tab backward, wrapping at the first page.
    pub fn prev(self) -> Self {
        let index = Self::ALL.iter().position(|p| *p == self).unwrap_or(0);
        Self::ALL[(index + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// How a row is edited and rendered.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowKind {
    Toggle,
    Choice,
    Text,
    Path,
    Number,
    Keybinding,
    /// A presence flag only. The secret itself is never held here.
    Credential,
    /// A button with no value; the caller wires the command.
    Action,
}

impl RowKind {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Toggle => "toggle",
            Self::Choice => "choice",
            Self::Text => "text",
            Self::Path => "path",
            Self::Number => "number",
            Self::Keybinding => "keybinding",
            Self::Credential => "credential",
            Self::Action => "action",
        }
    }
}

/// Boolean-only view of a stored credential. There is no value variant for a
/// secret, so neither [`RowValue`] nor the state's `Debug` output can leak one.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialPresence {
    Configured,
    Missing,
}

impl CredentialPresence {
    pub const fn is_configured(self) -> bool {
        matches!(self, Self::Configured)
    }
}

/// Staged value of a row. Numbers use `f64` because the UI edits floats and
/// integer fields (`last_stream_height`) round on write.
#[derive(Clone, Debug, PartialEq)]
pub enum RowValue {
    Toggle(bool),
    Choice(String),
    Text(String),
    Path(String),
    Number(f64),
    Keybinding(String),
    Credential(CredentialPresence),
    /// Action rows hold no value.
    Trigger,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathKind {
    Any,
    File,
    Dir,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathRule {
    pub kind: PathKind,
    pub must_exist: bool,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NumberRule {
    pub min: f64,
    pub max: f64,
}

/// One row on a page. `label` is the only search target; ids are stable.
#[derive(Clone, Debug)]
pub struct Row {
    pub id: RowId,
    pub label: String,
    pub page: PageId,
    pub kind: RowKind,
    pub choices: Vec<String>,
    pub path_rule: Option<PathRule>,
    pub number_rule: Option<NumberRule>,
    /// Set when the row cannot be edited in this state model.
    pub readonly_reason: Option<String>,
    mapping: RowMapping,
}

#[derive(Clone, Copy, Debug)]
enum Field {
    Backend,
    MpvPath,
    YtdlpPath,
    Cookies,
    LastStreamHeight,
    Volume,
    Muted,
    Speed,
    Hwdec,
    SmoothMotion,
    LoopFile,
    AlwaysOnTop,
    RememberPosition,
    OscAutohideSecs,
    Subtitles,
    SubtitleScale,
    PreferredAudioLanguage,
    PreferredSubtitleLanguage,
    ScreenshotDir,
    WindowTransparent,
    Mica,
    ForwardUnmatchedKeys,
}

#[derive(Clone, Debug)]
enum RowMapping {
    Typed(Field),
    Mpv(String),
    Key(Action),
    /// The credential id is a stable row key; presence comes from the caller.
    Credential(String),
    Trigger,
}

fn typed_row(page: PageId, id: &str, label: &str, kind: RowKind, field: Field) -> Row {
    Row {
        id: id.into(),
        label: label.into(),
        page,
        kind,
        choices: Vec::new(),
        path_rule: None,
        number_rule: None,
        readonly_reason: None,
        mapping: RowMapping::Typed(field),
    }
}

fn choice_row(page: PageId, id: &str, label: &str, field: Field, choices: &[&str]) -> Row {
    let mut row = typed_row(page, id, label, RowKind::Choice, field);
    row.choices = choices.iter().map(|value| (*value).to_owned()).collect();
    row
}

fn number_row(page: PageId, id: &str, label: &str, field: Field, min: f64, max: f64) -> Row {
    let mut row = typed_row(page, id, label, RowKind::Number, field);
    row.number_rule = Some(NumberRule { min, max });
    row
}

fn path_row(page: PageId, id: &str, label: &str, field: Field, kind: PathKind) -> Row {
    let mut row = typed_row(page, id, label, RowKind::Path, field);
    row.path_rule = Some(PathRule {
        kind,
        must_exist: false,
    });
    row
}

fn mpv_row(option: &MpvOption) -> Row {
    let kind = if !option.choices.is_empty() {
        RowKind::Choice
    } else if !option.takes_value {
        RowKind::Toggle
    } else {
        RowKind::Text
    };
    Row {
        id: format!("mpv.{}", option.name),
        label: option.name.to_owned(),
        page: PageId::Advanced,
        kind,
        choices: option
            .choices
            .iter()
            .map(|value| (*value).to_owned())
            .collect(),
        path_rule: None,
        number_rule: None,
        readonly_reason: RESERVED
            .iter()
            .any(|reserved| reserved.eq_ignore_ascii_case(option.name))
            .then(|| "owned by Nova and cannot be edited here".to_owned()),
        mapping: RowMapping::Mpv(option.name.to_owned()),
    }
}

fn key_row(action: Action) -> Row {
    Row {
        id: format!("key.{}", action.name()),
        label: format!("{} shortcut", action.name().replace('_', " ")),
        page: PageId::Advanced,
        kind: RowKind::Keybinding,
        choices: Vec::new(),
        path_rule: None,
        number_rule: None,
        readonly_reason: None,
        mapping: RowMapping::Key(action),
    }
}

fn credential_row(page: PageId, id: &str, label: &str, key: &str) -> Row {
    Row {
        id: id.into(),
        label: label.into(),
        page,
        kind: RowKind::Credential,
        choices: Vec::new(),
        path_rule: None,
        number_rule: None,
        readonly_reason: Some("managed by Windows Credential Manager".into()),
        mapping: RowMapping::Credential(key.into()),
    }
}

fn trigger_row(page: PageId, id: &str, label: &str) -> Row {
    Row {
        id: id.into(),
        label: label.into(),
        page,
        kind: RowKind::Action,
        choices: Vec::new(),
        path_rule: None,
        number_rule: None,
        readonly_reason: None,
        mapping: RowMapping::Trigger,
    }
}

/// All rows in stable order: typed rows page by page, then the mpv option table
/// in metadata order, then one keybinding row per action.
pub fn rows() -> Vec<Row> {
    use PageId::*;
    let mut rows = vec![
        choice_row(
            General,
            "general.backend",
            "Backend",
            Field::Backend,
            &["auto", "native", "mpv"],
        ),
        path_row(
            General,
            "general.mpv_path",
            "mpv executable",
            Field::MpvPath,
            PathKind::File,
        ),
        path_row(
            General,
            "general.ytdlp_path",
            "yt-dlp executable",
            Field::YtdlpPath,
            PathKind::File,
        ),
        typed_row(
            General,
            "general.cookies",
            "Browser for cookies",
            RowKind::Text,
            Field::Cookies,
        ),
        typed_row(
            General,
            "general.always_on_top",
            "Always on top",
            RowKind::Toggle,
            Field::AlwaysOnTop,
        ),
        typed_row(
            General,
            "general.window_transparent",
            "Transparent window",
            RowKind::Toggle,
            Field::WindowTransparent,
        ),
        typed_row(
            General,
            "general.mica",
            "Mica backdrop",
            RowKind::Toggle,
            Field::Mica,
        ),
        typed_row(
            General,
            "general.forward_unmatched_keys",
            "Forward unmatched keys to mpv scripts",
            RowKind::Toggle,
            Field::ForwardUnmatchedKeys,
        ),
        trigger_row(General, "general.restore_defaults", "Restore defaults"),
        number_row(
            Playback,
            "playback.volume",
            "Volume",
            Field::Volume,
            0.0,
            1.0,
        ),
        typed_row(
            Playback,
            "playback.muted",
            "Muted",
            RowKind::Toggle,
            Field::Muted,
        ),
        number_row(
            Playback,
            "playback.speed",
            "Speed",
            Field::Speed,
            0.05,
            16.0,
        ),
        typed_row(
            Playback,
            "playback.hwdec",
            "Hardware decoding",
            RowKind::Toggle,
            Field::Hwdec,
        ),
        choice_row(
            Playback,
            "playback.smooth_motion",
            "Smooth motion (native)",
            Field::SmoothMotion,
            &["off", "60", "120", "display"],
        ),
        typed_row(
            Playback,
            "playback.loop_file",
            "Loop file",
            RowKind::Toggle,
            Field::LoopFile,
        ),
        typed_row(
            Playback,
            "playback.remember_position",
            "Remember position",
            RowKind::Toggle,
            Field::RememberPosition,
        ),
        number_row(
            Playback,
            "playback.osc_autohide_secs",
            "Controls autohide (seconds)",
            Field::OscAutohideSecs,
            0.0,
            30.0,
        ),
        number_row(
            Playback,
            "playback.last_stream_height",
            "Preferred stream height (0 = ask)",
            Field::LastStreamHeight,
            0.0,
            4320.0,
        ),
        path_row(
            Video,
            "video.screenshot_dir",
            "Screenshot folder",
            Field::ScreenshotDir,
            PathKind::Dir,
        ),
        typed_row(
            Audio,
            "audio.preferred_language",
            "Preferred audio language",
            RowKind::Text,
            Field::PreferredAudioLanguage,
        ),
        typed_row(
            Subtitles,
            "subtitles.enabled",
            "Subtitles",
            RowKind::Toggle,
            Field::Subtitles,
        ),
        number_row(
            Subtitles,
            "subtitles.scale",
            "Subtitle scale",
            Field::SubtitleScale,
            0.1,
            10.0,
        ),
        typed_row(
            Subtitles,
            "subtitles.preferred_language",
            "Preferred subtitle language",
            RowKind::Text,
            Field::PreferredSubtitleLanguage,
        ),
        credential_row(Library, "credential.tmdb", "TMDB API key", "tmdb"),
        credential_row(Library, "credential.tvdb", "TVDB API key", "tvdb"),
        trigger_row(Library, "library.scan", "Scan library"),
        credential_row(Network, "credential.smb", "SMB credentials", "smb"),
        credential_row(Network, "credential.webdav", "WebDAV credentials", "webdav"),
        trigger_row(Network, "network.test", "Test connection"),
    ];
    rows.extend(MPV_OPTIONS.iter().map(mpv_row));
    rows.extend(Action::ALL.iter().copied().map(key_row));
    rows
}

fn backend_name(kind: BackendKind) -> &'static str {
    match kind {
        BackendKind::Auto => "auto",
        BackendKind::Native => "native",
        BackendKind::Mpv => "mpv",
    }
}

fn backend_from_name(name: &str) -> Option<BackendKind> {
    match name {
        "auto" => Some(BackendKind::Auto),
        "native" => Some(BackendKind::Native),
        "mpv" => Some(BackendKind::Mpv),
        _ => None,
    }
}

fn smooth_motion_name(value: SmoothMotion) -> &'static str {
    match value {
        SmoothMotion::Off => "off",
        SmoothMotion::Fps60 => "60",
        SmoothMotion::Fps120 => "120",
        SmoothMotion::Display => "display",
    }
}

fn smooth_motion_from_name(name: &str) -> Option<SmoothMotion> {
    match name {
        "off" => Some(SmoothMotion::Off),
        "60" => Some(SmoothMotion::Fps60),
        "120" => Some(SmoothMotion::Fps120),
        "display" => Some(SmoothMotion::Display),
        _ => None,
    }
}

fn read_field(settings: &Settings, field: Field) -> RowValue {
    match field {
        Field::Backend => RowValue::Choice(backend_name(settings.backend).into()),
        Field::MpvPath => RowValue::Path(settings.mpv_path.clone()),
        Field::YtdlpPath => RowValue::Path(settings.ytdlp_path.clone()),
        Field::Cookies => RowValue::Text(settings.ytdlp_cookies_from_browser.clone()),
        Field::LastStreamHeight => {
            RowValue::Number(settings.last_stream_height.unwrap_or(0) as f64)
        }
        Field::Volume => RowValue::Number(settings.volume as f64),
        Field::Muted => RowValue::Toggle(settings.muted),
        Field::Speed => RowValue::Number(settings.speed as f64),
        Field::Hwdec => RowValue::Toggle(settings.hwdec),
        Field::SmoothMotion => RowValue::Choice(smooth_motion_name(settings.smooth_motion).into()),
        Field::LoopFile => RowValue::Toggle(settings.loop_file),
        Field::AlwaysOnTop => RowValue::Toggle(settings.always_on_top),
        Field::RememberPosition => RowValue::Toggle(settings.remember_position),
        Field::OscAutohideSecs => RowValue::Number(settings.osc_autohide_secs as f64),
        Field::Subtitles => RowValue::Toggle(settings.subtitles),
        Field::SubtitleScale => RowValue::Number(settings.subtitle_scale as f64),
        Field::PreferredAudioLanguage => RowValue::Text(settings.preferred_audio_language.clone()),
        Field::PreferredSubtitleLanguage => {
            RowValue::Text(settings.preferred_subtitle_language.clone())
        }
        Field::ScreenshotDir => RowValue::Path(
            settings
                .screenshot_dir
                .as_ref()
                .map(|path| path.to_string_lossy().into_owned())
                .unwrap_or_default(),
        ),
        Field::WindowTransparent => RowValue::Toggle(settings.window_transparent),
        Field::Mica => RowValue::Toggle(settings.mica),
        Field::ForwardUnmatchedKeys => RowValue::Toggle(settings.forward_unmatched_keys),
    }
}

fn write_field(settings: &mut Settings, field: Field, value: &RowValue) -> Result<(), String> {
    let mismatch = || format!("field {field:?} has the wrong value type");
    match field {
        Field::Backend => match value {
            RowValue::Choice(name) => {
                settings.backend =
                    backend_from_name(name).ok_or_else(|| format!("unknown backend: {name}"))?;
            }
            _ => return Err(mismatch()),
        },
        Field::MpvPath => match value {
            RowValue::Path(path) => settings.mpv_path.clone_from(path),
            _ => return Err(mismatch()),
        },
        Field::YtdlpPath => match value {
            RowValue::Path(path) => settings.ytdlp_path.clone_from(path),
            _ => return Err(mismatch()),
        },
        Field::Cookies => match value {
            RowValue::Text(text) => settings.ytdlp_cookies_from_browser.clone_from(text),
            _ => return Err(mismatch()),
        },
        Field::LastStreamHeight => match value {
            RowValue::Number(number) => {
                settings.last_stream_height = if *number <= 0.0 {
                    None
                } else {
                    Some(*number as u32)
                };
            }
            _ => return Err(mismatch()),
        },
        Field::Volume => match value {
            RowValue::Number(number) => settings.volume = *number as f32,
            _ => return Err(mismatch()),
        },
        Field::Muted => match value {
            RowValue::Toggle(flag) => settings.muted = *flag,
            _ => return Err(mismatch()),
        },
        Field::Speed => match value {
            RowValue::Number(number) => settings.speed = *number as f32,
            _ => return Err(mismatch()),
        },
        Field::Hwdec => match value {
            RowValue::Toggle(flag) => settings.hwdec = *flag,
            _ => return Err(mismatch()),
        },
        Field::SmoothMotion => match value {
            RowValue::Choice(name) => {
                settings.smooth_motion = smooth_motion_from_name(name)
                    .ok_or_else(|| format!("unknown smooth motion mode: {name}"))?;
            }
            _ => return Err(mismatch()),
        },
        Field::LoopFile => match value {
            RowValue::Toggle(flag) => settings.loop_file = *flag,
            _ => return Err(mismatch()),
        },
        Field::AlwaysOnTop => match value {
            RowValue::Toggle(flag) => settings.always_on_top = *flag,
            _ => return Err(mismatch()),
        },
        Field::RememberPosition => match value {
            RowValue::Toggle(flag) => settings.remember_position = *flag,
            _ => return Err(mismatch()),
        },
        Field::OscAutohideSecs => match value {
            RowValue::Number(number) => settings.osc_autohide_secs = *number as f32,
            _ => return Err(mismatch()),
        },
        Field::Subtitles => match value {
            RowValue::Toggle(flag) => settings.subtitles = *flag,
            _ => return Err(mismatch()),
        },
        Field::SubtitleScale => match value {
            RowValue::Number(number) => settings.subtitle_scale = *number as f32,
            _ => return Err(mismatch()),
        },
        Field::PreferredAudioLanguage => match value {
            RowValue::Text(text) => settings.preferred_audio_language.clone_from(text),
            _ => return Err(mismatch()),
        },
        Field::PreferredSubtitleLanguage => match value {
            RowValue::Text(text) => settings.preferred_subtitle_language.clone_from(text),
            _ => return Err(mismatch()),
        },
        Field::ScreenshotDir => match value {
            RowValue::Path(path) => {
                settings.screenshot_dir = if path.is_empty() {
                    None
                } else {
                    Some(PathBuf::from(path))
                };
            }
            _ => return Err(mismatch()),
        },
        Field::WindowTransparent => match value {
            RowValue::Toggle(flag) => settings.window_transparent = *flag,
            _ => return Err(mismatch()),
        },
        Field::Mica => match value {
            RowValue::Toggle(flag) => settings.mica = *flag,
            _ => return Err(mismatch()),
        },
        Field::ForwardUnmatchedKeys => match value {
            RowValue::Toggle(flag) => settings.forward_unmatched_keys = *flag,
            _ => return Err(mismatch()),
        },
    }
    Ok(())
}

/// Staged changes against the committed snapshot. `mpv` values use `None` for
/// "remove the option, let mpv's default apply"; `keys` holds before/after
/// chord lists keyed by action name.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Diff {
    pub typed: BTreeMap<RowId, (RowValue, RowValue)>,
    pub mpv: BTreeMap<String, Option<String>>,
    pub keys: BTreeMap<String, (Vec<String>, Vec<String>)>,
}

impl Diff {
    pub fn is_empty(&self) -> bool {
        self.typed.is_empty() && self.mpv.is_empty() && self.keys.is_empty()
    }

    pub fn len(&self) -> usize {
        self.typed.len() + self.mpv.len() + self.keys.len()
    }
}

/// Page/row cursor focus. The last focused row is remembered per page so
/// returning to a page restores the same row even after filtering.
#[derive(Clone, Debug)]
pub struct Navigation {
    pub page: PageId,
    pub cursor: usize,
    focus: BTreeMap<PageId, RowId>,
}

impl Default for Navigation {
    fn default() -> Self {
        Self {
            page: PageId::General,
            cursor: 0,
            focus: BTreeMap::new(),
        }
    }
}

impl Navigation {
    pub fn remember(&mut self, visible: &[RowId]) {
        if let Some(id) = visible.get(self.cursor) {
            self.focus.insert(self.page, id.clone());
        }
    }

    pub fn restore(&mut self, visible: &[RowId]) {
        self.cursor = self
            .focus
            .get(&self.page)
            .and_then(|id| visible.iter().position(|row| row == id))
            .unwrap_or(0)
            .min(visible.len().saturating_sub(1));
    }

    pub fn clamp(&mut self, len: usize) {
        self.cursor = self.cursor.min(len.saturating_sub(1));
    }

    pub fn move_up(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn move_down(&mut self, len: usize) {
        if len > 0 {
            self.cursor = (self.cursor + 1).min(len - 1);
        }
    }
}

/// Rows advanced by one PageUp/PageDown key press.
pub const PAGE_STEP: usize = 10;

/// The whole UI-free state: an original snapshot, a committed snapshot, and a
/// draft. `apply` moves draft changes into committed; `reset` discards draft
/// changes; `revert` restores committed (and draft) from the original snapshot.
#[derive(Clone, Debug)]
pub struct SettingsUiState {
    rows: Vec<Row>,
    row_index: BTreeMap<RowId, usize>,
    visible: Vec<RowId>,
    open: Settings,
    open_keys: BTreeMap<String, Vec<String>>,
    base: Settings,
    draft: Settings,
    mpv: OptionEditorState,
    key_base: BTreeMap<String, Vec<String>>,
    key_draft: BTreeMap<String, Vec<String>>,
    credential: BTreeMap<RowId, bool>,
    errors: BTreeMap<RowId, String>,
    /// Rebuilt after an edit, not on every render; the Advanced page has 782
    /// rows and the render loop asks for these on each frame.
    dirty_cache: OnceCell<BTreeSet<RowId>>,
    errors_cache: OnceCell<BTreeMap<RowId, String>>,
    query: String,
    nav: Navigation,
}

impl SettingsUiState {
    /// Snapshot `settings` and the caller's current keymap. Nothing is written
    /// or dispatched here; the caller keeps ownership of persistence.
    pub fn new(settings: &Settings, keymap: &Keymap) -> Self {
        let rows = rows();
        let row_index = rows
            .iter()
            .enumerate()
            .map(|(index, row)| (row.id.clone(), index))
            .collect();
        let credential = rows
            .iter()
            .filter(|row| row.kind == RowKind::Credential)
            .map(|row| (row.id.clone(), false))
            .collect();
        let keys = keymap.to_map();
        let nav = Navigation::default();
        let visible = Self::visible_for(&rows, "", nav.page);
        Self {
            rows,
            row_index,
            visible,
            open: settings.clone(),
            open_keys: keys.clone(),
            base: settings.clone(),
            draft: settings.clone(),
            mpv: OptionEditorState::new(settings),
            key_base: keys.clone(),
            key_draft: keys,
            credential,
            errors: BTreeMap::new(),
            dirty_cache: OnceCell::new(),
            errors_cache: OnceCell::new(),
            query: String::new(),
            nav,
        }
    }

    fn visible_for(rows: &[Row], query: &str, page: PageId) -> Vec<RowId> {
        let query = query.trim().to_ascii_lowercase();
        rows.iter()
            .filter(|row| row.page == page)
            .filter(|row| query.is_empty() || row.label.to_ascii_lowercase().contains(&query))
            .map(|row| row.id.clone())
            .collect()
    }

    /// Settings as they were when the page opened (target of `revert`).
    pub fn opened(&self) -> &Settings {
        &self.open
    }

    /// Settings with every applied change (the state a caller would save).
    pub fn committed(&self) -> &Settings {
        &self.base
    }

    pub fn rows(&self) -> &[Row] {
        &self.rows
    }

    pub fn row(&self, id: &str) -> Option<&Row> {
        self.row_index.get(id).map(|index| &self.rows[*index])
    }

    pub fn rows_on_page(&self, page: PageId) -> Vec<&Row> {
        self.rows.iter().filter(|row| row.page == page).collect()
    }

    /// Staged value of a row; `None` for action rows.
    pub fn value(&self, id: &str) -> Option<RowValue> {
        let row = self.row(id)?;
        Some(match row.mapping {
            RowMapping::Typed(field) => read_field(&self.draft, field),
            RowMapping::Mpv(ref name) => match self.mpv.value(name) {
                Some(raw) => match row.kind {
                    RowKind::Toggle => RowValue::Toggle(matches!(
                        raw.to_ascii_lowercase().as_str(),
                        "yes" | "true" | "on" | "1"
                    )),
                    RowKind::Choice => RowValue::Choice(raw.to_owned()),
                    _ => RowValue::Text(raw.to_owned()),
                },
                None => match row.kind {
                    RowKind::Toggle => RowValue::Toggle(false),
                    _ => RowValue::Text(String::new()),
                },
            },
            RowMapping::Key(action) => RowValue::Keybinding(
                self.key_draft
                    .get(action.name())
                    .and_then(|chords| chords.first())
                    .cloned()
                    .unwrap_or_default(),
            ),
            RowMapping::Credential(_) => RowValue::Credential(
                self.credential_presence(id)
                    .unwrap_or(CredentialPresence::Missing),
            ),
            RowMapping::Trigger => return None,
        })
    }

    /// The caller-side credential key behind a presence row, so the UI can
    /// route "set/clear" commands without the state model holding a secret.
    pub fn credential_key(&self, id: &str) -> Option<&str> {
        match &self.row(id)?.mapping {
            RowMapping::Credential(key) => Some(key),
            _ => None,
        }
    }

    pub fn credential_presence(&self, id: &str) -> Option<CredentialPresence> {
        if self.row(id)?.kind != RowKind::Credential {
            return None;
        }
        self.credential.get(id).map(|present| {
            if *present {
                CredentialPresence::Configured
            } else {
                CredentialPresence::Missing
            }
        })
    }

    /// Refresh presence flags from a caller-side probe. Only booleans cross
    /// this boundary; no secret is read, stored or logged.
    pub fn refresh_credentials(&mut self, presence: impl IntoIterator<Item = (RowId, bool)>) {
        for (id, present) in presence {
            if self.credential.contains_key(&id) {
                self.credential.insert(id, present);
            }
        }
    }

    /// Resolve the draft keymap. Invalid chords are rejected on set, but a
    /// caller may still want the map to inspect conflicts.
    pub fn keymap(&self) -> Result<Keymap, crate::keymap::KeyError> {
        Keymap::from_map(&self.key_draft)
    }

    /// Resolve the last applied keymap.
    pub fn committed_keymap(&self) -> Result<Keymap, crate::keymap::KeyError> {
        Keymap::from_map(&self.key_base)
    }

    /// Rebase the key snapshots onto a host-provided map. Staged overrides
    /// survive while the host has not changed that action, so an external
    /// keymap update cannot silently discard a user's pending edit.
    pub fn update_keymap(&mut self, keymap: &Keymap) {
        self.invalidate();
        let fresh = keymap.to_map();
        let staged: BTreeMap<String, Vec<String>> = self
            .key_draft
            .iter()
            .filter(|(name, chords)| self.key_base.get(*name) != Some(*chords))
            .map(|(name, chords)| (name.clone(), chords.clone()))
            .collect();
        self.open_keys = fresh.clone();
        self.key_base = fresh.clone();
        self.key_draft = fresh;
        for (name, chords) in staged {
            self.key_draft.insert(name, chords);
        }
        self.errors.retain(|id, _| !id.starts_with("key."));
    }

    // ---- editing -------------------------------------------------------

    pub fn set_toggle(&mut self, id: &str, value: bool) -> Result<(), String> {
        self.stage(id, RowValue::Toggle(value))
    }

    pub fn set_text(&mut self, id: &str, value: &str) -> Result<(), String> {
        self.stage(id, RowValue::Text(value.to_owned()))
    }

    pub fn set_choice(&mut self, id: &str, value: &str) -> Result<(), String> {
        self.stage(id, RowValue::Choice(value.to_owned()))
    }

    pub fn set_path(&mut self, id: &str, value: &str) -> Result<(), String> {
        self.stage(id, RowValue::Path(value.to_owned()))
    }

    pub fn set_number(&mut self, id: &str, value: f64) -> Result<(), String> {
        self.stage(id, RowValue::Number(value))
    }

    /// An empty chord removes this action's override, restoring its default.
    pub fn set_keybinding(&mut self, id: &str, chord: &str) -> Result<(), String> {
        self.stage(id, RowValue::Keybinding(chord.to_owned()))
    }

    fn stage(&mut self, id: &str, value: RowValue) -> Result<(), String> {
        self.invalidate();
        let Some(row) = self.row(id).cloned() else {
            return Err(format!("unknown row: {id}"));
        };
        if let Some(reason) = self.disabled_reason(id) {
            self.errors.insert(id.to_owned(), reason.clone());
            return Err(reason);
        }
        if let Err(error) = validate_value(&row, &value) {
            self.errors.insert(id.to_owned(), error.clone());
            return Err(error);
        }
        match row.mapping {
            RowMapping::Typed(field) => write_field(&mut self.draft, field, &value)?,
            RowMapping::Mpv(name) => {
                let raw = mpv_raw(&value);
                self.mpv.set_value(&name, raw)?;
            }
            RowMapping::Key(action) => {
                let RowValue::Keybinding(chord) = &value else {
                    return Err(format!("row {id} is not a keybinding"));
                };
                let canonical = if chord.trim().is_empty() {
                    String::new()
                } else {
                    KeyChord::parse(chord)
                        .map_err(|error| error.to_string())?
                        .to_string()
                };
                if canonical.is_empty() {
                    self.key_draft.remove(action.name());
                } else {
                    self.key_draft
                        .insert(action.name().to_owned(), vec![canonical]);
                }
            }
            RowMapping::Credential(_) | RowMapping::Trigger => {
                return Err(format!("row {id} is read-only"));
            }
        }
        self.errors.remove(id);
        Ok(())
    }

    /// Static reason, plus two context-dependent locks the UI can explain.
    pub fn disabled_reason(&self, id: &str) -> Option<String> {
        let row = self.row(id)?;
        if let Some(reason) = &row.readonly_reason {
            return Some(reason.clone());
        }
        match id {
            "general.mpv_path" if self.draft.backend == BackendKind::Native => {
                Some("only used with the mpv backend".into())
            }
            "playback.volume" if self.draft.muted => Some("unmute to adjust volume".into()),
            _ => None,
        }
    }

    pub fn validation_error(&self, id: &str) -> Option<String> {
        if let Some(error) = self.errors.get(id) {
            return Some(error.clone());
        }
        self.validation_errors_ref().get(id).cloned()
    }

    pub fn validation_errors(&self) -> BTreeMap<RowId, String> {
        self.validation_errors_ref().clone()
    }

    /// Cached view of [`Self::validation_errors`] for the render loop.
    pub fn validation_errors_ref(&self) -> &BTreeMap<RowId, String> {
        self.errors_cache.get_or_init(|| {
            let mut errors = self.errors.clone();
            errors.extend(self.key_conflict_errors());
            errors
        })
    }

    fn key_conflict_errors(&self) -> BTreeMap<RowId, String> {
        let mut errors = BTreeMap::new();
        if let Ok(keymap) = Keymap::from_map(&self.key_draft) {
            for conflict in keymap.conflicts() {
                let message = conflict.to_string();
                for action in [conflict.first, conflict.second] {
                    errors
                        .entry(format!("key.{}", action.name()))
                        .or_insert_with(|| message.clone());
                }
            }
        }
        errors
    }

    // ---- filter and navigation -----------------------------------------

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn set_query(&mut self, query: impl Into<String>) {
        let current = self.focused_row();
        self.query = query.into();
        self.visible = Self::visible_for(&self.rows, &self.query, self.nav.page);
        self.nav.clamp(self.visible.len());
        if let Some(id) = current {
            if let Some(position) = self.visible.iter().position(|row| row == &id) {
                self.nav.cursor = position;
                self.nav.focus.insert(self.nav.page, id);
            }
        }
    }

    /// Matching row ids in stable order, optionally scoped to one page.
    /// Only labels are searched, so ids never shift with the filter.
    pub fn filter(&self, query: &str, page: Option<PageId>) -> Vec<RowId> {
        let query = query.trim().to_ascii_lowercase();
        self.rows
            .iter()
            .filter(|row| page.is_none_or(|page| row.page == page))
            .filter(|row| query.is_empty() || row.label.to_ascii_lowercase().contains(&query))
            .map(|row| row.id.clone())
            .collect()
    }

    pub fn visible_rows(&self) -> Vec<RowId> {
        self.visible.clone()
    }

    /// Cached view of [`Self::visible_rows`] for the render loop.
    pub fn visible_rows_ref(&self) -> &[RowId] {
        &self.visible
    }

    pub fn navigation(&self) -> &Navigation {
        &self.nav
    }

    pub fn focused_row(&self) -> Option<RowId> {
        self.visible.get(self.nav.cursor).cloned()
    }

    pub fn move_up(&mut self) {
        self.nav.move_up();
    }

    pub fn move_down(&mut self) {
        let len = self.visible.len();
        self.nav.move_down(len);
    }

    pub fn page_up(&mut self) {
        self.nav.cursor = self.nav.cursor.saturating_sub(PAGE_STEP);
    }

    pub fn page_down(&mut self) {
        let len = self.visible.len();
        if len > 0 {
            self.nav.cursor = (self.nav.cursor + PAGE_STEP).min(len - 1);
        }
    }

    pub fn select_page(&mut self, page: PageId) {
        self.nav.remember(&self.visible);
        self.nav.page = page;
        self.visible = Self::visible_for(&self.rows, &self.query, page);
        self.nav.restore(&self.visible);
    }

    /// Tab forward between pages.
    pub fn next_page(&mut self) {
        let page = self.nav.page.next();
        self.select_page(page);
    }

    /// Tab backward between pages.
    pub fn prev_page(&mut self) {
        let page = self.nav.page.prev();
        self.select_page(page);
    }

    pub fn focus_row(&mut self, id: &str) -> bool {
        let Some(row) = self.row(id).cloned() else {
            return false;
        };
        self.select_page(row.page);
        let Some(position) = self.visible.iter().position(|row| row == id) else {
            return false;
        };
        self.nav.cursor = position;
        self.nav.focus.insert(row.page, id.to_owned());
        true
    }

    // ---- dirty tracking -------------------------------------------------

    pub fn is_dirty(&self) -> bool {
        !self.dirty_rows_ref().is_empty()
    }

    pub fn diff(&self) -> Diff {
        let mut typed = BTreeMap::new();
        for row in &self.rows {
            if let RowMapping::Typed(field) = row.mapping {
                let before = read_field(&self.base, field);
                let after = read_field(&self.draft, field);
                if before != after {
                    typed.insert(row.id.clone(), (before, after));
                }
            }
        }
        let mpv = self.mpv.diff();
        let mut keys = BTreeMap::new();
        for name in self.key_base.keys().chain(self.key_draft.keys()) {
            let before = self.key_base.get(name).cloned().unwrap_or_default();
            let after = self.key_draft.get(name).cloned().unwrap_or_default();
            if before != after {
                keys.insert(name.clone(), (before, after));
            }
        }
        Diff { typed, mpv, keys }
    }

    pub fn dirty_rows(&self) -> Vec<RowId> {
        self.dirty_rows_ref().iter().cloned().collect()
    }

    /// Cached view of [`Self::dirty_rows`] for the render loop.
    pub fn dirty_rows_ref(&self) -> &BTreeSet<RowId> {
        self.dirty_cache.get_or_init(|| {
            let diff = self.diff();
            let mut ids: BTreeSet<RowId> = diff.typed.keys().cloned().collect();
            ids.extend(diff.mpv.keys().map(|name| format!("mpv.{name}")));
            ids.extend(diff.keys.keys().map(|name| format!("key.{name}")));
            ids
        })
    }

    /// Every staged mutation funnels through here, so the render loop never
    /// rebuilds the dirty set or the error map.
    fn invalidate(&mut self) {
        self.dirty_cache.take();
        self.errors_cache.take();
    }

    fn diff_for(&self, ids: &[RowId]) -> Diff {
        let set: BTreeSet<&str> = ids.iter().map(String::as_str).collect();
        let full = self.diff();
        Diff {
            typed: full
                .typed
                .into_iter()
                .filter(|(id, _)| set.contains(id.as_str()))
                .collect(),
            mpv: full
                .mpv
                .into_iter()
                .filter(|(name, _)| {
                    let id = format!("mpv.{name}");
                    set.contains(id.as_str())
                })
                .collect(),
            keys: full
                .keys
                .into_iter()
                .filter(|(name, _)| {
                    let id = format!("key.{name}");
                    set.contains(id.as_str())
                })
                .collect(),
        }
    }

    // ---- apply / reset / revert ----------------------------------------

    /// Apply one row's staged value to the committed snapshot. Returns what
    /// was applied; blocked (disabled or invalid) rows return an empty diff.
    pub fn apply_row(&mut self, id: &str) -> Diff {
        self.invalidate();
        let Some(row) = self.row(id).cloned() else {
            return Diff::default();
        };
        if self.disabled_reason(id).is_some() || self.validation_error(id).is_some() {
            return Diff::default();
        }
        let report = self.diff_for(&[id.to_owned()]);
        match row.mapping {
            RowMapping::Typed(field) => {
                if report.typed.contains_key(id) {
                    let value = read_field(&self.draft, field);
                    let _ = write_field(&mut self.base, field, &value);
                }
            }
            RowMapping::Mpv(name) => {
                if report.mpv.contains_key(&name) {
                    self.rebuild_mpv(Some(&name), None);
                }
            }
            RowMapping::Key(action) => {
                if report.keys.contains_key(action.name()) {
                    self.apply_key(action);
                }
            }
            RowMapping::Credential(_) | RowMapping::Trigger => {}
        }
        self.errors.remove(id);
        self.invalidate();
        report
    }

    /// Apply all staged changes on one page.
    pub fn apply_page(&mut self, page: PageId) -> Diff {
        self.invalidate();
        let ids: Vec<RowId> = self
            .rows_on_page(page)
            .iter()
            .map(|row| row.id.clone())
            .collect();
        let report = self.diff_for(&ids);
        for row in self.rows.clone() {
            if row.page != page {
                continue;
            }
            match row.mapping {
                RowMapping::Typed(field) => {
                    if report.typed.contains_key(&row.id)
                        && self.validation_error(&row.id).is_none()
                    {
                        let value = read_field(&self.draft, field);
                        let _ = write_field(&mut self.base, field, &value);
                    }
                }
                RowMapping::Key(action)
                    if report.keys.contains_key(action.name())
                        && self.validation_error(&row.id).is_none() =>
                {
                    self.apply_key(action);
                }
                _ => {}
            }
        }
        if page == PageId::Advanced && !report.mpv.is_empty() {
            let _ = self.mpv.commit(&mut self.base);
        }
        for id in &ids {
            self.errors.remove(id);
        }
        self.invalidate();
        report
    }

    /// Apply every staged change. An idle state returns an empty diff and
    /// leaves both snapshots untouched.
    pub fn apply_all(&mut self) -> Diff {
        self.apply_page_for_all()
    }

    fn apply_page_for_all(&mut self) -> Diff {
        self.invalidate();
        let report = self.diff();
        for row in self.rows.clone() {
            if let RowMapping::Typed(field) = row.mapping {
                if report.typed.contains_key(&row.id) && self.validation_error(&row.id).is_none() {
                    let value = read_field(&self.draft, field);
                    let _ = write_field(&mut self.base, field, &value);
                }
            }
        }
        if !report.mpv.is_empty() {
            let _ = self.mpv.commit(&mut self.base);
        }
        for name in report.keys.keys() {
            let action = Action::from_name(name);
            if let Some(action) = action {
                if self.validation_error(&format!("key.{name}")).is_none() {
                    self.apply_key(action);
                }
            }
        }
        self.errors.clear();
        self.invalidate();
        report
    }

    fn apply_key(&mut self, action: Action) {
        match self.key_draft.get(action.name()) {
            Some(chords) if !chords.is_empty() => {
                self.key_base
                    .insert(action.name().to_owned(), chords.clone());
            }
            _ => {
                self.key_base.remove(action.name());
            }
        }
    }

    /// Discard one row's staged value, returning it to the committed value.
    pub fn reset_row(&mut self, id: &str) {
        self.invalidate();
        let Some(row) = self.row(id).cloned() else {
            return;
        };
        match row.mapping {
            RowMapping::Typed(field) => {
                let value = read_field(&self.base, field);
                let _ = write_field(&mut self.draft, field, &value);
            }
            RowMapping::Mpv(name) => self.rebuild_mpv(None, Some(&name)),
            RowMapping::Key(action) => self.reset_key(action),
            RowMapping::Credential(_) | RowMapping::Trigger => {}
        }
        self.errors.remove(id);
    }

    /// Discard all staged changes on one page.
    pub fn reset_page(&mut self, page: PageId) {
        self.invalidate();
        for row in self.rows.clone() {
            if row.page != page {
                continue;
            }
            match row.mapping {
                RowMapping::Typed(field) => {
                    let value = read_field(&self.base, field);
                    let _ = write_field(&mut self.draft, field, &value);
                }
                RowMapping::Key(action) => self.reset_key(action),
                _ => {}
            }
            self.errors.remove(&row.id);
        }
        if page == PageId::Advanced {
            self.mpv.discard();
        }
    }

    pub fn reset_all(&mut self) {
        self.reset_page(PageId::General);
        self.reset_page(PageId::Playback);
        self.reset_page(PageId::Video);
        self.reset_page(PageId::Audio);
        self.reset_page(PageId::Subtitles);
        self.reset_page(PageId::Library);
        self.reset_page(PageId::Network);
        self.mpv.discard();
        self.key_draft = self.key_base.clone();
        self.errors.clear();
        self.invalidate();
    }

    fn reset_key(&mut self, action: Action) {
        match self.key_base.get(action.name()) {
            Some(chords) => {
                self.key_draft
                    .insert(action.name().to_owned(), chords.clone());
            }
            None => {
                self.key_draft.remove(action.name());
            }
        }
    }

    /// Restore one row from the original snapshot, undoing both staged and
    /// applied changes.
    pub fn revert_row(&mut self, id: &str) {
        self.invalidate();
        let Some(row) = self.row(id).cloned() else {
            return;
        };
        match row.mapping {
            RowMapping::Typed(field) => {
                let value = read_field(&self.open, field);
                let _ = write_field(&mut self.base, field, &value);
                let _ = write_field(&mut self.draft, field, &value);
            }
            RowMapping::Mpv(name) => {
                match self.open.mpv.get(&name) {
                    Some(value) => {
                        self.base.mpv.insert(name.clone(), value.clone());
                    }
                    None => {
                        self.base.mpv.remove(&name);
                    }
                }
                self.rebuild_mpv(None, Some(&name));
            }
            RowMapping::Key(action) => match self.open_keys.get(action.name()) {
                Some(chords) => {
                    self.key_base
                        .insert(action.name().to_owned(), chords.clone());
                    self.key_draft
                        .insert(action.name().to_owned(), chords.clone());
                }
                None => {
                    self.key_base.remove(action.name());
                    self.key_draft.remove(action.name());
                }
            },
            RowMapping::Credential(_) | RowMapping::Trigger => {}
        }
        self.errors.remove(id);
    }

    /// Restore a whole page from the original snapshot.
    pub fn revert_page(&mut self, page: PageId) {
        self.invalidate();
        for row in self.rows.clone() {
            if row.page != page {
                continue;
            }
            match row.mapping {
                RowMapping::Typed(field) => {
                    let value = read_field(&self.open, field);
                    let _ = write_field(&mut self.base, field, &value);
                    let _ = write_field(&mut self.draft, field, &value);
                }
                RowMapping::Key(action) => match self.open_keys.get(action.name()) {
                    Some(chords) => {
                        self.key_base
                            .insert(action.name().to_owned(), chords.clone());
                        self.key_draft
                            .insert(action.name().to_owned(), chords.clone());
                    }
                    None => {
                        self.key_base.remove(action.name());
                        self.key_draft.remove(action.name());
                    }
                },
                _ => {}
            }
            self.errors.remove(&row.id);
        }
        if page == PageId::Advanced {
            self.base.mpv = self.open.mpv.clone();
            self.mpv = OptionEditorState::new(&self.base);
        }
    }

    /// Restore everything to the state at construction.
    pub fn revert_all(&mut self) {
        self.invalidate();
        self.base = self.open.clone();
        self.draft = self.open.clone();
        self.mpv = OptionEditorState::new(&self.base);
        self.key_base = self.open_keys.clone();
        self.key_draft = self.open_keys.clone();
        self.errors.clear();
    }

    /// Rebuild the mpv editor from `base`, optionally applying one change and
    /// skipping another. Reused for per-row apply/reset/revert so the editor
    /// stays the single source of mpv validation.
    fn rebuild_mpv(&mut self, applied: Option<&str>, skipped: Option<&str>) {
        let changes = self.mpv.diff();
        if let Some(name) = applied {
            if let Some(change) = changes.get(name) {
                match change {
                    Some(value) => {
                        self.base.mpv.insert(name.to_owned(), value.clone());
                    }
                    None => {
                        self.base.mpv.remove(name);
                    }
                }
            }
        }
        let mut fresh = OptionEditorState::new(&self.base);
        for (name, change) in changes {
            if skipped == Some(name.as_str()) || applied == Some(name.as_str()) {
                continue;
            }
            match change {
                Some(value) => {
                    let _ = fresh.set_value(&name, value);
                }
                None => fresh.reset_row(&name),
            }
        }
        self.mpv = fresh;
    }
}

fn expected_kind(row: &Row, value: &RowValue) -> bool {
    matches!(
        (row.kind, value),
        (RowKind::Toggle, RowValue::Toggle(_))
            | (RowKind::Choice, RowValue::Choice(_))
            | (RowKind::Text, RowValue::Text(_))
            | (RowKind::Path, RowValue::Path(_))
            | (RowKind::Number, RowValue::Number(_))
            | (RowKind::Keybinding, RowValue::Keybinding(_))
    )
}

fn validate_value(row: &Row, value: &RowValue) -> Result<(), String> {
    if !expected_kind(row, value) {
        return Err(format!(
            "row {} expects a {} value",
            row.id,
            row.kind.name()
        ));
    }
    match value {
        RowValue::Choice(choice) if !row.choices.is_empty() => {
            if !row.choices.iter().any(|allowed| allowed == choice) {
                return Err(format!(
                    "{} must be one of: {}",
                    row.label,
                    row.choices.join(", ")
                ));
            }
        }
        RowValue::Path(path) => {
            if path.chars().any(char::is_control) {
                return Err(format!("{} contains a control character", row.label));
            }
            if let Some(rule) = row.path_rule {
                if rule.must_exist && !path.is_empty() {
                    let target = Path::new(path);
                    if !target.exists() {
                        return Err(format!("{} does not exist: {path}", row.label));
                    }
                    let matches = match rule.kind {
                        PathKind::Any => true,
                        PathKind::File => target.is_file(),
                        PathKind::Dir => target.is_dir(),
                    };
                    if !matches {
                        return Err(format!("{path} is not a {}", rule.kind.label()));
                    }
                }
            }
        }
        RowValue::Number(number) => {
            if let Some(rule) = row.number_rule {
                if !number.is_finite() || *number < rule.min || *number > rule.max {
                    return Err(format!(
                        "{} must be between {} and {}",
                        row.label, rule.min, rule.max
                    ));
                }
            }
        }
        RowValue::Keybinding(chord) if !chord.trim().is_empty() => {
            KeyChord::parse(chord).map_err(|error| error.to_string())?;
        }
        _ => {}
    }
    Ok(())
}

impl PathKind {
    fn label(self) -> &'static str {
        match self {
            Self::Any => "path",
            Self::File => "file",
            Self::Dir => "directory",
        }
    }
}

fn mpv_raw(value: &RowValue) -> String {
    match value {
        RowValue::Toggle(flag) => {
            if *flag {
                "yes".into()
            } else {
                "no".into()
            }
        }
        RowValue::Choice(choice) => choice.clone(),
        RowValue::Text(text) | RowValue::Path(text) | RowValue::Keybinding(text) => text.clone(),
        RowValue::Number(number) => number.to_string(),
        RowValue::Credential(_) | RowValue::Trigger => String::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::{Action, Modifiers};

    fn state() -> SettingsUiState {
        SettingsUiState::new(&Settings::default(), &Keymap::new())
    }

    #[test]
    fn visible_cache_tracks_page_and_query_and_rows_resolve_by_id() {
        let mut state = state();
        state.select_page(PageId::Advanced);
        let expected: Vec<RowId> = state
            .rows_on_page(PageId::Advanced)
            .iter()
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(state.visible_rows_ref(), expected.as_slice());
        for row in state.rows_on_page(PageId::Advanced) {
            assert_eq!(
                state.row(&row.id).map(|found| found.id.as_str()),
                Some(row.id.as_str())
            );
        }

        state.set_query("deband");
        let expected: Vec<RowId> = state
            .rows_on_page(PageId::Advanced)
            .into_iter()
            .filter(|row| row.label.to_ascii_lowercase().contains("deband"))
            .map(|row| row.id.clone())
            .collect();
        assert_eq!(state.visible_rows_ref(), expected.as_slice());
        assert!(state.focused_row().is_some());

        state.set_query("");
        assert_eq!(
            state.visible_rows_ref().len(),
            state.rows_on_page(PageId::Advanced).len()
        );
    }

    #[test]
    fn pages_and_rows_are_ordered_with_stable_ids() {
        assert_eq!(PageId::ALL.len(), 8);
        assert_eq!(PageId::General.next(), PageId::Playback);
        assert_eq!(PageId::Advanced.next(), PageId::General);
        assert_eq!(PageId::General.prev(), PageId::Advanced);

        let all = rows();
        let ids: BTreeSet<&str> = all.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ids.len(), all.len(), "row ids must be unique");
        let second = rows();
        let ordered: Vec<&str> = all.iter().map(|row| row.id.as_str()).collect();
        let ordered_again: Vec<&str> = second.iter().map(|row| row.id.as_str()).collect();
        assert_eq!(ordered, ordered_again, "ids and order must be stable");
        assert!(all.iter().any(|row| row.id == "mpv.audio-buffer"));
        assert!(all.iter().any(|row| row.id == "key.play_pause"));
        for row in &all {
            assert_eq!(row.page, row.page); // page is a plain enum
            assert!(!row.label.is_empty());
        }
    }

    #[test]
    fn typed_dirty_apply_reset_and_no_op_saves() {
        let mut state = state();
        assert!(!state.is_dirty());
        assert!(state.apply_all().is_empty(), "idle apply must be a no-op");

        state.set_number("playback.volume", 0.5).unwrap();
        state.set_toggle("general.mica", false).unwrap();
        state.set_text("audio.preferred_language", "en").unwrap();
        assert_eq!(
            state.dirty_rows(),
            vec![
                "audio.preferred_language",
                "general.mica",
                "playback.volume",
            ]
        );
        let diff = state.diff();
        assert_eq!(diff.len(), 3);
        assert_eq!(
            diff.typed.get("playback.volume"),
            Some(&(RowValue::Number(1.0), RowValue::Number(0.5)))
        );
        assert_eq!(state.value("playback.volume"), Some(RowValue::Number(0.5)));
        assert_eq!(
            state.committed().volume,
            1.0,
            "draft must not write through"
        );

        let applied = state.apply_row("playback.volume");
        assert_eq!(applied.len(), 1);
        assert_eq!(state.committed().volume, 0.5);
        assert!(!state.diff().typed.contains_key("playback.volume"));

        state.reset_row("general.mica");
        assert_eq!(state.value("general.mica"), Some(RowValue::Toggle(true)));
        let applied = state.apply_all();
        assert_eq!(applied.len(), 1, "only the language edit remains");
        assert_eq!(state.committed().preferred_audio_language, "en");
        assert!(!state.is_dirty());
        assert!(state.apply_all().is_empty());
    }

    #[test]
    fn mpv_rows_use_the_editor_and_never_write_before_apply() {
        let mut state = state();
        let before = state.committed().clone();
        state.set_text("mpv.audio-buffer", "0.25").unwrap();
        state.set_choice("mpv.ad-lavc-downmix", "no").unwrap();
        assert_eq!(
            state.diff().mpv.get("audio-buffer"),
            Some(&Some("0.25".into()))
        );
        assert_eq!(state.committed(), &before);

        let applied = state.apply_row("mpv.audio-buffer");
        assert_eq!(applied.mpv.get("audio-buffer"), Some(&Some("0.25".into())));
        assert_eq!(
            state
                .committed()
                .mpv
                .get("audio-buffer")
                .map(String::as_str),
            Some("0.25")
        );
        assert_eq!(
            state.value("mpv.ad-lavc-downmix"),
            Some(RowValue::Choice("no".into()))
        );
        assert!(state.is_dirty(), "ad-lavc-downmix is still staged");
        state.reset_row("mpv.ad-lavc-downmix");
        assert!(!state.is_dirty());

        state.set_text("mpv.audio-buffer", "0.5").unwrap();
        state.reset_row("mpv.audio-buffer");
        assert_eq!(
            state
                .committed()
                .mpv
                .get("audio-buffer")
                .map(String::as_str),
            Some("0.25")
        );
        assert_eq!(
            state.value("mpv.audio-buffer"),
            Some(RowValue::Text("0.25".into()))
        );

        // Reserved options are reported read-only and cannot become dirty.
        assert!(state.disabled_reason("mpv.vo").is_some());
        assert!(state.set_text("mpv.vo", "x").is_err());
        assert!(!state.diff().mpv.contains_key("vo"));
    }

    #[test]
    fn validation_errors_are_per_row() {
        let mut state = state();
        assert!(state.set_number("playback.volume", 2.0).is_err());
        assert_eq!(
            state.validation_error("playback.volume"),
            Some("Volume must be between 0 and 1".into())
        );
        assert!(!state.is_dirty());

        assert!(state.set_choice("general.backend", "sideways").is_err());
        assert!(state.validation_error("general.backend").is_some());
        assert!(state.set_text("playback.speed", "fast").is_err());
        assert!(state
            .set_keybinding("key.play_pause", "Ctrl+Shift")
            .is_err());
        assert!(state.validation_error("key.play_pause").is_some());

        // A missing path is rejected when the rule asks for existence.
        let mut row = state.row("general.mpv_path").unwrap().clone();
        row.path_rule = Some(PathRule {
            kind: PathKind::File,
            must_exist: true,
        });
        assert!(validate_value(&row, &RowValue::Path("no/such/exe".into())).is_err());
        assert!(validate_value(&row, &RowValue::Path(String::new())).is_ok());

        state.set_number("playback.volume", 0.5).unwrap();
        assert!(state.validation_error("playback.volume").is_none());
    }

    #[test]
    fn filter_searches_labels_in_stable_order() {
        let state = state();
        let all = state.filter("", None);
        assert_eq!(
            all,
            rows().into_iter().map(|row| row.id).collect::<Vec<_>>()
        );
        let volume = state.filter("VOLUME", Some(PageId::Playback));
        assert_eq!(volume, vec!["playback.volume".to_owned()]);
        let volume_all = state.filter("volume", None);
        assert!(volume_all.contains(&"playback.volume".to_owned()));
        assert!(state.filter("volume", Some(PageId::Video)).is_empty());
        assert!(!state.filter("shortcut", None).is_empty());
    }

    #[test]
    fn smooth_motion_choices_stage_and_apply() {
        let mut state = state();
        assert_eq!(
            state.value("playback.smooth_motion"),
            Some(RowValue::Choice("60".into()))
        );
        state.set_choice("playback.smooth_motion", "120").unwrap();
        assert_eq!(state.committed().smooth_motion, SmoothMotion::Fps60);
        assert!(state.validation_error("playback.smooth_motion").is_none());
        state.apply_all();
        assert_eq!(state.committed().smooth_motion, SmoothMotion::Fps120);
        assert!(state.set_choice("playback.smooth_motion", "fast").is_err());
    }

    #[test]
    fn navigation_moves_the_cursor_and_restores_focus_by_page() {
        let mut state = state();
        assert_eq!(state.focused_row(), Some("general.backend".into()));
        state.move_down();
        assert_eq!(state.focused_row(), Some("general.mpv_path".into()));
        state.move_up();
        assert_eq!(state.focused_row(), Some("general.backend".into()));
        state.page_down();
        let general_len = state.visible_rows().len();
        assert_eq!(state.navigation().cursor, general_len - 1);

        state.select_page(PageId::Playback);
        assert_eq!(state.navigation().page, PageId::Playback);
        assert_eq!(state.focused_row(), Some("playback.volume".into()));
        state.move_down();
        state.select_page(PageId::General);
        assert_eq!(
            state.navigation().cursor,
            general_len - 1,
            "previous focus restored"
        );
        state.next_page();
        assert_eq!(state.navigation().page, PageId::Playback);
        assert_eq!(state.navigation().cursor, 1, "playback focus restored");
        state.prev_page();
        assert_eq!(state.navigation().page, PageId::General);

        assert!(state.focus_row("subtitles.scale"));
        assert_eq!(state.navigation().page, PageId::Subtitles);
        assert_eq!(state.focused_row(), Some("subtitles.scale".into()));
        assert!(!state.focus_row("missing.row"));

        // Filtering the focused row away clamps the cursor deterministically.
        state.set_query("zzz-no-such-label");
        assert!(state.visible_rows().is_empty());
        assert_eq!(state.navigation().cursor, 0);
        assert_eq!(state.focused_row(), None);
    }

    #[test]
    fn keybinding_edits_parse_format_and_surface_conflicts() {
        let mut state = state();
        state.set_keybinding("key.screenshot", "f12").unwrap();
        assert_eq!(
            state.value("key.screenshot"),
            Some(RowValue::Keybinding("F12".into()))
        );
        let applied = state.apply_row("key.screenshot");
        assert!(applied.keys.contains_key("screenshot"));
        assert_eq!(
            state
                .committed_keymap()
                .unwrap()
                .action_for("F12", Modifiers::NONE),
            Some(Action::Screenshot)
        );
        assert!(!state.is_dirty());

        // Two actions claiming the same chord conflict and block apply.
        state.set_keybinding("key.screenshot", "Q").unwrap();
        assert!(state.validation_error("key.screenshot").is_some());
        assert!(state.validation_error("key.quit").is_some());
        assert!(state.validation_errors().contains_key("key.quit"));
        assert!(state.apply_row("key.screenshot").is_empty());
        assert!(state.is_dirty(), "conflicted row stays staged");
        state.reset_row("key.screenshot");
        assert!(state.validation_error("key.quit").is_none());
        assert!(!state.is_dirty());

        // Empty chord drops the override and restores the default.
        assert_eq!(
            state
                .committed_keymap()
                .unwrap()
                .action_for("F12", Modifiers::NONE),
            Some(Action::Screenshot)
        );
        state.set_keybinding("key.screenshot", "").unwrap();
        state.apply_row("key.screenshot");
        assert_eq!(
            state
                .committed_keymap()
                .unwrap()
                .action_for("F12", Modifiers::NONE),
            None
        );
        assert_eq!(
            state
                .committed_keymap()
                .unwrap()
                .action_for("?", Modifiers::NONE),
            Some(Action::ShowHelp)
        );
    }

    #[test]
    fn host_keymap_updates_rebase_staged_overrides() {
        let mut state = state();
        state.set_keybinding("key.screenshot", "F12").unwrap();
        assert_eq!(
            state.value("key.screenshot"),
            Some(RowValue::Keybinding("F12".into()))
        );

        let changed =
            Keymap::with_overrides(
                [crate::keymap::Binding::parse(Action::Quit, "Ctrl+Q").unwrap()],
            )
            .unwrap();
        state.update_keymap(&changed);
        assert_eq!(state.committed_keymap().unwrap().to_map(), changed.to_map());
        assert_eq!(
            state.value("key.screenshot"),
            Some(RowValue::Keybinding("F12".into())),
            "pending edit survives the host feed"
        );
        assert_eq!(
            state.value("key.quit"),
            Some(RowValue::Keybinding("Ctrl+Q".into()))
        );
        assert!(state.is_dirty());

        state.revert_all();
        assert_eq!(
            state.committed_keymap().unwrap().to_map(),
            changed.to_map(),
            "revert uses the fed map as the baseline"
        );
    }

    #[test]
    fn credential_rows_never_carry_a_secret() {
        let mut state = state();
        let row = state.row("credential.tmdb").unwrap().clone();
        assert_eq!(row.kind, RowKind::Credential);
        assert_eq!(
            row.readonly_reason.as_deref(),
            Some("managed by Windows Credential Manager")
        );
        assert_eq!(
            state.credential_presence("credential.tmdb"),
            Some(CredentialPresence::Missing)
        );
        assert_eq!(
            state.value("credential.tmdb"),
            Some(RowValue::Credential(CredentialPresence::Missing))
        );
        assert!(state.set_text("credential.tmdb", "hunter2").is_err());

        state.refresh_credentials([
            ("credential.tmdb".to_owned(), true),
            ("not.a.row".to_owned(), true),
        ]);
        assert_eq!(
            state.credential_presence("credential.tmdb"),
            Some(CredentialPresence::Configured)
        );
        assert!(state.credential_presence("not.a.row").is_none());
        assert!(!format!("{:?}", state).contains("hunter2"));
        assert!(!format!("{:?}", row).contains("hunter2"));
        assert!(
            !state.is_dirty(),
            "credential presence is not a settings edit"
        );
    }

    #[test]
    fn page_reset_revert_and_apply_are_scoped() {
        let mut state = state();
        state.set_toggle("general.mica", false).unwrap();
        state.set_toggle("playback.muted", true).unwrap();
        state.set_text("mpv.audio-buffer", "0.25").unwrap();

        state.reset_page(PageId::General);
        assert_eq!(state.value("general.mica"), Some(RowValue::Toggle(true)));
        assert_eq!(state.value("playback.muted"), Some(RowValue::Toggle(true)));
        assert!(state.diff().mpv.contains_key("audio-buffer"));

        state.apply_page(PageId::Advanced);
        assert_eq!(
            state
                .committed()
                .mpv
                .get("audio-buffer")
                .map(String::as_str),
            Some("0.25")
        );
        state.revert_row("mpv.audio-buffer");
        assert!(!state.committed().mpv.contains_key("audio-buffer"));
        assert!(!state.diff().mpv.contains_key("audio-buffer"));
        state.reset_row("playback.muted");
        assert!(!state.is_dirty());

        state.set_toggle("playback.muted", true).unwrap();
        state.apply_page(PageId::Playback);
        assert!(state.committed().muted);
        state.revert_page(PageId::Playback);
        assert!(!state.committed().muted);

        state.set_toggle("subtitles.enabled", false).unwrap();
        state.set_keybinding("key.screenshot", "F12").unwrap();
        state.apply_all();
        assert!(!state.committed().subtitles);
        state.revert_all();
        assert_eq!(state.committed(), &Settings::default());
        assert_eq!(
            state.committed_keymap().unwrap().to_map(),
            Keymap::new().to_map()
        );
        assert!(!state.is_dirty());
    }

    #[test]
    fn action_rows_and_disabled_reasons_are_reported() {
        let mut state = state();
        assert_eq!(state.value("library.scan"), None);
        assert_eq!(state.row("library.scan").unwrap().kind, RowKind::Action);
        assert!(state.disabled_reason("credential.smb").is_some());

        state.set_choice("general.backend", "native").unwrap();
        assert_eq!(
            state.disabled_reason("general.mpv_path"),
            Some("only used with the mpv backend".into())
        );
        assert!(state.set_path("general.mpv_path", "C:\\mpv.exe").is_err());
        state.set_toggle("playback.muted", true).unwrap();
        assert_eq!(
            state.disabled_reason("playback.volume"),
            Some("unmute to adjust volume".into())
        );
        assert!(state.apply_all().len() >= 2);
    }

    #[test]
    fn dirty_and_error_caches_follow_every_edit() {
        let mut state = state();
        assert!(state.dirty_rows_ref().is_empty());
        assert!(state.validation_errors_ref().is_empty());

        state.set_toggle("playback.muted", true).unwrap();
        assert!(state.dirty_rows_ref().contains("playback.muted"));
        state.reset_row("playback.muted");
        assert!(state.dirty_rows_ref().is_empty());

        assert!(state.set_number("playback.speed", 0.0).is_err());
        assert!(state.validation_errors_ref().contains_key("playback.speed"));
        state.set_number("playback.speed", 2.0).unwrap();
        assert!(!state.validation_errors_ref().contains_key("playback.speed"));
        assert!(state.dirty_rows_ref().contains("playback.speed"));

        state.apply_all();
        assert!(state.dirty_rows_ref().is_empty());
        assert!(!state.is_dirty());
    }

    #[test]
    #[ignore = "manual perf probe: cargo test -- --ignored --nocapture advanced_page"]
    fn advanced_page_render_model_stays_under_budget() {
        use std::time::{Duration, Instant};

        // Every key present, as in a settings file written by a long-lived install.
        let json = serde_json::to_string(&Settings::default()).unwrap();
        let settings: Settings = serde_json::from_str(&json).unwrap();
        let keymap = Keymap::new();

        let opened = Instant::now();
        let mut state = SettingsUiState::new(&settings, &keymap);
        let open_time = opened.elapsed();
        state.select_page(PageId::Advanced);
        let rows = state.visible_rows_ref().len();

        let frames = 200u32;
        let started = Instant::now();
        for _ in 0..frames {
            // An edit frame: the view rebuilds one snapshot per visible row.
            let visible = state.visible_rows_ref();
            let dirty = state.dirty_rows_ref();
            let errors = state.validation_errors_ref();
            for id in visible {
                let Some(row) = state.row(id) else { continue };
                let _ = row.id.clone();
                let _ = state.value(id);
                let _ = state.disabled_reason(id);
                let _ = errors.get(id);
                let _ = dirty.contains(id);
            }
        }
        let edit_frame = started.elapsed() / frames;

        let steady = Instant::now();
        for _ in 0..frames {
            // A steady frame: cached refs, no per-row work.
            let _ = state.visible_rows_ref();
            let _ = state.dirty_rows_ref();
            let _ = state.validation_errors_ref();
        }
        let steady_frame = steady.elapsed() / frames;

        println!(
            "advanced rows: {rows}; open: {open_time:?}; edit frame: {edit_frame:?}; steady frame: {steady_frame:?}"
        );
        assert!(
            edit_frame < Duration::from_millis(4),
            "advanced page snapshot rebuild is {edit_frame:?} per edit frame"
        );
        assert!(
            steady_frame < Duration::from_micros(100),
            "advanced page steady frame is {steady_frame:?}"
        );
    }
}
