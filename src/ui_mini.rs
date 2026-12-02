//! Host-driven GPUI mini-player window.
//!
//! Presentation only: the host owns playback and geometry. It feeds a
//! [`TransportState`], a live position/duration, an optional artwork hint and an
//! optional video view; this module renders a compact dark window and queues
//! [`MiniEvent`] intents for the host to apply. Nothing here touches the
//! engine, the filesystem, settings or any window handle.
//!
//! Host hooks (all on [`MiniView`]):
//!   - `set_transport` / `set_position` / `set_artwork_hint` / `set_always_on_top`
//!     feed authoritative state; `set_video_view` supplies the video element
//!     (or `None` for the blank frame).
//!   - `events` drains intents; `handle_key` forwards the host window's keys.
//!   - On `MiniEvent::DragWindow` the host may call `window.start_window_move()`
//!     (Wayland/X11). The title row also declares a `WindowControlArea::Drag`
//!     hitbox, which is how Windows gets a native window move.

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, AnyView, App, ClickEvent, Context, FocusHandle, Focusable,
    KeyDownEvent, Keystroke, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, Render,
    Window, WindowControlArea,
};

use crate::mini_player::{metadata_label, TransportState};
use crate::player::format_time;

const SURFACE: u32 = 0x151518;
const PANEL: u32 = 0x1a1a20;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const TRACK: u32 = 0x31313a;
const FONT: &str = "Segoe UI";
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_PLAY: &str = "\u{e768}";
const ICON_PAUSE: &str = "\u{e769}";
const ICON_PREV: &str = "\u{e892}";
const ICON_NEXT: &str = "\u{e893}";
const ICON_VOLUME: &str = "\u{e767}";
const ICON_MUTE: &str = "\u{e74f}";
const ICON_EXPAND: &str = "\u{e740}";
const ICON_HIDE: &str = "\u{e76c}";
const ICON_CLOSE: &str = "\u{e711}";

/// Fixed compact window geometry, in logical points.
pub const MINI_WIDTH: f32 = 320.0;
pub const MINI_HEIGHT: f32 = 230.0;
const PAD: f32 = 10.0;
const GAP: f32 = 4.0;
const BTN: f32 = 28.0;
const PLAY_BTN: f32 = 32.0;
const SMALL_BTN: f32 = 24.0;
const VOLUME_W: f32 = 56.0;
const SPACER_W: f32 = 28.0;
const VIDEO_H: f32 = 112.0;

/// Seek bar bounds inside the window, shared by layout and pointer math.
pub const SEEK_BAR_LEFT: f32 = PAD;
pub const SEEK_BAR_WIDTH: f32 = MINI_WIDTH - 2.0 * PAD;
/// Volume bar bounds, derived from the fixed control row.
pub const VOLUME_BAR_LEFT: f32 =
    PAD + BTN + GAP + PLAY_BTN + GAP + BTN + GAP + SPACER_W + GAP + SMALL_BTN + GAP;
pub const VOLUME_BAR_WIDTH: f32 = VOLUME_W;

/// Grapheme cap for the title and artwork hint: a mini window has no room for
/// a full metadata string.
pub const MINI_LABEL_MAX: usize = 24;
pub const SEEK_STEP_SECS: f64 = 5.0;
pub const VOLUME_STEP: f64 = 0.05;

/// Intents requested by the mini window. Fractions are always `0.0..=1.0`;
/// `Seek` carries a duration fraction, `Volume` an absolute level. The host
/// applies each one — this module never mutates playback.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MiniEvent {
    PlayPause,
    Next,
    Prev,
    Seek(f64),
    Volume(f64),
    Mute,
    Expand,
    Hide,
    Close,
    DragWindow,
}

/// Finite values only: NaN/infinity would poison fractions and layouts.
fn finite_or_zero(value: f64) -> f64 {
    if value.is_finite() {
        value
    } else {
        0.0
    }
}

/// Position -> progress, with a missing or invalid duration shown as empty.
pub fn progress_of(position_secs: f64, duration_secs: f64) -> f64 {
    let duration_secs = finite_or_zero(duration_secs);
    if duration_secs <= 0.0 {
        return 0.0;
    }
    (finite_or_zero(position_secs) / duration_secs).clamp(0.0, 1.0)
}

/// Fraction -> seconds for the host's seek call.
pub fn seek_seconds(fraction: f64, duration_secs: f64) -> f64 {
    fraction.clamp(0.0, 1.0) * finite_or_zero(duration_secs).max(0.0)
}

/// Window-local pointer x -> bar fraction.
pub fn fraction_at(x: f32, left: f32, width: f32) -> f64 {
    if width <= 0.0 {
        return 0.0;
    }
    ((x - left) / width).clamp(0.0, 1.0) as f64
}

/// UI-free mini state: host-fed snapshot plus the outgoing event queue.
#[derive(Debug, Clone, PartialEq)]
pub struct MiniState {
    transport: TransportState,
    artwork_hint: Option<String>,
    always_on_top: bool,
    seek_preview: Option<f64>,
    last_volume: Option<f64>,
    events: Vec<MiniEvent>,
}

impl Default for MiniState {
    fn default() -> Self {
        Self::new()
    }
}

impl MiniState {
    pub fn new() -> Self {
        Self {
            transport: TransportState::default(),
            artwork_hint: None,
            always_on_top: false,
            seek_preview: None,
            last_volume: None,
            events: Vec::new(),
        }
    }

    // ---- host feeds ----------------------------------------------------------

    /// Replace the authoritative snapshot. Playback values are sanitized here
    /// so a bad host value can never produce a NaN bar width.
    pub fn set_transport(&mut self, transport: TransportState) {
        self.transport = transport;
        self.transport.position_secs = finite_or_zero(self.transport.position_secs);
        self.transport.duration_secs = finite_or_zero(self.transport.duration_secs);
        self.transport.volume = self.transport.volume.clamp(0.0, 1.0);
        self.last_volume = None;
    }

    /// Feed a live clock without replacing metadata, volume or play state.
    pub fn set_position(&mut self, position_secs: f64, duration_secs: f64) {
        self.transport.position_secs = finite_or_zero(position_secs);
        self.transport.duration_secs = finite_or_zero(duration_secs);
    }

    /// Plain-text fallback shown in the video frame when the host supplies no
    /// video view. Control characters are dropped and length is bounded.
    pub fn set_artwork_hint(&mut self, hint: Option<&str>) {
        self.artwork_hint = hint
            .map(|text| metadata_label(text, MINI_LABEL_MAX))
            .filter(|text| !text.is_empty());
    }

    pub fn set_always_on_top(&mut self, value: bool) {
        self.always_on_top = value;
    }

    // ---- read side -----------------------------------------------------------

    pub fn transport(&self) -> &TransportState {
        &self.transport
    }

    pub fn artwork_label(&self) -> Option<&str> {
        self.artwork_hint.as_deref()
    }

    pub fn always_on_top(&self) -> bool {
        self.always_on_top
    }

    pub fn title_label(&self) -> String {
        metadata_label(&self.transport.title, MINI_LABEL_MAX)
    }

    /// Time display follows a seek preview while the bar is being dragged.
    pub fn time_label(&self) -> String {
        let position = self
            .seek_preview
            .map(|fraction| seek_seconds(fraction, self.transport.duration_secs))
            .unwrap_or(self.transport.position_secs);
        format!(
            "{} / {}",
            format_time(position),
            format_time(self.transport.duration_secs)
        )
    }

    pub fn position_fraction(&self) -> f64 {
        progress_of(self.transport.position_secs, self.transport.duration_secs)
    }

    /// Progress actually drawn: the drag preview wins over the fed position.
    pub fn progress_fraction(&self) -> f64 {
        self.seek_preview
            .map(|fraction| fraction.clamp(0.0, 1.0))
            .unwrap_or_else(|| self.position_fraction())
    }

    pub fn volume_fraction(&self) -> f64 {
        self.transport.volume as f64
    }

    /// Drain queued intents in emission order.
    pub fn events(&mut self) -> Vec<MiniEvent> {
        std::mem::take(&mut self.events)
    }

    // ---- input ---------------------------------------------------------------

    pub fn activate(&mut self, event: MiniEvent) {
        self.events.push(event);
    }

    pub fn request_drag(&mut self) {
        self.activate(MiniEvent::DragWindow);
    }

    pub fn begin_seek(&mut self, x: f32) {
        if self.transport.duration_secs > 0.0 {
            self.seek_preview = Some(fraction_at(x, SEEK_BAR_LEFT, SEEK_BAR_WIDTH));
        }
    }

    pub fn move_seek(&mut self, x: f32) {
        if self.seek_preview.is_some() {
            self.seek_preview = Some(fraction_at(x, SEEK_BAR_LEFT, SEEK_BAR_WIDTH));
        }
    }

    pub fn end_seek(&mut self) {
        if let Some(fraction) = self.seek_preview.take() {
            self.activate(MiniEvent::Seek(fraction));
        }
    }

    /// Absolute level from a volume-bar pointer x; repeated values are ignored
    /// so a drag does not flood the host.
    pub fn volume_at(&mut self, x: f32) {
        let fraction = fraction_at(x, VOLUME_BAR_LEFT, VOLUME_BAR_WIDTH);
        if self.last_volume == Some(fraction) {
            return;
        }
        self.last_volume = Some(fraction);
        self.activate(MiniEvent::Volume(fraction));
    }

    /// Space/arrows/escape/m plus f (expand) and q (close). Returns true when
    /// an intent was queued; the host window decides which keys to forward.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let step = if keystroke.modifiers.shift {
            1.0
        } else {
            SEEK_STEP_SECS
        };
        match keystroke.key.as_str() {
            "space" | "p" => self.activate(MiniEvent::PlayPause),
            "left" => {
                let Some(fraction) = self.seek_step(-step) else {
                    return false;
                };
                self.activate(MiniEvent::Seek(fraction));
            }
            "right" => {
                let Some(fraction) = self.seek_step(step) else {
                    return false;
                };
                self.activate(MiniEvent::Seek(fraction));
            }
            "up" => {
                let volume = (self.volume_fraction() + VOLUME_STEP).clamp(0.0, 1.0);
                self.activate(MiniEvent::Volume(volume));
            }
            "down" => {
                let volume = (self.volume_fraction() - VOLUME_STEP).clamp(0.0, 1.0);
                self.activate(MiniEvent::Volume(volume));
            }
            "m" => self.activate(MiniEvent::Mute),
            "escape" | "esc" => self.activate(MiniEvent::Hide),
            "f" | "enter" | "return" => self.activate(MiniEvent::Expand),
            "q" => self.activate(MiniEvent::Close),
            _ => return false,
        }
        true
    }

    fn seek_step(&self, delta_secs: f64) -> Option<f64> {
        if self.transport.duration_secs <= 0.0 {
            return None;
        }
        Some((self.progress_fraction() + delta_secs / self.transport.duration_secs).clamp(0.0, 1.0))
    }
}

/// GPUI shell around [`MiniState`]. The host creates one view, feeds state,
/// drains events and renders it in the mini window.
pub struct MiniView {
    state: MiniState,
    focus: FocusHandle,
    video: Option<AnyView>,
}

impl Focusable for MiniView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MiniView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: MiniState::new(),
            focus: cx.focus_handle(),
            video: None,
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &MiniState {
        &self.state
    }

    pub fn set_transport(&mut self, transport: TransportState, cx: &mut Context<Self>) {
        self.state.set_transport(transport);
        cx.notify();
    }

    pub fn set_position(&mut self, position_secs: f64, duration_secs: f64, cx: &mut Context<Self>) {
        self.state.set_position(position_secs, duration_secs);
        cx.notify();
    }

    pub fn set_artwork_hint(&mut self, hint: Option<&str>, cx: &mut Context<Self>) {
        self.state.set_artwork_hint(hint);
        cx.notify();
    }

    pub fn set_always_on_top(&mut self, value: bool, cx: &mut Context<Self>) {
        self.state.set_always_on_top(value);
        cx.notify();
    }

    /// Host-supplied video view. `None` renders the blank artwork frame.
    pub fn set_video_view(&mut self, video: Option<AnyView>, cx: &mut Context<Self>) {
        self.video = video;
        cx.notify();
    }

    pub fn events(&mut self) -> Vec<MiniEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }

    fn seek_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.state.begin_seek(event.position.x.into());
        cx.notify();
    }

    fn seek_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.state.move_seek(event.position.x.into());
        cx.notify();
    }

    fn seek_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.state.end_seek();
        cx.notify();
    }

    fn volume_down(&mut self, event: &MouseDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.state.volume_at(event.position.x.into());
        cx.notify();
    }

    fn volume_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        self.state.volume_at(event.position.x.into());
        cx.notify();
    }
}

fn control(
    id: &'static str,
    icon: &'static str,
    size: f32,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .size(px(size))
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .font_family(ICON_FONT)
        .text_size(px(13.0))
        .text_color(rgb(0xd2d2d9))
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x26262e)).text_color(rgb(0xffffff)))
        .child(icon)
        .on_click(on_click)
}

impl Render for MiniView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let title = self.state.title_label();
        let time = self.state.time_label();
        let progress = self.state.progress_fraction().clamp(0.0, 1.0) as f32;
        let volume = self.state.volume_fraction().clamp(0.0, 1.0) as f32;
        let playing = self.state.transport().playing;
        let muted = self.state.transport().muted;
        let on_top = self.state.always_on_top();
        let artwork = self.state.artwork_label().unwrap_or("No video").to_owned();

        let video = div()
            .w_full()
            .h(px(VIDEO_H))
            .rounded_md()
            .overflow_hidden()
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_center();
        let video = match self.video.clone() {
            Some(view) => video.child(view),
            None => video.child(
                div()
                    .px(px(8.0))
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .truncate()
                    .child(artwork),
            ),
        };

        div()
            .id("mini-player")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .w(px(MINI_WIDTH))
            .h(px(MINI_HEIGHT))
            .p(px(PAD))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(video)
            .child(
                div()
                    .h(px(16.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .window_control_area(WindowControlArea::Drag)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.state.request_drag();
                            cx.notify();
                        }),
                    )
                    .child(div().flex_1().text_size(px(11.5)).truncate().child(title))
                    .child(
                        div()
                            .text_size(px(9.0))
                            .text_color(if on_top { rgb(ACCENT) } else { rgb(MUTED) })
                            .child(if on_top { "On top" } else { "" }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .id("mini-seek")
                            .w_full()
                            .h(px(12.0))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::seek_down))
                            .on_mouse_move(cx.listener(Self::seek_move))
                            .on_mouse_up(MouseButton::Left, cx.listener(Self::seek_up))
                            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::seek_up))
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .h(px(4.0))
                                    .rounded_full()
                                    .bg(rgb(TRACK))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(0.0))
                                            .top(px(0.0))
                                            .h(px(4.0))
                                            .w(relative(progress))
                                            .rounded_full()
                                            .bg(rgb(ACCENT)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .text_center()
                            .text_size(px(10.0))
                            .text_color(rgb(MUTED))
                            .child(time),
                    ),
            )
            .child(
                div()
                    .h(px(PLAY_BTN))
                    .flex()
                    .items_center()
                    .gap(px(GAP))
                    .child(control(
                        "mini-prev",
                        ICON_PREV,
                        BTN,
                        cx.listener(|this, _, _, cx| {
                            this.state.activate(MiniEvent::Prev);
                            cx.notify();
                        }),
                    ))
                    .child(
                        div()
                            .id("mini-play")
                            .size(px(PLAY_BTN))
                            .rounded_full()
                            .bg(rgb(0xececf0))
                            .text_color(rgb(0x111114))
                            .flex()
                            .items_center()
                            .justify_center()
                            .font_family(ICON_FONT)
                            .text_size(px(14.0))
                            .cursor_pointer()
                            .child(if playing { ICON_PAUSE } else { ICON_PLAY })
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.activate(MiniEvent::PlayPause);
                                cx.notify();
                            })),
                    )
                    .child(control(
                        "mini-next",
                        ICON_NEXT,
                        BTN,
                        cx.listener(|this, _, _, cx| {
                            this.state.activate(MiniEvent::Next);
                            cx.notify();
                        }),
                    ))
                    .child(div().w(px(SPACER_W)))
                    .child(control(
                        "mini-mute",
                        if muted { ICON_MUTE } else { ICON_VOLUME },
                        SMALL_BTN,
                        cx.listener(|this, _, _, cx| {
                            this.state.activate(MiniEvent::Mute);
                            cx.notify();
                        }),
                    ))
                    .child(
                        div()
                            .id("mini-volume")
                            .w(px(VOLUME_W))
                            .h(px(SMALL_BTN))
                            .flex()
                            .items_center()
                            .cursor_pointer()
                            .on_mouse_down(MouseButton::Left, cx.listener(Self::volume_down))
                            .on_mouse_move(cx.listener(Self::volume_move))
                            .child(
                                div()
                                    .relative()
                                    .w_full()
                                    .h(px(4.0))
                                    .rounded_full()
                                    .bg(rgb(TRACK))
                                    .child(
                                        div()
                                            .absolute()
                                            .left(px(0.0))
                                            .top(px(0.0))
                                            .h(px(4.0))
                                            .w(relative(volume))
                                            .rounded_full()
                                            .bg(if muted { rgb(0x6a6a74) } else { rgb(0xd6d6dc) }),
                                    ),
                            ),
                    )
                    .child(control(
                        "mini-expand",
                        ICON_EXPAND,
                        SMALL_BTN,
                        cx.listener(|this, _, _, cx| {
                            this.state.activate(MiniEvent::Expand);
                            cx.notify();
                        }),
                    ))
                    .child(control(
                        "mini-hide",
                        ICON_HIDE,
                        SMALL_BTN,
                        cx.listener(|this, _, _, cx| {
                            this.state.activate(MiniEvent::Hide);
                            cx.notify();
                        }),
                    ))
                    .child(control(
                        "mini-close",
                        ICON_CLOSE,
                        SMALL_BTN,
                        cx.listener(|this, _, _, cx| {
                            this.state.activate(MiniEvent::Close);
                            cx.notify();
                        }),
                    )),
            )
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn playing() -> MiniState {
        let mut state = MiniState::new();
        state.set_transport(TransportState {
            title: "Track".to_owned(),
            position_secs: 30.0,
            duration_secs: 120.0,
            playing: false,
            volume: 0.5,
            muted: false,
            current_track: Some(PathBuf::from("Track.mp3")),
        });
        state
    }

    #[test]
    fn controls_and_drag_queue_events_in_order_then_drain() {
        let mut state = playing();
        state.activate(MiniEvent::PlayPause);
        state.activate(MiniEvent::Prev);
        state.activate(MiniEvent::Next);
        state.activate(MiniEvent::Mute);
        state.activate(MiniEvent::Expand);
        state.activate(MiniEvent::Hide);
        state.activate(MiniEvent::Close);
        state.request_drag();
        state.volume_at(VOLUME_BAR_LEFT + VOLUME_BAR_WIDTH / 2.0);
        state.begin_seek(SEEK_BAR_LEFT + SEEK_BAR_WIDTH / 2.0);
        state.end_seek();

        assert_eq!(
            state.events(),
            vec![
                MiniEvent::PlayPause,
                MiniEvent::Prev,
                MiniEvent::Next,
                MiniEvent::Mute,
                MiniEvent::Expand,
                MiniEvent::Hide,
                MiniEvent::Close,
                MiniEvent::DragWindow,
                MiniEvent::Volume(0.5),
                MiniEvent::Seek(0.5),
            ]
        );
        assert!(state.events().is_empty());
    }

    #[test]
    fn title_and_artwork_labels_are_clean_and_bounded() {
        let mut state = playing();
        state.set_transport(TransportState {
            title: "  A\n\tB\u{200b}C  ".to_owned(),
            ..state.transport().clone()
        });
        assert_eq!(state.title_label(), "A B C");

        state.set_transport(TransportState {
            title: "x".repeat(MINI_LABEL_MAX * 2),
            ..state.transport().clone()
        });
        assert_eq!(
            state.title_label(),
            format!("{}…", "x".repeat(MINI_LABEL_MAX))
        );

        state.set_transport(TransportState {
            title: format!("🏳️‍🌈{}", "x".repeat(MINI_LABEL_MAX)),
            ..state.transport().clone()
        });
        assert_eq!(
            state.title_label(),
            format!("🏳️‍🌈{}…", "x".repeat(MINI_LABEL_MAX - 1))
        );

        state.set_artwork_hint(Some("  cover\u{202e}art  "));
        assert_eq!(state.artwork_label(), Some("cover art"));
        state.set_artwork_hint(Some(&"y".repeat(MINI_LABEL_MAX + 5)));
        assert_eq!(
            state.artwork_label(),
            Some(format!("{}…", "y".repeat(MINI_LABEL_MAX)).as_str())
        );
        state.set_artwork_hint(None);
        assert_eq!(state.artwork_label(), None);
    }

    #[test]
    fn progress_and_seek_math_clamp_and_use_preview() {
        let mut state = playing();
        assert_eq!(state.position_fraction(), 0.25);
        assert_eq!(state.time_label(), "0:30 / 2:00");
        assert_eq!(progress_of(-5.0, 100.0), 0.0);
        assert_eq!(progress_of(500.0, 100.0), 1.0);
        assert_eq!(progress_of(5.0, 0.0), 0.0);
        assert_eq!(progress_of(f64::NAN, 100.0), 0.0);
        assert_eq!(seek_seconds(1.5, 120.0), 120.0);
        assert_eq!(seek_seconds(0.25, 120.0), 30.0);
        assert_eq!(seek_seconds(0.5, -1.0), 0.0);

        assert_eq!(
            fraction_at(SEEK_BAR_LEFT - 10.0, SEEK_BAR_LEFT, SEEK_BAR_WIDTH),
            0.0
        );
        assert_eq!(
            fraction_at(
                SEEK_BAR_LEFT + SEEK_BAR_WIDTH + 10.0,
                SEEK_BAR_LEFT,
                SEEK_BAR_WIDTH
            ),
            1.0
        );
        assert_eq!(fraction_at(10.0, 0.0, 0.0), 0.0);

        state.set_position(f64::INFINITY, 120.0);
        assert_eq!(state.position_fraction(), 0.0);
        state.set_position(60.0, 120.0);
        state.begin_seek(SEEK_BAR_LEFT + SEEK_BAR_WIDTH * 0.75);
        assert_eq!(state.progress_fraction(), 0.75);
        assert_eq!(state.time_label(), "1:30 / 2:00");
        state.move_seek(SEEK_BAR_LEFT + SEEK_BAR_WIDTH * 0.25);
        assert_eq!(state.progress_fraction(), 0.25);
        state.end_seek();
        assert_eq!(state.progress_fraction(), 0.5);
        assert_eq!(state.events(), vec![MiniEvent::Seek(0.25)]);
    }

    #[test]
    fn keyboard_maps_keys_to_intents() {
        let mut state = playing();
        for (keystroke, event) in [
            ("space", MiniEvent::PlayPause),
            ("m", MiniEvent::Mute),
            ("f", MiniEvent::Expand),
            ("escape", MiniEvent::Hide),
            ("q", MiniEvent::Close),
        ] {
            assert!(state.handle_key(&key(keystroke)), "{keystroke}");
            assert_eq!(state.events().pop(), Some(event), "{keystroke}");
        }

        assert!(state.handle_key(&key("left")));
        assert_eq!(
            state.events().pop(),
            Some(MiniEvent::Seek(0.208_333_333_333_333_34))
        );
        // Events are intents: without a host position re-feed, each arrow
        // steps from the last fed position rather than the emitted target.
        assert!(state.handle_key(&key("right")));
        assert_eq!(
            state.events().pop(),
            Some(MiniEvent::Seek(0.291_666_666_666_666_7))
        );
        assert!(state.handle_key(&key("shift-right")));
        assert_eq!(
            state.events().pop(),
            Some(MiniEvent::Seek(0.258_333_333_333_333_36))
        );
        assert!(state.handle_key(&key("up")));
        assert_eq!(state.events().pop(), Some(MiniEvent::Volume(0.55)));
        assert!(state.handle_key(&key("down")));
        assert_eq!(state.events().pop(), Some(MiniEvent::Volume(0.45)));
        assert!(!state.handle_key(&key("z")));
        assert!(state.events().is_empty());
    }

    #[test]
    fn empty_state_has_no_progress_and_skips_navigation() {
        let mut state = MiniState::new();
        assert_eq!(state.title_label(), "");
        assert_eq!(state.artwork_label(), None);
        assert_eq!(state.time_label(), "0:00 / 0:00");
        assert_eq!(state.progress_fraction(), 0.0);
        assert_eq!(state.volume_fraction(), 0.0);
        assert!(!state.always_on_top());
        assert!(state.events().is_empty());

        assert!(!state.handle_key(&key("left")));
        assert!(!state.handle_key(&key("right")));
        assert!(state.events().is_empty());
        state.begin_seek(SEEK_BAR_LEFT + 5.0);
        state.end_seek();
        assert!(state.events().is_empty());
        assert_eq!(state.title_label(), "");
    }
}
