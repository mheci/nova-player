//! Standalone GPUI first-run/onboarding wizard.
//!
//! Presentation only: the host owns every durable effect. Host hooks:
//!   1. Create one view with `FirstRunView::new(cx, FLOW_VERSION, Health::detect())`
//!      and focus it. Health/engine availability is injected, never probed here.
//!   2. Call `view.set_health(health)` when engine availability changes.
//!   3. Drain `view.events()` each frame:
//!      `AddFolder` asks the host to open its directory picker; feed the result
//!      back with `view.add_folder(path)` (no picker is opened in this module).
//!      `RemoveFolder`, `ChooseEngine` and `SetAppearance` are incremental
//!      requests; `Next`/`Back`/`Skip` report visibility transitions; `Close`
//!      asks the host to remove the view.
//!   4. On `Complete(answers)`, apply the answers, call `view.complete(now)` to
//!      get the marker using the host's own clock, and persist it as usual.
//!
//! Associations and remote metadata are off unless the user explicitly opts
//! in; this wizard never enables a provider, stores a credential or writes a
//! file. Validation is inline: a refused transition keeps the user on the step
//! and shows a message that is recomputed from the current answers.

use std::path::{Path, PathBuf};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, rgba, ClickEvent, Context, ElementId, FocusHandle, Focusable,
    FontWeight, Keystroke, Render, SharedString, Window,
};

use crate::first_run::{
    Answers, Appearance, EngineChoice, FirstRun, Health, MetadataChoice, PersistedFirstRun,
    PowerDefaults, Result as FirstRunResult, Step,
};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const TRACK: u32 = 0x31313a;
const BUTTON: u32 = 0x24242b;
const BUTTON_HOVER: u32 = 0x2d2d37;
const FONT: &str = "Segoe UI";

/// Host effects. The wizard state advances itself so the user sees immediate
/// feedback; the host applies the effect and owns persistence.
// `Complete` carries the full answer set by design; boxing it would obscure
// the host contract.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstRunEvent {
    /// The view advanced to the next step.
    Next,
    /// The view returned to the previous step.
    Back,
    /// The view reset this step to its defaults and advanced.
    Skip,
    /// Finish was pressed and every step validates; host applies these answers.
    Complete(Answers),
    /// Ask the host to open its folder picker. Feed the chosen path back with
    /// [`FirstRunUiState::add_folder`] / [`FirstRunView::add_folder`].
    AddFolder,
    /// Remove this library root from the host's copy.
    RemoveFolder(PathBuf),
    /// Apply this explicit engine choice.
    ChooseEngine(EngineChoice),
    /// Apply these appearance and power defaults.
    SetAppearance(Appearance, PowerDefaults),
    /// User pressed Escape or Close; host removes the view.
    Close,
}

/// Focusable footer/header controls, in tab order. The primary control is
/// always first so Enter means "continue" from every step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Control {
    Primary,
    Back,
    Skip,
    AddFolder,
    Close,
}

/// Which appearance/power flag an appearance-row click flips.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AppearanceField {
    Mica,
    Transparent,
    RememberPosition,
    DisplayAwake,
    PreventSleep,
}

/// UI-free wizard state: the step machine, focus, inline validation and the
/// outgoing event queue. Testable without a GPU context.
#[derive(Debug)]
pub struct FirstRunUiState {
    flow: FirstRun,
    focus: usize,
    show_validation: bool,
    validation_notice: Option<String>,
    completed: bool,
    events: Vec<FirstRunEvent>,
}

impl FirstRunUiState {
    pub fn new(version: u32, health: Health) -> Self {
        Self {
            flow: FirstRun::new(version, health),
            focus: 0,
            show_validation: false,
            validation_notice: None,
            completed: false,
            events: Vec::new(),
        }
    }

    pub fn flow(&self) -> &FirstRun {
        &self.flow
    }

    pub fn flow_mut(&mut self) -> &mut FirstRun {
        &mut self.flow
    }

    pub fn step(&self) -> Step {
        self.flow.step()
    }

    pub fn answers(&self) -> &Answers {
        self.flow.answers()
    }

    pub fn health(&self) -> Health {
        self.flow.health()
    }

    pub fn completed(&self) -> bool {
        self.completed
    }

    /// Drain queued host effects in emission order.
    pub fn events(&mut self) -> Vec<FirstRunEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn focus_index(&self) -> usize {
        self.focus
    }

    /// Host refreshes engine availability without losing answers or progress.
    pub fn set_health(&mut self, health: Health) {
        self.flow.set_health(health);
        self.clear_validation();
    }

    /// Inline message, present only after a refused action. It always reflects
    /// the current answers: fixing the answer clears the text.
    pub fn validation_message(&self) -> Option<String> {
        if !self.show_validation {
            return None;
        }
        let result = if self.step() == Step::Finish {
            self.flow.validate_all()
        } else {
            self.flow.validate_current()
        };
        result
            .err()
            .map(|error| error.to_string())
            .or_else(|| self.validation_notice.clone())
    }

    /// Label of the primary (Enter) button for the current step.
    pub fn primary_label(&self) -> &'static str {
        if self.step() == Step::Finish {
            "Finish"
        } else {
            "Next"
        }
    }

    /// Every visible button label, in tab order. Kept here so the host and the
    /// tests see exactly what is rendered.
    pub fn button_labels(&self) -> Vec<&'static str> {
        self.controls()
            .into_iter()
            .map(|control| match control {
                Control::Primary => self.primary_label(),
                Control::Back => "Back",
                Control::Skip => "Skip",
                Control::AddFolder => "Add folder",
                Control::Close => "Close",
            })
            .collect()
    }

    fn controls(&self) -> Vec<Control> {
        let mut controls = vec![Control::Primary];
        if self.step().index() > 0 {
            controls.push(Control::Back);
        }
        if self.step().is_skippable() {
            controls.push(Control::Skip);
        }
        if self.step() == Step::LibraryFolders {
            controls.push(Control::AddFolder);
        }
        controls.push(Control::Close);
        controls
    }

    fn clamp_focus(&mut self) {
        let count = self.controls().len();
        self.focus = self.focus.min(count.saturating_sub(1));
    }

    fn clear_validation(&mut self) {
        self.show_validation = false;
        self.validation_notice = None;
    }

    fn clamp_validation(&mut self) {
        if self.validation_message().is_none() {
            self.clear_validation();
        }
    }

    /// Validate, then advance. A refusal keeps the step and surfaces the reason.
    /// Named `next` to match the host-facing wizard vocabulary, not `Iterator`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> bool {
        if self.completed {
            return false;
        }
        match self.flow.next() {
            Ok(_) => {
                self.clear_validation();
                self.clamp_focus();
                self.events.push(FirstRunEvent::Next);
                true
            }
            Err(_) => {
                self.show_validation = true;
                false
            }
        }
    }

    pub fn back(&mut self) -> bool {
        if self.completed {
            return false;
        }
        match self.flow.back() {
            Ok(_) => {
                self.clear_validation();
                self.clamp_focus();
                self.events.push(FirstRunEvent::Back);
                true
            }
            Err(_) => false,
        }
    }

    pub fn skip(&mut self) -> bool {
        if self.completed {
            return false;
        }
        match self.flow.skip() {
            Ok(_) => {
                self.clear_validation();
                self.clamp_focus();
                self.events.push(FirstRunEvent::Skip);
                true
            }
            Err(_) => {
                self.show_validation = true;
                false
            }
        }
    }

    /// Validate every step and emit the completion payload. The host supplies
    /// the timestamp when it persists the marker.
    pub fn finish(&mut self) -> bool {
        if self.completed || self.step() != Step::Finish {
            return false;
        }
        if self.flow.validate_all().is_err() {
            self.show_validation = true;
            return false;
        }
        self.clear_validation();
        self.completed = true;
        let answers = self.flow.answers().clone();
        self.events.push(FirstRunEvent::Complete(answers));
        true
    }

    /// Host hook: turn the clock into a completion marker after applying the
    /// [`FirstRunEvent::Complete`] answers.
    pub fn complete(&mut self, now_unix_secs: u64) -> FirstRunResult<PersistedFirstRun> {
        self.flow.complete(now_unix_secs)
    }

    pub fn set_privacy_acknowledged(&mut self, acknowledged: bool) {
        self.flow.answers_mut().privacy_acknowledged = acknowledged;
        self.clamp_validation();
    }

    pub fn toggle_privacy(&mut self) {
        let acknowledged = !self.flow.answers().privacy_acknowledged;
        self.set_privacy_acknowledged(acknowledged);
    }

    pub fn set_associations(&mut self, enabled: bool) {
        self.flow.answers_mut().file_associations = enabled;
    }

    pub fn set_metadata(&mut self, choice: MetadataChoice) {
        self.flow.answers_mut().metadata = choice;
    }

    /// Only available engines can be chosen; an unavailable choice never
    /// changes the answer.
    pub fn choose_engine(&mut self, choice: EngineChoice) -> bool {
        if !self.flow.health().supports(choice) {
            self.show_validation = true;
            self.validation_notice = Some(format!("{} engine is not available", choice.label()));
            return false;
        }
        self.flow.answers_mut().engine = choice;
        self.clamp_validation();
        self.events.push(FirstRunEvent::ChooseEngine(choice));
        true
    }

    /// Host feeds the result of an `AddFolder` picker here.
    pub fn add_folder(&mut self, path: PathBuf) {
        if self.completed || self.step() != Step::LibraryFolders {
            return;
        }
        self.flow.answers_mut().library_folders.push(path);
        if self.flow.validate_current().is_err() {
            self.show_validation = true;
        }
    }

    pub fn remove_folder(&mut self, path: &Path) {
        if self.completed || self.step() != Step::LibraryFolders {
            return;
        }
        let before = self.flow.answers().library_folders.len();
        self.flow
            .answers_mut()
            .library_folders
            .retain(|folder| folder != path);
        if self.flow.answers().library_folders.len() != before {
            self.events
                .push(FirstRunEvent::RemoveFolder(path.to_owned()));
            self.clamp_validation();
        }
    }

    pub fn set_appearance(&mut self, appearance: Appearance, power: PowerDefaults) {
        let answers = self.flow.answers_mut();
        answers.appearance = appearance;
        answers.power = power;
        self.events
            .push(FirstRunEvent::SetAppearance(appearance, power));
    }

    fn request_folder(&mut self) {
        self.events.push(FirstRunEvent::AddFolder);
    }

    fn activate(&mut self, control: Control) {
        match control {
            Control::Primary => {
                if self.step() == Step::Finish {
                    self.finish();
                } else {
                    self.next();
                }
            }
            Control::Back => {
                self.back();
            }
            Control::Skip => {
                self.skip();
            }
            Control::AddFolder => self.request_folder(),
            Control::Close => self.events.push(FirstRunEvent::Close),
        }
    }

    /// Tab walks Primary → Back → Skip → Add folder → Close, Enter activates
    /// the focused control, Escape asks the host to close. Other keys bubble.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let controls = self.controls();
        match keystroke.key.as_str() {
            "tab" => {
                let step = if keystroke.modifiers.shift {
                    controls.len() - 1
                } else {
                    1
                };
                self.focus = (self.focus + step) % controls.len();
                true
            }
            "enter" | "return" | "space" => {
                self.activate(controls[self.focus.min(controls.len() - 1)]);
                true
            }
            "escape" | "esc" => {
                self.events.push(FirstRunEvent::Close);
                true
            }
            _ => false,
        }
    }
}

/// GPUI shell around [`FirstRunUiState`]. Host hooks mirror the state methods.
pub struct FirstRunView {
    state: FirstRunUiState,
    focus: FocusHandle,
}

impl Focusable for FirstRunView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl FirstRunView {
    pub fn new(cx: &mut Context<Self>, version: u32, health: Health) -> Self {
        Self {
            state: FirstRunUiState::new(version, health),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &FirstRunUiState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut FirstRunUiState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<FirstRunEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }

    pub fn set_health(&mut self, health: Health) {
        self.state.set_health(health);
    }

    pub fn add_folder(&mut self, path: PathBuf) {
        self.state.add_folder(path);
    }

    pub fn remove_folder(&mut self, path: &Path) {
        self.state.remove_folder(path);
    }

    pub fn choose_engine(&mut self, choice: EngineChoice) -> bool {
        self.state.choose_engine(choice)
    }

    pub fn set_appearance(&mut self, appearance: Appearance, power: PowerDefaults) {
        self.state.set_appearance(appearance, power);
    }

    fn toggle_appearance(&mut self, field: AppearanceField) {
        let answers = self.state.answers();
        let mut appearance = answers.appearance;
        let mut power = answers.power;
        match field {
            AppearanceField::Mica => appearance.mica = !appearance.mica,
            AppearanceField::Transparent => {
                appearance.window_transparent = !appearance.window_transparent;
            }
            AppearanceField::RememberPosition => {
                appearance.remember_position = !appearance.remember_position;
            }
            AppearanceField::DisplayAwake => {
                power.prevent_display_sleep = !power.prevent_display_sleep;
            }
            AppearanceField::PreventSleep => power.prevent_sleep = !power.prevent_sleep,
        }
        self.state.set_appearance(appearance, power);
    }

    pub fn complete(&mut self, now_unix_secs: u64) -> FirstRunResult<PersistedFirstRun> {
        self.state.complete(now_unix_secs)
    }

    fn control_button(
        &self,
        control: Control,
        focused: bool,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let label = match control {
            Control::Primary => self.state.primary_label(),
            Control::Back => "Back",
            Control::Skip => "Skip",
            Control::AddFolder => "Add folder",
            Control::Close => "Close",
        };
        let id = format!("first-run-{control:?}");
        button(id, label.to_owned(), focused, cx, move |this| {
            this.state.activate(control);
        })
    }

    fn content(&mut self, cx: &mut Context<Self>) -> gpui::AnyElement {
        let step = self.state.step();
        let answers = self.state.answers().clone();
        let health = self.state.health();
        match step {
            Step::Welcome => {
                let checked = answers.privacy_acknowledged;
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(copy(
                        "Nova Player plays your local files without an account, telemetry or \
                         remote lookup. Nothing leaves this device unless you opt in later.",
                    ))
                    .child(checkbox(
                        "first-run-privacy".to_owned(),
                        "I understand — Nova stays local unless I opt in.",
                        checked,
                        cx,
                        |this| this.state.toggle_privacy(),
                    ))
                    .into_any_element()
            }
            Step::Engine => {
                let mut body = div().flex().flex_col().gap(px(8.0)).child(copy(
                    "Choose the engine used for playback. You can change it later in Settings.",
                ));
                for choice in [EngineChoice::Mpv, EngineChoice::Native] {
                    let available = health.supports(choice);
                    let detail = match choice {
                        EngineChoice::Mpv if available => "Found on this device",
                        EngineChoice::Mpv => "mpv not found — install it to select this engine",
                        EngineChoice::Native if available => "FFmpeg engine available",
                        EngineChoice::Native => "FFmpeg engine not available",
                    };
                    body = body.child(option(
                        format!("first-run-engine-{}", choice.label()),
                        choice.label(),
                        detail,
                        answers.engine == choice,
                        available,
                        cx,
                        move |this| {
                            this.state.choose_engine(choice);
                        },
                    ));
                }
                body.into_any_element()
            }
            Step::LibraryFolders => {
                let mut body = div().flex().flex_col().gap(px(6.0)).child(copy(
                    "Optional. Add local folders to build your library. Files are read on \
                         this device only; nothing is uploaded.",
                ));
                if answers.library_folders.is_empty() {
                    body = body.child(copy("No folders yet — you can add them later in Settings."));
                }
                for (index, path) in answers.library_folders.iter().enumerate() {
                    let path = path.clone();
                    body = body.child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .flex_1()
                                    .text_size(px(11.0))
                                    .text_color(rgb(0xc6c6cd))
                                    .child(path.to_string_lossy().into_owned()),
                            )
                            .child(button(
                                format!("first-run-remove-{index}"),
                                "Remove".to_owned(),
                                false,
                                cx,
                                move |this| this.state.remove_folder(&path),
                            )),
                    );
                }
                body.into_any_element()
            }
            Step::FileAssociations => div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(copy(
                    "Off by default. Files stay with their current app unless you explicitly \
                     opt in to opening them with Nova Player.",
                ))
                .child(checkbox(
                    "first-run-associations".to_owned(),
                    "Open common video and audio files with Nova Player (opt in)",
                    answers.file_associations,
                    cx,
                    |this| {
                        let enabled = !this.state.answers().file_associations;
                        this.state.set_associations(enabled);
                    },
                ))
                .into_any_element(),
            Step::MetadataProvider => div()
                .flex()
                .flex_col()
                .gap(px(8.0))
                .child(copy(
                    "Remote providers are off. This wizard will not enable a provider or store \
                     a credential; you can decide later in Settings.",
                ))
                .child(option(
                    "first-run-metadata-skip".to_owned(),
                    "Skip for now",
                    "Recommended — no remote lookup",
                    answers.metadata == MetadataChoice::Skip,
                    true,
                    cx,
                    |this| this.state.set_metadata(MetadataChoice::Skip),
                ))
                .child(option(
                    "first-run-metadata-later".to_owned(),
                    "Decide later in Settings",
                    "Still leaves remote providers off",
                    answers.metadata == MetadataChoice::Later,
                    true,
                    cx,
                    |this| this.state.set_metadata(MetadataChoice::Later),
                ))
                .into_any_element(),
            Step::Appearance => {
                let mut body = div().flex().flex_col().gap(px(6.0)).child(copy(
                    "Existing defaults are kept unless you change them. Sleep inhibition \
                         stays off until you ask for it.",
                ));
                let rows = [
                    (
                        "Mica backdrop",
                        AppearanceField::Mica,
                        answers.appearance.mica,
                    ),
                    (
                        "Transparent window",
                        AppearanceField::Transparent,
                        answers.appearance.window_transparent,
                    ),
                    (
                        "Remember window position",
                        AppearanceField::RememberPosition,
                        answers.appearance.remember_position,
                    ),
                    (
                        "Keep the display awake during playback",
                        AppearanceField::DisplayAwake,
                        answers.power.prevent_display_sleep,
                    ),
                    (
                        "Prevent sleep during playback",
                        AppearanceField::PreventSleep,
                        answers.power.prevent_sleep,
                    ),
                ];
                for (index, (label, field, checked)) in rows.into_iter().enumerate() {
                    body = body.child(checkbox(
                        format!("first-run-appearance-{index}"),
                        label,
                        checked,
                        cx,
                        move |this| this.toggle_appearance(field),
                    ));
                }
                body.into_any_element()
            }
            Step::Finish => div()
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(copy(
                    "Review your choices. Nothing is applied until you finish.",
                ))
                .child(summary_row("Engine", answers.engine.label()))
                .child(summary_row(
                    "Library folders",
                    format!("{} selected", answers.library_folders.len()),
                ))
                .child(summary_row(
                    "File associations",
                    if answers.file_associations {
                        "On (opted in)"
                    } else {
                        "Off"
                    },
                ))
                .child(summary_row(
                    "Remote metadata",
                    match answers.metadata {
                        MetadataChoice::Skip => "Skipped — off",
                        MetadataChoice::Later => "Decide later — off",
                    },
                ))
                .child(summary_row(
                    "Appearance",
                    if answers.appearance.mica {
                        "Mica on"
                    } else {
                        "Mica off"
                    },
                ))
                .child(summary_row(
                    "Sleep",
                    if answers.power.prevent_sleep || answers.power.prevent_display_sleep {
                        "Inhibited during playback"
                    } else {
                        "Default"
                    },
                ))
                .into_any_element(),
        }
    }
}

impl Render for FirstRunView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let step = self.state.step();
        let controls = self.state.controls();
        let focus = self.state.focus_index();
        let step_number = step.index() + 1;
        let total = Step::ALL.len();

        let mut bar = div().flex().gap(px(4.0));
        for index in 0..total {
            bar = bar.child(
                div()
                    .flex_1()
                    .h(px(4.0))
                    .rounded_full()
                    .bg(if index < step_number {
                        rgb(ACCENT)
                    } else {
                        rgb(TRACK)
                    }),
            );
        }

        let mut footer = div()
            .flex()
            .flex_wrap()
            .justify_end()
            .gap(px(8.0))
            .px(px(18.0))
            .pb(px(16.0));
        for (index, control) in controls.iter().enumerate() {
            footer = footer.child(self.control_button(*control, index == focus, cx));
        }

        let mut card = div()
            .id("first-run-card")
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .occlude()
            .w(px(560.0))
            .max_h(relative(0.9))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .px(px(18.0))
                    .pt(px(16.0))
                    .child(
                        div()
                            .text_size(px(17.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Set up Nova Player"),
                    )
                    .child(self.control_button(Control::Close, focus == controls.len() - 1, cx)),
            )
            .child(
                div()
                    .px(px(18.0))
                    .pt(px(8.0))
                    .pb(px(8.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(12.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ACCENT))
                            .child(step.title().to_owned()),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child(format!("Step {step_number} of {total}")),
                    ),
            )
            .child(div().px(px(18.0)).pb(px(10.0)).child(bar))
            .child(
                div()
                    .id("first-run-body")
                    .flex_1()
                    .overflow_y_scroll()
                    .px(px(18.0))
                    .py(px(8.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .child(self.content(cx)),
            );

        if let Some(message) = self.state.validation_message() {
            card = card.child(
                div()
                    .mx(px(18.0))
                    .mt(px(8.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded_md()
                    .bg(rgb(0x201216))
                    .border_1()
                    .border_color(rgb(0x5a2228))
                    .text_size(px(11.0))
                    .text_color(rgb(0xff9aa2))
                    .child(message),
            );
        }
        card = card.child(div().border_t_1().border_color(rgb(BORDER)).child(footer));

        div()
            .id("first-run-backdrop")
            .absolute()
            .inset_0()
            .bg(rgba(0x000000b4))
            .flex()
            .items_center()
            .justify_center()
            .child(card)
            .into_any_element()
    }
}

fn button(
    id: String,
    label: String,
    focused: bool,
    cx: &mut Context<FirstRunView>,
    on_click: impl Fn(&mut FirstRunView) + 'static,
) -> gpui::AnyElement {
    div()
        .id(ElementId::Name(id.into()))
        .h(px(28.0))
        .px(px(12.0))
        .rounded_md()
        .bg(if focused { rgb(0x232a3a) } else { rgb(BUTTON) })
        .border_1()
        .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .text_color(if focused {
            rgb(0xffffff)
        } else {
            rgb(0xc6c6cf)
        })
        .cursor_pointer()
        .hover(|style| style.bg(rgb(BUTTON_HOVER)).text_color(rgb(0xffffff)))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this);
            cx.notify();
        }))
        .into_any_element()
}

fn copy(text: &'static str) -> gpui::AnyElement {
    div()
        .text_size(px(11.5))
        .text_color(rgb(0xc6c6cd))
        .child(text)
        .into_any_element()
}

fn checkbox(
    id: String,
    label: &'static str,
    checked: bool,
    cx: &mut Context<FirstRunView>,
    on_click: impl Fn(&mut FirstRunView) + 'static,
) -> gpui::AnyElement {
    choice(id, label, "", checked, true, cx, on_click)
}

fn option(
    id: String,
    label: &'static str,
    detail: &'static str,
    selected: bool,
    available: bool,
    cx: &mut Context<FirstRunView>,
    on_click: impl Fn(&mut FirstRunView) + 'static,
) -> gpui::AnyElement {
    choice(id, label, detail, selected, available, cx, on_click)
}

fn choice(
    id: String,
    label: &'static str,
    detail: &'static str,
    selected: bool,
    available: bool,
    cx: &mut Context<FirstRunView>,
    on_click: impl Fn(&mut FirstRunView) + 'static,
) -> gpui::AnyElement {
    div()
        .id(ElementId::Name(id.into()))
        .flex()
        .items_center()
        .gap(px(8.0))
        .px(px(10.0))
        .py(px(8.0))
        .rounded_md()
        .bg(if selected {
            rgb(0x232a3a)
        } else {
            rgb(0x1a1a20)
        })
        .border_1()
        .border_color(if selected { rgb(ACCENT) } else { rgb(BORDER) })
        .cursor_pointer()
        .when(available, |this| {
            this.hover(|style| style.bg(rgb(BUTTON_HOVER)))
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this);
            cx.notify();
        }))
        .child(
            div()
                .w(px(14.0))
                .h(px(14.0))
                .rounded_sm()
                .border_1()
                .border_color(if selected { rgb(ACCENT) } else { rgb(BORDER) })
                .bg(if selected { rgb(ACCENT) } else { rgb(BUTTON) }),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(if available { rgb(TEXT) } else { rgb(MUTED) })
                        .child(label.to_owned()),
                )
                .when(!detail.is_empty(), |this| {
                    this.child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(MUTED))
                            .child(detail.to_owned()),
                    )
                }),
        )
        .into_any_element()
}

fn summary_row(label: &'static str, value: impl Into<SharedString>) -> gpui::AnyElement {
    div()
        .flex()
        .gap(px(8.0))
        .py(px(2.0))
        .text_size(px(11.5))
        .child(div().w(px(130.0)).text_color(rgb(MUTED)).child(label))
        .child(div().flex_1().text_color(rgb(0xc6c6cd)).child(value.into()))
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::first_run::{FLOW_VERSION, SETTINGS_KEY};

    fn health() -> Health {
        Health {
            mpv_available: true,
            native_available: true,
        }
    }

    fn state() -> FirstRunUiState {
        FirstRunUiState::new(FLOW_VERSION, health())
    }

    fn walk_to(state: &mut FirstRunUiState, target: Step) {
        while state.step() != target {
            if state.step() == Step::Welcome {
                state.set_privacy_acknowledged(true);
            }
            assert!(state.next(), "could not walk past {:?}", state.step());
        }
        let _ = state.events();
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn absolute_folder(name: &str) -> PathBuf {
        std::env::temp_dir().join(name)
    }

    #[test]
    fn navigation_visits_all_seven_steps_with_back_and_skip() {
        let mut state = state();
        assert_eq!(state.step(), Step::Welcome);
        assert!(!state.back(), "cannot go back from the first step");

        walk_to(&mut state, Step::Engine);
        walk_to(&mut state, Step::LibraryFolders);
        assert!(state.back());
        assert_eq!(state.step(), Step::Engine);
        assert_eq!(state.events(), vec![FirstRunEvent::Back]);
        assert!(state.next());
        assert_eq!(state.step(), Step::LibraryFolders);

        assert!(state.skip());
        assert_eq!(state.step(), Step::FileAssociations);
        assert!(state.skip());
        assert_eq!(state.step(), Step::MetadataProvider);
        assert!(state.skip());
        assert_eq!(state.step(), Step::Appearance);
        assert!(state.skip());
        assert_eq!(state.step(), Step::Finish);
        assert_eq!(
            state.events(),
            vec![
                FirstRunEvent::Next,
                FirstRunEvent::Skip,
                FirstRunEvent::Skip,
                FirstRunEvent::Skip,
                FirstRunEvent::Skip,
            ]
        );
        assert!(!state.next(), "there is no step after Finish");
    }

    #[test]
    fn validation_blocks_next_and_finish_until_every_step_is_valid() {
        let mut state = state();
        assert!(!state.next());
        assert_eq!(state.step(), Step::Welcome);
        assert!(state
            .validation_message()
            .is_some_and(|message| message.contains("privacy")));
        state.set_privacy_acknowledged(true);
        assert!(state.validation_message().is_none());

        let mpv_only = Health {
            mpv_available: true,
            native_available: false,
        };
        state.set_health(mpv_only);
        walk_to(&mut state, Step::Engine);
        assert!(!state.choose_engine(EngineChoice::Native));
        assert_eq!(state.answers().engine, EngineChoice::Mpv);
        assert!(state
            .validation_message()
            .is_some_and(|message| message.contains("not available")));
        state.flow_mut().answers_mut().engine = EngineChoice::Native;
        assert!(!state.next());
        assert_eq!(state.step(), Step::Engine);
        assert!(state.choose_engine(EngineChoice::Mpv));
        assert!(state.next());

        let folder = absolute_folder("nova-ui-first-run-media");
        state.add_folder(folder.clone());
        state.add_folder(folder.clone());
        assert!(!state.next());
        assert_eq!(state.step(), Step::LibraryFolders);
        assert!(state
            .validation_message()
            .is_some_and(|message| message.contains("duplicated")));
        state.remove_folder(&folder);
        assert!(state.next());

        walk_to(&mut state, Step::Finish);
        state.flow_mut().answers_mut().library_folders = vec![PathBuf::from("relative")];
        assert!(!state.finish());
        assert!(!state.completed());
        assert!(state.validation_message().is_some());
        assert!(state.events().is_empty(), "a blocked finish emits nothing");
        state.flow_mut().answers_mut().library_folders.clear();
        assert!(state.finish());
    }

    #[test]
    fn defaults_are_local_only_and_opt_ins_are_explicit() {
        let state = state();
        let answers = state.answers();
        assert!(!answers.privacy_acknowledged);
        assert_eq!(answers.engine, EngineChoice::Mpv);
        assert!(answers.library_folders.is_empty());
        assert!(!answers.file_associations);
        assert_eq!(answers.metadata, MetadataChoice::Skip);
        assert!(!answers.remote_metadata_enabled());
        assert_eq!(answers.appearance, Appearance::default());
        assert_eq!(answers.power, PowerDefaults::default());

        let mut state = state;
        state.set_associations(true);
        state.set_metadata(MetadataChoice::Later);
        assert!(state.answers().file_associations);
        assert_eq!(state.answers().metadata, MetadataChoice::Later);
        assert!(!state.answers().remote_metadata_enabled());

        walk_to(&mut state, Step::FileAssociations);
        assert!(state.skip());
        assert!(!state.answers().file_associations);
        walk_to(&mut state, Step::Appearance);
        state.set_appearance(
            Appearance {
                mica: false,
                ..Appearance::default()
            },
            PowerDefaults {
                prevent_sleep: true,
                ..PowerDefaults::default()
            },
        );
        assert!(state.events().contains(&FirstRunEvent::SetAppearance(
            Appearance {
                mica: false,
                ..Appearance::default()
            },
            PowerDefaults {
                prevent_sleep: true,
                ..PowerDefaults::default()
            },
        )));
        assert!(state.skip());
        assert_eq!(state.answers().appearance, Appearance::default());
        assert_eq!(state.answers().power, PowerDefaults::default());
    }

    #[test]
    fn complete_payload_and_host_marker_match_the_answers() {
        let mut state = state();
        walk_to(&mut state, Step::LibraryFolders);
        let folder = absolute_folder("nova-ui-first-run-complete");
        // A host-fed picker result on the folder step is retained on Finish.
        state.add_folder(folder.clone());
        state.set_associations(true);
        walk_to(&mut state, Step::Finish);
        let _ = state.events();

        assert!(state.finish());
        let events = state.events();
        assert_eq!(events.len(), 1);
        let FirstRunEvent::Complete(answers) = &events[0] else {
            panic!("expected the completion payload");
        };
        assert!(answers.privacy_acknowledged);
        assert_eq!(answers.engine, EngineChoice::Mpv);
        assert_eq!(answers.library_folders, vec![folder]);
        assert!(answers.file_associations);
        assert_eq!(answers.metadata, MetadataChoice::Skip);
        assert!(!answers.remote_metadata_enabled());

        let marker = state.complete(1_700_000_000).unwrap();
        assert_eq!(marker.completed_version, FLOW_VERSION);
        assert_eq!(marker.completed_at_unix_secs, Some(1_700_000_000));
        assert!(!state.flow().needs_run(&marker));
        assert_eq!(
            crate::first_run::from_settings_json("{}").completed_version,
            0
        );
        assert!(state.flow().answers().library_folders[0].is_absolute());
        assert_eq!(SETTINGS_KEY, "first_run");
        assert!(!state.finish(), "completion cannot be emitted twice");
    }

    #[test]
    fn folder_picker_events_are_requests_and_removals_report_paths() {
        let mut state = state();
        walk_to(&mut state, Step::LibraryFolders);
        let _ = state.events();
        state.activate(Control::AddFolder);
        assert_eq!(state.events(), vec![FirstRunEvent::AddFolder]);

        let folder = absolute_folder("nova-ui-first-run-picker");
        state.add_folder(folder.clone());
        assert_eq!(state.answers().library_folders, vec![folder.clone()]);
        assert!(
            state.events().is_empty(),
            "feeding a picker result emits no second request"
        );
        state.remove_folder(&folder);
        assert!(state.answers().library_folders.is_empty());
        assert_eq!(
            state.events(),
            vec![FirstRunEvent::RemoveFolder(folder.clone())]
        );
        state.remove_folder(&folder);
        assert!(state.events().is_empty(), "a no-op removal emits nothing");
    }

    #[test]
    fn button_labels_follow_the_step_and_step_kind() {
        let mut state = state();
        assert_eq!(state.button_labels(), vec!["Next", "Close"]);

        walk_to(&mut state, Step::Engine);
        assert_eq!(state.button_labels(), vec!["Next", "Back", "Close"]);

        walk_to(&mut state, Step::LibraryFolders);
        assert_eq!(
            state.button_labels(),
            vec!["Next", "Back", "Skip", "Add folder", "Close"]
        );

        walk_to(&mut state, Step::FileAssociations);
        assert_eq!(state.button_labels(), vec!["Next", "Back", "Skip", "Close"]);

        walk_to(&mut state, Step::Finish);
        assert_eq!(state.button_labels(), vec!["Finish", "Back", "Close"]);
    }

    #[test]
    fn enter_activates_primary_tab_walks_and_escape_closes() {
        let mut state = state();
        assert!(state.handle_key(&key("enter")));
        assert_eq!(state.step(), Step::Welcome, "validation blocks Enter");
        assert!(state.validation_message().is_some());
        state.set_privacy_acknowledged(true);

        assert!(state.handle_key(&key("tab")));
        assert_eq!(state.focus_index(), 1);
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("enter")));
        assert_eq!(state.step(), Step::Engine);

        assert!(state.handle_key(&key("escape")));
        assert_eq!(
            state.events(),
            vec![FirstRunEvent::Next, FirstRunEvent::Close]
        );
        assert!(!state.handle_key(&key("f5")));
    }
}
