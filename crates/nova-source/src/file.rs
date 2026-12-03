//! Local file source using positioned reads.

use crate::error::SourceError;
use crate::{ByteSource, MAX_READ};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Mutex;

/// A local file opened once and read through a shared, non-buffering handle.
///
/// The file is never mapped or loaded whole. Reads seek under a mutex and copy
/// directly into the caller's buffer, capped at [`MAX_READ`].
pub struct FileSource {
    file: Mutex<File>,
    len: u64,
}

impl FileSource {
    /// Open a local file and capture its length.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, SourceError> {
        let file = File::open(path)?;
        let len = file.metadata()?.len();
        Ok(Self {
            file: Mutex::new(file),
            len,
        })
    }

    /// Length captured at open time.
    pub fn file_len(&self) -> u64 {
        self.len
    }
}

impl std::fmt::Debug for FileSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FileSource")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

impl ByteSource for FileSource {
    fn len(&self) -> Option<u64> {
        Some(self.len)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if buf.is_empty() || offset >= self.len {
            return Ok(0);
        }
        if buf.len() > MAX_READ {
            return Err(SourceError::ReadTooLarge { max: MAX_READ });
        }

        let remaining = self.len - offset;
        let want = usize::try_from(remaining.min(buf.len() as u64))
            .map_err(|_| SourceError::ReadTooLarge { max: MAX_READ })?;
        let mut file = self.file.lock().map_err(|_| SourceError::Poisoned)?;
        file.seek(SeekFrom::Start(offset))?;
        file.read_exact(&mut buf[..want]).map_err(|e| {
            if e.kind() == std::io::ErrorKind::UnexpectedEof {
                SourceError::FileTruncated
            } else {
                SourceError::Io(e)
            }
        })?;
        Ok(want)
    }
}
