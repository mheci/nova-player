//! UI-free subtitle timing editor: shift, scale, per-cue edits, undo/redo and
//! text export. Times are rounded to whole milliseconds; no file I/O happens here.

use std::collections::VecDeque;
use std::fmt;

use crate::subs::{self, Cue};
use crate::subtitle_search::SubtitleFormat;

/// Maximum number of cues an editor can hold.
pub const MAX_CUES: usize = 10_000;
/// Latest allowed cue time (24 hours).
pub const MAX_TIME_MS: i64 = 24 * 60 * 60 * 1000;
/// Longest allowed single cue.
pub const MAX_CUE_DURATION_MS: i64 = 60 * 60 * 1000;
/// Largest accepted single shift, in either direction.
pub const MAX_SHIFT_MS: i64 = 60 * 60 * 1000;
/// Scale factors outside this range are rejected.
pub const MIN_SCALE: f64 = 0.05;
pub const MAX_SCALE: f64 = 20.0;
/// Number of edits kept for undo and redo.
pub const MAX_HISTORY: usize = 64;

const MIN_CUE_DURATION_MS: i64 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TimeField {
    Start,
    End,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScaleAnchor {
    /// Keep time zero fixed.
    Origin,
    /// Keep the first cue's start fixed.
    First,
    /// Keep the last cue's end fixed.
    Last,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SyncError {
    NonFinite,
    NegativeTime,
    InvalidDuration,
    DurationOutOfRange,
    TimeOutOfRange,
    TooManyCues(usize),
    ShiftOutOfRange(i64),
    ScaleOutOfRange(f64),
    NotMsAligned,
    CueOutOfRange(usize),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NonFinite => f.write_str("cue time is not finite"),
            Self::NegativeTime => f.write_str("cue time is negative"),
            Self::InvalidDuration => f.write_str("cue end must be after its start"),
            Self::DurationOutOfRange => {
                write!(f, "cue duration exceeds {MAX_CUE_DURATION_MS} ms")
            }
            Self::TimeOutOfRange => write!(f, "cue time exceeds {MAX_TIME_MS} ms"),
            Self::TooManyCues(count) => write!(f, "{count} cues exceeds the {MAX_CUES} limit"),
            Self::ShiftOutOfRange(ms) => {
                write!(f, "shift {ms} ms exceeds +/-{MAX_SHIFT_MS} ms")
            }
            Self::ScaleOutOfRange(factor) => {
                write!(f, "scale {factor} is outside {MIN_SCALE}..={MAX_SCALE}")
            }
            Self::NotMsAligned => f.write_str("cue times must be whole milliseconds"),
            Self::CueOutOfRange(index) => write!(f, "no cue at index {index}"),
        }
    }
}

impl std::error::Error for SyncError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WarningKind {
    /// A later cue starts before an earlier one.
    OutOfOrder,
    /// A cue starts before the previous cue ends.
    Overlap,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimingWarning {
    pub first: usize,
    pub second: usize,
    pub kind: WarningKind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DiffSummary {
    pub cue_count: usize,
    pub changed_cues: usize,
    pub first_changed: Option<usize>,
    pub last_changed: Option<usize>,
    pub start_delta_ms: i64,
    pub end_delta_ms: i64,
    pub overlap_warnings: usize,
}

impl fmt::Display for DiffSummary {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{} cues changed", self.changed_cues, self.cue_count)?;
        if let (Some(first), Some(last)) = (self.first_changed, self.last_changed) {
            write!(f, " [{first}..{last}]")?;
        }
        write!(
            f,
            "; start {:+} ms, end {:+} ms; {} overlap warning(s)",
            self.start_delta_ms, self.end_delta_ms, self.overlap_warnings
        )
    }
}

/// Mutable timing state for one loaded subtitle. Both history stacks hold full
/// cue snapshots, so undo/redo covers shifts, scales and individual edits alike.
#[derive(Debug, Clone, Default)]
pub struct SubtitleSync {
    original: Vec<Cue>,
    cues: Vec<Cue>,
    undo: VecDeque<Vec<Cue>>,
    redo: VecDeque<Vec<Cue>>,
}

impl SubtitleSync {
    pub fn new(cues: &[Cue]) -> Result<Self, SyncError> {
        let cues = canonicalize(cues)?;
        Ok(Self {
            original: cues.clone(),
            cues,
            ..Self::default()
        })
    }

    pub fn from_subtitles(subtitles: &subs::Subtitles) -> Result<Self, SyncError> {
        Self::new(&subtitles.cues)
    }

    pub fn cues(&self) -> &[Cue] {
        &self.cues
    }

    pub fn len(&self) -> usize {
        self.cues.len()
    }

    pub fn is_empty(&self) -> bool {
        self.cues.is_empty()
    }

    pub fn is_dirty(&self) -> bool {
        !same_cues(&self.cues, &self.original)
    }

    /// Move every cue by `delta_ms`; times clamped at zero keep their duration.
    pub fn shift(&mut self, delta_ms: i64) -> Result<(), SyncError> {
        if !(-MAX_SHIFT_MS..=MAX_SHIFT_MS).contains(&delta_ms) {
            return Err(SyncError::ShiftOutOfRange(delta_ms));
        }
        let next = self.transform(|cue| {
            (
                secs_to_ms(cue.start) + delta_ms,
                secs_to_ms(cue.end) + delta_ms,
            )
        })?;
        self.commit(next);
        Ok(())
    }

    /// Multiply every cue's distance from the chosen anchor by `factor`.
    pub fn scale(&mut self, factor: f64, anchor: ScaleAnchor) -> Result<(), SyncError> {
        if !factor.is_finite() || !(MIN_SCALE..=MAX_SCALE).contains(&factor) {
            return Err(SyncError::ScaleOutOfRange(factor));
        }
        let pivot = match anchor {
            ScaleAnchor::Origin => 0,
            ScaleAnchor::First => self.cues.first().map_or(0, |cue| secs_to_ms(cue.start)),
            ScaleAnchor::Last => self.cues.last().map_or(0, |cue| secs_to_ms(cue.end)),
        };
        let next = self.transform(|cue| {
            let start = pivot + scaled_delta(secs_to_ms(cue.start), pivot, factor);
            let end = pivot + scaled_delta(secs_to_ms(cue.end), pivot, factor);
            (start, end)
        })?;
        self.commit(next);
        Ok(())
    }

    /// Replace one cue's start and end. Invalid ordering is clamped, never committed as-is.
    pub fn edit_cue(&mut self, index: usize, start_ms: i64, end_ms: i64) -> Result<(), SyncError> {
        if index >= self.cues.len() {
            return Err(SyncError::CueOutOfRange(index));
        }
        let (start, end) = normalize(start_ms, end_ms);
        let mut next = self.cues.clone();
        next[index] = Cue {
            start: ms_to_secs(start),
            end: ms_to_secs(end),
            text: next[index].text.clone(),
        };
        validate(&next)?;
        self.commit(next);
        Ok(())
    }

    pub fn set_cue_time(
        &mut self,
        index: usize,
        field: TimeField,
        ms: i64,
    ) -> Result<(), SyncError> {
        let cue = self
            .cues
            .get(index)
            .ok_or(SyncError::CueOutOfRange(index))?;
        let start = secs_to_ms(cue.start);
        let end = secs_to_ms(cue.end);
        match field {
            TimeField::Start => self.edit_cue(index, ms, end),
            TimeField::End => self.edit_cue(index, start, ms),
        }
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub fn undo(&mut self) -> bool {
        let Some(previous) = self.undo.pop_back() else {
            return false;
        };
        self.redo
            .push_back(std::mem::replace(&mut self.cues, previous));
        while self.redo.len() > MAX_HISTORY {
            self.redo.pop_front();
        }
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(next) = self.redo.pop_back() else {
            return false;
        };
        self.undo.push_back(std::mem::replace(&mut self.cues, next));
        while self.undo.len() > MAX_HISTORY {
            self.undo.pop_front();
        }
        true
    }

    /// Restore the cues the editor was created with. Undoable like any other edit.
    pub fn reset(&mut self) -> bool {
        if !self.is_dirty() {
            return false;
        }
        self.undo
            .push_back(std::mem::replace(&mut self.cues, self.original.clone()));
        while self.undo.len() > MAX_HISTORY {
            self.undo.pop_front();
        }
        self.redo.clear();
        true
    }

    pub fn diff(&self) -> DiffSummary {
        let mut summary = DiffSummary {
            cue_count: self.cues.len(),
            ..DiffSummary::default()
        };
        for (index, (before, after)) in self.original.iter().zip(&self.cues).enumerate() {
            let start = secs_to_ms(after.start) - secs_to_ms(before.start);
            let end = secs_to_ms(after.end) - secs_to_ms(before.end);
            summary.start_delta_ms += start;
            summary.end_delta_ms += end;
            if start != 0 || end != 0 {
                summary.changed_cues += 1;
                summary.first_changed.get_or_insert(index);
                summary.last_changed = Some(index);
            }
        }
        summary.overlap_warnings = self.warnings().len();
        summary
    }

    /// Adjacent pairs that are out of order or overlapping. Edits are not
    /// rejected for this: the caller decides whether to show a warning.
    pub fn warnings(&self) -> Vec<TimingWarning> {
        self.cues
            .windows(2)
            .enumerate()
            .filter_map(|(index, pair)| {
                let (earlier, later) = (&pair[0], &pair[1]);
                let kind = if later.start < earlier.start {
                    WarningKind::OutOfOrder
                } else if later.start < earlier.end {
                    WarningKind::Overlap
                } else {
                    return None;
                };
                Some(TimingWarning {
                    first: index,
                    second: index + 1,
                    kind,
                })
            })
            .collect()
    }

    pub fn export(&self, format: SubtitleFormat) -> String {
        match format {
            SubtitleFormat::Srt => self.export_srt(),
            SubtitleFormat::Vtt => self.export_vtt(),
            SubtitleFormat::Ass => self.export_ass(),
        }
    }

    pub fn export_srt(&self) -> String {
        let mut out = String::new();
        for (index, cue) in self.cues.iter().enumerate() {
            out.push_str(&format!(
                "{}\n{} --> {}\n{}\n\n",
                index + 1,
                srt_time(cue.start),
                srt_time(cue.end),
                escape_markup(&cue.text)
            ));
        }
        out
    }

    pub fn export_vtt(&self) -> String {
        let mut out = String::from("WEBVTT\n\n");
        for cue in &self.cues {
            out.push_str(&format!(
                "{} --> {}\n{}\n\n",
                vtt_time(cue.start),
                vtt_time(cue.end),
                escape_markup(&cue.text)
            ));
        }
        out
    }

    pub fn export_ass(&self) -> String {
        let mut out = String::from(ASS_HEADER);
        for cue in &self.cues {
            out.push_str(&format!(
                "Dialogue: 0,{},{},Default,,0,0,0,,{}\n",
                ass_time(cue.start),
                ass_time(cue.end),
                escape_ass(&cue.text)
            ));
        }
        out
    }

    fn transform(&self, change: impl Fn(&Cue) -> (i64, i64)) -> Result<Vec<Cue>, SyncError> {
        let next: Vec<Cue> = self
            .cues
            .iter()
            .map(|cue| {
                let (start_ms, end_ms) = change(cue);
                let (start, end) = normalize(start_ms, end_ms);
                Cue {
                    start: ms_to_secs(start),
                    end: ms_to_secs(end),
                    text: cue.text.clone(),
                }
            })
            .collect();
        validate(&next)?;
        Ok(next)
    }

    fn commit(&mut self, next: Vec<Cue>) -> bool {
        if same_cues(&self.cues, &next) {
            return false;
        }
        self.undo.push_back(std::mem::replace(&mut self.cues, next));
        while self.undo.len() > MAX_HISTORY {
            self.undo.pop_front();
        }
        self.redo.clear();
        true
    }
}

const ASS_HEADER: &str = concat!(
    "[Script Info]\n",
    "ScriptType: v4.00+\n",
    "\n",
    "[Events]\n",
    "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
);

/// Validate a cue list before it becomes editing state.
pub fn validate(cues: &[Cue]) -> Result<(), SyncError> {
    if cues.len() > MAX_CUES {
        return Err(SyncError::TooManyCues(cues.len()));
    }
    for cue in cues {
        if !cue.start.is_finite() || !cue.end.is_finite() {
            return Err(SyncError::NonFinite);
        }
        if cue.start < 0.0 || cue.end < 0.0 {
            return Err(SyncError::NegativeTime);
        }
        if cue.end <= cue.start {
            return Err(SyncError::InvalidDuration);
        }
        if cue.end > ms_to_secs(MAX_TIME_MS) {
            return Err(SyncError::TimeOutOfRange);
        }
        if cue.end - cue.start > ms_to_secs(MAX_CUE_DURATION_MS) {
            return Err(SyncError::DurationOutOfRange);
        }
        if !ms_aligned(cue.start) || !ms_aligned(cue.end) {
            return Err(SyncError::NotMsAligned);
        }
    }
    Ok(())
}

fn canonicalize(cues: &[Cue]) -> Result<Vec<Cue>, SyncError> {
    // Casting a non-finite f64 to i64 saturates, which would hide the error.
    if cues
        .iter()
        .any(|cue| !cue.start.is_finite() || !cue.end.is_finite())
    {
        return Err(SyncError::NonFinite);
    }
    let rounded: Vec<Cue> = cues
        .iter()
        .map(|cue| Cue {
            start: ms_to_secs(secs_to_ms(cue.start)),
            end: ms_to_secs(secs_to_ms(cue.end)),
            text: cue.text.clone(),
        })
        .collect();
    validate(&rounded)?;
    Ok(rounded)
}

fn same_cues(left: &[Cue], right: &[Cue]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a.start == b.start && a.end == b.end && a.text == b.text)
}

fn normalize(start: i64, end: i64) -> (i64, i64) {
    let start = start.clamp(0, MAX_TIME_MS - MIN_CUE_DURATION_MS);
    let end = end.clamp(start + MIN_CUE_DURATION_MS, MAX_TIME_MS);
    (start, end)
}

fn scaled_delta(value: i64, pivot: i64, factor: f64) -> i64 {
    ((value - pivot) as f64 * factor).round() as i64
}

fn secs_to_ms(secs: f64) -> i64 {
    (secs * 1000.0).round() as i64
}

fn ms_to_secs(ms: i64) -> f64 {
    ms as f64 / 1000.0
}

fn ms_aligned(secs: f64) -> bool {
    let ms = secs * 1000.0;
    (ms - ms.round()).abs() < 1e-6
}

fn srt_time(secs: f64) -> String {
    stamp(secs_to_ms(secs), ',')
}

fn vtt_time(secs: f64) -> String {
    stamp(secs_to_ms(secs), '.')
}

fn stamp(ms: i64, separator: char) -> String {
    let secs = ms / 1000;
    format!(
        "{:02}:{:02}:{:02}{}{:03}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60,
        separator,
        ms % 1000
    )
}

fn ass_time(secs: f64) -> String {
    let centis = (secs_to_ms(secs) + 5) / 10;
    let secs = centis / 100;
    format!(
        "{}:{:02}:{:02}.{:02}",
        secs / 3600,
        (secs % 3600) / 60,
        secs % 60,
        centis % 100
    )
}

/// SRT/VTT treat `<...>` as markup and decode `&amp;`-style entities.
fn escape_markup(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

/// ASS dialogue text uses `\N` for newlines and `\\` for a literal backslash.
/// shortcut: override-looking `{...}` blocks are left literal; `ass::parse`
/// treats them as tags, so a brace pair cannot round-trip losslessly.
fn escape_ass(text: &str) -> String {
    text.replace('\\', "\\\\").replace('\n', "\\N")
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use crate::ass;

    use super::*;

    fn cue(start: f64, end: f64, text: &str) -> Cue {
        Cue {
            start,
            end,
            text: text.to_owned(),
        }
    }

    fn sample() -> SubtitleSync {
        SubtitleSync::new(&[
            cue(1.0, 2.0, "one"),
            cue(3.0, 4.5, "two"),
            cue(10.0, 11.0, "three"),
        ])
        .unwrap()
    }

    fn times(editor: &SubtitleSync) -> Vec<(i64, i64)> {
        editor
            .cues()
            .iter()
            .map(|cue| (secs_to_ms(cue.start), secs_to_ms(cue.end)))
            .collect()
    }

    fn snapshot(editor: &SubtitleSync) -> Vec<(i64, i64, String)> {
        editor
            .cues()
            .iter()
            .map(|cue| (secs_to_ms(cue.start), secs_to_ms(cue.end), cue.text.clone()))
            .collect()
    }

    #[test]
    fn shift_scale_undo_redo_and_reset() {
        let mut editor = sample();
        editor.shift(500).unwrap();
        assert_eq!(times(&editor)[0], (1500, 2500));
        editor.scale(2.0, ScaleAnchor::Origin).unwrap();
        assert_eq!(times(&editor)[0], (3000, 5000));

        let diff = editor.diff();
        assert_eq!(diff.changed_cues, 3);
        assert!(diff.start_delta_ms > 0 && diff.end_delta_ms > 0);
        assert_eq!(diff.first_changed, Some(0));
        assert_eq!(diff.last_changed, Some(2));
        assert!(diff.to_string().contains("3/3 cues changed"));

        assert!(editor.can_undo());
        assert!(editor.undo());
        assert_eq!(times(&editor)[0], (1500, 2500));
        assert!(editor.can_redo());
        assert!(editor.redo());
        assert_eq!(times(&editor)[0], (3000, 5000));
        assert!(editor.undo());
        assert!(editor.undo());
        assert_eq!(times(&editor)[0], (1000, 2000));
        assert!(!editor.is_dirty());
        assert!(!editor.undo());
        assert!(!editor.reset());

        editor.shift(250).unwrap();
        assert!(editor.reset());
        assert!(!editor.is_dirty());
        assert!(editor.undo());
        assert!(editor.is_dirty());
        editor.reset();
        assert!(!editor.can_redo());
    }

    #[test]
    fn scale_anchors_first_and_last() {
        let mut first = sample();
        first.scale(2.0, ScaleAnchor::First).unwrap();
        assert_eq!(times(&first)[0], (1000, 3000));
        assert_eq!(times(&first)[2], (19000, 21000));

        let mut last = sample();
        last.scale(0.5, ScaleAnchor::Last).unwrap();
        assert_eq!(times(&last)[0], (6000, 6500));
        assert_eq!(times(&last)[2], (10500, 11000));
    }

    #[test]
    fn per_cue_edits_start_and_end() {
        let mut editor = sample();
        editor.set_cue_time(1, TimeField::Start, 3_250).unwrap();
        assert_eq!(times(&editor)[1], (3250, 4500));
        editor.set_cue_time(1, TimeField::End, 5_000).unwrap();
        assert_eq!(times(&editor)[1], (3250, 5000));
        assert_eq!(editor.diff().changed_cues, 1);
        assert_eq!(editor.diff().first_changed, Some(1));
        assert_eq!(
            editor.set_cue_time(3, TimeField::Start, 0),
            Err(SyncError::CueOutOfRange(3))
        );
    }

    #[test]
    fn edits_clamp_non_negative_and_invalid_order() {
        let mut editor = sample();
        editor.edit_cue(0, -500, 500).unwrap();
        assert_eq!(times(&editor)[0], (0, 500));
        editor.edit_cue(0, 2_000, 1_000).unwrap();
        assert_eq!(times(&editor)[0], (2000, 2001));

        editor.reset();
        editor.shift(-5_000).unwrap();
        let clamped = times(&editor);
        assert_eq!(clamped[0], (0, 1));
        assert_eq!(clamped[1], (0, 1));
        assert_eq!(clamped[2], (5000, 6000));
    }

    #[test]
    fn times_round_to_milliseconds() {
        let editor = SubtitleSync::new(&[cue(1.0004, 2.0006, "rounded")]).unwrap();
        assert_eq!(times(&editor), vec![(1000, 2001)]);
    }

    #[test]
    fn srt_vtt_and_ass_export_roundtrip() {
        let mut editor = sample();
        editor.shift(500).unwrap();

        let srt = editor.export_srt();
        assert!(srt.starts_with("1\n00:00:01,500 --> 00:00:02,500\none\n\n"));
        let reparsed =
            SubtitleSync::new(&subs::from_text(Path::new("out.srt"), &srt).unwrap().cues).unwrap();
        assert_eq!(snapshot(&reparsed), snapshot(&editor));

        let vtt = editor.export_vtt();
        assert!(vtt.starts_with("WEBVTT\n\n00:00:01.500 --> 00:00:02.500\none\n\n"));
        let reparsed =
            SubtitleSync::new(&subs::from_text(Path::new("out.vtt"), &vtt).unwrap().cues).unwrap();
        assert_eq!(snapshot(&reparsed), snapshot(&editor));

        assert_eq!(editor.export(SubtitleFormat::Srt), srt);
        assert_eq!(editor.export(SubtitleFormat::Vtt), vtt);

        let ass_text = editor.export_ass();
        assert!(ass_text.contains("Dialogue: 0,0:00:01.50,0:00:02.50,Default,,0,0,0,,one\n"));
        let document = ass::parse(&ass_text);
        assert_eq!(document.events.len(), 3);
        for (event, cue) in document.events.iter().zip(editor.cues()) {
            assert!((event.start - cue.start).abs() < 1e-6);
            assert!((event.end - cue.end).abs() < 1e-6);
            let text: String = event.runs.iter().map(|run| run.text.as_str()).collect();
            assert_eq!(text, cue.text);
        }
    }

    #[test]
    fn unicode_and_markup_are_escaped_for_export() {
        let text = "Héllo & <世界> 😀\nsecond line";
        let editor = SubtitleSync::new(&[cue(0.0, 1.0, text)]).unwrap();

        let srt = editor.export_srt();
        assert!(srt.contains("Héllo &amp; &lt;世界&gt; 😀\nsecond line"));
        assert_eq!(
            subs::from_text(Path::new("u.srt"), &srt).unwrap().cues[0].text,
            text
        );

        let vtt = editor.export_vtt();
        assert_eq!(
            subs::from_text(Path::new("u.vtt"), &vtt).unwrap().cues[0].text,
            text
        );

        let ass_text = editor.export_ass();
        assert!(ass_text.contains("Héllo & <世界> 😀\\Nsecond line"));
        let document = ass::parse(&ass_text);
        let text_back: String = document.events[0]
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect();
        assert_eq!(text_back, text);
    }

    #[test]
    fn empty_subtitle_exports_headers_and_ignores_edits() {
        let mut editor = SubtitleSync::new(&[]).unwrap();
        assert!(editor.is_empty());
        assert_eq!(editor.export_srt(), "");
        assert_eq!(editor.export_vtt(), "WEBVTT\n\n");
        assert_eq!(editor.export_ass(), ASS_HEADER);
        editor.shift(100).unwrap();
        editor.scale(2.0, ScaleAnchor::Origin).unwrap();
        assert_eq!(
            editor.set_cue_time(0, TimeField::Start, 0),
            Err(SyncError::CueOutOfRange(0))
        );
        assert!(!editor.undo() && !editor.redo() && !editor.reset());
        assert_eq!(editor.diff(), DiffSummary::default());
        assert!(editor.warnings().is_empty());
    }

    #[test]
    fn bounds_are_enforced() {
        let mut editor = sample();
        assert_eq!(
            editor.shift(MAX_SHIFT_MS + 1),
            Err(SyncError::ShiftOutOfRange(MAX_SHIFT_MS + 1))
        );
        assert_eq!(
            editor.shift(-MAX_SHIFT_MS - 1),
            Err(SyncError::ShiftOutOfRange(-MAX_SHIFT_MS - 1))
        );
        assert!(matches!(
            editor.scale(MAX_SCALE + 1.0, ScaleAnchor::Origin),
            Err(SyncError::ScaleOutOfRange(_))
        ));
        assert!(matches!(
            editor.scale(f64::NAN, ScaleAnchor::Origin),
            Err(SyncError::ScaleOutOfRange(_))
        ));
        assert!(!editor.is_dirty());

        let long = SubtitleSync::new(&[cue(0.0, 1800.0, "long")]).unwrap();
        let mut long = long;
        assert_eq!(
            long.scale(3.0, ScaleAnchor::Origin),
            Err(SyncError::DurationOutOfRange)
        );

        let many: Vec<Cue> = (0..=MAX_CUES)
            .map(|index| cue(index as f64, index as f64 + 0.5, "x"))
            .collect();
        assert_eq!(
            SubtitleSync::new(&many).unwrap_err(),
            SyncError::TooManyCues(MAX_CUES + 1)
        );
        assert_eq!(
            SubtitleSync::new(&[cue(90_000.0, 90_001.0, "far")]).unwrap_err(),
            SyncError::TimeOutOfRange
        );
        assert_eq!(
            SubtitleSync::new(&[cue(f64::NAN, 1.0, "nan")]).unwrap_err(),
            SyncError::NonFinite
        );
        assert_eq!(
            SubtitleSync::new(&[cue(-1.0, 1.0, "negative")]).unwrap_err(),
            SyncError::NegativeTime
        );
        assert_eq!(
            SubtitleSync::new(&[cue(1.0, 1.0, "empty duration")]).unwrap_err(),
            SyncError::InvalidDuration
        );
        assert_eq!(
            validate(&[cue(1.0004, 2.0, "unaligned")]).unwrap_err(),
            SyncError::NotMsAligned
        );
    }

    #[test]
    fn overlap_and_out_of_order_warnings() {
        let mut editor =
            SubtitleSync::new(&[cue(1.0, 2.0, "a"), cue(3.0, 4.0, "b"), cue(5.0, 6.0, "c")])
                .unwrap();
        assert!(editor.warnings().is_empty());

        editor.edit_cue(1, 1_500, 4_000).unwrap();
        let warnings = editor.warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].first, 0);
        assert_eq!(warnings[0].second, 1);
        assert_eq!(warnings[0].kind, WarningKind::Overlap);

        editor.edit_cue(1, 500, 1_000).unwrap();
        let warnings = editor.warnings();
        assert_eq!(warnings.len(), 1);
        assert_eq!(warnings[0].kind, WarningKind::OutOfOrder);
        assert_eq!(editor.diff().overlap_warnings, warnings.len());
    }

    #[test]
    fn history_is_bounded() {
        let mut editor = sample();
        for _ in 0..MAX_HISTORY + 5 {
            editor.shift(1).unwrap();
        }
        for _ in 0..MAX_HISTORY {
            assert!(editor.undo());
        }
        assert!(!editor.undo());
        assert_eq!(times(&editor)[0], (1005, 2005));
    }
}
