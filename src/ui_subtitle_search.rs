//! Host-driven GPUI subtitle search/download panel.
//!
//! The view owns the search draft, the combined local/online row cursor and the
//! queued [`SubtitleSearchEvent`]s. The host feeds API-key presence, sidecars,
//! results, loading and errors, then drains events. Nothing here opens a socket
//! or writes a file.

use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, App, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render,
    Window,
};

use crate::subtitle_provider::{SearchQuery, SubtitleResult};
use crate::subtitle_search::SubtitleCandidate;
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const FONT: &str = "Geist";
const PAGE_SIZE: usize = 8;

/// Stable identifier for an online row: its OpenSubtitles file id.
pub type SubtitleCandidateId = u64;

/// Actions the host must carry out. None is performed by the view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubtitleSearchEvent {
    /// Host runs the provider search with this query.
    Search(SearchQuery),
    /// Host downloads the online result with this file id.
    Download(SubtitleCandidateId),
    /// Host applies the selected local sidecar.
    SelectLocal(PathBuf),
    Close,
}

/// Editable search field owning keyboard input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchField {
    Language,
    Filename,
    Season,
    Episode,
}

/// Position in the combined list: local sidecars first, then online results.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Row {
    Local(usize),
    Online(usize),
}

/// GPUI shell around a host-fed subtitle search. Host feeds are snapshots; no
/// event mutates settings, playback or files by itself.
pub struct SubtitleSearchView {
    language: TextEditState,
    filename: TextEditState,
    season: TextEditState,
    episode: TextEditState,
    field: Option<SearchField>,
    local: Vec<SubtitleCandidate>,
    results: Vec<SubtitleResult>,
    cursor: usize,
    loading: bool,
    error: Option<String>,
    has_api_key: bool,
    events: Vec<SubtitleSearchEvent>,
}

impl Default for SubtitleSearchView {
    fn default() -> Self {
        Self::new()
    }
}

impl SubtitleSearchView {
    pub fn new() -> Self {
        let mut language = TextEditState::with_limits("Language", 16, 16);
        language.set_text("eng");
        Self {
            language,
            filename: TextEditState::with_limits("File name", 180, 180),
            season: TextEditState::with_limits("Season", 6, 6),
            episode: TextEditState::with_limits("Episode", 6, 6),
            field: None,
            local: Vec::new(),
            results: Vec::new(),
            cursor: 0,
            loading: false,
            error: None,
            has_api_key: false,
            events: Vec::new(),
        }
    }

    // ---- host feeds ----------------------------------------------------------

    /// Only presence is fed; the key itself never enters the view.
    pub fn set_api_key_available(&mut self, available: bool) {
        self.has_api_key = available;
    }

    /// Auto-fill the file name from the media being played. No file is opened.
    pub fn set_media_path(&mut self, media: &Path) {
        let name = media
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        self.set_filename(name);
    }

    pub fn set_filename(&mut self, name: &str) {
        self.filename.set_text(name);
    }

    pub fn set_language(&mut self, language: &str) {
        self.language.set_text(language);
    }

    pub fn set_season_episode(&mut self, season: Option<u32>, episode: Option<u32>) {
        self.season
            .set_text(&season.map_or_else(String::new, |value| value.to_string()));
        self.episode
            .set_text(&episode.map_or_else(String::new, |value| value.to_string()));
    }

    pub fn set_results(&mut self, results: Vec<SubtitleResult>) {
        self.results = results;
        self.clamp_cursor();
    }

    pub fn set_local_sidecars(&mut self, sidecars: Vec<SubtitleCandidate>) {
        self.local = sidecars;
        self.clamp_cursor();
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    // ---- read side -----------------------------------------------------------

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<SubtitleSearchEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn has_api_key(&self) -> bool {
        self.has_api_key
    }

    pub fn is_loading(&self) -> bool {
        self.loading
    }

    pub fn is_empty(&self) -> bool {
        self.row_count() == 0
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn language_text(&self) -> &str {
        self.language.text()
    }

    pub fn filename_text(&self) -> &str {
        self.filename.text()
    }

    pub fn season_text(&self) -> &str {
        self.season.text()
    }

    pub fn episode_text(&self) -> &str {
        self.episode.text()
    }

    pub fn active_field(&self) -> Option<SearchField> {
        self.field
    }

    pub fn local_count(&self) -> usize {
        self.local.len()
    }

    pub fn result_count(&self) -> usize {
        self.results.len()
    }

    /// Selected row index across both lists, or `None` when nothing is shown.
    pub fn cursor(&self) -> Option<usize> {
        (!self.is_empty()).then_some(self.cursor)
    }

    pub fn selected_result(&self) -> Option<&SubtitleResult> {
        match self.row(self.cursor)? {
            Row::Online(index) => self.results.get(index),
            Row::Local(_) => None,
        }
    }

    pub fn selected_local(&self) -> Option<&SubtitleCandidate> {
        match self.row(self.cursor)? {
            Row::Local(index) => self.local.get(index),
            Row::Online(_) => None,
        }
    }

    /// Query built from the form; the host may fill in a moviehash before use.
    pub fn query(&self) -> SearchQuery {
        SearchQuery {
            hash: None,
            filename: self.filename.text().trim().to_owned(),
            language: self.language.text().trim().to_owned(),
            season: self.season.text().trim().parse().ok(),
            episode: self.episode.text().trim().parse().ok(),
        }
    }

    /// Short line shown for one row, used by the list and by plain tests.
    pub fn row_text(&self, index: usize) -> String {
        match self.row(index) {
            Some(Row::Local(row)) => {
                let sidecar = &self.local[row];
                let name = sidecar
                    .path
                    .file_name()
                    .map(|name| name.to_string_lossy().into_owned())
                    .unwrap_or_else(|| sidecar.path.display().to_string());
                format!(
                    "Local · {} · {} · {}",
                    language_label(sidecar.language.as_deref().unwrap_or("und")),
                    sidecar.format.extension().to_ascii_uppercase(),
                    name
                )
            }
            Some(Row::Online(row)) => {
                let result = &self.results[row];
                let rating = result
                    .rating
                    .map(|rating| format!("{rating:.1}"))
                    .unwrap_or_else(|| "-".to_owned());
                format!(
                    "Online · {} · {} · {rating} · {} downloads · {}",
                    language_label(&result.language),
                    result.format.extension().to_ascii_uppercase(),
                    result.downloads,
                    result.file_name
                )
            }
            None => String::new(),
        }
    }

    /// One-line state label for the list area, empty when rows are shown.
    pub fn status_text(&self) -> &'static str {
        if self.loading {
            "Searching subtitles..."
        } else if self.is_empty() {
            "No subtitles found"
        } else {
            ""
        }
    }

    // ---- actions -------------------------------------------------------------

    fn push(&mut self, event: SubtitleSearchEvent) {
        self.events.push(event);
    }

    /// Validate the form and queue a search. Stale online results are dropped.
    pub fn search(&mut self) -> bool {
        let query = self.query();
        if query.filename.is_empty() {
            self.error = Some("Enter a file name to search".into());
            return false;
        }
        self.error = None;
        self.loading = true;
        self.results.clear();
        self.cursor = 0;
        self.clamp_cursor();
        self.push(SubtitleSearchEvent::Search(query));
        true
    }

    /// Queue a download for the selected online row.
    pub fn download_selected(&mut self) -> bool {
        match self.row(self.cursor) {
            Some(Row::Online(index)) => {
                self.push(SubtitleSearchEvent::Download(self.results[index].file_id));
                true
            }
            _ => false,
        }
    }

    pub fn select_row(&mut self, index: usize) -> bool {
        if self.row(index).is_none() {
            return false;
        }
        self.cursor = index;
        true
    }

    pub fn move_cursor(&mut self, step: isize) -> bool {
        let count = self.row_count();
        if count == 0 {
            return false;
        }
        self.cursor = (self.cursor as isize + step).clamp(0, count as isize - 1) as usize;
        true
    }

    pub fn begin_edit(&mut self, field: SearchField) {
        self.field = Some(field);
        self.error = None;
    }

    /// Discard the active field draft and any in-flight search state.
    pub fn cancel(&mut self) {
        if let Some(field) = self.field.take() {
            self.field_mut(field).cancel();
        }
        self.loading = false;
        self.error = None;
    }

    pub fn close(&mut self) {
        self.cancel();
        self.push(SubtitleSearchEvent::Close);
    }

    /// `true` means the panel consumed the key; the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control
            && !keystroke.modifiers.alt
            && !keystroke.modifiers.platform;

        if let Some(field) = self.field {
            match key {
                "tab" => {
                    self.field = Some(next_field(field, keystroke.modifiers.shift));
                    return true;
                }
                "escape" | "esc" => {
                    self.cancel();
                    return true;
                }
                _ => {}
            }
            let edit = text_edit::key_edit(&typed_key(keystroke), ctrl, keystroke.modifiers.shift);
            match edit {
                KeyEdit::Submit => {
                    self.search();
                    return true;
                }
                KeyEdit::Cancel => {
                    self.cancel();
                    return true;
                }
                KeyEdit::None | KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste => return true,
                _ => {
                    self.field_mut(field).apply(edit, "");
                    self.error = None;
                    return true;
                }
            }
        }

        if key == "tab" {
            self.begin_edit(if keystroke.modifiers.shift {
                SearchField::Episode
            } else {
                SearchField::Language
            });
            return true;
        }

        match key {
            "up" => self.move_cursor(-1),
            "down" => self.move_cursor(1),
            "pageup" => self.move_cursor(-(PAGE_SIZE as isize)),
            "pagedown" => self.move_cursor(PAGE_SIZE as isize),
            "home" => self.select_row(0),
            "end" => self.select_row(self.row_count().saturating_sub(1)),
            "enter" | "return" => self.activate_row(),
            "escape" | "esc" => {
                self.close();
                true
            }
            _ => false,
        }
    }

    // ---- internals -----------------------------------------------------------

    fn field_mut(&mut self, field: SearchField) -> &mut TextEditState {
        match field {
            SearchField::Language => &mut self.language,
            SearchField::Filename => &mut self.filename,
            SearchField::Season => &mut self.season,
            SearchField::Episode => &mut self.episode,
        }
    }

    fn row_count(&self) -> usize {
        self.local.len() + self.results.len()
    }

    fn row(&self, index: usize) -> Option<Row> {
        if index < self.local.len() {
            return Some(Row::Local(index));
        }
        let index = index.checked_sub(self.local.len())?;
        self.results.get(index).map(|_| Row::Online(index))
    }

    fn clamp_cursor(&mut self) {
        self.cursor = self.cursor.min(self.row_count().saturating_sub(1));
    }

    fn activate_row(&mut self) -> bool {
        match self.row(self.cursor) {
            Some(Row::Local(index)) => {
                self.push(SubtitleSearchEvent::SelectLocal(
                    self.local[index].path.clone(),
                ));
                true
            }
            Some(Row::Online(_)) => self.download_selected(),
            None => false,
        }
    }
}

/// Common ISO 639-2/T codes; unknown input is shown as-is.
pub fn language_label(code: &str) -> &str {
    match code.trim().to_ascii_lowercase().as_str() {
        "eng" => "English",
        "fra" | "fre" => "French",
        "spa" => "Spanish",
        "por" => "Portuguese",
        "deu" | "ger" => "German",
        "ita" => "Italian",
        "jpn" => "Japanese",
        "kor" => "Korean",
        "zho" | "chi" => "Chinese",
        "rus" => "Russian",
        "nld" | "dut" => "Dutch",
        "pol" => "Polish",
        "ara" => "Arabic",
        "hin" => "Hindi",
        "heb" => "Hebrew",
        "tur" => "Turkish",
        "tha" => "Thai",
        "vie" => "Vietnamese",
        "ind" => "Indonesian",
        "swe" => "Swedish",
        "dan" => "Danish",
        "nor" => "Norwegian",
        "fin" => "Finnish",
        "hun" => "Hungarian",
        "ces" | "cze" => "Czech",
        "ell" | "gre" => "Greek",
        "ukr" => "Ukrainian",
        "fas" | "per" => "Persian",
        "ron" | "rum" => "Romanian",
        "cat" => "Catalan",
        "hrv" => "Croatian",
        "srp" => "Serbian",
        "bul" => "Bulgarian",
        _ => code,
    }
}

fn next_field(field: SearchField, back: bool) -> SearchField {
    match (field, back) {
        (SearchField::Language, false) => SearchField::Filename,
        (SearchField::Filename, false) => SearchField::Season,
        (SearchField::Season, false) => SearchField::Episode,
        (SearchField::Episode, false) => SearchField::Language,
        (SearchField::Language, true) => SearchField::Episode,
        (SearchField::Filename, true) => SearchField::Language,
        (SearchField::Season, true) => SearchField::Filename,
        (SearchField::Episode, true) => SearchField::Season,
    }
}

/// Prefer the typed character so shifted letters reach the field.
fn typed_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(text) = keystroke.key_char.as_deref() {
            if text.chars().count() == 1 {
                return text.to_owned();
            }
        }
        if keystroke.key.chars().count() == 1 {
            let ch = keystroke.key.chars().next().unwrap();
            return if keystroke.modifiers.shift {
                ch.to_ascii_uppercase().to_string()
            } else {
                ch.to_string()
            };
        }
    }
    keystroke.key.clone()
}

impl Render for SubtitleSearchView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = (0..self.row_count())
            .map(|index| self.row_view(index, cx))
            .collect::<Vec<_>>();
        let status = self.status_text();
        let error = self.error.clone().unwrap_or_default();

        div()
            .occlude()
            .w(px(720.0))
            .max_w(relative(0.94))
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
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(16.0))
                    .py(px(12.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Subtitles"),
                            )
                            .child(div().text_size(px(10.5)).text_color(rgb(TEXT_DIM)).child(
                                format!(
                                    "{} local · {} online",
                                    self.local.len(),
                                    self.results.len()
                                ),
                            )),
                    )
                    .child(button(
                        "subtitle-search-close",
                        "\u{d7}",
                        true,
                        cx,
                        |this, _| this.close(),
                    )),
            )
            .when(!self.has_api_key, |this| {
                this.child(
                    div()
                        .px(px(16.0))
                        .py(px(6.0))
                        .bg(rgb(SURFACE_ALT))
                        .border_b_1()
                        .border_color(rgb(BORDER))
                        .text_size(px(10.5))
                        .text_color(rgb(SECONDARY))
                        .child("Online search needs an OpenSubtitles API key"),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(16.0))
                    .py(px(8.0))
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(self.text_field(
                        "subtitle-search-language",
                        SearchField::Language,
                        Some(80.0),
                        cx,
                    ))
                    .child(self.text_field(
                        "subtitle-search-filename",
                        SearchField::Filename,
                        None,
                        cx,
                    ))
                    .child(self.text_field(
                        "subtitle-search-season",
                        SearchField::Season,
                        Some(56.0),
                        cx,
                    ))
                    .child(self.text_field(
                        "subtitle-search-episode",
                        SearchField::Episode,
                        Some(56.0),
                        cx,
                    ))
                    .child(button(
                        "subtitle-search-submit",
                        "Search",
                        true,
                        cx,
                        |this, _| {
                            this.search();
                        },
                    )),
            )
            .when(self.error.is_some(), |this| {
                this.child(
                    div()
                        .px(px(16.0))
                        .py(px(5.0))
                        .text_size(px(10.5))
                        .text_color(rgb(DANGER))
                        .child(error),
                )
            })
            .child(
                div()
                    .id("subtitle-search-list")
                    .flex_1()
                    .min_h(px(0.0))
                    .max_h(px(320.0))
                    .overflow_y_scroll()
                    .px(px(8.0))
                    .py(px(6.0))
                    .children(rows),
            )
            .when(!status.is_empty(), |this| {
                this.child(
                    div()
                        .h(px(48.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .text_size(px(11.5))
                        .text_color(rgb(TEXT_DIM))
                        .child(status),
                )
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .px(px(16.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .flex_1()
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_DIM))
                            .child("Tab edits · Up/Down rows · Enter use · Esc close"),
                    )
                    .child(button(
                        "subtitle-search-download",
                        "Download",
                        self.selected_result().is_some(),
                        cx,
                        |this, _| {
                            this.download_selected();
                        },
                    )),
            )
    }
}

impl SubtitleSearchView {
    fn row_view(&self, index: usize, cx: &Context<Self>) -> gpui::AnyElement {
        let selected = self.cursor == index;
        div()
            .id(ElementId::named_usize("subtitle-search-row", index))
            .min_h(px(34.0))
            .mb(px(2.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .bg(if selected {
                rgb(SURFACE_HOVER)
            } else {
                rgb(SURFACE_ALT)
            })
            .border_l_2()
            .border_color(if selected {
                rgb(ACCENT)
            } else {
                rgb(SURFACE_ALT)
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.select_row(index);
                cx.notify();
            }))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .text_size(px(11.5))
                    .text_color(rgb(TEXT))
                    .child(self.row_text(index)),
            )
            .into_any_element()
    }

    fn text_field(
        &self,
        id: &'static str,
        field: SearchField,
        width: Option<f32>,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let state = match field {
            SearchField::Language => &self.language,
            SearchField::Filename => &self.filename,
            SearchField::Season => &self.season,
            SearchField::Episode => &self.episode,
        };
        let focused = self.field == Some(field);
        let placeholder = state.text().is_empty();
        let text = if placeholder {
            state.placeholder().to_owned()
        } else {
            state.text().to_owned()
        };
        div()
            .id(ElementId::Name(id.into()))
            .h(px(28.0))
            .when_some(width, |this, width| this.w(px(width)))
            .when(width.is_none(), |this| this.flex_1().min_w(px(0.0)))
            .px(px(8.0))
            .rounded_sm()
            .bg(if focused {
                rgb(SURFACE_HOVER)
            } else {
                rgb(SURFACE_ALT)
            })
            .border_1()
            .border_color(rgb(if focused { ACCENT } else { BORDER }))
            .flex()
            .items_center()
            .text_size(px(11.5))
            .text_color(if placeholder {
                rgb(TEXT_DIM)
            } else {
                rgb(TEXT)
            })
            .child(text)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.begin_edit(field);
                cx.notify();
            }))
    }
}

fn button(
    id: &'static str,
    label: &str,
    enabled: bool,
    cx: &Context<SubtitleSearchView>,
    on_click: impl Fn(&mut SubtitleSearchView, &mut App) + 'static,
) -> gpui::Stateful<gpui::Div> {
    div()
        .id(ElementId::Name(id.into()))
        .h(px(28.0))
        .px(px(10.0))
        .rounded_md()
        .bg(if enabled {
            rgb(SURFACE_ALT)
        } else {
            rgb(SURFACE_DISABLED)
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.0))
        .text_color(if enabled { rgb(TEXT) } else { rgb(MUTED) })
        .when(enabled, |this| {
            this.cursor_pointer()
                .hover(|style| style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT)))
        })
        .child(label.to_owned())
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this, cx);
        }))
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::subtitle_search::{SubtitleFormat, TextEncoding};

    use super::*;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn result(id: u64, language: &str, name: &str) -> SubtitleResult {
        SubtitleResult {
            file_id: id,
            language: language.to_owned(),
            format: SubtitleFormat::Srt,
            rating: Some(8.5),
            downloads: 42,
            file_name: name.to_owned(),
            moviehash_match: false,
        }
    }

    fn sidecar(name: &str, language: &str) -> SubtitleCandidate {
        SubtitleCandidate {
            path: PathBuf::from(name),
            language: Some(language.to_owned()),
            format: SubtitleFormat::Srt,
            forced: false,
            sdh: false,
            encoding: TextEncoding::Utf8,
        }
    }

    #[test]
    fn query_is_built_from_the_auto_filled_form_and_search_emits() {
        let mut view = SubtitleSearchView::new();
        view.set_media_path(Path::new("Show.S02E05.mkv"));
        assert_eq!(view.filename_text(), "Show.S02E05.mkv");
        assert_eq!(view.language_text(), "eng");
        view.set_season_episode(Some(2), Some(5));

        let query = view.query();
        assert_eq!(query.filename, "Show.S02E05.mkv");
        assert_eq!(query.language, "eng");
        assert_eq!((query.season, query.episode), (Some(2), Some(5)));
        assert!(query.hash.is_none());

        assert!(view.search());
        assert!(view.is_loading());
        assert_eq!(view.events(), vec![SubtitleSearchEvent::Search(query)]);
    }

    #[test]
    fn download_local_selection_and_close_emit_events() {
        let mut view = SubtitleSearchView::new();
        view.set_local_sidecars(vec![sidecar("movie.en.srt", "eng")]);
        view.set_results(vec![result(7, "eng", "a.srt"), result(9, "fra", "b.srt")]);

        assert!(view.select_row(2));
        assert_eq!(view.selected_result().unwrap().file_id, 9);
        assert!(view.download_selected());

        assert!(view.select_row(0));
        assert_eq!(
            view.selected_local().unwrap().path,
            PathBuf::from("movie.en.srt")
        );
        assert!(view.handle_key(&key("enter")));

        view.close();
        assert_eq!(
            view.events(),
            vec![
                SubtitleSearchEvent::Download(9),
                SubtitleSearchEvent::SelectLocal(PathBuf::from("movie.en.srt")),
                SubtitleSearchEvent::Close,
            ]
        );
    }

    #[test]
    fn keyboard_navigation_and_field_editing_work() {
        let mut view = SubtitleSearchView::new();
        view.set_results(vec![result(1, "eng", "a.srt"), result(2, "eng", "b.srt")]);

        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.active_field(), Some(SearchField::Language));
        assert!(view.handle_key(&key("shift-tab")));
        assert_eq!(view.active_field(), Some(SearchField::Episode));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.active_field(), None);

        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), Some(1));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), Some(1), "clamped at the end");
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.cursor(), Some(0));
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.cursor(), Some(1));
        assert!(!view.handle_key(&key("f5")), "other keys bubble");

        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.events(), vec![SubtitleSearchEvent::Download(2)]);
    }

    #[test]
    fn selection_and_feeds_clamp_when_lists_shrink() {
        let mut view = SubtitleSearchView::new();
        view.set_local_sidecars(vec![sidecar("movie.en.srt", "eng")]);
        view.set_results(vec![result(1, "eng", "a.srt"), result(2, "fra", "b.srt")]);
        assert_eq!(view.cursor(), Some(0));

        assert!(!view.select_row(3));
        assert!(view.select_row(2));
        view.set_results(vec![result(1, "eng", "a.srt")]);
        assert_eq!(view.cursor(), Some(1));
        assert!(view.selected_result().is_some());
        view.set_local_sidecars(Vec::new());
        assert_eq!(view.cursor(), Some(0));
        view.set_results(Vec::new());
        assert_eq!(view.cursor(), None);
        assert!(!view.move_cursor(1));
        assert!(!view.select_row(0));
    }

    #[test]
    fn empty_loading_error_and_api_key_states_are_reported() {
        let mut view = SubtitleSearchView::new();
        assert!(view.is_empty());
        assert_eq!(view.status_text(), "No subtitles found");
        assert!(!view.has_api_key());

        view.set_loading(true);
        assert!(view.is_loading());
        assert_eq!(view.status_text(), "Searching subtitles...");
        view.set_error(Some("rate limited".into()));
        assert_eq!(view.error(), Some("rate limited"));

        view.set_api_key_available(true);
        assert!(view.has_api_key());
        view.set_results(vec![result(1, "eng", "a.srt")]);
        view.set_loading(false);
        view.set_error(None);
        assert!(!view.is_empty());
        assert_eq!(view.status_text(), "");
        assert_eq!(view.error(), None);
    }

    #[test]
    fn language_and_row_display_include_all_result_fields() {
        assert_eq!(language_label("eng"), "English");
        assert_eq!(language_label("FRA"), "French");
        assert_eq!(language_label("zzz"), "zzz");

        let mut view = SubtitleSearchView::new();
        view.set_results(vec![result(7, "eng", "movie.en.srt")]);
        let online = view.row_text(0);
        assert!(online.starts_with("Online · English · SRT · 8.5 · 42 downloads · movie.en.srt"));

        view.set_local_sidecars(vec![sidecar("movie.fr.srt", "fra")]);
        let local = view.row_text(0);
        assert!(local.starts_with("Local · French · SRT · movie.fr.srt"));
        assert_eq!(view.row_text(3), "");
    }

    #[test]
    fn cancel_restores_the_draft_and_clears_pending_state() {
        let mut view = SubtitleSearchView::new();
        view.begin_edit(SearchField::Season);
        for ch in "12".chars() {
            assert!(view.handle_key(&key(&ch.to_string())));
        }
        assert_eq!(view.season_text(), "12");

        view.set_loading(true);
        view.set_error(Some("failed".into()));
        view.cancel();
        assert_eq!(view.season_text(), "");
        assert_eq!(view.active_field(), None);
        assert!(!view.is_loading());
        assert_eq!(view.error(), None);
        assert!(view.events().is_empty());
    }

    #[test]
    fn empty_form_refuses_search_without_an_event() {
        let mut view = SubtitleSearchView::new();
        assert!(!view.search());
        assert!(view.error().is_some());
        assert!(view.events().is_empty());

        view.set_filename("movie.mkv");
        assert!(view.search());
        assert_eq!(view.error(), None);
    }
}
