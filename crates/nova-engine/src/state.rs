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
    MarkLoaded,
    MarkSeeked { generation: u64 },
    MarkEnded,
    MarkFailed { code: i32 },
}

#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    StateChanged(PlaybackState),
    Loaded,
    /// Position and the seek generation the worker must echo in `MarkSeeked`.
    SeekRequested(f64, u64),
    SeekCompleted,
    SpeedChanged(f64),
    VolumeChanged(f64),
    Ended,
    Failed {
        code: i32,
    },
}

#[derive(Debug, Clone)]
pub struct Transport {
    state: PlaybackState,
    speed: f64,
    volume: f64,
    seek_target: Option<f64>,
    seek_paused: bool,
    /// Monotonic for the life of the transport: never reset, even on Load.
    seek_generation: u64,
    load_pending: bool,
}

impl Transport {
    pub fn new() -> Self {
        Self {
            state: PlaybackState::Loading,
            speed: 1.0,
            volume: 1.0,
            seek_target: None,
            seek_paused: false,
            seek_generation: 0,
            load_pending: true,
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

    pub fn seek_generation(&self) -> u64 {
        self.seek_generation
    }

    pub fn load_pending(&self) -> bool {
        self.load_pending
    }

    /// Apply a command without blocking. Returns events emitted.
    pub fn handle(&mut self, cmd: Command) -> Vec<Event> {
        let mut events = Vec::new();
        // Failed is sticky until an explicit Load, so a duplicate MarkFailed
        // (or any other command) is silent there.
        if self.state == PlaybackState::Failed && !matches!(cmd, Command::Load { .. }) {
            return events;
        }
        match cmd {
            Command::Load { .. } => {
                self.state = PlaybackState::Loading;
                self.seek_target = None;
                self.seek_paused = false;
                // A new media epoch invalidates completions from the old media,
                // but the counter must stay monotonic for the transport's life.
                self.seek_generation = self.seek_generation.saturating_add(1);
                self.load_pending = true;
                events.push(Event::StateChanged(PlaybackState::Loading));
            }
            Command::Play => {
                self.seek_paused = false;
                self.seek_target = None;
                self.state = PlaybackState::Playing;
                events.push(Event::StateChanged(PlaybackState::Playing));
            }
            Command::Pause => {
                if self.state == PlaybackState::Playing || self.state == PlaybackState::Seeking {
                    if self.state == PlaybackState::Seeking {
                        self.seek_paused = true;
                    }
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
                self.seek_paused = self.seek_paused || self.state == PlaybackState::Paused;
                self.seek_generation = self.seek_generation.saturating_add(1);
                self.seek_target = Some(pos);
                self.state = PlaybackState::Seeking;
                events.push(Event::StateChanged(PlaybackState::Seeking));
                events.push(Event::SeekRequested(pos, self.seek_generation));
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
            Command::MarkLoaded => {
                if self.load_pending
                    && !matches!(self.state, PlaybackState::Ended | PlaybackState::Failed)
                {
                    if self.state == PlaybackState::Loading {
                        self.state = PlaybackState::Playing;
                        events.push(Event::StateChanged(PlaybackState::Playing));
                    }
                    events.push(Event::Loaded);
                    self.load_pending = false;
                }
            }
            Command::MarkSeeked { generation } => {
                if generation == self.seek_generation
                    && self.seek_target.is_some()
                    && (self.state == PlaybackState::Seeking || self.state == PlaybackState::Paused)
                {
                    let paused = self.seek_paused;
                    if paused {
                        self.state = PlaybackState::Paused;
                        events.push(Event::StateChanged(PlaybackState::Paused));
                    } else {
                        self.state = PlaybackState::Playing;
                        events.push(Event::StateChanged(PlaybackState::Playing));
                    }
                    self.seek_target = None;
                    self.seek_paused = false;
                    events.push(Event::SeekCompleted);
                }
            }
            Command::MarkEnded => {
                if self.state == PlaybackState::Ended {
                    return events;
                }
                self.seek_target = None;
                self.seek_paused = false;
                self.load_pending = false;
                self.seek_generation = self.seek_generation.saturating_add(1);
                self.state = PlaybackState::Ended;
                events.push(Event::StateChanged(PlaybackState::Ended));
                events.push(Event::Ended);
            }
            Command::MarkFailed { code } => {
                if self.state == PlaybackState::Ended {
                    return events;
                }
                self.seek_target = None;
                self.seek_paused = false;
                self.seek_generation = self.seek_generation.saturating_add(1);
                self.load_pending = false;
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
        // start playing then load resets
        t.handle(Command::Play);
        let ev = t.handle(Command::Load { uri: "x".into() });
        assert_eq!(t.state(), PlaybackState::Loading);
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::StateChanged(PlaybackState::Loading))));
    }

    #[test]
    fn play_pause() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        assert_eq!(t.state(), PlaybackState::Playing);
        t.handle(Command::Pause);
        assert_eq!(t.state(), PlaybackState::Paused);
    }

    #[test]
    fn seek_emits_target() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        let ev = t.handle(Command::Seek {
            position_seconds: 5.0,
        });
        assert_eq!(t.state(), PlaybackState::Seeking);
        assert_eq!(t.seek_target(), Some(5.0));
        assert!(ev
            .iter()
            .any(|e| matches!(e, Event::SeekRequested(x, g) if (*x - 5.0).abs() < 1e-9 && *g == t.seek_generation())));
    }

    #[test]
    fn seek_clamps_negative() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: -1.0,
        });
        assert_eq!(t.seek_target(), Some(0.0));
    }

    #[test]
    fn seek_nan_becomes_zero() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: f64::NAN,
        });
        assert_eq!(t.seek_target(), Some(0.0));
    }

    #[test]
    fn mark_loaded() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        let ev = t.handle(Command::MarkLoaded);
        assert_eq!(t.state(), PlaybackState::Playing);
        assert!(ev.iter().any(|e| matches!(e, Event::Loaded)));
    }

    #[test]
    fn mark_seeked_clears_target() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: 5.0,
        });
        let ev = t.handle(Command::MarkSeeked {
            generation: t.seek_generation(),
        });
        assert_eq!(t.state(), PlaybackState::Playing);
        assert_eq!(t.seek_target(), None);
        assert!(ev.iter().any(|e| matches!(e, Event::SeekCompleted)));
    }

    #[test]
    fn full_seek_path() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        assert_eq!(t.state(), PlaybackState::Playing);
        t.handle(Command::Seek {
            position_seconds: 2.0,
        });
        assert_eq!(t.state(), PlaybackState::Seeking);
        t.handle(Command::MarkSeeked {
            generation: t.seek_generation(),
        });
        assert_eq!(t.state(), PlaybackState::Playing);
        t.handle(Command::Pause);
        assert_eq!(t.state(), PlaybackState::Paused);
    }

    #[test]
    fn seek_from_paused_completes_paused() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Pause);
        t.handle(Command::Seek {
            position_seconds: 2.0,
        });
        let ev = t.handle(Command::MarkSeeked {
            generation: t.seek_generation(),
        });
        assert_eq!(t.state(), PlaybackState::Paused);
        assert_eq!(t.seek_target(), None);
        assert!(ev.iter().any(|e| matches!(e, Event::SeekCompleted)));
    }

    #[test]
    fn seek_pause_then_complete_paused() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: 2.0,
        });
        t.handle(Command::Pause);
        let ev = t.handle(Command::MarkSeeked {
            generation: t.seek_generation(),
        });
        assert_eq!(t.state(), PlaybackState::Paused);
        assert_eq!(t.seek_target(), None);
        assert!(ev.iter().any(|e| matches!(e, Event::SeekCompleted)));
    }

    #[test]
    fn play_clears_seek_paused_intent() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: 2.0,
        });
        t.handle(Command::Pause);
        // Play clears paused-after-seek intent and moves to Playing
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: 3.0,
        });
        let ev = t.handle(Command::MarkSeeked {
            generation: t.seek_generation(),
        });
        assert_eq!(t.state(), PlaybackState::Playing);
        assert!(ev.iter().any(|e| matches!(e, Event::SeekCompleted)));
    }

    #[test]
    fn failed_sticky() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::MarkFailed { code: 9 });
        assert_eq!(t.state(), PlaybackState::Failed);
        // Play and Seek ignored
        t.handle(Command::Play);
        assert_eq!(t.state(), PlaybackState::Failed);
        t.handle(Command::Seek {
            position_seconds: 1.0,
        });
        assert_eq!(t.state(), PlaybackState::Failed);
        assert_eq!(t.seek_target(), None);
    }

    #[test]
    fn failed_cleared_by_load() {
        let mut t = Transport::new();
        t.handle(Command::MarkFailed { code: 1 });
        t.handle(Command::Load { uri: "y".into() });
        assert_eq!(t.state(), PlaybackState::Loading);
    }

    #[test]
    fn mark_ended() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::MarkEnded);
        assert_eq!(t.state(), PlaybackState::Ended);
    }

    #[test]
    fn mark_failed_event() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        let ev = t.handle(Command::MarkFailed { code: 7 });
        assert_eq!(t.state(), PlaybackState::Failed);
        assert!(ev.iter().any(|e| matches!(e, Event::Failed { code: 7 })));
    }

    #[test]
    fn set_speed_volume() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::SetSpeed(2.0));
        assert!((t.speed() - 2.0).abs() < 1e-9);
        t.handle(Command::SetVolume(0.5));
        assert!((t.volume() - 0.5).abs() < 1e-9);
    }

    #[test]
    fn pause_while_seeking() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Play);
        t.handle(Command::Seek {
            position_seconds: 1.0,
        });
        t.handle(Command::Pause);
        assert_eq!(t.state(), PlaybackState::Paused);
    }

    #[test]
    fn seek_generation_is_monotonic_across_load() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "a".into() });
        t.handle(Command::MarkLoaded);
        t.handle(Command::Seek {
            position_seconds: 1.0,
        });
        let old = t.seek_generation();
        t.handle(Command::Load { uri: "b".into() });
        assert!(t.seek_generation() > old, "Load must advance the epoch");
        t.handle(Command::MarkLoaded);
        let ev = t.handle(Command::Seek {
            position_seconds: 2.0,
        });
        let new = t.seek_generation();
        assert!(new > old);
        assert!(ev.contains(&Event::SeekRequested(2.0, new)));
        // The pre-Load completion must not complete the post-Load seek.
        assert!(t.handle(Command::MarkSeeked { generation: old }).is_empty());
        assert_eq!(t.state(), PlaybackState::Seeking);
        assert_eq!(t.seek_target(), Some(2.0));
        assert!(t
            .handle(Command::MarkSeeked { generation: new })
            .iter()
            .any(|e| matches!(e, Event::SeekCompleted)));
        assert_eq!(t.state(), PlaybackState::Playing);
    }

    #[test]
    fn late_mark_loaded_after_ended_is_ignored() {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::Seek {
            position_seconds: 1.0,
        });
        t.handle(Command::MarkEnded);
        assert!(!t.load_pending());
        assert!(t.handle(Command::MarkLoaded).is_empty());
        assert_eq!(t.state(), PlaybackState::Ended);
    }

    #[test]
    fn repeated_mark_ended_is_silent() {
        let mut t = playing();
        assert_eq!(
            t.handle(Command::MarkEnded),
            vec![Event::StateChanged(PlaybackState::Ended), Event::Ended]
        );
        let generation = t.seek_generation();
        assert!(t.handle(Command::MarkEnded).is_empty());
        assert!(t.handle(Command::MarkEnded).is_empty());
        assert_eq!(t.state(), PlaybackState::Ended);
        assert_eq!(t.seek_generation(), generation);
    }

    #[test]
    fn repeated_mark_failed_is_silent() {
        let mut t = playing();
        assert_eq!(
            t.handle(Command::MarkFailed { code: 7 }),
            vec![
                Event::StateChanged(PlaybackState::Failed),
                Event::Failed { code: 7 }
            ]
        );
        let generation = t.seek_generation();
        assert!(t.handle(Command::MarkFailed { code: 8 }).is_empty());
        assert!(t.handle(Command::MarkFailed { code: 7 }).is_empty());
        assert_eq!(t.state(), PlaybackState::Failed);
        assert_eq!(t.seek_generation(), generation);
    }

    #[test]
    fn terminal_states_reject_the_other_terminal_command() {
        let mut ended = playing();
        ended.handle(Command::MarkEnded);
        let generation = ended.seek_generation();
        assert!(ended.handle(Command::MarkFailed { code: 3 }).is_empty());
        assert_eq!(ended.state(), PlaybackState::Ended);
        assert_eq!(ended.seek_generation(), generation);

        let mut failed = playing();
        failed.handle(Command::MarkFailed { code: 3 });
        let generation = failed.seek_generation();
        assert!(failed.handle(Command::MarkEnded).is_empty());
        assert_eq!(failed.state(), PlaybackState::Failed);
        assert_eq!(failed.seek_generation(), generation);
    }

    fn playing() -> Transport {
        let mut t = Transport::new();
        t.handle(Command::Load { uri: "x".into() });
        t.handle(Command::MarkLoaded);
        t
    }
}
