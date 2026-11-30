//! Host-driven GPUI audio / subtitle / chapter popup.
//!
//! The view owns presentation, focus and keyboard navigation and queues
//! [`TrackMenuEvent`] values for the host. The host supplies a `MediaInfo`
//! snapshot, external sidecar candidates and the authoritative current
//! selections, and drains the queue with [`TrackMenuView::events`]. Nothing here
//! touches the engine, the player, the filesystem or global settings.

use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{div, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window};

use crate::engine::TrackSelection;
use crate::player::format_time;
use crate::probe::{ChapterInfo, MediaInfo};
use crate::subtitle_service::Candidate;
use crate::track_model::SubtitleChoice;

const SURFACE: u32 = 0x151518;
const PANEL: u32 = 0x1a1a20;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const DANGER: u32 = 0xff9aa2;
const FONT: &str = "Segoe UI";
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_CHECK: &str = "\u{e73e}";
/// Seconds per subtitle-delay step in the popup and its keyboard shortcuts.
pub const DELAY_STEP: f64 = 0.1;

const BITMAP_UNSUPPORTED: &str = "bitmap subtitles are not supported";
const EXTERNAL_MISSING: &str = "external subtitle is missing";

/// Intents requested by the popup. The host performs every selection, seek and
/// delay change; the view only reports what the user chose.
#[derive(Debug, Clone, PartialEq)]
pub enum TrackMenuEvent {
    SelectAudio { index: u32 },
    SelectSubtitle { choice: SubtitleChoice },
    ToggleSubtitle,
    NextSubtitle,
    PrevSubtitle,
    SeekChapter { index: usize },
    CycleDelay { delta: f64 },
    OpenSubtitleSearch,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackGroup {
    Audio,
    Subtitle,
    Chapters,
}

impl TrackGroup {
    pub fn title(self) -> &'static str {
        match self {
            Self::Audio => "Audio tracks",
            Self::Subtitle => "Subtitles",
            Self::Chapters => "Chapters",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Audio => 0,
            Self::Subtitle => 1,
            Self::Chapters => 2,
        }
    }

    fn from_index(index: usize) -> Self {
        match index % 3 {
            0 => Self::Audio,
            1 => Self::Subtitle,
            _ => Self::Chapters,
        }
    }
}

/// What activating a row asks the host to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackRowKind {
    Audio { index: u32 },
    Subtitle(SubtitleChoice),
    Chapter { index: usize },
}

/// One row of the popup. `selected` drives the checkmark; a disabled row is
/// still shown so the user can see why it cannot be selected.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrackRow {
    pub group: TrackGroup,
    pub kind: TrackRowKind,
    pub label: String,
    pub detail: String,
    pub selected: bool,
    pub disabled_reason: Option<&'static str>,
}

impl TrackRow {
    pub fn enabled(&self) -> bool {
        self.disabled_reason.is_none()
    }
}

/// FFprobe names for image-based tracks the subtitle renderer cannot display.
fn is_bitmap_codec(codec: &str) -> bool {
    let codec = codec.trim().to_ascii_lowercase();
    codec.contains("bitmap")
        || matches!(
            codec.as_str(),
            "dvd_subtitle" | "dvb_subtitle" | "hdmv_pgs_subtitle" | "xsub" | "pgs"
        )
}

fn flag(title: Option<&str>, token: &str) -> bool {
    title.is_some_and(|title| title.to_ascii_lowercase().contains(token))
}

fn language_tag(language: Option<&str>) -> Option<String> {
    language
        .map(str::trim)
        .filter(|tag| !tag.is_empty() && !tag.eq_ignore_ascii_case("und"))
        .map(str::to_owned)
}

fn join_parts(parts: &[String]) -> String {
    parts.join(" \u{b7} ")
}

pub struct TrackMenuView {
    media: MediaInfo,
    externals: Vec<Candidate>,
    channels: BTreeMap<u32, u32>,
    default_audio: Option<u32>,
    missing_externals: Vec<String>,
    audio: TrackSelection,
    subtitle: SubtitleChoice,
    chapter: Option<usize>,
    delay_secs: f64,
    group: TrackGroup,
    cursor: usize,
    events: Vec<TrackMenuEvent>,
}

impl Default for TrackMenuView {
    fn default() -> Self {
        Self::new()
    }
}

impl TrackMenuView {
    pub fn new() -> Self {
        Self {
            media: MediaInfo::default(),
            externals: Vec::new(),
            channels: BTreeMap::new(),
            default_audio: None,
            missing_externals: Vec::new(),
            audio: TrackSelection::Auto,
            subtitle: SubtitleChoice::Off,
            chapter: None,
            delay_secs: 0.0,
            group: TrackGroup::Audio,
            cursor: 0,
            events: Vec::new(),
        }
    }

    // ---- host feeds ----------------------------------------------------------

    /// Replace the media snapshot and the external sidecar candidates. This
    /// resets nothing about the current selections; feed those separately.
    pub fn set_media(&mut self, media: &MediaInfo, externals: Vec<Candidate>) {
        self.media = media.clone();
        self.externals = externals;
    }

    /// Replace the authoritative current state. Events do not mutate it.
    pub fn set_current(
        &mut self,
        audio: TrackSelection,
        subtitle: SubtitleChoice,
        chapter: Option<usize>,
        delay_secs: f64,
    ) {
        self.audio = audio;
        self.subtitle = subtitle;
        self.chapter = chapter;
        self.delay_secs = if delay_secs.is_finite() {
            delay_secs
        } else {
            0.0
        };
    }

    /// Channel counts keyed by absolute audio stream index, plus the stream the
    /// container flags as default.
    pub fn set_audio_details(&mut self, default_audio: Option<u32>, channels: BTreeMap<u32, u32>) {
        self.default_audio = default_audio;
        self.channels = channels;
    }

    /// Mark external candidate ids whose files were removed or changed since
    /// discovery. They stay visible but become inert.
    pub fn set_missing_externals(&mut self, ids: impl IntoIterator<Item = String>) {
        self.missing_externals = ids.into_iter().collect();
    }

    // ---- read side -----------------------------------------------------------

    pub fn events(&mut self) -> Vec<TrackMenuEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn group(&self) -> TrackGroup {
        self.group
    }

    /// Position of the focused row inside the active group.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn focused(&self) -> Option<TrackRow> {
        let (_, row) = self.group_rows().get(self.cursor).cloned()?;
        Some(row)
    }

    pub fn delay_secs(&self) -> f64 {
        self.delay_secs
    }

    /// All rows in display order: audio, subtitle (Off first), then chapters.
    pub fn rows(&self) -> Vec<TrackRow> {
        let mut rows = Vec::new();
        for track in &self.media.audio_tracks {
            let index = track.index;
            let selected = self.audio == TrackSelection::Stream(index);
            let mut parts = vec![
                if track.codec.trim().is_empty() {
                    "unknown".to_owned()
                } else {
                    track.codec.clone()
                },
                self.channels
                    .get(&index)
                    .map(|channels| format!("{channels} ch"))
                    .unwrap_or_else(|| "channels unknown".to_owned()),
            ];
            if let Some(language) = language_tag(track.language.as_deref()) {
                parts.push(language);
            }
            if self.default_audio == Some(index) {
                parts.push("default".to_owned());
            }
            if selected {
                parts.push("current".to_owned());
            }
            rows.push(TrackRow {
                group: TrackGroup::Audio,
                kind: TrackRowKind::Audio { index },
                label: format!("Track {index}"),
                detail: join_parts(&parts),
                selected,
                disabled_reason: None,
            });
        }

        rows.push(TrackRow {
            group: TrackGroup::Subtitle,
            kind: TrackRowKind::Subtitle(SubtitleChoice::Off),
            label: "Off".to_owned(),
            detail: "subtitles disabled".to_owned(),
            selected: self.subtitle == SubtitleChoice::Off,
            disabled_reason: None,
        });
        for track in &self.media.subtitle_tracks {
            let index = track.index;
            let choice = SubtitleChoice::Embedded(index);
            let mut parts = vec![if track.codec.trim().is_empty() {
                "unknown".to_owned()
            } else {
                track.codec.clone()
            }];
            if let Some(language) = language_tag(track.language.as_deref()) {
                parts.push(language);
            }
            if flag(track.title.as_deref(), "forced") {
                parts.push("forced".to_owned());
            }
            if flag(track.title.as_deref(), "sdh") || flag(track.title.as_deref(), "hearing") {
                parts.push("SDH".to_owned());
            }
            rows.push(TrackRow {
                group: TrackGroup::Subtitle,
                kind: TrackRowKind::Subtitle(choice.clone()),
                label: format!("Track {index}"),
                detail: join_parts(&parts),
                selected: self.subtitle == choice,
                disabled_reason: is_bitmap_codec(&track.codec).then_some(BITMAP_UNSUPPORTED),
            });
        }
        for candidate in &self.externals {
            let choice = SubtitleChoice::External(candidate.id.clone());
            let name = candidate
                .path
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .unwrap_or_else(|| candidate.id.clone());
            let mut parts = vec![
                "external".to_owned(),
                candidate.format.extension().to_ascii_uppercase(),
            ];
            if let Some(language) = language_tag(candidate.language.as_deref()) {
                parts.push(language);
            }
            if candidate.forced {
                parts.push("forced".to_owned());
            }
            if candidate.sdh {
                parts.push("SDH".to_owned());
            }
            rows.push(TrackRow {
                group: TrackGroup::Subtitle,
                kind: TrackRowKind::Subtitle(choice.clone()),
                label: name,
                detail: join_parts(&parts),
                selected: self.subtitle == choice,
                disabled_reason: self
                    .missing_externals
                    .contains(&candidate.id)
                    .then_some(EXTERNAL_MISSING),
            });
        }

        for (index, chapter) in self.media.chapters.iter().enumerate() {
            rows.push(self.chapter_row(index, chapter));
        }
        rows
    }

    fn chapter_row(&self, index: usize, chapter: &ChapterInfo) -> TrackRow {
        let name = chapter
            .title
            .as_deref()
            .filter(|title| !title.trim().is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("Chapter {}", index + 1));
        TrackRow {
            group: TrackGroup::Chapters,
            kind: TrackRowKind::Chapter { index },
            label: name,
            detail: format_time(chapter.start),
            selected: self.chapter == Some(index),
            disabled_reason: None,
        }
    }

    /// Rows for the active group, paired with their position inside that group.
    fn group_rows(&self) -> Vec<(usize, TrackRow)> {
        self.rows()
            .into_iter()
            .filter(|row| row.group == self.group)
            .enumerate()
            .collect()
    }

    fn find_row(&self, group: TrackGroup, position: usize) -> Option<TrackRow> {
        self.rows()
            .into_iter()
            .filter(|row| row.group == group)
            .nth(position)
    }

    // ---- host actions --------------------------------------------------------

    pub fn select_audio(&mut self, index: u32) -> bool {
        let kind = TrackRowKind::Audio { index };
        if !self
            .rows()
            .iter()
            .any(|row| row.kind == kind && row.enabled())
        {
            return false;
        }
        self.events.push(TrackMenuEvent::SelectAudio { index });
        true
    }

    pub fn select_subtitle(&mut self, choice: SubtitleChoice) -> bool {
        if !self.rows().iter().any(|row| {
            row.enabled()
                && matches!(&row.kind, TrackRowKind::Subtitle(candidate) if candidate == &choice)
        }) {
            return false;
        }
        self.events.push(TrackMenuEvent::SelectSubtitle { choice });
        true
    }

    fn has_subtitle_choices(&self) -> bool {
        self.rows().iter().any(|row| {
            row.enabled()
                && matches!(row.kind, TrackRowKind::Subtitle(ref choice) if *choice != SubtitleChoice::Off)
        })
    }

    pub fn toggle_subtitle(&mut self) -> bool {
        if !self.has_subtitle_choices() {
            return false;
        }
        self.events.push(TrackMenuEvent::ToggleSubtitle);
        true
    }

    pub fn next_subtitle(&mut self) -> bool {
        if !self.has_subtitle_choices() {
            return false;
        }
        self.events.push(TrackMenuEvent::NextSubtitle);
        true
    }

    pub fn prev_subtitle(&mut self) -> bool {
        if !self.has_subtitle_choices() {
            return false;
        }
        self.events.push(TrackMenuEvent::PrevSubtitle);
        true
    }

    pub fn seek_chapter(&mut self, index: usize) -> bool {
        let kind = TrackRowKind::Chapter { index };
        if !self
            .rows()
            .iter()
            .any(|row| row.kind == kind && row.enabled())
        {
            return false;
        }
        self.events.push(TrackMenuEvent::SeekChapter { index });
        true
    }

    /// Event only; the host owns the clamped delay value.
    pub fn cycle_delay(&mut self, delta: f64) -> bool {
        if !delta.is_finite() || delta == 0.0 {
            return false;
        }
        self.events.push(TrackMenuEvent::CycleDelay { delta });
        true
    }

    pub fn open_subtitle_search(&mut self) -> bool {
        self.events.push(TrackMenuEvent::OpenSubtitleSearch);
        true
    }

    pub fn close(&mut self) -> bool {
        self.events.push(TrackMenuEvent::Close);
        true
    }

    // ---- keyboard ------------------------------------------------------------

    /// Consume a keystroke when the popup owns it. Arrows move inside the
    /// active group, Tab moves between groups, Enter activates the focused row.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        match key {
            "up" => self.move_cursor(-1),
            "down" => self.move_cursor(1),
            "tab" => self.move_group(if keystroke.modifiers.shift { -1 } else { 1 }),
            "enter" | "return" => self.activate_focused(),
            "escape" | "esc" => self.close(),
            "space" => self.toggle_subtitle(),
            "[" => self.prev_subtitle(),
            "]" => self.next_subtitle(),
            "-" => self.cycle_delay(-DELAY_STEP),
            "=" | "+" => self.cycle_delay(DELAY_STEP),
            "s" => self.open_subtitle_search(),
            _ => false,
        }
    }

    fn move_cursor(&mut self, step: isize) -> bool {
        let len = self.group_rows().len();
        if len == 0 {
            return false;
        }
        // Clamp at the ends but still consume the key: the popup owns arrows
        // while it is open, so they must not reach player volume bindings.
        self.cursor = (self.cursor as isize + step).clamp(0, len as isize - 1) as usize;
        true
    }

    fn move_group(&mut self, step: isize) -> bool {
        let from = self.group.index() as isize;
        let next = TrackGroup::from_index((from + step).rem_euclid(3) as usize);
        self.group = next;
        self.cursor = self.cursor.min(self.group_rows().len().saturating_sub(1));
        true
    }

    fn activate_row(&mut self, row: &TrackRow) -> bool {
        if !row.enabled() {
            return false;
        }
        match &row.kind {
            TrackRowKind::Audio { index } => self.select_audio(*index),
            TrackRowKind::Subtitle(choice) => self.select_subtitle(choice.clone()),
            TrackRowKind::Chapter { index } => self.seek_chapter(*index),
        }
    }

    pub fn activate_focused(&mut self) -> bool {
        let Some(row) = self.focused() else {
            return false;
        };
        self.activate_row(&row)
    }
}

impl Render for TrackMenuView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows = self.rows();
        let mut panel = div()
            .id("track-menu-panel")
            .w(px(330.0))
            .max_h(px(430.0))
            .overflow_y_scroll()
            .py(px(6.0))
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .bg(rgb(PANEL))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .occlude()
            .child(
                div()
                    .h(px(26.0))
                    .px(px(10.0))
                    .mb(px(2.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .border_b_1()
                    .border_color(rgb(BORDER))
                    .child(
                        div()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Tracks & subtitles"),
                    )
                    .child(button(cx, "track-menu-close", "\u{d7}", true, Self::close)),
            );

        for group in [
            TrackGroup::Audio,
            TrackGroup::Subtitle,
            TrackGroup::Chapters,
        ] {
            let group_rows: Vec<_> = rows
                .iter()
                .enumerate()
                .filter(|(_, row)| row.group == group)
                .collect();
            panel = panel.child(
                div()
                    .px(px(10.0))
                    .pt(px(5.0))
                    .pb(px(2.0))
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(format!("{} ({})", group.title(), group_rows.len())),
            );
            if group_rows.is_empty() {
                panel = panel.child(
                    div()
                        .px(px(18.0))
                        .h(px(22.0))
                        .flex()
                        .items_center()
                        .text_size(px(10.5))
                        .text_color(rgb(MUTED))
                        .child("none"),
                );
            }
            for (position, (_, row)) in group_rows.into_iter().enumerate() {
                panel = panel.child(self.row(cx, group, position, row));
            }
        }

        panel.child(
            div()
                .mx(px(10.0))
                .mt(px(6.0))
                .pt(px(6.0))
                .border_t_1()
                .border_color(rgb(BORDER))
                .flex()
                .flex_wrap()
                .gap(px(4.0))
                .child(button(
                    cx,
                    "track-menu-toggle",
                    "On/Off",
                    self.has_subtitle_choices(),
                    Self::toggle_subtitle,
                ))
                .child(button(
                    cx,
                    "track-menu-prev",
                    "\u{25c0} sub",
                    self.has_subtitle_choices(),
                    Self::prev_subtitle,
                ))
                .child(button(
                    cx,
                    "track-menu-next",
                    "sub \u{25b6}",
                    self.has_subtitle_choices(),
                    Self::next_subtitle,
                ))
                .child(button(
                    cx,
                    "track-menu-delay-down",
                    format!("{:.1}s \u{2212}", self.delay_secs),
                    true,
                    |this| this.cycle_delay(-DELAY_STEP),
                ))
                .child(button(
                    cx,
                    "track-menu-delay-up",
                    format!("{:.1}s +", self.delay_secs),
                    true,
                    |this| this.cycle_delay(DELAY_STEP),
                ))
                .child(button(
                    cx,
                    "track-menu-search",
                    "Search",
                    true,
                    Self::open_subtitle_search,
                )),
        )
    }
}

impl TrackMenuView {
    fn row(
        &self,
        cx: &mut Context<Self>,
        group: TrackGroup,
        position: usize,
        row: &TrackRow,
    ) -> gpui::Stateful<gpui::Div> {
        let focused = self.group == group && self.cursor == position;
        let disabled = !row.enabled();
        let id = ElementId::Name(format!("track-row-{group:?}-{position}").into());
        div()
            .id(id)
            .h(px(30.0))
            .mx(px(4.0))
            .px(px(8.0))
            .rounded_md()
            .flex()
            .items_center()
            .gap(px(8.0))
            .text_size(px(11.5))
            .cursor_pointer()
            .bg(if focused {
                rgb(0x2a3347)
            } else if row.selected {
                rgb(0x232a3a)
            } else {
                rgb(SURFACE)
            })
            .hover(|style| {
                style.bg(if focused {
                    rgb(0x2a3347)
                } else {
                    rgb(0x222229)
                })
            })
            .child(
                div()
                    .w(px(14.0))
                    .font_family(ICON_FONT)
                    .text_size(px(11.0))
                    .text_color(if row.selected {
                        rgb(ACCENT)
                    } else {
                        rgb(MUTED)
                    })
                    .child(if row.selected { ICON_CHECK } else { "" }),
            )
            .child(
                div()
                    .w(px(96.0))
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_color(if disabled { rgb(MUTED) } else { rgb(TEXT) })
                    .child(row.label.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .overflow_hidden()
                    .text_ellipsis()
                    .whitespace_nowrap()
                    .text_size(px(10.5))
                    .text_color(if disabled { rgb(DANGER) } else { rgb(MUTED) })
                    .child(
                        row.disabled_reason
                            .map(str::to_owned)
                            .unwrap_or_else(|| row.detail.clone()),
                    ),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.group = group;
                this.cursor = this.cursor.min(
                    this.rows()
                        .iter()
                        .filter(|candidate| candidate.group == group)
                        .count()
                        .saturating_sub(1),
                );
                if let Some(row) = this.find_row(group, position) {
                    this.activate_row(&row);
                }
                cx.notify();
            }))
    }
}

fn button(
    cx: &mut Context<TrackMenuView>,
    id: &'static str,
    label: impl Into<String>,
    enabled: bool,
    action: impl Fn(&mut TrackMenuView) -> bool + 'static,
) -> gpui::Stateful<gpui::Div> {
    let base = div()
        .id(id)
        .h(px(22.0))
        .px(px(7.0))
        .rounded_md()
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(9.5))
        .text_color(if enabled {
            rgb(0xc6c6cf)
        } else {
            rgb(0x6f6f78)
        })
        .bg(if enabled {
            rgb(0x22222a)
        } else {
            rgb(0x1c1c22)
        })
        .child(label.into());
    if enabled {
        base.cursor_pointer()
            .on_click(cx.listener(move |this, _, _, cx| {
                action(this);
                cx.notify();
            }))
    } else {
        base
    }
}

#[cfg(test)]
mod tests {
    use std::time::SystemTime;

    use super::*;
    use crate::probe::TrackInfo;
    use crate::subtitle_search::{SubtitleFormat, TextEncoding};

    fn track(index: u32, codec: &str, language: Option<&str>, title: Option<&str>) -> TrackInfo {
        TrackInfo {
            index,
            codec: codec.to_owned(),
            language: language.map(str::to_owned),
            title: title.map(str::to_owned),
        }
    }

    fn chapter(title: Option<&str>, start: f64) -> ChapterInfo {
        ChapterInfo {
            id: None,
            start,
            end: start + 10.0,
            title: title.map(str::to_owned),
        }
    }

    fn candidate(id: &str, language: Option<&str>, forced: bool, sdh: bool) -> Candidate {
        Candidate {
            id: id.to_owned(),
            path: std::path::PathBuf::from(id),
            language: language.map(str::to_owned),
            format: SubtitleFormat::Srt,
            forced,
            sdh,
            encoding: TextEncoding::Utf8,
            modified: SystemTime::UNIX_EPOCH,
            size: 1,
        }
    }

    fn media() -> MediaInfo {
        MediaInfo {
            audio_tracks: vec![
                track(1, "aac", Some("eng"), None),
                track(2, "ac3", Some("fra"), None),
            ],
            subtitle_tracks: vec![
                track(3, "subrip", Some("eng"), Some("English [forced]")),
                track(4, "ass", Some("fra"), Some("French SDH")),
            ],
            chapters: vec![
                chapter(Some("Intro"), 0.0),
                chapter(None, 60.0),
                chapter(Some("End"), 120.0),
            ],
            ..MediaInfo::default()
        }
    }

    fn view() -> TrackMenuView {
        let mut view = TrackMenuView::new();
        view.set_media(
            &media(),
            vec![candidate("movie.en.srt", Some("eng"), false, true)],
        );
        view.set_current(
            TrackSelection::Stream(1),
            SubtitleChoice::Embedded(3),
            Some(0),
            0.0,
        );
        view
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn kind(row: &TrackRow) -> TrackRowKind {
        row.kind.clone()
    }

    #[test]
    fn events_are_queued_in_order_and_drained() {
        let mut view = view();
        assert!(view.select_audio(2));
        assert!(view.select_subtitle(SubtitleChoice::Embedded(4)));
        assert!(view.select_subtitle(SubtitleChoice::External("movie.en.srt".into())));
        assert!(view.select_subtitle(SubtitleChoice::Off));
        assert!(view.toggle_subtitle());
        assert!(view.next_subtitle());
        assert!(view.prev_subtitle());
        assert!(view.seek_chapter(2));
        assert!(view.cycle_delay(-DELAY_STEP));
        assert!(view.open_subtitle_search());
        assert!(view.close());

        assert_eq!(
            view.events(),
            vec![
                TrackMenuEvent::SelectAudio { index: 2 },
                TrackMenuEvent::SelectSubtitle {
                    choice: SubtitleChoice::Embedded(4)
                },
                TrackMenuEvent::SelectSubtitle {
                    choice: SubtitleChoice::External("movie.en.srt".into())
                },
                TrackMenuEvent::SelectSubtitle {
                    choice: SubtitleChoice::Off
                },
                TrackMenuEvent::ToggleSubtitle,
                TrackMenuEvent::NextSubtitle,
                TrackMenuEvent::PrevSubtitle,
                TrackMenuEvent::SeekChapter { index: 2 },
                TrackMenuEvent::CycleDelay { delta: -0.1 },
                TrackMenuEvent::OpenSubtitleSearch,
                TrackMenuEvent::Close,
            ]
        );
        assert!(view.events().is_empty());
    }

    #[test]
    fn current_markers_show_selected_default_channels_and_chapter() {
        let mut view = view();
        view.set_audio_details(Some(1), BTreeMap::from([(1, 6), (2, 2)]));
        view.set_current(
            TrackSelection::Stream(2),
            SubtitleChoice::Embedded(4),
            Some(2),
            1.5,
        );
        let rows = view.rows();
        let audio = rows
            .iter()
            .find(|row| kind(row) == TrackRowKind::Audio { index: 2 })
            .unwrap();
        assert!(audio.selected);
        assert!(audio.detail.contains("2 ch"));
        assert!(audio.detail.contains("current"));
        assert!(audio.detail.contains("fra"));
        let default_audio = rows
            .iter()
            .find(|row| kind(row) == TrackRowKind::Audio { index: 1 })
            .unwrap();
        assert!(!default_audio.selected);
        assert!(default_audio.detail.contains("default"));

        let subtitle = rows
            .iter()
            .find(|row| kind(row) == TrackRowKind::Subtitle(SubtitleChoice::Embedded(4)))
            .unwrap();
        assert!(subtitle.selected);
        assert!(subtitle.detail.contains("SDH"));
        let off = rows
            .iter()
            .find(|row| kind(row) == TrackRowKind::Subtitle(SubtitleChoice::Off))
            .unwrap();
        assert!(!off.selected);
        let chapter = rows
            .iter()
            .find(|row| kind(row) == TrackRowKind::Chapter { index: 2 })
            .unwrap();
        assert!(chapter.selected);
        assert_eq!(chapter.label, "End");
        assert_eq!(view.delay_secs(), 1.5);
    }

    #[test]
    fn off_is_first_selectable_choice_and_cycles_emit_intents() {
        let mut view = view();
        let off = view
            .rows()
            .into_iter()
            .find(|row| row.group == TrackGroup::Subtitle)
            .unwrap();
        assert_eq!(off.kind, TrackRowKind::Subtitle(SubtitleChoice::Off));
        assert!(off.enabled());

        assert!(view.select_subtitle(SubtitleChoice::Off));
        view.set_current(TrackSelection::Stream(1), SubtitleChoice::Off, Some(0), 0.0);
        assert!(
            view.rows()
                .into_iter()
                .find(|row| kind(row) == TrackRowKind::Subtitle(SubtitleChoice::Off))
                .unwrap()
                .selected
        );
        assert!(view.next_subtitle());
        assert!(view.prev_subtitle());
        assert_eq!(
            view.events(),
            vec![
                TrackMenuEvent::SelectSubtitle {
                    choice: SubtitleChoice::Off
                },
                TrackMenuEvent::NextSubtitle,
                TrackMenuEvent::PrevSubtitle,
            ]
        );
    }

    #[test]
    fn external_and_embedded_rows_carry_metadata_and_selection() {
        let mut view = view();
        let embedded = view
            .rows()
            .into_iter()
            .find(|row| kind(row) == TrackRowKind::Subtitle(SubtitleChoice::Embedded(3)))
            .unwrap();
        assert!(embedded.detail.contains("subrip"));
        assert!(embedded.detail.contains("forced"));
        assert!(embedded.selected);

        let external = view
            .rows()
            .into_iter()
            .find(|row| {
                kind(row) == TrackRowKind::Subtitle(SubtitleChoice::External("movie.en.srt".into()))
            })
            .unwrap();
        assert_eq!(external.label, "movie.en.srt");
        assert!(external.detail.contains("SRT"));
        assert!(external.detail.contains("SDH"));
        assert!(external.detail.contains("external"));
        assert!(view.select_subtitle(SubtitleChoice::External("movie.en.srt".into())));
        assert_eq!(
            view.events(),
            vec![TrackMenuEvent::SelectSubtitle {
                choice: SubtitleChoice::External("movie.en.srt".into())
            }]
        );
    }

    #[test]
    fn bitmap_tracks_and_missing_externals_are_disabled() {
        let mut info = media();
        info.subtitle_tracks[0].codec = "hdmv_pgs_subtitle".into();
        let mut view = TrackMenuView::new();
        view.set_media(&info, vec![candidate("movie.en.srt", None, false, false)]);
        view.set_missing_externals(["movie.en.srt".to_owned()]);

        let bitmap = view
            .rows()
            .into_iter()
            .find(|row| kind(row) == TrackRowKind::Subtitle(SubtitleChoice::Embedded(3)))
            .unwrap();
        assert_eq!(bitmap.disabled_reason, Some(BITMAP_UNSUPPORTED));
        assert!(!bitmap.enabled());
        assert!(!view.select_subtitle(SubtitleChoice::Embedded(3)));
        let missing = view
            .rows()
            .into_iter()
            .find(|row| {
                kind(row) == TrackRowKind::Subtitle(SubtitleChoice::External("movie.en.srt".into()))
            })
            .unwrap();
        assert_eq!(missing.disabled_reason, Some(EXTERNAL_MISSING));
        assert!(!view.select_subtitle(SubtitleChoice::External("movie.en.srt".into())));
        assert!(view.events().is_empty());

        // Only the remaining text track and Off are selectable.
        assert!(view.select_subtitle(SubtitleChoice::Embedded(4)));
        assert!(view.select_subtitle(SubtitleChoice::Off));
        assert_eq!(view.events().len(), 2);
    }

    #[test]
    fn chapter_navigation_focuses_the_group_and_seeks() {
        let mut view = view();
        assert!(view.seek_chapter(2));
        assert!(!view.seek_chapter(3));
        assert_eq!(
            view.events(),
            vec![TrackMenuEvent::SeekChapter { index: 2 }]
        );

        assert_eq!(view.group(), TrackGroup::Audio);
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.group(), TrackGroup::Subtitle);
        assert!(view.handle_key(&key("tab")));
        assert_eq!(view.group(), TrackGroup::Chapters);
        assert!(view.handle_key(&key("shift-tab")));
        assert_eq!(view.group(), TrackGroup::Subtitle);
        assert!(view.handle_key(&key("tab")));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), 1);
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![TrackMenuEvent::SeekChapter { index: 1 }]
        );
    }

    #[test]
    fn keyboard_shortcuts_emit_actions_and_escape_closes() {
        let mut view = view();
        assert!(view.handle_key(&key("space")));
        assert!(view.handle_key(&key("]")));
        assert!(view.handle_key(&key("[")));
        assert!(view.handle_key(&key("+")));
        assert!(view.handle_key(&key("s")));
        assert!(view.handle_key(&key("escape")));
        assert!(!view.handle_key(&key("z")));
        assert_eq!(
            view.events(),
            vec![
                TrackMenuEvent::ToggleSubtitle,
                TrackMenuEvent::NextSubtitle,
                TrackMenuEvent::PrevSubtitle,
                TrackMenuEvent::CycleDelay { delta: 0.1 },
                TrackMenuEvent::OpenSubtitleSearch,
                TrackMenuEvent::Close,
            ]
        );
    }

    #[test]
    fn empty_media_has_no_action_except_close_and_search() {
        let mut view = TrackMenuView::new();
        assert!(view.rows().len() == 1, "only the Off row remains");
        assert!(!view.select_audio(1));
        assert!(!view.toggle_subtitle());
        assert!(!view.next_subtitle());
        assert!(!view.prev_subtitle());
        assert!(!view.seek_chapter(0));
        assert!(!view.cycle_delay(f64::NAN));
        assert!(!view.activate_focused(), "the audio group has no rows");
        assert!(view.close());
        assert!(view.open_subtitle_search());
        assert_eq!(
            view.events(),
            vec![TrackMenuEvent::Close, TrackMenuEvent::OpenSubtitleSearch]
        );
    }
}
