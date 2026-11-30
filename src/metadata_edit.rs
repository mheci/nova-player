//! UI-free metadata editing model.
//!
//! The model owns an editable snapshot of one library item plus per-field
//! history, conflict state and an NFO write plan. It never touches GPUI, the
//! database, the filesystem or the network: the caller supplies timestamps,
//! external revisions, provider data and the writer that performs I/O. Watch
//! state stays in `library_db::WatchState` and is deliberately not editable
//! here.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use crate::library::LocalMetadata;
use crate::match_model::ProviderId;

/// Earliest year accepted by the editor (the first film year in common use).
pub const MIN_YEAR: u32 = 1888;
/// Latest year accepted by the editor.
pub const MAX_YEAR: u32 = 2100;
/// Longest accepted runtime, in seconds (24 hours).
pub const MAX_RUNTIME_SECS: i64 = 24 * 60 * 60;
/// Highest accepted rating on the 0..=10 scale.
pub const MAX_RATING: f32 = 10.0;

pub const MAX_TITLE_BYTES: usize = 256;
pub const MAX_OVERVIEW_BYTES: usize = 8192;
pub const MAX_TAGLINE_BYTES: usize = 512;
pub const MAX_GENRES: usize = 16;
pub const MAX_STUDIOS: usize = 8;
pub const MAX_LIST_ITEM_BYTES: usize = 64;
pub const MAX_PROVIDER_IDS: usize = 8;
pub const MAX_ARTWORK_BYTES: usize = 256;
pub const MAX_ARTWORK_SELECTIONS: usize = 16;

/// Edits to the same field inside this window become one undo step.
pub const COALESCE_WINDOW_MS: u64 = 750;
/// Upper bound on undo steps (redo is bounded by the same value).
pub const MAX_HISTORY: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Field {
    Title,
    OriginalTitle,
    SortTitle,
    Year,
    Overview,
    Tagline,
    Genres,
    Studios,
    RuntimeSecs,
    Rating,
    Premiered,
    ProviderIds,
    Artwork,
}

impl Field {
    pub const ALL: [Self; 13] = [
        Self::Title,
        Self::OriginalTitle,
        Self::SortTitle,
        Self::Year,
        Self::Overview,
        Self::Tagline,
        Self::Genres,
        Self::Studios,
        Self::RuntimeSecs,
        Self::Rating,
        Self::Premiered,
        Self::ProviderIds,
        Self::Artwork,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::OriginalTitle => "original_title",
            Self::SortTitle => "sort_title",
            Self::Year => "year",
            Self::Overview => "overview",
            Self::Tagline => "tagline",
            Self::Genres => "genres",
            Self::Studios => "studios",
            Self::RuntimeSecs => "runtime_secs",
            Self::Rating => "rating",
            Self::Premiered => "premiered",
            Self::ProviderIds => "provider_ids",
            Self::Artwork => "artwork",
        }
    }
}

impl fmt::Display for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum ArtworkKind {
    Poster,
    Fanart,
    Thumb,
}

impl ArtworkKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Poster => "poster",
            Self::Fanart => "fanart",
            Self::Thumb => "thumb",
        }
    }
}

impl fmt::Display for ArtworkKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A relative, URL-safe artwork reference. Absolute paths, URLs, credentials,
/// traversal segments and whitespace are rejected so a reference can be
/// appended to an artwork base URL without escaping it.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ArtworkRef {
    pub kind: ArtworkKind,
    pub reference: String,
}

impl ArtworkRef {
    pub fn new(kind: ArtworkKind, reference: impl Into<String>) -> Result<Self, EditError> {
        let reference = reference.into().trim().to_owned();
        if reference.is_empty()
            || reference.len() > MAX_ARTWORK_BYTES
            || reference.split('/').any(|part| {
                part.is_empty()
                    || part == "."
                    || part == ".."
                    || !part.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'-')
                    })
            })
        {
            return Err(EditError::Invalid(
                Field::Artwork,
                "unsafe artwork reference",
            ));
        }
        Ok(Self { kind, reference })
    }
}

impl fmt::Display for ArtworkRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.kind, self.reference)
    }
}

/// The editable fields of one item. Provider refreshes and conflict resolution
/// build plain snapshots of this type; setters on [`MetadataEditModel`] are the
/// only validated path from UI text into the model.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct EditableMetadata {
    pub title: Option<String>,
    pub original_title: Option<String>,
    pub sort_title: Option<String>,
    pub year: Option<u32>,
    pub overview: Option<String>,
    pub tagline: Option<String>,
    pub genres: Vec<String>,
    pub studios: Vec<String>,
    pub runtime_secs: Option<u64>,
    pub rating: Option<f32>,
    pub premiered: Option<String>,
    pub provider_ids: Vec<ProviderId>,
    pub artwork: Vec<ArtworkRef>,
}

impl EditableMetadata {
    /// Best-effort conversion from local metadata. Unsafe or oversized values
    /// are dropped rather than failing the whole item.
    pub fn from_local(local: &LocalMetadata) -> Self {
        let artwork = local
            .artwork
            .iter()
            .filter_map(|path| {
                let name = path.to_str()?;
                let kind = guess_artwork_kind(name);
                ArtworkRef::new(kind, name).ok()
            })
            .collect();
        Self {
            title: local
                .title
                .as_deref()
                .and_then(|v| clean_text(v, MAX_TITLE_BYTES)),
            original_title: None,
            sort_title: None,
            year: local.year.filter(|year| valid_year(*year)),
            overview: local
                .plot
                .as_deref()
                .and_then(|v| clean_text(v, MAX_OVERVIEW_BYTES)),
            tagline: None,
            genres: clean_list(&local.genres, MAX_GENRES),
            studios: Vec::new(),
            runtime_secs: local
                .runtime_secs
                .filter(|secs| *secs <= MAX_RUNTIME_SECS as u64),
            rating: None,
            premiered: None,
            provider_ids: local
                .provider_ids
                .iter()
                .filter_map(|(provider, id)| ProviderId::parse(provider, id))
                .collect(),
            artwork,
        }
    }

    pub fn value(&self, field: Field) -> FieldValue {
        match field {
            Field::Title => FieldValue::Text(self.title.clone()),
            Field::OriginalTitle => FieldValue::Text(self.original_title.clone()),
            Field::SortTitle => FieldValue::Text(self.sort_title.clone()),
            Field::Year => FieldValue::Number(self.year),
            Field::Overview => FieldValue::Text(self.overview.clone()),
            Field::Tagline => FieldValue::Text(self.tagline.clone()),
            Field::Genres => FieldValue::List(self.genres.clone()),
            Field::Studios => FieldValue::List(self.studios.clone()),
            Field::RuntimeSecs => FieldValue::Seconds(self.runtime_secs),
            Field::Rating => FieldValue::Rating(self.rating),
            Field::Premiered => FieldValue::Text(self.premiered.clone()),
            Field::ProviderIds => FieldValue::Ids(self.provider_ids.clone()),
            Field::Artwork => FieldValue::Artwork(self.artwork.clone()),
        }
    }

    fn set_value(&mut self, field: Field, value: FieldValue) {
        match (field, value) {
            (Field::Title, FieldValue::Text(v)) => self.title = v,
            (Field::OriginalTitle, FieldValue::Text(v)) => self.original_title = v,
            (Field::SortTitle, FieldValue::Text(v)) => self.sort_title = v,
            (Field::Year, FieldValue::Number(v)) => self.year = v,
            (Field::Overview, FieldValue::Text(v)) => self.overview = v,
            (Field::Tagline, FieldValue::Text(v)) => self.tagline = v,
            (Field::Genres, FieldValue::List(v)) => self.genres = v,
            (Field::Studios, FieldValue::List(v)) => self.studios = v,
            (Field::RuntimeSecs, FieldValue::Seconds(v)) => self.runtime_secs = v,
            (Field::Rating, FieldValue::Rating(v)) => self.rating = v,
            (Field::Premiered, FieldValue::Text(v)) => self.premiered = v,
            (Field::ProviderIds, FieldValue::Ids(v)) => self.provider_ids = v,
            (Field::Artwork, FieldValue::Artwork(v)) => self.artwork = v,
            _ => {}
        }
    }
}

/// Typed value of one field, used by diffs, history and conflict resolution.
#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    Text(Option<String>),
    Number(Option<u32>),
    Seconds(Option<u64>),
    Rating(Option<f32>),
    List(Vec<String>),
    Ids(Vec<ProviderId>),
    Artwork(Vec<ArtworkRef>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDiff {
    pub field: Field,
    pub original: FieldValue,
    pub current: FieldValue,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditError {
    Invalid(Field, &'static str),
    NoPendingConflict,
    ConflictPending,
}

impl fmt::Display for EditError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(field, reason) => write!(f, "{field}: {reason}"),
            Self::NoPendingConflict => f.write_str("no conflict is waiting for resolution"),
            Self::ConflictPending => f.write_str("resolve the pending conflict before applying"),
        }
    }
}

impl std::error::Error for EditError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Conflict {
    /// Revision the editor was loaded at.
    pub base_revision: u64,
    /// Revision reported by the external DB/NFO change.
    pub external_revision: u64,
    /// Fields whose values differ between the current edit and the newcomer.
    pub fields: Vec<Field>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConflictChoice {
    KeepMine,
    KeepTheirs,
    Merge,
}

#[derive(Debug, Clone)]
struct PendingConflict {
    theirs: EditableMetadata,
    revision: u64,
    fields: Vec<Field>,
}

#[derive(Debug, Clone, PartialEq)]
struct Edit {
    field: Field,
    before: FieldValue,
    after: FieldValue,
    at_ms: u64,
}

/// One item's edit session. `revision` and `now_ms` are supplied by the caller;
/// the model has no clock and performs no I/O.
#[derive(Debug)]
pub struct MetadataEditModel {
    revision: u64,
    provider_revision: u64,
    base: LocalMetadata,
    original: EditableMetadata,
    current: EditableMetadata,
    manual: BTreeSet<Field>,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    pending: Option<PendingConflict>,
}

impl MetadataEditModel {
    pub fn new(base: LocalMetadata, revision: u64) -> Self {
        let original = EditableMetadata::from_local(&base);
        Self {
            revision,
            provider_revision: 0,
            base,
            original: original.clone(),
            current: original,
            manual: BTreeSet::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            pending: None,
        }
    }

    pub fn current(&self) -> &EditableMetadata {
        &self.current
    }

    pub fn original(&self) -> &EditableMetadata {
        &self.original
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    pub fn manual_fields(&self) -> &BTreeSet<Field> {
        &self.manual
    }

    pub fn undo_depth(&self) -> usize {
        self.undo.len()
    }

    pub fn redo_depth(&self) -> usize {
        self.redo.len()
    }

    pub fn pending_conflict(&self) -> Option<Conflict> {
        self.pending.as_ref().map(|pending| Conflict {
            base_revision: self.revision,
            external_revision: pending.revision,
            fields: pending.fields.clone(),
        })
    }

    pub fn is_dirty(&self) -> bool {
        self.current != self.original
    }

    pub fn diff(&self) -> Vec<FieldDiff> {
        Field::ALL
            .iter()
            .filter_map(|&field| {
                let original = self.original.value(field);
                let current = self.current.value(field);
                (original != current).then_some(FieldDiff {
                    field,
                    original,
                    current,
                })
            })
            .collect()
    }

    pub fn set_title(&mut self, value: Option<&str>, now_ms: u64) -> Result<(), EditError> {
        self.set_text(Field::Title, value, MAX_TITLE_BYTES, now_ms)
    }

    pub fn set_original_title(
        &mut self,
        value: Option<&str>,
        now_ms: u64,
    ) -> Result<(), EditError> {
        self.set_text(Field::OriginalTitle, value, MAX_TITLE_BYTES, now_ms)
    }

    pub fn set_sort_title(&mut self, value: Option<&str>, now_ms: u64) -> Result<(), EditError> {
        self.set_text(Field::SortTitle, value, MAX_TITLE_BYTES, now_ms)
    }

    pub fn set_overview(&mut self, value: Option<&str>, now_ms: u64) -> Result<(), EditError> {
        self.set_text(Field::Overview, value, MAX_OVERVIEW_BYTES, now_ms)
    }

    pub fn set_tagline(&mut self, value: Option<&str>, now_ms: u64) -> Result<(), EditError> {
        self.set_text(Field::Tagline, value, MAX_TAGLINE_BYTES, now_ms)
    }

    fn set_text(
        &mut self,
        field: Field,
        value: Option<&str>,
        max: usize,
        now_ms: u64,
    ) -> Result<(), EditError> {
        let value = match value {
            Some(text) if !text.trim().is_empty() => {
                Some(clean_text(text, max).ok_or(EditError::Invalid(field, "unsafe text"))?)
            }
            _ => None,
        };
        self.record(field, FieldValue::Text(value), now_ms);
        Ok(())
    }

    pub fn set_year(&mut self, year: Option<u32>, now_ms: u64) -> Result<(), EditError> {
        if year.is_some_and(|year| !valid_year(year)) {
            return Err(EditError::Invalid(Field::Year, "year out of range"));
        }
        self.record(Field::Year, FieldValue::Number(year), now_ms);
        Ok(())
    }

    /// `value` is signed so negative input is rejected instead of wrapping.
    pub fn set_runtime(&mut self, value: Option<i64>, now_ms: u64) -> Result<(), EditError> {
        if let Some(secs) = value {
            if !(0..=MAX_RUNTIME_SECS).contains(&secs) {
                return Err(EditError::Invalid(
                    Field::RuntimeSecs,
                    "runtime out of range",
                ));
            }
        }
        self.record(
            Field::RuntimeSecs,
            FieldValue::Seconds(value.map(|secs| secs as u64)),
            now_ms,
        );
        Ok(())
    }

    pub fn set_rating(&mut self, value: Option<f32>, now_ms: u64) -> Result<(), EditError> {
        if value.is_some_and(|rating| !rating.is_finite() || !(0.0..=MAX_RATING).contains(&rating))
        {
            return Err(EditError::Invalid(Field::Rating, "rating out of range"));
        }
        self.record(Field::Rating, FieldValue::Rating(value), now_ms);
        Ok(())
    }

    pub fn set_premiered(&mut self, value: Option<&str>, now_ms: u64) -> Result<(), EditError> {
        let value = match value {
            Some(date) if !date.trim().is_empty() => {
                let date = clean_text(date, 10)
                    .ok_or(EditError::Invalid(Field::Premiered, "unsafe premiere date"))?;
                if !valid_date(&date) {
                    return Err(EditError::Invalid(Field::Premiered, "expected YYYY-MM-DD"));
                }
                Some(date)
            }
            _ => None,
        };
        self.record(Field::Premiered, FieldValue::Text(value), now_ms);
        Ok(())
    }

    pub fn set_genres(&mut self, values: Vec<String>, now_ms: u64) -> Result<(), EditError> {
        self.set_list(Field::Genres, values, MAX_GENRES, now_ms)
    }

    pub fn set_studios(&mut self, values: Vec<String>, now_ms: u64) -> Result<(), EditError> {
        self.set_list(Field::Studios, values, MAX_STUDIOS, now_ms)
    }

    fn set_list(
        &mut self,
        field: Field,
        values: Vec<String>,
        limit: usize,
        now_ms: u64,
    ) -> Result<(), EditError> {
        if values.len() > limit {
            return Err(EditError::Invalid(field, "too many values"));
        }
        let mut cleaned = Vec::with_capacity(values.len());
        for value in values {
            if value.len() > MAX_LIST_ITEM_BYTES {
                return Err(EditError::Invalid(field, "value too long"));
            }
            let value = clean_text(&value, MAX_LIST_ITEM_BYTES)
                .ok_or(EditError::Invalid(field, "unsafe or empty value"))?;
            if !cleaned.contains(&value) {
                cleaned.push(value);
            }
        }
        self.record(field, FieldValue::List(cleaned), now_ms);
        Ok(())
    }

    pub fn set_provider_ids(&mut self, ids: Vec<ProviderId>, now_ms: u64) -> Result<(), EditError> {
        if ids.len() > MAX_PROVIDER_IDS {
            return Err(EditError::Invalid(
                Field::ProviderIds,
                "too many provider IDs",
            ));
        }
        let mut unique = Vec::with_capacity(ids.len());
        for id in ids {
            if !unique.contains(&id) {
                unique.push(id);
            }
        }
        self.record(Field::ProviderIds, FieldValue::Ids(unique), now_ms);
        Ok(())
    }

    pub fn set_artwork(&mut self, artwork: Vec<ArtworkRef>, now_ms: u64) -> Result<(), EditError> {
        if artwork.len() > MAX_ARTWORK_SELECTIONS {
            return Err(EditError::Invalid(Field::Artwork, "too many selections"));
        }
        self.record(Field::Artwork, FieldValue::Artwork(artwork), now_ms);
        Ok(())
    }

    /// Replace the selection for one kind; `None` clears that kind.
    pub fn select_artwork(
        &mut self,
        kind: ArtworkKind,
        reference: Option<&str>,
        now_ms: u64,
    ) -> Result<(), EditError> {
        let mut artwork: Vec<ArtworkRef> = self
            .current
            .artwork
            .iter()
            .filter(|item| item.kind != kind)
            .cloned()
            .collect();
        if let Some(reference) = reference {
            if !reference.trim().is_empty() {
                artwork.push(ArtworkRef::new(kind, reference)?);
            }
        }
        self.set_artwork(artwork, now_ms)
    }

    /// Restore one field to the value loaded at construction/last apply.
    pub fn revert(&mut self, field: Field, now_ms: u64) -> bool {
        let after = self.original.value(field);
        let changed = after != self.current.value(field);
        self.record(field, after, now_ms);
        changed
    }

    pub fn revert_all(&mut self, now_ms: u64) {
        for &field in &Field::ALL {
            self.revert(field, now_ms);
        }
    }

    pub fn undo(&mut self) -> bool {
        let Some(edit) = self.undo.pop() else {
            return false;
        };
        self.current.set_value(edit.field, edit.before.clone());
        self.redo.push(edit);
        self.sync_manual(self.redo.last().map(|edit| edit.field));
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(edit) = self.redo.pop() else {
            return false;
        };
        let field = edit.field;
        self.current.set_value(field, edit.after.clone());
        self.undo.push(edit);
        self.sync_manual(Some(field));
        true
    }

    /// Provider values fill gaps only; a field in `manual` is never replaced.
    /// A stale provider revision is ignored, and a waiting conflict must be
    /// resolved first.
    pub fn refresh_from_provider(&mut self, provider: EditableMetadata, provider_revision: u64) {
        if self.pending.is_some() || provider_revision <= self.provider_revision {
            return;
        }
        self.provider_revision = provider_revision;
        for &field in &Field::ALL {
            if self.manual.contains(&field) {
                continue;
            }
            let value = provider.value(field);
            self.current.set_value(field, value);
        }
    }

    /// Observe an external DB/NFO change. A newer revision on a clean model is
    /// adopted silently; on a dirty model it is surfaced as a conflict and the
    /// caller picks keep-mine, keep-theirs or merge.
    pub fn observe_external(
        &mut self,
        external: EditableMetadata,
        revision: u64,
    ) -> Option<Conflict> {
        if revision <= self.revision {
            return None;
        }
        if let Some(pending) = self.pending.as_mut() {
            if revision <= pending.revision {
                return None;
            }
        }
        let fields: Vec<Field> = Field::ALL
            .iter()
            .copied()
            .filter(|&field| external.value(field) != self.current.value(field))
            .collect();

        if !self.is_dirty() {
            self.base = merge_into(&self.base, &external);
            self.original = external;
            self.current = self.original.clone();
            self.revision = revision;
            self.manual.clear();
            self.pending = None;
            return None;
        }

        self.pending = Some(PendingConflict {
            theirs: external,
            revision,
            fields: fields.clone(),
        });
        Some(Conflict {
            base_revision: self.revision,
            external_revision: revision,
            fields,
        })
    }

    pub fn resolve_conflict(
        &mut self,
        choice: ConflictChoice,
        now_ms: u64,
    ) -> Result<(), EditError> {
        let Some(pending) = self.pending.take() else {
            return Err(EditError::NoPendingConflict);
        };
        let target = match choice {
            ConflictChoice::KeepMine => self.current.clone(),
            ConflictChoice::KeepTheirs => pending.theirs.clone(),
            ConflictChoice::Merge => {
                let mut merged = self.current.clone();
                for &field in &Field::ALL {
                    if !self.manual.contains(&field) {
                        merged.set_value(field, pending.theirs.value(field));
                    }
                }
                merged
            }
        };
        for &field in &Field::ALL {
            let value = target.value(field);
            if value != self.current.value(field) {
                self.record(field, value, now_ms);
            }
        }
        // Apply the policy after recording: a record can re-mark its field as
        // manual, which must not survive a keep-theirs decision.
        if choice == ConflictChoice::KeepMine {
            for &field in &pending.fields {
                if target.value(field) != pending.theirs.value(field) {
                    self.manual.insert(field);
                }
            }
        } else if choice == ConflictChoice::KeepTheirs {
            for &field in &pending.fields {
                self.manual.remove(&field);
            }
        }
        self.base = merge_into(&self.base, &pending.theirs);
        self.original = pending.theirs;
        self.revision = pending.revision;
        Ok(())
    }

    /// Merge the edit into a new `LocalMetadata` snapshot and make it the new
    /// baseline. No database or NFO write happens here.
    pub fn apply(&mut self, revision: u64) -> Result<LocalMetadata, EditError> {
        if self.pending.is_some() {
            return Err(EditError::ConflictPending);
        }
        let applied = merge_into(&self.base, &self.current);
        self.base = applied.clone();
        self.original = self.current.clone();
        self.revision = revision;
        Ok(applied)
    }

    /// Sanitized, bounded description of the NFO fields to write. The caller
    /// owns escaping and file I/O.
    pub fn nfo_plan(&self) -> NfoWritePlan {
        let mut plan = NfoWritePlan::default();
        let mut field = |name: &'static str, value: Option<&str>, max: usize| {
            if let Some(value) = value.and_then(|value| clean_text(value, max)) {
                plan.fields.push(NfoField { name, value });
            }
        };
        field("title", self.current.title.as_deref(), MAX_TITLE_BYTES);
        field(
            "originaltitle",
            self.current.original_title.as_deref(),
            MAX_TITLE_BYTES,
        );
        field(
            "sorttitle",
            self.current.sort_title.as_deref(),
            MAX_TITLE_BYTES,
        );
        field(
            "showtitle",
            self.base.show_title.as_deref(),
            MAX_TITLE_BYTES,
        );
        field("plot", self.current.overview.as_deref(), MAX_OVERVIEW_BYTES);
        field(
            "tagline",
            self.current.tagline.as_deref(),
            MAX_TAGLINE_BYTES,
        );
        field(
            "premiered",
            self.current.premiered.as_deref(),
            "9999-99-99".len(),
        );
        if let Some(year) = self.current.year.filter(|year| valid_year(*year)) {
            plan.fields.push(NfoField {
                name: "year",
                value: year.to_string(),
            });
        }
        for (name, values) in [
            ("genre", &self.current.genres),
            ("studio", &self.current.studios),
        ] {
            for value in values {
                if let Some(value) = clean_text(value, MAX_LIST_ITEM_BYTES) {
                    plan.fields.push(NfoField { name, value });
                }
            }
        }
        if let Some(secs) = self.current.runtime_secs {
            if secs <= MAX_RUNTIME_SECS as u64 {
                plan.fields.push(NfoField {
                    name: "runtime",
                    value: secs.div_ceil(60).to_string(),
                });
            }
        }
        if let Some(rating) = self.current.rating {
            if rating.is_finite() && (0.0..=MAX_RATING).contains(&rating) {
                plan.fields.push(NfoField {
                    name: "rating",
                    value: format!("{rating:.1}"),
                });
            }
        }
        if let Some(season) = self.base.season {
            plan.fields.push(NfoField {
                name: "season",
                value: season.to_string(),
            });
        }
        if let Some(episode) = self.base.episode {
            plan.fields.push(NfoField {
                name: "episode",
                value: episode.to_string(),
            });
        }
        plan.artwork = self
            .current
            .artwork
            .iter()
            .filter_map(|item| ArtworkRef::new(item.kind, &item.reference).ok())
            .map(|item| NfoArtwork {
                kind: item.kind,
                reference: item.reference,
            })
            .collect();
        plan.provider_ids = self.current.provider_ids.clone();
        plan
    }

    /// Hand the plan to a caller-supplied writer; the model performs no I/O.
    pub fn write_nfo(&self, writer: &mut impl NfoWriter) -> Result<(), String> {
        writer.write(&self.nfo_plan())
    }

    fn record(&mut self, field: Field, after: FieldValue, now_ms: u64) {
        let before = self.current.value(field);
        if before == after {
            return;
        }
        if let Some(last) = self.undo.last_mut() {
            if last.field == field
                && now_ms >= last.at_ms
                && now_ms.saturating_sub(last.at_ms) <= COALESCE_WINDOW_MS
            {
                last.after = after.clone();
                last.at_ms = now_ms;
                self.current.set_value(field, after);
                self.sync_manual(Some(field));
                return;
            }
        }
        if self.undo.len() == MAX_HISTORY {
            self.undo.remove(0);
        }
        self.undo.push(Edit {
            field,
            before,
            after: after.clone(),
            at_ms: now_ms,
        });
        self.redo.clear();
        self.current.set_value(field, after);
        self.sync_manual(Some(field));
    }

    fn sync_manual(&mut self, field: Option<Field>) {
        let Some(field) = field else {
            return;
        };
        let has_edit = self
            .undo
            .iter()
            .chain(self.redo.iter())
            .any(|edit| edit.field == field);
        if has_edit {
            self.manual.insert(field);
        } else {
            self.manual.remove(&field);
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NfoField {
    pub name: &'static str,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NfoArtwork {
    pub kind: ArtworkKind,
    pub reference: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct NfoWritePlan {
    pub fields: Vec<NfoField>,
    pub artwork: Vec<NfoArtwork>,
    pub provider_ids: Vec<ProviderId>,
}

/// Implemented by the caller (typically the library worker) to serialise and
/// persist a plan. The model never opens a file or a socket.
pub trait NfoWriter {
    fn write(&mut self, plan: &NfoWritePlan) -> Result<(), String>;
}

fn valid_year(year: u32) -> bool {
    (MIN_YEAR..=MAX_YEAR).contains(&year)
}

fn valid_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.len() != 10 || bytes[4] != b'-' || bytes[7] != b'-' {
        return false;
    }
    let number = |start: usize, end: usize| -> Option<u32> {
        std::str::from_utf8(&bytes[start..end])
            .ok()?
            .parse::<u32>()
            .ok()
    };
    let (Some(year), Some(month), Some(day)) = (number(0, 4), number(5, 7), number(8, 10)) else {
        return false;
    };
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if leap => 29,
        2 => 28,
        _ => return false,
    };
    valid_year(year) && (1..=days).contains(&day)
}

/// Convert control characters to spaces, collapse whitespace, bound by UTF-8
/// bytes and reject URL/credential-looking text. Errors never echo input.
fn clean_text(value: &str, max: usize) -> Option<String> {
    let mut bounded = String::with_capacity(value.len().min(max));
    for ch in value.chars() {
        let ch = if ch.is_control() { ' ' } else { ch };
        if bounded.len().saturating_add(ch.len_utf8()) > max {
            break;
        }
        bounded.push(ch);
    }
    let text = bounded.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() {
        return None;
    }
    let lower = text.to_ascii_lowercase();
    if text.contains("://")
        || text.contains('@')
        || text.contains('<')
        || text.contains('>')
        || lower.contains("api_key")
        || lower.contains("apikey=")
        || lower.contains("token=")
        || lower.contains("secret=")
    {
        return None;
    }
    Some(text)
}

fn clean_list(values: &[String], limit: usize) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        if out.len() == limit {
            break;
        }
        if let Some(value) = clean_text(value, MAX_LIST_ITEM_BYTES) {
            if !out.contains(&value) {
                out.push(value);
            }
        }
    }
    out
}

// shortcut: library.rs stores artwork as a flat Vec<PathBuf> with no kind, so
// the kind is inferred from the filename; upgrade when NFO parsing keeps it.
fn guess_artwork_kind(name: &str) -> ArtworkKind {
    let lower = name.to_ascii_lowercase();
    if lower.contains("fanart") || lower.contains("backdrop") {
        ArtworkKind::Fanart
    } else if lower.contains("poster") {
        ArtworkKind::Poster
    } else {
        ArtworkKind::Thumb
    }
}

// shortcut: sort/original title, studios, tagline, rating and premiered have no
// LocalMetadata slot yet; they reach storage only through the NFO write plan.
fn merge_into(base: &LocalMetadata, edit: &EditableMetadata) -> LocalMetadata {
    let mut merged = base.clone();
    merged.title = edit.title.clone();
    merged.year = edit.year;
    merged.plot = edit.overview.clone();
    merged.genres = edit.genres.clone();
    merged.runtime_secs = edit.runtime_secs;
    merged.provider_ids = edit
        .provider_ids
        .iter()
        .map(|id| (id.provider.as_str().to_owned(), id.id.clone()))
        .collect();
    merged.artwork = edit
        .artwork
        .iter()
        .map(|item| PathBuf::from(&item.reference))
        .collect();
    merged
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::match_model::Provider;

    fn base() -> LocalMetadata {
        LocalMetadata {
            title: Some("Arrival".into()),
            show_title: None,
            year: Some(2016),
            season: None,
            episode: None,
            plot: Some("Original plot".into()),
            genres: vec!["Drama".into(), "Sci-Fi".into()],
            runtime_secs: Some(6_000),
            artwork: vec![PathBuf::from("poster.jpg")],
            provider_ids: vec![("tmdb".into(), "329865".into())],
        }
    }

    #[derive(Debug, Default)]
    struct CollectingWriter {
        plans: Vec<NfoWritePlan>,
    }

    impl NfoWriter for CollectingWriter {
        fn write(&mut self, plan: &NfoWritePlan) -> Result<(), String> {
            self.plans.push(plan.clone());
            Ok(())
        }
    }

    #[test]
    fn validation_rejects_bad_numbers_lists_and_unsafe_text() {
        let mut model = MetadataEditModel::new(base(), 1);
        assert!(matches!(
            model.set_year(Some(1800), 0),
            Err(EditError::Invalid(Field::Year, _))
        ));
        assert!(matches!(
            model.set_year(Some(2101), 0),
            Err(EditError::Invalid(Field::Year, _))
        ));
        assert!(matches!(
            model.set_runtime(Some(-1), 0),
            Err(EditError::Invalid(Field::RuntimeSecs, _))
        ));
        assert!(matches!(
            model.set_runtime(Some(MAX_RUNTIME_SECS + 1), 0),
            Err(EditError::Invalid(Field::RuntimeSecs, _))
        ));
        for rating in [-0.1, 10.1, f32::NAN, f32::INFINITY] {
            assert!(model.set_rating(Some(rating), 0).is_err());
        }
        assert!(model.set_rating(Some(8.2), 0).is_ok());
        assert!(model
            .set_genres((0..=MAX_GENRES).map(|i| format!("G{i}")).collect(), 0)
            .is_err());
        assert!(model
            .set_genres(vec!["x".repeat(MAX_LIST_ITEM_BYTES + 1)], 0)
            .is_err());
        assert!(model
            .set_title(Some("Arrival https://evil.test/api?api_key=SECRET"), 0)
            .is_err());
        assert!(ProviderId::new(Provider::Tmdb, "https://evil.test/key").is_err());
        assert_eq!(model.current().year, Some(2016));
        assert_eq!(model.undo_depth(), 1);
    }

    #[test]
    fn control_characters_are_sanitized_and_overlong_text_is_bounded() {
        let mut model = MetadataEditModel::new(base(), 1);
        model
            .set_overview(Some("Line one\nLine two\u{0007} <script>"), 0)
            .unwrap_err();
        model
            .set_overview(Some("Line one\nLine two\u{0007}"), 0)
            .unwrap();
        let overview = model.current().overview.as_deref().unwrap();
        assert!(!overview.chars().any(char::is_control));
        assert_eq!(overview, "Line one Line two");
        let long = "x".repeat(MAX_OVERVIEW_BYTES + 100);
        model.set_overview(Some(&long), 1).unwrap();
        assert_eq!(
            model.current().overview.as_deref().unwrap().len(),
            MAX_OVERVIEW_BYTES
        );
    }

    #[test]
    fn diff_revert_and_apply_update_the_baseline_without_io() {
        let mut model = MetadataEditModel::new(base(), 7);
        model.set_year(Some(2017), 10).unwrap();
        model.set_title(Some("Arrival (edit)"), 10).unwrap();
        assert!(model.is_dirty());
        let diff = model.diff();
        assert_eq!(diff.len(), 2);
        assert_eq!(diff[0].field, Field::Title);
        assert_eq!(diff[0].original, FieldValue::Text(Some("Arrival".into())));
        assert_eq!(diff[1].field, Field::Year);

        assert!(model.revert(Field::Title, 20));
        assert!(!model.revert(Field::Title, 21));
        assert_eq!(model.current().title.as_deref(), Some("Arrival"));
        assert_eq!(model.diff().len(), 1);

        let applied = model.apply(8).unwrap();
        assert_eq!(applied.year, Some(2017));
        assert_eq!(applied.plot.as_deref(), Some("Original plot"));
        assert_eq!(applied.show_title, None);
        assert!(!model.is_dirty());
        assert_eq!(model.revision(), 8);
        assert!(model.diff().is_empty());
    }

    #[test]
    fn undo_redo_coalesces_by_field_and_time_and_is_bounded() {
        let mut model = MetadataEditModel::new(base(), 1);
        model.set_title(Some("A"), 1_000).unwrap();
        model.set_title(Some("B"), 1_100).unwrap();
        model.set_title(Some("C"), 1_200).unwrap();
        assert_eq!(model.undo_depth(), 1);
        assert!(model.undo());
        assert_eq!(model.current().title.as_deref(), Some("Arrival"));
        assert!(model.redo());
        assert_eq!(model.current().title.as_deref(), Some("C"));

        model.set_title(Some("D"), 3_000).unwrap();
        assert_eq!(model.undo_depth(), 2, "window expiry starts a new step");
        assert_eq!(model.redo_depth(), 0);

        for i in 0..MAX_HISTORY + 10 {
            model
                .set_year(Some(2000 + i as u32), 4_000 + i as u64 * 1_000)
                .unwrap();
        }
        assert_eq!(model.undo_depth(), MAX_HISTORY);
        let mut steps = 0;
        while model.undo() {
            steps += 1;
        }
        assert_eq!(steps, MAX_HISTORY);
    }

    #[test]
    fn provider_refresh_never_overwrites_manual_edits() {
        let mut model = MetadataEditModel::new(base(), 1);
        model.set_title(Some("Mine"), 10).unwrap();
        let provider = EditableMetadata {
            title: Some("Provider title".into()),
            overview: Some("Provider plot".into()),
            year: Some(2020),
            ..Default::default()
        };
        model.refresh_from_provider(provider.clone(), 1);
        assert_eq!(model.current().title.as_deref(), Some("Mine"));
        model.refresh_from_provider(provider, 2);
        assert_eq!(model.current().title.as_deref(), Some("Mine"));
        assert_eq!(model.current().overview.as_deref(), Some("Provider plot"));
        assert_eq!(model.current().year, Some(2020));
        assert!(model.manual_fields().contains(&Field::Title));
        assert!(!model.manual_fields().contains(&Field::Year));
    }

    #[test]
    fn revision_conflict_surfaces_all_three_resolutions() {
        let theirs = EditableMetadata {
            title: Some("Theirs".into()),
            overview: Some("Theirs plot".into()),
            year: Some(2016),
            genres: vec!["Drama".into()],
            ..Default::default()
        };

        let mut clean = MetadataEditModel::new(base(), 1);
        assert!(clean.observe_external(theirs.clone(), 1).is_none());
        assert!(clean.observe_external(theirs.clone(), 2).is_none());
        assert_eq!(clean.current().title.as_deref(), Some("Theirs"));
        assert_eq!(clean.revision(), 2);

        let mut conflicted = MetadataEditModel::new(base(), 1);
        conflicted.set_title(Some("Mine"), 10).unwrap();
        let conflict = conflicted.observe_external(theirs.clone(), 2).unwrap();
        assert_eq!(conflict.base_revision, 1);
        assert_eq!(conflict.external_revision, 2);
        assert!(conflict.fields.contains(&Field::Title));
        assert!(conflict.fields.contains(&Field::Overview));
        assert_eq!(conflicted.revision(), 1);
        assert_eq!(conflicted.current().title.as_deref(), Some("Mine"));
        assert_eq!(
            conflicted.pending_conflict().unwrap().fields,
            conflict.fields
        );
        assert!(conflicted.apply(3).is_err());
        assert!(conflicted
            .resolve_conflict(ConflictChoice::KeepMine, 20)
            .is_ok());
        assert!(conflicted
            .resolve_conflict(ConflictChoice::KeepMine, 21)
            .is_err());
    }

    #[test]
    fn conflict_keep_mine_theirs_and_merge() {
        let theirs = EditableMetadata {
            title: Some("Theirs".into()),
            overview: Some("Theirs plot".into()),
            ..Default::default()
        };

        let mut mine = MetadataEditModel::new(base(), 1);
        mine.set_title(Some("Mine"), 10).unwrap();
        mine.observe_external(theirs.clone(), 2).unwrap();
        mine.resolve_conflict(ConflictChoice::KeepMine, 20).unwrap();
        assert_eq!(mine.current().title.as_deref(), Some("Mine"));
        assert_eq!(mine.revision(), 2);
        assert!(mine.pending_conflict().is_none());
        assert!(mine.is_dirty());

        let mut adopt = MetadataEditModel::new(base(), 1);
        adopt.set_title(Some("Mine"), 10).unwrap();
        adopt.observe_external(theirs.clone(), 2).unwrap();
        adopt
            .resolve_conflict(ConflictChoice::KeepTheirs, 20)
            .unwrap();
        assert_eq!(adopt.current().title.as_deref(), Some("Theirs"));
        assert!(!adopt.is_dirty());
        assert!(!adopt.manual_fields().contains(&Field::Title));

        let mut merged = MetadataEditModel::new(base(), 1);
        merged.set_title(Some("Mine"), 10).unwrap();
        merged.observe_external(theirs, 2).unwrap();
        merged.resolve_conflict(ConflictChoice::Merge, 20).unwrap();
        assert_eq!(merged.current().title.as_deref(), Some("Mine"));
        assert_eq!(merged.current().overview.as_deref(), Some("Theirs plot"));
        assert!(merged.manual_fields().contains(&Field::Title));
    }

    #[test]
    fn artwork_selection_clears_only_its_kind_and_rejects_unsafe_refs() {
        let mut model = MetadataEditModel::new(base(), 1);
        model
            .select_artwork(ArtworkKind::Poster, Some("poster-2.jpg"), 1)
            .unwrap();
        model
            .select_artwork(ArtworkKind::Fanart, Some("fanart.jpg"), 2)
            .unwrap();
        model
            .select_artwork(ArtworkKind::Thumb, Some("art/thumb.jpg"), 3)
            .unwrap();
        assert_eq!(model.current().artwork.len(), 3);
        assert!(model
            .select_artwork(ArtworkKind::Poster, Some("../secret.jpg"), 4)
            .is_err());
        assert!(model
            .select_artwork(ArtworkKind::Thumb, Some("https://evil.test/x.jpg?key=1"), 5)
            .is_err());
        assert!(model
            .select_artwork(ArtworkKind::Fanart, Some("C:\\secret.jpg"), 6)
            .is_err());
        assert_eq!(model.current().artwork.len(), 3);
        model.select_artwork(ArtworkKind::Fanart, None, 7).unwrap();
        assert_eq!(model.current().artwork.len(), 2);
        assert!(model
            .current()
            .artwork
            .iter()
            .all(|item| item.kind != ArtworkKind::Fanart));
        let applied = model.apply(2).unwrap();
        assert_eq!(applied.artwork.len(), 2);
    }

    #[test]
    fn empty_values_clear_optional_fields() {
        let mut model = MetadataEditModel::new(base(), 1);
        model.set_title(None, 1).unwrap();
        model.set_year(None, 2).unwrap();
        model.set_genres(Vec::new(), 3).unwrap();
        model.set_artwork(Vec::new(), 4).unwrap();
        model.set_provider_ids(Vec::new(), 5).unwrap();
        assert_eq!(model.current().title, None);
        assert_eq!(model.current().year, None);
        assert!(model.current().genres.is_empty());
        assert!(model.current().artwork.is_empty());
        assert!(model.current().provider_ids.is_empty());
        assert_eq!(model.diff().len(), 5);
        let applied = model.apply(2).unwrap();
        assert!(applied.artwork.is_empty());
        assert!(applied.provider_ids.is_empty());
    }

    #[test]
    fn premiere_date_accepts_leap_days_and_rejects_bad_dates() {
        let mut model = MetadataEditModel::new(base(), 1);
        for valid in ["2016-02-29", "2000-02-29", "1999-12-31"] {
            model.set_premiered(Some(valid), 1).unwrap();
            assert_eq!(model.current().premiered.as_deref(), Some(valid));
        }
        for invalid in [
            "2015-02-29",
            "2016-13-01",
            "2016-00-10",
            "2016-1-01",
            "1600-01-01",
        ] {
            assert!(model.set_premiered(Some(invalid), 1).is_err());
        }
    }

    #[test]
    fn nfo_plan_sanitizes_and_writer_receives_no_io_from_the_model() {
        let mut unsafe_base = base();
        unsafe_base.title = Some("Title\u{0007}<script>".into());
        unsafe_base.genres = vec!["Safe".into(), "x".repeat(MAX_LIST_ITEM_BYTES + 10)];
        unsafe_base
            .artwork
            .push(PathBuf::from("http://evil.test/poster.jpg"));
        unsafe_base
            .provider_ids
            .push(("unknown".into(), "https://evil.test/key".into()));
        let mut model = MetadataEditModel::new(unsafe_base, 1);
        model.set_tagline(Some("Tagline\u{0000}here"), 1).unwrap();
        model.set_premiered(Some("2016-02-29"), 2).unwrap();

        let mut writer = CollectingWriter::default();
        model.write_nfo(&mut writer).unwrap();
        let plan = &writer.plans[0];
        let all_text = plan
            .fields
            .iter()
            .map(|field| field.value.as_str())
            .chain(plan.artwork.iter().map(|art| art.reference.as_str()))
            .collect::<Vec<_>>()
            .join("|");
        assert!(!all_text.chars().any(char::is_control));
        assert!(!all_text.contains('<'));
        assert!(!all_text.contains("://"));
        assert!(plan.fields.iter().any(|field| field.name == "tagline"));
        assert!(plan.fields.iter().any(|field| field.name == "premiered"));
        assert!(plan
            .fields
            .iter()
            .all(|field| field.value.len() <= MAX_OVERVIEW_BYTES));
        assert_eq!(plan.artwork.len(), 1);
        assert_eq!(plan.provider_ids.len(), 1);
    }
}
