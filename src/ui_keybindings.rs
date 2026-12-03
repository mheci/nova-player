//! Host-driven GPUI keybinding editor.
//!
//! The view owns presentation, navigation and a draft keymap; every durable
//! effect is reported as a [`KeybindingEvent`] for the host to perform. It never
//! writes settings itself. Chord parsing, canonical formatting and conflict
//! detection all come from [`Keymap`], so the table and the player agree on what
//! a binding means.

use std::collections::BTreeMap;

use gpui::prelude::*;
use gpui::{
    div, px, rgb, App, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window,
};

use crate::keymap::{Action, Binding, KeyChord, Keymap, Modifiers};
use crate::settings::Settings;

use crate::palette::*;
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_SEARCH: &str = "\u{e721}";

/// Effects the host must carry out. The view never performs them itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum KeybindingEvent {
    /// Replace all chords for this action; `chords` are canonical strings.
    Set { action: Action, chords: Vec<String> },
    /// Restore this action's default chords.
    Reset(Action),
    /// Restore every action's default chords.
    ResetAll,
    /// Persist the current draft; payload via [`KeybindingsView::save_payload`].
    Save,
    /// Discard the draft back to the last saved snapshot.
    Cancel,
    /// Dismiss the panel.
    Close,
}

/// One action row in the table.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeybindingRow {
    pub action: Action,
    pub chords: Vec<String>,
    pub default_chords: Vec<String>,
    /// Description of a chord collision, if this action is involved in one.
    pub conflict: Option<String>,
    /// True when the chords differ from the application defaults.
    pub changed: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Capture {
    action: Action,
    hint: String,
    modifiers: Modifiers,
}

/// GPUI shell around a draft [`Keymap`].
pub struct KeybindingsView {
    draft: Keymap,
    saved: Keymap,
    overrides: BTreeMap<Action, Vec<KeyChord>>,
    events: Vec<KeybindingEvent>,
    query: String,
    searching: bool,
    focused: usize,
    capture: Option<Capture>,
    error: Option<String>,
}

impl KeybindingsView {
    pub fn new(keymap: &Keymap) -> Self {
        let overrides = overrides_from(keymap);
        Self {
            draft: keymap.clone(),
            saved: keymap.clone(),
            overrides,
            events: Vec::new(),
            query: String::new(),
            searching: false,
            focused: 0,
            capture: None,
            error: None,
        }
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<KeybindingEvent> {
        std::mem::take(&mut self.events)
    }

    /// Effective keymap including staged edits.
    pub fn keymap(&self) -> &Keymap {
        &self.draft
    }

    /// True when the draft differs from the last saved snapshot.
    pub fn is_dirty(&self) -> bool {
        self.draft.to_map() != self.saved.to_map()
    }

    /// Overrides the host should persist on [`KeybindingEvent::Save`].
    pub fn save_payload(&self) -> BTreeMap<String, Vec<String>> {
        Settings::export_keyboard_overrides(&self.draft)
    }

    /// Visible rows after the current filter.
    pub fn rows(&self) -> Vec<KeybindingRow> {
        let needle = self.query.trim().to_ascii_lowercase();
        let defaults = Keymap::new();
        let conflicts = self.draft.conflicts();
        Action::ALL
            .iter()
            .filter(|action| {
                if needle.is_empty() {
                    return true;
                }
                action.name().contains(&needle)
                    || self
                        .draft
                        .bindings_for(**action)
                        .iter()
                        .any(|binding| binding.format().to_ascii_lowercase().contains(&needle))
            })
            .map(|&action| {
                let chords: Vec<String> = self
                    .draft
                    .bindings_for(action)
                    .iter()
                    .map(|binding| binding.format())
                    .collect();
                let default_chords: Vec<String> = defaults
                    .bindings_for(action)
                    .iter()
                    .map(|binding| binding.format())
                    .collect();
                let conflict = conflicts.iter().find_map(|conflict| {
                    if conflict.first != action && conflict.second != action {
                        return None;
                    }
                    let other = if conflict.first == action {
                        conflict.second
                    } else {
                        conflict.first
                    };
                    Some(format!("{} also bound to {other}", conflict.chord))
                });
                KeybindingRow {
                    action,
                    changed: chords != default_chords,
                    chords,
                    default_chords,
                    conflict,
                }
            })
            .collect()
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    pub fn searching(&self) -> bool {
        self.searching
    }

    pub fn focused_action(&self) -> Option<Action> {
        self.rows().get(self.focused).map(|row| row.action)
    }

    pub fn capturing(&self) -> Option<Action> {
        self.capture.as_ref().map(|capture| capture.action)
    }

    /// Live modifier hint while capturing, e.g. `Ctrl+Shift+…`.
    pub fn capture_hint(&self) -> Option<&str> {
        self.capture.as_ref().map(|capture| capture.hint.as_str())
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn set_query(&mut self, query: &str) {
        self.query = query.to_owned();
        self.focused = 0;
    }

    /// Rebase onto a keymap the host changed externally (e.g. a settings reset).
    pub fn set_keymap(&mut self, keymap: &Keymap) {
        self.overrides = overrides_from(keymap);
        self.saved = keymap.clone();
        self.draft = keymap.clone();
        self.capture = None;
        self.error = None;
        self.focused = 0;
    }

    pub fn focus_action(&mut self, action: Action) {
        if let Some(index) = self.rows().iter().position(|row| row.action == action) {
            self.focused = index;
        }
    }

    /// Enter capture-next-chord mode for an action. Esc leaves without a change.
    pub fn begin_capture(&mut self, action: Action) {
        self.capture = Some(Capture {
            action,
            hint: "Press a key…".to_owned(),
            modifiers: Modifiers::NONE,
        });
        self.error = None;
    }

    /// Bind one chord to an action, replacing its current chords.
    pub fn set_chords(&mut self, action: Action, chords: Vec<KeyChord>) {
        if chords.is_empty() {
            self.overrides.remove(&action);
        } else {
            self.overrides.insert(action, chords);
        }
        self.rebuild();
        self.error = None;
    }

    pub fn reset_action(&mut self, action: Action) {
        self.overrides.remove(&action);
        self.rebuild();
        self.capture = None;
        self.error = None;
        self.push(KeybindingEvent::Reset(action));
    }

    pub fn reset_all(&mut self) {
        self.overrides.clear();
        self.rebuild();
        self.capture = None;
        self.error = None;
        self.push(KeybindingEvent::ResetAll);
    }

    /// Commit the draft. Blocked while a capture is pending or has an error.
    pub fn save(&mut self) -> bool {
        if self.capture.is_some() || self.error.is_some() {
            return false;
        }
        self.saved = self.draft.clone();
        self.push(KeybindingEvent::Save);
        true
    }

    /// Revert the draft and tell the host to discard it.
    pub fn cancel(&mut self) {
        self.overrides = overrides_from(&self.saved);
        self.draft = self.saved.clone();
        self.capture = None;
        self.error = None;
        self.push(KeybindingEvent::Cancel);
    }

    pub fn close(&mut self) {
        self.push(KeybindingEvent::Close);
    }

    /// `true` means the panel consumed the key and the host must not dispatch it.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        if self.capture.is_some() {
            return self.handle_capture_key(keystroke);
        }

        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let alt = keystroke.modifiers.alt;
        let shift = keystroke.modifiers.shift;

        if ctrl && !alt && key.eq_ignore_ascii_case("f") {
            self.searching = true;
            return true;
        }
        if ctrl && !alt && !shift && key.eq_ignore_ascii_case("s") {
            return self.save();
        }

        if self.searching {
            match key {
                "escape" | "esc" | "enter" | "return" => {
                    self.searching = false;
                    return true;
                }
                "up" | "down" | "pageup" | "pagedown" => self.searching = false,
                _ => {
                    self.type_to_search(keystroke);
                    return true;
                }
            }
        }

        match key {
            "up" => {
                self.move_focus(-1);
                true
            }
            "down" => {
                self.move_focus(1);
                true
            }
            "pageup" => {
                self.move_focus(-8);
                true
            }
            "pagedown" => {
                self.move_focus(8);
                true
            }
            "enter" | "return" => {
                if let Some(action) = self.focused_action() {
                    self.begin_capture(action);
                }
                true
            }
            "escape" | "esc" => {
                self.close();
                true
            }
            _ => {
                if ctrl || alt || shift || keystroke.modifiers.platform {
                    return false;
                }
                self.type_to_search(keystroke)
            }
        }
    }

    fn handle_capture_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        if key == "escape" || key == "esc" {
            self.capture = None;
            self.error = None;
            return true;
        }
        if is_modifier_key(key) {
            self.accumulate_modifiers(key, keystroke);
            self.error = None;
            return true;
        }
        let text = chord_text(&chord_key(keystroke), keystroke);
        match KeyChord::parse(&text) {
            Ok(chord) => {
                let formatted = chord.to_string();
                let action = self.capture.take().expect("capture checked above").action;
                self.error = None;
                self.set_chords(action, vec![chord]);
                self.push(KeybindingEvent::Set {
                    action,
                    chords: vec![formatted],
                });
            }
            Err(error) => {
                self.error = Some(error.to_string());
                self.accumulate_modifiers(key, keystroke);
            }
        }
        true
    }

    fn accumulate_modifiers(&mut self, key: &str, keystroke: &Keystroke) {
        let Some(capture) = self.capture.as_mut() else {
            return;
        };
        // Real events carry held modifiers; synthetic ones may only name the
        // modifier key itself, so take both.
        capture.modifiers.ctrl |= keystroke.modifiers.control || matches!(key, "control" | "ctrl");
        capture.modifiers.alt |= keystroke.modifiers.alt || matches!(key, "alt" | "option");
        capture.modifiers.shift |= keystroke.modifiers.shift || key == "shift";
        capture.hint = modifier_hint(capture.modifiers);
    }

    fn type_to_search(&mut self, keystroke: &Keystroke) -> bool {
        let text = search_key(keystroke);
        if text.chars().count() != 1 || text.chars().next().is_some_and(char::is_control) {
            return false;
        }
        self.query.push_str(&text);
        self.focused = 0;
        true
    }

    fn move_focus(&mut self, delta: isize) {
        let len = self.rows().len();
        if len == 0 {
            self.focused = 0;
            return;
        }
        self.focused = (self.focused as isize + delta).rem_euclid(len as isize) as usize;
    }

    fn rebuild(&mut self) {
        let bindings = self.overrides.iter().flat_map(|(&action, chords)| {
            chords.iter().map(move |chord| {
                Binding::new(
                    action,
                    chord.key.clone(),
                    chord.ctrl,
                    chord.alt,
                    chord.shift,
                )
            })
        });
        // Chords come from KeyChord::parse and are deduped by the map, so the
        // only failure would be a programming error in that normalization.
        self.draft = Keymap::with_overrides(bindings).unwrap_or_else(|_| Keymap::new());
    }

    fn push(&mut self, event: KeybindingEvent) {
        self.events.push(event);
    }

    fn table(&self, cx: &Context<Self>) -> gpui::Stateful<gpui::Div> {
        let mut list = div()
            .id("keybindings-table")
            .flex_1()
            .min_h(px(0.0))
            .overflow_y_scroll()
            .px(px(12.0));
        list = list.child(
            div()
                .h(px(28.0))
                .px(px(8.0))
                .flex()
                .items_center()
                .gap(px(12.0))
                .text_size(px(10.0))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(TEXT_DIM))
                .child(div().w(px(180.0)).child("ACTION"))
                .child(div().flex_1().child("SHORTCUT")),
        );
        let rows = self.rows();
        if rows.is_empty() {
            list = list.child(
                div()
                    .py(px(24.0))
                    .px(px(8.0))
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT_DIM))
                    .child("No matching shortcuts"),
            );
        }
        for (index, row) in rows.iter().enumerate() {
            list = list.child(self.row_element(row, index == self.focused, cx));
        }
        list
    }

    fn row_element(
        &self,
        row: &KeybindingRow,
        focused: bool,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let action = row.action;
        let chords = if row.chords.is_empty() {
            "Unbound".to_owned()
        } else {
            row.chords.join(", ")
        };
        let mut detail = div().flex_1().min_w(px(0.0)).flex().flex_col().gap(px(2.0));
        detail = detail.child(
            div()
                .text_size(px(12.0))
                .text_color(if row.conflict.is_some() {
                    rgb(DANGER)
                } else {
                    rgb(TEXT)
                })
                .child(chords),
        );
        if let Some(conflict) = &row.conflict {
            detail = detail.child(
                div()
                    .text_size(px(10.0))
                    .text_color(rgb(DANGER))
                    .child(conflict.clone()),
            );
        }
        let id = action.name().to_owned();
        div()
            .id(ElementId::Name(format!("keybinding-row-{id}").into()))
            .min_h(px(40.0))
            .px(px(8.0))
            .border_b_1()
            .border_color(rgb(SURFACE_ALT))
            .flex()
            .items_center()
            .gap(px(12.0))
            .bg(if focused {
                rgb(SURFACE_ALT)
            } else {
                rgb(SURFACE)
            })
            .cursor_pointer()
            .hover(|style| style.bg(rgb(SURFACE_ALT)))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.focus_action(action);
                cx.notify();
            }))
            .child(
                div()
                    .w(px(180.0))
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .text_size(px(12.0))
                    .text_color(rgb(TEXT))
                    .child(action.name().to_owned())
                    .when(row.changed, |this| {
                        this.child(div().size(px(5.0)).rounded_full().bg(rgb(ACCENT)))
                    }),
            )
            .child(detail)
            .child(button(
                format!("keybinding-capture-{id}"),
                "Capture",
                false,
                cx,
                move |this, _| this.begin_capture(action),
            ))
            .child(button(
                format!("keybinding-reset-{id}"),
                "Reset",
                false,
                cx,
                move |this, _| this.reset_action(action),
            ))
    }
}

impl Render for KeybindingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let capturing = self.capturing();
        let error = self.error().map(str::to_owned);
        let summary = if self.is_dirty() {
            "Unsaved changes"
        } else {
            "All changes saved"
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(BG))
            .text_color(rgb(TEXT))
            .font_family("Geist")
            .child(
                div()
                    .px(px(16.0))
                    .py(px(10.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(17.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("Keyboard shortcuts"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(rgb(TEXT_DIM))
                                    .child("Select an action, then Capture and press a key"),
                            ),
                    )
                    .child(button(
                        "keybindings-close".into(),
                        "Close",
                        false,
                        cx,
                        |this, _| this.close(),
                    )),
            )
            .child(
                div()
                    .id("keybindings-search")
                    .h(px(38.0))
                    .mx(px(12.0))
                    .mb(px(8.0))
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
                            .text_color(if self.query.is_empty() {
                                rgb(TEXT_DIM)
                            } else {
                                rgb(TEXT)
                            })
                            .child(if self.query.is_empty() {
                                "Search actions or shortcuts".to_owned()
                            } else {
                                self.query.clone()
                            }),
                    ),
            )
            .when_some(capturing, |this, action| {
                this.child(
                    div()
                        .mx(px(12.0))
                        .mb(px(8.0))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded_md()
                        .bg(rgb(SURFACE_ALT))
                        .border_1()
                        .border_color(rgb(ACCENT))
                        .text_size(px(11.0))
                        .text_color(rgb(ACCENT_TEXT))
                        .child(format!(
                            "Capturing {}: {} Esc cancels",
                            action.name(),
                            self.capture_hint().unwrap_or_default()
                        )),
                )
            })
            .when_some(error, |this, message| {
                this.child(
                    div()
                        .mx(px(12.0))
                        .mb(px(8.0))
                        .px(px(10.0))
                        .py(px(8.0))
                        .rounded_md()
                        .bg(rgb(SURFACE_ALT))
                        .border_1()
                        .border_color(rgb(DANGER))
                        .text_size(px(11.0))
                        .text_color(rgb(DANGER))
                        .child(message),
                )
            })
            .child(self.table(cx))
            .child(
                div()
                    .px(px(12.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(8.0))
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(if self.is_dirty() {
                                rgb(ACCENT_TEXT)
                            } else {
                                rgb(TEXT_DIM)
                            })
                            .child(summary),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(button(
                                "keybindings-cancel".into(),
                                "Cancel",
                                false,
                                cx,
                                |this, _| this.cancel(),
                            ))
                            .child(button(
                                "keybindings-reset-all".into(),
                                "Reset all",
                                false,
                                cx,
                                |this, _| this.reset_all(),
                            ))
                            .child(button(
                                "keybindings-save".into(),
                                "Save",
                                true,
                                cx,
                                |this, _| {
                                    this.save();
                                },
                            )),
                    ),
            )
    }
}

fn button(
    id: String,
    label: &'static str,
    accent: bool,
    cx: &Context<KeybindingsView>,
    on_click: impl Fn(&mut KeybindingsView, &mut App) + 'static,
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
            on_click(this, cx);
        }))
}

/// GPUI reports modifier keys as their own keystrokes; hold those in the hint.
fn is_modifier_key(key: &str) -> bool {
    matches!(
        key,
        "control"
            | "ctrl"
            | "alt"
            | "option"
            | "shift"
            | "meta"
            | "platform"
            | "windows"
            | "command"
    )
}

fn modifier_hint(modifiers: Modifiers) -> String {
    let mut parts = Vec::new();
    if modifiers.ctrl {
        parts.push("Ctrl");
    }
    if modifiers.alt {
        parts.push("Alt");
    }
    if modifiers.shift {
        parts.push("Shift");
    }
    if parts.is_empty() {
        "Press a key…".to_owned()
    } else {
        format!("{}+…", parts.join("+"))
    }
}

/// Prefer the typed character so shifted symbols reach the chord parser.
fn chord_key(keystroke: &Keystroke) -> String {
    if !keystroke.modifiers.control && !keystroke.modifiers.alt && !keystroke.modifiers.platform {
        if let Some(text) = keystroke
            .key_char
            .as_deref()
            .filter(|s| s.chars().count() == 1)
        {
            return text.to_owned();
        }
        // Synthetic keystrokes carry shift separately.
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

fn chord_text(key: &str, keystroke: &Keystroke) -> String {
    let mut parts = Vec::new();
    if keystroke.modifiers.control {
        parts.push("Ctrl");
    }
    if keystroke.modifiers.alt {
        parts.push("Alt");
    }
    if keystroke.modifiers.shift {
        parts.push("Shift");
    }
    parts.push(key);
    parts.join("+")
}

fn search_key(keystroke: &Keystroke) -> String {
    if keystroke.modifiers.control || keystroke.modifiers.alt || keystroke.modifiers.platform {
        return keystroke.key.clone();
    }
    if let Some(text) = keystroke
        .key_char
        .as_deref()
        .filter(|s| s.chars().count() == 1)
    {
        return text.to_owned();
    }
    if keystroke.key.chars().count() == 1 {
        let ch = keystroke.key.chars().next().unwrap();
        return if keystroke.modifiers.shift {
            ch.to_ascii_uppercase().to_string()
        } else {
            ch.to_string()
        };
    }
    keystroke.key.clone()
}

/// Per-action chords that differ from defaults, ready to rebuild a draft.
fn overrides_from(keymap: &Keymap) -> BTreeMap<Action, Vec<KeyChord>> {
    let defaults = Keymap::new().to_map();
    keymap
        .to_map()
        .into_iter()
        .filter(|(name, chords)| defaults.get(name) != Some(chords))
        .filter_map(|(name, chords)| {
            let action = Action::from_name(&name)?;
            let chords = chords
                .iter()
                .filter_map(|text| KeyChord::parse(text).ok())
                .collect();
            Some((action, chords))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view() -> KeybindingsView {
        KeybindingsView::new(&Keymap::new())
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn capture(view: &mut KeybindingsView, action: Action, chord: &str) {
        view.focus_action(action);
        assert!(view.handle_key(&key("enter")));
        assert_eq!(view.capturing(), Some(action));
        assert!(view.handle_key(&key(chord)));
        assert_eq!(view.capturing(), None);
    }

    #[test]
    fn capture_emits_set_with_canonical_chords() {
        let mut view = view();
        capture(&mut view, Action::Screenshot, "ctrl-f12");
        let events = view.events();
        assert_eq!(
            events,
            vec![KeybindingEvent::Set {
                action: Action::Screenshot,
                chords: vec!["Ctrl+F12".to_owned()],
            }]
        );
        assert_eq!(
            view.keymap().action_for("F12", Modifiers::ctrl()),
            Some(Action::Screenshot)
        );
        assert!(view.is_dirty());
    }

    #[test]
    fn capture_shows_modifier_hint_and_esc_cancels() {
        let mut view = view();
        view.begin_capture(Action::Mute);
        assert_eq!(view.capture_hint(), Some("Press a key…"));

        assert!(view.handle_key(&key("control")));
        assert_eq!(view.capture_hint(), Some("Ctrl+…"));
        assert!(view.handle_key(&key("shift")));
        assert_eq!(view.capture_hint(), Some("Ctrl+Shift+…"));
        assert_eq!(view.capturing(), Some(Action::Mute));

        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.capturing(), None);
        assert!(view.events().is_empty(), "cancel emits no binding change");
        assert!(!view.is_dirty());
    }

    #[test]
    fn invalid_chord_shows_inline_error_and_keeps_capturing() {
        let mut view = view();
        view.begin_capture(Action::Mute);
        assert!(view.handle_key(&key("ctrl-alt-delete")));
        assert!(view.error().is_some_and(|e| e.contains("reserved")));
        assert_eq!(view.capturing(), Some(Action::Mute));
        assert!(!view.save(), "a pending error blocks save");
        assert!(view.events().is_empty());
    }

    #[test]
    fn conflicts_are_highlighted_on_both_rows() {
        let mut view = view();
        capture(&mut view, Action::Screenshot, "space");
        let rows = view.rows();
        for action in [Action::PlayPause, Action::Screenshot] {
            let row = rows.iter().find(|row| row.action == action).unwrap();
            let conflict = row.conflict.as_deref().unwrap();
            assert!(conflict.contains("Space"), "{conflict}");
            assert!(
                conflict.contains(&format!(
                    "{}",
                    if action == Action::PlayPause {
                        Action::Screenshot
                    } else {
                        Action::PlayPause
                    }
                )),
                "{conflict}"
            );
        }
    }

    #[test]
    fn reset_action_and_reset_all_emit_events_and_restore_defaults() {
        let mut view = view();
        capture(&mut view, Action::Screenshot, "f12");
        let _ = view.events();

        view.reset_action(Action::Screenshot);
        assert_eq!(
            view.events(),
            vec![KeybindingEvent::Reset(Action::Screenshot)]
        );
        assert!(view.keymap().binding_for(Action::Screenshot).is_none());
        assert!(
            !view.is_dirty(),
            "reset restored the saved snapshot; host still applies it"
        );

        capture(&mut view, Action::Mute, "f9");
        let _ = view.events();
        view.reset_all();
        assert_eq!(view.events(), vec![KeybindingEvent::ResetAll]);
        assert_eq!(view.keymap().to_map(), Keymap::new().to_map());
        assert!(!view.is_dirty(), "defaults match the saved snapshot");
    }

    #[test]
    fn filter_matches_action_name_and_chord() {
        let mut view = view();
        let all = view.rows().len();
        assert_eq!(all, Action::ALL.len());

        view.set_query("volume");
        assert_eq!(view.rows().len(), 2);
        assert!(view
            .rows()
            .iter()
            .all(|row| row.action.name().contains("volume")));

        view.set_query("ctrl+o");
        let rows = view.rows();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].action, Action::OpenFile);

        view.set_query("nothing-matches");
        assert!(view.rows().is_empty());
    }

    #[test]
    fn save_emits_event_with_only_overridden_chords() {
        let mut view = view();
        capture(&mut view, Action::Screenshot, "f12");
        let _ = view.events();

        assert!(view.save());
        assert_eq!(view.events(), vec![KeybindingEvent::Save]);
        let payload = view.save_payload();
        assert_eq!(payload.get("screenshot"), Some(&vec!["F12".to_owned()]));
        assert!(!payload.contains_key("play_pause"));
        assert!(!view.is_dirty());

        let mut fresh = KeybindingsView::new(&Keymap::new());
        capture(&mut fresh, Action::Screenshot, "f12");
        let _ = fresh.events();
        fresh.cancel();
        assert_eq!(fresh.events(), vec![KeybindingEvent::Cancel]);
        assert!(fresh.save_payload().is_empty());
    }

    #[test]
    fn navigation_and_close_keys_are_consumed() {
        let mut view = view();
        assert_eq!(view.focused_action(), Some(Action::PlayPause));
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.focused_action(), Some(Action::Stop));
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.focused_action(), Some(Action::PlayPause));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events(), vec![KeybindingEvent::Close]);
    }
}
