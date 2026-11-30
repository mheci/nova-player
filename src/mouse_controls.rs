//! UI-free mouse interaction model: regions, gestures, configurable bindings and
//! resolved intents.
//!
//! Nothing here depends on GPUI, Windows or player state. `gpui_app` translates
//! its mouse handlers into the plain [`MouseEvent`] values below (supplying a
//! monotonic `now_ms`), feeds them to [`MouseController::dispatch`], and acts on
//! the returned [`Intent`]s. Binding maps serialize as action-name -> key-string
//! entries so user overrides can live in `Settings` without adding GPUI types.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::keymap::Modifiers;

/// Where a mouse event happened. Regions without a binding produce no intent;
/// [`Region::MenuPanel`] is disabled by default so open menus absorb clicks
/// (click-through) instead of toggling playback behind them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Region {
    Video,
    HudControls,
    SeekBar,
    VolumeBar,
    MenuPanel,
    /// Any area with no mouse behavior (window chrome, empty space, ...).
    Other,
}

impl Region {
    pub const ALL: &'static [Region] = &[
        Self::Video,
        Self::HudControls,
        Self::SeekBar,
        Self::VolumeBar,
        Self::MenuPanel,
        Self::Other,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::HudControls => "hud_controls",
            Self::SeekBar => "seek_bar",
            Self::VolumeBar => "volume_bar",
            Self::MenuPanel => "menu_panel",
            Self::Other => "other",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|r| r.name() == name)
    }
}

impl fmt::Display for Region {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// The disambiguated gesture a region receives. The controller derives
/// `Click`/`DoubleClick`, drag starts/moves/ends and wheel steps from the
/// low-level input an integrator feeds it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Gesture {
    Click,
    DoubleClick,
    MiddleClick,
    Wheel,
    DragStart,
    DragMove,
    DragEnd,
    Hover,
}

impl Gesture {
    pub const ALL: &'static [Gesture] = &[
        Self::Click,
        Self::DoubleClick,
        Self::MiddleClick,
        Self::Wheel,
        Self::DragStart,
        Self::DragMove,
        Self::DragEnd,
        Self::Hover,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Click => "click",
            Self::DoubleClick => "double_click",
            Self::MiddleClick => "middle_click",
            Self::Wheel => "wheel",
            Self::DragStart => "drag_start",
            Self::DragMove => "drag_move",
            Self::DragEnd => "drag_end",
            Self::Hover => "hover",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|g| g.name() == name)
    }
}

impl fmt::Display for Gesture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Configurable action a gesture can be bound to. Intents carry the computed
/// payload (wheel steps, seek/volume fraction); this enum is the stable name
/// used in serialized maps.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    PlayPause,
    Fullscreen,
    Mute,
    /// Wheel volume: signed step count travels in the intent payload.
    VolumeStep,
    /// Drag scrub on the seek bar.
    Seek,
    /// Drag scrub on the volume bar.
    VolumeSet,
    ShowHud,
    HideHud,
    /// Explicitly disable one region/gesture/modifier combination.
    None,
}

impl Action {
    pub const ALL: &'static [Action] = &[
        Self::PlayPause,
        Self::Fullscreen,
        Self::Mute,
        Self::VolumeStep,
        Self::Seek,
        Self::VolumeSet,
        Self::ShowHud,
        Self::HideHud,
        Self::None,
    ];

    pub const fn name(self) -> &'static str {
        match self {
            Self::PlayPause => "play_pause",
            Self::Fullscreen => "fullscreen",
            Self::Mute => "mute",
            Self::VolumeStep => "volume_step",
            Self::Seek => "seek",
            Self::VolumeSet => "volume_set",
            Self::ShowHud => "show_hud",
            Self::HideHud => "hide_hud",
            Self::None => "none",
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

/// A plain (x, y) coordinate in the same space the track geometry uses.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }

    pub fn distance_to(self, other: Self) -> f32 {
        (self.x - other.x).hypot(self.y - other.y)
    }
}

/// Horizontal track geometry supplied by the caller (window-dependent layout
/// lives in `gpui_app`, not here). `fraction` clamps to 0..=1 and tolerates a
/// degenerate or non-finite width.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Track {
    pub left: f32,
    pub width: f32,
}

impl Track {
    pub const fn new(left: f32, width: f32) -> Self {
        Self { left, width }
    }

    pub fn fraction(self, x: f32) -> f32 {
        if !x.is_finite() || self.width <= 0.0 {
            return 0.0;
        }
        ((x - self.left) / self.width).clamp(0.0, 1.0)
    }
}

/// The whole key a binding responds to: region + gesture + exact modifiers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BindingKey {
    pub region: Region,
    pub gesture: Gesture,
    pub modifiers: Modifiers,
}

impl BindingKey {
    pub const fn new(region: Region, gesture: Gesture, modifiers: Modifiers) -> Self {
        Self {
            region,
            gesture,
            modifiers,
        }
    }

    /// Canonical map key: `region:gesture` with an optional `[ctrl+alt+shift]`
    /// suffix, e.g. `video:click` or `video:double_click[shift]`.
    pub fn format(&self) -> String {
        let mut parts = Vec::new();
        if self.modifiers.ctrl {
            parts.push("ctrl");
        }
        if self.modifiers.alt {
            parts.push("alt");
        }
        if self.modifiers.shift {
            parts.push("shift");
        }
        let suffix = if parts.is_empty() {
            String::new()
        } else {
            format!("[{}]", parts.join("+"))
        };
        format!("{}:{}{}", self.region.name(), self.gesture.name(), suffix)
    }

    pub fn parse(text: &str) -> Result<Self, MouseError> {
        let (region, rest) = text
            .split_once(':')
            .ok_or_else(|| MouseError::BadBindingKey(text.to_owned()))?;
        let region = Region::from_name(region.trim())
            .ok_or_else(|| MouseError::UnknownRegion(region.trim().to_owned()))?;
        let (gesture, modifiers) = match rest.find('[') {
            Some(open) => {
                let gesture = &rest[..open];
                let inner = rest[open + 1..]
                    .strip_suffix(']')
                    .ok_or_else(|| MouseError::BadBindingKey(text.to_owned()))?;
                (gesture, parse_modifiers(inner)?)
            }
            None => (rest, Modifiers::NONE),
        };
        let gesture = Gesture::from_name(gesture.trim())
            .ok_or_else(|| MouseError::UnknownGesture(gesture.trim().to_owned()))?;
        Ok(Self::new(region, gesture, modifiers))
    }
}

impl fmt::Display for BindingKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.format())
    }
}

fn parse_modifiers(text: &str) -> Result<Modifiers, MouseError> {
    let (mut ctrl, mut alt, mut shift) = (false, false, false);
    for token in text.split('+').map(str::trim) {
        match token {
            "ctrl" | "control" if !ctrl => ctrl = true,
            "alt" | "option" if !alt => alt = true,
            "shift" if !shift => shift = true,
            "" => return Err(MouseError::BadModifier("empty".into())),
            _ => return Err(MouseError::BadModifier(token.to_owned())),
        }
    }
    Ok(Modifiers::new(ctrl, alt, shift))
}

/// One binding: what a gesture does in a region with exact modifiers.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Binding {
    pub key: BindingKey,
    pub action: Action,
}

impl Binding {
    pub const fn new(
        region: Region,
        gesture: Gesture,
        modifiers: Modifiers,
        action: Action,
    ) -> Self {
        Self {
            key: BindingKey::new(region, gesture, modifiers),
            action,
        }
    }

    pub fn parse(key: &str, action: &str) -> Result<Self, MouseError> {
        let action = Action::from_name(action)
            .ok_or_else(|| MouseError::UnknownAction(action.to_owned()))?;
        Ok(Self {
            key: BindingKey::parse(key)?,
            action,
        })
    }
}

/// Why a mouse config or map was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MouseError {
    UnknownAction(String),
    UnknownRegion(String),
    UnknownGesture(String),
    BadModifier(String),
    BadBindingKey(String),
    DuplicateBinding(String),
    InvalidConfig(String),
    Json(String),
}

impl fmt::Display for MouseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnknownAction(name) => write!(f, "unknown mouse action: {name}"),
            Self::UnknownRegion(name) => write!(f, "unknown mouse region: {name}"),
            Self::UnknownGesture(name) => write!(f, "unknown mouse gesture: {name}"),
            Self::BadModifier(name) => write!(f, "bad mouse modifier: {name}"),
            Self::BadBindingKey(key) => write!(f, "bad mouse binding key: {key}"),
            Self::DuplicateBinding(key) => write!(f, "duplicate mouse binding: {key}"),
            Self::InvalidConfig(reason) => write!(f, "invalid mouse config: {reason}"),
            Self::Json(error) => write!(f, "invalid mouse config JSON: {error}"),
        }
    }
}

impl std::error::Error for MouseError {}

/// Defaults reproducing the HUD/video handlers in `gpui_app`: click to pause,
/// double-click fullscreen, wheel volume, middle-click mute, seek/volume drag
/// scrub, hover to reveal the HUD. Regions not listed consume their own events.
pub fn default_bindings() -> Vec<Binding> {
    use Gesture as G;
    use Region as R;
    let none = Modifiers::NONE;
    vec![
        Binding::new(R::Video, G::Click, none, Action::PlayPause),
        Binding::new(R::Video, G::DoubleClick, none, Action::Fullscreen),
        Binding::new(R::Video, G::MiddleClick, none, Action::Mute),
        Binding::new(R::Video, G::Wheel, none, Action::VolumeStep),
        Binding::new(R::Video, G::Hover, none, Action::ShowHud),
        Binding::new(R::SeekBar, G::DragStart, none, Action::Seek),
        Binding::new(R::SeekBar, G::DragMove, none, Action::Seek),
        Binding::new(R::SeekBar, G::DragEnd, none, Action::Seek),
        Binding::new(R::VolumeBar, G::DragStart, none, Action::VolumeSet),
        Binding::new(R::VolumeBar, G::DragMove, none, Action::VolumeSet),
        Binding::new(R::VolumeBar, G::DragEnd, none, Action::VolumeSet),
    ]
}

/// Timing, thresholds and bindings. Defaults keep single-click resolution short
/// and give drag/scrub a small dead zone.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct MouseConfig {
    pub bindings: Vec<Binding>,
    /// A second click inside this window cancels the pending single click.
    pub double_click_ms: u64,
    /// How long a single click is held before it fires.
    pub click_delay_ms: u64,
    /// Movement (px) before a press counts as a drag scrub.
    pub drag_threshold: f32,
    /// Regions that swallow all mouse events (menus/panels by default).
    pub disabled_regions: BTreeSet<Region>,
}

impl Default for MouseConfig {
    fn default() -> Self {
        Self {
            bindings: default_bindings(),
            double_click_ms: 300,
            click_delay_ms: 320,
            drag_threshold: 6.0,
            disabled_regions: BTreeSet::from([Region::MenuPanel]),
        }
    }
}

impl MouseConfig {
    pub fn validate(&self) -> Result<(), MouseError> {
        let mut seen = BTreeSet::new();
        for binding in &self.bindings {
            if !seen.insert(binding.key.format()) {
                return Err(MouseError::DuplicateBinding(binding.key.format()));
            }
        }
        if self.click_delay_ms < self.double_click_ms {
            return Err(MouseError::InvalidConfig(
                "click_delay_ms must be >= double_click_ms".into(),
            ));
        }
        Ok(())
    }

    /// All bindings as `key-string -> action-name`, suitable for a settings map.
    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.bindings
            .iter()
            .map(|b| (b.key.format(), b.action.name().to_owned()))
            .collect()
    }

    /// Defaults with user overrides layered on top. Each key replaces its
    /// default action; `"none"` disables a key. Other defaults are preserved.
    pub fn from_map(map: &BTreeMap<String, String>) -> Result<Self, MouseError> {
        let mut config = Self::default();
        for (key, action_name) in map {
            let key = BindingKey::parse(key)?;
            let action = Action::from_name(action_name)
                .ok_or_else(|| MouseError::UnknownAction(action_name.clone()))?;
            config.bindings.retain(|b| b.key != key);
            config.bindings.push(Binding { key, action });
        }
        config.validate()?;
        Ok(config)
    }

    pub fn to_json(&self) -> String {
        serde_json::to_string(&self.to_map()).expect("string map is serializable")
    }

    pub fn from_json(text: &str) -> Result<Self, MouseError> {
        let map: BTreeMap<String, String> =
            serde_json::from_str(text).map_err(|e| MouseError::Json(e.to_string()))?;
        Self::from_map(&map)
    }
}

/// A logical mouse event. The caller translates GPUI/driver events into these
/// plain values; no GPUI or Windows types appear here.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MouseEvent {
    Click {
        region: Region,
        modifiers: Modifiers,
    },
    DoubleClick {
        region: Region,
        modifiers: Modifiers,
    },
    MiddleClick {
        region: Region,
        modifiers: Modifiers,
    },
    Wheel {
        region: Region,
        /// Signed notches: positive = up (volume up), negative = down.
        steps: i32,
        modifiers: Modifiers,
    },
    DragStart {
        region: Region,
        at: Point,
        track: Track,
        modifiers: Modifiers,
    },
    DragMove {
        at: Point,
        track: Track,
        modifiers: Modifiers,
    },
    DragEnd {
        at: Point,
        track: Track,
        modifiers: Modifiers,
    },
    Hover {
        region: Region,
        entered: bool,
        modifiers: Modifiers,
    },
}

/// The side-effect an event resolves to. Payloads are computed here so the
/// GPUI caller only applies them.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Intent {
    None,
    PlayPause,
    Fullscreen,
    Mute,
    /// Signed wheel steps.
    VolumeStep(i32),
    /// Seek-bar scrub position, clamped to 0..=1.
    SeekTo(f32),
    /// Volume-bar scrub position, clamped to 0..=1.
    VolumeTo(f32),
    ShowHud,
    HideHud,
}

#[derive(Clone, Copy, Debug)]
struct PendingClick {
    region: Region,
    modifiers: Modifiers,
    at_ms: u64,
}

#[derive(Clone, Copy, Debug)]
struct ActiveDrag {
    region: Region,
    modifiers: Modifiers,
    start: Point,
}

/// Stateful mapper from [`MouseEvent`]s to [`Intent`]s. Call [`Self::dispatch`]
/// with a monotonic clock; call [`Self::tick`] so a held single click can fire.
#[derive(Clone, Debug)]
pub struct MouseController {
    config: MouseConfig,
    by_key: BTreeMap<String, Action>,
    pending_click: Option<PendingClick>,
    active_drag: Option<ActiveDrag>,
}

impl Default for MouseController {
    fn default() -> Self {
        Self::new()
    }
}

impl MouseController {
    pub fn new() -> Self {
        Self::with_config(MouseConfig::default())
    }

    pub fn with_config(config: MouseConfig) -> Self {
        let by_key = config
            .bindings
            .iter()
            .map(|b| (b.key.format(), b.action))
            .collect();
        Self {
            config,
            by_key,
            pending_click: None,
            active_drag: None,
        }
    }

    pub fn config(&self) -> &MouseConfig {
        &self.config
    }

    fn action(&self, region: Region, gesture: Gesture, modifiers: Modifiers) -> Option<Action> {
        if self.config.disabled_regions.contains(&region) {
            return None;
        }
        self.by_key
            .get(&BindingKey::new(region, gesture, modifiers).format())
            .copied()
    }

    fn intent(
        &self,
        region: Region,
        gesture: Gesture,
        modifiers: Modifiers,
        steps: i32,
        fraction: f32,
        entered: bool,
    ) -> Option<Intent> {
        match self.action(region, gesture, modifiers)? {
            Action::PlayPause => Some(Intent::PlayPause),
            Action::Fullscreen => Some(Intent::Fullscreen),
            Action::Mute => Some(Intent::Mute),
            Action::VolumeStep => Some(Intent::VolumeStep(steps)),
            Action::Seek => Some(Intent::SeekTo(fraction)),
            Action::VolumeSet => Some(Intent::VolumeTo(fraction)),
            Action::ShowHud => Some(if entered {
                Intent::ShowHud
            } else {
                Intent::HideHud
            }),
            Action::HideHud => Some(Intent::HideHud),
            Action::None => None,
        }
    }

    fn single_click(&self, region: Region, modifiers: Modifiers) -> Option<Intent> {
        self.intent(region, Gesture::Click, modifiers, 0, 0.0, true)
    }

    /// Resolve an event. Returns zero or more intents (usually one; a stale
    /// pending click may be flushed alongside a new one).
    pub fn dispatch(&mut self, event: MouseEvent, now_ms: u64) -> Vec<Intent> {
        match event {
            MouseEvent::Click { region, modifiers } => {
                if self
                    .action(region, Gesture::DoubleClick, modifiers)
                    .is_none()
                {
                    // No double-click to disambiguate against: fire immediately.
                    return self.single_click(region, modifiers).into_iter().collect();
                }
                if let Some(pending) = self.pending_click.take() {
                    let is_double = pending.region == region
                        && pending.modifiers == modifiers
                        && now_ms.saturating_sub(pending.at_ms) <= self.config.double_click_ms;
                    if is_double {
                        return self
                            .intent(region, Gesture::DoubleClick, modifiers, 0, 0.0, true)
                            .into_iter()
                            .collect();
                    }
                    self.pending_click = Some(PendingClick {
                        region,
                        modifiers,
                        at_ms: now_ms,
                    });
                    return self
                        .single_click(pending.region, pending.modifiers)
                        .into_iter()
                        .collect();
                }
                self.pending_click = Some(PendingClick {
                    region,
                    modifiers,
                    at_ms: now_ms,
                });
                Vec::new()
            }
            MouseEvent::DoubleClick { region, modifiers } => {
                // A native double-click cancels any held single click.
                self.pending_click = None;
                self.intent(region, Gesture::DoubleClick, modifiers, 0, 0.0, true)
                    .into_iter()
                    .collect()
            }
            MouseEvent::MiddleClick { region, modifiers } => self
                .intent(region, Gesture::MiddleClick, modifiers, 0, 0.0, true)
                .into_iter()
                .collect(),
            MouseEvent::Wheel {
                region,
                steps,
                modifiers,
            } => {
                if steps == 0 {
                    return Vec::new();
                }
                self.intent(region, Gesture::Wheel, modifiers, steps, 0.0, true)
                    .into_iter()
                    .collect()
            }
            MouseEvent::DragStart {
                region,
                at,
                track,
                modifiers,
            } => {
                self.active_drag = Some(ActiveDrag {
                    region,
                    modifiers,
                    start: at,
                });
                self.intent(
                    region,
                    Gesture::DragStart,
                    modifiers,
                    0,
                    track.fraction(at.x),
                    true,
                )
                .into_iter()
                .collect()
            }
            MouseEvent::DragMove {
                at,
                track,
                modifiers: _,
            } => {
                let Some(drag) = self.active_drag else {
                    return Vec::new();
                };
                if drag.start.distance_to(at) < self.config.drag_threshold {
                    return Vec::new();
                }
                self.intent(
                    drag.region,
                    Gesture::DragMove,
                    drag.modifiers,
                    0,
                    track.fraction(at.x),
                    true,
                )
                .into_iter()
                .collect()
            }
            MouseEvent::DragEnd {
                at,
                track,
                modifiers: _,
            } => {
                let Some(drag) = self.active_drag.take() else {
                    return Vec::new();
                };
                self.intent(
                    drag.region,
                    Gesture::DragEnd,
                    drag.modifiers,
                    0,
                    track.fraction(at.x),
                    true,
                )
                .into_iter()
                .collect()
            }
            MouseEvent::Hover {
                region,
                entered,
                modifiers,
            } => self
                .intent(region, Gesture::Hover, modifiers, 0, 0.0, entered)
                .into_iter()
                .collect(),
        }
    }

    /// Fire a held single click once its delay has elapsed. Call this from the
    /// app's UI timer loop (or on each input frame) with the same clock used
    /// for [`Self::dispatch`].
    pub fn tick(&mut self, now_ms: u64) -> Vec<Intent> {
        let Some(pending) = self.pending_click else {
            return Vec::new();
        };
        if now_ms.saturating_sub(pending.at_ms) < self.config.click_delay_ms {
            return Vec::new();
        }
        self.pending_click = None;
        self.single_click(pending.region, pending.modifiers)
            .into_iter()
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: Modifiers = Modifiers::NONE;

    fn drag(region: Region, x: f32) -> MouseEvent {
        MouseEvent::DragStart {
            region,
            at: Point::new(x, 0.0),
            track: Track::new(0.0, 100.0),
            modifiers: NONE,
        }
    }

    fn move_to(x: f32) -> MouseEvent {
        MouseEvent::DragMove {
            at: Point::new(x, 0.0),
            track: Track::new(0.0, 100.0),
            modifiers: NONE,
        }
    }

    fn end(x: f32) -> MouseEvent {
        MouseEvent::DragEnd {
            at: Point::new(x, 0.0),
            track: Track::new(0.0, 100.0),
            modifiers: NONE,
        }
    }

    #[test]
    fn single_click_is_delayed_and_fired_by_tick() {
        let mut c = MouseController::new();
        let click = MouseEvent::Click {
            region: Region::Video,
            modifiers: NONE,
        };
        assert_eq!(c.dispatch(click, 1_000), vec![]);
        assert_eq!(c.tick(1_100), vec![]); // before click_delay_ms
        assert_eq!(c.tick(1_320), vec![Intent::PlayPause]);
        assert_eq!(c.tick(2_000), vec![]); // fires only once
    }

    #[test]
    fn double_click_suppresses_the_pending_single_click() {
        let mut c = MouseController::new();
        let click = MouseEvent::Click {
            region: Region::Video,
            modifiers: NONE,
        };
        assert_eq!(c.dispatch(click, 1_000), vec![]);
        assert_eq!(c.dispatch(click, 1_200), vec![Intent::Fullscreen]);
        assert_eq!(c.tick(2_000), vec![]);
    }

    #[test]
    fn double_click_after_the_window_fires_single_then_new_pending() {
        let mut c = MouseController::new();
        let click = MouseEvent::Click {
            region: Region::Video,
            modifiers: NONE,
        };
        assert_eq!(c.dispatch(click, 1_000), vec![]);
        // Second click arrives after the 300 ms double window: the first click
        // is flushed and the second becomes a new pending click.
        assert_eq!(c.dispatch(click, 1_400), vec![Intent::PlayPause]);
        assert_eq!(c.tick(1_800), vec![Intent::PlayPause]);
    }

    #[test]
    fn native_double_click_cancels_pending_click() {
        let mut c = MouseController::new();
        let click = MouseEvent::Click {
            region: Region::Video,
            modifiers: NONE,
        };
        assert_eq!(c.dispatch(click, 10), vec![]);
        assert_eq!(
            c.dispatch(
                MouseEvent::DoubleClick {
                    region: Region::Video,
                    modifiers: NONE,
                },
                20
            ),
            vec![Intent::Fullscreen]
        );
        assert_eq!(c.tick(1_000), vec![]);
    }

    #[test]
    fn wheel_direction_and_steps_are_preserved() {
        let mut c = MouseController::new();
        for (steps, expected) in [(3, 3), (-2, -2), (10, 10)] {
            assert_eq!(
                c.dispatch(
                    MouseEvent::Wheel {
                        region: Region::Video,
                        steps,
                        modifiers: NONE,
                    },
                    0
                ),
                vec![Intent::VolumeStep(expected)]
            );
        }
        assert_eq!(
            c.dispatch(
                MouseEvent::Wheel {
                    region: Region::Video,
                    steps: 0,
                    modifiers: NONE,
                },
                0
            ),
            vec![]
        );
    }

    #[test]
    fn drag_scrubs_with_bounds_and_threshold() {
        let mut c = MouseController::new();
        assert_eq!(
            c.dispatch(drag(Region::SeekBar, 25.0), 0),
            vec![Intent::SeekTo(0.25)]
        );
        // Below the drag threshold: no move intent.
        assert_eq!(c.dispatch(move_to(27.0), 0), vec![]);
        // Past the threshold, and clamped at both bounds.
        assert_eq!(c.dispatch(move_to(75.0), 0), vec![Intent::SeekTo(0.75)]);
        assert_eq!(c.dispatch(move_to(-500.0), 0), vec![Intent::SeekTo(0.0)]);
        assert_eq!(c.dispatch(move_to(900.0), 0), vec![Intent::SeekTo(1.0)]);
        assert_eq!(c.dispatch(end(50.0), 0), vec![Intent::SeekTo(0.5)]);
        assert_eq!(c.dispatch(move_to(60.0), 0), vec![]); // no active drag
    }

    #[test]
    fn volume_bar_drag_maps_to_volume_to() {
        let mut c = MouseController::new();
        assert_eq!(
            c.dispatch(
                MouseEvent::DragStart {
                    region: Region::VolumeBar,
                    at: Point::new(80.0, 0.0),
                    track: Track::new(0.0, 100.0),
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::VolumeTo(0.8)]
        );
    }

    #[test]
    fn degenerate_and_non_finite_tracks_do_not_produce_nan() {
        let track = Track::new(10.0, 0.0);
        assert_eq!(track.fraction(50.0), 0.0);
        assert_eq!(Track::new(0.0, 100.0).fraction(f32::NAN), 0.0);
    }

    #[test]
    fn region_gating_blocks_unbound_and_disabled_regions() {
        let mut c = MouseController::new();
        let hud_click = MouseEvent::Click {
            region: Region::HudControls,
            modifiers: NONE,
        };
        assert_eq!(c.dispatch(hud_click, 0), vec![]);
        assert_eq!(c.tick(1_000), vec![]);
        assert_eq!(c.dispatch(drag(Region::MenuPanel, 50.0), 0), vec![]);
        assert_eq!(
            c.dispatch(
                MouseEvent::Wheel {
                    region: Region::Other,
                    steps: 1,
                    modifiers: NONE,
                },
                0
            ),
            vec![]
        );
    }

    #[test]
    fn explicitly_disabling_a_region_swallows_its_events() {
        let mut config = MouseConfig::default();
        config.disabled_regions.insert(Region::Video);
        let mut c = MouseController::with_config(config);
        assert_eq!(
            c.dispatch(
                MouseEvent::MiddleClick {
                    region: Region::Video,
                    modifiers: NONE,
                },
                0
            ),
            vec![]
        );
        assert_eq!(
            c.dispatch(
                MouseEvent::Wheel {
                    region: Region::Video,
                    steps: 1,
                    modifiers: NONE,
                },
                0
            ),
            vec![]
        );
    }

    #[test]
    fn modifiers_must_match_exactly() {
        let mut c = MouseController::new();
        let click = MouseEvent::Click {
            region: Region::Video,
            modifiers: Modifiers::ctrl(),
        };
        assert_eq!(c.dispatch(click, 0), vec![]);
        assert_eq!(c.tick(1_000), vec![]);
        assert_eq!(
            c.dispatch(
                MouseEvent::Wheel {
                    region: Region::Video,
                    steps: 1,
                    modifiers: Modifiers::shift(),
                },
                0
            ),
            vec![]
        );
        assert_eq!(
            c.dispatch(
                MouseEvent::Wheel {
                    region: Region::Video,
                    steps: 1,
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::VolumeStep(1)]
        );
    }

    #[test]
    fn middle_click_and_hover_defaults() {
        let mut c = MouseController::new();
        assert_eq!(
            c.dispatch(
                MouseEvent::MiddleClick {
                    region: Region::Video,
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::Mute]
        );
        assert_eq!(
            c.dispatch(
                MouseEvent::Hover {
                    region: Region::Video,
                    entered: true,
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::ShowHud]
        );
        assert_eq!(
            c.dispatch(
                MouseEvent::Hover {
                    region: Region::Video,
                    entered: false,
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::HideHud]
        );
    }

    #[test]
    fn config_overrides_replace_defaults_and_can_disable_keys() {
        let mut map = BTreeMap::new();
        map.insert("video:click".to_owned(), "fullscreen".to_owned());
        map.insert("video:double_click".to_owned(), "play_pause".to_owned());
        map.insert("video:wheel".to_owned(), "none".to_owned());
        let config = MouseConfig::from_map(&map).unwrap();
        let mut c = MouseController::with_config(config);

        let click = MouseEvent::Click {
            region: Region::Video,
            modifiers: NONE,
        };
        assert_eq!(c.dispatch(click, 0), vec![]);
        assert_eq!(c.tick(1_000), vec![Intent::Fullscreen]);
        assert_eq!(
            c.dispatch(
                MouseEvent::DoubleClick {
                    region: Region::Video,
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::PlayPause]
        );
        assert_eq!(
            c.dispatch(
                MouseEvent::Wheel {
                    region: Region::Video,
                    steps: 2,
                    modifiers: NONE,
                },
                0
            ),
            vec![]
        );
        // Untouched defaults remain.
        assert_eq!(
            c.dispatch(
                MouseEvent::MiddleClick {
                    region: Region::Video,
                    modifiers: NONE,
                },
                0
            ),
            vec![Intent::Mute]
        );
    }

    #[test]
    fn map_and_json_round_trip_with_defaults_fallback() {
        let mut map = BTreeMap::new();
        map.insert("video:click[shift]".to_owned(), "fullscreen".to_owned());
        let config = MouseConfig::from_map(&map).unwrap();
        assert_eq!(
            config.to_map().get("video:click[shift]").unwrap(),
            "fullscreen"
        );
        // The unmodified default click binding is still present.
        assert_eq!(config.to_map().get("video:click").unwrap(), "play_pause");
        let restored = MouseConfig::from_json(&config.to_json()).unwrap();
        assert_eq!(restored.to_map(), config.to_map());
        let legacy = MouseConfig::from_json(r#"{"video:click":"mute"}"#).unwrap();
        assert_eq!(legacy.to_map().get("video:click").unwrap(), "mute");
        assert_eq!(legacy.to_map().get("video:wheel").unwrap(), "volume_step");
    }

    #[test]
    fn malformed_maps_and_configs_are_rejected() {
        let mut map = BTreeMap::new();
        map.insert("not_a_region:click".to_owned(), "mute".to_owned());
        assert_eq!(
            MouseConfig::from_map(&map),
            Err(MouseError::UnknownRegion("not_a_region".into()))
        );
        let mut map = BTreeMap::new();
        map.insert("video:click".to_owned(), "not_an_action".to_owned());
        assert_eq!(
            MouseConfig::from_map(&map),
            Err(MouseError::UnknownAction("not_an_action".into()))
        );
        let mut map = BTreeMap::new();
        map.insert("video:click[ctrl+ctrl]".to_owned(), "mute".to_owned());
        assert!(matches!(
            MouseConfig::from_map(&map),
            Err(MouseError::BadModifier(_))
        ));
        assert!(matches!(
            MouseConfig::from_json("{bad json"),
            Err(MouseError::Json(_))
        ));
        let config = MouseConfig {
            click_delay_ms: 10, // shorter than double_click_ms
            ..Default::default()
        };
        assert!(matches!(
            config.validate(),
            Err(MouseError::InvalidConfig(_))
        ));
    }

    #[test]
    fn binding_key_format_round_trips() {
        for (text, region, gesture, mods) in [
            ("video:click", Region::Video, Gesture::Click, NONE),
            (
                "seek_bar:drag_move[ctrl+shift]",
                Region::SeekBar,
                Gesture::DragMove,
                Modifiers::new(true, false, true),
            ),
            (
                "volume_bar:wheel[alt]",
                Region::VolumeBar,
                Gesture::Wheel,
                Modifiers::new(false, true, false),
            ),
        ] {
            let key = BindingKey::parse(text).unwrap();
            assert_eq!(key.region, region);
            assert_eq!(key.gesture, gesture);
            assert_eq!(key.modifiers, mods);
            assert_eq!(key.format(), text);
        }
    }

    #[test]
    fn action_and_region_names_are_unique_and_match_serde() {
        for action in Action::ALL {
            assert_eq!(Action::from_name(action.name()), Some(*action));
            let json = serde_json::to_string(action).unwrap();
            assert_eq!(json, format!("\"{}\"", action.name()));
        }
        for region in Region::ALL {
            assert_eq!(Region::from_name(region.name()), Some(*region));
        }
        for gesture in Gesture::ALL {
            assert_eq!(Gesture::from_name(gesture.name()), Some(*gesture));
        }
    }
}
