//! Explicit Lua script discovery and input mapping for the real mpv backend.
//!
//! This module does not start mpv or load mpv configuration directories. Scripts
//! execute arbitrary Lua code with the privileges of the Nova process.

use std::collections::BTreeSet;
use std::fmt;
use std::fs;
use std::path::{Component, Path, PathBuf, Prefix};
use std::process::Command;

use serde::{Deserialize, Serialize};

pub const MAX_SCRIPTS: usize = 64;
pub const MAX_SCRIPT_BYTES: u64 = 2 * 1024 * 1024;
pub const MAX_SCRIPT_OPTIONS: usize = 64;
pub const MAX_SCRIPT_OPTION_KEY_BYTES: usize = 128;
pub const MAX_SCRIPT_OPTION_VALUE_BYTES: usize = 2048;
/// Maximum byte length of the complete encoded `--script-opts=...` argument.
pub const MAX_SCRIPT_OPTS_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ScriptOption {
    pub key: String,
    pub value: String,
}

/// Settings-owned script paths and options. All discovered scripts are enabled
/// unless their canonical path is in `disabled_scripts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct ScriptConfig {
    pub files: Vec<PathBuf>,
    pub directories: Vec<PathBuf>,
    pub disabled_scripts: BTreeSet<PathBuf>,
    pub script_options: Vec<ScriptOption>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Script {
    pub path: PathBuf,
    pub enabled: bool,
}

/// One configured file as the settings list shows it. `error` is the reason a
/// file would be rejected at launch; `missing` marks a file that no longer exists.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptEntry {
    pub path: PathBuf,
    pub enabled: bool,
    pub missing: bool,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScriptError(String);

impl ScriptError {
    fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl fmt::Display for ScriptError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScriptError {}

impl ScriptConfig {
    /// Enable or disable one existing script, including a script found in a
    /// configured directory. Disabled paths are stored canonically.
    pub fn set_script_enabled(&mut self, path: &Path, enabled: bool) -> Result<(), ScriptError> {
        let path = canonical_script_file(path)?;
        if enabled {
            self.disabled_scripts.remove(&path);
        } else {
            self.disabled_scripts.insert(path);
        }
        Ok(())
    }

    /// Discover explicit files first, then each directory in configured order.
    /// Directory entries are non-recursive and sorted by path. Duplicates keep
    /// their first position. Symlinks and junctions are rejected.
    pub fn discover_scripts(&self) -> Result<Vec<Script>, ScriptError> {
        let disabled: BTreeSet<PathBuf> = self
            .disabled_scripts
            .iter()
            .filter_map(|path| canonical_script_file(path).ok())
            .collect();
        let mut paths = Vec::new();
        let mut seen = BTreeSet::new();

        for path in &self.files {
            let path = checked_script_file(path, None)?;
            if seen.insert(path.clone()) {
                paths.push(path);
            }
        }
        for directory in &self.directories {
            let root = canonical_script_directory(directory)?;
            let mut entries: Vec<PathBuf> = fs::read_dir(&root)
                .map_err(|e| ScriptError::new(format!("cannot read {}: {e}", root.display())))?
                .map(|entry| entry.map(|e| e.path()))
                .collect::<Result<_, _>>()
                .map_err(|e| ScriptError::new(format!("cannot list {}: {e}", root.display())))?;
            entries.retain(|path| {
                path.extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
            });
            entries.sort();
            for path in entries {
                let path = checked_script_file(&path, Some(&root))?;
                if seen.insert(path.clone()) {
                    paths.push(path);
                }
            }
        }
        if paths.len() > MAX_SCRIPTS {
            return Err(ScriptError::new(format!(
                "too many Lua scripts: maximum is {MAX_SCRIPTS}"
            )));
        }
        Ok(paths
            .into_iter()
            .map(|path| Script {
                enabled: !disabled.contains(&path),
                path,
            })
            .collect())
    }
}

/// Validate and add one user-picked script, storing its absolute canonical path.
pub fn add_script_file(config: &mut ScriptConfig, path: &Path) -> Result<PathBuf, ScriptError> {
    let path = checked_script_file(path, None)?;
    if !config.files.contains(&path) {
        if config.files.len() >= MAX_SCRIPTS {
            return Err(ScriptError::new(format!(
                "too many Lua scripts: maximum is {MAX_SCRIPTS}"
            )));
        }
        config.files.push(path.clone());
    }
    Ok(path)
}

/// Toggle a configured file, including a missing or invalid one. Both the raw
/// and canonical forms are stored so the setting survives a file reappearing.
pub fn set_enabled(config: &mut ScriptConfig, path: &Path, enabled: bool) {
    let mut paths = vec![path.to_path_buf()];
    if let Ok(canonical) = canonical_script_file(path) {
        paths.push(canonical);
    }
    for path in paths {
        if enabled {
            config.disabled_scripts.remove(&path);
        } else {
            config.disabled_scripts.insert(path);
        }
    }
}

/// Status of each configured file, in config order, for the settings list.
pub fn script_entries(config: &ScriptConfig) -> Vec<ScriptEntry> {
    config
        .files
        .iter()
        .map(|path| {
            let canonical = canonical_script_file(path).ok();
            ScriptEntry {
                enabled: !config.disabled_scripts.contains(path)
                    && canonical
                        .as_ref()
                        .is_none_or(|p| !config.disabled_scripts.contains(p)),
                missing: fs::symlink_metadata(path).is_err(),
                error: checked_script_file(path, None).err().map(|e| e.to_string()),
                path: path.clone(),
            }
        })
        .collect()
}

/// Build only explicit `--script=` arguments followed by one sanitized
/// `--script-opts=` argument. No shell, URL, download, or config-directory load
/// is involved.
pub fn build_launch_args(config: &ScriptConfig) -> Result<Vec<String>, ScriptError> {
    let mut args = Vec::new();
    for script in config.discover_scripts()? {
        if script.enabled {
            let path = script
                .path
                .to_str()
                .ok_or_else(|| ScriptError::new("Lua script path is not valid UTF-8".to_owned()))?;
            args.push(format!("--script={path}"));
        }
    }
    if let Some(opts) = encode_script_options(&config.script_options)? {
        args.push(opts);
    }
    Ok(args)
}

/// Same as [`build_launch_args`], but merges Nova-owned options (for example
/// the yt-dlp hook path) into the user's entries. Extra keys win, so exactly
/// one `--script-opts=` argument is emitted and no key is duplicated.
pub fn build_launch_args_with(
    config: &ScriptConfig,
    extra: &[ScriptOption],
) -> Result<Vec<String>, ScriptError> {
    let mut effective = config.clone();
    for option in extra {
        effective.script_options.retain(|o| o.key != option.key);
        effective.script_options.push(option.clone());
    }
    build_launch_args(&effective)
}

/// Append script arguments directly to a mpv `Command`. Nova still owns all
/// playback, window, IPC, and process-lifecycle arguments.
pub fn append_script_args(command: &mut Command, config: &ScriptConfig) -> Result<(), ScriptError> {
    command.args(build_launch_args(config)?);
    Ok(())
}

fn checked_script_file(path: &Path, root: Option<&Path>) -> Result<PathBuf, ScriptError> {
    let path = canonical_script_file(path)?;
    if root.is_some_and(|root| !path.starts_with(root)) {
        return Err(ScriptError::new(format!(
            "Lua script link escapes its configured directory: {}",
            path.display()
        )));
    }
    let size = fs::metadata(&path)
        .map_err(|e| ScriptError::new(format!("cannot inspect {}: {e}", path.display())))?
        .len();
    if size > MAX_SCRIPT_BYTES {
        return Err(ScriptError::new(format!(
            "Lua script is too large: {} ({size} bytes, maximum {MAX_SCRIPT_BYTES})",
            path.display()
        )));
    }
    Ok(path)
}

fn canonical_script_file(path: &Path) -> Result<PathBuf, ScriptError> {
    reject_url_and_network_path(path)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| ScriptError::new(format!("cannot inspect {}: {e}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(ScriptError::new(format!(
            "Lua script must be a regular file, not a link: {}",
            path.display()
        )));
    }
    let path = fs::canonicalize(path)
        .map_err(|e| ScriptError::new(format!("cannot resolve {}: {e}", path.display())))?;
    reject_url_and_network_path(&path)?;
    validate_path_text(&path)?;
    if !path
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("lua"))
    {
        return Err(ScriptError::new(format!(
            "Lua script must have a .lua extension: {}",
            path.display()
        )));
    }
    Ok(path)
}

fn canonical_script_directory(path: &Path) -> Result<PathBuf, ScriptError> {
    reject_url_and_network_path(path)?;
    let metadata = fs::symlink_metadata(path)
        .map_err(|e| ScriptError::new(format!("cannot inspect {}: {e}", path.display())))?;
    if metadata.file_type().is_symlink() || !metadata.is_dir() {
        return Err(ScriptError::new(format!(
            "Lua script directory must be a real directory, not a link: {}",
            path.display()
        )));
    }
    let path = fs::canonicalize(path)
        .map_err(|e| ScriptError::new(format!("cannot resolve {}: {e}", path.display())))?;
    reject_url_and_network_path(&path)?;
    validate_path_text(&path)?;
    Ok(path)
}

fn reject_url_and_network_path(path: &Path) -> Result<(), ScriptError> {
    let text = path
        .as_os_str()
        .to_str()
        .ok_or_else(|| ScriptError::new("script path is not valid UTF-8".to_owned()))?;
    if text.contains("://") {
        return Err(ScriptError::new("script URLs are not allowed".to_owned()));
    }
    if path.components().any(|component| {
        matches!(component, Component::Prefix(prefix)
            if matches!(prefix.kind(), Prefix::UNC(..) | Prefix::VerbatimUNC(..)))
    }) {
        return Err(ScriptError::new(
            "network/UNC script paths are not allowed".to_owned(),
        ));
    }
    validate_path_text(path)
}

fn validate_path_text(path: &Path) -> Result<(), ScriptError> {
    let text = path
        .as_os_str()
        .to_str()
        .ok_or_else(|| ScriptError::new("script path is not valid UTF-8".to_owned()))?;
    if text.chars().any(char::is_control) {
        return Err(ScriptError::new(format!(
            "script path contains a control character: {}",
            path.display()
        )));
    }
    Ok(())
}

fn is_valid_option_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= MAX_SCRIPT_OPTION_KEY_BYTES
        && key
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
}

fn is_valid_option_value(value: &str) -> bool {
    value.len() <= MAX_SCRIPT_OPTION_VALUE_BYTES && !value.chars().any(char::is_control)
}

/// Public for settings validation: rejects the same entries the launch path rejects.
pub fn encode_script_options(options: &[ScriptOption]) -> Result<Option<String>, ScriptError> {
    if options.len() > MAX_SCRIPT_OPTIONS {
        return Err(ScriptError::new(format!(
            "too many script options: maximum is {MAX_SCRIPT_OPTIONS}"
        )));
    }
    let mut seen = BTreeSet::new();
    let mut encoded = Vec::with_capacity(options.len());
    for (index, option) in options.iter().enumerate() {
        if !is_valid_option_key(&option.key) {
            return Err(ScriptError::new(format!(
                "invalid script option key at index {index}"
            )));
        }
        if !is_valid_option_value(&option.value) {
            return Err(ScriptError::new(format!(
                "invalid script option value for {}",
                option.key
            )));
        }
        if !seen.insert(&option.key) {
            return Err(ScriptError::new(format!(
                "duplicate script option key: {}",
                option.key
            )));
        }
        encoded.push(format!(
            "{}={}",
            option.key,
            encode_suboption(&option.value)
        ));
    }
    if encoded.is_empty() {
        return Ok(None);
    }
    let argument = format!("--script-opts={}", encoded.join(","));
    if argument.len() > MAX_SCRIPT_OPTS_BYTES {
        return Err(ScriptError::new(format!(
            "encoded script options exceed {MAX_SCRIPT_OPTS_BYTES} bytes"
        )));
    }
    Ok(Some(argument))
}

/// Decode an encoded `--script-opts=` argument (or its body) back into rows.
/// mpv's fixed-length quoting makes commas inside values unambiguous, so an
/// option produced elsewhere (e.g. the yt-dlp hook path) can be merged into
/// Nova's own list instead of emitting a second, conflicting argument.
pub fn parse_script_options(arg: &str) -> Result<Vec<ScriptOption>, ScriptError> {
    let body = arg.strip_prefix("--script-opts=").unwrap_or(arg);
    if body.len() > MAX_SCRIPT_OPTS_BYTES {
        return Err(ScriptError::new(format!(
            "encoded script options exceed {MAX_SCRIPT_OPTS_BYTES} bytes"
        )));
    }
    let mut options = Vec::new();
    let mut rest = body;
    while !rest.is_empty() {
        let (key, after_key) = rest
            .split_once('=')
            .ok_or_else(|| ScriptError::new("malformed script option"))?;
        if !is_valid_option_key(key) {
            return Err(ScriptError::new("invalid script option key"));
        }
        let (value, tail) = parse_option_value(after_key)?;
        options.push(ScriptOption {
            key: key.to_owned(),
            value: value.to_owned(),
        });
        rest = tail;
    }
    Ok(options)
}

fn parse_option_value(input: &str) -> Result<(&str, &str), ScriptError> {
    let (value, tail) = if let Some(quoted) = input.strip_prefix('%') {
        let (length, after_length) = quoted
            .split_once('%')
            .ok_or_else(|| ScriptError::new("malformed quoted script option"))?;
        let length = length
            .parse::<usize>()
            .map_err(|_| ScriptError::new("malformed quoted script option length"))?;
        if after_length.len() < length {
            return Err(ScriptError::new("truncated quoted script option"));
        }
        let (value, tail) = after_length.split_at(length);
        let tail = if tail.is_empty() {
            ""
        } else {
            tail.strip_prefix(',')
                .ok_or_else(|| ScriptError::new("malformed script option separator"))?
        };
        (value, tail)
    } else {
        input.split_once(',').unwrap_or((input, ""))
    };
    if !is_valid_option_value(value) {
        return Err(ScriptError::new("invalid script option value"));
    }
    Ok((value, tail))
}

/// mpv key/value suboptions use `%<UTF-8 byte length>%<value>` quoting. Unlike
/// backslash escaping, this preserves commas, backslashes, quotes, and leading
/// percent signs without invoking a shell.
fn encode_suboption(value: &str) -> String {
    let needs_quotes = value.is_empty()
        || value.contains(',')
        || matches!(value.chars().next(), Some('"' | '[' | '%'))
        || value.starts_with(char::is_whitespace)
        || value.ends_with(char::is_whitespace);
    if needs_quotes {
        format!("%{}%{value}", value.len())
    } else {
        value.to_owned()
    }
}

/// Redact configured option values before showing or storing an mpv log.
pub fn redact_script_log(log: &str, config: &ScriptConfig) -> String {
    let mut values: Vec<&str> = config
        .script_options
        .iter()
        .map(|option| option.value.as_str())
        .filter(|value| !value.is_empty())
        .collect();
    values.sort_unstable_by_key(|value| std::cmp::Reverse(value.len()));
    let mut redacted = log.to_owned();
    for value in values {
        redacted = redacted.replace(value, "[redacted]");
    }
    redacted
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyModifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyMappingError(String);

impl fmt::Display for KeyMappingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for KeyMappingError {}

/// Map an egui or native logical key name to the name accepted by mpv's IPC
/// `keypress` command. Text keys use mpv's layout-translated names, not scan
/// codes. Unsupported keys return an error instead of being guessed.
pub fn mpv_key_name(key: &str, modifiers: KeyModifiers) -> Result<String, KeyMappingError> {
    let key = normalize_key_name(key)?;
    let mut prefixes = Vec::with_capacity(4);
    if modifiers.ctrl {
        prefixes.push("Ctrl");
    }
    if modifiers.alt {
        prefixes.push("Alt");
    }
    if modifiers.shift {
        prefixes.push("Shift");
    }
    if modifiers.meta {
        prefixes.push("Meta");
    }
    if prefixes.is_empty() {
        return Ok(key);
    }
    Ok(format!("{}+{key}", prefixes.join("+")))
}

pub fn mpv_key_name_egui(
    key: egui::Key,
    modifiers: egui::Modifiers,
) -> Result<String, KeyMappingError> {
    mpv_key_name(
        key.name(),
        KeyModifiers {
            ctrl: modifiers.ctrl || modifiers.command,
            alt: modifiers.alt,
            shift: modifiers.shift,
            meta: modifiers.mac_cmd,
        },
    )
}

/// Nova consumes its own shortcuts first. Forwarding is opt-in at the call
/// site, requires an active mpv backend and video focus, and ignores repeats.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KeyForwardingPolicy {
    pub enabled: bool,
    pub mpv_active: bool,
    pub video_focused: bool,
}

impl Default for KeyForwardingPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            mpv_active: false,
            video_focused: false,
        }
    }
}

impl KeyForwardingPolicy {
    pub fn map_unconsumed_key(
        &self,
        key: &str,
        modifiers: KeyModifiers,
        consumed: bool,
    ) -> Result<Option<String>, KeyMappingError> {
        if consumed || !self.enabled || !self.mpv_active || !self.video_focused {
            return Ok(None);
        }
        mpv_key_name(key, modifiers).map(Some)
    }

    pub fn map_unconsumed_egui_event(
        &self,
        event: &egui::Event,
        consumed: bool,
    ) -> Result<Option<String>, KeyMappingError> {
        let egui::Event::Key {
            key,
            pressed,
            repeat,
            modifiers,
            ..
        } = event
        else {
            return Ok(None);
        };
        if !pressed || *repeat {
            return Ok(None);
        }
        self.map_unconsumed_key(key.name(), egui_modifiers(*modifiers), consumed)
    }
}

fn egui_modifiers(modifiers: egui::Modifiers) -> KeyModifiers {
    KeyModifiers {
        ctrl: modifiers.ctrl || modifiers.command,
        alt: modifiers.alt,
        shift: modifiers.shift,
        meta: modifiers.mac_cmd,
    }
}

fn normalize_key_name(key: &str) -> Result<String, KeyMappingError> {
    let invalid = || KeyMappingError(format!("unsupported mpv key name: {key:?}"));
    if key.chars().count() == 1 {
        let key = key.chars().next().expect("one character");
        return match key {
            ' ' => Ok("SPACE".to_owned()),
            'a'..='z' | 'A'..='Z' => Ok(key.to_ascii_lowercase().to_string()),
            '0'..='9' => Ok(key.to_string()),
            '!'..='/' | ':'..='@' | '['..='`' | '{'..='~' => Ok(key.to_string()),
            _ => Err(invalid()),
        };
    }
    let lower = key.to_ascii_lowercase();
    match lower.as_str() {
        "arrowup" | "up" => Ok("UP".to_owned()),
        "arrowdown" | "down" => Ok("DOWN".to_owned()),
        "arrowleft" | "left" => Ok("LEFT".to_owned()),
        "arrowright" | "right" => Ok("RIGHT".to_owned()),
        "space" | "spacebar" => Ok("SPACE".to_owned()),
        "enter" | "return" => Ok("ENTER".to_owned()),
        "escape" | "esc" => Ok("ESC".to_owned()),
        "tab" => Ok("TAB".to_owned()),
        "backspace" => Ok("BACKSPACE".to_owned()),
        "delete" | "del" => Ok("DEL".to_owned()),
        "insert" => Ok("INS".to_owned()),
        "home" => Ok("HOME".to_owned()),
        "end" => Ok("END".to_owned()),
        "pageup" | "pgup" => Ok("PGUP".to_owned()),
        "pagedown" | "pgdn" | "pgdwn" => Ok("PGDWN".to_owned()),
        "colon" => Ok(":".to_owned()),
        "comma" => Ok(",".to_owned()),
        "backslash" => Ok("\\".to_owned()),
        "slash" => Ok("/".to_owned()),
        "pipe" => Ok("|".to_owned()),
        "questionmark" => Ok("?".to_owned()),
        "exclamationmark" => Ok("!".to_owned()),
        "openbracket" | "bracketleft" => Ok("[".to_owned()),
        "closebracket" | "bracketright" => Ok("]".to_owned()),
        "opencurlybracket" => Ok("{".to_owned()),
        "closecurlybracket" => Ok("}".to_owned()),
        "backtick" | "backquote" | "grave" => Ok("`".to_owned()),
        "minus" => Ok("-".to_owned()),
        "period" => Ok(".".to_owned()),
        "plus" => Ok("+".to_owned()),
        "equals" | "equal" => Ok("=".to_owned()),
        "semicolon" => Ok(";".to_owned()),
        "quote" => Ok("'".to_owned()),
        _ => {
            if let Some(number) = lower.strip_prefix('f') {
                if matches!(number.parse::<u8>(), Ok(1..=12)) {
                    return Ok(format!("F{number}"));
                }
            }
            if let Some(letter) = lower.strip_prefix("key") {
                if letter.len() == 1 && letter.as_bytes()[0].is_ascii_lowercase() {
                    return Ok(letter.to_owned());
                }
            }
            if let Some(digit) = lower.strip_prefix("digit") {
                if digit.len() == 1 && digit.as_bytes()[0].is_ascii_digit() {
                    return Ok(digit.to_owned());
                }
            }
            Err(invalid())
        }
    }
}
