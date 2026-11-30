//! UI-free mini-player / tray state model.
//!
//! One action set drives the tray menu, keyboard/media input and window
//! signals; this module only owns state and intent. No GPUI, winit, win32 or
//! settings-schema types appear here. Geometry reuses the platform-neutral
//! [`Rect`] from `window_state`, in physical pixels.

use std::path::PathBuf;

use unicode_segmentation::UnicodeSegmentation;

use crate::keymap;
use crate::media_keys::MediaCommand;
use crate::player::{format_time, title_of};
use crate::window_state::{DisplayState, Rect};

/// Whether the player window is docked in the tray, compact, or normal.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum MiniMode {
    Hidden,
    Mini,
    #[default]
    Full,
}

impl MiniMode {
    pub const fn is_visible(self) -> bool {
        !matches!(self, Self::Hidden)
    }
}

/// Full-window state remembered while the player is mini or hidden.
#[derive(Clone, Debug, PartialEq)]
pub struct RestoreSnapshot {
    /// Last windowed bounds; `None` means the caller has no geometry yet.
    pub bounds: Option<Rect>,
    pub display_state: DisplayState,
    pub always_on_top: bool,
    /// Remembered fullscreen request, even when only windowed bounds exist.
    pub return_to_fullscreen: bool,
}

impl RestoreSnapshot {
    pub fn new(bounds: Option<Rect>, display_state: DisplayState, always_on_top: bool) -> Self {
        Self {
            bounds,
            return_to_fullscreen: display_state == DisplayState::Fullscreen,
            display_state,
            always_on_top,
        }
    }
}

/// Compact state a mini window or tray tooltip needs.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct TransportState {
    /// Metadata title, or the file stem when no metadata is available.
    pub title: String,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub playing: bool,
    /// 0.0..=1.0; values outside are clamped when rendered.
    pub volume: f32,
    pub muted: bool,
    pub current_track: Option<PathBuf>,
}

impl TransportState {
    /// Replace the track and derive its default title from the path. Callers
    /// with real metadata can overwrite `title` afterwards.
    pub fn set_track(&mut self, path: Option<PathBuf>) {
        self.title = path.as_deref().map(title_of).unwrap_or_default();
        self.current_track = path;
    }

    pub fn title_label(&self) -> String {
        metadata_label(&self.title, DEFAULT_LABEL_MAX)
    }

    pub fn time_label(&self) -> String {
        format!(
            "{} / {}",
            format_time(self.position_secs),
            format_time(self.duration_secs)
        )
    }

    pub fn volume_label(&self) -> String {
        if self.muted {
            "Muted".to_owned()
        } else {
            format!("{}%", (self.volume.clamp(0.0, 1.0) * 100.0).round() as u8)
        }
    }
}

/// Default cap for tray/menu labels, in grapheme clusters (not bytes).
pub const DEFAULT_LABEL_MAX: usize = 48;
const ELLIPSIS: char = '…';

fn is_format_char(c: char) -> bool {
    // Zero-width/bidi controls can reorder or hide a menu label; drop them.
    // U+200D is kept: it joins emoji into one grapheme.
    matches!(c, '\u{00ad}' | '\u{200b}'..='\u{200c}' | '\u{200e}'..='\u{200f}'
        | '\u{202a}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{feff}')
}

/// Collapse control/format characters and whitespace, then truncate on a
/// grapheme boundary so accented text, emoji and combining marks stay intact.
pub fn metadata_label(raw: &str, max_graphemes: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_control() || is_format_char(c) {
                ' '
            } else {
                c
            }
        })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut graphemes = collapsed.graphemes(true);
    let mut out: String = graphemes.by_ref().take(max_graphemes).collect();
    if graphemes.next().is_some() && max_graphemes > 0 {
        out.push(ELLIPSIS);
    }
    out
}

/// The single action set behind tray items, keyboard/media keys and window
/// signals. Transport actions are intents: dispatch stays with the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MiniAction {
    Show,
    Hide,
    ShowMini,
    RestoreFull,
    PlayPause,
    Next,
    Previous,
    Mute,
    ToggleAlwaysOnTop,
    OpenFile,
    Settings,
    Quit,
}

impl MiniAction {
    /// Bridge from the existing keybinding action set. Unrelated actions
    /// (seek, chapters, speed, …) are not mini-player intents.
    pub fn from_keymap(action: keymap::Action) -> Option<Self> {
        use keymap::Action as K;
        Some(match action {
            K::PlayPause => Self::PlayPause,
            K::PlaylistNext => Self::Next,
            K::PlaylistPrevious => Self::Previous,
            K::Mute => Self::Mute,
            K::Fullscreen => Self::RestoreFull,
            K::OpenFile => Self::OpenFile,
            K::OpenSettings => Self::Settings,
            K::Quit => Self::Quit,
            _ => return None,
        })
    }

    /// Bridge from media keys, which share the same player command set.
    pub fn from_media(command: MediaCommand) -> Option<Self> {
        Some(match command {
            MediaCommand::PlayPause => Self::PlayPause,
            MediaCommand::Next => Self::Next,
            MediaCommand::Previous => Self::Previous,
            MediaCommand::Mute => Self::Mute,
            MediaCommand::Fullscreen => Self::RestoreFull,
            _ => return None,
        })
    }
}

/// Window-level inputs, expressed without any window-handle type.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowSignal {
    Close,
    Minimize,
    TrayActivate,
    SecondInstanceActivation,
}

/// One tray menu entry. `checked` drives a checkmark and `enabled` greys it
/// out; labels are fixed strings and never carry untrusted metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrayMenuItem {
    pub action: MiniAction,
    pub label: &'static str,
    pub enabled: bool,
    pub checked: bool,
}

/// What the window layer should do after a close or a second launch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseOutcome {
    HideToTray,
    Quit,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Activation {
    /// The second instance always asks the running window to take focus.
    pub focus: bool,
    /// Full-window geometry to reapply, if any was remembered.
    pub restore: Option<RestoreSnapshot>,
}

/// Derived window flags. The UI applies them to its own window/toolwindow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct WindowPolicy {
    pub hide_from_taskbar: bool,
    pub focus_on_show: bool,
    pub always_on_top: bool,
    pub minimize_to_tray: bool,
}

/// Runtime state for the mini player. Persistence lives in `window_state`;
/// nothing here is serialized into settings.
#[derive(Clone, Debug, PartialEq)]
pub struct MiniPlayer {
    mode: MiniMode,
    restore: Option<RestoreSnapshot>,
    always_on_top: bool,
    close_to_tray: bool,
    transport: TransportState,
}

impl Default for MiniPlayer {
    fn default() -> Self {
        Self {
            mode: MiniMode::Full,
            restore: None,
            always_on_top: false,
            close_to_tray: false,
            transport: TransportState::default(),
        }
    }
}

impl MiniPlayer {
    pub fn mode(&self) -> MiniMode {
        self.mode
    }

    pub fn transport(&self) -> &TransportState {
        &self.transport
    }

    pub fn transport_mut(&mut self) -> &mut TransportState {
        &mut self.transport
    }

    pub fn restore_snapshot(&self) -> Option<&RestoreSnapshot> {
        self.restore.as_ref()
    }

    pub fn close_to_tray(&self) -> bool {
        self.close_to_tray
    }

    pub fn set_close_to_tray(&mut self, value: bool) {
        self.close_to_tray = value;
    }

    pub fn always_on_top(&self) -> bool {
        self.always_on_top
    }

    /// A mini window stays on top regardless of the user preference; hidden
    /// and full windows follow the preference.
    pub fn effective_always_on_top(&self) -> bool {
        self.mode == MiniMode::Mini || self.always_on_top
    }

    /// Update the remembered full-window state. The window layer calls this
    /// whenever full-window geometry or fullscreen changes.
    pub fn observe_full(&mut self, snapshot: RestoreSnapshot) {
        self.restore = Some(snapshot);
    }

    pub fn set_always_on_top(&mut self, value: bool) {
        self.always_on_top = value;
        // A toggle made while mini/hidden wins over the remembered value.
        if let Some(snapshot) = &mut self.restore {
            snapshot.always_on_top = value;
        }
    }

    /// Full -> Mini or Hidden -> Mini. Never discards restore memory.
    pub fn to_mini(&mut self) -> bool {
        if self.mode == MiniMode::Mini {
            return false;
        }
        self.mode = MiniMode::Mini;
        true
    }

    /// Mini/Full -> Hidden. Call `observe_full` first when coming from Full.
    pub fn hide_to_tray(&mut self) -> bool {
        if self.mode == MiniMode::Hidden {
            return false;
        }
        self.mode = MiniMode::Hidden;
        true
    }

    /// Mini/Hidden -> Full, returning the geometry to reapply. The remembered
    /// always-on-top preference becomes the current one.
    pub fn restore_full(&mut self) -> Option<RestoreSnapshot> {
        if self.mode == MiniMode::Full {
            return None;
        }
        self.mode = MiniMode::Full;
        let snapshot = self.restore.clone();
        if let Some(snapshot) = &snapshot {
            self.always_on_top = snapshot.always_on_top;
        }
        snapshot
    }

    /// Apply a shared action to the model. Transport intents still need to be
    /// dispatched by the caller; only model-owned flags change here.
    pub fn apply(&mut self, action: MiniAction) -> Option<RestoreSnapshot> {
        match action {
            MiniAction::Show | MiniAction::RestoreFull => self.restore_full(),
            MiniAction::Hide => {
                self.hide_to_tray();
                None
            }
            MiniAction::ShowMini => {
                self.to_mini();
                None
            }
            MiniAction::PlayPause => {
                self.transport.playing = !self.transport.playing;
                None
            }
            MiniAction::Mute => {
                self.transport.muted = !self.transport.muted;
                None
            }
            MiniAction::ToggleAlwaysOnTop => {
                let value = !self.always_on_top;
                self.set_always_on_top(value);
                None
            }
            MiniAction::Next
            | MiniAction::Previous
            | MiniAction::OpenFile
            | MiniAction::Settings
            | MiniAction::Quit => None,
        }
    }

    pub fn window_intent(&self, signal: WindowSignal) -> Option<MiniAction> {
        Some(match signal {
            WindowSignal::Close => {
                if self.close_to_tray {
                    MiniAction::Hide
                } else {
                    MiniAction::Quit
                }
            }
            WindowSignal::Minimize => self.close_to_tray.then_some(MiniAction::Hide)?,
            WindowSignal::TrayActivate => MiniAction::Show,
            WindowSignal::SecondInstanceActivation => MiniAction::RestoreFull,
        })
    }

    /// A second launch restores the running window and asks it to take focus.
    pub fn on_second_instance_activation(&mut self) -> Activation {
        let action = self.window_intent(WindowSignal::SecondInstanceActivation);
        Activation {
            focus: action.is_some(),
            restore: action.and_then(|action| self.apply(action)),
        }
    }

    pub fn close(&mut self) -> CloseOutcome {
        if self.close_to_tray {
            self.apply(MiniAction::Hide);
            CloseOutcome::HideToTray
        } else {
            CloseOutcome::Quit
        }
    }

    pub fn window_policy(&self) -> WindowPolicy {
        WindowPolicy {
            hide_from_taskbar: self.mode != MiniMode::Full,
            // Mini/tray windows must not steal keyboard focus on show.
            focus_on_show: self.mode == MiniMode::Full,
            always_on_top: self.effective_always_on_top(),
            minimize_to_tray: self.close_to_tray,
        }
    }

    /// Stable tray menu order, built from the same actions as keyboard input.
    pub fn tray_menu(&self) -> Vec<TrayMenuItem> {
        let has_track = self.transport.current_track.is_some();
        vec![
            TrayMenuItem {
                action: MiniAction::Show,
                label: "Show Nova",
                enabled: self.mode != MiniMode::Full,
                checked: self.mode == MiniMode::Full,
            },
            TrayMenuItem {
                action: MiniAction::Hide,
                label: "Hide to tray",
                enabled: self.mode != MiniMode::Hidden,
                checked: self.mode == MiniMode::Hidden,
            },
            TrayMenuItem {
                action: MiniAction::PlayPause,
                label: if self.transport.playing {
                    "Pause"
                } else {
                    "Play"
                },
                enabled: has_track,
                checked: self.transport.playing,
            },
            TrayMenuItem {
                action: MiniAction::Next,
                label: "Next track",
                enabled: has_track,
                checked: false,
            },
            TrayMenuItem {
                action: MiniAction::Previous,
                label: "Previous track",
                enabled: has_track,
                checked: false,
            },
            TrayMenuItem {
                action: MiniAction::Mute,
                label: if self.transport.muted {
                    "Unmute"
                } else {
                    "Mute"
                },
                enabled: true,
                checked: self.transport.muted,
            },
            TrayMenuItem {
                action: MiniAction::ToggleAlwaysOnTop,
                label: "Always on top",
                enabled: true,
                checked: self.effective_always_on_top(),
            },
            TrayMenuItem {
                action: MiniAction::OpenFile,
                label: "Open file…",
                enabled: true,
                checked: false,
            },
            TrayMenuItem {
                action: MiniAction::Settings,
                label: "Settings…",
                enabled: true,
                checked: false,
            },
            TrayMenuItem {
                action: MiniAction::Quit,
                label: "Quit",
                enabled: true,
                checked: false,
            },
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Action as KeyAction;

    fn snapshot(display: DisplayState, on_top: bool) -> RestoreSnapshot {
        RestoreSnapshot::new(Some(Rect::new(100, 120, 1280, 760)), display, on_top)
    }

    fn with_snapshot() -> MiniPlayer {
        let mut player = MiniPlayer::default();
        player.observe_full(snapshot(DisplayState::Fullscreen, false));
        player
    }

    fn item(menu: &[TrayMenuItem], action: MiniAction) -> &TrayMenuItem {
        menu.iter().find(|item| item.action == action).unwrap()
    }

    #[test]
    fn mode_transitions_keep_and_reuse_restore_geometry() {
        let mut player = with_snapshot();
        assert_eq!(player.mode(), MiniMode::Full);
        assert!(player.to_mini());
        assert_eq!(player.mode(), MiniMode::Mini);
        assert!(!player.to_mini());

        assert!(player.hide_to_tray());
        assert_eq!(player.mode(), MiniMode::Hidden);
        assert!(!player.hide_to_tray());
        assert!(!player.mode().is_visible());

        // Second-instance activation goes straight back to the full window.
        let restore = player.on_second_instance_activation();
        assert_eq!(player.mode(), MiniMode::Full);
        assert!(restore.focus);
        assert_eq!(restore.restore, player.restore_snapshot().cloned());

        // Restoring from Full is a no-op; memory survives another mini cycle.
        assert!(player.restore_full().is_none());
        player.to_mini();
        let again = player.restore_full().unwrap();
        assert_eq!(again.bounds, Some(Rect::new(100, 120, 1280, 760)));
    }

    #[test]
    fn fullscreen_and_always_on_top_memory_survives_mini_cycles() {
        let mut player = with_snapshot();
        assert!(player.restore_snapshot().unwrap().return_to_fullscreen);

        player.to_mini();
        // Mini is always on top even when the preference is off.
        assert!(player.effective_always_on_top());

        // A toggle in mini mode wins over the remembered value on restore.
        player.apply(MiniAction::ToggleAlwaysOnTop);
        assert!(player.always_on_top());
        let restore = player.restore_full().unwrap();
        assert!(restore.return_to_fullscreen);
        assert_eq!(restore.display_state, DisplayState::Fullscreen);
        assert!(restore.always_on_top);
        assert!(player.always_on_top());

        // Re-observing a windowed full window clears the fullscreen memory.
        player.observe_full(snapshot(DisplayState::Normal, false));
        assert!(!player.restore_snapshot().unwrap().return_to_fullscreen);
        player.hide_to_tray();
        let restore = player.restore_full().unwrap();
        assert!(!restore.return_to_fullscreen);
        assert!(!player.always_on_top());
    }

    #[test]
    fn tray_items_track_enabled_and_checked_state() {
        let mut player = with_snapshot();
        let menu = player.tray_menu();
        assert_eq!(menu.len(), 10);
        assert!(!item(&menu, MiniAction::Show).enabled);
        assert!(item(&menu, MiniAction::Show).checked);
        assert!(item(&menu, MiniAction::Hide).enabled);
        // No loaded track: transport navigation is unavailable.
        for action in [
            MiniAction::PlayPause,
            MiniAction::Next,
            MiniAction::Previous,
        ] {
            assert!(!item(&menu, action).enabled, "{action:?}");
        }
        assert_eq!(item(&menu, MiniAction::PlayPause).label, "Play");

        player
            .transport_mut()
            .set_track(Some(PathBuf::from("song.mp3")));
        player.apply(MiniAction::PlayPause);
        player.apply(MiniAction::Mute);
        player.apply(MiniAction::ToggleAlwaysOnTop);
        let menu = player.tray_menu();
        for action in [
            MiniAction::PlayPause,
            MiniAction::Next,
            MiniAction::Previous,
        ] {
            assert!(item(&menu, action).enabled, "{action:?}");
        }
        assert!(item(&menu, MiniAction::PlayPause).checked);
        assert_eq!(item(&menu, MiniAction::PlayPause).label, "Pause");
        assert!(item(&menu, MiniAction::Mute).checked);
        assert_eq!(item(&menu, MiniAction::Mute).label, "Unmute");
        assert!(item(&menu, MiniAction::ToggleAlwaysOnTop).checked);

        player.hide_to_tray();
        let menu = player.tray_menu();
        assert!(item(&menu, MiniAction::Show).enabled);
        assert!(!item(&menu, MiniAction::Hide).enabled);
        assert!(item(&menu, MiniAction::Hide).checked);
    }

    #[test]
    fn labels_collapse_controls_and_truncate_on_grapheme_boundaries() {
        assert_eq!(metadata_label("  A\n\t B\u{200b}C ", 48), "A B C");
        assert_eq!(metadata_label("\u{202e}RTL\u{202c}", 48), "RTL");
        assert_eq!(metadata_label("hello", 3), "hel…");
        assert_eq!(metadata_label("日本語の曲", 3), "日本語…");
        // The flag is one grapheme: never split the emoji and its modifier.
        assert_eq!(metadata_label("🏳️‍🌈 end", 1), "🏳️‍🌈…");
        assert_eq!(
            metadata_label("no truncation", DEFAULT_LABEL_MAX),
            "no truncation"
        );
        assert_eq!(metadata_label("", 8), "");
        assert_eq!(metadata_label("anything", 0), "");

        let mut transport = TransportState::default();
        transport.set_track(Some(PathBuf::from("café 🎵.mp3")));
        assert_eq!(transport.title, "café 🎵");
        assert_eq!(transport.title_label(), "café 🎵");
    }

    #[test]
    fn transport_labels_follow_playback_and_volume() {
        let mut transport = TransportState {
            position_secs: 65.0,
            duration_secs: 3661.0,
            ..TransportState::default()
        };
        assert_eq!(transport.time_label(), "1:05 / 1:01:01");
        transport.volume = 0.425;
        assert_eq!(transport.volume_label(), "43%");
        transport.muted = true;
        assert_eq!(transport.volume_label(), "Muted");
    }

    #[test]
    fn close_to_tray_preference_controls_close_and_minimize() {
        let mut player = with_snapshot();
        assert!(!player.close_to_tray());
        assert_eq!(
            player.window_intent(WindowSignal::Close),
            Some(MiniAction::Quit)
        );
        assert_eq!(player.window_intent(WindowSignal::Minimize), None);
        assert_eq!(player.close(), CloseOutcome::Quit);
        assert_eq!(player.mode(), MiniMode::Full);

        player.set_close_to_tray(true);
        assert_eq!(
            player.window_intent(WindowSignal::Close),
            Some(MiniAction::Hide)
        );
        assert_eq!(
            player.window_intent(WindowSignal::Minimize),
            Some(MiniAction::Hide)
        );
        assert_eq!(player.close(), CloseOutcome::HideToTray);
        assert_eq!(player.mode(), MiniMode::Hidden);
        assert!(player.window_policy().minimize_to_tray);
    }

    #[test]
    fn second_instance_activation_restores_from_hidden_and_mini() {
        let mut player = with_snapshot();
        player.hide_to_tray();
        let activation = player.on_second_instance_activation();
        assert!(activation.focus);
        assert_eq!(player.mode(), MiniMode::Full);
        assert_eq!(
            activation.restore.unwrap().bounds,
            Some(Rect::new(100, 120, 1280, 760))
        );

        player.to_mini();
        let activation = player.on_second_instance_activation();
        assert!(activation.focus);
        assert!(activation.restore.is_some());
        assert_eq!(player.mode(), MiniMode::Full);

        // Already visible: focus only, no geometry to reapply.
        let activation = player.on_second_instance_activation();
        assert!(activation.focus);
        assert!(activation.restore.is_none());
    }

    #[test]
    fn window_policy_hides_taskbar_entry_for_mini() {
        let mut player = with_snapshot();
        let policy = player.window_policy();
        assert!(!policy.hide_from_taskbar);
        assert!(policy.focus_on_show);
        assert!(!policy.minimize_to_tray);

        player.to_mini();
        let policy = player.window_policy();
        assert!(policy.hide_from_taskbar);
        assert!(!policy.focus_on_show);
        assert!(policy.always_on_top);

        player.hide_to_tray();
        let policy = player.window_policy();
        assert!(policy.hide_from_taskbar);
        assert!(!policy.focus_on_show);
        assert!(!policy.always_on_top);
    }

    #[test]
    fn keyboard_media_and_window_inputs_use_one_action_set() {
        assert_eq!(
            MiniAction::from_keymap(KeyAction::PlayPause),
            Some(MiniAction::PlayPause)
        );
        assert_eq!(
            MiniAction::from_keymap(KeyAction::PlaylistNext),
            Some(MiniAction::Next)
        );
        assert_eq!(
            MiniAction::from_keymap(KeyAction::PlaylistPrevious),
            Some(MiniAction::Previous)
        );
        assert_eq!(
            MiniAction::from_keymap(KeyAction::OpenSettings),
            Some(MiniAction::Settings)
        );
        assert_eq!(MiniAction::from_keymap(KeyAction::Screenshot), None);

        assert_eq!(
            MiniAction::from_media(MediaCommand::Next),
            Some(MiniAction::Next)
        );
        assert_eq!(
            MiniAction::from_media(MediaCommand::Mute),
            Some(MiniAction::Mute)
        );
        assert_eq!(MiniAction::from_media(MediaCommand::SeekForward), None);

        let mut player = with_snapshot();
        player.to_mini();
        assert_eq!(
            player.window_intent(WindowSignal::TrayActivate),
            Some(MiniAction::Show)
        );
        player.apply(MiniAction::Show);
        assert_eq!(player.mode(), MiniMode::Full);
        assert!(player.restore_snapshot().is_some());
    }
}
