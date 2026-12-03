//! UI-free settings/session snapshot bundles.
//!
//! Builds one versioned JSON document from the existing UI-free models
//! ([`Settings`], [`crate::playlist_io::QueueSnapshot`], [`BookmarkStore`],
//! [`CollectionLibrary`] and [`crate::smart_playlists`]) and parses it back
//! with validation, merge/replace policies and a preview of conflicts and
//! backups. Nothing here touches the GPU, the clock, the filesystem or the
//! network: callers supply every value and own all I/O.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::bookmarks::BookmarkStore;
use crate::keymap::Keymap;
use crate::library_collections::{CollectionLibrary, MergePolicy as CollectionMergePolicy};
use crate::playlist_io::{QueueSnapshot, MAX_ENTRIES, MAX_ITEM_BYTES, QUEUE_VERSION};
use crate::settings::{Settings, SCHEMA_VERSION};
use crate::smart_playlists::SmartPlaylist as SmartPlaylistDef;

/// Bundle schema written by this build. Unknown versions are rejected.
pub const BUNDLE_VERSION: u32 = 1;
/// Hard cap on the serialized bundle, in bytes.
pub const MAX_BUNDLE_BYTES: usize = 8 * 1024 * 1024;
const MAX_POSITION_SECS: f64 = 86_400.0 * 30.0;
const MIN_SPEED: f32 = 0.05;
const MAX_SPEED: f32 = 16.0;

/// A restorable section of a bundle.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Section {
    Settings,
    Keybindings,
    Queue,
    Bookmarks,
    Collections,
    SmartPlaylists,
}

impl Section {
    pub const ALL: [Self; 6] = [
        Self::Settings,
        Self::Keybindings,
        Self::Queue,
        Self::Bookmarks,
        Self::Collections,
        Self::SmartPlaylists,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Settings => "settings",
            Self::Keybindings => "keybindings",
            Self::Queue => "queue",
            Self::Bookmarks => "bookmarks",
            Self::Collections => "collections",
            Self::SmartPlaylists => "smart_playlists",
        }
    }

    /// Name callers can use for a pre-import copy of this section's storage.
    pub fn backup_name(self) -> String {
        format!("{}.json.bak", self.label())
    }
}

/// All state an export consumes, or an import produces. `None` means the
/// section is absent from the bundle and must be left untouched on import.
#[derive(Debug, Clone, Default)]
pub struct SnapshotInput {
    pub settings: Option<Settings>,
    /// Keyboard overrides (action -> chords), as in `Settings::keyboard_overrides`.
    pub keybindings: Option<BTreeMap<String, Vec<String>>>,
    pub queue: Option<QueueSnapshot>,
    pub bookmarks: Option<BookmarkStore>,
    pub collections: Option<CollectionLibrary>,
    pub smart_playlists: Option<Vec<SmartPlaylistDef>>,
    /// Unknown bundle-level fields, kept for round-tripping under `Preserve`.
    pub extras: BTreeMap<String, Value>,
}

/// The versioned document. Sections are optional so a bundle can be partial.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotBundle {
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub settings: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keybindings: Option<BTreeMap<String, Vec<String>>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub queue: Option<QueuePayload>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bookmarks: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collections: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub smart_playlists: Option<Vec<SmartPlaylistDef>>,
    #[serde(flatten)]
    pub extras: BTreeMap<String, Value>,
}

/// Queue payload. `items` carry safe keys from
/// [`crate::playback_session::QueueItem::safe_key`], never raw credentials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueuePayload {
    pub version: u32,
    pub items: Vec<String>,
    pub current_index: usize,
    pub position: f64,
    pub speed: f32,
    #[serde(flatten)]
    pub extras: BTreeMap<String, Value>,
}

/// How an incoming section is applied.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportPolicy {
    /// Replace each present section wholesale.
    Replace,
    /// Union/overlay each present section; duplicate names keep both where the
    /// underlying model supports it (collections are renamed, not overwritten).
    Merge,
}

/// How unknown bundle and queue fields are handled. Settings keep their own
/// `extras` map, and the nested formats keep their own strict parsers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnknownPolicy {
    #[default]
    Reject,
    Preserve,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportOptions {
    pub policy: ImportPolicy,
    pub unknown: UnknownPolicy,
}

impl Default for ImportOptions {
    fn default() -> Self {
        Self {
            policy: ImportPolicy::Replace,
            unknown: UnknownPolicy::Reject,
        }
    }
}

/// Per-section counts. `conflicts` counts collisions a policy must decide:
/// changed fields, duplicate action keys, overlapping items, names or media keys.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SectionCounts {
    pub current: usize,
    pub incoming: usize,
    pub conflicts: usize,
}

/// Shown to the caller before anything is applied.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictReport {
    /// Sections present in the bundle whose content differs from current state.
    pub changed_sections: Vec<Section>,
    pub counts: BTreeMap<Section, SectionCounts>,
    pub total_conflicts: usize,
}

/// Which stored sections should be copied before an import writes to them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupPlan {
    pub sections: Vec<Section>,
    /// Suggested backup file names, parallel to `sections`. No paths are chosen.
    pub suggested_names: Vec<String>,
}

#[derive(Debug, Clone, Default)]
struct ParsedSections {
    settings: Option<Settings>,
    keybindings: Option<BTreeMap<String, Vec<String>>>,
    queue: Option<QueueSnapshot>,
    bookmarks: Option<BookmarkStore>,
    collections: Option<CollectionLibrary>,
    smart_playlists: Option<Vec<SmartPlaylistDef>>,
}

/// A validated, inspected import. Nothing is applied until [`apply_import`].
#[derive(Debug, Clone)]
pub struct ImportPlan {
    pub bundle: SnapshotBundle,
    pub report: ConflictReport,
    pub backup: BackupPlan,
    pub options: ImportOptions,
    parsed: ParsedSections,
}

/// Build a redacted, bounded bundle.
pub fn export(input: &SnapshotInput) -> Result<String, String> {
    let text = serde_json::to_string_pretty(&export_bundle(input)?)
        .map_err(|error| format!("serialize snapshot bundle: {error}"))?;
    check_size(text.len())?;
    Ok(text)
}

/// Same as [`export`], but returns the in-memory document for inspection.
pub fn export_bundle(input: &SnapshotInput) -> Result<SnapshotBundle, String> {
    let bundle = SnapshotBundle {
        version: BUNDLE_VERSION,
        settings: input.settings.as_ref().map(to_value).transpose()?,
        keybindings: input.keybindings.clone(),
        queue: input.queue.as_ref().map(QueuePayload::from_snapshot),
        bookmarks: input
            .bookmarks
            .as_ref()
            .map(|store| {
                serde_json::from_str::<Value>(
                    &store
                        .to_json()
                        .map_err(|error| format!("encode bookmarks: {error}"))?,
                )
                .map_err(|error| format!("encode bookmarks: {error}"))
            })
            .transpose()?,
        collections: input
            .collections
            .as_ref()
            .map(|library| {
                serde_json::from_str::<Value>(&library.export_json()?)
                    .map_err(|error| format!("encode collections: {error}"))
            })
            .transpose()?,
        smart_playlists: input.smart_playlists.clone(),
        extras: input.extras.clone(),
    };
    // One redaction pass over the whole document also covers `extras` and the
    // free-form native/script option maps that settings carry.
    let value = redacted_value(to_value(&bundle)?);
    serde_json::from_value(value).map_err(|error| format!("redacted snapshot bundle: {error}"))
}

/// Parse, validate and inspect a bundle without changing any state.
pub fn plan_import(
    json: &str,
    current: &SnapshotInput,
    options: ImportOptions,
) -> Result<ImportPlan, String> {
    check_size(json.len())?;
    let value = serde_json::from_str::<Value>(json)
        .map_err(|error| format!("invalid snapshot JSON: {error}"))?;
    let value = redacted_value(value);
    let bundle: SnapshotBundle = serde_json::from_value(value)
        .map_err(|error| format!("invalid snapshot bundle: {error}"))?;
    if bundle.version != BUNDLE_VERSION {
        return Err(format!(
            "unsupported snapshot version {} (expected {BUNDLE_VERSION})",
            bundle.version
        ));
    }
    check_unknown(&bundle, options.unknown)?;
    let parsed = parse_sections(&bundle)?;
    let report = analyze(&bundle, &parsed, current);
    let backup = backup_plan(&bundle, &report, options.policy);
    Ok(ImportPlan {
        bundle,
        report,
        backup,
        options,
        parsed,
    })
}

/// Parse, inspect and apply in one step. Prefer [`plan_import`] plus
/// [`apply_import`] when the caller needs to show the report first.
pub fn import(
    json: &str,
    current: &SnapshotInput,
    options: ImportOptions,
) -> Result<(SnapshotInput, ImportPlan), String> {
    let plan = plan_import(json, current, options)?;
    let applied = apply_import(current, &plan)?;
    Ok((applied, plan))
}

/// Apply an already inspected plan to a copy of `current`.
pub fn apply_import(current: &SnapshotInput, plan: &ImportPlan) -> Result<SnapshotInput, String> {
    let mut out = current.clone();
    let merge = plan.options.policy == ImportPolicy::Merge;

    if let Some(incoming) = &plan.parsed.settings {
        out.settings = Some(if merge {
            let mut merged = to_value(out.settings.as_ref().unwrap_or(&Settings::default()))?;
            merge_value(&mut merged, to_value(incoming)?);
            let settings: Settings = serde_json::from_value(merged)
                .map_err(|error| format!("merged settings: {error}"))?;
            validate_settings(&settings)?;
            settings
        } else {
            incoming.clone()
        });
    }
    if let Some(incoming) = &plan.parsed.keybindings {
        let bindings = out.keybindings.get_or_insert_with(BTreeMap::new);
        if merge {
            bindings.extend(
                incoming
                    .iter()
                    .map(|(key, chords)| (key.clone(), chords.clone())),
            );
        } else {
            *bindings = incoming.clone();
        }
        Keymap::from_map(bindings).map_err(|error| format!("invalid keybindings: {error}"))?;
    }
    if let Some(incoming) = &plan.parsed.queue {
        out.queue = Some(if merge {
            merge_queue(out.queue.as_ref(), incoming)
        } else {
            incoming.clone()
        });
    }
    if let Some(incoming) = &bundle_text(plan.bundle.bookmarks.as_ref())? {
        out.bookmarks = Some(if merge {
            let store = out.bookmarks.get_or_insert_with(BookmarkStore::new);
            store
                .merge_json(incoming)
                .map_err(|error| format!("merge bookmarks: {error}"))?;
            store.clone()
        } else {
            BookmarkStore::from_json(incoming)
                .map_err(|error| format!("invalid bookmarks: {error}"))?
        });
    }
    if let Some(incoming) = &bundle_text(plan.bundle.collections.as_ref())? {
        out.collections = Some(if merge {
            let library = out.collections.get_or_insert_with(CollectionLibrary::new);
            library.import_json(incoming, CollectionMergePolicy::Merge)?;
            library.clone()
        } else {
            CollectionLibrary::parse(incoming)?
        });
    }
    if let Some(incoming) = &plan.parsed.smart_playlists {
        out.smart_playlists = Some(if merge {
            let mut playlists = out.smart_playlists.clone().unwrap_or_default();
            for playlist in incoming {
                let name = playlist.name.trim().to_ascii_lowercase();
                if playlists
                    .iter()
                    .any(|existing| existing.name.trim().to_ascii_lowercase() == name)
                {
                    continue;
                }
                playlists.push(playlist.clone());
            }
            playlists
        } else {
            incoming.clone()
        });
    }
    if plan.options.unknown == UnknownPolicy::Preserve {
        out.extras = plan.bundle.extras.clone();
    }
    Ok(out)
}

fn bundle_text(value: Option<&Value>) -> Result<Option<String>, String> {
    value
        .map(|value| {
            serde_json::to_string(value).map_err(|error| format!("encode section: {error}"))
        })
        .transpose()
}

fn check_size(len: usize) -> Result<(), String> {
    if len > MAX_BUNDLE_BYTES {
        return Err(format!(
            "snapshot bundle is {len} bytes (limit {MAX_BUNDLE_BYTES})"
        ));
    }
    Ok(())
}

fn to_value<T: Serialize>(value: &T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|error| format!("encode snapshot section: {error}"))
}

fn bookmark_value(store: &BookmarkStore) -> Value {
    store
        .to_json()
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or(Value::Null)
}

fn check_unknown(bundle: &SnapshotBundle, policy: UnknownPolicy) -> Result<(), String> {
    if policy != UnknownPolicy::Reject {
        return Ok(());
    }
    let mut keys: Vec<String> = bundle.extras.keys().cloned().collect();
    if let Some(queue) = &bundle.queue {
        keys.extend(queue.extras.keys().map(|key| format!("queue.{key}")));
    }
    if !keys.is_empty() {
        keys.sort_unstable();
        return Err(format!("unknown snapshot fields: {}", keys.join(", ")));
    }
    Ok(())
}

fn parse_sections(bundle: &SnapshotBundle) -> Result<ParsedSections, String> {
    let mut parsed = ParsedSections::default();
    if let Some(value) = &bundle.settings {
        let settings: Settings = serde_json::from_value(value.clone())
            .map_err(|error| format!("invalid settings section: {error}"))?;
        validate_settings(&settings)?;
        parsed.settings = Some(settings);
    }
    if let Some(map) = &bundle.keybindings {
        Keymap::from_map(map).map_err(|error| format!("invalid keybindings section: {error}"))?;
        parsed.keybindings = Some(map.clone());
    }
    if let Some(queue) = &bundle.queue {
        validate_queue(queue)?;
        parsed.queue = Some(queue.to_snapshot());
    }
    if let Some(value) = &bundle.bookmarks {
        let text = serde_json::to_string(value)
            .map_err(|error| format!("encode bookmarks section: {error}"))?;
        parsed.bookmarks = Some(
            BookmarkStore::from_json(&text)
                .map_err(|error| format!("invalid bookmarks: {error}"))?,
        );
    }
    if let Some(value) = &bundle.collections {
        let text = serde_json::to_string(value)
            .map_err(|error| format!("encode collections section: {error}"))?;
        parsed.collections = Some(
            CollectionLibrary::parse(&text)
                .map_err(|error| format!("invalid collections: {error}"))?,
        );
    }
    if let Some(playlists) = &bundle.smart_playlists {
        for playlist in playlists {
            crate::smart_playlists::validate(playlist)?;
        }
        parsed.smart_playlists = Some(playlists.clone());
    }
    Ok(parsed)
}

fn validate_settings(settings: &Settings) -> Result<(), String> {
    if settings.schema_version > SCHEMA_VERSION {
        return Err(format!(
            "unsupported settings schema {} (expected {SCHEMA_VERSION})",
            settings.schema_version
        ));
    }
    settings.ytdlp_config().validate()?;
    settings
        .audio_eq
        .validate()
        .map_err(|error| format!("invalid audio_eq: {error}"))?;
    settings
        .video_color
        .validate()
        .map_err(|error| format!("invalid video_color: {error}"))?;
    settings
        .audio_processing
        .validate()
        .map_err(|error| format!("invalid audio_processing: {error}"))?;
    settings.subtitle_position.validate()?;
    settings
        .subtitle_style
        .validate()
        .map_err(|error| format!("invalid subtitle_style: {error}"))?;
    settings.playback_limits.validate()?;
    settings
        .proxy
        .validate()
        .map_err(|error| format!("invalid proxy: {error}"))?;
    settings
        .player_mouse
        .validate()
        .map_err(|error| format!("invalid player_mouse: {error}"))?;
    Ok(())
}

fn validate_queue(queue: &QueuePayload) -> Result<(), String> {
    if queue.version != QUEUE_VERSION {
        return Err(format!(
            "unsupported queue version {} (expected {QUEUE_VERSION})",
            queue.version
        ));
    }
    if queue.items.len() > MAX_ENTRIES {
        return Err(format!(
            "queue has {} items (limit {MAX_ENTRIES})",
            queue.items.len()
        ));
    }
    for item in &queue.items {
        if item.trim().is_empty() {
            return Err("queue has an empty item".into());
        }
        if item.len() > MAX_ITEM_BYTES {
            return Err(format!(
                "queue item is {} bytes (limit {MAX_ITEM_BYTES})",
                item.len()
            ));
        }
    }
    if !queue.position.is_finite() || !(0.0..=MAX_POSITION_SECS).contains(&queue.position) {
        return Err(format!("invalid queue position {}", queue.position));
    }
    if !queue.speed.is_finite() || !(MIN_SPEED..=MAX_SPEED).contains(&queue.speed) {
        return Err(format!("invalid queue speed {}", queue.speed));
    }
    Ok(())
}

impl QueuePayload {
    fn from_snapshot(snapshot: &QueueSnapshot) -> Self {
        Self {
            version: QUEUE_VERSION,
            items: snapshot
                .items
                .iter()
                .map(|item| item.to_string_lossy().into_owned())
                .collect(),
            current_index: snapshot.current_index,
            position: snapshot.position,
            speed: snapshot.speed,
            extras: BTreeMap::new(),
        }
    }

    fn to_snapshot(&self) -> QueueSnapshot {
        let mut seen = std::collections::HashSet::new();
        let mut items = Vec::with_capacity(self.items.len());
        let mut current = None;
        for (index, raw) in self.items.iter().enumerate() {
            if !seen.insert(crate::player::path_key(Path::new(raw))) {
                continue;
            }
            if index == self.current_index {
                current = Some(items.len());
            }
            items.push(std::path::PathBuf::from(raw));
        }
        let current_index = current.unwrap_or(0).min(items.len().saturating_sub(1));
        QueueSnapshot::new(items, current_index, self.position, self.speed)
    }
}

fn merge_queue(current: Option<&QueueSnapshot>, incoming: &QueueSnapshot) -> QueueSnapshot {
    // shortcut: merge keeps the live queue and only appends unseen items; it
    // does not replay shuffle/history. Use Replace for an exact restore.
    let mut items: Vec<_> = current
        .map(|snapshot| snapshot.items.clone())
        .unwrap_or_default();
    let mut seen: std::collections::HashSet<_> = items
        .iter()
        .map(|item| crate::player::path_key(item))
        .collect();
    for item in &incoming.items {
        if seen.insert(crate::player::path_key(item)) {
            items.push(item.clone());
        }
    }
    let index = current
        .map(|snapshot| snapshot.current_index.min(items.len().saturating_sub(1)))
        .unwrap_or(0);
    let (position, speed) = current
        .map(|snapshot| (snapshot.position, snapshot.speed))
        .unwrap_or((incoming.position, incoming.speed));
    QueueSnapshot::new(items, index, position, speed)
}

fn merge_value(target: &mut Value, incoming: Value) {
    match (target, incoming) {
        (Value::Object(current), Value::Object(incoming)) => {
            for (key, value) in incoming {
                merge_value(current.entry(key).or_insert(Value::Null), value);
            }
        }
        (slot, incoming) => *slot = incoming,
    }
}

/// Deep redaction: drop secret-named keys and strip userinfo, queries and
/// fragments from URL-like strings. Applied on both export and import.
fn redacted_value(mut value: Value) -> Value {
    redact_value(&mut value);
    value
}

fn redact_value(value: &mut Value) {
    match value {
        Value::Object(map) => {
            map.retain(|key, _| !is_secret_key(key));
            for child in map.values_mut() {
                redact_value(child);
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_value(item);
            }
        }
        Value::String(text) => *text = redact_string(text),
        _ => {}
    }
}

fn is_secret_key(key: &str) -> bool {
    // Normalise spelling variants (`api-key`, `access token`, `API_KEY`) so a
    // denylist of bare suffixes catches them all.
    let normalized: String = key
        .to_ascii_lowercase()
        .chars()
        .filter(|ch| !matches!(ch, '-' | '_' | ' '))
        .collect();
    // Bare `key` is a native script-option name; the other two are credential
    // references, not secrets themselves.
    if matches!(
        normalized.as_str(),
        "key" | "ydlpcookiesfrombrowser" | "credentialkey"
    ) {
        return false;
    }
    // Suffixes only: object keys in bookmarks and collections are user data
    // (media keys, names), not config fields.
    [
        "password",
        "passwd",
        "secret",
        "token",
        "apikey",
        "credential",
        "cookie",
        "authorization",
        "auth",
        "key",
    ]
    .iter()
    .any(|suffix| normalized.ends_with(suffix))
}

fn redact_string(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for chunk in text.split_inclusive(char::is_whitespace) {
        // Keep the separator byte-for-byte; only the preceding token is redacted.
        let token_end = chunk
            .char_indices()
            .next_back()
            .filter(|(_, ch)| ch.is_whitespace())
            .map_or(chunk.len(), |(index, _)| index);
        out.push_str(&redact_token(&chunk[..token_end]));
        out.push_str(&chunk[token_end..]);
    }
    out
}

fn redact_token(token: &str) -> String {
    if let Some(marker) = token.find("://") {
        let rest = &token[marker + 3..];
        let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
        let host = rest[..authority_end].rsplit('@').next().unwrap_or("");
        let tail = &rest[authority_end..];
        let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
        return format!("{}://{}{}", &token[..marker], host, &tail[..path_end]);
    }
    if token.starts_with("magnet:") {
        return "magnet:".to_owned();
    }
    for prefix in ["\\\\", "//"] {
        if let Some(rest) = token.strip_prefix(prefix) {
            let end = rest.find(['\\', '/']).unwrap_or(rest.len());
            if rest[..end].contains('@') {
                let host = rest[..end].rsplit('@').next().unwrap_or("");
                return format!("{prefix}{host}{}", &rest[end..]);
            }
        }
    }
    token.to_owned()
}

fn analyze(
    bundle: &SnapshotBundle,
    parsed: &ParsedSections,
    current: &SnapshotInput,
) -> ConflictReport {
    let mut report = ConflictReport::default();
    let current_settings = redacted_value(
        to_value(current.settings.as_ref().unwrap_or(&Settings::default())).unwrap_or(Value::Null),
    );
    let current_bookmarks = redacted_value(bookmark_value(
        current.bookmarks.as_ref().unwrap_or(&BookmarkStore::new()),
    ));
    let current_collections = redacted_value(
        to_value(
            current
                .collections
                .as_ref()
                .unwrap_or(&CollectionLibrary::new()),
        )
        .unwrap_or(Value::Null),
    );

    let mut check = |section: Section, changed: bool, counts: SectionCounts| {
        report.counts.insert(section, counts);
        report.total_conflicts += counts.conflicts;
        if changed {
            report.changed_sections.push(section);
        }
    };

    if let Some(incoming) = &bundle.settings {
        let changed = &current_settings != incoming;
        let conflicts = match (&current_settings, incoming) {
            (Value::Object(a), Value::Object(b)) => a
                .iter()
                .filter(|(key, value)| b.get(*key) != Some(*value))
                .count(),
            _ => 0,
        };
        check(
            Section::Settings,
            changed,
            SectionCounts {
                current: current_settings.as_object().map_or(0, |map| map.len()),
                incoming: incoming.as_object().map_or(0, |map| map.len()),
                conflicts,
            },
        );
    }
    if let Some(incoming) = &bundle.keybindings {
        let current_map = current.keybindings.as_ref();
        let overlaps = incoming
            .iter()
            .filter(|(key, chords)| {
                current_map
                    .and_then(|map| map.get(*key))
                    .is_some_and(|old| old != *chords)
            })
            .count();
        check(
            Section::Keybindings,
            current_map != Some(incoming),
            SectionCounts {
                current: current_map.map_or(0, BTreeMap::len),
                incoming: incoming.len(),
                conflicts: overlaps,
            },
        );
    }
    if let Some(incoming) = &parsed.queue {
        let current_queue = current.queue.as_ref();
        let overlaps = incoming
            .items
            .iter()
            .filter(|item| current_queue.is_some_and(|snapshot| snapshot.items.contains(item)))
            .count();
        check(
            Section::Queue,
            current_queue != Some(incoming),
            SectionCounts {
                current: current_queue.map_or(0, |snapshot| snapshot.items.len()),
                incoming: incoming.items.len(),
                conflicts: overlaps,
            },
        );
    }
    if let Some(incoming) = &bundle.bookmarks {
        check(
            Section::Bookmarks,
            &current_bookmarks != incoming,
            SectionCounts {
                current: map_len(&current_bookmarks, "media"),
                incoming: map_len(incoming, "media"),
                conflicts: shared_keys(&current_bookmarks, incoming, "media"),
            },
        );
    }
    if let Some(incoming) = &bundle.collections {
        check(
            Section::Collections,
            &current_collections != incoming,
            SectionCounts {
                current: array_len(&current_collections, "collections"),
                incoming: array_len(incoming, "collections"),
                conflicts: shared_names(&current_collections, incoming, "collections"),
            },
        );
    }
    if let Some(incoming) = &bundle.smart_playlists {
        let current = current.smart_playlists.as_ref();
        let current_names: Vec<String> = current
            .unwrap_or(&Vec::new())
            .iter()
            .map(|playlist| playlist.name.trim().to_ascii_lowercase())
            .collect();
        let conflicts = incoming
            .iter()
            .filter(|playlist| current_names.contains(&playlist.name.trim().to_ascii_lowercase()))
            .count();
        check(
            Section::SmartPlaylists,
            current != Some(incoming),
            SectionCounts {
                current: current.map_or(0, Vec::len),
                incoming: incoming.len(),
                conflicts,
            },
        );
    }
    report
}

fn map_len(value: &Value, key: &str) -> usize {
    value
        .get(key)
        .and_then(Value::as_object)
        .map_or(0, |map| map.len())
}

fn array_len(value: &Value, key: &str) -> usize {
    value.get(key).and_then(Value::as_array).map_or(0, Vec::len)
}

fn shared_keys(current: &Value, incoming: &Value, key: &str) -> usize {
    let (Some(a), Some(b)) = (
        current.get(key).and_then(Value::as_object),
        incoming.get(key).and_then(Value::as_object),
    ) else {
        return 0;
    };
    a.keys().filter(|name| b.contains_key(*name)).count()
}

fn shared_names(current: &Value, incoming: &Value, key: &str) -> usize {
    let (Some(a), Some(b)) = (
        current.get(key).and_then(Value::as_array),
        incoming.get(key).and_then(Value::as_array),
    ) else {
        return 0;
    };
    let names: Vec<String> = a
        .iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .map(|name| name.trim().to_ascii_lowercase())
        .collect();
    b.iter()
        .filter_map(|item| item.get("name").and_then(Value::as_str))
        .filter(|name| names.contains(&name.trim().to_ascii_lowercase()))
        .count()
}

fn backup_plan(
    bundle: &SnapshotBundle,
    report: &ConflictReport,
    policy: ImportPolicy,
) -> BackupPlan {
    let sections: Vec<Section> = match policy {
        // Replace overwrites even an identical section; Merge only touches
        // sections that actually differ.
        ImportPolicy::Replace => Section::ALL
            .into_iter()
            .filter(|section| section_present(bundle, *section))
            .collect(),
        ImportPolicy::Merge => report.changed_sections.clone(),
    };
    let suggested_names = sections
        .iter()
        .map(|section| section.backup_name())
        .collect();
    BackupPlan {
        sections,
        suggested_names,
    }
}

fn section_present(bundle: &SnapshotBundle, section: Section) -> bool {
    match section {
        Section::Settings => bundle.settings.is_some(),
        Section::Keybindings => bundle.keybindings.is_some(),
        Section::Queue => bundle.queue.is_some(),
        Section::Bookmarks => bundle.bookmarks.is_some(),
        Section::Collections => bundle.collections.is_some(),
        Section::SmartPlaylists => bundle.smart_playlists.is_some(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bookmarks::{media_key, AddBookmark};
    use crate::library_collections::SmartRule;
    use crate::smart_playlists::SmartPlaylist;
    use std::path::PathBuf;

    const SECRET: &str = "https://alice:hunter2@secret.test/v.mp4?token=abc123#frag";

    fn settings(volume: f32) -> Settings {
        Settings {
            volume,
            ..Settings::default()
        }
    }

    fn queue(items: &[&str]) -> QueueSnapshot {
        QueueSnapshot::new(items.iter().map(PathBuf::from).collect(), 0, 12.5, 1.25)
    }

    fn bookmarks(at: f64, label: &str) -> BookmarkStore {
        let mut store = BookmarkStore::new();
        store
            .add(
                &media_key("a.mp4"),
                AddBookmark {
                    position_seconds: at,
                    duration_seconds: None,
                    label: Some(label.into()),
                    created_at: 1,
                    chapter: None,
                },
            )
            .unwrap();
        store
    }

    fn collection(name: &str) -> CollectionLibrary {
        let mut library = CollectionLibrary::new();
        let id = library.create(name, "", "", "").unwrap();
        library.add_item(id, "a.mkv").unwrap();
        library
            .set_smart_rule(
                id,
                Some(SmartRule {
                    genres: vec!["Drama".into()],
                    ..SmartRule::default()
                }),
            )
            .unwrap();
        library
    }

    fn playlist(name: &str) -> Vec<SmartPlaylist> {
        vec![SmartPlaylist::new(name)]
    }

    fn full_input() -> SnapshotInput {
        SnapshotInput {
            settings: Some(settings(0.4)),
            keybindings: Some(BTreeMap::from([(
                "screenshot".to_owned(),
                vec!["F12".to_owned()],
            )])),
            queue: Some(queue(&["a.mp4", "b.mp4"])),
            bookmarks: Some(bookmarks(10.0, "intro")),
            collections: Some(collection("Favorites")),
            smart_playlists: Some(playlist("Recent")),
            extras: BTreeMap::new(),
        }
    }

    fn parse_bundle(text: &str) -> serde_json::Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn export_import_roundtrip_preserves_every_section() {
        let input = full_input();
        let text = export(&input).unwrap();
        let value = parse_bundle(&text);
        assert_eq!(value["version"], BUNDLE_VERSION);
        for section in Section::ALL {
            assert!(value.get(section.label()).is_some(), "missing {section:?}");
        }

        let (restored, plan) =
            import(&text, &SnapshotInput::default(), ImportOptions::default()).unwrap();
        assert_eq!(restored.settings, input.settings);
        assert_eq!(restored.keybindings, input.keybindings);
        assert_eq!(restored.queue, input.queue);
        assert_eq!(restored.bookmarks, input.bookmarks);
        assert_eq!(restored.collections, input.collections);
        assert_eq!(restored.smart_playlists, input.smart_playlists);
        assert_eq!(plan.report.changed_sections.len(), Section::ALL.len());
        assert_eq!(
            export(&restored).unwrap(),
            text,
            "a second export must be byte-identical"
        );
    }

    #[test]
    fn partial_bundle_leaves_absent_sections_untouched() {
        let input = SnapshotInput {
            settings: Some(settings(0.7)),
            queue: Some(queue(&["only.mp4"])),
            ..SnapshotInput::default()
        };
        let text = export(&input).unwrap();
        let value = parse_bundle(&text);
        assert!(value.get("bookmarks").is_none());
        assert!(value.get("collections").is_none());

        let current = full_input();
        let (applied, plan) = import(&text, &current, ImportOptions::default()).unwrap();
        assert_eq!(applied.settings, input.settings);
        assert_eq!(applied.queue, input.queue);
        assert_eq!(applied.bookmarks, current.bookmarks);
        assert_eq!(applied.collections, current.collections);
        assert_eq!(
            plan.report.changed_sections,
            vec![Section::Settings, Section::Queue]
        );
    }

    #[test]
    fn invalid_and_oversized_bundles_are_rejected() {
        let text = export(&full_input()).unwrap();
        assert!(plan_import(
            "{ not json",
            &SnapshotInput::default(),
            ImportOptions::default()
        )
        .is_err());

        let mut value = parse_bundle(&text);
        value["version"] = serde_json::json!(99);
        let error = plan_import(
            &value.to_string(),
            &SnapshotInput::default(),
            ImportOptions::default(),
        )
        .unwrap_err();
        assert!(error.contains("unsupported snapshot version"), "{error}");

        let mut value = parse_bundle(&text);
        value["queue"]["speed"] = serde_json::json!(0.0);
        assert!(plan_import(
            &value.to_string(),
            &SnapshotInput::default(),
            ImportOptions::default()
        )
        .is_err());

        let mut value = parse_bundle(&text);
        value["bookmarks"]["media"] = serde_json::json!({"a.mp4": "not-an-array"});
        assert!(plan_import(
            &value.to_string(),
            &SnapshotInput::default(),
            ImportOptions::default()
        )
        .is_err());

        let oversized = format!(
            "{{\"version\":{BUNDLE_VERSION},\"padding\":\"{}\"}}",
            "x".repeat(MAX_BUNDLE_BYTES)
        );
        let error = plan_import(
            &oversized,
            &SnapshotInput::default(),
            ImportOptions::default(),
        )
        .unwrap_err();
        assert!(error.contains("limit"), "{error}");
    }

    #[test]
    fn network_urls_and_secret_keys_are_redacted_on_export_and_import() {
        let mut input = full_input();
        let mut settings = settings(0.5);
        settings.last_playlist = vec![SECRET.into(), "https://example.test/public.mp4".into()];
        settings
            .extras
            .insert("api_token".into(), serde_json::json!("leak-me"));
        input.settings = Some(settings);
        input.queue = Some(queue(&[SECRET]));

        let text = export(&input).unwrap();
        for needle in ["alice", "hunter2", "token=abc123", "leak-me", "api_token"] {
            assert!(!text.contains(needle), "bundle leaked {needle}");
        }
        let value = parse_bundle(&text);
        assert_eq!(
            value["settings"]["last_playlist"][0],
            "https://secret.test/v.mp4"
        );
        assert_eq!(
            value["settings"]["last_playlist"][1],
            "https://example.test/public.mp4"
        );
        assert_eq!(value["queue"]["items"][0], "https://secret.test/v.mp4");

        // A hostile incoming document is redacted before it is validated.
        let mut hostile = parse_bundle(&text);
        hostile["queue"]["items"][0] = serde_json::json!(SECRET);
        hostile["settings"]["password"] = serde_json::json!("hunter2");
        let (applied, _) = import(
            &hostile.to_string(),
            &SnapshotInput::default(),
            ImportOptions::default(),
        )
        .unwrap();
        let text = export(&applied).unwrap();
        assert!(!text.contains("hunter2"));
        assert!(!text.contains("token=abc123"));
    }

    #[test]
    fn merge_overlays_while_replace_overwrites() {
        let current = full_input();
        let mut incoming = SnapshotInput {
            settings: Some(settings(0.9)),
            keybindings: Some(BTreeMap::from([(
                "quit".to_owned(),
                vec!["Ctrl+Q".to_owned()],
            )])),
            queue: Some(queue(&["c.mp4"])),
            bookmarks: Some(bookmarks(20.0, "middle")),
            collections: Some(collection("Favorites")),
            smart_playlists: Some(playlist("Latest")),
            extras: BTreeMap::new(),
        };
        incoming
            .collections
            .as_mut()
            .unwrap()
            .create("Other", "", "", "")
            .unwrap();
        let text = export(&incoming).unwrap();

        let (replaced, _) = import(&text, &current, ImportOptions::default()).unwrap();
        assert_eq!(replaced.settings, incoming.settings);
        assert_eq!(replaced.queue, incoming.queue);
        assert_eq!(replaced.bookmarks, incoming.bookmarks);
        assert_eq!(replaced.keybindings, incoming.keybindings);
        assert_eq!(replaced.smart_playlists, incoming.smart_playlists);

        let (merged, _) = import(
            &text,
            &current,
            ImportOptions {
                policy: ImportPolicy::Merge,
                unknown: UnknownPolicy::Reject,
            },
        )
        .unwrap();
        // Settings merge: incoming wins only on keys it actually carries.
        assert_eq!(merged.settings.as_ref().unwrap().volume, 0.9);
        assert_eq!(
            merged.settings.as_ref().unwrap().preferred_audio_language,
            current.settings.as_ref().unwrap().preferred_audio_language
        );
        // Keybindings and queue are unions; collections keep both names.
        assert_eq!(merged.keybindings.as_ref().unwrap().len(), 2);
        assert_eq!(merged.queue.as_ref().unwrap().items.len(), 3);
        assert_eq!(
            merged
                .bookmarks
                .as_ref()
                .unwrap()
                .list(&media_key("a.mp4"))
                .len(),
            2
        );
        assert_eq!(merged.collections.as_ref().unwrap().collections().len(), 2);
        let names: Vec<_> = merged
            .smart_playlists
            .as_ref()
            .unwrap()
            .iter()
            .map(|p| p.name.clone())
            .collect();
        assert_eq!(names, vec!["Recent", "Latest"]);
    }

    #[test]
    fn conflict_report_counts_changes_before_import() {
        let current = full_input();
        let incoming = SnapshotInput {
            settings: Some(settings(0.9)),
            keybindings: Some(BTreeMap::from([(
                "screenshot".to_owned(),
                vec!["F11".to_owned()],
            )])),
            queue: Some(queue(&["a.mp4"])),
            bookmarks: Some(bookmarks(20.0, "different")),
            collections: Some(collection("Favorites")),
            smart_playlists: Some(playlist("Recent")),
            extras: BTreeMap::new(),
        };
        let text = export(&incoming).unwrap();
        let plan = plan_import(&text, &current, ImportOptions::default()).unwrap();
        assert_eq!(
            plan.report.changed_sections,
            vec![
                Section::Settings,
                Section::Keybindings,
                Section::Queue,
                Section::Bookmarks,
            ]
        );
        assert_eq!(plan.report.counts[&Section::Keybindings].conflicts, 1);
        assert_eq!(plan.report.counts[&Section::Queue].conflicts, 1);
        assert_eq!(plan.report.counts[&Section::Bookmarks].conflicts, 1);
        assert_eq!(plan.report.counts[&Section::Collections].conflicts, 1);
        assert_eq!(plan.report.counts[&Section::SmartPlaylists].conflicts, 1);
        assert_eq!(
            plan.report.total_conflicts,
            plan.report
                .counts
                .values()
                .map(|count| count.conflicts)
                .sum::<usize>()
        );
        assert_eq!(
            current.settings,
            full_input().settings,
            "planning must not mutate"
        );
    }

    #[test]
    fn unknown_fields_are_rejected_or_preserved_per_policy() {
        let mut value = parse_bundle(&export(&full_input()).unwrap());
        value["future_section"] = serde_json::json!({"enabled": true});
        value["queue"]["future_field"] = serde_json::json!(42);
        let text = value.to_string();
        let error =
            plan_import(&text, &SnapshotInput::default(), ImportOptions::default()).unwrap_err();
        assert!(error.contains("future_section"), "{error}");
        assert!(error.contains("queue.future_field"), "{error}");

        let options = ImportOptions {
            policy: ImportPolicy::Replace,
            unknown: UnknownPolicy::Preserve,
        };
        let (applied, plan) = import(&text, &SnapshotInput::default(), options).unwrap();
        assert_eq!(plan.bundle.extras["future_section"]["enabled"], true);
        assert_eq!(
            plan.bundle.queue.as_ref().unwrap().extras["future_field"],
            42
        );
        assert_eq!(applied.extras, plan.bundle.extras);
        let reexported = parse_bundle(&export(&applied).unwrap());
        assert_eq!(reexported["future_section"]["enabled"], true);
    }

    #[test]
    fn backup_plan_lists_every_replaced_section_and_only_changed_merges() {
        let text = export(&full_input()).unwrap();
        let replace =
            plan_import(&text, &SnapshotInput::default(), ImportOptions::default()).unwrap();
        assert_eq!(replace.backup.sections, Section::ALL);
        assert_eq!(replace.backup.suggested_names.len(), Section::ALL.len());
        assert_eq!(replace.backup.suggested_names[0], "settings.json.bak");

        let options = ImportOptions {
            policy: ImportPolicy::Merge,
            unknown: UnknownPolicy::Reject,
        };
        let merge = plan_import(&text, &full_input(), options).unwrap();
        assert!(
            merge.backup.sections.is_empty(),
            "identical merge needs no backup"
        );
        assert!(merge.backup.suggested_names.is_empty());

        let current = SnapshotInput {
            settings: Some(settings(0.1)),
            ..SnapshotInput::default()
        };
        let merge = plan_import(&text, &current, options).unwrap();
        assert_eq!(merge.backup.sections, Section::ALL.to_vec());
        assert_eq!(merge.backup.suggested_names.len(), Section::ALL.len());
    }

    #[test]
    fn redaction_of_paths_and_magnets_is_idempotent() {
        for raw in [
            "https://alice:hunter2@secret.test/v.mp4?token=abc#frag",
            "magnet:?xt=urn:btih:secret",
            "\\\\alice:hunter2@server\\private\\clip.mkv",
            "//alice:hunter2@server/share/clip.mkv",
            "plain.mkv",
        ] {
            let once = redact_string(raw);
            assert_eq!(redact_string(&once), once);
            assert!(!once.contains("hunter2"));
            assert!(!once.contains("token="));
            assert!(!once.contains("btih:secret"));
        }
    }

    #[test]
    fn every_whitespace_separated_credential_is_redacted() {
        let raw = r"https://alice:hunter2@one.test/a.mp4?token=one magnet:?xt=urn:btih:secret&dn=movie \\bob:pw@server\private\clip.mkv //carol:pass@files.test/share/plain.mkv https://plain.test/public.mp4";
        let clean = redact_string(raw);
        assert_eq!(
            clean,
            r"https://one.test/a.mp4 magnet: \\server\private\clip.mkv //files.test/share/plain.mkv https://plain.test/public.mp4"
        );
        for needle in [
            "hunter2",
            "token=one",
            "btih:secret",
            "bob:pw",
            "carol:pass",
        ] {
            assert!(!clean.contains(needle), "leaked {needle}");
        }
        assert_eq!(redact_string(&clean), clean);

        // Separators survive byte-for-byte.
        let spaced = "a  https://u:p@host.test/x\nb";
        assert_eq!(redact_string(spaced), "a  https://host.test/x\nb");
    }

    #[test]
    fn secret_key_spelling_variants_drop_the_whole_entry() {
        let value = serde_json::json!({
            "api-token": "leak-api-token",
            "Access Token": "leak-access-token",
            "auth_token": "leak-auth-token",
            "AUTH": "leak-auth",
            "api_key": "leak-api-key",
            "secret-key": "leak-secret-key",
            "COOKIE": "leak-cookie",
            "x_PASSWORD": "leak-password",
            "ytdlp_cookies_from_browser": "chrome",
            "credential_key": "proxy-ref",
            "nested": {"proxy-authorization": "leak-nested", "volume": 0.5},
            "volume": 0.5,
        });
        let redacted = redacted_value(value);
        let text = redacted.to_string();
        for needle in [
            "leak-api-token",
            "leak-access-token",
            "leak-auth-token",
            "leak-auth",
            "leak-api-key",
            "leak-secret-key",
            "leak-cookie",
            "leak-password",
            "leak-nested",
            "api-token",
            "Access Token",
            "proxy-authorization",
        ] {
            assert!(!text.contains(needle), "bundle leaked {needle}");
        }
        assert_eq!(redacted["ytdlp_cookies_from_browser"], "chrome");
        assert_eq!(redacted["credential_key"], "proxy-ref");
        assert_eq!(redacted["nested"]["volume"], 0.5);
    }

    #[test]
    fn multiple_urls_and_forward_slash_unc_are_redacted_in_a_bundle() {
        let mut input = full_input();
        let mut settings = settings(0.5);
        settings.last_playlist = vec![
            r"https://alice:hunter2@one.test/a.mp4?token=one".into(),
            r"//bob:pw@server/share/clip.mkv".into(),
            r"magnet:?xt=urn:btih:secret&dn=movie".into(),
        ];
        input.settings = Some(settings);

        let text = export(&input).unwrap();
        for needle in ["hunter2", "token=one", "bob:pw", "btih:secret", "dn=movie"] {
            assert!(!text.contains(needle), "bundle leaked {needle}");
        }
        let value = parse_bundle(&text);
        assert_eq!(
            value["settings"]["last_playlist"][0],
            "https://one.test/a.mp4"
        );
        assert_eq!(
            value["settings"]["last_playlist"][1],
            "//server/share/clip.mkv"
        );
        assert_eq!(value["settings"]["last_playlist"][2], "magnet:");
    }
}
