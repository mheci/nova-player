//! UI-free bridge from native subtitle tracks to GPUI-paintable render plans.
//!
//! The engine owns extraction: it turns a text subtitle stream into an ASS/SRT
//! asset and exposes its path via `Engine::subtitle_asset_path`. This module is
//! the playback-side half: it maps a [`SubtitleChoice`] to an `AssService::load`,
//! produces a [`RenderPlan`] plus active text on each time tick, and clears the
//! plan on Off/bitmap/errors. No GPUI type crosses this boundary; the host feeds
//! the returned plan to the ASS overlay painter.
//!
//! Every operation carries the media generation returned by [`Self::open_media`].
//! A late reply from the previous file is rejected instead of painting a stale
//! cue. Parsed documents and plans are cached inside [`AssService`] with fixed
//! capacities, and both caches are dropped on a media change.

use std::fmt;
use std::path::{Path, PathBuf};

use crate::ass_layout::{RenderPlan, RenderTarget};
use crate::ass_service::{AssService, AssServiceError, SourceFormat};
use crate::probe::redact_urls_in_text;
use crate::subtitle_position::SubtitlePosition;
use crate::subtitle_style::SubtitleStyle;
use crate::track_model::SubtitleChoice;

/// Bound on a message surfaced to the UI. Diagnostics are redacted and clipped
/// before they leave this module.
const MAX_ERROR_CHARS: usize = 512;

/// Failure that can be shown to the user without leaking raw decoder output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BridgeError {
    Stale { expected: u64, current: u64 },
    Missing(String),
    NoAsset(String),
    Bitmap(String),
    Unsupported(String),
    Invalid(String),
}

impl fmt::Display for BridgeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stale { expected, current } => write!(
                f,
                "stale subtitle selection from media generation {expected}; current generation is {current}"
            ),
            Self::Missing(message)
            | Self::NoAsset(message)
            | Self::Bitmap(message)
            | Self::Unsupported(message)
            | Self::Invalid(message) => f.write_str(message),
        }
    }
}

impl std::error::Error for BridgeError {}

fn safe(message: impl AsRef<str>) -> String {
    let redacted = redact_urls_in_text(message.as_ref());
    redacted.chars().take(MAX_ERROR_CHARS).collect()
}

fn convert_error(error: AssServiceError) -> BridgeError {
    match error {
        AssServiceError::Missing(path) => BridgeError::Missing(safe(format!(
            "{}: subtitle asset is missing",
            path.display()
        ))),
        AssServiceError::NoAsset(media) => BridgeError::NoAsset(safe(format!(
            "{}: no subtitle asset found",
            media.display()
        ))),
        AssServiceError::Bitmap(path) => BridgeError::Bitmap(safe(format!(
            "{}: bitmap subtitles cannot be rendered as text",
            path.display()
        ))),
        AssServiceError::Unsupported(path, extension) => BridgeError::Unsupported(safe(format!(
            "{}: unsupported subtitle extension '{extension}'",
            path.display()
        ))),
        AssServiceError::Invalid(path, reason) => {
            BridgeError::Invalid(safe(format!("{}: {reason}", path.display())))
        }
    }
}

/// Plain-data output of one overlay tick, ready for the ASS painter.
#[derive(Debug, Clone)]
pub struct NativeSubtitleFrame {
    pub generation: u64,
    pub plan: RenderPlan,
    /// Plain text of the cues active at this time, useful for accessibility and OSD.
    pub active_text: Option<String>,
    /// Last sanitized load error, if any. The plan is empty in that case.
    pub error: Option<String>,
}

impl NativeSubtitleFrame {
    pub fn is_empty(&self) -> bool {
        self.plan.is_empty() && self.active_text.is_none() && self.error.is_none()
    }
}

#[derive(Debug, Clone)]
struct Selection {
    choice: SubtitleChoice,
    asset: Option<PathBuf>,
    style: SubtitleStyle,
    position: SubtitlePosition,
    target: RenderTarget,
}

/// One playback session's subtitle state. Construct with [`Self::new`], inject a
/// deterministic shaper in tests with [`Self::with_service`].
pub struct NativeSubtitleBridge {
    service: AssService,
    media: Option<PathBuf>,
    generation: u64,
    selection: Option<Selection>,
    error: Option<String>,
}

impl Default for NativeSubtitleBridge {
    fn default() -> Self {
        Self::new()
    }
}

impl NativeSubtitleBridge {
    pub fn new() -> Self {
        Self::with_service(AssService::new())
    }

    pub fn with_service(service: AssService) -> Self {
        Self {
            service,
            media: None,
            generation: 0,
            selection: None,
            error: None,
        }
    }

    /// Start a new media generation. Returns the token every later call must
    /// carry; replies tagged with the previous token are rejected.
    pub fn open_media(&mut self, media: &Path) -> u64 {
        self.generation = self.generation.wrapping_add(1);
        self.media = Some(media.to_path_buf());
        self.clear_state();
        self.generation
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    /// Map a track choice to a load or a clear. For `Embedded`, `asset` must be
    /// the engine's extracted text asset. For `External`, a supplied path wins;
    /// otherwise a sidecar for the current media is discovered, and an id that
    /// looks like a path is resolved relative to the media directory.
    pub fn select_track(
        &mut self,
        generation: u64,
        choice: &SubtitleChoice,
        asset: Option<&Path>,
        style: &SubtitleStyle,
        position: &SubtitlePosition,
        target: RenderTarget,
    ) -> Result<(), BridgeError> {
        self.check(generation)?;
        if choice == &SubtitleChoice::Off {
            self.clear(generation)?;
            return Ok(());
        }

        let media = self
            .media
            .clone()
            .ok_or_else(|| BridgeError::NoAsset(safe("no media opened for subtitle selection")))?;
        let resolved = match (choice, asset) {
            (_, Some(path)) => Some(path.to_path_buf()),
            (SubtitleChoice::Embedded(index), None) => {
                let error = BridgeError::NoAsset(safe(format!(
                    "subtitle stream {index} has no extracted text asset"
                )));
                self.clear_state();
                self.error = Some(error.to_string());
                return Err(error);
            }
            (SubtitleChoice::External(id), None) => resolve_external(&media, id),
            (SubtitleChoice::Off, _) => unreachable!("Off handled above"),
        };

        match self
            .service
            .load(&media, resolved.as_deref(), style, position, target)
        {
            Ok(()) => {
                self.selection = Some(Selection {
                    choice: choice.clone(),
                    asset: resolved,
                    style: style.clone(),
                    position: position.clone(),
                    target,
                });
                self.error = None;
                Ok(())
            }
            Err(error) => {
                // AssService::load leaves the previous document in place on failure.
                // Never let a failed selection keep painting old cues.
                let error = convert_error(error);
                self.clear_state();
                self.error = Some(error.to_string());
                Err(error)
            }
        }
    }

    /// Clear the overlay for Off, a closed file, or a failed load.
    pub fn clear(&mut self, generation: u64) -> Result<(), BridgeError> {
        self.check(generation)?;
        self.clear_state();
        Ok(())
    }

    /// Plan the cues active at `time`. A resized target is applied by reloading
    /// the same asset through the service's document cache. A stale generation
    /// yields an empty frame with a safe error instead of an old plan.
    pub fn frame(
        &mut self,
        generation: u64,
        time: f64,
        target: RenderTarget,
    ) -> NativeSubtitleFrame {
        if let Err(error) = self.check(generation) {
            return NativeSubtitleFrame {
                generation,
                plan: RenderPlan {
                    target,
                    events: Vec::new(),
                },
                active_text: None,
                error: Some(error.to_string()),
            };
        }
        let needs_reload = self
            .selection
            .as_ref()
            .is_some_and(|selection| selection.target != target);
        if needs_reload {
            let selection = self.selection.as_ref().expect("selection just checked");
            let media = self.media.clone().expect("media set with selection");
            let result = self.service.load(
                &media,
                selection.asset.as_deref(),
                &selection.style,
                &selection.position,
                target,
            );
            if let Err(error) = result {
                let error = convert_error(error);
                self.clear_state();
                self.error = Some(error.to_string());
            } else {
                self.selection
                    .as_mut()
                    .expect("selection still present")
                    .target = target;
            }
        }
        NativeSubtitleFrame {
            generation,
            plan: self.service.frame(time),
            active_text: self.service.active_text().map(str::to_owned),
            error: self.error.clone(),
        }
    }

    pub fn active_text(&self) -> Option<&str> {
        self.service.active_text()
    }

    pub fn selected(&self) -> Option<&SubtitleChoice> {
        self.selection.as_ref().map(|selection| &selection.choice)
    }

    pub fn is_loaded(&self) -> bool {
        self.service.is_loaded()
    }

    pub fn source_format(&self) -> Option<SourceFormat> {
        self.service.source_format()
    }

    pub fn error(&self) -> Option<&str> {
        self.error.as_deref()
    }

    /// Bounded document cache length (fixed capacity inside `AssService`).
    pub fn document_cache_len(&self) -> usize {
        self.service.document_cache_len()
    }

    /// Bounded plan cache length (fixed capacity inside `AssService`).
    pub fn plan_cache_len(&self) -> usize {
        self.service.plan_cache_len()
    }

    fn check(&self, generation: u64) -> Result<(), BridgeError> {
        if generation == self.generation {
            Ok(())
        } else {
            Err(BridgeError::Stale {
                expected: generation,
                current: self.generation,
            })
        }
    }

    fn clear_state(&mut self) {
        self.selection = None;
        self.error = None;
        self.service.clear();
    }
}

/// An external id is either a file path (absolute or relative to the media) or
/// a discovery key handled by `AssService::load` with no explicit asset.
fn resolve_external(media: &Path, id: &str) -> Option<PathBuf> {
    let path = Path::new(id);
    let path_like =
        path.is_absolute() || path.components().count() > 1 || path.extension().is_some();
    if !path_like {
        return None;
    }
    Some(if path.is_absolute() {
        path.to_path_buf()
    } else {
        media.parent().unwrap_or_else(|| Path::new(".")).join(path)
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::sync::atomic::{AtomicU64, Ordering};

    use super::*;
    use crate::ass_layout::{FontRequest, RenderFont, ShapedGlyph, ShapedRun};

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            loop {
                let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "nova-native-subtitles-{label}-{}-{id}",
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

    impl crate::ass_layout::TextShaping for FixedShaping {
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
        "[Script Info]\nPlayResX: 1280\nPlayResY: 720\n",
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

    fn write(path: &Path, bytes: &[u8]) {
        fs::write(path, bytes).unwrap();
    }

    fn bridge() -> NativeSubtitleBridge {
        NativeSubtitleBridge::with_service(AssService::with_shaper(Box::new(FixedShaping)))
    }

    fn target() -> RenderTarget {
        RenderTarget {
            width: 640.0,
            height: 360.0,
        }
    }

    fn select(
        bridge: &mut NativeSubtitleBridge,
        generation: u64,
        choice: &SubtitleChoice,
        asset: Option<&Path>,
    ) -> Result<(), BridgeError> {
        bridge.select_track(
            generation,
            choice,
            asset,
            &SubtitleStyle::default(),
            &SubtitlePosition::default(),
            target(),
        )
    }

    #[test]
    fn ass_and_srt_assets_produce_active_plans() {
        for (name, contents, expected) in [("movie.ass", ASS, "first"), ("movie.srt", SRT, "Hello")]
        {
            let temp = TempDir::new("assets");
            let asset = temp.join(name);
            write(&asset, contents.as_bytes());
            let mut bridge = bridge();
            let generation = bridge.open_media(&temp.join("movie.mkv"));
            select(
                &mut bridge,
                generation,
                &SubtitleChoice::Embedded(3),
                Some(&asset),
            )
            .unwrap();

            assert!(bridge.is_loaded());
            assert!(matches!(
                bridge.source_format(),
                Some(crate::ass_service::SourceFormat::Ass)
                    | Some(crate::ass_service::SourceFormat::Srt)
            ));
            let frame = bridge.frame(generation, 1.5, target());
            assert_eq!(frame.plan.events[0].runs[0].text, expected);
            assert_eq!(frame.active_text.as_deref(), Some(expected));
            assert_eq!(bridge.active_text(), Some(expected));
            assert_eq!(bridge.frame(generation, 3.0, target()).active_text, None);
            assert_eq!(
                bridge
                    .frame(generation, 4.5, target())
                    .active_text
                    .as_deref(),
                Some(if name.ends_with("ass") {
                    "second"
                } else {
                    "Bye"
                })
            );
        }
    }

    #[test]
    fn track_choice_maps_embedded_external_and_off() {
        let temp = TempDir::new("choices");
        let asset = temp.join("movie.ass");
        let sidecar = temp.join("movie.srt");
        write(&asset, ASS.as_bytes());
        write(&sidecar, SRT.as_bytes());
        let mut bridge = bridge();
        let generation = bridge.open_media(&temp.join("movie.mkv"));

        select(&mut bridge, generation, &SubtitleChoice::Off, Some(&asset)).unwrap();
        assert!(!bridge.is_loaded());
        assert_eq!(bridge.selected(), None);

        let embedded = SubtitleChoice::Embedded(3);
        select(&mut bridge, generation, &embedded, Some(&asset)).unwrap();
        assert_eq!(bridge.selected(), Some(&embedded));
        assert_eq!(
            bridge
                .frame(generation, 1.5, target())
                .active_text
                .as_deref(),
            Some("first")
        );

        // The external id is path-like, so it resolves relative to the media.
        let external = SubtitleChoice::External("movie.srt".to_owned());
        select(&mut bridge, generation, &external, None).unwrap();
        assert_eq!(bridge.selected(), Some(&external));
        assert_eq!(
            bridge
                .frame(generation, 1.5, target())
                .active_text
                .as_deref(),
            Some("Hello")
        );

        // A provider-style id falls back to sidecar discovery.
        let discovered = SubtitleChoice::External("provider:42".to_owned());
        select(&mut bridge, generation, &discovered, None).unwrap();
        assert_eq!(
            bridge
                .frame(generation, 1.5, target())
                .active_text
                .as_deref(),
            Some("Hello")
        );

        bridge.clear(generation).unwrap();
        assert!(!bridge.is_loaded());
        assert!(bridge.frame(generation, 1.5, target()).is_empty());
    }

    #[test]
    fn embedded_without_extracted_asset_is_rejected() {
        let temp = TempDir::new("no-asset");
        let mut bridge = bridge();
        let generation = bridge.open_media(&temp.join("movie.mkv"));
        let error =
            select(&mut bridge, generation, &SubtitleChoice::Embedded(4), None).unwrap_err();
        assert!(matches!(error, BridgeError::NoAsset(_)), "{error}");
        assert_eq!(bridge.error(), Some(error.to_string().as_str()));
        assert!(!bridge.is_loaded());
    }

    #[test]
    fn media_change_rejects_stale_generations() {
        let temp = TempDir::new("stale");
        let first = temp.join("first.ass");
        let second = temp.join("second.srt");
        write(&first, ASS.as_bytes());
        write(&second, SRT.as_bytes());
        let mut bridge = bridge();
        let old = bridge.open_media(&temp.join("first.mkv"));
        select(&mut bridge, old, &SubtitleChoice::Embedded(3), Some(&first)).unwrap();
        assert_eq!(
            bridge.frame(old, 1.5, target()).active_text.as_deref(),
            Some("first")
        );

        let current = bridge.open_media(&temp.join("second.mkv"));
        assert_ne!(current, old);
        assert!(!bridge.is_loaded());
        assert_eq!(bridge.selected(), None);

        let error =
            select(&mut bridge, old, &SubtitleChoice::Embedded(3), Some(&first)).unwrap_err();
        assert_eq!(
            error,
            BridgeError::Stale {
                expected: old,
                current
            }
        );
        assert!(!bridge.is_loaded());
        let stale_frame = bridge.frame(old, 1.5, target());
        assert!(stale_frame.plan.is_empty());
        assert_eq!(
            stale_frame.error.as_deref(),
            Some(
                BridgeError::Stale {
                    expected: old,
                    current
                }
                .to_string()
                .as_str()
            )
        );
        assert!(bridge.clear(old).is_err());

        select(
            &mut bridge,
            current,
            &SubtitleChoice::Embedded(3),
            Some(&second),
        )
        .unwrap();
        assert_eq!(
            bridge.frame(current, 1.5, target()).active_text.as_deref(),
            Some("Hello")
        );
    }

    #[test]
    fn missing_bitmap_and_invalid_assets_surface_safe_errors_and_clear() {
        let temp = TempDir::new("errors");
        write(&temp.join("movie.ass"), ASS.as_bytes());
        let missing = temp.join("http://user:secret@example.test/missing.srt");
        let bitmap = temp.join("movie.pgs");
        write(&bitmap, b"\x00\x01binary");
        let invalid = temp.join("bad.srt");
        write(&invalid, b"not a subtitle");
        let mut bridge = bridge();
        let generation = bridge.open_media(&temp.join("movie.mkv"));
        let choice = SubtitleChoice::Embedded(3);
        select(
            &mut bridge,
            generation,
            &choice,
            Some(&temp.join("movie.ass")),
        )
        .unwrap();

        let error = select(&mut bridge, generation, &choice, Some(&missing)).unwrap_err();
        assert!(matches!(error, BridgeError::Missing(_)), "{error}");
        assert!(error.to_string().contains("example.test/…"));
        assert!(!error.to_string().contains("secret"));
        assert!(!bridge.is_loaded());
        let frame = bridge.frame(generation, 1.5, target());
        assert!(frame.plan.is_empty());
        assert!(frame.active_text.is_none());
        assert!(frame.error.is_some());

        let error = select(&mut bridge, generation, &choice, Some(&bitmap)).unwrap_err();
        assert!(matches!(error, BridgeError::Bitmap(_)), "{error}");
        assert!(error.to_string().contains("bitmap"));
        assert!(!bridge.is_loaded());

        let error = select(&mut bridge, generation, &choice, Some(&invalid)).unwrap_err();
        assert!(matches!(error, BridgeError::Invalid(_)), "{error}");
        assert!(!bridge.is_loaded());
    }

    #[test]
    fn plans_are_reused_but_file_changes_reparse() {
        let temp = TempDir::new("cache");
        let asset = temp.join("movie.srt");
        write(&asset, SRT.as_bytes());
        let mut bridge = bridge();
        let generation = bridge.open_media(&temp.join("movie.mkv"));
        select(
            &mut bridge,
            generation,
            &SubtitleChoice::Embedded(3),
            Some(&asset),
        )
        .unwrap();

        assert_eq!(bridge.document_cache_len(), 1);
        assert_eq!(bridge.plan_cache_len(), 0);
        let _ = bridge.frame(generation, 1.5, target());
        assert_eq!(bridge.plan_cache_len(), 1);
        let repeated = bridge.frame(generation, 1.501, target());
        assert_eq!(repeated.active_text.as_deref(), Some("Hello"));
        assert_eq!(bridge.plan_cache_len(), 1);
        let _ = bridge.frame(generation, 4.5, target());
        assert_eq!(bridge.plan_cache_len(), 2);

        let mut changed = SRT.replace("Hello", "Replaced");
        changed.push_str("3\n00:00:06,000 --> 00:00:07,000\nThird\n\n");
        write(&asset, changed.as_bytes());
        select(
            &mut bridge,
            generation,
            &SubtitleChoice::Embedded(3),
            Some(&asset),
        )
        .unwrap();
        assert_eq!(bridge.document_cache_len(), 2);
        assert_eq!(
            bridge
                .frame(generation, 1.5, target())
                .active_text
                .as_deref(),
            Some("Replaced")
        );
        assert_eq!(
            bridge
                .frame(generation, 6.5, target())
                .active_text
                .as_deref(),
            Some("Third")
        );

        // Plan caches stay bounded across many distinct cue buckets.
        for second in 0..200 {
            let _ = bridge.frame(generation, f64::from(second), target());
        }
        assert!(bridge.plan_cache_len() <= 64);
        assert_eq!(bridge.document_cache_len(), 2);

        bridge.clear(generation).unwrap();
        assert_eq!(bridge.document_cache_len(), 0);
        assert_eq!(bridge.plan_cache_len(), 0);
    }

    #[test]
    fn resized_target_reloads_from_cache_and_missing_file_is_rejected_safely() {
        let temp = TempDir::new("target");
        let asset = temp.join("movie.srt");
        write(&asset, SRT.as_bytes());
        let mut bridge = bridge();
        let generation = bridge.open_media(&temp.join("movie.mkv"));
        select(
            &mut bridge,
            generation,
            &SubtitleChoice::Embedded(3),
            Some(&asset),
        )
        .unwrap();
        let base = bridge.frame(generation, 1.5, target());
        assert_eq!(base.plan.target, target());

        let wider = RenderTarget {
            width: 1280.0,
            height: 720.0,
        };
        let resized = bridge.frame(generation, 1.5, wider);
        assert_eq!(resized.plan.target, wider);
        assert_eq!(resized.active_text.as_deref(), Some("Hello"));
        assert_eq!(bridge.document_cache_len(), 1, "no reparse on resize");

        fs::remove_file(&asset).unwrap();
        let error = select(
            &mut bridge,
            generation,
            &SubtitleChoice::Embedded(3),
            Some(&asset),
        )
        .unwrap_err();
        assert!(matches!(error, BridgeError::Missing(_)), "{error}");
        let frame = bridge.frame(generation, 1.5, wider);
        assert!(frame.plan.is_empty());
        assert!(frame.active_text.is_none());
        assert!(frame.error.is_some());
    }

    #[test]
    fn errors_are_bounded_and_redact_long_diagnostics() {
        let long = format!("http://user:secret@example.test/{}", "x".repeat(2_000));
        let message = safe(&long);
        assert!(message.chars().count() <= MAX_ERROR_CHARS);
        assert!(!message.contains("secret"));
    }
}
