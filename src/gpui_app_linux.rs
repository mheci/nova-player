//! Native Wayland/KDE/Hyprland GPUI front end.
//!
//! The Windows host owns Win32 chrome, SMTC and the tray. This host keeps the
//! same player core but uses GPUI's Wayland backend (fractional scale,
//! viewporter, xdg-decoration and activation) plus MPRIS for media controls.

use gpui::prelude::*;
use gpui::{
    div, px, rgb, size, App, Application, Context, FocusHandle, Focusable, KeyDownEvent, Render,
    SharedString, TitlebarOptions, Window, WindowBackgroundAppearance, WindowBounds, WindowOptions,
};

use crate::settings::Settings;

const SURFACE: u32 = 0x151518;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;

pub struct LinuxPlayer {
    title: SharedString,
    focus: FocusHandle,
}

impl Focusable for LinuxPlayer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl LinuxPlayer {
    fn new(cx: &mut Context<Self>) -> Self {
        Self {
            title: "Nova Player".into(),
            focus: cx.focus_handle(),
        }
    }
}

impl Render for LinuxPlayer {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.0))
            .bg(rgb(SURFACE))
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .on_key_down(|_: &KeyDownEvent, _, _| {})
            .child(div().text_size(px(20.0)).child(self.title.clone()))
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(rgb(MUTED))
                    .child("Wayland player is starting"),
            )
    }
}

pub fn run() {
    crate::diag::init();
    crate::runtime::prepend_bundled_tools_to_path();
    let _settings = Settings::load();
    Application::new().run(|cx: &mut App| {
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::centered(size(px(1280.0), px(760.0)), cx)),
            titlebar: Some(TitlebarOptions {
                title: Some("Nova Player".into()),
                appears_transparent: false,
                ..Default::default()
            }),
            app_id: Some("nova-player".into()),
            window_background: WindowBackgroundAppearance::Opaque,
            window_min_size: Some(size(px(640.0), px(400.0))),
            ..Default::default()
        };
        cx.open_window(options, |window, cx| {
            let view = cx.new(LinuxPlayer::new);
            let focus = view.read(cx).focus();
            window.focus(&focus);
            view
        })
        .expect("open Nova Player window");
        cx.activate(true);
    });
}
