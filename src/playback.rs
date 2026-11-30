//! Backend selection and a uniform playback facade for the two engines:
//! the native Rust/FFmpeg engine and the mpv process backend.

use std::path::{Path, PathBuf};

use windows::Win32::Foundation::HWND;

use crate::engine::{self, Engine, EngineConfig, VideoFrame};
use crate::mpv::{self, MpvBackend, MpvOptions};
use crate::probe::MediaInfo;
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
        hwnd: Option<HWND>,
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
        hwnd: Option<HWND>,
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
        hwnd: Option<HWND>,
        start_at: Option<f64>,
        http_headers: Vec<(String, String)>,
        extra_args: Vec<String>,
        info_override: Option<MediaInfo>,
    ) -> Result<Self, String> {
        let start_at = if is_http_url(path) { None } else { start_at };
        match resolve_backend(settings)? {
            Resolved::Native => {
                let cfg = EngineConfig {
                    hwdec: settings.hwdec,
                    video: !settings.video_disabled(),
                    audio: !settings.audio_disabled(),
                };
                let mut e = Engine::open_with_headers(path, cfg, http_headers)?;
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
                let mut b = MpvBackend::open(&exe, path, hwnd, &opts)?;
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
        start_at: Option<f64>,
    ) -> Result<Self, String> {
        let cfg = EngineConfig {
            hwdec: settings.hwdec,
            video: !settings.video_disabled(),
            audio: !settings.audio_disabled(),
        };
        let mut e = Engine::open(path, cfg)?;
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

    pub fn is_alive(&mut self) -> bool {
        match self {
            Playback::Native(_) => true, // native pipeline end is detected via eof
            Playback::Mpv(m) => m.is_alive(),
        }
    }
}

/// URL sources must not trigger filesystem sidecar discovery.
pub fn local_subtitles_supported(path: &Path) -> bool {
    !is_http_url(path)
}

/// Duration used by the UI to decide whether a saved watch position is still
/// usable. `0` means unknown and lets the position through.
pub fn probe_duration(path: &Path) -> f64 {
    crate::probe::probe(path).duration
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
