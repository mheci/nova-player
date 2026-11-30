//! Host-driven GPUI UPnP ContentDirectory browser panel.
//!
//! The view owns presentation, navigation state, selection, breadcrumbs and
//! queued [`UpnpBrowserEvent`]s. Discovery, description fetch and SOAP browsing
//! happen in the host: it feeds devices from [`DiscoveredDevice`] with
//! [`UpnpBrowserView::set_devices`] and results by [`RequestId`] with
//! [`UpnpBrowserView::description_loaded`], [`UpnpBrowserView::entries_loaded`]
//! or [`UpnpBrowserView::load_failed`]. No network or SOAP call is made here.
//! Labels are sanitized and URLs are redacted; errors are static messages the
//! host gets from `net_upnp`, `net_upnp_fetch` or `net_upnp_browse`.

use std::collections::HashSet;
use std::fmt;

use gpui::prelude::*;
use gpui::{
    div, px, relative, rgb, ClickEvent, Context, ElementId, FontWeight, Keystroke, Render, Window,
};

use crate::net_upnp::{self, DeviceDescription, DiscoveredDevice};
use crate::net_upnp_browse::{BrowsePage, EntryKind, MediaEntry, ROOT_ID};

const SURFACE: u32 = 0x151518;
const BORDER: u32 = 0x2a2a32;
const TEXT: u32 = 0xe8e8ec;
const MUTED: u32 = 0x8b8b95;
const ACCENT: u32 = 0x7aa2ff;
const ERROR: u32 = 0xff9aa2;
const SELECTED: u32 = 0x232a3a;

const MAX_DEVICES: usize = 64;
const MAX_LABEL: usize = 96;
const ICON_FOLDER: &str = "\u{e8b7}";
const ICON_MEDIA: &str = "\u{e714}";
const ICON_ART: &str = "\u{e91b}";

/// Correlation token for one host request. Stale or duplicate responses are
/// ignored by the feed methods.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(u64);

impl RequestId {
    pub fn get(self) -> u64 {
        self.0
    }
}

/// Work the host must perform. Playback URLs and labels are owned strings; the
/// `Debug` implementation redacts the URL so an event can reach a log safely.
#[derive(Clone, PartialEq, Eq)]
pub enum UpnpBrowserEvent {
    /// The user selected this device (its UDN).
    SelectDevice(String),
    /// Fetch the description of this device.
    FetchDescription { udn: String, request_id: RequestId },
    /// Read one ContentDirectory page.
    Browse {
        object_id: String,
        start: u32,
        request_id: RequestId,
    },
    /// The user entered this container.
    Enter {
        object_id: String,
        request_id: RequestId,
    },
    /// Move to the parent container.
    GoUp { request_id: RequestId },
    /// Reload the current list or re-run discovery.
    Refresh { request_id: RequestId },
    /// Play this media URL.
    Play(String),
    /// Dismiss the panel.
    Close,
}

impl fmt::Debug for UpnpBrowserEvent {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SelectDevice(udn) => f
                .debug_tuple("SelectDevice")
                .field(&safe_label(udn, MAX_LABEL))
                .finish(),
            Self::FetchDescription { udn, request_id } => f
                .debug_struct("FetchDescription")
                .field("udn", &safe_label(udn, MAX_LABEL))
                .field("request_id", request_id)
                .finish(),
            Self::Browse {
                object_id,
                start,
                request_id,
            } => f
                .debug_struct("Browse")
                .field("object_id", &safe_label(object_id, MAX_LABEL))
                .field("start", start)
                .field("request_id", request_id)
                .finish(),
            Self::Enter {
                object_id,
                request_id,
            } => f
                .debug_struct("Enter")
                .field("object_id", &safe_label(object_id, MAX_LABEL))
                .field("request_id", request_id)
                .finish(),
            Self::GoUp { request_id } => f
                .debug_struct("GoUp")
                .field("request_id", request_id)
                .finish(),
            Self::Refresh { request_id } => f
                .debug_struct("Refresh")
                .field("request_id", request_id)
                .finish(),
            Self::Play(_) => f.write_str("Play(<url>)"),
            Self::Close => f.write_str("Close"),
        }
    }
}

/// A safe, display-only device row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeviceRow {
    pub udn: String,
    pub label: String,
    pub device_type: String,
    pub location_display: String,
}

/// A safe, display-only ContentDirectory row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryRow {
    pub id: String,
    pub title: String,
    pub class: String,
    pub kind: EntryKind,
    pub duration: Option<String>,
    pub size: Option<String>,
    pub artwork: bool,
}

#[derive(Clone, PartialEq, Eq)]
struct Device {
    row: DeviceRow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Devices,
    Browse,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum PendingKind {
    Discovery,
    Description { udn: String },
    Browse { object_id: String },
}

/// How a successful browse changes the breadcrumb path.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Commit {
    Root,
    Enter { id: String, title: String },
    Up,
    Append,
    None,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Pending {
    id: RequestId,
    kind: PendingKind,
    commit: Commit,
}

/// State for one browsing session. Nothing here holds a network client.
pub struct UpnpBrowserView {
    mode: Mode,
    devices: Vec<Device>,
    device_cursor: Option<usize>,
    selected_udn: Option<String>,
    path: Vec<String>,
    path_titles: Vec<String>,
    entries: Vec<MediaEntry>,
    cursor: Option<usize>,
    total_matches: u32,
    loading: bool,
    error: Option<&'static str>,
    pending: Option<Pending>,
    next_id: u64,
    events: Vec<UpnpBrowserEvent>,
}

impl Default for UpnpBrowserView {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for UpnpBrowserView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Raw entry URLs and device LOCATIONs are deliberately omitted.
        f.debug_struct("UpnpBrowserView")
            .field("mode", &self.mode)
            .field("devices", &self.devices.len())
            .field("path", &self.path_titles)
            .field("entries", &self.entries.len())
            .field("cursor", &self.cursor)
            .field("loading", &self.loading)
            .field("error", &self.error)
            .finish_non_exhaustive()
    }
}

impl UpnpBrowserView {
    pub fn new() -> Self {
        Self {
            mode: Mode::Devices,
            devices: Vec::new(),
            device_cursor: None,
            selected_udn: None,
            path: Vec::new(),
            path_titles: Vec::new(),
            entries: Vec::new(),
            cursor: None,
            total_matches: 0,
            loading: false,
            error: None,
            pending: None,
            next_id: 0,
            events: Vec::new(),
        }
    }

    // -- Queries --

    pub fn is_browsing(&self) -> bool {
        self.mode == Mode::Browse
    }

    pub fn device_rows(&self) -> Vec<DeviceRow> {
        self.devices
            .iter()
            .map(|device| device.row.clone())
            .collect()
    }

    pub fn selected_device(&self) -> Option<DeviceRow> {
        self.device_cursor
            .and_then(|index| self.devices.get(index))
            .map(|device| device.row.clone())
    }

    pub fn selected_udn(&self) -> Option<&str> {
        self.selected_udn.as_deref()
    }

    pub fn entry_rows(&self) -> Vec<EntryRow> {
        self.entries.iter().map(entry_row).collect()
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    pub fn selected(&self) -> Option<EntryRow> {
        self.cursor
            .and_then(|index| self.entries.get(index))
            .map(entry_row)
    }

    /// Breadcrumb as `(object id, display label)` pairs, root first.
    pub fn breadcrumb(&self) -> Vec<(String, String)> {
        self.path
            .iter()
            .zip(self.path_titles.iter())
            .map(|(id, title)| (id.clone(), title.clone()))
            .collect()
    }

    pub fn loading(&self) -> bool {
        self.loading
    }

    pub fn error(&self) -> Option<&'static str> {
        self.error
    }

    pub fn error_text(&self) -> Option<String> {
        self.error.map(str::to_owned)
    }

    pub fn status_text(&self) -> String {
        if self.loading {
            return if self.mode == Mode::Browse {
                "Reading folder…".to_owned()
            } else {
                "Discovering devices…".to_owned()
            };
        }
        if self.error.is_some() {
            return "Cannot browse this device".to_owned();
        }
        match self.mode {
            Mode::Devices => format!("{} devices", self.devices.len()),
            Mode::Browse => format!("{} items", self.entries.len()),
        }
    }

    /// The id the host should echo with a result, if a request is in flight.
    pub fn pending_id(&self) -> Option<RequestId> {
        self.pending.as_ref().map(|pending| pending.id)
    }

    pub fn events(&mut self) -> Vec<UpnpBrowserEvent> {
        std::mem::take(&mut self.events)
    }

    // -- Host feeds. Results are accepted only for the in-flight request. --

    /// Replace the discovered device list with safe rows. Discovery is the
    /// host's work. Returns the number of retained devices.
    pub fn set_devices(&mut self, devices: Vec<DiscoveredDevice>) -> usize {
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        for device in devices {
            if net_upnp::validate_location(&device.location).is_err() {
                continue;
            }
            let udn = udn_from_usn(&device.usn);
            if udn.is_empty() || !seen.insert(udn.clone()) {
                continue;
            }
            rows.push(Device {
                row: DeviceRow {
                    location_display: redacted_location(&device.location),
                    label: safe_label(&udn, MAX_LABEL),
                    device_type: safe_label(&device.search_target, MAX_LABEL),
                    udn,
                },
            });
            if rows.len() >= MAX_DEVICES {
                break;
            }
        }
        self.devices = rows;
        self.mode = Mode::Devices;
        self.device_cursor = (!self.devices.is_empty()).then_some(0);
        self.selected_udn = None;
        self.path.clear();
        self.path_titles.clear();
        self.entries.clear();
        self.cursor = None;
        self.total_matches = 0;
        self.loading = false;
        self.error = None;
        self.pending = None;
        self.devices.len()
    }

    /// Accept a description fetch. The row is enriched and browsing starts at
    /// the ContentDirectory root.
    pub fn description_loaded(&mut self, id: RequestId, description: &DeviceDescription) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if pending.id != id {
            self.pending = Some(pending);
            return false;
        }
        let Some(udn) = (match &pending.kind {
            PendingKind::Description { udn } => Some(udn.clone()),
            _ => None,
        }) else {
            self.pending = Some(pending);
            return false;
        };
        if let Some(device) = self.devices.iter_mut().find(|device| device.row.udn == udn) {
            let new_udn = safe_label(&description.udn, MAX_LABEL);
            device.row.label = safe_label(&description.friendly_name, MAX_LABEL);
            device.row.device_type = safe_label(&description.device_type, MAX_LABEL);
            device.row.udn = new_udn.clone();
            self.selected_udn = Some(new_udn);
        }
        self.loading = false;
        self.error = None;
        self.browse_root();
        true
    }

    /// Accept one browsed page. `object_id` must match the in-flight request.
    pub fn entries_loaded(&mut self, id: RequestId, object_id: &str, page: BrowsePage) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if pending.id != id
            || !matches!(&pending.kind, PendingKind::Browse { object_id: target } if target == object_id)
        {
            self.pending = Some(pending);
            return false;
        }
        let append = pending.commit == Commit::Append;
        match pending.commit {
            Commit::Root => {
                self.path = vec![ROOT_ID.to_owned()];
                self.path_titles = vec!["Root".to_owned()];
            }
            Commit::Enter { id, title } => {
                self.path.push(id);
                self.path_titles.push(title);
            }
            Commit::Up => {
                self.path.pop();
                self.path_titles.pop();
            }
            Commit::Append | Commit::None => {}
        }
        if append {
            self.entries.extend(page.entries);
        } else {
            self.entries = page.entries;
        }
        self.cursor = (!self.entries.is_empty()).then_some(0);
        self.total_matches = page.total_matches;
        self.loading = false;
        self.error = None;
        true
    }

    /// Record a failed request. The message must be a static, safe string from
    /// the underlying `net_upnp` error type, never raw device text.
    pub fn load_failed(&mut self, id: RequestId, message: &'static str) -> bool {
        let Some(pending) = self.pending.take() else {
            return false;
        };
        if pending.id != id {
            self.pending = Some(pending);
            return false;
        }
        self.loading = false;
        self.error = Some(message);
        true
    }

    // -- Actions. Each work action emits exactly one host event. --

    fn take_id(&mut self) -> RequestId {
        self.next_id = self.next_id.wrapping_add(1);
        RequestId(self.next_id)
    }

    fn request(
        &mut self,
        kind: PendingKind,
        commit: Commit,
        event: impl FnOnce(RequestId) -> UpnpBrowserEvent,
    ) -> RequestId {
        let id = self.take_id();
        self.pending = Some(Pending { id, kind, commit });
        self.loading = true;
        self.error = None;
        self.events.push(event(id));
        id
    }

    fn browse_root(&mut self) {
        self.mode = Mode::Browse;
        self.path.clear();
        self.path_titles.clear();
        self.entries.clear();
        self.cursor = None;
        self.total_matches = 0;
        self.request(
            PendingKind::Browse {
                object_id: ROOT_ID.to_owned(),
            },
            Commit::Root,
            |request_id| UpnpBrowserEvent::Browse {
                object_id: ROOT_ID.to_owned(),
                start: 0,
                request_id,
            },
        );
    }

    /// Select a device and ask the host for its description.
    pub fn select_device(&mut self, index: usize) -> bool {
        if self.mode != Mode::Devices || self.pending.is_some() || index >= self.devices.len() {
            return false;
        }
        self.device_cursor = Some(index);
        let udn = self.devices[index].row.udn.clone();
        self.selected_udn = Some(udn.clone());
        self.events
            .push(UpnpBrowserEvent::SelectDevice(udn.clone()));
        self.request(
            PendingKind::Description { udn: udn.clone() },
            Commit::None,
            move |request_id| UpnpBrowserEvent::FetchDescription { udn, request_id },
        );
        true
    }

    /// Enter the selected container or play the selected media item.
    pub fn activate_selected(&mut self) -> bool {
        match self.mode {
            Mode::Devices => self.select_device(self.device_cursor.unwrap_or(0)),
            Mode::Browse => {
                if self.pending.is_some() {
                    return false;
                }
                let Some(entry) = self
                    .cursor
                    .and_then(|index| self.entries.get(index))
                    .cloned()
                else {
                    return false;
                };
                match entry.kind {
                    EntryKind::Container => {
                        let object_id = entry.id.clone();
                        self.request(
                            PendingKind::Browse {
                                object_id: object_id.clone(),
                            },
                            Commit::Enter {
                                id: object_id.clone(),
                                title: entry.display_name,
                            },
                            move |request_id| UpnpBrowserEvent::Enter {
                                object_id,
                                request_id,
                            },
                        );
                        true
                    }
                    EntryKind::Item => match entry.playable_url() {
                        Some(url) => {
                            self.events.push(UpnpBrowserEvent::Play(url.to_owned()));
                            true
                        }
                        None => false,
                    },
                }
            }
        }
    }

    pub fn go_up(&mut self) -> bool {
        if self.mode != Mode::Browse || self.pending.is_some() || self.path.len() <= 1 {
            return false;
        }
        let parent = self.path[self.path.len() - 2].clone();
        self.request(
            PendingKind::Browse { object_id: parent },
            Commit::Up,
            |request_id| UpnpBrowserEvent::GoUp { request_id },
        );
        true
    }

    pub fn refresh(&mut self) -> bool {
        if self.pending.is_some() {
            return false;
        }
        match self.mode {
            Mode::Devices => {
                self.request(PendingKind::Discovery, Commit::None, |request_id| {
                    UpnpBrowserEvent::Refresh { request_id }
                });
                true
            }
            Mode::Browse => {
                let object_id = self.current_id().to_owned();
                self.request(
                    PendingKind::Browse {
                        object_id: object_id.clone(),
                    },
                    Commit::None,
                    |request_id| UpnpBrowserEvent::Refresh { request_id },
                );
                true
            }
        }
    }

    /// Request the next page of the current container, if the server reported
    /// more matches than are shown.
    pub fn load_more(&mut self) -> bool {
        if self.mode != Mode::Browse || self.pending.is_some() {
            return false;
        }
        if self.total_matches <= self.entries.len() as u32 {
            return false;
        }
        let object_id = self.current_id().to_owned();
        let start = self.entries.len() as u32;
        self.request(
            PendingKind::Browse {
                object_id: object_id.clone(),
            },
            Commit::Append,
            move |request_id| UpnpBrowserEvent::Browse {
                object_id,
                start,
                request_id,
            },
        );
        true
    }

    pub fn close(&mut self) -> bool {
        self.events.push(UpnpBrowserEvent::Close);
        true
    }

    fn current_id(&self) -> &str {
        self.path.last().map(String::as_str).unwrap_or(ROOT_ID)
    }

    pub fn select(&mut self, index: usize) {
        if self.mode == Mode::Browse && index < self.entries.len() {
            self.cursor = Some(index);
        }
    }

    pub fn select_device_row(&mut self, index: usize) {
        if self.mode == Mode::Devices && index < self.devices.len() {
            self.device_cursor = Some(index);
        }
    }

    fn move_selection(&mut self, delta: isize) -> bool {
        let len = match self.mode {
            Mode::Devices => self.devices.len(),
            Mode::Browse => self.entries.len(),
        };
        if len == 0 {
            return false;
        }
        let current = match self.mode {
            Mode::Devices => self.device_cursor.unwrap_or(0),
            Mode::Browse => self.cursor.unwrap_or(0),
        } as isize;
        let next = (current + delta).clamp(0, len as isize - 1) as usize;
        match self.mode {
            Mode::Devices => self.device_cursor = Some(next),
            Mode::Browse => self.cursor = Some(next),
        }
        true
    }

    fn select_edge(&mut self, last: bool) -> bool {
        let len = match self.mode {
            Mode::Devices => self.devices.len(),
            Mode::Browse => self.entries.len(),
        };
        if len == 0 {
            return false;
        }
        let index = if last { len - 1 } else { 0 };
        match self.mode {
            Mode::Devices => self.device_cursor = Some(index),
            Mode::Browse => self.cursor = Some(index),
        }
        true
    }

    pub fn handle_key(&mut self, keystroke: &Keystroke) -> bool {
        match keystroke.key.as_str() {
            "up" => self.move_selection(-1),
            "down" => self.move_selection(1),
            "home" => self.select_edge(false),
            "end" => self.select_edge(true),
            "enter" | "return" => self.activate_selected(),
            "backspace" => self.go_up(),
            "escape" | "esc" => self.close(),
            _ => false,
        }
    }
}

fn udn_from_usn(usn: &str) -> String {
    let head = usn.split("::").next().unwrap_or(usn).trim();
    let udn = safe_label(head, MAX_LABEL);
    if udn == "<unnamed>" {
        safe_label(usn, MAX_LABEL)
    } else {
        udn
    }
}

fn safe_label(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|ch| if ch.is_control() { ' ' } else { ch })
        .collect();
    let collapsed = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    let out: String = collapsed.chars().take(max).collect();
    if out.is_empty() {
        "<unnamed>".to_owned()
    } else {
        out
    }
}

fn redacted_location(url: &str) -> String {
    if net_upnp::validate_location(url).is_err() {
        return "<unavailable>".to_owned();
    }
    let (scheme, rest) = url.split_once("://").expect("validated URL has a scheme");
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let mut shown = format!("{scheme}://{host}/…");
    if rest[authority_end..].contains(['?', '#']) {
        shown.push_str("?<redacted>");
    }
    shown
}

fn format_duration(secs: Option<u32>) -> Option<String> {
    secs.map(|total| {
        let hours = total / 3600;
        let minutes = (total % 3600) / 60;
        let seconds = total % 60;
        if hours > 0 {
            format!("{hours}:{minutes:02}:{seconds:02}")
        } else {
            format!("{minutes}:{seconds:02}")
        }
    })
}

fn format_size(bytes: Option<u64>) -> Option<String> {
    bytes.map(|size| {
        const KIB: f64 = 1024.0;
        let value = size as f64;
        if value >= KIB * KIB * KIB {
            format!("{:.1} GiB", value / (KIB * KIB * KIB))
        } else if value >= KIB * KIB {
            format!("{:.1} MiB", value / (KIB * KIB))
        } else if value >= KIB {
            format!("{:.1} KiB", value / KIB)
        } else {
            format!("{size} B")
        }
    })
}

fn entry_row(entry: &MediaEntry) -> EntryRow {
    EntryRow {
        id: entry.id.clone(),
        title: entry.display_name.clone(),
        class: entry.class.clone(),
        kind: entry.kind,
        duration: format_duration(entry.duration_secs()),
        size: format_size(entry.size()),
        artwork: entry.artwork_url.is_some(),
    }
}

impl Render for UpnpBrowserView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .occlude()
            .w(px(680.0))
            .max_h(relative(0.86))
            .bg(rgb(SURFACE))
            .border_1()
            .border_color(rgb(BORDER))
            .rounded_lg()
            .shadow_lg()
            .flex()
            .flex_col()
            .font_family("Segoe UI")
            .text_color(rgb(TEXT))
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
                            .child("UPnP media server"),
                    )
                    .child(
                        div()
                            .text_size(px(10.5))
                            .text_color(rgb(MUTED))
                            .child("↑↓ select · Enter open · Backspace up · Esc close"),
                    ),
            )
            .child(self.toolbar(cx))
            .child(self.breadcrumb_row())
            .child(
                div()
                    .id("upnp-browser-body")
                    .flex_1()
                    .min_h(px(0.0))
                    .overflow_y_scroll()
                    .px(px(12.0))
                    .py(px(10.0))
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(self.body(cx)),
            )
            .child(
                div()
                    .px(px(18.0))
                    .py(px(10.0))
                    .border_t_1()
                    .border_color(rgb(BORDER))
                    .text_size(px(10.5))
                    .text_color(rgb(MUTED))
                    .child(self.status_text()),
            )
    }
}

impl UpnpBrowserView {
    fn toolbar(&self, cx: &mut Context<Self>) -> gpui::Div {
        let row = div()
            .flex()
            .items_center()
            .gap(px(6.0))
            .px(px(18.0))
            .py(px(10.0))
            .border_b_1()
            .border_color(rgb(BORDER));
        let row = self.nav_button(row, "upnp-up", "▲", self.can_go_up(), cx, |this, cx| {
            this.go_up();
            cx.notify();
        });
        let row = self.nav_button(row, "upnp-refresh", "↻", true, cx, |this, cx| {
            this.refresh();
            cx.notify();
        });
        self.nav_button(row, "upnp-close", "✕", true, cx, |this, cx| {
            this.close();
            cx.notify();
        })
    }

    fn nav_button(
        &self,
        row: gpui::Div,
        id: &'static str,
        glyph: &'static str,
        enabled: bool,
        cx: &mut Context<Self>,
        action: impl Fn(&mut Self, &mut Context<Self>) + 'static,
    ) -> gpui::Div {
        row.child(
            div()
                .id(ElementId::Name(id.into()))
                .w(px(30.0))
                .h(px(30.0))
                .rounded_md()
                .flex()
                .items_center()
                .justify_center()
                .bg(rgb(if enabled { 0x1d1d24 } else { 0x151518 }))
                .text_color(rgb(if enabled { TEXT } else { MUTED }))
                .text_size(px(12.0))
                .when(enabled, |this| {
                    this.cursor_pointer().hover(|style| style.bg(rgb(0x292931)))
                })
                .child(glyph)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| action(this, cx))),
        )
    }

    fn can_go_up(&self) -> bool {
        self.mode == Mode::Browse && !self.loading && self.path.len() > 1
    }

    fn breadcrumb_row(&self) -> gpui::Div {
        let mut row = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap(px(4.0))
            .px(px(18.0))
            .py(px(8.0))
            .text_size(px(10.5))
            .text_color(rgb(MUTED));
        if self.mode == Mode::Devices {
            return row.child("Discovered devices");
        }
        let crumbs = self.breadcrumb();
        for (index, (_, title)) in crumbs.iter().enumerate() {
            if index > 0 {
                row = row.child(div().text_color(rgb(0x55555e)).child("›"));
            }
            row = row.child(
                div()
                    .id(ElementId::named_usize("upnp-crumb", index))
                    .px(px(6.0))
                    .py(px(2.0))
                    .rounded_sm()
                    .text_color(rgb(if index + 1 == crumbs.len() {
                        TEXT
                    } else {
                        0xa9a9b3
                    }))
                    .child(title.clone()),
            );
        }
        row
    }

    fn body(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if let Some(error) = self.error_text() {
            return div()
                .id("upnp-error")
                .flex()
                .flex_col()
                .gap(px(6.0))
                .text_size(px(12.0))
                .text_color(rgb(ERROR))
                .child("This device cannot be browsed")
                .child(div().text_size(px(11.0)).child(error))
                .into_any_element();
        }
        if self.loading {
            return div()
                .id("upnp-loading")
                .text_size(px(12.0))
                .text_color(rgb(MUTED))
                .child(if self.mode == Mode::Browse {
                    "Reading folder…"
                } else {
                    "Discovering devices…"
                })
                .into_any_element();
        }
        if self.mode == Mode::Devices {
            return self.device_list(cx);
        }
        self.entry_list(cx)
    }

    fn device_list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.devices.is_empty() {
            return div()
                .id("upnp-no-devices")
                .text_size(px(12.0))
                .text_color(rgb(MUTED))
                .child("No media servers were found on this network.")
                .into_any_element();
        }
        let selected = self.device_cursor;
        let mut list = div().id("upnp-devices").flex().flex_col().gap(px(2.0));
        for (index, device) in self.device_rows().iter().enumerate() {
            let active = selected == Some(index);
            let label = device.label.clone();
            let kind = device.device_type.clone();
            let location = device.location_display.clone();
            list = list.child(
                div()
                    .id(ElementId::named_usize("upnp-device", index))
                    .px(px(10.0))
                    .py(px(8.0))
                    .rounded_md()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .bg(if active { rgb(SELECTED) } else { rgb(SURFACE) })
                    .text_color(if active { rgb(TEXT) } else { rgb(0xc0c0c8) })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x222229)))
                    .child(div().text_size(px(12.0)).child(label))
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(rgb(MUTED))
                            .child(format!("{kind} · {location}")),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select_device(index);
                        cx.notify();
                    })),
            );
        }
        list.into_any_element()
    }

    fn entry_list(&self, cx: &mut Context<Self>) -> gpui::AnyElement {
        if self.entries.is_empty() {
            return div()
                .id("upnp-empty")
                .text_size(px(12.0))
                .text_color(rgb(MUTED))
                .child("This folder is empty.")
                .into_any_element();
        }
        let selected = self.cursor;
        let mut list = div().id("upnp-entries").flex().flex_col().gap(px(2.0));
        for (index, row) in self.entry_rows().iter().enumerate() {
            let active = selected == Some(index);
            let icon = match row.kind {
                EntryKind::Container => ICON_FOLDER,
                EntryKind::Item => ICON_MEDIA,
            };
            let mut details = row.class.clone();
            for extra in [row.duration.clone(), row.size.clone()]
                .into_iter()
                .flatten()
            {
                details.push_str(" · ");
                details.push_str(&extra);
            }
            let title = row.title.clone();
            let artwork = row.artwork;
            list = list.child(
                div()
                    .id(ElementId::named_usize("upnp-entry", index))
                    .h(px(34.0))
                    .px(px(10.0))
                    .rounded_md()
                    .flex()
                    .items_center()
                    .gap(px(10.0))
                    .text_size(px(11.5))
                    .bg(if active { rgb(SELECTED) } else { rgb(SURFACE) })
                    .text_color(if active { rgb(TEXT) } else { rgb(0xc0c0c8) })
                    .cursor_pointer()
                    .hover(|style| style.bg(rgb(0x222229)))
                    .child(
                        div()
                            .w(px(18.0))
                            .font_family("Segoe Fluent Icons")
                            .text_size(px(13.0))
                            .text_color(rgb(ACCENT))
                            .child(icon),
                    )
                    .child(
                        div()
                            .flex_1()
                            .overflow_hidden()
                            .text_ellipsis()
                            .child(title),
                    )
                    .when(artwork, |this| {
                        this.child(
                            div()
                                .font_family("Segoe Fluent Icons")
                                .text_size(px(12.0))
                                .text_color(rgb(MUTED))
                                .child(ICON_ART),
                        )
                    })
                    .child(
                        div()
                            .max_w(px(260.0))
                            .overflow_hidden()
                            .text_ellipsis()
                            .text_size(px(10.0))
                            .text_color(rgb(MUTED))
                            .child(details),
                    )
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.select(index);
                        this.activate_selected();
                        cx.notify();
                    })),
            );
        }
        if self.total_matches > self.entries.len() as u32 {
            list = list.child(
                div()
                    .id("upnp-more")
                    .mt(px(4.0))
                    .px(px(10.0))
                    .py(px(6.0))
                    .rounded_md()
                    .flex()
                    .justify_center()
                    .bg(rgb(0x1d1d24))
                    .text_size(px(11.0))
                    .cursor_pointer()
                    .child("Load more…")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                        this.load_more();
                        cx.notify();
                    })),
            );
        }
        list.into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::net_upnp_browse::{BrowsePage, MediaResource};

    fn key(value: &str) -> Keystroke {
        Keystroke::parse(value).unwrap()
    }

    fn device(usn: &str, location: &str) -> DiscoveredDevice {
        DiscoveredDevice {
            location: location.to_owned(),
            usn: usn.to_owned(),
            search_target: "urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
        }
    }

    fn description() -> DeviceDescription {
        DeviceDescription {
            friendly_name: "Living Room".to_owned(),
            device_type: "urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
            udn: "uuid:living-room".to_owned(),
            url_base: None,
        }
    }

    fn container(id: &str, title: &str) -> MediaEntry {
        MediaEntry {
            id: id.to_owned(),
            parent_id: ROOT_ID.to_owned(),
            display_name: title.to_owned(),
            class: "object.container.storageFolder".to_owned(),
            kind: EntryKind::Container,
            resources: Vec::new(),
            artwork_url: None,
        }
    }

    fn item(id: &str, title: &str, url: &str) -> MediaEntry {
        MediaEntry {
            id: id.to_owned(),
            parent_id: ROOT_ID.to_owned(),
            display_name: title.to_owned(),
            class: "object.item.videoItem".to_owned(),
            kind: EntryKind::Item,
            resources: vec![MediaResource {
                url: url.to_owned(),
                protocol_info: "http-get:*:video/mp4:*".to_owned(),
                duration_secs: Some(200),
                size: Some(12 * 1024 * 1024),
            }],
            artwork_url: Some("http://192.0.2.10/art.jpg".to_owned()),
        }
    }

    fn page(entries: Vec<MediaEntry>, total: u32) -> BrowsePage {
        BrowsePage {
            entries,
            total_matches: total,
            update_id: 1,
        }
    }

    /// Seed a browsing session at a container with a known request id.
    fn browsing(entries: Vec<MediaEntry>) -> (UpnpBrowserView, RequestId, &'static str) {
        let mut view = UpnpBrowserView::new();
        let id = view.next_id;
        view.mode = Mode::Browse;
        view.path = vec![ROOT_ID.to_owned()];
        view.path_titles = vec!["Root".to_owned()];
        view.pending = Some(Pending {
            id: RequestId(id),
            kind: PendingKind::Browse {
                object_id: ROOT_ID.to_owned(),
            },
            commit: Commit::Root,
        });
        view.loading = true;
        assert!(view.entries_loaded(RequestId(id), ROOT_ID, page(entries, 100)));
        (view, RequestId(id), ROOT_ID)
    }

    #[test]
    fn device_rows_have_safe_redacted_labels() {
        let mut view = UpnpBrowserView::new();
        let count = view.set_devices(vec![
            device(
                "uuid:abc::urn:schemas-upnp-org:device:MediaServer:1",
                "http://192.0.2.10/desc.xml?token=secret",
            ),
            device("uuid:abc::urn:duplicate", "http://192.0.2.11/desc.xml"),
            device("uuid:def", "ftp://192.0.2.12/desc.xml"),
            device("uuid:ghi", "http://user:secret@192.0.2.13/desc.xml"),
        ]);
        assert_eq!(count, 1);
        let rows = view.device_rows();
        assert_eq!(rows[0].udn, "uuid:abc");
        assert_eq!(rows[0].location_display, "http://192.0.2.10/…?<redacted>");
        for shown in [
            rows[0].label.clone(),
            rows[0].device_type.clone(),
            format!("{:?}", view),
            redacted_location("http://user:secret@192.0.2.13/desc.xml"),
        ] {
            assert!(!shown.contains("secret"));
            assert!(!shown.contains("token=secret"));
        }
        assert_eq!(
            redacted_location("http://user:secret@192.0.2.13/desc.xml"),
            "<unavailable>"
        );

        let mut view = UpnpBrowserView::new();
        view.set_devices(vec![device("uuid:jkl", "http://192.0.2.10:80/desc.xml")]);
        assert_eq!(
            view.device_rows()[0].location_display,
            "http://192.0.2.10:80/…"
        );
    }

    #[test]
    fn device_selection_emits_events_and_tracks_the_request() {
        let mut view = UpnpBrowserView::new();
        view.set_devices(vec![device(
            "uuid:abc::urn:media",
            "http://192.0.2.10/desc.xml",
        )]);
        assert!(view.select_device(0));
        assert!(!view.select_device(1));
        let events = view.events();
        assert_eq!(
            events[0],
            UpnpBrowserEvent::SelectDevice("uuid:abc".to_owned())
        );
        let UpnpBrowserEvent::FetchDescription { udn, request_id } = &events[1] else {
            panic!("expected a fetch request");
        };
        assert_eq!(udn, "uuid:abc");
        assert_eq!(view.pending_id(), Some(*request_id));
        assert!(view.loading());
        assert!(view.status_text().contains("Discovering"));
    }

    #[test]
    fn description_enriches_the_row_and_starts_a_root_browse() {
        let mut view = UpnpBrowserView::new();
        view.set_devices(vec![device(
            "uuid:abc::urn:media",
            "http://192.0.2.10/desc.xml",
        )]);
        assert!(view.select_device(0));
        let id = view.pending_id().unwrap();
        let _ = view.events();
        assert!(view.description_loaded(id, &description()));
        assert!(view.is_browsing());
        assert_eq!(view.selected_device().unwrap().udn, "uuid:living-room");
        assert_eq!(view.selected_device().unwrap().label, "Living Room");
        let browse_id = view.pending_id().unwrap();
        assert_eq!(
            view.events(),
            vec![UpnpBrowserEvent::Browse {
                object_id: ROOT_ID.to_owned(),
                start: 0,
                request_id: browse_id,
            }]
        );
        assert!(view.loading());
        // The breadcrumb commits only after a successful root listing.
        assert!(view.entries_loaded(browse_id, ROOT_ID, page(vec![], 0)));
        assert_eq!(
            view.breadcrumb(),
            vec![(ROOT_ID.to_owned(), "Root".to_owned())]
        );
    }

    #[test]
    fn navigation_events_and_breadcrumbs_follow_the_path() {
        let (mut view, _, _) = browsing(vec![container("1", "Movies"), container("2", "Shows")]);
        assert!(view.activate_selected());
        let enter_id = view.pending_id().unwrap();
        let mut seen = view.events();
        assert_eq!(
            seen,
            vec![UpnpBrowserEvent::Enter {
                object_id: "1".to_owned(),
                request_id: enter_id,
            }]
        );
        assert!(view.entries_loaded(
            enter_id,
            "1",
            page(vec![item("3", "film.mp4", "http://192.0.2.10/f.mp4")], 1),
        ));
        assert_eq!(
            view.breadcrumb(),
            vec![
                (ROOT_ID.to_owned(), "Root".to_owned()),
                ("1".to_owned(), "Movies".to_owned()),
            ]
        );
        assert_eq!(view.cursor(), Some(0));
        assert!(view.go_up());
        let up_id = view.pending_id().unwrap();
        assert!(view.entries_loaded(up_id, ROOT_ID, page(vec![], 0)));
        assert_eq!(view.breadcrumb().len(), 1);
        assert!(view.refresh());
        let refresh_id = view.pending_id().unwrap();
        assert!(view.entries_loaded(refresh_id, ROOT_ID, page(vec![], 0)));
        seen.extend(view.events());
        assert_eq!(
            seen,
            vec![
                UpnpBrowserEvent::Enter {
                    object_id: "1".to_owned(),
                    request_id: enter_id,
                },
                UpnpBrowserEvent::GoUp { request_id: up_id },
                UpnpBrowserEvent::Refresh {
                    request_id: refresh_id
                },
            ]
        );
    }

    #[test]
    fn media_activation_plays_a_url_and_debug_never_leaks_it() {
        let (mut view, _, _) = browsing(vec![item(
            "3",
            "film.mp4",
            "http://192.0.2.10/f.mp4?token=secret",
        )]);
        let row = view.selected().unwrap();
        assert_eq!(row.duration.as_deref(), Some("3:20"));
        assert_eq!(row.size.as_deref(), Some("12.0 MiB"));
        assert!(row.artwork);
        assert!(view.activate_selected());
        let events = view.events();
        assert_eq!(
            events,
            vec![UpnpBrowserEvent::Play(
                "http://192.0.2.10/f.mp4?token=secret".to_owned()
            )]
        );
        assert!(!format!("{events:?}").contains("token=secret"));
        assert!(!format!("{view:?}").contains("token=secret"));
    }

    #[test]
    fn loading_error_and_empty_states_are_reported() {
        let (mut view, _, _) = browsing(vec![container("1", "Movies")]);
        assert!(!view.loading());
        assert_eq!(view.status_text(), "1 items");

        assert!(view.refresh());
        let id = view.pending_id().unwrap();
        assert!(view.loading());
        assert!(view.status_text().contains("Reading"));
        assert!(view.load_failed(id, "UPnP browse timed out"));
        assert_eq!(view.error_text().as_deref(), Some("UPnP browse timed out"));
        assert!(view.status_text().contains("Cannot browse"));
        assert!(!view.loading());

        assert!(view.refresh());
        let id = view.pending_id().unwrap();
        assert!(view.entries_loaded(id, ROOT_ID, page(vec![], 0)));
        assert!(view.error_text().is_none());
        assert!(view.entry_rows().is_empty());
        assert_eq!(view.cursor(), None);
    }

    #[test]
    fn stale_and_wrong_kind_responses_are_ignored() {
        let (mut view, _, _) = browsing(vec![container("1", "Movies")]);
        assert!(view.refresh());
        let id = view.pending_id().unwrap();
        assert!(!view.entries_loaded(
            RequestId(id.get() + 99),
            ROOT_ID,
            page(vec![item("x", "wrong.mp4", "http://192.0.2.10/x")], 1)
        ));
        assert!(!view.description_loaded(RequestId(id.get() + 99), &description()));
        assert!(!view.load_failed(RequestId(id.get() + 99), "wrong request"));
        assert_eq!(view.pending_id(), Some(id));
        assert!(view.loading());
        assert!(view.error_text().is_none());
        assert_eq!(view.entry_rows().len(), 1);
        assert!(!view.entries_loaded(id, "wrong-object", page(vec![], 0)));
        assert!(view.entries_loaded(id, ROOT_ID, page(vec![], 0)));
        assert!(view.pending_id().is_none());
    }

    #[test]
    fn keyboard_navigation_and_close_are_emitted() {
        let (mut view, _, _) = browsing(vec![container("1", "Movies"), container("2", "Shows")]);
        assert!(view.handle_key(&key("down")));
        assert_eq!(view.selected().unwrap().title, "Shows");
        assert!(view.handle_key(&key("up")));
        assert_eq!(view.selected().unwrap().title, "Movies");
        assert!(view.handle_key(&key("end")));
        assert_eq!(view.selected().unwrap().title, "Shows");
        assert!(view.handle_key(&key("home")));
        assert_eq!(view.selected().unwrap().title, "Movies");
        assert!(view.handle_key(&key("enter")));
        let id = view.pending_id().unwrap();
        assert!(view.entries_loaded(id, "1", page(vec![], 0)));
        assert!(view.handle_key(&key("backspace")));
        let up = view.pending_id().unwrap();
        assert!(view.entries_loaded(up, ROOT_ID, page(vec![], 0)));
        assert!(view.handle_key(&key("escape")));
        assert_eq!(
            view.events(),
            vec![
                UpnpBrowserEvent::Enter {
                    object_id: "1".to_owned(),
                    request_id: id,
                },
                UpnpBrowserEvent::GoUp { request_id: up },
                UpnpBrowserEvent::Close,
            ]
        );
        assert!(!view.handle_key(&key("f5")));
    }

    #[test]
    fn load_more_appends_a_page_without_changing_the_path() {
        let (mut view, _, _) = browsing(vec![container("1", "Movies")]);
        assert!(view.load_more());
        let id = view.pending_id().unwrap();
        assert_eq!(
            view.events(),
            vec![UpnpBrowserEvent::Browse {
                object_id: ROOT_ID.to_owned(),
                start: 1,
                request_id: id,
            }]
        );
        assert!(view.entries_loaded(id, ROOT_ID, page(vec![container("2", "Shows")], 2)));
        assert_eq!(view.entry_rows().len(), 2);
        assert_eq!(view.breadcrumb().len(), 1);
        assert!(!view.load_more());
    }

    #[test]
    fn refresh_in_device_mode_reports_discovery_failure() {
        let mut view = UpnpBrowserView::new();
        view.set_devices(vec![device("uuid:abc", "http://192.0.2.10/desc.xml")]);
        assert!(view.refresh());
        let id = view.pending_id().unwrap();
        assert!(view.load_failed(id, "UPnP description fetch timed out"));
        assert_eq!(
            view.error_text().as_deref(),
            Some("UPnP description fetch timed out")
        );
        assert_eq!(
            view.events(),
            vec![UpnpBrowserEvent::Refresh { request_id: id }]
        );
    }
}
