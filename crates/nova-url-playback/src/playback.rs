use std::path::Path;
use std::sync::Arc;

use nova_media::{MediaChapter, MediaFile, MediaOutput, MediaSource, SeekOutcome, Track};
use nova_source::{ByteSource, HttpConfig, HttpRangeSource, SeekableSourceReader};
use url::Url;

use crate::error::UrlPlaybackError;

/// Cumulative counters for one [`UrlPlayback`] session.
#[derive(Clone, Copy, Debug, Default)]
pub struct UrlPlaybackStats {
    pub video_frames: u64,
    pub audio_blocks: u64,
    pub audio_frames: u64,
    /// Errors returned by `next_output`; a clean file keeps this at zero.
    pub decode_errors: u64,
    /// Failed seek calls.
    pub seek_errors: u64,
    /// Outcome of the most recent successful seek.
    pub last_seek: Option<SeekOutcome>,
}

impl UrlPlaybackStats {
    fn record(&mut self, output: &MediaOutput) {
        match output {
            MediaOutput::Video(_) => self.video_frames += 1,
            MediaOutput::Audio(block) => {
                self.audio_blocks += 1;
                self.audio_frames += block.frames as u64;
            }
        }
    }
}

/// A decoded HTTP/URL media session over `nova-source` range reads.
///
/// Open on one thread, then keep the session on the decode worker. `seek` does
/// not fetch the whole resource: it asks the container reader for an accurate
/// position and lets the range source serve only the bytes the demuxer needs.
pub struct UrlPlayback {
    media: MediaFile,
    source: Arc<HttpRangeSource>,
    label: String,
    stats: UrlPlaybackStats,
}

impl UrlPlayback {
    /// Open with the default HTTP timeout and read cap.
    pub fn open(url: impl Into<String>) -> Result<Self, UrlPlaybackError> {
        Self::open_with_config(url, HttpConfig::default())
    }

    /// Open with explicit HTTP limits. Redirects are followed inside the
    /// range source; `max_read` is clamped to [`nova_source::MAX_READ`].
    pub fn open_with_config(
        url: impl Into<String>,
        http: HttpConfig,
    ) -> Result<Self, UrlPlaybackError> {
        let raw_url = url.into();
        let hint = url_hint(&raw_url);
        let source = Arc::new(HttpRangeSource::open_with_config(raw_url, http)?);
        let label = source.label().to_owned();
        let reader: Arc<dyn ByteSource> = source.clone();
        let factory = move || {
            let reader = SeekableSourceReader::new(Arc::clone(&reader));
            Ok(Box::new(reader) as Box<dyn MediaSource>)
        };
        let media = MediaFile::open_with_source(hint, factory)?;
        Ok(Self {
            media,
            source,
            label,
            stats: UrlPlaybackStats::default(),
        })
    }

    /// Redacted `scheme://host` label, safe for logs and UI.
    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn tracks(&self) -> &[Track] {
        self.media.tracks()
    }

    pub fn chapters(&self) -> &[MediaChapter] {
        self.media.chapters()
    }

    /// Container duration in seconds when declared.
    pub fn duration_seconds(&self) -> Option<f64> {
        self.media.duration_seconds()
    }

    /// Next decoded output in ascending PTS order.
    pub fn next_output(&mut self) -> Result<Option<MediaOutput>, UrlPlaybackError> {
        match self.media.next_output() {
            Ok(Some(output)) => {
                self.stats.record(&output);
                Ok(Some(output))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                self.stats.decode_errors += 1;
                Err(error.into())
            }
        }
    }

    /// Accurate seek. The first output afterwards is at/after the target; the
    /// returned outcome reports where it actually landed.
    pub fn seek(&mut self, position_seconds: f64) -> Result<SeekOutcome, UrlPlaybackError> {
        match self.media.seek(position_seconds) {
            Ok(outcome) => {
                self.stats.last_seek = Some(outcome);
                Ok(outcome)
            }
            Err(error) => {
                self.stats.seek_errors += 1;
                Err(error.into())
            }
        }
    }

    pub fn stats(&self) -> UrlPlaybackStats {
        self.stats
    }

    /// Cancel in-flight range reads and every future read on this session.
    pub fn cancel(&self) {
        self.source.cancel();
    }
}

impl std::fmt::Debug for UrlPlayback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UrlPlayback")
            .field("label", &self.label)
            .field("duration_seconds", &self.media.duration_seconds())
            .field("stats", &self.stats)
            .finish_non_exhaustive()
    }
}

/// Container extension for the probe hint, ignoring query and fragment.
fn url_hint(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    let name = url.path_segments()?.next_back()?;
    let extension = Path::new(name).extension()?.to_str()?;
    if extension.is_empty() {
        None
    } else {
        Some(extension.to_ascii_lowercase())
    }
}

#[cfg(test)]
mod tests {
    use super::url_hint;

    #[test]
    fn hint_uses_the_path_extension() {
        assert_eq!(
            url_hint("https://example.com/media/movie.MP4?token=.mkv#part").as_deref(),
            Some("mp4")
        );
        assert_eq!(
            url_hint("http://127.0.0.1:8099/a/b.mkv").as_deref(),
            Some("mkv")
        );
        assert_eq!(url_hint("https://example.com/stream"), None);
        assert_eq!(url_hint("https://example.com/trailing/"), None);
        assert_eq!(url_hint("not a url"), None);
    }
}
