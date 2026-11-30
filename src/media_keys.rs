//! UI-free mapping of Windows media input to Nova transport commands.
//!
//! This module knows nothing about GPUI, the window message loop or player
//! state. A future WndProc subclass on the main HWND feeds raw Windows values
//! in and dispatches the returned [`MediaCommand`] through the player's
//! existing actions.

use windows::Win32::System::SystemServices::{
    APPCOMMAND_MEDIA_FAST_FORWARD, APPCOMMAND_MEDIA_NEXTTRACK, APPCOMMAND_MEDIA_PAUSE,
    APPCOMMAND_MEDIA_PLAY, APPCOMMAND_MEDIA_PLAY_PAUSE, APPCOMMAND_MEDIA_PREVIOUSTRACK,
    APPCOMMAND_MEDIA_REWIND, APPCOMMAND_MEDIA_STOP, APPCOMMAND_VOLUME_DOWN, APPCOMMAND_VOLUME_MUTE,
    APPCOMMAND_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{WM_APPCOMMAND, WM_HOTKEY};

/// A player action produced by a media key, `WM_APPCOMMAND` or a registered
/// global hotkey. Deliberately UI-free: dispatch is left to the caller.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MediaCommand {
    PlayPause,
    Stop,
    Next,
    Previous,
    SeekForward,
    SeekBack,
    VolumeUp,
    VolumeDown,
    Mute,
    Fullscreen,
}

/// `RegisterHotKey` identifiers owned by Nova. They start at `0x0100` so a
/// hotkey id can never be mistaken for an `APPCOMMAND_*` id (all < `0x40`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[repr(i32)]
pub enum MediaHotkey {
    PlayPause = 0x0100,
    Stop = 0x0101,
    Next = 0x0102,
    Previous = 0x0103,
    SeekForward = 0x0104,
    SeekBack = 0x0105,
    VolumeUp = 0x0106,
    VolumeDown = 0x0107,
    Mute = 0x0108,
    Fullscreen = 0x0109,
}

const APP_PLAY_PAUSE: u32 = APPCOMMAND_MEDIA_PLAY_PAUSE.0;
const APP_PLAY: u32 = APPCOMMAND_MEDIA_PLAY.0;
const APP_PAUSE: u32 = APPCOMMAND_MEDIA_PAUSE.0;
const APP_STOP: u32 = APPCOMMAND_MEDIA_STOP.0;
const APP_NEXT: u32 = APPCOMMAND_MEDIA_NEXTTRACK.0;
const APP_PREVIOUS: u32 = APPCOMMAND_MEDIA_PREVIOUSTRACK.0;
const APP_SEEK_FORWARD: u32 = APPCOMMAND_MEDIA_FAST_FORWARD.0;
const APP_SEEK_BACK: u32 = APPCOMMAND_MEDIA_REWIND.0;
const APP_VOLUME_UP: u32 = APPCOMMAND_VOLUME_UP.0;
const APP_VOLUME_DOWN: u32 = APPCOMMAND_VOLUME_DOWN.0;
const APP_MUTE: u32 = APPCOMMAND_VOLUME_MUTE.0;

const HK_PLAY_PAUSE: i32 = MediaHotkey::PlayPause as i32;
const HK_STOP: i32 = MediaHotkey::Stop as i32;
const HK_NEXT: i32 = MediaHotkey::Next as i32;
const HK_PREVIOUS: i32 = MediaHotkey::Previous as i32;
const HK_SEEK_FORWARD: i32 = MediaHotkey::SeekForward as i32;
const HK_SEEK_BACK: i32 = MediaHotkey::SeekBack as i32;
const HK_VOLUME_UP: i32 = MediaHotkey::VolumeUp as i32;
const HK_VOLUME_DOWN: i32 = MediaHotkey::VolumeDown as i32;
const HK_MUTE: i32 = MediaHotkey::Mute as i32;
const HK_FULLSCREEN: i32 = MediaHotkey::Fullscreen as i32;

impl MediaCommand {
    /// Map a raw `APPCOMMAND_*` id (the value of `GET_APPCOMMAND_LPARAM`).
    /// Dedicated Play and Pause ids collapse into the single toggle because
    /// the player exposes one play/pause action.
    pub fn from_appcommand(command: u32) -> Option<Self> {
        match command {
            APP_PLAY_PAUSE | APP_PLAY | APP_PAUSE => Some(Self::PlayPause),
            APP_STOP => Some(Self::Stop),
            APP_NEXT => Some(Self::Next),
            APP_PREVIOUS => Some(Self::Previous),
            APP_SEEK_FORWARD => Some(Self::SeekForward),
            APP_SEEK_BACK => Some(Self::SeekBack),
            APP_VOLUME_UP => Some(Self::VolumeUp),
            APP_VOLUME_DOWN => Some(Self::VolumeDown),
            APP_MUTE => Some(Self::Mute),
            _ => None,
        }
    }

    /// Map the `lParam` of a `WM_APPCOMMAND` message. Only bits 16..=31 carry
    /// the command; the low word holds device/source flags and is ignored so
    /// it cannot produce a false mapping.
    pub fn from_wm_appcommand(lparam: isize) -> Option<Self> {
        let command = ((lparam as u64 >> 16) & 0xffff) as u32;
        Self::from_appcommand(command)
    }

    /// Map a `WM_HOTKEY` identifier (the message's `wParam`).
    pub fn from_hotkey_id(id: i32) -> Option<Self> {
        MediaHotkey::from_id(id).map(Self::from)
    }

    /// Single entry point for a WndProc: recognises `WM_APPCOMMAND` and
    /// `WM_HOTKEY`, and ignores every other message.
    pub fn from_window_message(message: u32, wparam: usize, lparam: isize) -> Option<Self> {
        match message {
            WM_APPCOMMAND => Self::from_wm_appcommand(lparam),
            WM_HOTKEY => Self::from_hotkey_id(wparam as i32),
            _ => None,
        }
    }

    /// Stable snake_case action name for dispatch, logging or IPC.
    pub const fn dispatch_name(self) -> &'static str {
        match self {
            Self::PlayPause => "play_pause",
            Self::Stop => "stop",
            Self::Next => "next",
            Self::Previous => "previous",
            Self::SeekForward => "seek_forward",
            Self::SeekBack => "seek_back",
            Self::VolumeUp => "volume_up",
            Self::VolumeDown => "volume_down",
            Self::Mute => "mute",
            Self::Fullscreen => "fullscreen",
        }
    }

    /// Toggles and discrete skips must fire once per physical press; held
    /// commands (seek, volume) should keep running while the key is down.
    pub const fn repeat_safe(self) -> bool {
        matches!(
            self,
            Self::PlayPause
                | Self::Stop
                | Self::Next
                | Self::Previous
                | Self::Mute
                | Self::Fullscreen
        )
    }

    /// Whether a command should be dispatched given an OS key-repeat flag.
    pub const fn should_dispatch(self, is_repeat: bool) -> bool {
        !is_repeat || !self.repeat_safe()
    }
}

impl MediaHotkey {
    /// Identifier to pass to `RegisterHotKey`.
    pub const fn id(self) -> i32 {
        self as i32
    }

    /// Resolve a `RegisterHotKey` id; unknown ids return `None`.
    pub fn from_id(id: i32) -> Option<Self> {
        match id {
            HK_PLAY_PAUSE => Some(Self::PlayPause),
            HK_STOP => Some(Self::Stop),
            HK_NEXT => Some(Self::Next),
            HK_PREVIOUS => Some(Self::Previous),
            HK_SEEK_FORWARD => Some(Self::SeekForward),
            HK_SEEK_BACK => Some(Self::SeekBack),
            HK_VOLUME_UP => Some(Self::VolumeUp),
            HK_VOLUME_DOWN => Some(Self::VolumeDown),
            HK_MUTE => Some(Self::Mute),
            HK_FULLSCREEN => Some(Self::Fullscreen),
            _ => None,
        }
    }
}

impl From<MediaHotkey> for MediaCommand {
    fn from(hotkey: MediaHotkey) -> Self {
        match hotkey {
            MediaHotkey::PlayPause => Self::PlayPause,
            MediaHotkey::Stop => Self::Stop,
            MediaHotkey::Next => Self::Next,
            MediaHotkey::Previous => Self::Previous,
            MediaHotkey::SeekForward => Self::SeekForward,
            MediaHotkey::SeekBack => Self::SeekBack,
            MediaHotkey::VolumeUp => Self::VolumeUp,
            MediaHotkey::VolumeDown => Self::VolumeDown,
            MediaHotkey::Mute => Self::Mute,
            MediaHotkey::Fullscreen => Self::Fullscreen,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::SystemServices::{
        APPCOMMAND_BROWSER_BACKWARD, APPCOMMAND_MEDIA_RECORD,
    };
    use windows::Win32::UI::WindowsAndMessaging::WM_KEYDOWN;

    const ALL_COMMANDS: &[MediaCommand] = &[
        MediaCommand::PlayPause,
        MediaCommand::Stop,
        MediaCommand::Next,
        MediaCommand::Previous,
        MediaCommand::SeekForward,
        MediaCommand::SeekBack,
        MediaCommand::VolumeUp,
        MediaCommand::VolumeDown,
        MediaCommand::Mute,
        MediaCommand::Fullscreen,
    ];

    /// Pack an `APPCOMMAND_*` id into a `WM_APPCOMMAND` lParam HIWORD, with
    /// arbitrary device bits in the low word (as Windows does).
    fn lparam(command: u32) -> isize {
        ((command as isize) << 16) | 0x0001
    }

    #[test]
    fn every_appcommand_maps_to_its_command() {
        assert_eq!(
            MediaCommand::from_appcommand(APP_PLAY_PAUSE),
            Some(MediaCommand::PlayPause)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_PLAY),
            Some(MediaCommand::PlayPause)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_PAUSE),
            Some(MediaCommand::PlayPause)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_STOP),
            Some(MediaCommand::Stop)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_NEXT),
            Some(MediaCommand::Next)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_PREVIOUS),
            Some(MediaCommand::Previous)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_SEEK_FORWARD),
            Some(MediaCommand::SeekForward)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_SEEK_BACK),
            Some(MediaCommand::SeekBack)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_VOLUME_UP),
            Some(MediaCommand::VolumeUp)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_VOLUME_DOWN),
            Some(MediaCommand::VolumeDown)
        );
        assert_eq!(
            MediaCommand::from_appcommand(APP_MUTE),
            Some(MediaCommand::Mute)
        );
        // No APPCOMMAND exists for fullscreen; it is hotkey-only.
        assert!(ALL_COMMANDS.iter().all(|c| *c == MediaCommand::Fullscreen
            || MediaCommand::from_appcommand(app_id(*c)).is_some()));
    }

    /// Representative `APPCOMMAND_*` id for a command (fullscreen has none).
    fn app_id(command: MediaCommand) -> u32 {
        match command {
            MediaCommand::PlayPause => APP_PLAY_PAUSE,
            MediaCommand::Stop => APP_STOP,
            MediaCommand::Next => APP_NEXT,
            MediaCommand::Previous => APP_PREVIOUS,
            MediaCommand::SeekForward => APP_SEEK_FORWARD,
            MediaCommand::SeekBack => APP_SEEK_BACK,
            MediaCommand::VolumeUp => APP_VOLUME_UP,
            MediaCommand::VolumeDown => APP_VOLUME_DOWN,
            MediaCommand::Mute => APP_MUTE,
            MediaCommand::Fullscreen => u32::MAX,
        }
    }

    #[test]
    fn every_hotkey_maps_to_its_command() {
        for command in ALL_COMMANDS {
            let hotkey = hotkey_for(*command);
            assert_eq!(MediaCommand::from_hotkey_id(hotkey.id()), Some(*command));
            assert_eq!(MediaHotkey::from_id(hotkey.id()), Some(hotkey));
            assert_eq!(MediaCommand::from(hotkey), *command);
        }
    }

    fn hotkey_for(command: MediaCommand) -> MediaHotkey {
        match command {
            MediaCommand::PlayPause => MediaHotkey::PlayPause,
            MediaCommand::Stop => MediaHotkey::Stop,
            MediaCommand::Next => MediaHotkey::Next,
            MediaCommand::Previous => MediaHotkey::Previous,
            MediaCommand::SeekForward => MediaHotkey::SeekForward,
            MediaCommand::SeekBack => MediaHotkey::SeekBack,
            MediaCommand::VolumeUp => MediaHotkey::VolumeUp,
            MediaCommand::VolumeDown => MediaHotkey::VolumeDown,
            MediaCommand::Mute => MediaHotkey::Mute,
            MediaCommand::Fullscreen => MediaHotkey::Fullscreen,
        }
    }

    #[test]
    fn unknown_appcommands_return_none() {
        for id in [
            0,
            APPCOMMAND_BROWSER_BACKWARD.0,
            APPCOMMAND_MEDIA_RECORD.0,
            9999,
            u32::MAX,
        ] {
            assert_eq!(MediaCommand::from_appcommand(id), None, "id {id}");
        }
    }

    #[test]
    fn unknown_hotkeys_return_none() {
        // Ids in the APPCOMMAND range must not be mistaken for hotkeys.
        for id in [-1, 0, APP_PLAY_PAUSE as i32, 0x0100 + 100, i32::MAX] {
            assert_eq!(MediaCommand::from_hotkey_id(id), None, "id {id}");
            assert_eq!(MediaHotkey::from_id(id), None, "id {id}");
        }
    }

    #[test]
    fn lparam_uses_only_the_hiword() {
        // A command id sitting in the low word is not a command.
        assert_eq!(
            MediaCommand::from_wm_appcommand(APP_PLAY_PAUSE as isize),
            None
        );
        // Low-word device bits cannot create a false mapping.
        for command in ALL_COMMANDS {
            if *command == MediaCommand::Fullscreen {
                continue;
            }
            assert_eq!(
                MediaCommand::from_wm_appcommand(lparam(app_id(*command))),
                Some(*command)
            );
        }
        assert_eq!(
            MediaCommand::from_wm_appcommand(lparam(APPCOMMAND_BROWSER_BACKWARD.0)),
            None
        );
    }

    #[test]
    fn window_message_dispatch_is_exact() {
        assert_eq!(
            MediaCommand::from_window_message(WM_APPCOMMAND, 0, lparam(APP_NEXT)),
            Some(MediaCommand::Next)
        );
        assert_eq!(
            MediaCommand::from_window_message(WM_HOTKEY, MediaHotkey::Fullscreen.id() as usize, 0),
            Some(MediaCommand::Fullscreen)
        );
        assert_eq!(
            MediaCommand::from_window_message(WM_KEYDOWN, MediaHotkey::Next.id() as usize, 0),
            None
        );
        assert_eq!(
            MediaCommand::from_window_message(WM_APPCOMMAND, 0, APP_NEXT as isize),
            None
        );
    }

    #[test]
    fn dispatch_names_are_stable_and_unique() {
        let expected = [
            "play_pause",
            "stop",
            "next",
            "previous",
            "seek_forward",
            "seek_back",
            "volume_up",
            "volume_down",
            "mute",
            "fullscreen",
        ];
        for (command, name) in ALL_COMMANDS.iter().zip(expected) {
            assert_eq!(command.dispatch_name(), name);
        }
        let mut names: Vec<_> = ALL_COMMANDS.iter().map(|c| c.dispatch_name()).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), ALL_COMMANDS.len());
    }

    #[test]
    fn repeat_policy_matches_command_kind() {
        assert!(MediaCommand::PlayPause.repeat_safe());
        assert!(MediaCommand::Stop.repeat_safe());
        assert!(MediaCommand::Next.repeat_safe());
        assert!(MediaCommand::Previous.repeat_safe());
        assert!(MediaCommand::Mute.repeat_safe());
        assert!(MediaCommand::Fullscreen.repeat_safe());
        assert!(!MediaCommand::SeekForward.repeat_safe());
        assert!(!MediaCommand::SeekBack.repeat_safe());
        assert!(!MediaCommand::VolumeUp.repeat_safe());
        assert!(!MediaCommand::VolumeDown.repeat_safe());

        for command in ALL_COMMANDS {
            assert!(command.should_dispatch(false), "{command:?}");
            assert_eq!(command.should_dispatch(true), !command.repeat_safe());
        }
    }
}
