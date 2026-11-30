//! Local library metadata foundation.
//!
//! This module is deliberately storage- and network-free: it turns a media
//! filename and an optional Kodi-compatible NFO into a `LibraryItem`. Folder
//! scanning, persistence and provider enrichment build on this model.
//!
//! [`parse_nfo`] and [`parse_nfo_text`] keep handling movie/episode sidecars.
//! TV shows and seasons use separate entry points ([`parse_nfo_tvshow`],
//! [`parse_nfo_season`]) so existing callers are unaffected. Embedded
//! `<episode>` elements inside a `<tvshow>` are not expanded: use sibling
//! `episodedetails` NFOs for episodes.
//!
//! Item construction also accepts optional ffprobe JSON and a per-folder
//! [`SidecarContext`]. Metadata precedence is item NFO > embedded tags >
//! filename, with folder sidecars filling fields no stronger source supplied.

use std::collections::HashSet;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

use roxmltree::Document;
use serde_json::Value;

use crate::media_tags::{self, EmbeddedTags};
use crate::player::{self, path_key};

const MAX_NFO_BYTES: usize = 4 * 1024 * 1024;
const MAX_NFO_NODES: usize = 50_000;
const MAX_NFO_DEPTH: usize = 64;
const MAX_ARTWORK_DEPTH: usize = 32;
const MAX_ARTWORK_NODES: usize = 4096;
const MAX_NFO_LIST: usize = 512;
const MAX_SEASON: u32 = 99;
const MAX_EPISODE: u32 = 9999;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Movie,
    Episode,
    Other,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalMetadata {
    pub title: Option<String>,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub plot: Option<String>,
    pub genres: Vec<String>,
    pub runtime_secs: Option<u64>,
    pub artwork: Vec<PathBuf>,
    pub provider_ids: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedName {
    pub kind: MediaKind,
    pub title: String,
    pub show_title: Option<String>,
    pub year: Option<u32>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalNfo {
    pub kind: MediaKind,
    pub metadata: LocalMetadata,
}

/// One `<rating>` from a `<ratings>` block.
#[derive(Debug, Clone, PartialEq)]
pub struct LocalNfoRating {
    pub name: Option<String>,
    pub value: f64,
    pub max: f64,
    pub default: bool,
}

/// One `<actor>` from an NFO.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalNfoActor {
    pub name: String,
    pub role: Option<String>,
    pub thumb: Option<String>,
}

/// Metadata parsed from a `<tvshow>` NFO.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct LocalTvShow {
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub year: Option<u32>,
    pub plot: Option<String>,
    pub outline: Option<String>,
    pub genres: Vec<String>,
    pub ratings: Vec<LocalNfoRating>,
    pub studio: Option<String>,
    pub premiered: Option<String>,
    pub status: Option<String>,
    pub runtime_secs: Option<u64>,
    pub artwork: Vec<PathBuf>,
    pub provider_ids: Vec<(String, String)>,
    /// Plain `<id>` values, matching `nfo_writer::TvShowNfo::ids`.
    pub ids: Vec<String>,
    pub actors: Vec<LocalNfoActor>,
}

/// Metadata parsed from a `<season>` NFO.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LocalSeason {
    /// Bounded by `MAX_SEASON`; accepts `<seasonnumber>` or `<season>`.
    pub season: Option<u32>,
    pub title: Option<String>,
    pub plot: Option<String>,
    pub artwork: Vec<PathBuf>,
}

/// Show/season NFOs found in the media file's folder. Loaded once per folder by
/// the scanner; an unreadable sidecar yields an issue without losing the item.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct SidecarContext {
    pub show: Option<LocalTvShow>,
    pub season: Option<LocalSeason>,
    pub issues: Vec<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LibraryItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub metadata: LocalMetadata,
    /// A malformed or unsupported NFO is reported here; filename metadata is
    /// still used so one bad sidecar cannot hide a playable file.
    pub metadata_issue: Option<String>,
    /// Folder-level show/season metadata and any sidecar read failures.
    pub sidecars: SidecarContext,
}

// Sidecar ratings are finite floats, so the derived PartialEq stays an
// equivalence relation and existing Eq users keep working.
impl Eq for LibraryItem {}

/// Parse a media filename stem into movie/episode hints.
///
/// The parser is intentionally conservative: it recognises `S01E02`, `1x02`
/// and `Season 1 Episode 2`, and treats the text before it as the show. A
/// trailing `(YYYY)`/`YYYY` is used for movies. Quality/source/codec tokens are
/// stripped only after the recognised year or episode marker.
pub fn parse_name(stem: &str) -> ParsedName {
    let text = normalize_name(stem);
    if text.is_empty() {
        return ParsedName {
            kind: MediaKind::Other,
            title: "Unknown".into(),
            show_title: None,
            year: None,
            season: None,
            episode: None,
        };
    }

    if let Some(mark) = find_episode(&text) {
        let show = clean_title(&text[..mark.start]);
        let after = clean_title(&text[mark.end..]);
        let show = if show.is_empty() {
            "Unknown".into()
        } else {
            show
        };
        let title = strip_release_tags(&after);
        let title = if title.is_empty() {
            show.clone()
        } else {
            title
        };
        return ParsedName {
            kind: MediaKind::Episode,
            title,
            show_title: Some(show),
            year: None,
            season: Some(mark.season),
            episode: Some(mark.episode),
        };
    }

    let (title, year) = split_movie_year(&text);
    let title = strip_release_tags(&title);
    ParsedName {
        kind: MediaKind::Movie,
        title: if title.is_empty() { text } else { title },
        show_title: None,
        year,
        season: None,
        episode: None,
    }
}

/// Parse a Kodi-compatible movie or episode NFO.
pub fn parse_nfo(path: &Path) -> Result<LocalNfo, String> {
    let text = read_nfo_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    parse_nfo_text(&text, base).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parse NFO text. Relative artwork is resolved against `base`.
pub fn parse_nfo_text(xml: &str, base: &Path) -> Result<LocalNfo, String> {
    let doc = parse_document(xml)?;
    let root = doc.root_element();
    let kind = match root.tag_name().name() {
        "movie" => MediaKind::Movie,
        "episodedetails" => MediaKind::Episode,
        other => {
            return Err(format!(
                "unsupported NFO root <{other}>; expected <movie> or <episodedetails>"
            ))
        }
    };

    let raw_season = child_number(root, "season");
    let raw_episode = child_number(root, "episode");
    let (season, episode) = match (raw_season, raw_episode) {
        (Some(season), Some(episode)) => {
            if season <= u64::from(MAX_SEASON) && episode <= u64::from(MAX_EPISODE) {
                (Some(season as u32), Some(episode as u32))
            } else {
                (None, None)
            }
        }
        (season, episode) => (
            season.and_then(|value| bounded_number(value, MAX_SEASON)),
            episode.and_then(|value| bounded_number(value, MAX_EPISODE)),
        ),
    };

    let mut metadata = LocalMetadata {
        title: child_text(root, "title"),
        show_title: child_text(root, "showtitle"),
        year: child_number(root, "year").and_then(|value| u32::try_from(value).ok()),
        season,
        episode,
        plot: child_text(root, "plot"),
        genres: collect_genres(root),
        runtime_secs: runtime_secs(child_text(root, "runtime")),
        artwork: Vec::new(),
        provider_ids: Vec::new(),
    };

    collect_uniqueids(root, &mut metadata.provider_ids);
    collect_artwork_from(root, base, &mut metadata.artwork)?;

    Ok(LocalNfo { kind, metadata })
}

/// Parse a Kodi-compatible `<tvshow>` NFO.
pub fn parse_nfo_tvshow(path: &Path) -> Result<LocalTvShow, String> {
    let text = read_nfo_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    parse_nfo_tvshow_text(&text, base).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parse `<tvshow>` NFO text. Relative artwork is resolved against `base`.
pub fn parse_nfo_tvshow_text(xml: &str, base: &Path) -> Result<LocalTvShow, String> {
    let doc = parse_document(xml)?;
    let root = doc.root_element();
    require_root(root, "tvshow")?;

    let mut show = LocalTvShow {
        title: child_text(root, "title"),
        original_title: child_text(root, "originaltitle"),
        year: child_number(root, "year").and_then(|value| u32::try_from(value).ok()),
        plot: child_text(root, "plot"),
        outline: child_text(root, "outline"),
        genres: collect_genres(root),
        ratings: collect_ratings(root),
        studio: child_text(root, "studio"),
        premiered: child_text(root, "premiered"),
        status: child_text(root, "status"),
        runtime_secs: runtime_secs(child_text(root, "runtime")),
        artwork: Vec::new(),
        provider_ids: Vec::new(),
        ids: child_texts(root, "id"),
        actors: collect_actors(root),
    };
    collect_uniqueids(root, &mut show.provider_ids);
    collect_artwork_from(root, base, &mut show.artwork)?;
    Ok(show)
}

/// Parse a Kodi-compatible `<season>` NFO.
pub fn parse_nfo_season(path: &Path) -> Result<LocalSeason, String> {
    let text = read_nfo_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let base = path.parent().unwrap_or_else(|| Path::new("."));
    parse_nfo_season_text(&text, base).map_err(|e| format!("{}: {e}", path.display()))
}

/// Parse `<season>` NFO text. Relative artwork is resolved against `base`.
pub fn parse_nfo_season_text(xml: &str, base: &Path) -> Result<LocalSeason, String> {
    let doc = parse_document(xml)?;
    let root = doc.root_element();
    require_root(root, "season")?;

    let mut season = LocalSeason {
        season: child_number(root, "seasonnumber")
            .or_else(|| child_number(root, "season"))
            .and_then(|value| bounded_number(value, MAX_SEASON)),
        title: child_text(root, "title"),
        plot: child_text(root, "plot"),
        artwork: Vec::new(),
    };
    collect_artwork_from(root, base, &mut season.artwork)?;
    Ok(season)
}

/// Load the `tvshow.nfo` and `season.nfo` sidecars of one folder. Both files
/// share the NFO size/node/depth/artwork caps; a bad file is an issue, not a
/// failed scan. Call once per folder and reuse the result for its media files.
pub fn load_sidecar_context(dir: &Path) -> SidecarContext {
    let mut context = SidecarContext::default();
    let show_path = dir.join("tvshow.nfo");
    if show_path.is_file() {
        match parse_nfo_tvshow(&show_path) {
            Ok(show) => context.show = Some(show),
            Err(error) => context.issues.push(error),
        }
    }
    let season_path = dir.join("season.nfo");
    if season_path.is_file() {
        match parse_nfo_season(&season_path) {
            Ok(season) => context.season = Some(season),
            Err(error) => context.issues.push(error),
        }
    }
    context
}

/// Build one item from a media path, an optional sibling `.nfo` and folder
/// sidecars, with no ffprobe tags.
pub fn local_item(path: &Path) -> Result<LibraryItem, String> {
    build_item(path, None, &SidecarContext::default())
}

/// Build one item with ffprobe JSON that the caller already has. The JSON is
/// parsed in-process; this never starts ffprobe.
pub fn local_item_with_probe(
    path: &Path,
    probe_json: Option<&Value>,
    sidecars: &SidecarContext,
) -> Result<LibraryItem, String> {
    let tags = probe_json.map(media_tags::from_probe_value);
    build_item(path, tags.as_ref(), sidecars)
}

/// Explicit late enrichment for a worker that had no probe JSON at scan time.
/// Rebuilds the item with `NFO > embedded > filename` precedence without
/// re-probing or touching the filesystem beyond the bounded NFO sidecar.
pub fn enrich_item_from_probe(item: &mut LibraryItem, probe_json: &str) -> Result<(), String> {
    let tags = media_tags::parse_ffprobe_json(probe_json)
        .map_err(|error| format!("ffprobe JSON for {}: {error}", item.path.display()))?;
    let enriched = build_item(&item.path, Some(&tags), &item.sidecars)?;
    *item = enriched;
    Ok(())
}

fn build_item(
    path: &Path,
    tags: Option<&EmbeddedTags>,
    sidecars: &SidecarContext,
) -> Result<LibraryItem, String> {
    if !path.is_file() {
        return Err(format!("not a file: {}", path.display()));
    }
    if !player::is_media(path) || player::is_playlist(path) {
        return Err(format!("not an indexable media file: {}", path.display()));
    }

    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or("Unknown");
    let parsed = parse_name(stem);
    let filename = LocalMetadata {
        title: Some(parsed.title.clone()),
        show_title: parsed.show_title.clone(),
        year: parsed.year,
        season: parsed.season,
        episode: parsed.episode,
        ..Default::default()
    };
    let mut kind = parsed.kind;
    let mut metadata_issue = None;
    let mut nfo_meta = None;

    let nfo_path = path.with_extension("nfo");
    if nfo_path.is_file() {
        match parse_nfo(&nfo_path) {
            Ok(nfo) => {
                kind = nfo.kind;
                nfo_meta = Some(nfo.metadata);
            }
            Err(error) => metadata_issue = Some(error),
        }
    }

    let mut metadata = match tags {
        Some(tags) => tags.merge_with(
            &filename,
            nfo_meta.as_ref().unwrap_or(&LocalMetadata::default()),
        ),
        None => filename.clone(),
    };
    if let Some(nfo) = nfo_meta.as_ref() {
        merge_metadata(&mut metadata, nfo.clone());
    }
    merge_sidecars(&mut metadata, sidecars, kind, &filename);
    dedupe_metadata(&mut metadata);

    Ok(LibraryItem {
        path: path.to_owned(),
        kind,
        metadata,
        metadata_issue,
        sidecars: sidecars.clone(),
    })
}

/// Folder sidecars only fill fields no stronger source supplied; artwork and
/// provider IDs are additive so NFO values are never replaced. A filename
/// show title is a guess, so the show NFO may replace it.
fn merge_sidecars(
    target: &mut LocalMetadata,
    sidecars: &SidecarContext,
    kind: MediaKind,
    filename: &LocalMetadata,
) {
    if kind != MediaKind::Episode {
        return;
    }
    if let Some(show) = &sidecars.show {
        if target.show_title.is_none() || target.show_title == filename.show_title {
            if let Some(title) = show.title.clone().or_else(|| show.original_title.clone()) {
                target.show_title = Some(title);
            }
        }
        if target.year.is_none() {
            target.year = show.year;
        }
        if target.plot.is_none() {
            target.plot = show.plot.clone().or_else(|| show.outline.clone());
        }
        if target.genres.is_empty() {
            target.genres = show.genres.clone();
        }
        target.runtime_secs = target.runtime_secs.or(show.runtime_secs);
        target.artwork.extend(show.artwork.iter().cloned());
        target
            .provider_ids
            .extend(show.provider_ids.iter().cloned());
    }
    if let Some(season) = &sidecars.season {
        if season.season.is_none() || season.season == target.season {
            if target.plot.is_none() {
                target.plot = season.plot.clone();
            }
            target.artwork.extend(season.artwork.iter().cloned());
        }
    }
}

fn dedupe_metadata(metadata: &mut LocalMetadata) {
    dedupe_paths(&mut metadata.artwork);
    dedupe_ids(&mut metadata.provider_ids);
    let mut genres = HashSet::new();
    metadata
        .genres
        .retain(|genre| genres.insert(genre.to_ascii_lowercase()));
}

fn dedupe_paths(paths: &mut Vec<PathBuf>) {
    let mut seen = HashSet::new();
    paths.retain(|path| seen.insert(path_key(path)));
}

fn dedupe_ids(ids: &mut Vec<(String, String)>) {
    let mut seen = HashSet::new();
    ids.retain(|(kind, value)| {
        seen.insert((kind.to_ascii_lowercase(), value.to_ascii_lowercase()))
    });
}

fn merge_metadata(target: &mut LocalMetadata, source: LocalMetadata) {
    if source.title.is_some() {
        target.title = source.title;
    }
    if source.show_title.is_some() {
        target.show_title = source.show_title;
    }
    target.year = source.year.or(target.year);
    target.season = source.season.or(target.season);
    target.episode = source.episode.or(target.episode);
    if source.plot.is_some() {
        target.plot = source.plot;
    }
    if !source.genres.is_empty() {
        target.genres = source.genres;
    }
    target.runtime_secs = source.runtime_secs.or(target.runtime_secs);
    if !source.artwork.is_empty() {
        target.artwork = source.artwork;
    }
    if !source.provider_ids.is_empty() {
        target.provider_ids = source.provider_ids;
    }
}

fn read_nfo_file(path: &Path) -> Result<String, String> {
    let mut text = String::new();
    fs::File::open(path)
        .and_then(|file| {
            file.take(MAX_NFO_BYTES as u64 + 1)
                .read_to_string(&mut text)
        })
        .map_err(|e| format!("could not read NFO: {e}"))?;
    if text.len() > MAX_NFO_BYTES {
        return Err(format!("NFO exceeds the {MAX_NFO_BYTES}-byte limit"));
    }
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_owned())
}

fn parse_document(xml: &str) -> Result<Document<'_>, String> {
    if xml.len() > MAX_NFO_BYTES {
        return Err(format!("NFO exceeds the {MAX_NFO_BYTES}-byte limit"));
    }
    let options = roxmltree::ParsingOptions {
        nodes_limit: MAX_NFO_NODES as u32,
        ..roxmltree::ParsingOptions::default()
    };
    let doc = Document::parse_with_options(xml, options).map_err(|error| {
        if matches!(&error, roxmltree::Error::NodesLimitReached) {
            format!("NFO exceeds the {MAX_NFO_NODES}-node limit")
        } else {
            format!("invalid NFO XML: {error}")
        }
    })?;
    validate_nfo_tree(&doc)?;
    Ok(doc)
}

fn require_root(root: roxmltree::Node<'_, '_>, expected: &str) -> Result<(), String> {
    let found = root.tag_name().name();
    if found == expected {
        Ok(())
    } else {
        Err(format!("expected <{expected}> root, found <{found}>"))
    }
}

fn child_text(node: roxmltree::Node<'_, '_>, name: &str) -> Option<String> {
    node.children()
        .find(|child| child.is_element() && child.tag_name().name() == name)
        .and_then(|child| child.text())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn child_number(node: roxmltree::Node<'_, '_>, name: &str) -> Option<u64> {
    child_text(node, name).and_then(|text| parse_number(&text))
}

fn runtime_secs(text: Option<String>) -> Option<u64> {
    text?.parse::<f64>().ok().and_then(|minutes| {
        let seconds = (minutes * 60.0).round();
        (seconds.is_finite() && seconds > 0.0 && seconds < u64::MAX as f64)
            .then_some(seconds as u64)
    })
}

fn child_texts(node: roxmltree::Node<'_, '_>, name: &str) -> Vec<String> {
    node.children()
        .filter(|child| child.is_element() && child.tag_name().name() == name)
        .filter_map(|child| child.text())
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
        .collect()
}

fn collect_genres(node: roxmltree::Node<'_, '_>) -> Vec<String> {
    let mut genres = child_texts(node, "genre");
    let mut seen = HashSet::new();
    genres.retain(|genre| seen.insert(genre.clone()));
    genres
}

fn collect_uniqueids(node: roxmltree::Node<'_, '_>, out: &mut Vec<(String, String)>) {
    for child in node
        .children()
        .filter(|child| child.is_element() && child.tag_name().name() == "uniqueid")
    {
        let kind = child
            .attribute("type")
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .unwrap_or("unknown");
        if let Some(value) = child
            .text()
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            out.push((kind.to_owned(), value.to_owned()));
        }
    }
    dedupe_ids(out);
}

fn collect_artwork_from(
    node: roxmltree::Node<'_, '_>,
    base: &Path,
    out: &mut Vec<PathBuf>,
) -> Result<(), String> {
    let mut visited = 0usize;
    for child in node.children().filter(|child| child.is_element()) {
        match child.tag_name().name() {
            "thumb" | "poster" | "fanart" => {
                collect_artwork(child, base, out, &mut visited, 0)?;
            }
            _ => {}
        }
    }
    dedupe_paths(out);
    Ok(())
}

fn collect_ratings(node: roxmltree::Node<'_, '_>) -> Vec<LocalNfoRating> {
    let Some(block) = node
        .children()
        .find(|child| child.is_element() && child.tag_name().name() == "ratings")
    else {
        return Vec::new();
    };
    block
        .children()
        .filter(|child| child.is_element() && child.tag_name().name() == "rating")
        .take(MAX_NFO_LIST)
        .filter_map(|rating| {
            let value = rating.text().map(str::trim)?.parse::<f64>().ok()?;
            let max = rating
                .attribute("max")
                .and_then(|max| max.trim().parse::<f64>().ok())
                .filter(|max| max.is_finite() && *max > 0.0)
                .unwrap_or(10.0);
            if !value.is_finite() || value < 0.0 || value > max {
                return None;
            }
            Some(LocalNfoRating {
                name: rating
                    .attribute("name")
                    .map(str::trim)
                    .filter(|name| !name.is_empty())
                    .map(str::to_owned),
                value,
                max,
                default: rating.attribute("default").is_some_and(|value| {
                    value.trim().eq_ignore_ascii_case("true") || value.trim() == "1"
                }),
            })
        })
        .collect()
}

fn collect_actors(node: roxmltree::Node<'_, '_>) -> Vec<LocalNfoActor> {
    node.children()
        .filter(|child| child.is_element() && child.tag_name().name() == "actor")
        .take(MAX_NFO_LIST)
        .filter_map(|actor| {
            Some(LocalNfoActor {
                name: child_text(actor, "name")?,
                role: child_text(actor, "role"),
                thumb: child_text(actor, "thumb"),
            })
        })
        .collect()
}

fn validate_nfo_tree(doc: &Document<'_>) -> Result<(), String> {
    let mut stack = vec![(doc.root_element(), 1usize)];
    while let Some((node, depth)) = stack.pop() {
        if node.is_element() && depth > MAX_NFO_DEPTH {
            return Err(format!("NFO exceeds the {MAX_NFO_DEPTH}-level depth limit"));
        }
        for child in node.children() {
            stack.push((child, if child.is_element() { depth + 1 } else { depth }));
        }
    }
    Ok(())
}

fn collect_artwork(
    node: roxmltree::Node<'_, '_>,
    base: &Path,
    out: &mut Vec<PathBuf>,
    visited: &mut usize,
    depth: usize,
) -> Result<(), String> {
    *visited += 1;
    if *visited > MAX_ARTWORK_NODES || depth > MAX_ARTWORK_DEPTH {
        return Err("NFO artwork traversal exceeds its depth or node limit".into());
    }
    if let Some(value) = node.text().map(str::trim).filter(|text| !text.is_empty()) {
        let lower = value.to_ascii_lowercase();
        if !lower.starts_with("http://") && !lower.starts_with("https://") {
            let path = Path::new(value);
            out.push(if path.is_absolute() {
                path.to_owned()
            } else {
                base.join(path)
            });
        }
    }
    for child in node
        .children()
        .filter(|child| child.is_element() && child.tag_name().name() == "thumb")
    {
        collect_artwork(child, base, out, visited, depth + 1)?;
    }
    Ok(())
}

fn normalize_name(stem: &str) -> String {
    let mut normalized = String::with_capacity(stem.len());
    for ch in stem.chars() {
        match ch {
            '.' | '_' => normalized.push(' '),
            _ => normalized.push(ch),
        }
    }
    normalized.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_title(text: &str) -> String {
    text.trim_matches(|c: char| c.is_ascii_punctuation() || c.is_whitespace())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| c == '-' || c == '(' || c == ')')
        .trim()
        .to_owned()
}

#[derive(Debug, Clone, Copy)]
struct EpisodeMark {
    start: usize,
    end: usize,
    season: u32,
    episode: u32,
}

fn find_episode(text: &str) -> Option<EpisodeMark> {
    let tokens = token_positions(text);
    for (index, (start, token)) in tokens.iter().enumerate() {
        let lower = token
            .trim_matches(|c: char| !c.is_ascii_alphanumeric())
            .to_ascii_lowercase();
        if let Some((season, episode)) = parse_se(&lower) {
            return Some(EpisodeMark {
                start: *start,
                end: start + token.len(),
                season,
                episode,
            });
        }
        if let Some((season, episode)) = parse_cross(&lower) {
            return Some(EpisodeMark {
                start: *start,
                end: start + token.len(),
                season,
                episode,
            });
        }
        if lower == "season" {
            let mut parts = tokens[index + 1..]
                .iter()
                .copied()
                .filter(|(_, token)| token.chars().any(|c| c.is_ascii_alphanumeric()));
            let Some((_, season_token)) = parts.next() else {
                continue;
            };
            let Some(season) =
                parse_number(season_token).and_then(|value| bounded_number(value, MAX_SEASON))
            else {
                continue;
            };
            let Some((_, episode_word)) = parts.next() else {
                continue;
            };
            if !episode_word
                .trim_matches(|c: char| !c.is_ascii_alphanumeric())
                .eq_ignore_ascii_case("episode")
            {
                continue;
            }
            let Some((episode_start, episode_token)) = parts.next() else {
                continue;
            };
            let Some(episode) =
                parse_number(episode_token).and_then(|value| bounded_number(value, MAX_EPISODE))
            else {
                continue;
            };
            return Some(EpisodeMark {
                start: *start,
                end: episode_start + episode_token.len(),
                season,
                episode,
            });
        }
    }
    None
}

fn token_positions(text: &str) -> Vec<(usize, &str)> {
    let mut tokens = Vec::new();
    let mut start = None;
    for (index, ch) in text.char_indices() {
        if ch.is_whitespace() {
            if let Some(start) = start.take() {
                tokens.push((start, &text[start..index]));
            }
        } else if start.is_none() {
            start = Some(index);
        }
    }
    if let Some(start) = start {
        tokens.push((start, &text[start..]));
    }
    tokens
}

fn parse_se(token: &str) -> Option<(u32, u32)> {
    let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let rest = token.strip_prefix('s')?;
    let (season, episode) = rest.split_once('e')?;
    let season = season.parse().ok()?;
    let episode = episode.parse().ok()?;
    (season <= MAX_SEASON && episode <= MAX_EPISODE).then_some((season, episode))
}

fn parse_cross(token: &str) -> Option<(u32, u32)> {
    let token = token.trim_matches(|c: char| !c.is_ascii_alphanumeric());
    let (season, episode) = token.split_once('x')?;
    let season = season.parse().ok()?;
    let episode = episode.parse().ok()?;
    (season <= MAX_SEASON && episode <= MAX_EPISODE).then_some((season, episode))
}

fn split_movie_year(text: &str) -> (String, Option<u32>) {
    let tokens = token_positions(text);
    for (start, token) in tokens.iter().rev() {
        let trimmed = token.trim_matches(|c: char| matches!(c, '(' | ')' | '[' | ']'));
        if trimmed.len() == 4 {
            if let Ok(year) = trimmed.parse::<u32>() {
                if (1888..=2100).contains(&year) {
                    let title = clean_title(&text[..*start]);
                    if title.is_empty() {
                        return (text.to_owned(), Some(year));
                    }
                    return (title, Some(year));
                }
            }
        }
    }
    (text.to_owned(), None)
}

fn strip_release_tags(text: &str) -> String {
    let tokens = token_positions(text);
    let mut end = text.len();
    for (start, token) in tokens {
        if is_release_tag(token) {
            end = start;
            break;
        }
    }
    clean_title(&text[..end])
}

fn is_release_tag(token: &str) -> bool {
    const TAGS: &[&str] = &[
        "2160p", "1080p", "720p", "576p", "480p", "4k", "uhd", "hdr", "hdr10", "dv", "dolby",
        "bluray", "blu-ray", "brrip", "bdrip", "dvdrip", "webrip", "web-dl", "web", "remux",
        "proper", "repack", "x264", "x265", "h264", "h265", "hevc", "av1", "10bit", "8bit", "aac",
        "ac3", "dts", "truehd", "atmos", "flac", "mp3", "yify", "rarbg", "amzn", "nf", "dsnp",
        "atvp", "hmax",
    ];
    let token = token
        .trim_matches(|c: char| c.is_ascii_punctuation())
        .to_ascii_lowercase();
    TAGS.contains(&token.as_str())
}

fn parse_number(text: &str) -> Option<u64> {
    let digits: String = text.chars().take_while(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn bounded_number(value: u64, max: u32) -> Option<u32> {
    (value <= u64::from(max)).then_some(value as u32)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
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
                "nova-library-{label}-{}-{id}-{nanos}",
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

    #[test]
    fn parses_movie_and_episode_filenames() {
        let movie = parse_name("The.Matrix.1999.1080p.BluRay.x264-GRP");
        assert_eq!(movie.kind, MediaKind::Movie);
        assert_eq!(movie.title, "The Matrix");
        assert_eq!(movie.year, Some(1999));

        let episode = parse_name("Severance.S02E03.1080p.WEB-DL");
        assert_eq!(episode.kind, MediaKind::Episode);
        assert_eq!(episode.show_title.as_deref(), Some("Severance"));
        assert_eq!(episode.season, Some(2));
        assert_eq!(episode.episode, Some(3));

        let dashed = parse_name("The.Expanse - 1x02 - The Big Empty");
        assert_eq!(dashed.kind, MediaKind::Episode);
        assert_eq!(dashed.show_title.as_deref(), Some("The Expanse"));
        assert_eq!((dashed.season, dashed.episode), (Some(1), Some(2)));
        assert_eq!(dashed.title, "The Big Empty");

        let words = parse_name("Show Name Season 1 Episode 2");
        assert_eq!(words.show_title.as_deref(), Some("Show Name"));
        assert_eq!((words.season, words.episode), (Some(1), Some(2)));

        let plain = parse_name("Holiday Video");
        assert_eq!(plain.kind, MediaKind::Movie);
        assert_eq!(plain.title, "Holiday Video");
        assert_eq!(plain.year, None);
    }

    #[test]
    fn movie_year_keeps_numeric_titles() {
        let parsed = parse_name("1917.2019.2160p.HDR");
        assert_eq!(parsed.title, "1917");
        assert_eq!(parsed.year, Some(2019));
    }

    #[test]
    fn episode_forms_handle_case_punctuation_and_release_suffixes() {
        let release_only = parse_name("show.s01e02.1080p.WEB-DL");
        assert_eq!(release_only.kind, MediaKind::Episode);
        assert_eq!(release_only.show_title.as_deref(), Some("show"));
        assert_eq!(release_only.title, "show");
        assert_eq!(
            (release_only.season, release_only.episode),
            (Some(1), Some(2))
        );

        let words = parse_name("The Show - SEASON 01 - EPISODE 02 - Pilot [1080p]");
        assert_eq!(words.kind, MediaKind::Episode);
        assert_eq!(words.show_title.as_deref(), Some("The Show"));
        assert_eq!(words.title, "Pilot");
        assert_eq!((words.season, words.episode), (Some(1), Some(2)));

        let bracketed = parse_name("The.Show.[1X02].The.Pilot.720p");
        assert_eq!(bracketed.kind, MediaKind::Episode);
        assert_eq!(bracketed.show_title.as_deref(), Some("The Show"));
        assert_eq!(bracketed.title, "The Pilot");
        assert_eq!((bracketed.season, bracketed.episode), (Some(1), Some(2)));

        let incomplete = parse_name("Show S01E");
        assert_eq!(incomplete.kind, MediaKind::Movie);
        assert_eq!(incomplete.title, "Show S01E");
    }

    #[test]
    fn resolution_tokens_and_implausible_episode_numbers_are_not_episodes() {
        for stem in [
            "Movie.1920x1080.BluRay.x264",
            "Show.S1920E1080.1080p",
            "Show Season 1920 Episode 1080",
            "Show.S99E10000",
        ] {
            let parsed = parse_name(stem);
            assert_eq!(parsed.kind, MediaKind::Movie, "{stem}");
            assert_eq!(parsed.season, None, "{stem}");
            assert_eq!(parsed.episode, None, "{stem}");
        }
        let edge = parse_name("Show.S99E9999");
        assert_eq!((edge.season, edge.episode), (Some(99), Some(9999)));

        let nfo = parse_nfo_text(
            "<episodedetails><season>1920</season><episode>1080</episode></episodedetails>",
            Path::new("."),
        )
        .unwrap();
        assert_eq!(nfo.metadata.season, None);
        assert_eq!(nfo.metadata.episode, None);
    }

    #[test]
    fn parses_movie_nfo_with_artwork_and_ids() {
        let nfo = r#"
            <movie>
              <title>Arrival</title>
              <year>2016</year>
              <plot>Linguist meets visitors.</plot>
              <runtime>116</runtime>
              <genre>Science Fiction</genre>
              <genre>Drama</genre>
              <thumb>poster.jpg</thumb>
              <fanart><thumb>fanart.jpg</thumb></fanart>
              <uniqueid type="tmdb">329865</uniqueid>
            </movie>
        "#;
        let base = Path::new(r"C:\library\Arrival");
        let parsed = parse_nfo_text(nfo, base).unwrap();
        assert_eq!(parsed.kind, MediaKind::Movie);
        assert_eq!(parsed.metadata.title.as_deref(), Some("Arrival"));
        assert_eq!(parsed.metadata.year, Some(2016));
        assert_eq!(parsed.metadata.runtime_secs, Some(6960));
        assert_eq!(
            parsed.metadata.genres,
            vec!["Science Fiction".to_owned(), "Drama".to_owned()]
        );
        assert_eq!(
            parsed.metadata.artwork,
            vec![base.join("poster.jpg"), base.join("fanart.jpg")]
        );
        assert_eq!(
            parsed.metadata.provider_ids,
            vec![("tmdb".to_owned(), "329865".to_owned())]
        );
    }

    #[test]
    fn nfo_values_are_trimmed_and_invalid_runtime_is_ignored() {
        let nfo = r#"
            <movie xmlns="https://kodi.example">
              <title>  Example  </title>
              <year>not a year</year>
              <runtime>1.5</runtime>
              <genre>Drama</genre>
              <genre>Comedy</genre>
              <genre>Drama</genre>
              <thumb>  </thumb>
              <thumb>HTTPS://example.invalid/poster.jpg</thumb>
              <fanart><thumb>art/fanart.jpg</thumb></fanart>
              <uniqueid type=" ">123</uniqueid>
              <uniqueid type="imdb">tt123</uniqueid>
            </movie>
        "#;
        let parsed = parse_nfo_text(nfo, Path::new("library")).unwrap();
        assert_eq!(parsed.metadata.title.as_deref(), Some("Example"));
        assert_eq!(parsed.metadata.year, None);
        assert_eq!(parsed.metadata.runtime_secs, Some(90));
        assert_eq!(
            parsed.metadata.genres,
            vec!["Drama".to_owned(), "Comedy".to_owned()]
        );
        assert_eq!(
            parsed.metadata.artwork,
            vec![Path::new("library").join("art/fanart.jpg")]
        );
        assert_eq!(
            parsed.metadata.provider_ids,
            vec![
                ("unknown".to_owned(), "123".to_owned()),
                ("imdb".to_owned(), "tt123".to_owned()),
            ]
        );

        for runtime in ["NaN", "inf", "1e308", "0", "-1", "not a number"] {
            let xml = format!("<movie><runtime>{runtime}</runtime></movie>");
            let parsed = parse_nfo_text(&xml, Path::new(".")).unwrap();
            assert_eq!(parsed.metadata.runtime_secs, None, "runtime {runtime}");
        }
    }

    #[test]
    fn parse_nfo_reads_bom_and_resolves_relative_artwork() {
        let temp = TempDir::new("bom");
        let nfo = temp.0.join("movie.nfo");
        fs::write(&nfo, "\u{feff}<movie><thumb>poster.jpg</thumb></movie>").unwrap();
        let parsed = parse_nfo(&nfo).unwrap();
        assert_eq!(parsed.metadata.artwork, vec![temp.0.join("poster.jpg")]);
    }

    #[test]
    fn nfo_size_node_and_depth_limits_reject_crafted_inputs() {
        let temp = TempDir::new("nfo-limits");
        let path = temp.0.join("large.nfo");
        fs::write(&path, vec![b'x'; MAX_NFO_BYTES + 1]).unwrap();
        assert!(parse_nfo(&path)
            .unwrap_err()
            .contains(&format!("{MAX_NFO_BYTES}-byte")));
        assert!(
            parse_nfo_text(&" ".repeat(MAX_NFO_BYTES + 1), Path::new("."))
                .unwrap_err()
                .contains("byte limit")
        );

        let many_nodes = format!("<movie>{}</movie>", "<x/>".repeat(MAX_NFO_NODES));
        assert!(parse_nfo_text(&many_nodes, Path::new("."))
            .unwrap_err()
            .contains("node limit"));

        let deep = format!(
            "<movie>{}<title>x</title>{}</movie>",
            "<x>".repeat(MAX_NFO_DEPTH + 1),
            "</x>".repeat(MAX_NFO_DEPTH + 1)
        );
        assert!(parse_nfo_text(&deep, Path::new("."))
            .unwrap_err()
            .contains("depth limit"));
    }

    #[test]
    fn artwork_traversal_has_depth_and_iteration_limits() {
        let ordered = parse_nfo_text(
            "<movie><fanart><thumb>a.jpg</thumb><thumb>b.jpg</thumb></fanart></movie>",
            Path::new("."),
        )
        .unwrap();
        assert_eq!(
            ordered.metadata.artwork,
            vec![Path::new(".").join("a.jpg"), Path::new(".").join("b.jpg")]
        );

        let deep = format!(
            "<movie><fanart>{}poster.jpg{}</fanart></movie>",
            "<thumb>".repeat(MAX_ARTWORK_DEPTH + 1),
            "</thumb>".repeat(MAX_ARTWORK_DEPTH + 1)
        );
        assert!(parse_nfo_text(&deep, Path::new("."))
            .unwrap_err()
            .contains("artwork traversal"));

        let wide = format!(
            "<movie><fanart>{}</fanart></movie>",
            "<thumb>art.jpg</thumb>".repeat(MAX_ARTWORK_NODES)
        );
        assert!(parse_nfo_text(&wide, Path::new("."))
            .unwrap_err()
            .contains("artwork traversal"));

        let group = format!(
            "<fanart>{}</fanart>",
            "<thumb>art.jpg</thumb>".repeat(MAX_ARTWORK_NODES / 2)
        );
        let split = format!("<movie>{group}{group}</movie>");
        assert!(parse_nfo_text(&split, Path::new("."))
            .unwrap_err()
            .contains("artwork traversal"));
    }

    #[test]
    fn parses_episode_nfo_and_rejects_wrong_roots() {
        let nfo = r#"
            <episodedetails>
              <title>The Big Empty</title>
              <showtitle>The Expanse</showtitle>
              <season>1</season>
              <episode>2</episode>
            </episodedetails>
        "#;
        let parsed = parse_nfo_text(nfo, Path::new(".")).unwrap();
        assert_eq!(parsed.kind, MediaKind::Episode);
        assert_eq!(parsed.metadata.show_title.as_deref(), Some("The Expanse"));
        assert_eq!(parsed.metadata.season, Some(1));
        assert_eq!(parsed.metadata.episode, Some(2));

        assert!(parse_nfo_text("<tvshow><title>x</title></tvshow>", Path::new(".")).is_err());
        assert!(parse_nfo_text("<movie>", Path::new(".")).is_err());
    }

    #[test]
    fn parses_tvshow_nfo_with_ids_artwork_ratings_and_actors() {
        let nfo = r#"
            <tvshow>
              <title>Severance &amp; Friends</title>
              <originaltitle>Severance (original)</originaltitle>
              <year>2022</year>
              <plot> Lumon &amp; the &lt; 12 &gt; 7 puzzle. </plot>
              <outline>Office mystery</outline>
              <genre>Drama</genre>
              <genre>Thriller</genre>
              <genre>Drama</genre>
              <ratings>
                <rating name="imdb" max="10" default="true">8.7</rating>
                <rating name="custom" max="5">4</rating>
                <rating name="bad" max="5">9</rating>
              </ratings>
              <studio>Apple TV+</studio>
              <premiered>2022-02-18</premiered>
              <status>Continuing</status>
              <runtime>50</runtime>
              <id>tt11280740</id>
              <uniqueid type="tvdb">403581</uniqueid>
              <uniqueid type=" ">unknown-id</uniqueid>
              <thumb>poster.jpg</thumb>
              <poster>art/cover.jpg</poster>
              <fanart><thumb>fanart.jpg</thumb><thumb>HTTPS://example.invalid/skip.jpg</thumb></fanart>
              <actor><name>Pat &lt;Adam&gt;</name><role>Mark</role><thumb>mark.jpg</thumb></actor>
              <actor><name>No Role</name></actor>
            </tvshow>
        "#;
        let base = Path::new(r"C:\library\Severance");
        let show = parse_nfo_tvshow_text(nfo, base).unwrap();
        assert_eq!(show.title.as_deref(), Some("Severance & Friends"));
        assert_eq!(show.original_title.as_deref(), Some("Severance (original)"));
        assert_eq!(show.year, Some(2022));
        assert_eq!(show.plot.as_deref(), Some("Lumon & the < 12 > 7 puzzle."));
        assert_eq!(show.outline.as_deref(), Some("Office mystery"));
        assert_eq!(show.genres, vec!["Drama", "Thriller"]);
        assert_eq!(show.studio.as_deref(), Some("Apple TV+"));
        assert_eq!(show.premiered.as_deref(), Some("2022-02-18"));
        assert_eq!(show.status.as_deref(), Some("Continuing"));
        assert_eq!(show.runtime_secs, Some(3000));
        assert_eq!(show.ids, vec!["tt11280740"]);
        assert_eq!(
            show.provider_ids,
            vec![
                ("tvdb".to_owned(), "403581".to_owned()),
                ("unknown".to_owned(), "unknown-id".to_owned()),
            ]
        );
        assert_eq!(
            show.artwork,
            vec![
                base.join("poster.jpg"),
                base.join("art/cover.jpg"),
                base.join("fanart.jpg"),
            ]
        );
        assert_eq!(
            show.ratings,
            vec![
                LocalNfoRating {
                    name: Some("imdb".into()),
                    value: 8.7,
                    max: 10.0,
                    default: true,
                },
                LocalNfoRating {
                    name: Some("custom".into()),
                    value: 4.0,
                    max: 5.0,
                    default: false,
                },
            ]
        );
        assert_eq!(
            show.actors,
            vec![
                LocalNfoActor {
                    name: "Pat <Adam>".into(),
                    role: Some("Mark".into()),
                    thumb: Some("mark.jpg".into()),
                },
                LocalNfoActor {
                    name: "No Role".into(),
                    role: None,
                    thumb: None,
                },
            ]
        );
    }

    #[test]
    fn parses_season_nfo_with_bounds_and_artwork() {
        let nfo = r#"
            <season>
              <seasonnumber>2</seasonnumber>
              <title>Season 2</title>
              <plot>  More trouble.  </plot>
              <thumb>season2.jpg</thumb>
              <fanart><thumb>art/fanart.jpg</thumb></fanart>
            </season>
        "#;
        let season = parse_nfo_season_text(nfo, Path::new("library")).unwrap();
        assert_eq!(season.season, Some(2));
        assert_eq!(season.title.as_deref(), Some("Season 2"));
        assert_eq!(season.plot.as_deref(), Some("More trouble."));
        assert_eq!(
            season.artwork,
            vec![
                Path::new("library").join("season2.jpg"),
                Path::new("library").join("art/fanart.jpg"),
            ]
        );

        let alias =
            parse_nfo_season_text("<season><season>7</season></season>", Path::new(".")).unwrap();
        assert_eq!(alias.season, Some(7));
        for out_of_bounds in ["100", "9999"] {
            let xml = format!("<season><seasonnumber>{out_of_bounds}</seasonnumber></season>");
            let parsed = parse_nfo_season_text(&xml, Path::new(".")).unwrap();
            assert_eq!(parsed.season, None, "season {out_of_bounds}");
        }
        let incomplete = parse_nfo_season_text(
            r#"<season><season>1</season><seasonnumber>9</seasonnumber></season>"#,
            Path::new("."),
        )
        .unwrap();
        assert_eq!(incomplete.season, Some(9));
    }

    #[test]
    fn tvshow_and_season_missing_fields_are_empty_and_roots_are_checked() {
        let show = parse_nfo_tvshow_text("<tvshow />", Path::new(".")).unwrap();
        assert_eq!(show, LocalTvShow::default());
        let season = parse_nfo_season_text("<season />", Path::new(".")).unwrap();
        assert_eq!(season, LocalSeason::default());

        for (xml, expected) in [
            ("<movie><title>x</title></movie>", "expected <tvshow>"),
            ("<season />", "expected <tvshow>"),
            ("<tvshow", "invalid NFO XML"),
        ] {
            assert!(parse_nfo_tvshow_text(xml, Path::new("."))
                .unwrap_err()
                .contains(expected));
        }
        for (xml, expected) in [
            ("<episodedetails />", "expected <season>"),
            ("<tvshow />", "expected <season>"),
            ("<season", "invalid NFO XML"),
        ] {
            assert!(parse_nfo_season_text(xml, Path::new("."))
                .unwrap_err()
                .contains(expected));
        }
        assert!(parse_nfo_text("<season />", Path::new(".")).is_err());
    }

    #[test]
    fn tvshow_and_season_share_size_node_depth_and_artwork_caps() {
        let temp = TempDir::new("tvshow-limits");
        let path = temp.0.join("tvshow.nfo");
        fs::write(&path, vec![b'x'; MAX_NFO_BYTES + 1]).unwrap();
        assert!(parse_nfo_tvshow(&path)
            .unwrap_err()
            .contains(&format!("{MAX_NFO_BYTES}-byte")));
        fs::write(
            &path,
            format!("<tvshow>{}</tvshow>", "<x/>".repeat(MAX_NFO_NODES)),
        )
        .unwrap();
        assert!(parse_nfo_tvshow(&path).unwrap_err().contains("node limit"));

        let deep = format!(
            "<tvshow>{}<title>x</title>{}</tvshow>",
            "<x>".repeat(MAX_NFO_DEPTH + 1),
            "</x>".repeat(MAX_NFO_DEPTH + 1)
        );
        assert!(parse_nfo_tvshow_text(&deep, Path::new("."))
            .unwrap_err()
            .contains("depth limit"));
        let deep_season = format!(
            "<season>{}<title>x</title>{}</season>",
            "<x>".repeat(MAX_NFO_DEPTH + 1),
            "</x>".repeat(MAX_NFO_DEPTH + 1)
        );
        assert!(parse_nfo_season_text(&deep_season, Path::new("."))
            .unwrap_err()
            .contains("depth limit"));

        let wide = format!(
            "<tvshow><fanart>{}</fanart></tvshow>",
            "<thumb>art.jpg</thumb>".repeat(MAX_ARTWORK_NODES)
        );
        assert!(parse_nfo_tvshow_text(&wide, Path::new("."))
            .unwrap_err()
            .contains("artwork traversal"));
        let wide_season = format!(
            "<season><fanart>{}</fanart></season>",
            "<thumb>art.jpg</thumb>".repeat(MAX_ARTWORK_NODES)
        );
        assert!(parse_nfo_season_text(&wide_season, Path::new("."))
            .unwrap_err()
            .contains("artwork traversal"));
    }

    #[test]
    fn embedded_tvshow_episodes_are_ignored() {
        let nfo = r#"
            <tvshow>
              <title>Severance</title>
              <episode><title>Pilot</title><season>1</season><episode>1</episode></episode>
              <episode><title>Half Loop</title><season>1</season><episode>2</episode></episode>
            </tvshow>
        "#;
        let show = parse_nfo_tvshow_text(nfo, Path::new(".")).unwrap();
        assert_eq!(show.title.as_deref(), Some("Severance"));
        assert!(show.artwork.is_empty());
    }

    #[test]
    fn local_item_merges_nfo_over_filename_and_keeps_playable_on_bad_nfo() {
        let temp = TempDir::new("nfo");
        let media = temp.0.join("The.Expanse.S01E02.mkv");
        fs::write(&media, b"not real media").unwrap();
        fs::write(
            temp.0.join("The.Expanse.S01E02.nfo"),
            r#"<episodedetails><title>The Big Empty</title><showtitle>The Expanse</showtitle><season>1</season><episode>2</episode><plot>Holden.</plot></episodedetails>"#,
        )
        .unwrap();

        let item = local_item(&media).unwrap();
        assert_eq!(item.kind, MediaKind::Episode);
        assert_eq!(item.metadata.show_title.as_deref(), Some("The Expanse"));
        assert_eq!(item.metadata.title.as_deref(), Some("The Big Empty"));
        assert_eq!(item.metadata.plot.as_deref(), Some("Holden."));
        assert!(item.metadata_issue.is_none());

        fs::write(temp.0.join("The.Expanse.S01E02.nfo"), "<broken>").unwrap();
        let item = local_item(&media).unwrap();
        assert_eq!(item.kind, MediaKind::Episode);
        assert_eq!(item.metadata.title.as_deref(), Some("The Expanse"));
        assert_eq!(item.metadata.show_title.as_deref(), Some("The Expanse"));
        assert_eq!(
            (item.metadata.season, item.metadata.episode),
            (Some(1), Some(2))
        );
        assert!(item
            .metadata_issue
            .as_deref()
            .is_some_and(|issue| issue.contains("The.Expanse.S01E02.nfo")));

        fs::write(temp.0.join("The.Expanse.S01E02.nfo"), "<tvshow />").unwrap();
        let item = local_item(&media).unwrap();
        assert_eq!(item.kind, MediaKind::Episode);
        assert_eq!(item.metadata.title.as_deref(), Some("The Expanse"));
        assert!(item.metadata_issue.is_some());
    }

    #[test]
    fn refuses_directories_playlists_and_unknown_files() {
        let temp = TempDir::new("not-media");
        assert!(local_item(&temp.0).is_err());
        let playlist = temp.0.join("list.m3u");
        fs::write(&playlist, "#EXTM3U\n").unwrap();
        assert!(local_item(&playlist).is_err());
        let unknown = temp.0.join("notes.txt");
        fs::write(&unknown, "not media").unwrap();
        assert!(local_item(&unknown).is_err());
    }

    #[test]
    fn probe_tags_fill_gaps_without_clobbering_nfo() {
        let temp = TempDir::new("probe-nfo");
        let media = temp.0.join("Movie.1999.1080p.mkv");
        fs::write(&media, b"not real media").unwrap();
        fs::write(
            temp.0.join("Movie.1999.1080p.nfo"),
            r"<movie><title>NFO Title</title><year>2018</year><thumb>poster.jpg</thumb><uniqueid type='tmdb'>42</uniqueid></movie>",
        )
        .unwrap();
        let probe = json!({
            "format": { "tags": {
                "TITLE": "Embedded Title",
                "DATE": "2016-01-01",
                "PLOT": "Embedded plot",
                "GENRE": "Action;Drama"
            }}
        });

        let item = local_item_with_probe(&media, Some(&probe), &SidecarContext::default()).unwrap();
        assert_eq!(item.metadata.title.as_deref(), Some("NFO Title"));
        assert_eq!(item.metadata.year, Some(2018));
        assert_eq!(item.metadata.plot.as_deref(), Some("Embedded plot"));
        assert_eq!(item.metadata.genres, ["Action", "Drama"]);
        assert_eq!(item.metadata.artwork, vec![temp.0.join("poster.jpg")]);
        assert_eq!(
            item.metadata.provider_ids,
            vec![("tmdb".to_owned(), "42".to_owned())]
        );
        assert!(item.sidecars.show.is_none());
        assert!(item.metadata_issue.is_none());
    }

    #[test]
    fn probe_tags_override_filename_and_late_enrichment_keeps_precedence() {
        let temp = TempDir::new("probe-late");
        let media = temp.0.join("Arrival.1999.mkv");
        fs::write(&media, b"not real media").unwrap();
        let probe = json!({
            "format": { "tags": { "title": "Arrival Embedded", "date": "2016", "genre": "Drama" } }
        });

        let scanned = local_item(&media).unwrap();
        assert_eq!(scanned.metadata.title.as_deref(), Some("Arrival"));
        assert_eq!(scanned.metadata.year, Some(1999));

        let mut enriched = scanned.clone();
        enrich_item_from_probe(&mut enriched, &probe.to_string()).unwrap();
        assert_eq!(enriched.metadata.title.as_deref(), Some("Arrival Embedded"));
        assert_eq!(enriched.metadata.year, Some(2016));
        assert_eq!(enriched.metadata.genres, ["Drama"]);
        assert_eq!(enriched.path, media);

        let error = enrich_item_from_probe(&mut enriched, r#"{"format":{"tags":"#).unwrap_err();
        assert!(error.contains("invalid ffprobe JSON"));
        assert_eq!(enriched.metadata.title.as_deref(), Some("Arrival Embedded"));
    }

    #[test]
    fn folder_sidecars_attach_to_episodes_and_nfo_still_wins() {
        let temp = TempDir::new("sidecars");
        let folder = temp.0.join("Season 1");
        fs::create_dir_all(&folder).unwrap();
        let media = folder.join("Show.S01E02.mkv");
        fs::write(&media, b"not real media").unwrap();
        fs::write(
            folder.join("tvshow.nfo"),
            r"<tvshow><title>Show Title</title><year>2022</year><genre>Drama</genre><thumb>poster.jpg</thumb><uniqueid type='tvdb'>7</uniqueid><actor><name>Star</name></actor></tvshow>",
        )
        .unwrap();
        fs::write(
            folder.join("season.nfo"),
            r"<season><seasonnumber>1</seasonnumber><plot>Season plot</plot><thumb>season.jpg</thumb></season>",
        )
        .unwrap();

        let context = load_sidecar_context(&folder);
        assert!(context.issues.is_empty());
        assert_eq!(
            context.show.as_ref().unwrap().title.as_deref(),
            Some("Show Title")
        );
        assert_eq!(context.season.as_ref().unwrap().season, Some(1));

        let item = local_item_with_probe(&media, None, &context).unwrap();
        assert_eq!(item.kind, MediaKind::Episode);
        assert_eq!(item.metadata.show_title.as_deref(), Some("Show Title"));
        assert_eq!(item.metadata.year, Some(2022));
        assert_eq!(item.metadata.plot.as_deref(), Some("Season plot"));
        assert_eq!(item.metadata.genres, ["Drama"]);
        assert_eq!(
            item.metadata.artwork,
            vec![folder.join("poster.jpg"), folder.join("season.jpg")]
        );
        assert_eq!(
            item.metadata.provider_ids,
            vec![("tvdb".to_owned(), "7".to_owned())]
        );
        assert_eq!(item.sidecars, context);

        // An episode NFO overrides sidecar values; artwork and IDs stay unique.
        fs::write(
            folder.join("Show.S01E02.nfo"),
            r"<episodedetails><title>Episode Title</title><showtitle>Episode Show</showtitle><plot>Episode plot</plot><thumb>ep.jpg</thumb><thumb>EP.JPG</thumb><uniqueid type='imdb'>tt7</uniqueid><uniqueid type='IMDB'>tt7</uniqueid></episodedetails>",
        )
        .unwrap();
        let item = local_item_with_probe(&media, None, &context).unwrap();
        assert_eq!(item.metadata.title.as_deref(), Some("Episode Title"));
        assert_eq!(item.metadata.show_title.as_deref(), Some("Episode Show"));
        assert_eq!(item.metadata.plot.as_deref(), Some("Episode plot"));
        assert_eq!(
            item.metadata.artwork,
            vec![
                folder.join("ep.jpg"),
                folder.join("poster.jpg"),
                folder.join("season.jpg")
            ]
        );
        assert_eq!(
            item.metadata.provider_ids,
            vec![
                ("imdb".to_owned(), "tt7".to_owned()),
                ("tvdb".to_owned(), "7".to_owned())
            ]
        );
    }

    #[test]
    fn season_sidecar_only_applies_to_its_season() {
        let temp = TempDir::new("sidecar-season");
        let media = temp.0.join("Show.S02E01.mkv");
        fs::write(&media, b"not real media").unwrap();
        fs::write(
            temp.0.join("season.nfo"),
            "<season><seasonnumber>1</seasonnumber><plot>Wrong season</plot></season>",
        )
        .unwrap();
        let context = load_sidecar_context(&temp.0);
        let item = local_item_with_probe(&media, None, &context).unwrap();
        assert_eq!(item.metadata.plot, None);
        assert!(item.sidecars.season.is_some());
    }

    #[test]
    fn absent_sidecars_leave_single_file_and_movie_behavior_unchanged() {
        let temp = TempDir::new("no-sidecars");
        let media = temp.0.join("Movie.2020.mkv");
        fs::write(&media, b"not real media").unwrap();
        fs::write(
            temp.0.join("Movie.2020.nfo"),
            "<movie><title>Movie</title><plot>Plot</plot></movie>",
        )
        .unwrap();
        let context = load_sidecar_context(&temp.0);
        assert_eq!(context, SidecarContext::default());
        assert_eq!(
            local_item_with_probe(&media, None, &context).unwrap(),
            local_item(&media).unwrap()
        );
    }

    #[test]
    fn malformed_sidecars_report_issues_without_hiding_the_file() {
        let temp = TempDir::new("bad-sidecars");
        let media = temp.0.join("Show.S01E01.mkv");
        fs::write(&media, b"not real media").unwrap();
        fs::write(temp.0.join("tvshow.nfo"), "<broken>").unwrap();
        fs::write(temp.0.join("season.nfo"), "<movie />").unwrap();

        let context = load_sidecar_context(&temp.0);
        assert_eq!(context.issues.len(), 2);
        assert!(context.show.is_none() && context.season.is_none());
        let item = local_item_with_probe(&media, None, &context).unwrap();
        assert_eq!(item.kind, MediaKind::Episode);
        assert_eq!(item.metadata.title.as_deref(), Some("Show"));
        assert_eq!(item.sidecars, context);
    }
}
