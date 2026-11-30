//! UI-free model for the "open network source" dialog.
//!
//! The renderer owns GPUI elements, the credential store, discovery, HTTP and
//! playback. This module owns input mode, pasted text, inline validation, row
//! navigation, a bounded secret-free recent list and the dialog state machine.
//! Validation uses the pure `net_*` modules; no socket, process or HTTP call is
//! made here. Every string exposed for display or debug is redacted, and no
//! password is ever retained in dialog state.

use std::collections::HashSet;
use std::fmt;
use std::path::Path;

use crate::net_rtsp;
use crate::net_smb;
use crate::net_upnp::{self, DeviceDescription, DiscoveredDevice};
use crate::net_webdav;
use crate::network_auth::{AuthMethod, Credential, PendingPrompt};
use crate::url_prompt;
use crate::ytdlp;

const MAX_RECENTS: usize = 12;
const MAX_DEVICES: usize = 64;
const MAX_INPUT_BYTES: usize = 16 * 1024;
const MAX_LABEL_CHARS: usize = 96;
const MAX_ERROR_CHARS: usize = 512;

const INVALID_SOURCE: &str =
    "invalid network source: use one supported URL, SMB path or device without control characters";
const INVALID_URL: &str = "unsupported network source: enter one http, https, ftp, sftp, webdav, rtsp, rtmp or udp URL, not a local path or shell command";
const INVALID_SMB_MODE: &str = "use SMB mode for an smb:// URL or a \\\\server\\share path";

/// URL schemes understood by the dialog. `Unc` is a Windows share path rather
/// than a URI scheme, but is detected here so URL mode can reject it explicitly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SourceScheme {
    Http,
    Https,
    Ftp,
    Ftps,
    Sftp,
    Webdav,
    Webdavs,
    Rtsp,
    Rtsps,
    Rtmp,
    Rtmps,
    Rtp,
    Udp,
    Smb,
    Unc,
}

impl SourceScheme {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Http => "http",
            Self::Https => "https",
            Self::Ftp => "ftp",
            Self::Ftps => "ftps",
            Self::Sftp => "sftp",
            Self::Webdav => "webdav",
            Self::Webdavs => "webdavs",
            Self::Rtsp => "rtsp",
            Self::Rtsps => "rtsps",
            Self::Rtmp => "rtmp",
            Self::Rtmps => "rtmps",
            Self::Rtp => "rtp",
            Self::Udp => "udp",
            Self::Smb => "smb",
            Self::Unc => "unc",
        }
    }
}

/// Detect a scheme without validating the whole source. Local and shell-like
/// input has no scheme and is rejected later by URL mode.
pub fn detect_scheme(input: &str) -> Option<SourceScheme> {
    let text = input.trim();
    if let Some((scheme, _)) = text.split_once("://") {
        return match scheme.to_ascii_lowercase().as_str() {
            "http" => Some(SourceScheme::Http),
            "https" => Some(SourceScheme::Https),
            "ftp" => Some(SourceScheme::Ftp),
            "ftps" => Some(SourceScheme::Ftps),
            "sftp" => Some(SourceScheme::Sftp),
            "webdav" => Some(SourceScheme::Webdav),
            "webdavs" => Some(SourceScheme::Webdavs),
            "rtsp" => Some(SourceScheme::Rtsp),
            "rtsps" => Some(SourceScheme::Rtsps),
            "rtmp" => Some(SourceScheme::Rtmp),
            "rtmps" => Some(SourceScheme::Rtmps),
            "rtp" => Some(SourceScheme::Rtp),
            "udp" => Some(SourceScheme::Udp),
            "smb" => Some(SourceScheme::Smb),
            _ => None,
        };
    }
    net_smb::is_unc_path(Path::new(text)).then_some(SourceScheme::Unc)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InputMode {
    Url,
    Smb,
    Upnp,
    Recent,
}

impl InputMode {
    pub const ALL: [Self; 4] = [Self::Url, Self::Smb, Self::Upnp, Self::Recent];

    fn code(self) -> &'static str {
        match self {
            Self::Url => "url",
            Self::Smb => "smb",
            Self::Upnp => "upnp",
            Self::Recent => "recent",
        }
    }
}

/// The mode a pasted source most likely belongs to.
pub fn suggested_mode(input: &str) -> Option<InputMode> {
    match detect_scheme(input)? {
        SourceScheme::Smb | SourceScheme::Unc => Some(InputMode::Smb),
        _ => Some(InputMode::Url),
    }
}

/// A validated source with all credentials, queries and fragments removed.
/// `value` is what the playback caller opens; `label` is the only display form.
#[derive(Clone, PartialEq, Eq)]
pub struct ValidatedSource {
    mode: InputMode,
    value: String,
    label: String,
}

impl ValidatedSource {
    pub fn mode(&self) -> InputMode {
        self.mode
    }

    /// Secret-free source for the playback caller. Never log or display it.
    pub fn value(&self) -> &str {
        &self.value
    }

    /// Redacted label safe for UI and diagnostics.
    pub fn label(&self) -> &str {
        &self.label
    }
}

impl fmt::Debug for ValidatedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidatedSource")
            .field("mode", &self.mode)
            .field("label", &self.label)
            .finish()
    }
}

impl fmt::Display for ValidatedSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.label)
    }
}

/// Trim surrounding whitespace and one pair of pasted quotes. Internal
/// whitespace and control characters are left for the scheme validators.
fn normalize_paste(input: &str) -> Result<String, String> {
    let mut text = input.trim();
    if text.len() >= 2 {
        let bytes = text.as_bytes();
        if (bytes[0] == b'"' && bytes[bytes.len() - 1] == b'"')
            || (bytes[0] == b'\'' && bytes[bytes.len() - 1] == b'\'')
        {
            text = text[1..text.len() - 1].trim();
        }
    }
    if text.is_empty() || text.len() > MAX_INPUT_BYTES || text.chars().any(char::is_control) {
        return Err(INVALID_SOURCE.to_owned());
    }
    Ok(text.to_owned())
}

/// Keep scheme, host, port and path; drop userinfo, query and fragment. This is
/// the only form stored in a recent entry or handed back for playback.
fn scrub_url(url: &str) -> String {
    let Some((scheme, rest)) = url.split_once("://") else {
        return String::new();
    };
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let hostport = authority
        .rsplit_once('@')
        .map(|(_, host)| host)
        .unwrap_or(authority);
    let path = rest[authority_end..]
        .split(['?', '#'])
        .next()
        .unwrap_or_default();
    format!("{}://{}{}", scheme.to_ascii_lowercase(), hostport, path)
}

/// Redact a UPnP LOCATION after `net_upnp` has validated it.
fn redact_location(url: &str) -> String {
    if net_upnp::validate_location(url).is_err() {
        return "<invalid device URL>".to_owned();
    }
    let (scheme, rest) = url.split_once("://").expect("validated LOCATION");
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let suffix = &rest[authority_end..];
    let mut redacted = format!("{}://{}/…", scheme.to_ascii_lowercase(), authority);
    if suffix.contains(['?', '#']) {
        redacted.push_str("?<redacted>");
    }
    redacted
}

/// Safe display for any pasted text, including malformed input.
pub fn redacted_display(input: &str, mode: InputMode) -> String {
    let Ok(text) = normalize_paste(input) else {
        return "<redacted>".to_owned();
    };
    match mode {
        InputMode::Url => match detect_scheme(&text) {
            Some(SourceScheme::Http | SourceScheme::Https) => url_prompt::redact_url(&text),
            Some(
                SourceScheme::Ftp
                | SourceScheme::Ftps
                | SourceScheme::Sftp
                | SourceScheme::Webdav
                | SourceScheme::Webdavs,
            ) => net_webdav::safe_display_url(&text),
            Some(
                SourceScheme::Rtsp
                | SourceScheme::Rtsps
                | SourceScheme::Rtmp
                | SourceScheme::Rtmps
                | SourceScheme::Rtp
                | SourceScheme::Udp,
            ) => net_rtsp::redact_url(&text),
            Some(SourceScheme::Smb | SourceScheme::Unc) => {
                net_smb::display_source(Path::new(&text))
            }
            None => "<redacted>".to_owned(),
        },
        InputMode::Smb => net_smb::display_source(Path::new(&text)),
        InputMode::Upnp => redact_location(&text),
        InputMode::Recent => "<redacted>".to_owned(),
    }
}

/// Pure, inline validation against the existing network modules. No I/O.
pub fn validate_source(input: &str, mode: InputMode) -> Result<ValidatedSource, String> {
    let text = normalize_paste(input)?;
    let mode = match mode {
        InputMode::Recent => suggested_mode(&text).unwrap_or(InputMode::Url),
        other => other,
    };
    match mode {
        InputMode::Url => {
            let scheme = detect_scheme(&text).ok_or_else(|| INVALID_URL.to_owned())?;
            let (value, label) = match scheme {
                SourceScheme::Http | SourceScheme::Https => {
                    let url = ytdlp::normalize_url(&text)?;
                    (scrub_url(&url), url_prompt::redact_url(&url))
                }
                SourceScheme::Ftps => {
                    return Err(
                        "ftps has no playback transport: use sftp:// or https://".to_owned()
                    );
                }
                SourceScheme::Ftp
                | SourceScheme::Sftp
                | SourceScheme::Webdav
                | SourceScheme::Webdavs => {
                    let parsed = net_webdav::NetUrl::parse(&text)?;
                    (scrub_url(&text), parsed.safe_display())
                }
                SourceScheme::Rtsp
                | SourceScheme::Rtsps
                | SourceScheme::Rtmp
                | SourceScheme::Rtmps
                | SourceScheme::Rtp
                | SourceScheme::Udp => {
                    let parsed = net_rtsp::NetUrl::parse(&text).map_err(|e| e.to_string())?;
                    (scrub_url(&text), parsed.redacted())
                }
                SourceScheme::Smb | SourceScheme::Unc => {
                    return Err(INVALID_SMB_MODE.to_owned());
                }
            };
            Ok(ValidatedSource {
                mode: InputMode::Url,
                value,
                label,
            })
        }
        InputMode::Smb => {
            let path = net_smb::normalize(Path::new(&text)).map_err(|e| e.to_string())?;
            Ok(ValidatedSource {
                mode: InputMode::Smb,
                value: path.to_string_lossy().into_owned(),
                label: net_smb::display_source(&path),
            })
        }
        InputMode::Upnp => {
            net_upnp::validate_location(&text).map_err(|e| e.to_string())?;
            Ok(ValidatedSource {
                mode: InputMode::Upnp,
                value: scrub_url(&text),
                label: redact_location(&text),
            })
        }
        InputMode::Recent => unreachable!("Recent was mapped to a concrete mode"),
    }
}

/// Redact network URLs in caller-supplied diagnostics before storing an error.
fn safe_error(message: &str) -> String {
    let http = ytdlp::redact_urls_in_text(message);
    let once = net_webdav::redact_net_urls_in_text(&http);
    let twice = net_rtsp::redact_urls_in_text(&once);
    let mut out = String::new();
    let mut pending_space = false;
    for ch in twice.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
            continue;
        }
        if out.len() >= MAX_ERROR_CHARS {
            break;
        }
        if pending_space {
            out.push(' ');
            pending_space = false;
        }
        out.push(ch);
    }
    out
}

fn safe_label(text: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in text.chars() {
        if out.chars().count() >= max {
            break;
        }
        if ch.is_alphanumeric() || matches!(ch, ' ' | '-' | '_' | '.' | ':') {
            out.push(ch);
        } else if !out.ends_with(' ') {
            out.push(' ');
        }
    }
    let label = out.trim();
    if label.is_empty() {
        "<unnamed>".to_owned()
    } else {
        label.to_owned()
    }
}

fn key_hash(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(u64);

/// Work the caller must do outside the model. The text is raw: validate it with
/// [`validate_source`] and never put it on screen or in a log.
#[derive(Clone, PartialEq, Eq)]
pub struct ValidationRequest {
    pub id: RequestId,
    pub mode: InputMode,
    pub text: String,
}

impl fmt::Debug for ValidationRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ValidationRequest")
            .field("id", &self.id)
            .field("mode", &self.mode)
            .field("display", &redacted_display(&self.text, self.mode))
            .finish()
    }
}

/// A validated source handed to the playback caller. Opening is the caller's
/// work; the caller reports failure with [`NetworkSourceUi::open_failed`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpenIntent {
    pub id: RequestId,
    pub source: ValidatedSource,
}

/// A UPnP device row with a digest key and a redacted label.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UpnpDeviceRow {
    pub key: String,
    pub label: String,
    pub location_display: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct UpnpDevice {
    row: UpnpDeviceRow,
    location: String,
}

/// A recent source row. `key` is a digest of the secret-free source, never the
/// source text itself.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentRow {
    pub key: String,
    pub label: String,
    pub mode: InputMode,
    pub favorite: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RecentEntry {
    row: RecentRow,
    source: ValidatedSource,
}

/// What the renderer may show for a pending credential. No secret is present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthPromptView {
    pub display_host: String,
    pub realm_hint: Option<String>,
    pub method: AuthMethod,
    pub remember_device: bool,
    pub attempts_remaining: u8,
}

impl From<&PendingPrompt> for AuthPromptView {
    fn from(pending: &PendingPrompt) -> Self {
        Self {
            display_host: pending.display_host.clone(),
            realm_hint: pending.realm_hint.clone(),
            method: pending.method,
            remember_device: pending.remember_device,
            attempts_remaining: pending.attempts_remaining,
        }
    }
}

/// A credential returned to the caller for exactly one attempt. The dialog
/// keeps no copy of it.
#[derive(Clone, PartialEq, Eq)]
pub struct AuthSubmit {
    pub id: RequestId,
    pub source: ValidatedSource,
    pub credential: Credential,
}

impl fmt::Debug for AuthSubmit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AuthSubmit")
            .field("id", &self.id)
            .field("source", &self.source)
            .field("credential", &"<redacted>")
            .finish()
    }
}

/// Description fetch is the caller's work; this is only the request boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DescriptionFetchRequest {
    pub id: RequestId,
    pub location: String,
    pub device_key: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum KeyIntent {
    MoveUp,
    MoveDown,
    Home,
    End,
    Enter,
    Escape,
    Tab,
    Backspace,
    Delete,
    /// F2-style request for a selected UPnP device description.
    Details,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogAction {
    Validate(ValidationRequest),
    Open(OpenIntent),
    FetchDescription(DescriptionFetchRequest),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DialogState {
    Editing,
    Validating {
        id: RequestId,
        mode: InputMode,
    },
    Ready {
        source: ValidatedSource,
    },
    Opening {
        id: RequestId,
        source: ValidatedSource,
    },
    Cancelled,
    Error {
        source: Option<ValidatedSource>,
        message: String,
    },
}

/// Headless dialog state. Callers act on the returned requests and feed results
/// back with the matching request ID; stale results cannot change the state.
pub struct NetworkSourceUi {
    mode: InputMode,
    text: String,
    state: DialogState,
    cursor: Option<usize>,
    devices: Vec<UpnpDevice>,
    recents: Vec<RecentEntry>,
    auth_prompt: Option<AuthPromptView>,
    description: Option<(RequestId, String)>,
    next_id: u64,
}

impl Default for NetworkSourceUi {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for NetworkSourceUi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetworkSourceUi")
            .field("mode", &self.mode)
            .field("state", &self.state)
            .field("display", &self.redacted_text())
            .field("devices", &self.devices.len())
            .field("recents", &self.recents.len())
            .field("auth_prompt", &self.auth_prompt)
            .finish()
    }
}

impl NetworkSourceUi {
    pub fn new() -> Self {
        Self {
            mode: InputMode::Url,
            text: String::new(),
            state: DialogState::Editing,
            cursor: None,
            devices: Vec::new(),
            recents: Vec::new(),
            auth_prompt: None,
            description: None,
            next_id: 0,
        }
    }

    pub fn state(&self) -> &DialogState {
        &self.state
    }

    pub fn mode(&self) -> InputMode {
        self.mode
    }

    pub fn cursor(&self) -> Option<usize> {
        self.cursor
    }

    /// The pasted text in display form. Raw text only leaves through a
    /// [`ValidationRequest`], which callers must not display or log.
    pub fn redacted_text(&self) -> String {
        redacted_display(&self.text, self.mode)
    }

    pub fn auth_prompt(&self) -> Option<&AuthPromptView> {
        self.auth_prompt.as_ref()
    }

    /// Safe device rows only; the validated LOCATION stays private.
    pub fn upnp_devices(&self) -> Vec<UpnpDeviceRow> {
        self.devices
            .iter()
            .map(|device| device.row.clone())
            .collect()
    }

    pub fn recents(&self) -> Vec<RecentRow> {
        self.recents.iter().map(|entry| entry.row.clone()).collect()
    }

    fn row_count(&self) -> usize {
        match self.mode {
            InputMode::Url | InputMode::Smb | InputMode::Recent => self.recents.len(),
            InputMode::Upnp => self.devices.len(),
        }
    }

    fn clamp_cursor(&mut self) {
        let count = self.row_count();
        self.cursor = match self.cursor {
            Some(index) if index < count => Some(index),
            Some(_) if count > 0 => Some(count - 1),
            _ => None,
        };
    }

    fn invalidate(&mut self) {
        self.state = DialogState::Editing;
        self.auth_prompt = None;
        self.next_id = self.next_id.saturating_add(1);
    }

    fn take_id(&mut self) -> Result<RequestId, String> {
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| "dialog request IDs exhausted".to_owned())?;
        Ok(RequestId(self.next_id))
    }

    /// Changing mode clears the text buffer and invalidates pending work.
    pub fn set_mode(&mut self, mode: InputMode) -> bool {
        if self.mode == mode {
            return false;
        }
        self.mode = mode;
        self.text.clear();
        self.description = None;
        self.cursor = (self.row_count() > 0).then_some(0);
        self.invalidate();
        true
    }

    /// Normalize and store pasted text. Validation is a separate step so a bad
    /// paste can be edited before the caller validates it.
    pub fn paste(&mut self, input: &str) -> Result<(), String> {
        let text = normalize_paste(input)?;
        self.text = text;
        self.description = None;
        self.invalidate();
        Ok(())
    }

    /// Begin a validation pass. The caller validates `text` with
    /// [`validate_source`] and reports back with the request ID.
    pub fn begin_validation(&mut self) -> Result<ValidationRequest, String> {
        let (mode, text) = match self.mode {
            InputMode::Url | InputMode::Smb => {
                if self.text.is_empty() {
                    return Err("enter a network source before validating".to_owned());
                }
                (self.mode, self.text.clone())
            }
            InputMode::Upnp => {
                let device = self
                    .cursor
                    .and_then(|index| self.devices.get(index))
                    .ok_or_else(|| "select a discovered device before validating".to_owned())?;
                (InputMode::Upnp, device.location.clone())
            }
            InputMode::Recent => {
                let entry = self
                    .cursor
                    .and_then(|index| self.recents.get(index))
                    .ok_or_else(|| "choose a recent source before validating".to_owned())?;
                (entry.source.mode(), entry.source.value.clone())
            }
        };
        let id = self.take_id()?;
        self.state = DialogState::Validating { id, mode };
        self.auth_prompt = None;
        Ok(ValidationRequest { id, mode, text })
    }

    /// Accept a validation result only while its request is still current.
    pub fn validation_succeeded(&mut self, id: RequestId, source: ValidatedSource) -> bool {
        let DialogState::Validating { id: expected, mode } = &self.state else {
            return false;
        };
        if *expected != id || source.mode() != *mode {
            return false;
        }
        self.state = DialogState::Ready { source };
        true
    }

    /// Accept a validation failure only while its request is still current.
    pub fn validation_failed(&mut self, id: RequestId, message: &str) -> bool {
        if !matches!(&self.state, DialogState::Validating { id: expected, .. } if *expected == id) {
            return false;
        }
        self.state = DialogState::Error {
            source: None,
            message: safe_error(message),
        };
        true
    }

    /// Hand a ready source to the playback caller and record it in recents.
    pub fn confirm(&mut self) -> Result<OpenIntent, String> {
        let DialogState::Ready { source } = &self.state else {
            return Err("validate a source before opening it".to_owned());
        };
        let source = source.clone();
        let id = self.take_id()?;
        self.state = DialogState::Opening {
            id,
            source: source.clone(),
        };
        self.auth_prompt = None;
        self.remember_source(&source);
        Ok(OpenIntent { id, source })
    }

    /// Only the current open attempt may fail; an older failure cannot replace
    /// a newer attempt or a cancelled dialog.
    pub fn open_failed(&mut self, id: RequestId, message: &str) -> bool {
        let DialogState::Opening {
            id: expected,
            source,
        } = &self.state
        else {
            return false;
        };
        if *expected != id {
            return false;
        }
        let source = source.clone();
        self.state = DialogState::Error {
            source: Some(source),
            message: safe_error(message),
        };
        true
    }

    pub fn cancel(&mut self) -> bool {
        if matches!(self.state, DialogState::Cancelled) {
            return false;
        }
        self.state = DialogState::Cancelled;
        self.auth_prompt = None;
        self.description = None;
        self.next_id = self.next_id.saturating_add(1);
        true
    }

    /// Surface a `network_auth` prompt as host/realm/remember fields. The
    /// credential itself stays with the caller.
    pub fn show_auth_prompt(&mut self, pending: &PendingPrompt) -> Option<AuthPromptView> {
        if !matches!(
            self.state,
            DialogState::Opening { .. }
                | DialogState::Error {
                    source: Some(_),
                    ..
                }
        ) {
            return None;
        }
        let view = AuthPromptView::from(pending);
        self.auth_prompt = Some(view.clone());
        Some(view)
    }

    pub fn set_remember(&mut self, remember: bool) -> bool {
        let Some(prompt) = self.auth_prompt.as_mut() else {
            return false;
        };
        prompt.remember_device = remember;
        true
    }

    /// Return the entered credential to the caller for one attempt. Nothing is
    /// cloned into dialog state.
    pub fn submit_credential(&mut self, credential: Credential) -> Option<AuthSubmit> {
        self.auth_prompt.take()?;
        let source = match &self.state {
            DialogState::Opening { source, .. } => Some(source.clone()),
            DialogState::Error { source, .. } => source.clone(),
            _ => None,
        }?;
        let id = self.take_id().ok()?;
        self.state = DialogState::Opening {
            id,
            source: source.clone(),
        };
        Some(AuthSubmit {
            id,
            source,
            credential,
        })
    }

    pub fn dismiss_auth(&mut self) -> bool {
        if self.auth_prompt.take().is_none() {
            return false;
        }
        self.state = DialogState::Cancelled;
        true
    }

    /// Replace the discovered device list with safe rows only. Discovery itself
    /// belongs to the caller. Returns the number of retained devices.
    pub fn set_devices(&mut self, devices: Vec<DiscoveredDevice>) -> usize {
        let mut rows = Vec::new();
        let mut seen = HashSet::new();
        for device in devices {
            if net_upnp::validate_location(&device.location).is_err() {
                continue;
            }
            let key = format!("upnp/{:016x}", key_hash(&device.usn));
            if !seen.insert(key.clone()) {
                continue;
            }
            rows.push(UpnpDevice {
                row: UpnpDeviceRow {
                    key: key.clone(),
                    label: format!("UPnP {}", safe_label(&device.usn, MAX_LABEL_CHARS)),
                    location_display: redact_location(&device.location),
                },
                location: scrub_url(&device.location),
            });
            if rows.len() >= MAX_DEVICES {
                break;
            }
        }
        self.devices = rows;
        self.description = None;
        self.cursor = if self.row_count() > 0 { Some(0) } else { None };
        self.devices.len()
    }

    /// Request a device description. No HTTP happens here.
    pub fn request_description(&mut self) -> Option<DescriptionFetchRequest> {
        if self.mode != InputMode::Upnp {
            return None;
        }
        let (key, location) = self
            .cursor
            .and_then(|index| self.devices.get(index))
            .map(|device| (device.row.key.clone(), device.location.clone()))?;
        let id = self.take_id().ok()?;
        self.description = Some((id, key.clone()));
        Some(DescriptionFetchRequest {
            id,
            location,
            device_key: key,
        })
    }

    pub fn description_succeeded(
        &mut self,
        id: RequestId,
        description: &DeviceDescription,
    ) -> bool {
        let Some((pending, key)) = &self.description else {
            return false;
        };
        if *pending != id {
            return false;
        }
        let Some(device) = self
            .devices
            .iter_mut()
            .find(|device| device.row.key == *key)
        else {
            self.description = None;
            return false;
        };
        device.row.label = format!(
            "UPnP {}",
            safe_label(&description.friendly_name, MAX_LABEL_CHARS)
        );
        self.description = None;
        true
    }

    pub fn description_failed(&mut self, id: RequestId, message: &str) -> bool {
        if !matches!(&self.description, Some((pending, _)) if *pending == id) {
            return false;
        }
        self.description = None;
        self.state = DialogState::Error {
            source: None,
            message: safe_error(message),
        };
        true
    }

    /// Handoff from a caller-owned `smb_browser` session: the share root and the
    /// selected path only. No browser listing or history is duplicated here.
    pub fn handoff_browse(
        &mut self,
        share: &Path,
        selected: &Path,
    ) -> Result<ValidatedSource, String> {
        let root = net_smb::normalize(share).map_err(|e| e.to_string())?;
        let path = net_smb::normalize(selected).map_err(|e| e.to_string())?;
        if !path.starts_with(&root) {
            return Err("the selected path is outside the share".to_owned());
        }
        let source = ValidatedSource {
            mode: InputMode::Smb,
            value: path.to_string_lossy().into_owned(),
            label: net_smb::display_source(&path),
        };
        self.state = DialogState::Ready {
            source: source.clone(),
        };
        self.auth_prompt = None;
        Ok(source)
    }

    pub fn recents_len(&self) -> usize {
        self.recents.len()
    }

    /// Add or move a source to the front of the bounded recent list.
    pub fn remember_source(&mut self, source: &ValidatedSource) {
        let key = format!("{}/{:016x}", source.mode.code(), key_hash(&source.value));
        let favorite = self
            .recents
            .iter()
            .find(|entry| entry.row.key == key)
            .is_some_and(|entry| entry.row.favorite);
        self.recents.retain(|entry| entry.row.key != key);
        self.recents.insert(
            0,
            RecentEntry {
                row: RecentRow {
                    key,
                    label: source.label.clone(),
                    mode: source.mode(),
                    favorite,
                },
                source: source.clone(),
            },
        );
        self.recents.truncate(MAX_RECENTS);
        self.clamp_cursor();
    }

    pub fn toggle_favorite(&mut self, key: &str) -> bool {
        let Some(entry) = self.recents.iter_mut().find(|entry| entry.row.key == key) else {
            return false;
        };
        entry.row.favorite = !entry.row.favorite;
        true
    }

    pub fn clear_recents(&mut self) {
        self.recents.clear();
        self.clamp_cursor();
    }

    /// Translate a keyboard intent into row movement, text editing or a caller
    /// action. `Tab` cycles input modes; `Escape` cancels the dialog.
    pub fn apply_key(&mut self, intent: KeyIntent) -> Option<DialogAction> {
        match intent {
            KeyIntent::MoveUp => {
                self.move_cursor(-1);
                None
            }
            KeyIntent::MoveDown => {
                self.move_cursor(1);
                None
            }
            KeyIntent::Home => {
                self.cursor = (self.row_count() > 0).then_some(0);
                None
            }
            KeyIntent::End => {
                let count = self.row_count();
                self.cursor = (count > 0).then_some(count - 1);
                None
            }
            KeyIntent::Tab => {
                let index = InputMode::ALL
                    .iter()
                    .position(|mode| *mode == self.mode)
                    .expect("mode is always in ALL");
                self.set_mode(InputMode::ALL[(index + 1) % InputMode::ALL.len()]);
                None
            }
            KeyIntent::Backspace => {
                if matches!(self.mode, InputMode::Url | InputMode::Smb) {
                    self.text.pop();
                    self.invalidate();
                }
                None
            }
            KeyIntent::Delete => {
                if matches!(self.mode, InputMode::Url | InputMode::Smb) {
                    self.text.clear();
                    self.invalidate();
                } else if self.mode == InputMode::Recent {
                    if let Some(index) = self.cursor {
                        if index < self.recents.len() {
                            self.recents.remove(index);
                            self.clamp_cursor();
                            self.invalidate();
                        }
                    }
                }
                None
            }
            KeyIntent::Details => self
                .request_description()
                .map(DialogAction::FetchDescription),
            KeyIntent::Escape => {
                self.cancel();
                None
            }
            KeyIntent::Enter => self.activate(),
        }
    }

    fn move_cursor(&mut self, delta: isize) {
        let count = self.row_count();
        if count == 0 {
            self.cursor = None;
            return;
        }
        let current = self.cursor.unwrap_or(0) as isize;
        let next = (current + delta).clamp(0, count as isize - 1);
        self.cursor = Some(next as usize);
    }

    fn activate(&mut self) -> Option<DialogAction> {
        if matches!(self.state, DialogState::Ready { .. }) {
            return self.confirm().ok().map(DialogAction::Open);
        }
        let list_mode = matches!(self.mode, InputMode::Upnp | InputMode::Recent);
        if (!list_mode && !self.text.is_empty()) || self.cursor.is_some() {
            return self.begin_validation().ok().map(DialogAction::Validate);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::network_auth::AuthScheme;

    const SECRET: &str = "s3cr3t-top-secret";

    fn device(ip: &str, usn: &str) -> DiscoveredDevice {
        DiscoveredDevice {
            location: format!("http://{ip}:80/desc.xml?token={SECRET}"),
            usn: usn.to_owned(),
            search_target: "urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
        }
    }

    fn description() -> DeviceDescription {
        DeviceDescription {
            friendly_name: "Living Room".to_owned(),
            device_type: "urn:schemas-upnp-org:device:MediaServer:1".to_owned(),
            udn: "uuid:abc".to_owned(),
            url_base: None,
        }
    }

    fn ready(model: &mut NetworkSourceUi, input: &str) {
        model.paste(input).expect("paste");
        let request = model.begin_validation().expect("validate");
        let source = validate_source(&request.text, request.mode).expect("source");
        assert!(model.validation_succeeded(request.id, source));
    }

    #[test]
    fn schemes_are_detected_and_each_mode_validates() {
        for (input, scheme, mode) in [
            (
                "https://media.test/a.mp4",
                SourceScheme::Https,
                InputMode::Url,
            ),
            (
                "HTTP://media.test/a.mp4",
                SourceScheme::Http,
                InputMode::Url,
            ),
            ("ftp://media.test/a.mp4", SourceScheme::Ftp, InputMode::Url),
            (
                "sftp://media.test/a.mp4",
                SourceScheme::Sftp,
                InputMode::Url,
            ),
            (
                "webdav://media.test/a.mp4",
                SourceScheme::Webdav,
                InputMode::Url,
            ),
            (
                "webdavs://media.test/a.mp4",
                SourceScheme::Webdavs,
                InputMode::Url,
            ),
            ("rtsp://cam.test/live", SourceScheme::Rtsp, InputMode::Url),
            ("rtmp://cam.test/live", SourceScheme::Rtmp, InputMode::Url),
            ("udp://239.0.0.1:5004", SourceScheme::Udp, InputMode::Url),
            ("smb://server/share", SourceScheme::Smb, InputMode::Smb),
            (r"\\server\share", SourceScheme::Unc, InputMode::Smb),
        ] {
            assert_eq!(detect_scheme(input), Some(scheme), "{input}");
            assert_eq!(suggested_mode(input), Some(mode), "{input}");
            let source = validate_source(input, mode).unwrap_or_else(|e| panic!("{input}: {e}"));
            assert_eq!(source.mode(), mode);
            assert!(!source.label().contains("a.mp4"));
        }
        let location = "http://192.0.2.10:80/desc.xml";
        let source = validate_source(location, InputMode::Upnp).expect("device location");
        assert_eq!(source.mode(), InputMode::Upnp);
        assert_eq!(source.label(), "http://192.0.2.10:80/…");
        assert_eq!(detect_scheme("C:\\media\\a.mp4"), None);
        assert_eq!(detect_scheme("file:///C:/a.mp4"), None);
        assert_eq!(suggested_mode("cmd.exe /c calc"), None);
    }

    #[test]
    fn url_mode_rejects_local_shell_and_malformed_sources() {
        for input in [
            "",
            "video.mp4",
            r"C:\media\video.mp4",
            r"\\server\share\a.mp4",
            "file:///C:/a.mp4",
            "javascript:alert(1)",
            "cmd.exe /c calc.exe",
            "https://host.test/a.mp4 && calc.exe",
            "https://host.test/a.mp4 https://evil.test/b",
            "ftp://host.test/a b.mp4",
            "ftp://user:s3cr3t@bad host/a.mp4",
            "rtsp://cam.test",
            "udp://239.0.0.1",
            "ftps://host.test/a.mp4",
            "smb://server/share",
        ] {
            assert!(
                validate_source(input, InputMode::Url).is_err(),
                "should reject {input:?}"
            );
        }
        let error = validate_source("ftp://user:s3cr3t@bad host/a.mp4", InputMode::Url)
            .expect_err("invalid host");
        assert!(!error.contains(SECRET));
        assert!(!error.contains("user"));
    }

    #[test]
    fn redaction_hides_credentials_paths_and_tokens() {
        let webdav = validate_source(
            "WEBDAVS://alice:s3cr3t@dav.test:443/private/a.mp4?token=abc123",
            InputMode::Url,
        )
        .expect("webdav");
        assert_eq!(webdav.value(), "webdavs://dav.test:443/private/a.mp4");
        assert_eq!(webdav.label(), "webdavs://dav.test:443/…?<redacted>");
        for shown in [format!("{webdav:?}"), webdav.to_string()] {
            assert!(!shown.contains(SECRET));
            assert!(!shown.contains("alice"));
            assert!(!shown.contains("abc123"));
            assert!(!shown.contains("private"));
        }
        let rtsp = validate_source(
            "rtsp://alice:s3cr3t@cam.test:8554/private/live?token=abc123#frag",
            InputMode::Url,
        )
        .expect("rtsp");
        assert_eq!(rtsp.value(), "rtsp://cam.test:8554/private/live");
        assert_eq!(rtsp.label(), "rtsp://cam.test:8554/…?<redacted>");

        let mut model = NetworkSourceUi::new();
        model
            .paste("https://alice:s3cr3t@media.test/private?token=abc123")
            .expect("paste");
        for shown in [model.redacted_text(), format!("{model:?}")] {
            assert!(!shown.contains(SECRET));
            assert!(!shown.contains("alice"));
            assert!(!shown.contains("abc123"));
            assert!(!shown.contains("private"));
        }
        let request = model.begin_validation().expect("validate");
        let shown = format!("{request:?}");
        assert!(!shown.contains(SECRET));
        assert!(!shown.contains("abc123"));
        assert!(request.text.contains("s3cr3t")); // raw text is only for the validator
    }

    #[test]
    fn paste_normalizes_quotes_and_whitespace() {
        let source = validate_source("  \" https://media.test/a.mp4 \"\t", InputMode::Url)
            .expect("quoted paste");
        assert_eq!(source.value(), "https://media.test/a.mp4");
        assert!(validate_source(" '  ' ", InputMode::Url).is_err());
        assert!(validate_source("a\u{0000}.mp4", InputMode::Url).is_err());
    }

    #[test]
    fn recents_are_bounded_deduped_and_secret_free() {
        let mut model = NetworkSourceUi::new();
        for index in 0..MAX_RECENTS + 3 {
            let source = validate_source(
                &format!("https://host{index}.test/a.mp4?token={SECRET}{index}"),
                InputMode::Url,
            )
            .expect("source");
            model.remember_source(&source);
        }
        assert_eq!(model.recents_len(), MAX_RECENTS);
        assert_eq!(model.recents()[0].label, "https://host14.test/…?<redacted>");

        let duplicate =
            validate_source("https://host10.test/a.mp4", InputMode::Url).expect("duplicate");
        model.remember_source(&duplicate);
        assert_eq!(model.recents_len(), MAX_RECENTS);
        assert_eq!(model.recents()[0].label, "https://host10.test/…");
        for row in model.recents() {
            assert!(!row.key.contains("host"));
            assert!(!row.key.contains(SECRET));
            assert!(!row.label.contains(SECRET));
        }
        let key = model.recents()[0].key.clone();
        assert!(model.toggle_favorite(&key));
        assert!(model.recents()[0].favorite);
        assert!(!model.toggle_favorite("missing"));
        model.clear_recents();
        assert!(model.recents().is_empty());
    }

    #[test]
    fn auth_prompt_surfaces_host_realm_and_never_keeps_password() {
        let mut model = NetworkSourceUi::new();
        ready(&mut model, "webdavs://dav.example.test/share/a.mp4");
        let open = model.confirm().expect("open");
        assert_eq!(open.source.label(), "webdavs://dav.example.test/…");

        let pending = PendingPrompt {
            scheme: AuthScheme::Webdavs,
            method: AuthMethod::Basic,
            display_host: "webdavs://dav.example.test/…".to_owned(),
            realm_hint: Some("Cameras".to_owned()),
            attempts_remaining: 2,
            remember_device: false,
        };
        let view = model.show_auth_prompt(&pending).expect("prompt");
        assert_eq!(view.display_host, pending.display_host);
        assert_eq!(view.realm_hint.as_deref(), Some("Cameras"));
        assert!(!view.remember_device);
        assert!(model.set_remember(true));
        assert!(model.auth_prompt().expect("prompt").remember_device);

        let credential = Credential::new("alice", SECRET).expect("credential");
        let submit = model.submit_credential(credential).expect("submit");
        assert_eq!(submit.credential.secret(), SECRET);
        assert!(model.auth_prompt().is_none());
        assert!(matches!(model.state(), DialogState::Opening { .. }));
        for shown in [format!("{model:?}"), format!("{submit:?}")] {
            assert!(!shown.contains(SECRET));
            assert!(!shown.contains("alice"));
        }
        assert!(!model.set_remember(true));
        assert!(model
            .submit_credential(Credential::new("bob", "pw").unwrap())
            .is_none());
    }

    #[test]
    fn upnp_devices_have_safe_labels_and_a_fetch_boundary() {
        let mut model = NetworkSourceUi::new();
        model.set_mode(InputMode::Upnp);
        assert_eq!(
            model.set_devices(vec![
                device("192.0.2.10", "uuid:abc"),
                device("192.0.2.10", "uuid:abc")
            ]),
            1
        );
        let row = model.upnp_devices()[0].clone();
        assert_eq!(row.label, "UPnP uuid:abc");
        assert_eq!(row.location_display, "http://192.0.2.10:80/…?<redacted>");
        assert!(!row.key.contains("192.0.2.10"));

        let request = model.request_description().expect("fetch request");
        assert_eq!(request.device_key, row.key);
        assert_eq!(request.location, "http://192.0.2.10:80/desc.xml");
        assert!(!format!("{request:?}").contains(SECRET));
        assert!(model.description_succeeded(request.id, &description()));
        assert_eq!(model.upnp_devices()[0].label, "UPnP Living Room");

        let current = model.request_description().expect("second fetch");
        assert!(!model.description_succeeded(request.id, &description()));
        assert!(!model.description_failed(request.id, "old failure"));
        let diagnostic = format!("fetch http://user:{SECRET}@192.0.2.10/x?token={SECRET} failed");
        assert!(model.description_failed(current.id, &diagnostic));
        let message = match model.state() {
            DialogState::Error { message, .. } => message.clone(),
            other => panic!("expected error, got {other:?}"),
        };
        assert!(!message.contains(SECRET));
    }

    #[test]
    fn upnp_selection_flows_through_validation() {
        let mut model = NetworkSourceUi::new();
        model.set_mode(InputMode::Upnp);
        model.set_devices(vec![
            device("192.0.2.10", "uuid:a"),
            device("192.0.2.11", "uuid:b"),
        ]);
        model.apply_key(KeyIntent::MoveDown);
        let request = match model.apply_key(KeyIntent::Enter).expect("validate action") {
            DialogAction::Validate(request) => request,
            other => panic!("expected validation, got {other:?}"),
        };
        assert!(request.text.contains("192.0.2.11"));
        let source = validate_source(&request.text, request.mode).expect("device");
        assert!(model.validation_succeeded(request.id, source));
        assert!(matches!(model.state(), DialogState::Ready { .. }));
    }

    #[test]
    fn stale_validation_results_are_rejected() {
        let mut model = NetworkSourceUi::new();
        model.paste("https://one.test/a.mp4").expect("paste");
        let first = model.begin_validation().expect("first");
        model.paste("https://two.test/b.mp4").expect("re-paste");
        let second = model.begin_validation().expect("second");
        assert_ne!(first.id, second.id);
        let old = validate_source(&first.text, first.mode).expect("old source");
        assert!(!model.validation_succeeded(first.id, old));
        assert!(!model.validation_failed(first.id, "old failure"));
        assert!(matches!(model.state(), DialogState::Validating { id, .. } if *id == second.id));

        let current = validate_source(&second.text, second.mode).expect("current source");
        assert!(model.validation_succeeded(second.id, current.clone()));
        assert!(!model.validation_succeeded(second.id, current));
        assert!(!model.validation_failed(second.id, "duplicate failure"));
        assert!(matches!(model.state(), DialogState::Ready { .. }));
    }

    #[test]
    fn cancel_invalidates_validation_and_opening() {
        let mut model = NetworkSourceUi::new();
        assert!(model.cancel());
        assert!(!model.cancel());
        model.paste("https://one.test/a.mp4").expect("paste");
        let request = model.begin_validation().expect("validate");
        assert!(model.cancel());
        let source = validate_source(&request.text, request.mode).expect("source");
        assert!(!model.validation_succeeded(request.id, source));
        assert!(matches!(model.state(), DialogState::Cancelled));

        ready(&mut model, "https://one.test/a.mp4");
        let open = model.confirm().expect("open");
        assert!(model.cancel());
        assert!(!model.open_failed(open.id, "late failure"));
        assert!(matches!(model.state(), DialogState::Cancelled));
    }

    #[test]
    fn keyboard_intents_drive_each_mode() {
        let mut model = NetworkSourceUi::new();
        for mode in [
            InputMode::Smb,
            InputMode::Upnp,
            InputMode::Recent,
            InputMode::Url,
        ] {
            model.apply_key(KeyIntent::Tab);
            assert_eq!(model.mode(), mode);
        }

        model.paste("https://host.test/a.mp4").expect("paste");
        model.apply_key(KeyIntent::Backspace);
        let request = model.begin_validation().expect("validate");
        assert_eq!(request.text, "https://host.test/a.mp");
        model.apply_key(KeyIntent::Delete);
        assert!(model.begin_validation().is_err());

        model.set_mode(InputMode::Upnp);
        model.set_devices(vec![
            device("192.0.2.10", "uuid:a"),
            device("192.0.2.11", "uuid:b"),
        ]);
        model.apply_key(KeyIntent::End);
        assert_eq!(model.cursor(), Some(1));
        model.apply_key(KeyIntent::MoveUp);
        assert_eq!(model.cursor(), Some(0));
        model.apply_key(KeyIntent::Home);
        assert_eq!(model.cursor(), Some(0));
        assert!(matches!(
            model.apply_key(KeyIntent::Details),
            Some(DialogAction::FetchDescription(_))
        ));
        model.apply_key(KeyIntent::Escape);
        assert!(matches!(model.state(), DialogState::Cancelled));

        let first = validate_source("https://one.test/a.mp4", InputMode::Url).expect("first");
        let second = validate_source("https://two.test/b.mp4", InputMode::Url).expect("second");
        model.remember_source(&first);
        model.remember_source(&second);
        model.set_mode(InputMode::Recent);
        model.apply_key(KeyIntent::MoveDown);
        assert_eq!(model.cursor(), Some(1));
        let action = model.apply_key(KeyIntent::Enter).expect("activate recent");
        assert!(
            matches!(action, DialogAction::Validate(request) if request.text.contains("one.test"))
        );
        model.apply_key(KeyIntent::Delete);
        assert_eq!(model.recents_len(), 1);
    }

    #[test]
    fn smb_browser_handoff_uses_only_root_and_selection() {
        let mut model = NetworkSourceUi::new();
        let share = Path::new(r"\\server\share");
        let selected = Path::new(r"\\server\share\Movies\film.mkv");
        let source = model.handoff_browse(share, selected).expect("handoff");
        assert_eq!(source.mode(), InputMode::Smb);
        assert_eq!(source.value(), r"\\server\share\Movies\film.mkv");
        assert_eq!(source.label(), r"\\server\…");
        assert!(matches!(model.state(), DialogState::Ready { .. }));
        assert!(model
            .handoff_browse(share, Path::new(r"\\server\other\secret"))
            .is_err());
        assert!(model
            .handoff_browse(Path::new(r"C:\Media"), selected)
            .is_err());
        assert!(model
            .handoff_browse(share, Path::new(r"\\server\share\..\secret"))
            .is_err());
    }
}
