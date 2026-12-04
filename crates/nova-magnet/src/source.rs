//! Bridge from a growing `nova-source` byte source to `nova-media`.
//!
//! `SeekableSourceReader` implements Symphonia 0.5's `MediaSource`, while
//! `nova-media` uses Symphonia 0.6. This thin adapter relies on the identical
//! `Read + Seek` behaviour and exposes the final length so the demuxer can seek
//! to the end while bytes are still arriving.

use nova_media::MediaFile;
use nova_source::{ByteSource, SeekableSourceReader};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Arc;
use symphonia_core::io::MediaSource;

/// Presents a growing byte source as a seekable Symphonia 0.6 media source.
pub struct GrowingMediaSource {
    reader: SeekableSourceReader,
    length: Option<u64>,
}

impl GrowingMediaSource {
    pub fn new(reader: SeekableSourceReader, length: Option<u64>) -> Self {
        Self { reader, length }
    }
}

impl Read for GrowingMediaSource {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Seek for GrowingMediaSource {
    fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
        self.reader.seek(position)
    }
}

impl MediaSource for GrowingMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.length
    }
}

/// Open a demuxer over a growing source. `length` is the declared final size,
/// so reads past the current file end wait for the download instead of EOF.
pub fn open_media_source(
    source: Arc<dyn ByteSource>,
    length: Option<u64>,
    extension: Option<String>,
) -> Result<MediaFile, nova_media::MediaError> {
    let reopen_source = Arc::clone(&source);
    let reopen_extension = extension.clone();
    let reopen: Arc<dyn Fn() -> Result<MediaFile, nova_media::MediaError> + Send + Sync> =
        Arc::new(move || {
            open_media_source(Arc::clone(&reopen_source), length, reopen_extension.clone())
        });
    let reader = GrowingMediaSource::new(SeekableSourceReader::new(source), length);
    MediaFile::open_source(Box::new(reader), extension.as_deref(), reopen)
}
