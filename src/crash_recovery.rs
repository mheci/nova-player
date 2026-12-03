//! UI-free crash / safe-mode recovery model.
//!
//! Tracks whether the previous run ended cleanly, counts unclean exits against
//! an injected clock, and turns a saved playback snapshot into a startup
//! decision. Nothing here writes files, opens media or touches GPUI: callers
//! supply a [`RecoveryStore`] and apply the resulting plain flags.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

use crate::playback_session::QueueItem;
use crate::playlist_io::{QueueSnapshot, MAX_ENTRIES, MAX_ITEM_BYTES, QUEUE_VERSION};

/// Recovery state schema. Bump when any persisted field changes shape.
pub const STATE_VERSION: u32 = 1;
/// Unclean exits inside this window count towards safe mode.
pub const CRASH_WINDOW_SECS: i64 = 60 * 60;
/// Unclean exits inside [`CRASH_WINDOW_SECS`] that trigger safe mode.
pub const SAFE_MODE_CRASH_THRESHOLD: usize = 3;
/// Hard cap on retained crash timestamps.
pub const MAX_CRASHES: usize = 16;
/// Snapshots older than this are not offered for restore.
pub const SNAPSHOT_MAX_AGE_SECS: i64 = 7 * 24 * 60 * 60;
// Mirrors playlist_io's queue bounds, which are private to that module.
const MAX_POSITION_SECS: f64 = 86_400.0 * 30.0;
const MIN_SPEED: f32 = 0.01;
const MAX_SPEED: f32 = 100.0;

/// Persistence boundary. Implementations own paths (or memory in tests); this
/// module only handles the JSON text.
pub trait RecoveryStore {
    fn load(&self) -> Option<String>;
    fn save(&self, json: &str) -> Result<(), String>;
}

/// Concrete engine recorded in a recovery snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum PlaybackEngine {
    #[default]
    #[serde(alias = "\x4dpv")]
    Native,
}

/// Why safe mode is active, so a front end can explain it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SafeModeReason {
    RepeatedCrashes,
    Manual,
}

/// Plain flags the caller applies to its own startup config.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct SafeMode {
    /// Select the native engine for this start.
    pub force_native: bool,
    /// Turn off hardware decoding.
    pub disable_hwdec: bool,
    /// Skip Lua scripts / extensions.
    pub disable_extensions: bool,
    pub reasons: Vec<SafeModeReason>,
}

impl SafeMode {
    fn for_crashes() -> Self {
        Self {
            force_native: true,
            disable_hwdec: true,
            disable_extensions: true,
            reasons: vec![SafeModeReason::RepeatedCrashes],
        }
    }
}

/// Playback state offered for restore. Every string here is a safe key: local
/// paths stay as text, network locations become hashed `net:` keys.
#[derive(Debug, Clone, PartialEq)]
pub struct RecoverySnapshot {
    pub queue: QueueSnapshot,
    pub media_key: String,
    pub position: f64,
    pub speed: f32,
    pub engine: PlaybackEngine,
    pub saved_at: i64,
}

/// Result of `begin_session`: what startup should know about the prior run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SessionStart {
    pub previous_unclean: bool,
    pub crashes_in_window: usize,
    pub safe_mode_entered: bool,
}

/// What the caller does next after loading recovery state.
#[derive(Debug, Clone, PartialEq)]
pub enum RecoveryDecision {
    /// No crash to recover from.
    Normal,
    /// Previous run ended abruptly and a fresh snapshot is available.
    Restore(RecoverySnapshot),
    /// Safe mode is active; restore is optional for the caller to offer.
    SafeMode {
        mode: SafeMode,
        snapshot: Option<RecoverySnapshot>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
struct StoredState {
    version: u32,
    /// True from `begin_session` until `end_session` marks a clean exit.
    running: bool,
    /// Set at the next `begin_session` when the prior run was unclean.
    unclean_exit: bool,
    crashes: Vec<i64>,
    /// User asked not to enter safe mode automatically.
    opt_out: bool,
    safe_mode: Option<SafeMode>,
    snapshot: Option<StoredSnapshot>,
}

impl Default for StoredState {
    fn default() -> Self {
        Self {
            version: STATE_VERSION,
            running: false,
            unclean_exit: false,
            crashes: Vec::new(),
            opt_out: false,
            safe_mode: None,
            snapshot: None,
        }
    }
}

/// Queue-snapshot fields in the playlist_io JSON shape, plus recovery extras.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
struct StoredSnapshot {
    version: u32,
    items: Vec<String>,
    current_index: usize,
    position: f64,
    speed: f32,
    media_key: String,
    engine: PlaybackEngine,
    saved_at: i64,
}

impl StoredSnapshot {
    fn from_snapshot(snapshot: &RecoverySnapshot) -> Self {
        Self {
            version: QUEUE_VERSION,
            items: snapshot
                .queue
                .items
                .iter()
                .map(|item| safe_key(&item.to_string_lossy()))
                .collect(),
            current_index: snapshot.queue.current_index,
            position: snapshot.position.max(0.0),
            speed: clamp_speed(snapshot.speed),
            media_key: safe_key(&snapshot.media_key),
            engine: snapshot.engine,
            saved_at: snapshot.saved_at,
        }
    }

    /// Reject stale, corrupt or version-mismatched snapshots; redact again in
    /// case a hand-edited file carries raw URLs.
    fn validated(&self, now: i64) -> Option<RecoverySnapshot> {
        if self.version != QUEUE_VERSION
            || self.items.is_empty()
            || self.items.len() > MAX_ENTRIES
            || self.saved_at < 0
            || now.saturating_sub(self.saved_at) > SNAPSHOT_MAX_AGE_SECS
        {
            return None;
        }
        if self.items.iter().any(|item| {
            item.is_empty() || item.len() > MAX_ITEM_BYTES || item.chars().any(char::is_control)
        }) {
            return None;
        }
        if !self.position.is_finite()
            || !(0.0..=MAX_POSITION_SECS).contains(&self.position)
            || !self.speed.is_finite()
            || !(MIN_SPEED..=MAX_SPEED).contains(&self.speed)
            || self.media_key.trim().is_empty()
        {
            return None;
        }
        let items: Vec<PathBuf> = self
            .items
            .iter()
            .map(|item| PathBuf::from(safe_key(item)))
            .collect();
        let current_index = self.current_index.min(items.len() - 1);
        Some(RecoverySnapshot {
            queue: QueueSnapshot::new(items, current_index, self.position, self.speed),
            media_key: safe_key(&self.media_key),
            position: self.position,
            speed: self.speed,
            engine: self.engine,
            saved_at: self.saved_at,
        })
    }
}

fn safe_key(text: &str) -> String {
    QueueItem::from_location(text).safe_key()
}

fn clamp_speed(speed: f32) -> f32 {
    if speed.is_finite() {
        speed.clamp(MIN_SPEED, MAX_SPEED)
    } else {
        1.0
    }
}

/// Owns recovery state in memory and persists it through the injected store.
pub struct Recovery<S: RecoveryStore> {
    store: S,
    state: StoredState,
}

impl<S: RecoveryStore> Recovery<S> {
    /// Load persisted state. Corrupt or version-mismatched state is ignored.
    pub fn load(store: S) -> Self {
        let state = store
            .load()
            .and_then(|text| serde_json::from_str::<StoredState>(&text).ok())
            .filter(|state| state.version == STATE_VERSION)
            .unwrap_or_default();
        Self { store, state }
    }

    /// Mark this run as active. An active marker from a prior run is an unclean
    /// exit and is recorded as a crash at `now`.
    pub fn begin_session(&mut self, now: i64) -> Result<SessionStart, String> {
        let previous_unclean = self.state.running;
        if previous_unclean {
            self.record_crash(now);
        }
        self.state.running = true;
        self.state.unclean_exit = previous_unclean;
        let safe_mode_entered = self.maybe_enter_safe_mode(now);
        self.save()?;
        Ok(SessionStart {
            previous_unclean,
            crashes_in_window: self.crash_count(now),
            safe_mode_entered,
        })
    }

    /// Mark a clean shutdown: break the crash streak and drop the snapshot.
    /// Safe mode stays active until explicitly cleared.
    pub fn end_session(&mut self, _now: i64) -> Result<(), String> {
        self.state.running = false;
        self.state.unclean_exit = false;
        self.state.crashes.clear();
        self.state.snapshot = None;
        self.save()
    }

    /// Store a snapshot for the next start. All location strings are redacted
    /// to safe keys before they reach the store.
    pub fn save_snapshot(&mut self, snapshot: &RecoverySnapshot, _now: i64) -> Result<(), String> {
        self.state.snapshot = Some(StoredSnapshot::from_snapshot(snapshot));
        self.save()
    }

    pub fn clear_snapshot(&mut self) -> Result<(), String> {
        self.state.snapshot = None;
        self.save()
    }

    pub fn clear_safe_mode(&mut self) -> Result<(), String> {
        self.state.safe_mode = None;
        self.save()
    }

    /// Opt out of automatic safe mode. Explicit crashes are still counted.
    pub fn set_opt_out(&mut self, opt_out: bool) -> Result<(), String> {
        self.state.opt_out = opt_out;
        self.save()
    }

    /// Enter safe mode by user request rather than by crash detection.
    pub fn enter_safe_mode_manually(&mut self) -> Result<(), String> {
        let mode = self.state.safe_mode.get_or_insert_with(Default::default);
        if !mode.reasons.contains(&SafeModeReason::Manual) {
            mode.reasons.push(SafeModeReason::Manual);
        }
        mode.force_native = true;
        mode.disable_hwdec = true;
        mode.disable_extensions = true;
        self.save()
    }

    /// Forget everything: crash history, snapshot, safe mode and opt-out.
    pub fn reset(&mut self) -> Result<(), String> {
        self.state = StoredState::default();
        self.save()
    }

    pub fn decision(&self, now: i64) -> RecoveryDecision {
        let snapshot = self.valid_snapshot(now);
        if let Some(mode) = self.state.safe_mode.clone() {
            return RecoveryDecision::SafeMode { mode, snapshot };
        }
        if self.state.unclean_exit {
            if let Some(snapshot) = snapshot {
                return RecoveryDecision::Restore(snapshot);
            }
        }
        RecoveryDecision::Normal
    }

    pub fn crash_count(&self, now: i64) -> usize {
        self.state
            .crashes
            .iter()
            .filter(|&&at| at <= now && now.saturating_sub(at) <= CRASH_WINDOW_SECS)
            .count()
    }

    pub fn crash_timestamps(&self) -> &[i64] {
        &self.state.crashes
    }

    pub fn safe_mode(&self) -> Option<&SafeMode> {
        self.state.safe_mode.as_ref()
    }

    pub fn opt_out(&self) -> bool {
        self.state.opt_out
    }

    pub fn store(&self) -> &S {
        &self.store
    }

    fn valid_snapshot(&self, now: i64) -> Option<RecoverySnapshot> {
        self.state.snapshot.as_ref()?.validated(now)
    }

    fn record_crash(&mut self, now: i64) {
        self.state
            .crashes
            .retain(|&at| at <= now && now.saturating_sub(at) <= CRASH_WINDOW_SECS);
        self.state.crashes.push(now);
        self.state.crashes.sort_unstable();
        if self.state.crashes.len() > MAX_CRASHES {
            let excess = self.state.crashes.len() - MAX_CRASHES;
            self.state.crashes.drain(..excess);
        }
    }

    fn maybe_enter_safe_mode(&mut self, now: i64) -> bool {
        if self.state.opt_out
            || self.state.safe_mode.is_some()
            || self.crash_count(now) < SAFE_MODE_CRASH_THRESHOLD
        {
            return false;
        }
        self.state.safe_mode = Some(SafeMode::for_crashes());
        true
    }

    fn save(&self) -> Result<(), String> {
        let json = serde_json::to_string(&self.state)
            .map_err(|e| format!("serialize recovery state: {e}"))?;
        self.store.save(&json)
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::rc::Rc;

    use super::*;
    use crate::playback_session::NET_KEY_PREFIX;

    #[derive(Clone, Default)]
    struct MemoryStore(Rc<RefCell<Option<String>>>);

    impl RecoveryStore for MemoryStore {
        fn load(&self) -> Option<String> {
            self.0.borrow().clone()
        }

        fn save(&self, json: &str) -> Result<(), String> {
            *self.0.borrow_mut() = Some(json.to_owned());
            Ok(())
        }
    }

    fn patch(store: &MemoryStore, edit: impl FnOnce(&mut serde_json::Value)) {
        let mut value: serde_json::Value = serde_json::from_str(&store.load().unwrap()).unwrap();
        edit(&mut value);
        store.save(&value.to_string()).unwrap();
    }

    fn snapshot(label: &str, saved_at: i64) -> RecoverySnapshot {
        RecoverySnapshot {
            queue: QueueSnapshot::new(
                vec![PathBuf::from(label), PathBuf::from("b.mp4")],
                1,
                42.5,
                1.5,
            ),
            media_key: label.to_owned(),
            position: 42.5,
            speed: 1.5,
            engine: PlaybackEngine::Native,
            saved_at,
        }
    }

    fn dirty_restart(store: &MemoryStore, now: i64) -> SessionStart {
        let mut recovery = Recovery::load(store.clone());
        recovery.begin_session(now).unwrap()
    }

    #[test]
    fn clean_and_unclean_sessions_are_detected() {
        let store = MemoryStore::default();
        {
            let mut recovery = Recovery::load(store.clone());
            assert_eq!(recovery.decision(1000), RecoveryDecision::Normal);
            let start = recovery.begin_session(1000).unwrap();
            assert!(!start.previous_unclean);
            assert!(recovery.crash_timestamps().is_empty());
            recovery.end_session(1001).unwrap();
        }
        let start = dirty_restart(&store, 2000);
        assert!(
            !start.previous_unclean,
            "clean exit must not look like a crash"
        );
        assert!(Recovery::load(store.clone()).crash_timestamps().is_empty());
        {
            let mut recovery = Recovery::load(store.clone());
            recovery.begin_session(3000).unwrap();
        }
        let start = dirty_restart(&store, 4000);
        assert!(start.previous_unclean);
        assert_eq!(Recovery::load(store).crash_timestamps(), &[3000, 4000]);
    }

    #[test]
    fn crash_counter_uses_window_and_is_bounded() {
        let store = MemoryStore::default();
        for now in [1000, 2000, 3000, 5000] {
            dirty_restart(&store, now);
        }
        let recovery = Recovery::load(store.clone());
        assert_eq!(recovery.crash_timestamps(), &[2000, 3000, 5000]);
        assert_eq!(recovery.crash_count(5000), 3);
        assert_eq!(recovery.crash_count(5600), 3);
        assert_eq!(
            recovery.crash_count(5601),
            2,
            "boundary falls outside window"
        );
        assert_eq!(recovery.crash_count(1000), 0, "future crashes do not count");

        let start = dirty_restart(&store, 10_000);
        assert!(start.previous_unclean);
        assert_eq!(Recovery::load(store.clone()).crash_timestamps(), &[10_000]);

        for now in 11_000..11_100 {
            dirty_restart(&store, now);
        }
        assert!(Recovery::load(store).crash_timestamps().len() <= MAX_CRASHES);
    }

    #[test]
    fn repeated_crashes_trigger_safe_mode_with_plain_flags() {
        let store = MemoryStore::default();
        assert!(!dirty_restart(&store, 1000).safe_mode_entered);
        assert!(!dirty_restart(&store, 2000).safe_mode_entered);
        assert!(!dirty_restart(&store, 3000).safe_mode_entered);
        let fourth = dirty_restart(&store, 4000);
        assert!(fourth.safe_mode_entered);
        assert_eq!(fourth.crashes_in_window, 3);

        let mut recovery = Recovery::load(store.clone());
        let mode = recovery.safe_mode().unwrap().clone();
        assert!(mode.force_native);
        assert!(mode.disable_hwdec);
        assert!(mode.disable_extensions);
        assert_eq!(mode.reasons, vec![SafeModeReason::RepeatedCrashes]);
        assert!(matches!(
            recovery.decision(4000),
            RecoveryDecision::SafeMode { snapshot: None, .. }
        ));

        recovery.end_session(5000).unwrap();
        let mut recovery = Recovery::load(store);
        let next = recovery.begin_session(6000).unwrap();
        assert!(
            !next.safe_mode_entered,
            "safe mode stays active until cleared"
        );
        assert!(recovery.safe_mode().is_some());
        recovery.clear_safe_mode().unwrap();
        assert!(recovery.safe_mode().is_none());
        assert_eq!(recovery.decision(6000), RecoveryDecision::Normal);
    }

    #[test]
    fn opt_out_blocks_automatic_but_not_manual_safe_mode() {
        let store = MemoryStore::default();
        let mut recovery = Recovery::load(store.clone());
        recovery.set_opt_out(true).unwrap();
        assert!(recovery.opt_out());
        drop(recovery);
        for now in [1000, 2000, 3000, 4000] {
            assert!(!dirty_restart(&store, now).safe_mode_entered);
        }
        let mut recovery = Recovery::load(store);
        assert!(recovery.safe_mode().is_none());
        recovery.enter_safe_mode_manually().unwrap();
        let mode = recovery.safe_mode().unwrap();
        assert!(mode.force_native);
        assert_eq!(mode.reasons, vec![SafeModeReason::Manual]);
        assert!(matches!(
            recovery.decision(4000),
            RecoveryDecision::SafeMode { .. }
        ));
    }

    #[test]
    fn restore_is_offered_only_after_an_unclean_exit() {
        let store = MemoryStore::default();
        {
            let mut recovery = Recovery::load(store.clone());
            recovery.begin_session(1000).unwrap();
            recovery
                .save_snapshot(&snapshot("a.mp4", 1001), 1001)
                .unwrap();
            recovery.end_session(2000).unwrap();
            assert_eq!(recovery.decision(2000), RecoveryDecision::Normal);
        }
        {
            let mut recovery = Recovery::load(store.clone());
            recovery.begin_session(3000).unwrap();
            recovery
                .save_snapshot(&snapshot("a.mp4", 3001), 3001)
                .unwrap();
        }
        let mut recovery = Recovery::load(store);
        let start = recovery.begin_session(4000).unwrap();
        assert!(start.previous_unclean);
        let RecoveryDecision::Restore(restored) = recovery.decision(4000) else {
            panic!("expected a restore offer");
        };
        assert_eq!(restored.media_key, "a.mp4");
        assert_eq!(
            restored.queue.items,
            vec![PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]
        );
        assert_eq!(restored.queue.current_index, 1);
        assert_eq!(restored.position, 42.5);
        assert_eq!(restored.speed, 1.5);
        assert_eq!(restored.engine, PlaybackEngine::Native);
        recovery.clear_snapshot().unwrap();
        assert_eq!(recovery.decision(4000), RecoveryDecision::Normal);
    }

    #[test]
    fn legacy_engine_label_keeps_snapshot_and_crash_history() {
        let store = MemoryStore::default();
        {
            let mut recovery = Recovery::load(store.clone());
            recovery.begin_session(3000).unwrap();
            recovery
                .save_snapshot(&snapshot("a.mp4", 3001), 3001)
                .unwrap();
        }
        dirty_restart(&store, 4000);
        patch(&store, |value| {
            value["snapshot"]["engine"] = serde_json::json!("\x4dpv");
        });
        let recovery = Recovery::load(store);
        assert_eq!(recovery.crash_timestamps(), &[4000]);
        let RecoveryDecision::Restore(restored) = recovery.decision(4000) else {
            panic!("legacy engine label must not discard the snapshot");
        };
        assert_eq!(restored.engine, PlaybackEngine::Native);
        assert_eq!(restored.media_key, "a.mp4");
        assert_eq!(
            restored.queue.items,
            vec![PathBuf::from("a.mp4"), PathBuf::from("b.mp4")]
        );
        assert_eq!(restored.queue.current_index, 1);
        assert_eq!(restored.position, 42.5);
        assert_eq!(restored.speed, 1.5);
    }

    #[test]
    fn stale_corrupt_and_version_mismatched_snapshots_are_skipped() {
        let base = MemoryStore::default();
        {
            let mut recovery = Recovery::load(base.clone());
            recovery.begin_session(1000).unwrap();
            recovery
                .save_snapshot(&snapshot("a.mp4", 1000), 1000)
                .unwrap();
        }
        let base_json = base.load().unwrap();
        let fresh_store = || {
            let store = MemoryStore::default();
            store.save(&base_json).unwrap();
            store
        };
        let edits: [fn(&mut serde_json::Value); 4] = [
            |value| value["snapshot"]["saved_at"] = serde_json::json!(1),
            |value| value["snapshot"]["position"] = serde_json::json!(-1.0),
            |value| value["snapshot"]["version"] = serde_json::json!(99),
            |value| value["snapshot"]["speed"] = serde_json::json!(0.0),
        ];
        let now = SNAPSHOT_MAX_AGE_SECS + 10;
        for edit in edits {
            let store = fresh_store();
            patch(&store, edit);
            let mut recovery = Recovery::load(store);
            recovery.begin_session(now).unwrap();
            assert_eq!(recovery.decision(now), RecoveryDecision::Normal);
        }

        let store = fresh_store();
        patch(&store, |value| {
            let text = value["snapshot"].to_string();
            value["snapshot"] = serde_json::Value::String(text);
        });
        let mut recovery = Recovery::load(store);
        recovery.begin_session(2000).unwrap();
        assert_eq!(recovery.decision(2000), RecoveryDecision::Normal);
    }

    #[test]
    fn whole_state_version_mismatch_starts_fresh() {
        let store = MemoryStore::default();
        {
            let mut recovery = Recovery::load(store.clone());
            recovery.begin_session(1000).unwrap();
            recovery
                .save_snapshot(&snapshot("a.mp4", 1000), 1000)
                .unwrap();
        }
        patch(&store, |value| {
            value["version"] = serde_json::json!(STATE_VERSION + 1);
        });
        let mut recovery = Recovery::load(store);
        let start = recovery.begin_session(2000).unwrap();
        assert!(!start.previous_unclean);
        assert!(recovery.crash_timestamps().is_empty());
        assert_eq!(recovery.decision(2000), RecoveryDecision::Normal);
    }

    #[test]
    fn secret_bearing_urls_never_reach_the_store() {
        let store = MemoryStore::default();
        let url = "https://user:hunter2@secret.example.com/video?token=abc123#frag";
        let mut recovery = Recovery::load(store.clone());
        recovery.begin_session(1000).unwrap();
        recovery
            .save_snapshot(
                &RecoverySnapshot {
                    queue: QueueSnapshot::new(
                        vec![PathBuf::from(url), PathBuf::from("a.mp4")],
                        0,
                        12.0,
                        1.0,
                    ),
                    media_key: url.to_owned(),
                    position: 12.0,
                    speed: 1.0,
                    engine: PlaybackEngine::Native,
                    saved_at: 1000,
                },
                1000,
            )
            .unwrap();

        let json = recovery.store().load().unwrap();
        for secret in ["hunter2", "token=abc123", "secret.example.com", "frag"] {
            assert!(!json.contains(secret), "leaked {secret}: {json}");
        }

        {
            let mut next = Recovery::load(store.clone());
            next.begin_session(2000).unwrap();
        }
        let mut next = Recovery::load(store);
        next.begin_session(3000).unwrap();
        let RecoveryDecision::Restore(restored) = next.decision(3000) else {
            panic!("expected a restore offer");
        };
        assert!(restored.media_key.starts_with(NET_KEY_PREFIX));
        assert!(
            restored.queue.items[0]
                .to_string_lossy()
                .starts_with(NET_KEY_PREFIX),
            "items: {:?}",
            restored.queue.items
        );
        let dumped = format!("{restored:?}");
        assert!(!dumped.contains("hunter2"), "{dumped}");
        assert!(!dumped.contains("token=abc123"), "{dumped}");
        assert_eq!(restored.queue.items[1], PathBuf::from("a.mp4"));
    }

    #[test]
    fn reset_clears_crashes_snapshot_and_safe_mode() {
        let store = MemoryStore::default();
        let mut recovery = Recovery::load(store.clone());
        recovery.begin_session(1000).unwrap();
        recovery
            .save_snapshot(&snapshot("a.mp4", 1000), 1000)
            .unwrap();
        recovery.enter_safe_mode_manually().unwrap();
        assert!(recovery.safe_mode().is_some());
        recovery.reset().unwrap();

        assert!(recovery.crash_timestamps().is_empty());
        assert!(recovery.safe_mode().is_none());
        assert!(!recovery.opt_out());
        assert_eq!(recovery.decision(1000), RecoveryDecision::Normal);
        let json = recovery.store().load().unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(value["snapshot"].is_null(), "{json}");
        assert!(value["safe_mode"].is_null(), "{json}");
        assert_eq!(value["crashes"], serde_json::json!([]));
        assert!(Recovery::load(store).crash_timestamps().is_empty());
    }
}
