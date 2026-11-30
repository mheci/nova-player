//! UI-free bridge from a subtitle asset to a deterministic ASS render plan.
//!
//! The caller supplies the media path, the engine's cached text asset (or an
//! external sidecar), a plain [`SubtitleStyle`]/[`SubtitlePosition`] pair and a
//! target size. ASS is parsed directly; SRT/VTT cues become ASS-compatible
//! dialogue events on a fixed 1280x720 script so the same layout code handles
//! both. Bitmap codecs, missing files and undecodable text are rejected before
//! anything reaches the shaper. No GPUI type, no playback state and no pixels
//! cross this boundary: the result is a [`RenderPlan`] the host can paint.
//!
//! Two bounded caches keep repeated frames cheap: parsed documents keyed by
//! path + modification time + length, and plans keyed by time bucket + target
//! size + style revision. The active event set is re-checked on plan hits, so a
//! cue starting inside a bucket cannot serve a stale plan.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::fs;
use std::hash::Hash;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use crate::ass::{self, AssDocument, AssEvent, AssRun, AssStyle};
use crate::ass_layout::{self, RenderPlan, RenderTarget, SystemTextShaping, TextShaping};
use crate::subs::{self, Subtitles};
use crate::subtitle_position::{AlignmentPreset, SubtitlePosition};
use crate::subtitle_search;
use crate::subtitle_style::{AssOverride, SubtitleStyle, MPV_SCALED_HEIGHT};

const DOCUMENT_CACHE_CAPACITY: usize = 8;
const PLAN_CACHE_CAPACITY: usize = 64;
/// Plans are reused inside one frame bucket; the active cue set is verified
/// separately so a boundary inside the bucket still produces a fresh plan.
const TIME_BUCKET_SECS: f64 = 1.0 / 30.0;
/// Fixed script resolution for plain SRT/VTT cues: one mpv scaled-pixel
/// reference height, so style sizes and margins need no target-dependent cache.
const PLAIN_PLAY_RES_X: f64 = 1280.0;
const PLAIN_PLAY_RES_Y: f64 = 720.0;
/// Bitmap track formats cannot be expressed as text runs and are never parsed.
const BITMAP_EXTENSIONS: &[&str] = &["idx", "sup", "pgs", "dvbsub", "dvdsub", "xsub"];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AssServiceError {
    Missing(PathBuf),
    NoAsset(PathBuf),
    Bitmap(PathBuf),
    Unsupported(PathBuf, String),
    Invalid(PathBuf, String),
}

impl fmt::Display for AssServiceError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Missing(path) => write!(f, "{}: subtitle asset is missing", path.display()),
            Self::NoAsset(media) => {
                write!(f, "{}: no subtitle asset found", media.display())
            }
            Self::Bitmap(path) => write!(
                f,
                "{}: bitmap subtitles cannot be rendered as text",
                path.display()
            ),
            Self::Unsupported(path, extension) => write!(
                f,
                "{}: unsupported subtitle extension '{extension}'",
                path.display()
            ),
            Self::Invalid(path, reason) => write!(f, "{}: {reason}", path.display()),
        }
    }
}

impl std::error::Error for AssServiceError {}

/// Which parser produced the current document. Useful for hosts that only
/// enable styling controls for ASS and show plain-text controls otherwise.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SourceFormat {
    Ass,
    Srt,
    Vtt,
}

impl SourceFormat {
    fn from_path(path: &Path) -> Result<Self, AssServiceError> {
        let extension = path
            .extension()
            .and_then(|extension| extension.to_str())
            .unwrap_or_default()
            .to_ascii_lowercase();
        match extension.as_str() {
            "ass" | "ssa" => Ok(Self::Ass),
            "srt" => Ok(Self::Srt),
            "vtt" => Ok(Self::Vtt),
            _ if BITMAP_EXTENSIONS.contains(&extension.as_str()) => {
                Err(AssServiceError::Bitmap(path.to_path_buf()))
            }
            _ => Err(AssServiceError::Unsupported(path.to_path_buf(), extension)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct SourceKey {
    path: PathBuf,
    modified: SystemTime,
    len: u64,
}

impl SourceKey {
    fn new(path: &Path) -> Result<Self, AssServiceError> {
        let meta = fs::metadata(path).map_err(|_| AssServiceError::Missing(path.to_path_buf()))?;
        Ok(Self {
            path: path.to_path_buf(),
            modified: meta.modified().unwrap_or(SystemTime::UNIX_EPOCH),
            len: meta.len(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct PlanKey {
    bucket: i64,
    width: u64,
    height: u64,
    revision: u64,
}

#[derive(Debug, Clone)]
struct CachedPlan {
    active: Vec<usize>,
    plan: RenderPlan,
}

/// Small LRU shared by the document and plan caches.
#[derive(Debug)]
struct Lru<K: Clone + Eq + Hash, V> {
    entries: HashMap<K, V>,
    order: VecDeque<K>,
    capacity: usize,
}

impl<K: Clone + Eq + Hash, V> Lru<K, V> {
    fn new(capacity: usize) -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
            capacity: capacity.max(1),
        }
    }

    fn get(&mut self, key: &K) -> Option<&V> {
        if !self.entries.contains_key(key) {
            return None;
        }
        if let Some(index) = self.order.iter().position(|entry| entry == key) {
            let key = self.order.remove(index).expect("position just found");
            self.order.push_back(key);
        }
        self.entries.get(key)
    }

    fn insert(&mut self, key: K, value: V) {
        if let Some(index) = self.order.iter().position(|entry| entry == &key) {
            self.order.remove(index);
        }
        self.entries.insert(key.clone(), value);
        self.order.push_back(key);
        while self.order.len() > self.capacity {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            }
        }
    }

    fn clear(&mut self) {
        self.entries.clear();
        self.order.clear();
    }

    fn len(&self) -> usize {
        self.entries.len()
    }
}

/// One playback session's subtitle-to-plan bridge. Construct with `new()` or
/// inject a deterministic shaper in tests with `with_shaper()`.
pub struct AssService {
    shaper: Box<dyn TextShaping>,
    source: Option<SourceKey>,
    format: Option<SourceFormat>,
    styled: Option<AssDocument>,
    signature: Option<(SubtitleStyle, SubtitlePosition)>,
    style_revision: u64,
    target: RenderTarget,
    last_time: f64,
    last_active: Option<String>,
    documents: Lru<SourceKey, AssDocument>,
    plans: Lru<PlanKey, CachedPlan>,
}

impl Default for AssService {
    fn default() -> Self {
        Self::new()
    }
}

impl AssService {
    pub fn new() -> Self {
        Self::with_shaper(Box::new(SystemTextShaping::new()))
    }

    pub fn with_shaper(shaper: Box<dyn TextShaping>) -> Self {
        Self {
            shaper,
            source: None,
            format: None,
            styled: None,
            signature: None,
            style_revision: 0,
            target: RenderTarget {
                width: 0.0,
                height: 0.0,
            },
            last_time: 0.0,
            last_active: None,
            documents: Lru::new(DOCUMENT_CACHE_CAPACITY),
            plans: Lru::new(PLAN_CACHE_CAPACITY),
        }
    }

    /// Load an explicit engine asset/sidecar, or discover a sidecar for `media`
    /// when `asset` is `None`. Reparsing only happens when the file fingerprint
    /// changes; reloading with a new style/position only bumps the plan key.
    pub fn load(
        &mut self,
        media: &Path,
        asset: Option<&Path>,
        style: &SubtitleStyle,
        position: &SubtitlePosition,
        target: RenderTarget,
    ) -> Result<(), AssServiceError> {
        let path = match asset {
            Some(path) => path.to_path_buf(),
            None => discover(media)?,
        };
        let format = SourceFormat::from_path(&path)?;
        let key = SourceKey::new(&path)?;
        let cached = self.documents.get(&key).cloned();
        let mut document = match cached {
            Some(document) => document,
            None => {
                let document = parse_source(&path, format)?;
                self.documents.insert(key.clone(), document.clone());
                document
            }
        };
        apply_overrides(&mut document, style, position);

        if self.source.as_ref() != Some(&key) {
            self.source = Some(key);
            self.plans.clear();
        }
        let signature = (style.clone(), position.clone());
        if self.signature.as_ref() != Some(&signature) {
            if self.signature.is_some() {
                self.style_revision = self.style_revision.wrapping_add(1);
            }
            self.signature = Some(signature);
        }
        self.format = Some(format);
        self.target = target;
        self.styled = Some(document);
        Ok(())
    }

    /// Plan the cues active at `time`. Repeated calls inside a frame bucket
    /// reuse the cached plan unless the active cue set changed.
    pub fn frame(&mut self, time: f64) -> RenderPlan {
        self.last_time = time;
        let empty = RenderPlan {
            target: self.target,
            events: Vec::new(),
        };
        if self.styled.is_none() || !time.is_finite() || !valid_target(self.target) {
            self.last_active = None;
            return empty;
        }
        let (active, text) = {
            let document = self.styled.as_ref().expect("loaded document");
            let active = active_indices(document, time);
            let text = active_text_for(document, &active);
            (active, text)
        };
        self.last_active = text;
        let key = PlanKey {
            bucket: (time / TIME_BUCKET_SECS).floor() as i64,
            width: self.target.width.to_bits(),
            height: self.target.height.to_bits(),
            revision: self.style_revision,
        };
        let cached = self
            .plans
            .get(&key)
            .filter(|entry| entry.active == active)
            .map(|entry| entry.plan.clone());
        if let Some(plan) = cached {
            return plan;
        }
        let plan = {
            let document = self.styled.as_ref().expect("loaded document");
            ass_layout::render_plan(document, time, self.target, self.shaper.as_ref())
        };
        self.plans.insert(
            key,
            CachedPlan {
                active,
                plan: plan.clone(),
            },
        );
        plan
    }

    /// Plain text of the cues active at the last `frame` call.
    pub fn active_text(&self) -> Option<&str> {
        self.last_active.as_deref()
    }

    /// Drop the loaded document and both caches.
    pub fn clear(&mut self) {
        self.source = None;
        self.format = None;
        self.styled = None;
        self.signature = None;
        self.style_revision = 0;
        self.last_time = 0.0;
        self.last_active = None;
        self.documents.clear();
        self.plans.clear();
    }

    pub fn is_loaded(&self) -> bool {
        self.styled.is_some()
    }

    pub fn source_format(&self) -> Option<SourceFormat> {
        self.format
    }

    pub fn document(&self) -> Option<&AssDocument> {
        self.styled.as_ref()
    }

    pub fn target(&self) -> RenderTarget {
        self.target
    }

    pub fn style_revision(&self) -> u64 {
        self.style_revision
    }

    pub fn last_time(&self) -> f64 {
        self.last_time
    }

    pub fn document_cache_len(&self) -> usize {
        self.documents.len()
    }

    pub fn plan_cache_len(&self) -> usize {
        self.plans.len()
    }
}

fn valid_target(target: RenderTarget) -> bool {
    target.width.is_finite()
        && target.height.is_finite()
        && target.width > 0.0
        && target.height > 0.0
}

fn discover(media: &Path) -> Result<PathBuf, AssServiceError> {
    subtitle_search::discover(media)
        .into_iter()
        .find(|candidate| {
            candidate.path.is_file() && SourceFormat::from_path(&candidate.path).is_ok()
        })
        .map(|candidate| candidate.path)
        .ok_or_else(|| AssServiceError::NoAsset(media.to_path_buf()))
}

fn parse_source(path: &Path, format: SourceFormat) -> Result<AssDocument, AssServiceError> {
    let decoded = subtitle_search::decode_prefix(path)
        .map_err(|reason| AssServiceError::Invalid(path.to_path_buf(), reason))?;
    let document = match format {
        SourceFormat::Ass => ass::parse(&decoded.text),
        SourceFormat::Srt | SourceFormat::Vtt => {
            let subtitles = subs::from_text(path, &decoded.text)
                .map_err(|reason| AssServiceError::Invalid(path.to_path_buf(), reason))?;
            document_from_subtitles(&subtitles)
        }
    };
    if document.is_empty() {
        return Err(AssServiceError::Invalid(
            path.to_path_buf(),
            "no usable subtitle cues found".to_owned(),
        ));
    }
    Ok(document)
}

/// Plain SRT/VTT path: one dialogue event per cue, with the cue text already
/// normalized to plain text by `subs::from_text`.
fn document_from_subtitles(subtitles: &Subtitles) -> AssDocument {
    let mut document = AssDocument::default();
    document.script_info.play_res_x = PLAIN_PLAY_RES_X;
    document.script_info.play_res_y = PLAIN_PLAY_RES_Y;
    document.styles.push(AssStyle::default());
    for cue in &subtitles.cues {
        document.events.push(AssEvent {
            layer: 0,
            start: cue.start,
            end: cue.end,
            style: "Default".to_owned(),
            actor: String::new(),
            margin_left: None,
            margin_right: None,
            margin_vertical: None,
            effect: String::new(),
            text: cue.text.clone(),
            runs: vec![AssRun {
                text: cue.text.clone(),
                style: AssStyle::default(),
                position: None,
            }],
        });
    }
    document
        .events
        .sort_by(|left, right| left.start.total_cmp(&right.start));
    document
}

/// Overlay style and position onto a parsed document. `ass_override == No`
/// keeps the script's own styling; `Scale` keeps per-run styling but applies
/// the new size ratio, alignment and margins; the other modes force the
/// supplied style. Position wins over `\pos` in every applied mode.
fn apply_overrides(document: &mut AssDocument, style: &SubtitleStyle, position: &SubtitlePosition) {
    if style.ass_override == AssOverride::No {
        return;
    }
    let script_y = document.script_info.play_res_y;
    let script_scale = if script_y.is_finite() && script_y > 0.0 {
        script_y / f64::from(MPV_SCALED_HEIGHT)
    } else {
        1.0
    };
    let mut effective = style.ass_style();
    effective.font_size = f64::from(position.font_size(style.font_size));
    effective.alignment = match position.alignment {
        AlignmentPreset::Top => 8,
        AlignmentPreset::Center => 5,
        AlignmentPreset::Bottom => 2,
    };
    if let Some(margin) = position.margin_pixels() {
        effective.margin_vertical = f64::from(margin);
    }
    effective.font_size = (effective.font_size * script_scale).max(0.0);
    effective.outline *= script_scale;
    effective.shadow *= script_scale;
    effective.margin_left *= script_scale;
    effective.margin_right *= script_scale;
    effective.margin_vertical *= script_scale;

    // mpv sizes are scaled pixels at 720 high; convert the stylesheet base to
    // script units before taking the ratio so inline \fs values keep their
    // relative emphasis.
    let base_size = f64::from(style.font_size) * script_scale;
    let ratio = if base_size.is_finite() && base_size > 0.0 {
        effective.font_size / base_size
    } else {
        1.0
    };
    for event in &mut document.events {
        for run in &mut event.runs {
            if style.ass_override == AssOverride::Scale {
                run.style.font_size = (run.style.font_size * ratio).max(0.0);
                run.style.alignment = effective.alignment;
                run.style.margin_left = effective.margin_left;
                run.style.margin_right = effective.margin_right;
                run.style.margin_vertical = effective.margin_vertical;
            } else {
                run.style = effective.clone();
            }
            run.position = None;
        }
        if style.ass_override != AssOverride::Scale || position.margin_pixels().is_some() {
            event.margin_vertical = Some(effective.margin_vertical);
        }
    }
}

fn active_indices(document: &AssDocument, time: f64) -> Vec<usize> {
    if !time.is_finite() {
        return Vec::new();
    }
    document
        .events
        .iter()
        .enumerate()
        .filter(|(_, event)| event.start <= time && event.end > time)
        .map(|(index, _)| index)
        .collect()
}

fn active_text_for(document: &AssDocument, indices: &[usize]) -> Option<String> {
    let mut blocks = Vec::with_capacity(indices.len());
    for &index in indices {
        let text: String = document.events[index]
            .runs
            .iter()
            .map(|run| run.text.as_str())
            .collect();
        if !text.is_empty() {
            blocks.push(text);
        }
    }
    (!blocks.is_empty()).then(|| blocks.join("\n"))
}

#[cfg(test)]
mod tests {
    use std::fs::OpenOptions;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::Duration;

    use super::*;
    use crate::ass_layout::{FontRequest, RenderFont, ShapedGlyph, ShapedRun};
    use crate::subtitle_style::Rgba;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-ass-service-{label}-{}-{id}",
                    std::process::id()
                ));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create temp directory: {error}"),
                }
            }
        }

        fn join(&self, name: &str) -> PathBuf {
            self.0.join(name)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct FixedShaping;

    impl TextShaping for FixedShaping {
        fn shape(&self, text: &str, request: &FontRequest) -> Vec<ShapedRun> {
            vec![ShapedRun {
                text: text.to_owned(),
                font: RenderFont {
                    family: request.family.clone(),
                    postscript_name: format!("{}-Fixed", request.family),
                    weight: if request.bold { 700 } else { 400 },
                    italic: request.italic,
                },
                ascent: request.size * 0.8,
                descent: request.size * 0.2,
                line_gap: 0.0,
                glyphs: text
                    .char_indices()
                    .map(|(offset, character)| ShapedGlyph {
                        id: character as u32,
                        cluster: offset as u32,
                        x_advance: request.size * 0.5,
                        y_advance: 0.0,
                        x_offset: 0.0,
                        y_offset: 0.0,
                    })
                    .collect(),
            }]
        }
    }

    const ASS: &str = concat!(
        "[Script Info]\n",
        "PlayResX: 1280\n",
        "PlayResY: 720\n",
        "[V4+ Styles]\n",
        "Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n",
        "Style: Default,Arial,48,&H00FFFFFF&,&H000000FF&,&H00000000&,&H00000000&,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1\n",
        "[Events]\n",
        "Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        "Dialogue: 0,0:00:01.00,0:00:02.00,Default,,0,0,0,,first\n",
        "Dialogue: 0,0:00:04.00,0:00:05.00,Default,,0,0,0,,second\n",
    );
    const SRT: &str = concat!(
        "1\n00:00:01,000 --> 00:00:02,000\nHello\n\n",
        "2\n00:00:04,000 --> 00:00:05,000\nBye\n\n",
    );
    const VTT: &str = "WEBVTT\n\n00:00:01.000 --> 00:00:02.000\nWorld\n";

    fn write(path: &Path, bytes: &[u8]) {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    fn service() -> AssService {
        AssService::with_shaper(Box::new(FixedShaping))
    }

    fn target() -> RenderTarget {
        RenderTarget {
            width: 640.0,
            height: 360.0,
        }
    }

    #[test]
    fn ass_asset_selects_active_cues_and_exposes_plain_text() {
        let temp = TempDir::new("ass");
        let media = temp.join("movie.mkv");
        let asset = temp.join("movie.ass");
        write(&asset, ASS.as_bytes());
        let mut service = service();
        service
            .load(
                &media,
                Some(&asset),
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
            .unwrap();

        assert_eq!(service.source_format(), Some(SourceFormat::Ass));
        assert!(service.is_loaded());
        let plan = service.frame(1.5);
        assert_eq!(plan.events.len(), 1);
        assert_eq!(plan.events[0].runs[0].text, "first");
        assert_eq!(service.active_text(), Some("first"));
        let plan = service.frame(4.5);
        assert_eq!(plan.events[0].runs[0].text, "second");
        assert_eq!(service.active_text(), Some("second"));
        assert!(service.frame(3.0).is_empty());
        assert_eq!(service.active_text(), None);
        assert_eq!(service.last_time(), 3.0);
    }

    #[test]
    fn srt_and_vtt_cues_become_ass_events_and_discover_a_sidecar() {
        for (name, text, format, expected) in [
            ("movie.srt", SRT, SourceFormat::Srt, "Hello"),
            ("movie.vtt", VTT, SourceFormat::Vtt, "World"),
        ] {
            let temp = TempDir::new(&format!("{format:?}"));
            let media = temp.join("movie.mkv");
            let asset = temp.join(name);
            write(&asset, text.as_bytes());
            let mut service = service();
            service
                .load(
                    &media,
                    Some(&asset),
                    &SubtitleStyle::default(),
                    &SubtitlePosition::default(),
                    target(),
                )
                .unwrap();
            assert_eq!(service.source_format(), Some(format));
            assert_eq!(
                service.document().unwrap().events.len(),
                if format == SourceFormat::Srt { 2 } else { 1 }
            );
            let plan = service.frame(1.5);
            assert_eq!(plan.events[0].runs[0].text, expected);
            assert_eq!(service.active_text(), Some(expected));
        }

        let temp = TempDir::new("discover");
        let media = temp.join("movie.mkv");
        write(&temp.join("movie.srt"), SRT.as_bytes());
        let mut service = service();
        service
            .load(
                &media,
                None,
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
            .unwrap();
        assert_eq!(service.source_format(), Some(SourceFormat::Srt));
        let _ = service.frame(1.5);
        assert_eq!(service.active_text(), Some("Hello"));
    }

    #[test]
    fn style_and_position_overrides_reach_the_plan() {
        let temp = TempDir::new("style");
        let media = temp.join("movie.mkv");
        let asset = temp.join("movie.ass");
        write(&asset, ASS.as_bytes());
        let mut service = service();
        let position = SubtitlePosition::default();
        service
            .load(
                &media,
                Some(&asset),
                &SubtitleStyle::default(),
                &position,
                target(),
            )
            .unwrap();
        let base = service.frame(1.5);
        let base_run = &base.events[0].runs[0];
        // Default `Scale` mode keeps the script's 48px font, scaled to target.
        assert_eq!(base.events[0].alignment, 2);
        assert_eq!(base_run.font_size, 24.0);

        let style = SubtitleStyle {
            ass_override: AssOverride::Force,
            font_family: "Consolas".to_owned(),
            font_size: 60.0,
            primary_color: Rgba::opaque(255, 0, 0),
            ..SubtitleStyle::default()
        };
        let raised = SubtitlePosition {
            position: 10.0,
            font_scale: 1.5,
            margin_override: Some(20.0),
            alignment: AlignmentPreset::Top,
        };
        service
            .load(&media, Some(&asset), &style, &raised, target())
            .unwrap();
        let changed = service.frame(1.5);
        let run = &changed.events[0].runs[0];
        assert_eq!(service.style_revision(), 1);
        assert_eq!(changed.events[0].alignment, 8);
        assert_eq!(run.font.family, "Consolas");
        assert_eq!(run.font_size, 45.0);
        assert_eq!(run.color.r, 255);
        assert_eq!(run.color.g, 0);
        assert_ne!(run.origin.y, base_run.origin.y);
    }

    #[test]
    fn document_cache_reuses_until_the_file_fingerprint_changes() {
        let temp = TempDir::new("cache");
        let media = temp.join("movie.mkv");
        let asset = temp.join("movie.ass");
        write(&asset, ASS.as_bytes());
        let mut service = service();
        service
            .load(
                &media,
                Some(&asset),
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
            .unwrap();
        assert_eq!(service.document_cache_len(), 1);

        let mut replacement = ASS.replace("first", "replaced");
        replacement.push_str("Dialogue: 0,0:00:06.00,0:00:07.00,Default,,0,0,0,,longer line\n");
        write(&asset, replacement.as_bytes());
        service
            .load(
                &media,
                Some(&asset),
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
            .unwrap();
        assert_eq!(service.document_cache_len(), 2);
        assert_eq!(service.frame(1.5).events[0].runs[0].text, "replaced");

        let file = OpenOptions::new().write(true).open(&asset).unwrap();
        file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(2_000_000_000))
            .unwrap();
        drop(file);
        service
            .load(
                &media,
                Some(&asset),
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
            .unwrap();
        assert_eq!(service.document_cache_len(), 3);
    }

    #[test]
    fn plan_cache_reuses_buckets_and_invalidates_on_style_revision() {
        let temp = TempDir::new("plans");
        let media = temp.join("movie.mkv");
        let asset = temp.join("movie.srt");
        write(&asset, SRT.as_bytes());
        let mut service = service();
        let style = SubtitleStyle::default();
        let position = SubtitlePosition::default();
        service
            .load(&media, Some(&asset), &style, &position, target())
            .unwrap();

        assert_eq!(service.plan_cache_len(), 0);
        let _ = service.frame(1.5);
        assert_eq!(service.plan_cache_len(), 1);
        let _ = service.frame(1.51);
        assert_eq!(service.plan_cache_len(), 1);
        let _ = service.frame(4.5);
        assert_eq!(service.plan_cache_len(), 2);

        let mut bigger = style.clone();
        bigger.font_size = 52.0;
        service
            .load(&media, Some(&asset), &bigger, &position, target())
            .unwrap();
        let _ = service.frame(1.5);
        assert_eq!(service.style_revision(), 1);
        assert_eq!(service.plan_cache_len(), 3);
    }

    #[test]
    fn missing_bitmap_malformed_and_empty_assets_are_rejected() {
        let temp = TempDir::new("errors");
        let media = temp.join("movie.mkv");
        let missing = temp.join("missing.srt");
        let bitmap = temp.join("movie.pgs");
        write(&bitmap, b"\x00\x01binary");
        let malformed = temp.join("bad.srt");
        write(&malformed, b"not a subtitle");
        let empty = temp.join("empty.ass");
        write(
            &empty,
            b"[Script Info]\nPlayResX: 1280\nPlayResY: 720\n[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n",
        );
        let unknown = temp.join("movie.xyz");
        write(&unknown, b"whatever");
        let mut service = service();
        let load = |path: &Path, service: &mut AssService| {
            service.load(
                &media,
                Some(path),
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
        };

        assert_eq!(
            load(&missing, &mut service).unwrap_err(),
            AssServiceError::Missing(missing.clone())
        );
        assert_eq!(
            load(&bitmap, &mut service).unwrap_err(),
            AssServiceError::Bitmap(bitmap.clone())
        );
        assert!(matches!(
            load(&malformed, &mut service).unwrap_err(),
            AssServiceError::Invalid(_, _)
        ));
        assert!(matches!(
            load(&empty, &mut service).unwrap_err(),
            AssServiceError::Invalid(_, _)
        ));
        assert!(matches!(
            load(&unknown, &mut service).unwrap_err(),
            AssServiceError::Unsupported(_, _)
        ));
        assert!(!service.is_loaded());
        assert_eq!(
            service
                .load(
                    &temp.join("plain.mkv"),
                    None,
                    &SubtitleStyle::default(),
                    &SubtitlePosition::default(),
                    target(),
                )
                .unwrap_err(),
            AssServiceError::NoAsset(temp.join("plain.mkv"))
        );
    }

    #[test]
    fn clear_drops_document_plans_and_active_text() {
        let temp = TempDir::new("clear");
        let media = temp.join("movie.mkv");
        let asset = temp.join("movie.srt");
        write(&asset, SRT.as_bytes());
        let mut service = service();
        service
            .load(
                &media,
                Some(&asset),
                &SubtitleStyle::default(),
                &SubtitlePosition::default(),
                target(),
            )
            .unwrap();
        let _ = service.frame(1.5);
        assert!(service.is_loaded());
        assert_eq!(service.active_text(), Some("Hello"));

        service.clear();
        assert!(!service.is_loaded());
        assert_eq!(service.source_format(), None);
        assert_eq!(service.active_text(), None);
        assert_eq!(service.document_cache_len(), 0);
        assert_eq!(service.plan_cache_len(), 0);
        assert_eq!(service.style_revision(), 0);
        assert!(service.frame(1.5).is_empty());
    }
}
