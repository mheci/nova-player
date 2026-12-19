//! Magnet session: resolve metadata, require an explicit file choice, then
//! copy rqbit's local stream into a growing file that `nova-media` demuxes.

use crate::backend::{TorrentBackend, TorrentFile};
use crate::error::MagnetError;
use crate::source::open_media_source;
use crate::MagnetLink;
use nova_media_playback::MediaSource;
use nova_source::{ByteSource, GrowingConfig, GrowingFileSource, SourceError, MAX_READ};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

const DEFAULT_CHUNK: usize = 64 * 1024;

/// Limits for a session's growing file and downloader.
#[derive(Clone, Debug)]
pub struct MagnetConfig {
    pub growing: GrowingConfig,
    pub chunk_bytes: usize,
}

impl Default for MagnetConfig {
    fn default() -> Self {
        Self {
            growing: GrowingConfig::default(),
            chunk_bytes: DEFAULT_CHUNK,
        }
    }
}

/// Where the session is in the resolve → select → stream flow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MagnetPhase {
    Resolving,
    Selecting,
    Streaming,
    Ready,
    Failed(&'static str),
    Cancelled,
}

/// Snapshot of one session. Contains no magnet, tracker, path, or URL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MagnetStatus {
    pub phase: MagnetPhase,
    pub downloaded: u64,
    pub total: u64,
}

struct Download {
    written: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    error: Arc<Mutex<Option<&'static str>>>,
    stream: Arc<dyn ByteSource>,
    growing: Arc<GrowingFileSource>,
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Download {
    #[allow(clippy::too_many_arguments)]
    fn start(
        stream: Box<dyn ByteSource>,
        growing: Arc<GrowingFileSource>,
        path: PathBuf,
        expected: u64,
        chunk: usize,
        phase: Arc<Mutex<MagnetPhase>>,
        active_gen: Arc<AtomicU64>,
        generation: u64,
    ) -> Arc<Self> {
        let stream: Arc<dyn ByteSource> = Arc::from(stream);
        let written = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let worker = {
            let (stream, growing, path, written, cancel, error) = (
                Arc::clone(&stream),
                Arc::clone(&growing),
                path,
                Arc::clone(&written),
                Arc::clone(&cancel),
                Arc::clone(&error),
            );
            thread::spawn(move || {
                let failure = copy_stream(&*stream, &path, expected, chunk, &written, &cancel);
                if let Some(reason) = failure {
                    cancel.store(true, Ordering::SeqCst);
                    if let Ok(mut slot) = error.lock() {
                        *slot = Some(reason);
                    }
                    stream.cancel();
                    growing.cancel();
                    let next_phase = if reason == "cancelled" {
                        MagnetPhase::Cancelled
                    } else {
                        MagnetPhase::Failed(reason)
                    };
                    set_phase_if_gen(&phase, &active_gen, generation, next_phase);
                } else {
                    set_phase_if_gen(&phase, &active_gen, generation, MagnetPhase::Ready);
                }
            })
        };
        Arc::new(Self {
            written,
            cancel,
            error,
            stream,
            growing,
            worker: Mutex::new(Some(worker)),
        })
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.stream.cancel();
        self.growing.cancel();
        if let Ok(mut worker) = self.worker.lock() {
            if let Some(handle) = worker.take() {
                let _ = handle.join();
            }
        }
    }
}

impl Drop for Download {
    fn drop(&mut self) {
        self.cancel();
    }
}

fn copy_stream(
    stream: &dyn ByteSource,
    path: &Path,
    expected: u64,
    chunk: usize,
    written: &AtomicU64,
    cancel: &AtomicBool,
) -> Option<&'static str> {
    let mut file = match OpenOptions::new().append(true).open(path) {
        Ok(file) => file,
        Err(_) => return Some("local file open failed"),
    };
    let mut buffer = vec![0u8; chunk.clamp(1, MAX_READ)];
    let mut offset = 0u64;
    while offset < expected {
        if cancel.load(Ordering::SeqCst) {
            return Some("cancelled");
        }
        let wanted = (expected - offset).min(buffer.len() as u64) as usize;
        match stream.read_at(offset, &mut buffer[..wanted]) {
            Ok(0) => return Some("stream ended early"),
            Ok(read) => {
                if file.write_all(&buffer[..read]).is_err() {
                    return Some("local file write failed");
                }
                offset += read as u64;
                written.store(offset, Ordering::SeqCst);
            }
            Err(SourceError::Cancelled) => return Some("cancelled"),
            Err(_) => return Some("stream failed"),
        }
    }
    if file.flush().is_err() {
        return Some("local file write failed");
    }
    None
}

fn set_phase(phase: &Mutex<MagnetPhase>, value: MagnetPhase) {
    if let Ok(mut slot) = phase.lock() {
        *slot = value;
    }
}

fn set_phase_if_gen(
    phase: &Mutex<MagnetPhase>,
    active_gen: &AtomicU64,
    generation: u64,
    value: MagnetPhase,
) {
    if let Ok(mut slot) = phase.lock() {
        if active_gen.load(Ordering::SeqCst) == generation {
            *slot = value;
        }
    }
}

struct DownloadDir {
    path: PathBuf,
}

impl DownloadDir {
    fn new() -> Result<Arc<Self>, MagnetError> {
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let base = std::env::temp_dir();
        let pid = std::process::id();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        for _ in 0..64 {
            let id = COUNTER.fetch_add(1, Ordering::SeqCst);
            let path = base.join(format!("nova-magnet-{pid}-{nanos:x}-{id}"));
            match fs::create_dir(&path) {
                Ok(()) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
                    }
                    return Ok(Arc::new(Self { path }));
                }
                Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(err.into()),
            }
        }
        Err(MagnetError::Backend("temp directory creation exhausted"))
    }
}

impl Drop for DownloadDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

/// One magnet from resolution through playback. Resolve first, then the caller
/// picks a file with `select` — nothing is auto-picked.
pub struct MagnetSession<B: TorrentBackend> {
    magnet: MagnetLink,
    backend: B,
    config: MagnetConfig,
    dir: Arc<DownloadDir>,
    meta: Option<crate::backend::TorrentMeta>,
    phase: Arc<Mutex<MagnetPhase>>,
    total: Arc<AtomicU64>,
    selection_gen: Arc<AtomicU64>,
    download: Option<Arc<Download>>,
}

impl<B: TorrentBackend> MagnetSession<B> {
    pub fn new(magnet: MagnetLink, backend: B, config: MagnetConfig) -> Result<Self, MagnetError> {
        Ok(Self {
            magnet,
            backend,
            config,
            dir: DownloadDir::new()?,
            meta: None,
            phase: Arc::new(Mutex::new(MagnetPhase::Resolving)),
            total: Arc::new(AtomicU64::new(0)),
            selection_gen: Arc::new(AtomicU64::new(0)),
            download: None,
        })
    }

    /// Block until rqbit has metadata. Safe to call on a worker thread.
    pub fn resolve(&mut self) -> Result<&crate::backend::TorrentMeta, MagnetError> {
        match self.backend.resolve(&self.magnet) {
            Ok(meta) => {
                self.meta = Some(meta);
                set_phase(&self.phase, MagnetPhase::Selecting);
                Ok(self.meta.as_ref().expect("metadata just set"))
            }
            Err(error) => {
                set_phase(&self.phase, MagnetPhase::Failed(error.category()));
                Err(error)
            }
        }
    }

    /// Resolved metadata, after `resolve` succeeds.
    pub fn metadata(&self) -> Option<&crate::backend::TorrentMeta> {
        self.meta.as_ref()
    }

    /// Choose a file (explicit by design), start its download and open a
    /// demuxer that waits for bytes as they arrive.
    pub fn select(&mut self, index: usize) -> Result<MagnetPlayback, MagnetError> {
        let meta = self.meta.clone().ok_or(MagnetError::NotResolved)?;
        let file = meta
            .files
            .iter()
            .find(|file| file.index == index)
            .ok_or(MagnetError::NoSuchFile)?;
        if file.size == 0 {
            return Err(MagnetError::Backend("empty torrent file"));
        }

        // Stop any earlier download on this session before starting a new one.
        let generation = self.selection_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Some(previous) = self.download.take() {
            previous.cancel();
        }

        let path = self.dir.path.join(format!("file-{index}-{generation}.bin"));
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)?;
        let growing = Arc::new(GrowingFileSource::open(&path, self.config.growing.clone())?);
        growing.finalize_at(file.size)?;
        let stream = match self.backend.open_stream(&meta, file) {
            Ok(stream) => stream,
            Err(error) => {
                set_phase(&self.phase, MagnetPhase::Failed(error.category()));
                return Err(error);
            }
        };

        // Set `Streaming` before spawning the download worker so a fast transfer
        // that finishes immediately cannot have `Ready` overwritten by `Streaming`.
        self.total.store(file.size, Ordering::SeqCst);
        set_phase(&self.phase, MagnetPhase::Streaming);

        let download = Download::start(
            stream,
            Arc::clone(&growing),
            path,
            file.size,
            self.config.chunk_bytes,
            Arc::clone(&self.phase),
            Arc::clone(&self.selection_gen),
            generation,
        );
        self.download = Some(Arc::clone(&download));

        let extension = extension_of(file);
        let media = match open_media_source(growing.clone(), Some(file.size), extension) {
            Ok(media) => media,
            Err(error) => {
                download.cancel();
                set_phase(&self.phase, MagnetPhase::Failed("container open failed"));
                return Err(error.into());
            }
        };
        let playback = match MediaSource::from_media(media) {
            Ok(playback) => playback,
            Err(error) => {
                download.cancel();
                set_phase(&self.phase, MagnetPhase::Failed("playback open failed"));
                return Err(error.into());
            }
        };
        Ok(MagnetPlayback {
            media: playback,
            download,
            _source: growing,
            _dir: Arc::clone(&self.dir),
        })
    }

    /// Current phase and byte counters, safe to poll for UI progress.
    pub fn status(&self) -> MagnetStatus {
        MagnetStatus {
            phase: *self
                .phase
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
            downloaded: self
                .download
                .as_ref()
                .map_or(0, |download| download.written.load(Ordering::SeqCst)),
            total: self.total.load(Ordering::SeqCst),
        }
    }

    /// Stop a download without dropping the session.
    pub fn cancel(&self) {
        if let Some(download) = &self.download {
            download.cancel();
            set_phase(&self.phase, MagnetPhase::Cancelled);
        }
    }
}

/// Playback handles over a still-downloading file. Keep this alive to keep the
/// download running; the main player state remains authoritative.
pub struct MagnetPlayback {
    media: MediaSource,
    download: Arc<Download>,
    _source: Arc<dyn ByteSource>,
    _dir: Arc<DownloadDir>,
}

impl MagnetPlayback {
    /// The shared `nova-media-playback` source (audio/video handles, stats).
    pub fn media(&self) -> &MediaSource {
        &self.media
    }

    /// Seek through the same demuxer the playback handles use.
    pub fn seek(&self, position_seconds: f64) {
        self.media.seek(position_seconds);
    }

    pub fn downloaded_bytes(&self) -> u64 {
        self.download.written.load(Ordering::SeqCst)
    }

    /// Static failure category; never a URL or path.
    pub fn download_error(&self) -> Option<&'static str> {
        let error = self
            .download
            .error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *error
    }
}

fn extension_of(file: &TorrentFile) -> Option<String> {
    Path::new(&file.name)
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_owned)
}
