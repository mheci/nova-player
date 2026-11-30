//! Host-driven GPUI command palette view.
//!
//! Presentation only: the view wraps the UI-free [`CommandPalette`] model,
//! draws a searchable, section-grouped result list and reports what the host
//! must do as [`PaletteEvent`]s. It never runs an action, opens a file or
//! writes a setting. The host feeds the registry (including recent files,
//! library items and setting keys) and drains the events.

use std::path::PathBuf;

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, rgba, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render,
    Window,
};

use crate::command_palette::{
    Command, CommandPalette, CommandPayload, CommandRegistry, PaletteOutcome, Section,
};
use crate::text_edit::{self, KeyEdit};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ROW_ACTIVE: u32 = 0x24304a;
const ROW_HOVER: u32 = 0x1d1d24;
const DISABLED: u32 = 0x6b6b75;
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_SEARCH: &str = "\u{e721}";

/// Effects the host must carry out. The view never performs them itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteEvent {
    /// Run this command id with its payload; dispatch stays host-side.
    Execute { id: String, payload: CommandPayload },
    /// Dismiss the palette (Escape or a click on the backdrop).
    Close,
    /// The query text changed; carries the full new value.
    QueryChanged(String),
}

/// GPUI shell around [`CommandPalette`].
pub struct CommandPaletteView {
    palette: CommandPalette,
    events: Vec<PaletteEvent>,
    query_focused: bool,
}

impl Default for CommandPaletteView {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandPaletteView {
    pub fn new() -> Self {
        Self::with_registry(CommandRegistry::new())
    }

    pub fn with_registry(registry: CommandRegistry) -> Self {
        Self {
            palette: CommandPalette::with_registry(registry),
            events: Vec::new(),
            query_focused: true,
        }
    }

    // ---- host data feeds -------------------------------------------------

    /// Swap in a freshly built registry; stale recent ids are dropped.
    pub fn set_registry(&mut self, registry: CommandRegistry) {
        self.palette.set_registry(registry);
    }

    /// Feed recent media files as `recent:*` Library rows.
    pub fn set_recent_files(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let mut registry = self.palette.registry().clone();
        registry.set_recent_files(paths);
        self.palette.set_registry(registry);
    }

    /// Feed library rows as a path plus an optional display title.
    pub fn set_library_items(
        &mut self,
        items: impl IntoIterator<Item = (PathBuf, Option<String>)>,
    ) {
        let mut registry = self.palette.registry().clone();
        registry.set_library_items(items);
        self.palette.set_registry(registry);
    }

    /// Feed setting keys as Settings rows.
    pub fn set_setting_keys(&mut self, keys: impl IntoIterator<Item = String>) {
        let mut registry = self.palette.registry().clone();
        registry.set_setting_keys(keys);
        self.palette.set_registry(registry);
    }

    // ---- state for the host ---------------------------------------------

    pub fn is_open(&self) -> bool {
        self.palette.is_open()
    }

    pub fn query(&self) -> &str {
        self.palette.query()
    }

    pub fn query_focused(&self) -> bool {
        self.query_focused
    }

    pub fn results(&self) -> &[Command] {
        self.palette.results()
    }

    pub fn cursor(&self) -> usize {
        self.palette.cursor()
    }

    pub fn selected(&self) -> Option<&Command> {
        self.palette.selected()
    }

    pub fn recent(&self) -> &[String] {
        self.palette.recent()
    }

    pub fn registry(&self) -> &CommandRegistry {
        self.palette.registry()
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<PaletteEvent> {
        std::mem::take(&mut self.events)
    }

    // ---- host lifecycle --------------------------------------------------

    /// Open with an empty query; recently used commands come first.
    pub fn open(&mut self) {
        self.palette.open();
        self.query_focused = true;
    }

    /// Close after the host has handled an `Execute` / `Close` event.
    pub fn close(&mut self) {
        self.palette.close();
        let _ = self.palette.take_outcome();
    }

    /// Host-initiated query replacement; emits no event.
    pub fn set_query(&mut self, text: &str) {
        self.palette.set_query(text);
    }

    /// `true` means the view consumed the key and the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if !self.palette.is_open() {
            return false;
        }
        let key = search_key(keystroke);
        let lower = key.to_ascii_lowercase();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;
        let alt = keystroke.modifiers.alt;
        let platform = keystroke.modifiers.platform;

        if ctrl && !alt && !platform && lower == "f" {
            self.query_focused = true;
            return true;
        }
        if alt || platform {
            return false;
        }

        match lower.as_str() {
            "up" => {
                self.palette.move_previous();
                self.query_focused = false;
            }
            "down" => {
                self.palette.move_next();
                self.query_focused = false;
            }
            "home" => {
                self.set_cursor(0);
                self.query_focused = false;
            }
            "end" => {
                let last = self.palette.results().len().saturating_sub(1);
                self.set_cursor(last);
                self.query_focused = false;
            }
            "enter" | "return" => self.palette.execute(),
            "escape" | "esc" => self.palette.cancel(),
            _ => {
                let edit = text_edit::key_edit(&key, ctrl, shift);
                if edit == KeyEdit::None
                    || matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste)
                {
                    return false;
                }
                let before = self.palette.query().to_owned();
                self.palette.apply_edit(edit, "");
                if self.palette.query() != before {
                    self.events
                        .push(PaletteEvent::QueryChanged(self.palette.query().to_owned()));
                }
                self.query_focused = true;
            }
        }
        self.drain_outcome();
        true
    }

    fn set_cursor(&mut self, index: usize) {
        let len = self.palette.results().len();
        if len == 0 {
            return;
        }
        let target = index.min(len - 1);
        let current = self.palette.cursor().min(len - 1);
        if target < current {
            for _ in 0..(current - target) {
                self.palette.move_previous();
            }
        } else {
            for _ in 0..(target - current) {
                self.palette.move_next();
            }
        }
    }

    fn activate(&mut self, index: usize) {
        self.set_cursor(index);
        self.palette.execute();
        self.drain_outcome();
    }

    fn request_close(&mut self) {
        self.palette.cancel();
        self.drain_outcome();
    }

    fn drain_outcome(&mut self) {
        if let Some(outcome) = self.palette.take_outcome() {
            match outcome {
                PaletteOutcome::Executed { id, payload } => {
                    self.events.push(PaletteEvent::Execute { id, payload });
                }
                PaletteOutcome::Cancelled => self.events.push(PaletteEvent::Close),
                PaletteOutcome::Disabled { .. } | PaletteOutcome::Ignored => {}
            }
        }
    }

    /// Results partitioned by section in display order, with flat result indices.
    fn grouped(&self) -> Vec<(Section, Vec<(usize, Command)>)> {
        let mut groups: Vec<(Section, Vec<(usize, Command)>)> = Vec::new();
        for (index, command) in self.palette.results().iter().enumerate() {
            if let Some((_, rows)) = groups
                .iter_mut()
                .find(|(section, _)| *section == command.section)
            {
                rows.push((index, command.clone()));
            } else {
                groups.push((command.section, vec![(index, command.clone())]));
            }
        }
        groups.sort_by_key(|(section, _)| section.order());
        groups
    }
}

/// Prefer the typed character so shifted symbols reach the query field.
fn search_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(key_char) = keystroke
            .key_char
            .as_deref()
            .filter(|ch| ch.chars().count() == 1)
        {
            return key_char.to_owned();
        }
    }
    keystroke.key.clone()
}

impl Render for CommandPaletteView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if !self.palette.is_open() {
            return div().id("command-palette-closed");
        }
        div()
            .id("command-palette-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                this.request_close();
                cx.notify();
            }))
            .child(
                div()
                    .id("command-palette-card")
                    .occlude()
                    .w(px(560.0))
                    .max_h(relative(0.82))
                    .bg(rgb(SURFACE))
                    .border_1()
                    .border_color(rgb(BORDER))
                    .rounded_lg()
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .font_family("Segoe UI")
                    .text_color(rgb(TEXT))
                    .child(self.search_field())
                    .child(self.result_list(cx))
                    .child(self.footer()),
            )
    }
}

impl CommandPaletteView {
    fn search_field(&self) -> gpui::Stateful<gpui::Div> {
        let query = self.palette.query();
        let placeholder = self.palette.query_state().placeholder();
        let empty = query.is_empty();
        let label = if empty {
            placeholder.to_owned()
        } else {
            query.to_owned()
        };
        div()
            .id("command-palette-search")
            .flex()
            .items_center()
            .gap(px(8.0))
            .px(px(16.0))
            .py(px(13.0))
            .border_b_1()
            .border_color(if self.query_focused {
                rgb(ACCENT)
            } else {
                rgb(BORDER)
            })
            .child(
                div()
                    .font_family(ICON_FONT)
                    .text_size(px(13.0))
                    .text_color(rgb(MUTED))
                    .child(ICON_SEARCH),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(px(14.0))
                    .text_color(if empty { rgb(MUTED) } else { rgb(TEXT) })
                    .child(label),
            )
            .when(self.query_focused, |this| {
                this.child(div().w(px(1.0)).h(px(16.0)).bg(rgb(ACCENT)))
            })
    }

    fn result_list(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let cursor = self.palette.cursor();
        let recent = self.palette.recent();
        let mut list = div()
            .id("command-palette-results")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .py(px(6.0));
        let groups = self.grouped();
        if groups.is_empty() {
            return list.child(
                div()
                    .px(px(16.0))
                    .py(px(22.0))
                    .text_size(px(12.0))
                    .text_color(rgb(MUTED))
                    .child("No matching commands"),
            );
        }
        for (section, rows) in groups {
            let mut group = div().flex().flex_col().child(
                div()
                    .px(px(16.0))
                    .py(px(6.0))
                    .text_size(px(10.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(rgb(MUTED))
                    .child(section.name()),
            );
            for (index, command) in rows {
                let selected = index == cursor;
                let is_recent = recent.iter().any(|id| id == &command.id);
                let enabled = command.enabled;
                let label = command.label;
                let description = command.description;
                let shortcut = command.shortcut.unwrap_or_default();
                group = group.child(
                    div()
                        .id(ElementId::Name(format!("palette-row-{index}").into()))
                        .mx(px(8.0))
                        .px(px(8.0))
                        .py(px(7.0))
                        .rounded_md()
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .cursor_pointer()
                        .when(selected, |this| this.bg(rgb(ROW_ACTIVE)))
                        .hover(|style| style.bg(rgb(ROW_HOVER)))
                        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                            cx.stop_propagation();
                            this.activate(index);
                            cx.notify();
                        }))
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .text_size(px(12.5))
                                .text_color(if enabled { rgb(TEXT) } else { rgb(DISABLED) })
                                .child(label)
                                .when(!shortcut.is_empty(), |this| {
                                    this.child(
                                        div()
                                            .text_size(px(10.5))
                                            .text_color(rgb(MUTED))
                                            .child(shortcut.clone()),
                                    )
                                }),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .text_size(px(10.5))
                                .text_color(rgb(MUTED))
                                .child(description)
                                .when(is_recent, |this| {
                                    this.child(div().text_color(rgb(ACCENT)).child("recent"))
                                })
                                .when(!enabled, |this| {
                                    this.child(div().text_color(rgb(DISABLED)).child("unavailable"))
                                }),
                        ),
                );
            }
            list = list.child(group);
        }
        list
    }

    fn footer(&self) -> gpui::Div {
        div()
            .flex()
            .items_center()
            .justify_between()
            .px(px(16.0))
            .py(px(10.0))
            .border_t_1()
            .border_color(rgb(BORDER))
            .text_size(px(10.5))
            .text_color(rgb(MUTED))
            .child("Up/Down navigate · Home/End jump · Enter run · Esc close · Ctrl+F search")
            .child(format!("{} results", self.palette.results().len()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::keymap::Action;

    fn command(id: &str, label: &str, section: Section, enabled: bool) -> Command {
        Command {
            id: id.to_owned(),
            label: label.to_owned(),
            description: format!("Preview {label}"),
            keywords: Vec::new(),
            shortcut: None,
            section,
            enabled,
            payload: CommandPayload::Action(Action::PlayPause),
        }
    }

    fn view_with(commands: Vec<Command>) -> CommandPaletteView {
        let mut registry = CommandRegistry::new();
        for entry in commands {
            registry.upsert(entry);
        }
        let mut view = CommandPaletteView::with_registry(registry);
        view.open();
        view
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn execute_emits_payload_and_escape_emits_close() {
        let mut view = view_with(vec![command("x", "Zzrun", Section::Playback, true)]);
        view.set_query("zzrun");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events(),
            vec![PaletteEvent::Execute {
                id: "x".into(),
                payload: CommandPayload::Action(Action::PlayPause),
            }]
        );
        assert!(!view.is_open());
        assert_eq!(view.recent(), ["x"]);
        assert!(view.events().is_empty(), "events drain once");

        view.open();
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![PaletteEvent::Close]);
        assert!(!view.is_open());
    }

    #[test]
    fn grouped_results_follow_display_section_order() {
        let mut view = view_with(vec![
            command("c", "Zzc", Section::Library, true),
            command("a", "Zza", Section::Playback, true),
            command("d", "Zzd", Section::Settings, true),
            command("b", "Zzb", Section::View, true),
        ]);
        view.set_query("zz");
        let groups = view.grouped();
        assert_eq!(
            groups
                .iter()
                .map(|(section, _)| *section)
                .collect::<Vec<_>>(),
            Section::ALL
        );
        assert_eq!(
            groups
                .iter()
                .map(|(_, rows)| rows.len())
                .collect::<Vec<_>>(),
            [1, 1, 1, 1]
        );
        assert_eq!(
            groups[0]
                .1
                .iter()
                .map(|(i, c)| (*i, c.id.as_str()))
                .collect::<Vec<_>>(),
            [(0, "a")]
        );
    }

    #[test]
    fn navigation_wraps_and_home_end_jump() {
        let mut view = view_with(vec![
            command("a", "Zza", Section::Playback, true),
            command("b", "Zzb", Section::View, true),
            command("c", "Zzc", Section::Library, true),
        ]);
        view.set_query("zz");
        assert_eq!(view.results().len(), 3);
        assert_eq!(view.cursor(), 0);
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.cursor(), 2);
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.cursor(), 0);
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.cursor(), 2);
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.cursor(), 0);
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.cursor(), 2);
        assert!(view.events().is_empty(), "navigation emits no host events");
    }

    #[test]
    fn disabled_rows_are_previewed_but_never_executed() {
        let mut view = view_with(vec![
            command("on", "Zzgo", Section::Playback, true),
            command("off", "Zzstop", Section::Playback, false),
        ]);
        view.set_query("zzstop");
        let selected = view.selected().unwrap();
        assert_eq!(selected.id, "off");
        assert!(!selected.enabled);
        assert_eq!(selected.description, "Preview Zzstop");
        assert!(view.handle_key(&key("enter")));
        assert!(view.events().is_empty());
        assert!(view.is_open(), "a disabled row keeps the palette open");
    }

    #[test]
    fn recents_and_host_fed_rows_produce_owned_payloads() {
        let mut view = view_with(vec![
            command("a", "Zza", Section::Playback, true),
            command("b", "Zzb", Section::Playback, true),
        ]);
        view.set_query("zzb");
        view.handle_key(&key("enter"));
        let _ = view.events();
        view.open();
        assert_eq!(view.results()[0].id, "b", "most recent command comes first");
        assert_eq!(view.recent(), ["b"]);

        let recent = PathBuf::from("C:/media/Zzclip.mkv");
        let library = PathBuf::from("C:/lib/Zzarrival.mkv");
        view.set_recent_files([recent.clone()]);
        view.set_library_items([(library.clone(), Some("ZzArrival".into()))]);
        view.set_setting_keys(["zz.vo".into()]);

        view.set_query("zzclip");
        assert!(view.handle_key(&key("enter")));
        assert_eq!(
            view.events().pop(),
            Some(PaletteEvent::Execute {
                id: format!("recent:{}", recent.to_string_lossy()),
                payload: CommandPayload::RecentFile(recent.clone()),
            })
        );

        view.open();
        view.set_query("zzarrival");
        view.handle_key(&key("enter"));
        assert_eq!(
            view.events().pop(),
            Some(PaletteEvent::Execute {
                id: format!("library:{}", library.to_string_lossy()),
                payload: CommandPayload::LibraryItem(library),
            })
        );

        view.open();
        view.set_query("zz.vo");
        view.handle_key(&key("enter"));
        assert_eq!(
            view.events().pop(),
            Some(PaletteEvent::Execute {
                id: "setting:zz.vo".into(),
                payload: CommandPayload::SettingKey("zz.vo".into()),
            })
        );
    }

    #[test]
    fn empty_results_ignore_execution_and_navigation() {
        let mut view = view_with(Vec::new());
        view.set_query("definitely-no-match");
        assert!(view.results().is_empty());
        assert!(view.handle_key(&key("enter")));
        assert!(view.events().is_empty());
        assert!(view.is_open());
        assert!(view.handle_key(&key("down")));
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.cursor(), 0);
    }

    #[test]
    fn query_edits_emit_changes_and_ctrl_f_focuses_search() {
        let mut view = view_with(vec![command("a", "Zza", Section::Playback, true)]);
        for ch in "zz".chars() {
            assert!(view.handle_key(&key(&ch.to_string())));
        }
        assert_eq!(view.query(), "zz");
        assert_eq!(
            view.events(),
            vec![
                PaletteEvent::QueryChanged("z".into()),
                PaletteEvent::QueryChanged("zz".into()),
            ]
        );
        assert!(view.query_focused());

        assert!(view.handle_key(&key("end")));
        assert!(!view.query_focused());
        assert!(view.handle_key(&key("ctrl-f")));
        assert!(view.query_focused(), "Ctrl+F returns focus to the query");

        assert!(view.handle_key(&key("backspace")));
        assert_eq!(view.query(), "z");
        assert_eq!(view.cursor(), 0, "a changed query resets the cursor");
        assert_eq!(
            view.events().pop(),
            Some(PaletteEvent::QueryChanged("z".into()))
        );
    }
}
