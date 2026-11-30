//! Platform-neutral window-state persistence and restore policy.
//!
//! This module deliberately knows nothing about GPUI, win32 or any window
//! handle: it owns plain data plus the rules for turning saved geometry into a
//! safe startup plan. All rectangles are **integral physical screen pixels**.
//! GPUI works in logical points, so callers divide by the DPI scale (see
//! [`Rect::to_logical`] / [`Rect::from_logical`]) before building `Bounds`.
//!
//! Main-window and mini-player geometry live in separate fields. There is no
//! field at all for the video overlay or HUD windows, so their bounds cannot be
//! mistaken for the main window's bounds when saving state.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

/// Bump only when the on-disk layout changes incompatibly: older versions are
/// rejected wholesale so we never restore half-understood geometry.
pub const SCHEMA_VERSION: u32 = 1;

/// Startup size when there is no usable saved geometry, in physical pixels.
pub const DEFAULT_MAIN_SIZE: (i32, i32) = (1280, 760);
pub const DEFAULT_MINI_SIZE: (i32, i32) = (320, 120);
/// Smaller windows are treated as corrupt rather than restored.
const MIN_MAIN_SIZE: (i32, i32) = (320, 240);
const MIN_MINI_SIZE: (i32, i32) = (160, 120);
const MAX_DIMENSION: i32 = 16_384;

/// Axis-aligned rectangle in integral physical screen pixels.
///
/// Origins may be negative (monitors to the left/above the primary monitor).
/// This is the same coordinate space as win32 `GetWindowRect`, not GPUI points.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
}

impl Rect {
    pub fn new(x: i32, y: i32, width: i32, height: i32) -> Self {
        Self {
            x,
            y,
            width,
            height,
        }
    }

    pub fn right(&self) -> i32 {
        self.x.saturating_add(self.width)
    }

    pub fn bottom(&self) -> i32 {
        self.y.saturating_add(self.height)
    }

    pub fn center(&self) -> (f32, f32) {
        (
            self.x as f32 + self.width as f32 / 2.0,
            self.y as f32 + self.height as f32 / 2.0,
        )
    }

    /// A positive, bounded size: zero/negative/huge rects are never restored.
    fn shape_ok(&self) -> bool {
        self.width > 0
            && self.height > 0
            && self.width <= MAX_DIMENSION
            && self.height <= MAX_DIMENSION
    }

    /// Overlap area with another rect, saturating at zero. Used to decide
    /// whether saved geometry is on any current monitor at all.
    fn intersection_area(&self, other: &Rect) -> i64 {
        let w =
            (self.right() as i64).min(other.right() as i64) - (self.x as i64).max(other.x as i64);
        let h =
            (self.bottom() as i64).min(other.bottom() as i64) - (self.y as i64).max(other.y as i64);
        w.max(0) * h.max(0)
    }

    /// Physical pixels -> GPUI logical points `(x, y, width, height)`.
    ///
    /// GPUI takes `px(f32)` values, so a caller builds
    /// `Bounds { origin: point(px(x)), size: size(px(w), px(h)) }` from this
    /// tuple. No GPUI type is used here to keep the model UI-free.
    pub fn to_logical(&self, scale: f32) -> (f32, f32, f32, f32) {
        let scale = valid_scale_or(scale, 1.0);
        (
            self.x as f32 / scale,
            self.y as f32 / scale,
            self.width as f32 / scale,
            self.height as f32 / scale,
        )
    }

    /// GPUI logical points -> integral physical pixels, rounding halves away
    /// from zero. Pass the same scale used with `to_logical`.
    pub fn from_logical(x: f32, y: f32, width: f32, height: f32, scale: f32) -> Self {
        let scale = valid_scale_or(scale, 1.0);
        Self::new(
            (x * scale).round() as i32,
            (y * scale).round() as i32,
            (width * scale).round() as i32,
            (height * scale).round() as i32,
        )
    }

    /// Move and/or shrink just enough to fit `area`, keeping integer pixels.
    fn clamp_into(&mut self, area: Rect, min: (i32, i32)) {
        self.width = self.width.clamp(min.0, area.width.max(min.0));
        self.height = self.height.clamp(min.1, area.height.max(min.1));
        self.x = self
            .x
            .clamp(area.x, area.right().saturating_sub(self.width).max(area.x));
        self.y = self.y.clamp(
            area.y,
            area.bottom().saturating_sub(self.height).max(area.y),
        );
    }
}

/// A monitor as the UI layer sees it, independent of any platform API.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    /// Stable identity: Windows device name (e.g. `\\.\DISPLAY1`). Matching by
    /// name lets a moved monitor keep its window; a removed one falls back to
    /// the nearest current monitor.
    pub name: String,
    /// Full monitor rectangle in physical pixels.
    pub rect: Rect,
    /// Work area (taskbar excluded) in physical pixels, used for clamping.
    pub work_area: Rect,
}

impl MonitorInfo {
    pub fn new(name: impl Into<String>, rect: Rect, work_area: Rect) -> Self {
        Self {
            name: name.into(),
            rect,
            work_area,
        }
    }

    fn usable_work_area(&self) -> Rect {
        if self.work_area.shape_ok() {
            self.work_area
        } else {
            self.rect
        }
    }
}

/// How the main window should be presented. Maps 1:1 to GPUI's
/// `WindowBounds::{Normal, Maximized, Fullscreen}`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DisplayState {
    #[default]
    Normal,
    Maximized,
    Fullscreen,
}

/// Persisted main-window fields.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MainState {
    #[serde(default)]
    pub display_state: DisplayState,
    #[serde(default)]
    pub always_on_top: bool,
    /// Last windowed bounds even when maximized/fullscreen, in physical px.
    #[serde(default)]
    pub normal_bounds: Option<Rect>,
    /// DPI scale at save time (1.0 = 100%, 1.5 = 150%).
    #[serde(default = "default_scale")]
    pub dpi_scale: f32,
    /// Monitor the bounds were captured on.
    #[serde(default)]
    pub monitor: Option<MonitorInfo>,
}

impl Default for MainState {
    fn default() -> Self {
        Self {
            display_state: DisplayState::Normal,
            always_on_top: false,
            normal_bounds: None,
            dpi_scale: 1.0,
            monitor: None,
        }
    }
}

impl MainState {
    /// Record geometry from the **main player window only**. The video overlay
    /// and HUD are different windows and must never be passed here.
    pub fn set_normal_bounds(&mut self, bounds: Rect) {
        self.normal_bounds = Some(bounds);
    }
}

/// Persisted mini-player fields, kept separate from [`MainState`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MiniState {
    #[serde(default)]
    pub bounds: Option<Rect>,
    #[serde(default = "default_scale")]
    pub dpi_scale: f32,
    #[serde(default)]
    pub monitor: Option<MonitorInfo>,
}

impl Default for MiniState {
    fn default() -> Self {
        Self {
            bounds: None,
            dpi_scale: 1.0,
            monitor: None,
        }
    }
}

impl MiniState {
    /// Record geometry from the **mini-player window only**, never the main
    /// window, the video overlay or a HUD element.
    pub fn set_bounds(&mut self, bounds: Rect) {
        self.bounds = Some(bounds);
    }
}

/// The complete persisted window state, stored in its own JSON file so the
/// settings schema stays untouched.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WindowState {
    pub schema_version: u32,
    #[serde(default)]
    pub main: MainState,
    #[serde(default)]
    pub mini: MiniState,
}

impl Default for WindowState {
    fn default() -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            main: MainState::default(),
            mini: MiniState::default(),
        }
    }
}

/// The startup plan for the main window, in current physical pixels.
#[derive(Debug, Clone, PartialEq)]
pub struct RestorePlan {
    pub bounds: Rect,
    pub display_state: DisplayState,
    pub always_on_top: bool,
    /// Scale used for the plan; compare with the current scale if needed.
    pub dpi_scale: f32,
    /// Monitor chosen for the bounds, or `None` when no monitors were given.
    pub monitor: Option<MonitorInfo>,
    /// True if saved geometry was absent, off-screen, on a removed monitor,
    /// rescaled or clamped.
    pub adjusted: bool,
}

/// The startup plan for the mini-player. `None` means no saved mini geometry.
#[derive(Debug, Clone, PartialEq)]
pub struct MiniRestore {
    pub bounds: Rect,
    pub monitor: Option<MonitorInfo>,
    pub adjusted: bool,
}

impl WindowState {
    pub fn path() -> PathBuf {
        let base = std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));
        base.join("nova-player").join("window-state.json")
    }

    pub fn load() -> Self {
        Self::load_from(&Self::path())
    }

    /// Corrupt or unknown-version files are ignored (and left untouched).
    pub fn load_from(path: &Path) -> Self {
        match fs::read_to_string(path) {
            Ok(text) => match Self::parse(&text) {
                Ok(state) => state,
                Err(e) => {
                    crate::diag::error(format_args!("{e} at {}; using defaults", path.display()));
                    Self::default()
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => {
                crate::diag::error(format_args!(
                    "could not open window state at {}: {e}; using defaults",
                    path.display()
                ));
                Self::default()
            }
        }
    }

    pub fn save(&self) {
        if let Err(e) = self.try_save() {
            crate::diag::error(format_args!("could not save window state: {e}"));
        }
    }

    pub fn try_save(&self) -> Result<(), String> {
        self.save_to(&Self::path())
    }

    /// Atomic write: temp file, flush, rename. Readers never see a partial file.
    pub fn save_to(&self, path: &Path) -> Result<(), String> {
        let json = serde_json::to_string_pretty(self)
            .map_err(|e| format!("serialize window state: {e}"))?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|e| format!("create directory {}: {e}", parent.display()))?;
        }
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let mut name = path.file_name().unwrap_or_default().to_os_string();
        name.push(format!(
            ".tmp-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let tmp = path.with_file_name(name);

        let result = (|| -> Result<(), String> {
            let mut file = OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .open(&tmp)
                .map_err(|e| format!("open temp file {}: {e}", tmp.display()))?;
            file.write_all(json.as_bytes())
                .map_err(|e| format!("write temp file: {e}"))?;
            file.sync_all()
                .map_err(|e| format!("flush temp file: {e}"))?;
            drop(file);
            fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    /// Strict parse: bad JSON, an unknown schema version, absurd rects or an
    /// invalid DPI scale are all rejected instead of silently restored.
    pub fn parse(json: &str) -> Result<Self, String> {
        let state: Self =
            serde_json::from_str(json).map_err(|e| format!("invalid window state JSON: {e}"))?;
        state.validate()?;
        Ok(state)
    }

    /// Shared validation hook for UI-free models that embed window geometry.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema_version != SCHEMA_VERSION {
            return Err(format!(
                "unsupported window-state schema {} (expected {})",
                self.schema_version, SCHEMA_VERSION
            ));
        }
        check_rect(self.main.normal_bounds, "main bounds")?;
        check_rect(self.mini.bounds, "mini bounds")?;
        check_scale(self.main.dpi_scale, "main DPI scale")?;
        check_scale(self.mini.dpi_scale, "mini DPI scale")?;
        check_monitor(self.main.monitor.as_ref(), "main monitor")?;
        check_monitor(self.mini.monitor.as_ref(), "mini monitor")?;
        Ok(())
    }

    /// Build the main-window startup plan from saved state and the monitors
    /// that exist *now*. Off-screen geometry is replaced with a centered
    /// default; a removed monitor or changed DPI is clamped to the nearest
    /// current work area.
    pub fn restore_main(&self, monitors: &[MonitorInfo], current_scale: f32) -> RestorePlan {
        let scale = valid_scale_or(current_scale, 1.0);
        let (bounds, monitor, adjusted) = resolve(
            self.main.normal_bounds.filter(|r| r.shape_ok()),
            self.main.monitor.as_ref(),
            monitors,
            self.main.dpi_scale,
            scale,
            DEFAULT_MAIN_SIZE,
            MIN_MAIN_SIZE,
        );
        RestorePlan {
            bounds,
            display_state: self.main.display_state,
            always_on_top: self.main.always_on_top,
            dpi_scale: scale,
            monitor,
            adjusted,
        }
    }

    /// Build the mini-player startup plan. Independent of main-window state.
    pub fn restore_mini(
        &self,
        monitors: &[MonitorInfo],
        current_scale: f32,
    ) -> Option<MiniRestore> {
        let saved = self.mini.bounds.filter(|r| r.shape_ok())?;
        let (bounds, monitor, adjusted) = resolve(
            Some(saved),
            self.mini.monitor.as_ref(),
            monitors,
            self.mini.dpi_scale,
            valid_scale_or(current_scale, 1.0),
            DEFAULT_MINI_SIZE,
            MIN_MINI_SIZE,
        );
        Some(MiniRestore {
            bounds,
            monitor,
            adjusted,
        })
    }
}

fn default_scale() -> f32 {
    1.0
}

fn valid_scale_or(scale: f32, fallback: f32) -> f32 {
    if scale.is_finite() && (0.25..=4.0).contains(&scale) {
        scale
    } else {
        fallback
    }
}

fn check_scale(scale: f32, label: &str) -> Result<(), String> {
    if scale.is_finite() && (0.25..=4.0).contains(&scale) {
        Ok(())
    } else {
        Err(format!("{label} is not finite or out of range: {scale}"))
    }
}

fn check_rect(rect: Option<Rect>, label: &str) -> Result<(), String> {
    match rect {
        Some(r) if r.shape_ok() => Ok(()),
        Some(r) => Err(format!("{label} has invalid size: {r:?}")),
        None => Ok(()),
    }
}

fn check_monitor(monitor: Option<&MonitorInfo>, label: &str) -> Result<(), String> {
    if let Some(m) = monitor {
        check_rect(Some(m.rect), &format!("{label} rect"))?;
        check_rect(Some(m.work_area), &format!("{label} work area"))?;
    }
    Ok(())
}

fn choose_monitor<'a>(
    saved: Option<Rect>,
    saved_monitor: Option<&MonitorInfo>,
    monitors: &'a [MonitorInfo],
) -> Option<&'a MonitorInfo> {
    if monitors.is_empty() {
        return None;
    }
    // Identity first: a moved/resized monitor still owns its window.
    if let Some(old) = saved_monitor {
        if let Some(m) = monitors
            .iter()
            .find(|m| m.name == old.name && !m.name.is_empty())
        {
            return Some(m);
        }
        if let Some(m) = monitors.iter().find(|m| m.rect == old.rect) {
            return Some(m);
        }
    }
    let Some(saved) = saved else {
        return monitors.first();
    };
    let (cx, cy) = saved.center();
    monitors
        .iter()
        .min_by(|a, b| distance_sq(cx, cy, a).total_cmp(&distance_sq(cx, cy, b)))
}

fn distance_sq(cx: f32, cy: f32, monitor: &MonitorInfo) -> f32 {
    let (mx, my) = monitor.rect.center();
    (cx - mx) * (cx - mx) + (cy - my) * (cy - my)
}

fn default_rect(
    monitors: &[MonitorInfo],
    chosen: Option<&MonitorInfo>,
    size: (i32, i32),
    min: (i32, i32),
) -> Rect {
    let Some(monitor) = chosen.or_else(|| monitors.first()) else {
        return Rect::new(0, 0, size.0, size.1);
    };
    let area = monitor.usable_work_area();
    let w = size.0.clamp(min.0, area.width.max(min.0));
    let h = size.1.clamp(min.1, area.height.max(min.1));
    Rect::new(
        area.x.saturating_add((area.width - w) / 2),
        area.y.saturating_add((area.height - h) / 2),
        w,
        h,
    )
}

/// Shared restore policy for main and mini windows.
fn resolve(
    saved: Option<Rect>,
    saved_monitor: Option<&MonitorInfo>,
    monitors: &[MonitorInfo],
    saved_scale: f32,
    current_scale: f32,
    default_size: (i32, i32),
    min_size: (i32, i32),
) -> (Rect, Option<MonitorInfo>, bool) {
    let chosen = choose_monitor(saved, saved_monitor, monitors);
    let Some(saved) = saved else {
        return (
            default_rect(monitors, chosen, default_size, min_size),
            chosen.cloned(),
            true,
        );
    };
    // Bounds whose monitor was removed are still real window geometry: clamp
    // them onto the nearest current monitor instead of discarding them. Only
    // geometry with no monitor identity and no overlap anywhere is corrupt.
    let monitor_removed = saved_monitor
        .is_some_and(|old| !old.name.is_empty() && !monitors.iter().any(|m| m.name == old.name));
    if !monitors.is_empty()
        && !monitor_removed
        && monitors
            .iter()
            .all(|m| saved.intersection_area(&m.rect) == 0)
    {
        return (
            default_rect(monitors, chosen, default_size, min_size),
            chosen.cloned(),
            true,
        );
    }

    let ratio = (current_scale / valid_scale_or(saved_scale, 1.0)).clamp(0.25, 4.0);
    let anchor = chosen
        .map(|m| (m.usable_work_area().x, m.usable_work_area().y))
        .unwrap_or((0, 0));
    let mut bounds = if (ratio - 1.0).abs() > f32::EPSILON {
        // Keep the position relative to the monitor's work-area origin so a
        // DPI change does not teleport the window across a multi-monitor setup.
        Rect::new(
            anchor
                .0
                .saturating_add(((saved.x as i64 - anchor.0 as i64) as f32 * ratio).round() as i32),
            anchor
                .1
                .saturating_add(((saved.y as i64 - anchor.1 as i64) as f32 * ratio).round() as i32),
            (saved.width as f32 * ratio).round() as i32,
            (saved.height as f32 * ratio).round() as i32,
        )
    } else {
        saved
    };
    if let Some(monitor) = chosen {
        bounds.clamp_into(monitor.usable_work_area(), min_size);
    } else {
        bounds.width = bounds.width.clamp(min_size.0, MAX_DIMENSION);
        bounds.height = bounds.height.clamp(min_size.1, MAX_DIMENSION);
    }
    let name_changed = chosen.map(|m| m.name.as_str()) != saved_monitor.map(|m| m.name.as_str());
    (bounds, chosen.cloned(), bounds != saved || name_changed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn monitor(name: &str, x: i32, y: i32, w: i32, h: i32) -> MonitorInfo {
        MonitorInfo::new(name, Rect::new(x, y, w, h), Rect::new(x, y, w, h - 48))
    }

    fn dual() -> Vec<MonitorInfo> {
        vec![
            monitor("DISPLAY1", 0, 0, 1920, 1080),
            monitor("DISPLAY2", 1920, 0, 1920, 1080),
        ]
    }

    fn sample() -> WindowState {
        let mut state = WindowState::default();
        state.main.always_on_top = true;
        state.main.display_state = DisplayState::Normal;
        state.main.dpi_scale = 1.5;
        state.main.monitor = Some(dual()[0].clone());
        state.main.set_normal_bounds(Rect::new(100, 120, 1280, 760));
        state.mini.dpi_scale = 1.5;
        state.mini.monitor = Some(dual()[1].clone());
        state.mini.set_bounds(Rect::new(2200, 150, 320, 140));
        state
    }

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-window-state-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn roundtrip_preserves_every_field() {
        let state = sample();
        let json = serde_json::to_string_pretty(&state).unwrap();
        assert_eq!(WindowState::parse(&json).unwrap(), state);

        let dir = temp_dir("roundtrip");
        let path = dir.join("window-state.json");
        state.save_to(&path).unwrap();
        assert_eq!(WindowState::load_from(&path), state);
        assert_eq!(state.schema_version, SCHEMA_VERSION);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn off_screen_bounds_reject_to_centered_default() {
        let mut state = WindowState::default();
        state
            .main
            .set_normal_bounds(Rect::new(-9_000, -9_000, 1280, 760));
        let plan = state.restore_main(&dual(), 1.0);

        assert!(plan.adjusted);
        assert_eq!(plan.bounds, Rect::new(320, 136, 1280, 760));
        assert_eq!(plan.monitor.as_ref().unwrap().name, "DISPLAY1");
        assert_eq!(plan.display_state, DisplayState::Normal);
    }

    #[test]
    fn multi_monitor_bounds_clamp_into_nearest_work_area() {
        let mut state = WindowState::default();
        // Straddles both monitors and hangs below the taskbar.
        state
            .main
            .set_normal_bounds(Rect::new(1700, 900, 1280, 760));
        let plan = state.restore_main(&dual(), 1.0);

        assert_eq!(plan.monitor.as_ref().unwrap().name, "DISPLAY2");
        assert_eq!(plan.bounds, Rect::new(1920, 272, 1280, 760));
        assert!(plan.adjusted);
    }

    #[test]
    fn removed_monitor_falls_back_to_nearest_current_one() {
        let mut state = WindowState::default();
        state.main.monitor = Some(dual()[1].clone());
        state
            .main
            .set_normal_bounds(Rect::new(2200, 150, 1280, 760));
        let current = vec![dual()[0].clone()];
        let plan = state.restore_main(&current, 1.0);

        assert_eq!(plan.monitor.as_ref().unwrap().name, "DISPLAY1");
        assert_eq!(plan.bounds, Rect::new(640, 150, 1280, 760));
        assert!(plan.adjusted);
        // Saved state is not mutated by a restore.
        assert_eq!(state.main.monitor.as_ref().unwrap().name, "DISPLAY2");
    }

    #[test]
    fn dpi_change_rescales_and_clamps_with_integral_pixels() {
        let mut state = WindowState::default();
        state.main.monitor = Some(dual()[0].clone());
        state.main.dpi_scale = 1.0;
        state.main.set_normal_bounds(Rect::new(100, 100, 1280, 760));
        let plan = state.restore_main(&dual(), 1.5);

        assert_eq!(plan.dpi_scale, 1.5);
        assert_eq!(plan.bounds, Rect::new(0, 0, 1920, 1032));
        assert!(plan.adjusted);

        state.main.dpi_scale = 2.0;
        state.main.set_normal_bounds(Rect::new(100, 100, 1280, 760));
        let smaller = state.restore_main(&dual(), 1.0);
        assert_eq!(smaller.bounds, Rect::new(50, 50, 640, 380));
    }

    #[test]
    fn maximized_and_fullscreen_preserve_normal_bounds() {
        let mut state = sample();
        let normal = state.main.normal_bounds;
        for display_state in [DisplayState::Maximized, DisplayState::Fullscreen] {
            state.main.display_state = display_state;
            let plan = state.restore_main(&dual(), 1.5);
            assert_eq!(plan.display_state, display_state);
            assert_ne!(plan.bounds.width, 0);
            assert_eq!(state.main.normal_bounds, normal);
        }
        state.main.display_state = DisplayState::Normal;
        assert_eq!(state.main.normal_bounds, normal);
    }

    #[test]
    fn always_on_top_survives_json_and_restore() {
        let mut state = sample();
        assert!(state.main.always_on_top);
        let back = WindowState::parse(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(back.restore_main(&dual(), 1.5).always_on_top);
        state.main.always_on_top = false;
        assert!(!state.restore_main(&dual(), 1.5).always_on_top);
    }

    #[test]
    fn mini_player_bounds_are_separate_from_main_and_overlay() {
        let mut state = WindowState::default();
        state.main.set_normal_bounds(Rect::new(100, 100, 1280, 760));
        state.mini.set_bounds(Rect::new(2200, 150, 320, 140));
        assert_eq!(
            state.main.normal_bounds,
            Some(Rect::new(100, 100, 1280, 760))
        );

        let mini = state.restore_mini(&dual(), 1.0).unwrap();
        assert_eq!(mini.bounds, Rect::new(2200, 150, 320, 140));
        assert_eq!(mini.monitor.as_ref().unwrap().name, "DISPLAY2");
        assert_eq!(
            state.restore_main(&dual(), 1.0).bounds,
            Rect::new(100, 100, 1280, 760)
        );

        let json = serde_json::to_string(&state).unwrap();
        assert!(!json.contains("overlay"));
        assert!(!json.contains("hud"));
        assert_eq!(
            WindowState::parse(&json).unwrap().mini.bounds,
            state.mini.bounds
        );
    }

    #[test]
    fn corrupt_json_is_rejected() {
        let mut bad = vec![
            "{ this is not json",
            "{}",
            r#"{"schema_version":99,"main":{},"mini":{}}"#,
        ];
        let mut state = sample();
        state.main.set_normal_bounds(Rect::new(0, 0, 0, 760));
        let zero_size = serde_json::to_string(&state).unwrap();
        state.main.normal_bounds = Some(Rect::new(0, 0, 99_999, 760));
        let absurd_size = serde_json::to_string(&state).unwrap();
        state.main.normal_bounds = None;
        state.main.dpi_scale = f32::NAN;
        let bad_scale = serde_json::to_string(&state).unwrap();
        bad.extend([zero_size.as_str(), absurd_size.as_str(), bad_scale.as_str()]);
        for json in bad {
            assert!(WindowState::parse(json).is_err(), "{json}");
        }
    }

    #[test]
    fn corrupt_file_loads_defaults_without_being_destroyed() {
        let dir = temp_dir("corrupt");
        let path = dir.join("window-state.json");
        let bad = r#"{"schema_version":99}"#;
        fs::write(&path, bad).unwrap();
        assert_eq!(WindowState::load_from(&path), WindowState::default());
        assert_eq!(fs::read_to_string(&path).unwrap(), bad);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn no_monitors_still_returns_a_sane_centered_rect() {
        let mut state = sample();
        state
            .main
            .set_normal_bounds(Rect::new(-5_000, -5_000, 0, 0));
        let plan = state.restore_main(&[], 1.0);
        assert_eq!(
            plan.bounds,
            Rect::new(0, 0, DEFAULT_MAIN_SIZE.0, DEFAULT_MAIN_SIZE.1)
        );
        assert!(plan.monitor.is_none());
        assert!(state.restore_mini(&[], 1.0).is_some());
    }

    #[test]
    fn logical_conversion_round_trips_on_fractional_scale() {
        let rect = Rect::new(101, 203, 1280, 760);
        let (x, y, w, h) = rect.to_logical(1.5);
        assert_eq!(Rect::from_logical(x, y, w, h, 1.5), rect);
    }
}
