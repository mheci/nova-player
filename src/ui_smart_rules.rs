//! Host-driven GPUI smart-playlist rule editor.
//!
//! The view owns a draft [`SmartPlaylist`], presentation and keyboard
//! navigation. Every durable effect is queued as a [`SmartRuleEvent`] for the
//! host, and match counts are supplied by the caller through
//! [`SmartRulesView::set_preview`]. Nothing here evaluates rules, reads storage
//! or holds an entity to the player.

use gpui::prelude::*;
use gpui::{div, px, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window};

use crate::smart_playlists::{
    validate, Field, MatchMode, Operator, Rule, SmartPlaylist, SortField, MAX_NAME_BYTES,
    MAX_RESULTS, MAX_RULES, MAX_VALUE_BYTES,
};
use crate::text_edit::{self, KeyEdit, TextEditState};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ERROR: u32 = 0xf0717d;
const ICON_FONT: &str = "Segoe Fluent Icons";
const ICON_CHEVRON: &str = "\u{e76c}";

/// Caller-supplied evaluator results for the current draft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PreviewCounts {
    pub total: usize,
    pub matched: usize,
    pub returned: usize,
}

/// What the value editor for a field expects.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValueKind {
    Text,
    Number,
    Date,
    Bool,
    Kind,
}

/// Effects the host must carry out, in emission order.
// The host contract requires an owned definition; boxing would change it.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SmartRuleEvent {
    /// Persist this validated definition.
    Save(SmartPlaylist),
    /// Re-evaluate this definition and feed counts back with `set_preview`.
    Preview(SmartPlaylist),
    /// Add this rule; duplication is reported as an add of the copied rule.
    AddRule(Rule),
    RemoveRule(usize),
    UpdateRule {
        index: usize,
        field: Field,
        operator: Operator,
        value: String,
    },
    SetMatchMode(MatchMode),
    SetSort {
        sort: SortField,
        descending: bool,
    },
    SetLimit(usize),
    Close,
}

/// Keyboard focus target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Name,
    MatchMode,
    RuleField(usize),
    RuleOperator(usize),
    RuleValue(usize),
    Sort,
    Descending,
    Limit,
    Preview,
    Save,
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Choice {
    MatchMode,
    Field(usize),
    Operator(usize),
    Sort,
    Descending,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TextTarget {
    Name,
    Value(usize),
}

pub struct SmartRulesView {
    definition: SmartPlaylist,
    name_edit: TextEditState,
    value_edits: Vec<TextEditState>,
    limit_edit: TextEditState,
    focus: Focus,
    preview: Option<PreviewCounts>,
    error: Option<String>,
    events: Vec<SmartRuleEvent>,
}

/// All editable fields, in display order.
pub const fn field_choices() -> &'static [Field] {
    &[
        Field::Title,
        Field::Year,
        Field::Genre,
        Field::Kind,
        Field::Runtime,
        Field::Rating,
        Field::Watched,
        Field::LastPlayed,
        Field::DateAdded,
        Field::Path,
    ]
}

/// Operators a field accepts. This mirrors `smart_playlists::validate`, so the
/// editor can never offer a rule the evaluator would reject.
pub const fn operator_choices(field: Field) -> &'static [Operator] {
    match field {
        Field::Watched => &[Operator::Eq, Operator::Ne],
        Field::Title | Field::Genre | Field::Kind | Field::Path => &[
            Operator::Eq,
            Operator::Ne,
            Operator::Contains,
            Operator::Starts,
            Operator::In,
        ],
        _ => &[
            Operator::Eq,
            Operator::Ne,
            Operator::Gt,
            Operator::Lt,
            Operator::Between,
            Operator::In,
        ],
    }
}

pub const fn sort_choices() -> &'static [SortField] {
    &[
        SortField::Title,
        SortField::Year,
        SortField::Added,
        SortField::LastPlayed,
        SortField::Runtime,
        SortField::Rating,
    ]
}

pub const fn value_kind(field: Field) -> ValueKind {
    match field {
        Field::Watched => ValueKind::Bool,
        Field::Kind => ValueKind::Kind,
        Field::Year | Field::Runtime | Field::Rating => ValueKind::Number,
        Field::LastPlayed | Field::DateAdded => ValueKind::Date,
        _ => ValueKind::Text,
    }
}

/// Cyclable quick values for fields that are not free text.
pub const fn suggested_values(field: Field) -> &'static [&'static str] {
    match value_kind(field) {
        ValueKind::Bool => &["true", "false"],
        ValueKind::Kind => &["movie", "episode", "other"],
        _ => &[],
    }
}

pub const fn field_label(field: Field) -> &'static str {
    match field {
        Field::Title => "Title",
        Field::Year => "Year",
        Field::Genre => "Genre",
        Field::Kind => "Kind",
        Field::Runtime => "Runtime",
        Field::Rating => "Rating",
        Field::Watched => "Watched",
        Field::LastPlayed => "Last played",
        Field::DateAdded => "Date added",
        Field::Path => "Path",
    }
}

pub const fn operator_label(operator: Operator) -> &'static str {
    match operator {
        Operator::Eq => "is",
        Operator::Ne => "is not",
        Operator::Contains => "contains",
        Operator::Starts => "starts with",
        Operator::Gt => "greater than",
        Operator::Lt => "less than",
        Operator::Between => "between",
        Operator::In => "in list",
    }
}

pub const fn sort_label(field: SortField) -> &'static str {
    match field {
        SortField::Title => "Title",
        SortField::Year => "Year",
        SortField::Added => "Date added",
        SortField::LastPlayed => "Last played",
        SortField::Runtime => "Runtime",
        SortField::Rating => "Rating",
    }
}

fn value_placeholder(field: Field) -> &'static str {
    match value_kind(field) {
        ValueKind::Bool => "true / false",
        ValueKind::Kind => "movie / episode / other",
        ValueKind::Number => "number",
        ValueKind::Date => "YYYY-MM-DD",
        ValueKind::Text => "value",
    }
}

fn new_value_edit(value: &str) -> TextEditState {
    let mut edit = TextEditState::with_limits("Value", MAX_VALUE_BYTES, MAX_VALUE_BYTES);
    edit.set_text(value);
    edit
}

impl SmartRulesView {
    pub fn new(definition: SmartPlaylist) -> Self {
        let mut name_edit =
            TextEditState::with_limits("Playlist name", MAX_NAME_BYTES, MAX_NAME_BYTES);
        name_edit.set_text(&definition.name);
        let value_edits = definition
            .rules
            .iter()
            .map(|rule| new_value_edit(&rule.value))
            .collect();
        let mut limit_edit = TextEditState::with_limits("Limit", 16, 16);
        limit_edit.set_text(&definition.limit.to_string());
        let error = validate(&definition).err();
        Self {
            definition,
            name_edit,
            value_edits,
            limit_edit,
            focus: Focus::Name,
            preview: None,
            error,
            events: Vec::new(),
        }
    }

    pub fn definition(&self) -> &SmartPlaylist {
        &self.definition
    }

    /// Replace the draft from the host. Queued events survive the reset.
    pub fn set_definition(&mut self, definition: SmartPlaylist) {
        let events = std::mem::take(&mut self.events);
        *self = Self::new(definition);
        self.events = events;
    }

    pub fn events(&mut self) -> Vec<SmartRuleEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    pub fn preview(&self) -> Option<PreviewCounts> {
        self.preview
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// Feed back evaluator counts. `None` marks the count as unavailable.
    pub fn set_preview(&mut self, counts: Option<PreviewCounts>) {
        self.preview = counts;
    }

    pub fn validate(&self) -> Result<(), String> {
        validate(&self.definition)
    }

    pub fn can_save(&self) -> bool {
        self.validate().is_ok()
    }

    /// Validation message for one row, reusing the model validator.
    pub fn rule_error(&self, index: usize) -> Option<String> {
        let rule = self.definition.rules.get(index)?;
        let probe = SmartPlaylist {
            name: "Check".into(),
            rules: vec![rule.clone()],
            ..Default::default()
        };
        validate(&probe)
            .err()
            .map(|error| error.replacen("rule 0", &format!("rule {index}"), 1))
    }

    fn refresh_validation(&mut self) {
        self.error = validate(&self.definition).err();
    }

    /// Invalidate the displayed count and ask the host to re-evaluate.
    pub fn request_preview(&mut self) {
        self.preview = None;
        self.events
            .push(SmartRuleEvent::Preview(self.definition.clone()));
    }

    pub fn set_name(&mut self, name: impl Into<String>) {
        let name = name.into();
        self.name_edit.set_text(&name);
        self.definition.name = name;
        self.refresh_validation();
    }

    pub fn set_match_mode(&mut self, mode: MatchMode) {
        if self.definition.match_mode == mode {
            return;
        }
        self.definition.match_mode = mode;
        self.events.push(SmartRuleEvent::SetMatchMode(mode));
        self.request_preview();
    }

    pub fn set_sort(&mut self, sort: SortField, descending: bool) {
        if self.definition.sort == sort && self.definition.descending == descending {
            return;
        }
        self.definition.sort = sort;
        self.definition.descending = descending;
        self.events
            .push(SmartRuleEvent::SetSort { sort, descending });
        self.request_preview();
    }

    pub fn set_limit(&mut self, limit: usize) {
        self.limit_edit.set_text(&limit.to_string());
        if self.definition.limit == limit {
            return;
        }
        self.definition.limit = limit;
        self.events.push(SmartRuleEvent::SetLimit(limit));
        self.refresh_validation();
        self.request_preview();
    }

    pub fn add_rule(&mut self) {
        if self.definition.rules.len() >= MAX_RULES {
            return;
        }
        let rule = Rule::new(Field::Title, Operator::Contains, "");
        let index = self.definition.rules.len();
        self.definition.rules.push(rule.clone());
        self.value_edits.push(new_value_edit(""));
        self.focus = Focus::RuleField(index);
        self.events.push(SmartRuleEvent::AddRule(rule));
        self.refresh_validation();
        self.request_preview();
    }

    pub fn duplicate_rule(&mut self, index: usize) {
        let Some(rule) = self.definition.rules.get(index).cloned() else {
            return;
        };
        if self.definition.rules.len() >= MAX_RULES {
            return;
        }
        let insert_at = index + 1;
        self.definition.rules.insert(insert_at, rule.clone());
        self.value_edits
            .insert(insert_at, new_value_edit(&rule.value));
        self.focus = Focus::RuleField(insert_at);
        self.events.push(SmartRuleEvent::AddRule(rule));
        self.refresh_validation();
        self.request_preview();
    }

    pub fn remove_rule(&mut self, index: usize) {
        if index >= self.definition.rules.len() {
            return;
        }
        self.definition.rules.remove(index);
        self.value_edits.remove(index);
        self.events.push(SmartRuleEvent::RemoveRule(index));
        self.focus = if self.definition.rules.is_empty() {
            Focus::Sort
        } else {
            let last = self.definition.rules.len() - 1;
            let target = index.min(last);
            match self.focus {
                Focus::RuleField(_) => Focus::RuleField(target),
                Focus::RuleOperator(_) => Focus::RuleOperator(target),
                Focus::RuleValue(_) => Focus::RuleValue(target),
                other => other,
            }
        };
        self.refresh_validation();
        self.request_preview();
    }

    /// Single mutation primitive: all field/operator/value edits land here.
    pub fn update_rule(
        &mut self,
        index: usize,
        field: Field,
        operator: Operator,
        value: impl Into<String>,
    ) {
        let value = value.into();
        let Some(rule) = self.definition.rules.get_mut(index) else {
            return;
        };
        if rule.field == field && rule.operator == operator && rule.value == value {
            return;
        }
        rule.field = field;
        rule.operator = operator;
        rule.value = value.clone();
        if let Some(edit) = self.value_edits.get_mut(index) {
            if edit.text() != value {
                edit.set_text(&value);
            }
        }
        self.events.push(SmartRuleEvent::UpdateRule {
            index,
            field,
            operator,
            value,
        });
        self.refresh_validation();
        self.request_preview();
    }

    pub fn set_field(&mut self, index: usize, field: Field) {
        let Some(rule) = self.definition.rules.get(index).cloned() else {
            return;
        };
        if rule.field == field {
            return;
        }
        let choices = operator_choices(field);
        let operator = if choices.contains(&rule.operator) {
            rule.operator
        } else {
            choices[0]
        };
        self.update_rule(index, field, operator, rule.value);
    }

    pub fn set_operator(&mut self, index: usize, operator: Operator) {
        let Some(rule) = self.definition.rules.get(index).cloned() else {
            return;
        };
        if !operator_choices(rule.field).contains(&operator) {
            return;
        }
        self.update_rule(index, rule.field, operator, rule.value);
    }

    pub fn set_rule_value(&mut self, index: usize, value: impl Into<String>) {
        let Some(rule) = self.definition.rules.get(index).cloned() else {
            return;
        };
        self.update_rule(index, rule.field, rule.operator, value);
    }

    /// Emit `Save` only when the whole definition validates.
    pub fn save(&mut self) -> bool {
        self.commit_limit();
        match validate(&self.definition) {
            Ok(()) => {
                self.error = None;
                self.events
                    .push(SmartRuleEvent::Save(self.definition.clone()));
                true
            }
            Err(error) => {
                self.error = Some(error);
                false
            }
        }
    }

    pub fn close(&mut self) {
        self.events.push(SmartRuleEvent::Close);
    }

    fn rule_index(&self) -> Option<usize> {
        match self.focus {
            Focus::RuleField(index) | Focus::RuleOperator(index) | Focus::RuleValue(index) => {
                Some(index)
            }
            _ => None,
        }
    }

    fn is_rule_focused(&self, index: usize) -> bool {
        matches!(
            self.focus,
            Focus::RuleField(i) | Focus::RuleOperator(i) | Focus::RuleValue(i) if i == index
        )
    }

    fn focus_order(&self) -> Vec<Focus> {
        let mut order = vec![Focus::Name, Focus::MatchMode];
        for index in 0..self.definition.rules.len() {
            order.push(Focus::RuleField(index));
            order.push(Focus::RuleOperator(index));
            order.push(Focus::RuleValue(index));
        }
        order.extend([
            Focus::Sort,
            Focus::Descending,
            Focus::Limit,
            Focus::Preview,
            Focus::Save,
            Focus::Close,
        ]);
        order
    }

    fn move_focus(&mut self, delta: i32) {
        if self.focus == Focus::Limit {
            self.commit_limit();
        }
        let order = self.focus_order();
        let current = order
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0) as i32;
        self.focus = order[(current + delta).rem_euclid(order.len() as i32) as usize];
    }

    fn commit_limit(&mut self) {
        let text = self.limit_edit.text().trim();
        match text.parse::<usize>() {
            Ok(limit) if (1..=MAX_RESULTS).contains(&limit) => self.set_limit(limit),
            _ => {
                self.limit_edit.set_text(&self.definition.limit.to_string());
                self.error = Some(format!("limit must be between 1 and {MAX_RESULTS}"));
            }
        }
    }

    fn cycle(&mut self, choice: Choice, dir: i32) {
        match choice {
            Choice::MatchMode => {
                let next = if self.definition.match_mode == MatchMode::All {
                    MatchMode::Any
                } else {
                    MatchMode::All
                };
                self.set_match_mode(next);
            }
            Choice::Sort => {
                let choices = sort_choices();
                let current = choices
                    .iter()
                    .position(|sort| *sort == self.definition.sort)
                    .unwrap_or(0) as i32;
                self.set_sort(
                    choices[(current + dir).rem_euclid(choices.len() as i32) as usize],
                    self.definition.descending,
                );
            }
            Choice::Descending => {
                self.set_sort(self.definition.sort, !self.definition.descending);
            }
            Choice::Field(index) => {
                if let Some(rule) = self.definition.rules.get(index).cloned() {
                    let choices = field_choices();
                    let current = choices
                        .iter()
                        .position(|field| *field == rule.field)
                        .unwrap_or(0) as i32;
                    self.set_field(
                        index,
                        choices[(current + dir).rem_euclid(choices.len() as i32) as usize],
                    );
                }
            }
            Choice::Operator(index) => {
                if let Some(rule) = self.definition.rules.get(index).cloned() {
                    let choices = operator_choices(rule.field);
                    let current = choices
                        .iter()
                        .position(|operator| *operator == rule.operator)
                        .unwrap_or(0) as i32;
                    self.set_operator(
                        index,
                        choices[(current + dir).rem_euclid(choices.len() as i32) as usize],
                    );
                }
            }
        }
    }

    fn handle_choice_key(&mut self, key: &str) -> bool {
        let dir = match key {
            "left" | "up" => -1,
            "right" | "down" => 1,
            _ => 0,
        };
        if dir == 0 {
            return false;
        }
        let choice = match self.focus {
            Focus::MatchMode => Choice::MatchMode,
            Focus::Sort => Choice::Sort,
            Focus::Descending => Choice::Descending,
            Focus::RuleField(index) => Choice::Field(index),
            Focus::RuleOperator(index) => Choice::Operator(index),
            _ => return false,
        };
        self.cycle(choice, dir);
        true
    }

    fn handle_text_key(&mut self, key: &str, ctrl: bool, shift: bool, target: TextTarget) -> bool {
        let edit = text_edit::key_edit(key, ctrl, shift);
        if matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste) {
            return false; // clipboard stays with the host
        }
        match target {
            TextTarget::Name => {
                self.name_edit.apply(edit, "");
                self.definition.name = self.name_edit.text().to_owned();
                self.refresh_validation();
            }
            TextTarget::Value(index) => {
                let Some(rule) = self.definition.rules.get(index).cloned() else {
                    return false;
                };
                let suggestions = suggested_values(rule.field);
                if !suggestions.is_empty() && matches!(key, "left" | "right") {
                    if let Some(position) =
                        suggestions.iter().position(|value| *value == rule.value)
                    {
                        let dir = if key == "right" { 1 } else { -1 };
                        let next = suggestions
                            [(position as i32 + dir).rem_euclid(suggestions.len() as i32) as usize];
                        self.set_rule_value(index, next);
                        return true;
                    }
                }
                let Some(state) = self.value_edits.get_mut(index) else {
                    return false;
                };
                state.apply(edit, "");
                let value = state.text().to_owned();
                self.update_rule(index, rule.field, rule.operator, value);
            }
        }
        true
    }

    fn handle_limit_key(&mut self, key: &str, ctrl: bool, shift: bool) -> bool {
        if matches!(key, "up" | "down") {
            let delta = if key == "up" { 1i32 } else { -1 };
            let next = (self.definition.limit as i32 + delta).clamp(1, MAX_RESULTS as i32);
            self.set_limit(next as usize);
            return true;
        }
        let edit = text_edit::key_edit(key, ctrl, shift);
        if matches!(edit, KeyEdit::Copy | KeyEdit::Cut | KeyEdit::Paste) {
            return false;
        }
        self.limit_edit.apply(edit, "");
        true
    }

    /// Consume host-forwarded keyboard input. `true` means the editor used the
    /// key; host shortcuts pass through when this returns `false`.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let key = keystroke.key.as_str();
        let ctrl = keystroke.modifiers.control;
        let shift = keystroke.modifiers.shift;

        if ctrl && !keystroke.modifiers.alt {
            match key.to_ascii_lowercase().as_str() {
                "n" => {
                    self.add_rule();
                    return true;
                }
                "d" => {
                    if let Some(index) = self.rule_index() {
                        self.duplicate_rule(index);
                        return true;
                    }
                }
                "s" => return self.save(),
                _ => {}
            }
        }
        if matches!(key, "escape" | "esc") {
            self.close();
            return true;
        }
        if key == "tab" {
            self.move_focus(if shift { -1 } else { 1 });
            return true;
        }
        if key == "delete" && matches!(self.focus, Focus::RuleField(_) | Focus::RuleOperator(_)) {
            if let Some(index) = self.rule_index() {
                self.remove_rule(index);
                return true;
            }
        }
        if matches!(key, "enter" | "return") {
            return match self.focus {
                Focus::Save => self.save(),
                Focus::Preview => {
                    self.request_preview();
                    true
                }
                Focus::Close => {
                    self.close();
                    true
                }
                _ => {
                    self.move_focus(1);
                    true
                }
            };
        }

        match self.focus {
            Focus::Name => self.handle_text_key(key, ctrl, shift, TextTarget::Name),
            Focus::Limit => self.handle_limit_key(key, ctrl, shift),
            Focus::RuleValue(index) => {
                self.handle_text_key(key, ctrl, shift, TextTarget::Value(index))
            }
            Focus::MatchMode
            | Focus::Sort
            | Focus::Descending
            | Focus::RuleField(_)
            | Focus::RuleOperator(_) => self.handle_choice_key(key),
            Focus::Preview | Focus::Save | Focus::Close => false,
        }
    }
}

impl Render for SmartRulesView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .p(px(16.0))
            .bg(rgb(0x0b0b0c))
            .text_color(rgb(TEXT))
            .font_family("Segoe UI")
            .child(self.header(cx))
            .child(self.rules(cx))
            .child(self.options(cx))
            .child(self.preview_panel(cx))
            .child(self.footer(cx))
    }
}

impl SmartRulesView {
    fn header(&self, cx: &Context<Self>) -> impl IntoElement {
        let match_label = if self.definition.match_mode == MatchMode::All {
            "Match all"
        } else {
            "Match any"
        };
        div()
            .flex()
            .flex_col()
            .gap(px(8.0))
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::SEMIBOLD)
                    .child("Smart playlist"),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .child(label("Name"))
                    .child(self.text_field(
                        "smart-rules-name",
                        self.name_edit.text(),
                        self.name_edit.placeholder(),
                        self.focus == Focus::Name,
                        |this, cx| {
                            this.focus = Focus::Name;
                            cx.notify();
                        },
                        cx,
                    ))
                    .child(self.button(
                        "smart-rules-match",
                        match_label,
                        self.focus == Focus::MatchMode,
                        false,
                        |this, cx| {
                            this.focus = Focus::MatchMode;
                            this.cycle(Choice::MatchMode, 1);
                            cx.notify();
                        },
                        cx,
                    )),
            )
    }

    fn rules(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut column = div().flex().flex_col().gap(px(6.0)).child(
            div()
                .flex()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .child("Rules"),
                )
                .child(self.button(
                    "smart-rules-add",
                    "+ Add rule",
                    false,
                    false,
                    |this, cx| {
                        this.add_rule();
                        cx.notify();
                    },
                    cx,
                )),
        );
        if self.definition.rules.is_empty() {
            column = column.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child("No rules — every item matches."),
            );
        }
        for (index, rule) in self.definition.rules.iter().enumerate() {
            let focused = self.is_rule_focused(index);
            let row = div()
                .id(ElementId::named_usize("smart-rules-row", index))
                .flex()
                .items_center()
                .gap(px(6.0))
                .p(px(6.0))
                .rounded_md()
                .bg(rgb(SURFACE))
                .border_1()
                .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
                .child(self.dropdown(
                    ElementId::named_usize("smart-rules-field", index),
                    field_label(rule.field),
                    self.focus == Focus::RuleField(index),
                    move |this, cx| {
                        this.focus = Focus::RuleField(index);
                        this.cycle(Choice::Field(index), 1);
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.dropdown(
                    ElementId::named_usize("smart-rules-operator", index),
                    operator_label(rule.operator),
                    self.focus == Focus::RuleOperator(index),
                    move |this, cx| {
                        this.focus = Focus::RuleOperator(index);
                        this.cycle(Choice::Operator(index), 1);
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.text_field(
                    ElementId::named_usize("smart-rules-value", index),
                    &rule.value,
                    value_placeholder(rule.field),
                    self.focus == Focus::RuleValue(index),
                    move |this, cx| {
                        this.focus = Focus::RuleValue(index);
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.button(
                    ElementId::named_usize("smart-rules-duplicate", index),
                    "Duplicate",
                    false,
                    false,
                    move |this, cx| {
                        this.duplicate_rule(index);
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.button(
                    ElementId::named_usize("smart-rules-remove", index),
                    "Remove",
                    false,
                    false,
                    move |this, cx| {
                        this.remove_rule(index);
                        cx.notify();
                    },
                    cx,
                ));
            column = column.child(row);
            if let Some(error) = self.rule_error(index) {
                column = column.child(
                    div()
                        .ml(px(8.0))
                        .text_size(px(10.0))
                        .text_color(rgb(ERROR))
                        .child(error),
                );
            }
        }
        column
    }

    fn options(&self, cx: &Context<Self>) -> impl IntoElement {
        let direction = if self.definition.descending {
            "Descending"
        } else {
            "Ascending"
        };
        div()
            .flex()
            .items_center()
            .gap(px(8.0))
            .child(label("Sort"))
            .child(self.dropdown(
                "smart-rules-sort",
                sort_label(self.definition.sort),
                self.focus == Focus::Sort,
                |this, cx| {
                    this.focus = Focus::Sort;
                    this.cycle(Choice::Sort, 1);
                    cx.notify();
                },
                cx,
            ))
            .child(self.dropdown(
                "smart-rules-direction",
                direction,
                self.focus == Focus::Descending,
                |this, cx| {
                    this.focus = Focus::Descending;
                    this.cycle(Choice::Descending, 1);
                    cx.notify();
                },
                cx,
            ))
            .child(label("Limit"))
            .child(div().w(px(72.0)).child(self.text_field(
                "smart-rules-limit",
                self.limit_edit.text(),
                "1-1000",
                self.focus == Focus::Limit,
                |this, cx| {
                    this.focus = Focus::Limit;
                    cx.notify();
                },
                cx,
            )))
    }

    fn preview_panel(&self, cx: &Context<Self>) -> impl IntoElement {
        let text = match self.preview {
            Some(counts) => format!(
                "{} of {} items matched · returning {}",
                counts.matched, counts.total, counts.returned
            ),
            None => "Preview unavailable — press Preview to refresh".to_owned(),
        };
        div()
            .flex()
            .items_center()
            .justify_between()
            .gap(px(8.0))
            .p(px(8.0))
            .rounded_md()
            .bg(rgb(0x1a1a20))
            .border_1()
            .border_color(rgb(BORDER))
            .child(
                div()
                    .text_size(px(11.5))
                    .text_color(if self.preview.is_some() {
                        rgb(TEXT)
                    } else {
                        rgb(MUTED)
                    })
                    .child(text),
            )
            .child(self.button(
                "smart-rules-preview",
                "Preview",
                self.focus == Focus::Preview,
                false,
                |this, cx| {
                    this.request_preview();
                    cx.notify();
                },
                cx,
            ))
    }

    fn footer(&self, cx: &Context<Self>) -> impl IntoElement {
        let mut footer = div().flex().flex_col().gap(px(6.0));
        if let Some(error) = self.error.as_deref() {
            footer = footer.child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(ERROR))
                    .child(error.to_owned()),
            );
        }
        footer.child(
            div()
                .flex()
                .items_center()
                .justify_end()
                .gap(px(8.0))
                .child(self.button(
                    "smart-rules-close",
                    "Cancel",
                    self.focus == Focus::Close,
                    false,
                    |this, cx| {
                        this.close();
                        cx.notify();
                    },
                    cx,
                ))
                .child(self.button(
                    "smart-rules-save",
                    "Save",
                    self.focus == Focus::Save,
                    true,
                    |this, cx| {
                        let _ = this.save();
                        cx.notify();
                    },
                    cx,
                )),
        )
    }

    fn button(
        &self,
        id: impl Into<ElementId>,
        text: &str,
        active: bool,
        primary: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .h(px(28.0))
            .px(px(10.0))
            .rounded_md()
            .border_1()
            .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
            .bg(if primary { rgb(ACCENT) } else { rgb(0x1a1a20) })
            .text_color(if primary { rgb(0x101018) } else { rgb(TEXT) })
            .text_size(px(11.5))
            .font_weight(FontWeight::SEMIBOLD)
            .flex()
            .items_center()
            .justify_center()
            .cursor_pointer()
            .hover(|style| {
                style.bg(if primary {
                    rgb(0x8fb4ff)
                } else {
                    rgb(0x222229)
                })
            })
            .child(text.to_owned())
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| on_click(this, cx)))
    }

    fn dropdown(
        &self,
        id: impl Into<ElementId>,
        text: &str,
        active: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        div()
            .id(id)
            .h(px(28.0))
            .px(px(8.0))
            .min_w(px(96.0))
            .rounded_md()
            .bg(rgb(0x1a1a20))
            .border_1()
            .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
            .flex()
            .items_center()
            .justify_between()
            .gap(px(6.0))
            .text_size(px(11.5))
            .text_color(rgb(TEXT))
            .cursor_pointer()
            .hover(|style| style.bg(rgb(0x222229)))
            .child(text.to_owned())
            .child(
                div()
                    .font_family(ICON_FONT)
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child(ICON_CHEVRON),
            )
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| on_click(this, cx)))
    }

    fn text_field(
        &self,
        id: impl Into<ElementId>,
        text: &str,
        placeholder: &str,
        active: bool,
        on_click: impl Fn(&mut Self, &mut Context<Self>) + 'static,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let empty = text.is_empty();
        div()
            .id(id)
            .h(px(28.0))
            .px(px(8.0))
            .flex_1()
            .min_w(px(0.0))
            .rounded_md()
            .bg(rgb(0x1a1a20))
            .border_1()
            .border_color(if active { rgb(ACCENT) } else { rgb(BORDER) })
            .flex()
            .items_center()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_size(px(11.5))
            .text_color(if empty { rgb(MUTED) } else { rgb(TEXT) })
            .cursor_text()
            .child(if empty {
                placeholder.to_owned()
            } else {
                text.to_owned()
            })
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| on_click(this, cx)))
    }
}

fn label(text: &str) -> gpui::Div {
    div()
        .text_size(px(11.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(MUTED))
        .child(text.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::Modifiers;

    fn view() -> SmartRulesView {
        SmartRulesView::new(SmartPlaylist::new("Hits"))
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn ctrl_key(value: &str) -> Keystroke {
        Keystroke {
            key: value.to_owned(),
            modifiers: Modifiers {
                control: true,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn add_remove_duplicate_and_update_emit_events() {
        let mut view = view();
        view.add_rule();
        view.set_rule_value(0, "Arrival");
        view.duplicate_rule(0);
        view.set_operator(1, Operator::Starts);
        view.remove_rule(0);

        assert_eq!(view.definition().rules.len(), 1);
        assert_eq!(
            view.definition().rules[0],
            Rule::new(Field::Title, Operator::Starts, "Arrival")
        );
        let events = view.events();
        let summaries: Vec<String> = events
            .iter()
            .map(|event| match event {
                SmartRuleEvent::AddRule(rule) => format!("add:{rule:?}"),
                SmartRuleEvent::RemoveRule(index) => format!("remove:{index}"),
                SmartRuleEvent::UpdateRule { index, value, .. } => {
                    format!("update:{index}:{value}")
                }
                SmartRuleEvent::Preview(_) => "preview".to_owned(),
                other => format!("{other:?}"),
            })
            .collect();
        assert!(summaries.iter().any(|s| s.starts_with("add:Rule")));
        assert!(summaries.iter().any(|s| s == "update:0:Arrival"));
        assert!(summaries.iter().any(|s| s == "update:1:Arrival"));
        assert!(summaries.contains(&"remove:0".to_owned()));
        assert_eq!(summaries.iter().filter(|s| **s == "preview").count(), 5);
    }

    #[test]
    fn keyboard_shortcuts_and_choice_cycling() {
        let mut view = view();
        assert!(view.handle_key(&ctrl_key("n")));
        assert_eq!(view.definition().rules.len(), 1);
        view.set_rule_value(0, "x");
        view.focus = Focus::RuleField(0);
        assert!(view.handle_key(&key("right")));
        assert_eq!(view.definition().rules[0].field, Field::Year);
        assert!(view.handle_key(&key("right")));
        assert_eq!(view.definition().rules[0].field, Field::Genre);
        assert!(view.handle_key(&ctrl_key("d")));
        assert_eq!(view.definition().rules.len(), 2);
        view.focus = Focus::RuleOperator(0);
        assert!(view.handle_key(&key("delete")));
        assert_eq!(view.definition().rules.len(), 1);
        assert!(view.handle_key(&key("tab")));
        assert!(matches!(view.focus(), Focus::RuleValue(0)));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(view.events().last(), Some(&SmartRuleEvent::Close));
    }

    #[test]
    fn operator_choices_are_field_specific_and_repaired_on_field_change() {
        assert_eq!(
            operator_choices(Field::Watched),
            &[Operator::Eq, Operator::Ne]
        );
        assert_eq!(
            operator_choices(Field::Title),
            &[
                Operator::Eq,
                Operator::Ne,
                Operator::Contains,
                Operator::Starts,
                Operator::In
            ]
        );
        assert_eq!(
            operator_choices(Field::Year),
            &[
                Operator::Eq,
                Operator::Ne,
                Operator::Gt,
                Operator::Lt,
                Operator::Between,
                Operator::In
            ]
        );

        let mut view = view();
        view.add_rule();
        view.update_rule(0, Field::Year, Operator::Gt, "1999");
        view.set_field(0, Field::Watched);
        assert_eq!(view.definition().rules[0].operator, Operator::Eq);
        view.set_operator(0, Operator::Contains);
        assert_eq!(
            view.definition().rules[0].operator,
            Operator::Eq,
            "invalid operator ignored"
        );
    }

    #[test]
    fn value_kind_drives_placeholders_and_suggestions() {
        assert_eq!(value_kind(Field::Watched), ValueKind::Bool);
        assert_eq!(value_kind(Field::Kind), ValueKind::Kind);
        assert_eq!(value_kind(Field::Year), ValueKind::Number);
        assert_eq!(value_kind(Field::LastPlayed), ValueKind::Date);
        assert_eq!(value_kind(Field::Path), ValueKind::Text);
        assert_eq!(suggested_values(Field::Watched), &["true", "false"]);

        let mut view = view();
        view.add_rule();
        view.update_rule(0, Field::Watched, Operator::Eq, "true");
        view.focus = Focus::RuleValue(0);
        assert!(view.handle_key(&key("right")));
        assert_eq!(view.definition().rules[0].value, "false");
    }

    #[test]
    fn validation_is_inline_for_name_value_operator_and_bounds() {
        let mut empty = SmartRulesView::new(SmartPlaylist::new(""));
        assert!(empty.error().unwrap().contains("name"));
        assert!(!empty.save());

        let mut view = view();
        view.add_rule();
        assert!(view.rule_error(0).unwrap().contains("value is empty"));
        view.update_rule(0, Field::Title, Operator::Gt, "x");
        assert!(view.rule_error(0).unwrap().contains("rule 0"));
        view.update_rule(0, Field::Title, Operator::Contains, "x");
        assert!(view.rule_error(0).is_none());

        view.set_limit(0);
        assert!(view.error().unwrap().contains("limit"));
        assert!(!view.save());
        view.set_limit(50);
        assert!(view.save());
    }

    #[test]
    fn preview_counts_are_caller_supplied_and_drained() {
        let mut view = view();
        assert_eq!(view.preview(), None);
        view.set_preview(Some(PreviewCounts {
            total: 10,
            matched: 4,
            returned: 4,
        }));
        assert_eq!(view.preview().unwrap().matched, 4);

        view.set_match_mode(MatchMode::Any);
        assert_eq!(view.preview(), None, "count invalidated on change");
        let events = view.events();
        assert_eq!(events[0], SmartRuleEvent::SetMatchMode(MatchMode::Any));
        assert!(matches!(events[1], SmartRuleEvent::Preview(_)));

        view.focus = Focus::Preview;
        assert!(view.handle_key(&key("enter")));
        assert!(matches!(
            view.events().last(),
            Some(SmartRuleEvent::Preview(_))
        ));
    }

    #[test]
    fn save_carries_the_whole_definition() {
        let mut view = view();
        view.set_name("Four K");
        view.set_match_mode(MatchMode::Any);
        view.add_rule();
        view.update_rule(0, Field::Title, Operator::Contains, "arrival");
        view.add_rule();
        view.update_rule(1, Field::Year, Operator::Between, "2000..2010");
        view.set_sort(SortField::Rating, true);
        view.set_limit(25);
        assert!(view.save());

        let events = view.events();
        let saved = events
            .iter()
            .find_map(|event| match event {
                SmartRuleEvent::Save(definition) => Some(definition),
                _ => None,
            })
            .expect("Save event");
        assert_eq!(saved.name, "Four K");
        assert_eq!(saved.match_mode, MatchMode::Any);
        assert_eq!(saved.rules.len(), 2);
        assert_eq!(saved.rules[0].field, Field::Title);
        assert_eq!(saved.rules[1].value, "2000..2010");
        assert_eq!(saved.sort, SortField::Rating);
        assert!(saved.descending);
        assert_eq!(saved.limit, 25);
        assert_eq!(saved, view.definition());
    }

    #[test]
    fn limit_bounds_and_duplicate_cap_are_enforced() {
        let mut view = view();
        view.focus = Focus::Limit;
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.definition().limit, MAX_RESULTS);
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.definition().limit, MAX_RESULTS);

        view.set_name("Capped");
        for _ in 0..MAX_RULES {
            view.add_rule();
        }
        assert_eq!(view.definition().rules.len(), MAX_RULES);
        view.add_rule();
        assert_eq!(view.definition().rules.len(), MAX_RULES, "cap respected");
    }
}
