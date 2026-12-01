//! UI-free Kodi-compatible NFO writer for local media sidecars.
//!
//! The element set mirrors what the `library` NFO parsers read so a written
//! file round-trips: [`crate::library::parse_nfo_text`] for movie/episode,
//! [`crate::library::parse_nfo_tvshow_text`] for shows and
//! [`crate::library::parse_nfo_season_text`] for seasons. All four roots share
//! the same escaping, field bounds, size cap and atomic write path.
//!
//! Unknown fields from an existing NFO are **not** preserved on rewrite: call
//! the serializer from a complete value instead of patching an existing
//! document. Embedded `<episode>` elements are not written for shows.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::library::{LocalMetadata, MediaKind};
use crate::metadata_edit::{ArtworkKind, NfoWritePlan};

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
    /// Show status (`<status>`), e.g. `Continuing` or `Ended`.
    pub status: Option<String>,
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
            status: None,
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

/// A `<tvshow>` NFO document; fields map to [`crate::library::LocalTvShow`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TvShowNfo {
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub year: Option<u32>,
    pub plot: Option<String>,
    pub outline: Option<String>,
    pub premiered: Option<String>,
    pub studio: Option<String>,
    pub status: Option<String>,
    /// Seconds; written as minutes, bounded like the movie/episode field.
    pub runtime_secs: Option<u64>,
    pub genres: Vec<String>,
    pub ratings: Vec<NfoRating>,
    pub ids: Vec<String>,
    pub uniqueids: Vec<(String, String)>,
    pub actors: Vec<NfoActor>,
    pub thumbnails: Vec<String>,
    pub posters: Vec<String>,
    pub fanart: Vec<String>,
}

/// A `<season>` NFO document; fields map to [`crate::library::LocalSeason`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SeasonNfo {
    /// Optional season number, bounded to 1..=99 when present.
    pub season: Option<u32>,
    pub title: Option<String>,
    pub plot: Option<String>,
    pub thumbnails: Vec<String>,
    pub posters: Vec<String>,
    pub fanart: Vec<String>,
}

impl From<&TvShowNfo> for NfoMetadata {
    fn from(show: &TvShowNfo) -> Self {
        Self {
            title: show.title.clone(),
            original_title: show.original_title.clone(),
            year: show.year,
            plot: show.plot.clone(),
            outline: show.outline.clone(),
            premiered: show.premiered.clone(),
            studio: show.studio.clone(),
            status: show.status.clone(),
            runtime_secs: show.runtime_secs,
            genres: show.genres.clone(),
            ratings: show.ratings.clone(),
            ids: show.ids.clone(),
            uniqueids: show.uniqueids.clone(),
            actors: show.actors.clone(),
            thumbnails: show.thumbnails.clone(),
            posters: show.posters.clone(),
            fanart: show.fanart.clone(),
            ..Default::default()
        }
    }
}

impl From<&SeasonNfo> for NfoMetadata {
    fn from(season: &SeasonNfo) -> Self {
        Self {
            season: season.season,
            title: season.title.clone(),
            plot: season.plot.clone(),
            thumbnails: season.thumbnails.clone(),
            posters: season.posters.clone(),
            fanart: season.fanart.clone(),
            ..Default::default()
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

/// Serialize a bounded, XML-escaped Kodi movie/episode NFO document.
pub fn serialize_nfo(metadata: &NfoMetadata) -> Result<String, String> {
    let root = match metadata.kind {
        MediaKind::Movie => "movie",
        MediaKind::Episode => "episodedetails",
        MediaKind::Other => return Err("unsupported NFO kind: Other".into()),
    };
    serialize_document(root, metadata)
}

/// Serialize a bounded, XML-escaped `<tvshow>` NFO document.
pub fn serialize_tvshow(show: &TvShowNfo) -> Result<String, String> {
    serialize_document("tvshow", &NfoMetadata::from(show))
}

/// Serialize a bounded, XML-escaped `<season>` NFO document.
pub fn serialize_season(season: &SeasonNfo) -> Result<String, String> {
    serialize_document("season", &NfoMetadata::from(season))
}

fn serialize_document(root: &str, metadata: &NfoMetadata) -> Result<String, String> {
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
    let status = text(&metadata.status, "status")?;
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
        ("status", status.as_deref()),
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
    write_document(path, overwrite, || serialize_nfo(metadata))
}

/// Atomically write a `<tvshow>` NFO sidecar.
pub fn write_tvshow_nfo(path: &Path, show: &TvShowNfo, overwrite: bool) -> Result<(), String> {
    write_document(path, overwrite, || serialize_tvshow(show))
}

/// Atomically write a `<season>` NFO sidecar.
pub fn write_season_nfo(path: &Path, season: &SeasonNfo, overwrite: bool) -> Result<(), String> {
    write_document(path, overwrite, || serialize_season(season))
}

/// Translate the sanitised editor plan into the sidecar model. Kept pure so the
/// field mapping can be checked without touching the filesystem.
pub fn from_plan(plan: &NfoWritePlan, kind: MediaKind, base: &LocalMetadata) -> NfoMetadata {
    let mut nfo = NfoMetadata {
        kind,
        show_title: base.show_title.clone(),
        season: base.season,
        episode: base.episode,
        ids: plan.provider_ids.iter().map(|id| id.id.clone()).collect(),
        uniqueids: plan
            .provider_ids
            .iter()
            .map(|id| (id.provider.as_str().to_owned(), id.id.clone()))
            .collect(),
        ..NfoMetadata::default()
    };
    for field in &plan.fields {
        match field.name {
            "title" => nfo.title = Some(field.value.clone()),
            "originaltitle" => nfo.original_title = Some(field.value.clone()),
            "sorttitle" => nfo.title = Some(field.value.clone()),
            "showtitle" => nfo.show_title = Some(field.value.clone()),
            "plot" => nfo.plot = Some(field.value.clone()),
            "tagline" => nfo.outline = Some(field.value.clone()),
            "premiered" => nfo.premiered = Some(field.value.clone()),
            "year" => nfo.year = field.value.parse().ok(),
            "genre" => nfo.genres.push(field.value.clone()),
            "studio" => nfo.studio = Some(field.value.clone()),
            "runtime" => nfo.runtime_secs = field.value.parse::<u64>().ok().map(|mins| mins * 60),
            "rating" => {
                if let Ok(value) = field.value.parse::<f64>() {
                    nfo.ratings.push(NfoRating {
                        name: None,
                        value,
                        max: Some(10.0),
                        default: true,
                    });
                }
            }
            "season" => nfo.season = field.value.parse().ok(),
            "episode" => nfo.episode = field.value.parse().ok(),
            _ => {}
        }
    }
    for art in &plan.artwork {
        match art.kind {
            ArtworkKind::Poster => nfo.posters.push(art.reference.clone()),
            ArtworkKind::Fanart => nfo.fanart.push(art.reference.clone()),
            ArtworkKind::Thumb => nfo.thumbnails.push(art.reference.clone()),
        }
    }
    nfo
}

fn write_document(
    path: &Path,
    overwrite: bool,
    serialize: impl FnOnce() -> Result<String, String>,
) -> Result<(), String> {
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
    let xml = serialize()?;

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
    use crate::library::{parse_nfo, parse_nfo_season, parse_nfo_tvshow};
    use crate::metadata_edit::{NfoArtwork, NfoField};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    #[test]
    fn plan_maps_sanitised_fields_and_artwork() {
        let plan = NfoWritePlan {
            fields: vec![
                NfoField {
                    name: "title",
                    value: "A Title".into(),
                },
                NfoField {
                    name: "runtime",
                    value: "125".into(),
                },
                NfoField {
                    name: "rating",
                    value: "7.5".into(),
                },
            ],
            artwork: vec![NfoArtwork {
                kind: ArtworkKind::Poster,
                reference: "poster.jpg".into(),
            }],
            provider_ids: Vec::new(),
        };
        let base = LocalMetadata {
            show_title: Some("Show".into()),
            season: Some(1),
            ..LocalMetadata::default()
        };
        let nfo = from_plan(&plan, MediaKind::Episode, &base);
        assert_eq!(nfo.kind, MediaKind::Episode);
        assert_eq!(nfo.title.as_deref(), Some("A Title"));
        assert_eq!(nfo.runtime_secs, Some(125 * 60));
        assert_eq!(nfo.ratings.len(), 1);
        assert_eq!(nfo.posters, ["poster.jpg"]);
        assert_eq!(nfo.season, Some(1));
    }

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

    fn tvshow_metadata() -> TvShowNfo {
        TvShowNfo {
            title: Some("Tom & Jerry < > \" ' — 日本語 😀".into()),
            original_title: Some("Tom & Jerry (original)".into()),
            year: Some(2022),
            plot: Some("A & B < C > D".into()),
            outline: Some("Cats & mice".into()),
            premiered: Some("2022-02-18".into()),
            studio: Some("Studio \"One\"".into()),
            status: Some("Continuing".into()),
            runtime_secs: Some(3000),
            genres: vec!["Comedy".into(), "Drama".into()],
            ratings: vec![NfoRating {
                name: Some("imdb".into()),
                value: 7.9,
                max: Some(10.0),
                default: true,
            }],
            ids: vec!["tt11280740".into()],
            uniqueids: vec![
                ("tmdb".into(), "95396".into()),
                ("imdb & \"x\"".into(), "tt<1>'2".into()),
            ],
            actors: vec![NfoActor {
                name: "Amy <Adams> & Friends".into(),
                role: Some("Louise".into()),
                thumb: Some("amy.jpg".into()),
            }],
            thumbnails: vec!["poster.jpg".into()],
            posters: vec!["art/cover.jpg".into()],
            fanart: vec!["fanart.jpg".into()],
        }
    }

    #[test]
    fn tvshow_roundtrips_all_parsed_fields_and_escapes_xml() {
        let temp = TempDir::new("tvshow");
        let path = temp.0.join("tvshow.nfo");
        write_tvshow_nfo(&path, &tvshow_metadata(), false).unwrap();

        let show = parse_nfo_tvshow(&path).unwrap();
        assert_eq!(
            show.title.as_deref(),
            Some("Tom & Jerry < > \" ' — 日本語 😀")
        );
        assert_eq!(
            show.original_title.as_deref(),
            Some("Tom & Jerry (original)")
        );
        assert_eq!(show.year, Some(2022));
        assert_eq!(show.plot.as_deref(), Some("A & B < C > D"));
        assert_eq!(show.outline.as_deref(), Some("Cats & mice"));
        assert_eq!(show.premiered.as_deref(), Some("2022-02-18"));
        assert_eq!(show.studio.as_deref(), Some("Studio \"One\""));
        assert_eq!(show.status.as_deref(), Some("Continuing"));
        assert_eq!(show.runtime_secs, Some(3000));
        assert_eq!(show.genres, vec!["Comedy", "Drama"]);
        assert_eq!(show.ids, vec!["tt11280740"]);
        assert_eq!(
            show.provider_ids,
            vec![
                ("tmdb".to_owned(), "95396".to_owned()),
                ("imdb & \"x\"".to_owned(), "tt<1>'2".to_owned()),
            ]
        );
        assert_eq!(
            show.artwork,
            vec![
                temp.0.join("poster.jpg"),
                temp.0.join("art/cover.jpg"),
                temp.0.join("fanart.jpg"),
            ]
        );
        assert_eq!(
            show.ratings,
            vec![crate::library::LocalNfoRating {
                name: Some("imdb".into()),
                value: 7.9,
                max: 10.0,
                default: true,
            }]
        );
        assert_eq!(
            show.actors,
            vec![crate::library::LocalNfoActor {
                name: "Amy <Adams> & Friends".into(),
                role: Some("Louise".into()),
                thumb: Some("amy.jpg".into()),
            }]
        );

        let xml = fs::read_to_string(&path).unwrap();
        for fragment in [
            "Tom &amp; Jerry &lt; &gt; &quot; &apos; — 日本語 😀",
            "A &amp; B &lt; C &gt; D",
            "Studio &quot;One&quot;",
            "<status>Continuing</status>",
            "<rating name=\"imdb\" max=\"10\" default=\"true\">7.9</rating>",
            "Amy &lt;Adams&gt; &amp; Friends",
        ] {
            assert!(xml.contains(fragment), "missing {fragment}");
        }
    }

    #[test]
    fn season_roundtrips_number_title_plot_and_artwork() {
        let temp = TempDir::new("season");
        let path = temp.0.join("season.nfo");
        write_season_nfo(
            &path,
            &SeasonNfo {
                season: Some(2),
                title: Some("Season & Two".into()),
                plot: Some("More <trouble>".into()),
                thumbnails: vec!["season2.jpg".into()],
                posters: vec!["art/season2.jpg".into()],
                fanart: vec!["fanart.jpg".into()],
            },
            false,
        )
        .unwrap();

        let season = parse_nfo_season(&path).unwrap();
        assert_eq!(season.season, Some(2));
        assert_eq!(season.title.as_deref(), Some("Season & Two"));
        assert_eq!(season.plot.as_deref(), Some("More <trouble>"));
        assert_eq!(
            season.artwork,
            vec![
                temp.0.join("season2.jpg"),
                temp.0.join("art/season2.jpg"),
                temp.0.join("fanart.jpg"),
            ]
        );
        assert!(fs::read_to_string(&path)
            .unwrap()
            .contains("<season>2</season>"));
    }

    #[test]
    fn tvshow_and_season_missing_fields_parse_as_empty() {
        let temp = TempDir::new("tvshow-empty");
        let show_path = temp.0.join("tvshow.nfo");
        write_tvshow_nfo(&show_path, &TvShowNfo::default(), false).unwrap();
        assert_eq!(
            parse_nfo_tvshow(&show_path).unwrap(),
            crate::library::LocalTvShow::default()
        );
        let season_path = temp.0.join("season.nfo");
        write_season_nfo(&season_path, &SeasonNfo::default(), false).unwrap();
        assert_eq!(
            parse_nfo_season(&season_path).unwrap(),
            crate::library::LocalSeason::default()
        );
    }

    #[test]
    fn tvshow_and_season_bounds_paths_and_overwrite_are_enforced() {
        let temp = TempDir::new("tvshow-reject");
        let path = temp.0.join("tvshow.nfo");
        let mut show = tvshow_metadata();
        show.year = Some(10_000);
        assert!(serialize_tvshow(&show)
            .unwrap_err()
            .contains("year out of range"));
        show = tvshow_metadata();
        show.runtime_secs = Some(u64::MAX);
        assert!(serialize_tvshow(&show).unwrap_err().contains("runtime"));
        show = tvshow_metadata();
        show.premiered = Some("not-a-date".into());
        assert!(serialize_tvshow(&show).unwrap_err().contains("premiered"));
        show = tvshow_metadata();
        show.title = Some("bad\u{1}title".into());
        assert!(serialize_tvshow(&show).unwrap_err().contains("invalid XML"));
        show = tvshow_metadata();
        show.ratings[0].value = f64::NAN;
        assert!(serialize_tvshow(&show)
            .unwrap_err()
            .contains("invalid rating"));
        show = tvshow_metadata();
        show.genres = vec!["g".into(); MAX_LIST_ITEMS + 1];
        assert!(serialize_tvshow(&show)
            .unwrap_err()
            .contains("genre exceeds"));
        show = tvshow_metadata();
        show.thumbnails = (0..100)
            .map(|i| format!("{}thumb{i:03}", "x".repeat(MAX_FIELD_BYTES - 8)))
            .collect();
        assert!(serialize_tvshow(&show).unwrap_err().contains("byte limit"));

        let mut season = SeasonNfo {
            season: Some(100),
            ..Default::default()
        };
        assert!(serialize_season(&season)
            .unwrap_err()
            .contains("season out of range"));
        season.season = Some(0);
        assert!(serialize_season(&season)
            .unwrap_err()
            .contains("season out of range"));
        season.season = None;
        assert!(serialize_season(&season).is_ok());

        assert!(
            write_tvshow_nfo(&temp.0.join("..\\escape.nfo"), &tvshow_metadata(), false)
                .unwrap_err()
                .contains("unsafe NFO path")
        );
        assert!(
            write_season_nfo(&temp.0.join("season.txt"), &SeasonNfo::default(), false)
                .unwrap_err()
                .contains("unsafe NFO path")
        );

        write_tvshow_nfo(&path, &tvshow_metadata(), false).unwrap();
        assert!(write_tvshow_nfo(&path, &TvShowNfo::default(), false)
            .unwrap_err()
            .contains("refusing to overwrite"));
        assert!(write_season_nfo(&path, &SeasonNfo::default(), false)
            .unwrap_err()
            .contains("refusing to overwrite"));
        write_tvshow_nfo(&path, &TvShowNfo::default(), true).unwrap();
        assert_eq!(
            parse_nfo_tvshow(&path).unwrap(),
            crate::library::LocalTvShow::default()
        );
    }
}
