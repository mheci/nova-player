//! Bounded-memory read-ahead and LRU-cached byte source.
//!
//! Wraps any [`ByteSource`] (`HttpRangeSource`, `GrowingFileSource`,
//! `FileSource`, `HlsSegmentSource`) with fixed-size aligned chunks and a
//! strictly bounded LRU cache. Sequential reads coalesce upstream fetches with
//! configurable read-ahead to minimize HTTP round-trips and disk seeks, while
//! keeping memory strictly capped.

use crate::error::SourceError;
use crate::{ByteSource, MAX_READ};
use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex};

/// Default chunk size (256 KiB).
pub const DEFAULT_BUFFERED_CHUNK_SIZE: usize = 256 * 1024;

/// Default maximum cache memory (8 MiB).
pub const DEFAULT_BUFFERED_CACHE_BYTES: usize = 8 * 1024 * 1024;

/// Hard upper bound for the buffered source cache (16 MiB).
pub const MAX_BUFFERED_CACHE_BYTES: usize = 16 * 1024 * 1024;

/// Minimum chunk size allowed by [`BufferedConfig`].
pub const MIN_BUFFERED_CHUNK_SIZE: usize = 64;

/// Configuration for [`BufferedByteSource`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BufferedConfig {
    /// Aligned chunk size in bytes. Clamped to
    /// `[MIN_BUFFERED_CHUNK_SIZE, MAX_READ]` (and to `max_cache_bytes` when
    /// caching is enabled).
    pub chunk_size: usize,
    /// Hard cap on cached bytes across all chunks. Clamped to
    /// [`MAX_BUFFERED_CACHE_BYTES`]. Setting `0` disables caching and passes
    /// reads straight through.
    pub max_cache_bytes: usize,
    /// Number of extra sequential chunks to coalesce on consecutive misses.
    pub read_ahead_chunks: usize,
}

impl Default for BufferedConfig {
    fn default() -> Self {
        Self {
            chunk_size: DEFAULT_BUFFERED_CHUNK_SIZE,
            max_cache_bytes: DEFAULT_BUFFERED_CACHE_BYTES,
            read_ahead_chunks: 2,
        }
    }
}

impl BufferedConfig {
    fn normalized(self) -> Self {
        let max_cache_bytes = self.max_cache_bytes.min(MAX_BUFFERED_CACHE_BYTES);
        let mut chunk_size = self.chunk_size.clamp(MIN_BUFFERED_CHUNK_SIZE, MAX_READ);
        if max_cache_bytes > 0 && chunk_size > max_cache_bytes {
            chunk_size = max_cache_bytes;
        }
        let max_chunks = if max_cache_bytes == 0 || chunk_size == 0 {
            0
        } else {
            max_cache_bytes / chunk_size
        };
        let read_ahead_chunks = self
            .read_ahead_chunks
            .min(max_chunks.saturating_sub(1))
            .min((MAX_READ / chunk_size.max(1)).saturating_sub(1));
        Self {
            chunk_size,
            max_cache_bytes,
            read_ahead_chunks,
        }
    }
}

/// Runtime cache statistics for [`BufferedByteSource`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct BufferedCacheStats {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub upstream_reads: u64,
    pub upstream_bytes: u64,
    pub cached_bytes: usize,
    pub cached_chunks: usize,
}

struct CachedChunk {
    data: Vec<u8>,
    last_used: u64,
}

struct CacheState {
    chunks: HashMap<u64, CachedChunk>,
    cached_bytes: usize,
    tick: u64,
    last_chunk_idx: Option<u64>,
    hits: u64,
    misses: u64,
    evictions: u64,
    upstream_reads: u64,
    upstream_bytes: u64,
}

impl CacheState {
    fn new() -> Self {
        Self {
            chunks: HashMap::new(),
            cached_bytes: 0,
            tick: 0,
            last_chunk_idx: None,
            hits: 0,
            misses: 0,
            evictions: 0,
            upstream_reads: 0,
            upstream_bytes: 0,
        }
    }

    fn next_tick(&mut self) -> u64 {
        self.tick = self.tick.wrapping_add(1);
        self.tick
    }

    fn insert(&mut self, chunk_idx: u64, data: Vec<u8>, max_cache_bytes: usize) {
        if data.is_empty() || data.len() > max_cache_bytes {
            return;
        }
        if let Some(prev) = self.chunks.remove(&chunk_idx) {
            self.cached_bytes = self.cached_bytes.saturating_sub(prev.data.len());
        }
        while !self.chunks.is_empty()
            && self.cached_bytes.saturating_add(data.len()) > max_cache_bytes
        {
            let Some((&victim_idx, _)) = self.chunks.iter().min_by_key(|(_, c)| c.last_used) else {
                break;
            };
            if let Some(removed) = self.chunks.remove(&victim_idx) {
                self.cached_bytes = self.cached_bytes.saturating_sub(removed.data.len());
                self.evictions = self.evictions.saturating_add(1);
            }
        }
        if self.cached_bytes.saturating_add(data.len()) > max_cache_bytes {
            return;
        }
        let tick = self.next_tick();
        self.cached_bytes += data.len();
        self.chunks.insert(
            chunk_idx,
            CachedChunk {
                data,
                last_used: tick,
            },
        );
    }

    fn stats(&self) -> BufferedCacheStats {
        BufferedCacheStats {
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
            upstream_reads: self.upstream_reads,
            upstream_bytes: self.upstream_bytes,
            cached_bytes: self.cached_bytes,
            cached_chunks: self.chunks.len(),
        }
    }
}

/// Bounded-memory LRU + read-ahead caching wrapper around any [`ByteSource`].
pub struct BufferedByteSource {
    inner: Arc<dyn ByteSource>,
    config: BufferedConfig,
    state: Mutex<CacheState>,
}

impl BufferedByteSource {
    /// Wrap a shared [`ByteSource`] with explicit cache limits.
    pub fn new(inner: Arc<dyn ByteSource>, config: BufferedConfig) -> Self {
        Self {
            inner,
            config: config.normalized(),
            state: Mutex::new(CacheState::new()),
        }
    }

    /// Wrap an owned [`ByteSource`] with explicit cache limits.
    pub fn from_source<S: ByteSource + 'static>(source: S, config: BufferedConfig) -> Self {
        Self::new(Arc::new(source), config)
    }

    /// Wrap a shared [`ByteSource`] with [`BufferedConfig::default`].
    pub fn with_default_config(inner: Arc<dyn ByteSource>) -> Self {
        Self::new(inner, BufferedConfig::default())
    }

    /// Active normalized configuration.
    pub fn config(&self) -> &BufferedConfig {
        &self.config
    }

    /// Underlying byte source.
    pub fn inner(&self) -> &Arc<dyn ByteSource> {
        &self.inner
    }

    /// Current cache hit/miss/eviction and memory usage counters.
    pub fn stats(&self) -> BufferedCacheStats {
        self.state
            .lock()
            .map(|state| state.stats())
            .unwrap_or_default()
    }

    /// Drop all cached chunks without altering cumulative counters.
    pub fn clear_cache(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.chunks.clear();
            state.cached_bytes = 0;
            state.last_chunk_idx = None;
        }
    }

    fn read_upstream_span(&self, offset: u64, want: usize) -> Result<Vec<u8>, SourceError> {
        let mut buf = vec![0u8; want];
        let mut filled = 0usize;
        let mut calls = 0u64;
        while filled < want {
            let pos = offset
                .checked_add(filled as u64)
                .ok_or(SourceError::OffsetOverflow)?;
            let n = self.inner.read_at(pos, &mut buf[filled..])?;
            calls = calls.saturating_add(1);
            if n == 0 {
                break;
            }
            filled = filled.checked_add(n).ok_or(SourceError::OffsetOverflow)?;
            // For unfinalized sources, stop after receiving data past the first
            // chunk so we do not stall waiting on speculative read-ahead bytes.
            if !self.inner.is_finalized() && filled >= self.config.chunk_size {
                break;
            }
        }
        buf.truncate(filled);
        if let Ok(mut state) = self.state.lock() {
            state.upstream_reads = state.upstream_reads.saturating_add(calls);
            state.upstream_bytes = state.upstream_bytes.saturating_add(filled as u64);
        }
        Ok(buf)
    }
}

impl fmt::Debug for BufferedByteSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let stats = self.stats();
        f.debug_struct("BufferedByteSource")
            .field("len", &self.inner.len())
            .field("chunk_size", &self.config.chunk_size)
            .field("max_cache_bytes", &self.config.max_cache_bytes)
            .field("read_ahead_chunks", &self.config.read_ahead_chunks)
            .field("cached_bytes", &stats.cached_bytes)
            .field("cached_chunks", &stats.cached_chunks)
            .finish_non_exhaustive()
    }
}

impl ByteSource for BufferedByteSource {
    fn len(&self) -> Option<u64> {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if buf.is_empty() {
            return Ok(0);
        }
        if buf.len() > MAX_READ {
            return Err(SourceError::ReadTooLarge { max: MAX_READ });
        }
        if self.config.max_cache_bytes == 0 {
            let n = self.inner.read_at(offset, buf)?;
            if let Ok(mut state) = self.state.lock() {
                state.misses = state.misses.saturating_add(1);
                state.upstream_reads = state.upstream_reads.saturating_add(1);
                state.upstream_bytes = state.upstream_bytes.saturating_add(n as u64);
            }
            return Ok(n);
        }
        if let Some(total) = self.inner.len() {
            if offset >= total {
                return Ok(0);
            }
        }

        let chunk_size = self.config.chunk_size;
        let chunk_size_u64 = chunk_size as u64;
        let mut copied = 0usize;

        while copied < buf.len() {
            let cur_offset = offset
                .checked_add(copied as u64)
                .ok_or(SourceError::OffsetOverflow)?;
            if let Some(total) = self.inner.len() {
                if cur_offset >= total {
                    break;
                }
            }

            let chunk_idx = cur_offset / chunk_size_u64;
            let in_chunk = (cur_offset % chunk_size_u64) as usize;

            // Fast path: check LRU cache under mutex.
            let hit_bytes = {
                let mut state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
                if let Some(chunk_len) = state.chunks.get(&chunk_idx).map(|c| c.data.len()) {
                    let tick = state.next_tick();
                    let entry = state.chunks.get_mut(&chunk_idx).expect("checked present");
                    entry.last_used = tick;
                    let available = chunk_len.saturating_sub(in_chunk);
                    let to_copy = available.min(buf.len() - copied);
                    if to_copy > 0 {
                        buf[copied..copied + to_copy]
                            .copy_from_slice(&entry.data[in_chunk..in_chunk + to_copy]);
                    }
                    state.hits = state.hits.saturating_add(1);
                    state.last_chunk_idx = Some(chunk_idx);
                    Some((to_copy, chunk_len))
                } else {
                    None
                }
            };

            if let Some((to_copy, chunk_len)) = hit_bytes {
                copied += to_copy;
                if to_copy == 0 || chunk_len < chunk_size {
                    break;
                }
                continue;
            }

            // Cache miss: plan coalesced fetch span without holding the lock across I/O.
            let fetch_chunks = {
                let mut state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
                state.misses = state.misses.saturating_add(1);
                let sequential = state
                    .last_chunk_idx
                    .is_some_and(|prev| prev.saturating_add(1) == chunk_idx);
                let mut count = 1usize;
                if sequential && self.config.read_ahead_chunks > 0 && self.inner.is_finalized() {
                    for extra in 1..=self.config.read_ahead_chunks {
                        let Some(next_idx) = chunk_idx.checked_add(extra as u64) else {
                            break;
                        };
                        if state.chunks.contains_key(&next_idx) {
                            break;
                        }
                        count += 1;
                    }
                }
                count
            };

            let chunk_start = chunk_idx
                .checked_mul(chunk_size_u64)
                .ok_or(SourceError::OffsetOverflow)?;
            let mut want = fetch_chunks.saturating_mul(chunk_size).min(MAX_READ);
            if let Some(total) = self.inner.len() {
                let remaining = total.saturating_sub(chunk_start);
                if remaining == 0 {
                    break;
                }
                want = want.min(usize::try_from(remaining).unwrap_or(MAX_READ));
            }

            let fetched = self.read_upstream_span(chunk_start, want)?;
            if fetched.is_empty() {
                break;
            }

            let finalized = self.inner.is_finalized();
            let first_chunk_len = fetched.len().min(chunk_size);
            let available = first_chunk_len.saturating_sub(in_chunk);
            let to_copy = available.min(buf.len() - copied);
            if to_copy > 0 {
                buf[copied..copied + to_copy]
                    .copy_from_slice(&fetched[in_chunk..in_chunk + to_copy]);
            }

            // Insert fetched chunks into LRU cache. For unfinalized sources,
            // only cache complete chunks so growing tails remain fresh.
            {
                let mut state = self.state.lock().map_err(|_| SourceError::Poisoned)?;
                let mut pos = 0usize;
                let mut idx = chunk_idx;
                while pos < fetched.len() {
                    let end = (pos + chunk_size).min(fetched.len());
                    let slice = &fetched[pos..end];
                    if finalized || slice.len() == chunk_size {
                        state.insert(idx, slice.to_vec(), self.config.max_cache_bytes);
                    }
                    pos = end;
                    idx = idx.saturating_add(1);
                }
                state.last_chunk_idx = Some(chunk_idx);
            }

            copied += to_copy;
            if to_copy == 0 || first_chunk_len < chunk_size {
                break;
            }
        }

        Ok(copied)
    }

    fn is_finalized(&self) -> bool {
        self.inner.is_finalized()
    }

    fn cancel(&self) {
        self.inner.cancel();
    }
}
