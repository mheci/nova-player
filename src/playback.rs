//! Playback facade over the native Rust/FFmpeg engine.

use std::path::Path;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use nova_app_engine::AudioDsp;

use crate::platform::NativeWindow;
use nova_app_engine::{MAX_SPEED, MIN_SPEED};

use crate::engine::{self, Engine, EngineConfig, VideoFrame};
use crate::probe::{normalize_source, MediaInfo, NormalizedSource};
use crate::settings::Settings;

pub use crate::probe::is_http_url;

// Boxing Native would change the public pattern used by app/tests; keep the facade stable.
#[allow(clippy::large_enum_variant)]
pub enum Playback {
    Native(Engine),
}

impl Playback {
    pub fn native(&self) -> Option<&Engine> {
        match self {
            Playback::Native(e) => Some(e),
        }
    }

    pub fn native_mut(&mut self) -> Option<&mut Engine> {
        match self {
            Playback::Native(e) => Some(e),
        }
    }

    /// Decode backend serving this playback ("Rust" or "FFmpeg").
    pub fn backend(&self) -> &'static str {
        match self {
            Playback::Native(e) => e.backend_label(),
        }
    }

    /// One-shot host notice (unsupported speed or smoothing).
    pub fn take_notice(&self) -> Option<String> {
        match self {
            Playback::Native(e) => e.take_notice(),
        }
    }

    /// Return a consumed Rust frame buffer to the pool after the host has
    /// copied or uploaded it. FFmpeg frames are not pooled.
    pub fn recycle_frame(&self, frame: VideoFrame) {
        match self {
            Playback::Native(e) => e.recycle_frame(frame),
        }
    }

    /// Pool accounting when the Rust backend is active.
    pub fn frame_pool_stats(&self) -> Option<nova_app_engine::PoolStats> {
        match self {
            Playback::Native(e) => e.frame_pool_stats(),
        }
    }

    pub fn open(
        path: &Path,
        settings: &Settings,
        hwnd: Option<NativeWindow>,
        start_at: Option<f64>,
    ) -> Result<Self, String> {
        Self::open_with_headers(path, settings, hwnd, start_at, Vec::new())
    }

    /// Native URL entry point for resolved yt-dlp streams. URL resume positions
    /// are deliberately ignored. Callers must also skip local subtitle discovery
    /// for URLs; `local_subtitles_supported()` is provided for that check.
    pub fn open_with_headers(
        path: &Path,
        settings: &Settings,
        hwnd: Option<NativeWindow>,
        start_at: Option<f64>,
        http_headers: Vec<(String, String)>,
    ) -> Result<Self, String> {
        Self::open_with_headers_and_args(
            path,
            settings,
            hwnd,
            start_at,
            http_headers,
            Vec::new(),
            None,
        )
    }

    /// URL-aware entry point. The native engine consumes the resolved stream URL
    /// and headers; yt-dlp format selection is resolved by the caller.
    pub fn open_with_headers_and_args(
        path: &Path,
        settings: &Settings,
        hwnd: Option<NativeWindow>,
        start_at: Option<f64>,
        http_headers: Vec<(String, String)>,
        extra_args: Vec<String>,
        _info_override: Option<MediaInfo>,
    ) -> Result<Self, String> {
        let source = prepare_open(path, settings)?;
        let start_at = resume_start(&source, start_at);
        let _ = extra_args;
        let cfg = EngineConfig {
            hwdec: settings.hwdec,
            video: !settings.video_disabled(),
            audio: !settings.audio_disabled(),
        };
        let display_hz = crate::display::refresh_hz(hwnd);
        if let Some(hz) = display_hz {
            crate::diag::info(format_args!(
                "native playback paced for a {hz:.2} Hz display"
            ));
        }
        let mut e = Engine::open_normalized_with_display(
            &source,
            cfg,
            http_headers,
            display_hz,
            settings.smooth_motion,
            settings.speed,
        )?;
        settings.apply_to_engine(&mut e);
        if let Some(t) = start_at.filter(|t| t.is_finite()) {
            let at = if e.info.duration > 0.0 {
                t.clamp(0.0, e.info.duration)
            } else {
                t.max(0.0)
            };
            if at > 0.0 {
                e.seek(at);
            }
        }
        Ok(Playback::Native(e))
    }

    /// Reopen a source in the native engine.
    pub fn open_native_at(
        path: &Path,
        settings: &Settings,
        display_window: Option<NativeWindow>,
        start_at: Option<f64>,
    ) -> Result<Self, String> {
        let source = normalize_source(path).map_err(|error| error.to_string())?;
        let start_at = resume_start(&source, start_at);
        let cfg = EngineConfig {
            hwdec: settings.hwdec,
            video: !settings.video_disabled(),
            audio: !settings.audio_disabled(),
        };
        let mut e = Engine::open_normalized_with_display(
            &source,
            cfg,
            Vec::new(),
            crate::display::refresh_hz(display_window),
            settings.smooth_motion,
            settings.speed,
        )?;
        settings.apply_to_engine(&mut e);
        if let Some(at) = start_at.filter(|t| t.is_finite()) {
            let at = if e.info.duration > 0.0 {
                at.clamp(0.0, e.info.duration)
            } else {
                at.max(0.0)
            };
            if at > 0.0 {
                e.seek(at);
            }
        }
        Ok(Playback::Native(e))
    }

    pub fn speed(&self) -> f32 {
        match self {
            Playback::Native(e) => e.speed,
        }
    }

    pub fn info(&self) -> &MediaInfo {
        match self {
            Playback::Native(e) => &e.info,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Playback::Native(e) => &e.path,
        }
    }

    pub fn duration(&self) -> f64 {
        match self {
            Playback::Native(e) => e.info.duration,
        }
    }

    pub fn position(&self) -> f64 {
        match self {
            Playback::Native(e) => e.position(),
        }
    }

    pub fn has_video(&self) -> bool {
        self.info().has_video
    }

    pub fn has_audio(&self) -> bool {
        self.info().has_audio
    }

    pub fn eof_reached(&self) -> bool {
        match self {
            Playback::Native(e) => e.eof_reached(),
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        match self {
            Playback::Native(e) => e.set_paused(paused),
        }
    }

    pub fn seek(&mut self, to: f64) {
        match self {
            Playback::Native(e) => e.seek(to),
        }
    }

    pub fn set_speed(&mut self, speed: f32) {
        match self {
            Playback::Native(e) => e.set_speed(speed),
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        match self {
            Playback::Native(e) => e.set_volume(volume),
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        match self {
            Playback::Native(e) => e.set_muted(muted),
        }
    }

    /// Live-update the native EQ/processing chain.
    pub fn set_audio_dsp(&mut self, dsp: AudioDsp) {
        match self {
            Playback::Native(e) => e.set_audio_dsp(dsp),
        }
    }

    pub fn set_loop_file(&mut self, on: bool) {
        match self {
            Playback::Native(e) => e.loop_file = on,
        }
    }

    pub fn loop_file(&self) -> bool {
        match self {
            Playback::Native(e) => e.loop_file,
        }
    }

    pub fn try_recv_frame(&self) -> Option<VideoFrame> {
        match self {
            Playback::Native(e) => e.try_recv_frame(),
        }
    }

    /// Frames handed to the UI by the native engine.
    pub fn frames_sent(&self) -> u64 {
        match self {
            Playback::Native(e) => e.frames_sent(),
        }
    }

    /// Shared native frame counter for the redraw pump.
    pub fn frame_counter(&self) -> Option<Arc<AtomicU64>> {
        match self {
            Playback::Native(e) => Some(e.frame_counter()),
        }
    }
}

/// Remote sources must not trigger filesystem sidecar discovery.
pub fn local_subtitles_supported(path: &Path) -> bool {
    !crate::probe::classify_source(path).is_remote()
}

/// Duration used by the UI to decide whether a saved watch position is still
/// usable. `0` means unknown. The effective backend decides whether the Rust
/// demuxer or ffprobe supplies it.
pub fn probe_duration(path: &Path, settings: &Settings) -> f64 {
    if engine::rust_backend_selected_for(path, !settings.audio_disabled()) {
        return nova_app_engine::probe_duration(path)
            .ok()
            .flatten()
            .unwrap_or(0.0);
    }
    crate::probe::probe(path).duration
}

/// Apply a speed request and return a host notice when the backend cannot
/// honor the requested value exactly.
pub fn apply_speed(
    playback: &mut Playback,
    settings: &mut Settings,
    requested: f32,
) -> Option<&'static str> {
    let requested = if requested.is_finite() {
        requested.clamp(0.05, 16.0)
    } else {
        playback.speed()
    };
    if playback.backend() == "Rust" {
        let speed = requested.clamp(MIN_SPEED as f32, MAX_SPEED as f32);
        settings.speed = speed;
        playback.set_speed(speed);
        return ((speed - requested).abs() > 1e-6).then_some(engine::RUST_SPEED_NOTICE);
    }
    settings.speed = requested;
    playback.set_speed(requested);
    None
}

/// Resume guard shared by both GPUI hosts. The Rust path requires a known
/// duration so a stale position cannot seek past EOF.
pub fn resume_allowed(path: &Path, position: f64, settings: &Settings) -> bool {
    if position <= 5.0 {
        return false;
    }
    let duration = probe_duration(path, settings);
    if engine::rust_backend_selected_for(path, !settings.audio_disabled()) {
        duration > 0.0 && position < duration - 5.0
    } else {
        duration <= 0.0 || position < duration - 5.0
    }
}

fn prepare_open(path: &Path, _settings: &Settings) -> Result<NormalizedSource, String> {
    normalize_source(path).map_err(|error| error.to_string())
}

fn resume_start(source: &NormalizedSource, start_at: Option<f64>) -> Option<f64> {
    if source.protocol.is_remote() {
        None
    } else {
        start_at
    }
}

/// Human-readable backend label for host UI and diagnostics.
pub fn backend_label() -> &'static str {
    engine::local_backend_label(std::env::var("NOVA_ENGINE").ok().as_deref())
}

/// FFmpeg backend availability (remote URLs, named gaps and forced-FFmpeg
/// sessions). Local Rust playback does not depend on this.
pub fn native_available() -> bool {
    engine::ffmpeg_available()
}

#[cfg(test)]
mod tests {
    use super::{local_subtitles_supported, prepare_open, resume_start};
    use crate::probe::{normalize_source, SourceProtocol};
    use crate::settings::Settings;
    use std::path::{Path, PathBuf};

    #[test]
    fn normalized_source_for_native_backend() {
        let settings = Settings::default();
        let cases = [
            ("media.mp4", "media.mp4", SourceProtocol::Local),
            (
                "SMB://alice:secret@Server/Share/My%20Movie.mkv",
                r"\\Server\Share\My Movie.mkv",
                SourceProtocol::Unc,
            ),
            (
                "//Server/Share/./Movie.mkv",
                r"\\Server\Share\Movie.mkv",
                SourceProtocol::Unc,
            ),
            (
                "WEBDAV://alice:secret@example.test/a.mp4?token=x",
                "http://alice:secret@example.test/a.mp4?token=x",
                SourceProtocol::Http,
            ),
            (
                "WEBDAVS://example.test/a.mp4",
                "https://example.test/a.mp4",
                SourceProtocol::Https,
            ),
            (
                "RTSP://example.test/live",
                "RTSP://example.test/live",
                SourceProtocol::Rtsp,
            ),
        ];
        for (input, expected_path, expected_protocol) in cases {
            let source = prepare_open(Path::new(input), &settings).expect(input);
            assert_eq!(source.path, PathBuf::from(expected_path), "{input}");
            assert_eq!(source.protocol, expected_protocol, "{input}");
        }
    }

    #[test]
    fn ftps_is_rejected_before_backend_selection() {
        let settings = Settings::default();
        let error = prepare_open(
            Path::new("FTPS://alice:top-secret@example.test:990/private.mp4"),
            &settings,
        )
        .expect_err("FTPS must be rejected");
        assert!(error.contains("FTPS media URLs are unsupported"), "{error}");
        assert!(error.contains("no ftps protocol"), "{error}");
        assert!(!error.contains("top-secret") && !error.contains("private.mp4"));
    }

    #[test]
    fn remote_sources_skip_resume_and_local_sidecars() {
        for input in [
            "https://example.test/a.mp4?token=secret",
            "webdav://example.test/a.mp4",
            "ftp://example.test/a.mp4",
            "rtsp://example.test/live",
            "smb://server/share/a.mp4",
            r"\\server\share\a.mp4",
        ] {
            let source = normalize_source(Path::new(input)).expect(input);
            assert_eq!(resume_start(&source, Some(42.0)), None, "{input}");
            assert!(!local_subtitles_supported(Path::new(input)), "{input}");
        }
        let local = normalize_source(Path::new("media.mp4")).expect("local source");
        assert_eq!(resume_start(&local, Some(42.0)), Some(42.0));
        assert!(local_subtitles_supported(Path::new("media.mp4")));
    }
}
