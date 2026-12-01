//! UI, process, and network-free model for opening a URL and choosing quality.

use std::cmp::Ordering;
use std::fmt;

use crate::settings::BackendKind;
use crate::ytdlp::{
    self, available_qualities, CancelToken, Quality, QualityChoice, YtFormat, YtInfo,
};

const INVALID_SOURCE: &str =
    "unsupported source: enter one http:// or https:// URL or magnet link, not a local path or shell command";
const MAX_ERROR_CHARS: usize = 2048;

/// Validate and normalize one remote source. The raw value is available only
/// through `PromptSource::as_str`; display and debug output are redacted.
#[derive(Clone, PartialEq, Eq)]
pub struct PromptSource {
    value: String,
}

/// Magnets copied from HTML often arrive with `&amp;` (or numeric entities)
/// instead of `&`; normalize those before validation and torrent handoff.
pub fn normalize_magnet(input: &str) -> String {
    input
        .trim()
        .replace("&amp;", "&")
        .replace("&#38;", "&")
        .replace("&#x26;", "&")
}

impl PromptSource {
    pub fn parse(input: &str) -> Result<Self, String> {
        let input = input.trim();
        let normalized;
        let input = if input
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:?"))
        {
            normalized = normalize_magnet(input);
            normalized.as_str()
        } else {
            input
        };
        if input.is_empty()
            || input.len() > ytdlp::MAX_URL_LEN
            || input.chars().any(char::is_control)
            || input.chars().any(char::is_whitespace)
        {
            return Err(INVALID_SOURCE.to_owned());
        }
        if input
            .get(..8)
            .is_some_and(|scheme| scheme.eq_ignore_ascii_case("magnet:?"))
        {
            validate_magnet(&input[8..])?;
            return Ok(Self {
                value: format!("magnet:?{}", &input[8..]),
            });
        }
        let url = ytdlp::normalize_url(input)?;
        let (scheme, rest) = url.split_once("://").expect("validated URL scheme");
        Ok(Self {
            value: format!("{}://{rest}", scheme.to_ascii_lowercase()),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.value
    }

    pub fn is_magnet(&self) -> bool {
        self.value.starts_with("magnet:?")
    }

    pub fn display(&self) -> String {
        ytdlp::redacted_url(&self.value)
    }
}

impl fmt::Debug for PromptSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("PromptSource")
            .field(&self.display())
            .finish()
    }
}

impl fmt::Display for PromptSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.display())
    }
}

pub fn normalize_source(input: &str) -> Result<PromptSource, String> {
    PromptSource::parse(input)
}

pub fn is_supported_source(input: &str) -> bool {
    PromptSource::parse(input).is_ok()
}

/// Redact an HTTP(S) path, query, fragment, credentials, or magnet parameters.
pub fn redact_url(input: &str) -> String {
    ytdlp::redacted_url(input.trim())
}

#[cfg(test)]
mod magnet_normalization_tests {
    use super::*;

    #[test]
    fn html_escaped_magnets_normalize_before_validation() {
        let escaped = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&amp;dn=Movie%20Name&amp;tr=udp%3A%2F%2Ftracker.test%3A80";
        let source = PromptSource::parse(escaped).expect("escaped magnet");
        assert!(source.is_magnet());
        assert!(source.as_str().contains("&dn=Movie%20Name"));
        assert!(!source.as_str().contains("&amp;"));
        assert_eq!(
            normalize_magnet(" magnet:?xt=urn:btih:a&amp;dn=b "),
            "magnet:?xt=urn:btih:a&dn=b"
        );
    }
}

fn validate_magnet(rest: &str) -> Result<(), String> {
    if rest.is_empty()
        || rest.contains([
            '\\', '\'', '"', '`', '<', '>', '|', '{', '}', '^', ';', '$', '#',
        ])
    {
        return Err(INVALID_SOURCE.to_owned());
    }
    let mut found_info_hash = false;
    for parameter in rest.split('&') {
        let (name, value) = parameter
            .split_once('=')
            .ok_or_else(|| INVALID_SOURCE.to_owned())?;
        if name.is_empty()
            || !name.bytes().all(|byte| {
                byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-' | b'~')
            })
            || !valid_percent_encoding(value)
        {
            return Err(INVALID_SOURCE.to_owned());
        }
        if name.eq_ignore_ascii_case("xt") {
            if found_info_hash || !valid_info_hash(value) {
                return Err(INVALID_SOURCE.to_owned());
            }
            found_info_hash = true;
        }
    }
    if !found_info_hash {
        return Err(INVALID_SOURCE.to_owned());
    }
    Ok(())
}

fn valid_percent_encoding(value: &str) -> bool {
    let bytes = value.as_bytes();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            if bytes
                .get(index + 1..=index + 2)
                .is_none_or(|digits| !digits.iter().all(u8::is_ascii_hexdigit))
            {
                return false;
            }
            index += 3;
        } else {
            index += 1;
        }
    }
    true
}

fn valid_info_hash(value: &str) -> bool {
    let Some((urn, rest)) = value.split_once(':') else {
        return false;
    };
    let Some((kind, hash)) = rest.split_once(':') else {
        return false;
    };
    if !urn.eq_ignore_ascii_case("urn") || !kind.eq_ignore_ascii_case("btih") {
        return false;
    }
    (hash.len() == 40 && hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
        || (hash.len() == 32
            && hash
                .bytes()
                .all(|byte| byte.is_ascii_alphabetic() || matches!(byte, b'2'..=b'7')))
}

/// Display details for one exact yt-dlp choice. `selection` retains the exact
/// native/mpv format IDs and headers needed by the playback caller.
#[derive(Debug, Clone, PartialEq)]
pub struct FormatChoice {
    pub quality: Quality,
    pub label: String,
    pub height: Option<u32>,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub fps: Option<f64>,
    pub size: Option<u64>,
    pub size_is_estimate: bool,
    selection: QualityChoice,
}

impl FormatChoice {
    pub fn from_metadata(info: &YtInfo, backend: BackendKind) -> Result<Vec<FormatChoice>, String> {
        Ok(available_qualities(info, backend)?
            .into_iter()
            .map(|selection| Self::from_selection(selection, info))
            .collect())
    }

    fn from_selection(selection: QualityChoice, info: &YtInfo) -> Self {
        let video = selection
            .mpv_video_format_id
            .as_deref()
            .filter(|_| !selection.is_audio_only())
            .and_then(|id| find_format(info, id));
        let audio = selection
            .mpv_audio_format_id
            .as_deref()
            .and_then(|id| find_format(info, id))
            .or_else(|| video.filter(|format| format.has_audio));
        let (size, size_is_estimate) = match (video, audio) {
            (Some(video), Some(audio)) if video.format_id != audio.format_id => {
                let size = video
                    .filesize
                    .zip(audio.filesize)
                    .and_then(|(video, audio)| video.checked_add(audio));
                // Merged output size differs from the sum of component streams.
                (size, size.is_some())
            }
            (Some(format), _) | (None, Some(format)) => {
                (format.filesize, format.filesize_is_estimate)
            }
            (None, None) => (None, false),
        };
        Self {
            quality: selection.quality,
            label: selection.label.clone(),
            height: selection.height,
            video_codec: video.map(|format| format.vcodec.clone()),
            audio_codec: audio.map(|format| format.acodec.clone()),
            fps: video.and_then(|format| format.fps),
            size,
            size_is_estimate,
            selection,
        }
    }

    pub fn resolution(&self) -> &str {
        &self.label
    }

    pub fn quality_choice(&self) -> &QualityChoice {
        &self.selection
    }

    pub fn into_quality_choice(self) -> QualityChoice {
        self.selection
    }
}

fn find_format<'a>(info: &'a YtInfo, id: &str) -> Option<&'a YtFormat> {
    info.formats.iter().find(|format| format.format_id == id)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RequestId(u64);

/// Work a caller must perform outside this model. Cancelling the token is safe
/// to forward to a worker; completing a request never performs I/O here.
#[derive(Debug, Clone)]
pub struct ResolveRequest {
    id: RequestId,
    source: PromptSource,
    cancel: CancelToken,
}

impl ResolveRequest {
    pub fn id(&self) -> RequestId {
        self.id
    }

    pub fn source(&self) -> &PromptSource {
        &self.source
    }

    pub fn url(&self) -> &str {
        self.source.as_str()
    }

    pub fn cancel_token(&self) -> &CancelToken {
        &self.cancel
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct ConfirmedPrompt {
    pub source: PromptSource,
    pub choice: QualityChoice,
}

#[derive(Debug)]
pub enum PromptState {
    Input {
        source: Option<PromptSource>,
    },
    Resolving {
        source: PromptSource,
        request_id: RequestId,
        cancel: CancelToken,
    },
    Choose {
        source: PromptSource,
        choices: Vec<FormatChoice>,
        selected: usize,
    },
    Confirmed(ConfirmedPrompt),
    Cancelled {
        source: Option<PromptSource>,
    },
    Error {
        source: PromptSource,
        message: String,
    },
}

/// Headless URL prompt state machine. A request ID and cancellation token keep
/// late worker results from replacing newer input or reopening a cancelled prompt.
#[derive(Debug)]
pub struct UrlPromptModel {
    state: PromptState,
    default_height: Option<u32>,
    next_request_id: u64,
}

impl UrlPromptModel {
    pub fn new(default_height: Option<u32>) -> Self {
        Self {
            state: PromptState::Input { source: None },
            default_height,
            next_request_id: 0,
        }
    }

    pub fn state(&self) -> &PromptState {
        &self.state
    }

    pub fn source(&self) -> Option<&PromptSource> {
        match &self.state {
            PromptState::Input { source } | PromptState::Cancelled { source } => source.as_ref(),
            PromptState::Resolving { source, .. }
            | PromptState::Choose { source, .. }
            | PromptState::Confirmed(ConfirmedPrompt { source, .. })
            | PromptState::Error { source, .. } => Some(source),
        }
    }

    pub fn display_url(&self) -> Option<String> {
        self.source().map(PromptSource::display)
    }

    /// Validate pasted text before changing state, so a bad paste cannot destroy
    /// a valid pending request.
    pub fn paste(&mut self, input: &str) -> Result<(), String> {
        let source = PromptSource::parse(input)?;
        self.cancel_pending();
        self.state = PromptState::Input {
            source: Some(source),
        };
        Ok(())
    }

    pub fn begin_resolve(&mut self) -> Result<ResolveRequest, String> {
        let source = match &self.state {
            PromptState::Input {
                source: Some(source),
            } => source.clone(),
            _ => return Err("paste a supported URL or magnet link before resolving".to_owned()),
        };
        self.start(source)
    }

    pub fn retry(&mut self) -> Result<ResolveRequest, String> {
        let source = match &self.state {
            PromptState::Error { source, .. }
            | PromptState::Cancelled {
                source: Some(source),
            } => source.clone(),
            _ => return Err("retry is available after an error or cancellation".to_owned()),
        };
        self.start(source)
    }

    fn start(&mut self, source: PromptSource) -> Result<ResolveRequest, String> {
        self.cancel_pending();
        self.next_request_id = self
            .next_request_id
            .checked_add(1)
            .ok_or_else(|| "URL prompt request IDs exhausted".to_owned())?;
        let id = RequestId(self.next_request_id);
        let cancel = CancelToken::new();
        self.state = PromptState::Resolving {
            source: source.clone(),
            request_id: id,
            cancel: cancel.clone(),
        };
        Ok(ResolveRequest { id, source, cancel })
    }

    pub fn cancel(&mut self) -> bool {
        if matches!(
            self.state,
            PromptState::Cancelled { .. } | PromptState::Confirmed(_)
        ) {
            return false;
        }
        self.cancel_pending();
        let source = self.source().cloned();
        self.state = PromptState::Cancelled { source };
        true
    }

    fn cancel_pending(&self) {
        if let PromptState::Resolving { cancel, .. } = &self.state {
            cancel.cancel();
        }
    }

    /// Returns false for a stale or cancelled response. An empty current result
    /// becomes a retryable error instead of an invented quality list.
    pub fn resolve_succeeded(&mut self, id: RequestId, mut choices: Vec<FormatChoice>) -> bool {
        let PromptState::Resolving {
            source,
            request_id,
            cancel,
        } = &self.state
        else {
            return false;
        };
        if *request_id != id {
            return false;
        }
        if cancel.is_cancelled() {
            self.state = PromptState::Cancelled {
                source: Some(source.clone()),
            };
            return false;
        }
        let source = source.clone();
        if choices.is_empty() {
            self.state = PromptState::Error {
                source,
                message: "yt-dlp returned no usable quality choices; retry".to_owned(),
            };
            return true;
        }
        choices.sort_by(compare_choices);
        let selected = default_selection(&choices, self.default_height);
        self.state = PromptState::Choose {
            source,
            choices,
            selected,
        };
        true
    }

    /// Returns false for a stale or cancelled response.
    pub fn resolve_failed(&mut self, id: RequestId, error: &str) -> bool {
        let PromptState::Resolving {
            source,
            request_id,
            cancel,
        } = &self.state
        else {
            return false;
        };
        if *request_id != id {
            return false;
        }
        if cancel.is_cancelled() {
            self.state = PromptState::Cancelled {
                source: Some(source.clone()),
            };
            return false;
        }
        let source = source.clone();
        let message = safe_error(error);
        self.state = PromptState::Error {
            source,
            message: if message.is_empty() {
                "could not resolve URL metadata; retry".to_owned()
            } else {
                message
            },
        };
        true
    }

    pub fn choices(&self) -> &[FormatChoice] {
        match &self.state {
            PromptState::Choose { choices, .. } => choices,
            _ => &[],
        }
    }

    pub fn selected_choice(&self) -> Option<&FormatChoice> {
        match &self.state {
            PromptState::Choose {
                choices, selected, ..
            } => choices.get(*selected),
            _ => None,
        }
    }

    pub fn selected_quality(&self) -> Option<Quality> {
        match &self.state {
            PromptState::Choose {
                choices, selected, ..
            } => choices.get(*selected).map(|choice| choice.quality),
            PromptState::Confirmed(ConfirmedPrompt { choice, .. }) => Some(choice.quality),
            _ => None,
        }
    }

    pub fn select_quality(&mut self, quality: Quality) -> bool {
        let PromptState::Choose {
            choices, selected, ..
        } = &mut self.state
        else {
            return false;
        };
        let Some(index) = choices.iter().position(|choice| choice.quality == quality) else {
            return false;
        };
        *selected = index;
        true
    }

    pub fn confirm(&mut self) -> Result<ConfirmedPrompt, String> {
        let PromptState::Choose {
            source,
            choices,
            selected,
        } = &self.state
        else {
            return Err("choose a quality before confirming".to_owned());
        };
        let choice = choices
            .get(*selected)
            .ok_or_else(|| "selected quality is no longer available".to_owned())?
            .selection
            .clone();
        let confirmed = ConfirmedPrompt {
            source: source.clone(),
            choice,
        };
        self.state = PromptState::Confirmed(confirmed.clone());
        Ok(confirmed)
    }
}

fn compare_choices(a: &FormatChoice, b: &FormatChoice) -> Ordering {
    match (a.quality, b.quality) {
        (Quality::Best, Quality::Best) => Ordering::Equal,
        (Quality::Best, _) => Ordering::Less,
        (_, Quality::Best) => Ordering::Greater,
        (Quality::AudioOnly, Quality::AudioOnly) => Ordering::Equal,
        (Quality::AudioOnly, _) => Ordering::Greater,
        (_, Quality::AudioOnly) => Ordering::Less,
        _ => b
            .quality
            .height()
            .cmp(&a.quality.height())
            .then_with(|| a.label.cmp(&b.label)),
    }
}

fn default_selection(choices: &[FormatChoice], default_height: Option<u32>) -> usize {
    default_height
        .and_then(|height| {
            choices
                .iter()
                .position(|choice| choice.quality.height() == Some(height))
        })
        .or_else(|| {
            choices
                .iter()
                .position(|choice| choice.quality == Quality::Best)
        })
        .unwrap_or(0)
}

fn safe_error(error: &str) -> String {
    let error = ytdlp::redact_urls_in_text(error);
    let mut result = String::new();
    let mut pending_space = false;
    let mut chars = 0usize;
    for ch in error.chars() {
        if ch.is_control() || matches!(ch as u32, 0x202A..=0x202E | 0x2066..=0x2069) {
            pending_space = !result.is_empty();
            continue;
        }
        if ch.is_whitespace() {
            pending_space = !result.is_empty();
            continue;
        }
        if chars == MAX_ERROR_CHARS {
            break;
        }
        if pending_space {
            result.push(' ');
            chars += 1;
            pending_space = false;
        }
        result.push(ch);
        chars += 1;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const URL: &str = "https://example.com/watch?v=abc123";
    const HASH: &str = "0123456789abcdef0123456789abcdef01234567";
    const MAGNET: &str = "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&dn=Example%20video&tr=https%3A%2F%2Ftracker.example%2Fannounce";

    fn format(id: &str, height: Option<u64>, video: bool, audio: bool, protocol: &str) -> Value {
        json!({
            "format_id": id,
            "height": height,
            "width": height.map(|height| height * 16 / 9),
            "vcodec": if video { "h264" } else { "none" },
            "acodec": if audio { "aac" } else { "none" },
            "ext": "mp4",
            "protocol": protocol,
            "filesize": 10_000_000,
            "tbr": height.unwrap_or(128) as f64,
            "url": format!("https://media.example.com/{id}.mp4"),
        })
    }

    fn choices() -> Vec<FormatChoice> {
        let info = ytdlp::parse_metadata(
            &json!({
                "formats": [
                    format("audio", None, false, true, "https"),
                    format("p720", Some(720), true, true, "https"),
                    format("p1080", Some(1080), true, true, "https")
                ]
            })
            .to_string(),
        )
        .unwrap();
        FormatChoice::from_metadata(&info, BackendKind::Mpv).unwrap()
    }

    fn resolving_model(default_height: Option<u32>) -> (UrlPromptModel, ResolveRequest) {
        let mut model = UrlPromptModel::new(default_height);
        model.paste(URL).unwrap();
        let request = model.begin_resolve().unwrap();
        (model, request)
    }

    #[test]
    fn validates_and_normalizes_one_url_or_magnet() {
        let url = normalize_source(" \nHTTPS://Example.com/watch?v=a&b=c\t").unwrap();
        assert_eq!(url.as_str(), "https://Example.com/watch?v=a&b=c");
        assert!(!url.is_magnet());

        let magnet = normalize_source(&format!(" \n{}\t", MAGNET)).unwrap();
        assert_eq!(magnet.as_str(), MAGNET);
        assert!(magnet.is_magnet());
        assert!(normalize_source("magnet:?xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ234567").is_ok());

        for input in [
            "",
            "video.mp4",
            r"C:\media\video.mp4",
            r"\\server\share\video.mp4",
            "file:///C:/media/video.mp4",
            "ftp://example.com/video",
            "https://example.com/a https://example.com/b",
            "https://example.com/watch && calc.exe",
            "https://example.com/$(calc.exe)",
            "https://user:password@example.com/video",
            "magnet:?dn=missing-hash",
            "magnet:?xt=urn:btih:not-a-hash",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&xt=urn:btih:ABCDEFGHIJKLMNOPQRSTUVWXYZ234567",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567&tr=%ZZ",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567;calc.exe",
            "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567\nhttps://example.com",
        ] {
            assert!(normalize_source(input).is_err(), "should reject {input:?}");
        }
    }

    #[test]
    fn choices_are_ordered_and_default_to_the_saved_height() {
        let (mut model, request) = resolving_model(Some(720));
        let mut resolved = choices();
        resolved.reverse();
        assert!(model.resolve_succeeded(request.id(), resolved));
        assert_eq!(
            model
                .choices()
                .iter()
                .map(|choice| choice.quality)
                .collect::<Vec<_>>(),
            [
                Quality::Best,
                Quality::P1080,
                Quality::P720,
                Quality::AudioOnly
            ]
        );
        assert_eq!(model.selected_quality(), Some(Quality::P720));
        assert!(model.select_quality(Quality::P1080));
        let confirmed = model.confirm().unwrap();
        assert_eq!(confirmed.source.as_str(), URL);
        assert_eq!(confirmed.choice.quality, Quality::P1080);
        assert!(matches!(model.state(), PromptState::Confirmed(_)));

        let (mut model, request) = resolving_model(Some(1440));
        assert!(model.resolve_succeeded(request.id(), choices()));
        assert_eq!(model.selected_quality(), Some(Quality::Best));
    }

    #[test]
    fn format_details_keep_codecs_fps_and_exact_or_estimated_size() {
        let info = ytdlp::parse_metadata(
            &json!({
                "formats": [
                    {
                        "format_id": "video1080", "height": 1080, "width": 1920,
                        "vcodec": "av01.0", "acodec": "none", "ext": "webm",
                        "protocol": "http_dash_segments", "filesize_approx": 1200,
                        "fps": 59.94, "url": "https://media.example.com/video"
                    },
                    {
                        "format_id": "audio", "vcodec": "none", "acodec": "opus",
                        "ext": "webm", "protocol": "http_dash_segments", "filesize": 128,
                        "url": "https://media.example.com/audio"
                    },
                    {
                        "format_id": "prog720", "height": 720, "width": 1280,
                        "vcodec": "h264", "acodec": "aac", "ext": "mp4",
                        "protocol": "https", "filesize": 4096, "fps": 30.0,
                        "url": "https://media.example.com/progressive"
                    }
                ]
            })
            .to_string(),
        )
        .unwrap();
        let choices = FormatChoice::from_metadata(&info, BackendKind::Mpv).unwrap();
        let video = choices
            .iter()
            .find(|choice| choice.quality == Quality::P1080)
            .unwrap();
        assert_eq!(video.resolution(), "1080p (1920x1080, webm)");
        assert_eq!(video.video_codec.as_deref(), Some("av01.0"));
        assert_eq!(video.audio_codec.as_deref(), Some("opus"));
        assert_eq!(video.fps, Some(59.94));
        assert_eq!(video.size, Some(1328));
        assert!(video.size_is_estimate);
        assert_eq!(
            video.quality_choice().mpv_selector().unwrap(),
            "video1080+audio"
        );

        let progressive = choices
            .iter()
            .find(|choice| choice.quality == Quality::P720)
            .unwrap();
        assert_eq!(progressive.size, Some(4096));
        assert!(!progressive.size_is_estimate);
    }

    #[test]
    fn cancel_invalidates_the_worker_and_retry_uses_the_same_source() {
        let mut model = UrlPromptModel::new(None);
        model.paste(MAGNET).unwrap();
        let first = model.begin_resolve().unwrap();
        assert!(model.cancel());
        assert!(first.cancel_token().is_cancelled());
        assert!(matches!(model.state(), PromptState::Cancelled { .. }));
        assert!(!model.resolve_succeeded(first.id(), choices()));
        assert!(!model.resolve_failed(first.id(), "late failure"));
        assert!(matches!(model.state(), PromptState::Cancelled { .. }));

        let second = model.retry().unwrap();
        assert_ne!(first.id(), second.id());
        assert_eq!(second.url(), MAGNET);
        assert!(model.resolve_failed(second.id(), "metadata failed"));
        assert!(matches!(model.state(), PromptState::Error { .. }));

        let third = model.retry().unwrap();
        assert_ne!(second.id(), third.id());
        assert!(model.resolve_succeeded(third.id(), choices()));
        assert_eq!(model.selected_quality(), Some(Quality::Best));
    }

    #[test]
    fn stale_responses_cannot_overwrite_new_input_or_the_selection() {
        let mut model = UrlPromptModel::new(Some(720));
        model.paste(URL).unwrap();
        let old = model.begin_resolve().unwrap();
        assert!(model.paste(r"C:\media\video.mp4").is_err());
        assert!(!old.cancel_token().is_cancelled());
        model.paste(MAGNET).unwrap();
        assert!(old.cancel_token().is_cancelled());
        let current = model.begin_resolve().unwrap();

        assert!(!model.resolve_succeeded(old.id(), choices()));
        assert!(!model.resolve_failed(old.id(), "old error"));
        assert!(matches!(
            model.state(),
            PromptState::Resolving { request_id, .. } if *request_id == current.id()
        ));

        assert!(model.resolve_succeeded(current.id(), choices()));
        assert!(model.select_quality(Quality::P1080));
        assert!(!model.resolve_succeeded(old.id(), choices()));
        assert!(!model.resolve_failed(current.id(), "duplicate failure"));
        assert_eq!(model.selected_quality(), Some(Quality::P1080));
        assert_eq!(model.source().unwrap().as_str(), MAGNET);
    }

    #[test]
    fn empty_results_are_retryable_errors() {
        let (mut model, request) = resolving_model(None);
        assert!(model.resolve_succeeded(request.id(), Vec::new()));
        assert!(matches!(
            model.state(),
            PromptState::Error { message, .. } if message.contains("no usable quality")
        ));
        let retry = model.retry().unwrap();
        assert_ne!(request.id(), retry.id());
        assert!(model.resolve_succeeded(retry.id(), choices()));
    }

    #[test]
    fn display_debug_and_errors_redact_url_and_magnet_secrets() {
        let secret_url = "https://media.example.com/private/path?token=url-secret#fragment";
        let mut model = UrlPromptModel::new(None);
        model.paste(secret_url).unwrap();
        let shown = model.display_url().unwrap();
        assert!(shown.contains("media.example.com"));
        for secret in ["/private/path", "url-secret", "fragment"] {
            assert!(!shown.contains(secret), "display leaked {secret}");
            assert!(
                !format!("{model:?}").contains(secret),
                "debug leaked {secret}"
            );
            assert!(!model.source().unwrap().to_string().contains(secret));
        }
        assert!(
            !redact_url("https://user:password@media.example.com/private?token=x")
                .contains("password")
        );

        model.paste(MAGNET).unwrap();
        let shown = model.display_url().unwrap();
        assert_eq!(shown, "magnet:?xt=urn:btih:<redacted>");
        for secret in [HASH, "Example%20video", "tracker.example"] {
            assert!(!shown.contains(secret), "display leaked {secret}");
            assert!(
                !format!("{model:?}").contains(secret),
                "debug leaked {secret}"
            );
        }

        let request = model.begin_resolve().unwrap();
        assert!(model.resolve_failed(request.id(), &format!("failed {secret_url} and {MAGNET}")));
        let debug = format!("{model:?}");
        for secret in ["url-secret", HASH, "Example%20video", "tracker.example"] {
            assert!(!debug.contains(secret), "error/debug leaked {secret}");
        }
        assert!(debug.contains("<redacted>"));
    }
}
