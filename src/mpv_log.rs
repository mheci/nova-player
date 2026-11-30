//! UI-free capture and parsing of mpv `--msg-level` log output.
//!
//! Callers feed raw terminal lines (or a whole captured text file) into a
//! bounded ring buffer. Nothing here spawns mpv, opens files, or touches the
//! GPU: a caller owns the I/O and wraps this type if several threads need it.

use std::collections::{BTreeMap, HashMap, VecDeque};

use crate::playback_errors::PlaybackIssueKind;

/// Maximum number of distinct lines kept.
pub const MAX_ENTRIES: usize = 2000;
/// Maximum accounted bytes of stored lines.
pub const MAX_BYTES: usize = 256 * 1024;

/// Cap on one raw line before continuation lines are joined.
const MAX_RAW_LINE_BYTES: usize = 4096;
/// Cap on one assembled message, so a runaway continuation cannot grow forever.
const MAX_MESSAGE_BYTES: usize = 16 * 1024;
/// Cap on playback events in one summary.
const MAX_EVENTS: usize = 128;
/// Cap on detail text copied into an event or hint.
const MAX_DETAIL_BYTES: usize = 256;
/// Cap on modules listed in the rendered summary.
const MAX_RENDERED_MODULES: usize = 16;

const SENSITIVE_KEYS: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "token",
    "api_key",
    "apikey",
    "authorization",
];

/// mpv's level names collapsed into the four classes callers act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    Error,
    Warn,
    Info,
    Debug,
}

impl LogLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
        }
    }
}

fn parse_level(token: &str) -> Option<LogLevel> {
    match token.to_ascii_lowercase().as_str() {
        "fatal" | "error" => Some(LogLevel::Error),
        "warn" | "warning" => Some(LogLevel::Warn),
        "info" | "status" => Some(LogLevel::Info),
        "v" | "verbose" | "debug" | "trace" => Some(LogLevel::Debug),
        _ => None,
    }
}

/// Parse `[module] [level] message`. Unrecognised level names are malformed,
/// not silently reclassified as errors.
fn parse_prefix(line: &str) -> Option<(String, LogLevel, String)> {
    let after_module = line.strip_prefix('[')?;
    let module_end = after_module.find("] ")?;
    let module = &after_module[..module_end];
    if module.is_empty() {
        return None;
    }
    let rest = &after_module[module_end + 2..];
    let after_level = rest.strip_prefix('[')?;
    let level_end = after_level.find("] ")?;
    let level = parse_level(&after_level[..level_end])?;
    Some((
        module.to_owned(),
        level,
        after_level[level_end + 2..].to_owned(),
    ))
}

/// One redacted, deduplicated log line. `count` includes repeats; `seq` is the
/// first occurrence and `last_seq` the most recent one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogLine {
    pub seq: u64,
    pub module: String,
    pub level: LogLevel,
    pub message: String,
    pub count: usize,
    pub last_seq: u64,
}

impl LogLine {
    fn key(&self) -> (String, LogLevel, String) {
        (self.module.clone(), self.level, self.message.clone())
    }
}

#[derive(Debug)]
struct Pending {
    module: String,
    level: LogLevel,
    message: String,
}

/// Bounded, deduplicating store for redacted mpv log lines.
#[derive(Debug, Default)]
pub struct MpvLog {
    lines: VecDeque<LogLine>,
    by_key: HashMap<(String, LogLevel, String), u64>,
    bytes: usize,
    next_seq: u64,
    total_lines: u64,
    dropped_lines: u64,
    ignored_lines: u64,
    pending: Option<Pending>,
}

impl MpvLog {
    /// Feed one raw terminal line. Lines without a prefix continue the
    /// previous message; call `flush` when a stream ends.
    pub fn push_line(&mut self, raw: &str) {
        let line = truncate_bytes(raw.trim_end_matches(['\r', '\n']), MAX_RAW_LINE_BYTES);
        if let Some((module, level, message)) = parse_prefix(&line) {
            self.flush();
            self.pending = Some(Pending {
                module,
                level,
                message,
            });
        } else if line.trim_start().starts_with('[') {
            self.ignored_lines = self.ignored_lines.saturating_add(1);
        } else if let Some(pending) = self.pending.as_mut() {
            if pending.message.len() < MAX_MESSAGE_BYTES {
                if !pending.message.is_empty() {
                    pending.message.push('\n');
                }
                pending.message.push_str(&line);
            }
        } else if !line.trim().is_empty() {
            self.ignored_lines = self.ignored_lines.saturating_add(1);
        }
    }

    /// Feed a batch of text and finalise its last entry.
    pub fn push_text(&mut self, text: &str) {
        for line in text.lines() {
            self.push_line(line);
        }
        self.flush();
    }

    /// Finalise a pending multiline entry started by `push_line`.
    pub fn flush(&mut self) {
        if let Some(pending) = self.pending.take() {
            self.push(pending.module, pending.level, pending.message);
        }
    }

    pub fn lines(&self) -> impl Iterator<Item = &LogLine> {
        self.lines.iter()
    }

    pub fn bytes(&self) -> usize {
        self.bytes
    }

    pub fn clear(&mut self) {
        *self = Self::default();
    }

    pub fn summary(&self) -> LogSummary {
        let mut summary = LogSummary {
            total_lines: self.total_lines,
            unique_lines: self.lines.len(),
            dropped_lines: self.dropped_lines,
            ignored_lines: self.ignored_lines,
            ..LogSummary::default()
        };
        for line in &self.lines {
            let count = line.count as u64;
            *summary.by_level.entry(line.level).or_default() += count;
            *summary.by_module.entry(line.module.clone()).or_default() += count;
            if line.level == LogLevel::Error {
                if summary
                    .first_error
                    .as_ref()
                    .is_none_or(|first| line.seq < first.seq)
                {
                    summary.first_error = Some(line.clone());
                }
                if summary
                    .last_error
                    .as_ref()
                    .is_none_or(|last| line.last_seq > last.last_seq)
                {
                    summary.last_error = Some(line.clone());
                }
            }
            let lower = line.message.to_ascii_lowercase();
            if summary.events.len() < MAX_EVENTS {
                for kind in event_kinds(line.level, &lower) {
                    summary.events.push(PlaybackEvent {
                        kind,
                        detail: truncate_bytes(&line.message, MAX_DETAIL_BYTES),
                    });
                    if summary.events.len() >= MAX_EVENTS {
                        break;
                    }
                }
            }
            if let Some((kind, issue)) = hint_for(&line.module, &lower) {
                if let Some(existing) = summary.hints.iter_mut().find(|hint| hint.kind == kind) {
                    existing.count = existing.count.saturating_add(line.count);
                } else {
                    summary.hints.push(LogHint {
                        kind,
                        issue,
                        detail: truncate_bytes(&line.message, MAX_DETAIL_BYTES),
                        count: line.count,
                    });
                }
            }
        }
        summary
    }

    fn push(&mut self, module: String, level: LogLevel, raw_message: String) {
        let message = truncate_bytes(&redact_message(&raw_message), MAX_MESSAGE_BYTES);
        self.total_lines = self.total_lines.saturating_add(1);
        let key = (module.clone(), level, message.clone());
        if let Some(&seq) = self.by_key.get(&key) {
            if let Some(entry) = self.lines.iter_mut().find(|entry| entry.seq == seq) {
                entry.count = entry.count.saturating_add(1);
                entry.last_seq = self.next_seq;
                self.next_seq = self.next_seq.saturating_add(1);
                return;
            }
            self.by_key.remove(&key);
        }
        let seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        let entry = LogLine {
            seq,
            module,
            level,
            message,
            count: 1,
            last_seq: seq,
        };
        self.bytes = self.bytes.saturating_add(entry_bytes(&entry));
        self.by_key.insert(key, seq);
        self.lines.push_back(entry);
        self.trim();
    }

    fn trim(&mut self) {
        while self.lines.len() > MAX_ENTRIES || self.bytes > MAX_BYTES {
            let Some(front) = self.lines.pop_front() else {
                break;
            };
            self.bytes = self.bytes.saturating_sub(entry_bytes(&front));
            self.dropped_lines = self.dropped_lines.saturating_add(1);
            let key = front.key();
            if self.by_key.get(&key) == Some(&front.seq) {
                self.by_key.remove(&key);
            }
        }
    }
}

fn entry_bytes(entry: &LogLine) -> usize {
    entry
        .module
        .len()
        .saturating_add(entry.message.len())
        .saturating_add(32)
}

fn truncate_bytes(text: &str, limit: usize) -> String {
    if text.len() <= limit {
        return text.to_owned();
    }
    text[..text.floor_char_boundary(limit)].to_owned()
}

/// Reuse the bundle's URL/path redactor, then catch standalone credential
/// values it does not cover.
fn redact_message(raw: &str) -> String {
    scrub_credentials(&crate::diagnostics_bundle::redact_text(raw))
}

fn scrub_credentials(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut skip_bearer = false;
    for token in text.split_inclusive(char::is_whitespace) {
        let word = token.trim_end_matches(char::is_whitespace);
        let separator = &token[word.len()..];
        if skip_bearer {
            out.push_str("<redacted>");
            out.push_str(separator);
            skip_bearer = false;
            continue;
        }
        if word.eq_ignore_ascii_case("bearer") {
            out.push_str("Bearer <redacted>");
            out.push_str(separator);
            skip_bearer = true;
            continue;
        }
        if let Some((name, _)) = word.split_once('=') {
            let key = name
                .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '_')
                .to_ascii_lowercase();
            if SENSITIVE_KEYS.iter().any(|needle| key.contains(needle)) {
                out.push_str(name);
                out.push_str("=<redacted>");
                out.push_str(separator);
                continue;
            }
        }
        out.push_str(token);
    }
    out
}

fn has_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|needle| text.contains(needle))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PlaybackEventKind {
    Eof,
    Error,
    CodecInitFailure,
}

/// A playback-relevant line found in the captured window.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlaybackEvent {
    pub kind: PlaybackEventKind,
    pub detail: String,
}

fn event_kinds(level: LogLevel, lower: &str) -> Vec<PlaybackEventKind> {
    let mut kinds = Vec::new();
    if level == LogLevel::Error {
        kinds.push(PlaybackEventKind::Error);
    }
    if lower.contains("codec")
        && has_any(
            lower,
            &[
                "init",
                "failed",
                "not supported",
                "no decoder",
                "unknown decoder",
            ],
        )
    {
        kinds.push(PlaybackEventKind::CodecInitFailure);
    }
    if lower.contains("eof") || lower.contains("end of file") {
        kinds.push(PlaybackEventKind::Eof);
    }
    kinds
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LogHintKind {
    MissingCodec,
    VoFailure,
    AudioDevice,
    NetworkForbidden,
    NetworkTimeout,
}

/// An actionable cause paired with the existing playback-error classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LogHint {
    pub kind: LogHintKind,
    pub issue: PlaybackIssueKind,
    pub detail: String,
    pub count: usize,
}

fn hint_for(module: &str, lower: &str) -> Option<(LogHintKind, PlaybackIssueKind)> {
    if has_any(
        lower,
        &[
            "unknown decoder",
            "no decoder",
            "unsupported codec",
            "codec not supported",
            "codec init failed",
            "failed to initialize codec",
            "could not initialize codec",
            "missing codec",
        ],
    ) {
        return Some((
            LogHintKind::MissingCodec,
            PlaybackIssueKind::UnsupportedCodec,
        ));
    }
    let module = module.to_ascii_lowercase();
    if (module.starts_with("vo")
        || has_any(lower, &["video output", "vo:"])
        || lower.contains("vo failure"))
        && has_any(
            lower,
            &[
                "failed",
                "error",
                "could not",
                "unavailable",
                "no video output",
            ],
        )
    {
        return Some((LogHintKind::VoFailure, PlaybackIssueKind::MpvFailed));
    }
    if (module.starts_with("ao") || has_any(lower, &["audio output", "audio device"]))
        && has_any(
            lower,
            &["failed", "error", "unavailable", "no audio", "could not"],
        )
    {
        return Some((
            LogHintKind::AudioDevice,
            PlaybackIssueKind::AudioDeviceFailure,
        ));
    }
    if has_any(lower, &["403", "forbidden"]) {
        return Some((
            LogHintKind::NetworkForbidden,
            PlaybackIssueKind::NetworkForbidden,
        ));
    }
    if has_any(lower, &["timed out", "timeout"]) {
        return Some((
            LogHintKind::NetworkTimeout,
            PlaybackIssueKind::NetworkTimeout,
        ));
    }
    None
}

/// Counts and findings for the lines currently retained in the buffer.
#[derive(Debug, Clone, Default)]
pub struct LogSummary {
    pub total_lines: u64,
    pub unique_lines: usize,
    pub dropped_lines: u64,
    pub ignored_lines: u64,
    /// Occurrences (deduplicated lines count each repeat).
    pub by_level: BTreeMap<LogLevel, u64>,
    pub by_module: BTreeMap<String, u64>,
    pub first_error: Option<LogLine>,
    pub last_error: Option<LogLine>,
    pub events: Vec<PlaybackEvent>,
    pub hints: Vec<LogHint>,
}

impl LogSummary {
    /// A bounded, copyable text version for diagnostics bundles.
    pub fn render(&self) -> String {
        let mut out = format!(
            "mpv log: total={} unique={} dropped={} ignored={}\n",
            self.total_lines, self.unique_lines, self.dropped_lines, self.ignored_lines
        );
        for level in [
            LogLevel::Error,
            LogLevel::Warn,
            LogLevel::Info,
            LogLevel::Debug,
        ] {
            out.push_str(&format!(
                "  {}={}\n",
                level.as_str(),
                self.by_level.get(&level).copied().unwrap_or(0)
            ));
        }
        out.push_str("modules:\n");
        for (module, count) in self.by_module.iter().take(MAX_RENDERED_MODULES) {
            out.push_str(&format!("  {module}: {count}\n"));
        }
        if let Some(first) = &self.first_error {
            out.push_str(&format!(
                "first error: [{}] {}\n",
                first.module, first.message
            ));
        }
        if let Some(last) = &self.last_error {
            out.push_str(&format!("last error: [{}] {}\n", last.module, last.message));
        }
        for event in &self.events {
            out.push_str(&format!("event: {:?}: {}\n", event.kind, event.detail));
        }
        for hint in &self.hints {
            out.push_str(&format!(
                "hint: {:?} -> {:?} (x{}): {}\n",
                hint.kind, hint.issue, hint.count, hint.detail
            ));
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = "\
[cplayer] [info] Playing: movie.mkv\n\
[vd] [error] Failed to initialize codec for hevc.\n\
[ffmpeg] [warn] Skipping unknown stream\n\
[vo/gpu] [error] Failed to create OpenGL context\n\
[ao] [error] no audio output device available\n\
[cplayer] [debug] EOF code reached\n";

    #[test]
    fn parses_levels_modules_and_messages() {
        let mut log = MpvLog::default();
        log.push_text(SAMPLE);
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 6);
        assert_eq!(lines[0].module, "cplayer");
        assert_eq!(lines[0].level, LogLevel::Info);
        assert_eq!(lines[0].message, "Playing: movie.mkv");
        assert_eq!(lines[1].level, LogLevel::Error);
        assert_eq!(lines[2].level, LogLevel::Warn);
        assert_eq!(lines[3].level, LogLevel::Error);
        assert_eq!(lines[5].level, LogLevel::Debug);
        assert_eq!(log.summary().total_lines, 6);
    }

    #[test]
    fn multiline_continuations_are_joined_and_redacted() {
        let mut log = MpvLog::default();
        log.push_text(
            "[ffmpeg] [debug] opening https://alice:pw@example.test/private?token=top-secret\n  next C:\\Users\\Alice\\Movies\\clip.mkv password=hunter2\n[cplayer] [info] done\n",
        );
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].message.contains('\n'), "{}", lines[0].message);
        for secret in ["alice", "pw@", "top-secret", "Alice", "hunter2"] {
            assert!(!lines[0].message.contains(secret), "{}", lines[0].message);
        }
        assert!(
            lines[0]
                .message
                .contains("https://example.test/…?<redacted>"),
            "{}",
            lines[0].message
        );
        assert!(lines[0].message.contains("password=<redacted>"));
        assert!(lines[0].message.contains("<USER>"));
    }

    #[test]
    fn malformed_and_credential_lines_are_handled_without_panicking() {
        let mut log = MpvLog::default();
        log.push_text(
            "garbage without prefix\n[cplayer] [info] good\n[bad\n[] [info] no module\n[cplayer] [] no level\n[cplayer] [bogus] unknown level\nAuthorization: Bearer SECRETVALUE\n",
        );
        assert_eq!(log.lines().count(), 1);
        assert_eq!(log.summary().ignored_lines, 5);
        assert!(!log.lines().next().unwrap().message.contains("SECRETVALUE"));
    }

    #[test]
    fn repeated_lines_are_deduplicated_with_counts() {
        let mut log = MpvLog::default();
        for _ in 0..3 {
            log.push_text("[vd] [error] decoder failure\n");
        }
        log.push_text("[cplayer] [info] done\n");
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 2);
        assert_eq!(lines[0].count, 3);
        assert_eq!(lines[0].last_seq, 2);
        assert_eq!(lines[0].module, "vd");
        let summary = log.summary();
        assert_eq!(summary.total_lines, 4);
        assert_eq!(summary.unique_lines, 2);
        assert_eq!(summary.by_level[&LogLevel::Error], 3);
        assert_eq!(summary.last_error.as_ref().unwrap().count, 3);
    }

    #[test]
    fn urls_paths_and_secrets_are_redacted_before_storage() {
        let mut log = MpvLog::default();
        log.push_text(
            "[stream] [error] GET https://bob:swordfish@media.test/vid?token=abc failed\n\
             [file] [error] open smb://alice:secret@server.test/private/Movie.mkv failed password=hunter2 api_key=xyz\n",
        );
        let text: String = log.lines().map(|line| line.message.as_str()).collect();
        for secret in [
            "bob",
            "swordfish",
            "abc",
            "alice",
            "secret@",
            "Movie.mkv",
            "hunter2",
            "xyz",
        ] {
            assert!(!text.contains(secret), "leaked {secret}: {text}");
        }
        assert!(text.contains("media.test/…?<redacted>"), "{text}");
        assert!(text.contains("smb://server.test/…"), "{text}");
        assert!(text.contains("api_key=<redacted>"), "{text}");
    }

    #[test]
    fn ring_buffer_is_bounded_by_entries_and_bytes() {
        let mut log = MpvLog::default();
        for n in 0..3000 {
            log.push_text(&format!("[cplayer] [info] line {n}\n"));
        }
        assert_eq!(log.lines().count(), MAX_ENTRIES);
        assert!(log.bytes() <= MAX_BYTES);
        assert_eq!(log.summary().dropped_lines, 1000);

        let mut log = MpvLog::default();
        let chunk = "x".repeat(2000);
        for n in 0..300 {
            log.push_text(&format!("[cplayer] [info] {chunk} {n}\n"));
        }
        assert!(log.bytes() <= MAX_BYTES);
        assert!(log.lines().count() < MAX_ENTRIES);
        assert!(log.summary().dropped_lines > 0);
    }

    #[test]
    fn unicode_is_preserved_and_long_lines_are_capped() {
        let mut log = MpvLog::default();
        log.push_text("[cplayer] [info] 再生 🎬 日本語\n");
        assert_eq!(log.lines().next().unwrap().message, "再生 🎬 日本語");
        log.push_text(&format!("[vd] [debug] {}\n", "é".repeat(10_000)));
        let message = &log.lines().nth(1).unwrap().message;
        assert!(message.len() <= MAX_MESSAGE_BYTES);
        assert!(message.is_char_boundary(message.len()));
    }

    #[test]
    fn summary_counts_levels_modules_errors_and_events() {
        let mut log = MpvLog::default();
        log.push_text(
            "[cplayer] [info] start\n\
             [vd] [error] Failed to initialize codec for hevc\n\
             [vd] [error] Failed to initialize codec for hevc\n\
             [ao] [warn] device busy\n\
             [cplayer] [debug] EOF code reached\n",
        );
        let summary = log.summary();
        assert_eq!(summary.total_lines, 5);
        assert_eq!(summary.unique_lines, 4);
        assert_eq!(summary.by_level[&LogLevel::Error], 2);
        assert_eq!(summary.by_level[&LogLevel::Warn], 1);
        assert_eq!(summary.by_module["vd"], 2);
        assert!(summary.first_error.is_some());
        assert_eq!(summary.last_error.as_ref().unwrap().count, 2);
        let kinds: Vec<_> = summary.events.iter().map(|event| event.kind).collect();
        assert!(kinds.contains(&PlaybackEventKind::Error));
        assert!(kinds.contains(&PlaybackEventKind::CodecInitFailure));
        assert!(kinds.contains(&PlaybackEventKind::Eof));
        assert!(summary.render().contains("modules:"));
    }

    #[test]
    fn hints_map_to_playback_error_kinds() {
        let mut log = MpvLog::default();
        log.push_text(
            "[vd] [error] unknown decoder for codec hevc\n\
             [vo/gpu] [error] failed to create video output\n\
             [ao] [error] no audio output device available\n\
             [stream] [error] server returned 403 forbidden\n\
             [stream] [error] connection timed out while reading https://u:p@example.test/x?token=s\n",
        );
        let hints = log.summary().hints;
        let expected = [
            (
                LogHintKind::MissingCodec,
                PlaybackIssueKind::UnsupportedCodec,
            ),
            (LogHintKind::VoFailure, PlaybackIssueKind::MpvFailed),
            (
                LogHintKind::AudioDevice,
                PlaybackIssueKind::AudioDeviceFailure,
            ),
            (
                LogHintKind::NetworkForbidden,
                PlaybackIssueKind::NetworkForbidden,
            ),
            (
                LogHintKind::NetworkTimeout,
                PlaybackIssueKind::NetworkTimeout,
            ),
        ];
        assert_eq!(hints.len(), expected.len());
        for (hint, (kind, issue)) in hints.iter().zip(expected) {
            assert_eq!(hint.kind, kind, "{hint:?}");
            assert_eq!(hint.issue, issue, "{hint:?}");
        }
        for hint in &hints {
            assert!(!hint.detail.contains("u:p"), "{}", hint.detail);
            assert!(!hint.detail.contains("token=s"), "{}", hint.detail);
        }
    }

    #[test]
    fn clear_resets_the_buffer() {
        let mut log = MpvLog::default();
        log.push_text(SAMPLE);
        log.clear();
        assert_eq!(log.lines().count(), 0);
        assert_eq!(log.bytes(), 0);
        assert_eq!(log.summary().total_lines, 0);
    }
}
