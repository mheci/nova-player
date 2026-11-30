//! UI-free model for the "run at startup / background" preference.
//!
//! This module describes one HKCU Run entry plus Nova-owned marker values. It
//! never opens a registry key, writes a value, creates a shortcut or loads
//! GPUI; callers own application of the [`StartupDiff`] returned by
//! [`StartupPlan::apply`] / [`StartupPlan::revert`].
//!
//! Choice of mechanism: the **HKCU Run registry value**, not a Startup-folder
//! shortcut. One REG_SZ carries the whole launch command, it is per-user, and
//! its value name is the identity used by `StartupApproved\Run`. A `.lnk` would
//! need COM/IShellLink plus a binary payload and a second place to read back.
//! The alternative is intentionally not planned here.
//!
//! `StartupApproved\Run` is owned by the user through Windows Settings. This
//! module never plans a value under that key; callers may pass a snapshot of
//! the approval state to [`StartupPlan::read_state`], and only then is a
//! "disabled by Windows" hint produced.

use std::fmt;

use crate::shell_integration::{
    self, AppIdentity, RegistryKind, RegistryState, RegistryValue, RegistryValueRef,
};

/// Per-user autostart list entry.
pub const RUN_KEY: &str = r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Run";
/// Nova-owned markers: what was chosen and who chose it.
pub const STARTUP_SETTINGS_KEY: &str = r"HKEY_CURRENT_USER\Software\NovaPlayer\Startup";
pub const RUN_VALUE_NAME: &str = "NovaPlayer";
pub const MODE_VALUE_NAME: &str = "Mode";
pub const OWNER_VALUE_NAME: &str = "Owner";
/// User-owned approval data. Read only; never part of a [`StartupPlan`].
pub const STARTUP_APPROVED_KEY: &str =
    r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
pub const DISABLED_BY_WINDOWS_HINT: &str =
    "Nova is disabled in Windows Settings > Apps > Startup; Windows controls that switch.";
/// Ceiling for the whole REG_SZ command line, including the quoted executable.
pub const MAX_COMMAND_BYTES: usize = 8 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StartupMode {
    Off,
    Minimized,
    Tray,
    Normal,
}

impl StartupMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Minimized => "minimized",
            Self::Tray => "tray",
            Self::Normal => "normal",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "off" => Some(Self::Off),
            "minimized" => Some(Self::Minimized),
            "tray" => Some(Self::Tray),
            "normal" => Some(Self::Normal),
            _ => None,
        }
    }

    /// Flags appended to the executable. These are the only flags the startup
    /// command contains; anything else arrives through `extra_args` and is
    /// validated before it is quoted.
    pub fn args(self) -> &'static [&'static str] {
        match self {
            Self::Off => &[],
            Self::Minimized => &["--minimized"],
            Self::Tray => &["--tray"],
            Self::Normal => &[],
        }
    }

    pub fn runs_at_startup(self) -> bool {
        self != Self::Off
    }
}

impl fmt::Display for StartupMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Who wrote the preference. Installer-owned settings are reported as such so
/// a settings surface can disable the user toggle instead of silently losing
/// the installer's choice.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum StartupOwner {
    Installer,
    User,
}

impl StartupOwner {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Installer => "installer",
            Self::User => "user",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "installer" => Some(Self::Installer),
            "user" => Some(Self::User),
            _ => None,
        }
    }
}

impl fmt::Display for StartupOwner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Snapshot of the user-owned Windows approval for our Run entry. Supplying
/// `None` means "unknown", not "enabled": no hint is invented.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupApproval {
    Enabled,
    Disabled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupError {
    InvalidExecutable,
    InvalidArgument,
    UnsafeMetacharacter,
    OversizedCommand,
}

impl fmt::Display for StartupError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidExecutable => "executable must be an absolute .exe path",
            Self::InvalidArgument => "empty or whitespace-padded startup argument",
            Self::UnsafeMetacharacter => "unsafe character in startup argument",
            Self::OversizedCommand => "startup command exceeds the size limit",
        };
        f.write_str(message)
    }
}

impl std::error::Error for StartupError {}

impl From<shell_integration::ShellError> for StartupError {
    fn from(error: shell_integration::ShellError) -> Self {
        use shell_integration::ShellError as E;
        match error {
            E::InvalidExecutable => Self::InvalidExecutable,
            E::ControlCharacter | E::QuoteInArgument | E::UnsafeMetacharacter => {
                Self::UnsafeMetacharacter
            }
            E::Oversized => Self::OversizedCommand,
            _ => Self::InvalidArgument,
        }
    }
}

pub type Result<T> = std::result::Result<T, StartupError>;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupConfig {
    pub mode: StartupMode,
    pub owner: StartupOwner,
    /// Additional already-separated arguments, validated and quoted like the
    /// mode flags. Empty for the common case.
    pub extra_args: Vec<String>,
}

impl Default for StartupConfig {
    fn default() -> Self {
        Self {
            mode: StartupMode::Off,
            owner: StartupOwner::User,
            extra_args: Vec::new(),
        }
    }
}

impl StartupConfig {
    pub fn new(mode: StartupMode, owner: StartupOwner) -> Self {
        Self {
            mode,
            owner,
            ..Self::default()
        }
    }

    pub fn user(mode: StartupMode) -> Self {
        Self::new(mode, StartupOwner::User)
    }

    pub fn installer(mode: StartupMode) -> Self {
        Self::new(mode, StartupOwner::Installer)
    }

    pub fn with_arg(mut self, arg: impl Into<String>) -> Self {
        self.extra_args.push(arg.into());
        self
    }
}

fn sz(key: &str, name: &str, value: &str) -> RegistryValue {
    RegistryValue {
        key: key.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        kind: RegistryKind::Sz,
    }
}

fn reference(key: &str, name: &str) -> RegistryValueRef {
    RegistryValueRef {
        key: key.to_owned(),
        name: name.to_owned(),
    }
}

/// Build the quoted REG_SZ command. `format_command_line` validates each
/// argument and applies MSVC quoting, so shell metacharacters cannot split the
/// line; the caller's executable is revalidated because `AppIdentity` fields
/// are public.
pub fn startup_command(app: &AppIdentity, config: &StartupConfig) -> Result<String> {
    shell_integration::validate_executable(&app.executable)
        .map_err(|_| StartupError::InvalidExecutable)?;
    let mut args: Vec<&str> = config.mode.args().to_vec();
    for arg in &config.extra_args {
        args.push(arg.as_str());
    }
    let command = shell_integration::format_command_line(&app.executable, &args)?;
    if command.len() > MAX_COMMAND_BYTES {
        return Err(StartupError::OversizedCommand);
    }
    Ok(command)
}

/// Pure description of the desired startup registration.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupPlan {
    /// Always our executable, kept to recognise stray Run entries.
    pub executable: String,
    /// `None` for `StartupMode::Off`.
    pub run: Option<RegistryValue>,
    /// Mode and owner markers under our own key.
    pub markers: Vec<RegistryValue>,
}

impl StartupPlan {
    pub fn new(app: &AppIdentity, config: &StartupConfig) -> Result<Self> {
        let command = startup_command(app, config)?;
        let run = config
            .mode
            .runs_at_startup()
            .then(|| sz(RUN_KEY, RUN_VALUE_NAME, &command));
        let markers = vec![
            sz(STARTUP_SETTINGS_KEY, MODE_VALUE_NAME, config.mode.as_str()),
            sz(
                STARTUP_SETTINGS_KEY,
                OWNER_VALUE_NAME,
                config.owner.as_str(),
            ),
        ];
        Ok(Self {
            executable: app.executable.clone(),
            run,
            markers,
        })
    }

    /// Every value this plan may write, sorted so equal plans render equally.
    /// `StartupApproved` is deliberately absent.
    pub fn values(&self) -> Vec<RegistryValue> {
        let mut values = self.markers.clone();
        values.extend(self.run.clone());
        values.sort();
        values.dedup();
        values
    }

    pub fn run_reference(&self) -> RegistryValueRef {
        reference(RUN_KEY, RUN_VALUE_NAME)
    }

    /// Other Run entries that launch this executable. They are reported, never
    /// silently deleted: another value name may belong to a different tool.
    pub fn duplicate_entries(&self, state: &RegistryState) -> Vec<RegistryValueRef> {
        let ours = self.run_reference();
        let mut duplicates: Vec<RegistryValueRef> = state
            .iter()
            .filter(|(reference, value)| {
                reference.key.eq_ignore_ascii_case(RUN_KEY)
                    && !reference.name.eq_ignore_ascii_case(&ours.name)
                    && targets_executable(&value.value, &self.executable)
            })
            .map(|(reference, _)| reference.clone())
            .collect();
        duplicates.sort();
        duplicates
    }

    /// Read-only, idempotent view of the current state. The approval snapshot
    /// comes from the caller; this module never queries `StartupApproved`.
    pub fn read_state(
        &self,
        state: &RegistryState,
        approval: Option<StartupApproval>,
    ) -> StartupState {
        let mode = state
            .get(&reference(STARTUP_SETTINGS_KEY, MODE_VALUE_NAME))
            .and_then(|value| StartupMode::parse(&value.value));
        let owner = state
            .get(&reference(STARTUP_SETTINGS_KEY, OWNER_VALUE_NAME))
            .and_then(|value| StartupOwner::parse(&value.value))
            .unwrap_or(StartupOwner::User);
        StartupState {
            mode,
            owner,
            run_command: state
                .get(&self.run_reference())
                .map(|value| value.value.clone()),
            duplicates: self.duplicate_entries(state),
            approval,
        }
    }

    /// Dry-run apply: the values to set, the stale Nova value to remove when
    /// switching off, and the values already in place. No key is touched.
    pub fn apply(&self, state: &RegistryState) -> StartupDiff {
        let mut diff = StartupDiff::default();
        for value in self.values() {
            match state.get(&value.reference()) {
                Some(current) if current == &value => diff.unchanged.push(value),
                _ => diff.set.push(value),
            }
        }
        if self.run.is_none() && state.contains_key(&self.run_reference()) {
            diff.remove.push(self.run_reference());
        }
        diff
    }

    /// Dry-run revert: only our Run value and our markers, never a foreign
    /// autostart entry. Applying it twice yields an empty diff.
    pub fn revert(&self, state: &RegistryState) -> StartupDiff {
        let mut diff = StartupDiff::default();
        for value in self.values() {
            if state.contains_key(&value.reference()) {
                diff.remove.push(value.reference());
            }
        }
        diff
    }
}

/// Recognise our executable as the Run value's target, quoted or not. Run
/// values in the wild often omit quotes around a path containing spaces.
fn targets_executable(command: &str, executable: &str) -> bool {
    let trimmed = command.trim();
    let target = if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split_once('"')
            .map(|(target, _)| target)
            .unwrap_or(trimmed)
    } else {
        trimmed
    };
    let target = target.to_ascii_lowercase();
    let executable = executable.to_ascii_lowercase();
    target == executable
        || target
            .strip_prefix(&executable)
            .is_some_and(|tail| tail.chars().next().is_some_and(char::is_whitespace))
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StartupDiff {
    pub set: Vec<RegistryValue>,
    pub remove: Vec<RegistryValueRef>,
    pub unchanged: Vec<RegistryValue>,
}

impl StartupDiff {
    pub fn is_empty(&self) -> bool {
        self.set.is_empty() && self.remove.is_empty() && self.unchanged.is_empty()
    }

    pub fn operations(&self) -> usize {
        self.set.len() + self.remove.len()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StartupStatus {
    NotConfigured,
    Off,
    Enabled(StartupMode),
    /// Mode is stored but the Run entry is not yet written.
    Pending(StartupMode),
    DisabledByWindows,
    DuplicateEntry,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StartupState {
    pub mode: Option<StartupMode>,
    pub owner: StartupOwner,
    pub run_command: Option<String>,
    pub duplicates: Vec<RegistryValueRef>,
    pub approval: Option<StartupApproval>,
}

impl StartupState {
    pub fn is_installer_managed(&self) -> bool {
        self.owner == StartupOwner::Installer
    }

    /// Only a supplied, disabled approval produces this hint.
    pub fn hint(&self) -> Option<&'static str> {
        (self.approval == Some(StartupApproval::Disabled)).then_some(DISABLED_BY_WINDOWS_HINT)
    }

    pub fn status(&self) -> StartupStatus {
        if self.hint().is_some() {
            return StartupStatus::DisabledByWindows;
        }
        if !self.duplicates.is_empty() {
            return StartupStatus::DuplicateEntry;
        }
        match self.mode {
            None => StartupStatus::NotConfigured,
            Some(StartupMode::Off) => StartupStatus::Off,
            Some(mode) if self.run_command.is_some() => StartupStatus::Enabled(mode),
            Some(mode) => StartupStatus::Pending(mode),
        }
    }
}

/// Reference callers can *read* to learn whether Windows disabled the entry.
pub fn approval_reference() -> RegistryValueRef {
    reference(STARTUP_APPROVED_KEY, RUN_VALUE_NAME)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop_core::{self, OpenRequest};
    use std::path::PathBuf;

    fn app() -> AppIdentity {
        AppIdentity::new(r"C:\Program Files\Nova Player\nova-player.exe").unwrap()
    }

    fn apply_to(plan: &StartupPlan, state: &RegistryState) -> RegistryState {
        let mut next = state.clone();
        for value in plan.apply(state).set {
            next.insert(value.reference(), value);
        }
        for value_ref in plan.apply(state).remove {
            next.remove(&value_ref);
        }
        next
    }

    #[test]
    fn mode_maps_to_plan_values_and_flags() {
        for (mode, args) in [
            (StartupMode::Off, &[][..]),
            (StartupMode::Minimized, &["--minimized"][..]),
            (StartupMode::Tray, &["--tray"][..]),
            (StartupMode::Normal, &[][..]),
        ] {
            assert_eq!(mode.args(), args);
            let plan = StartupPlan::new(&app(), &StartupConfig::user(mode)).unwrap();
            assert_eq!(
                plan,
                StartupPlan::new(&app(), &StartupConfig::user(mode)).unwrap()
            );
            let values = plan.values();
            assert!(values.windows(2).all(|pair| pair[0] < pair[1]));
            assert_eq!(values.len(), 2 + usize::from(mode.runs_at_startup()));
            assert_eq!(
                values
                    .iter()
                    .find(|value| value.name == MODE_VALUE_NAME)
                    .map(|value| value.value.as_str()),
                Some(mode.as_str())
            );
            assert_eq!(
                values
                    .iter()
                    .find(|value| value.name == OWNER_VALUE_NAME)
                    .map(|value| value.value.as_str()),
                Some("user")
            );
            let run = values.iter().find(|value| value.key == RUN_KEY);
            assert_eq!(run.is_some(), mode.runs_at_startup());
            if let Some(run) = run {
                for flag in args {
                    assert!(run.value.contains(&format!("\"{flag}\"")));
                }
            }
        }
        assert_eq!(StartupMode::parse(" TRAY "), Some(StartupMode::Tray));
        assert_eq!(StartupMode::parse("bogus"), None);
        assert_eq!(StartupMode::Tray.to_string(), "tray");
    }

    #[test]
    fn apply_is_idempotent_and_revert_removes_only_owned_values() {
        let plan = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Tray)).unwrap();
        let foreign = sz(RUN_KEY, "OtherApp", r"C:\Other\app.exe");
        let mut state = RegistryState::new();
        state.insert(foreign.reference(), foreign.clone());

        let first = plan.apply(&state);
        assert_eq!(first.operations(), plan.values().len());
        let applied = apply_to(&plan, &state);
        let second = plan.apply(&applied);
        assert_eq!(second.operations(), 0);
        assert_eq!(second.unchanged, plan.values());
        assert_eq!(plan.apply(&applied), plan.apply(&applied));
        assert_eq!(applied.get(&foreign.reference()), Some(&foreign));

        let reverted = plan.revert(&applied);
        assert_eq!(reverted.operations(), plan.values().len());
        let mut clean = applied;
        for value_ref in reverted.remove {
            clean.remove(&value_ref);
        }
        assert_eq!(plan.revert(&clean), StartupDiff::default());
        assert_eq!(clean.len(), 1);
    }

    #[test]
    fn switching_off_removes_only_our_run_entry() {
        let on = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Minimized)).unwrap();
        let state = apply_to(&on, &RegistryState::new());
        let off = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Off)).unwrap();
        let diff = off.apply(&state);
        assert_eq!(diff.remove, vec![off.run_reference()]);
        assert_eq!(
            diff.set
                .iter()
                .find(|value| value.name == MODE_VALUE_NAME)
                .map(|value| value.value.as_str()),
            Some("off")
        );
        assert_eq!(off.values().len(), 2);
    }

    #[test]
    fn duplicate_run_entries_are_detected_and_not_created() {
        let plan = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Tray)).unwrap();
        let mut state = apply_to(&plan, &RegistryState::new());
        state.insert(
            reference(RUN_KEY, "NovaLeftover"),
            sz(RUN_KEY, "NovaLeftover", &app().executable),
        );
        let duplicates = plan.duplicate_entries(&state);
        assert_eq!(duplicates, vec![reference(RUN_KEY, "NovaLeftover")]);
        assert_eq!(
            plan.read_state(&state, None).status(),
            StartupStatus::DuplicateEntry
        );
        // Applying over the duplicate still writes one Run value and never
        // sets or removes the foreign one.
        let diff = plan.apply(&state);
        assert_eq!(diff.set.len(), 0);
        assert!(!diff.remove.iter().any(|value| value.name == "NovaLeftover"));
    }

    #[test]
    fn command_is_quoted_and_round_trips_through_desktop_core() {
        let config = StartupConfig::user(StartupMode::Tray).with_arg(r"C:\Media\A & B\");
        let command = startup_command(&app(), &config).unwrap();
        assert_eq!(
            command,
            r#""C:\Program Files\Nova Player\nova-player.exe" "--tray" "C:\Media\A & B\\""#
        );
        let exe = shell_integration::quote_arg(&app().executable).unwrap();
        let rest = command.strip_prefix(&format!("{exe} \"--tray\" ")).unwrap();
        assert_eq!(
            desktop_core::parse_command_line(rest).unwrap(),
            vec![OpenRequest::Directory(PathBuf::from(r"C:\Media\A & B\"))]
        );
        let plain = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Normal))
            .unwrap()
            .run
            .unwrap()
            .value;
        assert_eq!(plain, format!("\"{}\"", app().executable));
    }

    #[test]
    fn invalid_paths_arguments_and_lengths_are_rejected() {
        for exe in [
            "nova-player.exe",
            r"C:\Program Files\nova-player.dll",
            r"C:\Program Files\%NOVA%\nova-player.exe",
        ] {
            let bad = AppIdentity {
                executable: exe.to_owned(),
                ..app()
            };
            assert_eq!(
                StartupPlan::new(&bad, &StartupConfig::user(StartupMode::Tray)),
                Err(StartupError::InvalidExecutable),
                "must reject {exe}"
            );
        }
        for arg in ["a|b", "a>b", "a^b", "a\"b", "a\nb", "%PATH%", " padded"] {
            let config = StartupConfig::user(StartupMode::Normal).with_arg(arg);
            assert!(
                startup_command(&app(), &config).is_err(),
                "must reject {arg:?}"
            );
        }
        let long = StartupConfig::user(StartupMode::Normal).with_arg("x".repeat(MAX_COMMAND_BYTES));
        assert_eq!(
            startup_command(&app(), &long),
            Err(StartupError::OversizedCommand)
        );
    }

    #[test]
    fn disabled_by_windows_hint_requires_a_supplied_snapshot() {
        let plan = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Normal)).unwrap();
        let state = apply_to(&plan, &RegistryState::new());
        assert_eq!(plan.read_state(&state, None).hint(), None);
        assert_eq!(
            plan.read_state(&state, None).status(),
            StartupStatus::Enabled(StartupMode::Normal)
        );
        assert_eq!(
            plan.read_state(&state, Some(StartupApproval::Enabled))
                .hint(),
            None
        );
        let disabled = plan.read_state(&state, Some(StartupApproval::Disabled));
        assert_eq!(disabled.hint(), Some(DISABLED_BY_WINDOWS_HINT));
        assert_eq!(disabled.status(), StartupStatus::DisabledByWindows);
        // The approval key is read by the caller only: never in a plan.
        assert!(plan
            .values()
            .iter()
            .all(|value| !value.key.eq_ignore_ascii_case(STARTUP_APPROVED_KEY)));
        assert_eq!(approval_reference().key, STARTUP_APPROVED_KEY);
    }

    #[test]
    fn installer_and_user_ownership_are_reported_from_markers() {
        let installed =
            StartupPlan::new(&app(), &StartupConfig::installer(StartupMode::Tray)).unwrap();
        let state = apply_to(&installed, &RegistryState::new());
        let read = installed.read_state(&state, None);
        assert!(read.is_installer_managed());
        assert_eq!(read.owner, StartupOwner::Installer);
        assert_eq!(read.mode, Some(StartupMode::Tray));

        let user = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Normal)).unwrap();
        let toggled = apply_to(&user, &state);
        let read = user.read_state(&toggled, None);
        assert!(!read.is_installer_managed());
        assert_eq!(read.owner, StartupOwner::User);
        assert_eq!(read.mode, Some(StartupMode::Normal));

        let mut empty = RegistryState::new();
        empty.insert(
            reference(STARTUP_SETTINGS_KEY, OWNER_VALUE_NAME),
            sz(STARTUP_SETTINGS_KEY, OWNER_VALUE_NAME, "unknown"),
        );
        assert_eq!(user.read_state(&empty, None).owner, StartupOwner::User);
    }

    #[test]
    fn pending_and_unconfigured_states_are_distinguished() {
        let plan = StartupPlan::new(&app(), &StartupConfig::user(StartupMode::Minimized)).unwrap();
        let mut state = RegistryState::new();
        assert_eq!(
            plan.read_state(&state, None).status(),
            StartupStatus::NotConfigured
        );
        for value in plan
            .values()
            .iter()
            .filter(|value| value.key == STARTUP_SETTINGS_KEY)
        {
            state.insert(value.reference(), value.clone());
        }
        assert_eq!(
            plan.read_state(&state, None).status(),
            StartupStatus::Pending(StartupMode::Minimized)
        );
        assert_eq!(plan.apply(&state).set.len(), 1);
    }
}
