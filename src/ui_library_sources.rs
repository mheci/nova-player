//! Host-driven GPUI library source manager.
//!
//! The view owns only presentation, navigation, drafts and an in-memory
//! [`SourceList`]. Every durable effect is reported as a [`SourceEvent`] for the
//! host to perform: this module never touches the filesystem, the database,
//! settings or the scanner. Validation reuses [`SourceList`] so the rules for
//! absolute/UNC paths, duplicates, patterns and languages have a single home.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{div, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window};

use crate::library_sources::{ScanMode, SourceDraft, SourceEntry, SourceList};
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const PAGE: isize = 6;
const FIELD_COUNT: usize = 5;

/// Effects the host must carry out. The view never performs them itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SourceEvent {
    /// A new source was committed; the host persists this folder.
    Add {
        path: PathBuf,
    },
    /// An existing source was committed with the edited draft.
    Edit {
        id: i64,
        draft: SourceDraft,
    },
    /// Soft removal: hide the source, flag its items missing, never delete them.
    Remove(i64),
    SetEnabled {
        id: i64,
        enabled: bool,
    },
    Scan(i64),
    ScanAll,
    /// Ask the host to open the system folder picker and fill the form.
    Browse,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormTarget {
    Add,
    Edit(i64),
}

struct Form {
    target: FormTarget,
    field: usize,
    path: TextEditState,
    name: TextEditState,
    include: TextEditState,
    exclude: TextEditState,
    language: TextEditState,
    mode: ScanMode,
    enabled: bool,
}

impl Form {
    fn new(target: FormTarget, path: &Path, entry: Option<&SourceEntry>) -> Self {
        let field = |placeholder: &'static str, text: &str| {
            let mut state = TextEditState::with_limits(
                placeholder,
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            );
            state.set_text(text);
            state
        };
        let name = entry.map(|entry| entry.name.clone()).unwrap_or_else(|| {
            path.file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned())
        });
        Self {
            target,
            field: 0,
            path: field("Folder path", &path.to_string_lossy()),
            name: field("Source name", &name),
            include: field(
                "Include patterns, comma separated",
                &join_patterns(entry.map(|e| &e.include)),
            ),
            exclude: field(
                "Exclude patterns, comma separated",
                &join_patterns(entry.map(|e| &e.exclude)),
            ),
            language: field(
                "Preferred language tag",
                entry.and_then(|e| e.language.as_deref()).unwrap_or(""),
            ),
            mode: entry.map(|e| e.mode).unwrap_or_default(),
            enabled: entry.map(|e| e.enabled).unwrap_or(true),
        }
    }

    fn text_field(&self, index: usize) -> &TextEditState {
        match index {
            0 => &self.path,
            1 => &self.name,
            2 => &self.include,
            3 => &self.exclude,
            _ => &self.language,
        }
    }

    fn text_field_mut(&mut self, index: usize) -> &mut TextEditState {
        match index {
            0 => &mut self.path,
            1 => &mut self.name,
            2 => &mut self.include,
            3 => &mut self.exclude,
            _ => &mut self.language,
        }
    }

    fn draft(&self) -> SourceDraft {
        SourceDraft {
            path: PathBuf::from(self.path.text()),
            name: self.name.text().to_owned(),
            enabled: self.enabled,
            mode: self.mode,
            include: split_patterns(self.include.text()),
            exclude: split_patterns(self.exclude.text()),
            language: {
                let tag = self.language.text().trim();
                (!tag.is_empty()).then(|| tag.to_owned())
            },
        }
    }
}

fn join_patterns(patterns: Option<&Vec<String>>) -> String {
    patterns
        .map(|patterns| patterns.join(", "))
        .unwrap_or_default()
}

fn split_patterns(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|pattern| !pattern.is_empty())
        .map(str::to_owned)
        .collect()
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct ScanState {
    last_scan: Option<i64>,
    missing: bool,
}

/// GPUI shell around an in-memory source list.
pub struct SourceListView {
    list: SourceList,
    scan: BTreeMap<i64, ScanState>,
    events: Vec<SourceEvent>,
    focus: usize,
    form: Option<Form>,
    error: Option<String>,
}

impl Default for SourceListView {
    fn default() -> Self {
        Self::new()
    }
}

impl SourceListView {
    pub fn new() -> Self {
        Self {
            list: SourceList::new(),
            scan: BTreeMap::new(),
            events: Vec::new(),
            focus: 0,
            form: None,
            error: None,
        }
    }

    /// Seed the view from persisted folder paths. Invalid seeds are ignored.
    pub fn with_sources(paths: impl IntoIterator<Item = PathBuf>) -> Self {
        let mut view = Self::new();
        for path in paths {
            let name = path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.to_string_lossy().into_owned());
            let _ = view.list.add(SourceDraft {
                path,
                name,
                ..SourceDraft::default()
            });
        }
        view
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<SourceEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn sources(&self) -> &SourceList {
        &self.list
    }

    pub fn is_empty(&self) -> bool {
        self.list.is_empty()
    }

    fn visible_ids(&self) -> Vec<i64> {
        self.list.visible().iter().map(|entry| entry.id).collect()
    }

    pub fn focused_id(&self) -> Option<i64> {
        self.visible_ids().get(self.focus).copied()
    }

    /// `Some(id)` while editing an existing source.
    pub fn form_source(&self) -> Option<i64> {
        match self.form.as_ref().map(|form| form.target) {
            Some(FormTarget::Edit(id)) => Some(id),
            _ => None,
        }
    }

    pub fn is_adding(&self) -> bool {
        self.form
            .as_ref()
            .is_some_and(|form| form.target == FormTarget::Add)
    }

    /// Current inline validation message, if any.
    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Label describing runtime scan state; fed by the host, never inferred.
    fn status_text(&self, id: i64) -> String {
        let state = self.scan.get(&id).copied().unwrap_or_default();
        let mut parts = Vec::new();
        if state.missing {
            parts.push("MISSING".to_owned());
        }
        parts.push(match state.last_scan {
            Some(secs) => format!("Scanned {}", utc_date(secs)),
            None => "Never scanned".to_owned(),
        });
        parts.join("  ")
    }

    fn empty_text() -> &'static str {
        "No library sources yet. Add a folder to begin scanning."
    }

    // ---- host hooks ----------------------------------------------------------

    /// Open a blank add form. The host's folder picker can fill it with
    /// [`Self::set_add_path`]; a path can also be typed or pasted directly.
    pub fn request_add(&mut self) {
        self.form = Some(Form::new(FormTarget::Add, Path::new(""), None));
        self.error = None;
    }

    /// Host hook for a folder chosen by the host's picker. Opens the add form
    /// when needed and fills the path and default name.
    pub fn set_add_path(&mut self, path: &Path) {
        if !self.is_adding() {
            self.request_add();
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let form = self.form.as_mut().expect("add form open");
        form.path.set_text(&path.to_string_lossy());
        form.name.set_text(&name);
        self.refresh_error();
    }

    /// Convenience host hook: stage a source from a folder the host picked.
    pub fn add_folder(&mut self, path: impl Into<PathBuf>) {
        self.set_add_path(&path.into());
    }

    /// Fill the open add or edit form with a folder chosen by the host.
    pub fn set_form_path(&mut self, path: &Path) {
        if self.form.is_none() {
            self.request_add();
        }
        let name = path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned())
            .unwrap_or_else(|| path.to_string_lossy().into_owned());
        let form = self.form.as_mut().expect("form open");
        form.path.set_text(&path.to_string_lossy());
        if form.name.text().trim().is_empty() {
            form.name.set_text(&name);
        }
        self.refresh_error();
    }

    /// Open the edit form for a visible source.
    pub fn edit(&mut self, id: i64) -> bool {
        let Some(entry) = self.list.get(id) else {
            return false;
        };
        let form = Form::new(FormTarget::Edit(id), &entry.path, Some(entry));
        self.form = Some(form);
        self.error = None;
        true
    }

    /// Cancel the open form, or close the panel when no form is open.
    pub fn cancel(&mut self) {
        self.form = None;
        self.error = None;
    }

    /// Validate and commit the open form. Invalid input stays open with an
    /// inline error and emits no event.
    pub fn commit(&mut self) -> bool {
        let Some(form) = self.form.as_ref() else {
            return false;
        };
        let target = form.target;
        let draft = form.draft();
        if let Err(message) = self.validate(&draft, target) {
            self.error = Some(message);
            return false;
        }
        match target {
            FormTarget::Add => {
                let id = self.list.add(draft).expect("validated above");
                self.focus = self
                    .visible_ids()
                    .iter()
                    .position(|&visible| visible == id)
                    .unwrap_or(0);
                let path = self.list.get(id).expect("just added").path.clone();
                self.events.push(SourceEvent::Add { path });
            }
            FormTarget::Edit(id) => {
                self.list.edit(id, draft.clone()).expect("validated above");
                self.events.push(SourceEvent::Edit { id, draft });
            }
        }
        self.form = None;
        self.error = None;
        true
    }

    /// Soft remove: the entry and id survive, scans stop, items go missing.
    pub fn remove(&mut self, id: i64) -> bool {
        if self.form_source() == Some(id) {
            self.cancel();
        }
        if !self.list.remove(id) {
            return false;
        }
        self.clamp_focus();
        self.events.push(SourceEvent::Remove(id));
        true
    }

    pub fn set_enabled(&mut self, id: i64, enabled: bool) -> bool {
        if self.list.is_hidden(id)
            || self
                .list
                .get(id)
                .is_none_or(|entry| entry.enabled == enabled)
        {
            return false;
        }
        if self.list.set_enabled(id, enabled).is_err() {
            return false;
        }
        self.events.push(SourceEvent::SetEnabled { id, enabled });
        true
    }

    pub fn scan(&mut self, id: i64) -> bool {
        if self.list.is_hidden(id) || self.list.get(id).is_none() {
            return false;
        }
        self.events.push(SourceEvent::Scan(id));
        true
    }

    pub fn scan_all(&mut self) {
        self.events.push(SourceEvent::ScanAll);
    }

    /// Host hook for a completed scan. Runtime state is display-only here.
    pub fn update_scan_state(&mut self, id: i64, last_scan: Option<i64>, missing: bool) -> bool {
        if self.list.get(id).is_none() {
            return false;
        }
        self.scan.insert(id, ScanState { last_scan, missing });
        true
    }

    pub fn close(&mut self) {
        if self.form.is_some() {
            self.cancel();
        } else {
            self.events.push(SourceEvent::Close);
        }
    }

    // ---- validation and navigation ------------------------------------------

    /// Validate against a clone of the list: `SourceList` owns every rule and
    /// nothing is committed until the form is confirmed.
    fn validate(&self, draft: &SourceDraft, target: FormTarget) -> std::result::Result<(), String> {
        let mut probe = self.list.clone();
        let result = match target {
            FormTarget::Add => probe.add(draft.clone()).map(|_| ()),
            FormTarget::Edit(id) => probe.edit(id, draft.clone()),
        };
        result.map_err(|error| error.to_string())
    }

    fn refresh_error(&mut self) {
        self.error = match self.form.as_ref() {
            Some(form) => self.validate(&form.draft(), form.target).err(),
            None => None,
        };
    }

    fn clamp_focus(&mut self) {
        let len = self.list.len();
        if len == 0 {
            self.focus = 0;
        } else if self.focus >= len {
            self.focus = len - 1;
        }
    }

    fn move_focus(&mut self, step: isize) {
        let len = self.list.len();
        if len == 0 {
            self.focus = 0;
            return;
        }
        self.focus = (self.focus as isize + step).rem_euclid(len as isize) as usize;
    }

    /// `true` means the view consumed the key and the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if self.form.is_some() {
            return self.handle_form_key(keystroke);
        }
        let key = keystroke.key.as_str();
        match key {
            "up" => self.move_focus(-1),
            "down" => self.move_focus(1),
            "pageup" => self.move_focus(-PAGE),
            "pagedown" => self.move_focus(PAGE),
            "home" => self.focus = 0,
            "end" => self.focus = self.list.len().saturating_sub(1),
            "enter" | "return" => {
                if let Some(id) = self.focused_id() {
                    self.edit(id);
                }
            }
            "space" => {
                if let Some(id) = self.focused_id() {
                    let enabled = self.list.get(id).is_none_or(|entry| !entry.enabled);
                    self.set_enabled(id, enabled);
                }
            }
            "delete" | "backspace" => {
                if let Some(id) = self.focused_id() {
                    self.remove(id);
                }
            }
            "a" => self.request_add(),
            "s" | "S" if keystroke.modifiers.shift => self.scan_all(),
            "s" => {
                if let Some(id) = self.focused_id() {
                    self.scan(id);
                }
            }
            "escape" | "esc" => self.close(),
            _ => return false,
        }
        true
    }

    fn handle_form_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        match key {
            "escape" | "esc" => self.cancel(),
            "enter" | "return" => {
                self.commit();
            }
            "tab" => {
                let form = self.form.as_mut().expect("form open");
                form.field = (form.field
                    + if keystroke.modifiers.shift {
                        FIELD_COUNT - 1
                    } else {
                        1
                    })
                    % FIELD_COUNT;
            }
            "up" | "down" => {
                let form = self.form.as_mut().expect("form open");
                if key == "up" {
                    form.field = (form.field + FIELD_COUNT - 1) % FIELD_COUNT;
                } else {
                    form.field = (form.field + 1) % FIELD_COUNT;
                }
            }
            _ => {
                let edit = text_edit::key_edit(
                    &typed_key(keystroke),
                    keystroke.modifiers.control,
                    keystroke.modifiers.shift,
                );
                if edit == KeyEdit::None
                    || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
                {
                    return false;
                }
                let index = self.form.as_ref().expect("form open").field;
                self.form
                    .as_mut()
                    .expect("form open")
                    .text_field_mut(index)
                    .apply(edit, "");
                self.refresh_error();
            }
        }
        true
    }

    // ---- render helpers ------------------------------------------------------

    fn header(&self, cx: &Context<Self>) -> gpui::Div {
        let count = self.list.len();
        div()
            .px(px(14.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Library sources"),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(format!(
                                "{count} source{}",
                                if count == 1 { "" } else { "s" }
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(button(
                        "sources-add".into(),
                        "Add folder",
                        true,
                        cx,
                        |this| this.request_add(),
                    ))
                    .child(button(
                        "sources-scan-all".into(),
                        "Scan all",
                        false,
                        cx,
                        |this| this.scan_all(),
                    )),
            )
    }

    fn error_banner(&self) -> gpui::Div {
        div()
            .mx(px(12.0))
            .mt(px(8.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(rgb(DANGER))
            .text_size(px(11.0))
            .text_color(rgb(DANGER))
            .child(self.error.clone().unwrap_or_default())
    }

    fn form_panel(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut panel = div()
            .id("source-form")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .px(px(14.0))
            .py(px(10.0))
            .flex()
            .flex_col()
            .gap(px(8.0));
        if let Some(message) = &self.error {
            panel = panel.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(DANGER))
                    .child(message.clone()),
            );
        }
        let form = self.form.as_ref().expect("form open");
        let labels = [
            "Folder path",
            "Name",
            "Include (*.mkv, *.mp4)",
            "Exclude (*sample*)",
            "Language (en-US)",
        ];
        for (index, label) in labels.iter().enumerate() {
            let active = form.field == index;
            let text = form.text_field(index).text();
            let cursor = form.text_field(index).cursor();
            let display = if active {
                format!("{}|{}", &text[..cursor], &text[cursor..])
            } else if text.is_empty() {
                "—".to_owned()
            } else {
                text.to_owned()
            };
            panel = panel.child(
                div()
                    .id(ElementId::Name(format!("source-field-{index}").into()))
                    .flex()
                    .flex_col()
                    .gap(px(3.0))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(if active {
                                rgb(ACCENT_TEXT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .child(label.to_string()),
                    )
                    .child(
                        div()
                            .id(ElementId::Name(
                                format!("source-field-input-{index}").into(),
                            ))
                            .h(px(28.0))
                            .px(px(8.0))
                            .rounded_md()
                            .bg(rgb(SURFACE_ALT))
                            .border_1()
                            .border_color(if active {
                                rgb(if self.error.is_some() { DANGER } else { ACCENT })
                            } else {
                                rgb(BORDER)
                            })
                            .flex()
                            .items_center()
                            .cursor_text()
                            .child(
                                div()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_size(px(11.5))
                                    .text_color(rgb(TEXT))
                                    .child(display),
                            )
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.form.as_mut().expect("form open").field = index;
                                cx.notify();
                            })),
                    ),
            );
            if index == 0 {
                panel = panel.child(button(
                    "source-browse".to_owned(),
                    "Browse for folder...",
                    false,
                    cx,
                    |this| this.events.push(SourceEvent::Browse),
                ));
            }
        }
        panel = panel.child(
            div()
                .pt(px(4.0))
                .text_size(px(10.0))
                .text_color(rgb(TEXT_DIM))
                .child("Tab to change field  ·  Enter to save  ·  Esc to cancel"),
        );
        panel
    }

    fn list_panel(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut list = div()
            .id("source-rows")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .px(px(12.0))
            .py(px(8.0));
        if self.is_empty() {
            list = list.child(
                div()
                    .py(px(28.0))
                    .text_align(gpui::TextAlign::Center)
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(Self::empty_text()),
            );
        }
        let focused = self.focused_id();
        for (index, entry) in self.list.visible().iter().enumerate() {
            let id = entry.id;
            let status = self.status_text(id);
            let enabled = entry.enabled;
            list = list.child(
                div()
                    .id(ElementId::Name(format!("source-row-{id}").into()))
                    .min_h(px(58.0))
                    .mb(px(4.0))
                    .px(px(10.0))
                    .py(px(7.0))
                    .rounded_md()
                    .bg(if focused == Some(id) {
                        rgb(SURFACE_ALT)
                    } else {
                        rgb(SURFACE)
                    })
                    .border_1()
                    .border_color(if focused == Some(id) {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(BORDER)
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_ALT)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.focus = index;
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .justify_between()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(0.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(if enabled {
                                                rgb(TEXT)
                                            } else {
                                                rgb(TEXT_DIM)
                                            })
                                            .child(entry.name.clone()),
                                    )
                                    .child(
                                        div()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_size(px(10.0))
                                            .text_color(rgb(TEXT_DIM))
                                            .child(entry.path.to_string_lossy().into_owned()),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(10.0))
                                            .text_color(if entry.missing {
                                                rgb(DANGER)
                                            } else {
                                                rgb(TEXT_DIM)
                                            })
                                            .child(status),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .child(toggle(id, enabled, cx))
                                    .child(button(
                                        format!("source-edit-{id}"),
                                        "Edit",
                                        false,
                                        cx,
                                        move |this| {
                                            this.edit(id);
                                        },
                                    ))
                                    .child(button(
                                        format!("source-scan-{id}"),
                                        "Scan",
                                        false,
                                        cx,
                                        move |this| {
                                            this.scan(id);
                                        },
                                    ))
                                    .child(button(
                                        format!("source-remove-{id}"),
                                        "Remove",
                                        false,
                                        cx,
                                        move |this| {
                                            this.remove(id);
                                        },
                                    )),
                            ),
                    ),
            );
        }
        list
    }

    fn footer(&self, cx: &Context<Self>) -> gpui::Div {
        div()
            .px(px(14.0))
            .py(px(9.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("↑↓ move  ·  Enter edit  ·  Space enable  ·  Del remove  ·  A add  ·  S scan  ·  Shift+S scan all"),
            )
            .child(button("sources-close".into(), "Close", false, cx, |this| {
                this.close();
            }))
    }
}

impl Render for SourceListView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut root = div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Geist")
            .child(self.header(cx));
        if self.form.is_some() {
            if self.error.is_some() {
                root = root.child(self.error_banner());
            }
            root = root.child(self.form_panel(cx));
        } else {
            if self.error.is_some() {
                root = root.child(self.error_banner());
            }
            root = root.child(self.list_panel(cx));
        }
        root.child(self.footer(cx))
    }
}

fn toggle(id: i64, enabled: bool, cx: &Context<SourceListView>) -> gpui::Stateful<gpui::Div> {
    div()
        .id(ElementId::Name(format!("source-toggle-{id}").into()))
        .w(px(34.0))
        .h(px(19.0))
        .rounded_full()
        .bg(if enabled {
            rgb(ACCENT)
        } else {
            rgb(SURFACE_DISABLED)
        })
        .p(px(2.0))
        .flex()
        .items_center()
        .when(enabled, |this| this.justify_end())
        .child(
            div()
                .size(px(15.0))
                .rounded_full()
                .bg(if enabled { rgb(BG) } else { rgb(TEXT) }),
        )
        .cursor_pointer()
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.set_enabled(id, !enabled);
            cx.notify();
        }))
}

fn button(
    id: String,
    label: &'static str,
    accent: bool,
    cx: &Context<SourceListView>,
    on_click: impl Fn(&mut SourceListView) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(ElementId::Name(id.into()))
        .h(px(24.0))
        .px(px(10.0))
        .rounded_md()
        .bg(if accent {
            rgb(ACCENT)
        } else {
            rgb(SURFACE_ALT)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.0))
        .text_color(if accent { rgb(ON_ACCENT) } else { rgb(TEXT) })
        .cursor_pointer()
        .hover(|style| {
            style
                .bg(if accent {
                    rgb(ACCENT_HOVER)
                } else {
                    rgb(SURFACE_HOVER)
                })
                .text_color(if accent { rgb(ON_ACCENT) } else { rgb(TEXT) })
        })
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this);
            cx.notify();
        }))
}

/// Prefer the typed character so shifted symbols reach the edit fields.
fn typed_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(key_char) = keystroke.key_char.as_deref() {
            if key_char.chars().count() == 1 {
                return key_char.to_owned();
            }
        }
    }
    keystroke.key.clone()
}

/// Format unix seconds as a stable UTC label without a date dependency.
fn utc_date(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let year = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = if month <= 2 { year + 1 } else { year };
    let remaining = secs.rem_euclid(86_400);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        remaining / 3600,
        remaining % 3600 / 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn add(view: &mut SourceListView, path: &str, name: &str) -> i64 {
        view.request_add();
        view.set_add_path(Path::new(path));
        view.form.as_mut().expect("add form").name.set_text(name);
        assert!(view.commit(), "add {path}: {:?}", view.error());
        match view.events().pop().unwrap() {
            SourceEvent::Add { .. } => view.focused_id().expect("source added"),
            other => panic!("expected Add, got {other:?}"),
        }
    }

    fn set_form_field(view: &mut SourceListView, field: usize, text: &str) {
        view.form.as_mut().expect("form open").field = field;
        view.form
            .as_mut()
            .expect("form open")
            .text_field_mut(field)
            .set_text(text);
        view.refresh_error();
    }

    #[test]
    fn add_emits_event_and_lists_a_clean_enabled_source() {
        let mut view = SourceListView::new();
        assert!(view.is_empty());
        let id = add(&mut view, r"C:\Media", "Media");
        assert_eq!(
            view.events(),
            Vec::<SourceEvent>::new(),
            "events drain once"
        );
        let entry = view.sources().get(id).unwrap();
        assert_eq!(entry.name, "Media");
        assert!(entry.enabled);
        assert_eq!(view.focused_id(), Some(id));
        assert!(!view.is_empty());
    }

    #[test]
    fn edit_emits_draft_with_patterns_and_language() {
        let mut view = SourceListView::new();
        let id = add(&mut view, r"C:\Media", "Media");
        assert!(view.edit(id));
        set_form_field(&mut view, 1, "Renamed");
        set_form_field(&mut view, 2, "*.mkv, *.mp4");
        set_form_field(&mut view, 3, "*sample*");
        set_form_field(&mut view, 4, "en-US");
        assert!(view.commit(), "{}", view.error().unwrap_or(""));
        let events = view.events();
        assert_eq!(events.len(), 1);
        match &events[0] {
            SourceEvent::Edit { id: edited, draft } => {
                assert_eq!(*edited, id);
                assert_eq!(draft.name, "Renamed");
                assert_eq!(draft.include, ["*.mkv", "*.mp4"]);
                assert_eq!(draft.exclude, ["*sample*"]);
                assert_eq!(draft.language.as_deref(), Some("en-US"));
            }
            other => panic!("expected Edit, got {other:?}"),
        }
        assert_eq!(view.sources().get(id).unwrap().name, "Renamed");
    }

    #[test]
    fn remove_is_a_soft_hide_and_keeps_the_id() {
        let mut view = SourceListView::new();
        let first = add(&mut view, r"C:\Media", "Media");
        let second = add(&mut view, r"C:\Films", "Films");
        let _ = view.events();
        assert!(view.remove(first));
        assert!(matches!(
            view.events().pop(),
            Some(SourceEvent::Remove(id)) if id == first
        ));
        assert!(view.sources().get(first).is_some(), "entry survives");
        assert!(view.sources().is_hidden(first));
        assert_eq!(view.visible_ids(), vec![second]);
        assert!(!view.remove(first), "already hidden");
        let revived = add(&mut view, r"c:\MEDIA", "Media again");
        assert_eq!(revived, first, "id is stable");
    }

    #[test]
    fn enable_disable_toggles_state_and_emits() {
        let mut view = SourceListView::new();
        let id = add(&mut view, r"C:\Media", "Media");
        let _ = view.events();
        assert!(view.handle_key(&key("space")));
        assert!(!view.sources().get(id).unwrap().enabled);
        assert!(matches!(
            view.events().pop(),
            Some(SourceEvent::SetEnabled { id: changed, enabled: false }) if changed == id
        ));
        assert!(!view.set_enabled(id, false), "no-op on same value");
        assert!(view.set_enabled(id, true));
        assert!(matches!(
            view.events().pop(),
            Some(SourceEvent::SetEnabled { enabled: true, .. })
        ));
    }

    #[test]
    fn invalid_paths_patterns_and_duplicates_stay_inline() {
        let mut view = SourceListView::new();
        view.request_add();
        set_form_field(&mut view, 0, "Media");
        assert!(!view.commit());
        assert!(view.error().unwrap().contains("absolute"));
        assert!(view.events().is_empty());

        set_form_field(&mut view, 0, r"\\?\C:\Media");
        assert!(!view.commit());
        assert!(view.error().unwrap().contains("device"));

        set_form_field(&mut view, 0, r"C:\Media");
        set_form_field(&mut view, 1, "Media");
        set_form_field(
            &mut view,
            2,
            &"*".repeat(crate::library_sources::MAX_PATTERN_LEN + 1),
        );
        assert!(!view.commit());
        assert!(view.error().unwrap().contains("pattern"));

        set_form_field(&mut view, 2, "*.mkv");
        set_form_field(&mut view, 4, "english (us)");
        assert!(!view.commit());
        assert!(view.error().unwrap().contains("language"));

        set_form_field(&mut view, 4, "en-US");
        assert!(view.commit());
        assert_eq!(view.error(), None);
        let _ = view.events();

        add(&mut view, r"C:\Other", "Other");
        view.request_add();
        set_form_field(&mut view, 0, r"c:\media");
        set_form_field(&mut view, 1, "Duplicate");
        assert!(!view.commit());
        assert!(view.error().unwrap().contains("already uses"));
        assert!(view.events().is_empty());
    }

    #[test]
    fn navigation_wraps_and_opens_edits_or_removes() {
        let mut view = SourceListView::new();
        let first = add(&mut view, r"C:\A", "A");
        let second = add(&mut view, r"C:\B", "B");
        let _ = view.events();
        assert_eq!(view.focused_id(), Some(second));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.focused_id(), Some(first), "wraps to the top");
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.focused_id(), Some(second));
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.focused_id(), Some(first));
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.focused_id(), Some(second));

        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.form_source(), Some(second));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.form_source(), None);
        assert!(view.events().is_empty(), "cancel emits nothing");

        assert!(view.handle_key(&key("delete")));
        assert!(matches!(
            view.events().pop(),
            Some(SourceEvent::Remove(id)) if id == second
        ));
        assert_eq!(view.focused_id(), Some(first), "focus stays valid");
    }

    #[test]
    fn empty_state_enabled_display_and_scan_flags() {
        let mut view = SourceListView::new();
        assert_eq!(SourceListView::empty_text(), view.empty_text_for_test());
        view.scan_all();
        assert!(matches!(view.events().pop(), Some(SourceEvent::ScanAll)));

        let id = add(&mut view, r"C:\Media", "Media");
        let _ = view.events();
        assert!(view.scan(id));
        assert!(matches!(
            view.events().pop(),
            Some(SourceEvent::Scan(scanned)) if scanned == id
        ));
        assert!(view.status_text(id).contains("Never scanned"));
        assert!(view.update_scan_state(id, Some(1_700_000_000), true));
        let status = view.status_text(id);
        assert!(status.contains("MISSING"), "{status}");
        assert!(status.contains("2023-11-14"), "{status}");
        assert!(!view.update_scan_state(999, None, false));
    }

    #[test]
    fn close_and_scan_events_are_queued_for_the_host() {
        let mut view = SourceListView::new();
        assert!(view.handle_key(&key("escape")));
        assert!(matches!(view.events().pop(), Some(SourceEvent::Close)));
        let id = add(&mut view, r"C:\Media", "Media");
        let _ = view.events();
        assert!(view.handle_key(&key("shift-s")));
        assert!(matches!(view.events().pop(), Some(SourceEvent::ScanAll)));
        assert!(view.handle_key(&key("s")));
        assert!(matches!(
            view.events().pop(),
            Some(SourceEvent::Scan(scanned)) if scanned == id
        ));
        view.close();
        assert!(matches!(view.events().pop(), Some(SourceEvent::Close)));
    }

    impl SourceListView {
        fn empty_text_for_test(&self) -> &'static str {
            Self::empty_text()
        }
    }
}
