//! UI-free network availability and change model.
//!
//! Nothing here opens a socket, registers a Win32 callback, or knows about a
//! GUI widget. Callers supply observations and an `Instant` clock; the monitor
//! debounces changes, decides whether network playback must pause or resume,
//! schedules retries with backoff, and queues notices for a front end.
//!
//! Local playback is never paused: only a current `PlaybackKind::Network`
//! item is affected by connectivity changes.

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::time::{Duration, Instant};

use crate::probe::{self, SourceProtocol};

/// Default delay before a candidate connectivity change is acted on.
pub const DEFAULT_DEBOUNCE: Duration = Duration::from_millis(750);
/// Default delay before the first retry after a failed reconnect.
pub const DEFAULT_RETRY_BASE: Duration = Duration::from_secs(2);
/// Upper bound for a single retry delay.
pub const DEFAULT_RETRY_CAP: Duration = Duration::from_secs(60);
/// Default number of failed reconnects before giving up.
pub const DEFAULT_MAX_ATTEMPTS: u32 = 5;
/// Maximum notices retained while a front end is not draining them.
pub const MAX_NOTICES: usize = 32;

/// Connectivity state the policy reacts to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Connectivity {
    /// Unmetered connection is available.
    Online,
    /// No usable connection.
    Offline,
    /// Connected, but the connection is metered.
    Metered,
    /// No observation yet; the policy neither pauses nor resumes.
    Unknown,
}

impl Connectivity {
    pub fn label(self) -> &'static str {
        match self {
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Metered => "metered",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_connected(self) -> bool {
        matches!(self, Self::Online | Self::Metered)
    }

    pub fn is_metered(self) -> bool {
        matches!(self, Self::Metered)
    }
}

/// What happened to an interface observed by a source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InterfaceChangeKind {
    Added,
    Removed,
    Updated,
}

/// One interface observation. `id` is an opaque source-defined identifier
/// (for example a Windows interface LUID); no address or name is retained.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct InterfaceChange {
    pub id: u64,
    pub kind: InterfaceChangeKind,
    pub metered: bool,
}

/// A raw observation with an injected timestamp.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkEvent {
    Connectivity {
        state: Connectivity,
        at: Instant,
    },
    Interface {
        change: InterfaceChange,
        state: Connectivity,
        at: Instant,
    },
}

impl NetworkEvent {
    pub fn at(&self) -> Instant {
        match self {
            Self::Connectivity { at, .. } | Self::Interface { at, .. } => *at,
        }
    }

    pub fn state(&self) -> Connectivity {
        match self {
            Self::Connectivity { state, .. } | Self::Interface { state, .. } => *state,
        }
    }

    fn change(&self) -> Option<InterfaceChange> {
        match self {
            Self::Connectivity { .. } => None,
            Self::Interface { change, .. } => Some(*change),
        }
    }
}

/// Dedupe key: identical observations are ignored regardless of their time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EventKey {
    state: Connectivity,
    change: Option<InterfaceChange>,
}

impl From<&NetworkEvent> for EventKey {
    fn from(event: &NetworkEvent) -> Self {
        Self {
            state: event.state(),
            change: event.change(),
        }
    }
}

/// Tunable policy. Defaults are intentionally conservative.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Policy {
    pub debounce: Duration,
    pub retry_base: Duration,
    pub retry_cap: Duration,
    pub max_attempts: u32,
    /// Pause network playback when the active connection is metered.
    pub pause_on_metered: bool,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            debounce: DEFAULT_DEBOUNCE,
            retry_base: DEFAULT_RETRY_BASE,
            retry_cap: DEFAULT_RETRY_CAP,
            max_attempts: DEFAULT_MAX_ATTEMPTS,
            pause_on_metered: true,
        }
    }
}

impl Policy {
    /// Exponential delay for the nth consecutive failed reconnect (1-based).
    pub fn retry_delay(&self, attempt: u32) -> Duration {
        let shift = attempt.saturating_sub(1).min(31);
        self.retry_base
            .saturating_mul(1u32 << shift)
            .min(self.retry_cap)
    }
}

/// Kind of the currently loaded item. Only `Network` is paused by this model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackKind {
    Local,
    Network,
}

impl PlaybackKind {
    /// Use the same source classification as playback and probing.
    pub fn from_path(path: &Path) -> Self {
        match probe::classify_source(path) {
            SourceProtocol::Local => Self::Local,
            _ => Self::Network,
        }
    }
}

/// Why a network item was paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    Offline,
    Metered,
}

/// Playback-side instruction. The caller owns the engine and executes it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    PauseNetwork { reason: PauseReason },
    ResumeNetwork,
    RetryScheduled { attempt: u32, delay: Duration },
    RetryExhausted,
}

/// Front-end-facing notice. No user-facing text is built here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UiNotice {
    Online { after: Duration },
    Offline { after: Duration },
    Metered { after: Duration },
    Unknown { after: Duration },
    InterfaceChanged(InterfaceChange),
    RetryExhausted,
}

#[derive(Debug, Clone, Copy)]
struct Pending {
    state: Connectivity,
    since: Instant,
    change: Option<InterfaceChange>,
}

/// Debouncing connectivity/playback state machine.
#[derive(Debug)]
pub struct NetworkMonitor {
    policy: Policy,
    state: Connectivity,
    pending: Option<Pending>,
    last_key: Option<EventKey>,
    interfaces: BTreeMap<u64, InterfaceChange>,
    playback: Option<PlaybackKind>,
    paused_reason: Option<PauseReason>,
    attempts: u32,
    next_retry: Option<Instant>,
    notices: VecDeque<UiNotice>,
}

impl NetworkMonitor {
    pub fn new(policy: Policy, initial: Connectivity) -> Self {
        Self {
            policy,
            state: initial,
            pending: None,
            last_key: None,
            interfaces: BTreeMap::new(),
            playback: None,
            paused_reason: None,
            attempts: 0,
            next_retry: None,
            notices: VecDeque::new(),
        }
    }

    pub fn state(&self) -> Connectivity {
        self.state
    }

    pub fn policy(&self) -> Policy {
        self.policy
    }

    pub fn playback(&self) -> Option<PlaybackKind> {
        self.playback
    }

    pub fn paused_reason(&self) -> Option<PauseReason> {
        self.paused_reason
    }

    pub fn retry_attempts(&self) -> u32 {
        self.attempts
    }

    pub fn next_retry(&self) -> Option<Instant> {
        self.next_retry
    }

    pub fn interfaces(&self) -> impl Iterator<Item = &InterfaceChange> {
        self.interfaces.values()
    }

    /// Set or clear the item being played. Clearing also forgets any pause
    /// this monitor owned, so a later network item starts from a clean slate.
    pub fn set_playback(&mut self, kind: Option<PlaybackKind>, now: Instant) -> Vec<Action> {
        if kind != Some(PlaybackKind::Network) {
            self.paused_reason = None;
            self.next_retry = None;
            self.attempts = 0;
        }
        self.playback = kind;
        self.apply_state(now)
    }

    /// Feed one observation. The first observation only starts the debounce;
    /// commit happens here if an earlier candidate has already aged out, or
    /// on the next `tick`.
    pub fn on_event(&mut self, event: NetworkEvent) -> Vec<Action> {
        let key = EventKey::from(&event);
        if self.last_key == Some(key) {
            return Vec::new();
        }
        self.last_key = Some(key);

        match self.pending {
            Some(pending) if pending.state == event.state() => {}
            _ => {
                self.pending = Some(Pending {
                    state: event.state(),
                    since: event.at(),
                    change: event.change(),
                });
            }
        }
        self.tick(event.at())
    }

    /// Advance the injected clock: commits an aged-out change and fires a
    /// scheduled resume once its backoff has elapsed.
    pub fn tick(&mut self, now: Instant) -> Vec<Action> {
        if let Some(pending) = self.pending {
            let elapsed = now.saturating_duration_since(pending.since);
            if elapsed >= self.policy.debounce {
                self.pending = None;
                if pending.state == Connectivity::Offline {
                    self.attempts = 0;
                    self.next_retry = None;
                }
                if let Some(change) = pending.change {
                    match change.kind {
                        InterfaceChangeKind::Removed => {
                            self.interfaces.remove(&change.id);
                        }
                        InterfaceChangeKind::Added | InterfaceChangeKind::Updated => {
                            self.interfaces.insert(change.id, change);
                        }
                    }
                    self.push_notice(UiNotice::InterfaceChanged(change));
                }
                if pending.state != self.state {
                    self.state = pending.state;
                    let notice = match self.state {
                        Connectivity::Online => UiNotice::Online { after: elapsed },
                        Connectivity::Offline => UiNotice::Offline { after: elapsed },
                        Connectivity::Metered => UiNotice::Metered { after: elapsed },
                        Connectivity::Unknown => UiNotice::Unknown { after: elapsed },
                    };
                    self.push_notice(notice);
                }
            }
        }
        self.apply_state(now)
    }

    /// Report a failed reconnect attempt. Backoff grows exponentially and
    /// stops at `max_attempts`; local playback never schedules a retry.
    pub fn note_failure(&mut self, now: Instant) -> Vec<Action> {
        if self.playback != Some(PlaybackKind::Network) {
            return Vec::new();
        }
        if self.attempts >= self.policy.max_attempts {
            self.next_retry = None;
            self.push_notice(UiNotice::RetryExhausted);
            return vec![Action::RetryExhausted];
        }
        self.attempts += 1;
        let delay = self.policy.retry_delay(self.attempts);
        self.next_retry = now.checked_add(delay);
        match self.next_retry {
            Some(_) => vec![Action::RetryScheduled {
                attempt: self.attempts,
                delay,
            }],
            None => {
                self.push_notice(UiNotice::RetryExhausted);
                vec![Action::RetryExhausted]
            }
        }
    }

    /// Drain front-end notices in emission order.
    pub fn take_notices(&mut self) -> Vec<UiNotice> {
        self.notices.drain(..).collect()
    }

    fn apply_state(&mut self, now: Instant) -> Vec<Action> {
        let mut actions = Vec::new();
        if self.playback != Some(PlaybackKind::Network) || self.state == Connectivity::Unknown {
            return actions;
        }

        let should_pause = match self.state {
            Connectivity::Offline => true,
            Connectivity::Metered => self.policy.pause_on_metered,
            Connectivity::Online | Connectivity::Unknown => false,
        };

        if should_pause {
            if self.paused_reason.is_none() {
                let reason = if self.state == Connectivity::Offline {
                    PauseReason::Offline
                } else {
                    PauseReason::Metered
                };
                actions.push(Action::PauseNetwork { reason });
                self.paused_reason = Some(reason);
            }
            return actions;
        }

        if self.paused_reason.is_some() {
            if let Some(next) = self.next_retry {
                if now < next {
                    actions.push(Action::RetryScheduled {
                        attempt: self.attempts,
                        delay: next.saturating_duration_since(now),
                    });
                    return actions;
                }
            }
            actions.push(Action::ResumeNetwork);
            self.paused_reason = None;
            self.next_retry = None;
            self.attempts = 0;
        }
        actions
    }

    fn push_notice(&mut self, notice: UiNotice) {
        // shortcut: drop oldest notices when the front end never drains, upgrade if history is needed.
        if self.notices.len() == MAX_NOTICES {
            self.notices.pop_front();
        }
        self.notices.push_back(notice);
    }
}

/// Seam between a platform source and the model. Implementations only
/// translate observations; they never decide playback policy.
pub trait ConnectivitySource {
    fn poll(&mut self, now: Instant) -> Vec<NetworkEvent>;
}

/// Caller-fed polling stub. Queue observations (from tests, a timer, or a
/// future adapter) and drain them with an injected clock. It performs no I/O.
///
/// shortcut: the locked `windows` crate has `NotifyIpInterfaceChange`
/// (`Win32_NetworkManagement_IpHelper`) and `NetworkInformation`
/// (`Networking_Connectivity`) behind features this crate does not enable;
/// upgrade by enabling those features and translating callbacks into
/// `queue`/`queue_interface` here.
#[derive(Debug, Default)]
pub struct PollingConnectivitySource {
    queued: VecDeque<(Connectivity, Option<InterfaceChange>)>,
}

impl PollingConnectivitySource {
    pub fn queue(&mut self, state: Connectivity) {
        self.queued.push_back((state, None));
    }

    pub fn queue_interface(&mut self, change: InterfaceChange, state: Connectivity) {
        self.queued.push_back((state, Some(change)));
    }
}

impl ConnectivitySource for PollingConnectivitySource {
    fn poll(&mut self, now: Instant) -> Vec<NetworkEvent> {
        let mut events = Vec::with_capacity(self.queued.len());
        while let Some((state, change)) = self.queued.pop_front() {
            let event = match change {
                Some(change) => NetworkEvent::Interface {
                    change,
                    state,
                    at: now,
                },
                None => NetworkEvent::Connectivity { state, at: now },
            };
            events.push(event);
        }
        events
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// Feed an event and advance just past its debounce window.
    fn settled(monitor: &mut NetworkMonitor, event: NetworkEvent) -> Vec<Action> {
        let committed = event.at() + DEFAULT_DEBOUNCE;
        let mut actions = monitor.on_event(event);
        actions.extend(monitor.tick(committed));
        actions
    }

    #[test]
    fn state_changes_wait_for_the_debounce_and_notify_once() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);

        assert!(monitor
            .on_event(NetworkEvent::Connectivity {
                state: Connectivity::Offline,
                at: t0,
            })
            .is_empty());
        assert_eq!(monitor.state(), Connectivity::Online);
        assert!(monitor
            .tick(t0 + DEFAULT_DEBOUNCE - Duration::from_millis(1))
            .is_empty());
        assert_eq!(monitor.state(), Connectivity::Online);

        let actions = monitor.tick(t0 + DEFAULT_DEBOUNCE);
        assert_eq!(
            actions,
            vec![Action::PauseNetwork {
                reason: PauseReason::Offline
            }]
        );
        assert_eq!(monitor.state(), Connectivity::Offline);
        assert_eq!(
            monitor.take_notices(),
            vec![UiNotice::Offline {
                after: DEFAULT_DEBOUNCE
            }]
        );
    }

    #[test]
    fn duplicate_events_do_not_restart_or_repeat_the_change() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        let offline = NetworkEvent::Connectivity {
            state: Connectivity::Offline,
            at: t0,
        };
        assert!(monitor.on_event(offline).is_empty());
        assert!(monitor
            .on_event(NetworkEvent::Connectivity {
                state: Connectivity::Offline,
                at: t0 + Duration::from_millis(1),
            })
            .is_empty());
        assert_eq!(
            monitor.tick(t0 + DEFAULT_DEBOUNCE),
            vec![Action::PauseNetwork {
                reason: PauseReason::Offline
            }]
        );
        assert_eq!(monitor.take_notices().len(), 1);
        assert!(monitor
            .on_event(NetworkEvent::Connectivity {
                state: Connectivity::Offline,
                at: t0 + Duration::from_secs(2),
            })
            .is_empty());
        assert!(monitor.take_notices().is_empty());

        let actions = settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Online,
                at: t0 + Duration::from_secs(3),
            },
        );
        assert_eq!(actions, vec![Action::ResumeNetwork]);
        assert_eq!(monitor.state(), Connectivity::Online);
    }

    #[test]
    fn offline_and_online_pause_and_resume_only_network_playback() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Local), t0);

        assert!(settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Offline,
                at: t0,
            },
        )
        .is_empty());
        assert_eq!(monitor.paused_reason(), None);

        let actions = monitor.set_playback(Some(PlaybackKind::Network), t0 + DEFAULT_DEBOUNCE);
        assert_eq!(
            actions,
            vec![Action::PauseNetwork {
                reason: PauseReason::Offline
            }]
        );
        let actions = settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Online,
                at: t0 + Duration::from_secs(2),
            },
        );
        assert_eq!(actions, vec![Action::ResumeNetwork]);
        assert_eq!(monitor.paused_reason(), None);
    }

    #[test]
    fn local_paths_and_remote_urls_classify_playback_kind() {
        assert_eq!(
            PlaybackKind::from_path(Path::new("C:\\media\\film.mkv")),
            PlaybackKind::Local
        );
        assert_eq!(
            PlaybackKind::from_path(Path::new("film.mkv")),
            PlaybackKind::Local
        );
        for url in [
            "https://media.test/film.mkv",
            "rtsp://camera.test/live",
            "smb://server/share/film.mkv",
        ] {
            assert_eq!(
                PlaybackKind::from_path(Path::new(url)),
                PlaybackKind::Network,
                "{url}"
            );
        }
        assert_eq!(
            PlaybackKind::from_path(Path::new("\\\\server\\share\\film.mkv")),
            PlaybackKind::Network
        );
    }

    #[test]
    fn metered_connections_pause_by_policy_and_can_opt_out() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        let actions = settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Metered,
                at: t0,
            },
        );
        assert_eq!(
            actions,
            vec![Action::PauseNetwork {
                reason: PauseReason::Metered
            }]
        );
        assert!(monitor.take_notices().contains(&UiNotice::Metered {
            after: DEFAULT_DEBOUNCE
        }));

        let permissive = Policy {
            pause_on_metered: false,
            ..Policy::default()
        };
        let mut monitor = NetworkMonitor::new(permissive, Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        assert!(settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Metered,
                at: t0,
            },
        )
        .is_empty());
        assert_eq!(monitor.state(), Connectivity::Metered);
        assert_eq!(monitor.paused_reason(), None);
    }

    #[test]
    fn retry_uses_exponential_backoff_then_stops_at_the_cap() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        for (attempt, seconds) in [(1, 2), (2, 4), (3, 8)] {
            assert_eq!(
                monitor.note_failure(t0),
                vec![Action::RetryScheduled {
                    attempt,
                    delay: Duration::from_secs(seconds)
                }]
            );
        }
        assert_eq!(
            monitor.note_failure(t0),
            vec![Action::RetryScheduled {
                attempt: 4,
                delay: Duration::from_secs(16)
            }]
        );
        assert_eq!(
            monitor.note_failure(t0),
            vec![Action::RetryScheduled {
                attempt: 5,
                delay: Duration::from_secs(32)
            }]
        );
        assert_eq!(monitor.note_failure(t0), vec![Action::RetryExhausted]);
        assert!(monitor.take_notices().contains(&UiNotice::RetryExhausted));
        assert_eq!(monitor.policy().retry_delay(9), DEFAULT_RETRY_CAP);
    }

    #[test]
    fn resume_waits_for_the_scheduled_retry_and_resets_after_success() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Offline,
                at: t0,
            },
        );
        assert_eq!(monitor.note_failure(t0 + DEFAULT_DEBOUNCE).len(), 1);
        let due = t0 + DEFAULT_DEBOUNCE + Duration::from_secs(2);
        let online_seen = t0 + DEFAULT_DEBOUNCE + Duration::from_millis(1);
        let online_committed = online_seen + DEFAULT_DEBOUNCE;
        let mut actions = monitor.on_event(NetworkEvent::Connectivity {
            state: Connectivity::Online,
            at: online_seen,
        });
        actions.extend(monitor.tick(online_committed));
        assert_eq!(
            actions,
            vec![Action::RetryScheduled {
                attempt: 1,
                delay: due.saturating_duration_since(online_committed)
            }]
        );
        assert_eq!(monitor.paused_reason(), Some(PauseReason::Offline));
        assert_eq!(monitor.tick(due), vec![Action::ResumeNetwork]);
        assert_eq!(monitor.retry_attempts(), 0);
        assert_eq!(monitor.next_retry(), None);
    }

    #[test]
    fn interface_changes_are_recorded_and_deduped() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Offline);
        let added = InterfaceChange {
            id: 7,
            kind: InterfaceChangeKind::Added,
            metered: true,
        };
        let event = NetworkEvent::Interface {
            change: added,
            state: Connectivity::Metered,
            at: t0,
        };
        assert!(settled(&mut monitor, event).is_empty());
        assert!(monitor.on_event(event).is_empty());
        assert_eq!(monitor.state(), Connectivity::Metered);
        assert_eq!(
            monitor.interfaces().copied().collect::<Vec<_>>(),
            vec![added]
        );
        let notices = monitor.take_notices();
        assert_eq!(
            notices,
            vec![
                UiNotice::InterfaceChanged(added),
                UiNotice::Metered {
                    after: DEFAULT_DEBOUNCE
                }
            ]
        );

        let removed = InterfaceChange {
            id: 7,
            kind: InterfaceChangeKind::Removed,
            metered: false,
        };
        let event = NetworkEvent::Interface {
            change: removed,
            state: Connectivity::Offline,
            at: t0 + Duration::from_secs(2),
        };
        assert!(settled(&mut monitor, event).is_empty());
        assert_eq!(monitor.interfaces().count(), 0);
        assert_eq!(monitor.state(), Connectivity::Offline);
    }

    #[test]
    fn unknown_state_is_reported_but_does_not_touch_playback() {
        let t0 = Instant::now();
        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        assert!(settled(
            &mut monitor,
            NetworkEvent::Connectivity {
                state: Connectivity::Unknown,
                at: t0,
            },
        )
        .is_empty());
        assert_eq!(monitor.state(), Connectivity::Unknown);
        assert_eq!(monitor.take_notices().len(), 1);
    }

    #[test]
    fn polling_source_stamps_injected_time_and_can_drive_the_monitor() {
        let t0 = Instant::now();
        let mut source = PollingConnectivitySource::default();
        source.queue(Connectivity::Offline);
        let change = InterfaceChange {
            id: 1,
            kind: InterfaceChangeKind::Updated,
            metered: false,
        };
        source.queue_interface(change, Connectivity::Online);

        let events = source.poll(t0);
        assert_eq!(events.len(), 2);
        assert!(events.iter().all(|event| event.at() == t0));
        assert!(source.poll(t0).is_empty());

        let mut monitor = NetworkMonitor::new(Policy::default(), Connectivity::Online);
        monitor.set_playback(Some(PlaybackKind::Network), t0);
        for event in events {
            monitor.on_event(event);
        }
        assert_eq!(monitor.tick(t0 + DEFAULT_DEBOUNCE).len(), 0);
    }
}
