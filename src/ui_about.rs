//! Standalone GPUI About / Updates dialog.
//!
//! Presentation only: the host feeds an [`AboutInfo`], the current
//! [`crate::update_notification::UpdateState`], release notes and an optional
//! [`crate::diagnostics_bundle::BundlePreview`]. User actions are reported as
//! [`AboutEvent`]s for the host to apply. Nothing here performs HTTP,
//! downloads, installs, opens a browser or writes files.

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, rgba, ClickEvent, Context, ElementId, FocusHandle, Focusable,
    FontWeight, Keystroke, Render, Window,
};

use crate::diagnostics_bundle::{BundlePreview, EngineVersions};
use crate::tool_updates::{ToolUpdate, ToolUpdateStatus};
use crate::update_check::UpdatePlan;
use crate::update_notification::{sanitize_release_notes, UpdateState};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const FONT: &str = "Segoe UI";

/// Bound on the release-notes preview shown in the dialog.
pub const NOTES_PREVIEW_CHARS: usize = 320;
/// Bound on the diagnostics text preview shown in the dialog.
pub const DIAG_PREVIEW_CHARS: usize = 1600;

/// Project links. Defaults point at the public Nova Player repository; the
/// host may supply its own URLs. Opening a link is always a host action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AboutLinks {
    pub project: String,
    pub releases: String,
    pub issues: String,
}

impl Default for AboutLinks {
    fn default() -> Self {
        Self {
            project: "https://github.com/mheci/nova-player".to_owned(),
            releases: "https://github.com/mheci/nova-player/releases".to_owned(),
            issues: "https://github.com/mheci/nova-player/issues".to_owned(),
        }
    }
}

/// Static facts shown in the Application section. Engine versions are
/// caller-supplied; nothing here launches a tool to discover them.
#[derive(Debug, Clone)]
pub struct AboutInfo {
    pub app_name: String,
    pub version: String,
    pub build: String,
    pub engines: EngineVersions,
    pub license: String,
    pub credits: String,
    pub links: AboutLinks,
}

impl AboutInfo {
    pub fn new(version: impl Into<String>) -> Self {
        Self {
            app_name: "Nova Player".to_owned(),
            version: version.into(),
            build: if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
            .to_owned(),
            engines: EngineVersions::default(),
            license: "MIT".to_owned(),
            credits: "Built on mpv, FFmpeg and yt-dlp. Thanks to every contributor.".to_owned(),
            links: AboutLinks::default(),
        }
    }
}

/// Host-facing effects. Each variant is a request; the dialog never performs
/// the check, download, clipboard write, browser open or file export itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AboutEvent {
    /// Host: run a manual update check.
    CheckUpdates,
    /// Host: download and install the backend tools with newer upstream builds.
    UpdateTools,
    /// Host: download the offered Nova release.
    DownloadUpdate,
    /// Host: run the downloaded installer and restart.
    InstallUpdate,
    /// Host: open the validated release page for the offered update.
    OpenReleasePage,
    /// Host: persist the offered version as ignored.
    IgnoreVersion,
    /// Host: copy the assembled version info to the clipboard.
    CopyVersionInfo,
    /// Host: write the diagnostics bundle to a user-chosen destination.
    ExportDiagnostics,
    /// Host: open the supplied link (project / releases / issues).
    OpenLink(String),
    /// Host: dismiss this dialog.
    Close,
}

/// A focusable control in the dialog. Kept private: the view and tests drive
/// actions through [`AboutState::activate`], the host only sees [`AboutEvent`].
#[derive(Debug, Clone, PartialEq, Eq)]
enum Control {
    CheckUpdates,
    UpdateTools,
    DownloadUpdate,
    InstallUpdate,
    OpenReleasePage,
    IgnoreVersion,
    CopyVersionInfo,
    ExportDiagnostics,
    Link(&'static str, String),
    Close,
}

impl Control {
    fn label(&self) -> String {
        match self {
            Self::CheckUpdates => "Check for updates".to_owned(),
            Self::UpdateTools => "Update tools".to_owned(),
            Self::DownloadUpdate => "Download update".to_owned(),
            Self::InstallUpdate => "Install and restart".to_owned(),
            Self::OpenReleasePage => "View release".to_owned(),
            Self::IgnoreVersion => "Skip this version".to_owned(),
            Self::CopyVersionInfo => "Copy version info".to_owned(),
            Self::ExportDiagnostics => "Export diagnostics".to_owned(),
            Self::Link(label, _) => (*label).to_owned(),
            Self::Close => "Close".to_owned(),
        }
    }
}

/// UI-free dialog state. Holds caller-supplied facts, the host-fed update
/// state, bounded previews, keyboard focus and outgoing events.
#[derive(Debug)]
pub struct AboutState {
    info: AboutInfo,
    update: UpdateState,
    tool_updates: Vec<ToolUpdate>,
    tool_status: Option<String>,
    notes: String,
    diagnostics: Option<BundlePreview>,
    focus: usize,
    events: Vec<AboutEvent>,
}

impl AboutState {
    pub fn new(info: AboutInfo) -> Self {
        Self {
            info,
            update: UpdateState::Idle,
            tool_updates: Vec::new(),
            tool_status: None,
            notes: String::new(),
            diagnostics: None,
            focus: 0,
            events: Vec::new(),
        }
    }

    pub fn info(&self) -> &AboutInfo {
        &self.info
    }

    pub fn update(&self) -> &UpdateState {
        &self.update
    }

    /// Host feeds the notifier's current update state.
    pub fn set_update(&mut self, state: UpdateState) {
        self.update = state;
        self.clamp_focus();
    }

    /// Host-fed installed tool versions; no process is launched here.
    pub fn set_engines(&mut self, engines: crate::diagnostics_bundle::EngineVersions) {
        self.info.engines = engines;
    }

    /// Host-fed tool update report. Only the summary crosses into the view.
    pub fn set_tool_updates(&mut self, updates: Vec<ToolUpdate>) {
        self.tool_updates = updates;
        self.clamp_focus();
    }

    /// Host-fed progress or result line for the tool installer.
    pub fn set_tool_status(&mut self, status: Option<String>) {
        self.tool_status = status;
    }

    pub fn tool_status(&self) -> Option<&str> {
        self.tool_status.as_deref()
    }

    /// Report summary for one tool, or the plain installed version.
    pub fn tool_value(&self, label: &str, installed: Option<&str>) -> String {
        self.tool_updates
            .iter()
            .find(|tool| tool.label == label)
            .map(ToolUpdate::summary)
            .unwrap_or_else(|| engine_version(installed))
    }

    /// Tools Nova can replace itself; mpv is offered as a release-page link.
    pub fn installable_tool_updates(&self) -> usize {
        self.tool_updates
            .iter()
            .filter(|tool| {
                tool.status == ToolUpdateStatus::UpdateAvailable
                    && matches!(
                        tool.tool,
                        crate::health_check::Tool::YtDlp
                            | crate::health_check::Tool::Rqbit
                            | crate::health_check::Tool::Ffmpeg
                    )
            })
            .count()
    }

    /// Host feeds release notes; they are sanitized and preview-bounded here.
    pub fn set_release_notes(&mut self, notes: &str) {
        self.notes = preview(notes, NOTES_PREVIEW_CHARS);
    }

    pub fn release_notes_preview(&self) -> &str {
        &self.notes
    }

    /// Host supplies an already-redacted bundle preview. Nothing is written.
    pub fn set_diagnostics(&mut self, preview: Option<BundlePreview>) {
        self.diagnostics = preview;
        self.clamp_focus();
    }

    pub fn diagnostics(&self) -> Option<&BundlePreview> {
        self.diagnostics.as_ref()
    }

    pub fn events(&mut self) -> Vec<AboutEvent> {
        std::mem::take(&mut self.events)
    }

    pub fn focus_index(&self) -> usize {
        self.focus
    }

    fn plan(&self) -> Option<&UpdatePlan> {
        match &self.update {
            UpdateState::DownloadingMetadata { plan, .. }
            | UpdateState::Downloading { plan }
            | UpdateState::Available { plan }
            | UpdateState::ReadyToInstall { plan } => Some(plan),
            _ => None,
        }
    }

    /// Installed version: prefer the checked plan, fall back to build facts.
    pub fn current_version(&self) -> String {
        self.plan()
            .map(|plan| plan.current.to_string())
            .unwrap_or_else(|| self.info.version.clone())
    }

    /// Newest version found, present only while an update is being offered.
    pub fn latest_version(&self) -> Option<String> {
        self.plan().map(|plan| plan.latest.to_string())
    }

    /// One-line status derived entirely from the host-fed update state.
    pub fn status(&self) -> String {
        match &self.update {
            UpdateState::Idle => "Update status unknown — check for a newer release.".to_owned(),
            UpdateState::Checking { .. } => "Checking for updates…".to_owned(),
            UpdateState::DownloadingMetadata { plan, .. } => {
                format!("Preparing release details for {}.", plan.latest)
            }
            UpdateState::Downloading { plan } => {
                format!("Downloading Nova Player {}.", plan.latest)
            }
            UpdateState::Available { plan } => format!(
                "Version {} is available (current {}).",
                plan.latest, plan.current
            ),
            UpdateState::ReadyToInstall { plan } => {
                format!("Version {} is ready; restart to apply it.", plan.latest)
            }
            UpdateState::UpToDate => "You are running the latest version.".to_owned(),
            UpdateState::Error { error } => format!("Update check failed: {error}."),
        }
    }

    /// Interactive controls, in tab order. Update-specific actions appear
    /// only while a plan is available.
    fn controls(&self) -> Vec<Control> {
        let mut controls = vec![Control::CheckUpdates];
        if self.installable_tool_updates() > 0 {
            controls.push(Control::UpdateTools);
        }
        match &self.update {
            UpdateState::Available { .. } => controls.push(Control::DownloadUpdate),
            // The Wayland host stages and swaps the tarball itself; only the
            // Windows installer needs an explicit install step.
            UpdateState::ReadyToInstall { .. } if cfg!(windows) => {
                controls.push(Control::InstallUpdate)
            }
            _ => {}
        }
        if self.plan().is_some() {
            controls.push(Control::OpenReleasePage);
            controls.push(Control::IgnoreVersion);
        }
        controls.push(Control::CopyVersionInfo);
        controls.push(Control::ExportDiagnostics);
        controls.push(Control::Link("Project", self.info.links.project.clone()));
        controls.push(Control::Link("Releases", self.info.links.releases.clone()));
        controls.push(Control::Link("Issues", self.info.links.issues.clone()));
        controls.push(Control::Close);
        controls
    }

    fn clamp_focus(&mut self) {
        let count = self.controls().len();
        self.focus = if count == 0 {
            0
        } else {
            self.focus.min(count - 1)
        };
    }

    /// Queue the host effect for one control.
    fn activate(&mut self, control: &Control) {
        let event = match control {
            Control::CheckUpdates => AboutEvent::CheckUpdates,
            Control::UpdateTools => AboutEvent::UpdateTools,
            Control::DownloadUpdate => AboutEvent::DownloadUpdate,
            Control::InstallUpdate => AboutEvent::InstallUpdate,
            Control::OpenReleasePage => AboutEvent::OpenReleasePage,
            Control::IgnoreVersion => AboutEvent::IgnoreVersion,
            Control::CopyVersionInfo => AboutEvent::CopyVersionInfo,
            Control::ExportDiagnostics => AboutEvent::ExportDiagnostics,
            Control::Link(_, url) => AboutEvent::OpenLink(url.clone()),
            Control::Close => AboutEvent::Close,
        };
        self.events.push(event);
    }

    /// Tab / Shift-Tab walk the controls, Enter or Space activates the focused
    /// one, Escape closes. Other keys bubble to the host.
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
                self.events.push(AboutEvent::Close);
                true
            }
            _ => false,
        }
    }
}

/// GPUI shell around [`AboutState`]. The host creates one view, focuses it,
/// feeds facts/state/previews and drains [`AboutView::events`].
pub struct AboutView {
    state: AboutState,
    focus: FocusHandle,
}

impl Focusable for AboutView {
    fn focus_handle(&self, _: &gpui::App) -> FocusHandle {
        self.focus.clone()
    }
}

impl AboutView {
    pub fn new(cx: &mut Context<Self>, info: AboutInfo) -> Self {
        Self {
            state: AboutState::new(info),
            focus: cx.focus_handle(),
        }
    }

    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    pub fn state(&self) -> &AboutState {
        &self.state
    }

    pub fn state_mut(&mut self) -> &mut AboutState {
        &mut self.state
    }

    pub fn events(&mut self) -> Vec<AboutEvent> {
        self.state.events()
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        self.state.handle_key(keystroke)
    }

    fn control_button(
        &self,
        control: &Control,
        index: usize,
        focus: usize,
        cx: &mut Context<Self>,
    ) -> gpui::AnyElement {
        let control = control.clone();
        action_button(
            format!("about-control-{index}"),
            control.label(),
            index == focus,
            cx,
            move |this| this.state.activate(&control),
        )
    }
}

impl Render for AboutView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let controls = self.state.controls();
        let focus = self.state.focus_index();
        let close_index = controls
            .iter()
            .position(|control| matches!(control, Control::Close))
            .unwrap_or(0);

        let mut body = div()
            .id("about-scroll")
            .flex_1()
            .overflow_y_scroll()
            .px(px(18.0))
            .py(px(8.0))
            .child(section("Application"))
            .child(row("Name", self.state.info().app_name.clone()))
            .child(row("Version", self.state.current_version()))
            .child(row("Build", self.state.info().build.clone()))
            .child(row(
                "mpv",
                self.state
                    .tool_value("mpv", self.state.info().engines.mpv.as_deref()),
            ))
            .child(row(
                "FFmpeg",
                self.state
                    .tool_value("FFmpeg", self.state.info().engines.ffmpeg.as_deref()),
            ))
            .child(row(
                "yt-dlp",
                self.state
                    .tool_value("yt-dlp", self.state.info().engines.yt_dlp.as_deref()),
            ))
            .child(row(
                "rqbit",
                self.state
                    .tool_value("rqbit", self.state.info().engines.rqbit.as_deref()),
            ))
            .child(row("License", self.state.info().license.clone()))
            .child(row("Credits", self.state.info().credits.clone()))
            .child(section("Links"));

        for (index, control) in controls.iter().enumerate() {
            if let Control::Link(label, url) = control {
                body = body.child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .py(px(2.0))
                        .child(
                            div()
                                .w(px(96.0))
                                .text_size(px(11.5))
                                .text_color(rgb(MUTED))
                                .child((*label).to_owned()),
                        )
                        .child(
                            div()
                                .flex_1()
                                .text_size(px(10.5))
                                .text_color(rgb(0xc8c8cf))
                                .child(url.clone()),
                        )
                        .child(self.control_button(control, index, focus, cx)),
                );
            }
        }

        body = body
            .child(section("Updates"))
            .child(row("Status", self.state.status()))
            .child(row("Installed", self.state.current_version()))
            .when_some(self.state.latest_version(), |this, latest| {
                this.child(row("Latest", latest))
            })
            .when_some(
                self.state.tool_status().map(str::to_owned),
                |this, status| this.child(row("Tools", status)),
            );
        if !self.state.release_notes_preview().is_empty() {
            body = body.child(
                div()
                    .text_size(px(10.5))
                    .text_color(rgb(0xc8c8cf))
                    .child(self.state.release_notes_preview().to_owned()),
            );
        }
        let mut update_row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(6.0))
            .pt(px(4.0));
        for (index, control) in controls.iter().enumerate() {
            if matches!(
                control,
                Control::CheckUpdates
                    | Control::UpdateTools
                    | Control::DownloadUpdate
                    | Control::InstallUpdate
                    | Control::OpenReleasePage
                    | Control::IgnoreVersion
                    | Control::CopyVersionInfo
            ) {
                update_row = update_row.child(self.control_button(control, index, focus, cx));
            }
        }
        body = body.child(update_row);

        body = body.child(section("Diagnostics"));
        match self.state.diagnostics() {
            Some(preview) => {
                body = body
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child(format!(
                                "{} files, {} bytes (redacted preview)",
                                preview.entries.len(),
                                preview.text.len()
                            )),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(0xc8c8cf))
                            .child(truncate(&preview.text, DIAG_PREVIEW_CHARS)),
                    );
            }
            None => {
                body = body.child(
                    div()
                        .text_size(px(10.5))
                        .text_color(rgb(MUTED))
                        .child("No diagnostics preview supplied."),
                );
            }
        }
        for (index, control) in controls.iter().enumerate() {
            if matches!(control, Control::ExportDiagnostics) {
                body = body.child(
                    div()
                        .pt(px(6.0))
                        .child(self.control_button(control, index, focus, cx)),
                );
            }
        }

        let card = div()
            .occlude()
            .w(px(560.0))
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
                            .child(format!("About {}", self.state.info().app_name)),
                    )
                    .child(self.control_button(&controls[close_index], close_index, focus, cx)),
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
            .id("about-backdrop")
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

fn action_button(
    id: String,
    label: String,
    focused: bool,
    cx: &mut Context<AboutView>,
    on_click: impl Fn(&mut AboutView) + 'static,
) -> gpui::AnyElement {
    div()
        .id(ElementId::Name(id.into()))
        .h(px(24.0))
        .px(px(9.0))
        .rounded_md()
        .bg(if focused {
            rgb(0x232a3a)
        } else {
            rgb(0x24242b)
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
            rgb(0xc6c6cf)
        })
        .cursor_pointer()
        .hover(|style| style.bg(rgb(0x2d2d37)).text_color(rgb(0xffffff)))
        .child(label)
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            on_click(this);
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
        .child(div().flex_1().text_color(rgb(0xc8c8cf)).child(value))
        .into_any_element()
}

fn engine_version(version: Option<&str>) -> String {
    version
        .filter(|value| !value.is_empty())
        .map_or_else(|| "not supplied".to_owned(), str::to_owned)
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

fn preview(text: &str, max_chars: usize) -> String {
    truncate(&sanitize_release_notes(text), max_chars)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::diagnostics_bundle::PreviewEntry;
    use crate::update_check::{UpdateError, Version};

    fn info() -> AboutInfo {
        AboutInfo::new("0.2.0")
    }

    fn plan(version: &str) -> UpdatePlan {
        UpdatePlan {
            current: Version::parse("0.2.0").unwrap(),
            latest: Version::parse(version).unwrap(),
            update_available: true,
            tag: format!("v{version}"),
            release_page: "https://github.com/mheci/nova-player/releases/tag/v0.3.0".into(),
            asset: None,
            checksums_url: None,
        }
    }

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn diagnostic_preview() -> BundlePreview {
        BundlePreview {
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
        }
    }

    #[test]
    fn version_display_prefers_plan_and_falls_back_to_build() {
        let mut state = AboutState::new(info());
        assert_eq!(state.current_version(), "0.2.0");
        assert_eq!(state.latest_version(), None);

        state.set_update(UpdateState::Available {
            plan: plan("0.3.0"),
        });
        assert_eq!(state.current_version(), "0.2.0");
        assert_eq!(state.latest_version(), Some("0.3.0".to_owned()));
    }

    #[test]
    fn engine_versions_are_rendered_as_supplied_or_placeholder() {
        let mut info = info();
        info.engines.mpv = Some("0.39.0".to_owned());
        info.engines.yt_dlp = Some("2026.01.01".to_owned());
        let state = AboutState::new(info);
        assert_eq!(
            engine_version(state.info().engines.mpv.as_deref()),
            "0.39.0"
        );
        assert_eq!(
            engine_version(state.info().engines.ffmpeg.as_deref()),
            "not supplied"
        );
        assert_eq!(
            engine_version(state.info().engines.yt_dlp.as_deref()),
            "2026.01.01"
        );
        assert_eq!(engine_version(Some("")), "not supplied");
    }

    #[test]
    fn tool_updates_offer_an_install_control() {
        use crate::health_check::Tool;
        use crate::tool_updates::{ToolUpdate, ToolUpdateStatus};

        let mut state = AboutState::new(info());
        assert!(!state.controls().contains(&Control::UpdateTools));
        state.set_tool_updates(vec![
            ToolUpdate {
                tool: Tool::YtDlp,
                label: "yt-dlp",
                installed: Some("2026.11.23".into()),
                latest: Some("2026.12.01".into()),
                status: ToolUpdateStatus::UpdateAvailable,
            },
            ToolUpdate {
                tool: Tool::Mpv,
                label: "mpv",
                installed: Some("0.42".into()),
                latest: Some("20261201".into()),
                status: ToolUpdateStatus::UpdateAvailable,
            },
        ]);
        assert_eq!(state.installable_tool_updates(), 1);
        assert!(state.controls().contains(&Control::UpdateTools));
        assert_eq!(
            state.tool_value("yt-dlp", None),
            "yt-dlp 2026.11.23 -> 2026.12.01"
        );
        state.activate(&Control::UpdateTools);
        assert_eq!(state.events(), vec![AboutEvent::UpdateTools]);
    }

    #[test]
    fn actions_emit_the_matching_host_events() {
        let mut state = AboutState::new(info());
        state.set_update(UpdateState::Available {
            plan: plan("0.3.0"),
        });
        let controls = state.controls();
        assert!(controls.contains(&Control::CheckUpdates));
        assert!(controls.contains(&Control::OpenReleasePage));
        assert!(controls.contains(&Control::IgnoreVersion));

        for control in &controls {
            state.activate(control);
        }
        assert_eq!(
            state.events(),
            vec![
                AboutEvent::CheckUpdates,
                AboutEvent::DownloadUpdate,
                AboutEvent::OpenReleasePage,
                AboutEvent::IgnoreVersion,
                AboutEvent::CopyVersionInfo,
                AboutEvent::ExportDiagnostics,
                AboutEvent::OpenLink("https://github.com/mheci/nova-player".to_owned()),
                AboutEvent::OpenLink("https://github.com/mheci/nova-player/releases".to_owned()),
                AboutEvent::OpenLink("https://github.com/mheci/nova-player/issues".to_owned()),
                AboutEvent::Close,
            ]
        );
        assert!(state.events().is_empty());
    }

    #[test]
    fn update_only_actions_are_hidden_without_a_plan() {
        let state = AboutState::new(info());
        assert!(!state.controls().contains(&Control::OpenReleasePage));
        assert!(!state.controls().contains(&Control::IgnoreVersion));
        assert!(state.controls().contains(&Control::CheckUpdates));
        assert!(state.controls().contains(&Control::ExportDiagnostics));
    }

    #[test]
    fn status_tracks_the_update_state() {
        let mut state = AboutState::new(info());
        assert!(state.status().contains("unknown"));
        state.set_update(UpdateState::Checking { token: 1 });
        assert!(state.status().contains("Checking"));
        state.set_update(UpdateState::UpToDate);
        assert!(state.status().contains("latest"));
        state.set_update(UpdateState::Error {
            error: UpdateError::Http,
        });
        assert!(state.status().contains("failed"));
        state.set_update(UpdateState::Available {
            plan: plan("0.3.0"),
        });
        assert!(state.status().contains("0.3.0"));
        state.set_update(UpdateState::ReadyToInstall {
            plan: plan("0.3.0"),
        });
        assert!(state.status().contains("ready"));
    }

    #[test]
    fn diagnostics_preview_holds_entries_and_text() {
        let mut state = AboutState::new(info());
        assert!(state.diagnostics().is_none());
        state.set_diagnostics(Some(diagnostic_preview()));
        let preview = state.diagnostics().unwrap();
        assert_eq!(preview.entries.len(), 2);
        assert_eq!(preview.entries[0].name, "manifest.json");
        assert!(preview.text.contains("nova-diagnostics/1"));
        assert!(truncate(&preview.text, 16).ends_with('…'));

        state.set_diagnostics(None);
        assert!(state.diagnostics().is_none());
    }

    #[test]
    fn release_notes_are_plain_and_bounded() {
        let mut state = AboutState::new(info());
        state.set_release_notes(&format!(
            "<script>alert(1)</script>\n# Note\u{1b} **bold**\n{}",
            "x".repeat(NOTES_PREVIEW_CHARS * 3)
        ));
        let notes = state.release_notes_preview();
        assert!(notes.chars().count() <= NOTES_PREVIEW_CHARS);
        assert!(notes.ends_with('…'));
        assert!(notes.contains("alert(1)"));
        assert!(!notes.contains('<'));
        assert!(!notes.chars().any(char::is_control));
    }

    #[test]
    fn keyboard_navigation_activates_and_closes() {
        let mut state = AboutState::new(info());
        assert!(state.handle_key(&key("tab")));
        assert_eq!(state.focus_index(), 1);
        assert!(state.handle_key(&key("shift-tab")));
        assert_eq!(state.focus_index(), 0);
        assert!(state.handle_key(&key("enter")));
        assert_eq!(state.events(), vec![AboutEvent::CheckUpdates]);
        assert!(state.handle_key(&key("escape")));
        assert_eq!(state.events(), vec![AboutEvent::Close]);
        assert!(!state.handle_key(&key("f5")));

        let count = state.controls().len();
        for _ in 0..count {
            assert!(state.handle_key(&key("tab")));
        }
        assert_eq!(state.focus_index(), 0);
    }

    #[test]
    fn focus_is_clamped_when_controls_shrink() {
        let mut state = AboutState::new(info());
        state.set_update(UpdateState::Available {
            plan: plan("0.3.0"),
        });
        let count = state.controls().len();
        while state.focus_index() < count - 1 {
            assert!(state.handle_key(&key("tab")));
        }
        assert_eq!(state.focus_index(), count - 1);
        state.set_update(UpdateState::UpToDate);
        assert_eq!(state.focus_index(), state.controls().len() - 1);
    }
}
