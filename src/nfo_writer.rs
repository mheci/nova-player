//! UI-free Kodi-compatible NFO writer for local media sidecars.
//!
//! The element set mirrors what [`crate::library::parse_nfo_text`] reads so a
//! written file round-trips through the library parser. Additional Kodi fields
//! (original title, outline, ratings, studio, premiered, ids, actors) are
//! emitted for other consumers but are ignored by that parser.
//!
//! The parser rejects `<tvshow>` roots, so no TV-show variant is produced.
//! Unknown fields from an existing NFO are **not** preserved on rewrite: call
//! [`serialize_nfo`] from a complete [`NfoMetadata`] value instead of patching
//! an existing document.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::library::MediaKind;

/// Matches the parser's size limit in `library.rs`.
const MAX_OUTPUT_BYTES: usize = 4 * 1024 * 1024;
const MAX_FIELD_BYTES: usize = 64 * 1024;
const MAX_LIST_ITEMS: usize = 512;
const MAX_YEAR: u32 = 9999;
const MAX_SEASON: u32 = 99;
const MAX_EPISODE: u32 = 9999;

#[derive(Debug, Clone, PartialEq)]
pub struct NfoRating {
    pub name: Option<String>,
    pub value: f64,
    /// Defaults to `10.0` when absent.
    pub max: Option<f64>,
    pub default: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NfoActor {
    pub name: String,
    pub role: Option<String>,
    pub thumb: Option<String>,
}

/// One Kodi NFO document. Text fields are trimmed; empty values are omitted.
/// `uniqueids` holds `(type, value)` pairs exactly as
/// [`crate::library::LocalMetadata::provider_ids`] does.
#[derive(Debug, Clone, PartialEq)]
pub struct NfoMetadata {
    pub kind: MediaKind,
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub plot: Option<String>,
    pub outline: Option<String>,
    pub premiered: Option<String>,
    /// Episode air date (`<aired>`); `premiered` is used for movies.
    pub aired: Option<String>,
    /// Seconds, matching `LocalMetadata::runtime_secs`; written as minutes.
    pub runtime_secs: Option<u64>,
    pub studio: Option<String>,
    pub genres: Vec<String>,
    pub ratings: Vec<NfoRating>,
    pub ids: Vec<String>,
    pub uniqueids: Vec<(String, String)>,
    pub actors: Vec<NfoActor>,
    /// Relative paths or http(s) URLs, resolved by the parser against the NFO directory.
    pub thumbnails: Vec<String>,
    pub posters: Vec<String>,
    pub fanart: Vec<String>,
}

impl Default for NfoMetadata {
    fn default() -> Self {
        Self {
            kind: MediaKind::Movie,
            title: None,
            original_title: None,
            show_title: None,
            year: None,
            season: None,
            episode: None,
            plot: None,
            outline: None,
            premiered: None,
            aired: None,
            runtime_secs: None,
            studio: None,
            genres: Vec::new(),
            ratings: Vec::new(),
            ids: Vec::new(),
            uniqueids: Vec::new(),
            actors: Vec::new(),
            thumbnails: Vec::new(),
            posters: Vec::new(),
            fanart: Vec::new(),
        }
    }
}

/// Derive the sibling sidecar path used by [`crate::library::local_item`].
pub fn nfo_path_for_media(media: &Path) -> Result<PathBuf, String> {
    let raw = path_text(media)?;
    if raw.chars().any(char::is_control)
        || media
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        || media.file_name().is_none()
    {
        return Err(format!("unsafe media path: {raw}"));
    }
    Ok(media.with_extension("nfo"))
}

/// Serialize a bounded, XML-escaped Kodi NFO document.
pub fn serialize_nfo(metadata: &NfoMetadata) -> Result<String, String> {
    let root = match metadata.kind {
        MediaKind::Movie => "movie",
        MediaKind::Episode => "episodedetails",
        MediaKind::Other => return Err("unsupported NFO kind: Other".into()),
    };
    let mut out = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    out.push('<');
    out.push_str(root);
    out.push_str(">\n");

    let text = |value: &Option<String>, field: &str| clean(value.as_deref(), field);
    let title = text(&metadata.title, "title")?;
    let original = text(&metadata.original_title, "originaltitle")?;
    let show = text(&metadata.show_title, "showtitle")?;
    let plot = text(&metadata.plot, "plot")?;
    let outline = text(&metadata.outline, "outline")?;
    let premiered = date(&metadata.premiered, "premiered")?;
    let aired = date(&metadata.aired, "aired")?;
    let studio = text(&metadata.studio, "studio")?;
    let genres = clean_list(&metadata.genres, "genre")?;
    let ids = clean_list(&metadata.ids, "id")?;
    let thumbnails = clean_list(&metadata.thumbnails, "thumb")?;
    let posters = clean_list(&metadata.posters, "poster")?;
    let fanart = clean_list(&metadata.fanart, "fanart")?;

    for (name, value) in [
        ("title", title.as_deref()),
        ("originaltitle", original.as_deref()),
        ("showtitle", show.as_deref()),
        ("plot", plot.as_deref()),
        ("outline", outline.as_deref()),
        ("premiered", premiered.as_deref()),
        ("aired", aired.as_deref()),
        ("studio", studio.as_deref()),
    ] {
        if let Some(value) = value {
            element(&mut out, "  ", name, value);
        }
    }
    if let Some(year) = metadata.year {
        number(&mut out, "  ", "year", u64::from(year), MAX_YEAR, "year")?;
    }
    if let Some(season) = metadata.season {
        number(
            &mut out,
            "  ",
            "season",
            u64::from(season),
            MAX_SEASON,
            "season",
        )?;
    }
    if let Some(episode) = metadata.episode {
        number(
            &mut out,
            "  ",
            "episode",
            u64::from(episode),
            MAX_EPISODE,
            "episode",
        )?;
    }
    if let Some(secs) = metadata.runtime_secs {
        if secs == 0 || secs > u64::from(u32::MAX) {
            return Err(format!("runtime_secs out of range: {secs}"));
        }
        element(
            &mut out,
            "  ",
            "runtime",
            &format!("{:.6}", secs as f64 / 60.0),
        );
    }
    for genre in &genres {
        element(&mut out, "  ", "genre", genre);
    }

    if !metadata.ratings.is_empty() {
        if metadata.ratings.len() > MAX_LIST_ITEMS {
            return Err(format!("ratings exceed {MAX_LIST_ITEMS} items"));
        }
        out.push_str("  <ratings>\n");
        for rating in &metadata.ratings {
            let name = clean(rating.name.as_deref(), "rating name")?;
            let max = rating.max.unwrap_or(10.0);
            if !rating.value.is_finite()
                || rating.value < 0.0
                || rating.value > max
                || max <= 0.0
                || !max.is_finite()
            {
                return Err(format!("invalid rating: {:?}", rating.value));
            }
            let mut attrs = Vec::new();
            if let Some(name) = name {
                attrs.push(("name", name));
            }
            attrs.push(("max", format!("{max}")));
            if rating.default {
                attrs.push(("default", "true".into()));
            }
            element_with_attrs(
                &mut out,
                "    ",
                "rating",
                &attrs,
                &format!("{}", rating.value),
            );
        }
        out.push_str("  </ratings>\n");
    }
    for id in &ids {
        element(&mut out, "  ", "id", id);
    }
    if metadata.uniqueids.len() > MAX_LIST_ITEMS {
        return Err(format!("uniqueids exceed {MAX_LIST_ITEMS} items"));
    }
    for (kind, value) in &metadata.uniqueids {
        let kind = clean(Some(kind), "uniqueid type")?.ok_or("empty uniqueid type")?;
        let value = clean(Some(value), "uniqueid")?.ok_or("empty uniqueid")?;
        element_with_attrs(&mut out, "  ", "uniqueid", &[("type", kind)], &value);
    }
    if metadata.actors.len() > MAX_LIST_ITEMS {
        return Err(format!("actors exceed {MAX_LIST_ITEMS} items"));
    }
    for actor in &metadata.actors {
        let name = clean(Some(&actor.name), "actor name")?.ok_or("empty actor name")?;
        let role = clean(actor.role.as_deref(), "actor role")?;
        let thumb = clean(actor.thumb.as_deref(), "actor thumb")?;
        out.push_str("  <actor>\n");
        element(&mut out, "    ", "name", &name);
        if let Some(role) = role {
            element(&mut out, "    ", "role", &role);
        }
        if let Some(thumb) = thumb {
            element(&mut out, "    ", "thumb", &thumb);
        }
        out.push_str("  </actor>\n");
    }
    for thumb in &thumbnails {
        element(&mut out, "  ", "thumb", thumb);
    }
    for poster in &posters {
        element(&mut out, "  ", "poster", poster);
    }
    if !fanart.is_empty() {
        out.push_str("  <fanart>\n");
        for thumb in &fanart {
            element(&mut out, "    ", "thumb", thumb);
        }
        out.push_str("  </fanart>\n");
    }

    out.push_str("</");
    out.push_str(root);
    out.push_str(">\n");
    if out.len() > MAX_OUTPUT_BYTES {
        return Err(format!("NFO exceeds the {MAX_OUTPUT_BYTES}-byte limit"));
    }
    Ok(out)
}

/// Atomically write `metadata` to a caller-supplied `*.nfo` path. Existing
/// files are replaced only when `overwrite` is true.
pub fn write_nfo(path: &Path, metadata: &NfoMetadata, overwrite: bool) -> Result<(), String> {
    let raw = path_text(path)?;
    if raw.chars().any(char::is_control)
        || path
            .components()
            .any(|part| matches!(part, Component::ParentDir | Component::CurDir))
        || path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_none_or(|ext| !ext.eq_ignore_ascii_case("nfo"))
    {
        return Err(format!("unsafe NFO path: {raw}"));
    }
    let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) else {
        return Err(format!("NFO path has no directory: {raw}"));
    };
    if !parent.is_dir() {
        return Err(format!(
            "NFO directory does not exist: {}",
            parent.display()
        ));
    }
    if path.exists() && !overwrite {
        return Err(format!("refusing to overwrite {}", path.display()));
    }
    let xml = serialize_nfo(metadata)?;

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(
        ".tmp-{}-{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let tmp = path.with_file_name(name);
    let result = (|| -> Result<(), String> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("open temp file {}: {e}", tmp.display()))?;
        file.write_all(xml.as_bytes())
            .map_err(|e| format!("write temp file: {e}"))?;
        file.sync_all()
            .map_err(|e| format!("flush temp file: {e}"))?;
        drop(file);
        fs::rename(&tmp, path).map_err(|e| format!("replace {}: {e}", path.display()))
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

fn path_text(path: &Path) -> Result<String, String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| format!("path is not valid UTF-8: {}", path.display()))
}

fn clean(value: Option<&str>, field: &str) -> Result<Option<String>, String> {
    let Some(value) = value else {
        return Ok(None);
    };
    if value.len() > MAX_FIELD_BYTES {
        return Err(format!("{field} exceeds {MAX_FIELD_BYTES} bytes"));
    }
    if value.chars().any(|ch| {
        !(ch == '\t'
            || ch == '\n'
            || ch == '\r'
            || (ch >= '\u{20}' && ch != '\u{fffe}' && ch != '\u{ffff}'))
    }) {
        return Err(format!("{field} contains an invalid XML character"));
    }
    let trimmed = value.trim();
    Ok((!trimmed.is_empty()).then(|| trimmed.to_owned()))
}

fn clean_list(values: &[String], field: &str) -> Result<Vec<String>, String> {
    if values.len() > MAX_LIST_ITEMS {
        return Err(format!("{field} exceeds {MAX_LIST_ITEMS} items"));
    }
    let mut cleaned = Vec::new();
    for value in values {
        if let Some(value) = clean(Some(value), field)? {
            cleaned.push(value);
        }
    }
    Ok(cleaned)
}

// shortcut: dates are shape-checked with days 1..=31 but not per-month or leap-year validated,
// upgrade if a provider can emit otherwise well-formed impossible dates.
fn date(value: &Option<String>, field: &str) -> Result<Option<String>, String> {
    let Some(value) = clean(value.as_deref(), field)? else {
        return Ok(None);
    };
    let parts: Vec<&str> = value.split('-').collect();
    let valid = parts.len() == 3
        && parts[0].len() == 4
        && parts[1].len() == 2
        && parts[2].len() == 2
        && parts
            .iter()
            .all(|part| part.bytes().all(|b| b.is_ascii_digit()))
        && parts[1].parse::<u32>().is_ok_and(|m| (1..=12).contains(&m))
        && parts[2].parse::<u32>().is_ok_and(|d| (1..=31).contains(&d));
    if valid {
        Ok(Some(value))
    } else {
        Err(format!("invalid {field} date: {value}"))
    }
}

fn number(
    out: &mut String,
    indent: &str,
    name: &str,
    value: u64,
    max: u32,
    field: &str,
) -> Result<(), String> {
    if value == 0 || value > u64::from(max) {
        return Err(format!("{field} out of range: {value}"));
    }
    element(out, indent, name, &value.to_string());
    Ok(())
}

fn element(out: &mut String, indent: &str, name: &str, value: &str) {
    out.push_str(indent);
    out.push('<');
    out.push_str(name);
    out.push('>');
    escape_xml(value, out);
    out.push_str("</");
    out.push_str(name);
    out.push_str(">\n");
}

fn element_with_attrs(
    out: &mut String,
    indent: &str,
    name: &str,
    attrs: &[(&str, String)],
    value: &str,
) {
    out.push_str(indent);
    out.push('<');
    out.push_str(name);
    for (key, attr) in attrs {
        out.push(' ');
        out.push_str(key);
        out.push_str("=\"");
        escape_xml(attr, out);
        out.push('"');
    }
    out.push('>');
    escape_xml(value, out);
    out.push_str("</");
    out.push_str(name);
    out.push_str(">\n");
}

fn escape_xml(value: &str, out: &mut String) {
    for ch in value.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            _ => out.push(ch),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::parse_nfo;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "nova-nfo-writer-{label}-{}-{id}-{nanos}",
                std::process::id()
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

    fn movie_metadata() -> NfoMetadata {
        NfoMetadata {
            kind: MediaKind::Movie,
            title: Some("Arrival".into()),
            original_title: Some("Arrival (original)".into()),
            year: Some(2016),
            plot: Some("A linguist meets visitors < 12 & > 7".into()),
            outline: Some("Aliens & linguistics".into()),
            runtime_secs: Some(6960),
            studio: Some("Paramount & \"Others\"".into()),
            premiered: Some("2016-11-11".into()),
            genres: vec!["Science Fiction".into(), "Drama".into(), "Drama".into()],
            ratings: vec![NfoRating {
                name: Some("imdb".into()),
                value: 7.9,
                max: Some(10.0),
                default: true,
            }],
            ids: vec!["tt2543164".into()],
            uniqueids: vec![
                ("tmdb".into(), "329865".into()),
                ("imdb".into(), "tt2543164".into()),
            ],
            actors: vec![NfoActor {
                name: "Amy <Adams> & Friends".into(),
                role: Some("Louise".into()),
                thumb: Some("amy.jpg".into()),
            }],
            thumbnails: vec!["poster.jpg".into()],
            posters: vec!["art/cover.jpg".into()],
            fanart: vec!["fanart.jpg".into()],
            ..Default::default()
        }
    }

    #[test]
    fn movie_roundtrips_every_field_the_parser_reads() {
        let temp = TempDir::new("movie");
        let media = temp.0.join("Arrival (2016).mkv");
        let path = nfo_path_for_media(&media).unwrap();
        assert_eq!(path, temp.0.join("Arrival (2016).nfo"));
        write_nfo(&path, &movie_metadata(), false).unwrap();

        let parsed = parse_nfo(&path).unwrap();
        assert_eq!(parsed.kind, MediaKind::Movie);
        let m = &parsed.metadata;
        assert_eq!(m.title.as_deref(), Some("Arrival"));
        assert_eq!(m.year, Some(2016));
        assert_eq!(
            m.plot.as_deref(),
            Some("A linguist meets visitors < 12 & > 7")
        );
        assert_eq!(m.genres, vec!["Science Fiction", "Drama"]);
        assert_eq!(m.runtime_secs, Some(6960));
        assert_eq!(
            m.artwork,
            vec![
                temp.0.join("poster.jpg"),
                temp.0.join("art/cover.jpg"),
                temp.0.join("fanart.jpg"),
            ]
        );
        assert_eq!(
            m.provider_ids,
            vec![
                ("tmdb".to_owned(), "329865".to_owned()),
                ("imdb".to_owned(), "tt2543164".to_owned()),
            ]
        );

        let xml = fs::read_to_string(&path).unwrap();
        for fragment in [
            "Arrival (original)",
            "Aliens &amp; linguistics",
            "Paramount &amp; &quot;Others&quot;",
            "<premiered>2016-11-11</premiered>",
            "<rating name=\"imdb\" max=\"10\" default=\"true\">7.9</rating>",
            "<id>tt2543164</id>",
            "Amy &lt;Adams&gt; &amp; Friends",
            "Louise",
        ] {
            assert!(xml.contains(fragment), "missing {fragment}");
        }
    }

    #[test]
    fn episode_roundtrips_show_season_episode_aired_and_ids() {
        let temp = TempDir::new("episode");
        let path = temp.0.join("The.Expanse.S01E02.nfo");
        write_nfo(
            &path,
            &NfoMetadata {
                kind: MediaKind::Episode,
                title: Some("The Big Empty".into()),
                show_title: Some("The Expanse".into()),
                season: Some(1),
                episode: Some(2),
                aired: Some("2015-12-15".into()),
                plot: Some("Holden & crew.".into()),
                uniqueids: vec![("tmdb".into(), "61987".into())],
                ..Default::default()
            },
            false,
        )
        .unwrap();

        let parsed = parse_nfo(&path).unwrap();
        assert_eq!(parsed.kind, MediaKind::Episode);
        assert_eq!(parsed.metadata.title.as_deref(), Some("The Big Empty"));
        assert_eq!(parsed.metadata.show_title.as_deref(), Some("The Expanse"));
        assert_eq!(
            (parsed.metadata.season, parsed.metadata.episode),
            (Some(1), Some(2))
        );
        assert_eq!(parsed.metadata.plot.as_deref(), Some("Holden & crew."));
        assert_eq!(
            parsed.metadata.provider_ids,
            vec![("tmdb".into(), "61987".into())]
        );
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("<aired>2015-12-15</aired>"));
    }

    #[test]
    fn escapes_all_xml_specials_and_keeps_unicode() {
        let temp = TempDir::new("escaping");
        let path = temp.0.join("special.nfo");
        let title = "Tom & Jerry < > \" ' — 日本語 😀";
        write_nfo(
            &path,
            &NfoMetadata {
                title: Some(title.into()),
                uniqueids: vec![("imdb & \"x\"".into(), "tt<1>'2".into())],
                ..Default::default()
            },
            false,
        )
        .unwrap();
        let parsed = parse_nfo(&path).unwrap();
        assert_eq!(parsed.metadata.title.as_deref(), Some(title));
        assert_eq!(
            parsed.metadata.provider_ids,
            vec![("imdb & \"x\"".to_owned(), "tt<1>'2".to_owned())]
        );
    }

    #[test]
    fn missing_values_are_omitted_and_parse_as_empty() {
        let temp = TempDir::new("empty");
        let path = temp.0.join("movie.nfo");
        write_nfo(&path, &NfoMetadata::default(), false).unwrap();
        let parsed = parse_nfo(&path).unwrap();
        assert_eq!(parsed.kind, MediaKind::Movie);
        assert_eq!(parsed.metadata, crate::library::LocalMetadata::default());
    }

    #[test]
    fn rejects_malformed_oversized_and_unsafe_inputs() {
        let temp = TempDir::new("reject");
        let mut metadata = movie_metadata();
        metadata.title = Some("bad\u{1}title".into());
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("invalid XML"));
        metadata = movie_metadata();
        metadata.year = Some(10_000);
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("year out of range"));
        metadata = movie_metadata();
        metadata.season = Some(100);
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("season out of range"));
        metadata = movie_metadata();
        metadata.episode = Some(10_000);
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("episode out of range"));
        metadata = movie_metadata();
        metadata.runtime_secs = Some(u64::MAX);
        assert!(serialize_nfo(&metadata).unwrap_err().contains("runtime"));
        metadata = movie_metadata();
        metadata.premiered = Some("not-a-date".into());
        assert!(serialize_nfo(&metadata).unwrap_err().contains("premiered"));
        metadata = movie_metadata();
        metadata.ratings[0].value = f64::NAN;
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("invalid rating"));
        metadata = movie_metadata();
        metadata.title = Some("x".repeat(MAX_FIELD_BYTES + 1));
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("title exceeds"));
        metadata = movie_metadata();
        metadata.genres = vec!["g".into(); MAX_LIST_ITEMS + 1];
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("genre exceeds"));
        metadata = movie_metadata();
        metadata.thumbnails = (0..100)
            .map(|i| format!("{}thumb{i:03}", "x".repeat(MAX_FIELD_BYTES - 8)))
            .collect();
        assert!(serialize_nfo(&metadata).unwrap_err().contains("byte limit"));
        metadata = movie_metadata();
        metadata.kind = MediaKind::Other;
        assert!(serialize_nfo(&metadata)
            .unwrap_err()
            .contains("unsupported"));

        assert!(write_nfo(&temp.0.join("..\\escape.nfo"), &metadata, false)
            .unwrap_err()
            .contains("unsafe NFO path"));
        assert!(write_nfo(&temp.0.join("movie.txt"), &metadata, false)
            .unwrap_err()
            .contains("unsafe NFO path"));
        assert!(nfo_path_for_media(Path::new("..\\movie.mkv")).is_err());
        assert!(!temp.0.join("escape.nfo").exists());
    }

    #[test]
    fn refuses_overwrite_unless_flagged() {
        let temp = TempDir::new("overwrite");
        let path = temp.0.join("movie.nfo");
        write_nfo(&path, &movie_metadata(), false).unwrap();
        let error = write_nfo(&path, &NfoMetadata::default(), false).unwrap_err();
        assert!(error.contains("refusing to overwrite"));
        assert_eq!(
            parse_nfo(&path).unwrap().metadata.title.as_deref(),
            Some("Arrival")
        );
        write_nfo(&path, &NfoMetadata::default(), true).unwrap();
        assert_eq!(parse_nfo(&path).unwrap().metadata.title, None);
    }

    #[test]
    fn failed_atomic_replace_removes_temp_file() {
        let temp = TempDir::new("atomic");
        let path = temp.0.join("movie.nfo");
        fs::create_dir(&path).unwrap();
        assert!(write_nfo(&path, &movie_metadata(), true).is_err());
        let leftovers: Vec<_> = fs::read_dir(&temp.0)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "left {leftovers:?}");
        assert!(path.is_dir());
    }
}
