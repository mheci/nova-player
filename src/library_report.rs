//! UI-free library report exporter.
//!
//! Pure and storage-free: the caller supplies items plus the watch/source
//! facts the library does not own. Nothing here reads a database, scans a
//! folder or touches GPUI. Rows are redacted, bounded and ordered before they
//! reach CSV, JSON or a file, so reports are safe to share and diffable.

use std::cmp::Ordering;
use std::collections::{BTreeMap, HashSet};
use std::error::Error as StdError;
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};

use serde::{Deserialize, Serialize};

use crate::library::{LibraryItem, LocalMetadata, MediaKind};
use crate::player::path_key;
use crate::watch_state_ui::format_duration;

/// Hard cap on exported rows, whatever a caller asks for.
pub const MAX_ROWS: usize = 10_000;
/// Maximum characters kept in a single redacted text cell.
pub const MAX_CELL_CHARS: usize = 512;
/// Maximum genres kept per row.
pub const MAX_GENRES: usize = 32;

const COLUMNS: [&str; 12] = [
    "title",
    "year",
    "kind",
    "show",
    "season",
    "episode",
    "runtime",
    "genres",
    "watched",
    "progress",
    "path_display",
    "source",
];
const SECRET_KEYS: &[&str] = &[
    "api_key",
    "apikey",
    "access_token",
    "token",
    "secret",
    "password",
    "passwd",
    "authorization",
];

/// One caller-supplied item plus the facts the library model does not carry.
#[derive(Debug, Clone, PartialEq)]
pub struct ReportItem {
    pub item: LibraryItem,
    /// Safe-label candidate: redacted and bounded like every other cell.
    pub source: String,
    pub watched: bool,
    /// Percent watched; non-finite values become 0, others clamp to `0..=100`.
    pub progress: Option<f64>,
    /// Unix seconds of last playback, used by the date filter.
    pub last_played_at: Option<i64>,
    pub missing: bool,
    pub size_bytes: Option<u64>,
}

impl ReportItem {
    pub fn new(item: LibraryItem, source: impl Into<String>) -> Self {
        Self {
            item,
            source: source.into(),
            watched: false,
            progress: None,
            last_played_at: None,
            missing: false,
            size_bytes: None,
        }
    }
}

/// Optional filters. `from`/`to` are inclusive unix-second bounds; an item
/// without `last_played_at` is excluded whenever a date bound is set.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReportFilter {
    pub kind: Option<MediaKind>,
    pub from: Option<i64>,
    pub to: Option<i64>,
    /// Row cap; values above [`MAX_ROWS`] are clamped.
    pub max_rows: Option<usize>,
}

impl ReportFilter {
    fn matches(&self, entry: &ReportItem) -> bool {
        if self.kind.is_some_and(|kind| kind != entry.item.kind) {
            return false;
        }
        if self.from.is_none() && self.to.is_none() {
            return true;
        }
        let Some(at) = entry.last_played_at else {
            return false;
        };
        self.from.is_none_or(|from| at >= from) && self.to.is_none_or(|to| at <= to)
    }
}

/// One sanitized, exportable row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct ReportRow {
    pub title: String,
    pub year: Option<u32>,
    pub kind: String,
    pub show: String,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub runtime_secs: Option<u64>,
    pub genres: Vec<String>,
    pub watched: bool,
    pub progress_pct: Option<u8>,
    pub path_display: String,
    pub source: String,
}

/// Counts over every item that passed the filter, including rows not exported.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Aggregate {
    pub total_items: usize,
    pub by_kind: BTreeMap<String, usize>,
    pub by_source: BTreeMap<String, usize>,
    pub total_runtime_secs: u64,
    pub watched: usize,
    pub in_progress: usize,
    pub missing: usize,
    pub duplicate_paths: usize,
    pub storage_by_source: BTreeMap<String, u64>,
    pub rows_truncated: bool,
}

/// Serializable report document, shared by the JSON export and its parser.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct Report {
    pub rows: Vec<ReportRow>,
    pub aggregate: Aggregate,
}

#[derive(Debug)]
pub enum ReportError {
    Io(io::Error),
    Json(serde_json::Error),
    Csv(String),
    Exists(PathBuf),
}

impl fmt::Display for ReportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => error.fmt(f),
            Self::Json(error) => error.fmt(f),
            Self::Csv(message) => f.write_str(message),
            Self::Exists(path) => write!(f, "refusing to overwrite {}", path.display()),
        }
    }
}

impl StdError for ReportError {
    fn source(&self) -> Option<&(dyn StdError + 'static)> {
        match self {
            Self::Io(error) => Some(error),
            Self::Json(error) => Some(error),
            Self::Csv(_) | Self::Exists(_) => None,
        }
    }
}

impl From<io::Error> for ReportError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

impl From<serde_json::Error> for ReportError {
    fn from(error: serde_json::Error) -> Self {
        Self::Json(error)
    }
}

/// Filter, sanitize, order and cap items, then count all that passed.
pub fn build_report(items: impl IntoIterator<Item = ReportItem>, filter: &ReportFilter) -> Report {
    let cap = filter.max_rows.unwrap_or(MAX_ROWS).min(MAX_ROWS);
    let mut rows = Vec::new();
    let mut aggregate = Aggregate::default();
    let mut paths = HashSet::new();

    for entry in items {
        if !filter.matches(&entry) {
            continue;
        }
        let row = row_from(&entry);
        aggregate.total_items += 1;
        *aggregate.by_kind.entry(row.kind.clone()).or_default() += 1;
        *aggregate.by_source.entry(row.source.clone()).or_default() += 1;
        aggregate.total_runtime_secs = aggregate
            .total_runtime_secs
            .saturating_add(row.runtime_secs.unwrap_or(0));
        if row.watched {
            aggregate.watched += 1;
        }
        if row
            .progress_pct
            .is_some_and(|value| value > 0 && value < 100)
        {
            aggregate.in_progress += 1;
        }
        if entry.missing {
            aggregate.missing += 1;
        }
        if !paths.insert(path_key(&entry.item.path)) {
            aggregate.duplicate_paths += 1;
        }
        if let Some(size) = entry.size_bytes {
            let bucket = aggregate
                .storage_by_source
                .entry(row.source.clone())
                .or_default();
            *bucket = bucket.saturating_add(size);
        }
        rows.push(row);
    }

    rows.sort_by(compare_rows);
    aggregate.rows_truncated = rows.len() > cap;
    rows.truncate(cap);
    Report { rows, aggregate }
}

fn compare_rows(a: &ReportRow, b: &ReportRow) -> Ordering {
    a.kind
        .cmp(&b.kind)
        .then_with(|| a.source.cmp(&b.source))
        .then_with(|| a.show.cmp(&b.show))
        .then_with(|| a.title.cmp(&b.title))
        .then_with(|| a.year.cmp(&b.year))
        .then_with(|| a.season.cmp(&b.season))
        .then_with(|| a.episode.cmp(&b.episode))
        .then_with(|| a.path_display.cmp(&b.path_display))
}

fn row_from(entry: &ReportItem) -> ReportRow {
    let metadata = &entry.item.metadata;
    let path_display = safe_cell(&entry.item.path.to_string_lossy());
    ReportRow {
        title: display_title(metadata, &entry.item.path),
        year: metadata.year,
        kind: kind_label(entry.item.kind).to_owned(),
        show: safe_cell(metadata.show_title.as_deref().unwrap_or_default()),
        season: metadata.season,
        episode: metadata.episode,
        runtime_secs: metadata.runtime_secs,
        genres: metadata
            .genres
            .iter()
            .take(MAX_GENRES)
            .map(|genre| safe_cell(genre))
            .filter(|genre| !genre.is_empty())
            .collect(),
        watched: entry.watched,
        progress_pct: entry.progress.map(percent),
        path_display,
        source: safe_cell(&entry.source),
    }
}

fn display_title(metadata: &LocalMetadata, path: &Path) -> String {
    metadata
        .title
        .as_deref()
        .filter(|title| !title.trim().is_empty())
        .map(safe_cell)
        .or_else(|| {
            path.file_stem()
                .map(|stem| safe_cell(&stem.to_string_lossy()))
        })
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "Unknown".to_owned())
}

fn kind_label(kind: MediaKind) -> &'static str {
    match kind {
        MediaKind::Movie => "movie",
        MediaKind::Episode => "episode",
        MediaKind::Other => "other",
    }
}

fn percent(value: f64) -> u8 {
    if !value.is_finite() {
        return 0;
    }
    value.clamp(0.0, 100.0).round() as u8
}

/// Strip control characters (except whitespace), remove credentials/query
/// secrets from URLs and bound the result. URL handling is shared with the
/// provider redactor so reports cannot leak a token from a network source.
fn safe_cell(value: &str) -> String {
    let mut plain = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '\n' | '\r' | '\t' => plain.push(ch),
            ch if !ch.is_control() => plain.push(ch),
            _ => {}
        }
    }
    redact_text(&plain).chars().take(MAX_CELL_CHARS).collect()
}

fn redact_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    while let Some(relative) = next_url_start(&text[cursor..]) {
        let start = cursor + relative;
        out.push_str(&text[cursor..start]);
        let rest = &text[start..];
        let end = rest
            .find(|ch: char| ch.is_whitespace() || matches!(ch, '"' | '\'' | '<' | '>' | '`'))
            .unwrap_or(rest.len());
        out.push_str(&crate::ytdlp::redacted_url(&rest[..end]));
        cursor = start + end;
    }
    out.push_str(&text[cursor..]);
    scrub_secrets(&out)
}

/// Start of the next `scheme://` or `magnet:?` token, if any.
fn next_url_start(text: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let scheme = text.find("://").and_then(|colon| {
        let mut start = colon;
        while start > 0
            && (bytes[start - 1].is_ascii_alphanumeric()
                || matches!(bytes[start - 1], b'+' | b'-' | b'.'))
        {
            start -= 1;
        }
        (start < colon).then_some(start)
    });
    let magnet = text.to_ascii_lowercase().find("magnet:?");
    match (scheme, magnet) {
        (Some(scheme), Some(magnet)) => Some(scheme.min(magnet)),
        (Some(scheme), None) => Some(scheme),
        (None, Some(magnet)) => Some(magnet),
        (None, None) => None,
    }
}

/// Redact the value of `key=value` / `key: value` pairs outside URLs.
fn scrub_secrets(text: &str) -> String {
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut cursor = 0;
    for (position, _) in lower.char_indices() {
        if position < cursor {
            continue;
        }
        let Some(value_start) = secret_at(&lower, position) else {
            continue;
        };
        let mut end = value_start;
        while end < bytes.len()
            && !bytes[end].is_ascii_whitespace()
            && !matches!(bytes[end], b'&' | b',' | b';' | b'"' | b'\'')
        {
            end += 1;
        }
        if end == value_start {
            continue;
        }
        out.push_str(&text[cursor..value_start]);
        out.push_str("<redacted>");
        cursor = end;
    }
    out.push_str(&text[cursor..]);
    out
}

fn secret_at(lower: &str, position: usize) -> Option<usize> {
    for key in SECRET_KEYS {
        if lower[position..].starts_with(key) {
            let after = position + key.len();
            if matches!(lower.as_bytes().get(after), Some(b'=') | Some(b':')) {
                return Some(after + 1);
            }
        }
    }
    None
}

/// CSV with a fixed header, JSON arrays in the `genres` cell and standard
/// doubled-quote escaping (including embedded newlines and unicode).
pub fn export_csv(report: &Report) -> String {
    let mut out = COLUMNS.join(",");
    out.push('\n');
    for row in &report.rows {
        let genres = serde_json::to_string(&row.genres).unwrap_or_else(|_| "[]".to_owned());
        let fields = [
            row.title.clone(),
            row.year.map_or(String::new(), |value| value.to_string()),
            row.kind.clone(),
            row.show.clone(),
            row.season.map_or(String::new(), |value| value.to_string()),
            row.episode.map_or(String::new(), |value| value.to_string()),
            row.runtime_secs
                .map_or(String::new(), |value| value.to_string()),
            genres,
            row.watched.to_string(),
            row.progress_pct
                .map_or(String::new(), |value| value.to_string()),
            row.path_display.clone(),
            row.source.clone(),
        ];
        let line: Vec<String> = fields.iter().map(|field| csv_field(field)).collect();
        out.push_str(&line.join(","));
        out.push('\n');
    }
    out
}

/// Parse an export produced by [`export_csv`]. Other CSV dialects are not
/// accepted: the fixed header and JSON genres make a roundtrip exact.
pub fn parse_csv(text: &str) -> Result<Vec<ReportRow>, ReportError> {
    let mut records = csv_records(text)?;
    let Some(header) = records.first() else {
        return Ok(Vec::new());
    };
    if header
        .iter()
        .map(String::as_str)
        .ne(COLUMNS.iter().copied())
    {
        return Err(ReportError::Csv("unexpected CSV header".into()));
    }
    let mut rows = Vec::with_capacity(records.len() - 1);
    for fields in records.drain(1..) {
        if fields.len() != COLUMNS.len() {
            return Err(ReportError::Csv(
                "CSV row has the wrong number of columns".into(),
            ));
        }
        rows.push(ReportRow {
            title: fields[0].clone(),
            year: parse_number(&fields[1])?,
            kind: fields[2].clone(),
            show: fields[3].clone(),
            season: parse_number(&fields[4])?,
            episode: parse_number(&fields[5])?,
            runtime_secs: parse_number(&fields[6])?,
            genres: serde_json::from_str(&fields[7])
                .map_err(|error| ReportError::Csv(format!("invalid genres cell: {error}")))?,
            watched: match fields[8].as_str() {
                "true" => true,
                "false" => false,
                _ => return Err(ReportError::Csv("invalid watched cell".into())),
            },
            progress_pct: parse_number::<f64>(&fields[9])?.map(percent),
            path_display: fields[10].clone(),
            source: fields[11].clone(),
        });
    }
    Ok(rows)
}

fn csv_field(value: &str) -> String {
    if value.contains([',', '"', '\n', '\r']) {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_owned()
    }
}

fn csv_records(text: &str) -> Result<Vec<Vec<String>>, ReportError> {
    let mut records = Vec::new();
    let mut record = Vec::new();
    let mut field = String::new();
    let mut quoted = false;
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        if quoted {
            match ch {
                '"' if chars.peek() == Some(&'"') => {
                    chars.next();
                    field.push('"');
                }
                '"' => quoted = false,
                _ => field.push(ch),
            }
            continue;
        }
        match ch {
            '"' if field.is_empty() => quoted = true,
            ',' => record.push(std::mem::take(&mut field)),
            '\n' => {
                record.push(std::mem::take(&mut field));
                records.push(std::mem::take(&mut record));
            }
            '\r' => {}
            _ => field.push(ch),
        }
    }
    if quoted {
        return Err(ReportError::Csv("unterminated quoted CSV field".into()));
    }
    if !field.is_empty() || !record.is_empty() {
        record.push(field);
        records.push(record);
    }
    Ok(records)
}

fn parse_number<T>(text: &str) -> Result<Option<T>, ReportError>
where
    T: FromStr,
    T::Err: fmt::Display,
{
    if text.is_empty() {
        Ok(None)
    } else {
        text.parse()
            .map(Some)
            .map_err(|error| ReportError::Csv(format!("invalid number: {error}")))
    }
}

/// Pretty JSON containing both rows and the aggregate.
pub fn export_json(report: &Report) -> Result<String, ReportError> {
    Ok(serde_json::to_string_pretty(report)?)
}

pub fn parse_json(text: &str) -> Result<Report, ReportError> {
    Ok(serde_json::from_str(text)?)
}

/// Plain-text summary for logs and diagnostics bundles.
pub fn summary_text(report: &Report) -> String {
    let a = &report.aggregate;
    let by_kind = join_counts(&a.by_kind);
    let by_source = join_counts(&a.by_source);
    let storage = a
        .storage_by_source
        .iter()
        .map(|(source, bytes)| format!("{source}={}", format_bytes(*bytes)))
        .collect::<Vec<_>>()
        .join(", ");
    let truncated = if a.rows_truncated { " (truncated)" } else { "" };
    format!(
        "Nova library report\n\
         Items: {} (exported: {}{truncated})\n\
         By kind: {by_kind}\n\
         By source: {by_source}\n\
         Total runtime: {}\n\
         Watched: {}; in progress: {}\n\
         Missing: {}; duplicate paths: {}\n\
         Storage by source: {storage}\n",
        a.total_items,
        report.rows.len(),
        format_duration(a.total_runtime_secs as f64),
        a.watched,
        a.in_progress,
        a.missing,
        a.duplicate_paths,
    )
}

fn join_counts(counts: &BTreeMap<String, usize>) -> String {
    if counts.is_empty() {
        "none".to_owned()
    } else {
        counts
            .iter()
            .map(|(name, count)| format!("{name}={count}"))
            .collect::<Vec<_>>()
            .join(", ")
    }
}

fn format_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KiB", "MiB", "GiB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Write to a sibling temp file, flush, then rename. An existing target is
/// refused unless `overwrite` is set; the temp file is removed on any failure.
/// `shortcut:` on Windows the replace removes the target just before renaming,
/// so a crash in that gap loses the old report (it never corrupts it); upgrade
/// to a transactional replace if that window matters.
pub fn write_atomic(path: &Path, bytes: &[u8], overwrite: bool) -> Result<(), ReportError> {
    if path.exists() && !overwrite {
        return Err(ReportError::Exists(path.to_owned()));
    }
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, AtomicOrdering::Relaxed)
    ));
    let temp = path.with_file_name(name);
    let result = (|| -> Result<(), ReportError> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&temp)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        match fs::rename(&temp, path) {
            Ok(()) => Ok(()),
            Err(_) if overwrite && path.exists() => {
                fs::remove_file(path)?;
                fs::rename(&temp, path)?;
                Ok(())
            }
            Err(error) => Err(ReportError::Io(error)),
        }
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64 as TestAtomic, Ordering as TestOrdering};
    use std::time::{SystemTime, UNIX_EPOCH};

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            static NEXT: TestAtomic = TestAtomic::new(0);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "nova-library-report-{label}-{}-{nanos}-{}",
                std::process::id(),
                NEXT.fetch_add(1, TestOrdering::Relaxed)
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn item(path: &str, kind: MediaKind, title: Option<&str>) -> ReportItem {
        let mut entry = ReportItem::new(
            LibraryItem {
                path: PathBuf::from(path),
                kind,
                metadata: LocalMetadata::default(),
                metadata_issue: None,
                sidecars: Default::default(),
            },
            "local",
        );
        entry.item.metadata.title = title.map(str::to_owned);
        entry
    }

    fn meta(
        entry: &mut ReportItem,
        show: Option<&str>,
        year: Option<u32>,
        season: Option<u32>,
        episode: Option<u32>,
        runtime: Option<u64>,
        genres: &[&str],
    ) {
        entry.item.metadata.show_title = show.map(str::to_owned);
        entry.item.metadata.year = year;
        entry.item.metadata.season = season;
        entry.item.metadata.episode = episode;
        entry.item.metadata.runtime_secs = runtime;
        entry.item.metadata.genres = genres.iter().map(|genre| (*genre).to_owned()).collect();
    }

    #[test]
    fn csv_roundtrip_preserves_unicode_quotes_and_newlines() {
        let mut entry = item(
            "C:/media/日本/Movie.mkv",
            MediaKind::Movie,
            Some("Quoted \"Title\"\nSecond line — 🎬"),
        );
        meta(
            &mut entry,
            None,
            Some(2024),
            None,
            None,
            Some(6_000),
            &["Drama, \"Dark\"", "日本"],
        );
        entry.source = "local, main".into();
        entry.watched = true;
        entry.progress = Some(42.4);
        entry.last_played_at = Some(1_700_000_000);

        let report = build_report([entry], &ReportFilter::default());
        let csv = export_csv(&report);
        assert!(csv.contains("\"\"Title\"\""));
        assert!(csv.contains("\nSecond line — 🎬"));
        assert!(csv.contains("\"local, main\""));
        assert_eq!(parse_csv(&csv).unwrap(), report.rows);
        let empty = parse_csv("").unwrap();
        assert!(empty.is_empty());
        assert!(parse_csv("a,b\n1,2\n").is_err());
    }

    #[test]
    fn json_roundtrip_preserves_rows_and_aggregate() {
        let mut entry = item("C:/media/A.mkv", MediaKind::Movie, Some("A"));
        entry.watched = true;
        entry.progress = Some(100.0);
        entry.size_bytes = Some(1_024);
        let report = build_report([entry], &ReportFilter::default());
        let json = export_json(&report).unwrap();
        assert!(json.contains("\"aggregate\""));
        assert_eq!(parse_json(&json).unwrap(), report);
        assert!(parse_json("{").is_err());
    }

    #[test]
    fn ordering_is_deterministic_and_rows_are_capped() {
        let mut entries = Vec::new();
        for (index, title) in ["Zulu", "Alpha", "Beta"].into_iter().enumerate() {
            let mut entry = item(
                &format!("C:/media/{index}.mkv"),
                MediaKind::Movie,
                Some(title),
            );
            entry.last_played_at = Some(index as i64);
            entries.push(entry);
        }
        let forward = build_report(entries.clone(), &ReportFilter::default());
        let reversed = build_report(entries.clone().into_iter().rev(), &ReportFilter::default());
        assert_eq!(forward.rows, reversed.rows);
        assert_eq!(forward.rows[0].title, "Alpha");

        let capped = build_report(
            entries,
            &ReportFilter {
                max_rows: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(capped.rows.len(), 2);
        assert!(capped.aggregate.rows_truncated);
        assert_eq!(capped.aggregate.total_items, forward.aggregate.total_items);
        let huge = build_report(
            [],
            &ReportFilter {
                max_rows: Some(MAX_ROWS + 100),
                ..Default::default()
            },
        );
        assert!(huge.rows.is_empty());
    }

    #[test]
    fn aggregates_count_kinds_sources_runtime_watching_missing_duplicates_and_storage() {
        let mut first = item("C:/Media/A.mkv", MediaKind::Movie, Some("A"));
        meta(
            &mut first,
            None,
            Some(2001),
            None,
            None,
            Some(1_200),
            &["Drama"],
        );
        first.watched = true;
        first.progress = Some(100.0);
        first.size_bytes = Some(1_000);

        let mut duplicate = item("c:/media/a.mkv", MediaKind::Movie, Some("A"));
        duplicate.progress = Some(40.0);
        duplicate.missing = true;
        duplicate.size_bytes = Some(500);
        duplicate.source = "nas".into();

        let mut episode = item("C:/TV/S01E01.mkv", MediaKind::Episode, Some("Pilot"));
        episode.source = "nas".into();
        episode.progress = Some(f64::NAN);

        let report = build_report([first, duplicate, episode], &ReportFilter::default());
        let a = &report.aggregate;
        assert_eq!(a.total_items, 3);
        assert_eq!(a.by_kind["movie"], 2);
        assert_eq!(a.by_kind["episode"], 1);
        assert_eq!(a.by_source["local"], 1);
        assert_eq!(a.by_source["nas"], 2);
        assert_eq!(a.total_runtime_secs, 1_200);
        assert_eq!(a.watched, 1);
        assert_eq!(a.in_progress, 1);
        assert_eq!(a.missing, 1);
        assert_eq!(a.duplicate_paths, 1);
        assert_eq!(a.storage_by_source["local"], 1_000);
        assert_eq!(a.storage_by_source["nas"], 500);
        assert!(!a.rows_truncated);

        let summary = summary_text(&report);
        assert!(summary.contains("movie=2"));
        assert!(summary.contains("nas=2"));
        assert!(summary.contains("Total runtime: 20:00"));
        assert!(summary.contains("Missing: 1; duplicate paths: 1"));
        assert!(summary.contains("local=1000 B"));
    }

    #[test]
    fn redaction_removes_credentials_queries_and_bare_secrets() {
        let mut entry = item(
            "https://alice:pw@cdn.example.test/private.mkv?token=abc123#frag",
            MediaKind::Movie,
            Some("https://bob:secret@host.test/x?api_key=zzz"),
        );
        meta(&mut entry, None, None, None, None, None, &[]);
        entry.source = "smb://user:pass@nas.example.test/Share".into();
        let report = build_report([entry], &ReportFilter::default());
        let row = &report.rows[0];
        assert_eq!(row.path_display, "https://cdn.example.test/…?<redacted>");
        assert_eq!(row.source, "smb://nas.example.test/…");
        assert_eq!(row.title, "https://host.test/…?<redacted>");
        assert!(!format!("{row:?}").contains("pw"));
        assert!(!format!("{row:?}").contains("abc123"));

        let magnet = item(
            "magnet:?xt=urn:btih:SECRET&dn=movie.mkv",
            MediaKind::Other,
            Some("token=abcdef"),
        );
        let row = &build_report([magnet], &ReportFilter::default()).rows[0];
        assert_eq!(row.path_display, "magnet:?xt=urn:btih:<redacted>");
        assert_eq!(row.title, "token=<redacted>");
    }

    #[test]
    fn cells_rows_and_genres_are_bounded() {
        let long = "x".repeat(MAX_CELL_CHARS + 100);
        let mut entry = item(&long, MediaKind::Movie, Some(&long));
        meta(
            &mut entry,
            None,
            None,
            None,
            None,
            None,
            &["genre"; MAX_GENRES + 10],
        );
        entry.source = long.clone();
        let report = build_report([entry], &ReportFilter::default());
        let row = &report.rows[0];
        assert_eq!(row.title.chars().count(), MAX_CELL_CHARS);
        assert_eq!(row.path_display.chars().count(), MAX_CELL_CHARS);
        assert_eq!(row.source.chars().count(), MAX_CELL_CHARS);
        assert_eq!(row.genres.len(), MAX_GENRES);

        let mut entry = item("C:/media/A.mkv", MediaKind::Movie, None);
        entry.item.metadata.title = None;
        let row = &build_report([entry], &ReportFilter::default()).rows[0];
        assert_eq!(row.title, "A");
    }

    #[test]
    fn kind_and_date_filters_are_inclusive() {
        let mut movie = item("C:/media/A.mkv", MediaKind::Movie, Some("A"));
        movie.last_played_at = Some(100);
        let mut episode = item("C:/TV/S01E01.mkv", MediaKind::Episode, Some("Pilot"));
        episode.last_played_at = Some(200);
        let mut undated = item("C:/media/B.mkv", MediaKind::Movie, Some("B"));
        undated.last_played_at = None;

        let report = build_report(
            [movie.clone(), episode.clone(), undated.clone()],
            &ReportFilter {
                kind: Some(MediaKind::Movie),
                from: Some(100),
                to: Some(100),
                ..Default::default()
            },
        );
        assert_eq!(report.rows.len(), 1);
        assert_eq!(report.rows[0].title, "A");

        let episodes = build_report(
            [movie, episode, undated],
            &ReportFilter {
                from: Some(150),
                ..Default::default()
            },
        );
        assert_eq!(episodes.rows.len(), 1);
        assert_eq!(episodes.rows[0].title, "Pilot");
    }

    #[test]
    fn atomic_write_refuses_overwrite_and_can_replace() {
        let temp = TempDir::new("atomic");
        let path = temp.0.join("nested/report.csv");
        write_atomic(&path, b"first", false).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"first".to_vec());

        assert!(matches!(
            write_atomic(&path, b"second", false),
            Err(ReportError::Exists(_))
        ));
        assert_eq!(fs::read(&path).unwrap(), b"first".to_vec());

        write_atomic(&path, b"second", true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), b"second".to_vec());
        assert_eq!(fs::read_dir(temp.0.join("nested")).unwrap().count(), 1);
    }
}
