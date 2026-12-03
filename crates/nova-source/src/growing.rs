//! Append-only file source for a download in progress.
//!
//! Reads wait until the requested range exists, then copy from disk. A sparse,
//! exact-span cache holds recently read bytes. Both the cache byte budget and
//! the entry count are hard-capped; cache misses never buffer more than the
//! caller's read length.
//!
//! A file may be truncated or replaced underneath a download. Each read checks
//! the path's metadata first: a length decrease, an identity change, or a
//! same-length rewrite clears the cache and advances a generation counter.
//! Reads that straddle such a change return [`SourceError::FileChanged`].

use crate::error::SourceError;
use crate::{ByteSource, MAX_GROWING_CACHE_BYTES, MAX_GROWING_CACHE_ENTRIES, MAX_READ};
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

/// Limits for a [`GrowingFileSource`].
#[derive(Clone, Debug)]
pub struct GrowingConfig {
    /// Maximum wait for a missing range in one `read_at` call.
    pub timeout: Duration,
    /// Poll interval while waiting for the writer.
    pub poll_interval: Duration,
    /// Sparse cache budget. Clamped to [`MAX_GROWING_CACHE_BYTES`].
    pub max_cache_bytes: usize,
    /// Sparse cache entry count. Clamped to [`MAX_GROWING_CACHE_ENTRIES`].
    pub max_cache_entries: usize,
    /// Maximum bytes per `read_at` call. Clamped to [`MAX_READ`].
    pub max_read: usize,
}

impl Default for GrowingConfig {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            poll_interval: Duration::from_millis(10),
            max_cache_bytes: MAX_GROWING_CACHE_BYTES,
            max_cache_entries: MAX_GROWING_CACHE_ENTRIES,
            max_read: MAX_READ,
        }
    }
}

struct CacheEntry {
    offset: u64,
    data: Vec<u8>,
}

#[derive(Clone, PartialEq, Eq)]
struct FileStamp {
    len: u64,
    modified: Option<SystemTime>,
}

impl FileStamp {
    fn new(metadata: &fs::Metadata) -> Self {
        Self {
            len: metadata.len(),
            modified: metadata.modified().ok(),
        }
    }
}

struct State {
    final_len: Option<u64>,
    cache: VecDeque<CacheEntry>,
    cache_bytes: usize,
    stamp: Option<FileStamp>,
    identity: Option<same_file::Handle>,
    generation: u64,
}

/// Read-only view of a file that another process or thread is appending to.
///
/// `len` stays `None` until [`GrowingFileSource::finalize`] or
/// [`GrowingFileSource::finalize_at`] is called. A read past the current end
/// waits for more bytes; it returns `Ok(0)` only once the source is finalized
/// and the offset is at or past the final length.
pub struct GrowingFileSource {
    path: PathBuf,
    file: Mutex<File>,
    state: Mutex<State>,
    cancel: AtomicBool,
    config: GrowingConfig,
}

impl GrowingFileSource {
    /// Open an existing append-only file. The caller may keep writing to it.
    pub fn open(path: impl AsRef<Path>, config: GrowingConfig) -> Result<Self, SourceError> {
        let path = path.as_ref().to_path_buf();
        let file = File::open(&path)?;
        let stamp = FileStamp::new(&fs::metadata(&path)?);
        let identity = same_file::Handle::from_path(&path).map_err(SourceError::Io)?;
        let config = GrowingConfig {
            max_cache_bytes: config.max_cache_bytes.min(MAX_GROWING_CACHE_BYTES),
            max_cache_entries: config.max_cache_entries.min(MAX_GROWING_CACHE_ENTRIES),
            max_read: config.max_read.min(MAX_READ),
            poll_interval: config.poll_interval.max(Duration::from_millis(1)),
            ..config
        };
        Ok(Self {
            path,
            file: Mutex::new(file),
            state: Mutex::new(State {
                final_len: None,
                cache: VecDeque::new(),
                cache_bytes: 0,
                stamp: Some(stamp),
                identity: Some(identity),
                generation: 0,
            }),
            cancel: AtomicBool::new(false),
            config,
        })
    }

    /// Mark the current file length as final.
    pub fn finalize(&self) -> Result<(), SourceError> {
        let current = self.current_len()?;
        self.set_final_len(current)
    }

    /// Mark the expected final length. Reads wait until the file reaches it.
    pub fn finalize_at(&self, final_len: u64) -> Result<(), SourceError> {
        let current = self.current_len()?;
        if final_len < current {
            return Err(SourceError::InvalidFinalLength { current, final_len });
        }
        self.set_final_len(final_len)
    }

    fn set_final_len(&self, final_len: u64) -> Result<(), SourceError> {
        let mut state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
        match state.final_len {
            Some(existing) if existing != final_len => Err(SourceError::AlreadyFinalized {
                existing,
                requested: final_len,
            }),
            Some(_) => Ok(()),
            None => {
                state.final_len = Some(final_len);
                Ok(())
            }
        }
    }

    /// Current on-disk length, independent of the final length marker.
    pub fn current_len(&self) -> Result<u64, SourceError> {
        self.refresh_file_state().map(|(len, _)| len)
    }

    /// Bytes currently held in the sparse cache.
    pub fn cached_bytes(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.cache_bytes)
            .unwrap_or(0)
    }

    /// Number of entries currently held in the sparse cache.
    pub fn cache_entries(&self) -> usize {
        self.state
            .lock()
            .map(|state| state.cache.len())
            .unwrap_or(0)
    }

    fn final_len(&self) -> Result<Option<u64>, SourceError> {
        self.state
            .lock()
            .map(|state| state.final_len)
            .map_err(|_| SourceError::Poisoned)
    }

    fn invalidate_cache(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.cache.clear();
            state.cache_bytes = 0;
            state.generation = state.generation.wrapping_add(1);
        }
    }

    /// Refresh the path stamp and clear the cache if the file changed shape.
    ///
    /// Returns the current length and the cache generation. A generation
    /// change means cached bytes must not be returned. File identity comes from
    /// `same-file` (file index/volume on Windows, device/inode on Unix), so a
    /// replace that preserves timestamps and length is still detected.
    fn refresh_file_state(&self) -> Result<(u64, u64), SourceError> {
        let metadata = match fs::metadata(&self.path) {
            Ok(metadata) => metadata,
            Err(error) => {
                self.invalidate_cache();
                return Err(SourceError::Io(error));
            }
        };
        let stamp = FileStamp::new(&metadata);
        let identity = match same_file::Handle::from_path(&self.path) {
            Ok(identity) => identity,
            Err(error) => {
                self.invalidate_cache();
                return Err(SourceError::Io(error));
            }
        };

        let (metadata_changed, identity_changed) = {
            let state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
            let identity_changed = state
                .identity
                .as_ref()
                .is_some_and(|existing| existing != &identity);
            let metadata_changed = identity_changed
                || state.stamp.as_ref().is_some_and(|previous| {
                    previous.len != stamp.len || previous.modified != stamp.modified
                });
            (metadata_changed, identity_changed)
        };
        let replacement = if metadata_changed {
            match File::open(&self.path) {
                Ok(file) => Some(file),
                Err(error) => {
                    self.invalidate_cache();
                    return Err(SourceError::Io(error));
                }
            }
        } else {
            None
        };

        let mut state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
        let changed = match state.stamp.as_ref() {
            None => identity_changed,
            Some(previous) => {
                let length_decreased = stamp.len < previous.len;
                let same_length_rewrite = stamp.len <= previous.len
                    && stamp.modified.is_some()
                    && stamp.modified != previous.modified;
                length_decreased || identity_changed || same_length_rewrite
            }
        };
        if changed {
            state.cache.clear();
            state.cache_bytes = 0;
            state.generation = state.generation.wrapping_add(1);
        }
        state.stamp = Some(stamp.clone());
        state.identity = Some(identity);
        let generation = state.generation;
        drop(state);

        if let Some(replacement) = replacement {
            *self.file.lock().map_err(|_| SourceError::Poisoned)? = replacement;
        }
        Ok((stamp.len, generation))
    }

    fn wait_for(&self, end: u64) -> Result<(), SourceError> {
        let deadline = Instant::now()
            .checked_add(self.config.timeout)
            .ok_or(SourceError::Timeout)?;
        loop {
            if self.cancel.load(Ordering::SeqCst) {
                return Err(SourceError::Cancelled);
            }
            let (current, _) = self.refresh_file_state()?;
            let final_len = self.final_len()?;
            let needed = final_len.map_or(end, |len| end.min(len));
            if current >= needed {
                return Ok(());
            }

            let now = Instant::now();
            if now >= deadline {
                return Err(SourceError::Timeout);
            }
            let remaining = deadline.saturating_duration_since(now);
            let sleep_for = remaining.min(self.config.poll_interval);
            if sleep_for.is_zero() {
                return Err(SourceError::Timeout);
            }
            std::thread::sleep(sleep_for);
        }
    }

    fn cache_copy(&self, offset: u64, buf: &mut [u8]) -> Result<bool, SourceError> {
        if buf.is_empty() {
            return Ok(true);
        }
        let end = offset
            .checked_add(buf.len() as u64)
            .ok_or(SourceError::OffsetOverflow)?;
        let mut state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
        let Some(pos) = state.cache.iter().position(|entry| {
            entry.offset <= offset
                && entry
                    .offset
                    .checked_add(entry.data.len() as u64)
                    .is_some_and(|entry_end| entry_end >= end)
        }) else {
            return Ok(false);
        };
        let entry = state.cache.remove(pos).ok_or(SourceError::Poisoned)?;
        let start =
            usize::try_from(offset - entry.offset).map_err(|_| SourceError::OffsetOverflow)?;
        let end = start
            .checked_add(buf.len())
            .ok_or(SourceError::OffsetOverflow)?;
        buf.copy_from_slice(&entry.data[start..end]);
        state.cache.push_back(entry);
        Ok(true)
    }

    fn cache_insert(&self, offset: u64, data: &[u8]) {
        if data.is_empty()
            || data.len() > self.config.max_cache_bytes
            || self.config.max_cache_entries == 0
        {
            return;
        }
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        let end = offset.checked_add(data.len() as u64);
        if let Some(end) = end {
            if state.cache.iter().any(|entry| {
                entry.offset <= offset
                    && entry
                        .offset
                        .checked_add(entry.data.len() as u64)
                        .is_some_and(|entry_end| entry_end >= end)
            }) {
                return;
            }
        }

        while !state.cache.is_empty()
            && (state.cache_bytes.saturating_add(data.len()) > self.config.max_cache_bytes
                || state.cache.len() >= self.config.max_cache_entries)
        {
            let Some(front) = state.cache.pop_front() else {
                break;
            };
            state.cache_bytes = state.cache_bytes.saturating_sub(front.data.len());
        }
        if state.cache.len() >= self.config.max_cache_entries {
            return;
        }
        let Some(total) = state.cache_bytes.checked_add(data.len()) else {
            return;
        };
        if total > self.config.max_cache_bytes {
            return;
        }
        state.cache_bytes = total;
        state.cache.push_back(CacheEntry {
            offset,
            data: data.to_vec(),
        });
    }
}

impl std::fmt::Debug for GrowingFileSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("GrowingFileSource")
            .field("cached_bytes", &self.cached_bytes())
            .field("cache_entries", &self.cache_entries())
            .finish_non_exhaustive()
    }
}

impl ByteSource for GrowingFileSource {
    fn len(&self) -> Option<u64> {
        self.final_len().ok().flatten()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if buf.len() > self.config.max_read {
            return Err(SourceError::ReadTooLarge {
                max: self.config.max_read,
            });
        }
        if self.cancel.load(Ordering::SeqCst) {
            return Err(SourceError::Cancelled);
        }

        let (_, generation_before) = self.refresh_file_state()?;
        let final_len = self.final_len()?;
        if let Some(len) = final_len {
            if offset >= len {
                return Ok(0);
            }
        }
        let writable = match final_len {
            Some(len) => usize::try_from((len - offset).min(buf.len() as u64))
                .map_err(|_| SourceError::OffsetOverflow)?,
            None => buf.len(),
        };
        let target = &mut buf[..writable];
        let end = offset
            .checked_add(writable as u64)
            .ok_or(SourceError::OffsetOverflow)?;

        if self.cache_copy(offset, target)? {
            let (_, generation_after) = self.refresh_file_state()?;
            if generation_after != generation_before {
                return Err(SourceError::FileChanged);
            }
            return Ok(writable);
        }
        self.wait_for(end)?;

        // `finalize` may have landed while this read was waiting.
        let (_, generation_after) = self.refresh_file_state()?;
        if generation_after != generation_before {
            return Err(SourceError::FileChanged);
        }
        let final_len = self.final_len()?;
        if let Some(len) = final_len {
            if offset >= len {
                return Ok(0);
            }
        }
        let read_len = match final_len {
            Some(len) => {
                usize::try_from((end.min(len)) - offset).map_err(|_| SourceError::OffsetOverflow)?
            }
            None => writable,
        };
        if read_len == 0 {
            return Ok(0);
        }

        {
            let mut file = self.file.lock().map_err(|_| SourceError::Poisoned)?;
            file.seek(SeekFrom::Start(offset))?;
            file.read_exact(&mut target[..read_len]).map_err(|e| {
                if e.kind() == std::io::ErrorKind::UnexpectedEof {
                    SourceError::FileTruncated
                } else {
                    SourceError::Io(e)
                }
            })?;
        }
        let (_, generation_post) = self.refresh_file_state()?;
        if generation_post != generation_before {
            return Err(SourceError::FileChanged);
        }
        self.cache_insert(offset, &target[..read_len]);
        Ok(read_len)
    }

    fn is_finalized(&self) -> bool {
        matches!(self.final_len(), Ok(Some(_)))
    }

    fn cancel(&self) {
        self.cancel.store(true, Ordering::SeqCst);
    }
}
