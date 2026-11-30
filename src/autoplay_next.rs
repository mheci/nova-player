//! UI-free up-next / autoplay model.
//!
//! Resolves a playable successor from library metadata or an injected queue
//! index, then runs a host-clocked countdown that only fires near the end of
//! the current item. It never touches playback, the filesystem, the clock, the
//! database or GPUI: the host supplies candidates, availability, progress and
//! time, and performs the returned effects.
//!
//! Repeat and shuffle stay owned by [`crate::playback_session`]. The host
//! passes `PlaybackSession::next_index()` through [`QueueContext`] and this
//! module only looks up that index; it never re-derives playback order.

use crate::library::{LibraryItem, MediaKind};
use crate::library_group::group_items;
use crate::playback_session::{QueueItem, NEAR_END_SECS};
use crate::player::path_key;
use crate::settings::Settings;

/// A library item plus a host-owned availability check. Nothing here stats a
/// file: the host that scanned the library decides whether it is still there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    pub item: LibraryItem,
    /// False for a missing or unreadable file. Never autoplayed.
    pub available: bool,
}

impl Candidate {
    pub fn present(item: LibraryItem) -> Self {
        Self {
            item,
            available: true,
        }
    }
}

/// The queue's already-decided next step. `next_index` is the value returned
/// by `PlaybackSession::next_index()`, including `Some(current)` for repeat One
/// and `None` at the end of a non-repeating queue.
#[derive(Debug, Clone, Copy)]
pub struct QueueContext<'a> {
    pub items: &'a [QueueItem],
    pub next_index: Option<usize>,
}

/// Countdown configuration. Seconds and threshold are supplied by the host;
/// `threshold_secs` mirrors `playback_session::NEAR_END_SECS` by default.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct AutoplayPolicy {
    pub enabled: bool,
    /// Whole seconds between the countdown starting and `AutoplayEvent::Play`.
    pub countdown_secs: i64,
    /// Play only when this many seconds or fewer remain.
    pub threshold_secs: f64,
}

impl Default for AutoplayPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            countdown_secs: 10,
            threshold_secs: NEAR_END_SECS,
        }
    }
}

impl AutoplayPolicy {
    /// Read the optional keys from `Settings::extras`. Unknown or invalid
    /// values keep the defaults; the persisted settings schema is unchanged.
    pub fn from_settings(settings: &Settings) -> Self {
        let mut policy = Self::default();
        if let Some(enabled) = settings
            .extras
            .get("autoplay_enabled")
            .and_then(serde_json::Value::as_bool)
        {
            policy.enabled = enabled;
        }
        if let Some(secs) = settings
            .extras
            .get("autoplay_countdown_secs")
            .and_then(serde_json::Value::as_i64)
        {
            policy.countdown_secs = secs.max(0);
        }
        if let Some(secs) = settings
            .extras
            .get("autoplay_threshold_secs")
            .and_then(serde_json::Value::as_f64)
        {
            if secs.is_finite() && secs >= 0.0 {
                policy.threshold_secs = secs;
            }
        }
        policy
    }
}

/// Prefer the queue's next item when there is one. A queue item that is absent
/// from the candidates (or marked unavailable) yields no successor: the model
/// cannot verify it is playable and must not silently substitute another one.
fn queue_next<'a>(
    queue: &QueueContext<'_>,
    candidates: &'a [Candidate],
) -> Option<&'a LibraryItem> {
    let queue_item = queue.items.get(queue.next_index?)?;
    candidates
        .iter()
        .find(|candidate| candidate.available && matches_queue_item(&candidate.item, queue_item))
        .map(|candidate| &candidate.item)
}

fn matches_queue_item(item: &LibraryItem, queue_item: &QueueItem) -> bool {
    match queue_item {
        QueueItem::Local(path) => path_key(path) == path_key(&item.path),
        QueueItem::Net(url) => item.path.to_string_lossy() == url.as_str(),
    }
}

/// Next playable episode in the current show: the lowest later episode number
/// in this season, otherwise E01 of the next numbered season. Season 0 and
/// episodes without a season/number (specials) are never selected, and an
/// item that is itself a special has no successor.
fn next_episode(current: &LibraryItem, candidates: &[Candidate]) -> Option<LibraryItem> {
    let (season, episode) = (current.metadata.season?, current.metadata.episode?);
    if season == 0 {
        return None;
    }
    let available: Vec<LibraryItem> = candidates
        .iter()
        .filter(|candidate| candidate.available)
        .map(|candidate| candidate.item.clone())
        .collect();
    let groups = group_items(available);
    let series_key = group_items(std::iter::once(current.clone()))
        .series
        .first()?
        .key
        .clone();
    let series = groups
        .series
        .iter()
        .find(|series| series.key == series_key)?;
    let seasons: Vec<_> = series
        .seasons()
        .iter()
        .filter(|entry| entry.number.is_some_and(|number| number > 0))
        .collect();

    if let Some(same_season) = seasons.iter().find(|entry| entry.number == Some(season)) {
        let next = same_season
            .episodes()
            .iter()
            .filter(|entry| entry.number.is_some_and(|number| number > episode))
            .min_by_key(|entry| entry.number);
        if let Some(item) = next.and_then(|entry| entry.items.first()) {
            return Some(item.clone());
        }
    }

    let next_season = seasons
        .iter()
        .filter(|entry| entry.number.is_some_and(|number| number > season))
        .min_by_key(|entry| entry.number)?;
    let e01 = next_season
        .episodes()
        .iter()
        .find(|entry| entry.number == Some(1))?;
    e01.items.first().cloned()
}

/// Next available movie after the current one in caller-supplied collection or
/// playlist order. The current item must appear in that list.
fn next_movie(current: &LibraryItem, candidates: &[Candidate]) -> Option<LibraryItem> {
    let current_key = path_key(&current.path);
    let mut passed_current = false;
    for candidate in candidates {
        if !candidate.available || candidate.item.kind != MediaKind::Movie {
            continue;
        }
        if path_key(&candidate.item.path) == current_key {
            passed_current = true;
            continue;
        }
        if passed_current {
            return Some(candidate.item.clone());
        }
    }
    None
}

/// Resolve the successor to show in the up-next prompt. A queue step wins when
/// the injected index names one; an exhausted queue falls back to metadata.
pub fn resolve_up_next(
    current: &LibraryItem,
    candidates: &[Candidate],
    queue: Option<QueueContext<'_>>,
) -> Option<LibraryItem> {
    if let Some(queue) = queue {
        if queue.next_index.is_some() {
            return queue_next(&queue, candidates).cloned();
        }
    }
    match current.kind {
        MediaKind::Episode => next_episode(current, candidates),
        MediaKind::Movie => next_movie(current, candidates),
        MediaKind::Other => None,
    }
}

/// Host-reported playback state at one instant.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Progress {
    pub position: f64,
    /// `<= 0` means unknown; no countdown starts without a known duration.
    pub duration: f64,
    pub paused: bool,
}

/// The two-state countdown machine. The target lives in `Countdown` so a
/// started prompt always names the exact item that will play.
// At most one prompt is live; boxing the item would add an allocation for no benefit.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum AutoplayState {
    Idle,
    Countdown { next: LibraryItem, deadline: i64 },
}

/// Host actions applied to a running countdown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Cancel,
    PlayNow,
    Disable,
}

/// Effects the host must carry out. No playback happens inside this module.
// Effects are consumed one at a time; boxing the item would not buy anything.
#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq)]
pub enum AutoplayEvent {
    Countdown { deadline: i64 },
    Play(LibraryItem),
    Cancelled,
}

/// Small tolerance so an out-of-order tick is not mistaken for a seek.
const SEEK_BACK_TOLERANCE: f64 = 0.5;

#[derive(Debug, Clone)]
pub struct Autoplay {
    pub policy: AutoplayPolicy,
    state: AutoplayState,
    /// Resolved successor waiting for a near-end tick.
    pending: Option<LibraryItem>,
    last_position: f64,
}

impl Autoplay {
    pub fn new(policy: AutoplayPolicy) -> Self {
        Self {
            policy,
            state: AutoplayState::Idle,
            pending: None,
            last_position: 0.0,
        }
    }

    pub fn state(&self) -> &AutoplayState {
        &self.state
    }

    pub fn pending(&self) -> Option<&LibraryItem> {
        self.pending.as_ref()
    }

    /// Set (or clear) the resolved successor. Changing the target cancels a
    /// running countdown; the next near-end tick starts a fresh one.
    pub fn set_next(&mut self, next: Option<LibraryItem>) -> Option<AutoplayEvent> {
        let changed = match (&self.state, &next) {
            (AutoplayState::Countdown { next: active, .. }, Some(candidate)) => {
                path_key(&active.path) != path_key(&candidate.path)
            }
            (AutoplayState::Countdown { .. }, None) => true,
            _ => false,
        };
        self.pending = next;
        if changed {
            return self.cancel();
        }
        None
    }

    /// Advance the machine with host-supplied time. Emits `Play` exactly once
    /// per target when the deadline passes; the target is then consumed.
    pub fn tick(&mut self, progress: Progress, now: i64) -> Option<AutoplayEvent> {
        let position = if progress.position.is_finite() {
            progress.position.max(0.0)
        } else {
            0.0
        };
        let seeked_back = position + SEEK_BACK_TOLERANCE < self.last_position;
        self.last_position = position;
        let near_end = progress.duration.is_finite()
            && progress.duration > 0.0
            && progress.duration - position <= self.policy.threshold_secs;
        if !self.policy.enabled
            || progress.paused
            || seeked_back
            || !near_end
            || self.pending.is_none()
        {
            return self.cancel();
        }

        match &self.state {
            AutoplayState::Idle => {
                let next = self.pending.clone().expect("pending checked above");
                let deadline = now.saturating_add(self.policy.countdown_secs);
                self.state = AutoplayState::Countdown {
                    next: next.clone(),
                    deadline,
                };
                Some(AutoplayEvent::Countdown { deadline })
            }
            AutoplayState::Countdown { next, deadline } if now >= *deadline => {
                let item = next.clone();
                self.state = AutoplayState::Idle;
                self.pending = None;
                Some(AutoplayEvent::Play(item))
            }
            AutoplayState::Countdown { .. } => None,
        }
    }

    /// Apply a host action. `PlayNow` only works while a countdown is active.
    pub fn act(&mut self, action: Action) -> Option<AutoplayEvent> {
        match action {
            Action::Cancel => self.cancel(),
            Action::Disable => {
                self.policy.enabled = false;
                self.cancel()
            }
            Action::PlayNow => match std::mem::replace(&mut self.state, AutoplayState::Idle) {
                AutoplayState::Countdown { next, .. } => {
                    self.pending = None;
                    Some(AutoplayEvent::Play(next))
                }
                AutoplayState::Idle => None,
            },
        }
    }

    fn cancel(&mut self) -> Option<AutoplayEvent> {
        if matches!(self.state, AutoplayState::Idle) {
            return None;
        }
        self.state = AutoplayState::Idle;
        Some(AutoplayEvent::Cancelled)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::library::LocalMetadata;
    use std::path::PathBuf;

    fn item(
        path: &str,
        kind: MediaKind,
        title: Option<&str>,
        show: Option<&str>,
        season: Option<u32>,
        episode: Option<u32>,
    ) -> LibraryItem {
        LibraryItem {
            path: PathBuf::from(path),
            kind,
            metadata: LocalMetadata {
                title: title.map(str::to_owned),
                show_title: show.map(str::to_owned),
                season,
                episode,
                ..Default::default()
            },
            metadata_issue: None,
            sidecars: Default::default(),
        }
    }

    fn ep(path: &str, show: &str, season: Option<u32>, episode: Option<u32>) -> Candidate {
        Candidate::present(item(
            path,
            MediaKind::Episode,
            Some(path),
            Some(show),
            season,
            episode,
        ))
    }

    fn movie(path: &str) -> Candidate {
        Candidate::present(item(path, MediaKind::Movie, Some(path), None, None, None))
    }

    fn playing(position: f64, duration: f64) -> Progress {
        Progress {
            position,
            duration,
            paused: false,
        }
    }

    fn path_of(result: Option<LibraryItem>) -> Option<String> {
        result.map(|item| item.path.to_string_lossy().into_owned())
    }

    #[test]
    fn next_episode_takes_later_number_and_skips_specials() {
        let current = ep("show/s01e02.mkv", "Show", Some(1), Some(2)).item;
        let candidates = vec![
            ep("show/s00e01-special.mkv", "Show", Some(0), Some(1)),
            ep("show/s01e01.mkv", "Show", Some(1), Some(1)),
            ep("show/s01e02.mkv", "Show", Some(1), Some(2)),
            ep("show/s01e03.mkv", "Show", Some(1), Some(3)),
            ep("show/s01e09.mkv", "Show", Some(1), Some(9)),
        ];
        assert_eq!(
            path_of(resolve_up_next(&current, &candidates, None)).as_deref(),
            Some("show/s01e03.mkv")
        );
    }

    #[test]
    fn next_season_starts_at_e01_and_last_episode_has_no_successor() {
        let current = ep("show/s01e02.mkv", "Show", Some(1), Some(2)).item;
        let candidates = vec![
            ep("show/s01e02.mkv", "Show", Some(1), Some(2)),
            ep("show/s02e01.mkv", "Show", Some(2), Some(1)),
            ep("show/s02e02.mkv", "Show", Some(2), Some(2)),
            ep("show/s00e01.mkv", "Show", Some(0), Some(1)),
        ];
        assert_eq!(
            path_of(resolve_up_next(&current, &candidates, None)).as_deref(),
            Some("show/s02e01.mkv")
        );

        let finale = ep("show/s02e02.mkv", "Show", Some(2), Some(2)).item;
        assert_eq!(resolve_up_next(&finale, &candidates, None), None);
    }

    #[test]
    fn missing_e01_missing_numbers_and_special_current_resolve_none() {
        let candidates = vec![ep("show/s02e02.mkv", "Show", Some(2), Some(2))];
        let first = ep("show/s01e01.mkv", "Show", Some(1), Some(1)).item;
        assert_eq!(resolve_up_next(&first, &candidates, None), None);

        let unnumbered = item(
            "show/extra.mkv",
            MediaKind::Episode,
            Some("extra"),
            Some("Show"),
            None,
            None,
        );
        assert_eq!(resolve_up_next(&unnumbered, &candidates, None), None);

        let special = ep("show/s00e02.mkv", "Show", Some(0), Some(2)).item;
        assert_eq!(resolve_up_next(&special, &candidates, None), None);
    }

    #[test]
    fn movies_follow_list_order_skip_missing_and_need_current() {
        let current = movie("b.mkv").item;
        let mut candidates = vec![
            movie("a.mkv"),
            movie("b.mkv"),
            Candidate {
                item: movie("c.mkv").item,
                available: false,
            },
            movie("d.mkv"),
        ];
        assert_eq!(
            path_of(resolve_up_next(&current, &candidates, None)).as_deref(),
            Some("d.mkv")
        );
        candidates[3].available = false;
        assert_eq!(resolve_up_next(&current, &candidates, None), None);

        let outsider = movie("z.mkv").item;
        assert_eq!(resolve_up_next(&outsider, &candidates, None), None);
    }

    #[test]
    fn injected_queue_index_wins_and_missing_queue_item_blocks_autoplay() {
        let current = ep("show/s01e01.mkv", "Show", Some(1), Some(1)).item;
        let candidates = vec![
            ep("show/s01e01.mkv", "Show", Some(1), Some(1)),
            ep("show/s01e02.mkv", "Show", Some(1), Some(2)),
            ep("show/s02e01.mkv", "Show", Some(2), Some(1)),
        ];
        let queue_items = vec![
            QueueItem::from_location("show/s01e01.mkv"),
            QueueItem::from_location("show/s02e01.mkv"),
        ];
        let queue = QueueContext {
            items: &queue_items,
            next_index: Some(1), // e.g. the host's shuffled order
        };
        assert_eq!(
            path_of(resolve_up_next(&current, &candidates, Some(queue))).as_deref(),
            Some("show/s02e01.mkv")
        );

        let repeat_one = QueueContext {
            items: &queue_items,
            next_index: Some(0),
        };
        assert_eq!(
            path_of(resolve_up_next(&current, &candidates, Some(repeat_one))).as_deref(),
            Some("show/s01e01.mkv")
        );

        let end_of_queue = QueueContext {
            items: &queue_items,
            next_index: None,
        };
        assert_eq!(
            path_of(resolve_up_next(&current, &candidates, Some(end_of_queue))).as_deref(),
            Some("show/s01e02.mkv")
        );

        let mut missing = candidates.clone();
        missing[2].available = false;
        let queue = QueueContext {
            items: &queue_items,
            next_index: Some(1),
        };
        assert_eq!(resolve_up_next(&current, &missing, Some(queue)), None);
    }

    #[test]
    fn countdown_starts_only_near_end_and_fires_once_with_injected_time() {
        let mut autoplay = Autoplay::new(AutoplayPolicy {
            countdown_secs: 10,
            ..AutoplayPolicy::default()
        });
        let next = movie("next.mkv").item;
        autoplay.set_next(Some(next.clone()));

        assert_eq!(autoplay.tick(playing(80.0, 100.0), 1000), None);
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
        assert_eq!(autoplay.tick(playing(94.99, 100.0), 1001), None);
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
        assert_eq!(
            autoplay.tick(playing(95.0, 100.0), 1001),
            Some(AutoplayEvent::Countdown { deadline: 1011 })
        );
        assert_eq!(
            autoplay.state(),
            &AutoplayState::Countdown {
                next: next.clone(),
                deadline: 1011
            }
        );
        assert_eq!(autoplay.tick(playing(96.0, 100.0), 1005), None);
        assert_eq!(
            autoplay.tick(playing(96.0, 100.0), 1011),
            Some(AutoplayEvent::Play(next))
        );
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
        assert_eq!(autoplay.tick(playing(96.0, 100.0), 1012), None);
    }

    #[test]
    fn pause_seek_back_and_target_change_cancel_countdown() {
        let mut autoplay = Autoplay::new(AutoplayPolicy::default());
        let next = movie("next.mkv").item;
        autoplay.set_next(Some(next.clone()));
        autoplay.tick(playing(96.0, 100.0), 1000);

        let paused = Progress {
            position: 97.0,
            duration: 100.0,
            paused: true,
        };
        assert_eq!(autoplay.tick(paused, 1001), Some(AutoplayEvent::Cancelled));

        autoplay.tick(playing(97.0, 100.0), 1002);
        assert!(
            matches!(autoplay.state(), AutoplayState::Countdown { .. }),
            "near end restarts the countdown"
        );
        assert_eq!(
            autoplay.tick(playing(20.0, 100.0), 1003),
            Some(AutoplayEvent::Cancelled)
        );
        assert_eq!(autoplay.state(), &AutoplayState::Idle);

        autoplay.tick(playing(97.0, 100.0), 1004);
        let other = movie("other.mkv").item;
        assert_eq!(
            autoplay.set_next(Some(other)),
            Some(AutoplayEvent::Cancelled)
        );
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
        autoplay.set_next(None);
        assert_eq!(autoplay.tick(playing(99.0, 100.0), 1007), None);
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
    }

    #[test]
    fn play_now_cancel_and_disable_are_host_driven() {
        let mut autoplay = Autoplay::new(AutoplayPolicy::default());
        let next = movie("next.mkv").item;
        autoplay.set_next(Some(next.clone()));
        assert_eq!(
            autoplay.act(Action::PlayNow),
            None,
            "nothing to play when idle"
        );
        autoplay.tick(playing(96.0, 100.0), 1000);
        assert_eq!(
            autoplay.act(Action::PlayNow),
            Some(AutoplayEvent::Play(next.clone()))
        );
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
        assert_eq!(autoplay.pending(), None);

        autoplay.set_next(Some(next.clone()));
        autoplay.tick(playing(96.0, 100.0), 1001);
        assert_eq!(autoplay.act(Action::Cancel), Some(AutoplayEvent::Cancelled));
        assert_eq!(autoplay.act(Action::Cancel), None);

        autoplay.tick(playing(96.0, 100.0), 1002);
        assert_eq!(
            autoplay.act(Action::Disable),
            Some(AutoplayEvent::Cancelled)
        );
        assert!(!autoplay.policy.enabled);
        autoplay.set_next(Some(next));
        assert_eq!(autoplay.tick(playing(99.0, 100.0), 1004), None);
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
    }

    #[test]
    fn missing_target_never_counts_down_and_unknown_duration_is_safe() {
        let mut autoplay = Autoplay::new(AutoplayPolicy::default());
        assert_eq!(autoplay.tick(playing(99.0, 100.0), 1000), None);
        autoplay.set_next(Some(movie("next.mkv").item));
        assert_eq!(autoplay.tick(playing(99.0, 0.0), 1001), None);
        assert_eq!(autoplay.tick(playing(99.0, -1.0), 1002), None);
        assert_eq!(autoplay.state(), &AutoplayState::Idle);
    }

    #[test]
    fn policy_reads_optional_settings_extras_without_schema_change() {
        let defaults = AutoplayPolicy::from_settings(&Settings::default());
        assert_eq!(defaults, AutoplayPolicy::default());

        let mut settings = Settings::default();
        settings
            .extras
            .insert("autoplay_enabled".into(), serde_json::json!(false));
        settings
            .extras
            .insert("autoplay_countdown_secs".into(), serde_json::json!(25));
        settings
            .extras
            .insert("autoplay_threshold_secs".into(), serde_json::json!(12.5));
        assert_eq!(
            AutoplayPolicy::from_settings(&settings),
            AutoplayPolicy {
                enabled: false,
                countdown_secs: 25,
                threshold_secs: 12.5,
            }
        );

        settings
            .extras
            .insert("autoplay_countdown_secs".into(), serde_json::json!(-5));
        settings
            .extras
            .insert("autoplay_threshold_secs".into(), serde_json::json!("bad"));
        let policy = AutoplayPolicy::from_settings(&settings);
        assert_eq!(policy.countdown_secs, 0);
        assert_eq!(
            policy.threshold_secs,
            AutoplayPolicy::default().threshold_secs
        );
    }
}
