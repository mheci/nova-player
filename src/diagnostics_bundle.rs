//! UI-free diagnostics bundle: redacted, bounded text files inside a ZIP.
//! Nothing here spawns processes, uploads data or touches the GPU; callers
//! preview the bundle and ask the user before writing it anywhere.

use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use serde_json::{Map, Value};
use zip::write::{FileOptions, ZipWriter};
use zip::CompressionMethod;

const MAX_FILE_BYTES: usize = 64 * 1024;
const MAX_BUNDLE_BYTES: usize = 1024 * 1024;
const LOG_TAIL_BYTES: u64 = 128 * 1024;
const MAX_LOG_LINES: usize = 200;
const TRUNCATED_MARKER: &str = "\n[truncated]\n";

/// Engine versions supplied by the caller; no tool is launched to discover them.
#[derive(Debug, Clone, Default)]
pub struct EngineVersions {
    pub mpv: Option<String>,
    pub ffmpeg: Option<String>,
    pub yt_dlp: Option<String>,
    pub rqbit: Option<String>,
}

/// Collection inputs. Paths are optional overrides for callers and tests.
#[derive(Debug, Clone, Default)]
pub struct BundleInput {
    pub log_path: Option<PathBuf>,
    pub settings_path: Option<PathBuf>,
    pub versions: EngineVersions,
    /// Extra loaded modules or feature flags to record verbatim (then redacted).
    pub features: Vec<String>,
    /// Manifest timestamp in unix seconds; `None` means "now".
    pub created_at: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct PreviewEntry {
    pub name: String,
    pub size: usize,
}

#[derive(Debug, Clone)]
pub struct BundlePreview {
    pub entries: Vec<PreviewEntry>,
    /// Plain-text concatenation shown to the user before anything is written.
    pub text: String,
}

#[derive(Debug)]
pub enum BundleError {
    AlreadyExists(PathBuf),
    Io(std::io::Error),
    Zip(zip::result::ZipError),
}

impl fmt::Display for BundleError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists(path) => {
                write!(f, "diagnostics bundle already exists: {}", path.display())
            }
            Self::Io(e) => write!(f, "diagnostics bundle I/O error: {e}"),
            Self::Zip(e) => write!(f, "diagnostics bundle ZIP error: {e}"),
        }
    }
}

impl std::error::Error for BundleError {}

impl From<std::io::Error> for BundleError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

impl From<zip::result::ZipError> for BundleError {
    fn from(value: zip::result::ZipError) -> Self {
        Self::Zip(value)
    }
}

#[derive(Debug, Clone)]
struct BundleFile {
    name: &'static str,
    text: String,
}

#[derive(Serialize)]
struct ManifestFile<'a> {
    name: &'a str,
    bytes: usize,
}

#[derive(Serialize)]
struct Manifest<'a> {
    format: &'static str,
    app: &'static str,
    version: &'static str,
    created_at_unix_secs: u64,
    target_os: &'static str,
    target_arch: &'static str,
    files: Vec<ManifestFile<'a>>,
}

/// List entries and their text preview without creating a file.
pub fn preview(input: &BundleInput) -> BundlePreview {
    preview_files(&build_files(input))
}

/// Write a redacted ZIP atomically. An existing destination is never replaced.
pub fn write_bundle(input: &BundleInput, destination: &Path) -> Result<BundlePreview, BundleError> {
    if destination.exists() {
        return Err(BundleError::AlreadyExists(destination.to_path_buf()));
    }
    let files = build_files(input);
    let preview = preview_files(&files);
    let parent = destination
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temp = temp_path(destination);

    let written = (|| -> Result<(), BundleError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        let mut zip = ZipWriter::new(file);
        for entry in &files {
            let options: FileOptions<'_, '_, ()> =
                FileOptions::default().compression_method(CompressionMethod::Deflated);
            zip.start_file(entry.name, options)?;
            zip.write_all(entry.text.as_bytes())?;
        }
        let file = zip.finish()?;
        file.sync_all()?;
        Ok(())
    })();
    if written.is_err() {
        let _ = fs::remove_file(&temp);
    }
    written?;

    // Windows rename refuses an existing destination, closing the check/rename race.
    if let Err(e) = fs::rename(&temp, destination) {
        let _ = fs::remove_file(&temp);
        return Err(e.into());
    }
    Ok(preview)
}

fn temp_path(destination: &Path) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let name = format!(
        "{}.nova-diag-{}-{nanos}.tmp",
        destination
            .file_name()
            .unwrap_or_default()
            .to_string_lossy(),
        std::process::id()
    );
    destination.with_file_name(name)
}

fn preview_files(files: &[BundleFile]) -> BundlePreview {
    let mut text = String::new();
    let mut entries = Vec::with_capacity(files.len());
    for file in files {
        entries.push(PreviewEntry {
            name: file.name.to_owned(),
            size: file.text.len(),
        });
        text.push_str("===== ");
        text.push_str(file.name);
        text.push_str(" =====\n");
        text.push_str(&file.text);
        if !file.text.ends_with('\n') {
            text.push('\n');
        }
    }
    BundlePreview { entries, text }
}

fn build_files(input: &BundleInput) -> Vec<BundleFile> {
    let created_at = input.created_at.unwrap_or_else(now_secs);
    let mut files = Vec::new();
    let mut total = 0usize;
    push_file(
        &mut files,
        &mut total,
        "environment.txt",
        environment_section(input),
    );
    push_file(
        &mut files,
        &mut total,
        "settings.txt",
        settings_section(input),
    );
    push_file(
        &mut files,
        &mut total,
        "features.txt",
        features_section(input),
    );
    let log_path = input
        .log_path
        .clone()
        .or_else(crate::diag::log_path)
        .unwrap_or_else(|| crate::settings::Settings::path().with_file_name("nova.log"));
    push_file(
        &mut files,
        &mut total,
        "nova.log.txt",
        log_section(&log_path),
    );
    let manifest = serde_json::to_string_pretty(&Manifest {
        format: "nova-diagnostics/1",
        app: "Nova Player",
        version: env!("CARGO_PKG_VERSION"),
        created_at_unix_secs: created_at,
        target_os: std::env::consts::OS,
        target_arch: std::env::consts::ARCH,
        files: files
            .iter()
            .map(|f| ManifestFile {
                name: f.name,
                bytes: f.text.len(),
            })
            .collect(),
    })
    .unwrap_or_else(|_| "{\"format\":\"nova-diagnostics/1\"}".to_owned());
    files.insert(
        0,
        BundleFile {
            name: "manifest.json",
            text: manifest,
        },
    );
    files
}

fn push_file(files: &mut Vec<BundleFile>, total: &mut usize, name: &'static str, text: String) {
    if *total >= MAX_BUNDLE_BYTES {
        return;
    }
    let budget = (MAX_BUNDLE_BYTES - *total).min(MAX_FILE_BYTES);
    let text = cap_text(&text, budget);
    *total += text.len();
    files.push(BundleFile { name, text });
}

fn cap_text(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    let end = text.floor_char_boundary(limit.saturating_sub(TRUNCATED_MARKER.len()));
    let mut capped = String::from(&text[..end]);
    capped.push_str(TRUNCATED_MARKER);
    capped
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

// ---------------------------------------------------------------- collection

fn environment_section(input: &BundleInput) -> String {
    let mut lines = vec![
        format!("app: Nova Player {}", env!("CARGO_PKG_VERSION")),
        format!(
            "build: {}",
            if cfg!(debug_assertions) {
                "debug"
            } else {
                "release"
            }
        ),
        format!("os: {} {}", std::env::consts::OS, os_version()),
        format!("arch: {}", std::env::consts::ARCH),
    ];
    let settings_path = input
        .settings_path
        .clone()
        .unwrap_or_else(crate::settings::Settings::path);
    let settings_json = read_json(&settings_path);
    let configured_mpv = json_string_at(&settings_json, "mpv_path");
    let configured_ytdlp = json_string_at(&settings_json, "ytdlp_path");

    let mpv_path = configured_mpv
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(crate::mpv::find_mpv);
    let ytdlp_path = configured_ytdlp
        .filter(|p| !p.is_empty())
        .map(PathBuf::from)
        .or_else(crate::ytdlp::find_ytdlp);
    let ffmpeg = crate::probe::ffmpeg_path();
    let ffprobe = crate::probe::ffprobe_path();
    for (label, path, version) in [
        ("mpv", mpv_path, input.versions.mpv.as_deref()),
        ("ffmpeg", Some(ffmpeg), input.versions.ffmpeg.as_deref()),
        ("ffprobe", Some(ffprobe), None),
        ("yt-dlp", ytdlp_path, input.versions.yt_dlp.as_deref()),
    ] {
        let available = path.as_ref().is_some_and(|p| p.is_file());
        let shown = path
            .as_ref()
            .map(|p| p.to_string_lossy())
            .unwrap_or_default();
        let version = version.filter(|v| !v.is_empty()).unwrap_or("not supplied");
        let version = version.replace(['\r', '\n', '\t'], " ");
        lines.push(format!(
            "{label}: available={available} path={shown} version={version}"
        ));
    }
    redact_text(&lines.join("\n")) + "\n"
}

#[cfg(windows)]
fn os_version() -> String {
    let raw = unsafe { windows::Win32::System::SystemInformation::GetVersion() };
    format!("{} (build {})", raw & 0xff, (raw >> 16) & 0xffff)
}

#[cfg(not(windows))]
fn os_version() -> String {
    "version unavailable".to_owned()
}

fn settings_section(input: &BundleInput) -> String {
    let path = input
        .settings_path
        .clone()
        .unwrap_or_else(crate::settings::Settings::path);
    let raw = read_json(&path);
    let mut summary = Map::new();
    const SCALARS: &[&str] = &[
        "backend",
        "volume",
        "muted",
        "speed",
        "hwdec",
        "loop_file",
        "always_on_top",
        "window_transparent",
        "mica",
        "osc_autohide_secs",
        "subtitles",
        "subtitle_scale",
        "preferred_audio_language",
        "preferred_subtitle_language",
        "remember_position",
        "last_stream_height",
        "ytdlp_cookies_from_browser",
        "forward_unmatched_keys",
    ];
    if let Some(object) = raw.as_object() {
        for key in SCALARS {
            if let Some(value) = object.get(*key).filter(|v| !v.is_null()) {
                summary.insert((*key).to_owned(), value.clone());
            }
        }
        for key in ["mpv_path", "ytdlp_path", "screenshot_dir"] {
            if let Some(value) = object
                .get(key)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                summary.insert(key.to_owned(), Value::String(value.to_owned()));
            }
        }
        summary.insert(
            "resume_positions_count".to_owned(),
            json_count(object.get("resume_positions")),
        );
        summary.insert(
            "last_playlist_count".to_owned(),
            json_count(object.get("last_playlist")),
        );
        if let Some(options) = object.get("mpv").and_then(Value::as_object) {
            // Option names help triage; values can carry tokens and are never copied.
            let names: Vec<&str> = options
                .keys()
                .map(String::as_str)
                .filter(|name| !is_sensitive_key(name))
                .collect();
            summary.insert(
                "mpv_option_names".to_owned(),
                serde_json::to_value(names).unwrap_or_default(),
            );
        }
    } else {
        summary.insert(
            "status".to_owned(),
            Value::String("settings not available".to_owned()),
        );
    }
    let mut value = Value::Object(summary);
    redact_json(&mut value);
    serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()) + "\n"
}

fn features_section(input: &BundleInput) -> String {
    let mut lines = vec![
        "[compile-time]".to_owned(),
        format!("debug_assertions={}", cfg!(debug_assertions)),
        format!("target_os={}", std::env::consts::OS),
        format!("target_arch={}", std::env::consts::ARCH),
        "[loaded modules]".to_owned(),
    ];
    lines.extend(DEFAULT_MODULES.iter().map(|name| format!("module={name}")));
    if !input.features.is_empty() {
        lines.push("[additional flags]".to_owned());
        lines.extend(input.features.iter().cloned());
    }
    redact_text(&lines.join("\n")) + "\n"
}

const DEFAULT_MODULES: &[&str] = &[
    "artwork",
    "ass",
    "credentials",
    "diag",
    "engine",
    "library",
    "media_keys",
    "mpv",
    "net_rtsp",
    "net_smb",
    "net_webdav",
    "playback",
    "probe",
    "settings",
    "subs",
    "torrent",
    "ytdlp",
];

fn log_section(path: &Path) -> String {
    match read_log_tail(path, LOG_TAIL_BYTES, MAX_LOG_LINES) {
        Some((tail, clipped)) => {
            let mut text = String::new();
            if clipped {
                text.push_str("[log clipped to the most recent bytes/lines]\n");
            }
            text.push_str(&redact_text(&tail));
            if text.ends_with('\n') || text.is_empty() {
                text
            } else {
                text.push('\n');
                text
            }
        }
        None => "nova.log is not present; no local diagnostics were captured yet.\n".to_owned(),
    }
}

fn read_log_tail(path: &Path, max_bytes: u64, max_lines: usize) -> Option<(String, bool)> {
    let mut file = File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    let start = len.saturating_sub(max_bytes);
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.read_to_end(&mut bytes).ok()?;
    // A clipped read starts mid-line; drop that partial line.
    if start > 0 {
        let skip = bytes.iter().position(|b| *b == b'\n').map(|p| p + 1)?;
        bytes.drain(..skip);
    }
    let text = String::from_utf8_lossy(&bytes);
    let lines: Vec<&str> = text.lines().rev().take(max_lines).collect();
    let clipped = start > 0 || lines.len() == max_lines;
    let tail: String = lines
        .into_iter()
        .rev()
        .map(|line| format!("{line}\n"))
        .collect();
    Some((tail, clipped))
}

fn read_json(path: &Path) -> Value {
    fs::read_to_string(path)
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn json_string_at(value: &Value, key: &str) -> Option<String> {
    value
        .as_object()
        .and_then(|object| object.get(key))
        .and_then(Value::as_str)
        .map(str::to_owned)
}

fn json_count(value: Option<&Value>) -> Value {
    let count = match value {
        Some(Value::Array(items)) => items.len(),
        Some(Value::Object(map)) => map.len(),
        _ => 0,
    };
    serde_json::to_value(count).unwrap_or_default()
}

// ----------------------------------------------------------------- redaction

/// Scrub URLs, credential-like keys and Windows user paths from arbitrary text.
pub fn redact_text(text: &str) -> String {
    let http = crate::probe::redact_urls_in_text(text);
    let rtsp = crate::net_rtsp::redact_urls_in_text(&http);
    let net = crate::net_webdav::redact_net_urls_in_text(&rtsp);
    anonymize_user_paths(&redact_smb_text(net.as_ref()))
}

/// SMB/UNC sources are not covered by the other URL redactors.
fn redact_smb_text(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while cursor < text.len() {
        let url = lower[cursor..]
            .find("smb://")
            .map(|offset| (cursor + offset, false));
        let unc = text[cursor..]
            .find("\\\\")
            .map(|offset| cursor + offset)
            .filter(|index| {
                (*index == 0 || text.as_bytes()[index - 1].is_ascii_whitespace())
                    && text.as_bytes().get(index + 2).is_some_and(|b| *b != b'\\')
            })
            .map(|index| (index, true));
        let Some((start, _)) = url.into_iter().chain(unc).min_by_key(|(index, _)| *index) else {
            out.push_str(&text[cursor..]);
            return out;
        };
        out.push_str(&text[cursor..start]);
        let token_end = text[start..]
            .find(char::is_whitespace)
            .map_or(text.len(), |offset| start + offset);
        let mut end = token_end;
        while end > start
            && matches!(
                text.as_bytes()[end - 1],
                b')' | b']' | b'}' | b'"' | b'\'' | b'`' | b','
            )
        {
            end -= 1;
        }
        out.push_str(&crate::net_smb::display_source(Path::new(
            &text[start..end],
        )));
        out.push_str(&text[end..token_end]);
        cursor = token_end;
    }
    out
}

fn is_sensitive_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase().replace(['-', ' '], "_");
    ["api_key", "apikey", "token", "password", "passwd", "secret"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn redact_json(value: &mut Value) {
    match value {
        Value::Object(map) => {
            for key in map
                .keys()
                .filter(|key| is_sensitive_key(key))
                .cloned()
                .collect::<Vec<_>>()
            {
                map.insert(key, Value::String("<redacted>".to_owned()));
            }
            for child in map.values_mut() {
                redact_json(child);
            }
        }
        Value::Array(items) => {
            for child in items {
                redact_json(child);
            }
        }
        Value::String(text) => *text = cap_text(&redact_text(text), MAX_FILE_BYTES),
        _ => {}
    }
}

/// Replace a Windows profile prefix and `Users\<name>` segments with `<USER>`.
fn anonymize_user_paths(text: &str) -> String {
    let profile = std::env::var("USERPROFILE").unwrap_or_default();
    let text = if profile.len() > 3 {
        replace_case_insensitive(text, &profile, "<USER>")
    } else {
        text.to_owned()
    };
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index < bytes.len() {
        let marker = find_user_marker(&bytes[index..]);
        if let Some(marker_len) = marker {
            out.push_str(&text[index..index + marker_len]);
            index += marker_len;
            while index < bytes.len() && !matches!(bytes[index], b'\\' | b'/' | b' ' | b'"' | b'\'')
            {
                index += 1;
            }
            out.push_str("<USER>");
        } else {
            let ch = text[index..].chars().next().expect("index is in range");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out
}

fn find_user_marker(bytes: &[u8]) -> Option<usize> {
    for &separator in b"\\/" {
        if bytes.len() >= 7
            && bytes[0] == separator
            && bytes[1..6].eq_ignore_ascii_case(b"Users")
            && bytes[6] == separator
        {
            return Some(7);
        }
    }
    None
}

fn replace_case_insensitive(text: &str, needle: &str, replacement: &str) -> String {
    let needle = needle.as_bytes();
    if needle.is_empty() {
        return text.to_owned();
    }
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut index = 0;
    while index + needle.len() <= bytes.len() {
        if bytes[index..index + needle.len()].eq_ignore_ascii_case(needle) {
            out.push_str(replacement);
            index += needle.len();
        } else {
            let ch = text[index..]
                .chars()
                .next()
                .expect("index is a char boundary");
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    out.push_str(&text[index..]);
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir(label: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "nova-bundle-test-{}-{label}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn input_with(dir: &Path, secrets: bool) -> BundleInput {
        let log = dir.join("nova.log");
        fs::write(
            &log,
            if secrets {
                "2026-01-01 00:00:00 INFO GET https://alice:pw@example.test/private?token=top-secret failed\n"
            } else {
                "2026-01-01 00:00:00 INFO started\n"
            },
        )
        .unwrap();
        let settings = dir.join("settings.json");
        fs::write(
            &settings,
            r#"{"backend":"Auto","volume":0.8,"password":"hunter2","mpv":{"password":"hunter2","vo":"gpu"},"screenshot_dir":"C:\\Users\\Alice\\Pictures"}"#,
        )
        .unwrap();
        BundleInput {
            log_path: Some(log),
            settings_path: Some(settings),
            versions: EngineVersions {
                mpv: Some("0.39.0".to_owned()),
                ..EngineVersions::default()
            },
            created_at: Some(1_700_000_000),
            ..BundleInput::default()
        }
    }

    #[test]
    fn redaction_hides_urls_paths_queries_and_credential_keys() {
        let text = redact_text(
            "GET https://alice:pw@example.test/private?token=top-secret failed; \
             RTSP://bob:pw@camera.test:8554/live?token=x; \
             ftp://bob:pw@host.test:21/secret.mp4?sig=y",
        );
        for secret in [
            "alice",
            "pw@",
            "top-secret",
            "camera.test:8554/live",
            "secret.mp4",
            "sig=y",
        ] {
            assert!(!text.contains(secret), "{text}");
        }
        assert!(text.contains("https://example.test/…?<redacted>"), "{text}");
        assert!(
            text.contains("rtsp://camera.test:8554/…?<redacted>"),
            "{text}"
        );
        assert!(text.contains("ftp://host.test:21/…?<redacted>"), "{text}");

        let smb = redact_text(
            r"open smb://alice:secret@server.test/private/Movie.mkv?token=x failed; \\bob:pw@other\share\file.mkv denied",
        );
        for secret in [
            "alice",
            "secret@",
            "private",
            "Movie.mkv",
            "bob",
            "pw@",
            "file.mkv",
        ] {
            assert!(!smb.contains(secret), "{smb}");
        }
        assert!(smb.contains("smb://server.test/…?<redacted>"), "{smb}");

        let mut value = serde_json::json!({
            "api_key": "abc", "token": "def", "password": "ghi", "secret": "jkl",
            "nested": [{"Password": "mno", "safe": "https://u:p@host.test/x?q=1"}]
        });
        redact_json(&mut value);
        let redacted = value.to_string();
        for secret in ["abc", "def", "ghi", "jkl", "mno", "u:p", "q=1"] {
            assert!(!redacted.contains(secret), "{redacted}");
        }
        assert_eq!(value["api_key"].as_str(), Some("<redacted>"));
        assert_eq!(value["nested"][0]["Password"].as_str(), Some("<redacted>"));
        assert!(value["nested"][0]["safe"]
            .as_str()
            .is_some_and(|s| s.contains("host.test/…")));
    }

    #[test]
    fn windows_user_paths_are_anonymized() {
        let redacted = anonymize_user_paths(
            r"log at C:\Users\Alice\Vibes\nova\nova.log and D:/Users/Bob/AppData/x",
        );
        assert!(
            !redacted.contains("Alice") && !redacted.contains("Bob"),
            "{redacted}"
        );
        assert!(
            redacted.contains(r"C:\Users\<USER>\Vibes\nova\nova.log"),
            "{redacted}"
        );
        assert!(redacted.contains("D:/Users/<USER>/AppData/x"), "{redacted}");
        assert_eq!(anonymize_user_paths("no user here"), "no user here");
    }

    #[test]
    fn size_caps_bound_files_and_the_whole_bundle() {
        let long = "é".repeat(200);
        let capped = cap_text(&long, 20);
        assert!(capped.len() <= 20 && capped.is_char_boundary(capped.len()));
        assert!(capped.ends_with(TRUNCATED_MARKER));

        let mut files = Vec::new();
        let mut total = 0;
        for index in 0..24 {
            push_file(
                &mut files,
                &mut total,
                "environment.txt",
                "x".repeat(100_000) + &index.to_string(),
            );
        }
        assert!(total <= MAX_BUNDLE_BYTES);
        assert!(files.iter().all(|f| f.text.len() <= MAX_FILE_BYTES));
    }

    #[test]
    fn manifest_describes_the_entries() {
        let dir = temp_dir("manifest");
        let files = build_files(&input_with(&dir, false));
        let manifest = &files[0];
        assert_eq!(manifest.name, "manifest.json");
        let value: Value = serde_json::from_str(&manifest.text).unwrap();
        assert_eq!(value["version"], env!("CARGO_PKG_VERSION"));
        assert_eq!(value["created_at_unix_secs"].as_u64(), Some(1_700_000_000));
        assert_eq!(value["format"], "nova-diagnostics/1");
        let listed: Vec<&str> = value["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| f["name"].as_str().unwrap())
            .collect();
        assert_eq!(
            listed,
            vec![
                "environment.txt",
                "settings.txt",
                "features.txt",
                "nova.log.txt"
            ]
        );
        for file in &files[1..] {
            let expected = file.text.len();
            let actual = value["files"]
                .as_array()
                .unwrap()
                .iter()
                .find(|f| f["name"] == file.name)
                .unwrap()["bytes"]
                .as_u64()
                .unwrap() as usize;
            assert_eq!(actual, expected);
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn zip_roundtrip_and_preview_match() {
        let dir = temp_dir("roundtrip");
        let input = input_with(&dir, true);
        let destination = dir.join("bundle.zip");
        let preview = write_bundle(&input, &destination).unwrap();
        assert_eq!(preview.entries.len(), 5);
        assert!(preview.text.contains("===== manifest.json ====="));

        let archive = fs::File::open(&destination).unwrap();
        let mut archive = zip::ZipArchive::new(archive).unwrap();
        assert_eq!(archive.len(), 5);
        for entry in &preview.entries {
            let mut file = archive.by_name(&entry.name).unwrap();
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            assert_eq!(text.len(), entry.size);
            for secret in ["top-secret", "hunter2", "Alice", "pw@"] {
                assert!(
                    !text.contains(secret),
                    "{} leaked into {}: {text}",
                    secret,
                    entry.name
                );
            }
        }
        let mut log = String::new();
        archive
            .by_name("nova.log.txt")
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert!(log.contains("example.test/…?<redacted>"), "{log}");
        let mut settings = String::new();
        archive
            .by_name("settings.txt")
            .unwrap()
            .read_to_string(&mut settings)
            .unwrap();
        assert!(settings.contains("\"volume\": 0.8"), "{settings}");
        assert!(!settings.contains("password"), "{settings}");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn overwrite_is_refused() {
        let dir = temp_dir("overwrite");
        let input = input_with(&dir, false);
        let destination = dir.join("bundle.zip");
        write_bundle(&input, &destination).unwrap();
        let before = fs::read(&destination).unwrap();
        let error = write_bundle(&input, &destination).unwrap_err();
        assert!(matches!(error, BundleError::AlreadyExists(_)), "{error}");
        assert_eq!(fs::read(&destination).unwrap(), before);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 3);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_log_is_a_placeholder_not_an_error() {
        let dir = temp_dir("missing-log");
        let mut input = input_with(&dir, false);
        let missing = dir.join("absent.log");
        input.log_path = Some(missing);
        let destination = dir.join("bundle.zip");
        write_bundle(&input, &destination).unwrap();
        let archive = fs::File::open(&destination).unwrap();
        let mut archive = zip::ZipArchive::new(archive).unwrap();
        let mut log = String::new();
        archive
            .by_name("nova.log.txt")
            .unwrap()
            .read_to_string(&mut log)
            .unwrap();
        assert!(log.contains("not present"), "{log}");
        let _ = fs::remove_dir_all(&dir);
    }
}
