//! Bridge from a growing `nova-source` byte source to `nova-media`.
//!
//! Exposes the declared final length on top of [`SeekableSourceReader`] so the
//! demuxer can seek relative to the end (`SeekFrom::End`) even before the
//! underlying growing file has reached its final size on disk.

use nova_media::MediaFile;
use nova_source::{ByteSource, SeekableSourceReader, SourceError};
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
        match position {
            SeekFrom::End(delta) => {
                if let Some(length) = self.length {
                    let target = length
                        .checked_add_signed(delta)
                        .ok_or_else(|| io::Error::other(SourceError::OffsetOverflow))?;
                    return self.reader.seek(SeekFrom::Start(target));
                }
                self.reader.seek(position)
            }
            _ => self.reader.seek(position),
        }
    }
}

impl MediaSource for GrowingMediaSource {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        self.length.or_else(|| MediaSource::byte_len(&self.reader))
    }
}

/// Open a demuxer over a growing source. `length` is the declared final size,
/// so reads past the current file end wait for the download instead of EOF.
pub fn open_media_source(
    source: Arc<dyn ByteSource>,
    length: Option<u64>,
    extension: Option<String>,
) -> Result<MediaFile, nova_media::MediaError> {
    MediaFile::open_with_source(extension, move || {
        let reader =
            GrowingMediaSource::new(SeekableSourceReader::new(Arc::clone(&source)), length);
        Ok(Box::new(reader))
    })
}

#[cfg(test)]
mod tests {
    use super::GrowingMediaSource;
    use nova_source::{ByteSource, SeekableSourceReader, SourceError};
    use std::io::{Seek, SeekFrom};
    use std::sync::Arc;
    use symphonia_core::io::MediaSource;

    struct UnknownLenSource;

    impl ByteSource for UnknownLenSource {
        fn len(&self) -> Option<u64> {
            None
        }

        fn read_at(&self, _offset: u64, _buf: &mut [u8]) -> Result<usize, SourceError> {
            Ok(0)
        }
    }

    #[test]
    fn seek_from_end_uses_declared_length_when_source_len_is_unknown() {
        std::env::set_var("NOVA_MUTE", "1");
        let source: Arc<dyn ByteSource> = Arc::new(UnknownLenSource);
        let mut media_source =
            GrowingMediaSource::new(SeekableSourceReader::new(source), Some(4096));
        assert_eq!(media_source.byte_len(), Some(4096));
        assert_eq!(media_source.seek(SeekFrom::End(-64)).unwrap(), 4032);
        assert!(media_source.seek(SeekFrom::End(-5000)).is_err());
    }
}
