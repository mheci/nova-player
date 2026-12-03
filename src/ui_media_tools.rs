//! Host-driven GPUI panel for media tools.
//!
//! The view owns presentation, focus and a queue of [`MediaToolsEvent`] values.
//! The host feeds media info, current values and screenshot entries, applies
//! the emitted plans and drains the queue with [`MediaToolsView::events`].
//! Nothing here plays media, decodes frames, deletes files or touches devices.

use std::path::{Component, Path, PathBuf};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, App, ClickEvent, Context, ElementId, FocusHandle, Focusable,
    FontWeight, KeyDownEvent, Keystroke, Render, SharedString, Window,
};

use crate::audio_processing::{
    self, AudioCommand, AudioProcessing, ChannelPolicy, Preset as AudioPreset, ReplayGainMode,
    SampleRatePolicy,
};
use crate::media_info_panel::{MediaDetails, MediaInfoPanel};
use crate::probe::MediaInfo;
use crate::screenshot_gallery::{DeletePlan, OpenPlan, RevealPlan, Screenshot, TrashMove};
use crate::subtitle_style::{Preset as SubtitlePreset, Rgba, SubtitleStyle, MAX_FONT_SIZE};
use crate::video_adjust::{
    AdjustCommand, Aspect, CropPreset, Rotation, VideoAdjustments, ZOOM_MAX, ZOOM_MIN,
};

use crate::palette::*;

const TRASH_DIR: &str = ".nova-trash";
const ZOOM_STEP: f32 = 0.25;
const PAN_STEP: f32 = 0.1;
const DB_STEP: f32 = 1.0;
const FONT_STEP: f32 = 2.0;
const OUTLINE_STEP: f32 = 0.25;
const MARGIN_STEP: f32 = 1.0;
const CROSSFADE_STEP: f32 = 0.25;
const GRID_COLUMNS: usize = 3;

type Choice = (&'static str, fn(&mut MediaToolsState));

/// native's `sub-delay` is unbounded; a bounded UI keeps the steppers predictable.
pub const SUBTITLE_DELAY_MIN: f64 = -10.0;
pub const SUBTITLE_DELAY_MAX: f64 = 10.0;
pub const SUBTITLE_DELAY_STEP: f64 = 0.1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaToolsTab {
    MediaInfo,
    Adjustments,
    Subtitles,
    Audio,
    Screenshots,
}

impl MediaToolsTab {
    pub const ALL: [Self; 5] = [
        Self::MediaInfo,
        Self::Adjustments,
        Self::Subtitles,
        Self::Audio,
        Self::Screenshots,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::MediaInfo => "Media Info",
            Self::Adjustments => "Adjustments",
            Self::Subtitles => "Subtitles",
            Self::Audio => "Audio",
            Self::Screenshots => "Screenshots",
        }
    }

    pub fn index(self) -> usize {
        Self::ALL.iter().position(|tab| *tab == self).unwrap_or(0)
    }

    pub fn next(self) -> Self {
        Self::ALL[(self.index() + 1) % Self::ALL.len()]
    }

    pub fn prev(self) -> Self {
        Self::ALL[(self.index() + Self::ALL.len() - 1) % Self::ALL.len()]
    }
}

/// Plans are handed to the host; no plan here touches the file system.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScreenshotPlan {
    Open(OpenPlan),
    Reveal(RevealPlan),
    /// The executor must move each file atomically, without replacing a target.
    Delete(DeletePlan),
}

#[derive(Debug, Clone, PartialEq)]
pub enum MediaToolsEvent {
    ApplyAdjustments(Vec<(String, String)>),
    ApplySubtitleStyle(SubtitleStyle),
    SetSubtitleDelay(f64),
    ApplyAudio(AudioProcessing),
    ScreenshotAction(ScreenshotPlan),
    CopyInfo(String),
    Close,
}

/// UI-free state behind [`MediaToolsView`], kept public for plain tests and
/// for hosts that want to drive it without a GPUI window.
#[derive(Debug, Clone)]
pub struct MediaToolsState {
    tab: MediaToolsTab,
    info: MediaInfoPanel,
    adjustments: Option<VideoAdjustments>,
    style: SubtitleStyle,
    delay: f64,
    audio: AudioProcessing,
    gallery_root: PathBuf,
    screenshots: Vec<Screenshot>,
    selected: Option<usize>,
    grid: bool,
    delete_armed: bool,
    row: usize,
    events: Vec<MediaToolsEvent>,
}

impl Default for MediaToolsState {
    fn default() -> Self {
        Self::new()
    }
}

impl MediaToolsState {
    pub fn new() -> Self {
        Self {
            tab: MediaToolsTab::MediaInfo,
            info: MediaInfoPanel::build(&MediaInfo::default(), None, &MediaDetails::default()),
            adjustments: None,
            style: SubtitleStyle::default(),
            delay: 0.0,
            audio: AudioProcessing::default(),
            gallery_root: PathBuf::new(),
            screenshots: Vec::new(),
            selected: None,
            grid: true,
            delete_armed: false,
            row: 0,
            events: Vec::new(),
        }
    }

    pub fn tab(&self) -> MediaToolsTab {
        self.tab
    }

    pub fn info(&self) -> &MediaInfoPanel {
        &self.info
    }

    pub fn adjustments(&self) -> Option<&VideoAdjustments> {
        self.adjustments.as_ref()
    }

    pub fn subtitle_style(&self) -> &SubtitleStyle {
        &self.style
    }

    pub fn subtitle_delay(&self) -> f64 {
        self.delay
    }

    pub fn audio(&self) -> &AudioProcessing {
        &self.audio
    }

    pub fn screenshots(&self) -> &[Screenshot] {
        &self.screenshots
    }

    pub fn selected_screenshot(&self) -> Option<usize> {
        self.selected
    }

    pub fn gallery_root(&self) -> &Path {
        &self.gallery_root
    }

    pub fn is_grid(&self) -> bool {
        self.grid
    }

    pub fn delete_armed(&self) -> bool {
        self.delete_armed
    }

    pub fn focused_row(&self) -> usize {
        self.row
    }

    pub fn focused_text(&self) -> Option<String> {
        self.info.focused_text()
    }

    /// Drain queued host actions in emission order.
    pub fn events(&mut self) -> Vec<MediaToolsEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn set_media_info(
        &mut self,
        info: &MediaInfo,
        source: Option<&Path>,
        details: &MediaDetails,
    ) {
        self.info = MediaInfoPanel::build(info, source, details);
    }

    pub fn set_adjustments(&mut self, adjustments: Option<VideoAdjustments>) {
        self.adjustments = adjustments;
        self.clamp_row();
    }

    pub fn set_subtitle_style(&mut self, style: SubtitleStyle) {
        self.style = style;
    }

    pub fn set_subtitle_delay(&mut self, delay: f64) {
        self.delay = clamp_delay(delay);
    }

    pub fn set_audio(&mut self, audio: AudioProcessing) {
        self.audio = audio;
    }

    pub fn set_gallery_root(&mut self, root: impl Into<PathBuf>) {
        self.gallery_root = root.into();
        self.delete_armed = false;
    }

    /// Host supplies scanned entries; this only stores them.
    pub fn set_screenshots(&mut self, entries: Vec<Screenshot>) {
        self.screenshots = entries;
        self.selected = (!self.screenshots.is_empty()).then_some(0);
        self.delete_armed = false;
        self.clamp_row();
    }

    pub fn set_tab(&mut self, tab: MediaToolsTab) -> bool {
        if self.tab == tab {
            return false;
        }
        self.tab = tab;
        self.row = 0;
        self.delete_armed = false;
        true
    }

    pub fn select_tab(&mut self, index: usize) -> bool {
        MediaToolsTab::ALL
            .get(index)
            .is_some_and(|tab| self.set_tab(*tab))
    }

    pub fn toggle_info_section(&mut self, section: usize) -> bool {
        self.info.toggle_section(section)
    }

    pub fn focus_info(&mut self, section: usize, row: Option<usize>) -> bool {
        self.info.set_focus(section, row)
    }

    pub fn adjust(&mut self, command: AdjustCommand) -> bool {
        let Some(current) = &self.adjustments else {
            return false;
        };
        let Ok(next) = current.apply(command) else {
            return false;
        };
        let options = next.to_options();
        self.adjustments = Some(next);
        self.events.push(MediaToolsEvent::ApplyAdjustments(options));
        true
    }

    pub fn apply_adjustments(&mut self) -> bool {
        let Some(current) = &self.adjustments else {
            return false;
        };
        self.events
            .push(MediaToolsEvent::ApplyAdjustments(current.to_options()));
        true
    }

    pub fn step_zoom(&mut self, delta: f32) -> bool {
        self.adjust(AdjustCommand::ZoomBy(delta))
    }

    pub fn step_pan(&mut self, x: f32, y: f32) -> bool {
        self.adjust(AdjustCommand::PanBy(x, y))
    }

    fn emit_style(&mut self) -> bool {
        if self.style.validate().is_err() {
            return false;
        }
        self.events
            .push(MediaToolsEvent::ApplySubtitleStyle(self.style.clone()));
        true
    }

    pub fn apply_subtitle_style(&mut self) -> bool {
        self.emit_style()
    }

    pub fn set_subtitle_preset(&mut self, preset: SubtitlePreset) -> bool {
        self.style.apply_preset(preset);
        self.emit_style()
    }

    fn step_style(
        &mut self,
        value: f32,
        min: f32,
        max: f32,
        delta: f32,
        set: impl FnOnce(&mut SubtitleStyle, f32),
    ) -> bool {
        let next = clamp_f32(value + delta, min, max);
        if next == value {
            return false;
        }
        set(&mut self.style, next);
        self.emit_style()
    }

    pub fn step_font_size(&mut self, delta: f32) -> bool {
        let value = self.style.font_size;
        self.step_style(value, 1.0, MAX_FONT_SIZE, delta, |style, value| {
            style.font_size = value;
        })
    }

    pub fn step_outline(&mut self, delta: f32) -> bool {
        let value = self.style.outline_width;
        self.step_style(value, 0.0, 20.0, delta, |style, value| {
            style.outline_width = value;
        })
    }

    pub fn step_shadow(&mut self, delta: f32) -> bool {
        let value = self.style.shadow;
        self.step_style(value, 0.0, 20.0, delta, |style, value| {
            style.shadow = value;
        })
    }

    pub fn step_margin(&mut self, delta: f32) -> bool {
        let value = self.style.margin_percent;
        self.step_style(value, 0.0, 50.0, delta, |style, value| {
            style.margin_percent = value;
        })
    }

    pub fn set_primary_color(&mut self, color: Rgba) -> bool {
        if self.style.primary_color == color {
            return false;
        }
        self.style.primary_color = color;
        self.emit_style()
    }

    pub fn step_delay(&mut self, delta: f64) -> bool {
        let next = clamp_delay(self.delay + delta);
        if next == self.delay {
            return false;
        }
        self.delay = next;
        self.events.push(MediaToolsEvent::SetSubtitleDelay(next));
        true
    }

    fn emit_audio(&mut self) -> bool {
        if self.audio.validate().is_err() {
            return false;
        }
        self.events
            .push(MediaToolsEvent::ApplyAudio(self.audio.clone()));
        true
    }

    pub fn apply_audio(&mut self) -> bool {
        self.emit_audio()
    }

    pub fn set_audio_preset(&mut self, preset: AudioPreset) -> bool {
        self.audio.apply_preset(preset);
        self.emit_audio()
    }

    pub fn audio_command(&mut self, command: AudioCommand) -> bool {
        let Ok(next) = self.audio.apply(command) else {
            return false;
        };
        self.audio = next;
        self.emit_audio()
    }

    pub fn step_preamp(&mut self, delta: f32) -> bool {
        let value = self.audio.preamp_db;
        self.audio_command(AudioCommand::SetPreampDb(value + delta))
    }

    pub fn select_screenshot(&mut self, index: usize) -> bool {
        if index >= self.screenshots.len() {
            return false;
        }
        self.selected = Some(index);
        self.delete_armed = false;
        true
    }

    pub fn move_selection(&mut self, delta: isize) -> bool {
        if self.screenshots.is_empty() {
            return false;
        }
        let current = self.selected.unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, self.screenshots.len() as isize - 1) as usize;
        self.select_screenshot(next) && next != current as usize
    }

    pub fn toggle_view_mode(&mut self) {
        self.grid = !self.grid;
    }

    /// Plans only address entries inside the fed gallery root. No IO, no
    /// existence check and no deletion: the host executes and re-checks.
    fn selected_path(&self) -> Option<PathBuf> {
        if self.gallery_root.as_os_str().is_empty() {
            return None;
        }
        let path = self.screenshots.get(self.selected?)?.path.clone();
        let relative = path.strip_prefix(&self.gallery_root).ok()?;
        if relative
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return None;
        }
        Some(path)
    }

    pub fn open_screenshot(&mut self) -> bool {
        let Some(path) = self.selected_path() else {
            return false;
        };
        self.events
            .push(MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Open(
                OpenPlan { path },
            )));
        true
    }

    pub fn reveal_screenshot(&mut self) -> bool {
        let Some(path) = self.selected_path() else {
            return false;
        };
        self.events
            .push(MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Reveal(
                RevealPlan { path },
            )));
        true
    }

    /// First call arms the confirmation; the second returns a trash plan.
    pub fn delete_screenshot(&mut self) -> bool {
        let Some(path) = self.selected_path() else {
            return false;
        };
        if !self.delete_armed {
            self.delete_armed = true;
            return true;
        }
        let Some(name) = path.file_name() else {
            return false;
        };
        let name = name.to_owned();
        let trash = self.gallery_root.join(TRASH_DIR);
        let to = trash.join(name);
        self.delete_armed = false;
        self.events
            .push(MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Delete(
                DeletePlan {
                    trash,
                    moves: vec![TrashMove { from: path, to }],
                },
            )));
        true
    }

    pub fn copy_info(&mut self) {
        let bundle = self.info.clipboard_bundle();
        self.events.push(MediaToolsEvent::CopyInfo(bundle));
    }

    pub fn copy_focused(&mut self) -> bool {
        let Some(text) = self.info.focused_text() else {
            return false;
        };
        self.events.push(MediaToolsEvent::CopyInfo(text));
        true
    }

    pub fn close(&mut self) {
        self.events.push(MediaToolsEvent::Close);
    }

    fn row_count(&self) -> usize {
        match self.tab {
            MediaToolsTab::MediaInfo => self
                .info
                .sections
                .iter()
                .filter(|section| section.disabled_reason.is_none())
                .map(|section| {
                    1 + if section.expanded {
                        section.rows.len()
                    } else {
                        0
                    }
                })
                .sum(),
            MediaToolsTab::Adjustments => {
                if self.adjustments.is_some() {
                    11
                } else {
                    1
                }
            }
            MediaToolsTab::Subtitles => 8,
            MediaToolsTab::Audio => 10,
            MediaToolsTab::Screenshots => self.screenshots.len(),
        }
    }

    fn clamp_row(&mut self) {
        self.row = self.row.min(self.row_count().saturating_sub(1));
    }

    fn activate(&mut self) -> bool {
        match self.tab {
            MediaToolsTab::MediaInfo => self.copy_focused(),
            MediaToolsTab::Adjustments => self.apply_adjustments(),
            MediaToolsTab::Subtitles => self.apply_subtitle_style(),
            MediaToolsTab::Audio => self.apply_audio(),
            MediaToolsTab::Screenshots => self.open_screenshot(),
        }
    }

    fn move_focus(&mut self, delta: isize) -> bool {
        if self.tab == MediaToolsTab::MediaInfo {
            return if delta > 0 {
                self.info.move_down()
            } else {
                self.info.move_up()
            };
        }
        if self.tab == MediaToolsTab::Screenshots {
            return self.move_selection(delta);
        }
        let count = self.row_count();
        if count == 0 {
            return false;
        }
        let next = (self.row as isize + delta).clamp(0, count as isize - 1) as usize;
        if next == self.row {
            return false;
        }
        self.row = next;
        true
    }

    fn step_primary(&mut self, direction: f32) -> bool {
        match self.tab {
            MediaToolsTab::MediaInfo => self.move_focus(direction as isize),
            MediaToolsTab::Adjustments => self.step_zoom(direction * ZOOM_STEP),
            MediaToolsTab::Subtitles => self.step_delay(f64::from(direction) * SUBTITLE_DELAY_STEP),
            MediaToolsTab::Audio => self.step_preamp(direction * DB_STEP),
            MediaToolsTab::Screenshots => self.move_selection(direction as isize),
        }
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        if ctrl && key == "c" {
            self.copy_info();
            return true;
        }
        if matches!(key, "escape" | "esc") {
            if self.delete_armed {
                self.delete_armed = false;
            } else {
                self.close();
            }
            return true;
        }
        if key == "tab" || (ctrl && matches!(key, "left" | "right")) {
            let next = if key == "left" || keystroke.modifiers.shift {
                self.tab.prev()
            } else {
                self.tab.next()
            };
            return self.set_tab(next);
        }
        match key {
            "up" => self.move_focus(-1),
            "down" => self.move_focus(1),
            "home" => self.move_focus(isize::MIN),
            "end" => self.move_focus(isize::MAX),
            "left" => self.step_primary(-1.0),
            "right" => self.step_primary(1.0),
            "[" => self.step_primary(-1.0),
            "]" => self.step_primary(1.0),
            "-" | "_" => self.step_primary(-1.0),
            "+" | "=" => self.step_primary(1.0),
            "enter" | "return" => self.activate(),
            "delete" if self.tab == MediaToolsTab::Screenshots => self.delete_screenshot(),
            "g" if self.tab == MediaToolsTab::Screenshots => {
                self.toggle_view_mode();
                true
            }
            _ => false,
        }
    }
}

fn clamp_f32(value: f32, min: f32, max: f32) -> f32 {
    if value.is_finite() {
        value.clamp(min, max)
    } else {
        min
    }
}

fn clamp_delay(value: f64) -> f64 {
    let value = if value.is_finite() {
        value.clamp(SUBTITLE_DELAY_MIN, SUBTITLE_DELAY_MAX)
    } else {
        0.0
    };
    (value * 100.0).round() / 100.0
}

/// GPUI wrapper. The host creates it with `cx.new`, focuses it and drains
/// [`MediaToolsView::events`] to apply the emitted changes and plans.
pub struct MediaToolsView {
    state: MediaToolsState,
    focus: FocusHandle,
}

impl Focusable for MediaToolsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

impl MediaToolsView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: MediaToolsState::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &MediaToolsState {
        &self.state
    }

    pub fn set_media_info(
        &mut self,
        info: &MediaInfo,
        source: Option<&Path>,
        details: &MediaDetails,
    ) {
        self.state.set_media_info(info, source, details);
    }

    pub fn set_adjustments(&mut self, adjustments: Option<VideoAdjustments>) {
        self.state.set_adjustments(adjustments);
    }

    pub fn set_subtitle_style(&mut self, style: SubtitleStyle) {
        self.state.set_subtitle_style(style);
    }

    pub fn set_subtitle_delay(&mut self, delay: f64) {
        self.state.set_subtitle_delay(delay);
    }

    pub fn set_audio(&mut self, audio: AudioProcessing) {
        self.state.set_audio(audio);
    }

    pub fn set_gallery_root(&mut self, root: impl Into<PathBuf>) {
        self.state.set_gallery_root(root);
    }

    pub fn set_screenshots(&mut self, entries: Vec<Screenshot>) {
        self.state.set_screenshots(entries);
    }

    pub fn events(&mut self) -> Vec<MediaToolsEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }
}

fn tool_button(
    cx: &mut Context<MediaToolsView>,
    id: ElementId,
    label: impl Into<SharedString>,
    active: bool,
    enabled: bool,
    action: impl Fn(&mut MediaToolsState) + 'static,
) -> gpui::Stateful<gpui::Div> {
    let mut button = div()
        .id(id)
        .h(px(26.0))
        .px(px(8.0))
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.0))
        .text_color(if active { rgb(ON_ACCENT) } else { rgb(TEXT) })
        .bg(if active {
            rgb(ACCENT)
        } else if enabled {
            rgb(BORDER)
        } else {
            rgb(SURFACE_ALT)
        });
    if enabled {
        button = button.cursor_pointer().hover(|style| {
            style
                .bg(if active {
                    rgb(ACCENT_HOVER)
                } else {
                    rgb(SURFACE_HOVER)
                })
                .text_color(if active { rgb(ON_ACCENT) } else { rgb(TEXT) })
        });
    } else {
        button = button.text_color(rgb(TEXT_DIM));
    }
    button
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            if enabled {
                action(&mut this.state);
                cx.notify();
            }
        }))
        .child(label.into())
}

fn section_label(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .mt(px(12.0))
        .mb(px(4.0))
        .text_size(px(10.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(MUTED))
        .child(text.into().to_uppercase())
}

fn compact_row(label: impl Into<SharedString>, value: impl Into<SharedString>) -> gpui::Div {
    div()
        .min_h(px(28.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .border_b_1()
        .border_color(rgb(SURFACE_ALT))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(rgb(TEXT_DIM))
                .child(label.into()),
        )
        .child(
            div()
                .min_w(px(0.0))
                .overflow_hidden()
                .text_ellipsis()
                .text_size(px(11.5))
                .text_color(rgb(TEXT))
                .child(value.into()),
        )
}

fn empty_note(text: impl Into<SharedString>) -> gpui::Div {
    div()
        .px(px(10.0))
        .py(px(16.0))
        .rounded_md()
        .bg(rgb(SURFACE_ALT))
        .text_size(px(11.5))
        .text_color(rgb(TEXT_DIM))
        .child(text.into())
}

fn choice_row(
    cx: &mut Context<MediaToolsView>,
    id: &'static str,
    label: &'static str,
    choices: &[Choice],
    active: usize,
) -> gpui::Div {
    let row = div()
        .min_h(px(36.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .border_b_1()
        .border_color(rgb(SURFACE_ALT))
        .child(
            div()
                .w(px(90.0))
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(rgb(TEXT_DIM))
                .child(label),
        );
    let mut buttons = div().flex_1().min_w(px(0.0)).flex().gap(px(4.0));
    for (index, (text, action)) in choices.iter().enumerate() {
        let (text, action) = (*text, *action);
        buttons = buttons.child(tool_button(
            cx,
            ElementId::named_usize(id, index),
            text,
            active == index,
            true,
            action,
        ));
    }
    row.child(buttons)
}

fn toggle_row(
    cx: &mut Context<MediaToolsView>,
    id: &'static str,
    label: &'static str,
    value: bool,
    action: fn(&mut MediaToolsState),
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(id)
        .min_h(px(34.0))
        .flex()
        .items_center()
        .justify_between()
        .border_b_1()
        .border_color(rgb(SURFACE_ALT))
        .cursor_pointer()
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            action(&mut this.state);
            cx.notify();
        }))
        .child(div().text_size(px(11.5)).text_color(rgb(TEXT)).child(label))
        .child(
            div()
                .w(px(34.0))
                .h(px(18.0))
                .rounded_full()
                .bg(if value {
                    rgb(ACCENT)
                } else {
                    rgb(SURFACE_DISABLED)
                })
                .p(px(2.0))
                .flex()
                .items_center()
                .when(value, |this| this.justify_end())
                .child(div().size(px(14.0)).rounded_full().bg(if value {
                    rgb(BG)
                } else {
                    rgb(TEXT)
                })),
        )
}

fn stepper_row(
    cx: &mut Context<MediaToolsView>,
    id: &'static str,
    label: &'static str,
    value: String,
    ratio: f32,
    minus: fn(&mut MediaToolsState),
    plus: fn(&mut MediaToolsState),
) -> gpui::Div {
    div()
        .min_h(px(38.0))
        .flex()
        .items_center()
        .justify_between()
        .gap(px(8.0))
        .border_b_1()
        .border_color(rgb(SURFACE_ALT))
        .child(
            div()
                .w(px(90.0))
                .flex_shrink_0()
                .text_size(px(11.5))
                .text_color(rgb(TEXT_DIM))
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w(px(0.0))
                .flex()
                .items_center()
                .gap(px(6.0))
                .child(
                    div()
                        .w(px(110.0))
                        .h(px(4.0))
                        .rounded_full()
                        .bg(rgb(SURFACE_HOVER))
                        .child(
                            div()
                                .h(px(4.0))
                                .w(px((ratio.clamp(0.0, 1.0) * 110.0).max(2.0)))
                                .rounded_full()
                                .bg(rgb(ACCENT)),
                        ),
                )
                .child(
                    div()
                        .w(px(52.0))
                        .text_size(px(11.5))
                        .text_color(rgb(TEXT))
                        .child(value),
                ),
        )
        .child(
            div()
                .flex()
                .gap(px(4.0))
                .child(tool_button(
                    cx,
                    ElementId::named_usize(id, 0),
                    "−",
                    false,
                    true,
                    minus,
                ))
                .child(tool_button(
                    cx,
                    ElementId::named_usize(id, 1),
                    "+",
                    false,
                    true,
                    plus,
                )),
        )
}

fn rotation_index(rotation: Rotation) -> usize {
    match rotation {
        Rotation::Deg0 => 0,
        Rotation::Deg90 => 1,
        Rotation::Deg180 => 2,
        Rotation::Deg270 => 3,
    }
}

fn crop_index(adjustments: &VideoAdjustments) -> usize {
    [
        CropPreset::None,
        CropPreset::Half,
        CropPreset::Center16x9,
        CropPreset::Center4x3,
        CropPreset::Center21x9,
    ]
    .iter()
    .position(|preset| preset.resolve(adjustments.width, adjustments.height) == adjustments.crop)
    .unwrap_or(0)
}

fn aspect_index(aspect: &Aspect) -> usize {
    match aspect {
        Aspect::Auto => 0,
        Aspect::Wide => 1,
        Aspect::Standard => 2,
        Aspect::Cinematic => 3,
        Aspect::Custom(_, _) => 0,
    }
}

fn color_white(state: &mut MediaToolsState) {
    let _ = state.set_primary_color(Rgba::opaque(255, 255, 255));
}

fn color_yellow(state: &mut MediaToolsState) {
    let _ = state.set_primary_color(Rgba::opaque(255, 235, 90));
}

fn color_cyan(state: &mut MediaToolsState) {
    let _ = state.set_primary_color(Rgba::opaque(120, 220, 255));
}

fn fmt_value(value: f32) -> String {
    format!("{value:.2}")
}

fn shot_label(shot: &Screenshot) -> String {
    match shot.dimensions {
        Some((w, h)) => format!("{} · {w}×{h}", shot.media_name),
        None => format!("{} · unknown", shot.media_name),
    }
}

impl MediaToolsView {
    fn media_info_tab(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mut body = div().px(px(14.0)).pb(px(10.0));
        for (index, section) in self.state.info.sections.iter().enumerate() {
            let focused = self.state.info.focus.section == index;
            let mut header = div()
                .id(ElementId::named_usize("media-tools-section", index))
                .min_h(px(28.0))
                .mt(px(6.0))
                .px(px(6.0))
                .flex()
                .items_center()
                .justify_between()
                .rounded_md()
                .text_size(px(11.5))
                .text_color(rgb(TEXT))
                .bg(if focused {
                    rgb(SURFACE_HOVER)
                } else {
                    rgb(SURFACE)
                })
                .child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(section.id.title()),
                );
            if let Some(reason) = &section.disabled_reason {
                header = header.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(TEXT_DIM))
                        .child(reason.clone()),
                );
                body = body.child(header);
                continue;
            }
            header = header
                .cursor_pointer()
                .hover(|style| style.bg(rgb(SURFACE_ALT)))
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    let _ = this.state.toggle_info_section(index);
                    let _ = this.state.focus_info(index, None);
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(10.0))
                        .text_color(rgb(TEXT_DIM))
                        .child(if section.expanded { "−" } else { "+" }),
                );
            body = body.child(header);
            if section.expanded {
                for (row_index, row) in section.rows.iter().enumerate() {
                    let active = self.state.info.focus
                        == crate::media_info_panel::PanelFocus {
                            section: index,
                            row: Some(row_index),
                        };
                    let label = row.label.clone();
                    let value = row.value.clone();
                    body = body.child(
                        div()
                            .id(ElementId::named_usize(
                                "media-tools-info-row",
                                row_index + index * 64,
                            ))
                            .px(px(12.0))
                            .cursor_pointer()
                            .bg(if active {
                                rgb(SURFACE_HOVER)
                            } else {
                                rgb(SURFACE)
                            })
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                let _ = this.state.focus_info(index, Some(row_index));
                                cx.notify();
                            }))
                            .child(compact_row(label, value)),
                    );
                }
            }
        }
        body.child(div().mt(px(12.0)).child(tool_button(
            cx,
            ElementId::Name("media-tools-copy-info".into()),
            "Copy all information",
            false,
            true,
            |state| state.copy_info(),
        )))
    }

    fn adjustments_tab(&self, cx: &mut Context<Self>) -> gpui::Div {
        let Some(adjustments) = self.state.adjustments.as_ref() else {
            return div().px(px(14.0)).child(empty_note(
                "No video stream — rotation, crop and zoom are unavailable.",
            ));
        };
        let rotation = rotation_index(adjustments.rotation);
        let crop = crop_index(adjustments);
        let aspect = aspect_index(&adjustments.aspect);
        div()
            .px(px(14.0))
            .pb(px(10.0))
            .child(section_label("Geometry"))
            .child(choice_row(
                cx,
                "media-tools-rotation",
                "Rotate",
                &[
                    ("0°", |state| {
                        let _ = state.adjust(AdjustCommand::SetRotation(Rotation::Deg0));
                    }),
                    ("90°", |state| {
                        let _ = state.adjust(AdjustCommand::SetRotation(Rotation::Deg90));
                    }),
                    ("180°", |state| {
                        let _ = state.adjust(AdjustCommand::SetRotation(Rotation::Deg180));
                    }),
                    ("270°", |state| {
                        let _ = state.adjust(AdjustCommand::SetRotation(Rotation::Deg270));
                    }),
                ],
                rotation,
            ))
            .child(choice_row(
                cx,
                "media-tools-crop",
                "Crop",
                &[
                    ("None", |state| {
                        let _ = state.adjust(AdjustCommand::SetCropPreset(CropPreset::None));
                    }),
                    ("Half", |state| {
                        let _ = state.adjust(AdjustCommand::SetCropPreset(CropPreset::Half));
                    }),
                    ("16:9", |state| {
                        let _ = state.adjust(AdjustCommand::SetCropPreset(CropPreset::Center16x9));
                    }),
                    ("4:3", |state| {
                        let _ = state.adjust(AdjustCommand::SetCropPreset(CropPreset::Center4x3));
                    }),
                    ("21:9", |state| {
                        let _ = state.adjust(AdjustCommand::SetCropPreset(CropPreset::Center21x9));
                    }),
                ],
                crop,
            ))
            .child(choice_row(
                cx,
                "media-tools-aspect",
                "Aspect",
                &[
                    ("Auto", |state| {
                        let _ = state.adjust(AdjustCommand::SetAspect(Aspect::Auto));
                    }),
                    ("16:9", |state| {
                        let _ = state.adjust(AdjustCommand::SetAspect(Aspect::Wide));
                    }),
                    ("4:3", |state| {
                        let _ = state.adjust(AdjustCommand::SetAspect(Aspect::Standard));
                    }),
                    ("21:9", |state| {
                        let _ = state.adjust(AdjustCommand::SetAspect(Aspect::Cinematic));
                    }),
                ],
                aspect,
            ))
            .child(toggle_row(
                cx,
                "media-tools-flip-h",
                "Flip horizontally",
                adjustments.flip_h,
                |state| {
                    let _ = state.adjust(AdjustCommand::ToggleFlipH);
                },
            ))
            .child(toggle_row(
                cx,
                "media-tools-flip-v",
                "Flip vertically",
                adjustments.flip_v,
                |state| {
                    let _ = state.adjust(AdjustCommand::ToggleFlipV);
                },
            ))
            .child(section_label("View"))
            .child(stepper_row(
                cx,
                "media-tools-zoom",
                "Zoom",
                fmt_value(adjustments.zoom),
                (adjustments.zoom - ZOOM_MIN) / (ZOOM_MAX - ZOOM_MIN),
                |state| {
                    let _ = state.step_zoom(-ZOOM_STEP);
                },
                |state| {
                    let _ = state.step_zoom(ZOOM_STEP);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-pan-x",
                "Pan X",
                fmt_value(adjustments.pan_x),
                (adjustments.pan_x + 1.0) / 2.0,
                |state| {
                    let _ = state.step_pan(-PAN_STEP, 0.0);
                },
                |state| {
                    let _ = state.step_pan(PAN_STEP, 0.0);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-pan-y",
                "Pan Y",
                fmt_value(adjustments.pan_y),
                (adjustments.pan_y + 1.0) / 2.0,
                |state| {
                    let _ = state.step_pan(0.0, -PAN_STEP);
                },
                |state| {
                    let _ = state.step_pan(0.0, PAN_STEP);
                },
            ))
            .child(section_label("Decoding"))
            .child(toggle_row(
                cx,
                "media-tools-deinterlace",
                "Deinterlace",
                adjustments.deinterlace,
                |state| {
                    let _ = state.adjust(AdjustCommand::ToggleDeinterlace);
                },
            ))
            .child(toggle_row(
                cx,
                "media-tools-hwdec",
                "Hardware decoding",
                adjustments.hwdec,
                |state| {
                    let _ = state.adjust(AdjustCommand::ToggleHwdec);
                },
            ))
            .child(
                div()
                    .mt(px(12.0))
                    .flex()
                    .gap(px(8.0))
                    .child(tool_button(
                        cx,
                        ElementId::Name("media-tools-adjust-apply".into()),
                        "Apply",
                        false,
                        true,
                        |state| {
                            let _ = state.apply_adjustments();
                        },
                    ))
                    .child(tool_button(
                        cx,
                        ElementId::Name("media-tools-adjust-reset".into()),
                        "Reset",
                        false,
                        true,
                        |state| {
                            let _ = state.adjust(AdjustCommand::Reset);
                        },
                    )),
            )
    }

    fn subtitles_tab(&self, cx: &mut Context<Self>) -> gpui::Div {
        let style = &self.state.style;
        div()
            .px(px(14.0))
            .pb(px(10.0))
            .child(section_label("Presets"))
            .child(choice_row(
                cx,
                "media-tools-sub-preset",
                "Preset",
                &[
                    ("Default", |state| {
                        let _ = state.set_subtitle_preset(SubtitlePreset::Default);
                    }),
                    ("Contrast", |state| {
                        let _ = state.set_subtitle_preset(SubtitlePreset::HighContrast);
                    }),
                    ("Large", |state| {
                        let _ = state.set_subtitle_preset(SubtitlePreset::Large);
                    }),
                ],
                active_preset(style),
            ))
            .child(section_label("Appearance"))
            .child(stepper_row(
                cx,
                "media-tools-sub-size",
                "Size",
                fmt_value(style.font_size),
                style.font_size / MAX_FONT_SIZE,
                |state| {
                    let _ = state.step_font_size(-FONT_STEP);
                },
                |state| {
                    let _ = state.step_font_size(FONT_STEP);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-sub-outline",
                "Outline",
                fmt_value(style.outline_width),
                style.outline_width / 20.0,
                |state| {
                    let _ = state.step_outline(-OUTLINE_STEP);
                },
                |state| {
                    let _ = state.step_outline(OUTLINE_STEP);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-sub-shadow",
                "Shadow",
                fmt_value(style.shadow),
                style.shadow / 20.0,
                |state| {
                    let _ = state.step_shadow(-OUTLINE_STEP);
                },
                |state| {
                    let _ = state.step_shadow(OUTLINE_STEP);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-sub-margin",
                "Margin",
                fmt_value(style.margin_percent),
                style.margin_percent / 50.0,
                |state| {
                    let _ = state.step_margin(-MARGIN_STEP);
                },
                |state| {
                    let _ = state.step_margin(MARGIN_STEP);
                },
            ))
            .child(choice_row(
                cx,
                "media-tools-sub-color",
                "Text colour",
                &[
                    ("White", color_white),
                    ("Yellow", color_yellow),
                    ("Cyan", color_cyan),
                ],
                active_color(style),
            ))
            .child(stepper_row(
                cx,
                "media-tools-sub-delay",
                "Delay",
                format!("{:+.1}s", self.state.delay),
                ((self.state.delay - SUBTITLE_DELAY_MIN)
                    / (SUBTITLE_DELAY_MAX - SUBTITLE_DELAY_MIN)) as f32,
                |state| {
                    let _ = state.step_delay(-SUBTITLE_DELAY_STEP);
                },
                |state| {
                    let _ = state.step_delay(SUBTITLE_DELAY_STEP);
                },
            ))
            .child(div().mt(px(12.0)).child(tool_button(
                cx,
                ElementId::Name("media-tools-sub-apply".into()),
                "Apply style",
                false,
                true,
                |state| {
                    let _ = state.apply_subtitle_style();
                },
            )))
    }

    fn audio_tab(&self, cx: &mut Context<Self>) -> gpui::Div {
        let audio = &self.state.audio;
        div()
            .px(px(14.0))
            .pb(px(10.0))
            .child(section_label("Normalization"))
            .child(choice_row(
                cx,
                "media-tools-audio-preset",
                "Preset",
                &[
                    ("Off", |state| {
                        let _ = state.set_audio_preset(AudioPreset::Off);
                    }),
                    ("Normal", |state| {
                        let _ = state.set_audio_preset(AudioPreset::Normal);
                    }),
                    ("Night", |state| {
                        let _ = state.set_audio_preset(AudioPreset::Night);
                    }),
                    ("Boost", |state| {
                        let _ = state.set_audio_preset(AudioPreset::Boost);
                    }),
                ],
                match audio.replay_gain {
                    ReplayGainMode::Off => 0,
                    ReplayGainMode::Track => {
                        if audio.preamp_db < 0.0 {
                            2
                        } else {
                            1
                        }
                    }
                    ReplayGainMode::Album => 3,
                },
            ))
            .child(choice_row(
                cx,
                "media-tools-audio-rg",
                "ReplayGain",
                &[
                    ("Off", |state| {
                        let _ =
                            state.audio_command(AudioCommand::SetReplayGain(ReplayGainMode::Off));
                    }),
                    ("Track", |state| {
                        let _ =
                            state.audio_command(AudioCommand::SetReplayGain(ReplayGainMode::Track));
                    }),
                    ("Album", |state| {
                        let _ =
                            state.audio_command(AudioCommand::SetReplayGain(ReplayGainMode::Album));
                    }),
                ],
                match audio.replay_gain {
                    ReplayGainMode::Off => 0,
                    ReplayGainMode::Track => 1,
                    ReplayGainMode::Album => 2,
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-audio-preamp",
                "Preamp",
                format!("{:+.0} dB", audio.preamp_db),
                (audio.preamp_db + 20.0) / 40.0,
                |state| {
                    let _ = state.step_preamp(-DB_STEP);
                },
                |state| {
                    let _ = state.step_preamp(DB_STEP);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-audio-boost",
                "Boost",
                format!("{:+.0} dB", audio.boost_db),
                audio.boost_db / audio_processing::BOOST_MAX_DB,
                |state| {
                    let _ = state
                        .audio_command(AudioCommand::SetBoostDb(state.audio.boost_db - DB_STEP));
                },
                |state| {
                    let _ = state
                        .audio_command(AudioCommand::SetBoostDb(state.audio.boost_db + DB_STEP));
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-audio-fallback",
                "No tags",
                format!("{:+.0} dB", audio.fallback_db),
                (audio.fallback_db + 20.0) / 32.0,
                |state| {
                    let _ = state.audio_command(AudioCommand::SetFallbackDb(
                        state.audio.fallback_db - DB_STEP,
                    ));
                },
                |state| {
                    let _ = state.audio_command(AudioCommand::SetFallbackDb(
                        state.audio.fallback_db + DB_STEP,
                    ));
                },
            ))
            .child(section_label("Output"))
            .child(choice_row(
                cx,
                "media-tools-audio-channels",
                "Channels",
                &[
                    ("Source", |state| {
                        let _ = state
                            .audio_command(AudioCommand::SetChannels(ChannelPolicy::Passthrough));
                    }),
                    ("Stereo", |state| {
                        let _ =
                            state.audio_command(AudioCommand::SetChannels(ChannelPolicy::Stereo));
                    }),
                    ("Mono", |state| {
                        let _ = state.audio_command(AudioCommand::SetChannels(ChannelPolicy::Mono));
                    }),
                ],
                match audio.channels {
                    ChannelPolicy::Passthrough => 0,
                    ChannelPolicy::Stereo => 1,
                    ChannelPolicy::Mono => 2,
                },
            ))
            .child(choice_row(
                cx,
                "media-tools-audio-rate",
                "Sample rate",
                &[
                    ("Auto", |state| {
                        let _ = state.audio_command(AudioCommand::SetSampleRateHz(0));
                    }),
                    ("48 kHz", |state| {
                        let _ = state.audio_command(AudioCommand::SetSampleRateHz(48_000));
                    }),
                    ("96 kHz", |state| {
                        let _ = state.audio_command(AudioCommand::SetSampleRateHz(96_000));
                    }),
                ],
                match audio.sample_rate {
                    SampleRatePolicy::Auto => 0,
                    SampleRatePolicy::Fixed(48_000) => 1,
                    SampleRatePolicy::Fixed(96_000) => 2,
                    SampleRatePolicy::Fixed(_) => 0,
                },
            ))
            .child(toggle_row(
                cx,
                "media-tools-audio-gapless",
                "Gapless playback",
                audio.gapless,
                |state| {
                    let _ = state.audio_command(AudioCommand::ToggleGapless);
                },
            ))
            .child(stepper_row(
                cx,
                "media-tools-audio-crossfade",
                "Crossfade",
                format!("{:.2}s", audio.crossfade_secs),
                audio.crossfade_secs / audio_processing::MAX_CROSSFADE_SECS,
                |state| {
                    let _ = state.audio_command(AudioCommand::SetCrossfadeSecs(
                        state.audio.crossfade_secs - CROSSFADE_STEP,
                    ));
                },
                |state| {
                    let _ = state.audio_command(AudioCommand::SetCrossfadeSecs(
                        state.audio.crossfade_secs + CROSSFADE_STEP,
                    ));
                },
            ))
            .child(div().mt(px(12.0)).child(tool_button(
                cx,
                ElementId::Name("media-tools-audio-apply".into()),
                "Apply audio",
                false,
                true,
                |state| {
                    let _ = state.apply_audio();
                },
            )))
    }

    fn screenshots_tab(&self, cx: &mut Context<Self>) -> gpui::Div {
        let mut body = div().px(px(14.0)).pb(px(10.0));
        body = body.child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(rgb(TEXT_DIM))
                        .child(format!("{} screenshots", self.state.screenshots.len())),
                )
                .child(tool_button(
                    cx,
                    ElementId::Name("media-tools-gallery-mode".into()),
                    if self.state.grid { "List" } else { "Grid" },
                    false,
                    true,
                    |state| state.toggle_view_mode(),
                )),
        );
        if self.state.screenshots.is_empty() {
            return body.child(empty_note("No screenshots to browse."));
        }
        let mut entries = div().mt(px(8.0));
        if self.state.grid {
            for (row_index, chunk) in self.state.screenshots.chunks(GRID_COLUMNS).enumerate() {
                let mut row = div().flex().gap(px(6.0)).mb(px(6.0));
                for (column, shot) in chunk.iter().enumerate() {
                    let index = row_index * GRID_COLUMNS + column;
                    let active = self.state.selected == Some(index);
                    row = row.child(
                        div()
                            .id(ElementId::named_usize("media-tools-shot", index))
                            .flex_1()
                            .min_w(px(0.0))
                            .h(px(64.0))
                            .px(px(8.0))
                            .rounded_md()
                            .flex()
                            .flex_col()
                            .justify_center()
                            .gap(px(4.0))
                            .bg(if active {
                                rgb(SURFACE_HOVER)
                            } else {
                                rgb(SURFACE_ALT)
                            })
                            .border_1()
                            .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                            .cursor_pointer()
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                let _ = this.state.select_screenshot(index);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_ellipsis()
                                    .text_color(rgb(TEXT))
                                    .child(shot.media_name.clone()),
                            )
                            .child(div().text_size(px(10.0)).text_color(rgb(TEXT_DIM)).child(
                                match shot.dimensions {
                                    Some((w, h)) => format!("{w}×{h}"),
                                    None => "unknown".into(),
                                },
                            )),
                    );
                }
                entries = entries.child(row);
            }
        } else {
            for (index, shot) in self.state.screenshots.iter().enumerate() {
                let active = self.state.selected == Some(index);
                entries = entries.child(
                    div()
                        .id(ElementId::named_usize("media-tools-shot-row", index))
                        .px(px(8.0))
                        .rounded_md()
                        .bg(if active {
                            rgb(SURFACE_HOVER)
                        } else {
                            rgb(SURFACE)
                        })
                        .cursor_pointer()
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            let _ = this.state.select_screenshot(index);
                            cx.notify();
                        }))
                        .child(compact_row(
                            shot_label(shot),
                            format!("{} KB", shot.size / 1024),
                        )),
                );
            }
        }
        let delete_label = if self.state.delete_armed {
            "Confirm delete"
        } else {
            "Delete to trash"
        };
        let has_selection = self.state.selected_path().is_some();
        body.child(entries).child(
            div()
                .mt(px(12.0))
                .flex()
                .gap(px(6.0))
                .child(tool_button(
                    cx,
                    ElementId::Name("media-tools-shot-open".into()),
                    "Open",
                    false,
                    has_selection,
                    |state| {
                        let _ = state.open_screenshot();
                    },
                ))
                .child(tool_button(
                    cx,
                    ElementId::Name("media-tools-shot-reveal".into()),
                    "Reveal",
                    false,
                    has_selection,
                    |state| {
                        let _ = state.reveal_screenshot();
                    },
                ))
                .child(tool_button(
                    cx,
                    ElementId::Name("media-tools-shot-delete".into()),
                    delete_label,
                    self.state.delete_armed,
                    has_selection,
                    |state| {
                        let _ = state.delete_screenshot();
                    },
                )),
        )
    }
}

fn active_preset(style: &SubtitleStyle) -> usize {
    if style.font_size > 50.0 {
        2
    } else if style.bold || style.outline_width > 2.0 {
        1
    } else {
        0
    }
}

fn active_color(style: &SubtitleStyle) -> usize {
    let color = style.primary_color;
    if color == Rgba::opaque(255, 235, 90) {
        1
    } else if color == Rgba::opaque(120, 220, 255) {
        2
    } else {
        0
    }
}

impl Render for MediaToolsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let tab = self.state.tab();
        div()
            .occlude()
            .w(px(620.0))
            .max_h(relative(0.88))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .font_family("Geist")
            .text_color(rgb(TEXT))
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                if this.state.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(14.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Media tools"),
                    )
                    .child(tool_button(
                        cx,
                        ElementId::Name("media-tools-close".into()),
                        "Close",
                        false,
                        true,
                        |state| state.close(),
                    )),
            )
            .child(
                div()
                    .id("media-tools-tabs")
                    .flex()
                    .gap(px(4.0))
                    .px(px(10.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .children(MediaToolsTab::ALL.into_iter().enumerate().map(|(index, item)| {
                        tool_button(
                            cx,
                            ElementId::named_usize("media-tools-tab", index),
                            item.label(),
                            tab == item,
                            true,
                            move |state| {
                                let _ = state.select_tab(index);
                            },
                        )
                    })),
            )
            .child(
                div()
                    .id("media-tools-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .child(match tab {
                        MediaToolsTab::MediaInfo => self.media_info_tab(cx).into_any_element(),
                        MediaToolsTab::Adjustments => self.adjustments_tab(cx).into_any_element(),
                        MediaToolsTab::Subtitles => self.subtitles_tab(cx).into_any_element(),
                        MediaToolsTab::Audio => self.audio_tab(cx).into_any_element(),
                        MediaToolsTab::Screenshots => self.screenshots_tab(cx).into_any_element(),
                    }),
            )
            .child(
                div()
                    .px(px(14.0))
                    .py(px(9.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("Tab/←→ switch · ↑↓ move · Enter apply · +/- step · Ctrl+C copy info · Esc close"),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::media_info_panel::PanelFocus;
    use crate::probe::{ChapterInfo, TrackInfo};
    use crate::screenshot_gallery::Stamp;
    use crate::subtitle_style::Preset as SubtitlePreset;
    use crate::video_adjust::{Crop, ZOOM_MAX};
    use std::time::SystemTime;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn info() -> MediaInfo {
        MediaInfo {
            title: Some("Sample".into()),
            duration: 125.0,
            width: 1920,
            height: 1080,
            fps: 30.0,
            video_codec: "hevc".into(),
            has_video: true,
            has_audio: true,
            audio_tracks: vec![TrackInfo {
                index: 1,
                codec: "aac".into(),
                language: Some("eng".into()),
                title: None,
            }],
            subtitle_tracks: vec![],
            chapters: vec![ChapterInfo {
                id: Some(1),
                start: 0.0,
                end: 10.0,
                title: Some("Intro".into()),
            }],
            ..MediaInfo::default()
        }
    }

    fn shot(name: &str) -> Screenshot {
        Screenshot {
            path: PathBuf::from(format!("C:/shots/{name}.png")),
            media_name: name.to_owned(),
            stamp: Some(Stamp {
                date: crate::screenshot_gallery::GalleryDate {
                    year: 2026,
                    month: 3,
                    day: 5,
                },
                hour: 12,
                minute: 30,
                second: 0,
            }),
            captured_at: SystemTime::UNIX_EPOCH,
            size: 2_048,
            modified: SystemTime::UNIX_EPOCH,
            dimensions: Some((1920, 1080)),
        }
    }

    fn rich_view() -> MediaToolsState {
        let mut state = MediaToolsState::new();
        state.set_media_info(
            &info(),
            Some(Path::new("C:/media/sample.mkv")),
            &MediaDetails::default(),
        );
        state.set_adjustments(Some(VideoAdjustments::new(1920, 1080)));
        state.set_audio(AudioProcessing::default());
        state.set_gallery_root("C:/shots");
        state.set_screenshots(vec![shot("a"), shot("b")]);
        state
    }

    #[test]
    fn every_tab_emits_its_own_event() {
        let mut state = rich_view();
        assert_eq!(state.tab(), MediaToolsTab::MediaInfo);
        state.copy_info();
        assert!(matches!(
            state.events().as_slice(),
            [MediaToolsEvent::CopyInfo(_)]
        ));

        assert!(state.set_tab(MediaToolsTab::Adjustments));
        assert!(state.adjust(AdjustCommand::RotateCW));
        assert!(matches!(
            state.events().as_slice(),
            [MediaToolsEvent::ApplyAdjustments(options)]
                if options.iter().any(|(key, value)| key == "video-rotate" && value == "90")
        ));

        assert!(state.set_tab(MediaToolsTab::Subtitles));
        assert!(state.step_delay(SUBTITLE_DELAY_STEP));
        assert!(matches!(
            state.events().as_slice(),
            [MediaToolsEvent::SetSubtitleDelay(value)] if *value == SUBTITLE_DELAY_STEP
        ));

        assert!(state.set_tab(MediaToolsTab::Audio));
        assert!(state.set_audio_preset(AudioPreset::Night));
        assert!(matches!(
            state.events().as_slice(),
            [MediaToolsEvent::ApplyAudio(_)]
        ));

        assert!(state.set_tab(MediaToolsTab::Screenshots));
        assert!(state.open_screenshot());
        assert!(state.reveal_screenshot());
        state.close();
        assert!(matches!(
            state.events().as_slice(),
            [
                MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Open(_)),
                MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Reveal(_)),
                MediaToolsEvent::Close,
            ]
        ));
    }

    #[test]
    fn keyboard_switches_tabs_and_navigates_rows() {
        let mut state = rich_view();
        assert_eq!(state.tab(), MediaToolsTab::MediaInfo);
        assert!(state.handle_key(&key("tab")));
        assert_eq!(state.tab(), MediaToolsTab::Adjustments);
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.tab(), MediaToolsTab::MediaInfo);
        assert!(state.handle_key(&key("ctrl-right")));
        assert_eq!(state.tab(), MediaToolsTab::Adjustments);
        assert!(state.handle_key(&key("down")));
        assert_eq!(state.focused_row(), 1);
        assert!(state.handle_key(&key("home")));
        assert_eq!(state.focused_row(), 0);
        assert!(!state.handle_key(&key("up")));
        assert!(state.handle_key(&key("end")));
        assert_eq!(state.focused_row(), 10);
        assert!(!state.handle_key(&key("down")));

        assert!(state.set_tab(MediaToolsTab::Screenshots));
        assert_eq!(state.selected_screenshot(), Some(0));
        assert!(state.handle_key(&key("down")));
        assert_eq!(state.selected_screenshot(), Some(1));
        assert!(
            !state.handle_key(&key("right")),
            "already at the last entry"
        );
        assert_eq!(state.selected_screenshot(), Some(1));
        assert!(state.handle_key(&key("g")));
        assert!(!state.is_grid());
        assert!(state.handle_key(&key("enter")));
        assert!(matches!(
            state.events()[0],
            MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Open(_))
        ));
    }

    #[test]
    fn adjustment_values_clamp_and_invalid_commands_emit_nothing() {
        let mut state = rich_view();
        assert!(state.step_zoom(100.0));
        let events = state.events();
        let MediaToolsEvent::ApplyAdjustments(options) = &events[0] else {
            panic!("expected adjustment options");
        };
        let zoom = options
            .iter()
            .find(|(key, _)| key == "video-zoom")
            .map(|(_, value)| value.as_str())
            .unwrap();
        assert_eq!(zoom, format!("{ZOOM_MAX:.3}"));
        assert_eq!(state.adjustments().unwrap().zoom, ZOOM_MAX);

        assert!(state.step_pan(-10.0, 10.0));
        assert_eq!(state.events().len(), 1, "one pan event");
        assert_eq!(state.adjustments().unwrap().pan_x, -1.0);
        assert_eq!(state.adjustments().unwrap().pan_y, 1.0);
        assert!(!state.adjust(AdjustCommand::SetCrop(Crop {
            x: 1,
            y: 0,
            w: 100,
            h: 100
        })));
        assert!(!state.adjust(AdjustCommand::SetZoom(f32::NAN)));
        assert!(state.events().is_empty(), "invalid commands emit nothing");
    }

    #[test]
    fn subtitle_values_and_delay_are_bounded() {
        let mut state = rich_view();
        for _ in 0..200 {
            let _ = state.step_font_size(FONT_STEP);
            let _ = state.step_outline(OUTLINE_STEP);
            let _ = state.step_delay(SUBTITLE_DELAY_STEP);
        }
        assert_eq!(state.subtitle_style().font_size, 200.0);
        assert_eq!(state.subtitle_style().outline_width, 20.0);
        assert_eq!(state.subtitle_delay(), SUBTITLE_DELAY_MAX);
        let events = state.events();
        assert!(events.iter().all(|event| matches!(
            event,
            MediaToolsEvent::ApplySubtitleStyle(_) | MediaToolsEvent::SetSubtitleDelay(_)
        )));
        state.set_subtitle_delay(f64::NAN);
        assert_eq!(state.subtitle_delay(), 0.0);
        for _ in 0..300 {
            let _ = state.step_delay(-SUBTITLE_DELAY_STEP);
        }
        assert_eq!(state.subtitle_delay(), SUBTITLE_DELAY_MIN);
        assert!(!state.step_delay(-SUBTITLE_DELAY_STEP));
        assert!(state.set_subtitle_preset(SubtitlePreset::Large));
        assert!(matches!(
            state.events().last(),
            Some(MediaToolsEvent::ApplySubtitleStyle(style)) if style.font_size == 64.0
        ));
    }

    #[test]
    fn audio_values_clamp_through_commands() {
        let mut state = rich_view();
        assert!(state.step_preamp(100.0));
        assert_eq!(state.audio().preamp_db, audio_processing::PREAMP_MAX_DB);
        assert!(state.audio_command(AudioCommand::SetBoostDb(99.0)));
        assert_eq!(state.audio().boost_db, audio_processing::BOOST_MAX_DB);
        assert!(state.audio_command(AudioCommand::SetCrossfadeSecs(99.0)));
        assert_eq!(
            state.audio().crossfade_secs,
            audio_processing::MAX_CROSSFADE_SECS
        );
        assert!(!state.audio_command(AudioCommand::SetPreampDb(f32::NAN)));
        let events = state.events();
        assert_eq!(events.len(), 3);
        assert!(events
            .iter()
            .all(|event| matches!(event, MediaToolsEvent::ApplyAudio(_))));
    }

    #[test]
    fn empty_and_disabled_states_emit_no_action_events() {
        let mut state = MediaToolsState::new();
        assert!(!state.toggle_info_section(2));
        assert!(!state.focus_info(2, None));
        assert_eq!(
            state.info().focus,
            PanelFocus {
                section: 0,
                row: None
            }
        );
        assert!(!state.adjust(AdjustCommand::RotateCW));
        assert!(!state.apply_adjustments());
        assert!(!state.step_zoom(1.0));
        assert!(state.apply_subtitle_style(), "style is always editable");
        assert!(state.step_delay(1.0), "delay is always editable");
        assert!(state.apply_audio());
        assert!(!state.open_screenshot());
        assert!(!state.reveal_screenshot());
        assert!(!state.delete_screenshot());
        assert!(matches!(
            state.events().as_slice(),
            [
                MediaToolsEvent::ApplySubtitleStyle(_),
                MediaToolsEvent::SetSubtitleDelay(_),
                MediaToolsEvent::ApplyAudio(_)
            ]
        ));

        // Navigation still works on the default info panel; Enter copies the
        // focused header rather than applying a missing adjustment or plan.
        assert!(state.handle_key(&key("down")));
        assert_eq!(
            state.info().focus,
            PanelFocus {
                section: 0,
                row: Some(0)
            }
        );
        assert!(state.handle_key(&key("enter")));
        assert!(matches!(
            state.events().as_slice(),
            [MediaToolsEvent::CopyInfo(text)] if text.contains("Source:")
        ));
    }

    #[test]
    fn copy_bundle_event_carries_every_section() {
        let mut state = rich_view();
        state.copy_info();
        let events = state.events();
        let MediaToolsEvent::CopyInfo(text) = &events[0] else {
            panic!("expected copied information");
        };
        assert!(text.starts_with("Nova Player media info\n"));
        for title in [
            "File\n",
            "Container\n",
            "Video\n",
            "Audio\n",
            "Subtitles\n",
            "Chapters\n",
        ] {
            assert!(text.contains(title), "missing {title:?}");
        }
        assert!(text.contains("Title: Sample"));
        assert!(!text.chars().any(|ch| ch.is_control() && ch != '\n'));
    }

    #[test]
    fn screenshot_plans_are_confirmed_and_never_executed() {
        let mut state = rich_view();
        assert!(state.delete_screenshot(), "first press arms confirmation");
        assert!(state.delete_armed());
        assert!(state.events().is_empty(), "arming is not a delete event");
        assert!(state.delete_screenshot());
        assert!(!state.delete_armed());
        let events = state.events();
        let MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Delete(plan)) = &events[0] else {
            panic!("expected a delete plan");
        };
        assert_eq!(plan.trash, PathBuf::from("C:/shots/.nova-trash"));
        assert_eq!(plan.moves.len(), 1);
        assert_eq!(plan.moves[0].from, PathBuf::from("C:/shots/a.png"));
        assert_eq!(
            plan.moves[0].to,
            PathBuf::from("C:/shots/.nova-trash/a.png")
        );
        assert!(
            !plan.moves[0].to.exists(),
            "planning must not touch the file system"
        );

        state.set_gallery_root("C:/elsewhere");
        assert!(!state.open_screenshot());
        state.set_gallery_root("C:/shots");
        assert!(state.select_screenshot(1));
        assert!(!state.delete_armed(), "selection disarms confirmation");
        assert!(state.open_screenshot());
        assert!(matches!(
            state.events()[0],
            MediaToolsEvent::ScreenshotAction(ScreenshotPlan::Open(OpenPlan { ref path }))
                if path == &PathBuf::from("C:/shots/b.png")
        ));
    }

    #[test]
    fn escaping_cancels_confirmation_before_closing() {
        let mut state = rich_view();
        assert!(state.set_tab(MediaToolsTab::Screenshots));
        assert!(state.handle_key(&key("delete")));
        assert!(state.delete_armed());
        assert!(state.handle_key(&key("escape")));
        assert!(!state.delete_armed());
        assert!(state.events().is_empty());
        assert!(state.handle_key(&key("escape")));
        assert_eq!(state.events(), vec![MediaToolsEvent::Close]);
    }
}
