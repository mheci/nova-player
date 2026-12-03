//! Host-driven GPUI OSD overlay.
//!
//! Presentation only: [`crate::osd::OsdState`] owns messages and expiry. The
//! host posts feedback into it, feeds a clock each frame via [`OsdView::tick`]
//! and renders the view as a child of the player; nothing here handles input.

use std::time::Instant;

use gpui::prelude::*;
use gpui::{div, px, relative, rgb, rgba, Context, FontWeight, IntoElement, Render, Window};

use crate::osd::{OsdKind, OsdMessage, OsdState, MAX_TEXT_LEN};

const FONT: &str = "Geist";
use crate::palette::*;

/// `(background, border, text)` per kind. Backgrounds carry alpha, so the
/// toast stays translucent over the video.
pub fn kind_colors(kind: OsdKind) -> (u32, u32, u32) {
    match kind {
        OsdKind::Info => (BG | 0xE8000000, SURFACE_HOVER, TEXT),
        OsdKind::Warn => (SURFACE_ALT | 0xE8000000, BORDER, SECONDARY),
        OsdKind::Error => (BG | 0xE8000000, DANGER, DANGER),
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MeterKind {
    Seek,
    Volume,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OsdMeter {
    pub kind: MeterKind,
    pub percent: u8,
}

impl OsdMeter {
    pub fn fraction(self) -> f32 {
        f32::from(self.percent) / 100.0
    }
}

/// The model has no public channel accessor, so the two bar-bearing feedback
/// formats are recognised from their text (seek time / volume percent).
pub fn meter_for(message: &OsdMessage) -> Option<OsdMeter> {
    let percent = || message.subtitle.as_deref().and_then(percent_prefix);
    match message.title.as_str() {
        "Muted" => Some(OsdMeter {
            kind: MeterKind::Volume,
            percent: 0,
        }),
        "Volume" => percent().map(|percent| OsdMeter {
            kind: MeterKind::Volume,
            percent,
        }),
        title if title.contains(" / ") => percent().map(|percent| OsdMeter {
            kind: MeterKind::Seek,
            percent,
        }),
        _ => None,
    }
}

fn percent_prefix(text: &str) -> Option<u8> {
    let digits = text.split_whitespace().next()?.strip_suffix('%')?;
    digits.parse::<u8>().ok().map(|value| value.min(100))
}

/// Sanitized, bounded copy of the current message used by `Render`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsdFrame {
    pub title: String,
    pub subtitle: Option<String>,
    pub kind: OsdKind,
    pub meter: Option<OsdMeter>,
}

impl OsdFrame {
    fn from_message(message: &OsdMessage) -> Self {
        Self {
            title: plain(&message.title),
            subtitle: message
                .subtitle
                .as_deref()
                .map(plain)
                .filter(|text| !text.is_empty()),
            kind: message.kind,
            meter: meter_for(message),
        }
    }
}

fn plain(text: &str) -> String {
    text.chars()
        .filter(|ch| !ch.is_control())
        .take(MAX_TEXT_LEN)
        .collect()
}

/// UI-free half of the overlay: the model plus the frame derived at the last
/// clock tick. `OsdView` delegates to it so all logic stays testable.
#[derive(Debug)]
pub struct OsdOverlay {
    state: OsdState,
    frame: Option<OsdFrame>,
}

impl Default for OsdOverlay {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdOverlay {
    pub fn new() -> Self {
        Self {
            state: OsdState::new(),
            frame: None,
        }
    }

    /// Host posts feedback here (`seek`, `volume`, `post`, ...).
    pub fn state_mut(&mut self) -> &mut OsdState {
        &mut self.state
    }

    /// Replace the whole model and re-derive what is on screen at `now`.
    pub fn set_state(&mut self, state: OsdState, now: Instant) {
        self.state = state;
        self.refresh(now);
    }

    /// Advance the clock. Expiry is decided by `OsdState::current`; returns
    /// true when the visible toast changed.
    pub fn tick(&mut self, now: Instant) -> bool {
        let before = self.frame.take();
        self.refresh(now);
        before != self.frame
    }

    /// Visibility at the last `tick` / `set_state`.
    pub fn visible(&self) -> bool {
        self.frame.is_some()
    }

    pub fn frame(&self) -> Option<&OsdFrame> {
        self.frame.as_ref()
    }

    fn refresh(&mut self, now: Instant) {
        self.frame = self.state.current(now).map(OsdFrame::from_message);
    }
}

/// GPUI shell around [`OsdOverlay`]. Not focusable and has no key handlers, so
/// keystrokes always reach the player underneath.
pub struct OsdView {
    overlay: OsdOverlay,
}

impl Default for OsdView {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdView {
    pub fn new() -> Self {
        Self {
            overlay: OsdOverlay::new(),
        }
    }

    pub fn state_mut(&mut self) -> &mut OsdState {
        self.overlay.state_mut()
    }

    pub fn set_state(&mut self, state: OsdState, now: Instant, cx: &mut Context<Self>) {
        self.overlay.set_state(state, now);
        cx.notify();
    }

    /// Called by the host every frame; notifies only when the toast changed.
    pub fn tick(&mut self, now: Instant, cx: &mut Context<Self>) {
        if self.overlay.tick(now) {
            cx.notify();
        }
    }

    pub fn visible(&self) -> bool {
        self.overlay.visible()
    }
}

impl Render for OsdView {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        let Some(frame) = self.overlay.frame().cloned() else {
            return div().into_any_element();
        };
        let (background, border, text) = kind_colors(frame.kind);
        let mut card = div()
            .max_w(px(460.0))
            .px(px(12.0))
            .py(px(8.0))
            .rounded_md()
            .bg(rgba(background))
            .border_1()
            .border_color(rgb(border))
            .shadow_lg()
            .font_family(FONT)
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(
                div()
                    .text_size(px(12.5))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(text))
                    .truncate()
                    .child(frame.title),
            );
        if let Some(subtitle) = frame.subtitle {
            card = card.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT))
                    .truncate()
                    .child(subtitle),
            );
        }
        if let Some(meter) = frame.meter {
            card = card.child(
                div()
                    .relative()
                    .w_full()
                    .h(px(4.0))
                    .rounded_full()
                    .bg(rgb(SURFACE_HOVER))
                    .child(
                        div()
                            .absolute()
                            .left(px(0.0))
                            .top(px(0.0))
                            .h(px(4.0))
                            .w(relative(meter.fraction()))
                            .rounded_full()
                            .bg(rgb(if meter.kind == MeterKind::Seek {
                                ACCENT
                            } else {
                                TEXT
                            })),
                    ),
            );
        }
        div()
            .absolute()
            .bottom(px(120.0))
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(card)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::osd::{DEFAULT_DURATION, ERROR_DURATION};
    use std::time::Duration;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn kind_colors_are_distinct_and_translucent() {
        let info = kind_colors(OsdKind::Info);
        let warn = kind_colors(OsdKind::Warn);
        let error = kind_colors(OsdKind::Error);
        assert_eq!(
            info,
            (
                crate::palette::BG | 0xE8000000,
                crate::palette::SURFACE_HOVER,
                crate::palette::TEXT
            )
        );
        assert_eq!(
            warn,
            (
                crate::palette::SURFACE_ALT | 0xE8000000,
                crate::palette::BORDER,
                crate::palette::SECONDARY
            )
        );
        assert_eq!(
            error,
            (
                crate::palette::BG | 0xE8000000,
                crate::palette::DANGER,
                crate::palette::DANGER
            )
        );
        assert_ne!(info, warn);
        assert_ne!(warn, error);
        for color in [info, warn, error] {
            assert!(color.0.to_be_bytes()[3] < 255);
        }
    }

    #[test]
    fn seek_and_volume_formatting_drives_the_meter() {
        assert_eq!(percent_prefix("50% +0:05"), Some(50));
        assert_eq!(percent_prefix("100%"), Some(100));
        assert_eq!(percent_prefix("1.5%"), None);
        assert_eq!(percent_prefix("+0:05 20%"), None);
        assert_eq!(percent_prefix("120%"), Some(100));

        let now = t0();
        let mut osd = OsdState::new();
        osd.seek(65.0, 130.0, Some(5.0), now);
        let seek = osd.current(now).unwrap();
        assert_eq!(seek.title, "1:05 / 2:10");
        assert_eq!(seek.subtitle.as_deref(), Some("50% +0:05"));
        assert_eq!(
            meter_for(seek),
            Some(OsdMeter {
                kind: MeterKind::Seek,
                percent: 50
            })
        );
        assert_eq!(meter_for(seek).unwrap().fraction(), 0.5);

        osd.clear();
        osd.volume(0.25, false, now);
        let volume = osd.current(now).unwrap();
        assert_eq!(volume.title, "Volume");
        assert_eq!(volume.subtitle.as_deref(), Some("25%"));
        assert_eq!(
            meter_for(volume),
            Some(OsdMeter {
                kind: MeterKind::Volume,
                percent: 25
            })
        );

        osd.clear();
        osd.volume(0.75, true, now);
        assert_eq!(osd.current(now).unwrap().title, "Muted");
        assert_eq!(
            meter_for(osd.current(now).unwrap()),
            Some(OsdMeter {
                kind: MeterKind::Volume,
                percent: 0
            })
        );

        osd.clear();
        osd.speed(1.5, now);
        assert!(meter_for(osd.current(now).unwrap()).is_none());
    }

    #[test]
    fn visibility_follows_model_expiry() {
        let now = t0();
        let mut overlay = OsdOverlay::new();
        assert!(!overlay.visible());
        assert!(!overlay.tick(now));

        overlay
            .state_mut()
            .post("Hi", None, OsdKind::Info, Duration::from_millis(10), now);
        assert!(!overlay.visible(), "visibility updates on tick");
        assert!(overlay.tick(now));
        assert!(overlay.visible());
        assert_eq!(overlay.frame().unwrap().title, "Hi");
        assert!(
            !overlay.tick(now + Duration::from_millis(9)),
            "unchanged frame needs no redraw"
        );
        assert!(overlay.tick(now + Duration::from_millis(10)));
        assert!(!overlay.visible());
        assert!(overlay.frame().is_none());
    }

    #[test]
    fn queue_current_change_replaces_the_frame() {
        let now = t0();
        let mut osd = OsdState::new();
        osd.post("First", Some("one"), OsdKind::Info, DEFAULT_DURATION, now);
        osd.post("Second", Some("two"), OsdKind::Info, DEFAULT_DURATION, now);
        let mut overlay = OsdOverlay::new();
        overlay.set_state(osd, now);
        assert_eq!(overlay.frame().unwrap().title, "First");
        assert_eq!(overlay.frame().unwrap().kind, OsdKind::Info);

        overlay.state_mut().dismiss();
        assert!(overlay.tick(now));
        let frame = overlay.frame().unwrap();
        assert_eq!(frame.title, "Second");
        assert_eq!(frame.subtitle.as_deref(), Some("two"));

        let later = now + Duration::from_millis(1);
        overlay
            .state_mut()
            .post("Third", None, OsdKind::Error, ERROR_DURATION, later);
        assert!(overlay.tick(later));
        assert_eq!(overlay.frame().unwrap().title, "Third");
        assert_eq!(overlay.frame().unwrap().kind, OsdKind::Error);
    }

    #[test]
    fn frame_text_is_bounded_and_control_free() {
        let text = format!("a\u{1b}[31m{}\u{0}", "x".repeat(MAX_TEXT_LEN * 2));
        let clean = plain(&text);
        assert_eq!(clean.chars().count(), MAX_TEXT_LEN);
        assert!(!clean.chars().any(char::is_control));

        let now = t0();
        let mut osd = OsdState::new();
        osd.post(&text, Some("\t\n"), OsdKind::Info, DEFAULT_DURATION, now);
        let mut overlay = OsdOverlay::new();
        overlay.set_state(osd, now);
        let frame = overlay.frame().unwrap();
        assert_eq!(frame.title.chars().count(), MAX_TEXT_LEN);
        assert!(!frame.title.chars().any(char::is_control));
        assert!(frame.subtitle.is_none());
    }
}
