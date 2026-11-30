//! UI-free core for the advanced mpv option editor.
//!
//! [`OptionEditorState`] owns a private draft of [`Settings::mpv`]. Nothing is
//! written back until `commit`, which applies only touched rows. Metadata comes
//! from the generated option table, reserved names from the launch path, and
//! script-option validation from `mpv_scripts` (no second encoder here).

use std::collections::{BTreeMap, BTreeSet};

use crate::mpv::RESERVED;
use crate::mpv_options::{MpvOption, MPV_OPTIONS};
use crate::mpv_scripts::{self, ScriptOption};
use crate::settings::Settings;

/// Largest raw value accepted for one option row, in bytes.
pub const MAX_VALUE_BYTES: usize = 8192;
/// Largest option name accepted from the editor, in bytes.
pub const MAX_KEY_BYTES: usize = 256;

/// Section names in metadata order, for a stable section picker.
pub fn sections() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = Vec::new();
    for option in MPV_OPTIONS {
        if !names.contains(&option.section) {
            names.push(option.section);
        }
    }
    names
}

/// Draft of the `mpv` option table, with the keys the user has touched.
#[derive(Debug, Clone)]
pub struct OptionEditorState {
    base: BTreeMap<String, String>,
    draft: BTreeMap<String, String>,
    touched: BTreeSet<String>,
}

impl OptionEditorState {
    /// Snapshot `Settings.mpv`; the `Settings` itself is never mutated here.
    pub fn new(settings: &Settings) -> Self {
        Self {
            base: settings.mpv.clone(),
            draft: settings.mpv.clone(),
            touched: BTreeSet::new(),
        }
    }

    /// Section names in metadata order (same as the free function).
    pub fn sections() -> Vec<&'static str> {
        sections()
    }

    /// The complete draft, including custom or reserved rows already in settings.
    pub fn draft(&self) -> &BTreeMap<String, String> {
        &self.draft
    }

    /// Current value of one row; `None` means mpv's own default applies.
    pub fn value(&self, name: &str) -> Option<&str> {
        self.draft.get(name).map(String::as_str)
    }

    /// True when the row was touched and its draft value differs from the base.
    pub fn is_modified(&self, name: &str) -> bool {
        self.touched.contains(name) && self.draft.get(name) != self.base.get(name)
    }

    pub fn is_dirty(&self) -> bool {
        !self.diff().is_empty()
    }

    /// Options whose name contains a case-insensitive query, in metadata order.
    /// `Some(section)` filters to one section (case-insensitively);
    /// `modified_only` keeps dirty rows.
    pub fn filter(
        &self,
        query: &str,
        section: Option<&str>,
        modified_only: bool,
    ) -> Vec<&'static MpvOption> {
        let query = query.trim().to_ascii_lowercase();
        let section = section.filter(|name| !name.is_empty());
        MPV_OPTIONS
            .iter()
            .filter(|option| {
                section.is_none_or(|name| option.section.eq_ignore_ascii_case(name))
                    && (!modified_only || self.is_modified(option.name))
                    && (query.is_empty() || option.name.to_ascii_lowercase().contains(&query))
            })
            .collect()
    }

    /// Reject names Nova owns, malformed names, unsupported values and choices
    /// outside the metadata list.
    pub fn validate_row(&self, name: &str, value: &str) -> Result<(), String> {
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
            return Err(format!("{name} is owned by Nova and cannot be edited here"));
        }
        if value.len() > MAX_VALUE_BYTES {
            return Err(format!("value for {name} exceeds {MAX_VALUE_BYTES} bytes"));
        }
        if value.chars().any(char::is_control) {
            return Err(format!("value for {name} contains a control character"));
        }
        if let Some(option) = MPV_OPTIONS
            .iter()
            .find(|option| option.name.eq_ignore_ascii_case(name))
        {
            if !option.choices.is_empty() && !option.choices.contains(&value) {
                return Err(format!(
                    "{} must be one of: {}",
                    option.name,
                    option.choices.join(", ")
                ));
            }
        }
        Ok(())
    }

    /// Stage one row. An unchanged value is not marked as touched.
    pub fn set_value(&mut self, name: &str, value: impl AsRef<str>) -> Result<(), String> {
        let value = value.as_ref();
        self.validate_row(name, value)?;
        if self.draft.get(name).is_some_and(|old| old == value) {
            return Ok(());
        }
        self.draft.insert(name.to_owned(), value.to_owned());
        self.touched.insert(name.to_owned());
        Ok(())
    }

    /// Remove a row so mpv's own default applies. Reserved rows can be removed
    /// this way even though `validate_row` rejects them as editable values.
    pub fn reset_row(&mut self, name: &str) {
        if self.draft.remove(name).is_some() {
            self.touched.insert(name.to_owned());
        }
    }

    /// Changes against the snapshot: `Some(value)` sets a row, `None` removes it.
    pub fn diff(&self) -> BTreeMap<String, Option<String>> {
        let mut changes = BTreeMap::new();
        for name in &self.touched {
            match (self.base.get(name), self.draft.get(name)) {
                (Some(before), Some(after)) if before != after => {
                    changes.insert(name.clone(), Some(after.clone()));
                }
                (Some(_), None) => {
                    changes.insert(name.clone(), None);
                }
                (None, Some(after)) => {
                    changes.insert(name.clone(), Some(after.clone()));
                }
                _ => {}
            }
        }
        changes
    }

    /// Apply the diff to `Settings` and accept the draft as the new base.
    /// Saving the settings file remains the caller's job.
    pub fn commit(&mut self, settings: &mut Settings) -> BTreeMap<String, Option<String>> {
        let changes = self.diff();
        for (name, value) in &changes {
            match value {
                Some(value) => {
                    settings.mpv.insert(name.clone(), value.clone());
                }
                None => {
                    settings.mpv.remove(name);
                }
            }
        }
        self.base = self.draft.clone();
        self.touched.clear();
        changes
    }

    /// Throw away the draft and all touched rows.
    pub fn discard(&mut self) {
        self.draft = self.base.clone();
        self.touched.clear();
    }
}

/// Validate script-option rows with the same rules the launch path enforces.
pub fn validate_script_options(options: &[ScriptOption]) -> Result<(), String> {
    mpv_scripts::encode_script_options(options)
        .map(|_| ())
        .map_err(|e| e.to_string())
}

/// Decode an encoded `--script-opts=` argument with mpv_scripts' parser.
pub fn parse_script_options(arg: &str) -> Result<Vec<ScriptOption>, String> {
    mpv_scripts::parse_script_options(arg).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filter_is_case_insensitive_stable_and_section_scoped() {
        let state = OptionEditorState::new(&Settings::default());
        let all = state.filter("", None, false);
        assert_eq!(all.len(), MPV_OPTIONS.len());
        assert!(all
            .iter()
            .zip(MPV_OPTIONS)
            .all(|(row, expected)| row.name == expected.name));

        let audio = state.filter("AUDIO", None, false);
        assert!(audio.iter().any(|option| option.name == "audio-buffer"));
        assert!(audio
            .iter()
            .all(|option| option.name.to_ascii_lowercase().contains("audio")));

        let lower = state.filter("", Some("audio"), false);
        let upper = state.filter("", Some("Audio"), false);
        assert!(lower.iter().all(|option| option.section == "Audio"));
        assert_eq!(
            lower.iter().map(|option| option.name).collect::<Vec<_>>(),
            upper.iter().map(|option| option.name).collect::<Vec<_>>()
        );
        assert!(sections().contains(&"Audio"));
        assert_eq!(OptionEditorState::sections(), sections());
    }

    #[test]
    fn modified_only_follows_touched_rows() {
        let mut state = OptionEditorState::new(&Settings::default());
        assert!(state.filter("", None, true).is_empty());

        state.set_value("audio-buffer", "0.25").unwrap();
        assert_eq!(
            state
                .filter("", None, true)
                .iter()
                .map(|option| option.name)
                .collect::<Vec<_>>(),
            ["audio-buffer"]
        );
        assert!(state.is_modified("audio-buffer"));

        state.set_value("audio-buffer", "0.25").unwrap();
        assert_eq!(state.filter("", None, true).len(), 1);
        state.reset_row("audio-buffer");
        assert!(state.filter("", None, true).is_empty());
        assert!(!state.is_dirty());
    }

    #[test]
    fn diff_commit_and_discard_leave_settings_untouched_until_commit() {
        let mut settings = Settings::default();
        settings.mpv.insert("audio-buffer".into(), "0.1".into());
        settings.mpv.insert("old".into(), "value".into());
        let before = settings.clone();
        let mut state = OptionEditorState::new(&settings);

        state.set_value("audio-buffer", "0.25").unwrap();
        state.set_value("sub-scale", "1.5").unwrap();
        state.reset_row("old");
        assert_eq!(settings, before, "draft must not write into Settings");

        let changes = state.diff();
        assert_eq!(changes.len(), 3);
        assert_eq!(
            changes.get("audio-buffer"),
            Some(&Some(String::from("0.25")))
        );
        assert_eq!(changes.get("sub-scale"), Some(&Some(String::from("1.5"))));
        assert_eq!(changes.get("old"), Some(&None));

        let committed = state.commit(&mut settings);
        assert_eq!(committed, changes);
        assert_eq!(
            settings.mpv.get("audio-buffer").map(String::as_str),
            Some("0.25")
        );
        assert_eq!(
            settings.mpv.get("sub-scale").map(String::as_str),
            Some("1.5")
        );
        assert!(!settings.mpv.contains_key("old"));
        assert!(state.diff().is_empty());
        assert!(!state.is_dirty());

        state.set_value("audio-buffer", "0.1").unwrap();
        assert_eq!(
            state.diff().get("audio-buffer"),
            Some(&Some(String::from("0.1")))
        );
        state.discard();
        assert!(state.diff().is_empty());
        assert_eq!(
            settings.mpv.get("audio-buffer").map(String::as_str),
            Some("0.25")
        );
    }

    #[test]
    fn reserved_rows_are_rejected_and_can_be_removed() {
        let mut settings = Settings::default();
        settings.mpv.insert("script-opts".into(), "bad".into());
        let mut state = OptionEditorState::new(&settings);

        for name in ["wid", "script", "script-opts", "input-ipc-server", "WID"] {
            assert!(state.validate_row(name, "x").is_err(), "{name}");
            assert!(state.set_value(name, "x").is_err(), "{name}");
        }
        assert!(state.diff().is_empty());

        state.reset_row("script-opts");
        assert_eq!(state.diff().get("script-opts"), Some(&None));
        state.commit(&mut settings);
        assert!(!settings.mpv.contains_key("script-opts"));
    }

    #[test]
    fn invalid_names_and_values_are_rejected() {
        let state = OptionEditorState::new(&Settings::default());
        for name in ["", "vo\n", "a=b", "vo gpu"] {
            assert!(state.validate_row(name, "x").is_err(), "{name:?}");
        }
        assert!(state
            .validate_row(&"x".repeat(MAX_KEY_BYTES + 1), "x")
            .is_err());
        assert!(state
            .validate_row("audio-buffer", &"x".repeat(MAX_VALUE_BYTES + 1))
            .is_err());
        assert!(state.validate_row("audio-buffer", "gpu\0next").is_err());
        assert!(state.validate_row("audio-buffer", "0.25").is_ok());
        assert!(state.validate_row("custom-unknown-key", "anything").is_ok());
    }

    #[test]
    fn choice_options_reject_values_outside_metadata() {
        let mut state = OptionEditorState::new(&Settings::default());
        assert!(state.validate_row("ad-lavc-downmix", "maybe").is_err());
        assert!(state.validate_row("ad-lavc-downmix", "yes").is_ok());
        assert!(state.set_value("ad-lavc-downmix", "maybe").is_err());
        assert!(state.diff().is_empty());

        state.set_value("ad-lavc-downmix", "no").unwrap();
        assert_eq!(
            state.diff().get("ad-lavc-downmix"),
            Some(&Some(String::from("no")))
        );
    }

    #[test]
    fn reset_row_restores_mpv_default() {
        let mut settings = Settings::default();
        settings.mpv.insert("audio-buffer".into(), "9".into());
        let mut state = OptionEditorState::new(&settings);
        assert_eq!(state.value("audio-buffer"), Some("9"));

        state.reset_row("audio-buffer");
        state.reset_row("not-present");
        assert_eq!(state.value("audio-buffer"), None);
        assert_eq!(state.diff().len(), 1);
        assert_eq!(state.diff().get("audio-buffer"), Some(&None));

        state.commit(&mut settings);
        assert!(!settings.mpv.contains_key("audio-buffer"));
    }

    #[test]
    fn script_helpers_delegate_to_mpv_scripts() {
        let rows = vec![ScriptOption {
            key: "a-label".into(),
            value: "a,b".into(),
        }];
        validate_script_options(&rows).unwrap();
        let encoded = mpv_scripts::encode_script_options(&rows).unwrap().unwrap();
        assert_eq!(parse_script_options(&encoded).unwrap(), rows);

        let invalid = [
            ScriptOption {
                key: String::new(),
                value: "x".into(),
            },
            ScriptOption {
                key: "a".into(),
                value: "line\nbreak".into(),
            },
        ];
        for option in invalid {
            assert!(validate_script_options(&[option]).is_err());
        }
    }
}
