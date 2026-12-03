//! Host-driven GPUI playlist save/load dialog.
//!
//! The view owns the form, validation and queued [`PlaylistSaveEvent`]s. The
//! host performs every file operation and feeds back overwrite warnings,
//! recent paths and import summaries. No file, setting or clipboard access
//! happens here: format detection is extension-only.
//!
//! Host hook (in `gpui_app.rs`): own a `View<PlaylistSaveView>`, forward
//! `KeyDownEvent::keystroke` to `handle_key` in `handle_overlay_key`, render
//! the card inside `modal_backdrop`, and drain `events()` to perform the save,
//! load or browse. On an existing target, call `set_overwrite_warning(true)`;
//! `ConfirmOverwrite` then repeats the save with overwrite permission.

use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window,
};

use crate::playlist_pls::is_pls;
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const FONT: &str = "Geist";

/// Playlist format offered by the save form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistFormat {
    M3u8,
    Pls,
}

impl PlaylistFormat {
    pub const ALL: [Self; 2] = [Self::M3u8, Self::Pls];

    pub fn extension(self) -> &'static str {
        match self {
            Self::M3u8 => "m3u8",
            Self::Pls => "pls",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::M3u8 => "M3U8",
            Self::Pls => "PLS",
        }
    }
}

/// Extension-only detection: `.m3u`/`.m3u8` and `.pls`. No file is opened.
pub fn detect_format(path: &Path) -> Option<PlaylistFormat> {
    if is_pls(path) {
        return Some(PlaylistFormat::Pls);
    }
    path.extension()
        .and_then(|extension| extension.to_str())
        .filter(|extension| {
            extension.eq_ignore_ascii_case("m3u8") || extension.eq_ignore_ascii_case("m3u")
        })
        .map(|_| PlaylistFormat::M3u8)
}

/// Actions the host must perform. Paths are the only payload; no write happens
/// inside the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlaylistSaveEvent {
    Save {
        path: PathBuf,
        format: PlaylistFormat,
        relative: bool,
    },
    Load {
        path: PathBuf,
    },
    Browse,
    Cancel,
    /// The host reported an existing file; repeat the last `Save` with
    /// overwrite permission.
    ConfirmOverwrite,
}

/// Which form the dialog shows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistDialogMode {
    Save,
    Load,
}

/// Result of a host-side import, displayed by the load form.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportSummary {
    pub entries: usize,
    pub duplicates: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldFocus {
    Name,
    Title,
    Recent,
}

pub struct PlaylistSaveView {
    mode: PlaylistDialogMode,
    path: TextEditState,
    title: TextEditState,
    field_focus: FieldFocus,
    format: PlaylistFormat,
    relative: bool,
    recents: Vec<PathBuf>,
    selected: Option<usize>,
    entry_count: usize,
    overwrite: bool,
    import: Option<ImportSummary>,
    error: Option<String>,
    events: Vec<PlaylistSaveEvent>,
}

impl Default for PlaylistSaveView {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for PlaylistSaveView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PlaylistSaveView")
            .field("mode", &self.mode)
            .field("path", &self.path.text())
            .field("format", &self.format)
            .field("relative", &self.relative)
            .field("entry_count", &self.entry_count)
            .field("overwrite", &self.overwrite)
            .field("import", &self.import)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl PlaylistSaveView {
    pub fn new() -> Self {
        Self {
            mode: PlaylistDialogMode::Save,
            path: TextEditState::with_limits(
                "Playlist file name or path",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            title: TextEditState::with_limits(
                "Playlist title",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            field_focus: FieldFocus::Name,
            format: PlaylistFormat::M3u8,
            relative: true,
            recents: Vec::new(),
            selected: None,
            entry_count: 0,
            overwrite: false,
            import: None,
            error: None,
            events: Vec::new(),
        }
    }

    pub fn mode(&self) -> PlaylistDialogMode {
        self.mode
    }

    pub fn set_mode(&mut self, mode: PlaylistDialogMode) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        self.field_focus = FieldFocus::Name;
        self.selected = None;
        self.error = None;
        self.overwrite = false;
    }

    pub fn format(&self) -> PlaylistFormat {
        self.format
    }

    /// Switching format rewrites an already-detected playlist extension.
    pub fn set_format(&mut self, format: PlaylistFormat) {
        if self.format == format {
            return;
        }
        self.format = format;
        let text = self.path.text().to_owned();
        if !text.trim().is_empty() {
            let path = PathBuf::from(&text);
            if detect_format(&path).is_some() {
                let rewritten = path
                    .with_extension(format.extension())
                    .to_string_lossy()
                    .into_owned();
                self.path.set_text(&rewritten);
            }
        }
        self.error = None;
    }

    pub fn relative(&self) -> bool {
        self.relative
    }

    pub fn set_relative(&mut self, relative: bool) {
        self.relative = relative;
    }

    pub fn title(&self) -> &str {
        self.title.text()
    }

    pub fn set_title(&mut self, title: &str) {
        self.title.set_text(title);
    }

    pub fn path_text(&self) -> &str {
        self.path.text()
    }

    pub fn set_path(&mut self, path: &Path) {
        self.path.set_text(&path.to_string_lossy());
        self.selected = None;
        self.error = None;
    }

    pub fn entry_count(&self) -> usize {
        self.entry_count
    }

    pub fn set_entry_count(&mut self, count: usize) {
        self.entry_count = count;
    }

    /// Host-owned recent playlist paths, newest first.
    pub fn set_recents(&mut self, paths: Vec<PathBuf>) {
        self.recents = paths;
        self.selected = None;
    }

    pub fn recents(&self) -> &[PathBuf] {
        &self.recents
    }

    pub fn selected(&self) -> Option<usize> {
        self.selected
    }

    /// Select a recent row and copy its path into the path field.
    pub fn select_recent(&mut self, index: usize) -> bool {
        let Some(path) = self.recents.get(index).cloned() else {
            return false;
        };
        self.selected = Some(index);
        self.path.set_text(&path.to_string_lossy());
        self.error = None;
        true
    }

    /// Ask the host to open its native picker.
    pub fn request_browse(&mut self) -> bool {
        self.events.push(PlaylistSaveEvent::Browse);
        true
    }

    /// Shown after the host finds an existing target; Enter then confirms it.
    pub fn set_overwrite_warning(&mut self, active: bool) {
        self.overwrite = active;
    }

    pub fn overwrite_warning(&self) -> bool {
        self.overwrite
    }

    /// Called by the host after it imports a playlist.
    pub fn set_import_summary(&mut self, summary: ImportSummary) {
        self.import = Some(summary);
    }

    pub fn import_summary(&self) -> Option<ImportSummary> {
        self.import
    }

    pub fn validation_error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn detected_format(&self) -> Option<PlaylistFormat> {
        detect_format(&PathBuf::from(self.path.text()))
    }

    pub fn events(&mut self) -> Vec<PlaylistSaveEvent> {
        std::mem::take(&mut self.events)
    }

    /// Enter activates, Escape cancels, Tab cycles fields, and other keys
    /// edit the focused field. Space advances the recent list in load mode;
    /// other modifiers are left to the host except for editing shortcuts.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.platform;
        let shift = keystroke.modifiers.shift;
        match key {
            "escape" | "esc" => return self.cancel(),
            "tab" if !ctrl => {
                self.cycle_focus(shift);
                return true;
            }
            "enter" | "return" if !ctrl => return self.activate(),
            _ => {}
        }
        let edit = text_edit::key_edit(&edit_key(keystroke), ctrl, shift);
        if edit == KeyEdit::None
            || matches!(
                edit,
                KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste | KeyEdit::Submit | KeyEdit::Cancel
            )
        {
            return false;
        }
        match self.field_focus {
            FieldFocus::Name => {
                self.path.apply(edit, "");
                self.selected = None;
                self.error = None;
            }
            FieldFocus::Title => {
                self.title.apply(edit, "");
            }
            FieldFocus::Recent => {
                let delta = match edit {
                    KeyEdit::Insert(' ') => 1,
                    _ => return false,
                };
                self.move_recent(delta);
            }
        }
        true
    }

    fn cycle_focus(&mut self, backwards: bool) {
        let fields: &[FieldFocus] = match self.mode {
            PlaylistDialogMode::Save => &[FieldFocus::Name, FieldFocus::Title],
            PlaylistDialogMode::Load => &[FieldFocus::Name, FieldFocus::Recent],
        };
        let index = fields
            .iter()
            .position(|field| *field == self.field_focus)
            .unwrap_or(0);
        let step = if backwards { fields.len() - 1 } else { 1 };
        self.field_focus = fields[(index + step) % fields.len()];
    }

    fn move_recent(&mut self, delta: isize) -> bool {
        if self.recents.is_empty() {
            return false;
        }
        let next = match self.selected {
            None => 0,
            Some(current) => {
                (current as isize + delta).rem_euclid(self.recents.len() as isize) as usize
            }
        };
        self.select_recent(next)
    }

    /// Enter confirms the pending overwrite first, then submits the form.
    pub fn activate(&mut self) -> bool {
        if self.overwrite {
            return self.confirm_overwrite();
        }
        match self.mode {
            PlaylistDialogMode::Save => self.save(),
            PlaylistDialogMode::Load => self.load(),
        }
    }

    fn save(&mut self) -> bool {
        let raw = self.path.text().to_owned();
        match validate_save_path(&raw, self.format) {
            Ok(path) => {
                self.error = None;
                self.events.push(PlaylistSaveEvent::Save {
                    path,
                    format: self.format,
                    relative: self.relative,
                });
            }
            Err(message) => self.error = Some(message),
        }
        true
    }

    fn load(&mut self) -> bool {
        let raw = self.path.text().to_owned();
        match validate_load_path(&raw) {
            Ok(path) => {
                self.error = None;
                self.events.push(PlaylistSaveEvent::Load { path });
            }
            Err(message) => self.error = Some(message),
        }
        true
    }

    pub fn confirm_overwrite(&mut self) -> bool {
        if !self.overwrite {
            return false;
        }
        self.overwrite = false;
        self.events.push(PlaylistSaveEvent::ConfirmOverwrite);
        true
    }

    pub fn cancel(&mut self) -> bool {
        self.overwrite = false;
        self.error = None;
        self.events.push(PlaylistSaveEvent::Cancel);
        true
    }
}

/// Validate a save target: non-empty, no control or illegal file-name
/// characters, and an extension matching the selected format. A missing
/// extension is filled in.
pub fn validate_save_path(raw: &str, format: PlaylistFormat) -> Result<PathBuf, String> {
    let mut path = validate_path(raw)?;
    match path.extension().and_then(|extension| extension.to_str()) {
        None => {
            path.set_extension(format.extension());
        }
        Some(extension)
            if extension.eq_ignore_ascii_case(format.extension())
                || (format == PlaylistFormat::M3u8 && extension.eq_ignore_ascii_case("m3u")) => {}
        Some(extension) => {
            return Err(format!(
                ".{extension} does not match {} format",
                format.label()
            ));
        }
    }
    Ok(path)
}

/// Validate a load target. Detection stays extension-only so the view never
/// opens a file.
pub fn validate_load_path(raw: &str) -> Result<PathBuf, String> {
    let path = validate_path(raw)?;
    if detect_format(&path).is_none() {
        return Err("Use a .m3u8, .m3u or .pls playlist".into());
    }
    Ok(path)
}

fn validate_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("Enter a playlist path".into());
    }
    if trimmed.chars().any(char::is_control) {
        return Err("Path contains control characters".into());
    }
    let path = PathBuf::from(trimmed);
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("");
    if name.is_empty() {
        return Err("Enter a file name".into());
    }
    if name
        .chars()
        .any(|character| matches!(character, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err("File name contains invalid characters".into());
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("File name cannot end with a dot or space".into());
    }
    Ok(path)
}

fn edit_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(key_char) = keystroke.key_char.as_deref() {
            if key_char.chars().count() == 1 {
                return key_char.to_owned();
            }
        }
    }
    keystroke.key.clone()
}

impl Render for PlaylistSaveView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let saving = self.mode == PlaylistDialogMode::Save;
        div()
            .id("playlist-save-card")
            .occlude()
            .w(px(520.0))
            .max_h(relative(0.86))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .child(self.header(cx))
            .child(
                div()
                    .id("playlist-save-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(18.0))
                    .py(px(12.0))
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .child(if saving {
                        self.save_body(cx).into_any_element()
                    } else {
                        self.load_body(cx).into_any_element()
                    }),
            )
            .child(self.footer(cx))
    }
}

impl PlaylistSaveView {
    fn header(&self, cx: &Context<Self>) -> gpui::Div {
        let mut tabs = div().flex().gap(px(6.0));
        for (mode, label) in [
            (PlaylistDialogMode::Save, "Save playlist"),
            (PlaylistDialogMode::Load, "Load playlist"),
        ] {
            let active = self.mode == mode;
            tabs = tabs.child(
                div()
                    .id(ElementId::Name(format!("playlist-mode-{label}").into()))
                    .h(px(30.0))
                    .px(px(12.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .text_size(px(12.0))
                    .cursor_pointer()
                    .bg(if active {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE_ALT)
                    })
                    .text_color(rgb(TEXT))
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_mode(mode);
                        cx.notify();
                    })),
            );
        }
        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(18.0))
            .py(px(14.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_size(px(17.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Playlists"),
            )
            .child(tabs)
    }

    fn save_body(&self, cx: &Context<Self>) -> gpui::Div {
        let path = self.path.text().to_owned();
        let title = self.title.text().to_owned();
        let summary = format!("{} entries will be saved", self.entry_count);
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(self.text_field(
                "playlist-save-path",
                "File name or path",
                "Playlist file name or path",
                &path,
                self.field_focus == FieldFocus::Name,
                FieldFocus::Name,
                cx,
            ))
            .child(self.text_field(
                "playlist-save-title",
                "Playlist title",
                "Playlist title",
                &title,
                self.field_focus == FieldFocus::Title,
                FieldFocus::Title,
                cx,
            ))
            .child(section_label("Format"))
            .child(self.format_chips(cx))
            .child(self.checkbox(
                "playlist-save-relative",
                "Write relative paths for files beside the playlist",
                self.relative,
                cx,
            ))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(summary),
            );
        if self.overwrite {
            body = body.child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .p(px(10.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(rgb(DANGER))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .text_color(rgb(DANGER))
                            .child("That file already exists. Overwriting will replace it."),
                    )
                    .child(
                        div()
                            .id("playlist-overwrite-confirm")
                            .h(px(28.0))
                            .px(px(10.0))
                            .rounded_md()
                            .bg(rgb(DANGER))
                            .text_color(rgb(ON_DANGER))
                            .flex()
                            .items_center()
                            .text_size(px(11.0))
                            .cursor_pointer()
                            .child("Replace file")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.confirm_overwrite();
                                cx.notify();
                            })),
                    ),
            );
        }
        body
    }

    fn load_body(&self, cx: &Context<Self>) -> gpui::Div {
        let path = self.path.text().to_owned();
        let detected = self
            .detected_format()
            .map(|format| format!("Detected: {}", format.label()))
            .unwrap_or_else(|| "Detected: unknown format".into());
        let mut body = div()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .child(self.text_field(
                "playlist-load-path",
                "Playlist path",
                "Playlist path (.m3u8, .m3u or .pls)",
                &path,
                self.field_focus == FieldFocus::Name,
                FieldFocus::Name,
                cx,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(detected),
                    )
                    .child(
                        div()
                            .id("playlist-load-browse")
                            .h(px(28.0))
                            .px(px(10.0))
                            .rounded_md()
                            .bg(rgb(BORDER))
                            .flex()
                            .items_center()
                            .text_size(px(11.0))
                            .cursor_pointer()
                            .child("Browse…")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.request_browse();
                                cx.notify();
                            })),
                    ),
            )
            .child(section_label("Recent playlists"))
            .child(self.recent_list(cx));
        if let Some(summary) = self.import {
            body = body.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(ACCENT_TEXT))
                    .child(format!(
                        "Imported {} entries · {} duplicates skipped",
                        summary.entries, summary.duplicates
                    )),
            );
        }
        body
    }

    fn recent_list(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut list = div()
            .id("playlist-load-recents")
            .max_h(px(240.0))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap(px(2.0));
        if self.recents.is_empty() {
            return list.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("No recent playlists"),
            );
        }
        for (index, path) in self.recents.iter().enumerate() {
            let active = self.selected == Some(index);
            let label = path.to_string_lossy().into_owned();
            let detected = detect_format(path)
                .map(|format| format.label())
                .unwrap_or("—");
            list = list.child(
                div()
                    .id(ElementId::named_usize("playlist-recent", index))
                    .h(px(32.0))
                    .px(px(10.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(11.5))
                    .bg(if active {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE)
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_ALT)))
                    .child(
                        div()
                            .w(px(38.0))
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(detected),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(label),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_recent(index);
                        this.field_focus = FieldFocus::Name;
                        cx.notify();
                    })),
            );
        }
        list
    }

    fn format_chips(&self, cx: &Context<Self>) -> gpui::Div {
        let mut row = div().flex().gap(px(6.0));
        for format in PlaylistFormat::ALL {
            let active = self.format == format;
            row = row.child(
                div()
                    .id(ElementId::Name(
                        format!("playlist-format-{}", format.extension()).into(),
                    ))
                    .h(px(28.0))
                    .px(px(12.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .text_size(px(11.5))
                    .cursor_pointer()
                    .bg(if active {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE_ALT)
                    })
                    .text_color(rgb(TEXT))
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT)))
                    .child(format.label())
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_format(format);
                        cx.notify();
                    })),
            );
        }
        row
    }

    #[allow(clippy::too_many_arguments)]
    fn text_field(
        &self,
        id: &'static str,
        label: &'static str,
        placeholder: &'static str,
        value: &str,
        focused: bool,
        focus: FieldFocus,
        cx: &Context<Self>,
    ) -> gpui::Div {
        let text = if value.is_empty() {
            placeholder.to_owned()
        } else {
            value.to_owned()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(section_label(label))
            .child(
                div()
                    .id(id)
                    .h(px(36.0))
                    .px(px(10.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                    .flex()
                    .items_center()
                    .cursor_text()
                    .text_size(px(12.0))
                    .text_color(if value.is_empty() {
                        rgb(TEXT_DIM)
                    } else {
                        rgb(TEXT)
                    })
                    .child(text)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.field_focus = focus;
                        cx.notify();
                    })),
            )
    }

    fn checkbox(
        &self,
        id: &'static str,
        label: &'static str,
        checked: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(11.5))
            .cursor_pointer()
            .child(
                div()
                    .w(px(14.0))
                    .h(px(14.0))
                    .rounded_sm()
                    .border_1()
                    .border_color(if checked { rgb(ACCENT) } else { rgb(BORDER) })
                    .bg(if checked { rgb(ACCENT) } else { rgb(SURFACE) })
                    .text_color(if checked { rgb(ON_ACCENT) } else { rgb(TEXT) })
                    .child(if checked { "✓" } else { "" }),
            )
            .child(label)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.relative = !this.relative;
                cx.notify();
            }))
    }

    fn footer(&self, cx: &Context<Self>) -> gpui::Div {
        let status = self
            .error
            .as_deref()
            .unwrap_or("Enter  confirm · Tab  field · Esc  cancel");
        let label = if self.mode == PlaylistDialogMode::Save {
            "Save"
        } else {
            "Load"
        };
        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(18.0))
            .py(px(12.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_size(px(11.0))
                    .text_color(if self.error.is_some() {
                        rgb(DANGER)
                    } else {
                        rgb(TEXT_DIM)
                    })
                    .child(status.to_owned()),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("playlist-save-cancel")
                            .h(px(30.0))
                            .px(px(12.0))
                            .rounded_md()
                            .bg(rgb(BORDER))
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .cursor_pointer()
                            .child("Cancel")
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.cancel();
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("playlist-save-accept")
                            .h(px(30.0))
                            .px(px(14.0))
                            .rounded_md()
                            .bg(rgb(ACCENT))
                            .text_color(rgb(ON_ACCENT))
                            .flex()
                            .items_center()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .cursor_pointer()
                            .child(label)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.activate();
                                cx.notify();
                            })),
                    ),
            )
    }
}

fn section_label(text: &str) -> gpui::Div {
    div()
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(MUTED))
        .child(text.to_ascii_uppercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn save_event_emission_and_entry_summary() {
        let mut view = PlaylistSaveView::new();
        view.set_entry_count(4);
        view.set_title("Mix");
        view.path.set_text("mix.m3u8");
        assert_eq!(view.entry_count(), 4);
        assert_eq!(view.title(), "Mix");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![PlaylistSaveEvent::Save {
                path: PathBuf::from("mix.m3u8"),
                format: PlaylistFormat::M3u8,
                relative: true,
            }]
        );
    }

    #[test]
    fn formatting_setters_rewrite_the_extension() {
        let mut view = PlaylistSaveView::new();
        view.path.set_text("mix.m3u8");
        view.set_format(PlaylistFormat::Pls);
        assert_eq!(view.path_text(), "mix.pls");
        view.set_relative(false);
        view.set_title("Station");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![PlaylistSaveEvent::Save {
                path: PathBuf::from("mix.pls"),
                format: PlaylistFormat::Pls,
                relative: false,
            }]
        );
        assert_eq!(view.title(), "Station");
    }

    #[test]
    fn format_extension_and_name_validation() {
        assert_eq!(
            detect_format(Path::new("a.m3u")),
            Some(PlaylistFormat::M3u8)
        );
        assert_eq!(
            detect_format(Path::new("a.M3U8")),
            Some(PlaylistFormat::M3u8)
        );
        assert_eq!(detect_format(Path::new("a.PLS")), Some(PlaylistFormat::Pls));
        assert_eq!(detect_format(Path::new("a.txt")), None);

        assert_eq!(
            validate_save_path("mix", PlaylistFormat::M3u8).unwrap(),
            PathBuf::from("mix.m3u8")
        );
        assert!(validate_save_path("mix.pls", PlaylistFormat::M3u8).is_err());
        assert!(validate_save_path("mix.m3u8", PlaylistFormat::Pls).is_err());
        assert!(validate_save_path("mix.m3u", PlaylistFormat::M3u8).is_ok());
        assert!(validate_save_path("   ", PlaylistFormat::M3u8).is_err());
        assert!(validate_save_path("bad?.m3u8", PlaylistFormat::M3u8).is_err());
        assert!(validate_save_path("bad\u{7}.m3u8", PlaylistFormat::M3u8).is_err());
        assert!(validate_save_path(r"C:\", PlaylistFormat::M3u8).is_err());
        assert!(validate_load_path("mix.txt").is_err());
        assert!(validate_load_path("mix.m3u8").is_ok());
    }

    #[test]
    fn validation_errors_are_shown_and_block_the_event() {
        let mut view = PlaylistSaveView::new();
        view.path.set_text("mix.pls");
        assert!(view.handle_key(&key("enter")));
        let error = view.validation_error().unwrap().to_owned();
        assert!(error.to_ascii_lowercase().contains("pls"), "{error}");
        assert!(view.events().is_empty());
        view.path.set_text("mix.m3u8");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.validation_error(), None);
    }

    #[test]
    fn overwrite_warning_requires_confirmation() {
        let mut view = PlaylistSaveView::new();
        view.path.set_text("mix.m3u8");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.events().len(), 1);
        assert!(!view.confirm_overwrite());

        view.set_overwrite_warning(true);
        assert!(view.overwrite_warning());
        assert!(view.handle_key(&key("enter")));
        assert!(!view.overwrite_warning());
        assert_eq!(view.events(), vec![PlaylistSaveEvent::ConfirmOverwrite]);
    }

    #[test]
    fn recent_selection_detection_and_load_event() {
        let mut view = PlaylistSaveView::new();
        view.set_mode(PlaylistDialogMode::Load);
        view.set_recents(vec![PathBuf::from("one.m3u8"), PathBuf::from("two.pls")]);
        assert_eq!(view.recents().len(), 2);
        assert!(!view.select_recent(2));
        assert!(view.select_recent(1));
        assert_eq!(view.selected(), Some(1));
        assert_eq!(view.path_text(), "two.pls");
        assert_eq!(view.detected_format(), Some(PlaylistFormat::Pls));
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![PlaylistSaveEvent::Load {
                path: PathBuf::from("two.pls"),
            }]
        );
    }

    #[test]
    fn browse_and_import_summary() {
        let mut view = PlaylistSaveView::new();
        view.set_mode(PlaylistDialogMode::Load);
        assert!(view.request_browse());
        view.set_import_summary(ImportSummary {
            entries: 12,
            duplicates: 2,
        });
        assert_eq!(
            view.import_summary(),
            Some(ImportSummary {
                entries: 12,
                duplicates: 2,
            })
        );
        assert_eq!(view.events(), vec![PlaylistSaveEvent::Browse]);
    }

    #[test]
    fn tab_cycles_focus_and_escape_cancels() {
        let mut view = PlaylistSaveView::new();
        view.handle_key(&key("a"));
        assert_eq!(view.path_text(), "a");
        assert!(view.handle_key(&key("tab")));
        view.handle_key(&key("b"));
        assert_eq!(view.title(), "b");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![PlaylistSaveEvent::Save {
                path: PathBuf::from("a.m3u8"),
                format: PlaylistFormat::M3u8,
                relative: true,
            }]
        );
        assert!(view.handle_key(&key("shift-tab")));
        assert!(view.handle_key(&key("esc")));
        assert_eq!(view.events(), vec![PlaylistSaveEvent::Cancel]);
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![PlaylistSaveEvent::Cancel]);
    }

    #[test]
    fn tab_cycles_recent_rows_in_load_mode() {
        let mut view = PlaylistSaveView::new();
        view.set_mode(PlaylistDialogMode::Load);
        view.set_recents(vec![PathBuf::from("a.pls"), PathBuf::from("b.m3u8")]);
        assert!(view.handle_key(&key("tab")));
        assert!(view.handle_key(&key("space")));
        assert_eq!(view.selected(), Some(0));
        assert_eq!(view.path_text(), "a.pls");
        assert!(view.handle_key(&key("space")));
        assert_eq!(view.selected(), Some(1));
    }
}
