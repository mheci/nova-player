//! Backend selection and a uniform playback facade for the two engines:
//! the native Rust/FFmpeg engine and the mpv process backend.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicU64;
use std::sync::Arc;

use crate::platform::NativeWindow;

use crate::engine::{self, Engine, EngineConfig, VideoFrame};
use crate::mpv::{self, MpvBackend, MpvOptions};
use crate::probe::{normalize_source, MediaInfo, NormalizedSource};
use crate::settings::{BackendKind, Settings};

pub use crate::probe::is_http_url;

// Boxing Native would change the public pattern used by app/tests; keep the facade stable.
#[allow(clippy::large_enum_variant)]
pub enum Playback {
    Native(Engine),
    Mpv(MpvBackend),
}

impl Playback {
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

    /// URL-aware entry point. `extra_args` go to mpv after user options and
    /// before `--`; `info_override` supplies metadata already resolved by the UI.
    pub fn open_with_headers_and_args(
        path: &Path,
        settings: &Settings,
        hwnd: Option<NativeWindow>,
        start_at: Option<f64>,
        http_headers: Vec<(String, String)>,
        extra_args: Vec<String>,
        info_override: Option<MediaInfo>,
    ) -> Result<Self, String> {
        let (source, backend) = prepare_open(path, settings)?;
        let start_at = resume_start(&source, start_at);
        match backend {
            Resolved::Native => {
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
            Resolved::Mpv(exe) => {
                // URL playback supplies a script-opts argument for the yt-dlp hook.
                // Merge it with user entries so mpv sees exactly one --script-opts=
                // (two would make the last one silently drop the other).
                let mut extra_options = Vec::new();
                let mut filtered_args = Vec::with_capacity(extra_args.len());
                for arg in extra_args {
                    match arg.strip_prefix("--script-opts=") {
                        Some(body) => extra_options.extend(
                            crate::mpv_scripts::parse_script_options(body)
                                .map_err(|e| format!("Lua script configuration: {e}"))?,
                        ),
                        None => filtered_args.push(arg),
                    }
                }
                let script_args =
                    crate::mpv_scripts::build_launch_args_with(&settings.scripts, &extra_options)
                        .map_err(|e| format!("Lua script configuration: {e}"))?;
                let opts = MpvOptions {
                    options: settings.mpv.clone(),
                    hwdec: settings.hwdec,
                    volume: settings.volume,
                    muted: settings.muted,
                    speed: settings.speed,
                    loop_file: settings.loop_file,
                    start_at: start_at.unwrap_or(0.0),
                    script_args,
                    extra_args: filtered_args,
                    info_override,
                    // No settings editor for this yet: default to Pictures so
                    // screenshots never land in the process working directory.
                    screenshot_dir: settings.screenshot_dir.clone().or_else(|| {
                        std::env::var_os("USERPROFILE")
                            .map(|home| PathBuf::from(home).join("Pictures"))
                    }),
                };
                let mut b = MpvBackend::open_normalized(&source, &exe, hwnd, &opts)?;
                b.set_volume(settings.volume);
                b.set_muted(settings.muted);
                b.set_speed(settings.speed);
                b.set_subtitles(settings.subtitles);
                Ok(Playback::Mpv(b))
            }
        }
    }

    /// Reopen a source in the native engine, bypassing backend selection. Used
    /// after the user accepts the one-time mpv fallback.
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

    pub fn is_mpv(&self) -> bool {
        matches!(self, Playback::Mpv(_))
    }

    pub fn mpv(&self) -> Option<&MpvBackend> {
        match self {
            Playback::Mpv(m) => Some(m),
            Playback::Native(_) => None,
        }
    }

    pub fn mpv_mut(&mut self) -> Option<&mut MpvBackend> {
        match self {
            Playback::Mpv(m) => Some(m),
            Playback::Native(_) => None,
        }
    }

    pub fn speed(&self) -> f32 {
        match self {
            Playback::Native(e) => e.speed,
            Playback::Mpv(m) => m.speed,
        }
    }

    pub fn info(&self) -> &MediaInfo {
        match self {
            Playback::Native(e) => &e.info,
            Playback::Mpv(m) => &m.info,
        }
    }

    pub fn path(&self) -> &Path {
        match self {
            Playback::Native(e) => &e.path,
            Playback::Mpv(m) => &m.path,
        }
    }

    pub fn duration(&self) -> f64 {
        match self {
            Playback::Native(e) => e.info.duration,
            Playback::Mpv(m) => m.duration(),
        }
    }

    pub fn position(&self) -> f64 {
        match self {
            Playback::Native(e) => e.position(),
            Playback::Mpv(m) => m.position(),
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
            Playback::Mpv(m) => m.eof_reached(),
        }
    }

    pub fn set_paused(&mut self, paused: bool) {
        match self {
            Playback::Native(e) => e.set_paused(paused),
            Playback::Mpv(m) => m.set_paused(paused),
        }
    }

    pub fn seek(&mut self, to: f64) {
        match self {
            Playback::Native(e) => e.seek(to),
            Playback::Mpv(m) => m.seek(to),
        }
    }

    pub fn set_speed(&mut self, speed: f32) {
        match self {
            Playback::Native(e) => e.set_speed(speed),
            Playback::Mpv(m) => m.set_speed(speed),
        }
    }

    pub fn set_volume(&mut self, volume: f32) {
        match self {
            Playback::Native(e) => e.set_volume(volume),
            Playback::Mpv(m) => m.set_volume(volume),
        }
    }

    pub fn set_muted(&mut self, muted: bool) {
        match self {
            Playback::Native(e) => e.set_muted(muted),
            Playback::Mpv(m) => m.set_muted(muted),
        }
    }

    pub fn set_subtitles(&mut self, visible: bool) {
        if let Playback::Mpv(m) = self {
            m.set_subtitles(visible);
        }
    }

    /// Forward a key to an mpv script binding. No-op on the native backend.
    pub fn keypress(&mut self, name: &str) {
        if let Playback::Mpv(m) = self {
            m.keypress(name);
        }
    }

    pub fn set_loop_file(&mut self, on: bool) {
        match self {
            Playback::Native(e) => e.loop_file = on,
            Playback::Mpv(m) => m.set_loop_file(on),
        }
    }

    pub fn loop_file(&self) -> bool {
        match self {
            Playback::Native(e) => e.loop_file,
            Playback::Mpv(m) => m.loop_file,
        }
    }

    pub fn try_recv_frame(&self) -> Option<VideoFrame> {
        match self {
            Playback::Native(e) => e.try_recv_frame(),
            Playback::Mpv(_) => None,
        }
    }

    /// Frames handed to the UI by the native engine. mpv presents in its own
    /// window, so it has no counter here.
    pub fn frames_sent(&self) -> u64 {
        match self {
            Playback::Native(e) => e.frames_sent(),
            Playback::Mpv(_) => 0,
        }
    }

    /// Shared native frame counter for the redraw pump; `None` for mpv.
    pub fn frame_counter(&self) -> Option<Arc<AtomicU64>> {
        match self {
            Playback::Native(e) => Some(e.frame_counter()),
            Playback::Mpv(_) => None,
        }
    }

    pub fn is_alive(&mut self) -> bool {
        match self {
            Playback::Native(_) => true, // native pipeline end is detected via eof
            Playback::Mpv(m) => m.is_alive(),
        }
    }
}

/// Remote sources must not trigger filesystem sidecar discovery.
pub fn local_subtitles_supported(path: &Path) -> bool {
    !crate::probe::classify_source(path).is_remote()
}

/// Duration used by the UI to decide whether a saved watch position is still
/// usable. `0` means unknown and lets the position through.
pub fn probe_duration(path: &Path) -> f64 {
    crate::probe::probe(path).duration
}

fn prepare_open(path: &Path, settings: &Settings) -> Result<(NormalizedSource, Resolved), String> {
    let source = normalize_source(path).map_err(|error| error.to_string())?;
    let backend = resolve_backend(settings)?;
    Ok((source, backend))
}

fn resume_start(source: &NormalizedSource, start_at: Option<f64>) -> Option<f64> {
    if source.protocol.is_remote() {
        None
    } else {
        start_at
    }
}

#[derive(Debug, Clone)]
pub enum Resolved {
    Native,
    Mpv(PathBuf),
}

/// Decide which engine to launch for the current settings.
pub fn resolve_backend(settings: &Settings) -> Result<Resolved, String> {
    if settings.backend == BackendKind::Native {
        return Ok(Resolved::Native);
    }
    let explicit = settings.mpv_path.trim();
    let found = if explicit.is_empty() {
        mpv::find_mpv()
    } else {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            Some(p)
        } else {
            return Err(format!("mpv.exe not found at {}", p.display()));
        }
    };
    match settings.backend {
        BackendKind::Native => Ok(Resolved::Native),
        BackendKind::Auto => Ok(match found {
            Some(p) => Resolved::Mpv(p),
            None => Resolved::Native,
        }),
        BackendKind::Mpv => match found {
            Some(p) => Ok(Resolved::Mpv(p)),
            None => Err(
                "mpv backend selected but mpv.exe was not found (install mpv or set its path in Settings)"
                    .into(),
            ),
        },
    }
}

/// Human-readable backend status for the UI.
pub fn backend_label(settings: &Settings) -> String {
    match resolve_backend(settings) {
        Ok(Resolved::Native) => "native (FFmpeg)".into(),
        Ok(Resolved::Mpv(p)) => format!("mpv ({})", p.display()),
        Err(_) => "mpv missing".into(),
    }
}

/// Verify the ffmpeg-based native engine is usable.
pub fn native_available() -> bool {
    engine::ffmpeg_available()
}

#[cfg(test)]
mod tests {
    use super::{local_subtitles_supported, prepare_open, resume_start, Resolved};
    use crate::probe::{normalize_source, SourceProtocol};
    use crate::settings::{BackendKind, Settings};
    use std::path::{Path, PathBuf};

    fn settings_for(backend: BackendKind) -> Settings {
        Settings {
            backend,
            mpv_path: std::env::current_exe()
                .expect("test executable")
                .to_string_lossy()
                .into_owned(),
            ..Settings::default()
        }
    }

    #[test]
    fn both_backend_targets_receive_the_normalized_source() {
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
        for backend in [BackendKind::Native, BackendKind::Mpv] {
            let settings = settings_for(backend);
            for (input, expected_path, expected_protocol) in cases {
                let (source, resolved) = prepare_open(Path::new(input), &settings).expect(input);
                assert_eq!(source.path, PathBuf::from(expected_path), "{input}");
                assert_eq!(source.protocol, expected_protocol, "{input}");
                match (&backend, resolved) {
                    (BackendKind::Native, Resolved::Native) => {}
                    (BackendKind::Mpv, Resolved::Mpv(_)) => {}
                    other => panic!("unexpected backend target: {other:?}"),
                }
            }
        }
    }

    #[test]
    fn ftps_is_rejected_before_backend_selection() {
        for backend in [BackendKind::Native, BackendKind::Mpv] {
            let settings = Settings {
                backend,
                mpv_path: "missing-mpv.exe".into(),
                ..Settings::default()
            };
            let error = prepare_open(
                Path::new("FTPS://alice:top-secret@example.test:990/private.mp4"),
                &settings,
            )
            .expect_err("FTPS must be rejected");
            assert!(error.contains("FTPS media URLs are unsupported"), "{error}");
            assert!(error.contains("no ftps protocol"), "{error}");
            assert!(!error.contains("top-secret") && !error.contains("private.mp4"));
            assert!(!error.contains("missing-mpv.exe"), "{error}");
        }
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
