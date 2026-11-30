//! UI-free parsing and reduction of mpv JSON IPC events.
//!
//! Nothing here spawns mpv, opens a socket, or touches the GPU: callers feed
//! raw IPC lines (or partial chunks) in and apply the resulting changes to
//! their own front end. All untrusted strings are redacted at parse time, so
//! deriving `Debug` on these types never leaks a path or URL credential.

use crate::mpv::MpvTrack;
use crate::playback_errors::{classify, PlaybackIssue};
use serde_json::Value;

/// Cap on a string copied out of an IPC message.
const MAX_TEXT_BYTES: usize = 512;
/// Cap on tracks copied from one `track-list` value.
const MAX_TRACKS: usize = 128;
/// Cap on an unfinished line before it is dropped as runaway input.
const MAX_PENDING_BYTES: usize = 64 * 1024;

// ---------------------------------------------------------------- properties

/// A validated, typed value for one of the properties Nova observes.
#[derive(Debug, Clone, PartialEq)]
pub enum PropertyValue {
    Pause(bool),
    /// Seconds; always finite and non-negative.
    TimePos(f64),
    /// Seconds; always finite and non-negative.
    Duration(f64),
    /// mpv's 0..=100 scale.
    Volume(f64),
    Mute(bool),
    /// Seconds; finite, positive, clamped to mpv's usable range.
    Speed(f64),
    /// `None` is mpv's `no` track (disabled).
    Aid(Option<i64>),
    /// `None` is mpv's `no` track (disabled).
    Sid(Option<i64>),
    /// `-1` means "no chapter".
    Chapter(i64),
    EofReached(bool),
    /// Redacted, bounded title text.
    MediaTitle(String),
    Tracks(Vec<MpvTrack>),
}

fn as_f64(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .or_else(|| value.as_str().and_then(|s| s.parse().ok()))
}

fn finite_nonneg(value: &Value) -> Option<f64> {
    let number = as_f64(value)?;
    (number.is_finite() && number >= 0.0).then_some(number)
}

fn as_bool(value: &Value) -> Option<bool> {
    match value {
        Value::Bool(flag) => Some(*flag),
        Value::String(text) => match text.to_ascii_lowercase().as_str() {
            "yes" | "true" | "on" | "1" => Some(true),
            "no" | "false" | "off" | "0" => Some(false),
            _ => None,
        },
        _ => None,
    }
}

fn as_track_id(value: &Value) -> Option<Option<i64>> {
    if let Some(id) = value.as_i64() {
        return Some(Some(id));
    }
    if as_bool(value) == Some(false) {
        return Some(None);
    }
    None
}

/// Redact URLs and credentials, drop any path remnants the shared redactor
/// keeps, strip control characters and bound the result. Used for every
/// untrusted string retained by this module.
fn safe_text(raw: &str) -> String {
    let redacted = crate::diagnostics_bundle::redact_text(raw);
    let mut out = String::with_capacity(redacted.len().min(MAX_TEXT_BYTES));
    let mut first = true;
    for word in redacted.split_whitespace() {
        // The shared redactor anonymises the user name but leaves the rest of
        // a Windows path; Debug here must not contain a path at all.
        let word = if word.contains('\\') { "<path>" } else { word };
        if !first {
            out.push(' ');
        }
        first = false;
        for ch in word.chars() {
            if out.len() >= MAX_TEXT_BYTES {
                return out.trim_end().to_owned();
            }
            out.push(if ch.is_control() { ' ' } else { ch });
        }
    }
    out.trim_end().to_owned()
}

fn parse_tracks(value: &Value) -> Vec<MpvTrack> {
    let Some(values) = value.as_array() else {
        return Vec::new();
    };
    values
        .iter()
        .take(MAX_TRACKS)
        .filter_map(|item| {
            let object = item.as_object()?;
            let field = |key: &str| {
                object
                    .get(key)
                    .and_then(Value::as_str)
                    .map(safe_text)
                    .unwrap_or_default()
            };
            Some(MpvTrack {
                id: object.get("id").and_then(Value::as_i64).unwrap_or(-1),
                kind: field("type"),
                codec: field("codec"),
                language: field("lang"),
                title: field("title"),
                selected: object
                    .get("selected")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                external: object
                    .get("external")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
            })
        })
        .collect()
}

/// Map one property name/data pair to a typed value. Unknown names and values
/// that fail validation are rejected rather than guessed at.
fn parse_property(name: &str, data: &Value) -> Option<PropertyValue> {
    match name {
        "pause" => as_bool(data).map(PropertyValue::Pause),
        "mute" => as_bool(data).map(PropertyValue::Mute),
        "eof-reached" => as_bool(data).map(PropertyValue::EofReached),
        "time-pos" => finite_nonneg(data).map(PropertyValue::TimePos),
        "duration" => finite_nonneg(data).map(PropertyValue::Duration),
        "volume" => finite_nonneg(data)
            .filter(|value| *value <= 100.0)
            .map(PropertyValue::Volume),
        "speed" => as_f64(data)
            .filter(|value| value.is_finite() && *value > 0.0)
            .map(|value| PropertyValue::Speed(value.clamp(0.05, 16.0))),
        "aid" => as_track_id(data).map(PropertyValue::Aid),
        "sid" => as_track_id(data).map(PropertyValue::Sid),
        "chapter" => data
            .as_i64()
            .filter(|value| *value >= -1)
            .map(PropertyValue::Chapter),
        "media-title" => data
            .as_str()
            .map(|text| PropertyValue::MediaTitle(safe_text(text))),
        "track-list" => Some(PropertyValue::Tracks(parse_tracks(data))),
        _ => None,
    }
}

// ------------------------------------------------------------------- events

/// Why mpv says a file ended. `error`/`unknown` carry redacted detail for the
/// reducer to classify; the others are ordinary lifecycle transitions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EndFileReason {
    Eof,
    Stop,
    Quit,
    Redirect,
    Error { detail: String },
    Unknown { detail: String },
}

/// A parsed IPC event. `track-list` and `pause` sent as standalone event names
/// are normalised to `Property` so the reducer has one shape to handle.
#[derive(Debug, Clone, PartialEq)]
pub enum MpvEvent {
    Property {
        name: String,
        value: PropertyValue,
    },
    FileLoaded,
    StartFile,
    PlaybackRestart,
    Seek {
        target: Option<f64>,
        playback_time: Option<f64>,
    },
    ChapterChange {
        index: Option<i64>,
    },
    EndFile {
        reason: EndFileReason,
    },
    VideoReconfig,
    AudioReconfig,
    Shutdown,
}

/// One event stamped with the playback generation it belongs to, so events
/// left over from a previous file can be dropped by the reducer.
#[derive(Debug, Clone, PartialEq)]
pub struct EventIn {
    pub generation: u64,
    pub event: MpvEvent,
}

impl EventIn {
    pub fn new(generation: u64, event: MpvEvent) -> Self {
        Self { generation, event }
    }
}

impl From<MpvEvent> for EventIn {
    fn from(event: MpvEvent) -> Self {
        Self {
            generation: 0,
            event,
        }
    }
}

fn parse_end_reason(message: &Value) -> EndFileReason {
    let raw = message
        .get("reason")
        .and_then(Value::as_str)
        .unwrap_or("unknown");
    let detail = message
        .get("error")
        .or_else(|| message.get("message"))
        .and_then(Value::as_str)
        .map(safe_text)
        .unwrap_or_default();
    match raw {
        "eof" => EndFileReason::Eof,
        "stop" => EndFileReason::Stop,
        "quit" => EndFileReason::Quit,
        "redirect" => EndFileReason::Redirect,
        "error" => EndFileReason::Error { detail },
        other => EndFileReason::Unknown {
            detail: safe_text(other),
        },
    }
}

/// Parse one decoded IPC object. Command replies and unrecognised events are
/// ignored (return `None`) rather than guessed at.
pub fn parse_event(message: &Value) -> Option<MpvEvent> {
    let object = message.as_object()?;
    if object.contains_key("request_id") && !object.contains_key("event") {
        return None; // get/set_property reply, handled by the caller's own state
    }
    match object.get("event")?.as_str()? {
        "property-change" => {
            let name = object.get("name")?.as_str()?;
            let data = object.get("data").unwrap_or(&Value::Null);
            Some(MpvEvent::Property {
                name: name.to_owned(),
                value: parse_property(name, data)?,
            })
        }
        "track-list" => Some(MpvEvent::Property {
            name: "track-list".to_owned(),
            value: PropertyValue::Tracks(parse_tracks(object.get("data").unwrap_or(&Value::Null))),
        }),
        "pause" => {
            let paused = object
                .get("data")
                .and_then(as_bool)
                .or_else(|| object.get("pause").and_then(as_bool))
                .unwrap_or(false);
            Some(MpvEvent::Property {
                name: "pause".to_owned(),
                value: PropertyValue::Pause(paused),
            })
        }
        "file-loaded" => Some(MpvEvent::FileLoaded),
        "start-file" => Some(MpvEvent::StartFile),
        "playback-restart" => Some(MpvEvent::PlaybackRestart),
        "seek" => Some(MpvEvent::Seek {
            target: object
                .get("target")
                .and_then(as_f64)
                .filter(|value| value.is_finite()),
            playback_time: object
                .get("playback_time")
                .and_then(as_f64)
                .filter(|value| value.is_finite() && *value >= 0.0),
        }),
        "chapter-change" => Some(MpvEvent::ChapterChange {
            index: object
                .get("chapter")
                .and_then(Value::as_i64)
                .filter(|value| *value >= -1),
        }),
        "end-file" => Some(MpvEvent::EndFile {
            reason: parse_end_reason(message),
        }),
        "video-reconfig" => Some(MpvEvent::VideoReconfig),
        "audio-reconfig" => Some(MpvEvent::AudioReconfig),
        "shutdown" => Some(MpvEvent::Shutdown),
        _ => None,
    }
}

/// Parse one IPC line. Malformed JSON and non-event messages are ignored.
pub fn parse_line(line: &str) -> Option<MpvEvent> {
    let message = serde_json::from_str::<Value>(line.trim()).ok()?;
    parse_event(&message)
}

/// Accumulates partial reads into complete JSON lines. A line with no newline
/// is dropped once it exceeds `MAX_PENDING_BYTES` so a runaway peer cannot grow
/// the buffer without bound.
#[derive(Debug, Default)]
pub struct MpvEventStream {
    pending: String,
}

impl MpvEventStream {
    pub fn push(&mut self, chunk: &str) -> Vec<MpvEvent> {
        self.pending.push_str(chunk);
        let mut events = Vec::new();
        while let Some(end) = self.pending.find('\n') {
            let line = self.pending[..end].trim().to_owned();
            let _ = self.pending.drain(..=end);
            if let Some(event) = parse_line(&line) {
                events.push(event);
            }
        }
        if self.pending.len() > MAX_PENDING_BYTES {
            self.pending.clear();
        }
        events
    }

    /// Finalise a trailing line that arrived without a newline.
    pub fn flush(&mut self) -> Option<MpvEvent> {
        parse_line(std::mem::take(&mut self.pending).trim())
    }
}

// ------------------------------------------------------------------ reducer

/// The reducer's view of playback. Every string is already redacted.
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackEventState {
    pub generation: u64,
    pub file_loaded: bool,
    pub paused: bool,
    pub position: f64,
    pub duration: f64,
    /// mpv's 0..=100 scale.
    pub volume: f64,
    pub muted: bool,
    pub speed: f64,
    pub audio_track: Option<i64>,
    pub subtitle_track: Option<i64>,
    pub chapter: i64,
    pub eof_reached: bool,
    pub title: String,
    pub tracks: Vec<MpvTrack>,
    pub finished: bool,
    pub shutdown: bool,
}

impl Default for PlaybackEventState {
    fn default() -> Self {
        Self {
            generation: 0,
            file_loaded: false,
            paused: false,
            position: 0.0,
            duration: 0.0,
            volume: 100.0,
            muted: false,
            speed: 1.0,
            audio_track: None,
            subtitle_track: None,
            chapter: -1,
            eof_reached: false,
            title: String::new(),
            tracks: Vec::new(),
            finished: false,
            shutdown: false,
        }
    }
}

impl PlaybackEventState {
    /// Clear values that belong to a single file but keep user settings.
    fn reset_for_file(&mut self) {
        self.file_loaded = false;
        self.paused = false;
        self.position = 0.0;
        self.duration = 0.0;
        self.audio_track = None;
        self.subtitle_track = None;
        self.chapter = -1;
        self.eof_reached = false;
        self.title.clear();
        self.tracks.clear();
        self.finished = false;
        self.shutdown = false;
    }
}

/// What the front end should do after a batch of events. Sorted lifecycle
/// first, errors last, so a single batch has a deterministic order.
#[derive(Debug, Clone, PartialEq)]
pub enum PlaybackChange {
    FileStarted,
    PlaybackRestart,
    VideoReconfig,
    AudioReconfig,
    Seeked {
        playback_time: Option<f64>,
    },
    /// Mirror one typed property value; duplicates keep the newest value.
    Property(String, PropertyValue),
    RefreshTracks,
    RefreshChapters,
    Finished,
    Shutdown,
    Error(PlaybackIssue),
}

impl PlaybackChange {
    fn rank(&self) -> u8 {
        match self {
            Self::FileStarted => 0,
            Self::PlaybackRestart => 1,
            Self::VideoReconfig => 2,
            Self::AudioReconfig => 3,
            Self::Seeked { .. } => 4,
            Self::Property(..) => 5,
            Self::RefreshTracks => 6,
            Self::RefreshChapters => 7,
            Self::Finished => 8,
            Self::Shutdown => 9,
            Self::Error(_) => 10,
        }
    }
}

fn apply_property(
    state: &mut PlaybackEventState,
    value: &PropertyValue,
    changes: &mut Vec<PlaybackChange>,
) {
    match value {
        PropertyValue::Pause(value) => state.paused = *value,
        PropertyValue::TimePos(value) => state.position = *value,
        PropertyValue::Duration(value) => state.duration = *value,
        PropertyValue::Volume(value) => state.volume = *value,
        PropertyValue::Mute(value) => state.muted = *value,
        PropertyValue::Speed(value) => state.speed = *value,
        PropertyValue::Aid(value) => {
            state.audio_track = *value;
            changes.push(PlaybackChange::RefreshTracks);
        }
        PropertyValue::Sid(value) => {
            state.subtitle_track = *value;
            changes.push(PlaybackChange::RefreshTracks);
        }
        PropertyValue::Chapter(value) => state.chapter = *value,
        PropertyValue::EofReached(value) => {
            state.eof_reached = *value;
            if *value {
                changes.push(PlaybackChange::Finished);
            }
        }
        PropertyValue::MediaTitle(value) => state.title = value.clone(),
        PropertyValue::Tracks(tracks) => {
            state.tracks = tracks.clone();
            changes.push(PlaybackChange::RefreshTracks);
        }
    }
}

fn dedupe_and_order(changes: Vec<PlaybackChange>) -> Vec<PlaybackChange> {
    let mut out: Vec<PlaybackChange> = Vec::new();
    for change in changes {
        if let PlaybackChange::Property(ref key, _) = change {
            if let Some(slot) = out
                .iter_mut()
                .find(|item| matches!(item, PlaybackChange::Property(name, _) if name == key))
            {
                *slot = change; // newest value for a property wins
                continue;
            }
        } else if out.contains(&change) {
            continue;
        }
        out.push(change);
    }
    out.sort_by_key(PlaybackChange::rank);
    out
}

/// Fold events into state changes. Events older than the current generation
/// are stale and dropped; a newer generation marks a new file.
pub fn reduce(
    state: &mut PlaybackEventState,
    events: impl IntoIterator<Item = EventIn>,
) -> Vec<PlaybackChange> {
    let mut changes = Vec::new();
    for incoming in events {
        if incoming.generation < state.generation {
            continue;
        }
        if incoming.generation > state.generation {
            state.generation = incoming.generation;
            state.reset_for_file();
            changes.push(PlaybackChange::FileStarted);
        }
        match incoming.event {
            MpvEvent::StartFile => {
                state.reset_for_file();
                changes.push(PlaybackChange::FileStarted);
            }
            MpvEvent::FileLoaded => {
                state.reset_for_file();
                state.file_loaded = true;
                changes.push(PlaybackChange::FileStarted);
            }
            MpvEvent::Property { name, value } => {
                apply_property(state, &value, &mut changes);
                changes.push(PlaybackChange::Property(name, value));
            }
            MpvEvent::EndFile { reason } => {
                state.finished = true;
                match reason {
                    EndFileReason::Eof | EndFileReason::Stop => {
                        state.eof_reached = true;
                        changes.push(PlaybackChange::Finished);
                    }
                    EndFileReason::Quit => changes.push(PlaybackChange::Shutdown),
                    EndFileReason::Redirect => {}
                    EndFileReason::Error { detail } => {
                        changes.push(PlaybackChange::Error(classify(&detail)));
                    }
                    EndFileReason::Unknown { detail } => {
                        changes.push(PlaybackChange::Error(classify(&format!(
                            "mpv end-file reason: {detail}"
                        ))));
                    }
                }
            }
            MpvEvent::Seek { playback_time, .. } => {
                if let Some(time) = playback_time.filter(|time| *time >= 0.0) {
                    state.position = time;
                }
                changes.push(PlaybackChange::Seeked { playback_time });
            }
            MpvEvent::ChapterChange { index } => {
                if let Some(index) = index {
                    state.chapter = index;
                    changes.push(PlaybackChange::Property(
                        "chapter".to_owned(),
                        PropertyValue::Chapter(index),
                    ));
                }
            }
            MpvEvent::PlaybackRestart => changes.push(PlaybackChange::PlaybackRestart),
            MpvEvent::VideoReconfig => changes.push(PlaybackChange::VideoReconfig),
            MpvEvent::AudioReconfig => changes.push(PlaybackChange::AudioReconfig),
            MpvEvent::Shutdown => {
                state.shutdown = true;
                changes.push(PlaybackChange::Shutdown);
            }
        }
    }
    dedupe_and_order(changes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::playback_errors::PlaybackIssueKind;

    fn lines(text: &str) -> Vec<MpvEvent> {
        text.lines().filter_map(parse_line).collect()
    }

    #[test]
    fn parses_representative_event_lines() {
        let events = lines(
            "\
{\"event\":\"file-loaded\"}\n\
{\"event\":\"start-file\",\"playlist_entry_id\":4}\n\
{\"event\":\"playback-restart\"}\n\
{\"event\":\"seek\",\"target\":12.5,\"playback_time\":12.2}\n\
{\"event\":\"chapter-change\",\"chapter\":2}\n\
{\"event\":\"video-reconfig\"}\n\
{\"event\":\"audio-reconfig\"}\n\
{\"event\":\"shutdown\"}\n",
        );
        assert_eq!(
            events,
            vec![
                MpvEvent::FileLoaded,
                MpvEvent::StartFile,
                MpvEvent::PlaybackRestart,
                MpvEvent::Seek {
                    target: Some(12.5),
                    playback_time: Some(12.2),
                },
                MpvEvent::ChapterChange { index: Some(2) },
                MpvEvent::VideoReconfig,
                MpvEvent::AudioReconfig,
                MpvEvent::Shutdown,
            ]
        );
    }

    #[test]
    fn maps_and_validates_properties() {
        let events = lines(
            "\
{\"event\":\"property-change\",\"name\":\"pause\",\"data\":true}\n\
{\"event\":\"property-change\",\"name\":\"time-pos\",\"data\":12.5}\n\
{\"event\":\"property-change\",\"name\":\"duration\",\"data\":\"94.2\"}\n\
{\"event\":\"property-change\",\"name\":\"volume\",\"data\":85}\n\
{\"event\":\"property-change\",\"name\":\"mute\",\"data\":\"no\"}\n\
{\"event\":\"property-change\",\"name\":\"speed\",\"data\":1.25}\n\
{\"event\":\"property-change\",\"name\":\"aid\",\"data\":2}\n\
{\"event\":\"property-change\",\"name\":\"sid\",\"data\":\"no\"}\n\
{\"event\":\"property-change\",\"name\":\"chapter\",\"data\":3}\n\
{\"event\":\"property-change\",\"name\":\"eof-reached\",\"data\":true}\n\
{\"event\":\"property-change\",\"name\":\"media-title\",\"data\":\"Movie\"}\n\
{\"event\":\"pause\",\"data\":false}\n\
{\"event\":\"track-list\",\"data\":[{\"id\":1,\"type\":\"audio\",\"codec\":\"aac\"}]}\n",
        );
        let values: Vec<_> = events
            .into_iter()
            .map(|event| match event {
                MpvEvent::Property { name, value } => (name, value),
                other => panic!("unexpected event: {other:?}"),
            })
            .collect();
        assert_eq!(values[0], ("pause".into(), PropertyValue::Pause(true)));
        assert_eq!(values[1], ("time-pos".into(), PropertyValue::TimePos(12.5)));
        assert_eq!(
            values[2],
            ("duration".into(), PropertyValue::Duration(94.2))
        );
        assert_eq!(values[3], ("volume".into(), PropertyValue::Volume(85.0)));
        assert_eq!(values[4], ("mute".into(), PropertyValue::Mute(false)));
        assert_eq!(values[5], ("speed".into(), PropertyValue::Speed(1.25)));
        assert_eq!(values[6], ("aid".into(), PropertyValue::Aid(Some(2))));
        assert_eq!(values[7], ("sid".into(), PropertyValue::Sid(None)));
        assert_eq!(values[8], ("chapter".into(), PropertyValue::Chapter(3)));
        assert_eq!(
            values[9],
            ("eof-reached".into(), PropertyValue::EofReached(true))
        );
        assert_eq!(
            values[10],
            (
                "media-title".into(),
                PropertyValue::MediaTitle("Movie".into())
            )
        );
        assert_eq!(values[11], ("pause".into(), PropertyValue::Pause(false)));
        assert!(
            matches!(&values[12].1, PropertyValue::Tracks(tracks) if tracks.len() == 1 && tracks[0].id == 1)
        );

        // Invalid or unknown values are rejected, not guessed at.
        for line in [
            r#"{"event":"property-change","name":"time-pos","data":"no"}"#,
            r#"{"event":"property-change","name":"volume","data":140}"#,
            r#"{"event":"property-change","name":"speed","data":0}"#,
            r#"{"event":"property-change","name":"chapter","data":-5}"#,
            r#"{"event":"property-change","name":"bogus","data":1}"#,
        ] {
            assert_eq!(parse_line(line), None, "{line}");
        }
        assert_eq!(
            parse_line(r#"{"event":"property-change","name":"speed","data":100}"#),
            Some(MpvEvent::Property {
                name: "speed".into(),
                value: PropertyValue::Speed(16.0),
            })
        );
    }

    #[test]
    fn ignores_malformed_unknown_and_command_replies() {
        for line in [
            "",
            "{",
            "not json",
            "[]",
            "42",
            r#"{"event":"something-new"}"#,
            r#"{"event":"property-change","name":"missing-data"}"#,
            r#"{"error":"success","request_id":7,"data":42}"#,
        ] {
            assert_eq!(parse_line(line), None, "{line}");
        }
    }

    #[test]
    fn assembles_chunked_lines_and_flushes_the_tail() {
        let mut stream = MpvEventStream::default();
        let first = r#"{"event":"property-change","name":"pause","da"#;
        let rest = r#"ta":true}
{"event":"file-loaded"}"#;
        assert!(stream.push(first).is_empty());
        let events = stream.push(rest);
        assert_eq!(events.len(), 1);
        assert_eq!(
            events[0],
            MpvEvent::Property {
                name: "pause".into(),
                value: PropertyValue::Pause(true),
            }
        );
        assert_eq!(stream.flush(), Some(MpvEvent::FileLoaded));
        assert!(stream.push("{\"event\":\"shutdown\"}").is_empty());
        assert_eq!(stream.flush(), Some(MpvEvent::Shutdown));
    }

    #[test]
    fn eof_and_end_file_eof_produce_one_finished() {
        let mut state = PlaybackEventState::default();
        let changes = reduce(
            &mut state,
            [
                r#"{"event":"property-change","name":"eof-reached","data":true}"#,
                r#"{"event":"end-file","reason":"eof"}"#,
            ]
            .into_iter()
            .enumerate()
            .map(|(generation, line)| EventIn::new(generation as u64, parse_line(line).unwrap())),
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| **c == PlaybackChange::Finished)
                .count(),
            1
        );
        assert!(state.eof_reached);
        assert!(state.finished);
    }

    #[test]
    fn end_file_reasons_classify_errors() {
        let mut state = PlaybackEventState::default();
        let error = parse_line(
            r#"{"event":"end-file","reason":"error","error":"Failed to recognize file format: invalid container"}"#,
        )
        .unwrap();
        let changes = reduce(&mut state, [EventIn::new(0, error)]);
        assert_eq!(changes.len(), 1);
        match &changes[0] {
            PlaybackChange::Error(issue) => {
                assert_eq!(issue.kind(), PlaybackIssueKind::UnsupportedContainer);
            }
            other => panic!("expected error, got {other:?}"),
        }
        assert!(state.finished);

        let mut state = PlaybackEventState::default();
        let stopped = parse_line(r#"{"event":"end-file","reason":"stop"}"#).unwrap();
        let changes = reduce(&mut state, [EventIn::new(0, stopped)]);
        assert_eq!(changes, vec![PlaybackChange::Finished]);

        let mut state = PlaybackEventState::default();
        let quit = parse_line(r#"{"event":"end-file","reason":"quit"}"#).unwrap();
        assert_eq!(
            reduce(&mut state, [EventIn::new(0, quit)]),
            vec![PlaybackChange::Shutdown]
        );
    }

    #[test]
    fn track_and_selection_changes_refresh_tracks_once() {
        let mut state = PlaybackEventState::default();
        let changes = reduce(
            &mut state,
            [
                r#"{"event":"property-change","name":"track-list","data":[{"id":1,"type":"video","codec":"h264","selected":true}]}"#,
                r#"{"event":"property-change","name":"aid","data":2}"#,
                r#"{"event":"property-change","name":"sid","data":3}"#,
            ]
            .into_iter()
            .map(|line| EventIn::new(0, parse_line(line).unwrap())),
        );
        assert_eq!(
            changes
                .iter()
                .filter(|change| **change == PlaybackChange::RefreshTracks)
                .count(),
            1
        );
        assert_eq!(state.tracks.len(), 1);
        assert_eq!(state.audio_track, Some(2));
        assert_eq!(state.subtitle_track, Some(3));
    }

    #[test]
    fn seek_and_pause_mirror_typed_values() {
        let mut state = PlaybackEventState::default();
        let changes = reduce(
            &mut state,
            [
                r#"{"event":"seek","target":20.0,"playback_time":19.8}"#,
                r#"{"event":"property-change","name":"pause","data":true}"#,
                r#"{"event":"chapter-change","chapter":4}"#,
            ]
            .into_iter()
            .map(|line| EventIn::new(0, parse_line(line).unwrap())),
        );
        assert!(changes.contains(&PlaybackChange::Seeked {
            playback_time: Some(19.8)
        }));
        assert!(changes.contains(&PlaybackChange::Property(
            "pause".into(),
            PropertyValue::Pause(true)
        )));
        assert!(changes.contains(&PlaybackChange::Property(
            "chapter".into(),
            PropertyValue::Chapter(4)
        )));
        assert_eq!(state.position, 19.8);
        assert!(state.paused);
        assert_eq!(state.chapter, 4);
    }

    #[test]
    fn batches_are_deduped_and_ordered() {
        let mut state = PlaybackEventState::default();
        let changes = reduce(
            &mut state,
            [
                r#"{"event":"end-file","reason":"eof"}"#,
                r#"{"event":"end-file","reason":"eof"}"#,
            ]
            .into_iter()
            .map(|line| EventIn::new(0, parse_line(line).unwrap())),
        );
        assert_eq!(changes, vec![PlaybackChange::Finished]);

        // The same property twice keeps the last value, and lifecycle changes
        // come before properties and errors regardless of input order.
        let mut state = PlaybackEventState::default();
        let changes = reduce(
            &mut state,
            [
                r#"{"event":"property-change","name":"time-pos","data":5.0}"#,
                r#"{"event":"end-file","reason":"error","error":"bad file"}"#,
                r#"{"event":"property-change","name":"time-pos","data":9.0}"#,
                r#"{"event":"start-file"}"#,
            ]
            .into_iter()
            .map(|line| EventIn::new(0, parse_line(line).unwrap())),
        );
        assert_eq!(changes[0], PlaybackChange::FileStarted, "{changes:?}");
        assert_eq!(
            changes.last(),
            Some(
                changes
                    .iter()
                    .find(|c| matches!(c, PlaybackChange::Error(_)))
                    .unwrap()
            )
        );
        assert_eq!(
            changes
                .iter()
                .find(|c| matches!(c, PlaybackChange::Property(k, _) if k == "time-pos")),
            Some(&PlaybackChange::Property(
                "time-pos".into(),
                PropertyValue::TimePos(9.0)
            ))
        );
        assert_eq!(
            changes
                .iter()
                .filter(|c| matches!(c, PlaybackChange::Property(k, _) if k == "time-pos"))
                .count(),
            1
        );
    }

    #[test]
    fn stale_generations_are_dropped_and_new_ones_reset_state() {
        let mut state = PlaybackEventState::default();
        let fresh =
            parse_line(r#"{"event":"property-change","name":"media-title","data":"new"}"#).unwrap();
        let changes = reduce(
            &mut state,
            [
                EventIn::new(5, MpvEvent::StartFile),
                EventIn::new(5, fresh),
                EventIn::new(4, MpvEvent::Shutdown), // stale: previous file
            ],
        );
        assert_eq!(state.generation, 5);
        assert!(!state.shutdown, "stale shutdown must be ignored");
        assert_eq!(state.title, "new");
        assert!(changes.contains(&PlaybackChange::FileStarted));

        // A higher generation without an explicit start-file still resets.
        let changes = reduce(&mut state, [EventIn::new(6, MpvEvent::FileLoaded)]);
        assert_eq!(state.generation, 6);
        assert!(state.file_loaded);
        assert_eq!(changes[0], PlaybackChange::FileStarted);
    }

    #[test]
    fn debug_output_never_leaks_paths_or_credentials() {
        let events = lines(
            "\
{\"event\":\"property-change\",\"name\":\"media-title\",\"data\":\"C:\\\\Users\\\\Alice\\\\Movies\\\\secret.mkv\"}\n\
{\"event\":\"end-file\",\"reason\":\"error\",\"error\":\"GET https://bob:hunter2@media.test/private?token=abc failed\"}\n",
        );
        let rendered = format!("{events:?}");
        for secret in ["Alice", "bob:hunter2", "hunter2", "token=abc", "/private"] {
            assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
        }
        assert!(rendered.contains("<path>"), "{rendered}");
        assert!(rendered.contains("<redacted>"), "{rendered}");

        let changes = reduce(
            &mut PlaybackEventState::default(),
            events
                .into_iter()
                .enumerate()
                .map(|(id, event)| EventIn::new(id as u64, event)),
        );
        let rendered = format!("{changes:?}");
        assert!(!rendered.contains("hunter2"), "{rendered}");
        assert!(!rendered.contains("secret.mkv"), "{rendered}");
    }
}
