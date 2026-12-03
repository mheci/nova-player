//! Standalone GPUI health / diagnostics panel.
//!
//! Presentation only: the host feeds a [`HealthReport`] and an optional
//! [`BundlePreview`]; user actions surface as [`HealthEvent`]s for the host to
//! apply. Nothing here runs a probe, spawns a process, reads or writes a file.

use std::time::{SystemTime, UNIX_EPOCH};

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, rgba, ClickEvent, Context, ElementId, FocusHandle, Focusable,
    FontWeight, Keystroke, Render, Window,
};

use crate::diagnostics_bundle::BundlePreview;
use crate::health_check::{CheckResult, HealthReport, Severity, Status};

const SURFACE: u32 = 0x1f1f1f;
const BORDER: u32 = 0x333333;
const TEXT: u32 = 0xfafafa;
const MUTED: u32 = 0x9a9a9a;
const ACCENT: u32 = 0xfafafa;
const FONT: &str = "Geist";

/// Bound on an error message supplied by the host.
const MAX_ERROR_CHARS: usize = 240;
/// Bound on the diagnostics text preview shown in the panel.
pub const DIAG_PREVIEW_CHARS: usize = 1200;

/// The four icons shown beside report rows and the aggregate badge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DisplayStatus {
    Pass,
    Warn,
    Fail,
    Skip,
}

impl DisplayStatus {
    pub fn icon(self) -> &'static str {
        match self {
            Self::Pass => "✓",
            Self::Warn => "!",
            Self::Fail => "✕",
            Self::Skip => "–",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Pass => "PASS",
            Self::Warn => "WARN",
            Self::Fail => "FAIL",
            Self::Skip => "SKIP",
        }
    }

    fn color(self) -> u32 {
        match self {
            Self::Pass => 0x6fd48b,
            Self::Warn => 0xe8b84b,
            Self::Fail => 0xff7079,
            Self::Skip => MUTED,
        }
    }
}

impl From<&CheckResult> for DisplayStatus {
    fn from(check: &CheckResult) -> Self {
        match check.status {
            Status::Pass => Self::Pass,
            Status::Skip => Self::Skip,
            Status::Fail => {
                if check.severity == Severity::Warning {
                    Self::Warn
                } else {
                    Self::Fail
                }
            }
        }
    }
}

/// Icon counts for one report. Warning-level failures count as warns.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StatusCounts {
    pub pass: usize,
    pub warn: usize,
    pub fail: usize,
    pub skip: usize,
}

impl StatusCounts {
    pub fn from_report(report: &HealthReport) -> Self {
        let mut counts = Self::default();
        for check in &report.checks {
            match DisplayStatus::from(check) {
                DisplayStatus::Pass => counts.pass += 1,
                DisplayStatus::Warn => counts.warn += 1,
                DisplayStatus::Fail => counts.fail += 1,
                DisplayStatus::Skip => counts.skip += 1,
            }
        }
        counts
    }

    pub fn total(self) -> usize {
        self.pass + self.warn + self.fail + self.skip
    }
}

/// Host-facing effects. Every variant is a request; the panel never reruns a
/// probe, opens a setting, writes a bundle or touches the clipboard itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HealthEvent {
    Rerun,
    OpenSetting(String),
    ExportBundle,
    CopySummary,
    Close,
}

/// A focusable control. Kept private: the view and tests drive actions through
/// [`HealthState::activate`], the host only sees [`HealthEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Control {
    Rerun,
    FailedOnly,
    Setting(String),
    ExportBundle,
    CopySummary,
    Close,
}

impl Control {
    fn label(&self, failed_only: bool) -> String {
        match self {
            Self::Rerun => "Rerun checks".to_owned(),
            Self::FailedOnly => {
                if failed_only {
                    "Show all checks".to_owned()
                } else {
                    "Show failed only".to_owned()
                }
            }
            Self::Setting(link) => format!("Open {link}"),
            Self::ExportBundle => "Export bundle".to_owned(),
            Self::CopySummary => "Copy summary".to_owned(),
            Self::Close => "Close".to_owned(),
        }
    }
}

/// What the host has supplied so far.
#[derive(Debug)]
enum HealthData {
    Loading,
    Error(String),
    Ready(HealthReport),
}

/// UI-free panel state: host-fed data, filter, keyboard focus and outgoing
/// events. All text is bounded and control-character free before it is shown.
#[derive(Debug)]
pub struct HealthState {
    data: HealthData,
    bundle: Option<BundlePreview>,
    failed_only: bool,
    focus: usize,
    events: Vec<HealthEvent>,
}

impl Default for HealthState {
    fn default() -> Self {
        Self::new()
    }
}

impl HealthState {
    pub fn new() -> Self {
        Self {
            data: HealthData::Loading,
            bundle: None,
            failed_only: false,
            focus: 0,
            events: Vec::new(),
        }
    }

    /// Host starts (or restarts) a check; the panel shows a loading state.
    pub fn set_loading(&mut self) {
        self.data = HealthData::Loading;
        self.clamp_focus();
    }

    /// Host reports that checks could not be run.
    pub fn set_error(&mut self, message: impl Into<String>) {
        self.data = HealthData::Error(clean(&message.into(), MAX_ERROR_CHARS));
        self.clamp_focus();
    }

    /// Host supplies a completed report.
    pub fn set_report(&mut self, report: HealthReport) {
        self.data = HealthData::Ready(report);
        self.clamp_focus();
    }

    /// Host supplies an already-redacted bundle preview. Nothing is written.
    pub fn set_bundle(&mut self, preview: Option<BundlePreview>) {
        self.bundle = preview;
        self.clamp_focus();
    }

    pub fn report(&self) -> Option<&HealthReport> {
        match &self.data {
            HealthData::Ready(report) => Some(report),
            _ => None,
        }
    }

    pub fn bundle(&self) -> Option<&BundlePreview> {
        self.bundle.as_ref()
    }

    pub fn error(&self) -> Option<&str> {
        match &self.data {
            HealthData::Error(message) => Some(message),
            _ => None,
        }
    }

    pub fn is_loading(&self) -> bool {
        matches!(self.data, HealthData::Loading)
    }

    pub fn failed_only(&self) -> bool {
        self.failed_only
    }

    pub fn set_failed_only(&mut self, failed_only: bool) {
        self.failed_only = failed_only;
        self.clamp_focus();
    }

    pub fn toggle_failed_only(&mut self) {
        self.set_failed_only(!self.failed_only);
    }

    pub fn events(&mut self) -> Vec<HealthEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn focus_index(&self) -> usize {
        self.focus
    }

    pub fn status_counts(&self) -> StatusCounts {
        self.report()
            .map(StatusCounts::from_report)
            .unwrap_or_default()
    }

    /// Checks shown in the current view: failures (including warnings) only
    /// when the filter is on.
    pub fn visible_checks(&self) -> Vec<&CheckResult> {
        let Some(report) = self.report() else {
            return Vec::new();
        };
        report
            .checks
            .iter()
            .filter(|check| {
                !self.failed_only
                    || DisplayStatus::from(*check) != DisplayStatus::Pass
                        && DisplayStatus::from(*check) != DisplayStatus::Skip
            })
            .collect()
    }

    /// Aggregate badge derived from the report summary.
    pub fn aggregate_status(&self) -> DisplayStatus {
        let Some(report) = self.report() else {
            return DisplayStatus::Skip;
        };
        if report.summary.errors > 0 {
            DisplayStatus::Fail
        } else if report.summary.warnings > 0 {
            DisplayStatus::Warn
        } else {
            DisplayStatus::Pass
        }
    }

    pub fn suggested_exit_code(&self) -> Option<i32> {
        self.report().map(HealthReport::suggested_exit_code)
    }

    pub fn exit_suggestion(&self) -> String {
        match self.suggested_exit_code() {
            Some(2) => {
                "Exit suggestion: 2 — a required check failed; fix it before launching.".to_owned()
            }
            Some(1) => "Exit suggestion: 1 — warnings only; features work with reduced capability."
                .to_owned(),
            Some(_) => "Exit suggestion: 0 — all checks passed.".to_owned(),
            None => "Exit suggestion: run the checks first.".to_owned(),
        }
    }

    pub fn summary_line(&self) -> String {
        let counts = self.status_counts();
        format!(
            "{} passed · {} warnings · {} failed · {} skipped",
            counts.pass, counts.warn, counts.fail, counts.skip
        )
    }

    pub fn last_checked(&self) -> String {
        self.report()
            .map(|report| format_timestamp(report.checked_at))
            .unwrap_or_else(|| "Not checked yet".to_owned())
    }

    /// Plain text offered to the host for the CopySummary event.
    pub fn copy_summary_text(&self) -> String {
        let mut out = format!(
            "Nova Player health report\n{}\n{}\n{}\nLast checked: {}\n",
            self.aggregate_status().label(),
            self.summary_line(),
            self.exit_suggestion(),
            self.last_checked()
        );
        if let Some(report) = self.report() {
            out.push_str(&format!("Elapsed: {:.1}s\n", report.elapsed.as_secs_f64()));
        }
        out.push('\n');
        let checks = self.visible_checks();
        if checks.is_empty() {
            out.push_str("No checks to report.\n");
        }
        for check in checks {
            out.push_str(&format!(
                "[{}] {}: {}\n",
                DisplayStatus::from(check).label(),
                check.label,
                clean(&check.message, MAX_ERROR_CHARS)
            ));
            if !check.settings_link.is_empty() {
                out.push_str(&format!("  Settings: {}\n", check.settings_link));
            }
        }
        if let Some(bundle) = &self.bundle {
            out.push_str("\nDiagnostics bundle (redacted preview):\n");
            for entry in &bundle.entries {
                out.push_str(&format!("{} — {} B\n", entry.name, entry.size));
            }
        }
        clean(&out, usize::MAX)
    }

    /// Interactive controls in tab order. A loading panel only closes; an
    /// error offers a rerun; a ready panel exposes checks and bundle actions.
    fn controls(&self) -> Vec<Control> {
        match &self.data {
            HealthData::Loading => vec![Control::Close],
            HealthData::Error(_) => vec![Control::Rerun, Control::Close],
            HealthData::Ready(_) => {
                let mut controls = vec![Control::Rerun, Control::FailedOnly];
                for check in self.visible_checks() {
                    if !check.settings_link.is_empty() {
                        controls.push(Control::Setting(check.settings_link.to_owned()));
                    }
                }
                controls.push(Control::ExportBundle);
                controls.push(Control::CopySummary);
                controls.push(Control::Close);
                controls
            }
        }
    }

    fn clamp_focus(&mut self) {
        let count = self.controls().len();
        self.focus = if count == 0 {
            0
        } else {
            self.focus.min(count - 1)
        };
    }

    fn activate(&mut self, control: &Control) {
        match control {
            Control::Rerun => self.events.push(HealthEvent::Rerun),
            Control::FailedOnly => self.toggle_failed_only(),
            Control::Setting(link) => self.events.push(HealthEvent::OpenSetting(link.clone())),
            Control::ExportBundle => self.events.push(HealthEvent::ExportBundle),
            Control::CopySummary => self.events.push(HealthEvent::CopySummary),
            Control::Close => self.events.push(HealthEvent::Close),
        }
    }

    /// Tab / Shift-Tab walk controls, Enter or Space activates, Escape closes.
    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        let controls = self.controls();
        if controls.is_empty() {
            return false;
        }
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
                let index = self.focus.min(controls.len() - 1);
                self.activate(&controls[index]);
                true
            }
            "escape" | "esc" => {
                self.events.push(HealthEvent::Close);
                true
            }
            _ => false,
        }
    }
}

/// GPUI shell around [`HealthState`]. The host creates one view, focuses it,
/// feeds report/preview/state and drains [`HealthView::events`].
pub struct HealthView {
    state: HealthState,
    focus: FocusHandle,
}

impl Focusable for HealthView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl HealthView {
    pub fn new(cx: &mut Context<Self>) -> Self {
        Self {
            state: HealthState::new(),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &HealthState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut HealthState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<HealthEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }
}

impl Render for HealthView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let controls = self.state.controls();
        let focus = self.state.focus_index();
        let failed_only = self.state.failed_only();
        let badge = self.state.aggregate_status();
        let summary = self.state.summary_line();
        let suggestion = self.state.exit_suggestion();
        let checked = self.state.last_checked();
        let checks: Vec<(DisplayStatus, String, String, String)> = self
            .state
            .visible_checks()
            .into_iter()
            .map(|check| {
                (
                    DisplayStatus::from(check),
                    check.label.to_owned(),
                    clean(&check.message, MAX_ERROR_CHARS),
                    check.settings_link.to_owned(),
                )
            })
            .collect();
        let bundle_rows: Vec<(String, usize)> = self
            .state
            .bundle()
            .map(|preview| {
                preview
                    .entries
                    .iter()
                    .map(|entry| (entry.name.clone(), entry.size))
                    .collect()
            })
            .unwrap_or_default();
        let bundle_preview = self
            .state
            .bundle()
            .map(|preview| truncate(&preview.text, DIAG_PREVIEW_CHARS))
            .unwrap_or_default();
        let loading = self.state.is_loading();
        let error = self.state.error().map(ToOwned::to_owned);
        let has_bundle = self.state.bundle().is_some();
        let close_index = controls
            .iter()
            .position(|control| matches!(control, Control::Close))
            .unwrap_or(0);

        let mut body = div()
            .id("health-scroll")
            .flex_1()
            .overflow_y_scroll()
            .px(px(18.0))
            .py(px(8.0))
            .child(section("Summary"))
            .child(row("Status", format!("{} {}", badge.icon(), summary)))
            .child(row("Exit", suggestion))
            .child(row("Last checked", checked))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap(px(6.0))
                    .pt(px(6.0))
                    .child(control_button(
                        "health-rerun",
                        "Rerun checks".to_owned(),
                        controls.iter().position(|c| matches!(c, Control::Rerun)),
                        focus,
                        cx,
                        |state| state.activate(&Control::Rerun),
                    ))
                    .child(control_button(
                        "health-filter",
                        Control::FailedOnly.label(failed_only),
                        controls
                            .iter()
                            .position(|c| matches!(c, Control::FailedOnly)),
                        focus,
                        cx,
                        |state| state.toggle_failed_only(),
                    )),
            );

        if loading {
            body = body.child(
                div()
                    .pt(px(12.0))
                    .text_size(px(11.5))
                    .text_color(rgb(MUTED))
                    .child("Running health checks…"),
            );
        }
        if let Some(message) = &error {
            body = body.child(
                div()
                    .pt(px(12.0))
                    .text_size(px(11.5))
                    .text_color(rgb(0xff7079))
                    .child(message.clone()),
            );
        }

        body = body.child(section("Checks"));
        if !loading && error.is_none() && checks.is_empty() {
            body = body.child(
                div()
                    .text_size(px(11.5))
                    .text_color(rgb(MUTED))
                    .child("No checks to show. Rerun to collect a fresh report."),
            );
        }
        let setting_indices: Vec<usize> = controls
            .iter()
            .enumerate()
            .filter_map(|(index, control)| matches!(control, Control::Setting(_)).then_some(index))
            .collect();
        let mut next_setting = 0usize;
        for (status, name, message, link) in checks {
            let mut check_row = div()
                .py(px(4.0))
                .border_b_1()
                .border_color(rgb(0x262626))
                .flex()
                .gap(px(8.0))
                .child(
                    div()
                        .w(px(20.0))
                        .text_size(px(12.0))
                        .text_color(rgb(status.color()))
                        .child(status.icon().to_owned()),
                )
                .child(
                    div()
                        .flex_1()
                        .child(
                            div()
                                .text_size(px(11.5))
                                .font_weight(FontWeight::MEDIUM)
                                .child(format!("{} · {}", status.label(), name)),
                        )
                        .child(
                            div()
                                .text_size(px(10.5))
                                .text_color(rgb(0xd4d4d4))
                                .child(message),
                        ),
                );
            if !link.is_empty() {
                let index = setting_indices.get(next_setting).copied().unwrap_or(0);
                next_setting += 1;
                check_row = check_row.child(control_button(
                    ElementId::Name(format!("health-setting-{index}").into()),
                    format!("Open {link}"),
                    Some(index),
                    focus,
                    cx,
                    move |state| state.activate(&Control::Setting(link.clone())),
                ));
            }
            body = body.child(check_row);
        }

        body = body.child(section("Diagnostics bundle"));
        if has_bundle {
            for (name, size) in bundle_rows {
                body = body.child(
                    div()
                        .flex()
                        .justify_between()
                        .text_size(px(10.5))
                        .text_color(rgb(0xd4d4d4))
                        .child(name)
                        .child(format!("{size} B")),
                );
            }
            body = body.child(
                div()
                    .pt(px(4.0))
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child(truncate(&bundle_preview, DIAG_PREVIEW_CHARS)),
            );
        } else {
            body = body.child(
                div()
                    .text_size(px(11.0))
                    .text_color(rgb(MUTED))
                    .child("No diagnostics preview supplied."),
            );
        }
        let export_index = controls
            .iter()
            .position(|control| matches!(control, Control::ExportBundle));
        let copy_index = controls
            .iter()
            .position(|control| matches!(control, Control::CopySummary));
        body = body.child(
            div()
                .flex()
                .flex_wrap()
                .gap(px(6.0))
                .pt(px(6.0))
                .when_some(export_index, |this, index| {
                    this.child(control_button(
                        "health-export",
                        "Export bundle".to_owned(),
                        Some(index),
                        focus,
                        cx,
                        |state| state.activate(&Control::ExportBundle),
                    ))
                })
                .when_some(copy_index, |this, index| {
                    this.child(control_button(
                        "health-copy",
                        "Copy summary".to_owned(),
                        Some(index),
                        focus,
                        cx,
                        |state| state.activate(&Control::CopySummary),
                    ))
                }),
        );

        let card = div()
            .occlude()
            .w(px(600.0))
            .max_h(relative(0.88))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .font_family(FONT)
            .text_color(rgb(TEXT))
            .flex()
            .flex_col()
            .track_focus(&self.focus)
            .on_key_down(cx.listener(|this, event: &gpui::KeyDownEvent, _, cx| {
                if this.handle_key(&event.keystroke) {
                    cx.notify();
                }
            }))
            .child(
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
                            .child("Health & Diagnostics"),
                    )
                    .child(control_button(
                        "health-close",
                        "Close".to_owned(),
                        Some(close_index),
                        focus,
                        cx,
                        |state| state.activate(&Control::Close),
                    )),
            )
            .child(body)
            .child(
                div()
                    .px(px(18.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(10.0))
                    .text_color(rgb(MUTED))
                    .child("Tab to navigate · Enter to activate · Esc to close"),
            );

        div()
            .id("health-backdrop")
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

fn control_button(
    id: impl Into<ElementId>,
    label: String,
    index: Option<usize>,
    focus: usize,
    cx: &mut Context<HealthView>,
    on_click: impl Fn(&mut HealthState) + 'static,
) -> gpui::AnyElement {
    let focused = index.is_some_and(|index| index == focus);
    div()
        .id(id)
        .h(px(24.0))
        .px(px(9.0))
        .rounded_md()
        .bg(if focused {
            rgb(0x2e2e2e)
        } else {
            rgb(0x2a2a2a)
        })
        .border_1()
        .border_color(if focused { rgb(ACCENT) } else { rgb(BORDER) })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(10.5))
        .text_color(if focused {
            rgb(0xffffff)
        } else {
            rgb(0xd4d4d4)
        })
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x343434)).text_color(rgb(0xffffff)))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(&mut this.state);
            cx.notify();
        }))
        .into_any_element()
}

fn section(label: &'static str) -> gpui::AnyElement {
    div()
        .pt(px(14.0))
        .pb(px(4.0))
        .text_size(px(12.0))
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(rgb(ACCENT))
        .child(label)
        .into_any_element()
}

fn row(label: &'static str, value: String) -> gpui::AnyElement {
    div()
        .flex()
        .gap(px(8.0))
        .py(px(2.0))
        .text_size(px(11.5))
        .child(div().w(px(96.0)).text_color(rgb(MUTED)).child(label))
        .child(div().flex_1().text_color(rgb(0xd4d4d4)).child(value))
        .into_any_element()
}

fn clean(text: &str, max_chars: usize) -> String {
    let mut out: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .take(max_chars)
        .collect();
    if text.chars().count() > max_chars && max_chars > 0 {
        out.pop();
        out.push('…');
    }
    out
}

fn truncate(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let out: String = chars.by_ref().take(max_chars.saturating_sub(1)).collect();
    if chars.next().is_some() && max_chars > 1 {
        format!("{out}…")
    } else {
        out
    }
}

fn format_timestamp(time: SystemTime) -> String {
    let secs = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02} UTC",
        sod / 3600,
        (sod % 3600) / 60,
        sod % 60
    )
}

/// Days since 1970-01-01 -> UTC calendar date (Hinnant's civil_from_days).
fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = mp + if mp < 10 { 3 } else { -9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    (year, month, day)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics_bundle::PreviewEntry;
    use crate::health_check::HealthSummary;
    use std::time::Duration;

    fn check(
        status: Status,
        severity: Severity,
        name: &'static str,
        link: &'static str,
    ) -> CheckResult {
        CheckResult {
            id: name,
            label: name,
            status,
            severity,
            message: format!("{name} needs attention"),
            settings_link: link,
        }
    }

    fn report(checks: Vec<CheckResult>) -> HealthReport {
        let mut summary = HealthSummary::default();
        for result in &checks {
            match result.status {
                Status::Pass => summary.passed += 1,
                Status::Fail => {
                    summary.failed += 1;
                    match result.severity {
                        Severity::Error => summary.errors += 1,
                        Severity::Warning => summary.warnings += 1,
                        Severity::Info => {}
                    }
                }
                Status::Skip => summary.skipped += 1,
            }
        }
        HealthReport {
            checks,
            summary,
            elapsed: Duration::from_millis(250),
            checked_at: UNIX_EPOCH + Duration::from_secs(1_700_000_000),
        }
    }

    fn mixed_state() -> HealthState {
        let mut state = HealthState::new();
        state.set_report(report(vec![
            check(
                Status::Pass,
                Severity::Error,
                "ffmpeg",
                "Settings > Playback",
            ),
            check(
                Status::Fail,
                Severity::Error,
                "native",
                "Settings > Playback",
            ),
            check(
                Status::Fail,
                Severity::Warning,
                "yt-dlp",
                "Settings > YouTube",
            ),
            check(Status::Skip, Severity::Info, "rqbit", "Settings > Network"),
        ]));
        state.set_bundle(Some(BundlePreview {
            entries: vec![
                PreviewEntry {
                    name: "manifest.json".to_owned(),
                    size: 12,
                },
                PreviewEntry {
                    name: "nova.log.txt".to_owned(),
                    size: 34,
                },
            ],
            text: "===== manifest.json =====\n{\"format\":\"nova-diagnostics/1\"}\n".to_owned(),
        }));
        state
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    #[test]
    fn icons_separate_warnings_from_errors() {
        assert_eq!(
            DisplayStatus::from(&check(Status::Pass, Severity::Error, "p", "")),
            DisplayStatus::Pass
        );
        assert_eq!(
            DisplayStatus::from(&check(Status::Fail, Severity::Warning, "w", "")),
            DisplayStatus::Warn
        );
        assert_eq!(
            DisplayStatus::from(&check(Status::Fail, Severity::Error, "f", "")),
            DisplayStatus::Fail
        );
        assert_eq!(
            DisplayStatus::from(&check(Status::Skip, Severity::Info, "s", "")),
            DisplayStatus::Skip
        );
        for status in [
            DisplayStatus::Pass,
            DisplayStatus::Warn,
            DisplayStatus::Fail,
            DisplayStatus::Skip,
        ] {
            assert!(!status.icon().is_empty() && !status.label().is_empty());
        }
    }

    #[test]
    fn counts_aggregate_and_suggest_exit_code() {
        let state = mixed_state();
        assert_eq!(
            state.status_counts(),
            StatusCounts {
                pass: 1,
                warn: 1,
                fail: 1,
                skip: 1
            }
        );
        assert_eq!(state.status_counts().total(), 4);
        assert_eq!(state.aggregate_status(), DisplayStatus::Fail);
        assert_eq!(state.suggested_exit_code(), Some(2));
        assert!(state.exit_suggestion().contains("2"));
        assert!(state.summary_line().contains("1 passed"));

        let mut degraded = HealthState::new();
        degraded.set_report(report(vec![check(
            Status::Fail,
            Severity::Warning,
            "yt-dlp",
            "",
        )]));
        assert_eq!(degraded.aggregate_status(), DisplayStatus::Warn);
        assert_eq!(degraded.suggested_exit_code(), Some(1));
        assert!(degraded.exit_suggestion().contains("1"));
    }

    #[test]
    fn failed_only_filter_hides_passes_and_skips() {
        let mut state = mixed_state();
        assert_eq!(state.visible_checks().len(), 4);
        state.toggle_failed_only();
        assert!(state.failed_only());
        let shown = state.visible_checks();
        assert_eq!(shown.len(), 2);
        assert!(shown
            .iter()
            .all(|check| DisplayStatus::from(*check) != DisplayStatus::Pass
                && DisplayStatus::from(*check) != DisplayStatus::Skip));
        state.set_failed_only(false);
        assert_eq!(state.visible_checks().len(), 4);
    }

    #[test]
    fn actions_emit_the_matching_host_events() {
        let mut state = mixed_state();
        for control in state.controls() {
            state.activate(&control);
        }
        assert_eq!(
            state.events(),
            vec![
                HealthEvent::Rerun,
                HealthEvent::OpenSetting("Settings > Playback".to_owned()),
                HealthEvent::OpenSetting("Settings > Playback".to_owned()),
                HealthEvent::OpenSetting("Settings > YouTube".to_owned()),
                HealthEvent::OpenSetting("Settings > Network".to_owned()),
                HealthEvent::ExportBundle,
                HealthEvent::CopySummary,
                HealthEvent::Close,
            ]
        );
        assert!(state.events().is_empty());
    }

    #[test]
    fn keyboard_navigation_activates_and_closes() {
        let mut state = mixed_state();
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("enter")));
        assert_eq!(state.events(), vec![HealthEvent::Rerun]);
        assert!(state.handle_key(&key("tab")));
        assert_eq!(state.focus_index(), 1);
        assert!(state.handle_key(&key("enter")));
        assert!(state.failed_only());
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("escape")));
        assert!(state.events().contains(&HealthEvent::Close));
        assert!(!state.handle_key(&key("f5")));
    }

    #[test]
    fn loading_empty_and_error_states_are_safe() {
        let mut state = HealthState::new();
        assert!(state.is_loading());
        assert!(state.report().is_none());
        assert_eq!(state.status_counts(), StatusCounts::default());
        assert!(state.visible_checks().is_empty());
        assert_eq!(state.aggregate_status(), DisplayStatus::Skip);
        assert_eq!(state.suggested_exit_code(), None);
        assert_eq!(state.last_checked(), "Not checked yet");
        assert_eq!(state.controls(), vec![Control::Close]);
        assert!(state.handle_key(&key("enter")));
        assert_eq!(state.events(), vec![HealthEvent::Close]);

        state.set_report(report(Vec::new()));
        assert!(!state.is_loading());
        assert!(state.visible_checks().is_empty());
        assert_eq!(state.suggested_exit_code(), Some(0));
        assert_eq!(state.controls().len(), 5);
        assert!(state.copy_summary_text().contains("No checks to report"));

        state.set_error("bad\u{1b} thing\nwith control chars");
        assert_eq!(state.error(), Some("bad  thing with control chars"));
        assert!(state.report().is_none());
        assert_eq!(state.controls(), vec![Control::Rerun, Control::Close]);
        state.set_loading();
        assert!(state.is_loading());
    }

    #[test]
    fn copy_summary_includes_checks_bundle_and_timestamp() {
        let text = mixed_state().copy_summary_text();
        assert!(text.starts_with("Nova Player health report"));
        assert!(text.contains("FAIL"));
        assert!(text.contains("WARN"));
        assert!(text.contains("[FAIL] native: native needs attention"));
        assert!(text.contains("Settings > Playback"));
        assert!(text.contains("Exit suggestion: 2"));
        assert!(text.contains("2023-11-14 22:13:20 UTC"));
        assert!(text.contains("manifest.json — 12 B"));
        assert!(text.contains("nova.log.txt — 34 B"));
        assert!(!text.chars().any(char::is_control));
    }

    #[test]
    fn message_and_preview_truncation_bounds_text() {
        let long = "x".repeat(100);
        assert_eq!(clean(&long, 10).chars().count(), 10);
        assert!(clean(&long, 10).ends_with('…'));
        assert!(!clean("a\u{1b}b", 10).chars().any(char::is_control));
        assert!(truncate(&long, 8).ends_with('…'));
        assert_eq!(truncate("short", 8), "short");
        assert_eq!(format_timestamp(UNIX_EPOCH), "1970-01-01 00:00:00 UTC");
    }
}
