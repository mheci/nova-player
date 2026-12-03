//! Host-driven GPUI library panel.
//!
//! The view owns presentation and queues [`LibraryEvent`] values. The host owns
//! storage, scanning, providers and playback, and drains the queue with
//! [`LibraryView::events`].

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{
    div, img, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, MouseButton,
    MouseDownEvent, ObjectFit, Render, Window,
};

use crate::library_group::LibraryGroups;
use crate::library_search::LibraryFilter;
use crate::library_ui::{
    Action, ActionKind, Activation, ArtworkRole as UiArtworkRole, BrowserItem, BrowserRow,
    DetailState, KeyStep, LibraryUi, SelectModifiers, SortMode, ViewMode,
};
use crate::text_edit::{self, KeyEdit, TextEditState};

use crate::palette::*;
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_SEARCH: &str = "\u{e721}";
const ICON_CHECK: &str = "\u{e73e}";
const PAGE_SIZE: usize = 10;
const RECENT_WINDOW_SECS: u64 = 30 * 24 * 60 * 60;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LibraryEvent {
    Play(Vec<PathBuf>),
    Scan(PathBuf),
    ScanAll,
    CancelScan,
    ToggleWatched(Vec<PathBuf>),
    RefreshMetadata(Vec<PathBuf>),
    Match(Vec<PathBuf>),
    Reveal(PathBuf),
    Remove(Vec<PathBuf>),
    ManageSources,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LibraryStatus<'a> {
    Ready,
    Loading,
    Error(&'a str),
    Empty,
    NoMatches,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NavItem {
    All,
    Movies,
    Shows,
    Unwatched,
    Recent,
}

impl NavItem {
    fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Movies => "Movies",
            Self::Shows => "Shows",
            Self::Unwatched => "Unwatched",
            Self::Recent => "Recent",
        }
    }
}

pub struct LibraryView {
    ui: LibraryUi,
    items: Vec<BrowserItem>,
    groups: LibraryGroups,
    sources: Vec<PathBuf>,
    artwork: BTreeMap<PathBuf, PathBuf>,
    search: TextEditState,
    searching: bool,
    loading: bool,
    progress: Option<(usize, usize)>,
    error: Option<String>,
    empty: bool,
    events: Vec<LibraryEvent>,
    nav: NavItem,
    context_open: bool,
    now_ms: u64,
}

impl LibraryView {
    pub fn new(sources: Vec<PathBuf>) -> Self {
        let mut ui = LibraryUi::new(Vec::new());
        ui.set_view(ViewMode::All);
        Self {
            ui,
            items: Vec::new(),
            groups: LibraryGroups::default(),
            sources,
            artwork: BTreeMap::new(),
            search: TextEditState::with_limits(
                "Search title, genre, year, or path",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            searching: false,
            loading: false,
            progress: None,
            error: None,
            empty: true,
            events: Vec::new(),
            nav: NavItem::All,
            context_open: false,
            now_ms: 0,
        }
    }

    pub fn set_items(&mut self, items: Vec<BrowserItem>) {
        self.items = items;
        self.sync_items();
    }

    pub fn upsert_item(&mut self, item: BrowserItem, poster: Option<PathBuf>) {
        let path = item.item.path.clone();
        if let Some(existing) = self
            .items
            .iter_mut()
            .find(|existing| existing.item.path == path)
        {
            *existing = item;
        } else {
            self.items.push(item);
        }
        if let Some(poster) = poster {
            self.artwork.insert(path, poster);
        } else {
            self.artwork.remove(&path);
        }
        self.sync_items();
    }

    pub fn set_watched(&mut self, paths: &[PathBuf], watched: bool) {
        let paths: BTreeSet<_> = paths.iter().collect();
        for item in &mut self.items {
            if paths.contains(&item.item.path) {
                item.watched = watched;
            }
        }
        self.sync_items();
    }

    pub fn next_watched_state(&self, paths: &[PathBuf]) -> bool {
        paths.iter().any(|path| {
            self.items
                .iter()
                .find(|item| item.item.path == *path)
                .is_none_or(|item| !item.watched)
        })
    }

    pub fn remove_paths(&mut self, paths: &[PathBuf]) {
        let paths: BTreeSet<_> = paths.iter().collect();
        self.items.retain(|item| !paths.contains(&item.item.path));
        self.artwork.retain(|path, _| !paths.contains(path));
        self.sync_items();
    }

    fn sync_items(&mut self) {
        self.empty = self.items.is_empty();
        self.ui.set_items(self.items.clone());
        self.groups = self.ui.groups().clone();
        self.context_open = false;
    }

    pub fn set_groups(&mut self, groups: LibraryGroups) {
        self.groups = groups.clone();
        self.ui.set_groups(groups);
    }

    /// Map media file paths to poster paths resolved by the host.
    pub fn set_artwork(&mut self, artwork: BTreeMap<PathBuf, PathBuf>) {
        self.artwork = artwork;
    }

    pub fn set_sources(&mut self, sources: Vec<PathBuf>) {
        self.sources = sources;
    }

    pub fn set_loading(&mut self, loading: bool) {
        self.loading = loading;
        if !loading {
            self.progress = None;
        }
    }

    pub fn set_progress(&mut self, progress: Option<(usize, usize)>) {
        self.progress = progress;
    }

    pub fn set_error(&mut self, error: Option<String>) {
        self.error = error;
    }

    pub fn set_debounce_ms(&mut self, debounce_ms: u64) {
        self.ui.set_debounce_ms(debounce_ms);
    }

    /// Replace the search draft and start its debounce window at Unix epoch milliseconds `now_ms`.
    pub fn set_search_text(&mut self, text: &str, now_ms: u64) {
        self.now_ms = now_ms;
        self.search.set_text(text);
        let text = self.search.text().to_owned();
        self.ui.set_search_text(&text, now_ms);
    }

    /// Advance debounce timing with a host-injected Unix epoch timestamp.
    pub fn tick(&mut self, now_ms: u64) -> bool {
        self.now_ms = now_ms;
        self.ui.tick(now_ms)
    }

    pub fn status(&self) -> LibraryStatus<'_> {
        if let Some(error) = self.error.as_deref() {
            LibraryStatus::Error(error)
        } else if self.loading {
            LibraryStatus::Loading
        } else if self.empty {
            LibraryStatus::Empty
        } else if self.ui.visible_rows().is_empty() {
            LibraryStatus::NoMatches
        } else {
            LibraryStatus::Ready
        }
    }

    pub fn is_searching(&self) -> bool {
        self.searching
    }

    pub fn search_text(&self) -> &str {
        self.search.text()
    }

    pub fn committed_search_text(&self) -> &str {
        self.ui.committed_search_text()
    }

    pub fn visible_rows(&self) -> &[BrowserRow] {
        self.ui.visible_rows()
    }

    pub fn cursor(&self) -> Option<usize> {
        self.ui.cursor()
    }

    pub fn selected_keys(&self) -> &BTreeSet<String> {
        self.ui.selected_keys()
    }

    pub fn breadcrumbs(&self) -> &[crate::library_ui::Crumb] {
        self.ui.breadcrumbs()
    }

    pub fn detail(&self) -> &crate::library_ui::DetailPanel {
        self.ui.detail()
    }

    pub fn groups(&self) -> &LibraryGroups {
        &self.groups
    }

    pub fn set_view(&mut self, view: ViewMode) {
        self.ui.set_view(view);
        self.nav = match view {
            ViewMode::Movies => NavItem::Movies,
            ViewMode::Shows | ViewMode::Seasons | ViewMode::Episodes => NavItem::Shows,
            ViewMode::All => NavItem::All,
        };
    }

    pub fn set_filter(&mut self, filter: LibraryFilter) {
        self.ui.set_filter(filter);
        self.nav = match filter {
            LibraryFilter::Unwatched => NavItem::Unwatched,
            LibraryFilter::Recent(_) => NavItem::Recent,
            _ => match self.ui.view() {
                ViewMode::Movies => NavItem::Movies,
                ViewMode::Shows | ViewMode::Seasons | ViewMode::Episodes => NavItem::Shows,
                ViewMode::All => NavItem::All,
            },
        };
    }

    pub fn set_sort(&mut self, sort: SortMode) {
        self.ui.set_sort(sort);
    }

    pub fn set_cursor(&mut self, index: usize) -> bool {
        self.ui.set_cursor(index)
    }

    pub fn move_cursor(&mut self, step: KeyStep, page_size: usize) -> bool {
        self.ui.move_cursor(step, page_size)
    }

    pub fn select_current(&mut self, modifiers: SelectModifiers) {
        self.ui.select_current(modifiers);
    }

    pub fn clear_selection(&mut self) {
        self.ui.clear_selection();
    }

    pub fn activate(&mut self) -> Option<Activation> {
        let activation = self.ui.activate();
        if let Some(Activation::Play(paths)) = &activation {
            self.events.push(LibraryEvent::Play(paths.clone()));
        }
        activation
    }

    pub fn back(&mut self) -> bool {
        self.ui.back()
    }

    pub fn context_actions(&self) -> Vec<Action> {
        self.ui.context_actions()
    }

    /// Queue the host action for an enabled context-menu entry.
    pub fn activate_action(&mut self, kind: ActionKind) -> bool {
        if kind == ActionKind::PlayNext {
            return false;
        }
        let Some(action) = self
            .ui
            .context_actions()
            .into_iter()
            .find(|action| action.kind == kind)
        else {
            return false;
        };
        if !action.enabled {
            return false;
        }
        let paths = self.ui.selected_paths();
        let event = match kind {
            ActionKind::Play => Some(LibraryEvent::Play(paths)),
            ActionKind::MarkWatched | ActionKind::MarkUnwatched => {
                Some(LibraryEvent::ToggleWatched(paths))
            }
            ActionKind::RefreshMetadata => Some(LibraryEvent::RefreshMetadata(paths)),
            ActionKind::Match => Some(LibraryEvent::Match(paths)),
            ActionKind::RevealInFolder => paths.first().cloned().map(LibraryEvent::Reveal),
            ActionKind::RemoveFromLibrary => Some(LibraryEvent::Remove(paths)),
            ActionKind::PlayNext => None,
        };
        let Some(event) = event else {
            return false;
        };
        self.events.push(event);
        self.context_open = false;
        true
    }

    /// Drain queued host actions in generation order.
    pub fn events(&mut self) -> Vec<LibraryEvent> {
        std::mem::take(&mut self.events)
    }

    fn scan(&mut self, path: PathBuf) {
        self.events.push(LibraryEvent::Scan(path));
    }

    fn scan_all(&mut self) {
        self.events.push(LibraryEvent::ScanAll);
    }

    fn cancel_scan(&mut self) {
        self.events.push(LibraryEvent::CancelScan);
    }

    /// Queue a host request to open the library source manager.
    pub fn open_sources(&mut self) {
        self.events.push(LibraryEvent::ManageSources);
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;
        if ctrl && !keystroke.modifiers.alt && key.eq_ignore_ascii_case("f") {
            self.searching = true;
            self.context_open = false;
            return true;
        }
        if self.context_open {
            if matches!(key, "escape" | "esc") {
                self.context_open = false;
            }
            return true;
        }
        if self.searching {
            match key {
                "escape" | "esc" => {
                    self.search.cancel();
                    let _ = self.search.take_event();
                    self.set_search_text("", self.now_ms);
                    self.ui.flush_search();
                    self.searching = false;
                    return true;
                }
                "enter" | "return" => {
                    self.search.submit();
                    let _ = self.search.take_event();
                    self.ui.set_search_text(self.search.text(), self.now_ms);
                    self.ui.flush_search();
                    self.searching = false;
                    return true;
                }
                "up" | "down" | "pageup" | "pagedown" => {
                    self.ui.flush_search();
                    self.searching = false;
                }
                _ => {
                    let edit = text_edit::key_edit(&search_key(keystroke), ctrl, shift);
                    if edit == KeyEdit::None {
                        return false;
                    }
                    if matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste) {
                        return false;
                    }
                    self.apply_search_edit(edit);
                    return true;
                }
            }
        }

        let step = match key {
            "up" => Some(KeyStep::Up),
            "down" => Some(KeyStep::Down),
            "home" => Some(KeyStep::Home),
            "end" => Some(KeyStep::End),
            "pageup" => Some(KeyStep::PageUp),
            "pagedown" => Some(KeyStep::PageDown),
            _ => None,
        };
        if let Some(step) = step {
            if self.ui.visible_rows().is_empty() {
                return false;
            }
            self.ui.move_cursor(step, PAGE_SIZE);
            if shift && matches!(step, KeyStep::Up | KeyStep::Down) {
                self.ui.select_current(SelectModifiers {
                    control: false,
                    shift: true,
                });
            }
            return true;
        }
        match key {
            "enter" | "return" => {
                if self.ui.visible_rows().is_empty() {
                    return false;
                }
                let _ = self.activate();
                true
            }
            "backspace" => self.ui.back(),
            "escape" | "esc" => {
                if !self.ui.back() {
                    self.events.push(LibraryEvent::Close);
                }
                true
            }
            "f5" => {
                self.scan_all();
                true
            }
            "1" if !ctrl && !shift && !keystroke.modifiers.alt => {
                self.select_nav(NavItem::All);
                true
            }
            "2" if !ctrl && !shift && !keystroke.modifiers.alt => {
                self.select_nav(NavItem::Movies);
                true
            }
            "3" if !ctrl && !shift && !keystroke.modifiers.alt => {
                self.select_nav(NavItem::Shows);
                true
            }
            "4" if !ctrl && !shift && !keystroke.modifiers.alt => {
                self.select_nav(NavItem::Unwatched);
                true
            }
            "5" if !ctrl && !shift && !keystroke.modifiers.alt => {
                self.select_nav(NavItem::Recent);
                true
            }
            _ => false,
        }
    }

    fn apply_search_edit(&mut self, edit: KeyEdit) {
        self.search.apply(edit, "");
        self.ui.set_search_text(self.search.text(), self.now_ms);
    }

    fn select_nav(&mut self, nav: NavItem) {
        match nav {
            NavItem::All => {
                self.ui.set_filter(LibraryFilter::All);
                self.ui.set_view(ViewMode::All);
            }
            NavItem::Movies => {
                self.ui.set_filter(LibraryFilter::Movies);
                self.ui.set_view(ViewMode::Movies);
            }
            NavItem::Shows => {
                self.ui.set_filter(LibraryFilter::Episodes);
                self.ui.set_view(ViewMode::Shows);
            }
            NavItem::Unwatched => {
                self.ui.set_filter(LibraryFilter::Unwatched);
                self.ui.set_view(ViewMode::All);
            }
            NavItem::Recent => {
                self.ui.set_filter(LibraryFilter::Recent(recent_since()));
                self.ui.set_view(ViewMode::All);
            }
        }
        self.nav = nav;
        self.context_open = false;
    }

    fn select_row(&mut self, index: usize) {
        self.ui.set_cursor(index);
        self.ui.select_current(SelectModifiers::default());
    }

    fn poster_for_row(&self, row: &BrowserRow) -> Option<&PathBuf> {
        row.primary_path
            .as_ref()
            .and_then(|path| self.artwork.get(path))
    }

    fn compact_rows(&self) -> bool {
        matches!(
            self.ui.view(),
            ViewMode::All | ViewMode::Seasons | ViewMode::Episodes
        ) || matches!(
            self.ui.filter(),
            LibraryFilter::Unwatched | LibraryFilter::Recent(_)
        )
    }
}

impl Render for LibraryView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.tick(unix_millis()) {
            cx.notify();
        }
        if self.ui.pending_search_text().is_some() {
            window.request_animation_frame();
        }
        div()
            .size_full()
            .flex()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Geist")
            .child(self.sidebar(cx))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .child(self.search_bar(cx))
                    .child(self.breadcrumb(cx))
                    .child(
                        div()
                            .flex_1()
                            .min_h(px(0.0))
                            .flex()
                            .relative()
                            .child(self.content(cx))
                            .when(self.context_open, |this| this.child(self.context_menu(cx))),
                    )
                    .child(self.footer()),
            )
    }
}

impl LibraryView {
    fn sidebar(&self, cx: &Context<Self>) -> gpui::Div {
        let since = recent_since();
        let counts = [
            (NavItem::All, self.items.len()),
            (NavItem::Movies, self.groups.movies.len()),
            (NavItem::Shows, self.groups.series.len()),
            (
                NavItem::Unwatched,
                self.items.iter().filter(|item| !item.watched).count(),
            ),
            (
                NavItem::Recent,
                self.items
                    .iter()
                    .filter(|item| item.last_played.is_some_and(|played| played >= since))
                    .count(),
            ),
        ];
        let mut panel = div()
            .w(px(184.0))
            .flex_shrink_0()
            .bg(rgb(SURFACE))
            .border_r_1()
            .border_color(rgb(BORDER))
            .flex()
            .flex_col()
            .p(px(10.0))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(section_label("Library"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(4.0))
                            .child(
                                div()
                                    .id("library-sources-open")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded_md()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .cursor_pointer()
                                    .hover(|style| {
                                        style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT))
                                    })
                                    .child("Sources")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.open_sources();
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("library-close")
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded_md()
                                    .text_size(px(10.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .cursor_pointer()
                                    .hover(|style| {
                                        style.bg(rgb(SURFACE_HOVER)).text_color(rgb(TEXT))
                                    })
                                    .child("Close")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                        this.events.push(LibraryEvent::Close);
                                        cx.notify();
                                    })),
                            ),
                    ),
            );
        for (nav, count) in counts {
            let selected = self.nav == nav;
            panel = panel.child(
                div()
                    .id(ElementId::Name(
                        format!("library-nav-{}", nav.label()).into(),
                    ))
                    .h(px(32.0))
                    .px(px(8.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .text_size(px(12.0))
                    .text_color(if selected { rgb(TEXT) } else { rgb(TEXT_DIM) })
                    .bg(if selected {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE)
                    })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_ALT)).text_color(rgb(TEXT)))
                    .child(div().flex_1().child(nav.label()))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(count.to_string()),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_nav(nav);
                        cx.notify();
                    })),
            );
        }
        panel = panel.child(section_label("Sources"));
        if self.sources.is_empty() {
            panel = panel.child(
                div()
                    .px(px(8.0))
                    .py(px(4.0))
                    .text_size(px(11.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("No sources added"),
            );
        } else {
            for (index, source) in self.sources.iter().enumerate() {
                let label = source_label(source);
                let path = source.clone();
                panel = panel.child(
                    div()
                        .id(ElementId::named_usize("library-source", index))
                        .h(px(30.0))
                        .px(px(8.0))
                        .rounded_md()
                        .flex()
                        .items_center()
                        .text_size(px(11.5))
                        .text_color(rgb(TEXT))
                        .cursor_pointer()
                        .hover(|style| style.bg(rgb(SURFACE_ALT)))
                        .child(
                            div()
                                .flex_1()
                                .overflow_hidden()
                                .text_ellipsis()
                                .child(label),
                        )
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            this.scan(path.clone());
                            cx.notify();
                        })),
                );
            }
        }
        let scan = div()
            .id("library-scan")
            .mt(px(8.0))
            .h(px(32.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .text_color(rgb(ON_ACCENT))
            .bg(rgb(ACCENT))
            .child(if self.loading {
                "Cancel scan"
            } else if self.sources.is_empty() {
                "Add folder"
            } else {
                "Scan"
            });
        if self.loading {
            panel.child(scan.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.cancel_scan();
                cx.notify();
            })))
        } else if !self.sources.is_empty() {
            panel.child(scan.on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.scan_all();
                cx.notify();
            })))
        } else {
            panel.child(
                scan.cursor_pointer()
                    .hover(|style| style.bg(rgb(ACCENT_HOVER)))
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.open_sources();
                        cx.notify();
                    })),
            )
        }
    }

    fn search_bar(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let text = self.search.text().to_owned();
        let cursor = self.search.cursor();
        let display = if self.searching && !text.is_empty() {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            self.search.placeholder().to_owned()
        } else {
            text.clone()
        };
        let mut field = div()
            .id("library-search")
            .h(px(42.0))
            .m(px(12.0))
            .px(px(10.0))
            .rounded_md()
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(if self.searching {
                rgb(ACCENT)
            } else {
                rgb(BORDER)
            })
            .flex()
            .items_center()
            .gap(px(8.0))
            .cursor_text()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.searching = true;
                cx.notify();
            }))
            .child(
                div()
                    .font_family(ICON_FONT)
                    .text_size(px(13.0))
                    .text_color(rgb(TEXT_DIM))
                    .child(ICON_SEARCH),
            )
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_size(px(12.0))
                    .text_color(if text.is_empty() {
                        rgb(TEXT_DIM)
                    } else {
                        rgb(TEXT)
                    })
                    .child(display),
            );
        if !text.is_empty() {
            field = field.child(
                div()
                    .id("library-search-clear")
                    .text_size(px(15.0))
                    .text_color(rgb(TEXT_DIM))
                    .cursor_pointer()
                    .child("x")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.set_search_text("", this.now_ms);
                        cx.notify();
                    })),
            );
        }
        field
    }

    fn breadcrumb(&self, cx: &Context<Self>) -> gpui::Div {
        let mut bar = div()
            .h(px(32.0))
            .px(px(14.0))
            .border_b_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .gap(px(6.0))
            .text_size(px(11.0))
            .text_color(rgb(TEXT_DIM))
            .child(
                div()
                    .id("library-breadcrumb-root")
                    .cursor_pointer()
                    .child("Library")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        while this.ui.back() {}
                        cx.notify();
                    })),
            )
            .child("/")
            .child(self.nav.label());
        for crumb in self.ui.breadcrumbs() {
            bar = bar.child("/").child(crumb.label.clone());
        }
        bar.child(div().flex_1()).child(
            div()
                .text_size(px(10.0))
                .text_color(rgb(MUTED))
                .child(format!("{} items", self.ui.visible_rows().len())),
        )
    }

    fn content(&self, cx: &Context<Self>) -> gpui::AnyElement {
        match self.status() {
            LibraryStatus::Ready => self.browser(cx).into_any_element(),
            LibraryStatus::Loading => status_panel(
                "Loading library",
                self.progress
                    .map(|(indexed, found)| format!("Indexed {indexed} of {found} files."))
                    .unwrap_or_else(|| "The host is refreshing the library snapshot.".to_owned()),
                false,
            )
            .into_any_element(),
            LibraryStatus::Error(error) => {
                status_panel("Library error", error.to_owned(), true).into_any_element()
            }
            LibraryStatus::Empty => self.empty_panel(cx).into_any_element(),
            LibraryStatus::NoMatches => status_panel(
                "No matches",
                "Try another filter or clear the search text.",
                false,
            )
            .into_any_element(),
        }
    }

    fn empty_panel(&self, cx: &Context<Self>) -> gpui::Div {
        let body = if self.sources.is_empty() {
            "Add a folder to your library to start browsing."
        } else {
            "Choose Scan to index your library folders."
        };
        let button = div()
            .id("library-empty-scan")
            .mt(px(8.0))
            .h(px(32.0))
            .px(px(14.0))
            .rounded_md()
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .child(if self.sources.is_empty() {
                "Add folder"
            } else {
                "Scan library"
            });
        let panel = status_panel("No media yet", body, false).child(if self.sources.is_empty() {
            button
                .bg(rgb(ACCENT))
                .text_color(rgb(ON_ACCENT))
                .cursor_pointer()
                .hover(|style| style.bg(rgb(ACCENT_HOVER)))
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.open_sources();
                    cx.notify();
                }))
                .into_any_element()
        } else {
            button
                .bg(rgb(ACCENT))
                .text_color(rgb(ON_ACCENT))
                .cursor_pointer()
                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                    this.scan_all();
                    cx.notify();
                }))
                .into_any_element()
        });
        panel
    }

    fn browser(&self, cx: &Context<Self>) -> gpui::Div {
        div()
            .flex_1()
            .min_h(px(0.0))
            .flex()
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .child(if self.compact_rows() {
                        self.compact_list(cx)
                    } else {
                        self.poster_grid(cx)
                    }),
            )
            .child(self.detail_pane())
    }

    fn poster_grid(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("library-grid")
            .flex_1()
            .overflow_y_scroll()
            .p(px(14.0))
            .flex()
            .flex_wrap()
            .items_start()
            .gap(px(12.0))
            .children(
                self.ui
                    .visible_rows()
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.poster_card(index, row, cx)),
            )
    }

    fn poster_card(
        &self,
        index: usize,
        row: &BrowserRow,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.ui.selected_keys().contains(&row.key);
        let current = self.ui.cursor() == Some(index);
        let border = if selected {
            rgb(ACCENT)
        } else if current {
            rgb(MUTED)
        } else {
            rgb(BORDER)
        };
        let background = if selected {
            rgb(SURFACE_HOVER)
        } else {
            rgb(SURFACE_ALT)
        };
        let poster = self.poster_for_row(row).cloned();
        let title = row.label.clone();
        let sublabel = row.sublabel.clone().unwrap_or_default();
        let watched = row.watched;
        div()
            .id(ElementId::named_usize("library-poster", index))
            .w(px(132.0))
            .h(px(206.0))
            .rounded_md()
            .bg(background)
            .border_1()
            .border_color(border)
            .overflow_hidden()
            .flex()
            .flex_col()
            .cursor_pointer()
            .hover(|style| style.border_color(rgb(MUTED)))
            .child(if let Some(path) = poster {
                img(path)
                    .w_full()
                    .h(px(160.0))
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .w_full()
                    .h(px(160.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(rgb(SURFACE_ALT))
                    .text_color(rgb(MUTED))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child(title.chars().next().unwrap_or('?').to_string())
                    .into_any_element()
            })
            .child(
                div()
                    .h(px(46.0))
                    .p(px(7.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(if watched {
                                "Watched".to_owned()
                            } else {
                                sublabel
                            }),
                    ),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select_row(index);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    this.select_row(index);
                    this.context_open = true;
                    cx.notify();
                }),
            )
    }

    fn compact_list(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("library-list")
            .flex_1()
            .overflow_y_scroll()
            .p(px(6.0))
            .flex()
            .flex_col()
            .gap(px(2.0))
            .children(
                self.ui
                    .visible_rows()
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.compact_row(index, row, cx)),
            )
    }

    fn compact_row(
        &self,
        index: usize,
        row: &BrowserRow,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.ui.selected_keys().contains(&row.key);
        let current = self.ui.cursor() == Some(index);
        let background = if selected {
            rgb(SURFACE_HOVER)
        } else if current {
            rgb(SURFACE_ALT)
        } else {
            rgb(SURFACE)
        };
        let poster = self.poster_for_row(row).cloned();
        let title = row.label.clone();
        let sublabel = row.sublabel.clone().unwrap_or_default();
        div()
            .id(ElementId::named_usize("library-row", index))
            .h(px(46.0))
            .px(px(8.0))
            .rounded_md()
            .bg(background)
            .border_1()
            .border_color(if selected { rgb(ACCENT) } else { rgb(SURFACE) })
            .flex()
            .items_center()
            .gap(px(10.0))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(SURFACE_ALT)))
            .child(if let Some(path) = poster {
                img(path)
                    .w(px(28.0))
                    .h(px(40.0))
                    .object_fit(ObjectFit::Cover)
                    .into_any_element()
            } else {
                div()
                    .w(px(28.0))
                    .h(px(40.0))
                    .rounded_sm()
                    .bg(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(rgb(TEXT_DIM))
                    .child(if row.watched { ICON_CHECK } else { "" })
                    .into_any_element()
            })
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(title),
                    )
                    .child(
                        div()
                            .text_size(px(9.5))
                            .text_color(rgb(TEXT_DIM))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .child(if row.watched {
                                "Watched".to_owned()
                            } else {
                                sublabel
                            }),
                    ),
            )
            .child(
                div()
                    .text_size(px(9.5))
                    .text_color(rgb(TEXT_DIM))
                    .child(format!("{} file(s)", row.file_count)),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select_row(index);
                cx.notify();
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    this.select_row(index);
                    this.context_open = true;
                    cx.notify();
                }),
            )
    }

    fn detail_pane(&self) -> gpui::Stateful<gpui::Div> {
        let detail = self.ui.detail();
        let row = self
            .ui
            .cursor()
            .and_then(|index| self.ui.visible_rows().get(index));
        let poster = row.and_then(|row| self.poster_for_row(row)).cloned();
        let mut pane = div()
            .id("library-detail")
            .w(px(280.0))
            .flex_shrink_0()
            .bg(rgb(SURFACE))
            .border_l_1()
            .border_color(rgb(BORDER))
            .overflow_y_scroll()
            .p(px(16.0))
            .flex()
            .flex_col()
            .gap(px(10.0));
        match detail.state {
            DetailState::Empty => {
                pane = pane.child(
                    div()
                        .py(px(24.0))
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_DIM))
                        .child("Select an item to see details."),
                );
            }
            DetailState::Loading => {
                pane = pane.child(
                    div()
                        .py(px(24.0))
                        .text_size(px(12.0))
                        .text_color(rgb(TEXT_DIM))
                        .child("Loading details..."),
                );
            }
            DetailState::Error(reason) => {
                pane = pane.child(
                    div()
                        .py(px(24.0))
                        .text_size(px(12.0))
                        .text_color(rgb(DANGER))
                        .child(reason),
                );
            }
            DetailState::Ready => {
                if let Some(path) = poster {
                    pane = pane.child(
                        img(path)
                            .w(px(150.0))
                            .h(px(218.0))
                            .object_fit(ObjectFit::Cover)
                            .rounded_md(),
                    );
                }
                pane = pane
                    .child(
                        div()
                            .text_size(px(19.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child(detail.title.clone()),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(rgb(TEXT_DIM))
                            .child(format!(
                                "{}{}{}",
                                detail.year.map(|year| year.to_string()).unwrap_or_default(),
                                detail
                                    .runtime_secs
                                    .map(|secs| format!("  |  {}", format_runtime(secs)))
                                    .unwrap_or_default(),
                                if detail.watched { "  |  Watched" } else { "" },
                            )),
                    )
                    .child(
                        div().text_size(px(11.5)).text_color(rgb(TEXT)).child(
                            detail
                                .overview
                                .clone()
                                .unwrap_or_else(|| "No overview available.".to_owned()),
                        ),
                    )
                    .child(section_label("Genres"))
                    .child(div().text_size(px(11.5)).text_color(rgb(TEXT)).child(
                        if detail.genres.is_empty() {
                            "Not classified".to_owned()
                        } else {
                            detail.genres.join(", ")
                        },
                    ))
                    .child(section_label("Artwork"))
                    .child(div().text_size(px(10.5)).text_color(rgb(TEXT_DIM)).child(
                        if let Some(hint) = detail.artwork.first() {
                            format!("{}: {}", artwork_role_label(hint.role), hint.path.display())
                        } else {
                            "No artwork metadata".to_owned()
                        },
                    ));
            }
        }
        pane
    }

    fn context_menu(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut menu = div()
            .id("library-context-menu")
            .absolute()
            .top(px(12.0))
            .right(px(12.0))
            .w(px(232.0))
            .p(px(5.0))
            .bg(rgb(SURFACE_ALT))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .occlude()
            .flex()
            .flex_col()
            .child(
                div()
                    .px(px(7.0))
                    .py(px(5.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(TEXT_DIM))
                    .child("LIBRARY ACTIONS"),
            );
        for action in self.ui.context_actions() {
            if action.kind == ActionKind::PlayNext {
                continue;
            }
            let enabled = action.enabled;
            let kind = action.kind;
            let reason = action.reason;
            let mut item = div()
                .id(ElementId::named_usize("library-action", kind as usize))
                .min_h(px(30.0))
                .px(px(7.0))
                .py(px(5.0))
                .rounded_md()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(8.0))
                .text_size(px(11.5))
                .text_color(if enabled { rgb(TEXT) } else { rgb(MUTED) })
                .child(action_label(kind));
            if enabled {
                item = item
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)))
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.activate_action(kind);
                        cx.notify();
                    }));
            } else if let Some(reason) = reason {
                item = item.child(
                    div()
                        .max_w(px(110.0))
                        .text_size(px(8.5))
                        .text_color(rgb(MUTED))
                        .child(reason),
                );
            }
            menu = menu.child(item);
        }
        menu
    }

    fn footer(&self) -> gpui::Div {
        div()
            .h(px(30.0))
            .flex_shrink_0()
            .px(px(12.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .flex()
            .items_center()
            .gap(px(16.0))
            .text_size(px(9.5))
            .text_color(rgb(MUTED))
            .child("Ctrl+F  Search")
            .child("Arrows  Navigate")
            .child("Enter  Open / play")
            .child("Backspace  Back")
            .child("Esc  Close")
            .child(div().flex_1())
            .child("Right-click  Actions")
    }
}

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

fn source_label(source: &std::path::Path) -> String {
    source
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| source.to_string_lossy().into_owned())
}

fn section_label(text: &'static str) -> gpui::Div {
    div()
        .mt(px(14.0))
        .mb(px(4.0))
        .text_size(px(9.5))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(MUTED))
        .child(text.to_ascii_uppercase())
}

fn status_panel(title: &'static str, body: impl Into<String>, error: bool) -> gpui::Div {
    div()
        .flex_1()
        .flex()
        .flex_col()
        .items_center()
        .justify_center()
        .gap(px(8.0))
        .p(px(24.0))
        .text_center()
        .child(
            div()
                .text_size(px(18.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(if error { rgb(DANGER) } else { rgb(TEXT) })
                .child(title),
        )
        .child(
            div()
                .max_w(px(420.0))
                .text_size(px(11.5))
                .text_color(rgb(TEXT_DIM))
                .child(body.into()),
        )
}

fn action_label(kind: ActionKind) -> &'static str {
    match kind {
        ActionKind::Play => "Play",
        ActionKind::PlayNext => "Play next",
        ActionKind::MarkWatched => "Mark watched",
        ActionKind::MarkUnwatched => "Mark unwatched",
        ActionKind::RefreshMetadata => "Refresh metadata",
        ActionKind::Match => "Match metadata",
        ActionKind::RevealInFolder => "Reveal in folder",
        ActionKind::RemoveFromLibrary => "Remove from library",
    }
}

fn artwork_role_label(role: UiArtworkRole) -> &'static str {
    match role {
        UiArtworkRole::Poster => "Poster",
        UiArtworkRole::Fanart => "Fanart",
        UiArtworkRole::Thumb => "Thumbnail",
        UiArtworkRole::Other => "Artwork",
    }
}

fn format_runtime(secs: u64) -> String {
    let hours = secs / 3600;
    let minutes = (secs % 3600) / 60;
    if hours > 0 {
        format!("{hours}h {minutes}m")
    } else {
        format!("{minutes}m")
    }
}

fn unix_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis().min(u64::MAX as u128) as u64)
        .unwrap_or(0)
}

fn recent_since() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs().saturating_sub(RECENT_WINDOW_SECS))
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::{LocalMetadata, MediaKind};
    use crate::library_ui::DEFAULT_DEBOUNCE_MS;

    fn movie(path: &str, title: &str, watched: bool) -> BrowserItem {
        BrowserItem::new(
            crate::library::LibraryItem {
                path: PathBuf::from(path),
                kind: MediaKind::Movie,
                metadata: LocalMetadata {
                    title: Some(title.to_owned()),
                    year: Some(2016),
                    plot: Some(format!("Overview for {title}")),
                    genres: vec!["Drama".into()],
                    runtime_secs: Some(6_960),
                    ..Default::default()
                },
                metadata_issue: None,
                sidecars: Default::default(),
            },
            watched,
            Some(2_000_000_000),
        )
    }

    fn episode(path: &str, show: &str) -> BrowserItem {
        BrowserItem::new(
            crate::library::LibraryItem {
                path: PathBuf::from(path),
                kind: MediaKind::Episode,
                metadata: LocalMetadata {
                    title: Some("Pilot".into()),
                    show_title: Some(show.into()),
                    season: Some(1),
                    episode: Some(1),
                    ..Default::default()
                },
                metadata_issue: None,
                sidecars: Default::default(),
            },
            false,
            None,
        )
    }

    fn make_view(items: Vec<BrowserItem>) -> LibraryView {
        let mut view = LibraryView::new(vec![PathBuf::from("C:/library")]);
        view.set_items(items);
        view
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn actions_queue_host_events_and_drain_in_order() {
        let path = PathBuf::from("C:/library/Arrival.mkv");
        let mut view = make_view(vec![movie(path.to_str().unwrap(), "Arrival", false)]);
        view.scan(PathBuf::from("C:/library"));
        view.scan_all();
        view.cancel_scan();
        view.select_current(SelectModifiers::default());

        assert!(view.handle_key(&key("enter")));
        for kind in [
            ActionKind::MarkWatched,
            ActionKind::RevealInFolder,
            ActionKind::RemoveFromLibrary,
        ] {
            assert!(view.activate_action(kind));
        }
        assert!(!view.activate_action(ActionKind::RefreshMetadata));
        assert!(!view.activate_action(ActionKind::Match));
        assert!(!view.activate_action(ActionKind::PlayNext));

        assert_eq!(
            view.events(),
            vec![
                LibraryEvent::Scan(PathBuf::from("C:/library")),
                LibraryEvent::ScanAll,
                LibraryEvent::CancelScan,
                LibraryEvent::Play(vec![path.clone()]),
                LibraryEvent::ToggleWatched(vec![path.clone()]),
                LibraryEvent::Reveal(path.clone()),
                LibraryEvent::Remove(vec![path]),
            ]
        );
        assert!(view.events().is_empty());
    }

    #[test]
    fn open_sources_pushes_manage_sources_event() {
        let mut view = LibraryView::new(Vec::new());
        view.open_sources();
        assert_eq!(view.events(), vec![LibraryEvent::ManageSources]);
        assert!(view.events().is_empty());
    }

    #[test]
    fn search_edits_commit_only_after_the_debounce_window() {
        let mut view = make_view(vec![
            movie("C:/library/Arrival.mkv", "Arrival", false),
            movie("C:/library/Blade.mkv", "Blade Runner", false),
        ]);
        view.set_debounce_ms(DEFAULT_DEBOUNCE_MS);
        view.tick(1_000);
        assert!(view.handle_key(&key("ctrl-f")));
        for character in "arrival".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert_eq!(view.search_text(), "arrival");
        assert_eq!(view.committed_search_text(), "");
        assert!(!view.tick(1_149));
        assert!(view.tick(1_150));
        assert_eq!(view.committed_search_text(), "arrival");
        assert!(!view.tick(1_151));
        assert_eq!(view.visible_rows().len(), 1);
        assert_eq!(view.visible_rows()[0].label, "Arrival");

        view.set_search_text("blade", 2_000);
        assert!(!view.tick(2_149));
        assert!(view.tick(2_150));
        assert_eq!(view.visible_rows()[0].label, "Blade Runner");
    }

    #[test]
    fn snapshot_replacement_restores_cursor_and_selection_by_key() {
        let mut view = make_view(vec![
            movie("C:/library/A.mkv", "Arrival", false),
            movie("C:/library/B.mkv", "Blade Runner", false),
        ]);
        view.set_cursor(1);
        view.select_current(SelectModifiers::default());
        let selected = view.selected_keys().iter().next().unwrap().clone();

        let mut updated = vec![
            movie("C:/library/A.mkv", "Arrival", true),
            movie("C:/library/B.mkv", "Blade Runner", false),
        ];
        updated.reverse();
        view.set_items(updated);
        assert!(view.selected_keys().contains(&selected));
        assert_eq!(view.detail().title, "Blade Runner");

        let mut groups = view.groups().clone();
        groups.movies.reverse();
        view.set_groups(groups);
        assert!(view.selected_keys().contains(&selected));
        assert_eq!(view.detail().title, "Blade Runner");
    }

    #[test]
    fn host_updates_preserve_panel_owned_filter_and_search() {
        let mut view = make_view(vec![
            movie("C:/library/A.mkv", "Arrival", false),
            movie("C:/library/B.mkv", "Blade Runner", false),
        ]);
        view.set_search_text("arrival", 1_000);
        view.tick(1_150);
        view.upsert_item(
            movie("C:/library/A.mkv", "Arrival", true),
            Some(PathBuf::from("C:/library/poster.jpg")),
        );
        assert_eq!(view.visible_rows().len(), 1);
        assert!(view.visible_rows()[0].watched);
        assert!(!view.next_watched_state(&[PathBuf::from("C:/library/A.mkv")]));

        view.set_search_text("", 2_000);
        view.tick(2_150);
        view.set_watched(&[PathBuf::from("C:/library/B.mkv")], true);
        view.remove_paths(&[PathBuf::from("C:/library/A.mkv")]);
        assert_eq!(view.items.len(), 1);
        assert_eq!(view.visible_rows()[0].label, "Blade Runner");
        assert!(view.artwork.is_empty());
    }

    #[test]
    fn escape_clears_search_before_closing() {
        let mut view = make_view(vec![movie("C:/library/A.mkv", "Arrival", false)]);
        assert!(view.handle_key(&key("ctrl-f")));
        for character in "arrival".chars() {
            assert!(view.handle_key(&key(&character.to_string())));
        }
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.search_text(), "");
        assert_eq!(view.committed_search_text(), "");
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![LibraryEvent::Close]);
    }

    #[test]
    fn empty_loading_error_and_no_match_states_are_distinct() {
        let mut view = LibraryView::new(Vec::new());
        assert_eq!(view.status(), LibraryStatus::Empty);
        view.set_loading(true);
        assert_eq!(view.status(), LibraryStatus::Loading);
        view.set_error(Some("scan failed".into()));
        assert_eq!(view.status(), LibraryStatus::Error("scan failed"));
        view.set_error(None);
        view.set_loading(false);
        assert_eq!(view.status(), LibraryStatus::Empty);

        view.set_items(vec![movie("C:/library/A.mkv", "Arrival", true)]);
        view.set_filter(LibraryFilter::Unwatched);
        assert_eq!(view.status(), LibraryStatus::NoMatches);
    }

    #[test]
    fn library_keys_are_consumed_without_stealing_host_keys() {
        let mut empty = LibraryView::new(Vec::new());
        assert!(!empty.handle_key(&key("down")));
        assert!(!empty.handle_key(&key("q")));
        assert!(empty.handle_key(&key("ctrl-f")));
        assert!(empty.handle_key(&key("escape")));

        let mut view = make_view(vec![
            movie("C:/library/A.mkv", "Arrival", false),
            movie("C:/library/B.mkv", "Blade Runner", false),
        ]);
        for value in ["down", "end", "down", "home", "pageup", "pagedown"] {
            assert!(view.handle_key(&key(value)), "{value}");
        }
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.events().len(), 1);
        assert!(!view.handle_key(&key("backspace")));
        assert!(!view.handle_key(&key("space")));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![LibraryEvent::Close]);

        assert!(view.handle_key(&key("ctrl-f")));
        assert!(view.handle_key(&key("x")));
        assert!(view.handle_key(&key("backspace")));
        assert_eq!(view.search_text(), "");
        assert!(view.handle_key(&key("escape")));

        let mut shows = make_view(vec![episode("C:/library/Show/S01E01.mkv", "Show")]);
        shows.set_view(ViewMode::Shows);
        assert!(shows.handle_key(&key("enter")));
        assert_eq!(shows.breadcrumbs().len(), 1);
        assert!(shows.handle_key(&key("backspace")));
        assert!(shows.breadcrumbs().is_empty());

        shows.context_open = true;
        assert!(shows.handle_key(&key("space")));
        assert!(shows.handle_key(&key("escape")));
        assert!(!shows.context_open);
    }
}
