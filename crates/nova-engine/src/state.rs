//! Transport state machine: loading, playing, paused, seeking, ended, failed.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Loading,
    Playing,
    Paused,
    Seeking,
    Ended,
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    Load { uri: String },
    Play,
    Pause,
    Seek { position_seconds: f64 },
    SetSpeed(f64),
    SetVolume(f64),
    MarkEnded,
    MarkFailed { code: i32 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    StateChanged(PlaybackState),
    SeekRequested(f64),
    SpeedChanged(f64),
    VolumeChanged(f64),
    Ended,
    Failed { code: i32 },
}

#[derive(Debug, Clone)]
pub struct Transport {
    state: PlaybackState,
    speed: f64,
    volume: f64,
    seek_target: Option<f64>,
}

impl Transport {
    pub fn new() -> Self {
        Self {
            state: PlaybackState::Loading,
            speed: 1.0,
            volume: 1.0,
            seek_target: None,
        }
    }

    pub fn state(&self) -> PlaybackState {
        self.state
    }

    pub fn speed(&self) -> f64 {
        self.speed
    }

    pub fn volume(&self) -> f64 {
        self.volume
    }

    pub fn seek_target(&self) -> Option<f64> {
        self.seek_target
    }

    /// Apply a command without blocking. Returns events emitted.
    pub fn handle(&mut self, cmd: Command) -> Vec<Event> {
        let mut events = Vec::new();
        match cmd {
            Command::Load { .. } => {
                self.state = PlaybackState::Loading;
                self.seek_target = None;
                events.push(Event::StateChanged(PlaybackState::Loading));
            }
            Command::Play => {
                if self.state != PlaybackState::Failed {
                    self.state = PlaybackState::Playing;
                    events.push(Event::StateChanged(PlaybackState::Playing));
                }
            }
            Command::Pause => {
                if self.state == PlaybackState::Playing || self.state == PlaybackState::Seeking {
                    self.state = PlaybackState::Paused;
                    events.push(Event::StateChanged(PlaybackState::Paused));
                }
            }
            Command::Seek { position_seconds } => {
                let pos = if position_seconds.is_finite() {
                    position_seconds.max(0.0)
                } else {
                    0.0
                };
                self.seek_target = Some(pos);
                self.state = PlaybackState::Seeking;
                events.push(Event::StateChanged(PlaybackState::Seeking));
                events.push(Event::SeekRequested(pos));
            }
            Command::SetSpeed(s) => {
                let s = if s.is_finite() && s > 0.0 {
                    s.clamp(0.05, 16.0)
                } else {
                    self.speed
                };
                self.speed = s;
                events.push(Event::SpeedChanged(s));
            }
            Command::SetVolume(v) => {
                let v = if v.is_finite() {
                    v.clamp(0.0, 1.0)
                } else {
                    self.volume
                };
                self.volume = v;
                events.push(Event::VolumeChanged(v));
            }
            Command::MarkEnded => {
                self.state = PlaybackState::Ended;
                events.push(Event::StateChanged(PlaybackState::Ended));
                events.push(Event::Ended);
            }
            Command::MarkFailed { code } => {
                self.state = PlaybackState::Failed;
                events.push(Event::StateChanged(PlaybackState::Failed));
                events.push(Event::Failed { code });
            }
        }
        events
    }
}

impl Default for Transport {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_sets_loading() {
        let mut t = Transport::new();
        let ev = t.handle(Command::Load { uri: "x".into() });
        assert_eq!(t.state(), PlaybackState::Loading);
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::StateChanged(PlaybackState::Loading))));
    }

    #[test]
    fn play_pause() {
        let mut t = Transport::new();
        t.handle(Command::Play);
        assert_eq!(t.state(), PlaybackState::Playing);
        t.handle(Command::Pause);
        assert_eq!(t.state(), PlaybackState::Paused);
    }

    #[test]
    fn seek_emits_target() {
        let mut t = Transport::new();
        let ev = t.handle(Command::Seek {
            position_seconds: 5.0,
        });
        assert_eq!(t.state(), PlaybackState::Seeking);
        assert_eq!(t.seek_target(), Some(5.0));
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::SeekRequested(x) if (*x - 5.0).abs() < 1e-9)));
    }

    #[test]
    fn seek_clamps_negative() {
        let mut t = Transport::new();
        t.handle(Command::Seek {
            position_seconds: -1.0,
        });
        assert_eq!(t.seek_target(), Some(0.0));
    }

    #[test]
    fn seek_nan_becomes_zero() {
        let mut t = Transport::new();
        t.handle(Command::Seek {
            position_seconds: f64::NAN,
        });
        assert_eq!(t.seek_target(), Some(0.0));
    }

    #[test]
    fn mark_ended() {
        let mut t = Transport::new();
        t.handle(Command::MarkEnded);
        assert_eq!(t.state(), PlaybackState::Ended);
    }

    #[test]
    fn mark_failed() {
        let mut t = Transport::new();
        let ev = t.handle(Command::MarkFailed { code: 7 });
        assert_eq!(t.state(), PlaybackState::Failed);
        assert!(ev.iter().any(|e| matches!(e, Event::Failed { code: 7 })));
    }

    #[test]
    fn play_after_failed_ignored() {
        let mut t = Transport::new();
        t.handle(Command::MarkFailed { code: 1 });
        t.handle(Command::Play);
        assert_eq!(t.state(), PlaybackState::Failed);
    }

    #[test]
    fn set_speed_volume() {
        let mut t = Transport::new();
        t.handle(Command::SetSpeed(2.0));
        assert!((t.speed() - 2.0).abs() < 1e-9);
        t.handle(Command::SetVolume(0.5));
        assert!((t.volume() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn pause_while_seeking() {
        let mut t = Transport::new();
        t.handle(Command::Seek {
            position_seconds: 1.0,
        });
        t.handle(Command::Pause);
        assert_eq!(t.state(), PlaybackState::Paused);
    }
}
