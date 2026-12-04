//! Magnet session: resolve metadata, require an explicit file choice, then
//! copy rqbit's local stream into a growing file that `nova-media` demuxes.

use crate::backend::{TorrentBackend, TorrentFile};
use crate::error::MagnetError;
use crate::source::open_media_source;
use crate::MagnetLink;
use nova_media_playback::MediaSource;
use nova_source::{ByteSource, GrowingConfig, GrowingFileSource, SourceError, MAX_READ};
use std::fs::{self, File, OpenOptions};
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
    worker: Mutex<Option<JoinHandle<()>>>,
}

impl Download {
    fn start(
        stream: Box<dyn ByteSource>,
        path: PathBuf,
        expected: u64,
        chunk: usize,
        phase: Arc<Mutex<MagnetPhase>>,
    ) -> Arc<Self> {
        let stream: Arc<dyn ByteSource> = Arc::from(stream);
        let written = Arc::new(AtomicU64::new(0));
        let cancel = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let worker = {
            let (stream, path, written, cancel, error) = (
                Arc::clone(&stream),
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
                    set_phase(&phase, MagnetPhase::Failed(reason));
                } else {
                    set_phase(&phase, MagnetPhase::Ready);
                }
            })
        };
        Arc::new(Self {
            written,
            cancel,
            error,
            stream,
            worker: Mutex::new(Some(worker)),
        })
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
        self.stream.cancel();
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
    let mut file = match OpenOptions::new().create(true).append(true).open(path) {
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

struct DownloadDir {
    path: PathBuf,
}

impl DownloadDir {
    fn new() -> Result<Arc<Self>, MagnetError> {
        use std::sync::atomic::AtomicU64;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let id = COUNTER.fetch_add(1, Ordering::SeqCst);
        let path = std::env::temp_dir().join(format!("nova-magnet-{}-{id}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Arc::new(Self { path }))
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

        let path = self.dir.path.join(format!("file-{index}.bin"));
        File::create(&path)?;
        let growing = Arc::new(GrowingFileSource::open(&path, self.config.growing.clone())?);
        growing.finalize_at(file.size)?;
        let stream = self.backend.open_stream(&meta, file)?;
        let download = Download::start(
            stream,
            path,
            file.size,
            self.config.chunk_bytes,
            Arc::clone(&self.phase),
        );
        self.total.store(file.size, Ordering::SeqCst);
        self.download = Some(Arc::clone(&download));
        set_phase(&self.phase, MagnetPhase::Streaming);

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
