//! UI-free, I/O-free migration of persisted `Settings` JSON.
//!
//! The caller owns the file: read it, call [`dry_run`] to inspect the plan,
//! copy the original to the [`BackupPlan`] destination when
//! [`BackupPlan::needed`] is true, then write [`MigrationOutput::json`] with
//! the caller's atomic save. Nothing here reads or writes files and no GPUI
//! types appear in this module.
//!
//! Unknown keys are never dropped. They stay at the top level of the migrated
//! JSON and `Settings` retains them in its flattened `extras` map; values the
//! current schema cannot use are moved to `legacy_*` keys rather than deleted.

use std::collections::BTreeSet;
use std::fmt;

use serde_json::{json, Map, Number, Value};

use crate::keymap::{Action, Binding};
use crate::mpv::RESERVED;
use crate::settings::SCHEMA_VERSION;

/// Version of files written before `schema_version` existed.
pub const LEGACY_VERSION: u32 = 0;
/// Suffix of the pre-migration copy the caller should make before writing.
pub const BACKUP_SUFFIX: &str = ".bak";

pub type Result<T> = std::result::Result<T, MigrationError>;

/// Why a document could not be migrated. Messages never echo file contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MigrationError {
    /// Malformed, truncated or non-object JSON.
    Corrupt(String),
    /// `schema_version` is not an unsigned 32-bit integer.
    InvalidVersion(&'static str),
    /// A newer build wrote the file; leave it exactly as found.
    Future { found: u32, supported: u32 },
    /// Internal gap in the migration chain; leave the file untouched.
    MissingStep { from: u32 },
}

impl fmt::Display for MigrationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Corrupt(detail) => write!(f, "invalid settings JSON: {detail}"),
            Self::InvalidVersion(detail) => {
                write!(f, "invalid settings schema version: {detail}")
            }
            Self::Future { found, supported } => write!(
                f,
                "settings schema {found} is newer than supported {supported}; left untouched"
            ),
            Self::MissingStep { from } => {
                write!(f, "no migration step from schema {from}; left untouched")
            }
        }
    }
}

impl std::error::Error for MigrationError {}

impl From<serde_json::Error> for MigrationError {
    fn from(error: serde_json::Error) -> Self {
        Self::Corrupt(error.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// `schema_version` was added or advanced.
    VersionSet,
    /// A value was rewritten into the current shape.
    Normalized,
    /// An absent field received its documented default.
    Defaulted,
    /// An mpv option owned by Nova was removed from the active map.
    RemovedReserved,
    /// A value the current schema cannot use was moved aside.
    InvalidValue,
    /// The original value is still available under a `legacy_*` key.
    LegacyPreserved,
}

/// One documented change. `path` names a key, never a value, so reports are
/// safe to log or include in diagnostics.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
    pub step: &'static str,
    pub path: String,
    pub kind: ChangeKind,
    pub detail: &'static str,
}

/// What the caller must do before writing migrated JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BackupPlan {
    /// True when at least one change would be applied.
    pub needed: bool,
    /// Suffix for the sibling copy, e.g. `settings.json.bak`.
    pub suffix: &'static str,
}

impl BackupPlan {
    /// Pure filename derivation; the caller performs the actual copy.
    pub fn destination(&self, source: &str) -> Option<String> {
        self.needed.then(|| format!("{source}{}", self.suffix))
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationReport {
    pub from_version: u32,
    pub to_version: u32,
    pub changes: Vec<Change>,
    pub backup: BackupPlan,
}

impl MigrationReport {
    pub fn is_noop(&self) -> bool {
        self.changes.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MigrationOutput {
    /// Pretty JSON, ready for the caller's atomic write.
    pub json: String,
    pub report: MigrationReport,
}

type StepFn = fn(&mut Map<String, Value>, &mut Vec<Change>);

struct Migration {
    from: u32,
    to: u32,
    steps: &'static [(&'static str, StepFn)],
}

/// Migration chain, applied in order. Add a step here when the schema changes;
/// older steps keep running against newer documents.
const MIGRATIONS: &[Migration] = &[Migration {
    from: LEGACY_VERSION,
    to: SCHEMA_VERSION,
    steps: &[
        ("resume_positions", normalize_resume_positions),
        ("mpv", cleanup_mpv_options),
        ("library", apply_library_defaults),
        ("keyboard_overrides", validate_keyboard_overrides),
    ],
}];

/// Inspect what [`migrate`] would change, without producing output JSON.
pub fn dry_run(json: &str) -> Result<MigrationReport> {
    run(json).map(|(_, report)| report)
}

/// Parse, migrate and serialize `json`. The caller still owns backup and write.
pub fn migrate(json: &str) -> Result<MigrationOutput> {
    let (root, report) = run(json)?;
    let json = serde_json::to_string_pretty(&Value::Object(root))
        .map_err(|e| MigrationError::Corrupt(format!("serialize migrated settings: {e}")))?;
    Ok(MigrationOutput { json, report })
}

fn run(json: &str) -> Result<(Map<String, Value>, MigrationReport)> {
    let value: Value = serde_json::from_str(json)?;
    let Value::Object(mut root) = value else {
        return Err(MigrationError::Corrupt(
            "top-level value must be an object".into(),
        ));
    };
    let from_version = read_version(&root)?;
    if from_version > SCHEMA_VERSION {
        return Err(MigrationError::Future {
            found: from_version,
            supported: SCHEMA_VERSION,
        });
    }

    let mut changes = Vec::new();
    let mut version = from_version;
    while version < SCHEMA_VERSION {
        let Some(migration) = MIGRATIONS.iter().find(|m| m.from == version) else {
            return Err(MigrationError::MissingStep { from: version });
        };
        for (_name, apply) in migration.steps {
            apply(&mut root, &mut changes);
        }
        version = migration.to;
    }
    if version != from_version {
        root.insert(
            "schema_version".into(),
            Value::Number(Number::from(u64::from(SCHEMA_VERSION))),
        );
        change(
            &mut changes,
            "version",
            "schema_version",
            ChangeKind::VersionSet,
            "set current schema version",
        );
    }

    let backup = BackupPlan {
        needed: version != from_version || !changes.is_empty(),
        suffix: BACKUP_SUFFIX,
    };
    let report = MigrationReport {
        from_version,
        to_version: version,
        changes,
        backup,
    };
    Ok((root, report))
}

fn read_version(root: &Map<String, Value>) -> Result<u32> {
    match root.get("schema_version") {
        None | Some(Value::Null) => Ok(LEGACY_VERSION),
        Some(Value::Number(number)) => number
            .as_u64()
            .and_then(|value| u32::try_from(value).ok())
            .ok_or(MigrationError::InvalidVersion(
                "expected an unsigned 32-bit integer",
            )),
        Some(_) => Err(MigrationError::InvalidVersion("expected a number")),
    }
}

fn change(
    changes: &mut Vec<Change>,
    step: &'static str,
    path: impl Into<String>,
    kind: ChangeKind,
    detail: &'static str,
) {
    changes.push(Change {
        step,
        path: path.into(),
        kind,
        detail,
    });
}

/// Move a value the current schema cannot use aside, keeping it in the JSON.
fn preserve(
    root: &mut Map<String, Value>,
    key: &str,
    path: &str,
    value: Value,
    changes: &mut Vec<Change>,
    step: &'static str,
    detail: &'static str,
) {
    let bucket = root.entry(key.to_owned()).or_insert_with(|| json!({}));
    if let Value::Object(map) = bucket {
        map.insert(path.to_owned(), value);
    }
    change(changes, step, path, ChangeKind::LegacyPreserved, detail);
}

fn merge_into(root: &mut Map<String, Value>, key: &str, values: Map<String, Value>) {
    let bucket = root.entry(key.to_owned()).or_insert_with(|| json!({}));
    if let Value::Object(map) = bucket {
        map.extend(values);
    }
}

/// Accept finite non-negative numbers, numeric strings and legacy
/// `{ position | pos | seconds: <number> }` objects.
fn number_value(value: &Value) -> Option<f64> {
    match value {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        Value::Object(map) => map
            .get("position")
            .or_else(|| map.get("pos"))
            .or_else(|| map.get("seconds"))
            .and_then(number_value),
        _ => None,
    }
    .filter(|number| number.is_finite() && *number >= 0.0)
}

fn normalize_number_map(
    root: &mut Map<String, Value>,
    key: &str,
    legacy_key: &str,
    step: &'static str,
    detail: &'static str,
    changes: &mut Vec<Change>,
) {
    let Some(value) = root.get(key).cloned() else {
        return;
    };
    let entries = match &value {
        Value::Object(entries) => entries.clone(),
        _ => {
            preserve(root, legacy_key, key, value, changes, step, detail);
            root.insert(key.to_owned(), json!({}));
            change(
                changes,
                step,
                key,
                ChangeKind::Defaulted,
                "empty number map",
            );
            return;
        }
    };

    let mut normalized = Map::new();
    let mut legacy = Map::new();
    for (name, entry) in entries {
        match number_value(&entry) {
            Some(number) => {
                let value = Value::Number(Number::from_f64(number).expect("finite number"));
                if entry != value {
                    change(
                        changes,
                        step,
                        format!("{key}.{name}"),
                        ChangeKind::Normalized,
                        "normalized numeric value",
                    );
                }
                normalized.insert(name, value);
            }
            None => {
                legacy.insert(name.clone(), entry);
                change(
                    changes,
                    step,
                    format!("{key}.{name}"),
                    ChangeKind::InvalidValue,
                    detail,
                );
            }
        }
    }
    if !legacy.is_empty() {
        merge_into(root, legacy_key, legacy);
        change(
            changes,
            step,
            legacy_key,
            ChangeKind::LegacyPreserved,
            detail,
        );
    }
    if Value::Object(normalized.clone()) != value {
        root.insert(key.to_owned(), Value::Object(normalized));
    }
}

fn normalize_resume_positions(root: &mut Map<String, Value>, changes: &mut Vec<Change>) {
    normalize_number_map(
        root,
        "resume_positions",
        "legacy_resume_positions",
        "resume_positions",
        "invalid resume position preserved",
        changes,
    );
}

fn cleanup_mpv_options(root: &mut Map<String, Value>, changes: &mut Vec<Change>) {
    const STEP: &str = "mpv";
    let Some(value) = root.get("mpv").cloned() else {
        return;
    };
    let entries = match value {
        Value::Object(entries) => entries,
        other => {
            preserve(
                root,
                "legacy_mpv",
                "mpv",
                other,
                changes,
                STEP,
                "unexpected mpv map shape",
            );
            root.insert("mpv".into(), json!({}));
            change(changes, STEP, "mpv", ChangeKind::Defaulted, "empty mpv map");
            return;
        }
    };

    let mut cleaned = Map::new();
    let mut reserved = Map::new();
    let mut changed = false;
    for (name, value) in entries {
        let bare = name.strip_prefix("--").unwrap_or(&name);
        if RESERVED
            .iter()
            .any(|option| option.eq_ignore_ascii_case(bare))
        {
            reserved.insert(name.clone(), value);
            change(
                changes,
                STEP,
                format!("mpv.{name}"),
                ChangeKind::RemovedReserved,
                "owned by Nova",
            );
            changed = true;
        } else if bare != name {
            cleaned.insert(bare.to_owned(), value);
            change(
                changes,
                STEP,
                format!("mpv.{name}"),
                ChangeKind::Normalized,
                "stripped legacy -- prefix",
            );
            changed = true;
        } else {
            cleaned.insert(name, value);
        }
    }
    if !reserved.is_empty() {
        merge_into(root, "legacy_mpv_reserved", reserved);
        change(
            changes,
            STEP,
            "legacy_mpv_reserved",
            ChangeKind::LegacyPreserved,
            "reserved mpv options retained",
        );
    }
    if changed {
        root.insert("mpv".into(), Value::Object(cleaned));
    }
}

fn apply_library_defaults(root: &mut Map<String, Value>, changes: &mut Vec<Change>) {
    const STEP: &str = "library";
    // Older builds grouped these under a `library` object; lift them when the
    // current flat field is absent, leaving the original object untouched.
    if let Some(Value::Object(legacy)) = root.get("library").cloned() {
        for key in ["recent_files", "recent_commands", "last_playlist"] {
            if let Some(value) = legacy
                .get(key)
                .filter(|_| matches!(root.get(key), None | Some(Value::Null)))
                .cloned()
            {
                root.insert(key.to_owned(), value);
                change(
                    changes,
                    STEP,
                    key,
                    ChangeKind::Normalized,
                    "lifted legacy library field",
                );
            }
        }
    }

    for key in ["recent_files", "recent_commands", "last_playlist"] {
        match root.get(key) {
            None | Some(Value::Null) => {
                root.insert(key.to_owned(), json!([]));
                change(changes, STEP, key, ChangeKind::Defaulted, "empty list");
            }
            Some(Value::Array(_)) => {}
            Some(value) => {
                let legacy_key = format!("legacy_{key}");
                preserve(
                    root,
                    &legacy_key,
                    key,
                    value.clone(),
                    changes,
                    STEP,
                    "expected a list",
                );
                root.insert(key.to_owned(), json!([]));
                change(changes, STEP, key, ChangeKind::Normalized, "empty list");
            }
        }
    }
    match root.get("last_playlist_index") {
        None | Some(Value::Null) => {
            root.insert("last_playlist_index".into(), json!(0));
            change(
                changes,
                STEP,
                "last_playlist_index",
                ChangeKind::Defaulted,
                "zero index",
            );
        }
        Some(Value::Number(number)) if number.as_u64().is_some() => {}
        Some(value) => {
            preserve(
                root,
                "legacy_last_playlist_index",
                "last_playlist_index",
                value.clone(),
                changes,
                STEP,
                "expected a non-negative integer",
            );
            root.insert("last_playlist_index".into(), json!(0));
            change(
                changes,
                STEP,
                "last_playlist_index",
                ChangeKind::Normalized,
                "zero index",
            );
        }
    }
    if !root.contains_key("resume_speeds") {
        root.insert("resume_speeds".into(), json!({}));
        change(
            changes,
            STEP,
            "resume_speeds",
            ChangeKind::Defaulted,
            "empty number map",
        );
    }
    normalize_number_map(
        root,
        "resume_speeds",
        "legacy_resume_speeds",
        STEP,
        "invalid resume speed preserved",
        changes,
    );
}

fn validate_keyboard_overrides(root: &mut Map<String, Value>, changes: &mut Vec<Change>) {
    const STEP: &str = "keyboard_overrides";
    // `keymap` is the older name; current overrides win on a duplicate action.
    let mut entries = Map::new();
    let mut found = false;
    for source in ["keymap", "keyboard_overrides"] {
        match root.get(source).cloned() {
            Some(Value::Object(map)) => {
                found = true;
                entries.extend(map);
            }
            Some(other) => {
                found = true;
                preserve(
                    root,
                    "legacy_keyboard_overrides",
                    source,
                    other,
                    changes,
                    STEP,
                    "unexpected overrides shape",
                );
            }
            None => {}
        }
    }
    if !found {
        return;
    }

    let mut valid = Map::new();
    let mut rejected = Map::new();
    let mut changed = root.contains_key("keymap");
    for (name, chords) in entries {
        let path = format!("keyboard_overrides.{name}");
        let Some(action) = Action::from_name(&name) else {
            rejected.insert(name, chords);
            change(
                changes,
                STEP,
                path,
                ChangeKind::InvalidValue,
                "unknown action",
            );
            changed = true;
            continue;
        };
        let Value::Array(list) = chords else {
            rejected.insert(name, chords);
            change(
                changes,
                STEP,
                path,
                ChangeKind::InvalidValue,
                "expected a list of chords",
            );
            changed = true;
            continue;
        };
        let original_len = list.len();
        let mut seen = BTreeSet::new();
        let mut kept = Vec::new();
        let mut bad = Vec::new();
        for chord in list {
            let Some(text) = chord.as_str() else {
                bad.push(chord);
                continue;
            };
            match Binding::parse(action, text) {
                Ok(binding) => {
                    let canonical = binding.format();
                    if canonical != text {
                        changed = true;
                    }
                    if seen.insert(canonical.clone()) {
                        kept.push(Value::String(canonical));
                    }
                    // A duplicate canonical chord is already represented by
                    // the kept entry, so nothing unique is lost here.
                }
                Err(_) => bad.push(chord),
            }
        }
        if kept.len() + bad.len() != original_len {
            change(
                changes,
                STEP,
                path,
                ChangeKind::Normalized,
                "invalid or duplicate chord",
            );
            changed = true;
        }
        if !bad.is_empty() {
            rejected.insert(name.clone(), Value::Array(bad));
            changed = true;
        }
        if !kept.is_empty() {
            valid.insert(name, Value::Array(kept));
        }
    }
    if !rejected.is_empty() {
        merge_into(root, "legacy_keyboard_overrides", rejected);
        change(
            changes,
            STEP,
            "legacy_keyboard_overrides",
            ChangeKind::LegacyPreserved,
            "invalid overrides retained",
        );
    }
    if changed {
        root.insert("keyboard_overrides".into(), Value::Object(valid));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;

    fn output(json: &str) -> MigrationOutput {
        migrate(json).expect("migration must succeed")
    }

    fn value(output: &MigrationOutput, key: &str) -> Value {
        serde_json::from_str::<Value>(&output.json)
            .unwrap()
            .get(key)
            .cloned()
            .unwrap_or(Value::Null)
    }

    #[test]
    fn absent_version_is_legacy_and_current_files_parse() {
        let legacy: Settings = serde_json::from_str(r#"{"volume":0.5}"#).unwrap();
        assert_eq!(legacy.schema_version, LEGACY_VERSION);
        assert_eq!(legacy.volume, 0.5);
        assert_eq!(Settings::default().schema_version, SCHEMA_VERSION);

        let result = output(r#"{"volume":0.5}"#);
        assert_eq!(result.report.from_version, LEGACY_VERSION);
        assert_eq!(result.report.to_version, SCHEMA_VERSION);
        assert_eq!(value(&result, "schema_version"), json!(SCHEMA_VERSION));
        assert_eq!(value(&result, "volume"), json!(0.5));
        let settings: Settings = serde_json::from_str(&result.json).unwrap();
        assert_eq!(settings.volume, 0.5);
        assert_eq!(settings.schema_version, SCHEMA_VERSION);
    }

    #[test]
    fn old_shapes_are_normalized_in_document_order() {
        let result = output(
            r#"{
                "resume_positions": {"a.mkv": "12.5", "bad.mkv": -3, "nested.mkv": {"position": 7}},
                "mpv": {"--hwdec": "yes", "script": "evil.lua", "vo": "gpu"},
                "library": {"recent_files": ["a.mkv"]},
                "keyboard_overrides": {"quit": ["ctrl+q", "Ctrl+Q", "Ctrl+Alt+Del"]},
                "keymap": {"screenshot": ["shift+F12"]}
            }"#,
        );
        let steps: Vec<&str> = result
            .report
            .changes
            .iter()
            .map(|change| change.step)
            .collect();
        let first = |step: &str| steps.iter().position(|s| *s == step).expect(step);
        assert!(first("resume_positions") < first("mpv"));
        assert!(first("mpv") < first("library"));
        assert!(first("library") < first("keyboard_overrides"));
        assert!(first("keyboard_overrides") < first("version"));

        assert_eq!(
            value(&result, "resume_positions"),
            json!({
                "a.mkv": 12.5,
                "nested.mkv": 7.0,
            })
        );
        assert_eq!(
            value(&result, "legacy_resume_positions"),
            json!({
                "bad.mkv": -3,
            })
        );
        assert_eq!(value(&result, "mpv"), json!({"hwdec": "yes"}));
        assert_eq!(
            value(&result, "legacy_mpv_reserved"),
            json!({
                "script": "evil.lua",
                "vo": "gpu",
            })
        );
        assert_eq!(value(&result, "recent_files"), json!(["a.mkv"]));
        assert_eq!(value(&result, "recent_commands"), json!([]));
        assert_eq!(value(&result, "resume_speeds"), json!({}));
        assert_eq!(value(&result, "last_playlist_index"), json!(0));
        assert_eq!(
            value(&result, "keyboard_overrides"),
            json!({
                "quit": ["Ctrl+Q"],
                "screenshot": ["Shift+F12"],
            })
        );
        assert_eq!(
            value(&result, "legacy_keyboard_overrides"),
            json!({
                "quit": ["Ctrl+Alt+Del"],
            })
        );
        let settings: Settings = serde_json::from_str(&result.json).unwrap();
        assert!(!settings.mpv.contains_key("script"));
        assert!(settings.extras.contains_key("legacy_mpv_reserved"));
    }

    #[test]
    fn unknown_fields_round_trip_through_settings_extras() {
        let result = output(r#"{"future_setting":{"nested":[1,2]},"volume":0.7}"#);
        assert_eq!(value(&result, "future_setting"), json!({"nested": [1, 2]}));
        let settings: Settings = serde_json::from_str(&result.json).unwrap();
        assert_eq!(settings.extras["future_setting"], json!({"nested": [1, 2]}));
        let saved = serde_json::to_string(&settings).unwrap();
        let again: Settings = serde_json::from_str(&saved).unwrap();
        assert_eq!(again.extras["future_setting"], json!({"nested": [1, 2]}));
    }

    #[test]
    fn migration_is_idempotent_and_dry_run_matches_migrate() {
        let input = r#"{"resume_positions":{"a":"3"},"mpv":{"--vo":"gpu"}}"#;
        let first = output(input);
        let second = output(&first.json);
        assert!(second.report.is_noop(), "{:?}", second.report.changes);
        assert_eq!(second.json, first.json);
        assert_eq!(dry_run(input).unwrap(), first.report);
        assert_eq!(dry_run(&first.json).unwrap(), second.report);
        assert!(!second.report.backup.needed);
    }

    #[test]
    fn current_version_is_a_noop_without_inventing_fields() {
        let result = output(r#"{"schema_version":1,"volume":0.4}"#);
        assert!(result.report.is_noop());
        assert!(!result.report.backup.needed);
        assert_eq!(result.report.backup.destination("settings.json"), None);
        assert_eq!(value(&result, "recent_files"), Value::Null);
        assert_eq!(value(&result, "volume"), json!(0.4));
    }

    #[test]
    fn backup_plan_names_the_sibling_copy() {
        let plan = output("{}").report.backup;
        assert!(plan.needed);
        assert_eq!(plan.suffix, BACKUP_SUFFIX);
        assert_eq!(
            plan.destination("C:\\appdata\\settings.json"),
            Some(format!("C:\\appdata\\settings.json{BACKUP_SUFFIX}"))
        );
    }

    #[test]
    fn corrupt_and_partial_json_are_rejected_without_echoing_values() {
        let secret = "top-secret-value";
        for input in [
            "",
            "{ this is not json",
            r#"{"api_key":"top-secret-value","schema_version":"#,
            "[]",
            "null",
            "42",
        ] {
            let error = migrate(input).expect_err("invalid JSON must be rejected");
            let message = error.to_string();
            assert!(!message.contains(secret), "{message}");
            if !input.is_empty() {
                assert!(!message.contains(input), "{message}");
            }
            assert!(matches!(error, MigrationError::Corrupt(_)), "{error}");
        }
    }

    #[test]
    fn invalid_versions_are_rejected_safely() {
        for input in [
            r#"{"schema_version":-1}"#,
            r#"{"schema_version":1.5}"#,
            r#"{"schema_version":"1"}"#,
            r#"{"schema_version":true}"#,
            r#"{"schema_version":4294967296}"#,
        ] {
            let error = migrate(input).expect_err("invalid version must be rejected");
            assert!(
                matches!(error, MigrationError::InvalidVersion(_)),
                "{error}"
            );
        }
    }

    #[test]
    fn future_version_is_refused_and_left_untouched() {
        let input = r#"{"schema_version":99,"volume":0.5}"#;
        let error = migrate(input).expect_err("future schema must be refused");
        assert_eq!(
            error,
            MigrationError::Future {
                found: 99,
                supported: SCHEMA_VERSION,
            }
        );
        assert!(dry_run(input).is_err());
        assert!(!error.to_string().contains("0.5"));
    }

    #[test]
    fn migration_chain_ends_at_the_supported_version() {
        assert_eq!(MIGRATIONS.last().unwrap().to, SCHEMA_VERSION);
        assert_eq!(MIGRATIONS.first().unwrap().from, LEGACY_VERSION);
    }
}
