//! Host-driven GPUI metadata editor view.
//!
//! The view wraps [`MetadataEditModel`] and a host-supplied candidate list. It
//! owns drafts, focus, candidate navigation and a queue of
//! [`MetadataEditEvent`]s; the host owns the database, NFO sidecars, artwork
//! files and provider HTTP. Save returns a [`MetadataWritePlan`] instead of
//! performing any I/O.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{
    div, px, rgb, rgba, AnyElement, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render,
    Window,
};

use crate::library::{LocalMetadata, MediaKind};
use crate::match_model::{MatchCandidate, ProviderId};
use crate::metadata_edit::{
    self, ArtworkKind, ArtworkRef, EditableMetadata, Field, FieldValue, MetadataEditModel,
    NfoWritePlan, MAX_RATING, MAX_RUNTIME_SECS, MAX_YEAR, MIN_YEAR,
};
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const DRAFT_BYTES: usize = metadata_edit::MAX_OVERVIEW_BYTES;

/// Everything the host must write when the user saves. The view never opens a
/// file, socket or database handle itself.
#[derive(Debug, Clone, PartialEq)]
pub struct MetadataWritePlan {
    /// Revision the editor was opened at, for optimistic concurrency.
    pub revision: u64,
    /// Merged library record for the database.
    pub metadata: LocalMetadata,
    /// Sanitised sidecar fields for the NFO writer.
    pub nfo: NfoWritePlan,
    /// Provider identity of the manually selected match, if any.
    pub match_key: Option<ProviderId>,
}

/// Effects the host must carry out.
// The host contract requires owned values in Save/SelectMatch; boxing changes it.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum MetadataEditEvent {
    Save(MetadataWritePlan),
    Revert,
    Undo,
    Redo,
    SearchMatch(String),
    SelectMatch(MatchCandidate),
    ClearMatch,
    Close,
    OpenArtwork(ArtworkKind),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Nav {
    Title,
    OriginalTitle,
    SortTitle,
    Year,
    Overview,
    Tagline,
    Genres,
    Studios,
    Runtime,
    Rating,
    Premiered,
    ProviderIds,
    Artwork,
    Search,
    Candidates,
}

impl Nav {
    const ALL: [Self; 15] = [
        Self::Title,
        Self::OriginalTitle,
        Self::SortTitle,
        Self::Year,
        Self::Overview,
        Self::Tagline,
        Self::Genres,
        Self::Studios,
        Self::Runtime,
        Self::Rating,
        Self::Premiered,
        Self::ProviderIds,
        Self::Artwork,
        Self::Search,
        Self::Candidates,
    ];

    fn field(self) -> Option<Field> {
        match self {
            Self::Title => Some(Field::Title),
            Self::OriginalTitle => Some(Field::OriginalTitle),
            Self::SortTitle => Some(Field::SortTitle),
            Self::Year => Some(Field::Year),
            Self::Overview => Some(Field::Overview),
            Self::Tagline => Some(Field::Tagline),
            Self::Genres => Some(Field::Genres),
            Self::Studios => Some(Field::Studios),
            Self::Runtime => Some(Field::RuntimeSecs),
            Self::Rating => Some(Field::Rating),
            Self::Premiered => Some(Field::Premiered),
            Self::ProviderIds => Some(Field::ProviderIds),
            Self::Artwork => Some(Field::Artwork),
            Self::Search | Self::Candidates => None,
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Title => "Title",
            Self::OriginalTitle => "Original title",
            Self::SortTitle => "Sort title",
            Self::Year => "Year",
            Self::Overview => "Overview",
            Self::Tagline => "Tagline",
            Self::Genres => "Genres",
            Self::Studios => "Studios",
            Self::Runtime => "Runtime (seconds)",
            Self::Rating => "Rating (0–10)",
            Self::Premiered => "Premiered (YYYY-MM-DD)",
            Self::ProviderIds => "Provider IDs",
            Self::Artwork => "Artwork (kind:reference)",
            Self::Search => "Find match",
            Self::Candidates => "Matches",
        }
    }

    fn index(self) -> usize {
        Self::ALL.iter().position(|&nav| nav == self).unwrap_or(0)
    }
}

/// GPUI shell around one item's edit session.
pub struct MetadataEditView {
    base: LocalMetadata,
    model: MetadataEditModel,
    drafts: BTreeMap<Field, TextEditState>,
    focus: usize,
    match_search: TextEditState,
    candidates: Vec<MatchCandidate>,
    candidate_cursor: Option<usize>,
    selected_match: Option<ProviderId>,
    errors: BTreeMap<Field, String>,
    events: Vec<MetadataEditEvent>,
    confirm_close: bool,
    now_ms: Option<u64>,
}

impl MetadataEditView {
    pub fn new(base: LocalMetadata, revision: u64) -> Self {
        let mut this = Self {
            base: base.clone(),
            model: MetadataEditModel::new(base, revision),
            drafts: BTreeMap::new(),
            focus: 0,
            match_search: TextEditState::with_limits(
                "Search title or ID",
                DRAFT_BYTES,
                DRAFT_BYTES,
            ),
            candidates: Vec::new(),
            candidate_cursor: None,
            selected_match: None,
            errors: BTreeMap::new(),
            events: Vec::new(),
            confirm_close: false,
            now_ms: None,
        };
        this.sync_drafts();
        this
    }

    /// Replace the item and revision, discarding all local edits.
    pub fn set_metadata(&mut self, base: LocalMetadata, revision: u64) {
        self.base = base.clone();
        self.model = MetadataEditModel::new(base, revision);
        self.drafts.clear();
        self.errors.clear();
        self.candidates.clear();
        self.candidate_cursor = None;
        self.selected_match = None;
        self.confirm_close = false;
        self.focus = 0;
        self.match_search.set_text("");
        self.sync_drafts();
    }

    /// Host-fed match offers. Invalid offers are dropped before display.
    pub fn set_candidates(&mut self, candidates: Vec<MatchCandidate>) {
        self.candidates = candidates
            .into_iter()
            .filter(|candidate| candidate.validate().is_ok())
            .collect();
        self.candidate_cursor = (!self.candidates.is_empty()).then_some(0);
    }

    /// Inject the clock used for undo coalescing (Unix epoch milliseconds).
    pub fn set_now_ms(&mut self, now_ms: u64) {
        self.now_ms = Some(now_ms);
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<MetadataEditEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn current(&self) -> &EditableMetadata {
        self.model.current()
    }

    pub fn revision(&self) -> u64 {
        self.model.revision()
    }

    pub fn is_dirty(&self) -> bool {
        self.model.is_dirty()
    }

    pub fn confirming_close(&self) -> bool {
        self.confirm_close
    }

    pub fn validation_errors(&self) -> &BTreeMap<Field, String> {
        &self.errors
    }

    pub fn selected_match(&self) -> Option<&ProviderId> {
        self.selected_match.as_ref()
    }

    pub fn focused_field(&self) -> Option<Field> {
        Nav::ALL[self.focus].field()
    }

    pub fn focus_search(&mut self) {
        self.focus = Nav::Search.index();
    }

    pub fn focus_candidates(&mut self) {
        self.focus = Nav::Candidates.index();
    }

    /// Queue a save plan. Blocked while any field shows a validation error.
    pub fn save(&mut self) -> bool {
        self.commit_focused();
        if !self.is_dirty() || !self.errors.is_empty() {
            return false;
        }
        let current = self.model.current().clone();
        let mut metadata = self.base.clone();
        metadata.title = current.title.clone();
        metadata.year = current.year;
        metadata.plot = current.overview.clone();
        metadata.genres = current.genres.clone();
        metadata.runtime_secs = current.runtime_secs;
        metadata.provider_ids = current
            .provider_ids
            .iter()
            .map(|id| (id.provider.as_str().to_owned(), id.id.clone()))
            .collect();
        metadata.artwork = current
            .artwork
            .iter()
            .map(|art| PathBuf::from(&art.reference))
            .collect();
        let plan = MetadataWritePlan {
            revision: self.model.revision(),
            metadata,
            nfo: self.model.nfo_plan(),
            match_key: self.selected_match.clone(),
        };
        self.push(MetadataEditEvent::Save(plan));
        true
    }

    /// Restore the loaded baseline and clear pending drafts and errors.
    pub fn revert(&mut self) -> bool {
        let was_dirty = self.is_dirty();
        self.model.revert_all(self.stamp());
        self.errors.clear();
        self.confirm_close = false;
        self.sync_drafts();
        if was_dirty {
            self.push(MetadataEditEvent::Revert);
        }
        was_dirty
    }

    pub fn undo(&mut self) -> bool {
        let changed = self.model.undo();
        if changed {
            self.push(MetadataEditEvent::Undo);
            self.errors.clear();
            self.sync_drafts();
        }
        changed
    }

    pub fn redo(&mut self) -> bool {
        let changed = self.model.redo();
        if changed {
            self.push(MetadataEditEvent::Redo);
            self.errors.clear();
            self.sync_drafts();
        }
        changed
    }

    pub fn select_match(&mut self, candidate: MatchCandidate) {
        if candidate.validate().is_err() {
            return;
        }
        let key = candidate.key.clone();
        self.push(MetadataEditEvent::SelectMatch(candidate));
        self.selected_match = Some(key.clone());
        let mut ids = self.model.current().provider_ids.clone();
        ids.retain(|id| id.provider != key.provider);
        ids.push(key);
        let _ = self.model.set_provider_ids(ids, self.stamp());
        self.errors.remove(&Field::ProviderIds);
        let text = field_string(self.model.current(), Field::ProviderIds);
        self.draft_mut(Field::ProviderIds).set_text(&text);
    }

    pub fn clear_match(&mut self) {
        self.selected_match = None;
        self.push(MetadataEditEvent::ClearMatch);
    }

    pub fn open_artwork(&mut self, kind: ArtworkKind) {
        self.push(MetadataEditEvent::OpenArtwork(kind));
    }

    /// Apply a host-picked artwork file to one kind.
    pub fn set_artwork_reference(&mut self, kind: ArtworkKind, reference: &str) {
        let now = self.stamp();
        if self
            .model
            .select_artwork(kind, Some(reference), now)
            .is_ok()
        {
            self.sync_drafts();
        }
    }

    /// Escape on a dirty form warns once; a second Escape closes it.
    pub fn request_close(&mut self) {
        self.commit_focused();
        if self.is_dirty() && !self.confirm_close {
            self.confirm_close = true;
        } else {
            self.push(MetadataEditEvent::Close);
            self.confirm_close = false;
        }
    }

    /// Return `true` when the view consumed the key.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;
        let alt = keystroke.modifiers.alt;
        let nav = Nav::ALL[self.focus];

        if ctrl && !alt {
            if shift && key.eq_ignore_ascii_case("z") {
                return self.redo();
            }
            if key.eq_ignore_ascii_case("z") {
                return self.undo();
            }
            if key.eq_ignore_ascii_case("y") {
                return self.redo();
            }
            if key.eq_ignore_ascii_case("s") {
                self.save();
                return true;
            }
            if key.eq_ignore_ascii_case("a") {
                if let Some(field) = nav.field() {
                    self.draft_mut(field).select_all();
                } else if nav == Nav::Search {
                    self.match_search.select_all();
                }
                return true;
            }
            return false;
        }

        match key {
            "tab" => {
                self.commit_focused();
                let step = if shift { Nav::ALL.len() - 1 } else { 1 };
                self.focus = (self.focus + step) % Nav::ALL.len();
                return true;
            }
            "enter" | "return" => {
                match nav {
                    Nav::Search => {
                        self.match_search.submit();
                        let query = self.match_search.committed().to_owned();
                        self.push(MetadataEditEvent::SearchMatch(query));
                        self.focus = Nav::Candidates.index();
                    }
                    Nav::Candidates => {
                        if let Some(index) = self.candidate_cursor {
                            if let Some(candidate) = self.candidates.get(index).cloned() {
                                self.select_match(candidate);
                            }
                        }
                    }
                    _ => {
                        self.commit_focused();
                        if nav == Nav::Artwork {
                            self.save();
                        } else {
                            self.focus += 1;
                        }
                    }
                }
                return true;
            }
            "escape" | "esc" => {
                self.request_close();
                return true;
            }
            "up" | "down" if nav == Nav::Candidates => {
                if !self.candidates.is_empty() {
                    let step = if key == "up" {
                        self.candidates.len() - 1
                    } else {
                        1
                    };
                    let current = self.candidate_cursor.unwrap_or(0);
                    self.candidate_cursor = Some((current + step) % self.candidates.len());
                }
                return true;
            }
            _ => {}
        }

        if alt || keystroke.modifiers.platform {
            return false;
        }
        let edit = text_edit::key_edit(&search_key(keystroke), false, shift);
        if edit == KeyEdit::None || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste) {
            return false;
        }
        if let Some(field) = nav.field() {
            self.draft_mut(field).apply(edit, "");
            self.commit_field(field, false);
            return true;
        }
        if nav == Nav::Search {
            self.match_search.apply(edit, "");
            return true;
        }
        false
    }

    fn push(&mut self, event: MetadataEditEvent) {
        self.events.push(event);
    }

    fn stamp(&self) -> u64 {
        self.now_ms.unwrap_or_else(|| {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|elapsed| elapsed.as_millis() as u64)
                .unwrap_or(0)
        })
    }

    fn draft(&self, field: Field) -> &TextEditState {
        self.drafts
            .get(&field)
            .expect("every field draft is created at construction")
    }

    fn draft_mut(&mut self, field: Field) -> &mut TextEditState {
        self.drafts
            .entry(field)
            .or_insert_with(|| TextEditState::with_limits("", DRAFT_BYTES, DRAFT_BYTES))
    }

    fn sync_drafts(&mut self) {
        for &field in &Field::ALL {
            let text = field_string(self.model.current(), field);
            self.draft_mut(field).set_text(&text);
        }
    }

    fn commit_focused(&mut self) {
        if let Some(field) = Nav::ALL[self.focus].field() {
            self.commit_field(field, true);
        }
    }

    /// `normalize` rewrites the draft from the validated model value; keep it
    /// false while typing so comma-separated list drafts are not truncated.
    fn commit_field(&mut self, field: Field, normalize: bool) {
        let text = self.draft(field).text().to_owned();
        let now = self.stamp();
        let result = match field {
            Field::Title => self.model.set_title(optional(&text), now),
            Field::OriginalTitle => self.model.set_original_title(optional(&text), now),
            Field::SortTitle => self.model.set_sort_title(optional(&text), now),
            Field::Overview => self.model.set_overview(optional(&text), now),
            Field::Tagline => self.model.set_tagline(optional(&text), now),
            Field::Premiered => self.model.set_premiered(optional(&text), now),
            Field::Year => self.model.set_year(parse_opt(&text), now),
            Field::RuntimeSecs => self.model.set_runtime(parse_opt(&text), now),
            Field::Rating => self.model.set_rating(parse_opt(&text), now),
            Field::Genres => self.model.set_genres(parse_list(&text), now),
            Field::Studios => self.model.set_studios(parse_list(&text), now),
            Field::ProviderIds => self.model.set_provider_ids(parse_ids(&text), now),
            Field::Artwork => self.model.set_artwork(parse_artwork(&text), now),
        };
        match result {
            Ok(()) => {
                self.errors.remove(&field);
                if normalize {
                    let normalized = field_string(self.model.current(), field);
                    self.draft_mut(field).set_text(&normalized);
                }
            }
            Err(err) => {
                self.errors.insert(field, err.to_string());
            }
        }
    }

    fn step(&mut self, field: Field, up: bool) {
        let dir = if up { 1.0 } else { -1.0 };
        let current = self.model.current();
        let next = match field {
            Field::Year => (current.year.unwrap_or(MIN_YEAR) as f64 + dir)
                .clamp(MIN_YEAR as f64, MAX_YEAR as f64),
            Field::RuntimeSecs => (current.runtime_secs.unwrap_or(0) as f64 + dir * 60.0)
                .clamp(0.0, MAX_RUNTIME_SECS as f64),
            Field::Rating => {
                (current.rating.unwrap_or(0.0) as f64 + dir * 0.5).clamp(0.0, MAX_RATING as f64)
            }
            _ => return,
        };
        let text = if field == Field::Rating {
            format!("{next:.1}")
        } else {
            format!("{}", next as u64)
        };
        self.draft_mut(field).set_text(&text);
        self.commit_field(field, true);
    }

    fn form(&self, cx: &Context<Self>) -> AnyElement {
        let mut list = div()
            .id("metadata-form-scroll")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .px(px(14.0))
            .py(px(6.0));
        for nav in Nav::ALL {
            list = list.child(self.nav_row(nav, cx));
        }
        list.into_any_element()
    }

    fn nav_row(&self, nav: Nav, cx: &Context<Self>) -> AnyElement {
        let focused = Nav::ALL[self.focus] == nav;
        let (label, control) = match nav {
            Nav::Title => (nav.label(), self.text_control(Field::Title, focused)),
            Nav::OriginalTitle => (
                nav.label(),
                self.text_control(Field::OriginalTitle, focused),
            ),
            Nav::SortTitle => (nav.label(), self.text_control(Field::SortTitle, focused)),
            Nav::Overview => (nav.label(), self.text_control(Field::Overview, focused)),
            Nav::Tagline => (nav.label(), self.text_control(Field::Tagline, focused)),
            Nav::Premiered => (nav.label(), self.text_control(Field::Premiered, focused)),
            Nav::Year => (nav.label(), self.stepper_control(Field::Year, focused, cx)),
            Nav::Runtime => (
                nav.label(),
                self.stepper_control(Field::RuntimeSecs, focused, cx),
            ),
            Nav::Rating => (
                nav.label(),
                self.stepper_control(Field::Rating, focused, cx),
            ),
            Nav::Genres | Nav::Studios | Nav::ProviderIds | Nav::Artwork => {
                (nav.label(), self.chips_control(nav, focused, cx))
            }
            Nav::Search => (nav.label(), self.search_control(focused)),
            Nav::Candidates => (nav.label(), self.candidates_control(cx)),
        };

        let mut column = div().flex().flex_col().gap(px(3.0)).child(
            div()
                .text_size(px(11.0))
                .text_color(rgb(TEXT_DIM))
                .child(label),
        );
        if let Some(field) = nav.field() {
            if let Some(error) = self.errors.get(&field) {
                column = column.child(
                    div()
                        .text_size(px(10.0))
                        .text_color(rgb(DANGER))
                        .child(error.clone()),
                );
            }
        }

        div()
            .id(ElementId::Name(format!("metadata-nav-{nav:?}").into()))
            .py(px(5.0))
            .px(px(4.0))
            .rounded_md()
            .bg(if focused {
                rgb(SURFACE_ALT)
            } else {
                rgb(SURFACE)
            })
            .cursor_pointer()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.focus = nav.index();
                cx.notify();
            }))
            .child(column.child(control))
            .into_any_element()
    }

    fn text_control(&self, field: Field, focused: bool) -> AnyElement {
        let text = self.draft(field).text();
        let cursor = self.draft(field).cursor();
        let display = if focused {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            "—".to_owned()
        } else {
            text.to_owned()
        };
        let multiline = field == Field::Overview;
        div()
            .id(ElementId::Name(
                format!("metadata-field-{}", field.as_str()).into(),
            ))
            .w_full()
            .min_h(px(if multiline { 64.0 } else { 26.0 }))
            .px(px(8.0))
            .py(px(if multiline { 6.0 } else { 4.0 }))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
            .cursor_text()
            .text_size(px(12.0))
            .text_color(rgb(TEXT))
            .child(display)
            .into_any_element()
    }

    fn stepper_control(&self, field: Field, focused: bool, cx: &Context<Self>) -> AnyElement {
        let text = self.draft(field).text();
        let display = if text.is_empty() {
            "—".to_owned()
        } else {
            text.to_owned()
        };
        div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .child(
                div()
                    .id(ElementId::Name(
                        format!("metadata-field-{}", field.as_str()).into(),
                    ))
                    .min_w(px(92.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT))
                    .child(display),
            )
            .child(self.mini_button(
                format!("metadata-step-down-{}", field.as_str()),
                "−",
                cx,
                move |this| this.step(field, false),
            ))
            .child(self.mini_button(
                format!("metadata-step-up-{}", field.as_str()),
                "+",
                cx,
                move |this| this.step(field, true),
            ))
            .into_any_element()
    }

    fn chips_control(&self, nav: Nav, focused: bool, cx: &Context<Self>) -> AnyElement {
        let field = nav.field().expect("chip rows map to a model field");
        let current = self.model.current();
        let items: Vec<String> = match field {
            Field::Genres => current.genres.clone(),
            Field::Studios => current.studios.clone(),
            Field::ProviderIds => current.provider_ids.iter().map(ProviderId::label).collect(),
            Field::Artwork => current
                .artwork
                .iter()
                .map(|item| item.to_string())
                .collect(),
            _ => Vec::new(),
        };
        let mut chips = div().flex().items_center().gap(px(4.0)).overflow_hidden();
        for (index, item) in items.iter().enumerate() {
            chips = chips.child(
                div()
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded_full()
                    .bg(rgb(SURFACE_HOVER))
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT))
                    .child(item.clone()),
            );
            if field == Field::Artwork {
                if let Some(kind) = current.artwork.get(index).map(|item| item.kind) {
                    chips = chips.child(self.mini_button(
                        format!("metadata-artwork-open-{index}"),
                        "Open",
                        cx,
                        move |this| this.open_artwork(kind),
                    ));
                }
            }
        }
        let text = self.draft(field).text();
        let cursor = self.draft(field).cursor();
        let display = if focused {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            "Add values (comma separated)".to_owned()
        } else {
            text.to_owned()
        };
        div()
            .flex()
            .flex_col()
            .gap(px(4.0))
            .child(chips)
            .child(
                div()
                    .id(ElementId::Name(
                        format!("metadata-field-{}", field.as_str()).into(),
                    ))
                    .w_full()
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_md()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                    .cursor_text()
                    .text_size(px(11.0))
                    .text_color(if focused { rgb(TEXT) } else { rgb(TEXT_DIM) })
                    .child(display),
            )
            .into_any_element()
    }

    fn search_control(&self, focused: bool) -> AnyElement {
        let text = self.match_search.text();
        let cursor = self.match_search.cursor();
        let display = if focused && !text.is_empty() {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            self.match_search.placeholder().to_owned()
        } else {
            text.to_owned()
        };
        div()
            .id("metadata-match-search")
            .w_full()
            .px(px(8.0))
            .py(px(4.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
            .cursor_text()
            .text_size(px(12.0))
            .text_color(if text.is_empty() {
                rgb(TEXT_DIM)
            } else {
                rgb(TEXT)
            })
            .child(display)
            .into_any_element()
    }

    fn candidates_control(&self, cx: &Context<Self>) -> AnyElement {
        if self.candidates.is_empty() {
            return div()
                .py(px(10.0))
                .text_size(px(11.0))
                .text_color(rgb(TEXT_DIM))
                .child("No matches. Search above to ask the host for candidates.")
                .into_any_element();
        }
        let mut list = div()
            .id("metadata-candidates")
            .flex()
            .flex_col()
            .gap(px(2.0))
            .max_h(px(180.0))
            .overflow_y_scroll();
        for (index, candidate) in self.candidates.iter().enumerate() {
            let selected = self.selected_match.as_ref() == Some(&candidate.key);
            let cursor = self.candidate_cursor == Some(index);
            let year = candidate
                .year
                .map_or_else(|| "—".to_owned(), |year| year.to_string());
            list = list.child(
                div()
                    .id(ElementId::Name(
                        format!("metadata-candidate-{index}").into(),
                    ))
                    .px(px(8.0))
                    .py(px(5.0))
                    .rounded_md()
                    .border_1()
                    .border_color(if selected { rgb(ACCENT) } else { rgb(BORDER) })
                    .bg(if selected {
                        rgb(SURFACE_HOVER)
                    } else if cursor {
                        rgb(SURFACE_ALT)
                    } else {
                        rgb(BG)
                    })
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(6.0))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.candidate_cursor = Some(index);
                        if let Some(offer) = this.candidates.get(index).cloned() {
                            this.select_match(offer);
                        }
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .min_w(px(0.0))
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(rgb(TEXT))
                                    .child(candidate.label()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child(format!("{} · {}", kind_label(candidate.kind), year)),
                            ),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(if candidate.confidence >= 70 {
                                rgb(ACCENT_TEXT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .child(format!("{}%", candidate.confidence)),
                    ),
            );
        }
        list.into_any_element()
    }

    fn header(&self, cx: &Context<Self>) -> AnyElement {
        let subtitle = self
            .base
            .title
            .clone()
            .unwrap_or_else(|| "Unnamed item".to_owned());
        div()
            .px(px(16.0))
            .py(px(12.0))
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
                            .text_size(px(16.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Edit metadata"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(format!("{subtitle} · rev {}", self.model.revision())),
                    ),
            )
            .child(button("metadata-close", "Close", false, cx, |this, _| {
                this.request_close()
            }))
            .into_any_element()
    }

    fn warning(&self, cx: &Context<Self>) -> AnyElement {
        div()
            .mx(px(14.0))
            .mt(px(8.0))
            .px(px(10.0))
            .py(px(8.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(rgb(DANGER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(10.0))
            .text_size(px(11.0))
            .text_color(rgb(DANGER))
            .child("Unsaved changes — press Esc again to close without saving.")
            .child(button(
                "metadata-discard",
                "Discard",
                false,
                cx,
                |this, _| {
                    this.push(MetadataEditEvent::Close);
                    this.confirm_close = false;
                },
            ))
            .into_any_element()
    }

    fn footer(&self, cx: &Context<Self>) -> AnyElement {
        let errors = self.errors.len();
        let changes = self.model.diff().len();
        let summary = if errors > 0 {
            format!(
                "{errors} validation error{}",
                if errors == 1 { "" } else { "s" }
            )
        } else if changes > 0 {
            format!(
                "{changes} unsaved change{}",
                if changes == 1 { "" } else { "s" }
            )
        } else {
            "No unsaved changes".to_owned()
        };
        div()
            .px(px(14.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .when(self.is_dirty(), |this| {
                        this.child(div().size(px(6.0)).rounded_full().bg(rgb(ACCENT)))
                    })
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if self.is_dirty() {
                                rgb(ACCENT_TEXT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .child(summary),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(button("metadata-undo", "Undo", false, cx, |this, _| {
                        this.undo();
                    }))
                    .child(button("metadata-redo", "Redo", false, cx, |this, _| {
                        this.redo();
                    }))
                    .child(button(
                        "metadata-clear-match",
                        "Clear match",
                        false,
                        cx,
                        |this, _| this.clear_match(),
                    ))
                    .child(button("metadata-revert", "Revert", false, cx, |this, _| {
                        this.revert();
                    }))
                    .child(button("metadata-save", "Save", true, cx, |this, _| {
                        this.save();
                    })),
            )
            .into_any_element()
    }

    fn mini_button(
        &self,
        id: String,
        label: &'static str,
        cx: &Context<Self>,
        action: impl Fn(&mut Self) + 'static,
    ) -> AnyElement {
        div()
            .id(ElementId::Name(id.into()))
            .h(px(22.0))
            .px(px(6.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.0))
            .text_color(rgb(TEXT))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(SURFACE_HOVER)))
            .child(label)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                action(this);
                cx.notify();
            }))
            .into_any_element()
    }
}

impl Render for MetadataEditView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x000000b4))
            .font_family("Geist")
            .text_color(rgb(TEXT))
            .child(
                div()
                    .occlude()
                    .w(px(580.0))
                    .max_h(px(720.0))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_lg()
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .child(self.header(cx))
                    .when(self.confirm_close, |this| this.child(self.warning(cx)))
                    .child(self.form(cx))
                    .child(self.footer(cx)),
            )
    }
}

fn button(
    id: &'static str,
    label: &'static str,
    accent: bool,
    cx: &Context<MetadataEditView>,
    on_click: impl Fn(&mut MetadataEditView, &mut gpui::App) + 'static,
) -> AnyElement {
    div()
        .id(id)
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
            on_click(this, cx);
        }))
        .into_any_element()
}

fn optional(text: &str) -> Option<&str> {
    (!text.trim().is_empty()).then_some(text)
}

fn parse_opt<T: std::str::FromStr>(text: &str) -> Option<T> {
    text.trim().parse().ok()
}

fn parse_list(text: &str) -> Vec<String> {
    text.split(',')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_ids(text: &str) -> Vec<ProviderId> {
    text.split(',')
        .filter_map(|item| {
            let (provider, id) = item.trim().split_once(':')?;
            ProviderId::parse(provider.trim(), id.trim())
        })
        .collect()
}

fn parse_artwork(text: &str) -> Vec<ArtworkRef> {
    text.split(',')
        .filter_map(|item| {
            let (kind, reference) = item.trim().split_once(':')?;
            let kind = match kind.trim() {
                "poster" => ArtworkKind::Poster,
                "fanart" => ArtworkKind::Fanart,
                "thumb" => ArtworkKind::Thumb,
                _ => return None,
            };
            ArtworkRef::new(kind, reference.trim()).ok()
        })
        .collect()
}

fn field_string(edit: &EditableMetadata, field: Field) -> String {
    match edit.value(field) {
        FieldValue::Text(Some(value)) => value,
        FieldValue::Text(None) => String::new(),
        FieldValue::Number(value) => value.map_or_else(String::new, |value| value.to_string()),
        FieldValue::Seconds(value) => value.map_or_else(String::new, |value| value.to_string()),
        FieldValue::Rating(value) => value.map_or_else(String::new, |value| format!("{value}")),
        FieldValue::List(values) => values.join(", "),
        FieldValue::Ids(values) => values
            .iter()
            .map(ProviderId::label)
            .collect::<Vec<_>>()
            .join(", "),
        FieldValue::Artwork(values) => values
            .iter()
            .map(|item| item.to_string())
            .collect::<Vec<_>>()
            .join(", "),
    }
}

fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "Movie",
        MediaKind::Episode => "Episode",
        MediaKind::Other => "Other",
    }
}

/// Prefer the typed character so shifted symbols reach the text editors.
fn search_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(key_char) = keystroke.key_char.as_deref() {
            if key_char.chars().count() == 1 {
                return key_char.to_owned();
            }
        }
    }
    keystroke.key.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::match_model::Provider;

    fn base() -> LocalMetadata {
        LocalMetadata {
            title: Some("Arrival".into()),
            year: Some(2016),
            plot: Some("Original plot".into()),
            genres: vec!["Drama".into()],
            runtime_secs: Some(6_000),
            artwork: vec![PathBuf::from("poster.jpg")],
            provider_ids: vec![("tmdb".into(), "329865".into())],
            ..Default::default()
        }
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn char_key(character: char) -> Keystroke {
        if character.is_ascii_uppercase() {
            key(&format!(
                "shift-{}->{}",
                character.to_ascii_lowercase(),
                character
            ))
        } else {
            key(&character.to_string())
        }
    }

    fn type_text(view: &mut MetadataEditView, text: &str) {
        for character in text.chars() {
            assert!(view.handle_key(&char_key(character)));
        }
    }

    fn replace_text(view: &mut MetadataEditView, text: &str) {
        assert!(view.handle_key(&key("ctrl-a")));
        type_text(view, text);
    }

    fn candidate(id: &str, kind: MediaKind, confidence: u8) -> MatchCandidate {
        MatchCandidate::new(
            ProviderId::new(Provider::Tmdb, id).unwrap(),
            "Arrival",
            Some(2016),
            kind,
            confidence,
        )
        .unwrap()
    }

    #[test]
    fn editing_emits_save_with_a_complete_write_plan() {
        let mut view = MetadataEditView::new(base(), 4);
        view.set_now_ms(1_000);
        replace_text(&mut view, "Arrival (edit)");
        assert!(view.is_dirty());

        assert!(view.save());
        let events = view.events();
        assert_eq!(events.len(), 1);
        let Some(MetadataEditEvent::Save(plan)) = events.first() else {
            panic!("expected Save, got {events:?}");
        };
        assert_eq!(plan.revision, 4);
        assert_eq!(plan.metadata.title.as_deref(), Some("Arrival (edit)"));
        assert_eq!(plan.metadata.year, Some(2016));
        assert!(plan
            .nfo
            .fields
            .iter()
            .any(|field| { field.name == "title" && field.value == "Arrival (edit)" }));
        assert!(view.events().is_empty());
    }

    #[test]
    fn dirty_revert_restores_baseline_and_emits_revert() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_now_ms(1_000);
        replace_text(&mut view, "Changed");
        assert!(view.is_dirty());

        assert!(view.revert());
        assert!(!view.is_dirty());
        assert_eq!(view.current().title.as_deref(), Some("Arrival"));
        assert_eq!(view.events(), vec![MetadataEditEvent::Revert]);
        assert!(!view.revert());
        assert!(view.events().is_empty());
    }

    #[test]
    fn undo_redo_via_keys_emit_events_and_restore_values() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_now_ms(1_000);
        replace_text(&mut view, "A");
        view.set_now_ms(3_000);
        replace_text(&mut view, "B");
        assert_eq!(view.current().title.as_deref(), Some("B"));

        assert!(view.handle_key(&key("ctrl-z")));
        assert_eq!(view.current().title.as_deref(), Some("A"));
        assert!(view.handle_key(&key("ctrl-y")));
        assert_eq!(view.current().title.as_deref(), Some("B"));
        assert_eq!(
            view.events(),
            vec![MetadataEditEvent::Undo, MetadataEditEvent::Redo]
        );
    }

    #[test]
    fn invalid_year_shows_validation_error_and_blocks_save() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_now_ms(1_000);
        for _ in 0..3 {
            assert!(view.handle_key(&key("tab")));
        }
        assert_eq!(view.focused_field(), Some(Field::Year));
        replace_text(&mut view, "1800");
        assert!(view.validation_errors().contains_key(&Field::Year));
        assert!(!view.save());
        assert!(view.events().is_empty());

        replace_text(&mut view, "2017");
        assert!(!view.validation_errors().contains_key(&Field::Year));
        assert!(view.save());
        assert!(matches!(
            view.events().pop(),
            Some(MetadataEditEvent::Save(_))
        ));
    }

    #[test]
    fn candidate_selection_updates_ids_and_clear_emits_event() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_candidates(vec![
            candidate("329865", MediaKind::Movie, 92),
            candidate("999", MediaKind::Episode, 99),
        ]);
        assert_eq!(view.candidate_cursor, Some(0));

        view.focus_candidates();
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(MetadataEditEvent::SelectMatch(_))
        ));
        assert_eq!(view.selected_match().unwrap().id, "329865");
        assert!(view
            .current()
            .provider_ids
            .iter()
            .any(|id| id.id == "329865"));

        view.clear_match();
        assert_eq!(view.events(), vec![MetadataEditEvent::ClearMatch]);
        assert!(view.selected_match().is_none());
    }

    #[test]
    fn escape_warns_once_then_closes_a_dirty_form() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_now_ms(1_000);
        replace_text(&mut view, "Changed");

        assert!(view.handle_key(&key("escape")));
        assert!(view.confirming_close());
        assert!(view.events().is_empty());
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![MetadataEditEvent::Close]);
        assert!(!view.confirming_close());

        let mut clean = MetadataEditView::new(base(), 1);
        assert!(clean.handle_key(&key("escape")));
        assert_eq!(clean.events(), vec![MetadataEditEvent::Close]);
    }

    #[test]
    fn search_emits_query_and_artwork_opens_emit_kind() {
        let mut view = MetadataEditView::new(base(), 1);
        view.focus_search();
        type_text(&mut view, "arrival");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events().pop(),
            Some(MetadataEditEvent::SearchMatch("arrival".into()))
        );

        view.open_artwork(ArtworkKind::Poster);
        assert_eq!(
            view.events().pop(),
            Some(MetadataEditEvent::OpenArtwork(ArtworkKind::Poster))
        );
    }

    #[test]
    fn enter_advances_fields_and_saves_on_the_last_field() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_now_ms(1_000);
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.focused_field(), Some(Field::OriginalTitle));
        for _ in 0..11 {
            assert!(view.handle_key(&key("tab")));
        }
        assert_eq!(view.focused_field(), Some(Field::Artwork));

        replace_text(&mut view, "poster:poster-2.jpg");
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().pop(),
            Some(MetadataEditEvent::Save(_))
        ));
    }

    #[test]
    fn tab_cycles_fields_and_wraps_without_losing_edits() {
        let mut view = MetadataEditView::new(base(), 1);
        view.set_now_ms(1_000);
        replace_text(&mut view, "Changed");
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.focused_field(), Some(Field::OriginalTitle));
        assert!(view.handle_key(&key("shift-tab")));
        assert_eq!(view.focused_field(), Some(Field::Title));
        assert_eq!(view.current().title.as_deref(), Some("Changed"));

        view.focus_candidates();
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.focused_field(), Some(Field::Title));
    }
}
