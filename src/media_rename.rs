//! UI-, network- and filesystem-free media rename/organize model.
//!
//! Callers supply metadata and a snapshot of existing paths; this module only
//! renders templates, sanitises Windows path components and plans moves. It
//! never expands wildcards, reads a directory or writes a file. Plans are
//! dry-run: the returned [`MovePlan`] describes what a caller may do, including
//! sidecars (NFO, subtitles, artwork) and the references that must follow them.

use std::collections::HashSet;
use std::fmt;
use std::path::{Path, PathBuf};

use crate::library::{LibraryItem, LocalMetadata, MediaKind};
use crate::player;

pub const MOVIE_TEMPLATE: &str = "{title} ({year})/{title} ({year}) - {quality}.{ext}";
pub const EPISODE_TEMPLATE: &str =
    "{show}/Season {season:02}/S{season:02}E{episode:02} - {title}.{ext}";

/// Ceiling for a rendered path, leaving headroom under the Windows `MAX_PATH` limit.
pub const MAX_PATH_CHARS: usize = 240;
pub const MAX_SUFFIX: u32 = 32;
const MAX_TEMPLATE_BYTES: usize = 512;
const MAX_FIELD_BYTES: usize = 512;
const MAX_SIDECARS: usize = 24;
const MIN_YEAR: u32 = 1888;
const MAX_YEAR: u32 = 2100;
const MAX_SEASON: u32 = 99;
const MAX_EPISODE: u32 = 9999;

/// The only placeholders a template may use. No other format specs are allowed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Placeholder {
    Title,
    Year,
    Quality,
    Ext,
    Show,
    Season,
    Season02,
    Episode,
    Episode02,
}

impl Placeholder {
    fn parse(name: &str) -> Option<Self> {
        Some(match name {
            "title" => Self::Title,
            "year" => Self::Year,
            "quality" => Self::Quality,
            "ext" => Self::Ext,
            "show" => Self::Show,
            "season" => Self::Season,
            "season:02" => Self::Season02,
            "episode" => Self::Episode,
            "episode:02" => Self::Episode02,
            _ => return None,
        })
    }

    fn render(self, fields: &Fields<'_>) -> Result<String, RenameError> {
        Ok(match self {
            Self::Title => escape_field(field(fields.title, "title")?),
            Self::Year => fields
                .year
                .filter(|year| (MIN_YEAR..=MAX_YEAR).contains(year))
                .ok_or(RenameError::InvalidMetadata("year"))?
                .to_string(),
            Self::Quality => escape_field(field(fields.quality, "quality")?),
            Self::Ext => fields.ext.to_owned(),
            Self::Show => escape_field(field(fields.show, "show_title")?),
            Self::Season => number(fields.season, MAX_SEASON, "season")?.to_string(),
            Self::Season02 => format!("{:02}", number(fields.season, MAX_SEASON, "season")?),
            Self::Episode => number(fields.episode, MAX_EPISODE, "episode")?.to_string(),
            Self::Episode02 => format!("{:02}", number(fields.episode, MAX_EPISODE, "episode")?),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Segment {
    Literal(String),
    Field(Placeholder),
}

/// A validated template. Literal separators are the only source of path
/// separators; metadata never contributes one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Template {
    segments: Vec<Segment>,
}

impl Template {
    pub fn parse(text: &str) -> Result<Self, RenameError> {
        if text.is_empty() || text.len() > MAX_TEMPLATE_BYTES || text.contains(['*', '?', '[', ']'])
        {
            return Err(RenameError::Template("empty, oversized or wildcard text"));
        }
        let mut segments = Vec::new();
        let rest = text;
        let mut cursor = 0;
        while cursor < rest.len() {
            if rest.as_bytes()[cursor] == b'{' {
                let end = rest[cursor + 1..]
                    .find('}')
                    .ok_or(RenameError::Template("unclosed placeholder"))?
                    + cursor
                    + 1;
                let name = &rest[cursor + 1..end];
                if name.contains(['{', '}']) {
                    return Err(RenameError::Template("nested placeholder"));
                }
                segments.push(Segment::Field(
                    Placeholder::parse(name).ok_or(RenameError::Template("unknown placeholder"))?,
                ));
                cursor = end + 1;
            } else {
                let end = rest[cursor..]
                    .find('{')
                    .map(|offset| cursor + offset)
                    .unwrap_or(rest.len());
                let literal = &rest[cursor..end];
                if literal.contains('}') {
                    return Err(RenameError::Template("stray brace"));
                }
                segments.push(Segment::Literal(literal.to_owned()));
                cursor = end;
            }
        }
        Ok(Self { segments })
    }

    fn default_for(kind: MediaKind) -> Result<Self, RenameError> {
        match kind {
            MediaKind::Movie => Self::parse(MOVIE_TEMPLATE),
            MediaKind::Episode => Self::parse(EPISODE_TEMPLATE),
            MediaKind::Other => Err(RenameError::InvalidMetadata("kind")),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RenameError {
    InvalidMetadata(&'static str),
    Template(&'static str),
    ReservedName,
    UnsafePath,
    TooLong,
    OutsideRoot,
    SuffixExhausted,
}

impl fmt::Display for RenameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidMetadata(name) => {
                return write!(f, "invalid or missing {name}");
            }
            Self::Template(reason) => return write!(f, "invalid template: {reason}"),
            Self::ReservedName => "reserved Windows device name",
            Self::UnsafePath => "unsafe path component",
            Self::TooLong => return write!(f, "path exceeds {MAX_PATH_CHARS} characters"),
            Self::OutsideRoot => "path is outside the library root",
            Self::SuffixExhausted => "no collision-free suffix is available",
        };
        f.write_str(message)
    }
}

impl std::error::Error for RenameError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Conflict {
    DuplicateTarget(PathBuf),
    ExistingFile(PathBuf),
    CaseOnlyChange(PathBuf),
}

impl fmt::Display for Conflict {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateTarget(path) => write!(f, "duplicate target: {}", path.display()),
            Self::ExistingFile(path) => write!(f, "target exists: {}", path.display()),
            Self::CaseOnlyChange(path) => write!(f, "case-only change: {}", path.display()),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum CollisionPolicy {
    #[default]
    Skip,
    Suffix,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlanStatus {
    Planned,
    Skipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum MoveKind {
    Media,
    Nfo,
    Subtitle,
    Artwork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileMove {
    pub from: PathBuf,
    pub to: PathBuf,
    pub kind: MoveKind,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewEntry {
    pub old_path: PathBuf,
    /// The rendered target, present even when the entry was skipped.
    pub new_path: Option<PathBuf>,
    pub status: PlanStatus,
    pub conflicts: Vec<Conflict>,
    pub issue: Option<RenameError>,
    pub sidecars: Vec<FileMove>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreviewPlan {
    pub entries: Vec<PreviewEntry>,
}

impl PreviewPlan {
    pub fn ready(&self) -> impl Iterator<Item = &PreviewEntry> {
        self.entries
            .iter()
            .filter(|entry| entry.status == PlanStatus::Planned)
    }

    pub fn is_clean(&self) -> bool {
        self.entries.iter().all(|entry| {
            entry.status == PlanStatus::Planned
                && entry.conflicts.is_empty()
                && entry.issue.is_none()
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReferenceKind {
    /// Library index row keyed by the media path.
    LibraryPath,
    /// Artwork path inside an NFO sidecar.
    NfoArtwork,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReferenceUpdate {
    pub kind: ReferenceKind,
    /// NFO file to rewrite; `None` for the library index.
    pub holder: Option<PathBuf>,
    pub from: PathBuf,
    pub to: PathBuf,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MovePlan {
    pub moves: Vec<FileMove>,
    pub references: Vec<ReferenceUpdate>,
    /// Always true: this module never touches the filesystem.
    pub dry_run: bool,
}

impl Default for MovePlan {
    fn default() -> Self {
        Self {
            moves: Vec::new(),
            references: Vec::new(),
            dry_run: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenameItem {
    pub path: PathBuf,
    pub kind: MediaKind,
    pub metadata: LocalMetadata,
    /// Not part of `LocalMetadata`; the caller derives it from a filename or provider.
    pub quality: Option<String>,
    /// Defaults to [`MOVIE_TEMPLATE`] or [`EPISODE_TEMPLATE`] by kind.
    pub template: Option<Template>,
}

impl RenameItem {
    pub fn new(path: PathBuf, kind: MediaKind, metadata: LocalMetadata) -> Self {
        Self {
            path,
            kind,
            metadata,
            quality: None,
            template: None,
        }
    }

    pub fn from_library(item: &LibraryItem) -> Self {
        Self::new(item.path.clone(), item.kind, item.metadata.clone())
    }
}

#[derive(Debug, Clone, Default)]
pub struct RenameOptions {
    /// Every planned source and target must stay under this root.
    pub root: PathBuf,
    /// Caller-supplied snapshot used for collision checks and sidecar discovery.
    pub existing: Vec<PathBuf>,
    pub collision: CollisionPolicy,
}

struct Fields<'a> {
    title: Option<&'a str>,
    show: Option<&'a str>,
    year: Option<u32>,
    season: Option<u32>,
    episode: Option<u32>,
    quality: Option<&'a str>,
    ext: &'a str,
}

fn field<'a>(value: Option<&'a str>, name: &'static str) -> Result<&'a str, RenameError> {
    let value = value
        .map(str::trim)
        .filter(|text| {
            !text.is_empty()
                && text.len() <= MAX_FIELD_BYTES
                && text.chars().all(|ch| !ch.is_control())
                && !text.contains("://")
                && !text.contains('@')
        })
        .ok_or(RenameError::InvalidMetadata(name))?;
    Ok(value)
}

fn number(value: Option<u32>, max: u32, name: &'static str) -> Result<u32, RenameError> {
    value
        .filter(|value| *value > 0 && *value <= max)
        .ok_or(RenameError::InvalidMetadata(name))
}

fn render(template: &Template, item: &RenameItem) -> Result<String, RenameError> {
    let ext = item
        .path
        .extension()
        .and_then(|ext| ext.to_str())
        .filter(|ext| {
            player::is_media(&item.path)
                && ext.len() <= 10
                && ext.bytes().all(|byte| byte.is_ascii_alphanumeric())
        })
        .ok_or(RenameError::InvalidMetadata("extension"))?;
    let ext = ext.to_ascii_lowercase();
    let fields = Fields {
        title: item.metadata.title.as_deref(),
        show: item.metadata.show_title.as_deref(),
        year: item.metadata.year,
        season: item.metadata.season,
        episode: item.metadata.episode,
        quality: item.quality.as_deref(),
        ext: &ext,
    };
    let mut out = String::new();
    for segment in &template.segments {
        match segment {
            Segment::Literal(text) => out.push_str(text),
            Segment::Field(placeholder) => out.push_str(&placeholder.render(&fields)?),
        }
    }
    Ok(out)
}

/// Metadata may contain a separator; escape it before templating so only the
/// template's literal separators create directories.
fn escape_field(raw: &str) -> String {
    raw.chars()
        .map(|ch| match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            ch if ch.is_control() => '_',
            ch => ch,
        })
        .collect()
}

/// Replace Windows-forbidden characters, trim trailing dots/spaces and reject
/// device names. Each component is sanitised independently.
fn sanitize_component(raw: &str) -> Result<String, RenameError> {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => out.push('_'),
            ch if ch.is_control() => out.push('_'),
            ch => out.push(ch),
        }
    }
    let out = out.trim_matches(['.', ' ']).to_owned();
    if out.is_empty() {
        return Err(RenameError::InvalidMetadata("empty path component"));
    }
    if is_reserved(&out) {
        return Err(RenameError::ReservedName);
    }
    Ok(out)
}

fn is_reserved(name: &str) -> bool {
    let base = name
        .split('.')
        .next()
        .unwrap_or_default()
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if matches!(
        base.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let bytes = base.as_bytes();
    bytes.len() == 4
        && (base.starts_with("COM") || base.starts_with("LPT"))
        && (b'1'..=b'9').contains(&bytes[3])
}

fn sanitize_relative(rendered: &str) -> Result<PathBuf, RenameError> {
    let mut parts = Vec::new();
    for piece in rendered.split(['/', '\\']) {
        if piece.is_empty() || piece == "." || piece == ".." {
            return Err(RenameError::UnsafePath);
        }
        parts.push(sanitize_component(piece)?);
    }
    Ok(parts.into_iter().collect())
}

fn too_long(path: &Path) -> bool {
    // shortcut: counts Unicode chars, not UTF-16 code units; upgrade if paths with
    // many non-BMP characters must hit the exact Windows limit.
    path.to_string_lossy().chars().count() > MAX_PATH_CHARS
}

/// Windows ignores trailing dots and spaces in path identity, so fold them in
/// addition to the case/separator normalization `player::path_key` already does.
pub(crate) fn identity_key(path: &Path) -> String {
    let normalized: PathBuf = path
        .components()
        .map(|part| {
            let text = part.as_os_str().to_string_lossy();
            let trimmed = text.trim_end_matches(['.', ' ']);
            std::ffi::OsString::from(if trimmed.is_empty() {
                text.into_owned()
            } else {
                trimmed.to_owned()
            })
        })
        .collect();
    player::path_key(&normalized)
}

pub(crate) fn under_root(root: &Path, path: &Path) -> bool {
    let traversal = |p: &Path| {
        p.components()
            .any(|part| matches!(part, std::path::Component::ParentDir))
    };
    if traversal(root) || traversal(path) {
        return false;
    }
    let root = identity_key(root);
    let path = identity_key(path);
    path == root || path.starts_with(&format!("{root}\0"))
}

fn with_suffix(path: &Path, index: u32) -> PathBuf {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let split = name.rfind('.').filter(|at| *at > 0);
    let (stem, ext) = match split {
        Some(at) => (&name[..at], &name[at..]),
        None => (&*name, ""),
    };
    path.with_file_name(format!("{stem} ({index}){ext}"))
}

struct Planner<'a> {
    options: &'a RenameOptions,
    /// Existing sources plus already-planned targets.
    taken: HashSet<String>,
    /// Media targets only, so a collision can be classified as a duplicate.
    targets: HashSet<String>,
}

impl Planner<'_> {
    fn claim(
        &mut self,
        base: PathBuf,
        media: bool,
    ) -> Result<(PathBuf, Vec<Conflict>), RenameError> {
        let key = identity_key(&base);
        if !self.taken.contains(&key) {
            self.taken.insert(key.clone());
            if media {
                self.targets.insert(key);
            }
            return Ok((base, Vec::new()));
        }
        let mut conflicts = vec![if self.targets.contains(&key) {
            Conflict::DuplicateTarget(base.clone())
        } else {
            Conflict::ExistingFile(base.clone())
        }];
        if self.options.collision == CollisionPolicy::Skip {
            return Ok((base, conflicts));
        }
        for index in 1..=MAX_SUFFIX {
            let variant = with_suffix(&base, index);
            let key = identity_key(&variant);
            if !self.taken.contains(&key) {
                self.taken.insert(key.clone());
                if media {
                    self.targets.insert(key);
                }
                return Ok((variant, conflicts));
            }
        }
        conflicts.push(Conflict::ExistingFile(base));
        Err(RenameError::SuffixExhausted)
    }
}

/// Literal sibling-name matching against the supplied snapshot. No globbing.
fn sidecars(media: &Path, existing: &[PathBuf]) -> Vec<FileMove> {
    let Some(parent) = media.parent() else {
        return Vec::new();
    };
    let parent_key = identity_key(parent);
    let stem = media
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let media_key = identity_key(media);
    let mut found = Vec::new();
    for path in existing {
        if identity_key(path) == media_key
            || path.parent().is_none_or(|p| identity_key(p) != parent_key)
        {
            continue;
        }
        let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let kind = match path
            .extension()
            .and_then(|ext| ext.to_str())
            .map(|ext| ext.to_ascii_lowercase())
            .as_deref()
        {
            Some("nfo") if name_matches(name, &stem, &["movie"]) => MoveKind::Nfo,
            Some("srt" | "vtt" | "ass" | "ssa" | "sub" | "idx")
                if name_matches(name, &stem, &[]) =>
            {
                MoveKind::Subtitle
            }
            Some("jpg" | "jpeg" | "png" | "webp" | "bmp" | "gif")
                if name_matches(
                    name,
                    &stem,
                    &["poster", "fanart", "backdrop", "folder", "cover", "thumb"],
                ) =>
            {
                MoveKind::Artwork
            }
            _ => continue,
        };
        found.push(FileMove {
            from: path.clone(),
            to: PathBuf::new(),
            kind,
        });
    }
    found.sort_by(|a, b| {
        (a.kind as u8, identity_key(&a.from)).cmp(&(b.kind as u8, identity_key(&b.from)))
    });
    found.truncate(MAX_SIDECARS);
    found
}

/// Same stem, stem plus a `.`/`-` suffix (language or role), or a generic name.
fn name_matches(name: &str, stem: &str, generic: &[&str]) -> bool {
    let lower = name.to_lowercase();
    let lower_stem = stem.to_lowercase();
    if lower.starts_with(&lower_stem)
        && lower[lower_stem.len()..]
            .strip_prefix(['.', '-'])
            .is_some_and(|rest| !rest.is_empty())
    {
        return true;
    }
    let file_stem = Path::new(name)
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default()
        .to_lowercase();
    lower_stem == file_stem || generic.contains(&file_stem.as_str())
}

fn sidecar_target(old_media: &Path, new_media: &Path, from: &Path) -> Result<PathBuf, RenameError> {
    let parent = new_media.parent().ok_or(RenameError::UnsafePath)?;
    let old_stem = old_media
        .file_stem()
        .and_then(|stem| stem.to_str())
        .unwrap_or_default();
    let new_stem = new_media
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or(RenameError::InvalidMetadata("target stem"))?;
    let name = from
        .file_name()
        .and_then(|name| name.to_str())
        .ok_or(RenameError::UnsafePath)?;
    let file_name =
        if name.len() >= old_stem.len() && name[..old_stem.len()].eq_ignore_ascii_case(old_stem) {
            format!("{new_stem}{}", &name[old_stem.len()..])
        } else {
            name.to_owned()
        };
    Ok(parent.join(sanitize_component(&file_name)?))
}

fn build(items: &[RenameItem], options: &RenameOptions) -> (PreviewPlan, MovePlan) {
    let mut planner = Planner {
        options,
        taken: options
            .existing
            .iter()
            .chain(items.iter().map(|item| &item.path))
            .map(|path| identity_key(path.as_path()))
            .collect(),
        targets: HashSet::new(),
    };
    let mut preview = PreviewPlan::default();
    let mut moves = MovePlan::default();

    for item in items {
        let mut entry = PreviewEntry {
            old_path: item.path.clone(),
            new_path: None,
            status: PlanStatus::Skipped,
            conflicts: Vec::new(),
            issue: None,
            sidecars: Vec::new(),
        };
        if !under_root(&options.root, &item.path) {
            entry.issue = Some(RenameError::OutsideRoot);
            preview.entries.push(entry);
            continue;
        }
        let template = match &item.template {
            Some(template) => template.clone(),
            None => match Template::default_for(item.kind) {
                Ok(template) => template,
                Err(issue) => {
                    entry.issue = Some(issue);
                    preview.entries.push(entry);
                    continue;
                }
            },
        };
        let rendered = match render(&template, item).and_then(|text| sanitize_relative(&text)) {
            Ok(relative) => options.root.join(relative),
            Err(issue) => {
                entry.issue = Some(issue);
                preview.entries.push(entry);
                continue;
            }
        };
        entry.new_path = Some(rendered.clone());
        if !under_root(&options.root, &rendered) {
            entry.issue = Some(RenameError::OutsideRoot);
            preview.entries.push(entry);
            continue;
        }
        if identity_key(&rendered) == identity_key(&item.path) {
            entry.conflicts.push(Conflict::CaseOnlyChange(rendered));
            preview.entries.push(entry);
            continue;
        }
        let target = match planner.claim(rendered, true) {
            Ok((target, conflicts)) => {
                entry.conflicts.extend(conflicts);
                target
            }
            Err(issue) => {
                entry.issue = Some(issue);
                preview.entries.push(entry);
                continue;
            }
        };
        if too_long(&target) {
            entry.issue = Some(RenameError::TooLong);
            entry.new_path = Some(target);
            preview.entries.push(entry);
            continue;
        }
        entry.new_path = Some(target.clone());
        if options.collision == CollisionPolicy::Skip && !entry.conflicts.is_empty() {
            preview.entries.push(entry);
            continue;
        }
        entry.status = PlanStatus::Planned;
        moves.moves.push(FileMove {
            from: item.path.clone(),
            to: target.clone(),
            kind: MoveKind::Media,
        });
        moves.references.push(ReferenceUpdate {
            kind: ReferenceKind::LibraryPath,
            holder: None,
            from: item.path.clone(),
            to: target.clone(),
        });

        let mut nfo_target = None;
        for sidecar in sidecars(&item.path, &options.existing) {
            let sidecar_from = sidecar.from.clone();
            let destination = match sidecar_target(&item.path, &target, &sidecar_from) {
                Ok(destination) => destination,
                Err(issue) => {
                    entry.issue = Some(issue);
                    continue;
                }
            };
            if too_long(&destination) {
                entry.issue = Some(RenameError::TooLong);
                continue;
            }
            match planner.claim(destination, false) {
                Ok((destination, conflicts)) => {
                    let accepted =
                        options.collision == CollisionPolicy::Suffix || conflicts.is_empty();
                    entry.conflicts.extend(conflicts);
                    if accepted {
                        let file_move = FileMove {
                            from: sidecar_from,
                            to: destination,
                            kind: sidecar.kind,
                        };
                        if file_move.kind == MoveKind::Nfo {
                            nfo_target = Some(file_move.to.clone());
                        }
                        if file_move.kind == MoveKind::Artwork {
                            for art in &item.metadata.artwork {
                                if identity_key(art) == identity_key(&file_move.from) {
                                    moves.references.push(ReferenceUpdate {
                                        kind: ReferenceKind::NfoArtwork,
                                        holder: nfo_target.clone(),
                                        from: art.clone(),
                                        to: file_move.to.clone(),
                                    });
                                }
                            }
                        }
                        entry.sidecars.push(file_move.clone());
                        moves.moves.push(file_move);
                    }
                }
                Err(issue) => entry.issue = Some(issue),
            }
        }
        preview.entries.push(entry);
    }
    (preview, moves)
}

/// Preview one or many items. Sources, targets and conflicts are all derived
/// from the caller's snapshot; no directory is read.
pub fn preview(items: &[RenameItem], options: &RenameOptions) -> PreviewPlan {
    build(items, options).0
}

/// Dry-run move plan derived from the same preview. Sidecar moves and the
/// library/NFO reference rewrites that must accompany them are included.
pub fn move_plan(items: &[RenameItem], options: &RenameOptions) -> MovePlan {
    build(items, options).1
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROOT: &str = r"C:\lib";

    fn root() -> PathBuf {
        PathBuf::from(ROOT)
    }

    fn movie(title: &str, year: u32, quality: &str, name: &str) -> RenameItem {
        RenameItem {
            path: root().join(name),
            kind: MediaKind::Movie,
            metadata: LocalMetadata {
                title: Some(title.into()),
                year: Some(year),
                ..Default::default()
            },
            quality: Some(quality.into()),
            template: None,
        }
    }

    fn episode(title: &str, show: &str, season: u32, number: u32, name: &str) -> RenameItem {
        RenameItem {
            path: root().join(name),
            kind: MediaKind::Episode,
            metadata: LocalMetadata {
                title: Some(title.into()),
                show_title: Some(show.into()),
                season: Some(season),
                episode: Some(number),
                ..Default::default()
            },
            quality: None,
            template: None,
        }
    }

    fn options(collision: CollisionPolicy, existing: &[PathBuf]) -> RenameOptions {
        RenameOptions {
            root: root(),
            existing: existing.to_vec(),
            collision,
        }
    }

    #[test]
    fn movie_template_renders_folder_and_file() {
        let item = movie("Arrival", 2016, "1080p", "arrival.mkv");
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(plan.entries.len(), 1);
        let entry = &plan.entries[0];
        assert_eq!(
            entry.new_path.as_deref(),
            Some(Path::new(
                r"C:\lib\Arrival (2016)\Arrival (2016) - 1080p.mkv"
            ))
        );
        assert_eq!(entry.status, PlanStatus::Planned);
        assert!(plan.is_clean());
        assert!(entry.conflicts.is_empty() && entry.issue.is_none());
    }

    #[test]
    fn episode_template_pads_season_and_episode() {
        let item = episode("The Big Empty", "The Expanse", 1, 2, "S01E02.mkv");
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(
            plan.entries[0].new_path.as_deref(),
            Some(Path::new(
                r"C:\lib\The Expanse\Season 01\S01E02 - The Big Empty.mkv"
            ))
        );
    }

    #[test]
    fn sanitizes_forbidden_characters_without_new_separators() {
        let title = "A/B:C*D?E\"F<G>H|I/J";
        let item = movie(title, 2020, "720p", "raw.mkv");
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        let target = plan.entries[0].new_path.as_ref().unwrap();
        let name = target.file_name().unwrap().to_string_lossy();
        assert_eq!(&*name, "A_B_C_D_E_F_G_H_I_J (2020) - 720p.mkv");
        assert!(!name.contains(['/', '\\', ':', '*', '?', '"', '<', '>', '|']));
        assert_eq!(target.components().count(), root().components().count() + 2);
    }

    #[test]
    fn trims_trailing_dots_and_spaces() {
        let mut item = movie("Movie.  ", 2020, "720p", "raw.mkv");
        item.template = Some(Template::parse("{title}").unwrap());
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(
            plan.entries[0].new_path.as_deref(),
            Some(Path::new(r"C:\lib\Movie"))
        );
    }

    #[test]
    fn rejects_reserved_device_names_including_extensions() {
        for title in ["CON", "nul.txt", "com1", "LPT9", "Aux ", "CONIN$"] {
            let mut item = movie(title, 2020, "720p", "raw.mkv");
            item.template = Some(Template::parse("{title}.{ext}").unwrap());
            let plan = preview(
                std::slice::from_ref(&item),
                &options(CollisionPolicy::Suffix, std::slice::from_ref(&item.path)),
            );
            assert_eq!(
                plan.entries[0].issue,
                Some(RenameError::ReservedName),
                "{title} should be rejected"
            );
            assert_eq!(plan.entries[0].status, PlanStatus::Skipped);
        }
        let mut reserved = movie("CON", 2020, "720p", "raw.mkv");
        reserved.template = Some(Template::parse("{title}.{ext}").unwrap());
        assert!(move_plan(
            std::slice::from_ref(&reserved),
            &options(CollisionPolicy::Skip, &[]),
        )
        .moves
        .is_empty());
    }

    #[test]
    fn preserves_unicode_titles_and_shows() {
        let item = episode("日本語 — Café 😀", "Série", 2, 7, "raw.mkv");
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(
            plan.entries[0].new_path.as_deref(),
            Some(Path::new(
                r"C:\lib\Série\Season 02\S02E07 - 日本語 — Café 😀.mkv"
            ))
        );
    }

    #[test]
    fn case_only_change_is_never_planned() {
        let mut item = movie("arrival (2016)", 2016, "1080p", "Arrival (2016).mkv");
        item.template = Some(Template::parse("{title}.{ext}").unwrap());
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Suffix, std::slice::from_ref(&item.path)),
        );
        assert_eq!(plan.entries[0].status, PlanStatus::Skipped);
        assert_eq!(
            plan.entries[0].conflicts,
            vec![Conflict::CaseOnlyChange(root().join("arrival (2016).mkv"))]
        );
        assert!(move_plan(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Suffix, std::slice::from_ref(&item.path)),
        )
        .moves
        .is_empty());

        let mut trailing = movie("Movie.mkv.", 2016, "1080p", "Movie.mkv");
        trailing.template = Some(Template::parse("{title}").unwrap());
        let plan = preview(
            std::slice::from_ref(&trailing),
            &options(CollisionPolicy::Suffix, &[trailing.path.clone()]),
        );
        assert_eq!(
            plan.entries[0].conflicts,
            vec![Conflict::CaseOnlyChange(root().join("Movie.mkv"))]
        );
    }

    #[test]
    fn duplicate_targets_get_deterministic_suffixes() {
        let items = [
            movie("Arrival", 2016, "1080p", "a.mkv"),
            movie("Arrival", 2016, "1080p", "b.mkv"),
            movie("Arrival", 2016, "1080p", "c.mkv"),
        ];
        let all: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        let plan = preview(&items, &options(CollisionPolicy::Suffix, &all));
        let names: Vec<_> = plan
            .ready()
            .map(|entry| {
                entry
                    .new_path
                    .as_ref()
                    .unwrap()
                    .file_name()
                    .unwrap()
                    .to_string_lossy()
                    .into_owned()
            })
            .collect();
        assert_eq!(
            names,
            [
                "Arrival (2016) - 1080p.mkv",
                "Arrival (2016) - 1080p (1).mkv",
                "Arrival (2016) - 1080p (2).mkv",
            ]
        );
        assert_eq!(
            plan.entries[1].conflicts,
            vec![Conflict::DuplicateTarget(
                root().join("Arrival (2016)\\Arrival (2016) - 1080p.mkv")
            )]
        );
        // A second run over the same input yields the exact same plan.
        assert_eq!(
            plan,
            preview(&items, &options(CollisionPolicy::Suffix, &all))
        );
    }

    #[test]
    fn skip_policy_skips_duplicate_and_existing_targets() {
        let items = [
            movie("Arrival", 2016, "1080p", "a.mkv"),
            movie("Arrival", 2016, "1080p", "b.mkv"),
        ];
        let all: Vec<PathBuf> = items.iter().map(|item| item.path.clone()).collect();
        let plan = preview(&items, &options(CollisionPolicy::Skip, &all));
        assert_eq!(plan.entries[0].status, PlanStatus::Planned);
        assert!(plan.entries[0].conflicts.is_empty());
        assert_eq!(plan.entries[1].status, PlanStatus::Skipped);
        assert_eq!(
            plan.entries[1].conflicts,
            vec![Conflict::DuplicateTarget(
                root().join("Arrival (2016)\\Arrival (2016) - 1080p.mkv")
            )]
        );
    }

    #[test]
    fn existing_file_can_be_suffixed() {
        let item = movie("Arrival", 2016, "1080p", "a.mkv");
        let existing = vec![
            item.path.clone(),
            root().join("Arrival (2016)\\Arrival (2016) - 1080p.mkv"),
            root().join("Arrival (2016)\\Arrival (2016) - 1080p (1).mkv"),
        ];
        let plan = preview(
            &items_single(&item),
            &options(CollisionPolicy::Suffix, &existing),
        );
        assert_eq!(
            plan.entries[0].new_path.as_deref(),
            Some(Path::new(
                r"C:\lib\Arrival (2016)\Arrival (2016) - 1080p (2).mkv"
            ))
        );
        assert!(matches!(
            plan.entries[0].conflicts.as_slice(),
            [Conflict::ExistingFile(_)]
        ));
    }

    fn items_single(item: &RenameItem) -> Vec<RenameItem> {
        vec![item.clone()]
    }

    #[test]
    fn move_plan_carries_sidecars_and_updates_references() {
        let mut item = movie("Arrival", 2016, "1080p", "arrival.mkv");
        let poster = root().join("poster.jpg");
        let explicit = root().join("arrival-poster.jpg");
        item.metadata.artwork = vec![poster.clone(), explicit.clone()];
        let existing = vec![
            item.path.clone(),
            root().join("arrival.nfo"),
            root().join("arrival.eng.srt"),
            poster.clone(),
            explicit.clone(),
            root().join("unrelated.srt"),
        ];
        let plan = move_plan(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, &existing),
        );
        assert!(plan.dry_run);
        let media_to = root().join("Arrival (2016)\\Arrival (2016) - 1080p.mkv");
        let mut destinations: Vec<_> = plan
            .moves
            .iter()
            .map(|file_move| (file_move.kind, file_move.to.clone()))
            .collect();
        destinations.sort_by(|a, b| (a.0 as u8, &a.1).cmp(&(b.0 as u8, &b.1)));
        assert_eq!(
            destinations,
            vec![
                (MoveKind::Media, media_to.clone()),
                (
                    MoveKind::Nfo,
                    root().join("Arrival (2016)\\Arrival (2016) - 1080p.nfo")
                ),
                (
                    MoveKind::Subtitle,
                    root().join("Arrival (2016)\\Arrival (2016) - 1080p.eng.srt")
                ),
                (
                    MoveKind::Artwork,
                    root().join("Arrival (2016)\\Arrival (2016) - 1080p-poster.jpg")
                ),
                (MoveKind::Artwork, root().join("Arrival (2016)\\poster.jpg")),
            ]
        );
        assert!(plan
            .moves
            .iter()
            .all(|file_move| file_move.from != file_move.to));
        assert!(plan.references.iter().any(|update| {
            update.kind == ReferenceKind::LibraryPath
                && update.from == item.path
                && update.to == media_to
                && update.holder.is_none()
        }));
        for art in [&poster, &explicit] {
            assert!(plan.references.iter().any(|update| {
                update.kind == ReferenceKind::NfoArtwork
                    && update.from == *art
                    && update.holder
                        == Some(root().join("Arrival (2016)\\Arrival (2016) - 1080p.nfo"))
            }));
        }
    }

    #[test]
    fn reports_overlong_targets() {
        let item = movie(&"x".repeat(230), 2020, "2160p", "raw.mkv");
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(plan.entries[0].issue, Some(RenameError::TooLong));
        assert_eq!(plan.entries[0].status, PlanStatus::Skipped);
        assert!(move_plan(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        )
        .moves
        .is_empty());
    }

    #[test]
    fn reports_invalid_metadata() {
        let mut item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.metadata.title = None;
        let check = |item: &RenameItem, expected: RenameError| {
            let plan = preview(
                std::slice::from_ref(item),
                &options(CollisionPolicy::Skip, &[]),
            );
            assert_eq!(plan.entries[0].issue, Some(expected));
            assert_eq!(plan.entries[0].status, PlanStatus::Skipped);
        };
        check(&item, RenameError::InvalidMetadata("title"));
        item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.metadata.year = None;
        check(&item, RenameError::InvalidMetadata("year"));
        item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.quality = None;
        check(&item, RenameError::InvalidMetadata("quality"));
        item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.metadata.title = Some("bad\u{1}title".into());
        check(&item, RenameError::InvalidMetadata("title"));
        item = episode("Title", "Show", 0, 2, "raw.mkv");
        check(&item, RenameError::InvalidMetadata("season"));
        item = episode("Title", "Show", 1, 10_000, "raw.mkv");
        check(&item, RenameError::InvalidMetadata("episode"));
        item = episode("Title", "Show", 1, 2, "raw.mkv");
        item.metadata.show_title = None;
        check(&item, RenameError::InvalidMetadata("show_title"));
        item = movie("Arrival", 2016, "1080p", "raw.txt");
        check(&item, RenameError::InvalidMetadata("extension"));
        item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.kind = MediaKind::Other;
        check(&item, RenameError::InvalidMetadata("kind"));
    }

    #[test]
    fn guards_paths_outside_root_and_unsafe_templates() {
        let mut item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.path = PathBuf::from(r"D:\other\raw.mkv");
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(plan.entries[0].issue, Some(RenameError::OutsideRoot));
        assert!(plan.entries[0].new_path.is_none());

        item = movie("Arrival", 2016, "1080p", "raw.mkv");
        item.metadata.show_title = Some("Show".into());
        item.template = Some(Template::parse("{show}/../{title}.{ext}").unwrap());
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, std::slice::from_ref(&item.path)),
        );
        assert_eq!(plan.entries[0].issue, Some(RenameError::UnsafePath));

        let plan = preview(
            std::slice::from_ref(&item),
            &RenameOptions {
                root: root().join(".."),
                existing: Vec::new(),
                collision: CollisionPolicy::Skip,
            },
        );
        assert_eq!(plan.entries[0].issue, Some(RenameError::OutsideRoot));
    }

    #[test]
    fn templates_reject_wildcards_and_unknown_placeholders() {
        for text in [
            "{title}*{quality}.{ext}",
            "{title}?{ext}",
            "{title} [1080p].{ext}",
            "{director}.{ext}",
            "{title:%02}.{ext}",
            "{title",
            "title}",
            "",
        ] {
            assert!(Template::parse(text).is_err(), "{text} should be rejected");
        }
        assert_eq!(
            Template::parse(MOVIE_TEMPLATE).unwrap(),
            Template::parse(MOVIE_TEMPLATE).unwrap()
        );
    }

    #[test]
    fn sidecar_matching_is_literal_not_a_glob() {
        let item = movie("Arrival", 2016, "1080p", "arrival.mkv");
        let existing = vec![
            item.path.clone(),
            root().join("arrival.srt"),
            root().join("arrivalX.srt"),
            root().join("arrivals.srt"),
        ];
        let plan = preview(
            std::slice::from_ref(&item),
            &options(CollisionPolicy::Skip, &existing),
        );
        assert_eq!(plan.entries[0].sidecars.len(), 1);
        assert_eq!(plan.entries[0].sidecars[0].from, root().join("arrival.srt"));
    }

    #[test]
    fn from_library_copies_local_metadata() {
        let mut item = movie("Arrival", 2016, "1080p", "arrival.mkv");
        item.quality = None;
        let library = LibraryItem {
            path: item.path.clone(),
            kind: item.kind,
            metadata: item.metadata.clone(),
            metadata_issue: None,
            sidecars: Default::default(),
        };
        assert_eq!(RenameItem::from_library(&library), item);
    }
}
