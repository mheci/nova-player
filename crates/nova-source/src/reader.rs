//! `Read + Seek` adapter for Symphonia's `MediaSourceStream`.

use crate::{ByteSource, SourceError};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use symphonia_core::io::MediaSource;

/// Presents any [`ByteSource`] as a standard seeking reader.
///
/// It implements Symphonia's [`MediaSource`] directly, so it can be boxed into
/// `MediaSourceStream::new(Box::new(reader), options)` without a shim.
pub struct SeekableSourceReader {
    source: Arc<dyn ByteSource>,
    position: u64,
    max_chunk: usize,
}

impl SeekableSourceReader {
    /// Create a reader at position zero, chunking reads to [`crate::MAX_READ`].
    pub fn new(source: Arc<dyn ByteSource>) -> Self {
        Self::with_max_read(source, crate::MAX_READ)
    }

    /// Create a reader at position zero that splits reads into chunks of at most `max_chunk` bytes.
    pub fn with_max_read(source: Arc<dyn ByteSource>, max_chunk: usize) -> Self {
        Self {
            source,
            position: 0,
            max_chunk: max_chunk.clamp(1, crate::MAX_READ),
        }
    }

    /// Consume the reader and return the underlying source.
    pub fn into_inner(self) -> Arc<dyn ByteSource> {
        self.source
    }

    /// Current logical position.
    pub fn position(&self) -> u64 {
        self.position
    }
}

impl std::fmt::Debug for SeekableSourceReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SeekableSourceReader")
            .field("position", &self.position)
            .field("len", &self.source.len())
            .finish_non_exhaustive()
    }
}

impl Read for SeekableSourceReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk_len = buf.len().min(self.max_chunk);
        let read = self.source.read_at(self.position, &mut buf[..chunk_len])?;
        let advanced = u64::try_from(read).map_err(|_| io::Error::other("read length overflow"))?;
        self.position = self
            .position
            .checked_add(advanced)
            .ok_or_else(|| io::Error::other(SourceError::OffsetOverflow))?;
        Ok(read)
    }
}

impl Seek for SeekableSourceReader {
    fn seek(&mut self, target: SeekFrom) -> io::Result<u64> {
        let position = match target {
            SeekFrom::Start(offset) => offset,
            SeekFrom::Current(delta) => self
                .position
                .checked_add_signed(delta)
                .ok_or_else(|| io::Error::other(SourceError::OffsetOverflow))?,
            SeekFrom::End(delta) => {
                let length = self.source.len().ok_or_else(|| {
                    io::Error::new(io::ErrorKind::Unsupported, "source length is unknown")
                })?;
                length
                    .checked_add_signed(delta)
                    .ok_or_else(|| io::Error::other(SourceError::OffsetOverflow))?
            }
        };
        self.position = position;
        Ok(position)
    }
}

impl MediaSource for SeekableSourceReader {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.source.len()
    }
}
