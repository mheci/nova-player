//! UI-free update notification model.
//!
//! Turns the inspection plans produced by [`crate::update_check`] into a small
//! state machine, a queue of sanitized banners and host-facing *effects*. It
//! never fetches, downloads, installs, executes or renders anything: the host
//! owns the clock, the transport, the browser/shell and the persisted bytes.
//! Stale results are rejected by correlating every request with a token.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::osd::{self, OsdKind};
use crate::update_check::{
    self, CheckPolicy, CheckResult, ReleasePreference, UpdateError, UpdatePlan, CHECK_INTERVAL_SECS,
};

/// Bounds for every string that can reach the screen or the clipboard.
pub const MAX_TITLE_LEN: usize = 120;
pub const MAX_BODY_LEN: usize = 360;
pub const MAX_NOTES_LEN: usize = 1200;
/// How much of the input is scanned before giving up on a huge payload.
const MAX_INPUT_SCAN: usize = 8192;
const MAX_TAG_LEN: usize = 128;

pub const MAX_BANNERS: usize = 4;
pub const DEFAULT_BANNER_DURATION: Duration = Duration::from_secs(12);
pub const ERROR_BANNER_DURATION: Duration = Duration::from_secs(20);

/// Host-supplied clock. `instant` drives banner lifetimes (matching OSD), while
/// `unix_secs` drives policy and persistence. Nothing here reads a real clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timestamp {
    pub instant: Instant,
    pub unix_secs: u64,
}

impl Timestamp {
    pub fn new(instant: Instant, unix_secs: u64) -> Self {
        Self { instant, unix_secs }
    }
}

/// Banner priority. Maps onto the existing OSD channels without importing GPUI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Info,
    Warning,
    Error,
}

impl Severity {
    pub fn osd_kind(self) -> OsdKind {
        match self {
            Self::Info => OsdKind::Info,
            Self::Warning => OsdKind::Warn,
            Self::Error => OsdKind::Error,
        }
    }
}

/// The only user actions the model knows. There is deliberately no install or
/// execute action: reaching "ready to install" never launches anything.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    CheckNow,
    RemindLater,
    DismissVersion,
    OpenReleasePage,
    CopyVersionInfo,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Self::CheckNow => "Check now",
            Self::RemindLater => "Remind me later",
            Self::DismissVersion => "Skip this version",
            Self::OpenReleasePage => "View release",
            Self::CopyVersionInfo => "Copy version info",
        }
    }
}

/// One notification. Text is already sanitized and bounded by [`NotificationQueue::post`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Banner {
    pub id: u64,
    pub severity: Severity,
    pub title: String,
    pub body: String,
    pub actions: Vec<Action>,
    pub created_at: Instant,
    pub duration: Duration,
}

impl Banner {
    pub fn expires_at(&self) -> Instant {
        self.created_at
            .checked_add(self.duration)
            .unwrap_or(self.created_at)
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at()
    }
}

/// Bounded FIFO of banners with host-driven auto-dismissal.
#[derive(Debug)]
pub struct NotificationQueue {
    banners: VecDeque<Banner>,
    next_id: u64,
}

impl Default for NotificationQueue {
    fn default() -> Self {
        Self::new()
    }
}

impl NotificationQueue {
    pub fn new() -> Self {
        Self {
            banners: VecDeque::new(),
            next_id: 0,
        }
    }

    /// Post a sanitized banner and return its id (used to dismiss it later).
    pub fn post(
        &mut self,
        severity: Severity,
        title: &str,
        body: &str,
        actions: Vec<Action>,
        duration: Duration,
        now: Timestamp,
    ) -> u64 {
        let title = plain_text(title, MAX_TITLE_LEN);
        if title.is_empty() {
            return 0;
        }
        let body = plain_text(body, MAX_BODY_LEN);
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        if self.banners.len() >= MAX_BANNERS {
            self.banners.pop_front();
        }
        self.banners.push_back(Banner {
            id,
            severity,
            title,
            body,
            actions,
            created_at: now.instant,
            duration,
        });
        id
    }

    /// Newest live banner. Expired entries are skipped even if the host has not
    /// called `tick` yet, so a stale banner is never rendered.
    pub fn current(&self, now: Timestamp) -> Option<&Banner> {
        self.banners
            .iter()
            .rev()
            .find(|banner| !banner.is_expired(now.instant))
    }

    pub fn visible(&self, now: Timestamp) -> bool {
        self.current(now).is_some()
    }

    /// Remove one banner by id. Returns whether it was present.
    pub fn dismiss(&mut self, id: u64) -> bool {
        let Some(index) = self.banners.iter().position(|banner| banner.id == id) else {
            return false;
        };
        self.banners.remove(index).is_some()
    }

    pub fn clear(&mut self) {
        self.banners.clear();
    }

    pub fn is_empty(&self) -> bool {
        self.banners.is_empty()
    }

    pub fn len(&self) -> usize {
        self.banners.len()
    }

    /// Feed the live banners into the existing UI-free OSD model. The host can
    /// then draw `osd.current(now)` as usual. Returns how many were published.
    pub fn publish_to_osd(&self, osd: &mut osd::OsdState, now: Timestamp) -> usize {
        let mut count = 0;
        for banner in self
            .banners
            .iter()
            .rev()
            .filter(|b| !b.is_expired(now.instant))
        {
            osd.post(
                &banner.title,
                Some(&banner.body),
                banner.severity.osd_kind(),
                banner.duration,
                now.instant,
            );
            count += 1;
        }
        count
    }

    fn prune(&mut self, now: Instant) {
        self.banners.retain(|banner| !banner.is_expired(now));
    }
}

/// Reflects host-driven activity. `plan` is the last inspected update, kept
/// through the metadata phase so the host can still show version information.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UpdateState {
    Idle,
    Checking {
        token: u64,
    },
    /// Host-reported metadata work; this model never starts a download itself.
    DownloadingMetadata {
        plan: UpdatePlan,
        token: u64,
    },
    /// Host-reported download in progress.
    Downloading {
        plan: UpdatePlan,
    },
    Available {
        plan: UpdatePlan,
    },
    ReadyToInstall {
        plan: UpdatePlan,
    },
    UpToDate,
    Error {
        error: UpdateError,
    },
}

/// Side effects the host must perform. No download, install or execute variant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Effect {
    CheckRequested {
        token: u64,
        policy: CheckPolicy,
        preference: ReleasePreference,
    },
    OpenReleasePage {
        url: String,
    },
    CopyVersionInfo {
        text: String,
    },
}

/// Tunables. Defaults favor a quiet app: a delayed startup probe, the same
/// 24-hour throttle as [`crate::update_check`] and exponential error backoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NotificationPolicy {
    pub startup_delay: Duration,
    pub check_interval: Duration,
    pub snooze_duration: Duration,
    pub backoff_base: Duration,
    pub backoff_max: Duration,
    pub preference: ReleasePreference,
}

impl Default for NotificationPolicy {
    fn default() -> Self {
        Self {
            startup_delay: Duration::from_secs(30),
            check_interval: Duration::from_secs(CHECK_INTERVAL_SECS),
            snooze_duration: Duration::from_secs(6 * 60 * 60),
            backoff_base: Duration::from_secs(60),
            backoff_max: Duration::from_secs(CHECK_INTERVAL_SECS),
            preference: ReleasePreference::default(),
        }
    }
}

/// The subset that survives a restart. Store this with the app settings; the
/// model itself performs no file I/O.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PersistedUpdateState {
    pub ignored_versions: Vec<String>,
    pub last_check_unix_secs: Option<u64>,
    pub snooze_until_unix_secs: Option<u64>,
    pub snoozed_version: Option<String>,
    pub consecutive_failures: u32,
}

/// Pure notification state machine. All time comes from [`Timestamp`] arguments.
#[derive(Debug)]
pub struct UpdateNotifier {
    policy: NotificationPolicy,
    state: UpdateState,
    queue: NotificationQueue,
    ignored_versions: Vec<String>,
    last_check_unix_secs: Option<u64>,
    snooze_until_unix_secs: Option<u64>,
    snoozed_version: Option<String>,
    consecutive_failures: u32,
    next_check_unix_secs: Option<u64>,
    last_error_banner_unix_secs: Option<u64>,
    release_notes: String,
    announced_version: Option<String>,
    current_banner_id: Option<u64>,
    token: u64,
}

impl UpdateNotifier {
    pub fn new(policy: NotificationPolicy) -> Self {
        Self::with_persisted(policy, PersistedUpdateState::default())
    }

    pub fn with_persisted(policy: NotificationPolicy, persisted: PersistedUpdateState) -> Self {
        let mut notifier = Self {
            policy,
            state: UpdateState::Idle,
            queue: NotificationQueue::new(),
            ignored_versions: Vec::new(),
            last_check_unix_secs: None,
            snooze_until_unix_secs: None,
            snoozed_version: None,
            consecutive_failures: 0,
            next_check_unix_secs: None,
            last_error_banner_unix_secs: None,
            release_notes: String::new(),
            announced_version: None,
            current_banner_id: None,
            token: 0,
        };
        notifier.restore(&persisted);
        notifier
    }

    pub fn restore(&mut self, persisted: &PersistedUpdateState) {
        self.ignored_versions
            .clone_from(&persisted.ignored_versions);
        self.last_check_unix_secs = persisted.last_check_unix_secs;
        self.snooze_until_unix_secs = persisted.snooze_until_unix_secs;
        self.snoozed_version.clone_from(&persisted.snoozed_version);
        self.consecutive_failures = persisted.consecutive_failures;
    }

    pub fn snapshot(&self) -> PersistedUpdateState {
        PersistedUpdateState {
            ignored_versions: self.ignored_versions.clone(),
            last_check_unix_secs: self.last_check_unix_secs,
            snooze_until_unix_secs: self.snooze_until_unix_secs,
            snoozed_version: self.snoozed_version.clone(),
            consecutive_failures: self.consecutive_failures,
        }
    }

    pub fn state(&self) -> &UpdateState {
        &self.state
    }

    pub fn plan(&self) -> Option<&UpdatePlan> {
        match &self.state {
            UpdateState::DownloadingMetadata { plan, .. }
            | UpdateState::Available { plan }
            | UpdateState::ReadyToInstall { plan } => Some(plan),
            _ => None,
        }
    }

    pub fn queue(&self) -> &NotificationQueue {
        &self.queue
    }

    pub fn next_check_unix_secs(&self) -> Option<u64> {
        self.next_check_unix_secs
    }

    pub fn policy(&self) -> &NotificationPolicy {
        &self.policy
    }

    /// Supply release notes from the host (the releases payload has no body in
    /// [`crate::update_check::UpdatePlan`]). They are stored as plain text only.
    pub fn set_release_notes(&mut self, notes: &str) {
        self.release_notes = sanitize_release_notes(notes);
    }

    /// Arm the delayed startup check. A recent check or an active error backoff
    /// pushes the first automatic check out instead of probing on every launch.
    pub fn startup(&mut self, now: Timestamp) -> Option<u64> {
        let delay = self.policy.startup_delay.as_secs();
        let mut due = now.unix_secs.saturating_add(delay);
        if let Some(last) = self.last_check_unix_secs {
            due = due.max(last.saturating_add(self.policy.check_interval.as_secs()));
        }
        if self.consecutive_failures > 0 {
            due = due.max(now.unix_secs.saturating_add(self.backoff().as_secs()));
        }
        self.next_check_unix_secs = Some(due);
        Some(due)
    }

    /// Auto-dismiss banners, re-announce an update after a snooze and request a
    /// due background check. The host calls this on its UI tick.
    pub fn tick(&mut self, now: Timestamp) -> Vec<Effect> {
        self.queue.prune(now.instant);
        let mut effects = Vec::new();
        if matches!(self.state, UpdateState::Available { .. }) {
            self.announce_available(now);
        }
        if !matches!(
            self.state,
            UpdateState::Checking { .. } | UpdateState::DownloadingMetadata { .. }
        ) && self
            .next_check_unix_secs
            .is_some_and(|due| now.unix_secs >= due)
        {
            if let Some(effect) = self.start_check(now, false) {
                effects.push(effect);
            }
        }
        effects
    }

    /// Manual check: bypasses the throttle and backoff, but never overlaps an
    /// in-flight check or metadata phase.
    pub fn check_now(&mut self, now: Timestamp) -> Option<Effect> {
        self.start_check(now, true)
    }

    /// Report the outcome of a `CheckRequested`. A token from an older request
    /// (or a late answer after a state change) is discarded silently.
    pub fn finish_check(
        &mut self,
        now: Timestamp,
        token: u64,
        result: Result<CheckResult, UpdateError>,
    ) -> Vec<Effect> {
        if !matches!(&self.state, UpdateState::Checking { token: active } if *active == token) {
            return Vec::new();
        }
        match result {
            Ok(CheckResult::Throttled {
                next_allowed_unix_secs,
            }) => {
                self.state = UpdateState::Idle;
                self.next_check_unix_secs = Some(next_allowed_unix_secs);
            }
            Ok(CheckResult::Checked(plan)) => {
                self.consecutive_failures = 0;
                self.last_error_banner_unix_secs = None;
                self.next_check_unix_secs = Some(
                    now.unix_secs
                        .saturating_add(self.policy.check_interval.as_secs()),
                );
                if !plan.update_available || self.is_ignored(&plan) {
                    self.state = UpdateState::UpToDate;
                    self.announced_version = None;
                } else {
                    let version = plan.latest.canonical();
                    if self.snoozed_version.as_deref() != Some(version.as_str()) {
                        self.snooze_until_unix_secs = None;
                        self.snoozed_version = None;
                    }
                    self.state = UpdateState::Available { plan };
                    self.announce_available(now);
                }
            }
            Err(error) => {
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let delay = self.backoff().as_secs();
                self.next_check_unix_secs = Some(now.unix_secs.saturating_add(delay));
                self.state = UpdateState::Error { error };
                self.announced_version = None;
                self.announce_error(now, error);
            }
        }
        Vec::new()
    }

    /// Host reports that it started fetching metadata. The token lets a late
    /// completion be discarded. Returns false unless an update is available.
    pub fn metadata_started(&mut self, token: u64) -> bool {
        let Some(plan) = self.plan().cloned() else {
            return false;
        };
        self.state = UpdateState::DownloadingMetadata { plan, token };
        true
    }

    /// Host finished preparing the update: reflect it without installing.
    pub fn metadata_finished(&mut self, now: Timestamp, token: u64) -> bool {
        if !matches!(
            &self.state,
            UpdateState::DownloadingMetadata { token: active, .. } if *active == token
        ) {
            return false;
        }
        let UpdateState::DownloadingMetadata { plan, .. } = self.state.clone() else {
            return false;
        };
        self.state = UpdateState::ReadyToInstall { plan };
        self.announced_version = None;
        self.announce_ready(now);
        true
    }

    pub fn metadata_failed(&mut self, now: Timestamp, token: u64, error: UpdateError) -> bool {
        if !matches!(
            &self.state,
            UpdateState::DownloadingMetadata { token: active, .. } if *active == token
        ) {
            return false;
        }
        self.consecutive_failures = self.consecutive_failures.saturating_add(1);
        let delay = self.backoff().as_secs();
        self.next_check_unix_secs = Some(now.unix_secs.saturating_add(delay));
        self.state = UpdateState::Error { error };
        self.announced_version = None;
        self.announce_error(now, error);
        true
    }

    /// Persistently skip the currently offered version.
    pub fn dismiss_version(&mut self, now: Timestamp) -> bool {
        let Some(version) = self.plan().map(|plan| plan.latest.clone()) else {
            return false;
        };
        let mut policy = self.check_policy(false);
        policy.ignore_version(&version);
        self.ignored_versions = policy.ignored_versions;
        self.state = UpdateState::UpToDate;
        self.remove_current_banner(now);
        self.announced_version = None;
        true
    }

    /// Hide this offer until `duration` has elapsed, then re-announce it.
    pub fn remind_later(&mut self, now: Timestamp, duration: Duration) -> bool {
        let Some(plan) = self.plan().cloned() else {
            return false;
        };
        let snooze = if duration.is_zero() {
            self.policy.snooze_duration
        } else {
            duration
        };
        self.snooze_until_unix_secs = Some(now.unix_secs.saturating_add(snooze.as_secs()));
        self.snoozed_version = Some(plan.latest.canonical());
        self.remove_current_banner(now);
        self.announced_version = None;
        true
    }

    /// Emit a validated URL for the host to open. Nothing is opened here.
    pub fn open_release_page(&self, _now: Timestamp) -> Option<Effect> {
        let plan = self.plan()?;
        update_check::validate_release_page(&plan.release_page).ok()?;
        Some(Effect::OpenReleasePage {
            url: plan.release_page.clone(),
        })
    }

    /// Emit bounded, sanitized text for the host to place on the clipboard.
    pub fn copy_version_info(&self, _now: Timestamp) -> Option<Effect> {
        let plan = self.plan()?;
        let mut text = format!(
            "Nova Player {} (current {}, tag {})",
            plan.latest, plan.current, plan.tag
        );
        if update_check::validate_release_page(&plan.release_page).is_ok() {
            text.push_str("\nRelease: ");
            text.push_str(&plan.release_page);
        }
        if !self.release_notes.is_empty() {
            text.push_str("\n\nRelease notes:\n");
            text.push_str(&self.release_notes);
        }
        Some(Effect::CopyVersionInfo {
            text: plain_text(&text, MAX_NOTES_LEN + MAX_BODY_LEN),
        })
    }

    /// Policy snapshot for the host's `update_check::check` call.
    pub fn check_policy(&self, user_initiated: bool) -> CheckPolicy {
        CheckPolicy {
            last_check_unix_secs: self.last_check_unix_secs,
            ignored_versions: self.ignored_versions.clone(),
            user_initiated,
        }
    }

    fn start_check(&mut self, now: Timestamp, user_initiated: bool) -> Option<Effect> {
        if matches!(
            self.state,
            UpdateState::Checking { .. } | UpdateState::DownloadingMetadata { .. }
        ) {
            return None;
        }
        self.token = self.token.wrapping_add(1);
        let token = self.token;
        self.state = UpdateState::Checking { token };
        self.last_check_unix_secs = Some(now.unix_secs);
        self.next_check_unix_secs = None;
        Some(Effect::CheckRequested {
            token,
            policy: self.check_policy(user_initiated),
            preference: self.policy.preference,
        })
    }

    fn announce_available(&mut self, now: Timestamp) {
        let Some(plan) = self.plan().cloned() else {
            return;
        };
        let version = plan.latest.canonical();
        if self.announced_version.as_deref() == Some(version.as_str()) {
            return;
        }
        if self.snoozed_version.as_deref() == Some(version.as_str())
            && self
                .snooze_until_unix_secs
                .is_some_and(|until| now.unix_secs < until)
        {
            return;
        }
        let mut body = format!(
            "Nova Player {version} is available (current {}).",
            plan.current
        );
        if !self.release_notes.is_empty() {
            body.push(' ');
            body.push_str(&self.release_notes);
        }
        let id = self.queue.post(
            Severity::Info,
            "Update available",
            &body,
            vec![
                Action::OpenReleasePage,
                Action::RemindLater,
                Action::DismissVersion,
                Action::CopyVersionInfo,
            ],
            DEFAULT_BANNER_DURATION,
            now,
        );
        self.current_banner_id = Some(id);
        self.announced_version = Some(version);
    }

    fn announce_ready(&mut self, now: Timestamp) {
        let Some(plan) = self.plan().cloned() else {
            return;
        };
        let id = self.queue.post(
            Severity::Info,
            "Update ready to install",
            &format!(
                "Nova Player {} is prepared. Restart to apply it.",
                plan.latest
            ),
            vec![
                Action::OpenReleasePage,
                Action::DismissVersion,
                Action::CopyVersionInfo,
            ],
            DEFAULT_BANNER_DURATION,
            now,
        );
        self.current_banner_id = Some(id);
        self.announced_version = Some(plan.latest.canonical());
    }

    fn announce_error(&mut self, now: Timestamp, error: UpdateError) {
        if let Some(last) = self.last_error_banner_unix_secs {
            if now.unix_secs.saturating_sub(last) < self.backoff().as_secs() {
                return;
            }
        }
        self.last_error_banner_unix_secs = Some(now.unix_secs);
        let id = self.queue.post(
            Severity::Error,
            "Update check failed",
            &format!("{error}. Nova will try again later."),
            vec![Action::CheckNow, Action::CopyVersionInfo],
            ERROR_BANNER_DURATION,
            now,
        );
        self.current_banner_id = Some(id);
    }

    fn remove_current_banner(&mut self, now: Timestamp) {
        if let Some(id) = self.current_banner_id.take() {
            self.queue.dismiss(id);
        }
        self.queue.prune(now.instant);
    }

    fn is_ignored(&self, plan: &UpdatePlan) -> bool {
        self.check_policy(false)
            .ignored_versions
            .iter()
            .any(|v| v.trim().trim_start_matches(['v', 'V']) == plan.latest.canonical())
    }

    fn backoff(&self) -> Duration {
        let exponent = self.consecutive_failures.saturating_sub(1).min(32);
        let factor = 1u64.checked_shl(exponent).unwrap_or(u64::MAX);
        let secs = self
            .policy
            .backoff_base
            .as_secs()
            .saturating_mul(factor)
            .min(self.policy.backoff_max.as_secs());
        Duration::from_secs(secs)
    }
}

/// Plain-text sanitizer: strips control characters and markup so a host cannot
/// accidentally execute HTML or render Markdown from a release description.
fn plain_text(input: &str, max_chars: usize) -> String {
    let mut out = String::new();
    let mut iter = input.chars();
    let mut scanned = 0usize;
    let mut count = 0usize;
    let mut in_tag = false;
    let mut tag_len = 0usize;
    while let Some(ch) = iter.next() {
        scanned += 1;
        if scanned > MAX_INPUT_SCAN || count >= max_chars {
            break;
        }
        if in_tag {
            tag_len += 1;
            if ch == '>' || tag_len > MAX_TAG_LEN {
                in_tag = false;
            }
            continue;
        }
        if ch == '<'
            && iter
                .clone()
                .next()
                .is_some_and(|next| next.is_ascii_alphabetic() || matches!(next, '/' | '!'))
        {
            in_tag = true;
            tag_len = 0;
            continue;
        }
        // Markdown/Shell-safe: no markup characters survive into plain text.
        if matches!(ch, '*' | '_' | '`' | '#' | '~' | '[' | ']' | '<' | '>') {
            continue;
        }
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch.is_whitespace() && out.ends_with(char::is_whitespace) {
            continue;
        }
        out.push(ch);
        count += 1;
    }
    out.trim().to_owned()
}

/// Bounded, non-executable release notes suitable for a label or clipboard.
pub fn sanitize_release_notes(notes: &str) -> String {
    plain_text(notes, MAX_NOTES_LEN)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::update_check::Version;

    fn base() -> Instant {
        Instant::now()
    }

    fn at(base: Instant, secs: u64) -> Timestamp {
        Timestamp::new(base + Duration::from_secs(secs), 1_700_000_000 + secs)
    }

    fn plan(version: &str) -> UpdatePlan {
        UpdatePlan {
            current: Version::parse("0.2.0").unwrap(),
            latest: Version::parse(version).unwrap(),
            update_available: true,
            tag: format!("v{version}"),
            release_page: "https://github.com/mheci/nova-player/releases/tag/v0.3.0".into(),
            asset: None,
            checksums_url: None,
        }
    }

    fn available() -> UpdateNotifier {
        UpdateNotifier::new(NotificationPolicy::default())
    }

    fn request(notifier: &mut UpdateNotifier, now: Timestamp) -> u64 {
        match notifier.check_now(now).unwrap() {
            Effect::CheckRequested { token, .. } => token,
            other => panic!("unexpected {other:?}"),
        }
    }

    fn offer(notifier: &mut UpdateNotifier, now: Timestamp, token: u64, version: &str) {
        notifier.finish_check(now, token, Ok(CheckResult::Checked(plan(version))));
    }

    #[test]
    fn state_transitions_and_no_install_effects() {
        let t0 = base();
        let mut notifier = available();
        assert_eq!(notifier.state(), &UpdateState::Idle);
        let token = request(&mut notifier, at(t0, 0));
        assert_eq!(notifier.state(), &UpdateState::Checking { token });

        offer(&mut notifier, at(t0, 1), token, "0.3.0");
        assert_eq!(
            notifier.state(),
            &UpdateState::Available {
                plan: plan("0.3.0")
            }
        );
        assert!(notifier.queue().visible(at(t0, 1)));

        assert!(notifier.metadata_started(7));
        assert_eq!(
            notifier.state(),
            &UpdateState::DownloadingMetadata {
                plan: plan("0.3.0"),
                token: 7,
            }
        );
        assert!(notifier.metadata_finished(at(t0, 2), 7));
        assert_eq!(
            notifier.state(),
            &UpdateState::ReadyToInstall {
                plan: plan("0.3.0")
            }
        );
        let banner = notifier.queue().current(at(t0, 2)).unwrap();
        assert_eq!(banner.title, "Update ready to install");
        assert!(!banner.actions.contains(&Action::CheckNow));
        assert!(!banner.actions.contains(&Action::RemindLater));

        // The non-update path reaches UpToDate without emitting a banner.
        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        let mut current = plan("0.2.0");
        current.update_available = false;
        current.asset = None;
        notifier.finish_check(at(t0, 1), token, Ok(CheckResult::Checked(current)));
        assert_eq!(notifier.state(), &UpdateState::UpToDate);
        assert!(notifier.queue().is_empty());
    }

    #[test]
    fn stale_check_and_metadata_results_are_rejected() {
        let t0 = base();
        let mut notifier = available();
        let first = request(&mut notifier, at(t0, 0));
        // A manual check supersedes the in-flight one after a state change.
        notifier.finish_check(at(t0, 1), first, Ok(CheckResult::Checked(plan("0.3.0"))));
        let second = request(&mut notifier, at(t0, 2));
        assert_ne!(first, second);

        // The late answer from the first request must not move the state or
        // replace the banner it legitimately posted.
        notifier.finish_check(at(t0, 3), first, Err(UpdateError::Http));
        assert_eq!(notifier.state(), &UpdateState::Checking { token: second });
        assert_eq!(
            notifier.queue().current(at(t0, 3)).unwrap().title,
            "Update available"
        );

        offer(&mut notifier, at(t0, 4), second, "0.3.0");
        assert!(notifier.metadata_started(9));
        assert!(!notifier.metadata_finished(at(t0, 5), 8));
        assert!(matches!(
            notifier.state(),
            UpdateState::DownloadingMetadata { token: 9, .. }
        ));
        assert!(notifier.metadata_finished(at(t0, 6), 9));
        assert_eq!(
            notifier.state(),
            &UpdateState::ReadyToInstall {
                plan: plan("0.3.0")
            }
        );
    }

    #[test]
    fn snooze_reannounces_and_dismiss_persists() {
        let t0 = base();
        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        offer(&mut notifier, at(t0, 1), token, "0.3.0");
        assert!(notifier.queue().visible(at(t0, 1)));

        assert!(notifier.remind_later(at(t0, 1), Duration::from_secs(3600)));
        assert!(notifier.queue().is_empty());
        assert_eq!(
            notifier.snapshot().snoozed_version.as_deref(),
            Some("0.3.0")
        );
        assert!(notifier.tick(at(t0, 3600)).is_empty());
        assert!(notifier.queue().is_empty());
        notifier.tick(at(t0, 3602));
        assert!(notifier.queue().visible(at(t0, 3602)));
        // No duplicate banner on every tick.
        notifier.tick(at(t0, 3603));
        assert_eq!(notifier.queue().len(), 1);

        assert!(notifier.dismiss_version(at(t0, 3604)));
        assert!(notifier.queue().is_empty());
        assert_eq!(notifier.snapshot().ignored_versions, vec!["0.3.0"]);
        let token = request(&mut notifier, at(t0, 3605));
        offer(&mut notifier, at(t0, 3606), token, "0.3.0");
        assert_eq!(notifier.state(), &UpdateState::UpToDate);
        assert!(notifier.queue().is_empty());
    }

    #[test]
    fn banners_carry_state_specific_actions() {
        let t0 = base();
        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        offer(&mut notifier, at(t0, 1), token, "0.3.0");
        let banner = notifier.queue().current(at(t0, 1)).unwrap();
        assert_eq!(
            banner.actions,
            vec![
                Action::OpenReleasePage,
                Action::RemindLater,
                Action::DismissVersion,
                Action::CopyVersionInfo,
            ]
        );
        assert_eq!(Action::DismissVersion.label(), "Skip this version");

        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        notifier.finish_check(at(t0, 1), token, Err(UpdateError::Http));
        let banner = notifier.queue().current(at(t0, 1)).unwrap();
        assert_eq!(banner.severity, Severity::Error);
        assert_eq!(
            banner.actions,
            vec![Action::CheckNow, Action::CopyVersionInfo]
        );
    }

    #[test]
    fn notes_are_plain_bounded_text() {
        let raw = format!(
            "<script>alert(1)</script>\n# Release\u{1b}[31m **bold** [link](https://evil.example)\u{0}\n{}",
            "a".repeat(MAX_NOTES_LEN * 2)
        );
        let clean = sanitize_release_notes(&raw);
        assert!(clean.chars().count() <= MAX_NOTES_LEN);
        assert!(!clean.chars().any(char::is_control));
        assert!(!clean.contains('<') && !clean.contains('>'));
        assert!(!clean.contains('*') && !clean.contains('[') && !clean.contains('#'));
        assert!(clean.contains("alert(1)"));
        assert_eq!(sanitize_release_notes("\r\n\t\u{7}"), "");
    }

    #[test]
    fn startup_delay_and_twenty_four_hour_throttle() {
        let t0 = base();
        let mut notifier = available();
        assert_eq!(notifier.startup(at(t0, 0)), Some(1_700_000_000 + 30));
        assert!(notifier.tick(at(t0, 29)).is_empty());
        assert!(matches!(
            notifier.tick(at(t0, 30)).as_slice(),
            [Effect::CheckRequested { .. }]
        ));
        assert!(matches!(notifier.state(), UpdateState::Checking { .. }));

        let token = match notifier.state() {
            UpdateState::Checking { token } => *token,
            _ => unreachable!(),
        };
        offer(&mut notifier, at(t0, 31), token, "0.3.0");
        assert_eq!(
            notifier.next_check_unix_secs(),
            Some(1_700_000_000 + 31 + CHECK_INTERVAL_SECS)
        );
        assert!(notifier.dismiss_version(at(t0, 32)));
        assert!(notifier.tick(at(t0, 33)).is_empty());
        // A manual check ignores the throttle.
        assert!(notifier.check_now(at(t0, 34)).is_some());
    }

    #[test]
    fn errors_backoff_and_suppress_repeated_banners() {
        let t0 = base();
        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        notifier.finish_check(at(t0, 1), token, Err(UpdateError::Http));
        assert_eq!(
            notifier.state(),
            &UpdateState::Error {
                error: UpdateError::Http
            }
        );
        assert_eq!(notifier.snapshot().consecutive_failures, 1);
        assert_eq!(
            notifier.next_check_unix_secs(),
            Some(1_700_000_000 + 1 + 60)
        );
        assert_eq!(notifier.queue().len(), 1);

        let token = match notifier.tick(at(t0, 61)).as_slice() {
            [Effect::CheckRequested { token, .. }] => *token,
            other => panic!("unexpected {other:?}"),
        };
        notifier.finish_check(at(t0, 62), token, Err(UpdateError::Http));
        assert_eq!(notifier.snapshot().consecutive_failures, 2);
        assert_eq!(
            notifier.next_check_unix_secs(),
            Some(1_700_000_000 + 62 + 120)
        );
        // The first banner expired on its own and the second was suppressed.
        assert!(notifier.queue().is_empty());

        let token = request(&mut notifier, at(t0, 182));
        offer(&mut notifier, at(t0, 183), token, "0.3.0");
        assert_eq!(notifier.snapshot().consecutive_failures, 0);
    }

    #[test]
    fn banners_publish_to_osd_and_auto_dismiss() {
        let t0 = base();
        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        notifier.finish_check(at(t0, 1), token, Err(UpdateError::NoRelease));
        assert_eq!(
            notifier
                .queue()
                .current(at(t0, 1))
                .unwrap()
                .severity
                .osd_kind(),
            OsdKind::Error
        );

        let mut osd_state = osd::OsdState::new();
        assert_eq!(
            notifier.queue().publish_to_osd(&mut osd_state, at(t0, 1)),
            1
        );
        assert_eq!(
            osd_state.current(at(t0, 1).instant).unwrap().title,
            "Update check failed"
        );
        assert_eq!(
            osd_state.current(at(t0, 1).instant).unwrap().kind,
            OsdKind::Error
        );
        assert!(!osd_state.visible(at(t0, 1).instant + ERROR_BANNER_DURATION));
    }

    #[test]
    fn release_actions_only_use_validated_urls() {
        let t0 = base();
        let mut notifier = available();
        let token = request(&mut notifier, at(t0, 0));
        offer(&mut notifier, at(t0, 1), token, "0.3.0");
        notifier.set_release_notes("<b>Fixed</b> a bug\u{1b}");
        match notifier.open_release_page(at(t0, 1)).unwrap() {
            Effect::OpenReleasePage { url } => assert!(url.starts_with("https://github.com/")),
            other => panic!("unexpected {other:?}"),
        }
        let text = match notifier.copy_version_info(at(t0, 1)).unwrap() {
            Effect::CopyVersionInfo { text } => text,
            other => panic!("unexpected {other:?}"),
        };
        assert!(text.contains("Nova Player 0.3.0 (current 0.2.0"));
        assert!(text.contains("Fixed a bug"));
        assert!(!text.contains('\u{1b}'));

        // A foreign release page is never handed to the host for opening.
        let mut bad = plan("0.3.0");
        bad.release_page = "https://evil.example/release".into();
        let second = request(&mut notifier, at(t0, 2));
        notifier.finish_check(at(t0, 3), second, Ok(CheckResult::Checked(bad)));
        assert!(notifier.open_release_page(at(t0, 3)).is_none());
    }

    #[test]
    fn persisted_state_restores_ignores_snooze_and_backoff() {
        let t0 = base();
        let persisted = PersistedUpdateState {
            ignored_versions: vec!["v0.4.0".into()],
            last_check_unix_secs: Some(1_700_000_000),
            snooze_until_unix_secs: Some(1_700_000_000 + 600),
            snoozed_version: Some("0.4.0".into()),
            consecutive_failures: 3,
        };
        let mut notifier =
            UpdateNotifier::with_persisted(NotificationPolicy::default(), persisted.clone());
        assert_eq!(notifier.snapshot(), persisted);
        assert_eq!(
            notifier.check_policy(false).ignored_versions,
            vec!["v0.4.0"]
        );
        // A snoozed/ignored version stays quiet after restore.
        let token = request(&mut notifier, at(t0, 0));
        offer(&mut notifier, at(t0, 1), token, "0.4.0");
        assert!(notifier.queue().is_empty());
        assert_eq!(notifier.state(), &UpdateState::UpToDate);
    }
}
