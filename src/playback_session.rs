//! UI-free playback session and resume model.
//!
//! Holds the in-memory shape of a playback session (queue, position, repeat /
//! shuffle, navigation history) plus the pure decisions around it: where to
//! resume, when to persist watch state, and how to export into the existing
//! [`crate::settings::Settings`] and [`crate::playlist_io::QueueSnapshot`]
//! shapes. Nothing here touches GPUI, playback execution or the database —
//! callers own all I/O.

use std::collections::BTreeMap;
use std::path::PathBuf;

use crate::library_db::WatchState;
use crate::player::path_key;
use crate::playlist_io::QueueSnapshot;
use crate::settings::Settings;

/// Positions at or below this are treated as "start from the beginning".
pub const NEAR_START_SECS: f64 = 5.0;
/// Positions within this of the end are treated as "finished".
pub const NEAR_END_SECS: f64 = 5.0;
/// Minimum gap between periodic watch-state saves.
pub const WATCH_THROTTLE_SECS: i64 = 10;
/// Prefix marking an already-safe (hashed) key for a network item.
pub const NET_KEY_PREFIX: &str = "net:";

const MIN_SPEED: f32 = 0.05;
const MAX_SPEED: f32 = 16.0;
const LCG_MUL: u64 = 6_364_136_223_846_793_005;
const LCG_ADD: u64 = 1_442_695_040_888_963_407;

/// One queue entry. Network locations are never written to persisted state;
/// only their [`QueueItem::safe_key`] is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueueItem {
    Local(PathBuf),
    Net(String),
}

impl QueueItem {
    /// Classify a location string. Safe keys produced by [`QueueItem::safe_key`]
    /// are recognised so a snapshot can be reloaded without losing the item kind.
    pub fn from_location(text: impl Into<String>) -> Self {
        let text = text.into();
        if text.starts_with(NET_KEY_PREFIX) || text.contains("://") || text.starts_with("magnet:") {
            QueueItem::Net(text)
        } else {
            QueueItem::Local(PathBuf::from(text))
        }
    }

    /// Original location. May contain secrets; only for in-memory use.
    pub fn location(&self) -> String {
        match self {
            QueueItem::Local(path) => path.to_string_lossy().into_owned(),
            QueueItem::Net(url) => url.clone(),
        }
    }

    /// Key safe to persist. Local paths keep their text (as existing Settings
    /// do); a network location becomes a stable hash of its redacted URL.
    pub fn safe_key(&self) -> String {
        match self {
            QueueItem::Local(path) => path.to_string_lossy().into_owned(),
            QueueItem::Net(url) if is_safe_net_key(url) => url.clone(),
            QueueItem::Net(url) => {
                // A `net:` prefix alone is not proof of a hash: a hostile file
                // can smuggle a raw URL (and its credentials) behind it.
                let location = url.strip_prefix(NET_KEY_PREFIX).unwrap_or(url);
                format!("{NET_KEY_PREFIX}{:016x}", fnv1a(&redact_net(location)))
            }
        }
    }

    /// In-memory dedupe identity. May contain the full URL; never persisted.
    pub fn identity(&self) -> String {
        match self {
            QueueItem::Local(path) => path_key(path),
            QueueItem::Net(url) => url.clone(),
        }
    }
}

/// Strip userinfo and query/fragment so credentials and tokens cannot leak
/// into a persisted key, and so a URL stays stable across token refreshes.
fn redact_net(text: &str) -> String {
    let Some(scheme_end) = text.find("://") else {
        // e.g. `magnet:?xt=…`: keep the scheme, drop every parameter.
        return text.split('?').next().unwrap_or(text).to_owned();
    };
    let scheme_end = scheme_end + 3;
    let rest = &text[scheme_end..];
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    let host = authority.rsplit('@').next().unwrap_or(authority);
    let tail = &rest[authority_end..];
    let path_end = tail.find(['?', '#']).unwrap_or(tail.len());
    format!("{}{}{}", &text[..scheme_end], host, &tail[..path_end])
}

/// Only a 16-hex-digit suffix is a safe, already-hashed network key.
fn is_safe_net_key(text: &str) -> bool {
    text.strip_prefix(NET_KEY_PREFIX)
        .is_some_and(|hex| hex.len() == 16 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
}

fn fnv1a(text: &str) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in text.as_bytes() {
        hash ^= *byte as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RepeatMode {
    #[default]
    Off,
    One,
    All,
}

/// Why a watch state is being written. Pause/stop/close/finish bypass throttling.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveReason {
    Tick,
    Pause,
    Stop,
    Close,
    Finish,
}

/// Which source supplied the resume position.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ResumeKind {
    Db,
    Settings,
    Snapshot,
    Fresh,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ResumeDecision {
    pub position: f64,
    pub speed: f32,
    pub source: ResumeKind,
}

/// Inputs to a resume decision, in precedence order: explicit DB watch state,
/// Settings per-item maps, then the saved session snapshot.
#[derive(Debug, Clone)]
pub struct ResumeSources {
    pub watch_state: Option<WatchState>,
    /// Keyed by [`QueueItem::safe_key`], as `Settings::resume_positions` is.
    pub settings_positions: BTreeMap<String, f64>,
    /// Keyed by [`QueueItem::safe_key`], as `Settings::resume_speeds` is.
    pub settings_speeds: BTreeMap<String, f32>,
    pub snapshot: Option<QueueSnapshot>,
    /// Mirrors `Settings::remember_position`.
    pub remember_position: bool,
    /// Mirrors `Settings::speed`.
    pub global_speed: f32,
}

impl Default for ResumeSources {
    fn default() -> Self {
        Self {
            watch_state: None,
            settings_positions: BTreeMap::new(),
            settings_speeds: BTreeMap::new(),
            snapshot: None,
            remember_position: true,
            global_speed: 1.0,
        }
    }
}

fn acceptable_position(position: f64, duration: f64) -> bool {
    position.is_finite()
        && position > NEAR_START_SECS
        && (duration <= 0.0 || position < duration - NEAR_END_SECS)
}

fn valid_speed(speed: f32) -> Option<f32> {
    speed.is_finite().then(|| speed.clamp(MIN_SPEED, MAX_SPEED))
}

/// Resolve a start position and speed, preferring DB over Settings over the
/// session snapshot. A near-start or near-end position is treated as absent,
/// so the next source is consulted. `known_duration <= 0` means unknown, in
/// which case only the near-start check applies.
pub fn resolve_resume(
    item: &QueueItem,
    sources: &ResumeSources,
    known_duration: f64,
) -> ResumeDecision {
    let key = item.safe_key();
    let db = sources.watch_state.as_ref();
    let db_duration = db
        .and_then(|state| state.duration_seconds.filter(|d| *d > 0.0))
        .unwrap_or(0.0);
    let duration = if db_duration > 0.0 {
        db_duration
    } else {
        known_duration
    };

    let mut position = None;
    let mut source = ResumeKind::Fresh;
    if let Some(state) = db {
        if !state.completed && acceptable_position(state.position_seconds, duration) {
            position = Some(state.position_seconds);
            source = ResumeKind::Db;
        }
    }
    if position.is_none() && sources.remember_position {
        if let Some(&saved) = sources.settings_positions.get(&key) {
            if acceptable_position(saved, duration) {
                position = Some(saved);
                source = ResumeKind::Settings;
            }
        }
    }
    if position.is_none() {
        let snapshot_matches = sources.snapshot.as_ref().and_then(|snapshot| {
            snapshot
                .items
                .get(snapshot.current_index)
                .map(|item| QueueItem::from_location(item.to_string_lossy()).safe_key())
        });
        if snapshot_matches.as_deref() == Some(key.as_str()) {
            if let Some(snapshot) = &sources.snapshot {
                if acceptable_position(snapshot.position, duration) {
                    position = Some(snapshot.position);
                    source = ResumeKind::Snapshot;
                }
            }
        }
    }

    let speed = db
        .and_then(|state| valid_speed(state.playback_speed as f32))
        .or_else(|| {
            sources
                .settings_speeds
                .get(&key)
                .copied()
                .and_then(valid_speed)
        })
        .or_else(|| {
            sources
                .snapshot
                .as_ref()
                .and_then(|snapshot| valid_speed(snapshot.speed))
        })
        .unwrap_or(sources.global_speed)
        .clamp(MIN_SPEED, MAX_SPEED);

    ResumeDecision {
        position: position.unwrap_or(0.0),
        speed,
        source,
    }
}

/// The full in-memory session. `now` is always caller-supplied unix seconds:
/// this module never reads the clock.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackSession {
    pub queue: Vec<QueueItem>,
    pub current_index: usize,
    pub position: f64,
    /// Seconds; `<= 0` means unknown.
    pub duration: f64,
    pub speed: f32,
    pub repeat: RepeatMode,
    pub shuffle: bool,
    pub shuffle_seed: u64,
    /// Visited indices, oldest first.
    pub history_back: Vec<usize>,
    /// Indices available for redo; last is next.
    pub history_forward: Vec<usize>,
    pub last_updated: i64,
    /// Last successful watch-state save, and the position it carried.
    pub last_saved_at: i64,
    pub last_saved_position: f64,
}

impl PlaybackSession {
    pub fn new(queue: Vec<QueueItem>, current_index: usize, speed: f32, now: i64) -> Self {
        let len = queue.len();
        Self {
            queue,
            current_index: current_index.min(len.saturating_sub(1)),
            position: 0.0,
            duration: 0.0,
            speed: speed.clamp(MIN_SPEED, MAX_SPEED),
            repeat: RepeatMode::Off,
            shuffle: false,
            shuffle_seed: 0,
            history_back: Vec::new(),
            history_forward: Vec::new(),
            last_updated: now,
            last_saved_at: 0,
            last_saved_position: 0.0,
        }
    }

    pub fn current(&self) -> Option<&QueueItem> {
        self.queue.get(self.current_index)
    }

    pub fn set_position(&mut self, position: f64, duration: f64, now: i64) {
        self.duration = if duration.is_finite() && duration > 0.0 {
            duration
        } else {
            0.0
        };
        let mut position = if position.is_finite() {
            position.max(0.0)
        } else {
            0.0
        };
        if self.duration > 0.0 {
            position = position.min(self.duration);
        }
        self.position = position;
        self.last_updated = now;
    }

    pub fn set_speed(&mut self, speed: f32, now: i64) {
        if let Some(speed) = valid_speed(speed) {
            self.speed = speed;
            self.last_updated = now;
        }
    }

    pub fn set_repeat(&mut self, repeat: RepeatMode, now: i64) {
        self.repeat = repeat;
        self.last_updated = now;
    }

    pub fn set_shuffle(&mut self, shuffle: bool, seed: u64, now: i64) {
        self.shuffle = shuffle;
        self.shuffle_seed = seed;
        self.last_updated = now;
    }

    /// Playback order: identity unless shuffle, then a seeded Fisher-Yates.
    pub fn order(&self) -> Vec<usize> {
        let len = self.queue.len();
        let mut order: Vec<usize> = (0..len).collect();
        if self.shuffle && len > 1 {
            let mut state = self.shuffle_seed;
            for i in (1..len).rev() {
                state = state.wrapping_mul(LCG_MUL).wrapping_add(LCG_ADD);
                let j = (state >> 33) as usize % (i + 1);
                order.swap(i, j);
            }
        }
        order
    }

    pub fn next_index(&self) -> Option<usize> {
        let order = self.order();
        let first = order.first().copied()?;
        if self.repeat == RepeatMode::One {
            return Some(self.current_index);
        }
        let Some(pos) = order.iter().position(|&index| index == self.current_index) else {
            return Some(first);
        };
        if let Some(&next) = order.get(pos + 1) {
            return Some(next);
        }
        (self.repeat == RepeatMode::All).then_some(first)
    }

    pub fn prev_index(&self) -> Option<usize> {
        let order = self.order();
        let last = order.last().copied()?;
        if self.repeat == RepeatMode::One {
            return Some(self.current_index);
        }
        let Some(pos) = order.iter().position(|&index| index == self.current_index) else {
            return Some(last);
        };
        if pos > 0 {
            return order.get(pos - 1).copied();
        }
        (self.repeat == RepeatMode::All).then_some(last)
    }

    /// Move to an explicit index. Out-of-range and no-op moves are rejected.
    pub fn navigate(&mut self, index: usize, now: i64) -> bool {
        if index >= self.queue.len() || index == self.current_index {
            return false;
        }
        push_unique(&mut self.history_back, self.current_index);
        self.history_forward.clear();
        self.current_index = index;
        self.reset_position();
        self.last_updated = now;
        true
    }

    pub fn go_back(&mut self, now: i64) -> bool {
        let Some(previous) = self.history_back.pop() else {
            return false;
        };
        push_unique(&mut self.history_forward, self.current_index);
        self.current_index = previous;
        self.reset_position();
        self.last_updated = now;
        true
    }

    pub fn go_forward(&mut self, now: i64) -> bool {
        let Some(next) = self.history_forward.pop() else {
            return false;
        };
        push_unique(&mut self.history_back, self.current_index);
        self.current_index = next;
        self.reset_position();
        self.last_updated = now;
        true
    }

    /// Natural advance, honouring repeat mode and shuffle order.
    pub fn next(&mut self, now: i64) -> bool {
        let Some(index) = self.next_index() else {
            return false;
        };
        if index == self.current_index {
            // Repeat One restarts in place; it is not a navigation event.
            self.reset_position();
            self.last_updated = now;
            return true;
        }
        self.navigate(index, now)
    }

    pub fn prev(&mut self, now: i64) -> bool {
        let Some(index) = self.prev_index() else {
            return false;
        };
        if index == self.current_index {
            self.reset_position();
            self.last_updated = now;
            return true;
        }
        self.navigate(index, now)
    }

    fn reset_position(&mut self) {
        self.position = 0.0;
        self.duration = 0.0;
    }

    fn clamped_position(&self) -> f64 {
        let mut position = if self.position.is_finite() {
            self.position.max(0.0)
        } else {
            0.0
        };
        if self.duration > 0.0 {
            position = position.min(self.duration);
        }
        // Late/out-of-order ticks must not regress saved progress.
        position = position.max(self.last_saved_position.max(0.0));
        if self.duration > 0.0 {
            position = position.min(self.duration);
        }
        position
    }

    /// Periodic saves are throttled; pause/stop/close/finish are immediate.
    pub fn should_save(now: i64, last_saved_at: i64, reason: SaveReason) -> bool {
        match reason {
            SaveReason::Tick => {
                last_saved_at <= 0 || now.saturating_sub(last_saved_at) >= WATCH_THROTTLE_SECS
            }
            SaveReason::Pause | SaveReason::Stop | SaveReason::Close | SaveReason::Finish => true,
        }
    }

    /// Watch state to persist. Position is clamped to `[0, duration]` and is
    /// never lower than the last saved value. Returns `None` with no current item.
    pub fn watch_state(&self, now: i64) -> Option<WatchState> {
        self.current()?;
        let speed = valid_speed(self.speed).unwrap_or(1.0);
        Some(WatchState {
            position_seconds: self.clamped_position(),
            duration_seconds: (self.duration > 0.0).then_some(self.duration),
            playback_speed: speed as f64,
            completed: false,
            last_played_at: now.max(0),
        })
    }

    /// Watch state written at end of playback: marked completed and moved to
    /// the end so no resume point survives.
    pub fn finished_watch_state(&self, now: i64) -> Option<WatchState> {
        let mut state = self.watch_state(now)?;
        state.completed = true;
        state.position_seconds = if self.duration > 0.0 {
            self.duration
        } else {
            state.position_seconds
        };
        Some(state)
    }

    /// Commit the effect of a successful save.
    pub fn mark_saved(&mut self, now: i64) {
        self.last_saved_position = self.last_saved_position.max(self.clamped_position());
        self.last_saved_at = now;
        self.last_updated = now;
    }

    /// Drop the saved resume point for the current item (e.g. at finish).
    pub fn clear_resume_for_current(&self, positions: &mut BTreeMap<String, f64>) {
        if let Some(item) = self.current() {
            positions.remove(&item.safe_key());
        }
    }

    pub fn resolve_resume(&self, sources: &ResumeSources, known_duration: f64) -> ResumeDecision {
        self.current()
            .map(|item| resolve_resume(item, sources, known_duration))
            .unwrap_or(ResumeDecision {
                position: 0.0,
                speed: sources.global_speed.clamp(MIN_SPEED, MAX_SPEED),
                source: ResumeKind::Fresh,
            })
    }

    /// Export to a playlist_io queue snapshot. Network locations are replaced
    /// by their safe keys. Repeat/shuffle and history are not part of that schema.
    pub fn to_queue_snapshot(&self) -> QueueSnapshot {
        QueueSnapshot::new(
            self.queue
                .iter()
                .map(|item| PathBuf::from(item.safe_key()))
                .collect(),
            self.current_index,
            self.position.max(0.0),
            self.speed,
        )
    }

    pub fn from_queue_snapshot(snapshot: &QueueSnapshot, now: i64) -> Self {
        let queue: Vec<_> = snapshot
            .items
            .iter()
            .map(|item| QueueItem::from_location(item.to_string_lossy()))
            .collect();
        let index = snapshot.current_index.min(queue.len().saturating_sub(1));
        let mut session = Self::new(queue, index, snapshot.speed, now);
        session.position = snapshot.position.max(0.0);
        session
    }

    /// Export into existing Settings fields without changing their schema.
    /// Only the current item's resume entries are touched; other entries remain.
    pub fn apply_to_settings(&self, settings: &mut Settings) {
        settings.speed = self.speed;
        settings.last_playlist = self.queue.iter().map(QueueItem::safe_key).collect();
        settings.last_playlist_index = self
            .current_index
            .min(settings.last_playlist.len().saturating_sub(1));
        if let Some(item) = self.current() {
            let key = item.safe_key();
            if acceptable_position(self.position, self.duration) {
                settings.resume_positions.insert(key.clone(), self.position);
            } else {
                settings.resume_positions.remove(&key);
            }
            settings.resume_speeds.insert(key, self.speed);
        }
    }

    /// Restore from existing Settings fields. Duration is unknown here; callers
    /// with a probed duration should run [`resolve_resume`] again for a sharper
    /// near-end decision.
    pub fn from_settings(settings: &Settings, now: i64) -> Self {
        let queue: Vec<_> = settings
            .last_playlist
            .iter()
            .map(|item| QueueItem::from_location(item.clone()))
            .collect();
        let index = settings
            .last_playlist_index
            .min(queue.len().saturating_sub(1));
        let mut session = Self::new(queue, index, settings.speed, now);
        let sources = ResumeSources {
            watch_state: None,
            settings_positions: settings.resume_positions.clone(),
            settings_speeds: settings.resume_speeds.clone(),
            snapshot: None,
            remember_position: settings.remember_position,
            global_speed: settings.speed,
        };
        let decision = session.resolve_resume(&sources, 0.0);
        session.position = decision.position;
        session.speed = decision.speed;
        session
    }
}

fn push_unique(stack: &mut Vec<usize>, index: usize) {
    if stack.last() != Some(&index) {
        stack.push(index);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn session(items: &[&str]) -> PlaybackSession {
        PlaybackSession::new(
            items.iter().map(|s| QueueItem::from_location(*s)).collect(),
            0,
            1.0,
            1000,
        )
    }

    fn watch(position: f64, duration: Option<f64>, speed: f64, completed: bool) -> WatchState {
        WatchState {
            position_seconds: position,
            duration_seconds: duration,
            playback_speed: speed,
            completed,
            last_played_at: 1000,
        }
    }

    #[test]
    fn resume_precedence_is_db_then_settings_then_snapshot() {
        let item = QueueItem::from_location("C:\\videos\\a.mkv");
        let key = item.safe_key();
        let positions = BTreeMap::from([(key.clone(), 60.0)]);
        let speeds = BTreeMap::from([(key.clone(), 1.5)]);
        let snapshot = QueueSnapshot::new(vec![PathBuf::from(&key)], 0, 90.0, 2.0);
        let sources = ResumeSources {
            watch_state: Some(watch(30.0, Some(100.0), 1.25, false)),
            settings_positions: positions.clone(),
            settings_speeds: speeds.clone(),
            snapshot: Some(snapshot.clone()),
            remember_position: true,
            global_speed: 1.0,
        };

        let decision = resolve_resume(&item, &sources, 0.0);
        assert_eq!(decision.source, ResumeKind::Db);
        assert_eq!(decision.position, 30.0);
        assert_eq!(decision.speed, 1.25);

        let without_db = ResumeSources {
            watch_state: None,
            ..sources.clone()
        };
        let decision = resolve_resume(&item, &without_db, 0.0);
        assert_eq!(decision.source, ResumeKind::Settings);
        assert_eq!(decision.position, 60.0);
        assert_eq!(decision.speed, 1.5);

        let without_settings = ResumeSources {
            settings_positions: BTreeMap::new(),
            settings_speeds: BTreeMap::new(),
            ..without_db
        };
        let decision = resolve_resume(&item, &without_settings, 0.0);
        assert_eq!(decision.source, ResumeKind::Snapshot);
        assert_eq!(decision.position, 90.0);
        assert_eq!(decision.speed, 2.0);

        let empty = ResumeSources {
            snapshot: None,
            ..without_settings
        };
        let decision = resolve_resume(&item, &empty, 0.0);
        assert_eq!(decision.source, ResumeKind::Fresh);
        assert_eq!(decision.position, 0.0);
        assert_eq!(decision.speed, 1.0);
    }

    #[test]
    fn resume_thresholds_and_unknown_duration() {
        let item = QueueItem::from_location("a.mp4");
        let sources = |position: f64| ResumeSources {
            settings_positions: BTreeMap::from([(item.safe_key(), position)]),
            ..ResumeSources::default()
        };

        assert_eq!(
            resolve_resume(&item, &sources(NEAR_START_SECS), 0.0).source,
            ResumeKind::Fresh
        );
        assert_eq!(resolve_resume(&item, &sources(5.01), 0.0).position, 5.01);
        assert_eq!(
            resolve_resume(&item, &sources(95.0), 100.0).source,
            ResumeKind::Fresh
        );
        assert_eq!(resolve_resume(&item, &sources(94.9), 100.0).position, 94.9);
        // Unknown duration (zero or negative) keeps the position.
        assert_eq!(
            resolve_resume(&item, &sources(10_000.0), -1.0).position,
            10_000.0
        );
        // A completed DB entry never resumes.
        let completed = ResumeSources {
            watch_state: Some(watch(50.0, Some(100.0), 1.0, true)),
            ..ResumeSources::default()
        };
        assert_eq!(
            resolve_resume(&item, &completed, 100.0).source,
            ResumeKind::Fresh
        );
    }

    #[test]
    fn network_items_never_persist_secret_urls() {
        let url = "https://user:hunter2@secret.example.com/video?token=abc123#frag";
        let item = QueueItem::from_location(url);
        assert!(matches!(item, QueueItem::Net(_)));
        let key = item.safe_key();
        assert!(!key.contains("hunter2"));
        assert!(!key.contains("token"));
        assert!(!key.contains("secret.example.com"));

        let session = PlaybackSession::new(vec![item], 0, 1.0, 1000);
        let snapshot = session.to_queue_snapshot();
        assert_eq!(snapshot.items, vec![PathBuf::from(&key)]);
        assert!(!format!("{snapshot:?}").contains("hunter2"));

        let mut settings = Settings::default();
        session.apply_to_settings(&mut settings);
        let dumped = serde_json::to_string(&settings).unwrap();
        assert!(!dumped.contains("hunter2"));
        assert!(!dumped.contains("token=abc123"));

        let magnet = QueueItem::from_location("magnet:?xt=urn:btih:secret&dn=private");
        assert!(!magnet.safe_key().contains("secret"));
        assert_eq!(
            QueueItem::from_location(magnet.safe_key()).safe_key(),
            magnet.safe_key()
        );
    }

    #[test]
    fn repeat_modes_and_seeded_shuffle_are_deterministic() {
        let mut repeat_session = session(&["a.mp4", "b.mp4", "c.mp4"]);
        assert_eq!(repeat_session.next_index(), Some(1));
        repeat_session.current_index = 2;
        assert_eq!(repeat_session.next_index(), None);
        repeat_session.set_repeat(RepeatMode::All, 1001);
        assert_eq!(repeat_session.next_index(), Some(0));
        assert_eq!(repeat_session.prev_index(), Some(1));
        repeat_session.set_repeat(RepeatMode::One, 1002);
        assert_eq!(repeat_session.next_index(), Some(2));
        assert_eq!(repeat_session.prev_index(), Some(2));
        assert!(repeat_session.next(1003));
        assert_eq!(repeat_session.current_index, 2);
        assert_eq!(repeat_session.position, 0.0);

        let first = session(&["a", "b", "c", "d"]);
        let mut a = first.clone();
        a.set_shuffle(true, 42, 1000);
        let mut b = first.clone();
        b.set_shuffle(true, 42, 1000);
        let mut c = first.clone();
        c.set_shuffle(true, 7, 1000);
        assert_eq!(a.order(), b.order());
        assert_ne!(a.order(), c.order());
        assert_eq!(a.order().len(), 4);
        let mut sorted = a.order();
        sorted.sort_unstable();
        assert_eq!(sorted, vec![0, 1, 2, 3]);
        // Shuffle also steers natural advance: next is the item after the
        // current one's position in the shuffled order.
        let order = a.order();
        let pos = order
            .iter()
            .position(|&index| index == a.current_index)
            .unwrap();
        let expected = order[pos + 1];
        let mut advance = a.clone();
        assert!(advance.next(1001));
        assert_eq!(advance.current_index, expected);
    }

    #[test]
    fn history_back_forward_bounds_and_dedupe() {
        let mut session = session(&["a", "b", "c"]);
        assert!(!session.go_back(1001));
        assert!(!session.go_forward(1001));
        assert!(session.navigate(1, 1002));
        assert!(session.navigate(2, 1003));
        assert_eq!(session.history_back, vec![0, 1]);
        assert!(!session.navigate(2, 1004));
        assert_eq!(session.history_back, vec![0, 1]);
        assert!(session.go_back(1005));
        assert_eq!(session.current_index, 1);
        assert!(session.go_back(1006));
        assert_eq!(session.current_index, 0);
        assert!(!session.go_back(1007));
        assert!(session.go_forward(1008));
        assert_eq!(session.current_index, 1);
        assert!(session.go_forward(1009));
        assert_eq!(session.current_index, 2);
        assert!(!session.go_forward(1010));
        assert!(session.navigate(0, 1011));
        assert!(session.history_forward.is_empty());
    }

    #[test]
    fn watch_state_throttles_and_clamps_monotonically() {
        assert!(PlaybackSession::should_save(1000, 0, SaveReason::Tick));
        assert!(!PlaybackSession::should_save(1005, 1000, SaveReason::Tick));
        assert!(PlaybackSession::should_save(1010, 1000, SaveReason::Tick));
        for reason in [
            SaveReason::Pause,
            SaveReason::Stop,
            SaveReason::Close,
            SaveReason::Finish,
        ] {
            assert!(PlaybackSession::should_save(1001, 1000, reason));
        }

        let mut session = session(&["a.mp4"]);
        session.set_position(40.0, 100.0, 1000);
        session.last_saved_position = 50.0;
        let state = session.watch_state(1005).unwrap();
        assert_eq!(state.position_seconds, 50.0);
        assert_eq!(state.duration_seconds, Some(100.0));
        assert_eq!(state.playback_speed, 1.0);
        assert_eq!(state.last_played_at, 1005);
        assert!(!state.completed);

        session.set_position(80.0, 100.0, 1006);
        assert_eq!(session.watch_state(1006).unwrap().position_seconds, 80.0);
        session.mark_saved(1006);
        assert_eq!(session.last_saved_position, 80.0);
        assert_eq!(session.last_saved_at, 1006);
        session.set_position(10.0, 100.0, 1007);
        assert_eq!(session.watch_state(1007).unwrap().position_seconds, 80.0);
        session.set_position(500.0, 100.0, 1008);
        assert_eq!(session.watch_state(1008).unwrap().position_seconds, 100.0);
    }

    #[test]
    fn finish_marks_completed_and_clears_resume() {
        let session = session(&["a.mp4"]);
        let mut with_position = session.clone();
        with_position.set_position(99.0, 100.0, 1000);
        let finished = with_position.finished_watch_state(1001).unwrap();
        assert!(finished.completed);
        assert_eq!(finished.position_seconds, 100.0);

        let key = session.current().unwrap().safe_key();
        let mut positions = BTreeMap::from([(key, 99.0)]);
        with_position.clear_resume_for_current(&mut positions);
        assert!(positions.is_empty());

        let sources = ResumeSources {
            watch_state: Some(finished),
            remember_position: true,
            ..ResumeSources::default()
        };
        assert_eq!(
            with_position.resolve_resume(&sources, 100.0).source,
            ResumeKind::Fresh
        );
    }

    #[test]
    fn snapshot_and_settings_roundtrip() {
        let mut session = session(&["a.mp4", "https://u:p@host/v?token=x"]);
        session.navigate(1, 1000);
        session.set_position(42.0, 120.0, 1001);
        session.set_speed(1.75, 1002);
        session.set_repeat(RepeatMode::All, 1003);
        session.set_shuffle(true, 99, 1004);

        let snapshot = session.to_queue_snapshot();
        let restored = PlaybackSession::from_queue_snapshot(&snapshot, 2000);
        let keys: Vec<_> = session.queue.iter().map(QueueItem::safe_key).collect();
        let restored_keys: Vec<_> = restored.queue.iter().map(QueueItem::safe_key).collect();
        assert_eq!(restored_keys, keys);
        assert_eq!(restored.current_index, 1);
        assert_eq!(restored.position, 42.0);
        assert_eq!(restored.speed, 1.75);

        let mut settings = Settings::default();
        session.apply_to_settings(&mut settings);
        let from_settings = PlaybackSession::from_settings(&settings, 3000);
        assert_eq!(from_settings.current_index, 1);
        assert_eq!(from_settings.speed, 1.75);
        assert_eq!(from_settings.position, 42.0);
    }

    #[test]
    fn invalid_indices_are_safe() {
        let mut invalid = session(&["a.mp4"]);
        invalid.current_index = usize::MAX;
        assert_eq!(invalid.current(), None);
        assert_eq!(invalid.next_index(), Some(0));
        assert_eq!(invalid.prev_index(), Some(0));
        assert!(!invalid.navigate(5, 1001));
        assert_eq!(
            invalid
                .resolve_resume(&ResumeSources::default(), 0.0)
                .source,
            ResumeKind::Fresh
        );

        let empty = session(&[]);
        assert_eq!(empty.current(), None);
        assert_eq!(empty.next_index(), None);
        assert_eq!(empty.watch_state(1000), None);

        let snapshot = QueueSnapshot::new(vec![PathBuf::from("a.mp4")], usize::MAX, 1.0, 1.0);
        let restored = PlaybackSession::from_queue_snapshot(&snapshot, 1000);
        assert_eq!(restored.current_index, 0);
    }
}
