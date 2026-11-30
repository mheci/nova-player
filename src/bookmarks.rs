//! UI-free timestamped bookmarks.
//!
//! Per-media, position-anchored bookmarks with optional chapter matching. This
//! module is pure model + JSON persistence: no GPUI, no database, no clock or
//! filesystem access. Callers supply timestamps and own all I/O.
//!
//! Media identity is a *safe* key: local paths use [`player::path_key`], while
//! network locations become a hash of their redacted form, so no userinfo,
//! token or query string can ever reach persisted JSON.

use std::collections::BTreeMap;
use std::error::Error as StdError;
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::playback_session::NET_KEY_PREFIX;
use crate::player::path_key;

/// Persisted schema version. Unknown versions are rejected, never migrated
/// silently.
pub const FORMAT_VERSION: u32 = 1;
/// Per-media ceiling; a media key never holds more than this many bookmarks.
pub const MAX_BOOKMARKS_PER_MEDIA: usize = 100;
pub const MAX_LABEL_BYTES: usize = 120;
pub const MAX_KEY_BYTES: usize = 1024;
/// Positions this close are considered the same bookmark.
pub const DEDUPE_WINDOW_SECS: f64 = 1.0;
/// Refuse to parse larger inputs before touching the JSON parser.
pub const MAX_PERSISTED_BYTES: usize = 2 * 1024 * 1024;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    TooLarge,
    Malformed(String),
    UnsupportedVersion(u32),
    Position,
    Label,
    NotFound,
    CapReached,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge => f.write_str("bookmark data exceeds the size limit"),
            Self::Malformed(message) => f.write_str(message),
            Self::UnsupportedVersion(version) => {
                write!(f, "unsupported bookmark format version {version}")
            }
            Self::Position => f.write_str(
                "bookmark position must be finite, non-negative and within the duration",
            ),
            Self::Label => {
                f.write_str("bookmark label is empty, oversized or contains control characters")
            }
            Self::NotFound => f.write_str("bookmark not found"),
            Self::CapReached => f.write_str("bookmark limit reached for this media"),
        }
    }
}

impl StdError for Error {}

/// A safe, persisted media identity. Obtain one with [`media_key`]; never build
/// it from an unredacted network location by hand.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct MediaKey(String);

impl MediaKey {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

fn is_safe_net_key(text: &str) -> bool {
    text.strip_prefix(NET_KEY_PREFIX)
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn looks_network(text: &str) -> bool {
    text.starts_with(NET_KEY_PREFIX) || text.contains("://") || text.starts_with("magnet:")
}

/// Derive the safe key for a media location. Already-hashed keys and local
/// `path_key`s are returned unchanged, so this is idempotent.
pub fn media_key(location: &str) -> MediaKey {
    if is_safe_net_key(location) {
        return MediaKey(location.to_owned());
    }
    if looks_network(location) {
        MediaKey(format!(
            "{NET_KEY_PREFIX}{:016x}",
            fnv1a(&redact_net(location))
        ))
    } else {
        MediaKey(path_key(Path::new(location)))
    }
}

/// Strip userinfo and query/fragment so credentials cannot leak into a key and
/// the key stays stable across token refreshes. Mirrors `playback_session`.
fn redact_net(text: &str) -> String {
    let Some(scheme_end) = text.find("://") else {
        return text.split('?').next().unwrap_or(text).to_owned();
    };
    let scheme_end = scheme_end + 3;
    let rest = &text[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let tail = &rest[authority_end..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    format!("{}{}{}", &text[..scheme_end], host, &tail[..path_end])
}

fn fnv1a(text: &str) -> u64 {
    let mut hash = FNV_OFFSET;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

/// Sanitize a key read from disk: keep valid hashed/local keys verbatim, hash
/// anything that still looks like a raw network location.
fn sanitize_key(raw: &str) -> Option<MediaKey> {
    if raw.is_empty()
        || raw.len() > MAX_KEY_BYTES
        || raw.chars().any(|c| c.is_control() && c != '\u{0}')
    {
        return None;
    }
    if is_safe_net_key(raw) || !looks_network(raw) {
        Some(MediaKey(raw.to_owned()))
    } else {
        Some(media_key(raw))
    }
}

/// The chapter a position falls into, when the caller knows the chapters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChapterMatch {
    /// One-based chapter number.
    pub index: usize,
    pub title: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Chapter {
    pub start_seconds: f64,
    pub title: String,
}

/// Last chapter whose start is at or before `position_seconds`.
pub fn chapter_at(position_seconds: f64, chapters: &[Chapter]) -> Option<ChapterMatch> {
    chapters
        .iter()
        .enumerate()
        .rev()
        .find(|(_, chapter)| chapter.start_seconds <= position_seconds)
        .map(|(index, chapter)| ChapterMatch {
            index: index + 1,
            title: chapter.title.clone(),
        })
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    pub id: u64,
    pub position_seconds: f64,
    pub label: String,
    /// Caller-supplied unix seconds.
    pub created_at: i64,
    pub chapter: Option<ChapterMatch>,
}

#[derive(Debug, Clone)]
pub struct AddBookmark {
    pub position_seconds: f64,
    /// `None` or `<= 0` means duration is unknown, so no upper bound applies.
    pub duration_seconds: Option<f64>,
    /// `None` auto-labels as `Chapter N` or the position as `M:SS` / `H:MM:SS`.
    pub label: Option<String>,
    pub created_at: i64,
    pub chapter: Option<ChapterMatch>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct ImportReport {
    pub added: usize,
    pub skipped: usize,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct BookmarkStore {
    media: BTreeMap<MediaKey, Vec<Bookmark>>,
    next_id: u64,
}

impl BookmarkStore {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add a bookmark, returning an existing one instead when its position is
    /// within [`DEDUPE_WINDOW_SECS`]. The returned bookmark is sorted-ready in
    /// the store's list, which is always kept ordered by position.
    pub fn add(&mut self, media: &MediaKey, input: AddBookmark) -> Result<Bookmark, Error> {
        validate_position(input.position_seconds, input.duration_seconds)?;
        if input.created_at < 0 {
            return Err(Error::Malformed("created_at must be non-negative".into()));
        }
        let chapter = match input.chapter {
            Some(mut chapter) => {
                chapter.title = clean_label(&chapter.title)?;
                Some(chapter)
            }
            None => None,
        };
        let label = match input.label {
            Some(raw) => clean_label(&raw)?,
            None => match &chapter {
                Some(chapter) => format!("Chapter {}", chapter.index),
                None => format_time(input.position_seconds),
            },
        };

        let list = self.media.entry(media.clone()).or_default();
        if let Some(existing) = list
            .iter()
            .find(|bookmark| near(bookmark.position_seconds, input.position_seconds))
        {
            return Ok(existing.clone());
        }
        if list.len() >= MAX_BOOKMARKS_PER_MEDIA {
            return Err(Error::CapReached);
        }
        let bookmark = Bookmark {
            id: self.next_id,
            position_seconds: input.position_seconds,
            label,
            created_at: input.created_at,
            chapter,
        };
        self.next_id = self.next_id.saturating_add(1);
        list.push(bookmark.clone());
        sort_bookmarks(list);
        Ok(bookmark)
    }

    pub fn rename(&mut self, media: &MediaKey, id: u64, label: &str) -> Result<(), Error> {
        let label = clean_label(label)?;
        let list = self.media.get_mut(media).ok_or(Error::NotFound)?;
        let bookmark = list
            .iter_mut()
            .find(|bookmark| bookmark.id == id)
            .ok_or(Error::NotFound)?;
        bookmark.label = label;
        Ok(())
    }

    pub fn delete(&mut self, media: &MediaKey, id: u64) -> Result<Bookmark, Error> {
        let removed = {
            let list = self.media.get_mut(media).ok_or(Error::NotFound)?;
            let index = list
                .iter()
                .position(|bookmark| bookmark.id == id)
                .ok_or(Error::NotFound)?;
            list.remove(index)
        };
        if self.media.get(media).is_some_and(Vec::is_empty) {
            self.media.remove(media);
        }
        Ok(removed)
    }

    /// Bookmarks for a media, always sorted by position. Unknown media yields
    /// an empty slice.
    pub fn list(&self, media: &MediaKey) -> &[Bookmark] {
        self.media.get(media).map(Vec::as_slice).unwrap_or_default()
    }

    pub fn to_json(&self) -> Result<String, Error> {
        let media = self
            .media
            .iter()
            .map(|(key, bookmarks)| (key.0.as_str(), bookmarks))
            .collect();
        serde_json::to_string(&OutStore {
            version: FORMAT_VERSION,
            media,
        })
        .map_err(|error| Error::Malformed(error.to_string()))
    }

    /// Replace the whole store with a validated versioned JSON document.
    pub fn from_json(text: &str) -> Result<Self, Error> {
        parse_store(text)
    }

    /// Merge a validated document into this store. Identity is the media key
    /// plus a position window: a near-identical incoming position is skipped
    /// (the existing label/chapter wins), genuinely new positions are added
    /// with fresh ids. Re-importing the same file is therefore a no-op.
    pub fn merge_json(&mut self, text: &str) -> Result<ImportReport, Error> {
        let incoming = parse_store(text)?;
        let mut report = ImportReport::default();
        for (key, bookmarks) in incoming.media {
            let list = self.media.entry(key).or_default();
            for mut bookmark in bookmarks {
                if list
                    .iter()
                    .any(|existing| near(existing.position_seconds, bookmark.position_seconds))
                {
                    report.skipped += 1;
                    continue;
                }
                if list.len() >= MAX_BOOKMARKS_PER_MEDIA {
                    return Err(Error::CapReached);
                }
                bookmark.id = self.next_id;
                self.next_id = self.next_id.saturating_add(1);
                list.push(bookmark);
                report.added += 1;
            }
            sort_bookmarks(list);
        }
        Ok(report)
    }
}

fn near(left: f64, right: f64) -> bool {
    (left - right).abs() <= DEDUPE_WINDOW_SECS
}

fn sort_bookmarks(list: &mut [Bookmark]) {
    list.sort_by(|a, b| {
        a.position_seconds
            .total_cmp(&b.position_seconds)
            .then_with(|| a.id.cmp(&b.id))
    });
}

fn validate_position(position: f64, duration: Option<f64>) -> Result<(), Error> {
    if !position.is_finite() || position < 0.0 {
        return Err(Error::Position);
    }
    if duration
        .is_some_and(|duration| duration.is_finite() && duration > 0.0 && position > duration)
    {
        return Err(Error::Position);
    }
    Ok(())
}

fn clean_label(raw: &str) -> Result<String, Error> {
    let stripped: String = raw.chars().filter(|c| !c.is_control()).collect();
    let cleaned = stripped.trim();
    if cleaned.is_empty() || cleaned.len() > MAX_LABEL_BYTES {
        return Err(Error::Label);
    }
    Ok(cleaned.to_owned())
}

fn format_time(seconds: f64) -> String {
    let total = seconds.max(0.0) as u64;
    let hours = total / 3600;
    let minutes = (total % 3600) / 60;
    let secs = total % 60;
    if hours > 0 {
        format!("{hours}:{minutes:02}:{secs:02}")
    } else {
        format!("{minutes}:{secs:02}")
    }
}

#[derive(Serialize)]
struct OutStore<'a> {
    version: u32,
    media: BTreeMap<&'a str, &'a Vec<Bookmark>>,
}

#[derive(Deserialize)]
struct InStore {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    media: BTreeMap<String, Vec<Bookmark>>,
}

fn parse_store(text: &str) -> Result<BookmarkStore, Error> {
    if text.len() > MAX_PERSISTED_BYTES {
        return Err(Error::TooLarge);
    }
    let incoming: InStore =
        serde_json::from_str(text).map_err(|error| Error::Malformed(error.to_string()))?;
    if incoming.version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion(incoming.version));
    }

    let mut store = BookmarkStore::default();
    for (raw_key, bookmarks) in incoming.media {
        let key =
            sanitize_key(&raw_key).ok_or_else(|| Error::Malformed("invalid media key".into()))?;
        if bookmarks.len() > MAX_BOOKMARKS_PER_MEDIA {
            return Err(Error::CapReached);
        }
        let mut list = Vec::with_capacity(bookmarks.len());
        for mut bookmark in bookmarks {
            validate_position(bookmark.position_seconds, None)?;
            if bookmark.created_at < 0 {
                return Err(Error::Malformed("negative created_at".into()));
            }
            bookmark.label = clean_label(&bookmark.label)?;
            if let Some(mut chapter) = bookmark.chapter.take() {
                chapter.title = clean_label(&chapter.title)?;
                bookmark.chapter = Some(chapter);
            }
            if list.iter().any(|existing: &Bookmark| {
                near(existing.position_seconds, bookmark.position_seconds)
            }) {
                continue;
            }
            store.next_id = store.next_id.max(bookmark.id).saturating_add(1);
            list.push(bookmark);
        }
        sort_bookmarks(&mut list);
        store.media.insert(key, list);
    }
    Ok(store)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::player::path_key as local_path_key;
    use std::path::Path;

    fn input(position: f64, label: Option<&str>, created_at: i64) -> AddBookmark {
        AddBookmark {
            position_seconds: position,
            duration_seconds: None,
            label: label.map(str::to_owned),
            created_at,
            chapter: None,
        }
    }

    #[test]
    fn crud_dedupe_and_sorting() {
        let media = media_key("C:\\videos\\movie.mkv");
        let mut store = BookmarkStore::new();
        assert!(store.list(&media).is_empty());

        let at_ten = store.add(&media, input(10.0, Some("intro"), 1000)).unwrap();
        let at_hundred = store.add(&media, input(100.0, None, 1001)).unwrap();
        let at_fifty = store.add(&media, input(50.0, None, 1002)).unwrap();

        let positions: Vec<_> = store
            .list(&media)
            .iter()
            .map(|b| b.position_seconds)
            .collect();
        assert_eq!(positions, vec![10.0, 50.0, 100.0]);

        // Near-identical position is a dedupe: no new bookmark, id unchanged.
        let duplicate = store.add(&media, input(10.5, Some("other"), 1003)).unwrap();
        assert_eq!(duplicate.id, at_ten.id);
        assert_eq!(store.list(&media).len(), 3);

        store.rename(&media, at_fifty.id, "middle").unwrap();
        assert_eq!(store.list(&media)[1].label, "middle");
        assert_eq!(store.rename(&media, 999, "x"), Err(Error::NotFound));

        let removed = store.delete(&media, at_hundred.id).unwrap();
        assert_eq!(removed.id, at_hundred.id);
        assert_eq!(store.list(&media).len(), 2);
        assert_eq!(store.delete(&media, at_hundred.id), Err(Error::NotFound));

        store.delete(&media, at_ten.id).unwrap();
        store.delete(&media, at_fifty.id).unwrap();
        assert!(store.list(&media).is_empty());
    }

    #[test]
    fn duration_bounds_and_finite_positions() {
        let media = media_key("a.mp4");
        let mut store = BookmarkStore::new();
        for position in [-1.0, f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert_eq!(
                store.add(&media, input(position, None, 0)),
                Err(Error::Position)
            );
        }

        let mut bounded = input(101.0, None, 0);
        bounded.duration_seconds = Some(100.0);
        assert_eq!(store.add(&media, bounded), Err(Error::Position));

        let mut at_end = input(100.0, None, 0);
        at_end.duration_seconds = Some(100.0);
        assert!(store.add(&media, at_end).is_ok());

        // Unknown/zero duration imposes no upper bound.
        let mut unknown = input(10_000.0, None, 0);
        unknown.duration_seconds = Some(0.0);
        assert!(store.add(&media, unknown).is_ok());
        assert!(store.add(&media, input(20_000.0, None, 0)).is_ok());
    }

    #[test]
    fn network_locations_are_redacted_and_local_paths_use_path_key() {
        let secret = "https://alice:hunter2@secret.example.test/v.mp4?token=abc123#frag";
        let key = media_key(secret);
        let text = key.as_str();
        assert!(text.starts_with(NET_KEY_PREFIX));
        for needle in ["alice", "hunter2", "token", "secret.example.test", "v.mp4"] {
            assert!(!text.contains(needle), "key leaked {needle}");
        }
        // Stable across token refreshes and idempotent once hashed.
        let refreshed = "https://alice:hunter2@secret.example.test/v.mp4?token=xyz789#other";
        assert_eq!(key, media_key(refreshed));
        assert_eq!(key, media_key(text));

        let local = media_key("C:\\Videos\\Movie.mkv");
        assert_eq!(
            local.as_str(),
            local_path_key(Path::new("C:\\Videos\\Movie.mkv"))
        );
        assert!(!local.as_str().contains("://"));

        let mut store = BookmarkStore::new();
        store.add(&key, input(42.0, Some("spot"), 1)).unwrap();
        let json = store.to_json().unwrap();
        for needle in ["alice", "hunter2", "token=abc123", "secret.example.test"] {
            assert!(!json.contains(needle), "JSON leaked {needle}");
        }
    }

    #[test]
    fn labels_auto_from_time_or_chapter_and_are_bounded() {
        let media = media_key("a.mp4");
        let mut store = BookmarkStore::new();
        assert_eq!(
            store.add(&media, input(5.0, None, 1)).unwrap().label,
            "0:05"
        );
        assert_eq!(
            store.add(&media, input(3661.0, None, 2)).unwrap().label,
            "1:01:01"
        );

        let mut chaptered = input(90.0, None, 3);
        chaptered.chapter = Some(ChapterMatch {
            index: 2,
            title: "Act Two".into(),
        });
        let added = store.add(&media, chaptered).unwrap();
        assert_eq!(added.label, "Chapter 2");
        assert_eq!(added.chapter.unwrap().title, "Act Two");

        let dirty = store
            .add(&media, input(200.0, Some("a\u{1}b\tc"), 4))
            .unwrap();
        assert_eq!(dirty.label, "abc");
        assert_eq!(
            store.add(&media, input(300.0, Some("   "), 5)),
            Err(Error::Label)
        );
        let too_long = "x".repeat(MAX_LABEL_BYTES + 1);
        assert_eq!(
            store.add(&media, input(400.0, Some(&too_long), 6)),
            Err(Error::Label)
        );
        assert_eq!(
            chapter_at(
                90.0,
                &[
                    Chapter {
                        start_seconds: 0.0,
                        title: "Act One".into()
                    },
                    Chapter {
                        start_seconds: 60.0,
                        title: "Act Two".into()
                    },
                ],
            ),
            Some(ChapterMatch {
                index: 2,
                title: "Act Two".into()
            })
        );
        assert_eq!(chapter_at(1.0, &[]), None);
    }

    #[test]
    fn export_import_roundtrip_and_merge_is_idempotent() {
        let local = media_key("C:\\videos\\a.mkv");
        let net = media_key("https://u:p@host/v.mp4?token=t");
        let mut store = BookmarkStore::new();
        store
            .add(&local, input(10.0, Some("opening"), 1000))
            .unwrap();
        store.add(&local, input(60.0, None, 1001)).unwrap();
        store
            .add(&net, input(42.0, Some("net spot"), 1002))
            .unwrap();

        let json = store.to_json().unwrap();
        let restored = BookmarkStore::from_json(&json).unwrap();
        assert_eq!(restored, store);

        let mut merged = BookmarkStore::new();
        let first = merged.merge_json(&json).unwrap();
        assert_eq!(
            first,
            ImportReport {
                added: 3,
                skipped: 0
            }
        );
        let second = merged.merge_json(&json).unwrap();
        assert_eq!(
            second,
            ImportReport {
                added: 0,
                skipped: 3
            }
        );
        assert_eq!(merged, store);

        // A genuinely new position merges in.
        let mut other = BookmarkStore::new();
        other.add(&local, input(600.0, Some("late"), 2000)).unwrap();
        let report = merged.merge_json(&other.to_json().unwrap()).unwrap();
        assert_eq!(report.added, 1);
        assert_eq!(merged.list(&local).len(), 3);
    }

    #[test]
    fn corrupt_and_oversized_inputs_are_rejected() {
        assert!(BookmarkStore::from_json("{not json").is_err());
        assert_eq!(
            BookmarkStore::from_json(r#"{"version":99,"media":{}}"#),
            Err(Error::UnsupportedVersion(99))
        );
        let oversized = format!(
            "{{\"version\":{FORMAT_VERSION},\"media\":{{\"x\":{}}}}}",
            "0".repeat(MAX_PERSISTED_BYTES)
        );
        assert_eq!(BookmarkStore::from_json(&oversized), Err(Error::TooLarge));

        let bad_position = format!(
            r#"{{"version":{FORMAT_VERSION},"media":{{"a.mp4":[{{"id":1,"position_seconds":-5.0,"label":"x","created_at":1,"chapter":null}}]}}}}"#
        );
        assert_eq!(
            BookmarkStore::from_json(&bad_position),
            Err(Error::Position)
        );

        // A raw secret URL in an imported key is re-hashed, never persisted.
        let raw_key = "https://u:hunter2@secret.test/v.mp4?token=abc";
        let with_secret = format!(
            r#"{{"version":{FORMAT_VERSION},"media":{{"{}":[{{"id":1,"position_seconds":1.0,"label":"x","created_at":1,"chapter":null}}]}}}}"#,
            raw_key.replace('"', "\\\"")
        );
        let store = BookmarkStore::from_json(&with_secret).unwrap();
        let json = store.to_json().unwrap();
        for needle in ["hunter2", "token=abc", "secret.test"] {
            assert!(!json.contains(needle), "imported JSON leaked {needle}");
        }
    }

    #[test]
    fn per_media_cap_blocks_new_but_not_duplicates() {
        let media = media_key("a.mp4");
        let mut store = BookmarkStore::new();
        for i in 0..MAX_BOOKMARKS_PER_MEDIA {
            store.add(&media, input(i as f64 * 2.0, None, 1)).unwrap();
        }
        assert_eq!(store.list(&media).len(), MAX_BOOKMARKS_PER_MEDIA);
        assert_eq!(
            store.add(&media, input(2.0, Some("dup"), 2)).unwrap().label,
            "0:02"
        );
        assert_eq!(store.list(&media).len(), MAX_BOOKMARKS_PER_MEDIA);
        let mut overflow = input(1_000.0, None, 3);
        overflow.duration_seconds = Some(2_000.0);
        assert_eq!(store.add(&media, overflow), Err(Error::CapReached));
    }
}
