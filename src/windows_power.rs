//! Windows power/screensaver inhibition, with no UI and no playback execution.
//!
//! Callers feed a plain [`PowerPolicy`] snapshot into [`PowerManager`]; the
//! policy/state machine is pure and only the thin backend here touches
//! `SetThreadExecutionState`. Errors are fail-open: the app keeps running with
//! normal power management rather than failing a transition.

// Win32 EXECUTION_STATE bits, as plain ints so the policy layer stays pure.
pub const ES_SYSTEM_REQUIRED: u32 = 0x0000_0001;
pub const ES_DISPLAY_REQUIRED: u32 = 0x0000_0002;
pub const ES_CONTINUOUS: u32 = 0x8000_0000;

#[cfg(windows)]
use windows::Win32::System::Power::{SetThreadExecutionState, EXECUTION_STATE};

/// Applies raw EXECUTION_STATE flags. Injectable so tests never touch the OS.
pub trait ExecutionStateBackend {
    fn set(&self, flags: u32);
}

/// Real kernel32 backend. Fail-open: a failed call is logged and ignored.
pub struct SystemBackend;

impl ExecutionStateBackend for SystemBackend {
    fn set(&self, flags: u32) {
        #[cfg(windows)]
        {
            let previous = unsafe { SetThreadExecutionState(EXECUTION_STATE(flags)) };
            if previous.0 == 0 {
                crate::diag::warn(
                    "SetThreadExecutionState failed; continuing without power inhibition",
                );
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackPhase {
    Stopped,
    Paused,
    Playing,
}

/// Everything the policy needs, as pure data from the caller.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PowerPolicy {
    pub phase: PlaybackPhase,
    pub has_video: bool,
    pub fullscreen: bool,
    /// "Prevent sleep" setting -> `ES_SYSTEM_REQUIRED` while inhibited.
    pub prevent_sleep: bool,
    /// "Prevent display sleep" setting -> `ES_DISPLAY_REQUIRED` while inhibited.
    pub prevent_display_sleep: bool,
}

/// Desired EXECUTION_STATE bits; `0` means no inhibition.
pub fn desired_flags(policy: PowerPolicy) -> u32 {
    if policy.phase != PlaybackPhase::Playing {
        return 0;
    }
    // Policy: only active video playback (windowed or fullscreen) inhibits;
    // audio-only sessions never do.
    if !(policy.has_video || policy.fullscreen) {
        return 0;
    }
    let mut flags = 0;
    if policy.prevent_sleep {
        flags |= ES_SYSTEM_REQUIRED;
    }
    if policy.prevent_display_sleep {
        flags |= ES_DISPLAY_REQUIRED;
    }
    flags
}

/// What the caller must do at the OS boundary to reach the desired state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Transition {
    Unchanged,
    Acquire(u32),
    Release,
}

/// Pure state machine: tracks the flags currently held and reports transitions.
#[derive(Debug, Default)]
pub struct PowerState {
    current: u32,
}

impl PowerState {
    pub fn current(&self) -> u32 {
        self.current
    }

    /// Reconcile with a fresh snapshot. Identical snapshots are no-ops.
    pub fn update(&mut self, policy: PowerPolicy) -> Transition {
        let desired = desired_flags(policy);
        if desired == self.current {
            return Transition::Unchanged;
        }
        self.current = desired;
        if desired == 0 {
            Transition::Release
        } else {
            Transition::Acquire(desired)
        }
    }

    /// Force a release (e.g. on stop). Idempotent.
    pub fn release(&mut self) -> Transition {
        if self.current == 0 {
            Transition::Unchanged
        } else {
            self.current = 0;
            Transition::Release
        }
    }
}

/// RAII owner of Nova's power-inhibition request. Dropping it releases the
/// request, so app exit needs no explicit cleanup. EXECUTION_STATE is per-thread:
/// keep one manager on the thread that drives playback updates.
pub struct PowerManager<B: ExecutionStateBackend = SystemBackend> {
    backend: B,
    state: PowerState,
}

impl PowerManager<SystemBackend> {
    pub fn with_system_backend() -> Self {
        Self::new(SystemBackend)
    }
}

impl<B: ExecutionStateBackend> PowerManager<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            state: PowerState::default(),
        }
    }

    pub fn state(&self) -> &PowerState {
        &self.state
    }

    /// Apply a fresh snapshot; no OS call when nothing changed.
    pub fn update(&mut self, policy: PowerPolicy) {
        match self.state.update(policy) {
            Transition::Unchanged => {}
            Transition::Release => self.backend.set(ES_CONTINUOUS),
            Transition::Acquire(flags) => self.backend.set(flags | ES_CONTINUOUS),
        }
    }

    /// Explicit release (e.g. on stop). Idempotent.
    pub fn release(&mut self) {
        if self.state.release() == Transition::Release {
            self.backend.set(ES_CONTINUOUS);
        }
    }
}

impl<B: ExecutionStateBackend> Drop for PowerManager<B> {
    fn drop(&mut self) {
        self.release();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    #[derive(Clone, Default)]
    struct Recorder(Rc<RefCell<Vec<u32>>>);

    impl ExecutionStateBackend for Recorder {
        fn set(&self, flags: u32) {
            self.0.borrow_mut().push(flags);
        }
    }

    fn policy(
        phase: PlaybackPhase,
        has_video: bool,
        fullscreen: bool,
        prevent_sleep: bool,
        prevent_display_sleep: bool,
    ) -> PowerPolicy {
        PowerPolicy {
            phase,
            has_video,
            fullscreen,
            prevent_sleep,
            prevent_display_sleep,
        }
    }

    fn playing_video() -> PowerPolicy {
        policy(PlaybackPhase::Playing, true, false, true, true)
    }

    #[test]
    fn only_playing_video_inhibits() {
        let both = ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED;
        for phase in [PlaybackPhase::Stopped, PlaybackPhase::Paused] {
            assert_eq!(desired_flags(policy(phase, true, true, true, true)), 0);
        }
        assert_eq!(
            desired_flags(policy(PlaybackPhase::Playing, false, false, true, true)),
            0
        );
        assert_eq!(
            desired_flags(policy(PlaybackPhase::Playing, true, false, true, true)),
            both
        );
        assert_eq!(
            desired_flags(policy(PlaybackPhase::Playing, false, true, true, true)),
            both
        );
    }

    #[test]
    fn settings_select_system_and_display_bits() {
        let cases = [
            (true, false, ES_SYSTEM_REQUIRED),
            (false, true, ES_DISPLAY_REQUIRED),
            (true, true, ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED),
            (false, false, 0),
        ];
        for (sleep, display, expected) in cases {
            let p = policy(PlaybackPhase::Playing, true, false, sleep, display);
            assert_eq!(desired_flags(p), expected);
        }
    }

    #[test]
    fn state_machine_transitions_cover_play_pause_stop_and_flag_changes() {
        let mut state = PowerState::default();
        assert_eq!(state.update(playing_video()), Transition::Acquire(3));
        assert_eq!(state.current(), 3);
        assert_eq!(
            state.update(policy(PlaybackPhase::Paused, true, false, true, true)),
            Transition::Release
        );
        assert_eq!(state.current(), 0);
        assert_eq!(
            state.update(policy(PlaybackPhase::Stopped, true, false, true, true)),
            Transition::Unchanged
        );
        assert_eq!(
            state.update(policy(PlaybackPhase::Playing, true, false, true, false)),
            Transition::Acquire(ES_SYSTEM_REQUIRED)
        );
        assert_eq!(
            state.update(playing_video()),
            Transition::Acquire(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED)
        );
        assert_eq!(state.release(), Transition::Release);
        assert_eq!(state.release(), Transition::Unchanged);
    }

    #[test]
    fn repeated_snapshots_are_idempotent_at_the_os_boundary() {
        let recorder = Recorder::default();
        let mut manager = PowerManager::new(recorder.clone());
        for _ in 0..3 {
            manager.update(playing_video());
        }
        let calls = recorder.0.borrow().clone();
        assert_eq!(calls, [ES_CONTINUOUS | 3]);
    }

    #[test]
    fn dropping_the_manager_releases_exactly_once() {
        let recorder = Recorder::default();
        {
            let mut manager = PowerManager::new(recorder.clone());
            manager.update(playing_video());
        }
        let calls = recorder.0.borrow().clone();
        assert_eq!(calls, [ES_CONTINUOUS | 3, ES_CONTINUOUS]);
    }

    #[test]
    fn explicit_release_is_idempotent_and_drop_does_not_double_release() {
        let recorder = Recorder::default();
        {
            let mut manager = PowerManager::new(recorder.clone());
            manager.update(playing_video());
            manager.release();
            manager.release();
        }
        let calls = recorder.0.borrow().clone();
        assert_eq!(calls, [ES_CONTINUOUS | 3, ES_CONTINUOUS]);
    }

    #[test]
    #[ignore = "mutates this thread's execution state; run manually"]
    fn live_set_thread_execution_state() {
        let backend = SystemBackend;
        backend.set(ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED | ES_CONTINUOUS);
        backend.set(ES_CONTINUOUS);
    }
}
