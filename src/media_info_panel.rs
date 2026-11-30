//! UI-free media-info panel model.
//!
//! Turns a [`MediaInfo`] snapshot plus caller-supplied display facts into a
//! stable, bounded list of sections and rows. No GPUI, probing, network or
//! engine access: a native panel renders this model and forwards navigation
//! keys to it.

use std::collections::BTreeMap;
use std::path::Path;

use crate::player::format_time;
use crate::probe::{source_display, MediaInfo};
use crate::track_model::{ExternalSubtitle, SubtitleChoice};

const MAX_ROWS_PER_SECTION: usize = 64;
const MAX_FIELD_CHARS: usize = 96;
const MAX_BUNDLE_CHARS: usize = 8 * 1024;
const MAX_SUMMARY_CHARS: usize = 512;

const UNKNOWN: &str = "unknown";

/// Extra facts the probe snapshot does not carry. Everything is optional:
/// absent values render as [`UNKNOWN`] rather than being dropped.
#[derive(Debug, Clone, Default)]
pub struct MediaDetails {
    pub container: Option<String>,
    pub video_profile: Option<String>,
    pub bit_depth: Option<u32>,
    pub hdr: Option<String>,
    /// Channel count keyed by absolute audio stream index.
    pub audio_channels: BTreeMap<u32, u32>,
    /// Absolute stream index flagged default by the container.
    pub default_audio: Option<u32>,
    /// Currently playing audio stream; `None` means auto/none.
    pub selected_audio: Option<u32>,
    pub selected_subtitle: SubtitleChoice,
    pub external_subtitles: Vec<ExternalSubtitle>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SectionId {
    File,
    Container,
    Video,
    Audio,
    Subtitles,
    Chapters,
}

impl SectionId {
    pub fn title(self) -> &'static str {
        match self {
            Self::File => "File",
            Self::Container => "Container",
            Self::Video => "Video",
            Self::Audio => "Audio",
            Self::Subtitles => "Subtitles",
            Self::Chapters => "Chapters",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelRow {
    pub label: String,
    pub value: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PanelSection {
    pub id: SectionId,
    /// `false` when the section has no data; a reason is always supplied then.
    pub expanded: bool,
    pub disabled_reason: Option<String>,
    pub rows: Vec<PanelRow>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PanelFocus {
    pub section: usize,
    /// `None` focuses the section header rather than a row.
    pub row: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaInfoPanel {
    pub sections: Vec<PanelSection>,
    pub focus: PanelFocus,
}

impl MediaInfoPanel {
    pub fn build(info: &MediaInfo, source: Option<&Path>, details: &MediaDetails) -> Self {
        let sections = vec![
            file_section(info, source),
            container_section(info, details),
            video_section(info, details),
            audio_section(info, details),
            subtitle_section(info, details),
            chapter_section(info),
        ];
        let focus = nav_targets(&sections)
            .first()
            .copied()
            .unwrap_or(PanelFocus {
                section: 0,
                row: None,
            });
        Self { sections, focus }
    }

    pub fn is_enabled(&self, section: usize) -> bool {
        self.sections
            .get(section)
            .is_some_and(|section| section.disabled_reason.is_none())
    }

    /// Expand/collapse a section. Disabled sections stay inert and a collapsed
    /// section pulls focus out of its rows.
    pub fn toggle_section(&mut self, section: usize) -> bool {
        let Some(target) = self.sections.get_mut(section) else {
            return false;
        };
        if target.disabled_reason.is_some() {
            return false;
        }
        target.expanded = !target.expanded;
        if !target.expanded && self.focus.section == section && self.focus.row.is_some() {
            self.focus.row = None;
        }
        true
    }

    /// Click/select a target explicitly. Returns `false` for disabled sections
    /// or out-of-range rows.
    pub fn set_focus(&mut self, section: usize, row: Option<usize>) -> bool {
        let focus = PanelFocus { section, row };
        if nav_targets(&self.sections).contains(&focus) {
            self.focus = focus;
            true
        } else {
            false
        }
    }

    pub fn move_down(&mut self) -> bool {
        self.move_by(1)
    }

    pub fn move_up(&mut self) -> bool {
        self.move_by(-1)
    }

    pub fn home(&mut self) -> bool {
        self.jump(0)
    }

    pub fn end(&mut self) -> bool {
        self.jump(usize::MAX)
    }

    /// Copyable label/value of the focused header or row.
    pub fn focused_text(&self) -> Option<String> {
        let section = self.sections.get(self.focus.section)?;
        match self.focus.row {
            None => Some(section.id.title().to_owned()),
            Some(index) => {
                let row = section.rows.get(index)?;
                Some(format!("{}: {}", row.label, row.value))
            }
        }
    }

    /// Bounded, plain-text bundle suitable for a clipboard copy.
    pub fn clipboard_bundle(&self) -> String {
        let mut out = String::with_capacity(512);
        let mut used = 0;
        // Reserve room so the truncation marker always fits.
        let content_limit = MAX_BUNDLE_CHARS - 16;
        let mut truncated = false;
        if !append_line(&mut out, &mut used, "Nova Player media info", content_limit) {
            truncated = true;
        }
        if !truncated {
            'sections: for section in &self.sections {
                if !append_line(&mut out, &mut used, section.id.title(), content_limit) {
                    truncated = true;
                    break 'sections;
                }
                if let Some(reason) = &section.disabled_reason {
                    let line = format!("  ({reason})");
                    if !append_line(&mut out, &mut used, &line, content_limit) {
                        truncated = true;
                        break 'sections;
                    }
                    continue;
                }
                for row in &section.rows {
                    let line = format!("  {}: {}", row.label, row.value);
                    if !append_line(&mut out, &mut used, &line, content_limit) {
                        truncated = true;
                        break 'sections;
                    }
                }
            }
        }
        if truncated {
            let _ = append_line(&mut out, &mut used, "(truncated)", MAX_BUNDLE_CHARS);
        }
        out
    }

    /// Compact single-line summary for a HUD or tooltip.
    pub fn summary(&self) -> String {
        let field = |id: SectionId, label: &str| -> Option<&str> {
            self.sections
                .iter()
                .find(|section| section.id == id)
                .and_then(|section| section.rows.iter().find(|row| row.label == label))
                .map(|row| row.value.as_str())
        };
        let count = |id: SectionId| -> usize {
            self.sections
                .iter()
                .find(|section| section.id == id)
                .map(|section| {
                    section
                        .rows
                        .iter()
                        .filter(|row| row.label != "More")
                        .count()
                })
                .unwrap_or(0)
        };
        let audio_codec = self
            .sections
            .iter()
            .find(|section| section.id == SectionId::Audio)
            .and_then(|section| {
                section
                    .rows
                    .iter()
                    .find(|row| row.label.starts_with("Track "))
            })
            .map(|row| row.value.as_str())
            .unwrap_or(UNKNOWN);
        let mut out = [
            format!(
                "Container: {}",
                field(SectionId::Container, "Format").unwrap_or(UNKNOWN)
            ),
            format!(
                "Duration: {}",
                field(SectionId::Container, "Duration").unwrap_or(UNKNOWN)
            ),
            format!(
                "Resolution: {}",
                field(SectionId::Container, "Resolution").unwrap_or(UNKNOWN)
            ),
            format!(
                "FPS: {}",
                field(SectionId::Container, "Frame rate").unwrap_or(UNKNOWN)
            ),
            format!(
                "Video: {}",
                field(SectionId::Video, "Codec").unwrap_or(UNKNOWN)
            ),
            format!("Audio: {audio_codec}"),
            format!("Audio tracks: {}", count(SectionId::Audio)),
            format!("Subtitles: {}", count(SectionId::Subtitles)),
            format!("Chapters: {}", count(SectionId::Chapters)),
        ]
        .join(" | ");
        truncate_chars(&mut out, MAX_SUMMARY_CHARS);
        out
    }

    fn move_by(&mut self, delta: isize) -> bool {
        let targets = nav_targets(&self.sections);
        if targets.is_empty() {
            return false;
        }
        let current = targets
            .iter()
            .position(|focus| *focus == self.focus)
            .unwrap_or(0);
        let next = (current as isize + delta).clamp(0, targets.len() as isize - 1) as usize;
        if next == current {
            return false;
        }
        self.focus = targets[next];
        true
    }

    fn jump(&mut self, target: usize) -> bool {
        let targets = nav_targets(&self.sections);
        let Some(next) = targets.get(target.min(targets.len().saturating_sub(1))) else {
            return false;
        };
        if *next == self.focus {
            return false;
        }
        self.focus = *next;
        true
    }
}

fn nav_targets(sections: &[PanelSection]) -> Vec<PanelFocus> {
    let mut targets = Vec::new();
    for (section, panel) in sections.iter().enumerate() {
        if panel.disabled_reason.is_some() {
            continue;
        }
        targets.push(PanelFocus { section, row: None });
        if panel.expanded {
            for row in 0..panel.rows.len() {
                targets.push(PanelFocus {
                    section,
                    row: Some(row),
                });
            }
        }
    }
    targets
}

fn file_section(info: &MediaInfo, source: Option<&Path>) -> PanelSection {
    let source = source
        .map(source_display)
        .unwrap_or_else(|| UNKNOWN.to_owned());
    let title = info.title.as_deref().unwrap_or(UNKNOWN);
    PanelSection {
        id: SectionId::File,
        expanded: true,
        disabled_reason: None,
        rows: vec![row("Source", source), row("Title", title)],
    }
}

fn container_section(info: &MediaInfo, details: &MediaDetails) -> PanelSection {
    let duration = if info.duration.is_finite() && info.duration > 0.0 {
        format_time(info.duration)
    } else {
        UNKNOWN.to_owned()
    };
    let resolution = if info.width > 0 && info.height > 0 {
        format!("{}x{}", info.width, info.height)
    } else {
        UNKNOWN.to_owned()
    };
    let fps = if info.fps.is_finite() && info.fps > 0.0 {
        format!("{:.2}", info.fps)
    } else {
        UNKNOWN.to_owned()
    };
    PanelSection {
        id: SectionId::Container,
        expanded: true,
        disabled_reason: None,
        rows: vec![
            row("Format", details.container.as_deref().unwrap_or(UNKNOWN)),
            row("Duration", duration),
            row("Resolution", resolution),
            row("Frame rate", fps),
        ],
    }
}

fn video_section(info: &MediaInfo, details: &MediaDetails) -> PanelSection {
    if !info.has_video {
        return disabled_section(SectionId::Video, "no video stream");
    }
    let bit_depth = details
        .bit_depth
        .map(|depth| format!("{depth} bit"))
        .unwrap_or_else(|| UNKNOWN.to_owned());
    PanelSection {
        id: SectionId::Video,
        expanded: true,
        disabled_reason: None,
        rows: vec![
            row("Codec", codec(&info.video_codec)),
            row(
                "Profile",
                details.video_profile.as_deref().unwrap_or(UNKNOWN),
            ),
            row("Bit depth", bit_depth),
            row("HDR", details.hdr.as_deref().unwrap_or(UNKNOWN)),
        ],
    }
}

fn audio_section(info: &MediaInfo, details: &MediaDetails) -> PanelSection {
    if !info.has_audio || info.audio_tracks.is_empty() {
        return disabled_section(SectionId::Audio, "no audio tracks");
    }
    let rows = info
        .audio_tracks
        .iter()
        .take(MAX_ROWS_PER_SECTION)
        .map(|track| {
            let mut parts = vec![
                codec(&track.codec),
                details
                    .audio_channels
                    .get(&track.index)
                    .map(|channels| format!("{channels} ch"))
                    .unwrap_or_else(|| UNKNOWN.to_owned()),
                language(&track.language),
            ];
            if details.default_audio == Some(track.index) {
                parts.push("default".to_owned());
            }
            if details.selected_audio == Some(track.index) {
                parts.push("selected".to_owned());
            }
            row(format!("Track {}", track.index), parts.join(", "))
        })
        .collect();
    PanelSection {
        id: SectionId::Audio,
        expanded: true,
        disabled_reason: None,
        rows: cap_rows(rows, info.audio_tracks.len()),
    }
}

fn subtitle_section(info: &MediaInfo, details: &MediaDetails) -> PanelSection {
    let total = info.subtitle_tracks.len() + details.external_subtitles.len();
    if total == 0 {
        return disabled_section(SectionId::Subtitles, "no subtitles");
    }
    let mut rows: Vec<PanelRow> = info
        .subtitle_tracks
        .iter()
        .take(MAX_ROWS_PER_SECTION)
        .map(|track| {
            let mut parts = vec![codec(&track.codec), language(&track.language)];
            if is_forced(track.title.as_deref()) {
                parts.push("forced".to_owned());
            }
            if is_sdh(track.title.as_deref()) {
                parts.push("SDH".to_owned());
            }
            if details.selected_subtitle == SubtitleChoice::Embedded(track.index) {
                parts.push("selected".to_owned());
            }
            row(format!("Track {}", track.index), parts.join(", "))
        })
        .collect();
    if rows.len() < MAX_ROWS_PER_SECTION {
        rows.extend(
            details
                .external_subtitles
                .iter()
                .take(MAX_ROWS_PER_SECTION - rows.len())
                .map(|subtitle| {
                    let id = Path::new(&subtitle.id);
                    let mut parts = vec![subtitle_format(id), language(&subtitle.language)];
                    if subtitle.forced || is_forced(subtitle.title.as_deref()) {
                        parts.push("forced".to_owned());
                    }
                    if is_sdh(subtitle.title.as_deref()) {
                        parts.push("SDH".to_owned());
                    }
                    parts.push("external".to_owned());
                    if matches!(
                        &details.selected_subtitle,
                        SubtitleChoice::External(selected) if selected == &subtitle.id
                    ) {
                        parts.push("selected".to_owned());
                    }
                    row(format!("External {}", source_display(id)), parts.join(", "))
                }),
        );
    }
    PanelSection {
        id: SectionId::Subtitles,
        expanded: true,
        disabled_reason: None,
        rows: cap_rows(rows, total),
    }
}

fn chapter_section(info: &MediaInfo) -> PanelSection {
    if info.chapters.is_empty() {
        return disabled_section(SectionId::Chapters, "no chapters");
    }
    let mut chapters: Vec<_> = info.chapters.iter().collect();
    chapters.sort_by(|left, right| {
        left.start
            .total_cmp(&right.start)
            .then_with(|| left.id.cmp(&right.id))
    });
    let total = chapters.len();
    let rows = chapters
        .into_iter()
        .take(MAX_ROWS_PER_SECTION)
        .enumerate()
        .map(|(position, chapter)| {
            let name = chapter
                .title
                .as_deref()
                .filter(|title| !title.trim().is_empty())
                .unwrap_or("Untitled");
            row(
                format!("#{}", position + 1),
                format!("{} @ {}", sanitize(name), format_time(chapter.start)),
            )
        })
        .collect();
    PanelSection {
        id: SectionId::Chapters,
        expanded: true,
        disabled_reason: None,
        rows: cap_rows(rows, total),
    }
}

/// Extension only: a URL id can carry a query string after the extension.
fn subtitle_format(id: &Path) -> String {
    let extension = id
        .extension()
        .and_then(|extension| extension.to_str())
        .unwrap_or_default();
    let token: String = extension
        .chars()
        .take_while(|ch| ch.is_ascii_alphanumeric())
        .collect();
    if token.is_empty() {
        "external".to_owned()
    } else {
        token.to_ascii_lowercase()
    }
}

fn disabled_section(id: SectionId, reason: &str) -> PanelSection {
    PanelSection {
        id,
        expanded: false,
        disabled_reason: Some(reason.to_owned()),
        rows: Vec::new(),
    }
}

fn cap_rows(mut rows: Vec<PanelRow>, total: usize) -> Vec<PanelRow> {
    if total > MAX_ROWS_PER_SECTION {
        rows.truncate(MAX_ROWS_PER_SECTION - 1);
        rows.push(row(
            "More",
            format!("{} more", total - (MAX_ROWS_PER_SECTION - 1)),
        ));
    }
    rows
}

fn row(label: impl AsRef<str>, value: impl AsRef<str>) -> PanelRow {
    PanelRow {
        label: sanitize(label.as_ref()),
        value: sanitize(value.as_ref()),
    }
}

fn codec(value: &str) -> String {
    let value = value.trim();
    if value.is_empty() {
        UNKNOWN.to_owned()
    } else {
        sanitize(value)
    }
}

fn language(value: &Option<String>) -> String {
    match value.as_deref().map(str::trim) {
        Some(tag)
            if !tag.is_empty()
                && !tag.eq_ignore_ascii_case("und")
                && !tag.eq_ignore_ascii_case("unknown") =>
        {
            sanitize(tag)
        }
        _ => UNKNOWN.to_owned(),
    }
}

fn is_forced(title: Option<&str>) -> bool {
    title.is_some_and(|title| title.to_ascii_lowercase().contains("forced"))
}

fn is_sdh(title: Option<&str>) -> bool {
    title.is_some_and(|title| {
        let title = title.to_ascii_lowercase();
        title.contains("sdh") || title.contains("hearing impaired")
    })
}

/// Collapse whitespace/control characters, cap length, and never return empty.
fn sanitize(input: &str) -> String {
    let mut out = String::with_capacity(input.len().min(MAX_FIELD_CHARS));
    let mut count = 0;
    let mut pending_space = false;
    let mut truncated = false;
    for ch in input.chars() {
        if count == MAX_FIELD_CHARS {
            truncated = true;
            break;
        }
        if ch.is_control() || ch.is_whitespace() {
            pending_space = !out.is_empty();
        } else {
            if pending_space {
                out.push(' ');
                count += 1;
                pending_space = false;
            }
            if count == MAX_FIELD_CHARS {
                truncated = true;
                break;
            }
            out.push(ch);
            count += 1;
        }
    }
    if out.is_empty() {
        return UNKNOWN.to_owned();
    }
    if truncated {
        out.pop();
        out.push('…');
    }
    out
}

fn append_line(out: &mut String, used: &mut usize, line: &str, limit: usize) -> bool {
    let cost = line.chars().count() + 1;
    if used.saturating_add(cost) > limit {
        return false;
    }
    out.push_str(line);
    out.push('\n');
    *used += cost;
    true
}

fn truncate_chars(text: &mut String, limit: usize) {
    if text.chars().count() > limit {
        *text = text.chars().take(limit).collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::{ChapterInfo, TrackInfo};
    use std::collections::BTreeMap;

    fn track(index: u32, codec: &str, language: Option<&str>, title: Option<&str>) -> TrackInfo {
        TrackInfo {
            index,
            codec: codec.to_owned(),
            language: language.map(str::to_owned),
            title: title.map(str::to_owned),
        }
    }

    fn chapter(id: i64, start: f64, title: Option<&str>) -> ChapterInfo {
        ChapterInfo {
            id: Some(id),
            start,
            end: start + 10.0,
            title: title.map(str::to_owned),
        }
    }

    fn rich_info() -> MediaInfo {
        MediaInfo {
            duration: 125.0,
            width: 1920,
            height: 1080,
            fps: 30_000.0 / 1_001.0,
            video_codec: "hevc".into(),
            has_video: true,
            has_audio: true,
            title: Some("Sample".into()),
            audio_tracks: vec![track(1, "aac", Some("eng"), None)],
            subtitle_tracks: vec![track(3, "subrip", Some("fra"), Some("English [forced]"))],
            chapters: vec![chapter(2, 10.0, Some("Intro")), chapter(1, 0.0, None)],
            ..MediaInfo::default()
        }
    }

    fn rich_details() -> MediaDetails {
        let mut audio_channels = BTreeMap::new();
        audio_channels.insert(1, 6);
        MediaDetails {
            container: Some("matroska".into()),
            video_profile: Some("Main 10".into()),
            bit_depth: Some(10),
            hdr: Some("HDR10".into()),
            audio_channels,
            default_audio: Some(1),
            selected_audio: Some(1),
            selected_subtitle: SubtitleChoice::Embedded(3),
            external_subtitles: vec![ExternalSubtitle {
                id: "subs/extra.srt".into(),
                language: Some("eng".into()),
                title: Some("English SDH".into()),
                forced: false,
            }],
        }
    }

    fn field<'a>(panel: &'a MediaInfoPanel, id: SectionId, label: &str) -> &'a str {
        panel
            .sections
            .iter()
            .find(|section| section.id == id)
            .and_then(|section| section.rows.iter().find(|row| row.label == label))
            .map(|row| row.value.as_str())
            .unwrap_or("")
    }

    #[test]
    fn full_panel_has_stable_sections_labels_and_flags() {
        let panel = MediaInfoPanel::build(
            &rich_info(),
            Some(Path::new(r"C:\Media\sample.mkv")),
            &rich_details(),
        );
        assert_eq!(
            panel
                .sections
                .iter()
                .map(|section| section.id)
                .collect::<Vec<_>>(),
            vec![
                SectionId::File,
                SectionId::Container,
                SectionId::Video,
                SectionId::Audio,
                SectionId::Subtitles,
                SectionId::Chapters,
            ]
        );
        assert!(panel.sections.iter().all(|section| section.expanded));
        assert!(panel
            .sections
            .iter()
            .all(|section| section.disabled_reason.is_none()));
        assert_eq!(
            field(&panel, SectionId::File, "Source"),
            r"C:\Media\sample.mkv"
        );
        assert_eq!(field(&panel, SectionId::File, "Title"), "Sample");
        assert_eq!(field(&panel, SectionId::Container, "Format"), "matroska");
        assert_eq!(field(&panel, SectionId::Container, "Duration"), "2:05");
        assert_eq!(
            field(&panel, SectionId::Container, "Resolution"),
            "1920x1080"
        );
        assert_eq!(field(&panel, SectionId::Container, "Frame rate"), "29.97");
        assert_eq!(field(&panel, SectionId::Video, "Codec"), "hevc");
        assert_eq!(field(&panel, SectionId::Video, "Profile"), "Main 10");
        assert_eq!(field(&panel, SectionId::Video, "Bit depth"), "10 bit");
        assert_eq!(field(&panel, SectionId::Video, "HDR"), "HDR10");
        assert_eq!(
            field(&panel, SectionId::Audio, "Track 1"),
            "aac, 6 ch, eng, default, selected"
        );
        assert_eq!(
            field(&panel, SectionId::Subtitles, "Track 3"),
            "subrip, fra, forced, selected"
        );
        assert_eq!(
            field(&panel, SectionId::Subtitles, "External subs/extra.srt"),
            "srt, eng, SDH, external"
        );
        assert_eq!(field(&panel, SectionId::Chapters, "#1"), "Untitled @ 0:00");
        assert_eq!(field(&panel, SectionId::Chapters, "#2"), "Intro @ 0:10");
    }

    #[test]
    fn missing_fields_use_placeholders_and_empty_sections_are_disabled() {
        let panel = MediaInfoPanel::build(&MediaInfo::default(), None, &MediaDetails::default());
        assert_eq!(field(&panel, SectionId::File, "Source"), UNKNOWN);
        assert_eq!(field(&panel, SectionId::File, "Title"), UNKNOWN);
        assert_eq!(field(&panel, SectionId::Container, "Format"), UNKNOWN);
        assert_eq!(field(&panel, SectionId::Container, "Duration"), UNKNOWN);
        assert_eq!(field(&panel, SectionId::Container, "Resolution"), UNKNOWN);
        assert_eq!(field(&panel, SectionId::Container, "Frame rate"), UNKNOWN);
        for (id, reason) in [
            (SectionId::Video, "no video stream"),
            (SectionId::Audio, "no audio tracks"),
            (SectionId::Subtitles, "no subtitles"),
            (SectionId::Chapters, "no chapters"),
        ] {
            let section = panel
                .sections
                .iter()
                .find(|section| section.id == id)
                .unwrap();
            assert_eq!(section.disabled_reason.as_deref(), Some(reason));
            assert!(section.rows.is_empty());
            assert!(!section.expanded);
        }
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 0,
                row: None
            }
        );
        assert_eq!(
            panel.summary(),
            "Container: unknown | Duration: unknown | Resolution: unknown | FPS: unknown | Video: unknown | Audio: unknown | Audio tracks: 0 | Subtitles: 0 | Chapters: 0"
        );
    }

    #[test]
    fn many_tracks_and_chapters_are_capped_with_a_more_row() {
        let mut info = rich_info();
        info.audio_tracks = (0..200).map(|i| track(i, "aac", None, None)).collect();
        info.subtitle_tracks = (0..200)
            .map(|i| track(i + 500, "subrip", None, None))
            .collect();
        info.chapters = (0..200)
            .map(|i| chapter(i as i64, i as f64, None))
            .collect();
        let mut details = rich_details();
        details.external_subtitles = (0..200)
            .map(|i| ExternalSubtitle {
                id: format!("s{i}.srt"),
                language: None,
                title: None,
                forced: false,
            })
            .collect();
        let panel = MediaInfoPanel::build(&info, None, &details);
        for section in &panel.sections {
            assert!(
                section.rows.len() <= MAX_ROWS_PER_SECTION,
                "{:?} has {} rows",
                section.id,
                section.rows.len()
            );
        }
        assert_eq!(
            field(&panel, SectionId::Audio, "More"),
            format!("{} more", 200 - (MAX_ROWS_PER_SECTION - 1))
        );
        assert_eq!(
            field(&panel, SectionId::Subtitles, "More"),
            format!("{} more", 400 - (MAX_ROWS_PER_SECTION - 1))
        );
        assert_eq!(
            field(&panel, SectionId::Chapters, "More"),
            format!("{} more", 200 - (MAX_ROWS_PER_SECTION - 1))
        );
    }

    #[test]
    fn malicious_labels_control_chars_and_newlines_are_sanitized() {
        let mut info = rich_info();
        info.title = Some("A\nB\r\nC\u{0000}D".into());
        info.video_codec = "h264\nInjected".into();
        info.audio_tracks = vec![track(1, "aac\0hidden", Some("eng\nfra"), None)];
        info.subtitle_tracks = vec![track(
            3,
            "ass\r\nforced",
            Some("fra\tspa"),
            Some("English [forced]\nSDH"),
        )];
        info.chapters = vec![chapter(1, 0.0, Some("Open\nSecret\u{0007}"))];
        let mut details = rich_details();
        details.container = Some("matroska\nforged".into());
        details.video_profile = Some("Main\n10".into());
        details.hdr = Some("HDR10\r\ninjected".into());
        details.external_subtitles = vec![ExternalSubtitle {
            id: "a\nb.srt".into(),
            language: Some("eng\nspa".into()),
            title: Some("forced\u{0000}SDH".into()),
            forced: false,
        }];
        let panel = MediaInfoPanel::build(&info, None, &details);
        for section in &panel.sections {
            for row in &section.rows {
                assert!(
                    !row.label.chars().any(|ch| ch.is_control()),
                    "{:?}",
                    row.label
                );
                assert!(
                    !row.value.chars().any(|ch| ch.is_control()),
                    "{:?}",
                    row.value
                );
                assert!(row.label.chars().count() <= MAX_FIELD_CHARS);
                assert!(row.value.chars().count() <= MAX_FIELD_CHARS);
            }
        }
        assert_eq!(field(&panel, SectionId::File, "Title"), "A B C D");
        assert_eq!(
            field(&panel, SectionId::Container, "Format"),
            "matroska forged"
        );
        assert_eq!(field(&panel, SectionId::Video, "Codec"), "h264 Injected");
        assert_eq!(field(&panel, SectionId::Video, "HDR"), "HDR10 injected");
        assert_eq!(
            field(&panel, SectionId::Audio, "Track 1"),
            "aac hidden, 6 ch, eng fra, default, selected"
        );
        assert_eq!(
            field(&panel, SectionId::Subtitles, "Track 3"),
            "ass forced, fra spa, forced, SDH, selected"
        );
        assert!(field(&panel, SectionId::Chapters, "#1").starts_with("Open Secret"));
        assert!(
            !panel
                .clipboard_bundle()
                .chars()
                .any(|ch| ch.is_control() && ch != '\n'),
            "only the deliberate line breaks may be control characters"
        );
        assert!(!panel.summary().contains('\n'));
    }

    #[test]
    fn network_source_and_external_ids_are_redacted() {
        let mut details = rich_details();
        details.external_subtitles = vec![ExternalSubtitle {
            id: "https://alice:top-secret@example.test/sub.srt?token=leak".into(),
            language: None,
            title: None,
            forced: false,
        }];
        let panel = MediaInfoPanel::build(
            &rich_info(),
            Some(Path::new(
                "https://user:password@example.test/media.mp4?token=secret",
            )),
            &details,
        );
        let bundle = panel.clipboard_bundle();
        assert!(bundle.contains("https://example.test/…?<redacted>"));
        assert!(!bundle.contains("password"));
        assert!(!bundle.contains("secret"));
        assert!(!bundle.contains("top-secret"));
        assert!(!bundle.contains("leak"));
        assert!(
            !panel.summary().contains("example.test"),
            "summary has no source row"
        );
    }

    #[test]
    fn clipboard_bundle_is_bounded_ordered_and_truncation_is_marked() {
        let mut info = rich_info();
        const LONG: &str = "language-with-a-very-long-tag-name-abcdefghijklmnopqrstuvwxyz";
        info.audio_tracks = (0..1_000)
            .map(|i| track(i, "aac", Some(LONG), None))
            .collect();
        info.subtitle_tracks = (0..1_000)
            .map(|i| track(i + 2_000, "subrip", Some(LONG), None))
            .collect();
        info.chapters = (0..1_000)
            .map(|i| {
                chapter(
                    i as i64,
                    i as f64,
                    Some("A very long chapter title for the bundle test"),
                )
            })
            .collect();
        let bundle = MediaInfoPanel::build(&info, None, &rich_details()).clipboard_bundle();
        assert!(bundle.chars().count() <= MAX_BUNDLE_CHARS);
        assert!(bundle.ends_with("(truncated)\n"));
        assert!(!bundle.chars().any(|ch| ch.is_control() && ch != '\n'));
        let file = bundle.find("File\n").unwrap();
        let container = bundle.find("Container\n").unwrap();
        let video = bundle.find("Video\n").unwrap();
        assert!(file < container && container < video);
    }

    #[test]
    fn summary_is_compact_and_single_line() {
        let panel = MediaInfoPanel::build(
            &rich_info(),
            Some(Path::new(r"C:\Media\sample.mkv")),
            &rich_details(),
        );
        let summary = panel.summary();
        assert!(!summary.contains('\n'));
        assert!(summary.chars().count() <= MAX_SUMMARY_CHARS);
        assert_eq!(
            summary,
            "Container: matroska | Duration: 2:05 | Resolution: 1920x1080 | FPS: 29.97 | Video: hevc | Audio: aac, 6 ch, eng, default, selected | Audio tracks: 1 | Subtitles: 2 | Chapters: 2"
        );
    }

    #[test]
    fn navigation_skips_disabled_sections_and_respects_expansion() {
        let info = MediaInfo {
            title: Some("Only file".into()),
            ..MediaInfo::default()
        };
        let mut panel = MediaInfoPanel::build(&info, None, &MediaDetails::default());
        // File and Container are navigable; the other four are disabled.
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 0,
                row: None
            }
        );
        assert_eq!(panel.focused_text().as_deref(), Some("File"));
        assert!(panel.move_down());
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 0,
                row: Some(0)
            }
        );
        assert_eq!(panel.focused_text().as_deref(), Some("Source: unknown"));
        assert!(panel.end());
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 1,
                row: Some(3)
            }
        );
        assert!(!panel.move_down(), "end is the last target");
        assert!(panel.home());
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 0,
                row: None
            }
        );
        assert!(!panel.move_up(), "home is the first target");
        assert!(!panel.toggle_section(2), "disabled section cannot toggle");
        assert!(!panel.set_focus(2, None));

        let mut panel = MediaInfoPanel::build(&rich_info(), None, &rich_details());
        assert!(panel.end());
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 5,
                row: Some(1),
            }
        );
        assert!(panel.toggle_section(5), "collapse succeeds");
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 5,
                row: None
            },
            "collapsing pulls focus out of rows"
        );
        assert!(panel.toggle_section(5), "expand succeeds");
        assert!(panel.set_focus(5, Some(1)));
        assert_eq!(panel.focused_text().as_deref(), Some("#2: Intro @ 0:10"));
        assert!(!panel.set_focus(5, Some(99)));
        assert!(!panel.move_down(), "last row has no successor");
        assert!(panel.move_up());
        assert_eq!(
            panel.focus,
            PanelFocus {
                section: 5,
                row: Some(0)
            }
        );
    }

    #[test]
    fn selected_external_and_sdh_flags_are_reported() {
        let mut details = rich_details();
        details.selected_subtitle = SubtitleChoice::External("subs/extra.srt".into());
        let panel = MediaInfoPanel::build(&rich_info(), None, &details);
        assert_eq!(
            field(&panel, SectionId::Subtitles, "Track 3"),
            "subrip, fra, forced"
        );
        assert_eq!(
            field(&panel, SectionId::Subtitles, "External subs/extra.srt"),
            "srt, eng, SDH, external, selected"
        );
    }
}
