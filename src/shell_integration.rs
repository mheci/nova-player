//! UI-free, side-effect-free Windows shell-integration model.
//!
//! This module describes what a future desktop slice would register: app
//! identity, per-extension ProgIDs, a `nova://` handler, an HKCU registry plan,
//! its uninstall/repair inverse and jump-list tasks. It never opens a registry
//! key, starts a process or loads GPUI. Callers own application of the plan.
//!
//! Windows gives each user a protected `UserChoice` hash for real defaults, so
//! the plan only advertises Nova through `Capabilities` /
//! `RegisteredApplications` and `OpenWithProgids`; it cannot silently replace
//! another player's default.

use std::collections::BTreeMap;
use std::fmt;
use std::path::Path;

use crate::desktop_core::{self, OpenRequest};

/// The identity Windows uses to group shortcuts, taskbar buttons and jump lists.
pub const APP_USER_MODEL_ID: &str = "NovaPlayer.Nova.0.2";
pub const APP_NAME: &str = "Nova Player";
pub const APP_DESCRIPTION: &str = "Play video and audio files";
pub const PROTOCOL_SCHEME: &str = "nova";
/// The only host `desktop_core` accepts inside a `nova://` URI.
pub const PROTOCOL_HOST: &str = "open";
pub const CAPABILITIES_SUBKEY: &str = r"Software\NovaPlayer\Capabilities";

const HKCU_ROOT: &str = r"HKEY_CURRENT_USER\";
const CLASSES: &str = r"Software\Classes\";
const INTEGRATION_SUBKEY: &str = r"Software\NovaPlayer\ShellIntegration";
const NOVA_APPS_PREFIX: &str = r"HKEY_CURRENT_USER\Software\NovaPlayer\";
const NOVA_PROGID_PREFIX: &str = r"HKEY_CURRENT_USER\Software\Classes\NovaPlayer.";
const NOVA_PROTOCOL_PREFIX: &str = r"HKEY_CURRENT_USER\Software\Classes\nova";
/// Canonical installed executable name used by the "Open with" application key.
const NOVA_APPLICATION_PREFIX: &str =
    r"HKEY_CURRENT_USER\Software\Classes\Applications\nova-player.exe";
/// Reuse the startup parser's bound so a planned argument can never exceed what
/// the receiving process accepts.
const MAX_INPUT_BYTES: usize = desktop_core::MAX_REQUEST_BYTES;
pub const MAX_JUMP_TASKS: usize = 10;
pub const MAX_JUMP_ARGV: usize = 8;
pub const MAX_JUMP_DISPLAY_BYTES: usize = 128;
pub const MAX_JUMP_ARG_BYTES: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MediaKind {
    Video,
    Audio,
    Playlist,
}

impl MediaKind {
    pub fn prog_id(self) -> &'static str {
        match self {
            Self::Video => "NovaPlayer.Video",
            Self::Audio => "NovaPlayer.Audio",
            Self::Playlist => "NovaPlayer.Playlist",
        }
    }

    /// Standard Windows perceived type written on the extension key.
    pub fn perceived_type(self) -> &'static str {
        match self {
            Self::Video => "video",
            Self::Audio => "audio",
            Self::Playlist => "text",
        }
    }

    pub fn description(self) -> &'static str {
        match self {
            Self::Video => "Nova Video File",
            Self::Audio => "Nova Audio File",
            Self::Playlist => "Nova Playlist File",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ExtensionAssoc {
    pub extension: &'static str,
    pub kind: MediaKind,
}

/// Extensions this registration owns. Other known formats stay with the
/// installer's broader list; this is the desktop slice's first set.
pub const MANAGED_EXTENSIONS: &[ExtensionAssoc] = &[
    ExtensionAssoc {
        extension: "mp4",
        kind: MediaKind::Video,
    },
    ExtensionAssoc {
        extension: "mkv",
        kind: MediaKind::Video,
    },
    ExtensionAssoc {
        extension: "avi",
        kind: MediaKind::Video,
    },
    ExtensionAssoc {
        extension: "webm",
        kind: MediaKind::Video,
    },
    ExtensionAssoc {
        extension: "mov",
        kind: MediaKind::Video,
    },
    ExtensionAssoc {
        extension: "m4v",
        kind: MediaKind::Video,
    },
    ExtensionAssoc {
        extension: "mp3",
        kind: MediaKind::Audio,
    },
    ExtensionAssoc {
        extension: "flac",
        kind: MediaKind::Audio,
    },
    ExtensionAssoc {
        extension: "wav",
        kind: MediaKind::Audio,
    },
    ExtensionAssoc {
        extension: "ogg",
        kind: MediaKind::Audio,
    },
    ExtensionAssoc {
        extension: "m3u",
        kind: MediaKind::Playlist,
    },
    ExtensionAssoc {
        extension: "m3u8",
        kind: MediaKind::Playlist,
    },
];

/// Look up by bare extension or by its dotted form, case-insensitively.
pub fn extension_assoc(extension: &str) -> Option<&'static ExtensionAssoc> {
    let extension = extension.trim().trim_start_matches('.');
    MANAGED_EXTENSIONS
        .iter()
        .find(|assoc| assoc.extension.eq_ignore_ascii_case(extension))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellError {
    InvalidExecutable,
    InvalidArgument,
    ControlCharacter,
    QuoteInArgument,
    UnsafeMetacharacter,
    Oversized,
    InvalidUrl,
    InvalidProtocolUri,
    TooManyTasks,
    TooManyArguments,
    DuplicateResume,
}

impl fmt::Display for ShellError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::InvalidExecutable => "executable must be an absolute .exe path",
            Self::InvalidArgument => "empty or whitespace-padded argument",
            Self::ControlCharacter => "control character in argument",
            Self::QuoteInArgument => "embedded double quote in argument",
            Self::UnsafeMetacharacter => "shell metacharacter in argument",
            Self::Oversized => "argument exceeds the size limit",
            Self::InvalidUrl => "jump task URL is not an accepted media URL",
            Self::InvalidProtocolUri => "nova:// URI is not accepted by the desktop parser",
            Self::TooManyTasks => "jump list is full",
            Self::TooManyArguments => "jump task has no arguments or too many",
            Self::DuplicateResume => "jump list already has a resume-last task",
        };
        f.write_str(message)
    }
}

impl std::error::Error for ShellError {}

pub type Result<T> = std::result::Result<T, ShellError>;

/// Validate one already-separated argument. Spaces and `&` are kept: every
/// argument is quoted before it reaches a command line, so neither can split
/// the line. Characters that survive quoting differently under cmd.exe are
/// rejected. Only the exact `%1` registry placeholder is allowed to contain `%`.
fn validate_token(token: &str) -> Result<()> {
    if token.is_empty() || token.trim() != token {
        return Err(ShellError::InvalidArgument);
    }
    if token.len() > MAX_INPUT_BYTES {
        return Err(ShellError::Oversized);
    }
    if token.chars().any(char::is_control) {
        return Err(ShellError::ControlCharacter);
    }
    if token.contains('"') {
        return Err(ShellError::QuoteInArgument);
    }
    if (token.contains('%') && token != "%1") || token.contains(['|', '<', '>', '^']) {
        return Err(ShellError::UnsafeMetacharacter);
    }
    Ok(())
}

/// Validate a path or URL supplied by a caller (never the `%1` placeholder).
fn validate_path_token(path: &str) -> Result<()> {
    validate_token(path)?;
    if path.contains('%') {
        return Err(ShellError::UnsafeMetacharacter);
    }
    Ok(())
}

/// MSVC-style quoting for one argument. A trailing run of backslashes is
/// doubled so the closing quote cannot be escaped.
pub fn quote_arg(arg: &str) -> Result<String> {
    validate_token(arg)?;
    let body = arg.trim_end_matches('\\');
    let trailing = arg.len() - body.len();
    let mut quoted = String::with_capacity(arg.len() + 2 + trailing);
    quoted.push('"');
    quoted.push_str(body);
    quoted.push_str(&"\\".repeat(trailing * 2));
    quoted.push('"');
    Ok(quoted)
}

/// Build a registry command line: a quoted program followed by quoted args.
pub fn format_command_line(program: &str, args: &[&str]) -> Result<String> {
    let mut line = quote_arg(program)?;
    for arg in args {
        line.push(' ');
        line.push_str(&quote_arg(arg)?);
    }
    Ok(line)
}

pub fn validate_executable(path: &str) -> Result<()> {
    let bytes = path.as_bytes();
    let absolute = (bytes.first().is_some_and(u8::is_ascii_alphabetic)
        && bytes.get(1) == Some(&b':')
        && matches!(bytes.get(2), Some(&b'\\') | Some(&b'/')))
        || path.starts_with(r"\\");
    if !absolute || !path.to_ascii_lowercase().ends_with(".exe") {
        return Err(ShellError::InvalidExecutable);
    }
    validate_path_token(path).map_err(|_| ShellError::InvalidExecutable)
}

/// Validated identity used to build every registered value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppIdentity {
    pub executable: String,
    pub app_user_model_id: String,
    pub display_name: String,
    pub description: String,
}

impl AppIdentity {
    pub fn new(executable: impl AsRef<Path>) -> Result<Self> {
        let executable = executable
            .as_ref()
            .to_str()
            .ok_or(ShellError::InvalidExecutable)?
            .to_owned();
        validate_executable(&executable)?;
        Ok(Self {
            executable,
            app_user_model_id: APP_USER_MODEL_ID.to_owned(),
            display_name: APP_NAME.to_owned(),
            description: APP_DESCRIPTION.to_owned(),
        })
    }

    /// File-association command. The shell substitutes the selected path for
    /// `%1`; `desktop_core::parse_command_line` reads it back on startup.
    pub fn open_command(&self) -> Result<String> {
        format_command_line(&self.executable, &["%1"])
    }

    /// `nova://` uses the same argv shape: the URI is an ordinary argument that
    /// `desktop_core::parse_arg` classifies as `OpenRequest::NovaUri`.
    pub fn protocol_command(&self) -> Result<String> {
        self.open_command()
    }

    /// `DefaultIcon` format: a quoted path followed by the resource index.
    pub fn default_icon(&self) -> String {
        format!("\"{}\",0", self.executable)
    }
}

/// A `nova://` URI is acceptable only if the shared desktop parser classifies
/// it as a nested open request. Host allowlisting and percent decoding stay in
/// that one place instead of being duplicated here.
pub fn validate_protocol_uri(uri: &str) -> Result<()> {
    if !uri.to_ascii_lowercase().starts_with("nova://") {
        return Err(ShellError::InvalidProtocolUri);
    }
    match desktop_core::parse_arg(uri) {
        Ok(OpenRequest::NovaUri(_)) => Ok(()),
        _ => Err(ShellError::InvalidProtocolUri),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RegistryKind {
    Sz,
    Dword,
}

impl RegistryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sz => "REG_SZ",
            Self::Dword => "REG_DWORD",
        }
    }
}

impl fmt::Display for RegistryKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegistryValue {
    /// Full path including the hive, e.g. `HKEY_CURRENT_USER\Software\...`.
    pub key: String,
    /// Empty name means the key's default value.
    pub name: String,
    /// Decimal text for `RegistryKind::Dword`.
    pub value: String,
    pub kind: RegistryKind,
}

impl RegistryValue {
    pub fn reference(&self) -> RegistryValueRef {
        RegistryValueRef {
            key: self.key.clone(),
            name: self.name.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RegistryValueRef {
    pub key: String,
    pub name: String,
}

/// Injected snapshot of the values currently present on this machine.
pub type RegistryState = BTreeMap<RegistryValueRef, RegistryValue>;

fn hkcu(subkey: &str) -> String {
    format!("{HKCU_ROOT}{subkey}")
}

fn sz(key: &str, name: &str, value: &str) -> RegistryValue {
    RegistryValue {
        key: key.to_owned(),
        name: name.to_owned(),
        value: value.to_owned(),
        kind: RegistryKind::Sz,
    }
}

fn dword(key: &str, name: &str, value: &str) -> RegistryValue {
    RegistryValue {
        kind: RegistryKind::Dword,
        ..sz(key, name, value)
    }
}

/// True for values Nova owns. Shared keys are matched by our ProgID-style value
/// names only, so other applications' `OpenWithProgids` entries are untouched.
fn is_nova_managed(entry: &RegistryValueRef) -> bool {
    let key = entry.key.as_str();
    if key.starts_with(NOVA_APPS_PREFIX)
        || key.starts_with(NOVA_PROGID_PREFIX)
        || key.starts_with(NOVA_PROTOCOL_PREFIX)
        || key.starts_with(NOVA_APPLICATION_PREFIX)
    {
        return true;
    }
    if key == hkcu("Software\\RegisteredApplications") && entry.name == "NovaPlayer" {
        return true;
    }
    key.contains("\\OpenWithProgids") && entry.name.starts_with("NovaPlayer.")
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RegistryDiff {
    /// Values to write (absent, stale or a different kind).
    pub set: Vec<RegistryValue>,
    /// Stale Nova-owned values to delete during repair.
    pub remove: Vec<RegistryValue>,
    /// Values that already match exactly.
    pub unchanged: Vec<RegistryValue>,
}

/// The complete desired HKCU registration. Values are sorted so two builds from
/// the same identity produce an identical plan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegistryPlan {
    pub values: Vec<RegistryValue>,
}

impl RegistryPlan {
    pub fn new(app: &AppIdentity) -> Result<Self> {
        let open_command = app.open_command()?;
        let icon = app.default_icon();
        let mut values = Vec::new();

        for kind in [MediaKind::Video, MediaKind::Audio, MediaKind::Playlist] {
            let prog_id = kind.prog_id();
            let root = hkcu(&format!("{CLASSES}{prog_id}"));
            values.push(sz(&root, "", kind.description()));
            values.push(sz(&root, "FriendlyTypeName", kind.description()));
            // The app name shown by "Open with" instead of the executable name.
            values.push(sz(&root, "FriendlyAppName", &app.display_name));
            values.push(sz(&root, "AppUserModelID", &app.app_user_model_id));
            let application = hkcu(&format!("{CLASSES}{prog_id}\\Application"));
            values.push(sz(&application, "ApplicationName", &app.display_name));
            values.push(sz(&application, "ApplicationCompany", "mheci"));
            values.push(sz(&application, "ApplicationIcon", &icon));
            values.push(sz(
                &hkcu(&format!("{CLASSES}{prog_id}\\DefaultIcon")),
                "",
                &icon,
            ));
            values.push(sz(
                &hkcu(&format!("{CLASSES}{prog_id}\\shell\\open\\command")),
                "",
                &open_command,
            ));
        }

        let capabilities = hkcu(CAPABILITIES_SUBKEY);
        values.push(sz(&capabilities, "ApplicationName", &app.display_name));
        values.push(sz(
            &capabilities,
            "ApplicationDescription",
            &app.description,
        ));
        let file_associations = hkcu(&format!("{CAPABILITIES_SUBKEY}\\FileAssociations"));
        for assoc in MANAGED_EXTENSIONS {
            let extension = format!(".{}", assoc.extension);
            values.push(sz(
                &hkcu(&format!("{CLASSES}{extension}\\OpenWithProgids")),
                assoc.kind.prog_id(),
                "",
            ));
            values.push(sz(
                &hkcu(&format!("{CLASSES}{extension}")),
                "PerceivedType",
                assoc.kind.perceived_type(),
            ));
            values.push(sz(&file_associations, &extension, assoc.kind.prog_id()));
        }
        values.push(sz(
            &hkcu("Software\\RegisteredApplications"),
            "NovaPlayer",
            CAPABILITIES_SUBKEY,
        ));

        // Canonical "Open with" application entry. Windows reads the friendly
        // name and icon from here before falling back to the executable.
        let applications = hkcu(&format!("{CLASSES}Applications\\nova-player.exe"));
        values.push(sz(&applications, "", &app.display_name));
        values.push(sz(&applications, "FriendlyAppName", &app.display_name));
        values.push(sz(&applications, "ApplicationCompany", "mheci"));
        values.push(sz(
            &hkcu(&format!(
                "{CLASSES}Applications\\nova-player.exe\\DefaultIcon"
            )),
            "",
            &icon,
        ));
        values.push(sz(
            &hkcu(&format!(
                "{CLASSES}Applications\\nova-player.exe\\shell\\open\\command"
            )),
            "",
            &open_command,
        ));
        let supported = hkcu(&format!(
            "{CLASSES}Applications\\nova-player.exe\\SupportedTypes"
        ));
        for assoc in MANAGED_EXTENSIONS {
            values.push(sz(&supported, &format!(".{}", assoc.extension), ""));
        }

        let integration = hkcu(INTEGRATION_SUBKEY);
        values.push(sz(&integration, "AppUserModelID", &app.app_user_model_id));
        values.push(dword(&integration, "Version", "1"));

        let protocol = hkcu(&format!("{CLASSES}{PROTOCOL_SCHEME}"));
        values.push(sz(&protocol, "", "Nova Player URL"));
        values.push(sz(&protocol, "URL Protocol", ""));
        values.push(sz(
            &hkcu(&format!("{CLASSES}{PROTOCOL_SCHEME}\\DefaultIcon")),
            "",
            &icon,
        ));
        values.push(sz(
            &hkcu(&format!("{CLASSES}{PROTOCOL_SCHEME}\\shell\\open\\command")),
            "",
            &app.protocol_command()?,
        ));

        values.sort();
        values.dedup();
        Ok(Self { values })
    }

    /// Every value this plan owns, for a full uninstall.
    pub fn uninstall(&self) -> Vec<RegistryValueRef> {
        self.values.iter().map(RegistryValue::reference).collect()
    }

    /// Dry-run repair diff. Stale values are removed only from keys Nova owns
    /// or under a `NovaPlayer.` value name in shared association keys.
    pub fn diff(&self, existing: &RegistryState) -> RegistryDiff {
        let desired: BTreeMap<RegistryValueRef, &RegistryValue> = self
            .values
            .iter()
            .map(|value| (value.reference(), value))
            .collect();
        let mut diff = RegistryDiff::default();
        for value in &self.values {
            match existing.get(&value.reference()) {
                Some(current) if current.value == value.value && current.kind == value.kind => {
                    diff.unchanged.push(value.clone());
                }
                _ => diff.set.push(value.clone()),
            }
        }
        for (reference, current) in existing {
            if !desired.contains_key(reference) && is_nova_managed(reference) {
                diff.remove.push(current.clone());
            }
        }
        diff
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum JumpTaskKind {
    OpenFile,
    OpenUrl,
    ResumeLast,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JumpTask {
    pub kind: JumpTaskKind,
    pub display: String,
    /// Already-separated arguments; rendered with `format_command_line`.
    pub argv: Vec<String>,
    /// Optional icon path (no resource index). The renderer owns `,0`.
    pub icon: Option<String>,
}

fn display_name(path: &str) -> String {
    path.rsplit(['\\', '/']).next().unwrap_or(path).to_owned()
}

impl JumpTask {
    pub fn open_file(path: impl Into<String>) -> Result<Self> {
        let path = path.into();
        validate_path_token(&path)?;
        Ok(Self {
            kind: JumpTaskKind::OpenFile,
            display: display_name(&path),
            argv: vec![path],
            icon: None,
        })
    }

    pub fn open_url(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        match desktop_core::parse_arg(&url) {
            Ok(OpenRequest::HttpUrl(_) | OpenRequest::Magnet(_) | OpenRequest::NovaUri(_)) => {}
            _ => return Err(ShellError::InvalidUrl),
        }
        Ok(Self {
            kind: JumpTaskKind::OpenUrl,
            display: url.clone(),
            argv: vec![url],
            icon: None,
        })
    }

    /// Reopening the last path is enough: Nova's existing resume-on-open logic
    /// restores the position, so no extra command-line flag is needed.
    pub fn resume_last(path: impl Into<String>) -> Result<Self> {
        let mut task = Self::open_file(path)?;
        task.kind = JumpTaskKind::ResumeLast;
        task.display = format!("Resume {}", task.display);
        Ok(task)
    }

    pub fn with_icon(mut self, icon: impl Into<String>) -> Self {
        self.icon = Some(icon.into());
        self
    }

    pub fn command_line(&self, executable: &str) -> Result<String> {
        let args: Vec<&str> = self.argv.iter().map(String::as_str).collect();
        format_command_line(executable, &args)
    }

    fn validate_bounds(&self) -> Result<()> {
        if self.argv.is_empty() || self.argv.len() > MAX_JUMP_ARGV {
            return Err(ShellError::TooManyArguments);
        }
        if self.display.is_empty() || self.display.len() > MAX_JUMP_DISPLAY_BYTES {
            return Err(ShellError::Oversized);
        }
        if self.argv.iter().map(String::len).sum::<usize>() > MAX_JUMP_ARG_BYTES {
            return Err(ShellError::Oversized);
        }
        for arg in &self.argv {
            validate_token(arg)?;
        }
        if let Some(icon) = &self.icon {
            validate_path_token(icon)?;
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct JumpList {
    tasks: Vec<JumpTask>,
}

impl JumpList {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, task: JumpTask) -> Result<()> {
        task.validate_bounds()?;
        if self.tasks.len() >= MAX_JUMP_TASKS {
            return Err(ShellError::TooManyTasks);
        }
        if task.kind == JumpTaskKind::ResumeLast
            && self
                .tasks
                .iter()
                .any(|existing| existing.kind == JumpTaskKind::ResumeLast)
        {
            return Err(ShellError::DuplicateResume);
        }
        self.tasks.push(task);
        Ok(())
    }

    pub fn tasks(&self) -> &[JumpTask] {
        &self.tasks
    }

    pub fn command_lines(&self, executable: &str) -> Result<Vec<String>> {
        self.tasks
            .iter()
            .map(|task| task.command_line(executable))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn app() -> AppIdentity {
        AppIdentity::new(r"C:\Program Files\Nova Player\nova-player.exe").unwrap()
    }

    #[test]
    fn managed_extensions_cover_the_required_set() {
        let expected = [
            ("mp4", MediaKind::Video),
            ("mkv", MediaKind::Video),
            ("avi", MediaKind::Video),
            ("webm", MediaKind::Video),
            ("mov", MediaKind::Video),
            ("m4v", MediaKind::Video),
            ("mp3", MediaKind::Audio),
            ("flac", MediaKind::Audio),
            ("wav", MediaKind::Audio),
            ("ogg", MediaKind::Audio),
            ("m3u", MediaKind::Playlist),
            ("m3u8", MediaKind::Playlist),
        ];
        assert_eq!(MANAGED_EXTENSIONS.len(), expected.len());
        for (extension, kind) in expected {
            assert_eq!(
                extension_assoc(extension).map(|assoc| assoc.kind),
                Some(kind)
            );
        }
        assert_eq!(
            extension_assoc(".MKV").map(|assoc| assoc.kind.prog_id()),
            Some("NovaPlayer.Video")
        );
        assert_eq!(extension_assoc("txt"), None);
        let mut keys: Vec<&str> = MANAGED_EXTENSIONS.iter().map(|a| a.extension).collect();
        keys.sort_unstable();
        keys.dedup();
        assert_eq!(keys.len(), MANAGED_EXTENSIONS.len());
        assert_eq!(MediaKind::Playlist.perceived_type(), "text");
    }

    #[test]
    fn command_line_quoting_handles_spaces_ampersands_and_trailing_backslashes() {
        assert_eq!(
            quote_arg(r"C:\Media\A & B\clip.mkv").unwrap(),
            r#""C:\Media\A & B\clip.mkv""#
        );
        assert_eq!(quote_arg(r"C:\Media\").unwrap(), r#""C:\Media\\""#);
        assert_eq!(
            format_command_line(&app().executable, &["%1"]).unwrap(),
            r#""C:\Program Files\Nova Player\nova-player.exe" "%1""#
        );
        let exe = quote_arg(&app().executable).unwrap();
        let line = format_command_line(&app().executable, &[r"C:\Media\A & B\clip.mkv"]).unwrap();
        assert_eq!(
            desktop_core::parse_command_line(line.strip_prefix(&exe).unwrap().trim_start())
                .unwrap(),
            vec![OpenRequest::LocalFile(PathBuf::from(
                r"C:\Media\A & B\clip.mkv"
            ))]
        );
        let dir_line = format_command_line(&app().executable, &[r"C:\Media\"]).unwrap();
        assert_eq!(
            desktop_core::parse_command_line(dir_line.strip_prefix(&exe).unwrap().trim_start())
                .unwrap(),
            vec![OpenRequest::Directory(PathBuf::from(r"C:\Media\"))]
        );
    }

    #[test]
    fn quoting_rejects_control_chars_quotes_and_shell_metacharacters() {
        for bad in [
            "a\nb",
            "a\0b",
            "say \"hi\".mkv",
            " a.mp4",
            "a.mp4 ",
            "%PATH%\\a.mp4",
            "%2",
            "a|b.mp4",
            "a<b.mp4",
            "a>b.mp4",
            "a^b.mp4",
            &"x".repeat(MAX_INPUT_BYTES + 1),
        ] {
            assert!(quote_arg(bad).is_err(), "must reject {bad:?}");
        }
        assert_eq!(quote_arg(""), Err(ShellError::InvalidArgument));
        assert_eq!(quote_arg("a\nb"), Err(ShellError::ControlCharacter));
        assert_eq!(quote_arg("a\"b"), Err(ShellError::QuoteInArgument));
        assert_eq!(quote_arg("a|b"), Err(ShellError::UnsafeMetacharacter));
        for bad in [
            "nova-player.exe",
            r"C:\Program Files\nova-player.dll",
            r"C:\Program Files\%NOVA%\nova-player.exe",
        ] {
            assert!(AppIdentity::new(bad).is_err(), "must reject {bad}");
        }
    }

    #[test]
    fn protocol_validation_matches_desktop_core() {
        for good in [
            "nova://open?url=https%3A%2F%2Fexample.test%2Fclip.mp4",
            "NOVA://OPEN/?url=magnet%3A%3Fxt%3Durn%3Abtih%3Adeadbeef",
            r"nova://open?url=C%3A%5CMedia%5CMy%20Movie.mkv",
        ] {
            assert_eq!(validate_protocol_uri(good), Ok(()), "must accept {good}");
        }
        for bad in [
            "nova://evil?url=https%3A%2F%2Fexample.test%2Fx",
            "nova://open/extra?url=https%3A%2F%2Fexample.test%2Fx",
            "nova://open?url=javascript%3Aalert(1)",
            "nova://open?url=file%3A%2F%2F%2FC%3A%2Fsecret.txt",
            "nova://open?url=nova%3A%2F%2Fopen%3Furl%3Dx",
            "nova://open?url=https%3A%2F%2Fa.test%2Fx&url=https%3A%2F%2Fb.test%2Fy",
            "nova://open?url=%FF",
            "nova://open",
            "https://example.test/x",
            "nova://open?a=b",
        ] {
            assert_eq!(
                validate_protocol_uri(bad),
                Err(ShellError::InvalidProtocolUri),
                "must reject {bad}"
            );
        }
    }

    #[test]
    fn plan_is_deterministic_and_covers_every_registration_section() {
        let app = app();
        let plan = RegistryPlan::new(&app).unwrap();
        assert_eq!(plan, RegistryPlan::new(&app).unwrap());
        assert!(plan.values.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(
            plan.values.len(),
            RegistryPlan::new(&app).unwrap().values.len()
        );

        let find = |key: &str, name: &str| -> String {
            plan.values
                .iter()
                .find(|v| v.key == key && v.name == name)
                .unwrap()
                .value
                .clone()
        };
        let classes = r"HKEY_CURRENT_USER\Software\Classes";
        assert_eq!(
            find(
                &format!("{classes}\\.mp4\\OpenWithProgids"),
                "NovaPlayer.Video"
            ),
            ""
        );
        assert_eq!(find(&format!("{classes}\\.flac"), "PerceivedType"), "audio");
        assert_eq!(
            find(
                &format!("{classes}\\NovaPlayer.Video\\shell\\open\\command"),
                ""
            ),
            app.open_command().unwrap()
        );
        assert_eq!(
            find(&format!("{classes}\\nova\\shell\\open\\command"), ""),
            app.protocol_command().unwrap()
        );
        assert!(find(&format!("{classes}\\nova\\shell\\open\\command"), "").ends_with("\" \"%1\""));
        assert_eq!(find(&format!("{classes}\\nova"), "URL Protocol"), "");
        assert_eq!(
            find(
                r"HKEY_CURRENT_USER\Software\Classes\Applications\nova-player.exe",
                "FriendlyAppName"
            ),
            "Nova Player"
        );
        assert_eq!(
            find(
                r"HKEY_CURRENT_USER\Software\Classes\Applications\nova-player.exe\DefaultIcon",
                ""
            ),
            app.default_icon()
        );
        assert_eq!(
            find(
                r"HKEY_CURRENT_USER\Software\Classes\Applications\nova-player.exe\SupportedTypes",
                ".mp4"
            ),
            ""
        );
        assert_eq!(
            find(&format!("{classes}\\NovaPlayer.Video"), "FriendlyAppName"),
            "Nova Player"
        );
        assert_eq!(
            find(
                r"HKEY_CURRENT_USER\Software\NovaPlayer\Capabilities\FileAssociations",
                ".m3u8"
            ),
            "NovaPlayer.Playlist"
        );
        assert_eq!(
            find(
                r"HKEY_CURRENT_USER\Software\RegisteredApplications",
                "NovaPlayer"
            ),
            CAPABILITIES_SUBKEY
        );
        assert_eq!(
            plan.values
                .iter()
                .find(|v| v.name == "Version")
                .map(|v| v.kind),
            Some(RegistryKind::Dword)
        );
    }

    #[test]
    fn diff_sets_updates_and_unchanged_values_without_touching_other_apps() {
        let plan = RegistryPlan::new(&app()).unwrap();
        let mut existing = RegistryState::new();
        let first = plan.values[0].clone();
        existing.insert(first.reference(), first.clone());
        let mut changed = plan.values[1].clone();
        changed.value = "old".to_owned();
        existing.insert(changed.reference(), changed.clone());
        let mut stale = changed.clone();
        stale.name = "NovaPlayer.Retired".to_owned();
        existing.insert(stale.reference(), stale.clone());
        let foreign = sz(
            r"HKEY_CURRENT_USER\Software\Classes\.mp4\OpenWithProgids",
            "OtherPlayer.Video",
            "",
        );
        existing.insert(foreign.reference(), foreign.clone());

        let diff = plan.diff(&existing);
        let desired = plan
            .values
            .iter()
            .find(|value| value.reference() == changed.reference())
            .unwrap();
        assert_eq!(diff.unchanged, vec![first]);
        assert!(diff.set.contains(desired));
        assert!(!diff.set.contains(&changed));
        assert_eq!(diff.set.len(), plan.values.len() - 1);
        assert_eq!(diff.remove, vec![stale]);
        assert!(!diff.remove.contains(&foreign));
        assert_eq!(diff, plan.diff(&existing));
        assert!(plan.diff(&RegistryState::new()).remove.is_empty());
    }

    #[test]
    fn uninstall_lists_exactly_the_values_the_plan_owns() {
        let plan = RegistryPlan::new(&app()).unwrap();
        let removal = plan.uninstall();
        assert_eq!(removal.len(), plan.values.len());
        for (value, reference) in plan.values.iter().zip(&removal) {
            assert_eq!(value.reference(), *reference);
        }
        let mut existing = RegistryState::new();
        for value in &plan.values {
            existing.insert(value.reference(), value.clone());
        }
        let foreign = sz(
            r"HKEY_CURRENT_USER\Software\Classes\.mp4\OpenWithProgids",
            "OtherPlayer.Video",
            "",
        );
        existing.insert(foreign.reference(), foreign.clone());
        for reference in &removal {
            existing.remove(reference);
        }
        assert_eq!(existing.len(), 1);
        assert!(existing.contains_key(&foreign.reference()));
        assert!(plan.diff(&existing).set.len() == plan.values.len());
    }

    #[test]
    fn jump_tasks_render_and_respect_bounds() {
        let exe = &app().executable;
        let file = JumpTask::open_file(r"C:\Media\A & B\clip.mkv").unwrap();
        assert_eq!(file.display, "clip.mkv");
        assert_eq!(file.kind, JumpTaskKind::OpenFile);
        assert_eq!(
            file.command_line(exe).unwrap(),
            format!("\"{exe}\" \"C:\\Media\\A & B\\clip.mkv\"")
        );
        let url = JumpTask::open_url("https://example.test/v.mp4").unwrap();
        assert_eq!(url.kind, JumpTaskKind::OpenUrl);
        assert_eq!(
            url.command_line(exe).unwrap(),
            format!("\"{exe}\" \"https://example.test/v.mp4\"")
        );
        assert!(JumpTask::open_url(r"C:\Media\clip.mkv").is_err());
        assert!(JumpTask::open_file("say \"hi\".mkv").is_err());
        let resume = JumpTask::resume_last(r"C:\Media\clip.mkv").unwrap();
        assert_eq!(resume.kind, JumpTaskKind::ResumeLast);
        assert_eq!(resume.display, "Resume clip.mkv");

        let mut list = JumpList::new();
        for i in 0..MAX_JUMP_TASKS {
            list.push(JumpTask::open_file(format!("C:\\Media\\clip{i}.mkv")).unwrap())
                .unwrap();
        }
        assert_eq!(list.tasks().len(), MAX_JUMP_TASKS);
        assert!(list
            .push(JumpTask::open_file("C:\\Media\\extra.mkv").unwrap())
            .is_err());
        assert_eq!(list.command_lines(exe).unwrap().len(), MAX_JUMP_TASKS);

        let mut list = JumpList::new();
        list.push(resume.clone()).unwrap();
        assert_eq!(list.push(resume), Err(ShellError::DuplicateResume));
        let mut too_many_args = JumpTask::open_file("C:\\Media\\clip.mkv").unwrap();
        too_many_args.argv = vec!["a".to_owned(); MAX_JUMP_ARGV + 1];
        assert_eq!(
            JumpList::new().push(too_many_args),
            Err(ShellError::TooManyArguments)
        );
        let long_display =
            JumpTask::open_file(format!("C:\\Media\\{}.mkv", "x".repeat(200))).unwrap();
        assert_eq!(
            JumpList::new().push(long_display),
            Err(ShellError::Oversized)
        );
    }
}
