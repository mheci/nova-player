//! UI-free first-run/onboarding state model.
//!
//! Seven fixed steps, a `next`/`back`/`skip`/`complete` machine with validation,
//! and a small completion marker that lives inside `settings.json`. This module
//! never renders, reads a clock, or writes a file: the host injects a [`Health`]
//! snapshot and the completion time, then persists [`PersistedFirstRun`] with
//! its own atomic settings save. The marker sits at the `first_run` key, so it
//! round-trips through `Settings::extras` without changing the settings schema.
//!
//! Privacy is local-only by construction. Library folders are never guessed,
//! file associations default to off, and the metadata step offers only
//! skip/later: no remote provider or credential can be enabled from here.

use std::collections::BTreeSet;
use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// Bump when a step, default or marker shape changes so existing users see the
/// flow again. Stored in [`PersistedFirstRun::completed_version`].
pub const FLOW_VERSION: u32 = 1;
/// Top-level `settings.json` key holding the marker.
pub const SETTINGS_KEY: &str = "first_run";

/// The onboarding steps, in the exact order the machine visits them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Step {
    /// Local-only privacy notice; the user must acknowledge it.
    Welcome,
    /// Explicit playback engine choice.
    Engine,
    /// Optional local library roots.
    LibraryFolders,
    /// Windows file associations; strictly opt-in.
    FileAssociations,
    /// Remote metadata providers; skip or decide later.
    MetadataProvider,
    /// Appearance and playback power defaults.
    Appearance,
    /// Review and complete.
    Finish,
}

impl Step {
    pub const ALL: [Self; 7] = [
        Self::Welcome,
        Self::Engine,
        Self::LibraryFolders,
        Self::FileAssociations,
        Self::MetadataProvider,
        Self::Appearance,
        Self::Finish,
    ];

    pub fn index(self) -> usize {
        Self::ALL
            .iter()
            .position(|step| *step == self)
            .expect("step belongs to ALL")
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Welcome => "Welcome and privacy",
            Self::Engine => "Playback engine",
            Self::LibraryFolders => "Library folders",
            Self::FileAssociations => "File associations",
            Self::MetadataProvider => "Metadata providers",
            Self::Appearance => "Appearance and power",
            Self::Finish => "Finish",
        }
    }

    /// Required steps need an explicit decision; the rest can be skipped with
    /// their recommended defaults.
    pub fn is_skippable(self) -> bool {
        matches!(
            self,
            Self::LibraryFolders
                | Self::FileAssociations
                | Self::MetadataProvider
                | Self::Appearance
        )
    }
}

/// Explicit engine choice. `Auto` is reserved for later settings; onboarding
/// records what the user actually picked.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EngineChoice {
    Native,
}

impl EngineChoice {
    pub fn label(self) -> &'static str {
        "native"
    }
}

/// Injected capability snapshot. No probing happens inside the state machine.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Health {
    pub native_available: bool,
}

impl Health {
    /// Read the real environment once at host startup. The model only consumes
    /// the resulting plain data. Local playback uses the built-in Rust engine;
    /// an explicit FFmpeg opt-out makes the native choice unavailable.
    pub fn detect() -> Self {
        Self::detect_for(std::env::var("NOVA_ENGINE").ok().as_deref())
    }

    pub(crate) fn detect_for(engine: Option<&str>) -> Self {
        Self {
            native_available: crate::engine::rust_local_available(engine),
        }
    }

    pub fn supports(self, _choice: EngineChoice) -> bool {
        self.native_available
    }

    pub fn recommended_engine(self) -> EngineChoice {
        EngineChoice::Native
    }
}

/// The metadata step never turns a remote provider on.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MetadataChoice {
    #[default]
    Skip,
    Later,
}

impl MetadataChoice {
    /// Always false. Provider credentials and opt-in live in provider settings.
    pub fn enables_remote(self) -> bool {
        false
    }
}

/// Appearance flags that mirror the current `Settings` defaults.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    pub mica: bool,
    pub window_transparent: bool,
    pub remember_position: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            mica: true,
            window_transparent: true,
            remember_position: true,
        }
    }
}

/// Playback power defaults, matching `windows_power::PowerPolicy`: no
/// inhibition until the user asks for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PowerDefaults {
    pub prevent_sleep: bool,
    pub prevent_display_sleep: bool,
}

/// Everything the user decided, with no secret, path outside the chosen roots
/// or remote-provider enablement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Answers {
    pub privacy_acknowledged: bool,
    pub engine: EngineChoice,
    pub library_folders: Vec<PathBuf>,
    pub file_associations: bool,
    pub metadata: MetadataChoice,
    pub appearance: Appearance,
    pub power: PowerDefaults,
}

impl Default for Answers {
    fn default() -> Self {
        Self::recommended(Health::default())
    }
}

impl Answers {
    /// Safe starting point: privacy not acknowledged yet, available engine,
    /// no folders, no associations, no remote metadata, existing look and power
    /// behaviour.
    pub fn recommended(health: Health) -> Self {
        Self {
            privacy_acknowledged: false,
            engine: health.recommended_engine(),
            library_folders: Vec::new(),
            file_associations: false,
            metadata: MetadataChoice::Skip,
            appearance: Appearance::default(),
            power: PowerDefaults::default(),
        }
    }

    fn restore_step(&mut self, step: Step, health: Health) {
        let fresh = Self::recommended(health);
        match step {
            Step::Welcome => self.privacy_acknowledged = fresh.privacy_acknowledged,
            Step::Engine => self.engine = fresh.engine,
            Step::LibraryFolders => self.library_folders = fresh.library_folders,
            Step::FileAssociations => self.file_associations = fresh.file_associations,
            Step::MetadataProvider => self.metadata = fresh.metadata,
            Step::Appearance => {
                self.appearance = fresh.appearance;
                self.power = fresh.power;
            }
            Step::Finish => {}
        }
    }

    /// False for every possible answer in this flow.
    pub fn remote_metadata_enabled(&self) -> bool {
        self.metadata.enables_remote()
    }
}

/// Completion marker, safe to keep in `settings.json`. Version 0 means never
/// completed, so old settings files always trigger onboarding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedFirstRun {
    pub completed_version: u32,
    /// Host-injected wall-clock seconds; never read from inside this module.
    pub completed_at_unix_secs: Option<u64>,
}

impl PersistedFirstRun {
    pub fn for_version(version: u32, now_unix_secs: u64) -> Self {
        Self {
            completed_version: version,
            completed_at_unix_secs: Some(now_unix_secs),
        }
    }
}

/// True when a flow version has not been completed yet.
pub fn should_run(persisted: &PersistedFirstRun, version: u32) -> bool {
    persisted.completed_version != version
}

/// Read the marker from a full `settings.json`-shaped document. Unrelated keys
/// are ignored; a missing or malformed marker means "never completed".
pub fn from_settings_json(json: &str) -> PersistedFirstRun {
    serde_json::from_str::<Value>(json)
        .ok()
        .and_then(|root| root.get(SETTINGS_KEY).cloned())
        .and_then(|value| serde_json::from_value(value).ok())
        .unwrap_or_default()
}

/// Return settings-shaped JSON with the marker set. Pure transformation: the
/// caller still owns backup and the atomic write. Unknown keys survive because
/// the top-level document stays a JSON object (and `Settings::extras` keeps
/// them on the next load).
pub fn merge_into_settings_json(
    json: &str,
    marker: &PersistedFirstRun,
) -> std::result::Result<String, serde_json::Error> {
    let mut root: Map<String, Value> = serde_json::from_str(json)?;
    root.insert(SETTINGS_KEY.to_owned(), serde_json::to_value(marker)?);
    serde_json::to_string_pretty(&Value::Object(root))
}

/// A step-specific rule that failed. Messages never echo user data.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    PrivacyNotAcknowledged,
    EngineUnavailable(EngineChoice),
    InvalidFolder { index: usize },
    DuplicateFolder { index: usize },
}

impl fmt::Display for ValidationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrivacyNotAcknowledged => f.write_str("privacy notice is not acknowledged"),
            Self::EngineUnavailable(choice) => {
                write!(f, "{} engine is not available", choice.label())
            }
            Self::InvalidFolder { index } => write!(f, "library folder {index} is invalid"),
            Self::DuplicateFolder { index } => write!(f, "library folder {index} is duplicated"),
        }
    }
}

impl std::error::Error for ValidationError {}

/// Why a transition was refused.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FirstRunError {
    Invalid(ValidationError),
    CannotGoBack,
    CannotSkip(Step),
    NoNextStep,
    NotFinished,
    AlreadyComplete,
}

impl fmt::Display for FirstRunError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(error) => write!(f, "cannot continue: {error}"),
            Self::CannotGoBack => f.write_str("already at the first step"),
            Self::CannotSkip(step) => write!(f, "{} cannot be skipped", step.title()),
            Self::NoNextStep => f.write_str("finish the flow with complete"),
            Self::NotFinished => f.write_str("the flow is not on its last step"),
            Self::AlreadyComplete => f.write_str("onboarding is already complete"),
        }
    }
}

impl std::error::Error for FirstRunError {}

impl From<ValidationError> for FirstRunError {
    fn from(error: ValidationError) -> Self {
        Self::Invalid(error)
    }
}

pub type Result<T> = std::result::Result<T, FirstRunError>;

/// The onboarding machine. Everything except the step and completion marker is
/// caller-owned answer data reached through [`Self::answers_mut`], then checked
/// on the next transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FirstRun {
    version: u32,
    step: Step,
    health: Health,
    answers: Answers,
    completion: Option<PersistedFirstRun>,
}

impl FirstRun {
    pub fn new(version: u32, health: Health) -> Self {
        Self::from_answers(version, health, Answers::recommended(health))
    }

    pub fn from_answers(version: u32, health: Health, answers: Answers) -> Self {
        Self {
            version,
            step: Step::Welcome,
            health,
            answers,
            completion: None,
        }
    }

    pub fn version(&self) -> u32 {
        self.version
    }

    pub fn health(&self) -> Health {
        self.health
    }

    /// Replace the injected capability snapshot without losing answers,
    /// progress or the completion marker. The host refreshes this when an
    /// engine is installed or removed while the wizard is open.
    pub fn set_health(&mut self, health: Health) {
        self.health = health;
    }

    pub fn step(&self) -> Step {
        self.step
    }

    pub fn answers(&self) -> &Answers {
        &self.answers
    }

    pub fn answers_mut(&mut self) -> &mut Answers {
        &mut self.answers
    }

    pub fn completion(&self) -> Option<PersistedFirstRun> {
        self.completion
    }

    pub fn needs_run(&self, persisted: &PersistedFirstRun) -> bool {
        should_run(persisted, self.version)
    }

    pub fn validate_current(&self) -> Result<()> {
        self.validate_step(self.step)
    }

    /// Check every step, not just the visited one: the host may re-open a
    /// previous step with `back` and leave it invalid before finishing.
    pub fn validate_all(&self) -> Result<()> {
        for step in Step::ALL {
            self.validate_step(step)?;
        }
        Ok(())
    }

    fn validate_step(&self, step: Step) -> Result<()> {
        match step {
            Step::Welcome if !self.answers.privacy_acknowledged => {
                Err(ValidationError::PrivacyNotAcknowledged.into())
            }
            Step::Engine if !self.health.supports(self.answers.engine) => {
                Err(ValidationError::EngineUnavailable(self.answers.engine).into())
            }
            Step::LibraryFolders => validate_folders(&self.answers.library_folders),
            _ => Ok(()),
        }
    }

    /// Validate the current step, then advance. Named `next` to match the
    /// host-facing state-machine vocabulary, not the `Iterator` trait.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Step> {
        if self.completion.is_some() {
            return Err(FirstRunError::AlreadyComplete);
        }
        self.validate_current()?;
        let next = Step::ALL
            .get(self.step.index() + 1)
            .copied()
            .ok_or(FirstRunError::NoNextStep)?;
        self.step = next;
        Ok(next)
    }

    /// Go back without losing answers.
    pub fn back(&mut self) -> Result<Step> {
        if self.completion.is_some() {
            return Err(FirstRunError::AlreadyComplete);
        }
        let index = self.step.index();
        if index == 0 {
            return Err(FirstRunError::CannotGoBack);
        }
        self.step = Step::ALL[index - 1];
        Ok(self.step)
    }

    /// Reset this step to its recommended defaults and advance. Required
    /// steps cannot be skipped.
    pub fn skip(&mut self) -> Result<Step> {
        if self.completion.is_some() {
            return Err(FirstRunError::AlreadyComplete);
        }
        if !self.step.is_skippable() {
            return Err(FirstRunError::CannotSkip(self.step));
        }
        self.answers.restore_step(self.step, self.health);
        self.next()
    }

    /// Finish only from the last step, after revalidating every step. The
    /// returned marker is for the caller to persist; nothing is written here.
    pub fn complete(&mut self, now_unix_secs: u64) -> Result<PersistedFirstRun> {
        if self.completion.is_some() {
            return Err(FirstRunError::AlreadyComplete);
        }
        if self.step != Step::Finish {
            return Err(FirstRunError::NotFinished);
        }
        self.validate_all()?;
        let marker = PersistedFirstRun::for_version(self.version, now_unix_secs);
        self.completion = Some(marker);
        Ok(marker)
    }
}

fn validate_folders(folders: &[PathBuf]) -> Result<()> {
    let mut seen = BTreeSet::new();
    for (index, folder) in folders.iter().enumerate() {
        if folder.as_os_str().is_empty()
            || !folder.is_absolute()
            || folder.to_string_lossy().contains('\0')
        {
            return Err(ValidationError::InvalidFolder { index }.into());
        }
        if !seen.insert(folder.clone()) {
            return Err(ValidationError::DuplicateFolder { index }.into());
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::Settings;
    use serde_json::json;

    fn health() -> Health {
        Health {
            native_available: true,
        }
    }

    fn media_dir() -> PathBuf {
        std::env::temp_dir().join("nova-first-run-media")
    }

    fn acknowledge(flow: &mut FirstRun) {
        flow.answers_mut().privacy_acknowledged = true;
    }

    fn walk_to(flow: &mut FirstRun, target: Step) {
        while flow.step() != target {
            acknowledge(flow);
            flow.next().unwrap();
        }
    }

    fn flow() -> FirstRun {
        FirstRun::new(FLOW_VERSION, health())
    }

    #[test]
    fn steps_are_visited_in_the_documented_order() {
        let expected = [
            Step::Welcome,
            Step::Engine,
            Step::LibraryFolders,
            Step::FileAssociations,
            Step::MetadataProvider,
            Step::Appearance,
            Step::Finish,
        ];
        assert_eq!(Step::ALL, expected);
        let mut flow = flow();
        assert_eq!(flow.step(), Step::Welcome);
        for (index, step) in expected.iter().enumerate().skip(1) {
            acknowledge(&mut flow);
            assert_eq!(flow.next().unwrap(), *step);
            assert_eq!(flow.step().index(), index);
        }
        assert_eq!(flow.next(), Err(FirstRunError::NoNextStep));
    }

    #[test]
    fn required_steps_are_validated_before_advancing() {
        let mut flow = flow();
        assert_eq!(
            flow.next(),
            Err(FirstRunError::Invalid(
                ValidationError::PrivacyNotAcknowledged
            ))
        );
        acknowledge(&mut flow);
        assert_eq!(flow.next().unwrap(), Step::Engine);

        let mut unavailable = health();
        unavailable.native_available = false;
        let mut flow = FirstRun::new(FLOW_VERSION, unavailable);
        acknowledge(&mut flow);
        assert_eq!(flow.next().unwrap(), Step::Engine);
        flow.answers_mut().engine = EngineChoice::Native;
        assert_eq!(
            flow.next(),
            Err(FirstRunError::Invalid(ValidationError::EngineUnavailable(
                EngineChoice::Native
            )))
        );
        assert_eq!(flow.step(), Step::Engine);
        let mut available = FirstRun::new(FLOW_VERSION, health());
        acknowledge(&mut available);
        assert_eq!(available.next().unwrap(), Step::Engine);
        available.answers_mut().engine = EngineChoice::Native;
        assert_eq!(available.next().unwrap(), Step::LibraryFolders);
    }

    #[test]
    fn local_health_does_not_require_ffmpeg_and_follows_the_effective_engine() {
        assert!(
            Health::detect_for(None).native_available,
            "default local Rust playback must not depend on FFmpeg/ffprobe"
        );
        assert!(Health::detect_for(Some("rust")).native_available);
        assert!(Health::detect_for(Some("auto")).native_available);
        assert!(
            !Health::detect_for(Some("ffmpeg")).native_available,
            "a forced FFmpeg session must not claim native availability"
        );
        assert!(Health::detect_for(None).supports(EngineChoice::Native));
    }

    #[test]
    fn library_folders_are_optional_but_must_be_valid() {
        let mut flow = flow();
        walk_to(&mut flow, Step::LibraryFolders);
        let folders = flow.answers_mut();
        folders.library_folders = vec![PathBuf::from("relative\\media")];
        assert_eq!(
            flow.next(),
            Err(FirstRunError::Invalid(ValidationError::InvalidFolder {
                index: 0
            }))
        );
        flow.answers_mut().library_folders = vec![media_dir().join("bad\0name")];
        assert_eq!(
            flow.next(),
            Err(FirstRunError::Invalid(ValidationError::InvalidFolder {
                index: 0
            }))
        );
        flow.answers_mut().library_folders = vec![media_dir(), media_dir()];
        assert_eq!(
            flow.next(),
            Err(FirstRunError::Invalid(ValidationError::DuplicateFolder {
                index: 1
            }))
        );
        flow.answers_mut().library_folders.clear();
        assert_eq!(flow.next().unwrap(), Step::FileAssociations);
    }

    #[test]
    fn skipping_resets_defaults_and_never_enables_opt_ins() {
        let mut flow = flow();
        assert_eq!(flow.skip(), Err(FirstRunError::CannotSkip(Step::Welcome)));
        walk_to(&mut flow, Step::LibraryFolders);
        flow.answers_mut().library_folders = vec![media_dir()];
        assert_eq!(flow.skip().unwrap(), Step::FileAssociations);
        assert!(flow.answers().library_folders.is_empty());

        flow.answers_mut().file_associations = true;
        assert_eq!(flow.skip().unwrap(), Step::MetadataProvider);
        assert!(!flow.answers().file_associations);

        flow.answers_mut().metadata = MetadataChoice::Later;
        assert_eq!(flow.skip().unwrap(), Step::Appearance);
        assert_eq!(flow.answers().metadata, MetadataChoice::Skip);

        flow.answers_mut().appearance.mica = false;
        flow.answers_mut().power.prevent_sleep = true;
        assert_eq!(flow.skip().unwrap(), Step::Finish);
        assert_eq!(flow.answers().appearance, Appearance::default());
        assert_eq!(flow.answers().power, PowerDefaults::default());
        assert_eq!(flow.skip(), Err(FirstRunError::CannotSkip(Step::Finish)));
    }

    #[test]
    fn back_preserves_answers_and_stops_at_the_first_step() {
        let mut flow = flow();
        assert_eq!(flow.back(), Err(FirstRunError::CannotGoBack));
        walk_to(&mut flow, Step::FileAssociations);
        flow.answers_mut().library_folders = vec![media_dir()];
        assert_eq!(flow.next().unwrap(), Step::MetadataProvider);
        assert_eq!(flow.back().unwrap(), Step::FileAssociations);
        assert_eq!(flow.back().unwrap(), Step::LibraryFolders);
        assert_eq!(flow.answers().library_folders, vec![media_dir()]);
        assert_eq!(flow.back().unwrap(), Step::Engine);
        assert_eq!(flow.answers().engine, EngineChoice::Native);
    }

    #[test]
    fn defaults_follow_health_and_stay_local_only() {
        let native_only = Health {
            native_available: true,
        };
        assert_eq!(
            FirstRun::new(FLOW_VERSION, native_only).answers().engine,
            EngineChoice::Native
        );
        let neither = Health::default();
        let mut unavailable = FirstRun::new(FLOW_VERSION, neither);
        acknowledge(&mut unavailable);
        assert_eq!(unavailable.answers().engine, EngineChoice::Native);
        assert_eq!(unavailable.next().unwrap(), Step::Engine);
        assert_eq!(
            unavailable.next(),
            Err(FirstRunError::Invalid(ValidationError::EngineUnavailable(
                EngineChoice::Native
            )))
        );

        let answers = flow().answers().clone();
        assert!(!answers.privacy_acknowledged);
        assert!(answers.library_folders.is_empty());
        assert!(!answers.file_associations);
        assert_eq!(answers.metadata, MetadataChoice::Skip);
        assert!(!answers.remote_metadata_enabled());
        for choice in [MetadataChoice::Skip, MetadataChoice::Later] {
            assert!(!choice.enables_remote());
        }
        assert_eq!(answers.appearance, Appearance::default());
        assert_eq!(answers.power, PowerDefaults::default());
    }

    #[test]
    fn completion_is_validated_and_persists_in_settings_shape() {
        let mut flow = flow();
        walk_to(&mut flow, Step::Finish);
        flow.answers_mut().library_folders = vec![PathBuf::from("relative")];
        assert_eq!(
            flow.complete(1_700_000_000),
            Err(FirstRunError::Invalid(ValidationError::InvalidFolder {
                index: 0
            }))
        );
        flow.answers_mut().library_folders.clear();
        let marker = flow.complete(1_700_000_000).unwrap();
        assert_eq!(
            marker,
            PersistedFirstRun {
                completed_version: FLOW_VERSION,
                completed_at_unix_secs: Some(1_700_000_000),
            }
        );
        assert_eq!(flow.completion(), Some(marker));
        assert_eq!(flow.complete(1), Err(FirstRunError::AlreadyComplete));
        assert_eq!(flow.next(), Err(FirstRunError::AlreadyComplete));
        assert_eq!(flow.back(), Err(FirstRunError::AlreadyComplete));
        assert!(!flow.needs_run(&marker));

        let settings_json = r#"{"volume":0.6,"some_future_key":{"nested":true},"first_run":{"completed_version":0}}"#;
        let merged = merge_into_settings_json(settings_json, &marker).unwrap();
        let settings: Settings = serde_json::from_str(&merged).unwrap();
        assert_eq!(settings.volume, 0.6);
        assert_eq!(settings.extras["some_future_key"], json!({"nested": true}));
        assert_eq!(
            settings.extras[SETTINGS_KEY],
            serde_json::to_value(marker).unwrap()
        );
        assert_eq!(from_settings_json(&merged), marker);
    }

    #[test]
    fn a_version_bump_reruns_onboarding_with_fresh_answers() {
        let marker = PersistedFirstRun::for_version(FLOW_VERSION, 12);
        assert!(!should_run(&marker, FLOW_VERSION));
        assert!(should_run(&marker, FLOW_VERSION + 1));

        let json = merge_into_settings_json("{}", &marker).unwrap();
        let loaded = from_settings_json(&json);
        let fresh = FirstRun::new(FLOW_VERSION + 1, health());
        assert!(fresh.needs_run(&loaded));
        assert_eq!(fresh.step(), Step::Welcome);
        assert!(fresh.completion().is_none());
        assert!(!fresh.answers().privacy_acknowledged);
        assert_eq!(fresh.answers().metadata, MetadataChoice::Skip);
        assert!(!fresh.answers().file_associations);
    }

    #[test]
    fn missing_or_malformed_markers_mean_never_completed() {
        let defaults = PersistedFirstRun::default();
        assert_eq!(from_settings_json(r#"{"volume":0.5}"#), defaults);
        assert_eq!(
            from_settings_json(r#"{"first_run":{"completed_version":"bogus"}}"#),
            defaults
        );
        assert_eq!(from_settings_json("not json"), defaults);
        assert!(should_run(&defaults, FLOW_VERSION));
        assert!(merge_into_settings_json("[]", &defaults).is_err());
    }
}
