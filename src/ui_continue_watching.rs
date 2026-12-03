//! Host-driven GPUI Continue Watching / Recently Played panel.
//!
//! The view owns presentation, filtering and a [`WatchList`] cursor over the
//! visible rows. The host feeds [`WatchEntry`] values, drains [`ContinueEvent`]s
//! and owns playback, watch-state writes and library navigation. Nothing here
//! opens a database, writes settings or starts playback.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    div, img, px, relative, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, ObjectFit,
    Render, SharedString, Window,
};

use crate::library::MediaKind;
use crate::text_edit::{self, KeyEdit, TextEditState};
use crate::watch_state_ui::{
    self, ContinueFilter, ContinueRow, ListOptions, NavKey, WatchEntry, WatchList,
};

use crate::palette::*;
const UNKNOWN_LABEL: &str = "—";

/// Effects the host must carry out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContinueEvent {
    Resume(String),
    MarkWatched(String),
    ResetProgress(String),
    RemoveFromList(String),
    OpenLibrary,
    Close,
}

/// `M:SS` / `H:MM:SS` oldness of a watch timestamp, using a host-supplied clock.
pub fn format_last_played(at: i64, now: i64) -> String {
    if at < 0 || now < at {
        return UNKNOWN_LABEL.to_owned();
    }
    let delta = now - at;
    if delta < 60 {
        return "Just now".to_owned();
    }
    if delta < 3_600 {
        return format!("{}m ago", delta / 60);
    }
    if delta < 86_400 {
        return format!("{}h ago", delta / 3_600);
    }
    format!("{}d ago", delta / 86_400)
}

/// GPUI shell around the UI-free watch lists.
pub struct ContinueWatchingView {
    entries: Vec<WatchEntry>,
    filter: ContinueFilter,
    options: ListOptions,
    rows: Vec<ContinueRow>,
    recent: Vec<WatchEntry>,
    most: Vec<WatchEntry>,
    list: WatchList,
    search: TextEditState,
    searching: bool,
    events: Vec<ContinueEvent>,
}

impl Default for ContinueWatchingView {
    fn default() -> Self {
        Self::new()
    }
}

impl ContinueWatchingView {
    pub fn new() -> Self {
        let mut this = Self {
            entries: Vec::new(),
            filter: ContinueFilter::default(),
            options: ListOptions::default(),
            rows: Vec::new(),
            recent: Vec::new(),
            most: Vec::new(),
            list: WatchList::default(),
            search: TextEditState::with_limits(
                "Search title or show",
                text_edit::DEFAULT_MAX_BYTES,
                text_edit::DEFAULT_MAX_CHARS,
            ),
            searching: false,
            events: Vec::new(),
        };
        this.recompute();
        this
    }

    /// Replace the host's watch snapshot and rebuild every list.
    pub fn set_entries(&mut self, entries: Vec<WatchEntry>) {
        self.entries = entries;
        self.recompute();
    }

    /// Change kind / search / hide-finished filtering.
    pub fn set_filter(&mut self, filter: ContinueFilter) {
        self.filter = filter;
        self.search
            .set_text(self.filter.search.as_deref().unwrap_or(""));
        self.recompute();
    }

    /// Change the list cap, time window and reference clock.
    pub fn set_options(&mut self, options: ListOptions) {
        self.options = options;
        self.recompute();
    }

    pub fn filter(&self) -> &ContinueFilter {
        &self.filter
    }

    pub fn rows(&self) -> &[ContinueRow] {
        &self.rows
    }

    pub fn recent(&self) -> &[WatchEntry] {
        &self.recent
    }

    pub fn most_played(&self) -> &[WatchEntry] {
        &self.most
    }

    pub fn current_key(&self) -> Option<&str> {
        self.list.current_key()
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<ContinueEvent> {
        std::mem::take(&mut self.events)
    }

    fn recompute(&mut self) {
        let mut base = self.entries.clone();
        if self.filter.hide_finished {
            base.retain(|entry| {
                !watch_state_ui::is_finished(entry.position, entry.duration, entry.completed)
            });
        }
        self.recent = watch_state_ui::recent(base.clone(), &self.options);
        self.most = watch_state_ui::most_played(base, &self.options);
        self.rows =
            watch_state_ui::continue_rows(self.entries.clone(), &self.filter, &self.options);
        self.list
            .set_keys(self.rows.iter().map(|row| row.key.clone()));
    }

    fn push(&mut self, event: ContinueEvent) {
        self.events.push(event);
    }

    /// Resume the selected row. Returns `false` when nothing is selected.
    pub fn resume_selected(&mut self) -> bool {
        let Some(key) = self.list.current_key().map(str::to_owned) else {
            return false;
        };
        self.push(ContinueEvent::Resume(key));
        true
    }

    /// Queue a watched marker for the selected row.
    pub fn mark_watched(&mut self) -> bool {
        let Some(key) = self.list.current_key().map(str::to_owned) else {
            return false;
        };
        self.push(ContinueEvent::MarkWatched(key));
        true
    }

    /// Queue a progress reset for the selected row.
    pub fn reset_progress(&mut self) -> bool {
        let Some(key) = self.list.current_key().map(str::to_owned) else {
            return false;
        };
        self.push(ContinueEvent::ResetProgress(key));
        true
    }

    /// Drop the selected row locally and move the cursor to the next one.
    pub fn remove_selected(&mut self) -> bool {
        let Some(key) = self.list.current_key().map(str::to_owned) else {
            return false;
        };
        self.push(ContinueEvent::RemoveFromList(key.clone()));
        self.entries.retain(|entry| entry.key != key);
        self.recompute();
        true
    }

    pub fn open_library(&mut self) {
        self.push(ContinueEvent::OpenLibrary);
    }

    pub fn close(&mut self) {
        self.push(ContinueEvent::Close);
    }

    /// Return `true` when the view consumed the keystroke.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;

        if self.searching {
            match key {
                "escape" | "esc" | "enter" | "return" => {
                    self.searching = false;
                    return true;
                }
                _ => {
                    let edit = text_edit::key_edit(
                        &search_key(keystroke),
                        ctrl,
                        keystroke.modifiers.shift,
                    );
                    if edit == KeyEdit::None
                        || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
                    {
                        return false;
                    }
                    self.search.apply(edit, "");
                    self.filter.search = Some(self.search.text().to_owned());
                    self.recompute();
                    return true;
                }
            }
        }

        if ctrl && key.eq_ignore_ascii_case("f") {
            self.searching = true;
            return true;
        }

        let extend = keystroke.modifiers.shift;
        match key {
            "left" | "up" => {
                if self.rows.is_empty() {
                    return false;
                }
                self.list.navigate(NavKey::Previous, extend);
                true
            }
            "right" | "down" => {
                if self.rows.is_empty() {
                    return false;
                }
                self.list.navigate(NavKey::Next, extend);
                true
            }
            "home" | "end" => {
                if self.rows.is_empty() {
                    return false;
                }
                self.list.navigate(
                    if key == "home" {
                        NavKey::Home
                    } else {
                        NavKey::End
                    },
                    extend,
                );
                true
            }
            "enter" | "return" => self.resume_selected(),
            "delete" => self.remove_selected(),
            "escape" | "esc" => {
                self.close();
                true
            }
            "l" => {
                self.open_library();
                true
            }
            "1" if !ctrl && !keystroke.modifiers.alt => {
                self.set_kind(None);
                true
            }
            "2" if !ctrl && !keystroke.modifiers.alt => {
                self.set_kind(Some(MediaKind::Movie));
                true
            }
            "3" if !ctrl && !keystroke.modifiers.alt => {
                self.set_kind(Some(MediaKind::Episode));
                true
            }
            "4" if !ctrl && !keystroke.modifiers.alt => {
                self.set_kind(Some(MediaKind::Other));
                true
            }
            "h" if !ctrl && !keystroke.modifiers.alt => {
                self.toggle_hide_finished();
                true
            }
            _ => false,
        }
    }

    fn select_row(&mut self, index: usize) {
        self.list.navigate(NavKey::Home, false);
        for _ in 0..index {
            self.list.navigate(NavKey::Next, false);
        }
    }

    fn select_key(&mut self, key: &str) {
        if let Some(index) = self.rows.iter().position(|row| row.key == key) {
            self.select_row(index);
        }
    }

    fn set_kind(&mut self, kind: Option<MediaKind>) {
        self.filter.kind = kind;
        self.recompute();
    }

    fn toggle_hide_finished(&mut self) {
        self.filter.hide_finished = !self.filter.hide_finished;
        self.recompute();
    }

    fn clear_search(&mut self) {
        self.search.set_text("");
        self.filter.search = None;
        self.recompute();
    }
}

impl Render for ContinueWatchingView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Geist")
            .child(self.header(cx))
            .child(self.filters(cx))
            .child(
                div()
                    .id("continue-scroll")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .child(if self.rows.is_empty() {
                        self.empty_state(cx)
                    } else {
                        self.card_list(cx)
                    }),
            )
            .child(self.sections(cx))
            .child(self.footer())
    }
}

impl ContinueWatchingView {
    fn header(&self, cx: &Context<Self>) -> gpui::Div {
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
                            .child("Continue watching"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(TEXT_DIM))
                            .child(format!(
                                "{} in progress · {} recent · {} most played",
                                self.rows.len(),
                                self.recent.len(),
                                self.most.len()
                            )),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(
                        self.button("continue-open-library", "Library", false, cx, |this| {
                            this.open_library()
                        }),
                    )
                    .child(self.button("continue-close", "Close", false, cx, |this| this.close())),
            )
    }

    fn filters(&self, cx: &Context<Self>) -> gpui::Div {
        let kinds: [(Option<MediaKind>, &str); 3] = [
            (None, "All"),
            (Some(MediaKind::Movie), "Movies"),
            (Some(MediaKind::Episode), "Shows"),
        ];
        let mut kinds_row = div().flex().items_center().gap(px(4.0));
        for (kind, label) in kinds {
            let active = self.filter.kind == kind;
            kinds_row = kinds_row.child(
                div()
                    .id(ElementId::Name(format!("continue-kind-{label}").into()))
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded_md()
                    .bg(if active {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE_ALT)
                    })
                    .border_1()
                    .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
                    .flex()
                    .items_center()
                    .text_size(px(10.5))
                    .text_color(if active { rgb(ACCENT_TEXT) } else { rgb(TEXT) })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)))
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_kind(kind);
                        cx.notify();
                    })),
            );
        }

        let text = self.search.text().to_owned();
        let cursor = self.search.cursor();
        let display = if self.searching && !text.is_empty() {
            format!("{}|{}", &text[..cursor], &text[cursor..])
        } else if text.is_empty() {
            self.search.placeholder().to_owned()
        } else {
            text
        };
        let mut search = div()
            .id("continue-search")
            .h(px(26.0))
            .w(px(210.0))
            .px(px(8.0))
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
            .cursor_text()
            .text_size(px(11.0))
            .text_color(if self.search.text().is_empty() {
                rgb(TEXT_DIM)
            } else {
                rgb(TEXT)
            })
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.searching = true;
                cx.notify();
            }))
            .child(display);
        if !self.search.text().is_empty() {
            search = search.child(
                div()
                    .id("continue-search-clear")
                    .pl(px(6.0))
                    .text_color(rgb(TEXT_DIM))
                    .cursor_pointer()
                    .child("x")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.clear_search();
                        cx.notify();
                    })),
            );
        }

        div()
            .px(px(16.0))
            .py(px(8.0))
            .flex()
            .items_center()
            .gap(px(10.0))
            .child(kinds_row)
            .child(
                div()
                    .id("continue-hide-finished")
                    .h(px(24.0))
                    .px(px(9.0))
                    .rounded_md()
                    .bg(if self.filter.hide_finished {
                        rgb(SURFACE_HOVER)
                    } else {
                        rgb(SURFACE_ALT)
                    })
                    .border_1()
                    .border_color(if self.filter.hide_finished {
                        rgb(ACCENT)
                    } else {
                        rgb(BORDER)
                    })
                    .flex()
                    .items_center()
                    .text_size(px(10.5))
                    .text_color(if self.filter.hide_finished {
                        rgb(ACCENT_TEXT)
                    } else {
                        rgb(TEXT_DIM)
                    })
                    .cursor_pointer()
                    .child("Hide finished")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.toggle_hide_finished();
                        cx.notify();
                    })),
            )
            .child(search)
    }

    fn empty_state(&self, cx: &Context<Self>) -> gpui::Div {
        div()
            .flex_1()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(10.0))
            .p(px(24.0))
            .text_center()
            .child(
                div()
                    .text_size(px(18.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Nothing to resume"),
            )
            .child(
                div()
                    .max_w(px(420.0))
                    .text_size(px(11.5))
                    .text_color(rgb(TEXT_DIM))
                    .child("Play something, or clear the filters to see more items."),
            )
            .child(
                self.button("continue-empty-library", "Open library", true, cx, |this| {
                    this.open_library()
                }),
            )
    }

    fn card_list(&self, cx: &Context<Self>) -> gpui::Div {
        div()
            .p(px(14.0))
            .flex()
            .flex_wrap()
            .items_start()
            .gap(px(10.0))
            .children(
                self.rows
                    .iter()
                    .enumerate()
                    .map(|(index, row)| self.card(index, row, cx)),
            )
    }

    fn card(
        &self,
        index: usize,
        row: &ContinueRow,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let selected = self.list.current_key() == Some(row.key.as_str());
        let context = row.context_label();
        let last_played = format_last_played(row.last_played_at, self.options.now);
        let pct = row.percent;
        let mut card = div()
            .id(ElementId::Name(format!("continue-card-{}", row.key).into()))
            .w(px(232.0))
            .rounded_md()
            .bg(if selected {
                rgb(SURFACE_HOVER)
            } else {
                rgb(SURFACE)
            })
            .border_1()
            .border_color(if selected { rgb(ACCENT) } else { rgb(BORDER) })
            .overflow_hidden()
            .flex()
            .flex_col()
            .cursor_pointer()
            .hover(|style| style.border_color(rgb(MUTED)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.select_row(index);
                cx.notify();
            }));

        card = card.child(
            div()
                .flex()
                .items_center()
                .gap(px(10.0))
                .p(px(10.0))
                .child(if let Some(hint) = row.artwork_hint.as_ref() {
                    img(PathBuf::from(hint))
                        .w(px(44.0))
                        .h(px(62.0))
                        .object_fit(ObjectFit::Cover)
                        .rounded_sm()
                        .into_any_element()
                } else {
                    div()
                        .w(px(44.0))
                        .h(px(62.0))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded_sm()
                        .bg(rgb(SURFACE_ALT))
                        .text_size(px(18.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(MUTED))
                        .child(row.title.chars().next().unwrap_or('?').to_string())
                        .into_any_element()
                })
                .child(
                    div()
                        .flex_1()
                        .min_w(px(0.0))
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(px(12.0))
                                .font_weight(FontWeight::SEMIBOLD)
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .child(row.title.clone()),
                        )
                        .when(!context.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_size(px(9.5))
                                    .text_color(rgb(TEXT_DIM))
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .text_ellipsis()
                                    .child(context),
                            )
                        })
                        .child(
                            div()
                                .text_size(px(9.5))
                                .text_color(rgb(TEXT_DIM))
                                .child(format!("{} · {}", kind_label(row.kind), last_played)),
                        ),
                ),
        );

        card = card.child(
            div()
                .px(px(10.0))
                .pb(px(6.0))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .h(px(4.0))
                        .w_full()
                        .rounded_full()
                        .bg(rgb(SURFACE_HOVER))
                        .child(
                            div()
                                .h_full()
                                .w(relative(pct as f32 / 100.0))
                                .rounded_full()
                                .bg(rgb(ACCENT)),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .text_size(px(9.5))
                        .text_color(rgb(TEXT_DIM))
                        .child(format!("{} left", row.remaining_label()))
                        .child(row.percent_label()),
                ),
        );

        let key = row.key.clone();
        let (resume, watched, reset, remove) = (key.clone(), key.clone(), key.clone(), key.clone());
        card.child(
            div()
                .px(px(8.0))
                .pb(px(8.0))
                .flex()
                .items_center()
                .gap(px(4.0))
                .child(self.button(
                    format!("continue-resume-{key}"),
                    "Resume",
                    true,
                    cx,
                    move |this| {
                        this.select_key(&resume);
                        this.resume_selected();
                    },
                ))
                .child(self.button(
                    format!("continue-watched-{key}"),
                    "Watched",
                    false,
                    cx,
                    move |this| {
                        this.select_key(&watched);
                        this.mark_watched();
                    },
                ))
                .child(self.button(
                    format!("continue-reset-{key}"),
                    "Reset",
                    false,
                    cx,
                    move |this| {
                        this.select_key(&reset);
                        this.reset_progress();
                    },
                ))
                .child(self.button(
                    format!("continue-remove-{key}"),
                    "Remove",
                    false,
                    cx,
                    move |this| {
                        this.select_key(&remove);
                        this.remove_selected();
                    },
                )),
        )
    }

    fn sections(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        div()
            .id("continue-sections")
            .max_h(px(180.0))
            .overflow_y_scroll()
            .border_t_1()
            .border_color(rgb(BORDER))
            .px(px(14.0))
            .py(px(8.0))
            .flex()
            .flex_col()
            .gap(px(6.0))
            .child(self.section("Recently played", &self.recent, cx))
            .child(self.section("Most played", &self.most, cx))
    }

    fn section(
        &self,
        title: &'static str,
        entries: &[WatchEntry],
        cx: &Context<Self>,
    ) -> gpui::Div {
        let mut row = div().flex().items_center().gap(px(6.0)).child(
            div()
                .w(px(104.0))
                .flex_shrink_0()
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(MUTED))
                .child(title.to_ascii_uppercase()),
        );
        if entries.is_empty() {
            row = row.child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(TEXT_DIM))
                    .child("Nothing here yet"),
            );
        }
        for (index, entry) in entries.iter().enumerate() {
            let key = entry.key.clone();
            let label = if title == "Most played" {
                format!("{} · {} plays", entry.title, entry.plays)
            } else {
                format!(
                    "{} · {}",
                    entry.title,
                    format_last_played(entry.last_played_at, self.options.now)
                )
            };
            row = row.child(
                div()
                    .id(ElementId::Name(format!("continue-{title}-{index}").into()))
                    .max_w(px(190.0))
                    .px(px(8.0))
                    .py(px(4.0))
                    .rounded_full()
                    .bg(rgb(SURFACE_ALT))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .flex_shrink_0()
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(SURFACE_HOVER)))
                    .text_size(px(10.0))
                    .text_color(rgb(TEXT))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .child(label)
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.push(ContinueEvent::Resume(key.clone()));
                        cx.notify();
                    })),
            );
        }
        row
    }

    fn button(
        &self,
        id: impl Into<SharedString>,
        label: &'static str,
        accent: bool,
        cx: &Context<Self>,
        on_click: impl Fn(&mut Self) + 'static,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(ElementId::Name(id.into()))
            .h(px(22.0))
            .px(px(7.0))
            .rounded_md()
            .bg(if accent {
                rgb(ACCENT)
            } else {
                rgb(SURFACE_ALT)
            })
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.0))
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
            .child("Arrows  Navigate")
            .child("Enter  Resume")
            .child("Delete  Remove")
            .child("Ctrl+F  Search")
            .child("L  Library")
            .child("Esc  Close")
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

fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "Movie",
        MediaKind::Episode => "Episode",
        MediaKind::Other => "Other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn entry(
        key: &str,
        title: &str,
        position: f64,
        duration: f64,
        at: i64,
        plays: u32,
    ) -> WatchEntry {
        WatchEntry {
            key: key.to_owned(),
            title: title.to_owned(),
            kind: MediaKind::Movie,
            artwork_hint: None,
            context: None,
            position,
            duration: Some(duration),
            speed: 1.0,
            completed: false,
            last_played_at: at,
            plays,
        }
    }

    fn view() -> ContinueWatchingView {
        let mut view = ContinueWatchingView::new();
        view.set_options(ListOptions {
            cap: 10,
            window_secs: None,
            now: 10_000,
        });
        view.set_entries(vec![
            entry("a", "Arrival", 40.0, 100.0, 9_000, 1),
            entry("b", "Blade Runner", 20.0, 100.0, 8_000, 3),
        ]);
        view
    }

    #[test]
    fn actions_queue_events_and_drain_in_order() {
        let mut view = view();
        assert!(view.handle_key(&key("enter")));
        assert!(view.mark_watched());
        assert!(view.reset_progress());
        view.open_library();
        view.close();
        assert_eq!(
            view.events(),
            vec![
                ContinueEvent::Resume("a".into()),
                ContinueEvent::MarkWatched("a".into()),
                ContinueEvent::ResetProgress("a".into()),
                ContinueEvent::OpenLibrary,
                ContinueEvent::Close,
            ]
        );
        assert!(view.events().is_empty());
    }

    #[test]
    fn arrow_keys_move_the_watch_list_cursor() {
        let mut view = view();
        assert_eq!(view.current_key(), Some("a"));
        for right in ["right", "down"] {
            assert!(view.handle_key(&key(right)));
            assert_eq!(view.current_key(), Some("b"));
            assert!(view.handle_key(&key("left")));
            assert_eq!(view.current_key(), Some("a"));
            assert!(view.handle_key(&key("up")));
            assert_eq!(view.current_key(), Some("a"));
        }
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.current_key(), Some("b"));
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.current_key(), Some("a"));
    }

    #[test]
    fn progress_and_last_played_formatting() {
        let view = view();
        let row = &view.rows()[0];
        assert_eq!(row.percent_label(), "40%");
        assert_eq!(row.remaining_label(), "1:00");
        assert_eq!(format_last_played(9_000, 10_000), "16m ago");
        assert_eq!(format_last_played(9_970, 10_000), "Just now");
        assert_eq!(format_last_played(9_900, 10_000), "1m ago");
        assert_eq!(format_last_played(10_000, 10_000), "Just now");
        assert_eq!(format_last_played(-1, 10_000), UNKNOWN_LABEL);
        assert_eq!(format_last_played(10_001, 10_000), UNKNOWN_LABEL);
    }

    #[test]
    fn empty_view_shows_no_rows_and_ignores_navigation() {
        let mut view = ContinueWatchingView::new();
        assert!(view.rows().is_empty());
        assert!(view.current_key().is_none());
        for value in ["left", "right", "up", "down", "enter", "delete"] {
            assert!(!view.handle_key(&key(value)), "{value}");
        }
        assert!(view.events().is_empty());
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![ContinueEvent::Close]);
    }

    #[test]
    fn removing_the_selection_drops_its_row_and_moves_the_cursor() {
        let mut view = view();
        assert!(view.remove_selected());
        assert_eq!(
            view.events(),
            vec![ContinueEvent::RemoveFromList("a".into())]
        );
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.current_key(), Some("b"));
        assert!(view.remove_selected());
        assert!(view.rows().is_empty());
        assert!(view.current_key().is_none());
        assert!(!view.remove_selected());
    }

    #[test]
    fn filters_restrict_rows_and_visibility_of_finished_items() {
        let mut view = ContinueWatchingView::new();
        let mut episode = entry("e", "Severance", 10.0, 100.0, 9_500, 5);
        episode.kind = MediaKind::Episode;
        view.set_entries(vec![
            entry("a", "Arrival", 10.0, 100.0, 9_000, 1),
            episode,
            entry("done", "Finished", 99.0, 100.0, 9_800, 2),
        ]);
        assert_eq!(
            view.rows().len(),
            2,
            "finished items are never continue rows"
        );
        assert!(
            view.recent().iter().any(|item| item.key == "done"),
            "finished items still show in recently played by default"
        );

        view.set_filter(ContinueFilter {
            kind: Some(MediaKind::Episode),
            ..Default::default()
        });
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].key, "e");

        view.set_filter(ContinueFilter {
            search: Some("ARRIVAL".into()),
            ..Default::default()
        });
        assert_eq!(view.rows().len(), 1);
        assert_eq!(view.rows()[0].key, "a");

        view.set_filter(ContinueFilter {
            hide_finished: true,
            ..Default::default()
        });
        assert_eq!(view.rows().len(), 2);
        assert!(view.recent().iter().all(|item| item.key != "done"));
    }
}
