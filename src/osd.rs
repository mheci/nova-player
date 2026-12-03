//! UI-free OSD/status model.
//!
//! The front end owns the clock: every method takes an injected `Instant`, so
//! rendering just asks [`OsdState::current`] and expiry is deterministic. This
//! module holds no GPUI/win32 state and never touches playback.

use std::collections::VecDeque;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::player;

/// Default lifetime of a transient message.
pub const DEFAULT_DURATION: Duration = Duration::from_millis(1800);
/// Errors stay on screen longer than ordinary feedback.
pub const ERROR_DURATION: Duration = Duration::from_millis(3200);
/// Maximum number of simultaneous messages (oldest/least important are evicted).
pub const MAX_MESSAGES: usize = 4;
/// Maximum number of characters in a sanitized title or subtitle.
pub const MAX_TEXT_LEN: usize = 256;
/// Bursts of distinct low-priority messages closer than this are dropped.
const MIN_POST_INTERVAL: Duration = Duration::from_millis(30);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsdKind {
    Info,
    Warn,
    Error,
}

/// One channel keeps at most one live message: repeated feedback refreshes or
/// replaces it instead of stacking copies over the video.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Channel {
    Message,
    Seek,
    Volume,
    Speed,
    Track,
    Screenshot,
    Loop,
    Fullscreen,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OsdMessage {
    pub title: String,
    pub subtitle: Option<String>,
    pub kind: OsdKind,
    /// Clock value supplied by the caller when the message was posted.
    pub created_at: Instant,
    pub duration: Duration,
    channel: Channel,
}

impl OsdMessage {
    pub fn expires_at(&self) -> Instant {
        self.created_at
            .checked_add(self.duration)
            .unwrap_or(self.created_at)
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.expires_at()
    }
}

/// A set (or partially set) A-B loop, expressed in media time.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ABLoop {
    pub a: f64,
    pub b: Option<f64>,
}

#[derive(Debug)]
pub struct OsdState {
    messages: VecDeque<OsdMessage>,
    last_post_at: Option<Instant>,
}

impl Default for OsdState {
    fn default() -> Self {
        Self::new()
    }
}

impl OsdState {
    pub fn new() -> Self {
        Self {
            messages: VecDeque::new(),
            last_post_at: None,
        }
    }

    /// Post an arbitrary message. Use the feedback methods below for commands
    /// that should coalesce with earlier feedback of the same kind.
    pub fn post(
        &mut self,
        title: &str,
        subtitle: Option<&str>,
        kind: OsdKind,
        duration: Duration,
        now: Instant,
    ) {
        self.push(Channel::Message, title, subtitle, kind, duration, now);
    }

    /// Seek feedback: `position / duration` with percent and optional relative delta.
    pub fn seek(&mut self, position: f64, duration: f64, delta: Option<f64>, now: Instant) {
        let (title, subtitle) = format_seek(position, duration, delta);
        self.push(
            Channel::Seek,
            &title,
            subtitle.as_deref(),
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    /// Volume or mute feedback (muting wins over the numeric level).
    pub fn volume(&mut self, volume: f64, muted: bool, now: Instant) {
        let (title, subtitle) = format_volume(volume, muted);
        self.push(
            Channel::Volume,
            &title,
            subtitle.as_deref(),
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    pub fn speed(&mut self, speed: f64, now: Instant) {
        let text = format_speed(speed);
        self.push(
            Channel::Speed,
            "Speed",
            Some(&text),
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    pub fn audio_track(&mut self, label: &str, now: Instant) {
        self.track("Audio", label, now);
    }

    pub fn subtitle_track(&mut self, label: &str, now: Instant) {
        self.track("Subtitles", label, now);
    }

    pub fn chapter(&mut self, label: &str, index: usize, total: usize, now: Instant) {
        let subtitle = format!("{index}/{total} {label}");
        self.track("Chapter", &subtitle, now);
    }

    fn track(&mut self, title: &str, label: &str, now: Instant) {
        self.push(
            Channel::Track,
            title,
            Some(label),
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    pub fn screenshot(&mut self, path: &Path, now: Instant) {
        let text = path.to_string_lossy();
        self.push(
            Channel::Screenshot,
            "Screenshot saved",
            Some(&text),
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    /// `None` turns the loop off; `b: None` means the A point is set, waiting for B.
    pub fn ab_loop(&mut self, state: Option<ABLoop>, now: Instant) {
        let (title, subtitle) = format_ab_loop(state);
        self.push(
            Channel::Loop,
            &title,
            subtitle.as_deref(),
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    pub fn fullscreen(&mut self, enabled: bool, now: Instant) {
        let title = if enabled { "Fullscreen" } else { "Windowed" };
        let hint = enabled.then_some("F11 to exit");
        self.push(
            Channel::Fullscreen,
            title,
            hint,
            OsdKind::Info,
            DEFAULT_DURATION,
            now,
        );
    }

    fn push(
        &mut self,
        channel: Channel,
        title: &str,
        subtitle: Option<&str>,
        kind: OsdKind,
        duration: Duration,
        now: Instant,
    ) {
        self.prune(now);
        let title = sanitize(title);
        if title.is_empty() {
            return;
        }
        let subtitle = subtitle.map(sanitize).filter(|text| !text.is_empty());

        if let Some(index) = self.messages.iter().position(|m| m.channel == channel) {
            let slot = &mut self.messages[index];
            if slot.title == title && slot.subtitle == subtitle && slot.kind == kind {
                // Exact repeat: refresh the deadline without adding a message.
                slot.created_at = now;
                slot.duration = duration;
                return;
            }
            if channel != Channel::Message {
                // Repeated feedback: replace in place. The original deadline is
                // kept so a burst of updates cannot pin the OSD on screen.
                slot.title = title;
                slot.subtitle = subtitle;
                slot.kind = kind;
                return;
            }
            // Distinct arbitrary messages are independent, even on the same channel.
        }

        if self.messages.len() >= MAX_MESSAGES {
            // Rate limit only low-priority bursts; warnings and errors win.
            if kind == OsdKind::Info
                && self
                    .last_post_at
                    .is_some_and(|at| now.saturating_duration_since(at) < MIN_POST_INTERVAL)
            {
                return;
            }
            self.evict_one();
        }
        let message = OsdMessage {
            title,
            subtitle,
            kind,
            created_at: now,
            duration,
            channel,
        };
        if kind == OsdKind::Info {
            self.messages.push_back(message);
        } else {
            // Warnings and errors take over the display immediately.
            self.messages.push_front(message);
        }
        self.last_post_at = Some(now);
    }

    fn evict_one(&mut self) {
        let index = self
            .messages
            .iter()
            .position(|m| m.kind == OsdKind::Info)
            .or_else(|| self.messages.iter().position(|m| m.kind == OsdKind::Warn))
            .unwrap_or(0);
        self.messages.remove(index);
    }

    fn prune(&mut self, now: Instant) {
        self.messages.retain(|message| !message.is_expired(now));
    }

    /// Whether anything should currently be drawn.
    pub fn visible(&mut self, now: Instant) -> bool {
        self.prune(now);
        !self.messages.is_empty()
    }

    /// The message to draw, with expired entries removed first.
    pub fn current(&mut self, now: Instant) -> Option<&OsdMessage> {
        self.prune(now);
        self.messages.front()
    }

    /// Remove the front message immediately.
    pub fn dismiss(&mut self) {
        self.messages.pop_front();
    }

    /// Remove all messages (persistent state such as an A-B loop is not owned here).
    pub fn clear(&mut self) {
        self.messages.clear();
        self.last_post_at = None;
    }
}

/// Strip control characters and bound the text to [`MAX_TEXT_LEN`] characters.
fn sanitize(text: &str) -> String {
    let mut out = String::new();
    let mut count = 0usize;
    for ch in text.chars() {
        if count == MAX_TEXT_LEN {
            break;
        }
        let ch = if ch.is_control() { ' ' } else { ch };
        if ch.is_whitespace() && out.chars().last().is_some_and(char::is_whitespace) {
            continue;
        }
        out.push(ch);
        count += 1;
    }
    out.trim().to_owned()
}

/// `h:mm:ss / h:mm:ss`, with percent and signed delta as the subtitle.
pub fn format_seek(position: f64, duration: f64, delta: Option<f64>) -> (String, Option<String>) {
    let title = format!(
        "{} / {}",
        player::format_time(position),
        player::format_time(duration)
    );
    let percent = seek_percent(position, duration).map(|value| format!("{value}%"));
    let delta = delta
        .filter(|value| value.is_finite() && *value != 0.0)
        .map(format_delta);
    let subtitle = match (percent, delta) {
        (Some(percent), Some(delta)) => Some(format!("{percent} {delta}")),
        (Some(only), None) | (None, Some(only)) => Some(only),
        (None, None) => None,
    };
    (title, subtitle)
}

fn seek_percent(position: f64, duration: f64) -> Option<u16> {
    if !position.is_finite() || !duration.is_finite() || duration <= 0.0 {
        return None;
    }
    Some((position / duration * 100.0).clamp(0.0, 100.0).round() as u16)
}

/// Signed `h:mm:ss`, reusing the player's time formatter.
fn format_delta(delta: f64) -> String {
    let sign = if delta < 0.0 { '-' } else { '+' };
    format!("{sign}{}", player::format_time(delta.abs()))
}

pub fn format_volume(volume: f64, muted: bool) -> (String, Option<String>) {
    if muted {
        return ("Muted".into(), None);
    }
    let percent = if volume.is_finite() {
        (volume.clamp(0.0, 1.0) * 100.0).round() as u16
    } else {
        0
    };
    ("Volume".into(), Some(format!("{percent}%")))
}

/// native-style speed chip text (same rounding as the HUD).
pub fn format_speed(speed: f64) -> String {
    if !speed.is_finite() {
        return "--x".into();
    }
    let rounded = (speed * 100.0).round() / 100.0;
    if (rounded - rounded.round()).abs() < f64::EPSILON {
        format!("{rounded:.0}x")
    } else {
        format!("{rounded:.2}x")
    }
}

pub fn format_ab_loop(state: Option<ABLoop>) -> (String, Option<String>) {
    let subtitle = match state {
        None => "Off".into(),
        Some(ABLoop { a, b: None }) => format!("A {} · set B", player::format_time(a)),
        Some(ABLoop { a, b: Some(b) }) => {
            format!("{} – {}", player::format_time(a), player::format_time(b))
        }
    };
    ("A-B loop".into(), Some(subtitle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t0() -> Instant {
        Instant::now()
    }

    #[test]
    fn messages_expire_and_are_pruned() {
        let mut osd = OsdState::new();
        let now = t0();
        osd.post("First", None, OsdKind::Info, Duration::from_secs(2), now);
        assert!(osd.visible(now));
        assert!(osd.visible(now + Duration::from_secs(1)));
        assert!(!osd.visible(now + Duration::from_secs(2)));

        osd.post(
            "Second",
            None,
            OsdKind::Info,
            Duration::from_secs(2),
            now + Duration::from_secs(3),
        );
        let shown = osd.current(now + Duration::from_secs(3)).unwrap();
        assert_eq!(shown.title, "Second");
    }

    #[test]
    fn dedup_refreshes_deadline_and_coalesce_replaces_in_place() {
        let mut osd = OsdState::new();
        let now = t0();
        osd.post(
            "Same",
            Some("text"),
            OsdKind::Info,
            Duration::from_secs(2),
            now,
        );
        osd.post(
            "Same",
            Some("text"),
            OsdKind::Info,
            Duration::from_secs(2),
            now + Duration::from_secs(1),
        );
        assert_eq!(osd.messages.len(), 1);
        assert!(osd.visible(now + Duration::from_secs(2)));
        assert!(!osd.visible(now + Duration::from_secs(3)));

        let start = t0();
        osd.seek(10.0, 100.0, None, start);
        osd.seek(20.0, 100.0, Some(5.0), start + Duration::from_millis(10));
        assert_eq!(osd.messages.len(), 1);
        let shown = osd.current(start + Duration::from_millis(10)).unwrap();
        assert_eq!(shown.title, "0:20 / 1:40");
        assert_eq!(shown.subtitle.as_deref(), Some("20% +0:05"));
        // Replaced feedback keeps the original deadline instead of pinning it.
        assert!(!osd.visible(start + DEFAULT_DURATION));
    }

    #[test]
    fn queue_is_bounded_and_rate_limited_but_errors_survive() {
        let mut osd = OsdState::new();
        let now = t0();
        osd.seek(1.0, 20.0, None, now);
        osd.volume(0.5, false, now);
        osd.speed(1.0, now);
        osd.audio_track("English", now);
        // Full queue plus a too-soon distinct message: rate limited away.
        osd.screenshot(Path::new("shot.png"), now);
        assert!(osd.messages.iter().all(|m| m.title != "Screenshot saved"));
        assert_eq!(osd.messages.len(), MAX_MESSAGES);

        // Enough time later the screenshot is accepted and the oldest info goes.
        let later = now + Duration::from_secs(1);
        osd.screenshot(Path::new("shot.png"), later);
        assert!(osd.messages.iter().any(|m| m.title == "Screenshot saved"));
        assert_eq!(osd.messages.len(), MAX_MESSAGES);

        osd.post("Boom", None, OsdKind::Error, ERROR_DURATION, later);
        assert!(osd.messages.iter().any(|m| m.title == "Boom"));
        assert!(osd.messages.len() <= MAX_MESSAGES);
        assert_eq!(osd.current(later).unwrap().kind, OsdKind::Error);
    }

    #[test]
    fn sanitization_removes_controls_and_bounds_length() {
        let clean = sanitize("  hel\tlo\nwo\u{7}\u{1b}[31mrld\u{0}  ");
        assert_eq!(clean, "hel lo wo [31mrld");
        assert!(!clean.chars().any(char::is_control));

        let long = "x".repeat(MAX_TEXT_LEN * 2);
        assert_eq!(sanitize(&long).chars().count(), MAX_TEXT_LEN);
        assert_eq!(sanitize("\n\t\r"), "");
    }

    #[test]
    fn seek_and_volume_formatting() {
        assert_eq!(
            format_seek(65.0, 130.0, Some(5.0)),
            ("1:05 / 2:10".into(), Some("50% +0:05".into()))
        );
        assert_eq!(
            format_seek(200.0, 100.0, Some(-1.0)),
            ("3:20 / 1:40".into(), Some("100% -0:01".into()))
        );
        assert_eq!(
            format_seek(5.0, f64::NAN, None),
            ("0:05 / --:--".into(), None)
        );
        assert_eq!(
            format_volume(0.5, false),
            ("Volume".into(), Some("50%".into()))
        );
        assert_eq!(format_volume(0.5, true), ("Muted".into(), None));
        assert_eq!(format_speed(1.0), "1x");
        assert_eq!(format_speed(1.5), "1.50x");
    }

    #[test]
    fn no_stale_messages_after_dismiss_clear_or_expiry() {
        let mut osd = OsdState::new();
        let now = t0();
        osd.post("Old", None, OsdKind::Info, Duration::from_millis(10), now);
        osd.post("New", None, OsdKind::Info, Duration::from_secs(2), now);
        osd.dismiss();
        assert_eq!(osd.current(now).unwrap().title, "New");
        osd.clear();
        assert!(!osd.visible(now));
        assert!(osd.current(now).is_none());

        osd.post("Gone", None, OsdKind::Info, Duration::from_millis(10), now);
        assert!(!osd.visible(now + Duration::from_millis(10)));
        osd.post(
            "Fresh",
            None,
            OsdKind::Info,
            Duration::from_secs(1),
            now + Duration::from_millis(10),
        );
        assert_eq!(
            osd.current(now + Duration::from_millis(10)).unwrap().title,
            "Fresh"
        );
    }

    #[test]
    fn all_feedback_channels_emit_text() {
        let mut osd = OsdState::new();
        let now = t0();
        type Poster = fn(&mut OsdState, Instant);
        let cases: [(Poster, &str); 8] = [
            (|o, t| o.seek(1.0, 4.0, None, t), "0:01 / 0:04"),
            (|o, t| o.volume(0.25, false, t), "Volume"),
            (|o, t| o.speed(2.0, t), "Speed"),
            (|o, t| o.audio_track("English", t), "Audio"),
            (|o, t| o.subtitle_track("Off", t), "Subtitles"),
            (|o, t| o.chapter("Intro", 1, 3, t), "Chapter"),
            (
                |o, t| o.screenshot(Path::new("shot.png"), t),
                "Screenshot saved",
            ),
            (|o, t| o.fullscreen(true, t), "Fullscreen"),
        ];
        for (post, title) in cases {
            osd.clear();
            post(&mut osd, now);
            let shown = osd.current(now).unwrap();
            assert_eq!(shown.title, title);
            assert!(shown.subtitle.is_some(), "{title} has no subtitle");
        }

        osd.clear();
        osd.ab_loop(Some(ABLoop { a: 5.0, b: None }), now);
        assert_eq!(
            osd.current(now).unwrap().subtitle.as_deref(),
            Some("A 0:05 · set B")
        );
        osd.ab_loop(
            Some(ABLoop {
                a: 5.0,
                b: Some(10.0),
            }),
            now,
        );
        assert_eq!(
            osd.current(now).unwrap().subtitle.as_deref(),
            Some("0:05 – 0:10")
        );
        osd.ab_loop(None, now);
        assert_eq!(osd.current(now).unwrap().subtitle.as_deref(), Some("Off"));
    }
}
