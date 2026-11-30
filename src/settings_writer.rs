//! UI-free, coalescing background writer for settings and window state.
//!
//! Callers submit snapshots freely; a single worker thread persists them on
//! its own schedule. Only the newest snapshot of each kind is kept, so a burst
//! of rapid changes collapses into one disk write per kind instead of queuing
//! every intermediate state. The final snapshot is always written on `flush`
//! or `shutdown`. The actual atomic file writes stay in `settings` and
//! `window_state`; this module only owns scheduling, coalescing and events.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::{self, JoinHandle};

use crate::settings::Settings;
use crate::window_state::WindowState;

/// Which persisted snapshot an event refers to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum WriteKind {
    Settings,
    WindowState,
}

/// Outcome of one coalesced write. Failures stay queued until the caller
/// drains them, so an unnoticed save error is never silently lost.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WriterEvent {
    Saved {
        kind: WriteKind,
        seq: u64,
    },
    Failed {
        kind: WriteKind,
        seq: u64,
        error: String,
    },
}

/// The disk side of the writer. Production uses the atomic helpers in
/// `settings` / `window_state`; tests inject a recording or slow implementation.
pub trait SnapshotWriter: Send + 'static {
    fn write_settings(&self, settings: &Settings) -> Result<(), String>;
    fn write_window_state(&self, state: &WindowState) -> Result<(), String>;
}

/// Persists through the existing atomic, sanitizing save helpers.
pub struct DiskWriter;

impl SnapshotWriter for DiskWriter {
    fn write_settings(&self, settings: &Settings) -> Result<(), String> {
        settings.try_save()
    }

    fn write_window_state(&self, state: &WindowState) -> Result<(), String> {
        state.try_save()
    }
}

enum Snapshot {
    Settings(Box<Settings>),
    WindowState(WindowState),
}

impl Snapshot {
    fn kind(&self) -> WriteKind {
        match self {
            Self::Settings(_) => WriteKind::Settings,
            Self::WindowState(_) => WriteKind::WindowState,
        }
    }
}

struct Pending {
    seq: u64,
    snapshot: Snapshot,
}

#[derive(Default)]
struct Shared {
    /// At most one pending snapshot per kind: the latest wins, older ones are
    /// dropped. This is the whole bound on the queue.
    pending: BTreeMap<WriteKind, Pending>,
    next_seq: u64,
    /// Highest sequence whose write has finished (successfully or not).
    completed_seq: u64,
    events: VecDeque<WriterEvent>,
    shutdown: bool,
}

struct Channel {
    state: Mutex<Shared>,
    wake: Condvar,
}

/// A background writer with a bounded, latest-wins queue.
pub struct SettingsWriter {
    channel: Arc<Channel>,
    worker: Option<JoinHandle<()>>,
}

fn lock(state: &Mutex<Shared>) -> MutexGuard<'_, Shared> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

impl Default for SettingsWriter {
    fn default() -> Self {
        Self::new()
    }
}

impl SettingsWriter {
    /// Persist through the real atomic save helpers.
    pub fn new() -> Self {
        Self::with_writer(DiskWriter)
    }

    /// Inject a custom sink (test hook; also lets tests simulate slow writes).
    pub fn with_writer(writer: impl SnapshotWriter) -> Self {
        let channel = Arc::new(Channel {
            state: Mutex::new(Shared::default()),
            wake: Condvar::new(),
        });
        let worker_channel = Arc::clone(&channel);
        let worker = thread::Builder::new()
            .name("nova-settings-writer".into())
            .spawn(move || run(worker_channel, writer))
            .expect("spawn settings writer");
        Self {
            channel,
            worker: Some(worker),
        }
    }

    /// Queue a settings snapshot, replacing any older pending settings save.
    pub fn submit(&self, settings: Settings) {
        self.enqueue(Snapshot::Settings(Box::new(settings)));
    }

    /// Queue a window-state snapshot, replacing any older pending window save.
    pub fn submit_window_state(&self, state: WindowState) {
        self.enqueue(Snapshot::WindowState(state));
    }

    fn enqueue(&self, snapshot: Snapshot) {
        let kind = snapshot.kind();
        let mut shared = lock(&self.channel.state);
        if shared.shutdown {
            return;
        }
        shared.next_seq += 1;
        let seq = shared.next_seq;
        shared.pending.insert(kind, Pending { seq, snapshot });
        drop(shared);
        self.channel.wake.notify_one();
    }

    /// Block until every snapshot submitted so far has been written.
    pub fn flush(&self) {
        let target = {
            let shared = lock(&self.channel.state);
            let target = shared.next_seq;
            if shared.completed_seq >= target {
                return;
            }
            target
        };
        self.channel.wake.notify_all();
        loop {
            let shared = lock(&self.channel.state);
            if shared.completed_seq >= target {
                return;
            }
            let shared = self
                .channel
                .wake
                .wait(shared)
                .unwrap_or_else(|e| e.into_inner());
            drop(shared);
        }
    }

    /// Drain result/error events accumulated since the last call.
    pub fn drain_events(&self) -> Vec<WriterEvent> {
        lock(&self.channel.state).events.drain(..).collect()
    }

    /// Write everything still pending, then stop the worker. Idempotent.
    pub fn shutdown(&mut self) {
        {
            let mut shared = lock(&self.channel.state);
            shared.shutdown = true;
        }
        self.channel.wake.notify_all();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

impl Drop for SettingsWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn run(channel: Arc<Channel>, writer: impl SnapshotWriter) {
    loop {
        let mut batch: Vec<Pending> = {
            let mut shared = lock(&channel.state);
            loop {
                if !shared.pending.is_empty() {
                    break;
                }
                if shared.shutdown {
                    return;
                }
                shared = channel.wake.wait(shared).unwrap_or_else(|e| e.into_inner());
            }
            std::mem::take(&mut shared.pending).into_values().collect()
        };
        // Completed sequences must advance in order for `flush` to be exact.
        batch.sort_by_key(|entry| entry.seq);

        for entry in batch {
            let Pending { seq, snapshot } = entry;
            let kind = snapshot.kind();
            let result = match snapshot {
                Snapshot::Settings(settings) => writer.write_settings(&settings),
                Snapshot::WindowState(state) => writer.write_window_state(&state),
            };
            let event = match result {
                Ok(()) => WriterEvent::Saved { kind, seq },
                Err(error) => WriterEvent::Failed { kind, seq, error },
            };
            let mut shared = lock(&channel.state);
            shared.completed_seq = shared.completed_seq.max(seq);
            shared.events.push_back(event);
            channel.wake.notify_all();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::window_state::Rect;
    use std::collections::BTreeSet;
    use std::time::{Duration, Instant};

    #[derive(Default)]
    struct RecordState {
        calls: Vec<String>,
        first_started: bool,
        released: bool,
        fail: BTreeSet<WriteKind>,
    }

    struct WriterInner {
        state: Mutex<RecordState>,
        gate: Condvar,
        delay: Duration,
        gated: bool,
    }

    /// Injectable writer: records a compact label per write, can block its
    /// first write to make coalescing deterministic, and can sleep or fail.
    #[derive(Clone)]
    struct RecordingWriter {
        inner: Arc<WriterInner>,
    }

    impl RecordingWriter {
        fn new() -> Self {
            Self {
                inner: Arc::new(WriterInner {
                    state: Mutex::new(RecordState::default()),
                    gate: Condvar::new(),
                    delay: Duration::ZERO,
                    gated: false,
                }),
            }
        }

        fn gated(mut self) -> Self {
            Arc::get_mut(&mut self.inner).unwrap().gated = true;
            self
        }

        fn delay(mut self, delay: Duration) -> Self {
            Arc::get_mut(&mut self.inner).unwrap().delay = delay;
            self
        }

        fn failing(mut self, kind: WriteKind) -> Self {
            let inner = Arc::get_mut(&mut self.inner).unwrap();
            inner.state.lock().unwrap().fail.insert(kind);
            self
        }

        fn record(&self, kind: WriteKind, label: String) -> Result<(), String> {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            let first = self.inner.gated && !state.first_started;
            state.first_started = true;
            state.calls.push(label);
            if first {
                self.inner.gate.notify_all();
            }
            while first && !state.released {
                state = self
                    .inner
                    .gate
                    .wait(state)
                    .unwrap_or_else(|e| e.into_inner());
            }
            let fail = state.fail.contains(&kind);
            drop(state);
            if !self.inner.delay.is_zero() {
                thread::sleep(self.inner.delay);
            }
            if fail {
                return Err(format!("injected failure for {kind:?}"));
            }
            Ok(())
        }

        fn wait_first_started(&self) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            while !state.first_started {
                let remaining = deadline.saturating_duration_since(Instant::now());
                assert!(!remaining.is_zero(), "writer never started its first write");
                let (next, timeout) = self
                    .inner
                    .gate
                    .wait_timeout(state, remaining)
                    .unwrap_or_else(|e| e.into_inner());
                assert!(!timeout.timed_out(), "writer never started its first write");
                state = next;
            }
        }

        fn release(&self) {
            let mut state = self.inner.state.lock().unwrap_or_else(|e| e.into_inner());
            state.released = true;
            self.inner.gate.notify_all();
        }

        fn calls(&self) -> Vec<String> {
            self.inner
                .state
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .calls
                .clone()
        }
    }

    impl SnapshotWriter for RecordingWriter {
        fn write_settings(&self, settings: &Settings) -> Result<(), String> {
            self.record(WriteKind::Settings, format!("S:{}", settings.volume))
        }

        fn write_window_state(&self, state: &WindowState) -> Result<(), String> {
            let label = match state.main.normal_bounds {
                Some(rect) => format!("W:{}:{}", rect.x, rect.y),
                None => "W:none".to_owned(),
            };
            self.record(WriteKind::WindowState, label)
        }
    }

    fn settings(volume: f32) -> Settings {
        Settings {
            volume,
            ..Settings::default()
        }
    }

    fn window_state(x: i32) -> WindowState {
        let mut state = WindowState::default();
        state.main.set_normal_bounds(Rect::new(x, 0, 1280, 760));
        state
    }

    #[test]
    fn rapid_submits_coalesce_to_the_latest_snapshot() {
        let writer = RecordingWriter::new().gated();
        let seen = writer.clone();
        let mut subject = SettingsWriter::with_writer(writer);

        subject.submit(settings(0.1));
        seen.wait_first_started();
        for volume in [0.2, 0.3, 0.4, 0.9] {
            subject.submit(settings(volume));
        }
        seen.release();
        subject.flush();

        // The in-flight first write cannot be undone; every later snapshot but
        // the last is dropped instead of being written one by one.
        assert_eq!(seen.calls(), ["S:0.1", "S:0.9"]);
        subject.shutdown();
    }

    #[test]
    fn settings_and_window_state_are_coalesced_independently() {
        let writer = RecordingWriter::new();
        let seen = writer.clone();
        let mut subject = SettingsWriter::with_writer(writer);

        subject.submit_window_state(window_state(7));
        subject.submit(settings(0.5));
        subject.flush();

        assert_eq!(seen.calls(), ["W:7:0", "S:0.5"]);
        subject.shutdown();
    }

    #[test]
    fn flush_waits_for_a_slow_write_and_reports_success() {
        let writer = RecordingWriter::new().delay(Duration::from_millis(60));
        let mut subject = SettingsWriter::with_writer(writer);

        subject.submit(settings(0.25));
        subject.flush();

        assert_eq!(
            subject.drain_events(),
            [WriterEvent::Saved {
                kind: WriteKind::Settings,
                seq: 1,
            }]
        );
        subject.shutdown();
    }

    #[test]
    fn shutdown_writes_the_final_state_without_losing_it() {
        let writer = RecordingWriter::new().delay(Duration::from_millis(5));
        let seen = writer.clone();
        let mut subject = SettingsWriter::with_writer(writer);

        for x in 0..8 {
            subject.submit_window_state(window_state(x));
        }
        subject.shutdown();

        // Intermediates may coalesce away; only the newest snapshot is guaranteed.
        let calls = seen.calls();
        assert_eq!(calls.last().map(String::as_str), Some("W:7:0"), "{calls:?}");
        assert!(subject.drain_events().iter().all(|e| matches!(
            e,
            WriterEvent::Saved {
                kind: WriteKind::WindowState,
                ..
            }
        )));
    }

    #[test]
    fn failed_writes_are_retained_as_events_until_drained() {
        let writer = RecordingWriter::new()
            .failing(WriteKind::Settings)
            .delay(Duration::from_millis(5));
        let mut subject = SettingsWriter::with_writer(writer);

        subject.submit(settings(0.3));
        subject.submit_window_state(window_state(2));
        subject.flush();

        assert_eq!(
            subject.drain_events(),
            [
                WriterEvent::Failed {
                    kind: WriteKind::Settings,
                    seq: 1,
                    error: "injected failure for Settings".to_owned(),
                },
                WriterEvent::Saved {
                    kind: WriteKind::WindowState,
                    seq: 2,
                },
            ]
        );
        assert!(subject.drain_events().is_empty());
        subject.shutdown();
    }
}
