//! Pure-Rust power-user keymap engine with MPC-HC, VLC, MPV, and Nova presets.
//!
//! Zero external dependencies and `#![forbid(unsafe_code)]`. Supports chord
//! parsing/normalization, preset instantiation, custom rebinding, and conflict
//! detection across the full media-player action catalog.

use std::collections::BTreeMap;
use std::fmt;

/// Full MPC-HC / VLC / MPV / Nova action catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum PlayerAction {
    // Transport
    PlayPause,
    Play,
    Pause,
    Stop,
    // Seek
    SeekShortBack,
    SeekShortForward,
    SeekMediumBack,
    SeekMediumForward,
    SeekLongBack,
    SeekLongForward,
    // Frame step
    FrameStepForward,
    FrameStepBackward,
    // Playback speed
    SpeedDecrease,
    SpeedIncrease,
    SpeedReset,
    SpeedHalf,
    SpeedDouble,
    // A-B Loop
    AbLoopSet,
    AbLoopClear,
    // Volume / mute
    VolumeUp,
    VolumeDown,
    MuteToggle,
    // Audio delay
    AudioDelayIncrease,
    AudioDelayDecrease,
    AudioDelayReset,
    // Subtitles
    SubDelayIncrease,
    SubDelayDecrease,
    SubDelayReset,
    SubToggle,
    SubTrackNext,
    SubTrackPrev,
    // Audio track
    AudioTrackNext,
    AudioTrackPrev,
    // Video pipeline cycles
    CycleRenderer,
    CycleScaler,
    CycleDither,
    ToggleDeband,
    CycleToneMap,
    // Video EQ
    BrightnessUp,
    BrightnessDown,
    ContrastUp,
    ContrastDown,
    SaturationUp,
    SaturationDown,
    GammaUp,
    GammaDown,
    HueUp,
    HueDown,
    VideoEqReset,
    // Telemetry & overlays
    ToggleStatsHud,
    // Screenshot
    ScreenshotSource,
    ScreenshotRendered,
    // Window
    ToggleFullscreen,
    ExitFullscreen,
    TogglePip,
    // Chapters & playlist
    ChapterNext,
    ChapterPrev,
    PlaylistNext,
    PlaylistPrev,
    TogglePlaylist,
    // App
    OpenFile,
    Quit,
}

impl PlayerAction {
    pub const ALL: &'static [Self] = &[
        Self::PlayPause,
        Self::Play,
        Self::Pause,
        Self::Stop,
        Self::SeekShortBack,
        Self::SeekShortForward,
        Self::SeekMediumBack,
        Self::SeekMediumForward,
        Self::SeekLongBack,
        Self::SeekLongForward,
        Self::FrameStepForward,
        Self::FrameStepBackward,
        Self::SpeedDecrease,
        Self::SpeedIncrease,
        Self::SpeedReset,
        Self::SpeedHalf,
        Self::SpeedDouble,
        Self::AbLoopSet,
        Self::AbLoopClear,
        Self::VolumeUp,
        Self::VolumeDown,
        Self::MuteToggle,
        Self::AudioDelayIncrease,
        Self::AudioDelayDecrease,
        Self::AudioDelayReset,
        Self::SubDelayIncrease,
        Self::SubDelayDecrease,
        Self::SubDelayReset,
        Self::SubToggle,
        Self::SubTrackNext,
        Self::SubTrackPrev,
        Self::AudioTrackNext,
        Self::AudioTrackPrev,
        Self::CycleRenderer,
        Self::CycleScaler,
        Self::CycleDither,
        Self::ToggleDeband,
        Self::CycleToneMap,
        Self::BrightnessUp,
        Self::BrightnessDown,
        Self::ContrastUp,
        Self::ContrastDown,
        Self::SaturationUp,
        Self::SaturationDown,
        Self::GammaUp,
        Self::GammaDown,
        Self::HueUp,
        Self::HueDown,
        Self::VideoEqReset,
        Self::ToggleStatsHud,
        Self::ScreenshotSource,
        Self::ScreenshotRendered,
        Self::ToggleFullscreen,
        Self::ExitFullscreen,
        Self::TogglePip,
        Self::ChapterNext,
        Self::ChapterPrev,
        Self::PlaylistNext,
        Self::PlaylistPrev,
        Self::TogglePlaylist,
        Self::OpenFile,
        Self::Quit,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::PlayPause => "play-pause",
            Self::Play => "play",
            Self::Pause => "pause",
            Self::Stop => "stop",
            Self::SeekShortBack => "seek-short-back",
            Self::SeekShortForward => "seek-short-forward",
            Self::SeekMediumBack => "seek-medium-back",
            Self::SeekMediumForward => "seek-medium-forward",
            Self::SeekLongBack => "seek-long-back",
            Self::SeekLongForward => "seek-long-forward",
            Self::FrameStepForward => "frame-step-forward",
            Self::FrameStepBackward => "frame-step-backward",
            Self::SpeedDecrease => "speed-decrease",
            Self::SpeedIncrease => "speed-increase",
            Self::SpeedReset => "speed-reset",
            Self::SpeedHalf => "speed-half",
            Self::SpeedDouble => "speed-double",
            Self::AbLoopSet => "ab-loop-set",
            Self::AbLoopClear => "ab-loop-clear",
            Self::VolumeUp => "volume-up",
            Self::VolumeDown => "volume-down",
            Self::MuteToggle => "mute-toggle",
            Self::AudioDelayIncrease => "audio-delay-increase",
            Self::AudioDelayDecrease => "audio-delay-decrease",
            Self::AudioDelayReset => "audio-delay-reset",
            Self::SubDelayIncrease => "sub-delay-increase",
            Self::SubDelayDecrease => "sub-delay-decrease",
            Self::SubDelayReset => "sub-delay-reset",
            Self::SubToggle => "sub-toggle",
            Self::SubTrackNext => "sub-track-next",
            Self::SubTrackPrev => "sub-track-prev",
            Self::AudioTrackNext => "audio-track-next",
            Self::AudioTrackPrev => "audio-track-prev",
            Self::CycleRenderer => "cycle-renderer",
            Self::CycleScaler => "cycle-scaler",
            Self::CycleDither => "cycle-dither",
            Self::ToggleDeband => "toggle-deband",
            Self::CycleToneMap => "cycle-tone-map",
            Self::BrightnessUp => "brightness-up",
            Self::BrightnessDown => "brightness-down",
            Self::ContrastUp => "contrast-up",
            Self::ContrastDown => "contrast-down",
            Self::SaturationUp => "saturation-up",
            Self::SaturationDown => "saturation-down",
            Self::GammaUp => "gamma-up",
            Self::GammaDown => "gamma-down",
            Self::HueUp => "hue-up",
            Self::HueDown => "hue-down",
            Self::VideoEqReset => "video-eq-reset",
            Self::ToggleStatsHud => "toggle-stats-hud",
            Self::ScreenshotSource => "screenshot-source",
            Self::ScreenshotRendered => "screenshot-rendered",
            Self::ToggleFullscreen => "toggle-fullscreen",
            Self::ExitFullscreen => "exit-fullscreen",
            Self::TogglePip => "toggle-pip",
            Self::ChapterNext => "chapter-next",
            Self::ChapterPrev => "chapter-prev",
            Self::PlaylistNext => "playlist-next",
            Self::PlaylistPrev => "playlist-prev",
            Self::TogglePlaylist => "toggle-playlist",
            Self::OpenFile => "open-file",
            Self::Quit => "quit",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        let normalized = name.trim().to_ascii_lowercase().replace('_', "-");
        Self::ALL.iter().copied().find(|a| a.name() == normalized)
    }
}

impl fmt::Display for PlayerAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Modifier flags for a key chord.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
}

impl KeyModifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        alt: false,
        shift: false,
    };
    pub const CTRL: Self = Self {
        ctrl: true,
        alt: false,
        shift: false,
    };
    pub const ALT: Self = Self {
        ctrl: false,
        alt: true,
        shift: false,
    };
    pub const SHIFT: Self = Self {
        ctrl: false,
        alt: false,
        shift: true,
    };

    pub const fn new(ctrl: bool, alt: bool, shift: bool) -> Self {
        Self { ctrl, alt, shift }
    }
}

/// A normalized key plus modifier combination (e.g. `Shift+I`, `Ctrl+Left`, `+`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct KeyChord {
    pub key: String,
    pub modifiers: KeyModifiers,
}

impl KeyChord {
    pub fn new(key: impl Into<String>, modifiers: KeyModifiers) -> Result<Self, KeymapError> {
        let normalized = normalize_key(&key.into())?;
        if modifiers.ctrl && modifiers.alt && normalized == "delete" {
            return Err(KeymapError::Reserved("Ctrl+Alt+Del".to_owned()));
        }
        Ok(Self {
            key: normalized,
            modifiers,
        })
    }

    /// Parse chord notation such as `Shift+I`, `Ctrl+Alt+Left`, `Space`, `+`, or `Ctrl++`.
    pub fn parse(input: &str) -> Result<Self, KeymapError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(KeymapError::EmptyChord);
        }

        // Special-case literal "+" key, optionally preceded by modifiers like "Ctrl++".
        let (mod_slice, literal_plus) = if trimmed == "+" {
            ("", true)
        } else if let Some(prefix) = trimmed.strip_suffix("++") {
            (prefix, true)
        } else {
            (trimmed, false)
        };

        let mut mods = KeyModifiers::NONE;
        let mut key: Option<String> = if literal_plus {
            Some("+".to_owned())
        } else {
            None
        };

        if !mod_slice.is_empty() {
            for part in mod_slice.split('+') {
                let tok = part.trim();
                if tok.is_empty() {
                    return Err(KeymapError::EmptyChord);
                }
                match tok.to_ascii_lowercase().as_str() {
                    "ctrl" | "control" => {
                        if mods.ctrl {
                            return Err(KeymapError::DuplicateModifier("ctrl".to_owned()));
                        }
                        mods.ctrl = true;
                    }
                    "alt" | "option" => {
                        if mods.alt {
                            return Err(KeymapError::DuplicateModifier("alt".to_owned()));
                        }
                        mods.alt = true;
                    }
                    "shift" => {
                        if mods.shift {
                            return Err(KeymapError::DuplicateModifier("shift".to_owned()));
                        }
                        mods.shift = true;
                    }
                    other if is_modifier_token(other) => {
                        return Err(KeymapError::UnsupportedModifier(tok.to_owned()));
                    }
                    _ => {
                        if key.is_some() {
                            return Err(KeymapError::MultipleKeys);
                        }
                        key = Some(normalize_key(tok)?);
                    }
                }
            }
        }

        let key = key.ok_or(KeymapError::ModifierOnly)?;
        if mods.ctrl && mods.alt && key == "delete" {
            return Err(KeymapError::Reserved("Ctrl+Alt+Del".to_owned()));
        }
        Ok(Self {
            key,
            modifiers: mods,
        })
    }
}

impl fmt::Display for KeyChord {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.modifiers.ctrl {
            f.write_str("Ctrl+")?;
        }
        if self.modifiers.alt {
            f.write_str("Alt+")?;
        }
        if self.modifiers.shift {
            f.write_str("Shift+")?;
        }
        f.write_str(&display_key(&self.key))
    }
}

/// Built-in keymap presets matching popular desktop video players.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum KeymapPreset {
    #[default]
    Nova,
    MpcHc,
    Vlc,
    Mpv,
}

impl KeymapPreset {
    pub const fn name(self) -> &'static str {
        match self {
            Self::Nova => "nova",
            Self::MpcHc => "mpc-hc",
            Self::Vlc => "vlc",
            Self::Mpv => "mpv",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "nova" | "default" => Some(Self::Nova),
            "mpc-hc" | "mpchc" | "mpc" => Some(Self::MpcHc),
            "vlc" => Some(Self::Vlc),
            "mpv" => Some(Self::Mpv),
            _ => None,
        }
    }
}

/// Two actions claiming the same [`KeyChord`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyConflict {
    pub chord: KeyChord,
    pub existing: PlayerAction,
    pub incoming: PlayerAction,
}

impl fmt::Display for KeyConflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} bound to both {} and {}",
            self.chord, self.existing, self.incoming
        )
    }
}

/// Errors produced when parsing chords or validating strict keymaps.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeymapError {
    EmptyChord,
    ModifierOnly,
    DuplicateModifier(String),
    UnsupportedModifier(String),
    MultipleKeys,
    Reserved(String),
    Conflict(KeyConflict),
}

impl fmt::Display for KeymapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyChord => f.write_str("empty key chord"),
            Self::ModifierOnly => f.write_str("chord contains only modifiers"),
            Self::DuplicateModifier(m) => write!(f, "duplicate modifier: {m}"),
            Self::UnsupportedModifier(m) => write!(f, "unsupported modifier: {m}"),
            Self::MultipleKeys => f.write_str("chord specifies more than one key"),
            Self::Reserved(name) => write!(f, "reserved key chord: {name}"),
            Self::Conflict(c) => write!(f, "key conflict: {c}"),
        }
    }
}

impl std::error::Error for KeymapError {}

/// Customizable keymap with O(log n) lookup, rebinding, and conflict reporting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Keymap {
    preset: KeymapPreset,
    bindings: BTreeMap<KeyChord, PlayerAction>,
    conflicts: Vec<KeyConflict>,
}

impl Default for Keymap {
    fn default() -> Self {
        Self::from_preset(KeymapPreset::Nova)
    }
}

impl Keymap {
    /// Build a guaranteed conflict-free keymap from a preset.
    pub fn from_preset(preset: KeymapPreset) -> Self {
        let entries = preset_entries(preset);
        Self::from_pairs_strict(
            preset,
            entries.iter().map(|(chord, action)| {
                (
                    KeyChord::parse(chord).expect("built-in preset chord must be valid"),
                    *action,
                )
            }),
        )
        .expect("built-in keymap preset must be conflict-free")
    }

    /// Build a keymap from explicit `(KeyChord, PlayerAction)` pairs, rejecting any duplicate chord.
    pub fn from_pairs_strict(
        preset: KeymapPreset,
        pairs: impl IntoIterator<Item = (KeyChord, PlayerAction)>,
    ) -> Result<Self, KeymapError> {
        let mut bindings = BTreeMap::new();
        for (chord, action) in pairs {
            if let Some(existing) = bindings.insert(chord.clone(), action) {
                return Err(KeymapError::Conflict(KeyConflict {
                    chord,
                    existing,
                    incoming: action,
                }));
            }
        }
        Ok(Self {
            preset,
            bindings,
            conflicts: Vec::new(),
        })
    }

    /// Build a keymap from pairs while keeping the last binding on conflict and recording
    /// every collision in [`Self::conflicts`].
    pub fn from_pairs_with_conflicts(
        preset: KeymapPreset,
        pairs: impl IntoIterator<Item = (KeyChord, PlayerAction)>,
    ) -> Self {
        let mut bindings = BTreeMap::new();
        let mut conflicts = Vec::new();
        for (chord, action) in pairs {
            if let Some(existing) = bindings.insert(chord.clone(), action) {
                if existing != action {
                    conflicts.push(KeyConflict {
                        chord,
                        existing,
                        incoming: action,
                    });
                }
            }
        }
        Self {
            preset,
            bindings,
            conflicts,
        }
    }

    /// Detect every chord collision in an arbitrary list of bindings.
    pub fn detect_conflicts(pairs: &[(KeyChord, PlayerAction)]) -> Vec<KeyConflict> {
        let mut seen: BTreeMap<&KeyChord, PlayerAction> = BTreeMap::new();
        let mut conflicts = Vec::new();
        for (chord, action) in pairs {
            if let Some(existing) = seen.insert(chord, *action) {
                if existing != *action {
                    conflicts.push(KeyConflict {
                        chord: chord.clone(),
                        existing,
                        incoming: *action,
                    });
                }
            }
        }
        conflicts
    }

    pub fn preset(&self) -> KeymapPreset {
        self.preset
    }

    pub fn conflicts(&self) -> &[KeyConflict] {
        &self.conflicts
    }

    pub fn bindings(&self) -> &BTreeMap<KeyChord, PlayerAction> {
        &self.bindings
    }

    /// Look up the action bound to `chord`.
    pub fn lookup(&self, chord: &KeyChord) -> Option<PlayerAction> {
        self.bindings.get(chord).copied()
    }

    /// Convenience lookup from raw key name + modifiers.
    pub fn lookup_key(&self, key: &str, modifiers: KeyModifiers) -> Option<PlayerAction> {
        let chord = KeyChord::new(key, modifiers).ok()?;
        self.lookup(&chord)
    }

    /// Return all chords bound to `action`.
    pub fn chords_for(&self, action: PlayerAction) -> Vec<KeyChord> {
        self.bindings
            .iter()
            .filter_map(|(chord, &a)| {
                if a == action {
                    Some(chord.clone())
                } else {
                    None
                }
            })
            .collect()
    }

    /// Bind `chord` to `action`, rejecting if `chord` is already assigned to another action.
    pub fn bind_strict(
        &mut self,
        chord: KeyChord,
        action: PlayerAction,
    ) -> Result<(), KeyConflict> {
        if let Some(&existing) = self.bindings.get(&chord) {
            if existing != action {
                return Err(KeyConflict {
                    chord,
                    existing,
                    incoming: action,
                });
            }
        }
        self.bindings.insert(chord, action);
        Ok(())
    }

    /// Rebind `chord` to `action`, replacing any existing occupant and returning the
    /// displaced conflict details if a different action previously owned `chord`.
    pub fn rebind(&mut self, chord: KeyChord, action: PlayerAction) -> Option<KeyConflict> {
        match self.bindings.insert(chord.clone(), action) {
            Some(existing) if existing != action => Some(KeyConflict {
                chord,
                existing,
                incoming: action,
            }),
            _ => None,
        }
    }

    /// Replace all existing chords of `action` with `new_chord`. Returns any conflict
    /// if `new_chord` was previously owned by another action (and replaces it).
    pub fn rebind_action(
        &mut self,
        action: PlayerAction,
        new_chord: KeyChord,
    ) -> Option<KeyConflict> {
        self.unbind_action(action);
        self.rebind(new_chord, action)
    }

    /// Remove a single chord binding.
    pub fn unbind_chord(&mut self, chord: &KeyChord) -> Option<PlayerAction> {
        self.bindings.remove(chord)
    }

    /// Remove all chords bound to `action`, returning how many were removed.
    pub fn unbind_action(&mut self, action: PlayerAction) -> usize {
        let before = self.bindings.len();
        self.bindings.retain(|_, &mut a| a != action);
        before - self.bindings.len()
    }
}

fn is_modifier_token(token: &str) -> bool {
    matches!(
        token,
        "ctrl"
            | "control"
            | "alt"
            | "option"
            | "shift"
            | "meta"
            | "super"
            | "win"
            | "cmd"
            | "command"
            | "hyper"
    )
}

fn is_reserved_key(token: &str) -> bool {
    matches!(
        token,
        "none" | "unbound" | "reserved" | "unknown" | "unidentified"
    )
}

fn normalize_key(raw: &str) -> Result<String, KeymapError> {
    let key = raw.trim().to_ascii_lowercase();
    if key.is_empty() {
        return Err(KeymapError::EmptyChord);
    }
    if is_modifier_token(&key) {
        return Err(KeymapError::ModifierOnly);
    }
    if is_reserved_key(&key) {
        return Err(KeymapError::Reserved(key));
    }
    let canonical = match key.as_str() {
        "spacebar" => "space",
        "esc" => "escape",
        "return" => "enter",
        "pgup" | "page_up" | "page up" => "pageup",
        "pgdn" | "page_down" | "page down" => "pagedown",
        "del" => "delete",
        "arrowleft" => "left",
        "arrowright" => "right",
        "arrowup" => "up",
        "arrowdown" => "down",
        "plus" => "+",
        "minus" => "-",
        other => other,
    };
    Ok(canonical.to_owned())
}

fn display_key(key: &str) -> String {
    match key {
        "space" => "Space".to_owned(),
        "escape" => "Esc".to_owned(),
        "enter" => "Enter".to_owned(),
        "backspace" => "Backspace".to_owned(),
        "tab" => "Tab".to_owned(),
        "left" => "Left".to_owned(),
        "right" => "Right".to_owned(),
        "up" => "Up".to_owned(),
        "down" => "Down".to_owned(),
        "pageup" => "PgUp".to_owned(),
        "pagedown" => "PgDn".to_owned(),
        "delete" => "Del".to_owned(),
        k if k.len() == 1 && k.as_bytes()[0].is_ascii_lowercase() => k.to_ascii_uppercase(),
        k if k
            .strip_prefix('f')
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit())) =>
        {
            k.to_ascii_uppercase()
        }
        other => other.to_owned(),
    }
}

fn preset_entries(preset: KeymapPreset) -> &'static [(&'static str, PlayerAction)] {
    use PlayerAction::*;
    match preset {
        KeymapPreset::Nova => &[
            ("Space", PlayPause),
            ("K", PlayPause),
            ("Ctrl+.", Stop),
            ("Left", SeekShortBack),
            ("Right", SeekShortForward),
            ("Ctrl+Left", SeekMediumBack),
            ("Ctrl+Right", SeekMediumForward),
            ("Alt+Left", SeekLongBack),
            ("Alt+Right", SeekLongForward),
            (".", FrameStepForward),
            (",", FrameStepBackward),
            ("[", SpeedDecrease),
            ("]", SpeedIncrease),
            ("\\", SpeedReset),
            ("{", SpeedHalf),
            ("}", SpeedDouble),
            ("L", AbLoopSet),
            ("Shift+L", AbLoopClear),
            ("Up", VolumeUp),
            ("Down", VolumeDown),
            ("M", MuteToggle),
            ("+", AudioDelayIncrease),
            ("-", AudioDelayDecrease),
            ("Ctrl+0", AudioDelayReset),
            ("X", SubDelayIncrease),
            ("Z", SubDelayDecrease),
            ("Shift+Z", SubDelayReset),
            ("V", SubToggle),
            ("J", SubTrackNext),
            ("Shift+J", SubTrackPrev),
            ("#", AudioTrackNext),
            ("Shift+A", AudioTrackPrev),
            ("Ctrl+R", CycleRenderer),
            ("Ctrl+G", CycleScaler),
            ("Ctrl+Shift+D", CycleDither),
            ("Ctrl+D", ToggleDeband),
            ("Ctrl+T", CycleToneMap),
            ("1", ContrastDown),
            ("2", ContrastUp),
            ("3", BrightnessDown),
            ("4", BrightnessUp),
            ("5", GammaDown),
            ("6", GammaUp),
            ("7", SaturationDown),
            ("8", SaturationUp),
            ("Ctrl+1", HueDown),
            ("Ctrl+2", HueUp),
            ("Ctrl+Backspace", VideoEqReset),
            ("Shift+I", ToggleStatsHud),
            ("Shift+S", ScreenshotSource),
            ("S", ScreenshotRendered),
            ("F", ToggleFullscreen),
            ("F11", ToggleFullscreen),
            ("Esc", ExitFullscreen),
            ("Alt+P", TogglePip),
            ("PgDn", ChapterNext),
            ("PgUp", ChapterPrev),
            ("N", PlaylistNext),
            ("B", PlaylistPrev),
            ("Ctrl+L", TogglePlaylist),
            ("Ctrl+O", OpenFile),
            ("Q", Quit),
        ],
        KeymapPreset::MpcHc => &[
            ("Space", PlayPause),
            (".", Stop),
            ("Shift+Left", SeekShortBack),
            ("Shift+Right", SeekShortForward),
            ("Left", SeekMediumBack),
            ("Right", SeekMediumForward),
            ("Alt+Left", SeekLongBack),
            ("Alt+Right", SeekLongForward),
            ("Ctrl+Right", FrameStepForward),
            ("Ctrl+Left", FrameStepBackward),
            ("Ctrl+Down", SpeedDecrease),
            ("Ctrl+Up", SpeedIncrease),
            ("Ctrl+R", SpeedReset),
            ("L", AbLoopSet),
            ("Shift+L", AbLoopClear),
            ("Up", VolumeUp),
            ("Down", VolumeDown),
            ("Ctrl+M", MuteToggle),
            ("+", AudioDelayIncrease),
            ("-", AudioDelayDecrease),
            ("Ctrl+0", AudioDelayReset),
            ("F2", SubDelayIncrease),
            ("F1", SubDelayDecrease),
            ("Shift+F1", SubDelayReset),
            ("W", SubToggle),
            ("S", SubTrackNext),
            ("Shift+S", SubTrackPrev),
            ("A", AudioTrackNext),
            ("Shift+A", AudioTrackPrev),
            ("Ctrl+Shift+R", CycleRenderer),
            ("Ctrl+Shift+G", CycleScaler),
            ("Ctrl+Shift+D", CycleDither),
            ("Ctrl+D", ToggleDeband),
            ("Ctrl+T", CycleToneMap),
            ("Ctrl+J", ToggleStatsHud),
            ("Shift+I", ToggleStatsHud),
            ("F5", ScreenshotSource),
            ("Alt+I", ScreenshotRendered),
            ("Alt+Enter", ToggleFullscreen),
            ("F11", ToggleFullscreen),
            ("Esc", ExitFullscreen),
            ("Alt+P", TogglePip),
            ("PgDn", ChapterNext),
            ("PgUp", ChapterPrev),
            ("Ctrl+PgDn", PlaylistNext),
            ("Ctrl+PgUp", PlaylistPrev),
            ("Ctrl+7", TogglePlaylist),
            ("Ctrl+O", OpenFile),
            ("Alt+X", Quit),
        ],
        KeymapPreset::Vlc => &[
            ("Space", PlayPause),
            ("S", Stop),
            ("Shift+Left", SeekShortBack),
            ("Shift+Right", SeekShortForward),
            ("Alt+Left", SeekMediumBack),
            ("Alt+Right", SeekMediumForward),
            ("Ctrl+Left", SeekLongBack),
            ("Ctrl+Right", SeekLongForward),
            ("E", FrameStepForward),
            ("Shift+E", FrameStepBackward),
            ("[", SpeedDecrease),
            ("]", SpeedIncrease),
            ("=", SpeedReset),
            ("Shift+A", AbLoopSet),
            ("Ctrl+Shift+A", AbLoopClear),
            ("Ctrl+Up", VolumeUp),
            ("Ctrl+Down", VolumeDown),
            ("M", MuteToggle),
            ("K", AudioDelayIncrease),
            ("J", AudioDelayDecrease),
            ("Ctrl+0", AudioDelayReset),
            ("H", SubDelayIncrease),
            ("G", SubDelayDecrease),
            ("Shift+G", SubDelayReset),
            ("Shift+V", SubToggle),
            ("V", SubTrackNext),
            ("Alt+V", SubTrackPrev),
            ("B", AudioTrackNext),
            ("Shift+B", AudioTrackPrev),
            ("Ctrl+R", CycleRenderer),
            ("Ctrl+G", CycleScaler),
            ("Ctrl+Shift+D", CycleDither),
            ("Ctrl+D", ToggleDeband),
            ("Ctrl+T", CycleToneMap),
            ("Shift+I", ToggleStatsHud),
            ("Ctrl+Shift+S", ScreenshotSource),
            ("Shift+S", ScreenshotRendered),
            ("F", ToggleFullscreen),
            ("F11", ToggleFullscreen),
            ("Esc", ExitFullscreen),
            ("Alt+P", TogglePip),
            ("Shift+N", ChapterNext),
            ("Shift+P", ChapterPrev),
            ("N", PlaylistNext),
            ("P", PlaylistPrev),
            ("Ctrl+L", TogglePlaylist),
            ("Ctrl+O", OpenFile),
            ("Ctrl+Q", Quit),
        ],
        KeymapPreset::Mpv => &[
            ("Space", PlayPause),
            ("P", PlayPause),
            ("Ctrl+.", Stop),
            ("Left", SeekShortBack),
            ("Right", SeekShortForward),
            ("Shift+Left", SeekMediumBack),
            ("Shift+Right", SeekMediumForward),
            ("Down", SeekLongBack),
            ("Up", SeekLongForward),
            (".", FrameStepForward),
            (",", FrameStepBackward),
            ("[", SpeedDecrease),
            ("]", SpeedIncrease),
            ("Backspace", SpeedReset),
            ("{", SpeedHalf),
            ("}", SpeedDouble),
            ("L", AbLoopSet),
            ("Shift+L", AbLoopClear),
            ("0", VolumeUp),
            ("9", VolumeDown),
            ("M", MuteToggle),
            ("Ctrl++", AudioDelayIncrease),
            ("Ctrl+-", AudioDelayDecrease),
            ("Ctrl+0", AudioDelayReset),
            ("X", SubDelayIncrease),
            ("Z", SubDelayDecrease),
            ("Shift+Z", SubDelayReset),
            ("V", SubToggle),
            ("J", SubTrackNext),
            ("Shift+J", SubTrackPrev),
            ("#", AudioTrackNext),
            ("Shift+A", AudioTrackPrev),
            ("Ctrl+R", CycleRenderer),
            ("Ctrl+G", CycleScaler),
            ("Ctrl+Shift+D", CycleDither),
            ("Ctrl+D", ToggleDeband),
            ("Ctrl+T", CycleToneMap),
            ("1", ContrastDown),
            ("2", ContrastUp),
            ("3", BrightnessDown),
            ("4", BrightnessUp),
            ("5", GammaDown),
            ("6", GammaUp),
            ("7", SaturationDown),
            ("8", SaturationUp),
            ("Ctrl+1", HueDown),
            ("Ctrl+2", HueUp),
            ("Ctrl+Backspace", VideoEqReset),
            ("Shift+I", ToggleStatsHud),
            ("Shift+S", ScreenshotSource),
            ("S", ScreenshotRendered),
            ("F", ToggleFullscreen),
            ("Esc", ExitFullscreen),
            ("Alt+P", TogglePip),
            ("PgUp", ChapterNext),
            ("PgDn", ChapterPrev),
            (">", PlaylistNext),
            ("<", PlaylistPrev),
            ("F8", TogglePlaylist),
            ("Ctrl+O", OpenFile),
            ("Q", Quit),
        ],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn all_four_presets_are_conflict_free_and_bind_core_actions() {
        for preset in [
            KeymapPreset::Nova,
            KeymapPreset::MpcHc,
            KeymapPreset::Vlc,
            KeymapPreset::Mpv,
        ] {
            let map = Keymap::from_preset(preset);
            assert!(map.conflicts().is_empty(), "{preset:?}");
            assert_eq!(
                map.lookup_key("Space", KeyModifiers::NONE),
                Some(PlayerAction::PlayPause),
                "{preset:?}"
            );
            assert_eq!(
                map.lookup_key("I", KeyModifiers::SHIFT),
                Some(PlayerAction::ToggleStatsHud),
                "{preset:?}"
            );
            assert!(!map.chords_for(PlayerAction::CycleRenderer).is_empty());
            assert!(!map.chords_for(PlayerAction::TogglePip).is_empty());
            assert!(!map.chords_for(PlayerAction::ScreenshotSource).is_empty());
            assert!(!map.chords_for(PlayerAction::ScreenshotRendered).is_empty());
        }

        // Distinct iconic bindings per preset
        assert_eq!(
            Keymap::from_preset(KeymapPreset::MpcHc).lookup_key("J", KeyModifiers::CTRL),
            Some(PlayerAction::ToggleStatsHud)
        );
        assert_eq!(
            Keymap::from_preset(KeymapPreset::Vlc).lookup_key("E", KeyModifiers::NONE),
            Some(PlayerAction::FrameStepForward)
        );
        assert_eq!(
            Keymap::from_preset(KeymapPreset::Mpv).lookup_key("+", KeyModifiers::CTRL),
            Some(PlayerAction::AudioDelayIncrease)
        );
    }

    #[test]
    fn chord_parsing_handles_plus_and_rejects_invalid_inputs() {
        let plus = KeyChord::parse("+").unwrap();
        assert_eq!(plus.key, "+");
        assert_eq!(plus.to_string(), "+");

        let ctrl_plus = KeyChord::parse("Ctrl++").unwrap();
        assert_eq!(ctrl_plus.key, "+");
        assert!(ctrl_plus.modifiers.ctrl);
        assert_eq!(ctrl_plus.to_string(), "Ctrl++");

        assert_eq!(KeyChord::parse(""), Err(KeymapError::EmptyChord));
        assert_eq!(
            KeyChord::parse("Ctrl+Shift"),
            Err(KeymapError::ModifierOnly)
        );
        assert!(matches!(
            KeyChord::parse("Ctrl+Alt+Del"),
            Err(KeymapError::Reserved(_))
        ));
        assert_eq!(
            KeyChord::parse("Ctrl+Ctrl+A"),
            Err(KeymapError::DuplicateModifier("ctrl".into()))
        );
    }

    #[test]
    fn rebind_and_conflict_detection_work() {
        let mut map = Keymap::from_preset(KeymapPreset::Nova);
        let space = KeyChord::parse("Space").unwrap();

        // Strict bind detects conflict with PlayPause
        let err = map
            .bind_strict(space.clone(), PlayerAction::Stop)
            .unwrap_err();
        assert_eq!(err.existing, PlayerAction::PlayPause);
        assert_eq!(err.incoming, PlayerAction::Stop);

        // Rebind returns displaced action conflict and updates lookup
        let displaced = map.rebind(space.clone(), PlayerAction::Stop).unwrap();
        assert_eq!(displaced.existing, PlayerAction::PlayPause);
        assert_eq!(map.lookup(&space), Some(PlayerAction::Stop));

        // Detect conflicts in raw list
        let conflicts = Keymap::detect_conflicts(&[
            (space.clone(), PlayerAction::PlayPause),
            (space.clone(), PlayerAction::Quit),
        ]);
        assert_eq!(conflicts.len(), 1);
        assert_eq!(conflicts[0].existing, PlayerAction::PlayPause);
        assert_eq!(conflicts[0].incoming, PlayerAction::Quit);
    }
}
