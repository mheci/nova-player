//! UI-free video thumbnail extraction into the artwork cache.
//!
//! Requests are deduplicated by a deterministic key (path, mtime, timestamp,
//! size/format bucket), queued through a bounded worker pool, and published by
//! atomic rename. Local files are decoded in-process through `nova-media` and
//! encoded with `image`; FFmpeg remains only as the remote/unsupported fallback,
//! resolved with `NOVA_FFMPEG`, sidecar/vendor tools, then `PATH`, and never run
//! through a shell.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::artwork::ArtworkCache;
use crate::probe::{classify_source, is_http_url, SourceProtocol};
use image::imageops::FilterType;
use image::{DynamicImage, ImageBuffer, ImageFormat, Rgba};
use nova_app_engine::VideoFrame as DecodedFrame;

const DEFAULT_MAX_DIMENSION: u32 = 320;
const DEFAULT_MAX_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_QUEUE_CAPACITY: usize = 4;
const DEFAULT_WORKERS: usize = 2;
const MAX_STDERR_BYTES: usize = 8 * 1024;
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const DROP_SHUTDOWN_TIMEOUT: Duration = Duration::from_millis(50);

/// Output container for a cached thumbnail.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ThumbnailFormat {
    Png,
    Jpeg,
}

impl ThumbnailFormat {
    pub fn extension(self) -> &'static str {
        match self {
            Self::Png => "png",
            Self::Jpeg => "jpg",
        }
    }

    fn magic(self) -> &'static [u8] {
        match self {
            Self::Png => &[0x89, b'P', b'N', b'G', b'\r', b'\n', 0x1a, b'\n'],
            Self::Jpeg => &[0xff, b'\xd8', b'\xff'],
        }
    }
}

/// Bounds applied to one extracted frame and to its extraction process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ThumbnailOptions {
    pub format: ThumbnailFormat,
    /// Both sides of the scale box; aspect ratio is preserved.
    pub max_dimension: u32,
    pub max_bytes: u64,
    pub timeout: Duration,
}

impl Default for ThumbnailOptions {
    fn default() -> Self {
        Self {
            format: ThumbnailFormat::Png,
            max_dimension: DEFAULT_MAX_DIMENSION,
            max_bytes: DEFAULT_MAX_BYTES,
            timeout: DEFAULT_TIMEOUT,
        }
    }
}

/// Stable cache identity. Fields are length-prefixed so different combinations
/// cannot collide by concatenation; the hash itself is stable across processes.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ThumbnailKey(String);

impl ThumbnailKey {
    pub fn new(
        path: &Path,
        modified: SystemTime,
        timestamp: f64,
        options: &ThumbnailOptions,
    ) -> Self {
        let mut hash = 0x6c62272e07bb014262b821756295c58du128;
        add_field(&mut hash, b"nova-video-thumbnail-v1");
        add_field(&mut hash, path.as_os_str().as_encoded_bytes());
        let modified = modified
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        add_field(&mut hash, &modified.to_le_bytes());
        // Centiseconds keep trivial float jitter from producing a new key.
        let timestamp = if timestamp.is_finite() && timestamp > 0.0 {
            (timestamp * 100.0).round() as i64
        } else {
            0
        };
        add_field(&mut hash, &timestamp.to_le_bytes());
        add_field(&mut hash, &options.max_dimension.to_le_bytes());
        add_field(&mut hash, options.format.extension().as_bytes());
        Self(format!("{hash:032x}"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn cache_path(&self, root: &Path, format: ThumbnailFormat) -> PathBuf {
        root.join(format!("{}.{}", self.0, format.extension()))
    }
}

fn add_field(hash: &mut u128, part: &[u8]) {
    for byte in (part.len() as u64).to_le_bytes() {
        *hash ^= u128::from(byte);
        *hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
    }
    for byte in part {
        *hash ^= u128::from(*byte);
        *hash = hash.wrapping_mul(0x0000000001000000000000000000013b);
    }
}

/// Failure categories safe to show to users; diagnostics never include raw
/// ffmpeg stderr, media URLs, or user-provided paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThumbnailErrorKind {
    Dependency,
    Unsupported,
    Timeout,
    Decode,
    Io,
    Busy,
    Cancelled,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThumbnailError {
    pub kind: ThumbnailErrorKind,
    pub message: String,
}

impl ThumbnailError {
    fn new(kind: ThumbnailErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    fn dependency() -> Self {
        Self::new(
            ThumbnailErrorKind::Dependency,
            "FFmpeg was not found; install it, set NOVA_FFMPEG, or place ffmpeg.exe beside Nova for remote media",
        )
    }

    fn unsupported(message: &'static str) -> Self {
        Self::new(ThumbnailErrorKind::Unsupported, message)
    }

    fn timeout(timeout: Duration) -> Self {
        Self::new(
            ThumbnailErrorKind::Timeout,
            format!(
                "thumbnail extraction timed out after {:.1}s",
                timeout.as_secs_f64()
            ),
        )
    }

    fn decode(message: &'static str) -> Self {
        Self::new(ThumbnailErrorKind::Decode, message)
    }

    fn io(message: &'static str) -> Self {
        Self::new(ThumbnailErrorKind::Io, message)
    }

    fn busy() -> Self {
        Self::new(
            ThumbnailErrorKind::Busy,
            "the thumbnail queue is full; retry shortly",
        )
    }

    fn cancelled() -> Self {
        Self::new(
            ThumbnailErrorKind::Cancelled,
            "thumbnail request was cancelled",
        )
    }
}

impl fmt::Display for ThumbnailError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.message)
    }
}

impl std::error::Error for ThumbnailError {}

/// A requested extraction. `timestamp: None` means 10% of the probed duration,
/// or 5 seconds when no duration is available.
#[derive(Debug, Clone)]
pub struct ThumbnailRequest {
    path: PathBuf,
    timestamp: Option<f64>,
    options: Option<ThumbnailOptions>,
}

impl ThumbnailRequest {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            timestamp: None,
            options: None,
        }
    }

    pub fn at(path: impl Into<PathBuf>, timestamp: f64) -> Self {
        Self {
            path: path.into(),
            timestamp: Some(timestamp),
            options: None,
        }
    }

    pub fn with_options(mut self, options: ThumbnailOptions) -> Self {
        self.options = Some(options);
        self
    }
}

/// One extraction. A local job carries an in-process frame and needs no
/// process; a remote job carries the ffmpeg command. Paths are passed as OS
/// strings and arguments are separate, so no shell interpolation is possible.
#[derive(Debug, Clone)]
pub struct ExtractionCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub output: PathBuf,
    pub timeout: Duration,
    pub frame: Option<DecodedFrame>,
    pub format: ThumbnailFormat,
    pub max_dimension: u32,
}

/// Injectable process boundary. Test runners can write a fixture image to
/// `command.output` or return a failure without needing ffmpeg installed.
pub trait CommandRunner: Send + Sync {
    fn run(&self, command: &ExtractionCommand) -> Result<(), ThumbnailError>;
}

/// Injectable in-process frame source for local files. Tests can supply a
/// synthetic frame instead of a real video file.
pub trait FrameExtractor: Send + Sync {
    fn extract(
        &self,
        path: &Path,
        timestamp: f64,
        timeout: Duration,
    ) -> Result<DecodedFrame, ThumbnailError>;
}

/// Decode a local frame through `nova-app-engine`; no tool process is used.
pub struct SystemFrameExtractor;

impl FrameExtractor for SystemFrameExtractor {
    fn extract(
        &self,
        path: &Path,
        timestamp: f64,
        timeout: Duration,
    ) -> Result<DecodedFrame, ThumbnailError> {
        let path = path.to_path_buf();
        let (sender, receiver) = sync_channel(1);
        thread::Builder::new()
            .name("nova-thumb-decode".into())
            .spawn(move || {
                let _ = sender.send(
                    nova_app_engine::extract_frame(&path, timestamp)
                        .map_err(|_| ThumbnailError::decode("unsupported local container")),
                );
            })
            .map_err(|_| ThumbnailError::io("could not start local thumbnail decoding"))?;
        receiver
            .recv_timeout(timeout)
            .map_err(|_| ThumbnailError::timeout(timeout))?
    }
}

/// Locate the FFmpeg fallback for non-local sources using `NOVA_FFMPEG`, a
/// sidecar/vendor copy, then `PATH`.
pub fn resolve_ffmpeg() -> Result<PathBuf, ThumbnailError> {
    let name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };
    if let Some(override_path) = std::env::var_os("NOVA_FFMPEG") {
        let path = PathBuf::from(override_path);
        if path.is_file() {
            return Ok(path);
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            for candidate in [dir.join(name), dir.join("tools").join(name)] {
                if candidate.is_file() {
                    return Ok(candidate);
                }
            }
        }
    }
    let sidecar = ffmpeg_sidecar::paths::ffmpeg_path();
    if sidecar != Path::new("ffmpeg") && sidecar.is_file() {
        return Ok(sidecar);
    }
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Ok(candidate);
            }
        }
    }
    // Defer the final miss to spawn, which classifies it as a dependency error.
    Ok(PathBuf::from("ffmpeg"))
}

fn spawn_error(error: io::Error) -> ThumbnailError {
    let missing = error.kind() == io::ErrorKind::NotFound
        || error.raw_os_error() == Some(193)
        || error
            .to_string()
            .to_ascii_lowercase()
            .contains("not executable");
    if missing {
        ThumbnailError::dependency()
    } else {
        ThumbnailError::io("ffmpeg could not be started; check its permissions")
    }
}

fn classify_ffmpeg_failure(stderr: &[u8]) -> ThumbnailErrorKind {
    let detail = String::from_utf8_lossy(stderr).to_ascii_lowercase();
    if detail.contains("unknown decoder")
        || detail.contains("unsupported codec")
        || detail.contains("invalid data")
        || detail.contains("no video stream")
        || detail.contains("stream not found")
    {
        ThumbnailErrorKind::Unsupported
    } else {
        ThumbnailErrorKind::Decode
    }
}

/// Runs ffmpeg with a bounded lifetime and kills the child on timeout.
pub struct SystemCommandRunner;

impl CommandRunner for SystemCommandRunner {
    fn run(&self, command: &ExtractionCommand) -> Result<(), ThumbnailError> {
        if let Some(frame) = &command.frame {
            return write_frame(
                frame,
                command.format,
                command.max_dimension,
                &command.output,
            );
        }
        let mut process = Command::new(&command.program);
        process
            .args(&command.args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            process.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = process.spawn().map_err(spawn_error)?;
        let stderr = child.stderr.take();
        let diagnostics = thread::Builder::new()
            .name("nova-thumb-stderr".into())
            .spawn(move || read_diagnostics(stderr))
            .map_err(|_| ThumbnailError::io("could not monitor ffmpeg diagnostics"))?;

        let deadline = Instant::now() + command.timeout;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(10)),
                Ok(None) => {
                    terminate(child);
                    let _ = diagnostics.join();
                    return Err(ThumbnailError::timeout(command.timeout));
                }
                Err(_) => {
                    terminate(child);
                    let _ = diagnostics.join();
                    return Err(ThumbnailError::io("could not wait for ffmpeg"));
                }
            }
        };
        let stderr = diagnostics.join().unwrap_or_default();
        if status.success() {
            return Ok(());
        }
        let kind = classify_ffmpeg_failure(&stderr);
        let message = if kind == ThumbnailErrorKind::Unsupported {
            format!("ffmpeg could not read this media file as video (exit status {status})")
        } else {
            format!("ffmpeg could not decode a thumbnail frame (exit status {status})")
        };
        Err(ThumbnailError::new(kind, message))
    }
}

fn read_diagnostics(stderr: Option<std::process::ChildStderr>) -> Vec<u8> {
    let Some(mut stderr) = stderr else {
        return Vec::new();
    };
    let mut output = Vec::new();
    let mut chunk = [0u8; 4096];
    while output.len() < MAX_STDERR_BYTES {
        match stderr.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(count) => {
                output.extend_from_slice(&chunk[..count.min(MAX_STDERR_BYTES - output.len())])
            }
        }
    }
    output
}

/// Encode one locally decoded BGRA frame into the cached thumbnail file.
fn write_frame(
    frame: &DecodedFrame,
    format: ThumbnailFormat,
    max_dimension: u32,
    output: &Path,
) -> Result<(), ThumbnailError> {
    // The engine delivers tightly packed BGRA; `image` expects RGBA.
    let mut rgba = Vec::with_capacity(frame.bgra.len());
    for pixel in frame.bgra.as_chunks::<4>().0 {
        rgba.extend_from_slice(&[pixel[2], pixel[1], pixel[0], pixel[3]]);
    }
    let buffer = ImageBuffer::<Rgba<u8>, Vec<u8>>::from_raw(frame.width, frame.height, rgba)
        .ok_or_else(|| ThumbnailError::decode("decoded frame has an unexpected size"))?;
    let mut image = DynamicImage::ImageRgba8(buffer);
    if max_dimension > 0 && (image.width() > max_dimension || image.height() > max_dimension) {
        let scale = max_dimension as f32 / image.width().max(image.height()) as f32;
        let width = (image.width() as f32 * scale).round().max(1.0) as u32;
        let height = (image.height() as f32 * scale).round().max(1.0) as u32;
        image = image.resize(width, height, FilterType::Triangle);
    }
    let format = match format {
        ThumbnailFormat::Png => ImageFormat::Png,
        ThumbnailFormat::Jpeg => ImageFormat::Jpeg,
    };
    let mut file =
        File::create(output).map_err(|_| ThumbnailError::io("could not write the thumbnail"))?;
    image
        .write_to(&mut file, format)
        .map_err(|_| ThumbnailError::decode("could not encode the thumbnail frame"))?;
    Ok(())
}

fn terminate(mut child: Child) {
    let _ = child.kill();
    let deadline = Instant::now() + Duration::from_secs(1);
    loop {
        match child.try_wait() {
            Ok(Some(_)) => return,
            Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(5)),
            Ok(None) => {
                let _ = thread::Builder::new()
                    .name("nova-thumb-reaper".into())
                    .spawn(move || {
                        let _ = child.kill();
                        let _ = child.wait();
                    });
                return;
            }
            Err(_) => return,
        }
    }
}

struct JobInner {
    result: Option<Result<PathBuf, ThumbnailError>>,
    waiters: Vec<SyncSender<Result<PathBuf, ThumbnailError>>>,
}

struct JobState {
    key: ThumbnailKey,
    cancelled: AtomicBool,
    inner: Mutex<JobInner>,
}

impl JobState {
    fn new(key: ThumbnailKey) -> Self {
        Self {
            key,
            cancelled: AtomicBool::new(false),
            inner: Mutex::new(JobInner {
                result: None,
                waiters: Vec::new(),
            }),
        }
    }

    fn complete(&self, result: Result<PathBuf, ThumbnailError>) {
        let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
        if inner.result.is_some() {
            return;
        }
        for waiter in inner.waiters.drain(..) {
            let _ = waiter.send(result.clone());
        }
        inner.result = Some(result);
    }

    fn wait(&self) -> Result<PathBuf, ThumbnailError> {
        let (sender, receiver) = sync_channel(1);
        {
            let mut inner = self.inner.lock().unwrap_or_else(|error| error.into_inner());
            if let Some(result) = &inner.result {
                return result.clone();
            }
            inner.waiters.push(sender);
        }
        receiver
            .recv()
            .unwrap_or_else(|_| Err(ThumbnailError::cancelled()))
    }
}

/// Handle for one thumbnail request. Dropping it does not cancel extraction;
/// call [`Ticket::cancel`] explicitly.
pub struct Ticket {
    state: Option<Arc<JobState>>,
    ready: Option<Result<PathBuf, ThumbnailError>>,
}

impl fmt::Debug for Ticket {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Ticket")
            .field("ready", &self.is_ready())
            .finish()
    }
}

impl Ticket {
    fn pending(state: Arc<JobState>) -> Self {
        Self {
            state: Some(state),
            ready: None,
        }
    }

    fn ready(result: Result<PathBuf, ThumbnailError>) -> Self {
        Self {
            state: None,
            ready: Some(result),
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.is_some()
    }

    pub fn cancel(&self) {
        if let Some(state) = &self.state {
            state.cancelled.store(true, Ordering::Release);
        }
    }

    pub fn wait(&self) -> Result<PathBuf, ThumbnailError> {
        match (&self.ready, &self.state) {
            (Some(result), _) => result.clone(),
            (None, Some(state)) => state.wait(),
            (None, None) => Err(ThumbnailError::cancelled()),
        }
    }
}

struct Job {
    state: Arc<JobState>,
    source: PathBuf,
    timestamp: f64,
    options: ThumbnailOptions,
}

struct Shared {
    root: PathBuf,
    extractor: Arc<dyn FrameExtractor>,
    runner: Arc<dyn CommandRunner>,
    receiver: Mutex<Receiver<Job>>,
    inflight: Mutex<HashMap<ThumbnailKey, Arc<JobState>>>,
    shutdown: AtomicBool,
}

/// Bounded worker pool producing cached video thumbnails. Dropping it requests
/// shutdown, waits briefly, then detaches; a detached worker stops after its
/// current extraction and exits on its own.
pub struct ThumbnailService {
    root: PathBuf,
    options: ThumbnailOptions,
    jobs: Option<SyncSender<Job>>,
    shared: Arc<Shared>,
    workers: Vec<JoinHandle<()>>,
    live: Arc<AtomicUsize>,
}

/// Decrements the live count even when a worker panics, so waiters never hang.
struct WorkerDone(Arc<AtomicUsize>);

impl Drop for WorkerDone {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

fn wait_for_workers(live: &AtomicUsize, timeout: Duration) -> bool {
    let deadline = Instant::now()
        .checked_add(timeout)
        .unwrap_or_else(Instant::now);
    while live.load(Ordering::Acquire) != 0 {
        if Instant::now() >= deadline {
            return false;
        }
        thread::sleep(Duration::from_millis(2));
    }
    true
}

impl ThumbnailService {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self::with_workers(
            root,
            Arc::new(SystemFrameExtractor),
            Arc::new(SystemCommandRunner),
            DEFAULT_WORKERS,
        )
    }

    pub fn with_runner(root: impl Into<PathBuf>, runner: Arc<dyn CommandRunner>) -> Self {
        Self::with_workers(
            root,
            Arc::new(SystemFrameExtractor),
            runner,
            DEFAULT_WORKERS,
        )
    }

    /// Worker count is clamped to at least one so queued jobs always drain.
    pub fn with_workers(
        root: impl Into<PathBuf>,
        extractor: Arc<dyn FrameExtractor>,
        runner: Arc<dyn CommandRunner>,
        workers: usize,
    ) -> Self {
        let root = root.into();
        let (sender, receiver) = sync_channel(DEFAULT_QUEUE_CAPACITY);
        let shared = Arc::new(Shared {
            root: root.clone(),
            extractor,
            runner,
            receiver: Mutex::new(receiver),
            inflight: Mutex::new(HashMap::new()),
            shutdown: AtomicBool::new(false),
        });
        let live = Arc::new(AtomicUsize::new(0));
        let workers = (0..workers.max(1))
            .filter_map(|index| {
                let shared = shared.clone();
                let live = live.clone();
                thread::Builder::new()
                    .name(format!("nova-thumb-{index}"))
                    .spawn(move || {
                        let _done = WorkerDone(live);
                        worker(shared);
                    })
                    .ok()
            })
            .collect::<Vec<_>>();
        live.store(workers.len(), Ordering::Release);
        Self {
            root,
            options: ThumbnailOptions::default(),
            jobs: Some(sender),
            shared,
            workers,
            live,
        }
    }

    pub fn with_options(mut self, options: ThumbnailOptions) -> Self {
        self.options = options;
        self
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn cache_path(&self, key: &ThumbnailKey) -> PathBuf {
        key.cache_path(&self.root, self.options.format)
    }

    /// Check the cache, then deduplicate against in-flight keys and enqueue.
    pub fn request(&self, request: ThumbnailRequest) -> Result<Ticket, ThumbnailError> {
        let (source, modified, timestamp, options) = self.prepare(request)?;
        let key = ThumbnailKey::new(&source, modified, timestamp, &options);
        let target = key.cache_path(&self.root, options.format);
        if target.is_file() {
            return Ok(Ticket::ready(Ok(target)));
        }
        if self.shared.shutdown.load(Ordering::Acquire) {
            return Err(ThumbnailError::cancelled());
        }

        let mut inflight = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(state) = inflight.get(&key) {
            return Ok(Ticket::pending(state.clone()));
        }
        let state = Arc::new(JobState::new(key.clone()));
        let job = Job {
            state: state.clone(),
            source,
            timestamp,
            options,
        };
        let sender = self.jobs.as_ref().ok_or_else(ThumbnailError::cancelled)?;
        match sender.try_send(job) {
            Ok(()) => {
                inflight.insert(key, state.clone());
                Ok(Ticket::pending(state))
            }
            Err(TrySendError::Full(_)) => {
                state.complete(Err(ThumbnailError::busy()));
                Err(ThumbnailError::busy())
            }
            Err(TrySendError::Disconnected(_)) => Err(ThumbnailError::cancelled()),
        }
    }

    /// Cancel pending work and release the workers. Idempotent.
    pub fn shutdown(&self) {
        self.shared.shutdown.store(true, Ordering::Release);
        let mut inflight = self
            .shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        for state in inflight.values() {
            state.cancelled.store(true, Ordering::Release);
            state.complete(Err(ThumbnailError::cancelled()));
        }
        inflight.clear();
    }

    /// Request shutdown without waiting. Closing the job queue never blocks;
    /// detached workers finish their current extraction and exit on their own.
    pub fn shutdown_now(&mut self) {
        self.shutdown();
        self.jobs.take();
        // Dropping the handles detaches the threads instead of joining them.
        self.workers.clear();
    }

    /// Request shutdown and wait up to `timeout` for all workers to exit.
    /// Returns `true` when they exited in time; otherwise they stay detached.
    pub fn shutdown_timeout(&mut self, timeout: Duration) -> bool {
        self.shutdown();
        self.jobs.take();
        if !wait_for_workers(&self.live, timeout) {
            return false;
        }
        for worker in self.workers.drain(..) {
            let _ = worker.join();
        }
        true
    }

    fn prepare(
        &self,
        request: ThumbnailRequest,
    ) -> Result<(PathBuf, SystemTime, f64, ThumbnailOptions), ThumbnailError> {
        if is_http_url(&request.path) {
            return Err(ThumbnailError::unsupported(
                "only local media files can be thumbnailed",
            ));
        }
        let metadata = fs::metadata(&request.path)
            .map_err(|_| ThumbnailError::io("media file is unavailable"))?;
        if !metadata.is_file() {
            return Err(ThumbnailError::unsupported(
                "media path is not a regular file",
            ));
        }
        let source = canonical_source(&request.path);
        let modified = metadata.modified().unwrap_or(UNIX_EPOCH);
        let timestamp = resolve_timestamp(&source, request.timestamp);
        let options = request.options.unwrap_or(self.options);
        Ok((source, modified, timestamp, options))
    }
}

impl Default for ThumbnailService {
    fn default() -> Self {
        Self::new(ArtworkCache::default().root().to_path_buf())
    }
}

impl Drop for ThumbnailService {
    fn drop(&mut self) {
        // Bounded so a stalled extraction cannot stall the UI thread; workers
        // still running are detached and exit after their current extraction.
        self.shutdown_timeout(DROP_SHUTDOWN_TIMEOUT);
    }
}

/// Resolve a source the same way for cache keys and for extraction, so planned
/// keys name the files the service actually writes.
pub(crate) fn canonical_source(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| {
        if path.is_absolute() {
            path.to_owned()
        } else {
            std::env::current_dir().unwrap_or_default().join(path)
        }
    })
}

fn resolve_timestamp(path: &Path, requested: Option<f64>) -> f64 {
    if let Some(timestamp) = requested.filter(|value| value.is_finite() && *value >= 0.0) {
        return timestamp;
    }
    let duration = crate::probe::probe(path).duration;
    if duration.is_finite() && duration > 0.0 {
        (duration * 0.1).max(0.0)
    } else {
        5.0
    }
}

fn worker(shared: Arc<Shared>) {
    loop {
        let job = {
            let receiver = shared
                .receiver
                .lock()
                .unwrap_or_else(|error| error.into_inner());
            match receiver.recv() {
                Ok(job) => job,
                Err(_) => return,
            }
        };
        let result = if shared.shutdown.load(Ordering::Acquire)
            || job.state.cancelled.load(Ordering::Acquire)
        {
            Err(ThumbnailError::cancelled())
        } else {
            extract(&shared, &job)
        };
        job.state.complete(result);
        shared
            .inflight
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .remove(&job.state.key);
    }
}

fn extract(shared: &Shared, job: &Job) -> Result<PathBuf, ThumbnailError> {
    let target = job.state.key.cache_path(&shared.root, job.options.format);
    if target.is_file() {
        return Ok(target);
    }
    let (program, frame) = if classify_source(&job.source) == SourceProtocol::Local {
        match shared
            .extractor
            .extract(&job.source, job.timestamp, job.options.timeout)
        {
            Ok(frame) => (PathBuf::new(), Some(frame)),
            // Named gap: containers the Rust demuxer cannot parse use FFmpeg
            // when it is installed. Without it, fail with a clear error.
            Err(_error) if crate::probe::ffmpeg_available() => {
                crate::diag::warn("local thumbnail fell back to FFmpeg (unsupported container)");
                (resolve_ffmpeg()?, None)
            }
            Err(error) => {
                return Err(ThumbnailError::new(
                    error.kind,
                    format!(
                        "{}; install FFmpeg for the named unsupported-container fallback",
                        error.message
                    ),
                ));
            }
        }
    } else {
        (resolve_ffmpeg()?, None)
    };
    let temp = reserve_temp(&shared.root, &job.state.key, job.options.format)?;
    let result = (|| -> Result<PathBuf, ThumbnailError> {
        let args = ffmpeg_args(&job.source, job.timestamp, &job.options, &temp);
        shared.runner.run(&ExtractionCommand {
            program,
            args,
            output: temp.clone(),
            timeout: job.options.timeout,
            frame,
            format: job.options.format,
            max_dimension: job.options.max_dimension,
        })?;
        if shared.shutdown.load(Ordering::Acquire) {
            return Err(ThumbnailError::cancelled());
        }
        validate_output(&temp, job.options.format, job.options.max_bytes)?;
        fs::rename(&temp, &target)
            .map_err(|_| ThumbnailError::io("could not publish the thumbnail"))?;
        Ok(target)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&temp);
    }
    result
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

fn reserve_temp(
    root: &Path,
    key: &ThumbnailKey,
    format: ThumbnailFormat,
) -> Result<PathBuf, ThumbnailError> {
    fs::create_dir_all(root)
        .map_err(|_| ThumbnailError::io("could not create the thumbnail cache"))?;
    loop {
        let name = format!(
            ".nova-thumb-{}-{}-{}.{}",
            std::process::id(),
            NEXT_TEMP.fetch_add(1, Ordering::Relaxed),
            key.as_str(),
            format.extension()
        );
        let path = root.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(_) => return Ok(path),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(_) => {
                return Err(ThumbnailError::io(
                    "could not reserve a thumbnail temp file",
                ))
            }
        }
    }
}

fn ffmpeg_args(
    source: &Path,
    timestamp: f64,
    options: &ThumbnailOptions,
    output: &Path,
) -> Vec<OsString> {
    let mut args: Vec<OsString> = ["-hide_banner", "-nostdin", "-v", "error", "-y", "-ss"]
        .map(OsString::from)
        .to_vec();
    args.push(OsString::from(format!("{timestamp:.3}")));
    args.push("-i".into());
    args.push(source.as_os_str().to_os_string());
    args.extend(
        [
            "-map",
            "0:v:0",
            "-an",
            "-sn",
            "-dn",
            "-frames:v",
            "1",
            "-vf",
        ]
        .map(OsString::from),
    );
    args.push(OsString::from(format!(
        "scale={}:{}:force_original_aspect_ratio=decrease",
        options.max_dimension, options.max_dimension
    )));
    args.extend(["-update", "1"].map(OsString::from));
    args.push(output.as_os_str().to_os_string());
    args
}

fn validate_output(
    path: &Path,
    format: ThumbnailFormat,
    max_bytes: u64,
) -> Result<(), ThumbnailError> {
    let metadata = fs::metadata(path)
        .map_err(|_| ThumbnailError::decode("extraction did not write a thumbnail file"))?;
    if !metadata.is_file() || metadata.len() == 0 {
        return Err(ThumbnailError::decode(
            "extraction did not write a thumbnail file",
        ));
    }
    if metadata.len() > max_bytes {
        return Err(ThumbnailError::decode(
            "thumbnail exceeds the configured size cap",
        ));
    }
    let mut file = File::open(path)
        .map_err(|_| ThumbnailError::decode("extraction did not write a readable thumbnail"))?;
    let expected = format.magic();
    let mut magic = vec![0u8; expected.len()];
    file.read_exact(&mut magic)
        .map_err(|_| ThumbnailError::decode("extraction wrote an unrecognized thumbnail format"))?;
    if magic != expected {
        return Err(ThumbnailError::decode(
            "extraction wrote an unrecognized thumbnail format",
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::codecs::jpeg::JpegEncoder;
    use image::codecs::png::PngEncoder;
    use image::{ColorType, GenericImageView, ImageEncoder, ImageReader, RgbImage, RgbaImage};
    use std::sync::atomic::AtomicUsize;

    static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(label: &str) -> Self {
            let id = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
            let nanos = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "nova-thumbnail-test-{label}-{}-{id}-{nanos}",
                std::process::id()
            ));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn image_fixture(path: &Path) {
        let image = RgbaImage::from_pixel(64, 48, image::Rgba([10, 90, 170, 255]));
        let mut bytes = Vec::new();
        if path.extension().and_then(|ext| ext.to_str()) == Some("jpg") {
            let rgb = RgbImage::from_pixel(64, 48, image::Rgb([10, 90, 170]));
            JpegEncoder::new(&mut bytes)
                .write_image(rgb.as_raw(), 64, 48, ColorType::Rgb8.into())
                .unwrap();
        } else {
            PngEncoder::new(&mut bytes)
                .write_image(image.as_raw(), 64, 48, ColorType::Rgba8.into())
                .unwrap();
        }
        fs::write(path, bytes).unwrap();
    }

    #[derive(Clone, Copy)]
    enum Mode {
        Success,
        Timeout,
        Failure,
        Oversized,
        Garbage,
    }

    struct Gate {
        started: SyncSender<()>,
        release: Mutex<Receiver<()>>,
    }

    impl Gate {
        fn new() -> (Self, Receiver<()>, SyncSender<()>) {
            let (started, started_rx) = sync_channel(1);
            let (release, release_rx) = sync_channel(1);
            (
                Self {
                    started,
                    release: Mutex::new(release_rx),
                },
                started_rx,
                release,
            )
        }

        fn wait(&self) {
            let _ = self.started.send(());
            let _ = self
                .release
                .lock()
                .unwrap_or_else(|error| error.into_inner())
                .recv();
        }
    }

    struct FakeRunner {
        mode: Mode,
        calls: Arc<AtomicUsize>,
        gate: Option<Arc<Gate>>,
    }

    impl CommandRunner for FakeRunner {
        fn run(&self, command: &ExtractionCommand) -> Result<(), ThumbnailError> {
            self.calls.fetch_add(1, Ordering::Release);
            if let Some(gate) = &self.gate {
                gate.wait();
            }
            match self.mode {
                Mode::Success => image_fixture(&command.output),
                Mode::Timeout => return Err(ThumbnailError::timeout(command.timeout)),
                Mode::Failure => return Err(ThumbnailError::decode("fake decode failure")),
                Mode::Oversized => fs::write(&command.output, vec![0x89; 4096]).unwrap(),
                Mode::Garbage => fs::write(&command.output, b"not an image").unwrap(),
            }
            Ok(())
        }
    }

    fn fake(mode: Mode) -> (Arc<FakeRunner>, Arc<AtomicUsize>) {
        let calls = Arc::new(AtomicUsize::new(0));
        (
            Arc::new(FakeRunner {
                mode,
                calls: calls.clone(),
                gate: None,
            }),
            calls,
        )
    }

    struct FakeExtractor;

    impl FrameExtractor for FakeExtractor {
        fn extract(
            &self,
            _path: &Path,
            timestamp: f64,
            _timeout: Duration,
        ) -> Result<DecodedFrame, ThumbnailError> {
            Ok(DecodedFrame {
                width: 64,
                height: 48,
                bgra: vec![90; 64 * 48 * 4],
                pts: timestamp,
                generation: 0,
            })
        }
    }

    struct RedFrameExtractor;

    impl FrameExtractor for RedFrameExtractor {
        fn extract(
            &self,
            _path: &Path,
            timestamp: f64,
            _timeout: Duration,
        ) -> Result<DecodedFrame, ThumbnailError> {
            Ok(DecodedFrame {
                width: 8,
                height: 8,
                // BGRA red: blue and red must be swapped before encoding.
                bgra: [0u8, 0, 255, 255].repeat(8 * 8),
                pts: timestamp,
                generation: 0,
            })
        }
    }

    #[test]
    fn bgra_frames_are_encoded_with_the_red_and_blue_channels_swapped() {
        for format in [ThumbnailFormat::Png, ThumbnailFormat::Jpeg] {
            let cache = TempDir::new("bgra");
            let media = TempDir::new("bgra-media");
            let source = media_file(&media.0, "clip.mp4");
            let service = ThumbnailService::with_workers(
                &cache.0,
                Arc::new(RedFrameExtractor),
                Arc::new(SystemCommandRunner),
                1,
            )
            .with_options(ThumbnailOptions {
                format,
                ..ThumbnailOptions::default()
            });
            let path = service
                .request(ThumbnailRequest::at(&source, 1.0))
                .unwrap()
                .wait()
                .unwrap();
            let decoded = ImageReader::open(&path)
                .unwrap()
                .with_guessed_format()
                .unwrap()
                .decode()
                .unwrap()
                .to_rgba8();
            let pixel = decoded.get_pixel(0, 0).0;
            assert!(
                pixel[0] > 240 && pixel[1] < 15 && pixel[2] < 15 && pixel[3] > 240,
                "{format:?} wrote BGRA as-is: {pixel:?}"
            );
        }
    }

    fn service(root: &Path, runner: Arc<dyn CommandRunner>) -> ThumbnailService {
        ThumbnailService::with_workers(root, Arc::new(FakeExtractor), runner, DEFAULT_WORKERS)
    }

    fn media_file(dir: &Path, name: &str) -> PathBuf {
        let path = dir.join(name);
        fs::write(&path, b"stub media").unwrap();
        path
    }

    #[test]
    fn success_writes_png_or_jpeg_into_the_cache() {
        for format in [ThumbnailFormat::Png, ThumbnailFormat::Jpeg] {
            let cache = TempDir::new("success");
            let media = TempDir::new("media");
            let source = media_file(&media.0, "clip.mp4");
            let (runner, calls) = fake(Mode::Success);
            let options = ThumbnailOptions {
                format,
                ..ThumbnailOptions::default()
            };
            let service = service(&cache.0, runner).with_options(options);

            let path = service
                .request(ThumbnailRequest::at(&source, 1.25))
                .unwrap()
                .wait()
                .unwrap();
            assert!(path.starts_with(&cache.0));
            assert_eq!(
                path.extension().and_then(|ext| ext.to_str()),
                Some(format.extension())
            );
            let reader = ImageReader::open(&path)
                .unwrap()
                .with_guessed_format()
                .unwrap();
            assert_eq!(reader.decode().unwrap().dimensions(), (64, 48));

            // A second request is a cache hit; the fake runner is not called again.
            let hit = service
                .request(ThumbnailRequest::at(&source, 1.25))
                .unwrap();
            assert!(hit.is_ready());
            assert_eq!(hit.wait().unwrap(), path);
            assert_eq!(calls.load(Ordering::Acquire), 1);
        }
    }

    #[test]
    fn failure_modes_are_classified_with_safe_messages() {
        for (mode, kind) in [
            (Mode::Timeout, ThumbnailErrorKind::Timeout),
            (Mode::Failure, ThumbnailErrorKind::Decode),
            (Mode::Oversized, ThumbnailErrorKind::Decode),
            (Mode::Garbage, ThumbnailErrorKind::Decode),
        ] {
            let cache = TempDir::new("failure");
            let media = TempDir::new("media");
            let source = media_file(&media.0, "clip.mp4");
            let (runner, _) = fake(mode);
            let service = service(&cache.0, runner);
            let error = service
                .request(ThumbnailRequest::at(&source, 1.0))
                .unwrap()
                .wait()
                .unwrap_err();
            assert_eq!(error.kind, kind);
            assert!(!error.message.contains("clip.mp4"));
            assert!(fs::read_dir(&cache.0).unwrap().next().is_none());
        }
        assert_eq!(
            classify_ffmpeg_failure(b"Unknown decoder for codec xyz"),
            ThumbnailErrorKind::Unsupported
        );
        assert_eq!(
            classify_ffmpeg_failure(b"Error while decoding stream"),
            ThumbnailErrorKind::Decode
        );
        assert_eq!(
            spawn_error(io::Error::from(io::ErrorKind::NotFound)).kind,
            ThumbnailErrorKind::Dependency
        );
    }

    #[test]
    fn in_flight_requests_share_one_extraction() {
        let cache = TempDir::new("dedupe");
        let media = TempDir::new("media");
        let source = media_file(&media.0, "clip.mp4");
        let (gate, started, release) = Gate::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(FakeRunner {
            mode: Mode::Success,
            calls: calls.clone(),
            gate: Some(Arc::new(gate)),
        });
        let service = service(&cache.0, runner);

        let first = service.request(ThumbnailRequest::at(&source, 2.0)).unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let second = service.request(ThumbnailRequest::at(&source, 2.0)).unwrap();
        assert_eq!(calls.load(Ordering::Acquire), 1);
        release.send(()).unwrap();

        assert_eq!(first.wait().unwrap(), second.wait().unwrap());
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn cancelling_a_queued_job_skips_extraction() {
        let cache = TempDir::new("cancel");
        let media = TempDir::new("media");
        let first = media_file(&media.0, "first.mp4");
        let second = media_file(&media.0, "second.mp4");
        let (gate, started, release) = Gate::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let runner = Arc::new(FakeRunner {
            mode: Mode::Success,
            calls: calls.clone(),
            gate: Some(Arc::new(gate)),
        });
        let service = ThumbnailService::with_workers(&cache.0, Arc::new(FakeExtractor), runner, 1);

        let first_ticket = service.request(ThumbnailRequest::at(&first, 1.0)).unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        let second_ticket = service.request(ThumbnailRequest::at(&second, 1.0)).unwrap();
        second_ticket.cancel();
        release.send(()).unwrap();

        assert!(first_ticket.wait().is_ok());
        assert_eq!(
            second_ticket.wait().unwrap_err().kind,
            ThumbnailErrorKind::Cancelled
        );
        assert_eq!(calls.load(Ordering::Acquire), 1);
    }

    #[test]
    fn keys_are_stable_and_separate_every_field() {
        let options = ThumbnailOptions::default();
        let modified = UNIX_EPOCH + Duration::from_secs(1_700_000_000);
        let path = Path::new(r"C:\library\movie.mp4");
        let key = ThumbnailKey::new(path, modified, 12.3, &options);
        assert_eq!(key, ThumbnailKey::new(path, modified, 12.3, &options));
        assert_eq!(key.as_str().len(), 32);
        assert!(key.as_str().bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_ne!(
            key,
            ThumbnailKey::new(path, modified + Duration::from_secs(1), 12.3, &options)
        );
        assert_ne!(key, ThumbnailKey::new(path, modified, 12.5, &options));
        assert_ne!(
            key,
            ThumbnailKey::new(Path::new("other.mp4"), modified, 12.3, &options)
        );
        assert_ne!(
            key,
            ThumbnailKey::new(
                path,
                modified,
                12.3,
                &ThumbnailOptions {
                    max_dimension: 160,
                    ..options
                }
            )
        );
        assert_ne!(
            key,
            ThumbnailKey::new(
                path,
                modified,
                12.3,
                &ThumbnailOptions {
                    format: ThumbnailFormat::Jpeg,
                    ..options
                }
            )
        );
    }

    #[test]
    fn cache_paths_stay_inside_the_root() {
        let cache = TempDir::new("bounds");
        let service = ThumbnailService::new(&cache.0);
        let key = ThumbnailKey::new(
            Path::new(r"C:\library\..\..\..\secret\movie.mp4"),
            UNIX_EPOCH,
            1.0,
            &ThumbnailOptions::default(),
        );
        let path = service.cache_path(&key);
        assert!(path.starts_with(&cache.0));
        let name = path.file_name().unwrap().to_str().unwrap();
        assert!(name[..32].bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert!(name.ends_with(".png"));
        assert!(!name.contains(".."));
    }

    #[test]
    fn unsupported_and_unavailable_sources_are_rejected() {
        let cache = TempDir::new("reject");
        let service = ThumbnailService::new(&cache.0);
        let url = service.request(ThumbnailRequest::at("https://example.test/a.mp4", 1.0));
        assert_eq!(url.unwrap_err().kind, ThumbnailErrorKind::Unsupported);
        let missing = service.request(ThumbnailRequest::at("missing.mp4", 1.0));
        assert_eq!(missing.unwrap_err().kind, ThumbnailErrorKind::Io);
    }

    /// A worker parked inside a gated `CommandRunner`, so shutdown cannot
    /// finish until the gate is released.
    struct BlockedService {
        service: ThumbnailService,
        release: SyncSender<()>,
        ticket: Ticket,
        _cache: TempDir,
        _media: TempDir,
    }

    fn blocked_service(label: &str) -> BlockedService {
        let cache = TempDir::new(label);
        let media = TempDir::new(&format!("{label}-media"));
        let source = media_file(&media.0, "clip.mp4");
        let (gate, started, release) = Gate::new();
        let runner = Arc::new(FakeRunner {
            mode: Mode::Success,
            calls: Arc::new(AtomicUsize::new(0)),
            gate: Some(Arc::new(gate)),
        });
        let service = ThumbnailService::with_workers(&cache.0, Arc::new(FakeExtractor), runner, 1);
        let ticket = service.request(ThumbnailRequest::at(&source, 1.0)).unwrap();
        started.recv_timeout(Duration::from_secs(2)).unwrap();
        BlockedService {
            service,
            release,
            ticket,
            _cache: cache,
            _media: media,
        }
    }

    #[test]
    fn shutdown_timeout_returns_promptly_for_a_blocked_worker() {
        let mut blocked = blocked_service("sd-timeout");
        let begin = Instant::now();
        assert!(!blocked.service.shutdown_timeout(Duration::from_millis(50)));
        assert!(begin.elapsed() < Duration::from_secs(1));
        assert_eq!(
            blocked.ticket.wait().unwrap_err().kind,
            ThumbnailErrorKind::Cancelled
        );
        let _ = blocked.release.send(());
        assert!(blocked.service.shutdown_timeout(Duration::from_secs(2)));
    }

    #[test]
    fn explicit_shutdown_waits_for_a_blocked_worker() {
        let mut blocked = blocked_service("sd-wait");
        let release = blocked.release.clone();
        let waiter = thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            let _ = release.send(());
        });
        let begin = Instant::now();
        assert!(blocked.service.shutdown_timeout(Duration::from_secs(2)));
        let elapsed = begin.elapsed();
        waiter.join().unwrap();
        assert!(
            elapsed >= Duration::from_millis(100),
            "shutdown did not wait: {elapsed:?}"
        );
    }

    #[test]
    fn shutdown_now_closes_the_queue_and_detaches() {
        let mut blocked = blocked_service("sd-now");
        blocked.service.shutdown_now();
        assert_eq!(
            blocked.ticket.wait().unwrap_err().kind,
            ThumbnailErrorKind::Cancelled
        );
        let source = blocked._media.0.join("clip.mp4");
        assert_eq!(
            blocked
                .service
                .request(ThumbnailRequest::at(source, 1.0))
                .unwrap_err()
                .kind,
            ThumbnailErrorKind::Cancelled
        );
        // The detached worker finishes its extraction and exits.
        let _ = blocked.release.send(());
        thread::sleep(Duration::from_millis(100));
    }

    #[test]
    fn drop_never_hangs_on_a_blocked_worker() {
        let blocked = blocked_service("sd-drop");
        let begin = Instant::now();
        drop(blocked.service);
        assert!(begin.elapsed() < Duration::from_secs(1));
        // The detached worker finishes its extraction and exits.
        let _ = blocked.release.send(());
        thread::sleep(Duration::from_millis(100));
    }

    #[test]
    #[ignore = "requires NOVA_THUMBNAIL_FIXTURE pointing at a local video"]
    fn live_local_frame_extracts_one_frame() {
        let Some(fixture) = std::env::var_os("NOVA_THUMBNAIL_FIXTURE") else {
            return;
        };
        let cache = TempDir::new("live");
        let service = ThumbnailService::new(&cache.0);
        let path = service
            .request(ThumbnailRequest::at(PathBuf::from(fixture), 1.0))
            .unwrap()
            .wait()
            .expect("live local extraction");
        let bytes = fs::read(path).unwrap();
        assert!(bytes.starts_with(ThumbnailFormat::Png.magic()));
    }
}
