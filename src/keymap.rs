//! UI-free keybinding model: actions, normalized key chords and a resolved map.
//!
//! Nothing here depends on GPUI, Windows or player state. `gpui_app` feeds the
//! logical key name and modifiers from `KeyDownEvent` into [`Keymap::action_for`]
//! and dispatches the returned [`Action`]. Bindings serialize as plain
//! action-name -> chord-string entries, so a user map can live anywhere without
//! adding a field to `Settings`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

/// Every command a key can trigger. `name` is the stable snake_case identifier
/// used in serialized maps; it matches `#[serde(rename_all = "snake_case")]`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    // transport
    PlayPause,
    Stop,
    // seek
    SeekBack,
    SeekForward,
    SeekBackFine,
    SeekForwardFine,
    // volume
    VolumeUp,
    VolumeDown,
    Mute,
    // fullscreen
    Fullscreen,
    // tracks / chapters
    NextTrack,
    PreviousTrack,
    NextChapter,
    PreviousChapter,
    // playlist
    PlaylistNext,
    PlaylistPrevious,
    // library
    LibrarySearch,
    // speed
    SpeedSlower,
    SpeedFaster,
    SpeedNormal,
    // files and overlays
    OpenFile,
    OpenMagnet,
    ToggleQueue,
    ShowHelp,
    OpenSettings,
    CloseOverlay,
    Screenshot,
    Quit,
}

impl Action {
    /// All variants, in declaration order. Handy for exhaustive UI/tests.
    pub const ALL: &'static [Action] = &[
        Self::PlayPause,
        Self::Stop,
        Self::SeekBack,
        Self::SeekForward,
        Self::SeekBackFine,
        Self::SeekForwardFine,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::Mute,
        Self::Fullscreen,
        Self::NextTrack,
        Self::PreviousTrack,
        Self::NextChapter,
        Self::PreviousChapter,
        Self::PlaylistNext,
        Self::PlaylistPrevious,
        Self::LibrarySearch,
        Self::SpeedSlower,
        Self::SpeedFaster,
        Self::SpeedNormal,
        Self::OpenFile,
        Self::OpenMagnet,
        Self::ToggleQueue,
        Self::ShowHelp,
        Self::OpenSettings,
        Self::CloseOverlay,
        Self::Screenshot,
        Self::Quit,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::PlayPause => "play_pause",
            Self::Stop => "stop",
            Self::SeekBack => "seek_back",
            Self::SeekForward => "seek_forward",
            Self::SeekBackFine => "seek_back_fine",
            Self::SeekForwardFine => "seek_forward_fine",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::Mute => "mute",
            Self::Fullscreen => "fullscreen",
            Self::NextTrack => "next_track",
            Self::PreviousTrack => "previous_track",
            Self::NextChapter => "next_chapter",
            Self::PreviousChapter => "previous_chapter",
            Self::PlaylistNext => "playlist_next",
            Self::PlaylistPrevious => "playlist_previous",
            Self::LibrarySearch => "library_search",
            Self::SpeedSlower => "speed_slower",
            Self::SpeedFaster => "speed_faster",
            Self::SpeedNormal => "speed_normal",
            Self::OpenFile => "open_file",
            Self::OpenMagnet => "open_magnet",
            Self::ToggleQueue => "toggle_queue",
            Self::ShowHelp => "show_help",
            Self::OpenSettings => "open_settings",
            Self::CloseOverlay => "close_overlay",
            Self::Screenshot => "screenshot",
            Self::Quit => "quit",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|a| a.name() == name)
    }
}

impl fmt::Display for Action {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Why a chord or a keymap was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeyError {
    Empty,
    /// Only modifiers were given, e.g. `Ctrl+Shift`.
    ModifierOnly,
    /// A reserved name or combination, e.g. `none` or `Ctrl+Alt+Del`.
    Reserved(String),
    UnknownModifier(String),
    DuplicateModifier(String),
    MultipleKeys,
    DuplicateBinding(Action),
    Conflict(Conflict),
    UnknownAction(String),
    Json(String),
}

impl fmt::Display for KeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => f.write_str("empty key binding"),
            Self::ModifierOnly => f.write_str("binding has no non-modifier key"),
            Self::Reserved(name) => write!(f, "reserved key: {name}"),
            Self::UnknownModifier(name) => write!(f, "unknown modifier: {name}"),
            Self::DuplicateModifier(name) => write!(f, "duplicate modifier: {name}"),
            Self::MultipleKeys => f.write_str("a binding may name only one key"),
            Self::DuplicateBinding(action) => write!(f, "duplicate binding for {action}"),
            Self::Conflict(conflict) => write!(f, "key conflict: {conflict}"),
            Self::UnknownAction(name) => write!(f, "unknown action: {name}"),
            Self::Json(error) => write!(f, "invalid keymap JSON: {error}"),
        }
    }
}

impl std::error::Error for KeyError {}

/// UI-free modifiers. The GPUI caller maps `event.keystroke.modifiers`
/// (`control`/`alt`/`shift`) onto this struct.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Modifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
    };

    pub const fn new(ctrl: bool, alt: bool, shift: bool) -> Self {
        Self { ctrl, alt, shift }
    }

    pub const fn ctrl() -> Self {
        Self::new(true, false, false)
    }

    pub const fn shift() -> Self {
        Self::new(false, false, true)
    }
}

/// A normalized key plus modifiers, without an action.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct KeyChord {
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyChord {
    pub fn new(key: impl Into<String>, ctrl: bool, alt: bool, shift: bool) -> Self {
        Self {
            key: key.into(),
            ctrl,
            alt,
            shift,
        }
    }

    /// Parse `Ctrl+Shift+P`, `F`, `Space`, `Shift+?` etc.
    pub fn parse(text: &str) -> Result<Self, KeyError> {
        let mut ctrl = false;
        let mut alt = false;
        let mut shift = false;
        let mut key: Option<String> = None;
        for part in text.split('+') {
            let token = part.trim();
            if token.is_empty() {
                return Err(KeyError::Empty);
            }
            match token.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => {
                    if ctrl {
                        return Err(KeyError::DuplicateModifier("ctrl".into()));
                    }
                    ctrl = true;
                }
                "alt" | "option" => {
                    if alt {
                        return Err(KeyError::DuplicateModifier("alt".into()));
                    }
                    alt = true;
                }
                "shift" => {
                    if shift {
                        return Err(KeyError::DuplicateModifier("shift".into()));
                    }
                    shift = true;
                }
                modifier if is_modifier(modifier) => {
                    return Err(KeyError::UnknownModifier(token.to_owned()));
                }
                _ => {
                    if key.is_some() {
                        return Err(KeyError::MultipleKeys);
                    }
                    key = Some(normalize_key(token)?);
                }
            }
        }
        let key = key.ok_or(KeyError::ModifierOnly)?;
        // Windows reserves the secure-attention sequence for the OS.
        if ctrl && alt && key == "delete" {
            return Err(KeyError::Reserved("Ctrl+Alt+Del".into()));
        }
        Ok(Self::new(key, ctrl, alt, shift))
    }

    pub fn modifiers(self) -> Modifiers {
        Modifiers::new(self.ctrl, self.alt, self.shift)
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.alt {
            f.write_str("Alt+")?;
        }
        if self.shift {
            f.write_str("Shift+")?;
        }
        f.write_str(&display_key(&self.key))
    }
}

/// One action bound to one normalized key chord.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct Binding {
    pub action: Action,
    pub key: String,
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl Binding {
    pub fn new(action: Action, key: impl Into<String>, ctrl: bool, alt: bool, shift: bool) -> Self {
        Self {
            action,
            key: key.into(),
            ctrl,
            alt,
            shift,
        }
    }

    pub fn parse(action: Action, text: &str) -> Result<Self, KeyError> {
        let chord = KeyChord::parse(text)?;
        Ok(Self::new(
            action,
            chord.key,
            chord.ctrl,
            chord.alt,
            chord.shift,
        ))
    }

    pub fn chord(&self) -> KeyChord {
        KeyChord::new(self.key.clone(), self.ctrl, self.alt, self.shift)
    }

    /// Canonical string, e.g. `Ctrl+Shift+P`. Parses back to the same chord.
    pub fn format(&self) -> String {
        self.to_string()
    }
}

impl fmt::Display for Binding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.chord().fmt(f)
    }
}

/// Two actions claiming the same chord.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Conflict {
    pub chord: KeyChord,
    pub first: Action,
    pub second: Action,
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} bound to both {} and {}",
            self.chord, self.first, self.second
        )
    }
}

/// Names that can never be the key of a binding. Modifier tokens are rejected
/// separately as [`KeyError::ModifierOnly`] when used as the whole chord.
fn is_modifier(name: &str) -> bool {
    matches!(
        name,
        "ctrl"
            | "control"
            | "alt"
            | "shift"
            | "option"
            | "meta"
            | "cmd"
            | "command"
            | "super"
            | "win"
            | "hyper"
    )
}

fn is_reserved(name: &str) -> bool {
    matches!(
        name,
        "reserved" | "none" | "unbound" | "unidentified" | "any" | "unknown"
    )
}

/// Canonicalize a logical key name to the lowercase form GPUI reports.
/// Aliases cover the spellings used in `docs/KEYBOARD.md` and the HUD.
pub fn normalize_key(raw: &str) -> Result<String, KeyError> {
    let key = raw.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err(KeyError::Empty);
    }
    if is_modifier(&key) {
        return Err(KeyError::UnknownModifier(key));
    }
    if is_reserved(&key) {
        return Err(KeyError::Reserved(key));
    }
    let normalized = match key.as_str() {
        "spacebar" => "space",
        "esc" => "escape",
        "pgup" | "page up" => "pageup",
        "pgdn" | "page down" => "pagedown",
        "return" => "enter",
        "del" => "delete",
        "arrowleft" => "left",
        "arrowright" => "right",
        "arrowup" => "up",
        "arrowdown" => "down",
        other => other,
    };
    Ok(normalized.to_owned())
}

/// Display spelling for a normalized key, mirroring the docs (`PgDn`, `Esc`, ...).
fn display_key(key: &str) -> String {
    match key {
        "space" => "Space".to_owned(),
        "escape" => "Esc".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "pageup" => "PgUp".to_owned(),
        "pagedown" => "PgDn".to_owned(),
        "enter" => "Enter".to_owned(),
        "delete" => "Del".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "tab" => "Tab".to_owned(),
        key if (key.len() == 1 && key.as_bytes()[0].is_ascii_lowercase())
            || key
                .strip_prefix('f')
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            key.to_ascii_uppercase()
        }
        key => key.to_owned(),
    }
}

const DEFAULT_CHORDS: &[(Action, &str)] = &[
    // transport
    (Action::PlayPause, "Space"),
    (Action::PlayPause, "P"),
    (Action::PlayPause, "K"),
    // seek
    (Action::SeekBack, "Left"),
    (Action::SeekBackFine, "Shift+Left"),
    (Action::SeekForward, "Right"),
    (Action::SeekForwardFine, "Shift+Right"),
    // volume
    (Action::VolumeUp, "Up"),
    (Action::VolumeDown, "Down"),
    (Action::Mute, "M"),
    // fullscreen
    (Action::Fullscreen, "F"),
    (Action::Fullscreen, "F11"),
    // playlist
    (Action::PlaylistNext, "N"),
    (Action::PlaylistNext, "PgDn"),
    (Action::PlaylistPrevious, "B"),
    (Action::PlaylistPrevious, "PgUp"),
    // files and overlays
    (Action::OpenMagnet, "T"),
    (Action::OpenFile, "O"),
    (Action::OpenFile, "Ctrl+O"),
    (Action::ToggleQueue, "L"),
    // `?` is produced with Shift on most layouts; accept both spellings.
    (Action::ShowHelp, "?"),
    (Action::ShowHelp, "Shift+?"),
    (Action::SpeedSlower, "["),
    (Action::SpeedFaster, "]"),
    (Action::SpeedNormal, "\\"),
    (Action::Quit, "Q"),
    (Action::OpenSettings, "Ctrl+S"),
    (Action::CloseOverlay, "Esc"),
];

/// Bindings that reproduce `docs/KEYBOARD.md` and `GpuiPlayer::handle_key`.
/// Actions without a documented shortcut (tracks, chapters, library search,
/// screenshot, stop) are intentionally unbound.
pub fn default_bindings() -> Vec<Binding> {
    DEFAULT_CHORDS
        .iter()
        .map(|(action, chord)| Binding::parse(*action, chord))
        .collect::<Result<Vec<_>, _>>()
        .expect("default chords must be valid")
}

/// A resolved, UI-free keybinding map. Lookups match modifiers exactly.
#[derive(Clone, Debug)]
pub struct Keymap {
    bindings: Vec<Binding>,
    by_chord: BTreeMap<KeyChord, Action>,
    conflicts: Vec<Conflict>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::new()
    }
}

impl Keymap {
    /// Defaults only; guaranteed conflict-free.
    pub fn new() -> Self {
        Self::from_bindings(default_bindings()).expect("default keymap must be conflict-free")
    }

    /// Build from a complete set of bindings; duplicate chords are an error.
    pub fn from_bindings(bindings: impl IntoIterator<Item = Binding>) -> Result<Self, KeyError> {
        let bindings = normalize_bindings(bindings)?;
        let conflicts = Self::find_conflicts(&bindings);
        if let Some(conflict) = conflicts.first() {
            return Err(KeyError::Conflict(conflict.clone()));
        }
        Ok(Self::resolve(bindings, Vec::new()))
    }

    /// Defaults with user overrides layered on top. Each listed action replaces
    /// all of its default chords; actions not listed keep their defaults.
    /// Chord collisions are kept (overrides win) and reported via [`Self::conflicts`].
    pub fn with_overrides(overrides: impl IntoIterator<Item = Binding>) -> Result<Self, KeyError> {
        let overrides = normalize_bindings(overrides)?;
        // Multiple distinct chords for one action are fine; repeating the exact
        // same action+chord is a user error.
        let mut seen = BTreeSet::new();
        for binding in &overrides {
            if !seen.insert((binding.action, binding.chord())) {
                return Err(KeyError::DuplicateBinding(binding.action));
            }
        }
        let overridden: BTreeSet<Action> = overrides.iter().map(|b| b.action).collect();
        // Defaults first so later inserts (the overrides) win on a collision.
        let mut bindings: Vec<Binding> = default_bindings()
            .into_iter()
            .filter(|b| !overridden.contains(&b.action))
            .collect();
        bindings.extend(overrides);
        let conflicts = Self::find_conflicts(&bindings);
        Ok(Self::resolve(bindings, conflicts))
    }

    fn resolve(bindings: Vec<Binding>, conflicts: Vec<Conflict>) -> Self {
        let by_chord = bindings
            .iter()
            .map(|b| (b.chord(), b.action))
            .collect::<BTreeMap<_, _>>();
        Self {
            bindings,
            by_chord,
            conflicts,
        }
    }

    /// Report every chord claimed more than once, in binding order.
    pub fn find_conflicts(bindings: &[Binding]) -> Vec<Conflict> {
        let mut seen: BTreeMap<KeyChord, Action> = BTreeMap::new();
        let mut conflicts = Vec::new();
        for binding in bindings {
            if let Some(first) = seen.insert(binding.chord(), binding.action) {
                conflicts.push(Conflict {
                    chord: binding.chord(),
                    first,
                    second: binding.action,
                });
            }
        }
        conflicts
    }

    /// Collisions introduced by overrides, if any.
    pub fn conflicts(&self) -> &[Conflict] {
        &self.conflicts
    }

    pub fn action_for(&self, key: &str, modifiers: Modifiers) -> Option<Action> {
        let key = normalize_key(key).ok()?;
        self.by_chord
            .get(&KeyChord::new(
                key,
                modifiers.ctrl,
                modifiers.alt,
                modifiers.shift,
            ))
            .copied()
    }

    pub fn bindings(&self) -> &[Binding] {
        &self.bindings
    }

    pub fn bindings_for(&self, action: Action) -> Vec<&Binding> {
        self.bindings
            .iter()
            .filter(|b| b.action == action)
            .collect()
    }

    pub fn binding_for(&self, action: Action) -> Option<&Binding> {
        self.bindings.iter().find(|b| b.action == action)
    }

    /// action-name -> chord-strings. Enough to persist in any JSON map without
    /// touching the `Settings` schema.
    pub fn to_map(&self) -> BTreeMap<String, Vec<String>> {
        let mut map: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for binding in &self.bindings {
            map.entry(binding.action.name().to_owned())
                .or_default()
                .push(binding.format());
        }
        map
    }

    /// Parse such a map as overrides on defaults; unknown actions are rejected.
    pub fn from_map(map: &BTreeMap<String, Vec<String>>) -> Result<Self, KeyError> {
        let mut overrides = Vec::new();
        for (name, chords) in map {
            let action =
                Action::from_name(name).ok_or_else(|| KeyError::UnknownAction(name.clone()))?;
            for chord in chords {
                overrides.push(Binding::parse(action, chord)?);
            }
        }
        Self::with_overrides(overrides)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.to_map()).expect("string map is serializable")
    }

    pub fn from_json(text: &str) -> Result<Self, KeyError> {
        let map: BTreeMap<String, Vec<String>> =
            serde_json::from_str(text).map_err(|e| KeyError::Json(e.to_string()))?;
        Self::from_map(&map)
    }
}

fn normalize_bindings(
    bindings: impl IntoIterator<Item = Binding>,
) -> Result<Vec<Binding>, KeyError> {
    bindings
        .into_iter()
        .map(|binding| {
            let key = normalize_key(&binding.key)?;
            Ok(Binding::new(
                binding.action,
                key,
                binding.ctrl,
                binding.alt,
                binding.shift,
            ))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn binding(action: Action, chord: &str) -> Binding {
        Binding::parse(action, chord).unwrap()
    }

    #[test]
    fn parse_and_format_round_trip() {
        let cases = [
            ("Ctrl+Shift+P", "Ctrl+Shift+P", "p", true, false, true),
            ("F", "F", "f", false, false, false),
            ("Space", "Space", "space", false, false, false),
            ("shift+left", "Shift+Left", "left", false, false, true),
            ("PgDn", "PgDn", "pagedown", false, false, false),
            ("Esc", "Esc", "escape", false, false, false),
            ("Ctrl + O", "Ctrl+O", "o", true, false, false),
            ("Shift+?", "Shift+?", "?", false, false, true),
            ("\\", "\\", "\\", false, false, false),
            ("[", "[", "[", false, false, false),
        ];
        for (input, formatted, key, ctrl, alt, shift) in cases {
            let chord = KeyChord::parse(input).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(chord.key, key, "{input}");
            assert_eq!(
                (chord.ctrl, chord.alt, chord.shift),
                (ctrl, alt, shift),
                "{input}"
            );
            assert_eq!(chord.to_string(), formatted, "{input}");
            assert_eq!(KeyChord::parse(&chord.to_string()).unwrap(), chord);
        }
    }

    #[test]
    fn normalize_key_aliases() {
        for (raw, expected) in [
            ("Spacebar", "space"),
            ("ESC", "escape"),
            ("PgUp", "pageup"),
            ("page down", "pagedown"),
            ("Return", "enter"),
            ("Del", "delete"),
            ("ArrowLeft", "left"),
            ("arrowup", "up"),
            ("  F11  ", "f11"),
            ("?", "?"),
        ] {
            assert_eq!(normalize_key(raw).unwrap(), expected, "{raw}");
        }
    }

    #[test]
    fn rejects_empty_reserved_modifier_only_and_duplicate_keys() {
        assert_eq!(KeyChord::parse(""), Err(KeyError::Empty));
        assert_eq!(KeyChord::parse("   "), Err(KeyError::Empty));
        assert_eq!(KeyChord::parse(" ++ "), Err(KeyError::Empty));
        for chord in ["Ctrl", "Ctrl+Shift", "Ctrl+Alt+Shift"] {
            assert_eq!(
                KeyChord::parse(chord),
                Err(KeyError::ModifierOnly),
                "{chord}"
            );
        }
        for chord in ["none", "UNBOUND", "reserved", "unidentified"] {
            assert!(
                matches!(KeyChord::parse(chord), Err(KeyError::Reserved(_))),
                "{chord}"
            );
        }
        assert_eq!(
            KeyChord::parse("Meta+P"),
            Err(KeyError::UnknownModifier("Meta".into()))
        );
        assert_eq!(
            KeyChord::parse("Ctrl+Ctrl+P"),
            Err(KeyError::DuplicateModifier("ctrl".into()))
        );
        assert_eq!(KeyChord::parse("P+K"), Err(KeyError::MultipleKeys));
        assert!(matches!(
            KeyChord::parse("Ctrl+Alt+Del"),
            Err(KeyError::Reserved(_))
        ));
    }

    #[test]
    fn defaults_match_documented_behavior() {
        let keymap = Keymap::new();
        let none = Modifiers::NONE;
        for (key, modifiers, action) in [
            ("Space", none, Action::PlayPause),
            ("P", none, Action::PlayPause),
            ("K", none, Action::PlayPause),
            ("Left", none, Action::SeekBack),
            ("Left", Modifiers::shift(), Action::SeekBackFine),
            ("Right", none, Action::SeekForward),
            ("Right", Modifiers::shift(), Action::SeekForwardFine),
            ("Up", none, Action::VolumeUp),
            ("Down", none, Action::VolumeDown),
            ("M", none, Action::Mute),
            ("F", none, Action::Fullscreen),
            ("F11", none, Action::Fullscreen),
            ("N", none, Action::PlaylistNext),
            ("PgDn", none, Action::PlaylistNext),
            ("B", none, Action::PlaylistPrevious),
            ("PgUp", none, Action::PlaylistPrevious),
            ("T", none, Action::OpenMagnet),
            ("O", none, Action::OpenFile),
            ("O", Modifiers::ctrl(), Action::OpenFile),
            ("L", none, Action::ToggleQueue),
            ("?", none, Action::ShowHelp),
            ("?", Modifiers::shift(), Action::ShowHelp),
            ("[", none, Action::SpeedSlower),
            ("]", none, Action::SpeedFaster),
            ("\\", none, Action::SpeedNormal),
            ("Q", none, Action::Quit),
            ("S", Modifiers::ctrl(), Action::OpenSettings),
            ("Esc", none, Action::CloseOverlay),
        ] {
            assert_eq!(keymap.action_for(key, modifiers), Some(action), "{key}");
        }
        assert!(Keymap::find_conflicts(&default_bindings()).is_empty());
        assert!(keymap.conflicts().is_empty());
    }

    #[test]
    fn unbound_actions_stay_unbound() {
        let keymap = Keymap::new();
        for action in [
            Action::Stop,
            Action::NextTrack,
            Action::PreviousTrack,
            Action::NextChapter,
            Action::PreviousChapter,
            Action::LibrarySearch,
            Action::Screenshot,
        ] {
            assert!(keymap.binding_for(action).is_none(), "{action}");
            assert!(keymap.bindings_for(action).is_empty(), "{action}");
        }
        assert_eq!(keymap.action_for("S", Modifiers::NONE), None);
        assert_eq!(
            keymap.action_for("P", Modifiers::new(true, false, true)),
            None
        );
    }

    #[test]
    fn overrides_replace_defaults_and_other_defaults_remain() {
        let keymap = Keymap::with_overrides([binding(Action::PlayPause, "Ctrl+P")]).unwrap();
        // One override replaces every default chord for that action.
        assert_eq!(keymap.action_for("P", Modifiers::NONE), None);
        assert_eq!(
            keymap.action_for("P", Modifiers::ctrl()),
            Some(Action::PlayPause)
        );
        assert_eq!(keymap.action_for("Space", Modifiers::NONE), None);
        assert_eq!(keymap.bindings_for(Action::PlayPause).len(), 1);
        // Untouched actions fall back to their defaults.
        assert_eq!(
            keymap.action_for("Up", Modifiers::NONE),
            Some(Action::VolumeUp)
        );
        assert!(keymap.conflicts().is_empty());
    }

    #[test]
    fn duplicate_binding_override_is_rejected() {
        let result = Keymap::with_overrides([
            binding(Action::Screenshot, "F12"),
            binding(Action::Screenshot, "F12"),
        ]);
        assert_eq!(
            result.err(),
            Some(KeyError::DuplicateBinding(Action::Screenshot))
        );
        // Two distinct chords for one action are valid and both are bound.
        let keymap = Keymap::with_overrides([
            binding(Action::Screenshot, "F12"),
            binding(Action::Screenshot, "Ctrl+F12"),
        ])
        .unwrap();
        assert_eq!(keymap.bindings_for(Action::Screenshot).len(), 2);
        assert_eq!(
            keymap.action_for("F12", Modifiers::NONE),
            Some(Action::Screenshot)
        );
        assert_eq!(
            keymap.action_for("F12", Modifiers::ctrl()),
            Some(Action::Screenshot)
        );
    }

    #[test]
    fn conflicts_are_reported_and_overrides_win() {
        let keymap = Keymap::with_overrides([binding(Action::Screenshot, "Q")]).unwrap();
        let conflicts = keymap.conflicts();
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].first, Action::Quit);
        assert_eq!(conflicts[0].second, Action::Screenshot);
        assert_eq!(conflicts[0].chord.key, "q");
        assert_eq!(
            keymap.action_for("Q", Modifiers::NONE),
            Some(Action::Screenshot)
        );
        // A complete map rejects the same collision instead of resolving it.
        assert_eq!(
            Keymap::from_bindings([binding(Action::Quit, "Q"), binding(Action::Screenshot, "Q"),])
                .err(),
            Some(KeyError::Conflict(Conflict {
                chord: KeyChord::new("q", false, false, false),
                first: Action::Quit,
                second: Action::Screenshot,
            }))
        );
    }

    #[test]
    fn map_and_json_round_trip_with_defaults_fallback() {
        let keymap = Keymap::with_overrides([binding(Action::Screenshot, "F12")]).unwrap();
        let map = keymap.to_map();
        assert_eq!(map.get("screenshot"), Some(&vec!["F12".to_owned()]));
        assert_eq!(
            map.get("play_pause"),
            Some(&vec!["Space".into(), "P".into(), "K".into()])
        );
        assert!(!map.contains_key("library_search"));

        let restored = Keymap::from_map(&map).unwrap();
        assert_eq!(restored.to_map(), keymap.to_map());
        assert_eq!(
            restored.action_for("F12", Modifiers::NONE),
            Some(Action::Screenshot)
        );
        assert_eq!(
            restored.action_for("Space", Modifiers::NONE),
            Some(Action::PlayPause)
        );

        let json = keymap.to_json();
        assert_eq!(Keymap::from_json(&json).unwrap().to_map(), keymap.to_map());
        // A partial legacy map keeps the missing actions' defaults.
        let partial = r#"{"screenshot":["F12"]}"#;
        let legacy = Keymap::from_json(partial).unwrap();
        assert_eq!(
            legacy.action_for("Space", Modifiers::NONE),
            Some(Action::PlayPause)
        );
        assert_eq!(
            legacy.action_for("F12", Modifiers::NONE),
            Some(Action::Screenshot)
        );
    }

    #[test]
    fn malformed_maps_are_rejected() {
        assert!(matches!(
            Keymap::from_json(r#"{"not_an_action":["Q"]}"#),
            Err(KeyError::UnknownAction(_))
        ));
        assert!(matches!(
            Keymap::from_json(r#"{"quit":["Ctrl"]}"#),
            Err(KeyError::ModifierOnly)
        ));
        assert!(matches!(
            Keymap::from_json("{bad json"),
            Err(KeyError::Json(_))
        ));
    }

    #[test]
    fn lookup_matches_modifiers_exactly() {
        let keymap = Keymap::new();
        assert_eq!(
            keymap.action_for("p", Modifiers::NONE),
            Some(Action::PlayPause)
        );
        assert_eq!(keymap.action_for("p", Modifiers::ctrl()), None);
        assert_eq!(keymap.action_for("p", Modifiers::shift()), None);
        assert_eq!(
            keymap.action_for("left", Modifiers::shift()),
            Some(Action::SeekBackFine)
        );
        assert_eq!(keymap.action_for("left", Modifiers::ctrl()), None);
        assert_eq!(keymap.action_for("ctrl", Modifiers::ctrl()), None);
        assert_eq!(keymap.action_for("none", Modifiers::NONE), None);
        assert_eq!(keymap.action_for("", Modifiers::NONE), None);
    }

    #[test]
    fn action_names_are_unique_and_match_serde() {
        let mut names: Vec<_> = Action::ALL.iter().map(|a| a.name()).collect();
        let unique: BTreeSet<_> = names.iter().copied().collect();
        assert_eq!(names.len(), unique.len());
        names.sort_unstable();
        assert_eq!(names.len(), Action::ALL.len());
        for action in Action::ALL {
            assert_eq!(Action::from_name(action.name()), Some(*action));
            let json = serde_json::to_string(action).unwrap();
            assert_eq!(json, format!("\"{}\"", action.name()));
            assert_eq!(serde_json::from_str::<Action>(&json).unwrap(), *action);
        }
    }
}
