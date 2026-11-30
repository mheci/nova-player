//! UI-free magnet/torrent session model.
//!
//! Owns the state a magnet UI renders (parse, metadata, file choice, buffering,
//! playing, error, cancel) and the pure decisions around it. Metadata, progress
//! and the clock are injected by the caller; this module never opens a socket,
//! starts a torrent client, or touches GPUI.

use std::fmt;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::playback_errors::{classify, PlaybackIssue};
use crate::player::MEDIA_EXTS;
use crate::url_prompt;
use crate::ytdlp::{redact_urls_in_text, CancelToken};

/// Fallback label when a display name cannot be shown safely.
pub const FALLBACK_NAME: &str = "Magnet stream";
/// Longest display name kept, in characters.
pub const MAX_LABEL_CHARS: usize = 80;
/// Smallest percent advance that counts as fresh progress.
const PROGRESS_EPSILON: f32 = 0.01;

/// Injected tuning for readiness and stall decisions.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct MagnetConfig {
    /// Buffered percent at which playback may begin.
    pub ready_percent: f32,
    /// Time without fresh progress before a buffering/playing session stalls.
    pub stall_window: Duration,
}

impl Default for MagnetConfig {
    fn default() -> Self {
        Self {
            ready_percent: 5.0,
            stall_window: Duration::from_secs(15),
        }
    }
}

/// A validated magnet link. The raw value is only for the caller's torrent
/// client; display and debug output are always redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct MagnetSource {
    value: String,
}

impl MagnetSource {
    pub fn parse(input: &str) -> Result<Self, String> {
        // Shares the existing magnet validation: percent encoding, exactly one
        // urn:btih hash, 40 hex or 32 base32 characters, no shell characters.
        let source = url_prompt::PromptSource::parse(input)?;
        if !source.is_magnet() {
            return Err("enter a magnet link, not a URL or local path".to_owned());
        }
        Ok(Self {
            value: source.as_str().to_owned(),
        })
    }

    /// The exact magnet. Never display this: it includes trackers and passkeys.
    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub fn display(&self) -> String {
        crate::ytdlp::redacted_url(&self.value)
    }
}

impl fmt::Debug for MagnetSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("MagnetSource")
            .field(&self.display())
            .finish()
    }
}

impl fmt::Display for MagnetSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

/// Safe facts extracted from a magnet. Trackers are counted but never kept.
#[derive(Clone, PartialEq, Eq)]
pub struct MagnetInfo {
    display_name: String,
    info_hash: String,
    tracker_count: usize,
}

impl MagnetInfo {
    fn parse(source: &MagnetSource) -> Result<Self, String> {
        let rest = source.as_str().trim_start_matches("magnet:?");
        let mut display_name = None;
        let mut info_hash = None;
        let mut tracker_count = 0usize;
        for parameter in rest.split('&') {
            let Some((name, value)) = parameter.split_once('=') else {
                continue;
            };
            if name.eq_ignore_ascii_case("dn") && display_name.is_none() {
                display_name = Some(sanitize_label(&percent_decode(value), FALLBACK_NAME));
            } else if name.eq_ignore_ascii_case("xt") && info_hash.is_none() {
                info_hash = normalize_info_hash(value);
            } else if name.eq_ignore_ascii_case("tr") {
                tracker_count += 1;
            }
        }
        Ok(Self {
            display_name: display_name.unwrap_or_else(|| FALLBACK_NAME.to_owned()),
            info_hash: info_hash
                .ok_or_else(|| "invalid magnet link: missing info hash".to_owned())?,
            tracker_count,
        })
    }

    pub fn display_name(&self) -> &str {
        &self.display_name
    }

    /// Validated, normalized hex (lowercase) or base32 (uppercase) hash.
    pub fn info_hash(&self) -> &str {
        &self.info_hash
    }

    pub fn tracker_count(&self) -> usize {
        self.tracker_count
    }
}

impl fmt::Debug for MagnetInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("MagnetInfo")
            .field("display_name", &self.display_name)
            .field("info_hash", &"<redacted>")
            .field("tracker_count", &self.tracker_count)
            .finish()
    }
}

fn normalize_info_hash(value: &str) -> Option<String> {
    let hash = value.rsplit(':').find(|part| !part.is_empty())?;
    if !value
        .get(..value.len() - hash.len())
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case("urn:btih:"))
    {
        return None;
    }
    if hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Some(hash.to_ascii_lowercase());
    }
    if hash.len() == 32
        && hash
            .bytes()
            .all(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'2'..=b'7'))
    {
        return Some(hash.to_ascii_uppercase());
    }
    None
}

/// One file in a resolved torrent. Names are display-safe; the index is the
/// rqbit `stream/{index}` selector.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFile {
    pub index: usize,
    pub name: String,
    pub size: u64,
    pub playable: bool,
}

/// What the torrent client reports after metadata resolution.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TorrentFileMeta {
    pub index: usize,
    pub name: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct TorrentMetadata {
    /// Optional torrent title, preferred over the magnet's `dn`.
    pub title: Option<String>,
    pub files: Vec<TorrentFileMeta>,
}

impl TorrentFile {
    fn from_meta(meta: TorrentFileMeta) -> Self {
        Self {
            index: meta.index,
            name: sanitize_label(&meta.name, &format!("file {}", meta.index)),
            size: meta.size,
            playable: is_playable(&meta.name),
        }
    }
}

fn is_playable(name: &str) -> bool {
    Path::new(name)
        .extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| {
            let ext = ext.to_ascii_lowercase();
            ext != "m3u" && ext != "m3u8" && MEDIA_EXTS.contains(&ext.as_str())
        })
        .unwrap_or(false)
}

/// Injected transfer status. `percent` is 0..=100 and is clamped by the model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TorrentProgress {
    pub peers: u32,
    pub bytes_per_sec: u64,
    pub percent: f32,
    pub eta: Option<Duration>,
}

impl TorrentProgress {
    fn clamped(self) -> Self {
        Self {
            percent: self.percent.clamp(0.0, 100.0),
            ..self
        }
    }
}

impl Default for TorrentProgress {
    fn default() -> Self {
        Self {
            peers: 0,
            bytes_per_sec: 0,
            percent: 0.0,
            eta: None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MagnetId(u64);

/// Work the caller performs outside the model: fetch metadata from the torrent
/// client and keep the cancel token for that worker.
#[derive(Debug, Clone)]
pub struct FetchRequest {
    id: MagnetId,
    source: MagnetSource,
    cancel: CancelToken,
}

impl FetchRequest {
    pub fn id(&self) -> MagnetId {
        self.id
    }

    pub fn source(&self) -> &MagnetSource {
        &self.source
    }

    pub fn magnet(&self) -> &str {
        self.source.as_str()
    }

    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }
}

/// What the caller needs to start playback after file selection.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayRequest {
    pub file_indices: Vec<usize>,
    pub title: String,
}

/// Failure categories mapped to [`playback_errors`] issue kinds.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MagnetError {
    InvalidMagnet,
    NoPeers,
    MetadataTimeout,
    UnsupportedContainer,
    Stalled,
    Backend(String),
}

impl MagnetError {
    /// Classify a worker message without trusting it to be safe to display.
    pub fn from_message(message: &str) -> Self {
        let lower = message.to_ascii_lowercase();
        if lower.contains("invalid magnet") || lower.contains("invalid btih") {
            Self::InvalidMagnet
        } else if lower.contains("no peer") {
            Self::NoPeers
        } else if lower.contains("unsupported container")
            || lower.contains("invalid container")
            || lower.contains("no playable")
            || lower.contains("no media")
        {
            Self::UnsupportedContainer
        } else if lower.contains("timed out") || lower.contains("timeout") {
            Self::MetadataTimeout
        } else {
            Self::Backend(scrub_passkeys(&redact_urls_in_text(message)))
        }
    }

    pub fn issue(&self) -> PlaybackIssue {
        match self {
            Self::InvalidMagnet => classify("invalid magnet link; check the address and retry"),
            Self::NoPeers => classify("magnet has no peers; check the connection and retry"),
            Self::MetadataTimeout => classify("metadata request timed out before any peer replied"),
            Self::UnsupportedContainer => classify("unsupported container: invalid container"),
            Self::Stalled => classify("download stalled: connection timed out with no progress"),
            Self::Backend(message) => classify(message),
        }
    }
}

/// Remove passkey-style values that generic URL redaction does not recognize.
fn scrub_passkeys(text: &str) -> String {
    let mut out = String::new();
    let mut skip_next = false;
    for token in text.split_whitespace() {
        if skip_next {
            out.push_str(" <redacted>");
            skip_next = false;
            continue;
        }
        let key = token
            .split_once(['=', ':'])
            .map(|(key, _)| key)
            .unwrap_or(token)
            .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
            .to_ascii_lowercase();
        if key.contains("passkey") {
            if token.contains(['=', ':']) {
                out.push_str(" passkey=<redacted>");
            } else {
                out.push_str(" passkey <redacted>");
                skip_next = true;
            }
            continue;
        }
        out.push(' ');
        out.push_str(token);
    }
    out.trim().to_owned()
}

#[derive(Debug)]
pub enum MagnetState {
    Parsing {
        source: MagnetSource,
        info: MagnetInfo,
    },
    FetchingMetadata {
        source: MagnetSource,
        info: MagnetInfo,
        id: MagnetId,
        cancel: CancelToken,
    },
    SelectingFiles {
        source: MagnetSource,
        info: MagnetInfo,
        id: MagnetId,
        files: Vec<TorrentFile>,
        selected: Vec<usize>,
    },
    Buffering {
        source: MagnetSource,
        info: MagnetInfo,
        id: MagnetId,
        files: Vec<TorrentFile>,
        selected: Vec<usize>,
        progress: TorrentProgress,
        last_progress_at: Instant,
        last_progress_percent: f32,
    },
    Playing {
        source: MagnetSource,
        info: MagnetInfo,
        id: MagnetId,
        files: Vec<TorrentFile>,
        selected: Vec<usize>,
        progress: TorrentProgress,
        last_progress_at: Instant,
        last_progress_percent: f32,
    },
    Error {
        source: Option<MagnetSource>,
        issue: PlaybackIssue,
    },
    Cancelled {
        source: Option<MagnetSource>,
    },
}

impl MagnetState {
    fn source(&self) -> Option<&MagnetSource> {
        match self {
            Self::Parsing { source, .. }
            | Self::FetchingMetadata { source, .. }
            | Self::SelectingFiles { source, .. }
            | Self::Buffering { source, .. }
            | Self::Playing { source, .. } => Some(source),
            Self::Error { source, .. } | Self::Cancelled { source } => source.as_ref(),
        }
    }

    fn info(&self) -> Option<&MagnetInfo> {
        match self {
            Self::Parsing { info, .. }
            | Self::FetchingMetadata { info, .. }
            | Self::SelectingFiles { info, .. }
            | Self::Buffering { info, .. }
            | Self::Playing { info, .. } => Some(info),
            Self::Error { .. } | Self::Cancelled { .. } => None,
        }
    }
}

/// Headless magnet session. Every worker result carries its [`MagnetId`] so a
/// late response, progress tick, or failure cannot replace a newer session.
#[derive(Debug)]
pub struct MagnetSession {
    state: MagnetState,
    config: MagnetConfig,
    next_id: u64,
}

impl MagnetSession {
    pub fn new(config: MagnetConfig) -> Self {
        Self {
            state: MagnetState::Cancelled { source: None },
            config,
            next_id: 0,
        }
    }

    pub fn state(&self) -> &MagnetState {
        &self.state
    }

    pub fn source(&self) -> Option<&MagnetSource> {
        self.state.source()
    }

    pub fn info(&self) -> Option<&MagnetInfo> {
        self.state.info()
    }

    /// Redacted label for the current magnet; safe for any UI surface.
    pub fn display_label(&self) -> Option<String> {
        self.source().map(MagnetSource::display)
    }

    pub fn display_name(&self) -> &str {
        self.info()
            .map(|info| info.display_name.as_str())
            .unwrap_or(FALLBACK_NAME)
    }

    pub fn files(&self) -> &[TorrentFile] {
        match &self.state {
            MagnetState::SelectingFiles { files, .. }
            | MagnetState::Buffering { files, .. }
            | MagnetState::Playing { files, .. } => files,
            _ => &[],
        }
    }

    pub fn selected(&self) -> &[usize] {
        match &self.state {
            MagnetState::SelectingFiles { selected, .. }
            | MagnetState::Buffering { selected, .. }
            | MagnetState::Playing { selected, .. } => selected,
            _ => &[],
        }
    }

    pub fn progress(&self) -> Option<&TorrentProgress> {
        match &self.state {
            MagnetState::Buffering { progress, .. } | MagnetState::Playing { progress, .. } => {
                Some(progress)
            }
            _ => None,
        }
    }

    /// Buffered percent, or zero before buffering starts.
    pub fn buffer_percent(&self) -> f32 {
        self.progress()
            .map(|progress| progress.percent)
            .unwrap_or(0.0)
    }

    pub fn issue(&self) -> Option<&PlaybackIssue> {
        match &self.state {
            MagnetState::Error { issue, .. } => Some(issue),
            _ => None,
        }
    }

    fn active_id(&self) -> Option<MagnetId> {
        match &self.state {
            MagnetState::FetchingMetadata { id, .. }
            | MagnetState::SelectingFiles { id, .. }
            | MagnetState::Buffering { id, .. }
            | MagnetState::Playing { id, .. } => Some(*id),
            _ => None,
        }
    }

    fn cancel_pending(&self) {
        if let MagnetState::FetchingMetadata { cancel, .. } = &self.state {
            cancel.cancel();
        }
    }

    /// Validate a pasted magnet before replacing a pending session.
    pub fn paste(&mut self, input: &str) -> Result<MagnetInfo, String> {
        let source = MagnetSource::parse(input)?;
        let info = MagnetInfo::parse(&source)?;
        self.cancel_pending();
        self.state = MagnetState::Parsing {
            source,
            info: info.clone(),
        };
        Ok(info)
    }

    pub fn begin_fetch(&mut self) -> Result<FetchRequest, String> {
        let (source, info) = match &self.state {
            MagnetState::Parsing { source, info } => (source.clone(), info.clone()),
            _ => return Err("paste a magnet link before fetching metadata".to_owned()),
        };
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| "magnet request IDs exhausted".to_owned())?;
        let id = MagnetId(self.next_id);
        let cancel = CancelToken::new();
        self.state = MagnetState::FetchingMetadata {
            source: source.clone(),
            info,
            id,
            cancel: cancel.clone(),
        };
        Ok(FetchRequest { id, source, cancel })
    }

    /// Install resolved files and default to the largest playable one.
    /// Returns false for a stale or cancelled fetch.
    pub fn fetch_succeeded(&mut self, id: MagnetId, metadata: TorrentMetadata) -> bool {
        let (source, info, cancel) = match &self.state {
            MagnetState::FetchingMetadata {
                id: active,
                source,
                info,
                cancel,
            } if *active == id => (source.clone(), info.clone(), cancel.clone()),
            _ => return false,
        };
        if cancel.is_cancelled() {
            self.state = MagnetState::Cancelled {
                source: Some(source),
            };
            return false;
        }
        let mut files: Vec<TorrentFile> = metadata
            .files
            .into_iter()
            .map(TorrentFile::from_meta)
            .collect();
        files.sort_by_key(|file| file.index);
        let default = files
            .iter()
            .filter(|file| file.playable)
            .max_by_key(|file| file.size)
            .map(|file| file.index);
        let Some(default) = default else {
            self.state = MagnetState::Error {
                source: Some(source),
                issue: MagnetError::UnsupportedContainer.issue(),
            };
            return true;
        };
        let info = match metadata.title {
            Some(title) => MagnetInfo {
                display_name: sanitize_label(&title, &info.display_name),
                ..info
            },
            None => info,
        };
        self.state = MagnetState::SelectingFiles {
            source,
            info,
            id,
            files,
            selected: vec![default],
        };
        true
    }

    /// Toggle one playable file. Returns false outside file selection.
    pub fn toggle_file(&mut self, index: usize) -> bool {
        let MagnetState::SelectingFiles {
            files, selected, ..
        } = &mut self.state
        else {
            return false;
        };
        let Some(file) = files.iter().find(|file| file.index == index) else {
            return false;
        };
        if !file.playable {
            return false;
        }
        if let Some(position) = selected.iter().position(|selected| *selected == index) {
            selected.remove(position);
        } else {
            selected.push(index);
            selected.sort_unstable();
        }
        true
    }

    /// Move from file selection to buffering with the current selection.
    pub fn confirm_selection(&mut self, now: Instant) -> Result<PlayRequest, String> {
        let (source, info, id, files, selected) = match &self.state {
            MagnetState::SelectingFiles {
                source,
                info,
                id,
                files,
                selected,
            } => (
                source.clone(),
                info.clone(),
                *id,
                files.clone(),
                selected.clone(),
            ),
            _ => return Err("resolve torrent metadata before choosing files".to_owned()),
        };
        if selected.is_empty() {
            return Err("select at least one file before playing".to_owned());
        }
        let request = PlayRequest {
            file_indices: selected.clone(),
            title: info.display_name.clone(),
        };
        self.state = MagnetState::Buffering {
            source,
            info,
            id,
            files,
            selected,
            progress: TorrentProgress::default(),
            last_progress_at: now,
            last_progress_percent: 0.0,
        };
        Ok(request)
    }

    /// Inject one worker progress update. Returns false for a stale session.
    pub fn update_progress(
        &mut self,
        id: MagnetId,
        progress: TorrentProgress,
        now: Instant,
    ) -> bool {
        let progress = progress.clamped();
        match &mut self.state {
            MagnetState::Buffering {
                id: active,
                progress: slot,
                last_progress_at,
                last_progress_percent,
                ..
            }
            | MagnetState::Playing {
                id: active,
                progress: slot,
                last_progress_at,
                last_progress_percent,
                ..
            } if *active == id => {
                if progress.percent > *last_progress_percent + PROGRESS_EPSILON
                    || progress.bytes_per_sec > 0
                {
                    *last_progress_percent = progress.percent.max(*last_progress_percent);
                    *last_progress_at = now;
                }
                *slot = progress;
            }
            _ => return false,
        }
        if let MagnetState::Buffering {
            progress,
            source,
            info,
            id,
            files,
            selected,
            last_progress_at,
            last_progress_percent,
        } = &self.state
        {
            if progress.percent >= self.config.ready_percent {
                self.state = MagnetState::Playing {
                    source: source.clone(),
                    info: info.clone(),
                    id: *id,
                    files: files.clone(),
                    selected: selected.clone(),
                    progress: *progress,
                    last_progress_at: *last_progress_at,
                    last_progress_percent: *last_progress_percent,
                };
            }
        }
        true
    }

    /// Fail a worker or transfer. Stale IDs cannot replace the current state.
    pub fn fail(&mut self, id: MagnetId, error: MagnetError) -> bool {
        if self.active_id() != Some(id) {
            return false;
        }
        let source = self.source().cloned();
        self.state = MagnetState::Error {
            source,
            issue: error.issue(),
        };
        true
    }

    pub fn fetch_failed(&mut self, id: MagnetId, message: &str) -> bool {
        self.fail(id, MagnetError::from_message(message))
    }

    /// True when buffering/playing has made no progress within the window.
    /// Transitions to an error so the front end can offer retry/cancel.
    pub fn check_stall(&mut self, now: Instant) -> bool {
        let (last_at, peers) = match &self.state {
            MagnetState::Buffering {
                last_progress_at,
                progress,
                ..
            }
            | MagnetState::Playing {
                last_progress_at,
                progress,
                ..
            } => (*last_progress_at, progress.peers),
            _ => return false,
        };
        let stalled = now
            .checked_duration_since(last_at)
            .is_some_and(|age| age >= self.config.stall_window);
        if stalled {
            let source = self.source().cloned();
            let error = if peers == 0 {
                MagnetError::NoPeers
            } else {
                MagnetError::Stalled
            };
            self.state = MagnetState::Error {
                source,
                issue: error.issue(),
            };
        }
        stalled
    }

    pub fn cancel(&mut self) -> bool {
        if matches!(self.state, MagnetState::Cancelled { .. }) {
            return false;
        }
        self.cancel_pending();
        let source = self.source().cloned();
        self.state = MagnetState::Cancelled { source };
        true
    }

    /// Retry from an error or cancellation, reusing the original magnet.
    pub fn retry(&mut self) -> Result<MagnetInfo, String> {
        let (source, info) = match &self.state {
            MagnetState::Error {
                source: Some(source),
                ..
            }
            | MagnetState::Cancelled {
                source: Some(source),
            } => (source.clone(), self.info().cloned()),
            _ => return Err("retry is available after an error or cancellation".to_owned()),
        };
        let info = match info {
            Some(info) => info,
            None => MagnetInfo::parse(&source)?,
        };
        self.state = MagnetState::Parsing {
            source,
            info: info.clone(),
        };
        Ok(info)
    }
}

/// Decode `dn`/file names without trusting them to be display-safe.
fn percent_decode(value: &str) -> String {
    let bytes = value.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%'
            && index + 2 < bytes.len()
            && hex_value(bytes[index + 1]).is_some()
            && hex_value(bytes[index + 2]).is_some()
        {
            out.push(
                hex_value(bytes[index + 1]).unwrap() << 4 | hex_value(bytes[index + 2]).unwrap(),
            );
            index += 3;
        } else {
            out.push(bytes[index]);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

/// Keep only plain, bounded text: no URLs, credentials, controls, bidi marks,
/// path separators or quoting that could be read as a separate instruction.
pub fn sanitize_label(raw: &str, fallback: &str) -> String {
    let lower = raw.to_ascii_lowercase();
    if raw.contains("://")
        || raw.contains('@')
        || raw.contains(['?', '#', '&', '=', '\\'])
        || lower.contains("passkey")
        || lower.contains("password")
        || lower.contains("secret")
        || lower.contains("token")
    {
        return fallback.to_owned();
    }
    let mut out = String::new();
    let mut count = 0usize;
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || matches!(ch as u32, 0x202A..=0x202E | 0x2066..=0x2069) {
            pending_space = !out.is_empty();
            continue;
        }
        if ch.is_whitespace() || matches!(ch, '/' | '<' | '>' | '"' | '\'' | '`') {
            pending_space = !out.is_empty();
            continue;
        }
        if count == MAX_LABEL_CHARS {
            break;
        }
        if pending_space {
            out.push(' ');
            count += 1;
            pending_space = false;
        }
        out.push(ch);
        count += 1;
    }
    let out = out.trim().to_owned();
    if out.is_empty() {
        fallback.to_owned()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_errors::PlaybackIssueKind;

    const HEX_HASH: &str = "0123456789abcdef0123456789abcdef01234567";
    const BASE32_HASH: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZ234567";
    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Summer%20Movie%201080p&tr=https%3A%2F%2Ftracker.example%2Fannounce&tr=udp%3A%2F%2Fseed.example%3A1337%2Fannounce";
    const SECRET_MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Movie&tr=https%3A%2F%2Fuser%3Apass%40tracker.example%2Fannounce%3Fpasskey%3DSECRETKEY";

    fn metadata() -> TorrentMetadata {
        TorrentMetadata {
            title: Some("Resolved title".to_owned()),
            files: vec![
                TorrentFileMeta {
                    index: 0,
                    name: "readme.txt".to_owned(),
                    size: 9_999_999,
                },
                TorrentFileMeta {
                    index: 1,
                    name: "folder/sample.mkv".to_owned(),
                    size: 500,
                },
                TorrentFileMeta {
                    index: 2,
                    name: "feature.mp4".to_owned(),
                    size: 900,
                },
                TorrentFileMeta {
                    index: 3,
                    name: "playlist.m3u8".to_owned(),
                    size: 5_000,
                },
            ],
        }
    }

    fn selecting() -> (MagnetSession, FetchRequest) {
        let mut session = MagnetSession::new(MagnetConfig::default());
        session.paste(MAGNET).unwrap();
        let request = session.begin_fetch().unwrap();
        assert!(session.fetch_succeeded(request.id(), metadata()));
        (session, request)
    }

    fn buffering_at(now: Instant) -> (MagnetSession, FetchRequest) {
        let (mut session, request) = selecting();
        session.confirm_selection(now).unwrap();
        (session, request)
    }

    #[test]
    fn parses_safe_magnet_facts_and_rejects_bad_links() {
        let mut session = MagnetSession::new(MagnetConfig::default());
        let info = session.paste(MAGNET).unwrap();
        assert_eq!(info.display_name(), "Summer Movie 1080p");
        assert_eq!(info.info_hash(), HEX_HASH);
        assert_eq!(info.tracker_count(), 2);
        assert_eq!(session.display_name(), "Summer Movie 1080p");
        assert!(matches!(session.state(), MagnetState::Parsing { .. }));

        session
            .paste(&format!("magnet:?xt=urn:btih:{BASE32_HASH}&dn=Base32"))
            .unwrap();
        assert_eq!(session.info().unwrap().info_hash(), BASE32_HASH);
        session
            .paste(&format!(
                "magnet:?xt=urn:btih:{}",
                HEX_HASH.to_ascii_uppercase()
            ))
            .unwrap();
        assert_eq!(session.info().unwrap().info_hash(), HEX_HASH);

        for bad in [
            "magnet:?dn=no-hash",
            "magnet:?xt=urn:btih:not-a-hash",
            "magnet:?xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ23456789",
            &format!("magnet:?xt=urn:btih:{HEX_HASH}&xt=urn:btih:{BASE32_HASH}"),
            "https://example.com/movie.mp4",
            "magnet:?xt=urn:btih:not-a-hash;calc.exe",
        ] {
            assert!(session.paste(bad).is_err(), "should reject {bad:?}");
        }
    }

    #[test]
    fn state_transitions_and_stale_fetch_results() {
        let start = Instant::now();
        let mut session = MagnetSession::new(MagnetConfig::default());
        session.paste(MAGNET).unwrap();
        let first = session.begin_fetch().unwrap();
        assert!(matches!(
            session.state(),
            MagnetState::FetchingMetadata { .. }
        ));
        assert!(session.begin_fetch().is_err());

        // A new paste cancels the old worker and invalidates its results.
        session.paste(SECRET_MAGNET).unwrap();
        assert!(first.cancel_token().is_cancelled());
        let current = session.begin_fetch().unwrap();
        assert_ne!(first.id(), current.id());
        assert!(!session.fetch_succeeded(first.id(), metadata()));
        assert!(!session.fetch_failed(first.id(), "old failure"));
        assert!(matches!(
            session.state(),
            MagnetState::FetchingMetadata { .. }
        ));

        assert!(session.fetch_succeeded(current.id(), metadata()));
        assert!(matches!(
            session.state(),
            MagnetState::SelectingFiles { .. }
        ));
        assert!(!session.fetch_succeeded(current.id(), metadata()));
        assert!(!session.fetch_failed(first.id(), "duplicate failure"));
        let request = session.confirm_selection(start).unwrap();
        assert_eq!(request.title, "Resolved title");
        assert!(matches!(session.state(), MagnetState::Buffering { .. }));
        assert!(session.update_progress(
            current.id(),
            TorrentProgress {
                percent: 100.0,
                ..TorrentProgress::default()
            },
            start
        ));
        assert!(matches!(session.state(), MagnetState::Playing { .. }));
    }

    #[test]
    fn default_selection_is_largest_playable_and_toggles_work() {
        let start = Instant::now();
        let (mut session, request) = selecting();
        assert_eq!(session.selected(), &[2]);
        assert_eq!(session.files()[2].name, "feature.mp4");
        assert_eq!(session.files()[2].size, 900);
        assert_eq!(session.files()[1].name, "folder sample.mkv");
        assert!(!session.files()[0].playable);
        assert!(!session.toggle_file(0), "text files are not playable");
        assert!(!session.toggle_file(99));
        assert!(session.toggle_file(1));
        assert_eq!(session.selected(), &[1, 2]);
        assert!(session.toggle_file(2));
        assert_eq!(session.selected(), &[1]);
        let play = session.confirm_selection(start).unwrap();
        assert_eq!(play.file_indices, [1]);
        assert!(!session.toggle_file(1), "toggles are selection-only");
        assert!(!session.fetch_succeeded(request.id(), metadata()));
    }

    #[test]
    fn empty_selection_and_metadata_without_media_are_errors() {
        let start = Instant::now();
        let (mut session, _) = selecting();
        assert!(session.toggle_file(2));
        assert!(session.confirm_selection(start).is_err());

        let mut session = MagnetSession::new(MagnetConfig::default());
        session.paste(MAGNET).unwrap();
        let request = session.begin_fetch().unwrap();
        assert!(session.fetch_succeeded(
            request.id(),
            TorrentMetadata {
                title: None,
                files: vec![TorrentFileMeta {
                    index: 0,
                    name: "notes.txt".to_owned(),
                    size: 10,
                }],
            }
        ));
        let issue = session.issue().unwrap();
        assert_eq!(issue.kind(), PlaybackIssueKind::UnsupportedContainer);
        assert_eq!(session.display_name(), FALLBACK_NAME);
    }

    #[test]
    fn readiness_threshold_clamps_percent_and_exposes_buffer() {
        let start = Instant::now();
        let (mut session, request) = buffering_at(start);
        assert_eq!(session.buffer_percent(), 0.0);
        assert!(session.update_progress(
            request.id(),
            TorrentProgress {
                peers: 3,
                bytes_per_sec: 1024,
                percent: 4.9,
                eta: Some(Duration::from_secs(30)),
            },
            start
        ));
        assert!(matches!(session.state(), MagnetState::Buffering { .. }));
        assert_eq!(session.buffer_percent(), 4.9);
        assert!(session.update_progress(
            request.id(),
            TorrentProgress {
                percent: 500.0,
                ..TorrentProgress::default()
            },
            start
        ));
        assert!(matches!(session.state(), MagnetState::Playing { .. }));
        assert_eq!(session.buffer_percent(), 100.0);
    }

    #[test]
    fn stall_detection_uses_injected_clock_and_progress() {
        let start = Instant::now();
        let window = Duration::from_secs(15);
        let (mut session, request) = buffering_at(start);
        assert!(!session.check_stall(start + window - Duration::from_secs(1)));
        assert!(session.update_progress(
            request.id(),
            TorrentProgress {
                peers: 2,
                bytes_per_sec: 500,
                percent: 1.0,
                eta: None,
            },
            start + window - Duration::from_secs(1)
        ));
        assert!(!session.check_stall(start + window));
        // No fresh progress: the window starts at the last advancing tick.
        assert!(session.check_stall(start + window + window));
        assert_eq!(
            session.issue().unwrap().kind(),
            PlaybackIssueKind::NetworkTimeout
        );
        assert!(!session.check_stall(start + window + window));

        // A zero-peer stall maps to the magnet/peer issue instead.
        let (mut session, _) = buffering_at(start);
        let id = session.active_id().unwrap();
        session.update_progress(
            id,
            TorrentProgress {
                peers: 0,
                bytes_per_sec: 0,
                percent: 0.0,
                eta: None,
            },
            start,
        );
        assert!(session.check_stall(start + window));
        assert_eq!(
            session.issue().unwrap().kind(),
            PlaybackIssueKind::MagnetUnavailable
        );
    }

    #[test]
    fn cancel_retry_and_stale_updates_cannot_resurrect_work() {
        let start = Instant::now();
        let mut session = MagnetSession::new(MagnetConfig::default());
        session.paste(MAGNET).unwrap();
        let first = session.begin_fetch().unwrap();
        assert!(session.cancel());
        assert!(first.cancel_token().is_cancelled());
        assert!(!session.cancel());
        assert!(matches!(session.state(), MagnetState::Cancelled { .. }));
        assert!(!session.fetch_succeeded(first.id(), metadata()));
        assert!(!session.fetch_failed(first.id(), "late failure"));

        let second = session.retry().unwrap();
        assert_eq!(second.info_hash(), HEX_HASH);
        let retry = session.begin_fetch().unwrap();
        assert_ne!(first.id(), retry.id());
        assert!(session.fetch_succeeded(retry.id(), metadata()));
        session.confirm_selection(start).unwrap();
        assert!(!session.update_progress(first.id(), TorrentProgress::default(), start));
        assert!(!session.fail(first.id(), MagnetError::NoPeers));
        assert!(matches!(session.state(), MagnetState::Buffering { .. }));

        assert!(session.fail(retry.id(), MagnetError::NoPeers));
        assert!(session.retry().is_ok());
        assert!(matches!(session.state(), MagnetState::Parsing { .. }));
        assert!(!session.update_progress(retry.id(), TorrentProgress::default(), start));
    }

    #[test]
    fn errors_map_to_playback_issue_kinds() {
        let cases: &[(MagnetError, PlaybackIssueKind)] = &[
            (
                MagnetError::InvalidMagnet,
                PlaybackIssueKind::MagnetUnavailable,
            ),
            (MagnetError::NoPeers, PlaybackIssueKind::MagnetUnavailable),
            (
                MagnetError::MetadataTimeout,
                PlaybackIssueKind::NetworkTimeout,
            ),
            (
                MagnetError::UnsupportedContainer,
                PlaybackIssueKind::UnsupportedContainer,
            ),
            (MagnetError::Stalled, PlaybackIssueKind::NetworkTimeout),
            (
                MagnetError::from_message("rqbit.exe was not found; install rqbit"),
                PlaybackIssueKind::TorrentUnavailable,
            ),
        ];
        for (error, kind) in cases {
            assert_eq!(error.issue().kind(), *kind, "{error:?}");
        }
        assert_eq!(
            MagnetError::from_message("metadata timed out")
                .issue()
                .kind(),
            PlaybackIssueKind::NetworkTimeout
        );
        assert_eq!(
            MagnetError::from_message("invalid magnet link")
                .issue()
                .kind(),
            PlaybackIssueKind::MagnetUnavailable
        );
    }

    #[test]
    fn display_names_files_and_errors_never_leak_secrets() {
        let (mut session, _) = selecting();
        let shown = session.display_label().unwrap();
        assert_eq!(shown, "magnet:?xt=urn:btih:<redacted>");
        let debug = format!("{session:?}");
        for secret in [
            HEX_HASH,
            "Summer%20Movie",
            "tracker.example",
            "seed.example",
        ] {
            assert!(!shown.contains(secret), "display leaked {secret}");
            assert!(!debug.contains(secret), "debug leaked {secret}");
            assert!(!session.files().iter().any(|f| f.name.contains(secret)));
        }
        assert!(session.display_name().contains("Resolved title"));

        session.paste(SECRET_MAGNET).unwrap();
        let secret_display = session.display_label().unwrap();
        let secret_debug = format!("{session:?}");
        for secret in [HEX_HASH, "user%3Apass", "tracker.example", "SECRETKEY"] {
            assert!(!secret_display.contains(secret), "display leaked {secret}");
            assert!(!secret_debug.contains(secret), "debug leaked {secret}");
        }
        assert_eq!(session.info().unwrap().display_name(), "Movie");

        let mut session = MagnetSession::new(MagnetConfig::default());
        session.paste(MAGNET).unwrap();
        let request = session.begin_fetch().unwrap();
        assert!(session.fetch_failed(
            request.id(),
            "failed https://user:pass@media.example/private?token=abc; passkey=SECRETKEY; magnet was not added"
        ));
        let issue = session.issue().unwrap();
        for secret in ["user:pass", "/private", "SECRETKEY", HEX_HASH] {
            assert!(!issue.detail().contains(secret), "error leaked {secret}");
            assert!(!issue.body().contains(secret), "body leaked {secret}");
            assert!(
                !format!("{session:?}").contains(secret),
                "debug leaked {secret}"
            );
        }
        assert!(issue.detail().contains("<redacted>"));
    }

    #[test]
    fn labels_drop_controls_bidi_marks_paths_and_long_text() {
        let mut session = MagnetSession::new(MagnetConfig::default());
        let dirty = format!(
            "magnet:?xt=urn:btih:{HEX_HASH}&dn={}",
            "A\u{202E}B%1B[31mC/../D%3Ftoken%3Dabc"
        );
        session.paste(&dirty).unwrap();
        let name = session.display_name();
        assert!(!name.contains('\u{202e}'));
        assert!(!name.is_empty());
        assert!(name.chars().all(|ch| !ch.is_control()));

        session
            .paste(&format!(
                "magnet:?xt=urn:btih:{HEX_HASH}&dn={}",
                "x".repeat(MAX_LABEL_CHARS * 2)
            ))
            .unwrap();
        assert_eq!(session.display_name().chars().count(), MAX_LABEL_CHARS);
    }
}
