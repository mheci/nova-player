//! GPUI front-end.
//!
//! Native Windows titlebar (no custom-drawn caption), native window controls,
//! GPU-rendered video via `RenderImage`, and a compact solid HUD.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use gpui::{
    div, img, point, prelude::*, px, relative, rgb, size, App, Application, Bounds, ClickEvent,
    Context, FocusHandle, Focusable, ImageSource, KeyDownEvent, MouseButton, MouseDownEvent,
    ObjectFit, Render, RenderImage, SharedString, TitlebarOptions, Window,
    WindowBackgroundAppearance, WindowBounds, WindowOptions,
};
use image::Frame;
use smallvec::SmallVec;
use windows::Win32::Foundation::HWND;

use crate::engine::{Engine, EngineConfig, VideoFrame};
use crate::player;
use crate::settings::Settings;
use crate::subs;

pub struct GpuiPlayer {
    engine: Option<Engine>,
    settings: Settings,
    image: Option<Arc<RenderImage>>,
    video_size: Option<(f32, f32)>,
    subtitles: Option<subs::Subtitles>,
    title: SharedString,
    paused: bool,
    error: Option<SharedString>,
    show_settings: bool,
    focus: FocusHandle,
    focused_once: bool,
    seek_drag: bool,
    last_geometry: Option<[i32; 4]>,
    last_geometry_save: Instant,
    hwnd: Option<HWND>,
    placed: bool,
}

impl Focusable for GpuiPlayer {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl GpuiPlayer {
    pub fn new(cx: &mut Context<Self>, settings: Settings) -> Self {
        let mut this = Self {
            engine: None,
            settings,
            image: None,
            video_size: None,
            subtitles: None,
            title: "Nova Player".into(),
            paused: false,
            error: None,
            show_settings: false,
            focus: cx.focus_handle(),
            focused_once: false,
            seek_drag: false,
            last_geometry: None,
            last_geometry_save: Instant::now(),
            hwnd: None,
            placed: false,
        };
        if let Some(path) = std::env::args()
            .skip(1)
            .map(PathBuf::from)
            .find(|p| p.is_file())
        {
            this.open_path_inner(&path);
        }
        this
    }

    fn open_path_inner(&mut self, path: &std::path::Path) {
        self.engine = None;
        self.image = None;
        self.subtitles = None;
        let cfg = EngineConfig {
            hwdec: self.settings.hwdec,
            ..Default::default()
        };
        match Engine::open(path, cfg) {
            Ok(mut engine) => {
                self.settings.apply_to_engine(&mut engine);
                engine.set_speed(self.settings.speed);
                engine.set_volume(self.settings.volume);
                engine.set_muted(self.settings.muted);
                self.subtitles = subs::load_for(path);
                self.title = player::title_of(path).into();
                self.paused = false;
                self.error = None;
                self.engine = Some(engine);
            }
            Err(err) => self.error = Some(err.into()),
        }
    }

    fn open_file(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = rfd::FileDialog::new()
            .add_filter("Media", player::MEDIA_EXTS)
            .pick_file()
        {
            self.open_path_inner(&path);
            window.set_window_title(&format!("{} - Nova Player", self.title));
            cx.notify();
        }
    }

    fn toggle_play(&mut self, cx: &mut Context<Self>) {
        self.paused = !self.paused;
        if let Some(engine) = &mut self.engine {
            engine.set_paused(self.paused);
        }
        cx.notify();
    }

    fn seek_by(&mut self, delta: f64, cx: &mut Context<Self>) {
        if let Some(engine) = &mut self.engine {
            let at = engine.position() + delta;
            engine.seek(at.clamp(0.0, engine.info.duration.max(0.0)));
            cx.notify();
        }
    }

    fn seek_fraction(&mut self, fraction: f64, cx: &mut Context<Self>) {
        if let Some(engine) = &mut self.engine {
            let at = fraction.clamp(0.0, 1.0) * engine.info.duration.max(0.0);
            engine.seek(at);
            cx.notify();
        }
    }

    fn seek_click(&mut self, event: &MouseDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        self.seek_drag = true;
        if self
            .engine
            .as_ref()
            .map(|e| e.info.duration <= 0.0)
            .unwrap_or(true)
        {
            return;
        }
        let width = f32::from(window.bounds().size.width);
        let hud = (width - 32.0).clamp(320.0, 1000.0);
        let left = (width - hud) / 2.0;
        let seek_left = left + 12.0 + 46.0 + 8.0;
        let seek_width = (hud - 24.0 - 2.0 * 46.0 - 2.0 * 8.0).max(40.0);
        let fraction = ((f32::from(event.position.x) - seek_left) / seek_width) as f64;
        self.seek_fraction(fraction, cx);
    }

    fn seek_drag_move(
        &mut self,
        event: &gpui::MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.seek_drag {
            return;
        }
        self.seek_click(
            &MouseDownEvent {
                button: MouseButton::Left,
                position: event.position,
                modifiers: event.modifiers,
                click_count: 1,
                first_mouse: false,
            },
            window,
            cx,
        );
    }

    fn seek_end(&mut self, _: &gpui::MouseUpEvent, _: &mut Window, _: &mut Context<Self>) {
        self.seek_drag = false;
    }

    fn set_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.settings.volume = (self.settings.volume + delta).clamp(0.0, 1.0);
        if let Some(engine) = &mut self.engine {
            engine.set_volume(self.settings.volume);
        }
        self.settings.save();
        cx.notify();
    }

    fn toggle_mute(&mut self, cx: &mut Context<Self>) {
        self.settings.muted = !self.settings.muted;
        if let Some(engine) = &mut self.engine {
            engine.set_muted(self.settings.muted);
        }
        self.settings.save();
        cx.notify();
    }

    fn cycle_speed(&mut self, cx: &mut Context<Self>) {
        let next = match self.settings.speed {
            s if s < 1.0 => 1.0,
            s if s < 1.5 => 1.5,
            s if s < 2.0 => 2.0,
            s if s < 3.0 => 3.0,
            _ => 0.5,
        };
        self.settings.speed = next;
        if let Some(engine) = &mut self.engine {
            engine.set_speed(next);
        }
        self.settings.save();
        cx.notify();
    }

    fn handle_key(&mut self, event: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        match key {
            "space" | "p" | "k" => self.toggle_play(cx),
            "left" => self.seek_by(
                if event.keystroke.modifiers.shift {
                    -1.0
                } else {
                    -5.0
                },
                cx,
            ),
            "right" => self.seek_by(
                if event.keystroke.modifiers.shift {
                    1.0
                } else {
                    5.0
                },
                cx,
            ),
            "up" => self.set_volume(0.05, cx),
            "down" => self.set_volume(-0.05, cx),
            "m" => self.toggle_mute(cx),
            "f" | "f11" => window.toggle_fullscreen(),
            "q" => cx.quit(),
            "o" => self.open_file(window, cx),
            "s" if event.keystroke.modifiers.control => self.show_settings = true,
            "escape" => self.show_settings = false,
            _ => {}
        }
        cx.notify();
    }

    fn video_element(&self) -> gpui::AnyElement {
        if let Some(image) = &self.image {
            return img(ImageSource::Render(image.clone()))
                .object_fit(ObjectFit::Contain)
                .size_full()
                .into_any_element();
        }
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgb(0x000000))
            .text_color(rgb(0x9a9a9a))
            .child("Drag a file here or press O to open")
            .into_any_element()
    }

    fn hud(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let duration = self.engine.as_ref().map(|e| e.info.duration).unwrap_or(0.0);
        let position = self.engine.as_ref().map(Engine::position).unwrap_or(0.0);
        let seek = if duration > 0.0 {
            (position / duration) as f32
        } else {
            0.0
        };
        div()
            .absolute()
            .bottom(px(12.0))
            .left(px(0.0))
            .right(px(0.0))
            .flex()
            .justify_center()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .w(px(760.0))
                    .max_w_full()
                    .px(px(12.0))
                    .py(px(8.0))
                    .rounded_lg()
                    .bg(rgb(0x121212))
                    .border_1()
                    .border_color(rgb(0x2c2c2c))
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .w(px(46.0))
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xb8b8b8))
                                    .child(fmt_time(position)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .h(px(16.0))
                                    .flex()
                                    .items_center()
                                    .cursor_pointer()
                                    .on_mouse_down(MouseButton::Left, cx.listener(Self::seek_click))
                                    .on_mouse_move(cx.listener(Self::seek_drag_move))
                                    .on_mouse_up(MouseButton::Left, cx.listener(Self::seek_end))
                                    .on_mouse_up_out(MouseButton::Left, cx.listener(Self::seek_end))
                                    .child(
                                        div()
                                            .relative()
                                            .w_full()
                                            .h(px(4.0))
                                            .rounded_full()
                                            .bg(rgb(0x3a3a3a))
                                            .child(
                                                div()
                                                    .absolute()
                                                    .left(px(0.0))
                                                    .top(px(0.0))
                                                    .h(px(4.0))
                                                    .w(relative(seek.clamp(0.0, 1.0)))
                                                    .rounded_full()
                                                    .bg(rgb(0xd8d8d8)),
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .w(px(46.0))
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xb8b8b8))
                                    .child(fmt_time(duration)),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(self.hud_button(
                                "prev",
                                "|<",
                                cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.seek_by(-5.0, cx);
                                }),
                            ))
                            .child(self.hud_button(
                                "play",
                                if self.paused { "Play" } else { "Pause" },
                                cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_play(cx)),
                            ))
                            .child(self.hud_button(
                                "next",
                                ">|",
                                cx.listener(|this, _: &ClickEvent, _, cx| this.seek_by(5.0, cx)),
                            ))
                            .child(self.hud_button(
                                "mute",
                                if self.settings.muted {
                                    "Unmute"
                                } else {
                                    "Mute"
                                },
                                cx.listener(|this, _: &ClickEvent, _, cx| this.toggle_mute(cx)),
                            ))
                            .child(self.hud_button(
                                "vol-",
                                "-",
                                cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.set_volume(-0.05, cx)
                                }),
                            ))
                            .child(self.hud_button(
                                "vol+",
                                "+",
                                cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.set_volume(0.05, cx)
                                }),
                            ))
                            .child(self.hud_button(
                                "speed",
                                format!("{:.2}x", self.settings.speed),
                                cx.listener(|this, _: &ClickEvent, _, cx| this.cycle_speed(cx)),
                            ))
                            .child(div().flex_1())
                            .child(self.hud_button(
                                "settings",
                                "Settings",
                                cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.show_settings = true;
                                    cx.notify();
                                }),
                            ))
                            .child(self.hud_button(
                                "open",
                                "Open",
                                cx.listener(|this, _: &ClickEvent, window, cx| {
                                    this.open_file(window, cx)
                                }),
                            ))
                            .child(self.hud_button(
                                "fullscreen",
                                "Fullscreen",
                                cx.listener(|this, _: &ClickEvent, window, cx| {
                                    let _ = this;
                                    window.toggle_fullscreen();
                                    cx.notify();
                                }),
                            )),
                    ),
            )
    }

    fn hud_button(
        &self,
        id: &'static str,
        label: impl IntoElement,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px(px(8.0))
            .py(px(4.0))
            .rounded_md()
            .bg(rgb(0x242424))
            .text_size(px(12.0))
            .text_color(rgb(0xe6e6e6))
            .cursor_pointer()
            .child(label)
            .on_click(on_click)
    }

    fn settings_overlay(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .absolute()
            .inset_0()
            .bg(rgb(0x111111))
            .flex()
            .flex_col()
            .p(px(24.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(div().text_size(px(22.0)).child("Settings"))
                    .child(
                        div()
                            .id("close-settings")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded_md()
                            .bg(rgb(0x242424))
                            .cursor_pointer()
                            .child("Close")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.show_settings = false;
                                cx.notify();
                            })),
                    ),
            )
            .child(div().mt(px(16.0)).text_color(rgb(0xb8b8b8)).child("Playback and appearance"))
            .child(
                div()
                    .mt(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(self.toggle_row(
                        "hwdec",
                        format!("Hardware decoding: {}", if self.settings.hwdec { "on" } else { "off" }),
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.hwdec = !this.settings.hwdec;
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(self.toggle_row(
                        "loop",
                        format!("Loop file: {}", if self.settings.loop_file { "on" } else { "off" }),
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.loop_file = !this.settings.loop_file;
                            if let Some(engine) = &mut this.engine {
                                engine.loop_file = this.settings.loop_file;
                            }
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(self.toggle_row(
                        "subs",
                        format!("Sidecar subtitles: {}", if self.settings.subtitles { "on" } else { "off" }),
                        cx.listener(|this, _: &ClickEvent, _, cx| {
                            this.settings.subtitles = !this.settings.subtitles;
                            this.settings.save();
                            cx.notify();
                        }),
                    ))
                    .child(self.toggle_row(
                        "open-settings",
                        "Open media file".to_string(),
                        cx.listener(|this, _: &ClickEvent, window, cx| this.open_file(window, cx)),
                    )),
            )
            .child(div().mt(px(16.0)).text_color(rgb(0x9a9a9a)).text_size(px(12.0)).child(format!(
                "Backend: native FFmpeg · Volume {:.0}% · Speed {:.2}x · {} mpv options available in the engine table",
                self.settings.volume * 100.0,
                self.settings.speed,
                crate::mpv_options::MPV_OPTIONS.len()
            )))
    }

    fn toggle_row(
        &self,
        id: &'static str,
        label: String,
        on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    ) -> impl IntoElement {
        div()
            .id(id)
            .px(px(10.0))
            .py(px(6.0))
            .rounded_md()
            .bg(rgb(0x202020))
            .border_1()
            .border_color(rgb(0x2c2c2c))
            .cursor_pointer()
            .child(label)
            .on_click(on_click)
    }
}

fn fmt_time(secs: f64) -> String {
    if !secs.is_finite() || secs < 0.0 {
        return "--:--".into();
    }
    let s = secs as u64;
    let (h, m, s) = (s / 3600, (s / 60) % 60, s % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}

fn frame_to_image(frame: &VideoFrame) -> Option<Arc<RenderImage>> {
    let mut rgba = frame.rgba.clone();
    for px in rgba.as_chunks_mut::<4>().0 {
        px.swap(0, 2); // RGBA -> BGRA, matching GPUI's RenderImage
    }
    let buffer = image::RgbaImage::from_raw(frame.width, frame.height, rgba)?;
    let frame = Frame::new(buffer);
    Some(Arc::new(RenderImage::new(SmallVec::from_elem(frame, 1))))
}

impl Render for GpuiPlayer {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.focused_once {
            window.focus(&self.focus);
            self.focused_once = true;
        }
        let mut live = false;
        if let Some(engine) = &self.engine {
            if let Some(frame) = engine.try_recv_frame() {
                self.video_size = Some((frame.width as f32, frame.height as f32));
                self.image = frame_to_image(&frame);
            }
            live = !self.paused;
        }
        if let Some(engine) = &self.engine {
            if live {
                window.request_animation_frame();
            }
            let _ = engine;
        }
        if self.hwnd.is_none() {
            self.hwnd = crate::win32::find_main_window();
        }
        if !self.placed {
            if let (Some(hwnd), Some([x, y, w, h])) = (self.hwnd, self.settings.window_geometry) {
                crate::win32::set_window_geometry(hwnd, x, y, w, h);
                self.last_geometry = Some([x, y, w, h]);
                self.placed = true;
            }
        }
        if let WindowBounds::Windowed(_) = window.window_bounds() {
            if let Some(hwnd) = self.hwnd {
                if !crate::win32::is_maximized(hwnd)
                    && self.last_geometry_save.elapsed().as_secs_f32() > 1.0
                {
                    if let Some(geometry) = crate::win32::window_geometry(hwnd) {
                        if self.last_geometry != Some(geometry) {
                            self.last_geometry = Some(geometry);
                            self.last_geometry_save = Instant::now();
                            self.settings.window_geometry = Some(geometry);
                            self.settings.save();
                        }
                    }
                }
            }
        }
        let _ = &self.video_size;
        let cue = if self.settings.subtitles {
            self.subtitles.as_ref().and_then(|subs| {
                self.engine
                    .as_ref()
                    .and_then(|engine| subs.active(engine.position()).map(|text| text.to_owned()))
            })
        } else {
            None
        };
        div()
            .flex()
            .flex_col()
            .size_full()
            .bg(rgb(0x0b0b0c))
            .text_color(rgb(0xe6e6e6))
            .font_family("Segoe UI")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(Self::handle_key))
            .child(
                div()
                    .h(px(30.0))
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .px(px(10.0))
                    .bg(rgb(0x1c1c1c))
                    .child(div().text_size(px(12.0)).child("Media"))
                    .child(div().text_size(px(12.0)).child("Playback"))
                    .child(div().text_size(px(12.0)).child("View"))
                    .child(div().text_size(px(12.0)).child("Settings")),
            )
            .child(
                div()
                    .flex_1()
                    .relative()
                    .bg(rgb(0x000000))
                    .child(self.video_element())
                    .when(self.engine.is_some(), |this| this.child(self.hud(cx)))
                    .when_some(cue, |this, text| {
                        this.child(
                            div()
                                .absolute()
                                .bottom(px(132.0))
                                .left_0()
                                .right_0()
                                .flex()
                                .justify_center()
                                .child(
                                    div()
                                        .px(px(10.0))
                                        .py(px(4.0))
                                        .rounded_md()
                                        .bg(rgb(0x000000))
                                        .text_color(rgb(0xffffff))
                                        .text_size(px(20.0))
                                        .child(text),
                                ),
                        )
                    })
                    .when(self.show_settings, |this| {
                        this.child(self.settings_overlay(cx))
                    }),
            )
            .when_some(self.error.clone(), |this, error| {
                this.child(
                    div()
                        .absolute()
                        .bottom(px(110.0))
                        .left_0()
                        .right_0()
                        .flex()
                        .justify_center()
                        .child(
                            div()
                                .px(px(10.0))
                                .py(px(6.0))
                                .bg(rgb(0x2a1010))
                                .text_color(rgb(0xff8a8a))
                                .child(error),
                        ),
                )
            })
    }
}

pub fn run() {
    crate::runtime::prepend_bundled_tools_to_path();
    crate::diag::init();
    let mut settings = Settings::load();
    Application::new().run(move |cx: &mut App| {
        let geometry = settings
            .window_geometry
            .filter(|[_, _, w, h]| *w >= 640 && *h >= 400)
            .or_else(|| crate::win32::initial_window_geometry(1280, 760));
        if settings.window_geometry.is_none() {
            settings.window_geometry = geometry;
        }
        let settings_for_view = settings.clone();
        let bounds = geometry
            .map(|[x, y, w, h]| {
                WindowBounds::Windowed(Bounds {
                    origin: point(px(x as f32), px(y as f32)),
                    size: size(px(w as f32), px(h as f32)),
                })
            })
            .unwrap_or_else(|| WindowBounds::centered(size(px(1280.0), px(760.0)), cx));
        let options = WindowOptions {
            window_bounds: Some(bounds),
            titlebar: Some(TitlebarOptions {
                title: Some("Nova Player".into()),
                appears_transparent: false,
                ..Default::default()
            }),
            window_background: WindowBackgroundAppearance::Opaque,
            window_min_size: Some(size(px(640.0), px(400.0))),
            ..Default::default()
        };
        cx.open_window(options, move |window, cx| {
            let view = cx.new(|cx| GpuiPlayer::new(cx, settings_for_view.clone()));
            let focus = view.read(cx).focus.clone();
            window.focus(&focus);
            view
        })
        .unwrap();
        cx.activate(true);
    });
}
