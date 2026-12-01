//! UI-free transport commands for Wayland media keys and MPRIS.

/// A player action produced by a media key, desktop media controls or MPRIS.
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

impl MediaCommand {
    pub fn from_mpris(method: &str) -> Option<Self> {
        match method {
            "PlayPause" | "Play" | "Pause" => Some(Self::PlayPause),
            "Stop" => Some(Self::Stop),
            "Next" => Some(Self::Next),
            "Previous" => Some(Self::Previous),
            "Seek" | "SetPosition" => Some(Self::SeekForward),
            "Raise" | "Fullscreen" => Some(Self::Fullscreen),
            _ => None,
        }
    }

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

    pub const fn should_dispatch(self, is_repeat: bool) -> bool {
        !is_repeat || !self.repeat_safe()
    }
}
