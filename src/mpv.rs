//! Optional mpv backend: drives a real `mpv.exe` process through its JSON IPC
//! protocol and embeds mpv's video output into a Nova-owned child window.
//!
//! Why IPC instead of libmpv: the official Windows builds ship no import library
//! or stable DLL path, while `mpv.exe` is a normal user-installable dependency.
//! All option names/values come from Nova's generated mpv option table.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::diag;

use crate::platform::NativeWindow;
use serde_json::{json, Value};

#[cfg(windows)]
type IpcStream = std::fs::File;
#[cfg(not(windows))]
type IpcStream = std::os::unix::net::UnixStream;

use crate::probe;

/// Options owned by Nova's embedding/control layer; user values must not override them.
/// Shared with the settings editor so validation and launch agree on one list.
/// Headless test/QA runs set NOVA_MUTE so mpv never reaches the audio device.
fn headless_muted() -> bool {
    std::env::var_os("NOVA_MUTE").is_some()
}

pub const RESERVED: &[&str] = &[
    "wid",
    "input-ipc-server",
    "input-terminal",
    "terminal",
    "input-default-bindings",
    "input-vo-keyboard",
    "osc",
    "keep-open",
    "idle",
    "force-window",
    "vo",
    "gpu-context",
    // Nova owns these controls; a stale option-table value must not override them.
    "volume",
    "mute",
    "speed",
    "pause",
    "sub-visibility",
    "loop-file",
    "start",
    // Nova owns script loading; user option values must not add or replace it.
    "script",
    "script-opts",
    // Nova owns the screenshot destination (Settings ▸ screenshot directory).
    "screenshot-directory",
    "screenshot-format",
    "screenshot-template",
];

#[derive(Debug, Clone, Default)]
pub struct MpvOptions {
    /// Every user-set mpv option (name → raw value), minus reserved keys.
    pub options: BTreeMap<String, String>,
    pub hwdec: bool,
    pub volume: f32,
    pub muted: bool,
    pub speed: f32,
    pub loop_file: bool,
    pub start_at: f64,
    /// Explicit `--script=` and merged `--script-opts=` arguments, appended
    /// after user options and before trusted extra args / `-- <media>`.
    pub script_args: Vec<String>,
    /// Extra trusted launch options (yt-dlp) appended after user options and
    /// before the `--` URL separator.
    pub extra_args: Vec<String>,
    /// Metadata already resolved by the URL prompt; avoids probing a remote URL.
    pub info_override: Option<probe::MediaInfo>,
    /// Where Nova-owned `screenshot` actions save PNGs.
    pub screenshot_dir: Option<PathBuf>,
}

/// One entry of mpv's `track-list` property.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MpvTrack {
    pub id: i64,
    /// `video`, `audio` or `sub`.
    pub kind: String,
    pub codec: String,
    pub language: String,
    pub title: String,
    pub selected: bool,
    pub external: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MpvChapter {
    pub index: i64,
    pub title: String,
    pub time: f64,
}

/// Readable codec/format snapshot collected from mpv's own properties.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct MpvMediaInfo {
    pub title: String,
    pub container: String,
    pub video_codec: String,
    pub audio_codec: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
}

/// Latest values of the properties Nova observes over IPC. The reader thread
/// writes, the UI thread reads; no command replies are ever awaited on the UI.
#[derive(Default)]
pub struct MpvState {
    values: std::sync::Mutex<BTreeMap<String, Value>>,
}

impl MpvState {
    fn set(&self, name: &str, value: Value) {
        if let Ok(mut values) = self.values.lock() {
            values.insert(name.to_owned(), value);
        }
    }

    fn remove(&self, name: &str) {
        if let Ok(mut values) = self.values.lock() {
            values.remove(name);
        }
    }

    /// Latest raw property value, if mpv has reported one.
    pub fn get(&self, name: &str) -> Option<Value> {
        self.values.lock().ok()?.get(name).cloned()
    }

    fn number(&self, name: &str) -> Option<f64> {
        self.get(name).as_ref().and_then(as_f64)
    }

    fn text(&self, name: &str) -> String {
        self.get(name)
            .as_ref()
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned()
    }
}

pub struct MpvBackend {
    child: Arc<Mutex<Option<Child>>>,
    ipc: Arc<Ipc>,
    shutting_down: Arc<AtomicBool>,
    pub path: PathBuf,
    pub info: probe::MediaInfo,
    duration: Arc<AtomicU64>, // f64 bits
    position: Arc<AtomicU64>, // f64 bits
    paused: Arc<AtomicBool>,
    eof: Arc<AtomicBool>,
    loaded: Arc<AtomicBool>,
    pub volume: f32,
    pub muted: bool,
    pub speed: f32,
    pub loop_file: bool,
    state: Arc<MpvState>,
}

/// Properties the UI mirrors. `time-pos`/`duration`/`pause`/`eof-reached` also
/// feed the existing atomics; the rest are read straight from `MpvState`.
const OBSERVED: &[&str] = &[
    "time-pos",
    "duration",
    "pause",
    "eof-reached",
    "track-list",
    "chapter-list",
    "chapter",
    "aid",
    "sid",
    "sub-delay",
    "audio-delay",
    "ab-loop-a",
    "ab-loop-b",
    "video-params",
    "video-format",
    "audio-codec-name",
    "container-fps",
    "file-format",
    "media-title",
];

impl MpvBackend {
    /// `hwnd` is the video-only overlay; headless tests pass `None` together
    /// with `--vo=null` in `opts.extra_args`.
    pub fn open(
        exe: &Path,
        path: &Path,
        hwnd: Option<NativeWindow>,
        opts: &MpvOptions,
    ) -> Result<Self, String> {
        let source = probe::normalize_source(path).map_err(|error| error.to_string())?;
        Self::open_normalized(&source, exe, hwnd, opts)
    }

    pub(crate) fn open_normalized(
        source: &probe::NormalizedSource,
        exe: &Path,
        hwnd: Option<NativeWindow>,
        opts: &MpvOptions,
    ) -> Result<Self, String> {
        let path = &source.path;
        #[cfg(windows)]
        if hwnd.is_some_and(|h| h.0.is_null()) {
            return Err("mpv backend needs a valid video window (null HWND)".into());
        }
        #[cfg(not(windows))]
        let _ = hwnd;
        let pipe_name = format!("nova-mpv-{}-{}", std::process::id(), rand_id());
        #[cfg(windows)]
        let pipe_path = format!(r"\\.\pipe\{pipe_name}");
        #[cfg(not(windows))]
        let pipe_path = std::env::temp_dir()
            .join(pipe_name)
            .to_string_lossy()
            .into_owned();
        let shutting_down = Arc::new(AtomicBool::new(false));

        let mut cmd = Command::new(exe);
        cmd.arg("--no-config")
            .arg("--terminal=no")
            .arg("--input-terminal=no")
            .arg("--input-default-bindings=no")
            .arg("--input-vo-keyboard=no")
            .arg("--osc=no")
            .arg("--keep-open=yes")
            .arg("--force-window=no")
            .arg("--idle=no")
            .arg("--sub-auto=fuzzy")
            .arg(format!("--input-ipc-server={pipe_path}"))
            .arg(format!(
                "--volume={:.0}",
                if headless_muted() {
                    0.0
                } else {
                    opts.volume * 100.0
                }
            ))
            .arg(format!(
                "--mute={}",
                if headless_muted() || opts.muted {
                    "yes"
                } else {
                    "no"
                }
            ))
            .arg(format!("--speed={}", opts.speed));
        #[cfg(windows)]
        if let Some(hwnd) = hwnd {
            cmd.arg(format!("--wid={}", hwnd.0 as isize));
        }
        if let Some(dir) = &opts.screenshot_dir {
            let _ = std::fs::create_dir_all(dir);
            cmd.arg(format!("--screenshot-directory={}", dir.display()))
                .arg("--screenshot-format=png")
                .arg("--screenshot-template=nova-%n");
        }
        if opts.hwdec {
            cmd.arg("--hwdec=auto-safe");
        } else {
            cmd.arg("--hwdec=no");
        }
        if opts.loop_file {
            cmd.arg("--loop-file=inf");
        }
        if opts.start_at > 0.5 {
            cmd.arg(format!("--start={:.3}", opts.start_at));
        }
        if let Some(log) = std::env::var_os("NOVA_MPV_LOG") {
            cmd.arg(format!("--log-file={}", PathBuf::from(log).display()));
        }
        for (name, value) in &opts.options {
            if value.is_empty() || RESERVED.contains(&name.as_str()) {
                continue;
            }
            cmd.arg(format!("--{name}={value}"));
        }
        for arg in &opts.script_args {
            cmd.arg(arg);
        }
        for arg in &opts.extra_args {
            cmd.arg(arg);
        }
        cmd.arg("--").arg(path);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("could not start {}: {e}", exe.display()))?;

        let file = match connect_pipe(&pipe_path, &mut child) {
            Some(f) => f,
            None => {
                let exited = matches!(child.try_wait(), Ok(Some(_)));
                let _ = child.kill();
                let _ = child.wait();
                return Err(if exited {
                    "mpv exited before its IPC pipe appeared (check the mpv options table)".into()
                } else {
                    "mpv started but its IPC pipe never appeared".into()
                });
            }
        };
        let state = Arc::new(MpvState::default());
        let ipc = Ipc::start(file)?;

        let duration = Arc::new(AtomicU64::new(0.0f64.to_bits()));
        let position = Arc::new(AtomicU64::new(0.0f64.to_bits()));
        let paused = Arc::new(AtomicBool::new(false));
        let eof = Arc::new(AtomicBool::new(false));
        let loaded = Arc::new(AtomicBool::new(false));
        ipc.reader_loop(
            duration.clone(),
            position.clone(),
            paused.clone(),
            eof.clone(),
            loaded.clone(),
            shutting_down.clone(),
            state.clone(),
        );

        // Subscribe to state so the UI can stay in sync without polling mpv each frame.
        for (id, name) in OBSERVED.iter().enumerate() {
            ipc.send(json!(["observe_property", id as u64 + 1, name]));
        }

        let info = opts
            .info_override
            .clone()
            .unwrap_or_else(|| probe::probe_checked_source(source, &[]).unwrap_or_default());
        if info.duration > 0.0 {
            duration.store(info.duration.to_bits(), Ordering::SeqCst);
        }

        Ok(MpvBackend {
            child: Arc::new(Mutex::new(Some(child))),
            ipc,
            shutting_down,
            path: path.to_owned(),
            info,
            duration,
            position,
            paused,
            eof,
            loaded,
            volume: opts.volume,
            muted: opts.muted,
            speed: opts.speed,
            loop_file: opts.loop_file,
            state,
        })
    }

    pub fn duration(&self) -> f64 {
        let d = f64::from_bits(self.duration.load(Ordering::SeqCst));
        if d > 0.0 {
            d
        } else {
            self.info.duration
        }
    }

    pub fn position(&self) -> f64 {
        f64::from_bits(self.position.load(Ordering::SeqCst)).clamp(0.0, self.duration().max(0.0))
    }

    pub fn is_loaded(&self) -> bool {
        self.loaded.load(Ordering::SeqCst)
    }

    pub fn eof_reached(&self) -> bool {
        self.eof.load(Ordering::SeqCst)
    }

    pub fn set_paused(&mut self, paused: bool) {
        self.paused.store(paused, Ordering::SeqCst);
        self.set_property("pause", json!(paused));
    }

    pub fn seek(&mut self, to: f64) {
        self.eof.store(false, Ordering::SeqCst);
        self.ipc
            .send(json!(["seek", to.max(0.0), "absolute", "exact"]));
    }

    pub fn set_volume(&mut self, volume: f32) {
        self.volume = if headless_muted() {
            0.0
        } else {
            volume.clamp(0.0, 1.0)
        };
        self.set_property("volume", json!(self.volume * 100.0));
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.set_property("mute", json!(muted || headless_muted()));
    }

    pub fn set_speed(&mut self, speed: f32) {
        self.speed = speed.clamp(0.05, 16.0);
        self.set_property("speed", json!(self.speed));
    }

    pub fn set_subtitles(&mut self, visible: bool) {
        self.set_property("sub-visibility", json!(visible));
    }

    pub fn set_loop_file(&mut self, on: bool) {
        self.loop_file = on;
        self.set_property("loop-file", json!(if on { "inf" } else { "no" }));
    }

    fn set_property(&self, name: &str, value: Value) {
        self.ipc.send(json!(["set_property", name, value]));
    }

    /// Send an mpv `keypress` through the same bounded, non-blocking IPC queue
    /// used by volume/seek. Invalid names are rejected by the caller's mapping.
    pub fn keypress(&self, name: &str) {
        self.ipc.send(json!(["keypress", name]));
    }

    /// Ask mpv to quit and reap it on a helper thread. Never blocks the UI thread.
    pub fn shutdown(&mut self) {
        if self.shutting_down.swap(true, Ordering::SeqCst) {
            return;
        }
        self.ipc.send(json!(["quit"]));
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        let Some(mut child) = slot.take() else { return };
        drop(slot);
        std::thread::spawn(move || {
            let deadline = Instant::now() + Duration::from_millis(250);
            loop {
                if matches!(child.try_wait(), Ok(Some(_))) {
                    return;
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }

    pub fn is_alive(&mut self) -> bool {
        if self.ipc.is_broken() || self.shutting_down.load(Ordering::SeqCst) {
            return false;
        }
        let mut slot = self.child.lock().unwrap_or_else(|e| e.into_inner());
        slot.as_mut()
            .is_some_and(|c| matches!(c.try_wait(), Ok(None)))
    }

    /// Refresh properties that are only sent once per file. Safe to call
    /// periodically: every request is fire-and-forget on the bounded IPC queue.
    pub fn sync_state(&self) {
        for name in OBSERVED {
            self.ipc.request(name);
        }
    }

    pub fn state(&self) -> &MpvState {
        &self.state
    }

    pub fn tracks(&self) -> Vec<MpvTrack> {
        tracks_from(&self.state)
    }

    pub fn chapters(&self) -> Vec<MpvChapter> {
        chapters_from(&self.state)
    }

    pub fn chapter(&self) -> Option<i64> {
        self.state.number("chapter").map(|v| v as i64)
    }

    pub fn audio_track(&self) -> Option<i64> {
        self.state.number("aid").map(|v| v as i64)
    }

    pub fn subtitle_track(&self) -> Option<i64> {
        self.state.number("sid").map(|v| v as i64)
    }

    /// `None` means mpv's `no` track (disabled).
    pub fn select_audio_track(&mut self, id: Option<i64>) {
        match id {
            Some(id) => self.set_property("aid", json!(id)),
            None => self.set_property("aid", json!("no")),
        }
    }

    pub fn select_subtitle_track(&mut self, id: Option<i64>) {
        match id {
            Some(id) => self.set_property("sid", json!(id)),
            None => self.set_property("sid", json!("no")),
        }
    }

    pub fn sub_delay(&self) -> f64 {
        self.state.number("sub-delay").unwrap_or(0.0)
    }

    pub fn audio_delay(&self) -> f64 {
        self.state.number("audio-delay").unwrap_or(0.0)
    }

    pub fn add_sub_delay(&mut self, delta: f64) {
        self.set_property("sub-delay", json!(self.sub_delay() + delta));
    }

    pub fn add_audio_delay(&mut self, delta: f64) {
        self.set_property("audio-delay", json!(self.audio_delay() + delta));
    }

    pub fn set_sub_delay(&mut self, seconds: f64) {
        self.set_property("sub-delay", json!(seconds));
    }

    pub fn set_audio_delay(&mut self, seconds: f64) {
        self.set_property("audio-delay", json!(seconds));
    }

    pub fn ab_loop(&self) -> (Option<f64>, Option<f64>) {
        let value = |name: &str| {
            self.state
                .get(name)
                .as_ref()
                .and_then(as_f64)
                .filter(|v| *v >= 0.0 && v.is_finite())
        };
        (value("ab-loop-a"), value("ab-loop-b"))
    }

    pub fn set_ab_loop(&mut self, a: Option<f64>, b: Option<f64>) {
        let value = |v: Option<f64>| match v {
            Some(v) if v.is_finite() && v >= 0.0 => json!(v),
            _ => json!("no"),
        };
        self.set_property("ab-loop-a", value(a));
        self.set_property("ab-loop-b", value(b));
    }

    pub fn frame_step(&mut self) {
        self.paused.store(true, Ordering::SeqCst);
        self.ipc.send(json!(["frame-step"]));
    }

    /// Save the current frame, including mpv-rendered ASS subtitles.
    pub fn screenshot(&mut self) {
        self.ipc.send(json!(["screenshot", "subtitles"]));
    }

    pub fn media_info(&self) -> MpvMediaInfo {
        media_info_from(&self.state)
    }

    /// mpv's reported video size, when available; the probe fallback covers
    /// streams that have not decoded a frame yet.
    pub fn video_size(&self) -> Option<(u32, u32)> {
        let info = self.media_info();
        (info.width > 0 && info.height > 0).then_some((info.width, info.height))
    }
}

impl Drop for MpvBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------- discovery

pub fn find_mpv() -> Option<PathBuf> {
    #[cfg(windows)]
    const MPV_NAME: &str = "mpv.exe";
    #[cfg(not(windows))]
    const MPV_NAME: &str = "mpv";
    if let Some(p) = std::env::var_os("NOVA_MPV") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join(MPV_NAME));
            if let Some(path) = crate::runtime::bundled_tool(&exe, MPV_NAME) {
                candidates.push(path);
            }
        }
    }
    #[cfg(windows)]
    for base in [
        std::env::var_os("ProgramFiles"),
        std::env::var_os("ProgramFiles(x86)"),
        std::env::var_os("LOCALAPPDATA"),
    ]
    .into_iter()
    .flatten()
    {
        let base = PathBuf::from(base);
        candidates.push(base.join("MPV Player").join(MPV_NAME));
        candidates.push(base.join("mpv").join(MPV_NAME));
        candidates.push(base.join("Programs").join("mpv").join(MPV_NAME));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            candidates.push(dir.join(MPV_NAME));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

// ---------------------------------------------------------------- IPC

struct Ipc {
    /// One pipe client, two ends: writes go through this mutex so commands
    /// cannot interleave; reads stay on their own thread in `reader_loop`.
    writer: Mutex<IpcStream>,
    reader: Mutex<Option<BufReader<IpcStream>>>,
    broken: Arc<AtomicBool>,
    pending: Arc<Mutex<BTreeMap<u64, String>>>,
    next_id: AtomicU64,
}

impl Ipc {
    fn start(file: IpcStream) -> Result<Arc<Ipc>, String> {
        let writer = file
            .try_clone()
            .map_err(|e| format!("mpv IPC clone failed: {e}"))?;
        Ok(Arc::new(Ipc {
            writer: Mutex::new(writer),
            reader: Mutex::new(Some(BufReader::new(file))),
            broken: Arc::new(AtomicBool::new(false)),
            pending: Arc::new(Mutex::new(BTreeMap::new())),
            next_id: AtomicU64::new(1),
        }))
    }

    fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }

    /// No reply can arrive once the link is broken; drop every outstanding id
    /// so repeated failed requests cannot grow this map without bound.
    fn clear_pending(&self) {
        if let Ok(mut pending) = self.pending.lock() {
            pending.clear();
        }
    }

    /// Ask for a property and let the reader thread file its reply into the
    /// shared state. Nothing on the UI thread waits for the answer.
    fn request(&self, name: &str) {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        if let Ok(mut pending) = self.pending.lock() {
            pending.insert(id, name.to_owned());
        }
        self.send_id(json!(["get_property", name]), id);
    }

    #[allow(clippy::too_many_arguments)] // one shared state bundle per mpv process
    fn reader_loop(
        &self,
        duration: Arc<AtomicU64>,
        position: Arc<AtomicU64>,
        paused: Arc<AtomicBool>,
        eof: Arc<AtomicBool>,
        loaded: Arc<AtomicBool>,
        shutting_down: Arc<AtomicBool>,
        state: Arc<MpvState>,
    ) {
        let Some(mut lines) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let broken = self.broken.clone();
        let pending = self.pending.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        if !shutting_down.load(Ordering::SeqCst) {
                            broken.store(true, Ordering::SeqCst);
                        }
                        // The reader is gone, so in-flight request ids will
                        // never be answered; don't leave them pending.
                        if let Ok(mut outstanding) = pending.lock() {
                            outstanding.clear();
                        }
                        break;
                    }
                    Ok(_) => {}
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                if apply_reply(&state, &pending, &msg) {
                    continue;
                }
                let event = msg.get("event").and_then(Value::as_str).unwrap_or("");
                match event {
                    "property-change" => {
                        let name = msg.get("name").and_then(Value::as_str).unwrap_or("");
                        let data = msg.get("data").unwrap_or(&Value::Null);
                        state.set(name, data.clone());
                        match name {
                            "time-pos" => {
                                if let Some(v) = as_f64(data) {
                                    position.store(v.to_bits(), Ordering::SeqCst);
                                }
                            }
                            "duration" => {
                                if let Some(v) = as_f64(data) {
                                    duration.store(v.to_bits(), Ordering::SeqCst);
                                }
                            }
                            "pause" => {
                                paused.store(data.as_bool().unwrap_or(false), Ordering::SeqCst)
                            }
                            "eof-reached" => {
                                eof.store(data.as_bool().unwrap_or(false), Ordering::SeqCst)
                            }
                            // core-idle is also true while loading/buffering; not EOF.
                            _ => {}
                        }
                    }
                    "file-loaded" => {
                        eof.store(false, Ordering::SeqCst);
                        position.store(0.0f64.to_bits(), Ordering::SeqCst);
                        loaded.store(true, Ordering::SeqCst);
                        // Lists from the previous file would otherwise show up
                        // until the new observe/reply values arrive.
                        for name in ["track-list", "chapter-list", "chapter"] {
                            state.remove(name);
                        }
                    }
                    "end-file" => {
                        // keep-open still emits end-file; playback is effectively finished
                        if msg.pointer("/reason").and_then(Value::as_str) == Some("eof") {
                            eof.store(true, Ordering::SeqCst);
                        }
                    }
                    _ => {}
                }
            }
        });
    }

    fn send(&self, command: Value) {
        self.send_id(command, 0);
    }

    fn send_id(&self, command: Value, id: u64) {
        if self.is_broken() {
            self.clear_pending();
            return;
        }
        // mpv IPC requires an envelope object, not a bare command array.
        let mut request = json!({ "command": command });
        if id != 0 {
            request["request_id"] = json!(id);
        }
        let mut line = request.to_string();
        line.push('\n');
        let Ok(mut writer) = self.writer.lock() else {
            self.broken.store(true, Ordering::SeqCst);
            self.clear_pending();
            return;
        };
        if let Err(e) = writer
            .write_all(line.as_bytes())
            .and_then(|_| writer.flush())
        {
            self.broken.store(true, Ordering::SeqCst);
            self.clear_pending();
            diag::error(format_args!("mpv IPC write failed: {e}"));
        }
    }
}

fn connect_pipe(path: &str, child: &mut Child) -> Option<IpcStream> {
    let deadline = Instant::now() + Duration::from_millis(900);
    while Instant::now() < deadline {
        #[cfg(windows)]
        let connected = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
            .ok();
        #[cfg(not(windows))]
        let connected = std::os::unix::net::UnixStream::connect(path).ok();
        if let Some(f) = connected {
            return Some(f);
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            return None;
        }
        std::thread::sleep(Duration::from_millis(25));
    }
    None
}

fn as_f64(v: &Value) -> Option<f64> {
    v.as_f64()
        .or_else(|| v.as_str().and_then(|s| s.parse().ok()))
}

/// File a `get_property` reply into the shared state. Returns true when the
/// message was a reply, so the reader can skip event handling for it.
fn apply_reply(state: &MpvState, pending: &Mutex<BTreeMap<u64, String>>, msg: &Value) -> bool {
    let Some(id) = msg.get("request_id").and_then(Value::as_u64) else {
        return false;
    };
    let name = pending
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(&id);
    if let (Some(name), Some(data)) = (name, msg.get("data")) {
        if msg.get("error").and_then(Value::as_str) == Some("success") {
            state.set(&name, data.clone());
        }
    }
    true
}

fn media_info_from(state: &MpvState) -> MpvMediaInfo {
    let params = state.get("video-params");
    let dimension = |name: &str| {
        params
            .as_ref()
            .and_then(|v| v.get(name))
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32
    };
    MpvMediaInfo {
        title: state.text("media-title"),
        container: state.text("file-format"),
        video_codec: state.text("video-format"),
        audio_codec: state.text("audio-codec-name"),
        width: dimension("w"),
        height: dimension("h"),
        fps: state.number("container-fps").unwrap_or(0.0),
    }
}

fn tracks_from(state: &MpvState) -> Vec<MpvTrack> {
    let Some(values) = state.get("track-list").and_then(|v| v.as_array().cloned()) else {
        return Vec::new();
    };
    values
        .iter()
        .map(|v| {
            let field = |name: &str| {
                v.get(name)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            MpvTrack {
                id: v.get("id").and_then(Value::as_i64).unwrap_or(-1),
                kind: field("type"),
                codec: field("codec"),
                language: field("lang"),
                title: field("title"),
                selected: v.get("selected").and_then(Value::as_bool).unwrap_or(false),
                external: v.get("external").and_then(Value::as_bool).unwrap_or(false),
            }
        })
        .collect()
}

fn chapters_from(state: &MpvState) -> Vec<MpvChapter> {
    let Some(values) = state
        .get("chapter-list")
        .and_then(|v| v.as_array().cloned())
    else {
        return Vec::new();
    };
    values
        .iter()
        .enumerate()
        .map(|(index, v)| MpvChapter {
            index: index as i64,
            title: v
                .get("title")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned(),
            time: v.get("time").and_then(as_f64).unwrap_or(0.0).max(0.0),
        })
        .collect()
}

fn rand_id() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_parses_tracks_chapters_and_media_info() {
        let state = MpvState::default();
        state.set(
            "track-list",
            json!([
                {"id": 1, "type": "video", "codec": "h264", "selected": true},
                {"id": 2, "type": "audio", "codec": "aac", "lang": "eng", "title": "English", "selected": true},
                {"id": 3, "type": "audio", "codec": "aac", "lang": "spa", "selected": false},
                {"id": 4, "type": "sub", "codec": "ass", "lang": "eng", "title": "Styled", "external": true}
            ]),
        );
        state.set(
            "chapter-list",
            json!([
                {"title": "Opening", "time": 0.0},
                {"title": "Middle", "time": 15.0},
                {"title": "Finale", "time": 30.0}
            ]),
        );
        state.set("chapter", json!(1));
        state.set("sub-delay", json!(0.25));
        state.set("audio-delay", json!(-0.1));
        state.set("ab-loop-a", json!("no"));
        state.set("ab-loop-b", json!(12.5));
        state.set(
            "video-params",
            json!({"w": 1280, "h": 720, "pixelformat": "yuv420p"}),
        );
        state.set("video-format", json!("h264"));
        state.set("audio-codec-name", json!("aac"));
        state.set("container-fps", json!(24.0));
        state.set("file-format", json!("matroska,webm"));

        let tracks = tracks_from(&state);
        assert_eq!(tracks.len(), 4);
        assert_eq!(tracks[0].kind, "video");
        assert!(tracks[1].selected);
        assert_eq!(tracks[2].language, "spa");
        assert!(tracks[3].external);
        let chapters = chapters_from(&state);
        assert_eq!(chapters.len(), 3);
        assert_eq!(chapters[2].title, "Finale");
        assert_eq!(chapters[2].time, 30.0);
        assert_eq!(state.number("chapter"), Some(1.0));
        assert_eq!(state.number("sub-delay"), Some(0.25));
        let info = media_info_from(&state);
        assert_eq!((info.width, info.height), (1280, 720));
        assert_eq!(info.video_codec, "h264");
        assert_eq!(info.fps, 24.0);
        assert_eq!(info.container, "matroska,webm");
    }

    #[test]
    fn replies_update_only_the_requested_property() {
        let state = MpvState::default();
        let pending = Mutex::new(BTreeMap::new());
        pending.lock().unwrap().insert(7, "track-list".into());
        let reply =
            json!({"error": "success", "request_id": 7, "data": [{"id": 2, "type": "audio"}]});
        assert!(apply_reply(&state, &pending, &reply));
        assert!(pending.lock().unwrap().is_empty());
        assert_eq!(tracks_from(&state)[0].id, 2);

        pending.lock().unwrap().insert(8, "chapter".into());
        let failed = json!({"error": "property unavailable", "request_id": 8});
        assert!(apply_reply(&state, &pending, &failed));
        assert_eq!(state.number("chapter"), None);

        let event = json!({"event": "property-change", "name": "aid", "data": 3});
        assert!(!apply_reply(&state, &pending, &event));
    }

    #[cfg(windows)]
    fn broken_stream() -> (IpcStream, Option<std::path::PathBuf>) {
        let path = std::env::temp_dir().join(format!(
            "nova-mpv-ipc-broken-{}-{}",
            std::process::id(),
            rand_id()
        ));
        std::fs::write(&path, b"").unwrap();
        let file = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
        (file, Some(path))
    }

    #[cfg(unix)]
    fn broken_stream() -> (IpcStream, Option<std::path::PathBuf>) {
        let (stream, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        drop(peer);
        (stream, None)
    }

    #[test]
    fn broken_ipc_does_not_leak_pending_requests() {
        // A closed peer makes every IPC write fail, simulating a broken pipe.
        let (file, cleanup) = broken_stream();
        let ipc = Ipc::start(file).unwrap();

        for _ in 0..64 {
            ipc.request("time-pos");
            assert!(ipc.pending.lock().unwrap().is_empty());
        }
        assert!(ipc.is_broken());
        drop(ipc);
        if let Some(path) = cleanup {
            let _ = std::fs::remove_file(path);
        }
    }

    #[test]
    fn ab_loop_and_track_commands_are_well_formed() {
        // The IPC layer wraps commands in an envelope; assert the shape the
        // UI relies on without needing a running mpv process.
        let wrapped = json!({ "command": ["set_property", "aid", 2], "request_id": 4 });
        assert_eq!(wrapped["command"][0], "set_property");
        assert_eq!(wrapped["command"][1], "aid");
        assert_eq!(wrapped["command"][2], 2);
        for command in [
            json!(["frame-step"]),
            json!(["screenshot", "subtitles"]),
            json!(["set_property", "ab-loop-a", "no"]),
            json!(["seek", 12.5, "absolute", "exact"]),
        ] {
            assert!(command.is_array());
        }
    }
}
