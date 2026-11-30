//! UI-free mpv profile/preset model.
//!
//! A profile is a named set of mpv option overrides. Every key must come from
//! the generated [`crate::mpv_options::MPV_OPTIONS`] table and must not be one
//! of the options Nova owns at launch ([`crate::mpv::RESERVED`]). This module
//! owns no GPUI state, spawns no process, and never writes `Settings`: the
//! caller gets plain maps it can hand to the mpv backend.
//!
//! Precedence when resolving a final option map is
//! `base Settings.mpv < selected profile < explicit user override`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::mpv::RESERVED;
use crate::mpv_options::MPV_OPTIONS;
use crate::settings_editor::{MAX_KEY_BYTES, MAX_VALUE_BYTES};

/// Version of the JSON exchange format.
pub const FORMAT_VERSION: u32 = 1;
/// Total profiles (built-ins included) allowed in one library.
pub const MAX_PROFILES: usize = 32;
/// Largest accepted profile name, in bytes.
pub const MAX_NAME_BYTES: usize = 64;
/// Largest number of overrides in one profile.
pub const MAX_OPTIONS_PER_PROFILE: usize = 128;

/// Profile selected by a fresh library; it carries no overrides.
pub const DEFAULT_PROFILE: &str = "default";

/// Built-in presets. All keys/values are valid `MPV_OPTIONS` rows.
const BUILTIN_DEFS: &[(&str, &[(&str, &str)])] = &[
    (DEFAULT_PROFILE, &[]),
    (
        "low-power",
        &[
            ("hwdec", "no"),
            ("vd-lavc-threads", "2"),
            ("framedrop", "yes"),
        ],
    ),
    (
        "high-quality",
        &[
            ("hwdec", "auto-safe"),
            ("scale", "lanczos"),
            ("dscale", "lanczos"),
            ("sub-scale", "1"),
        ],
    ),
    (
        "anime",
        &[
            ("sub-ass-override", "scale"),
            ("sub-scale", "1.1"),
            ("deinterlace", "no"),
        ],
    ),
    (
        "sports",
        &[
            ("deinterlace", "yes"),
            ("framedrop", "no"),
            ("hwdec", "auto-safe"),
        ],
    ),
];

/// Case-insensitive check against the built-in preset names.
pub fn is_builtin_name(name: &str) -> bool {
    BUILTIN_DEFS
        .iter()
        .any(|(builtin, _)| builtin.eq_ignore_ascii_case(name))
}

/// One named set of overrides. Built-ins are read-only; the flag is never
/// serialized, so an imported file cannot create a read-only profile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MpvProfile {
    name: String,
    options: BTreeMap<String, String>,
    builtin: bool,
}

impl MpvProfile {
    /// Empty user profile with a validated name.
    pub fn new(name: impl Into<String>) -> Result<Self, String> {
        let name = name.into();
        validate_name(&name)?;
        Ok(Self {
            name,
            options: BTreeMap::new(),
            builtin: false,
        })
    }

    /// User profile with validated overrides. Keys are canonicalized to the
    /// spelling in `MPV_OPTIONS`, so case variants cannot collide.
    pub fn with_options(
        name: impl Into<String>,
        options: BTreeMap<String, String>,
    ) -> Result<Self, String> {
        let mut profile = Self::new(name)?;
        for (key, value) in options {
            validate_option(&key, &value)?;
            if profile.options.len() >= MAX_OPTIONS_PER_PROFILE {
                return Err(format!(
                    "profile exceeds {MAX_OPTIONS_PER_PROFILE} options: {}",
                    profile.name
                ));
            }
            profile.options.insert(canonical_key(&key), value);
        }
        Ok(profile)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn options(&self) -> &BTreeMap<String, String> {
        &self.options
    }

    pub fn is_builtin(&self) -> bool {
        self.builtin
    }

    pub fn validate(&self) -> Result<(), String> {
        validate_name(&self.name)?;
        validate_options(&self.options)
    }

    /// Reject built-in profiles and any row `validate_option` rejects.
    pub fn set_option(&mut self, key: &str, value: &str) -> Result<(), String> {
        if self.builtin {
            return Err(format!("built-in profile is read-only: {}", self.name));
        }
        validate_option(key, value)?;
        let key = canonical_key(key);
        if !self.options.contains_key(&key) && self.options.len() >= MAX_OPTIONS_PER_PROFILE {
            return Err(format!(
                "profile exceeds {MAX_OPTIONS_PER_PROFILE} options: {}",
                self.name
            ));
        }
        self.options.insert(key, value.to_owned());
        Ok(())
    }

    /// Remove one row. Returns `false` when it was not present.
    pub fn remove_option(&mut self, key: &str) -> Result<bool, String> {
        if self.builtin {
            return Err(format!("built-in profile is read-only: {}", self.name));
        }
        let found = self
            .options
            .keys()
            .find(|existing| existing.eq_ignore_ascii_case(key))
            .cloned();
        Ok(found.is_some_and(|key| self.options.remove(&key).is_some()))
    }
}

/// Validate a single mpv option row: no reserved/malformed/unknown names,
/// no control characters, size bound, metadata choices and flag arity.
pub fn validate_option(name: &str, value: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("option name is empty".into());
    }
    if name.len() > MAX_KEY_BYTES {
        return Err(format!(
            "option name exceeds {MAX_KEY_BYTES} bytes: {name:?}"
        ));
    }
    if name.chars().any(|c| c.is_control() || c.is_whitespace()) || name.contains('=') {
        return Err(format!("invalid option name: {name:?}"));
    }
    if RESERVED
        .iter()
        .any(|reserved| reserved.eq_ignore_ascii_case(name))
    {
        return Err(format!("{name} is owned by Nova and cannot be overridden"));
    }
    let option = MPV_OPTIONS
        .iter()
        .find(|option| option.name.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("unknown mpv option: {name:?}"))?;
    if value.len() > MAX_VALUE_BYTES {
        return Err(format!("value for {name} exceeds {MAX_VALUE_BYTES} bytes"));
    }
    if value.chars().any(char::is_control) {
        return Err(format!("value for {name} contains a control character"));
    }
    if !option.takes_value && !value.is_empty() {
        return Err(format!("{} does not take a value", option.name));
    }
    if !option.choices.is_empty() && !option.choices.contains(&value) {
        return Err(format!(
            "{} must be one of: {}",
            option.name,
            option.choices.join(", ")
        ));
    }
    Ok(())
}

/// Validate a whole override map, including its size.
pub fn validate_options(options: &BTreeMap<String, String>) -> Result<(), String> {
    if options.len() > MAX_OPTIONS_PER_PROFILE {
        return Err(format!(
            "too many options: {} (max {MAX_OPTIONS_PER_PROFILE})",
            options.len()
        ));
    }
    for (name, value) in options {
        validate_option(name, value)?;
    }
    Ok(())
}

fn validate_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("profile name is empty".into());
    }
    if name.len() > MAX_NAME_BYTES {
        return Err(format!("profile name exceeds {MAX_NAME_BYTES} bytes"));
    }
    if name.trim() != name || name.chars().any(char::is_control) {
        return Err(format!("invalid profile name: {name:?}"));
    }
    Ok(())
}

fn canonical_key(name: &str) -> String {
    MPV_OPTIONS
        .iter()
        .find(|option| option.name.eq_ignore_ascii_case(name))
        .map(|option| option.name.to_owned())
        .unwrap_or_else(|| name.to_owned())
}

/// Profiles plus the selected name. Built-ins are always present.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProfileLibrary {
    profiles: Vec<MpvProfile>,
    selected: String,
}

impl Default for ProfileLibrary {
    fn default() -> Self {
        Self::new()
    }
}

impl ProfileLibrary {
    pub fn new() -> Self {
        let profiles = BUILTIN_DEFS
            .iter()
            .map(|(name, options)| MpvProfile {
                name: (*name).to_owned(),
                options: options
                    .iter()
                    .map(|(key, value)| ((*key).to_owned(), (*value).to_owned()))
                    .collect(),
                builtin: true,
            })
            .collect();
        Self {
            profiles,
            selected: DEFAULT_PROFILE.to_owned(),
        }
    }

    pub fn profiles(&self) -> &[MpvProfile] {
        &self.profiles
    }

    pub fn len(&self) -> usize {
        self.profiles.len()
    }

    pub fn is_empty(&self) -> bool {
        self.profiles.is_empty()
    }

    pub fn names(&self) -> Vec<&str> {
        self.profiles.iter().map(|profile| profile.name()).collect()
    }

    pub fn get(&self, name: &str) -> Option<&MpvProfile> {
        self.position(name).map(|index| &self.profiles[index])
    }

    pub fn selected(&self) -> &str {
        &self.selected
    }

    pub fn selected_profile(&self) -> Option<&MpvProfile> {
        self.get(&self.selected)
    }

    /// Point at an existing profile by name, keeping its canonical spelling.
    pub fn select(&mut self, name: &str) -> Result<(), String> {
        let index = self
            .position(name)
            .ok_or_else(|| format!("profile not found: {name}"))?;
        self.selected = self.profiles[index].name.clone();
        Ok(())
    }

    /// Create an empty user profile.
    pub fn create(&mut self, name: &str) -> Result<(), String> {
        self.check_new_name(name)?;
        self.check_room()?;
        self.profiles.push(MpvProfile::new(name)?);
        Ok(())
    }

    /// Copy a profile (built-ins can be duplicated into an editable one).
    pub fn duplicate(&mut self, from: &str, to: &str) -> Result<(), String> {
        self.check_new_name(to)?;
        self.check_room()?;
        let index = self
            .position(from)
            .ok_or_else(|| format!("profile not found: {from}"))?;
        let mut copy = self.profiles[index].clone();
        copy.name = to.to_owned();
        copy.builtin = false;
        self.profiles.push(copy);
        Ok(())
    }

    /// Rename a user profile; selection follows it. Built-ins stay immutable.
    pub fn rename(&mut self, from: &str, to: &str) -> Result<(), String> {
        let index = self
            .position(from)
            .ok_or_else(|| format!("profile not found: {from}"))?;
        if self.profiles[index].builtin {
            return Err(format!("built-in profile is read-only: {from}"));
        }
        if !from.eq_ignore_ascii_case(to) {
            self.check_new_name(to)?;
        }
        self.profiles[index].name = to.to_owned();
        if self.selected.eq_ignore_ascii_case(from) {
            self.selected = to.to_owned();
        }
        Ok(())
    }

    /// Delete a user profile; fall back to the default when it was selected.
    pub fn delete(&mut self, name: &str) -> Result<(), String> {
        let index = self
            .position(name)
            .ok_or_else(|| format!("profile not found: {name}"))?;
        if self.profiles[index].builtin {
            return Err(format!("built-in profile is read-only: {name}"));
        }
        self.profiles.remove(index);
        if self.selected.eq_ignore_ascii_case(name) {
            self.selected = DEFAULT_PROFILE.to_owned();
        }
        Ok(())
    }

    pub fn set_option(&mut self, profile: &str, key: &str, value: &str) -> Result<(), String> {
        let index = self
            .position(profile)
            .ok_or_else(|| format!("profile not found: {profile}"))?;
        self.profiles[index].set_option(key, value)
    }

    pub fn remove_option(&mut self, profile: &str, key: &str) -> Result<bool, String> {
        let index = self
            .position(profile)
            .ok_or_else(|| format!("profile not found: {profile}"))?;
        self.profiles[index].remove_option(key)
    }

    /// Whole-library invariants: names unique, rows valid, selection resolvable.
    pub fn validate_all(&self) -> Result<(), String> {
        self.check_room()?;
        let mut seen = BTreeSet::new();
        for profile in &self.profiles {
            profile.validate()?;
            if !seen.insert(profile.name.to_ascii_lowercase()) {
                return Err(format!("duplicate profile name: {}", profile.name));
            }
        }
        if self.position(&self.selected).is_none() {
            return Err(format!("selected profile not found: {}", self.selected));
        }
        Ok(())
    }

    /// Final option map for the selected profile: base < profile < overrides.
    pub fn effective_options(
        &self,
        base: &BTreeMap<String, String>,
        overrides: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        apply_options(base, self.selected_profile(), overrides)
    }

    /// What selecting this profile and applying `overrides` changes vs `base`.
    pub fn preview(
        &self,
        base: &BTreeMap<String, String>,
        overrides: &BTreeMap<String, String>,
    ) -> Result<OptionDiff, String> {
        Ok(diff_options(
            base,
            &self.effective_options(base, overrides)?,
        ))
    }

    /// JSON containing format version, user profiles and the selection.
    /// Built-ins are recreated on import instead of being stored.
    pub fn export_json(&self) -> Result<String, String> {
        self.validate_all()?;
        let document = ProfileDocument {
            version: FORMAT_VERSION,
            profiles: self
                .profiles
                .iter()
                .filter(|profile| !profile.builtin)
                .map(|profile| ExportedProfile {
                    name: profile.name.clone(),
                    options: profile.options.clone(),
                })
                .collect(),
            selected: self.selected.clone(),
        };
        serde_json::to_string_pretty(&document)
            .map_err(|error| format!("serialize profiles: {error}"))
    }

    /// Reject corrupt JSON, wrong versions, unknown fields/options, duplicate
    /// names, and over-bound libraries. Built-ins are added back by `new`.
    pub fn import_json(text: &str) -> Result<Self, String> {
        let document: ProfileDocument =
            serde_json::from_str(text).map_err(|error| format!("invalid profile JSON: {error}"))?;
        if document.version != FORMAT_VERSION {
            return Err(format!(
                "unsupported profile format version {} (expected {FORMAT_VERSION})",
                document.version
            ));
        }
        let mut library = Self::new();
        let mut seen: BTreeSet<String> = library
            .profiles
            .iter()
            .map(|profile| profile.name.to_ascii_lowercase())
            .collect();
        for exported in document.profiles {
            validate_name(&exported.name)?;
            if !seen.insert(exported.name.to_ascii_lowercase()) {
                return Err(format!("duplicate profile name: {}", exported.name));
            }
            library.check_room()?;
            library
                .profiles
                .push(MpvProfile::with_options(exported.name, exported.options)?);
        }
        let index = library
            .position(&document.selected)
            .ok_or_else(|| format!("selected profile not found: {}", document.selected))?;
        library.selected = library.profiles[index].name.clone();
        library.validate_all()?;
        Ok(library)
    }

    fn position(&self, name: &str) -> Option<usize> {
        self.profiles
            .iter()
            .position(|profile| profile.name.eq_ignore_ascii_case(name))
    }

    fn check_new_name(&self, name: &str) -> Result<(), String> {
        validate_name(name)?;
        if self.position(name).is_some() {
            return Err(format!("profile already exists: {name}"));
        }
        Ok(())
    }

    fn check_room(&self) -> Result<(), String> {
        if self.profiles.len() >= MAX_PROFILES {
            return Err(format!("too many profiles (max {MAX_PROFILES})"));
        }
        Ok(())
    }
}

/// Resolve three layers into one duplicate-free option map. Base keys are
/// preserved verbatim (including legacy custom keys); profile rows and
/// overrides must be valid mpv options and are canonicalized to metadata names.
pub fn apply_options(
    base: &BTreeMap<String, String>,
    profile: Option<&MpvProfile>,
    overrides: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>, String> {
    let mut final_map = BTreeMap::new();
    for (name, value) in base {
        final_map.insert(canonical_key(name), value.clone());
    }
    if let Some(profile) = profile {
        validate_options(&profile.options)?;
        for (name, value) in &profile.options {
            final_map.insert(canonical_key(name), value.clone());
        }
    }
    for (name, value) in overrides {
        validate_option(name, value)?;
        final_map.insert(canonical_key(name), value.clone());
    }
    Ok(final_map)
}

/// Changes between two maps: added/removed values and `(before, after)` pairs.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct OptionDiff {
    pub added: BTreeMap<String, String>,
    pub removed: BTreeMap<String, String>,
    pub changed: BTreeMap<String, (String, String)>,
}

impl OptionDiff {
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }
}

pub fn diff_options(
    before: &BTreeMap<String, String>,
    after: &BTreeMap<String, String>,
) -> OptionDiff {
    let mut diff = OptionDiff::default();
    for (name, value) in after {
        match before.get(name) {
            None => {
                diff.added.insert(name.clone(), value.clone());
            }
            Some(old) if old != value => {
                diff.changed
                    .insert(name.clone(), (old.clone(), value.clone()));
            }
            _ => {}
        }
    }
    for (name, value) in before {
        if !after.contains_key(name) {
            diff.removed.insert(name.clone(), value.clone());
        }
    }
    diff
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ExportedProfile {
    name: String,
    options: BTreeMap<String, String>,
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProfileDocument {
    version: u32,
    profiles: Vec<ExportedProfile>,
    selected: String,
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
    fn builtins_are_valid_read_only_and_duplicable() {
        let mut library = ProfileLibrary::new();
        assert_eq!(library.len(), BUILTIN_DEFS.len());
        assert_eq!(library.selected(), DEFAULT_PROFILE);
        library.validate_all().unwrap();
        for profile in library.profiles() {
            assert!(profile.is_builtin());
            profile.validate().unwrap();
        }
        assert!(is_builtin_name("ANIME"));

        for name in ["default", "anime", "sports"] {
            assert!(library.set_option(name, "hwdec", "no").is_err());
            assert!(library.remove_option(name, "hwdec").is_err());
            assert!(library.rename(name, "renamed").is_err());
            assert!(library.delete(name).is_err());
        }
        library.duplicate("anime", "my-anime").unwrap();
        let copy = library.get("my-anime").unwrap();
        assert!(!copy.is_builtin());
        assert_eq!(copy.options(), library.get("anime").unwrap().options());
        library.set_option("my-anime", "sub-scale", "1.2").unwrap();
        assert_eq!(
            library.get("my-anime").unwrap().options().get("sub-scale"),
            Some(&"1.2".to_owned())
        );
    }

    #[test]
    fn option_validation_uses_metadata_and_rejects_reserved_and_malformed_rows() {
        for (name, value) in [
            ("deinterlace", "yes"),
            ("HWDEC", "no"),
            ("sub-ass-override", "scale"),
        ] {
            validate_option(name, value).unwrap();
        }
        for name in [
            "",
            "made-up",
            "vo",
            "WID",
            "script-opts",
            "a=b",
            "a b",
            "a\nb",
        ] {
            assert!(validate_option(name, "x").is_err(), "{name:?}");
        }
        assert!(validate_option(&"x".repeat(MAX_KEY_BYTES + 1), "x").is_err());
        assert!(validate_option("hwdec", &"x".repeat(MAX_VALUE_BYTES + 1)).is_err());
        assert!(validate_option("hwdec", "auto\0safe").is_err());
        assert!(validate_option("deinterlace", "maybe").is_err());
        assert!(validate_option("vd-lavc-fast", "yes").is_err());
        assert_eq!(canonical_key("HWDEC"), "hwdec");
    }

    #[test]
    fn crud_rejects_duplicate_names_and_follows_selection() {
        let mut library = ProfileLibrary::new();
        library.create("Custom").unwrap();
        assert!(library.create("custom").is_err());
        assert!(library.create("ANIME").is_err());
        assert!(library.duplicate("Custom", "CUSTOM").is_err());
        assert!(library.rename("Custom", "anime").is_err());

        library.select("Custom").unwrap();
        assert_eq!(library.selected(), "Custom");
        library.rename("Custom", "Night Mode").unwrap();
        assert_eq!(library.selected(), "Night Mode");
        assert!(library.get("Custom").is_none());

        library.create("Temp").unwrap();
        library.select("Temp").unwrap();
        library.delete("Temp").unwrap();
        assert_eq!(library.selected(), DEFAULT_PROFILE);
        assert!(library.delete("missing").is_err());
        assert!(library.select("missing").is_err());
        library.validate_all().unwrap();
    }

    #[test]
    fn bounds_apply_to_count_names_and_profile_size() {
        let mut library = ProfileLibrary::new();
        for index in 0..MAX_PROFILES - BUILTIN_DEFS.len() {
            library.create(&format!("user-{index}")).unwrap();
        }
        assert!(library.create("one-too-many").is_err());
        assert!(library.duplicate("default", "one-too-many").is_err());
        assert!(library.create("").is_err());
        assert!(library.create(" padded ").is_err());
        assert!(library.create(&"x".repeat(MAX_NAME_BYTES + 1)).is_err());

        let mut profile = MpvProfile::new("sized").unwrap();
        for index in 0..MAX_OPTIONS_PER_PROFILE {
            profile.set_option("hwdec", &index.to_string()).unwrap();
        }
        assert_eq!(profile.options().len(), 1, "same key overwrites");

        let mut many = BTreeMap::new();
        for option in MPV_OPTIONS.iter().take(MAX_OPTIONS_PER_PROFILE + 1) {
            let value = if option.takes_value {
                option.choices.first().copied().unwrap_or("x").to_owned()
            } else {
                String::new()
            };
            many.insert(option.name.to_owned(), value);
        }
        assert_eq!(many.len(), MAX_OPTIONS_PER_PROFILE + 1);
        assert!(MpvProfile::with_options("sized", many).is_err());
        assert!(validate_options(&map(&[("made-up", "x")])).is_err());
    }

    #[test]
    fn apply_respects_base_profile_and_override_precedence() {
        let base = map(&[
            ("hwdec", "no"),
            ("sub-scale", "1"),
            ("legacy-custom", "keep"),
        ]);
        let mut library = ProfileLibrary::new();
        library.select("high-quality").unwrap();
        let overrides = map(&[("HWDEC", "auto"), ("sub-font-size", "40")]);
        let final_map = library.effective_options(&base, &overrides).unwrap();

        assert_eq!(final_map.get("hwdec"), Some(&"auto".to_owned()));
        assert_eq!(final_map.get("scale"), Some(&"lanczos".to_owned()));
        assert_eq!(final_map.get("sub-scale"), Some(&"1".to_owned()));
        assert_eq!(final_map.get("legacy-custom"), Some(&"keep".to_owned()));
        assert_eq!(final_map.get("sub-font-size"), Some(&"40".to_owned()));
        assert_eq!(
            final_map
                .keys()
                .filter(|key| key.eq_ignore_ascii_case("hwdec"))
                .count(),
            1
        );

        // Without overrides, the profile wins over the base.
        let no_overrides = library.effective_options(&base, &BTreeMap::new()).unwrap();
        assert_eq!(no_overrides.get("hwdec"), Some(&"auto-safe".to_owned()));
        assert_eq!(no_overrides.get("sub-scale"), Some(&"1".to_owned()));
        assert!(apply_options(&base, None, &map(&[("vo", "gpu")])).is_err());
    }

    #[test]
    fn diff_preview_shows_added_removed_and_changed_rows() {
        let base = map(&[("hwdec", "no"), ("sub-scale", "1"), ("vf", "old")]);
        let mut library = ProfileLibrary::new();
        library.select("anime").unwrap();
        assert!(!library.preview(&base, &BTreeMap::new()).unwrap().is_empty());

        let diff = library.preview(&base, &BTreeMap::new()).unwrap();
        assert_eq!(
            diff.added.get("sub-ass-override"),
            Some(&"scale".to_owned())
        );
        assert_eq!(
            diff.changed.get("sub-scale"),
            Some(&("1".to_owned(), "1.1".to_owned()))
        );
        assert!(diff.removed.is_empty(), "base keys survive an overlay");

        let clean = map(&[
            ("sub-ass-override", "scale"),
            ("sub-scale", "1.1"),
            ("deinterlace", "no"),
        ]);
        let profile = library.selected_profile().unwrap();
        assert!(diff_options(&clean, profile.options()).is_empty());

        let before = map(&[("hwdec", "no"), ("vf", "old")]);
        let after = map(&[("hwdec", "auto"), ("sub-scale", "1")]);
        let standalone = diff_options(&before, &after);
        assert_eq!(
            standalone.changed.get("hwdec"),
            Some(&("no".to_owned(), "auto".to_owned()))
        );
        assert_eq!(standalone.removed.get("vf"), Some(&"old".to_owned()));
        assert_eq!(standalone.added.get("sub-scale"), Some(&"1".to_owned()));
    }

    #[test]
    fn export_import_round_trips_users_and_selection() {
        let mut library = ProfileLibrary::new();
        library.duplicate("anime", "My anime").unwrap();
        library.set_option("My anime", "sub-scale", "1.3").unwrap();
        library.select("My anime").unwrap();

        let json = library.export_json().unwrap();
        assert!(!json.contains("\"builtin\""));
        let imported = ProfileLibrary::import_json(&json).unwrap();
        assert_eq!(imported, library);
        assert_eq!(imported.selected(), "My anime");
        assert_eq!(imported.len(), library.len());
    }

    #[test]
    fn import_rejects_corrupt_unknown_and_duplicate_input_without_panicking() {
        for text in [
            "{ not json",
            "",
            r#"{"version":2,"profiles":[],"selected":"default"}"#,
            r#"{"version":1,"profiles":[],"selected":"default","extra":1}"#,
            r#"{"version":1,"profiles":[{"name":"x","options":{},"extra":1}],"selected":"x"}"#,
            r#"{"version":1,"profiles":[{"name":"x","options":{"made-up":"1"}}],"selected":"x"}"#,
            r#"{"version":1,"profiles":[{"name":"x","options":{"vo":"gpu"}}],"selected":"x"}"#,
            r#"{"version":1,"profiles":[{"name":"default","options":{}}],"selected":"default"}"#,
            r#"{"version":1,"profiles":[{"name":"x","options":{}},{"name":"X","options":{}}],"selected":"x"}"#,
            r#"{"version":1,"profiles":[{"name":"x","options":{}}],"selected":"missing"}"#,
        ] {
            assert!(ProfileLibrary::import_json(text).is_err(), "{text}");
        }
    }
}
