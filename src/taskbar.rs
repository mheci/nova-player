//! UI-free taskbar integration: a pure state/diff model plus best-effort
//! `ITaskbarList3` calls.
//!
//! The model owns no HWND, GPUI state or clock: callers pass an HWND and an
//! injected `Instant` to [`TaskbarController::apply`]. Every Windows call is
//! fail-open — invalid handles and COM failures are logged and ignored. The
//! window title is deliberately untouched; progress lives only in the taskbar.

#![cfg(windows)]

use std::time::{Duration, Instant};

use windows::core::PCWSTR;
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_APARTMENTTHREADED,
};
use windows::Win32::UI::Shell::{
    ITaskbarList3, TaskbarList, TBPFLAG, TBPF_ERROR, TBPF_INDETERMINATE, TBPF_NOPROGRESS,
    TBPF_NORMAL, TBPF_PAUSED,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FlashWindowEx, IsWindow, FLASHWINFO, FLASHW_ALL, FLASHW_STOP, HICON,
};

use crate::diag;
use crate::library_worker;
use crate::update_notification::UpdateState;

/// Windows taskbar progress uses 1000 discrete steps.
pub const PROGRESS_UNITS: u64 = 1000;
/// Repeated progress ticks closer than this are dropped: a percentage bar
/// cannot show them, and each call creates a COM object.
pub const DEFAULT_MIN_INTERVAL: Duration = Duration::from_millis(100);
/// Upper bound for one background-completion flash burst.
pub const MAX_FLASH_COUNT: u32 = 3;

/// Taskbar progress kind. `Fraction` is always clamped to `0.0..=1.0`.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum Progress {
    #[default]
    None,
    Indeterminate,
    Paused,
    Error,
    Fraction(f32),
}

impl Progress {
    /// Clamp an arbitrary ratio; non-finite values clear the bar.
    pub fn fraction(value: f32) -> Self {
        if !value.is_finite() {
            return Self::None;
        }
        Self::Fraction(value.clamp(0.0, 1.0))
    }

    /// Ratio of two counters. A missing/zero total is indeterminate, not 0%.
    pub fn ratio(done: f64, total: f64) -> Self {
        if !done.is_finite() || !total.is_finite() || total <= 0.0 {
            return Self::Indeterminate;
        }
        Self::fraction((done / total) as f32)
    }

    /// Completed units out of [`PROGRESS_UNITS`]; zero for non-fraction states.
    pub fn units(self) -> u64 {
        match self {
            Self::Fraction(value) => (value * PROGRESS_UNITS as f32)
                .round()
                .clamp(0.0, PROGRESS_UNITS as f32) as u64,
            _ => 0,
        }
    }

    pub fn flag(self) -> TBPFLAG {
        match self {
            Self::None => TBPF_NOPROGRESS,
            Self::Indeterminate => TBPF_INDETERMINATE,
            Self::Paused => TBPF_PAUSED,
            Self::Error => TBPF_ERROR,
            Self::Fraction(_) => TBPF_NORMAL,
        }
    }

    /// Short label for tooltips/logging; never part of the window title.
    pub fn label(self) -> String {
        match self {
            Self::None => String::new(),
            Self::Indeterminate => "Working…".to_owned(),
            Self::Paused => "Paused".to_owned(),
            Self::Error => "Error".to_owned(),
            Self::Fraction(value) => format!("{}%", (value * 100.0).round() as u8),
        }
    }
}

/// Which small badge belongs on the taskbar button.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OverlayIcon {
    #[default]
    None,
    Play,
    Pause,
    Error,
}

impl OverlayIcon {
    /// Accessible description passed to `SetOverlayIcon`.
    pub fn description(self) -> PCWSTR {
        match self {
            Self::None => windows::core::w!(""),
            Self::Play => windows::core::w!("Playing"),
            Self::Pause => windows::core::w!("Paused"),
            Self::Error => windows::core::w!("Error"),
        }
    }
}

/// Icons owned by the host. A missing icon for a state means "skip that call";
/// `None` (clear) never needs an icon.
#[derive(Clone, Copy, Debug, Default)]
pub struct OverlayIcons {
    pub play: Option<HICON>,
    pub pause: Option<HICON>,
    pub error: Option<HICON>,
}

impl OverlayIcons {
    fn for_state(self, state: OverlayIcon) -> Option<HICON> {
        match state {
            OverlayIcon::None => Some(HICON(std::ptr::null_mut())),
            OverlayIcon::Play => self.play,
            OverlayIcon::Pause => self.pause,
            OverlayIcon::Error => self.error,
        }
    }
}

/// Partial taskbar update: `None` fields leave the current value alone. This
/// lets scan/update events change progress without clobbering the playback
/// badge.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TaskbarState {
    pub progress: Option<Progress>,
    pub overlay: Option<OverlayIcon>,
}

impl TaskbarState {
    /// Playback position drives the bar; pausing freezes it as `Paused`, and a
    /// playback error turns both bar and badge red.
    pub fn from_playback(
        playing: bool,
        position_secs: f64,
        duration_secs: f64,
        error: bool,
    ) -> Self {
        let progress = if error {
            Progress::Error
        } else if playing {
            Progress::ratio(position_secs, duration_secs)
        } else {
            Progress::Paused
        };
        let overlay = if error {
            OverlayIcon::Error
        } else if playing {
            OverlayIcon::Play
        } else {
            OverlayIcon::Pause
        };
        Self {
            progress: Some(progress),
            overlay: Some(overlay),
        }
    }

    /// Scan progress comes from `found`/`indexed` counters; `finished` and
    /// `cancelled` clear the bar. No scan event changes the playback badge.
    pub fn from_scan_event(event: &library_worker::Event) -> Self {
        let progress = match event {
            library_worker::Event::Started => Progress::Indeterminate,
            library_worker::Event::Progress { found, indexed } => {
                Progress::ratio(*indexed as f64, *found as f64)
            }
            library_worker::Event::ItemIndexed { .. }
            | library_worker::Event::ItemEnriched { .. }
            | library_worker::Event::Snapshot(_) => return Self::default(),
            library_worker::Event::EnrichProgress { found, enriched } => {
                Progress::ratio(*enriched as f64, *found as f64)
            }
            library_worker::Event::Finished { .. }
            | library_worker::Event::EnrichFinished { .. }
            | library_worker::Event::Cancelled => Progress::None,
            library_worker::Event::Failed { .. } => Progress::Error,
        };
        let overlay = match event {
            library_worker::Event::Failed { .. } => Some(OverlayIcon::Error),
            _ => None,
        };
        Self {
            progress: Some(progress),
            overlay,
        }
    }

    /// Update metadata work is indeterminate (no byte counts in the model);
    /// an update error is shown as an error bar and badge.
    pub fn from_update(state: &UpdateState) -> Self {
        let (progress, overlay) = match state {
            UpdateState::Checking { .. }
            | UpdateState::DownloadingMetadata { .. }
            | UpdateState::Downloading { .. } => (Progress::Indeterminate, None),
            UpdateState::Error { .. } => (Progress::Error, Some(OverlayIcon::Error)),
            UpdateState::Idle
            | UpdateState::Available { .. }
            | UpdateState::ReadyToInstall { .. }
            | UpdateState::UpToDate => (Progress::None, None),
        };
        Self {
            progress: Some(progress),
            overlay,
        }
    }
}

/// Calls a given pure update would produce. Kept separate from Win32 so the
/// dedupe/throttle policy is testable without a taskbar.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct TaskbarPlan {
    pub progress_state: Option<Progress>,
    pub progress_value: Option<u64>,
    pub overlay: Option<OverlayIcon>,
}

impl TaskbarPlan {
    pub fn is_empty(&self) -> bool {
        self.progress_state.is_none() && self.progress_value.is_none() && self.overlay.is_none()
    }
}

/// Flash burst policy for a completion that happened in the background.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlashCommand {
    Start { count: u32 },
    Stop,
}

#[derive(Debug, Default)]
pub struct FlashController {
    active: Option<u32>,
}

impl FlashController {
    pub fn is_active(&self) -> bool {
        self.active.is_some()
    }

    /// Requests a bounded burst; foreground completions and duplicate requests
    /// while the same burst is active produce no call.
    pub fn completion(&mut self, foreground: bool, count: u32) -> Option<FlashCommand> {
        if foreground {
            return None;
        }
        let count = count.clamp(1, MAX_FLASH_COUNT);
        let command = FlashCommand::Start { count };
        if self.active == Some(count) {
            return None;
        }
        self.active = Some(count);
        Some(command)
    }

    /// Host calls this when the burst ends (foreground gained or timer fired).
    pub fn finished(&mut self) -> Option<FlashCommand> {
        self.stop()
    }

    pub fn stop(&mut self) -> Option<FlashCommand> {
        self.active.take().map(|_| FlashCommand::Stop)
    }
}

/// Owns the last applied state and issues only the needed Win32 calls.
#[derive(Debug)]
pub struct TaskbarController {
    applied: TaskbarState,
    icons: OverlayIcons,
    min_interval: Duration,
    last_progress_at: Option<Instant>,
    flash: FlashController,
}

impl TaskbarController {
    pub fn new(icons: OverlayIcons) -> Self {
        Self::with_min_interval(icons, DEFAULT_MIN_INTERVAL)
    }

    pub fn with_min_interval(icons: OverlayIcons, min_interval: Duration) -> Self {
        Self {
            applied: TaskbarState::default(),
            icons,
            min_interval,
            last_progress_at: None,
            flash: FlashController::default(),
        }
    }

    pub fn state(&self) -> &TaskbarState {
        &self.applied
    }

    pub fn flash_policy(&self) -> &FlashController {
        &self.flash
    }

    /// Decide which calls an update requires, with time supplied by the caller.
    pub fn plan(&self, update: TaskbarState, now: Instant) -> TaskbarPlan {
        let mut plan = TaskbarPlan::default();
        if let Some(progress) = update.progress {
            let applied = self.applied.progress.unwrap_or_default();
            if progress != applied {
                let state_changed = progress.flag() != applied.flag();
                if state_changed {
                    plan.progress_state = Some(progress);
                }
                if let Progress::Fraction(_) = progress {
                    let units = progress.units();
                    let last_units = match applied {
                        Progress::Fraction(_) => applied.units(),
                        _ => 0,
                    };
                    let elapsed = self
                        .last_progress_at
                        .and_then(|last| now.checked_duration_since(last))
                        .is_some_and(|age| age >= self.min_interval);
                    if units != last_units
                        && (self.last_progress_at.is_none() || state_changed || elapsed)
                    {
                        plan.progress_value = Some(units);
                    }
                }
            }
        }
        if let Some(overlay) = update.overlay {
            if Some(overlay) != self.applied.overlay {
                plan.overlay = Some(overlay);
            }
        }
        plan
    }

    /// Best-effort application: invalid HWND, missing COM or failed calls never
    /// fail the caller. Returns the calls that were attempted.
    pub fn apply(&mut self, hwnd: HWND, update: TaskbarState, now: Instant) -> TaskbarPlan {
        let plan = self.plan(update, now);
        if plan.is_empty() || !valid_hwnd(hwnd) {
            return plan;
        }
        if let Some(progress) = plan.progress_state {
            let _ = with_taskbar("progress state", hwnd, |taskbar| unsafe {
                taskbar.SetProgressState(hwnd, progress.flag())
            });
        }
        if let Some(units) = plan.progress_value {
            let _ = with_taskbar("progress value", hwnd, |taskbar| unsafe {
                taskbar.SetProgressValue(hwnd, units, PROGRESS_UNITS)
            });
        }
        let mut overlay_sent = false;
        if let Some(overlay) = plan.overlay {
            if let Some(icon) = self.icons.for_state(overlay) {
                overlay_sent = with_taskbar("overlay icon", hwnd, |taskbar| unsafe {
                    taskbar.SetOverlayIcon(hwnd, icon, overlay.description())
                })
                .is_some();
            }
        }
        self.commit(update, &plan, now, overlay_sent);
        plan
    }

    fn commit(
        &mut self,
        update: TaskbarState,
        plan: &TaskbarPlan,
        now: Instant,
        overlay_sent: bool,
    ) {
        if plan.progress_state.is_some() || plan.progress_value.is_some() {
            self.applied.progress = update.progress;
        }
        if overlay_sent {
            self.applied.overlay = update.overlay;
        }
        if plan.progress_value.is_some() {
            self.last_progress_at = Some(now);
        }
    }

    /// Flash the taskbar button once when a background job finishes. Returns
    /// true only when Windows accepted the request.
    pub fn flash_on_completion(&mut self, hwnd: HWND, foreground: bool, count: u32) -> bool {
        let Some(command) = self.flash.completion(foreground, count) else {
            return false;
        };
        self.flash(hwnd, command)
    }

    pub fn stop_flash(&mut self, hwnd: HWND) -> bool {
        let Some(command) = self.flash.stop() else {
            return false;
        };
        self.flash(hwnd, command)
    }

    fn flash(&self, hwnd: HWND, command: FlashCommand) -> bool {
        if !valid_hwnd(hwnd) {
            return false;
        }
        let (flags, count) = match command {
            FlashCommand::Start { count } => (FLASHW_ALL, count),
            FlashCommand::Stop => (FLASHW_STOP, 0),
        };
        let info = FLASHWINFO {
            cbSize: std::mem::size_of::<FLASHWINFO>() as u32,
            hwnd,
            dwFlags: flags,
            uCount: count,
            dwTimeout: 0,
        };
        unsafe { FlashWindowEx(&info).as_bool() }
    }
}

fn valid_hwnd(hwnd: HWND) -> bool {
    !hwnd.0.is_null() && unsafe { IsWindow(Some(hwnd)) }.as_bool()
}

/// COM is initialized for every call: the taskbar object is apartment-bound and
/// must not be cached across threads. Failures are logged, never propagated.
fn with_taskbar<T>(
    label: &str,
    hwnd: HWND,
    call: impl FnOnce(&ITaskbarList3) -> windows::core::Result<T>,
) -> Option<T> {
    if !valid_hwnd(hwnd) {
        return None;
    }
    unsafe {
        // S_FALSE means already initialized on this thread; RPC_E_CHANGED_MODE
        // means an MTA is active. Both still allow CoCreateInstance to run.
        let owns_com = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let _guard = ComGuard(owns_com);
        let taskbar: ITaskbarList3 = match CoCreateInstance(&TaskbarList, None, CLSCTX_ALL) {
            Ok(taskbar) => taskbar,
            Err(error) => {
                diag::warn(format_args!("taskbar {label}: no taskbar object: {error}"));
                return None;
            }
        };
        match call(&taskbar) {
            Ok(value) => Some(value),
            Err(error) => {
                diag::warn(format_args!("taskbar {label} failed: {error}"));
                None
            }
        }
    }
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe { CoUninitialize() };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

    use crate::library_worker::ScanStats;
    use crate::update_check::UpdateError;

    fn scan_progress(found: usize, indexed: usize) -> TaskbarState {
        TaskbarState::from_scan_event(&library_worker::Event::Progress { found, indexed })
    }

    /// Emulate a successful apply without touching COM or an HWND.
    fn stage(controller: &mut TaskbarController, state: TaskbarState, now: Instant) -> TaskbarPlan {
        let plan = controller.plan(state, now);
        controller.commit(state, &plan, now, plan.overlay.is_some());
        plan
    }

    #[test]
    fn progress_kinds_map_to_flags_units_and_labels() {
        let cases = [
            (Progress::None, TBPF_NOPROGRESS, 0, ""),
            (Progress::Indeterminate, TBPF_INDETERMINATE, 0, "Working…"),
            (Progress::Paused, TBPF_PAUSED, 0, "Paused"),
            (Progress::Error, TBPF_ERROR, 0, "Error"),
            (Progress::fraction(0.425), TBPF_NORMAL, 425, "43%"),
            (Progress::fraction(1.0), TBPF_NORMAL, PROGRESS_UNITS, "100%"),
        ];
        for (progress, flag, units, label) in cases {
            assert_eq!(progress.flag(), flag, "{progress:?}");
            assert_eq!(progress.units(), units, "{progress:?}");
            assert_eq!(progress.label(), label, "{progress:?}");
        }
    }

    #[test]
    fn ratios_are_clamped_and_bad_inputs_are_safe() {
        assert_eq!(Progress::fraction(-1.0), Progress::Fraction(0.0));
        assert_eq!(Progress::fraction(2.0), Progress::Fraction(1.0));
        assert_eq!(Progress::fraction(f32::NAN), Progress::None);
        assert_eq!(Progress::ratio(3.0, 0.0), Progress::Indeterminate);
        assert_eq!(Progress::ratio(f64::INFINITY, 4.0), Progress::Indeterminate);
        assert_eq!(Progress::ratio(-5.0, 10.0), Progress::Fraction(0.0));
        assert_eq!(Progress::ratio(15.0, 10.0), Progress::Fraction(1.0));
    }

    #[test]
    fn playback_scan_and_update_states_map_to_taskbar_states() {
        let playing = TaskbarState::from_playback(true, 5.0, 10.0, false);
        assert_eq!(playing.progress, Some(Progress::Fraction(0.5)));
        assert_eq!(playing.overlay, Some(OverlayIcon::Play));

        let paused = TaskbarState::from_playback(false, 5.0, 10.0, false);
        assert_eq!(paused.progress, Some(Progress::Paused));
        assert_eq!(paused.overlay, Some(OverlayIcon::Pause));

        let broken = TaskbarState::from_playback(true, 5.0, 10.0, true);
        assert_eq!(broken.progress, Some(Progress::Error));
        assert_eq!(broken.overlay, Some(OverlayIcon::Error));

        assert_eq!(scan_progress(8, 2).progress, Some(Progress::Fraction(0.25)));
        assert_eq!(scan_progress(0, 2).progress, Some(Progress::Indeterminate));
        let started = TaskbarState::from_scan_event(&library_worker::Event::Started);
        assert_eq!(started.progress, Some(Progress::Indeterminate));
        let snapshot = TaskbarState::from_scan_event(&library_worker::Event::Snapshot(vec![]));
        assert_eq!(snapshot, TaskbarState::default());
        let done = TaskbarState::from_scan_event(&library_worker::Event::Finished {
            stats: ScanStats::default(),
        });
        assert_eq!(done.progress, Some(Progress::None));
        assert_eq!(done.overlay, None, "scans never replace the playback badge");
        let failed = TaskbarState::from_scan_event(&library_worker::Event::Failed {
            message: "disk gone".into(),
        });
        assert_eq!(failed.progress, Some(Progress::Error));
        assert_eq!(failed.overlay, Some(OverlayIcon::Error));

        let checking = TaskbarState::from_update(&UpdateState::Checking { token: 1 });
        assert_eq!(checking.progress, Some(Progress::Indeterminate));
        assert_eq!(checking.overlay, None);
        let error = TaskbarState::from_update(&UpdateState::Error {
            error: UpdateError::Http,
        });
        assert_eq!(error.progress, Some(Progress::Error));
        assert_eq!(error.overlay, Some(OverlayIcon::Error));
        let idle = TaskbarState::from_update(&UpdateState::UpToDate);
        assert_eq!(idle.progress, Some(Progress::None));
    }

    #[test]
    fn unchanged_updates_produce_no_calls() {
        let now = Instant::now();
        let mut controller = TaskbarController::new(OverlayIcons::default());
        let state = TaskbarState {
            progress: Some(Progress::Paused),
            overlay: Some(OverlayIcon::Pause),
        };
        assert_eq!(
            stage(&mut controller, state, now),
            TaskbarPlan {
                progress_state: Some(Progress::Paused),
                overlay: Some(OverlayIcon::Pause),
                ..TaskbarPlan::default()
            }
        );
        assert_eq!(controller.plan(state, now), TaskbarPlan::default());
    }

    #[test]
    fn progress_updates_are_throttled_and_quantized() {
        let now = Instant::now();
        let interval = Duration::from_millis(100);
        let mut controller =
            TaskbarController::with_min_interval(OverlayIcons::default(), interval);

        let first = TaskbarState {
            progress: Some(Progress::fraction(0.1)),
            overlay: None,
        };
        assert_eq!(stage(&mut controller, first, now).progress_value, Some(100));
        // Within the interval, even a different value is dropped.
        let soon = TaskbarState {
            progress: Some(Progress::fraction(0.2)),
            overlay: None,
        };
        assert_eq!(
            controller.plan(soon, now + interval / 2),
            TaskbarPlan::default()
        );
        // Quantization to 1/1000 dedupes sub-step jitter.
        let jitter = TaskbarState {
            progress: Some(Progress::fraction(0.2001)),
            overlay: None,
        };
        assert_eq!(
            stage(&mut controller, soon, now + interval).progress_value,
            Some(200)
        );
        assert_eq!(
            controller.plan(jitter, now + interval),
            TaskbarPlan::default(),
            "quantization dedupes sub-step jitter"
        );
        let later = TaskbarState {
            progress: Some(Progress::fraction(0.3)),
            overlay: None,
        };
        assert_eq!(
            controller.plan(later, now + interval),
            TaskbarPlan::default(),
            "a just-applied value restarts the throttle window"
        );
        assert_eq!(
            controller.plan(later, now + 2 * interval).progress_value,
            Some(300)
        );
    }

    #[test]
    fn state_changes_bypass_throttle_and_overlay_changes_are_independent() {
        let now = Instant::now();
        let mut controller =
            TaskbarController::with_min_interval(OverlayIcons::default(), Duration::from_secs(60));
        let playing = TaskbarState::from_playback(true, 1.0, 4.0, false);
        let plan = stage(&mut controller, playing, now);
        assert_eq!(plan.progress_state, Some(Progress::Fraction(0.25)));
        assert_eq!(plan.progress_value, Some(250));
        assert_eq!(plan.overlay, Some(OverlayIcon::Play));

        // A pause changes the flag; the new position is sent immediately.
        let paused = TaskbarState::from_playback(false, 2.0, 4.0, false);
        let plan = stage(&mut controller, paused, now);
        assert_eq!(plan.progress_state, Some(Progress::Paused));
        assert_eq!(plan.progress_value, None);
        assert_eq!(plan.overlay, Some(OverlayIcon::Pause));

        let resumed = TaskbarState::from_playback(true, 3.0, 4.0, false);
        let plan = controller.plan(resumed, now);
        assert_eq!(plan.progress_state, Some(Progress::Fraction(0.75)));
        assert_eq!(plan.progress_value, Some(750), "resume bypasses throttle");
    }

    #[test]
    fn flash_requests_are_bounded_suppressed_and_stoppable() {
        let mut flash = FlashController::default();
        assert_eq!(flash.completion(true, 3), None, "foreground needs no flash");
        assert!(!flash.is_active());
        assert_eq!(
            flash.completion(false, 99),
            Some(FlashCommand::Start {
                count: MAX_FLASH_COUNT
            })
        );
        assert!(flash.is_active());
        assert_eq!(flash.completion(false, MAX_FLASH_COUNT), None, "dedupe");
        assert_eq!(
            flash.completion(false, 1),
            Some(FlashCommand::Start { count: 1 }),
            "a different count replaces the burst"
        );
        assert_eq!(flash.stop(), Some(FlashCommand::Stop));
        assert_eq!(flash.stop(), None);
        assert_eq!(
            flash.completion(false, 0),
            Some(FlashCommand::Start { count: 1 }),
            "zero-count requests clamp to one"
        );
        assert_eq!(flash.finished(), Some(FlashCommand::Stop));
        assert!(!flash.is_active());
    }

    #[test]
    #[ignore = "requires a visible app window and a real Windows taskbar"]
    fn live_taskbar_calls_are_fail_open() {
        let mut controller = TaskbarController::new(OverlayIcons::default());
        let hwnd = unsafe { GetForegroundWindow() };
        let now = Instant::now();
        let _ = controller.apply(
            hwnd,
            TaskbarState::from_playback(true, 1.0, 10.0, false),
            now,
        );
        let _ = controller.flash_on_completion(hwnd, false, 1);
        let _ = controller.stop_flash(hwnd);
    }
}
