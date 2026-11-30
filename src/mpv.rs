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
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::{self, TrySendError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::diag;

use serde_json::{json, Value};
use windows::Win32::Foundation::HWND;

use crate::probe;

/// Options owned by Nova's embedding/control layer; user values must not override them.
/// Shared with the settings editor so validation and launch agree on one list.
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
}

impl MpvBackend {
    pub fn open(exe: &Path, path: &Path, hwnd: HWND, opts: &MpvOptions) -> Result<Self, String> {
        if hwnd.0.is_null() {
            return Err("mpv backend needs a video window (no HWND)".into());
        }
        let pipe_name = format!("nova-mpv-{}-{}", std::process::id(), rand_id());
        let pipe_path = format!(r"\\.\pipe\{pipe_name}");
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
            .arg(format!("--wid={}", hwnd.0 as isize))
            .arg(format!("--input-ipc-server={pipe_path}"))
            .arg(format!("--volume={:.0}", opts.volume * 100.0))
            .arg(format!("--mute={}", if opts.muted { "yes" } else { "no" }))
            .arg(format!("--speed={}", opts.speed));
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
        );

        // Subscribe to state so the UI can stay in sync without polling mpv each frame.
        for (id, name) in [
            (1, "time-pos"),
            (2, "duration"),
            (3, "pause"),
            (4, "eof-reached"),
        ] {
            ipc.send(json!(["observe_property", id, name]));
        }

        let info = opts
            .info_override
            .clone()
            .unwrap_or_else(|| probe::probe(path));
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
        self.volume = volume.clamp(0.0, 1.0);
        self.set_property("volume", json!(self.volume * 100.0));
    }

    pub fn set_muted(&mut self, muted: bool) {
        self.muted = muted;
        self.set_property("mute", json!(muted));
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
}

impl Drop for MpvBackend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// ---------------------------------------------------------------- discovery

pub fn find_mpv() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("NOVA_MPV") {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Some(p);
        }
    }
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("mpv.exe"));
            if let Some(path) = crate::runtime::bundled_tool(&exe, "mpv.exe") {
                candidates.push(path);
            }
        }
    }
    for base in [
        std::env::var_os("ProgramFiles"),
        std::env::var_os("ProgramFiles(x86)"),
        std::env::var_os("LOCALAPPDATA"),
    ]
    .into_iter()
    .flatten()
    {
        let base = PathBuf::from(base);
        candidates.push(base.join("MPV Player").join("mpv.exe"));
        candidates.push(base.join("mpv").join("mpv.exe"));
        candidates.push(base.join("Programs").join("mpv").join("mpv.exe"));
    }
    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            candidates.push(dir.join("mpv.exe"));
        }
    }
    candidates.into_iter().find(|p| p.is_file())
}

// ---------------------------------------------------------------- IPC

struct Ipc {
    tx: mpsc::SyncSender<Value>,
    reader: Mutex<Option<BufReader<std::fs::File>>>,
    broken: Arc<AtomicBool>,
    dropped: AtomicU32,
}

impl Ipc {
    fn start(file: std::fs::File) -> Result<Arc<Ipc>, String> {
        let mut writer = file
            .try_clone()
            .map_err(|e| format!("mpv IPC clone failed: {e}"))?;
        // Bounded queue: a stalled mpv can never make the UI thread queue unbounded work.
        let (tx, rx) = mpsc::sync_channel::<Value>(64);
        let broken = Arc::new(AtomicBool::new(false));
        let broken_writer = broken.clone();
        std::thread::spawn(move || {
            for command in rx {
                let mut line = command.to_string();
                line.push('\n');
                if let Err(e) = writer
                    .write_all(line.as_bytes())
                    .and_then(|_| writer.flush())
                {
                    broken_writer.store(true, Ordering::SeqCst);
                    diag::error(format_args!("mpv IPC write failed: {e}"));
                    break;
                }
            }
        });
        Ok(Arc::new(Ipc {
            tx,
            reader: Mutex::new(Some(BufReader::new(file))),
            broken,
            dropped: AtomicU32::new(0),
        }))
    }

    fn is_broken(&self) -> bool {
        self.broken.load(Ordering::SeqCst)
    }

    fn reader_loop(
        &self,
        duration: Arc<AtomicU64>,
        position: Arc<AtomicU64>,
        paused: Arc<AtomicBool>,
        eof: Arc<AtomicBool>,
        loaded: Arc<AtomicBool>,
        shutting_down: Arc<AtomicBool>,
    ) {
        let Some(mut lines) = self.reader.lock().unwrap_or_else(|e| e.into_inner()).take() else {
            return;
        };
        let broken = self.broken.clone();
        std::thread::spawn(move || {
            let mut line = String::new();
            loop {
                line.clear();
                match lines.read_line(&mut line) {
                    Ok(0) | Err(_) => {
                        if !shutting_down.load(Ordering::SeqCst) {
                            broken.store(true, Ordering::SeqCst);
                        }
                        break;
                    }
                    Ok(_) => {}
                }
                let Ok(msg) = serde_json::from_str::<Value>(line.trim()) else {
                    continue;
                };
                let event = msg.get("event").and_then(Value::as_str).unwrap_or("");
                match event {
                    "property-change" => {
                        let name = msg.get("name").and_then(Value::as_str).unwrap_or("");
                        let data = msg.get("data").unwrap_or(&Value::Null);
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

    /// Fire-and-forget: a dedicated writer thread owns the pipe, so a stalled mpv
    /// can never block the UI thread on volume/seek/pause changes.
    fn send(&self, command: Value) {
        if self.is_broken() {
            return;
        }
        // mpv IPC requires an envelope object, not a bare command array.
        let request = json!({ "command": command });
        match self.tx.try_send(request) {
            Ok(()) => self.dropped.store(0, Ordering::SeqCst),
            Err(TrySendError::Full(_)) => {
                // Drop this state update instead of growing the queue. If the
                // writer stays stalled, declare the backend dead so the UI can
                // show an error and offer Retry.
                if self.dropped.fetch_add(1, Ordering::SeqCst) >= 7 {
                    self.broken.store(true, Ordering::SeqCst);
                    diag::error("mpv IPC queue stalled; backend marked unavailable");
                }
            }
            Err(TrySendError::Disconnected(_)) => {
                self.broken.store(true, Ordering::SeqCst);
            }
        }
    }
}

fn connect_pipe(path: &str, child: &mut Child) -> Option<std::fs::File> {
    let deadline = Instant::now() + Duration::from_millis(900);
    while Instant::now() < deadline {
        if let Ok(f) = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)
        {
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

fn rand_id() -> u64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
}
