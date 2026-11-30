//! UI-free command palette model: registry, fuzzy search and open/closed state.
//!
//! Nothing here depends on GPUI, settings storage, the database or the network.
//! A front-end registers commands, feeds logical keys into [`CommandPalette`],
//! draws [`Command`] labels/sections itself and dispatches the returned
//! [`CommandPayload`]. Recent ids and query text come from the caller's data,
//! so persistence remains outside this module.

use std::cmp::Ordering;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use crate::keymap::{Action, Keymap};
use crate::text_edit::{key_edit, KeyEdit, TextEditState};

/// Maximum number of results returned by one search.
pub const MAX_RESULTS: usize = 50;
/// Maximum number of remembered command ids.
pub const RECENT_LIMIT: usize = 8;
/// Maximum bytes in a single display label (guards against hostile dynamic text).
const MAX_LABEL_BYTES: usize = 240;

const EXACT: u32 = 100;
const PREFIX: u32 = 60;
const WORD: u32 = 40;
const SUBSTRING: u32 = 15;

/// The four palette groups, in display order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Section {
    Playback,
    View,
    Library,
    Settings,
}

impl Section {
    pub const ALL: [Self; 4] = [Self::Playback, Self::View, Self::Library, Self::Settings];

    pub const fn name(self) -> &'static str {
        match self {
            Self::Playback => "Playback",
            Self::View => "View",
            Self::Library => "Library",
            Self::Settings => "Settings",
        }
    }

    pub const fn order(self) -> u8 {
        match self {
            Self::Playback => 0,
            Self::View => 1,
            Self::Library => 2,
            Self::Settings => 3,
        }
    }
}

/// What a selected command asks the caller to do. Execution is never performed
/// here: the payload is returned in [`PaletteOutcome::Executed`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandPayload {
    Action(Action),
    RecentFile(PathBuf),
    LibraryItem(PathBuf),
    SettingKey(String),
}

/// One palette row. `id` is stable across runs and unique inside a registry;
/// `label` is sanitised before it ever reaches a front-end.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Command {
    pub id: String,
    pub label: String,
    pub description: String,
    pub keywords: Vec<String>,
    pub shortcut: Option<String>,
    pub section: Section,
    pub enabled: bool,
    pub payload: CommandPayload,
}

/// Application commands from [`Action::ALL`] with their presentation metadata.
/// Keywords are plain search terms; the scorer folds case and diacritics.
const ACTION_META: &[(Action, &str, Section, &[&str], &str)] = &[
    (
        Action::PlayPause,
        "Play / Pause",
        Section::Playback,
        &["play", "pause", "toggle", "resume"],
        "Start or pause playback",
    ),
    (
        Action::Stop,
        "Stop",
        Section::Playback,
        &["stop", "halt"],
        "Stop playback and clear the resume point",
    ),
    (
        Action::SeekBack,
        "Seek Back 5s",
        Section::Playback,
        &["seek", "rewind", "back"],
        "Seek five seconds back",
    ),
    (
        Action::SeekForward,
        "Seek Forward 5s",
        Section::Playback,
        &["seek", "forward"],
        "Seek five seconds forward",
    ),
    (
        Action::SeekBackFine,
        "Seek Back 1s",
        Section::Playback,
        &["seek", "rewind", "fine"],
        "Seek one second back",
    ),
    (
        Action::SeekForwardFine,
        "Seek Forward 1s",
        Section::Playback,
        &["seek", "forward", "fine"],
        "Seek one second forward",
    ),
    (
        Action::VolumeUp,
        "Volume Up",
        Section::Playback,
        &["volume", "louder"],
        "Raise volume by 5 percent",
    ),
    (
        Action::VolumeDown,
        "Volume Down",
        Section::Playback,
        &["volume", "quieter"],
        "Lower volume by 5 percent",
    ),
    (
        Action::Mute,
        "Mute",
        Section::Playback,
        &["mute", "volume", "silence"],
        "Toggle mute",
    ),
    (
        Action::Fullscreen,
        "Toggle Fullscreen",
        Section::View,
        &["fullscreen", "window", "maximize"],
        "Enter or leave fullscreen",
    ),
    (
        Action::NextTrack,
        "Next Track",
        Section::Playback,
        &["track", "next", "audio", "subtitle"],
        "Select the next track",
    ),
    (
        Action::PreviousTrack,
        "Previous Track",
        Section::Playback,
        &["track", "previous"],
        "Select the previous track",
    ),
    (
        Action::NextChapter,
        "Next Chapter",
        Section::Playback,
        &["chapter", "next"],
        "Jump to the next chapter",
    ),
    (
        Action::PreviousChapter,
        "Previous Chapter",
        Section::Playback,
        &["chapter", "previous"],
        "Jump to the previous chapter",
    ),
    (
        Action::PlaylistNext,
        "Next Queue Item",
        Section::Playback,
        &["playlist", "next", "queue", "skip"],
        "Play the next item in the queue",
    ),
    (
        Action::PlaylistPrevious,
        "Previous Queue Item",
        Section::Playback,
        &["playlist", "previous", "queue"],
        "Play the previous item in the queue",
    ),
    (
        Action::LibrarySearch,
        "Search Library",
        Section::Library,
        &["library", "search", "find", "media"],
        "Focus the library search field",
    ),
    (
        Action::SpeedSlower,
        "Slower Speed",
        Section::Playback,
        &["speed", "slower", "rate"],
        "Decrease playback speed",
    ),
    (
        Action::SpeedFaster,
        "Faster Speed",
        Section::Playback,
        &["speed", "faster", "rate"],
        "Increase playback speed",
    ),
    (
        Action::SpeedNormal,
        "Normal Speed",
        Section::Playback,
        &["speed", "normal", "reset"],
        "Reset playback speed to 1x",
    ),
    (
        Action::OpenFile,
        "Open File",
        Section::Library,
        &["open", "file", "media", "browse"],
        "Choose a media file or playlist",
    ),
    (
        Action::OpenMagnet,
        "Open Magnet Link",
        Section::Library,
        &["open", "magnet", "torrent", "clipboard"],
        "Open the magnet link on the clipboard",
    ),
    (
        Action::ToggleQueue,
        "Toggle Queue",
        Section::View,
        &["queue", "playlist", "panel"],
        "Show or hide the queue panel",
    ),
    (
        Action::ShowHelp,
        "Keyboard Shortcuts",
        Section::View,
        &["help", "shortcuts", "keys"],
        "Show the keyboard shortcut reference",
    ),
    (
        Action::OpenSettings,
        "Open Settings",
        Section::Settings,
        &["settings", "preferences", "options"],
        "Open the settings panel",
    ),
    (
        Action::CloseOverlay,
        "Close Overlay",
        Section::View,
        &["close", "escape", "overlay", "menu"],
        "Close the current menu or overlay",
    ),
    (
        Action::Screenshot,
        "Take Screenshot",
        Section::Playback,
        &["screenshot", "capture", "image", "snapshot"],
        "Save a screenshot of the current frame",
    ),
    (
        Action::Quit,
        "Quit",
        Section::View,
        &["quit", "exit", "close", "app"],
        "Save the session and quit Nova",
    ),
];

/// Immutable set of commands plus caller-supplied dynamic rows. Adding a row
/// with an existing id replaces it, so refresh never leaves stale duplicates.
#[derive(Clone, Debug)]
pub struct CommandRegistry {
    commands: Vec<Command>,
}

impl Default for CommandRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandRegistry {
    /// Static application actions, with shortcut hints from the default keymap.
    pub fn new() -> Self {
        let keymap = Keymap::new();
        let commands = ACTION_META
            .iter()
            .map(|(action, label, section, keywords, description)| Command {
                id: format!("action:{}", action.name()),
                label: safe_label(label),
                description: safe_label(description),
                keywords: keywords.iter().map(|word| safe_label(word)).collect(),
                shortcut: keymap.binding_for(*action).map(|binding| binding.format()),
                section: *section,
                enabled: true,
                payload: CommandPayload::Action(*action),
            })
            .collect();
        Self { commands }
    }

    pub fn commands(&self) -> &[Command] {
        &self.commands
    }

    pub fn find(&self, id: &str) -> Option<&Command> {
        self.commands.iter().find(|command| command.id == id)
    }

    /// Replace the recent-file rows. Old rows are removed, not merged.
    pub fn set_recent_files(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        self.remove_prefix("recent:");
        for path in paths {
            let id = format!("recent:{}", path.to_string_lossy());
            let label = file_label(&path);
            let hint = safe_label(&path.to_string_lossy());
            self.upsert(Command {
                id,
                label,
                description: format!("Reopen {}", hint),
                keywords: vec![hint],
                shortcut: None,
                section: Section::Library,
                enabled: true,
                payload: CommandPayload::RecentFile(path),
            });
        }
    }

    /// Replace the library-item rows (path plus an optional display title).
    pub fn set_library_items(
        &mut self,
        items: impl IntoIterator<Item = (PathBuf, Option<String>)>,
    ) {
        self.remove_prefix("library:");
        for (path, title) in items {
            let id = format!("library:{}", path.to_string_lossy());
            let label = label_or(title.unwrap_or_default(), &file_label(&path).to_string());
            let hint = safe_label(&path.to_string_lossy());
            self.upsert(Command {
                id,
                label,
                description: format!("Play {}", hint),
                keywords: vec![hint],
                shortcut: None,
                section: Section::Library,
                enabled: true,
                payload: CommandPayload::LibraryItem(path),
            });
        }
    }

    /// Replace the settings-key rows.
    pub fn set_setting_keys(&mut self, keys: impl IntoIterator<Item = String>) {
        self.remove_prefix("setting:");
        for key in keys {
            let label = label_or(key.clone(), "Unnamed setting");
            let id = format!("setting:{}", label);
            self.upsert(Command {
                id,
                label: label.clone(),
                description: format!("Edit {label} in the settings editor"),
                keywords: label
                    .split(|c: char| !c.is_alphanumeric())
                    .map(str::to_owned)
                    .collect(),
                shortcut: None,
                section: Section::Settings,
                enabled: true,
                payload: CommandPayload::SettingKey(label),
            });
        }
    }

    /// Insert or replace one row, keeping registry order stable on replace.
    pub fn upsert(&mut self, command: Command) {
        if let Some(existing) = self.commands.iter_mut().find(|c| c.id == command.id) {
            *existing = command;
        } else {
            self.commands.push(command);
        }
    }

    fn remove_prefix(&mut self, prefix: &str) {
        self.commands
            .retain(|command| !command.id.starts_with(prefix));
    }

    /// Fuzzy search. Exact matches outrank word-prefix, then word-boundary,
    /// then substring; all query tokens must match somewhere. Results are
    /// bounded and ordered deterministically.
    pub fn search(&self, query: &str) -> Vec<Command> {
        let tokens = query_tokens(query);
        let mut scored: Vec<(usize, u32)> = self
            .commands
            .iter()
            .enumerate()
            .filter_map(|(index, command)| {
                score_command(command, &tokens).map(|score| (index, score))
            })
            .collect();
        scored.sort_by(|a, b| self.compare(a, b));
        scored
            .into_iter()
            .take(MAX_RESULTS)
            .map(|(index, _)| self.commands[index].clone())
            .collect()
    }

    fn compare(&self, a: &(usize, u32), b: &(usize, u32)) -> Ordering {
        let left = &self.commands[a.0];
        let right = &self.commands[b.0];
        b.1.cmp(&a.1)
            .then_with(|| left.section.order().cmp(&right.section.order()))
            .then_with(|| compact(&left.label).cmp(&compact(&right.label)))
            .then_with(|| left.id.cmp(&right.id))
            .then_with(|| a.0.cmp(&b.0))
    }
}

/// Outcome of a user action. The caller dispatches `Executed.payload` outside
/// this module; nothing here touches player state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PaletteOutcome {
    Executed {
        id: String,
        payload: CommandPayload,
    },
    Disabled {
        id: String,
    },
    Cancelled,
    /// Enter with no open palette or no matching rows.
    Ignored,
}

/// Open/closed command palette with a query, cursor, recents and one pending
/// outcome. Recomputes its result list whenever the query or registry changes.
#[derive(Clone, Debug)]
pub struct CommandPalette {
    registry: CommandRegistry,
    query: TextEditState,
    open: bool,
    cursor: usize,
    results: Vec<Command>,
    recent: Vec<String>,
    outcome: Option<PaletteOutcome>,
}

impl Default for CommandPalette {
    fn default() -> Self {
        Self::new()
    }
}

impl CommandPalette {
    pub fn new() -> Self {
        Self::with_registry(CommandRegistry::new())
    }

    pub fn with_registry(registry: CommandRegistry) -> Self {
        Self {
            registry,
            query: TextEditState::with_limits("Search commands", 256, 128),
            open: false,
            cursor: 0,
            results: Vec::new(),
            recent: Vec::new(),
            outcome: None,
        }
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn registry(&self) -> &CommandRegistry {
        &self.registry
    }

    pub fn query(&self) -> &str {
        self.query.text()
    }

    pub fn query_state(&self) -> &TextEditState {
        &self.query
    }

    pub fn results(&self) -> &[Command] {
        &self.results
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn recent(&self) -> &[String] {
        &self.recent
    }

    /// Currently highlighted command, if there are results.
    pub fn selected(&self) -> Option<&Command> {
        self.results.get(self.cursor)
    }

    /// Preview text for the highlighted command.
    pub fn description(&self) -> Option<&str> {
        self.selected().map(|command| command.description.as_str())
    }

    /// Open with an empty query; an empty query shows recent commands first.
    pub fn open(&mut self) {
        self.open = true;
        self.outcome = None;
        self.query.set_text("");
        self.sync_results();
    }

    /// Close without producing an outcome (used after a successful execute).
    pub fn close(&mut self) {
        self.open = false;
        self.results.clear();
        self.cursor = 0;
        self.query.clear();
        self.query.take_event();
    }

    /// Close and report cancellation. Recents are untouched.
    pub fn cancel(&mut self) {
        self.outcome = Some(PaletteOutcome::Cancelled);
        self.close();
    }

    /// Swap in a freshly built registry and discard stale rows and recents.
    pub fn set_registry(&mut self, registry: CommandRegistry) {
        self.registry = registry;
        self.recent.retain(|id| self.registry.find(id).is_some());
        self.refresh();
    }

    /// Re-run the query against the current registry and clamp the cursor.
    pub fn refresh(&mut self) {
        self.sync_results();
    }

    /// Replace the query text and reset the result list.
    pub fn set_query(&mut self, text: &str) {
        self.query.set_text(text);
        self.sync_results();
    }

    /// Apply one editing action; a changed query resets results and cursor.
    pub fn apply_edit(&mut self, edit: KeyEdit, clipboard: &str) {
        let before = self.query.text().to_owned();
        self.query.apply(edit, clipboard);
        if self.query.text() != before {
            self.sync_results();
        }
        match self.query.take_event() {
            Some(crate::text_edit::EditEvent::Submitted(_)) => self.execute(),
            Some(crate::text_edit::EditEvent::Cancelled) => self.cancel(),
            None => {}
        }
    }

    /// Handle a logical key. Up/down navigate, Enter executes, Escape cancels,
    /// everything else is a text-edit action. `handle_key_with_clipboard`
    /// covers paste without a second key table.
    pub fn handle_key(&mut self, key: &str, ctrl: bool, shift: bool) {
        self.handle_key_with_clipboard(key, ctrl, shift, "");
    }

    pub fn handle_key_with_clipboard(
        &mut self,
        key: &str,
        ctrl: bool,
        shift: bool,
        clipboard: &str,
    ) {
        if !self.open {
            return;
        }
        let lower = key.to_ascii_lowercase();
        match (lower.as_str(), ctrl, shift) {
            ("up", false, _) => self.move_previous(),
            ("down", false, _) => self.move_next(),
            ("enter" | "return", false, _) => self.execute(),
            ("escape" | "esc", false, _) => self.cancel(),
            _ => self.apply_edit(key_edit(key, ctrl, shift), clipboard),
        }
    }

    /// Move the selection down, wrapping at the end.
    pub fn move_next(&mut self) {
        if !self.results.is_empty() {
            self.cursor = (self.cursor + 1) % self.results.len();
        }
    }

    /// Move the selection up, wrapping at the start.
    pub fn move_previous(&mut self) {
        if !self.results.is_empty() {
            self.cursor = (self.cursor + self.results.len() - 1) % self.results.len();
        }
    }

    /// Execute the highlighted command. Successful commands close the palette
    /// and are remembered; disabled commands report why and stay open.
    pub fn execute(&mut self) {
        let Some(command) = self.selected().cloned() else {
            self.outcome = Some(PaletteOutcome::Ignored);
            return;
        };
        if !self.open || !command.enabled {
            self.outcome = Some(PaletteOutcome::Disabled { id: command.id });
            return;
        }
        self.push_recent(&command.id);
        self.outcome = Some(PaletteOutcome::Executed {
            id: command.id,
            payload: command.payload,
        });
        self.close();
    }

    /// Take the pending execute/cancel outcome, if any.
    pub fn take_outcome(&mut self) -> Option<PaletteOutcome> {
        self.outcome.take()
    }

    fn push_recent(&mut self, id: &str) {
        self.recent.retain(|old| old != id);
        self.recent.insert(0, id.to_owned());
        self.recent.truncate(RECENT_LIMIT);
    }

    fn sync_results(&mut self) {
        let text = self.query.text().to_owned();
        let mut results = if text.trim().is_empty() {
            self.recent_results()
        } else {
            self.registry.search(&text)
        };
        results.truncate(MAX_RESULTS);
        self.results = results;
        if self.cursor >= self.results.len() {
            self.cursor = 0;
        }
    }

    fn recent_results(&self) -> Vec<Command> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        let mut results: Vec<Command> = self
            .recent
            .iter()
            .filter_map(|id| self.registry.find(id))
            .filter(|command| command.enabled)
            .cloned()
            .collect();
        for command in &results {
            seen.insert(command.id.clone());
        }
        // Enabled commands first, in registry order; disabled ones trail.
        for enabled in [true, false] {
            for command in self.registry.commands() {
                if command.enabled == enabled && seen.insert(command.id.clone()) {
                    results.push(command.clone());
                }
            }
        }
        results
    }
}

/// A folded field plus the byte offsets where a word starts (start of text,
/// after a separator, or a camel-case boundary).
#[derive(Clone, Debug)]
struct Field {
    folded: String,
    word_starts: Vec<usize>,
}

impl Field {
    fn new(text: &str) -> Self {
        let mut folded = String::with_capacity(text.len());
        let mut word_starts = Vec::new();
        let mut prev_alnum = false;
        let mut prev_lower = false;
        for (index, ch) in text.chars().enumerate() {
            let boundary = index == 0 || !prev_alnum || (prev_lower && ch.is_uppercase());
            let start = folded.len();
            for lower in ch.to_lowercase() {
                folded.push(fold_char(lower));
            }
            if boundary && !word_starts.contains(&start) {
                word_starts.push(start);
            }
            prev_alnum = ch.is_alphanumeric();
            prev_lower = ch.is_lowercase();
        }
        Self {
            folded,
            word_starts,
        }
    }

    fn score(&self, query: &str) -> u32 {
        if query.is_empty() || self.folded.is_empty() {
            return 0;
        }
        if self.folded == query {
            return EXACT;
        }
        if self.folded.starts_with(query) {
            return PREFIX;
        }
        if self
            .word_starts
            .iter()
            .any(|&at| self.folded[at..].starts_with(query))
        {
            return WORD;
        }
        if self.folded.contains(query) {
            return SUBSTRING;
        }
        0
    }
}

fn score_command(command: &Command, tokens: &[String]) -> Option<u32> {
    if tokens.is_empty() {
        return Some(0);
    }
    let mut fields: Vec<(Field, u32)> = vec![
        (Field::new(&command.label), 5),
        (Field::new(&compact(&command.label)), 4),
        (Field::new(command.section.name()), 1),
        (Field::new(&command.description), 1),
    ];
    for keyword in &command.keywords {
        fields.push((Field::new(keyword), 3));
        fields.push((Field::new(&compact(keyword)), 2));
    }
    if let Some(shortcut) = &command.shortcut {
        fields.push((Field::new(shortcut), 2));
        fields.push((Field::new(&compact(shortcut)), 2));
    }
    let mut total = 0;
    for token in tokens {
        let best = fields
            .iter()
            .map(|(field, weight)| field.score(token) * weight)
            .max()
            .unwrap_or(0);
        if best == 0 {
            return None;
        }
        total += best;
    }
    Some(total)
}

fn query_tokens(text: &str) -> Vec<String> {
    let folded: String = text
        .chars()
        .flat_map(char::to_lowercase)
        .map(fold_char)
        .collect();
    folded
        .split(|ch: char| !ch.is_alphanumeric())
        .filter(|token| !token.is_empty())
        .map(str::to_owned)
        .collect()
}

/// Folded alphanumeric-only form, so `open file` also matches `openfile`.
fn compact(text: &str) -> String {
    text.chars()
        .flat_map(char::to_lowercase)
        .map(fold_char)
        .filter(|ch| ch.is_alphanumeric())
        .collect()
}

fn file_label(path: &Path) -> String {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    label_or(name, "Untitled file")
}

fn label_or(raw: String, fallback: &str) -> String {
    let safe = safe_label(&raw);
    if safe.is_empty() {
        fallback.to_owned()
    } else {
        safe
    }
}

/// Collapse whitespace/controls to single spaces and bound the byte length.
/// Keeps Unicode intact so external text cannot inject newlines or escapes.
fn safe_label(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_LABEL_BYTES));
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_control() || ch.is_whitespace() {
            pending_space = true;
            continue;
        }
        let needs_space = pending_space && !out.is_empty();
        if out.len() + usize::from(needs_space) + ch.len_utf8() > MAX_LABEL_BYTES {
            break;
        }
        if needs_space {
            out.push(' ');
        }
        out.push(ch);
        pending_space = false;
    }
    out
}

// shortcut: covers common Latin accents only; full Unicode NFKD needs a crate.
fn fold_char(ch: char) -> char {
    match ch {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' | 'æ' => 'a',
        'ç' | 'ć' | 'č' | 'ĉ' | 'ċ' => 'c',
        'ď' | 'đ' => 'd',
        'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ĕ' | 'ė' | 'ę' | 'ě' => 'e',
        'ğ' | 'ĝ' | 'ġ' | 'ģ' => 'g',
        'ĥ' | 'ħ' => 'h',
        'ì' | 'í' | 'î' | 'ï' | 'ĩ' | 'ī' | 'ĭ' | 'į' | 'ı' => 'i',
        'ĵ' => 'j',
        'ķ' => 'k',
        'ĺ' | 'ļ' | 'ľ' | 'ŀ' | 'ł' => 'l',
        'ñ' | 'ń' | 'ņ' | 'ň' | 'ŉ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ŏ' | 'ő' | 'œ' => 'o',
        'ŕ' | 'ŗ' | 'ř' => 'r',
        'ś' | 'ŝ' | 'ş' | 'š' => 's',
        'ţ' | 'ť' | 'ŧ' => 't',
        'ù' | 'ú' | 'û' | 'ü' | 'ũ' | 'ū' | 'ŭ' | 'ů' | 'ű' | 'ų' => 'u',
        'ŵ' => 'w',
        'ý' | 'ÿ' | 'ŷ' => 'y',
        'ź' | 'ż' | 'ž' => 'z',
        'ß' => 's',
        _ => ch,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn registry() -> CommandRegistry {
        CommandRegistry::new()
    }

    fn ids(commands: &[Command]) -> Vec<&str> {
        commands.iter().map(|command| command.id.as_str()).collect()
    }

    fn command(id: &str, label: &str, section: Section, enabled: bool) -> Command {
        Command {
            id: id.to_owned(),
            label: label.to_owned(),
            description: format!("Preview for {label}"),
            keywords: Vec::new(),
            shortcut: None,
            section,
            enabled,
            payload: CommandPayload::Action(Action::PlayPause),
        }
    }

    fn palette_with(commands: Vec<Command>) -> CommandPalette {
        let mut registry = CommandRegistry::new();
        registry.commands = commands;
        let mut palette = CommandPalette::with_registry(registry);
        palette.open();
        palette
    }

    #[test]
    fn static_actions_have_stable_unique_ids_and_shortcut_hints() {
        let registry = registry();
        assert_eq!(registry.commands().len(), Action::ALL.len());
        let unique: BTreeSet<&str> = registry.commands().iter().map(|c| c.id.as_str()).collect();
        assert_eq!(unique.len(), registry.commands().len());
        for action in Action::ALL {
            let id = format!("action:{}", action.name());
            let found = registry.find(&id).unwrap();
            assert_eq!(found.payload, CommandPayload::Action(*action));
            assert!(found.enabled);
            assert!(found.label.chars().all(|ch| !ch.is_control()));
            assert!(Section::ALL.contains(&found.section));
        }
        assert_eq!(
            registry
                .find("action:play_pause")
                .unwrap()
                .shortcut
                .as_deref(),
            Some("Space")
        );
        assert_eq!(
            registry
                .find("action:open_settings")
                .unwrap()
                .shortcut
                .as_deref(),
            Some("Ctrl+S")
        );
        assert_eq!(registry.find("action:screenshot").unwrap().shortcut, None);
        assert_eq!(registry.find("action:quit").unwrap().section, Section::View);
    }

    #[test]
    fn ranking_prefers_exact_then_prefix_then_word_boundary_then_substring() {
        let mut registry = registry();
        registry.commands = vec![
            command("substring:display", "Display", Section::View, true),
            command("word:replay", "All Play", Section::Playback, true),
            command("prefix:playnext", "Play Next", Section::Playback, true),
            command("exact:play", "Play", Section::Playback, true),
        ];
        let found = registry.search("play");
        assert_eq!(
            ids(&found),
            [
                "exact:play",
                "prefix:playnext",
                "word:replay",
                "substring:display"
            ]
        );
        // A prefix match must outrank a word-boundary match.
        let found = registry.search("pla");
        assert_eq!(found[0].id, "exact:play");
    }

    #[test]
    fn every_query_token_must_match_somewhere() {
        let registry = registry();
        let found = registry.search("open file");
        assert_eq!(found[0].id, "action:open_file");
        assert!(registry
            .search("magnet clipboard")
            .iter()
            .any(|c| c.id == "action:open_magnet"));
        assert!(registry.search("definitely-not-a-command").is_empty());
        // No-space queries match the compact form of a spaced label.
        assert_eq!(registry.search("openfile")[0].id, "action:open_file");
        // A shortcut hint is searchable too.
        assert_eq!(registry.search("ctrl s")[0].id, "action:open_settings");
    }

    #[test]
    fn empty_query_shows_deduped_recents_first() {
        let mut palette = palette_with(registry().commands().to_vec());
        assert_eq!(palette.cursor(), 0);
        palette.execute();
        assert_eq!(
            palette.take_outcome(),
            Some(PaletteOutcome::Executed {
                id: "action:play_pause".into(),
                payload: CommandPayload::Action(Action::PlayPause),
            })
        );
        palette.open();
        palette.set_query("mute");
        palette.execute();
        palette.open();
        assert_eq!(
            palette.results()[0].id,
            "action:mute",
            "most recent command comes first"
        );
        assert_eq!(palette.results()[1].id, "action:play_pause");
        assert_eq!(palette.recent(), ["action:mute", "action:play_pause"]);

        // Re-executing an already remembered command moves it, never duplicates it.
        palette.set_query("mute");
        palette.execute();
        palette.open();
        assert_eq!(palette.recent().len(), 2);
        assert_eq!(palette.recent()[0], "action:mute");
    }

    #[test]
    fn recents_are_bounded() {
        let mut palette = palette_with(registry().commands().to_vec());
        for command in registry().commands().to_vec() {
            palette.set_query(&command.label);
            if palette
                .selected()
                .is_some_and(|selected| selected.id == command.id)
            {
                palette.execute();
                palette.open();
            }
        }
        assert_eq!(palette.recent().len(), RECENT_LIMIT);
        let unique: BTreeSet<&str> = palette.recent().iter().map(String::as_str).collect();
        assert_eq!(unique.len(), RECENT_LIMIT);
    }

    #[test]
    fn grouping_preserves_section_order_and_unique_ids() {
        let registry = registry();
        let found = registry.search("");
        assert_eq!(found.len(), registry.commands().len());
        for pair in found.windows(2) {
            assert!(pair[0].section.order() <= pair[1].section.order());
        }
        assert!(found
            .iter()
            .any(|command| command.section == Section::Playback));
        assert!(found.iter().any(|command| command.section == Section::View));
        assert!(found
            .iter()
            .any(|command| command.section == Section::Library));
        assert!(found
            .iter()
            .any(|command| command.section == Section::Settings));
        let unique: BTreeSet<&str> = found.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(unique.len(), found.len());
    }

    #[test]
    fn dynamic_entries_replace_by_id_and_are_injection_safe() {
        let mut registry = registry();
        let path = PathBuf::from("C:/media/ok\t\r\n\u{1b}[31mVideo.mkv");
        registry.set_recent_files([path.clone(), path.clone()]);
        let recent: Vec<&Command> = registry
            .commands()
            .iter()
            .filter(|c| c.id.starts_with("recent:"))
            .collect();
        assert_eq!(recent.len(), 1, "duplicate ids collapse");
        assert!(!recent[0].label.contains('\n'));
        assert!(!recent[0].label.contains('\u{1b}'));
        assert!(recent[0].label.contains("Video.mkv"));
        assert!(recent[0].label.len() <= MAX_LABEL_BYTES);

        registry.set_setting_keys(["vo".into(), "vo\n".into()]);
        let settings: Vec<&Command> = registry
            .commands()
            .iter()
            .filter(|c| c.id.starts_with("setting:"))
            .collect();
        assert_eq!(settings.len(), 1);
        assert_eq!(settings[0].section, Section::Settings);
        assert_eq!(settings[0].payload, CommandPayload::SettingKey("vo".into()));
    }

    #[test]
    fn library_items_use_title_and_path_payload() {
        let mut registry = registry();
        let path = PathBuf::from("C:/lib/Arrival.mkv");
        registry.set_library_items([(path.clone(), Some("Arrival".into()))]);
        let command = registry
            .find(&format!("library:{}", path.to_string_lossy()))
            .unwrap();
        assert_eq!(command.label, "Arrival");
        assert_eq!(command.payload, CommandPayload::LibraryItem(path));
        assert_eq!(command.section, Section::Library);
    }

    #[test]
    fn navigation_wraps_in_both_directions() {
        let mut palette = palette_with(vec![
            command("a", "Alpha", Section::Playback, true),
            command("b", "Beta", Section::View, true),
            command("c", "Gamma", Section::Library, true),
        ]);
        assert_eq!(palette.cursor(), 0);
        palette.move_previous();
        assert_eq!(palette.cursor(), 2);
        palette.move_next();
        assert_eq!(palette.cursor(), 0);
        palette.move_next();
        palette.move_next();
        palette.move_next();
        assert_eq!(palette.cursor(), 0);
        palette.handle_key("up", false, false);
        assert_eq!(palette.cursor(), 2);
        palette.handle_key("down", false, false);
        assert_eq!(palette.cursor(), 0);

        let mut empty = palette_with(vec![]);
        empty.move_next();
        empty.move_previous();
        assert_eq!(empty.cursor(), 0);
    }

    #[test]
    fn disabled_commands_are_previewed_but_not_executed() {
        let mut palette = palette_with(vec![
            command("enabled", "Play", Section::Playback, true),
            command("disabled", "Stop", Section::Playback, false),
        ]);
        palette.set_query("stop");
        assert_eq!(palette.selected().unwrap().id, "disabled");
        assert_eq!(palette.description(), Some("Preview for Stop"));
        palette.execute();
        assert_eq!(
            palette.take_outcome(),
            Some(PaletteOutcome::Disabled {
                id: "disabled".into()
            })
        );
        assert!(
            palette.is_open(),
            "a disabled command keeps the palette open"
        );
        assert!(palette.recent().is_empty());
    }

    #[test]
    fn execute_and_cancel_outcomes() {
        let mut palette = palette_with(vec![
            command("a", "Play", Section::Playback, true),
            command("b", "Mute", Section::Playback, true),
        ]);
        palette.handle_key("escape", false, false);
        assert_eq!(palette.take_outcome(), Some(PaletteOutcome::Cancelled));
        assert!(!palette.is_open());
        assert!(palette.recent().is_empty());

        palette.open();
        palette.set_query("mute");
        palette.handle_key("enter", false, false);
        assert_eq!(
            palette.take_outcome(),
            Some(PaletteOutcome::Executed {
                id: "b".into(),
                payload: CommandPayload::Action(Action::PlayPause),
            })
        );
        assert!(!palette.is_open());
        assert_eq!(palette.recent(), ["b"]);
        assert_eq!(palette.take_outcome(), None);

        palette.execute();
        assert_eq!(palette.take_outcome(), Some(PaletteOutcome::Ignored));
    }

    #[test]
    fn stale_registry_refresh_drops_old_entries_and_clamps_cursor() {
        let mut registry = registry();
        let old = PathBuf::from("C:/lib/old.mkv");
        let fresh = PathBuf::from("C:/lib/fresh.mkv");
        registry.set_recent_files([old.clone()]);
        let mut palette = CommandPalette::with_registry(registry);
        palette.open();
        palette.set_query("old");
        assert!(palette.selected().is_some());

        let mut next = CommandPalette::default().registry().clone();
        next.set_recent_files([fresh.clone()]);
        palette.set_registry(next);
        assert!(palette
            .registry()
            .find(&format!("recent:{}", old.to_string_lossy()))
            .is_none());
        assert!(palette
            .registry()
            .find(&format!("recent:{}", fresh.to_string_lossy()))
            .is_some());
        assert!(palette.selected().is_none(), "stale selection is gone");

        palette.set_query("fresh");
        assert_eq!(
            palette.selected().unwrap().id,
            format!("recent:{}", fresh.to_string_lossy())
        );
        palette.move_next();
        assert_eq!(palette.cursor(), 0);
    }

    #[test]
    fn results_are_bounded_and_deterministic() {
        let mut commands = Vec::new();
        for index in 0..MAX_RESULTS + 20 {
            commands.push(command(
                &format!("command:{index:03}"),
                &format!("Shared {index:03}"),
                Section::Playback,
                true,
            ));
        }
        let mut registry = registry();
        registry.commands = commands;
        let first = registry.search("shared");
        assert_eq!(first.len(), MAX_RESULTS);
        assert_eq!(first, registry.search("shared"));
        let unique: BTreeSet<&str> = first.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(unique.len(), MAX_RESULTS);
    }

    #[test]
    fn unicode_case_and_diacritics_match_in_query_and_labels() {
        let mut registry = registry();
        registry.commands = vec![
            command("cafe", "Café", Section::Library, true),
            command("uber", "Über", Section::Playback, true),
            command("cyrillic", "Москва", Section::Library, true),
        ];
        assert_eq!(registry.search("cafe\u{301}")[0].id, "cafe");
        assert_eq!(registry.search("CAFÉ")[0].id, "cafe");
        assert_eq!(registry.search("UBER")[0].id, "uber");
        assert_eq!(registry.search("москва")[0].id, "cyrillic");
        assert!(registry
            .search("CAFÉ")
            .iter()
            .all(|c| c.label.chars().all(|ch| !ch.is_control())));
    }

    #[test]
    fn query_editing_resets_cursor_and_refreshes_results() {
        let mut palette = palette_with(registry().commands().to_vec());
        for ch in "settings".chars() {
            palette.apply_edit(KeyEdit::Insert(ch), "");
        }
        assert_eq!(palette.query(), "settings");
        assert_eq!(palette.selected().unwrap().id, "action:open_settings");
        palette.move_next();
        palette.apply_edit(KeyEdit::Insert('!'), "");
        assert_eq!(palette.cursor(), 0);
        palette.apply_edit(KeyEdit::Backspace, "");
        assert_eq!(palette.query(), "settings");
    }
}
