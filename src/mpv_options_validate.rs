//! UI-free validation and repair for the saved `Settings.mpv` option table.
//!
//! Names and values are checked against the generated
//! [`crate::mpv_options::MPV_OPTIONS`] table; launch-owned names come from
//! [`crate::mpv::RESERVED`]. Nothing here touches GPUI, the filesystem or an
//! mpv process. `repair` is a pure dry run: it returns the repaired map plus a
//! diff, and the caller decides whether to `apply` it. Reserved rows are
//! reported but copied through untouched — the launch path owns them.
//!
//! "Reset to default" means removing the row so mpv's own default applies,
//! matching `settings_editor::reset_row`.

use std::collections::BTreeMap;

use crate::mpv::RESERVED;
use crate::mpv_options::{MpvOption, MPV_OPTIONS};
use crate::mpv_profiles::{self, OptionDiff, ProfileLibrary};
use crate::settings::Settings;
use crate::settings_editor::{MAX_KEY_BYTES, MAX_VALUE_BYTES};

/// Edit distance at or below which a typo gets a suggestion.
const RENAME_DISTANCE: usize = 3;
/// Most suggestions attached to one issue.
const MAX_SUGGESTIONS: usize = 3;

/// What is wrong with one saved row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IssueKind {
    /// Nova owns the name; left for the launch path to resolve.
    Reserved,
    /// No metadata row matches this spelling.
    UnknownKey,
    /// Known option written with the wrong spelling/case.
    RenamedKey,
    /// Value is malformed, oversized, out of range or wrong for a flag.
    InvalidValue,
    /// Value is not one of the metadata choices.
    ChoiceMismatch,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Issue {
    pub key: String,
    pub kind: IssueKind,
    pub detail: String,
    pub suggestions: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ValidationReport {
    pub issues: Vec<Issue>,
}

impl ValidationReport {
    pub fn is_clean(&self) -> bool {
        self.issues.is_empty()
    }

    pub fn has(&self, kind: IssueKind) -> bool {
        self.issues.iter().any(|issue| issue.kind == kind)
    }
}

/// Validate a saved option map without changing it.
pub fn validate(options: &BTreeMap<String, String>) -> ValidationReport {
    let mut issues = Vec::new();
    for (key, value) in options {
        if is_reserved(key) {
            issues.push(Issue {
                key: key.clone(),
                kind: IssueKind::Reserved,
                detail: "owned by Nova; left to the launch path".into(),
                suggestions: Vec::new(),
            });
            continue;
        }
        if malformed_key(key) {
            issues.push(Issue {
                key: key.clone(),
                kind: IssueKind::UnknownKey,
                detail: format!("invalid mpv option name: {key:?}"),
                suggestions: Vec::new(),
            });
            continue;
        }
        let Some(option) = MPV_OPTIONS
            .iter()
            .find(|option| option.name.eq_ignore_ascii_case(key))
        else {
            let suggestions = key_suggestions(key);
            let detail = if suggestions.is_empty() {
                "unknown mpv option".to_owned()
            } else {
                format!(
                    "unknown mpv option; closest known option is {}",
                    suggestions[0]
                )
            };
            issues.push(Issue {
                key: key.clone(),
                kind: IssueKind::UnknownKey,
                detail,
                suggestions,
            });
            continue;
        };
        if option.name != key {
            issues.push(Issue {
                key: key.clone(),
                kind: IssueKind::RenamedKey,
                detail: format!("canonical spelling is {}", option.name),
                suggestions: vec![option.name.to_owned()],
            });
        }
        if let Some((kind, detail, suggestions)) = validate_value(option, value) {
            issues.push(Issue {
                key: key.clone(),
                kind,
                detail,
                suggestions,
            });
        }
    }
    ValidationReport { issues }
}

/// Validate the mpv table of a `Settings` snapshot.
pub fn validate_settings(settings: &Settings) -> ValidationReport {
    validate(&settings.mpv)
}

fn is_reserved(name: &str) -> bool {
    RESERVED
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
}

fn malformed_key(key: &str) -> bool {
    key.is_empty()
        || key.len() > MAX_KEY_BYTES
        || key.contains('=')
        || key
            .chars()
            .any(|character| character.is_control() || character.is_whitespace())
}

fn validate_value(option: &MpvOption, value: &str) -> Option<(IssueKind, String, Vec<String>)> {
    if value.len() > MAX_VALUE_BYTES {
        return Some((
            IssueKind::InvalidValue,
            format!("value exceeds {MAX_VALUE_BYTES} bytes"),
            Vec::new(),
        ));
    }
    if value.chars().any(char::is_control) {
        return Some((
            IssueKind::InvalidValue,
            "value contains a control character".into(),
            Vec::new(),
        ));
    }
    if !option.choices.is_empty() && !option.choices.contains(&value) {
        return Some((
            IssueKind::ChoiceMismatch,
            format!(
                "{} expects one of: {}",
                option.name,
                option.choices.join(", ")
            ),
            choice_suggestions(option, value),
        ));
    }
    if !option.takes_value && !value.is_empty() && !is_bool_word(value) {
        return Some((
            IssueKind::InvalidValue,
            format!("{} is a flag; use yes/no or leave it empty", option.name),
            vec!["yes".into(), "no".into()],
        ));
    }
    if let Some((low, high)) = numeric_bounds(option.arg) {
        // Non-numeric strings are often mpv keywords (auto/no/inf); only
        // numbers can be judged against a metadata range.
        if let Ok(number) = value.parse::<f64>() {
            if !(low..=high).contains(&number) {
                return Some((
                    IssueKind::InvalidValue,
                    format!("{} expects {low}..{high}", option.name),
                    Vec::new(),
                ));
            }
        }
    }
    None
}

fn is_bool_word(value: &str) -> bool {
    matches!(
        value.to_ascii_lowercase().as_str(),
        "yes" | "no" | "true" | "false" | "on" | "off" | "1" | "0"
    )
}

/// Read a pure numeric `<min-max>` / `<min..max>` argument hint.
fn numeric_bounds(arg: &str) -> Option<(f64, f64)> {
    let hint = arg.strip_prefix('<')?.strip_suffix('>')?;
    let (low, high) = if let Some((low, high)) = hint.split_once("..") {
        (low, high)
    } else {
        let dash = hint.char_indices().skip(1).find(|(_, c)| *c == '-')?.0;
        (&hint[..dash], &hint[dash + 1..])
    };
    Some((low.parse().ok()?, high.parse().ok()?))
}

fn edit_distance(left: &str, right: &str) -> usize {
    let left: Vec<char> = left.chars().collect();
    let right: Vec<char> = right.chars().collect();
    let mut previous: Vec<usize> = (0..=right.len()).collect();
    let mut current = vec![0; right.len() + 1];
    for (row, a) in left.iter().enumerate() {
        current[0] = row + 1;
        for (column, b) in right.iter().enumerate() {
            current[column + 1] = (previous[column + 1] + 1)
                .min(current[column] + 1)
                .min(previous[column] + usize::from(a != b));
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn key_suggestions(key: &str) -> Vec<String> {
    let lower = key.to_ascii_lowercase();
    let mut ranked: Vec<(usize, &'static str)> = MPV_OPTIONS
        .iter()
        .filter_map(|option| {
            let distance = edit_distance(&lower, &option.name.to_ascii_lowercase());
            (distance <= RENAME_DISTANCE).then_some((distance, option.name))
        })
        .collect();
    ranked.sort_by_key(|(distance, name)| (*distance, *name));
    ranked
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(_, name)| name.to_owned())
        .collect()
}

fn choice_suggestions(option: &MpvOption, value: &str) -> Vec<String> {
    let lower = value.to_ascii_lowercase();
    let mut ranked: Vec<(usize, &str)> = option
        .choices
        .iter()
        .map(|choice| (edit_distance(&lower, &choice.to_ascii_lowercase()), *choice))
        .collect();
    ranked.sort_by_key(|(distance, choice)| (*distance, *choice));
    ranked
        .into_iter()
        .take(MAX_SUGGESTIONS)
        .map(|(_, choice)| choice.to_owned())
        .collect()
}

/// Which repairs the caller allows. Disabled modes leave the row as saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RepairOptions {
    pub drop_unknown: bool,
    pub reset_invalid: bool,
    pub canonicalize_keys: bool,
}

impl RepairOptions {
    pub fn all() -> Self {
        Self {
            drop_unknown: true,
            reset_invalid: true,
            canonicalize_keys: true,
        }
    }
}

/// Pure result of a repair: the new map, its diff and untouched reserved rows.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RepairReport {
    pub repaired: BTreeMap<String, String>,
    pub diff: OptionDiff,
    pub skipped_reserved: Vec<String>,
}

impl RepairReport {
    pub fn changed(&self) -> bool {
        !self.diff.is_empty()
    }

    /// Replace `Settings.mpv` in memory; saving remains the caller's job.
    pub fn apply(&self, settings: &mut Settings) {
        settings.mpv = self.repaired.clone();
    }
}

/// Dry-run repair. Reserved rows are always copied through verbatim.
pub fn repair(options: &BTreeMap<String, String>, modes: RepairOptions) -> RepairReport {
    let issues = validate(options).issues;
    let mut repaired = BTreeMap::new();
    let mut skipped_reserved = Vec::new();
    for (key, value) in options {
        let row: Vec<&Issue> = issues.iter().filter(|issue| issue.key == *key).collect();
        if row.iter().any(|issue| issue.kind == IssueKind::Reserved) {
            repaired.insert(key.clone(), value.clone());
            skipped_reserved.push(key.clone());
            continue;
        }
        let value_invalid = row.iter().any(|issue| {
            matches!(
                issue.kind,
                IssueKind::InvalidValue | IssueKind::ChoiceMismatch
            )
        });
        if value_invalid && modes.reset_invalid {
            continue;
        }
        if modes.canonicalize_keys {
            if let Some(rename) = row.iter().find(|issue| issue.kind == IssueKind::RenamedKey) {
                if let Some(canonical) = rename.suggestions.first() {
                    // A canonical spelling already in the map wins.
                    if !repaired.contains_key(canonical) {
                        repaired.insert(canonical.clone(), value.clone());
                    }
                    continue;
                }
            }
        }
        if modes.drop_unknown && row.iter().any(|issue| issue.kind == IssueKind::UnknownKey) {
            continue;
        }
        repaired.insert(key.clone(), value.clone());
    }
    RepairReport {
        diff: mpv_profiles::diff_options(options, &repaired),
        repaired,
        skipped_reserved,
    }
}

/// One saved row shadowed by a profile or built-in preset.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileConflict {
    pub profile: String,
    pub key: String,
    pub saved: String,
    pub preset: String,
}

/// Saved values that a profile would override at launch (base < profile).
pub fn profile_conflicts(
    options: &BTreeMap<String, String>,
    library: &ProfileLibrary,
) -> Vec<ProfileConflict> {
    let mut conflicts = Vec::new();
    for profile in library.profiles() {
        for (key, value) in options {
            let Some((_, preset)) = profile
                .options()
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
            else {
                continue;
            };
            if !preset.eq_ignore_ascii_case(value) {
                conflicts.push(ProfileConflict {
                    profile: profile.name().to_owned(),
                    key: key.clone(),
                    saved: value.clone(),
                    preset: preset.clone(),
                });
            }
        }
    }
    conflicts
}

/// Options the launch path would pass, mirroring `mpv::open_normalized`:
/// reserved and empty rows are skipped and the map order is deterministic.
pub fn launch_args(options: &BTreeMap<String, String>) -> Vec<String> {
    options
        .iter()
        .filter(|(key, value)| !value.is_empty() && !is_reserved(key))
        .map(|(key, value)| format!("--{key}={value}"))
        .collect()
}

/// Launch preview after the selected profile is layered over saved options.
pub fn launch_args_preview(
    options: &BTreeMap<String, String>,
    library: &ProfileLibrary,
) -> Result<Vec<String>, String> {
    Ok(launch_args(
        &library.effective_options(options, &BTreeMap::new())?,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(entries: &[(&str, &str)]) -> BTreeMap<String, String> {
        entries
            .iter()
            .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
            .collect()
    }

    #[test]
    fn valid_rows_are_clean_including_flags_and_plain_values() {
        let saved = map(&[
            ("audio-buffer", "0.25"),
            ("hwdec", "auto-safe"),
            ("sub-ass-override", "scale"),
            ("deband", "yes"),
        ]);
        assert!(validate(&saved).is_clean());
    }

    #[test]
    fn choice_mismatch_and_invalid_values_report_suggestions() {
        let saved = map(&[
            ("deinterlace", "maybe"),
            ("ad-lavc-threads", "99"),
            ("audio-buffer", "line\nbreak"),
            ("audio-client-name", &"x".repeat(MAX_VALUE_BYTES + 1)),
        ]);
        let report = validate(&saved);
        assert!(report.has(IssueKind::ChoiceMismatch));
        assert_eq!(report.issues.len(), 4);
        let choice = report
            .issues
            .iter()
            .find(|issue| issue.key == "deinterlace")
            .unwrap();
        assert_eq!(choice.kind, IssueKind::ChoiceMismatch);
        assert!(choice.suggestions.contains(&"yes".to_owned()));
        assert!(choice.detail.contains("yes"));

        let range = report
            .issues
            .iter()
            .find(|issue| issue.key == "ad-lavc-threads" && issue.kind == IssueKind::InvalidValue)
            .unwrap();
        assert!(range.detail.contains("0..16"));
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.detail.contains("control character")));
        assert!(report
            .issues
            .iter()
            .any(|issue| issue.detail.contains("exceeds")));
    }

    #[test]
    fn unknown_keys_suggest_close_names_but_are_never_canonicalized_automatically() {
        let saved = map(&[("totally-made-up", "x"), ("audio-bufe", "0.1")]);
        let report = validate(&saved);
        assert!(!report.has(IssueKind::RenamedKey));
        let typo = report
            .issues
            .iter()
            .find(|issue| issue.key == "audio-bufe")
            .unwrap();
        assert_eq!(typo.kind, IssueKind::UnknownKey);
        assert!(typo.suggestions.contains(&"audio-buffer".to_owned()));
        assert!(report
            .issues
            .iter()
            .find(|issue| issue.key == "totally-made-up")
            .unwrap()
            .suggestions
            .is_empty());

        let repaired = repair(&saved, RepairOptions::all());
        assert_eq!(repaired.repaired, BTreeMap::new());
        let only_case = repair(
            &saved,
            RepairOptions {
                canonicalize_keys: true,
                ..RepairOptions::default()
            },
        );
        assert_eq!(
            only_case.repaired, saved,
            "unknown keys are not canonicalized"
        );
    }

    #[test]
    fn case_variants_are_renamed_issues_and_canonicalize() {
        let saved = map(&[("HWDEC", "no"), ("Sub-Scale", "1.2")]);
        let report = validate(&saved);
        assert_eq!(report.issues.len(), 2);
        for issue in &report.issues {
            assert_eq!(issue.kind, IssueKind::RenamedKey);
            assert_eq!(issue.suggestions.len(), 1);
        }
        assert_eq!(report.issues[0].suggestions, ["hwdec"]);
        assert_eq!(report.issues[1].suggestions, ["sub-scale"]);

        let repaired = repair(&saved, RepairOptions::all());
        assert_eq!(
            repaired.repaired,
            map(&[("hwdec", "no"), ("sub-scale", "1.2")])
        );
        assert_eq!(repaired.diff.removed.len(), 2);
        assert_eq!(repaired.diff.added.len(), 2);
        assert!(validate(&repaired.repaired).is_clean());
    }

    #[test]
    fn malformed_names_are_unknown_and_droppable() {
        let saved = map(&[("a=b", "x"), ("vo\n", "x")]);
        let report = validate(&saved);
        assert_eq!(report.issues.len(), 2);
        assert!(report
            .issues
            .iter()
            .all(|issue| issue.kind == IssueKind::UnknownKey && issue.suggestions.is_empty()));
        let repaired = repair(
            &saved,
            RepairOptions {
                drop_unknown: true,
                ..RepairOptions::default()
            },
        );
        assert!(repaired.repaired.is_empty());
    }

    #[test]
    fn flags_accept_boolean_words_and_reject_other_values() {
        assert!(validate(&map(&[("deband", "TRUE")])).is_clean());
        assert!(validate(&map(&[("deband", "")])).is_clean());
        let report = validate(&map(&[("deband", "maybe")]));
        assert!(report.has(IssueKind::InvalidValue));
        let repaired = repair(
            &map(&[("deband", "maybe")]),
            RepairOptions {
                reset_invalid: true,
                ..RepairOptions::default()
            },
        );
        assert!(repaired.repaired.is_empty());
    }

    #[test]
    fn reserved_rows_are_reported_and_never_repaired() {
        let saved = map(&[
            ("wid", "42"),
            ("WID", "7"),
            ("script-opts", "bad"),
            ("audio-buffer", "0.1"),
        ]);
        let report = validate(&saved);
        assert_eq!(
            report
                .issues
                .iter()
                .filter(|issue| issue.kind == IssueKind::Reserved)
                .count(),
            3
        );
        let repaired = repair(&saved, RepairOptions::all());
        assert_eq!(repaired.repaired, saved);
        assert!(!repaired.changed());
        assert_eq!(repaired.skipped_reserved, ["WID", "script-opts", "wid"]);
    }

    #[test]
    fn repair_modes_are_independent_and_diff_reports_each_one() {
        let saved = map(&[
            ("audio-buffer", "0.1"),
            ("made-up", "x"),
            ("HWDEC", "no"),
            ("deinterlace", "maybe"),
        ]);
        let dry = repair(&saved, RepairOptions::default());
        assert_eq!(dry.repaired, saved);
        assert!(!dry.changed());

        let only_unknown = repair(
            &saved,
            RepairOptions {
                drop_unknown: true,
                ..RepairOptions::default()
            },
        );
        assert!(!only_unknown.repaired.contains_key("made-up"));
        assert!(only_unknown.repaired.contains_key("deinterlace"));
        assert!(only_unknown.repaired.contains_key("HWDEC"));

        let only_invalid = repair(
            &saved,
            RepairOptions {
                reset_invalid: true,
                ..RepairOptions::default()
            },
        );
        assert!(!only_invalid.repaired.contains_key("deinterlace"));
        assert!(only_invalid.repaired.contains_key("made-up"));

        let only_case = repair(
            &saved,
            RepairOptions {
                canonicalize_keys: true,
                ..RepairOptions::default()
            },
        );
        assert!(only_case.repaired.contains_key("hwdec"));
        assert!(!only_case.repaired.contains_key("HWDEC"));
        assert!(only_case.repaired.contains_key("made-up"));

        let all = repair(&saved, RepairOptions::all());
        assert_eq!(
            all.repaired,
            map(&[("audio-buffer", "0.1"), ("hwdec", "no")])
        );
        assert_eq!(all.diff.removed.get("HWDEC"), Some(&"no".to_owned()));
        assert_eq!(all.diff.added.get("hwdec"), Some(&"no".to_owned()));
        assert_eq!(
            all.diff.removed.get("deinterlace"),
            Some(&"maybe".to_owned())
        );
        assert_eq!(
            saved.get("made-up"),
            Some(&"x".to_owned()),
            "dry run is pure"
        );
    }

    #[test]
    fn apply_writes_only_the_repaired_map() {
        let mut settings = Settings {
            mpv: map(&[("made-up", "x"), ("audio-buffer", "0.25")]),
            ..Settings::default()
        };
        let report = repair(
            &settings.mpv,
            RepairOptions {
                drop_unknown: true,
                ..RepairOptions::default()
            },
        );
        report.apply(&mut settings);
        assert_eq!(settings.mpv, map(&[("audio-buffer", "0.25")]));
        assert_eq!(settings.mpv, report.repaired);
    }

    #[test]
    fn profile_conflicts_report_shadowed_saved_rows() {
        let saved = map(&[
            ("sub-scale", "1.4"),
            ("sub-ass-override", "scale"),
            ("deinterlace", "no"),
        ]);
        let library = ProfileLibrary::new();
        let conflicts = profile_conflicts(&saved, &library);
        assert_eq!(
            conflicts.len(),
            3,
            "two presets set sub-scale, sports sets deinterlace"
        );
        assert_eq!(conflicts[0].profile, "high-quality");
        assert_eq!(conflicts[0].key, "sub-scale");
        assert_eq!(conflicts[0].preset, "1");
        assert_eq!(conflicts[1].profile, "anime");
        assert_eq!(conflicts[1].key, "sub-scale");
        assert_eq!(conflicts[1].preset, "1.1");
        assert_eq!(conflicts[2].profile, "sports");
        assert_eq!(conflicts[2].key, "deinterlace");
        assert!(conflicts
            .iter()
            .all(|conflict| conflict.saved != conflict.preset && !conflict.preset.is_empty()));
    }

    #[test]
    fn launch_args_preview_skips_reserved_and_empty_rows_and_applies_profiles() {
        let saved = map(&[
            ("wid", "42"),
            ("audio-buffer", ""),
            ("hwdec", "no"),
            ("deband", "yes"),
        ]);
        assert_eq!(launch_args(&saved), ["--deband=yes", "--hwdec=no"]);

        let mut library = ProfileLibrary::new();
        library.select("high-quality").unwrap();
        let preview = launch_args_preview(&saved, &library).unwrap();
        assert_eq!(
            preview,
            [
                "--deband=yes",
                "--dscale=lanczos",
                "--hwdec=auto-safe",
                "--scale=lanczos",
                "--sub-scale=1"
            ]
        );
        assert!(preview.iter().all(|arg| !arg.contains("wid")));
    }
}
