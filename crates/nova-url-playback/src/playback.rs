use std::collections::VecDeque;
use std::io;
use std::sync::{Arc, Mutex};

use nova_media::{MediaChapter, MediaError, MediaFile, MediaOutput, SeekOutcome, Track, TrackKind};
use nova_source::{ByteSource, HttpConfig, HttpRangeSource, SourceError};

use crate::error::UrlPlaybackError;

const SEEK_TARGET_EPSILON_SECONDS: f64 = 1e-4;

/// Shareable handle able to abort blocked HTTP range reads from another thread
/// while [`UrlPlayback::next_output`] or [`UrlPlayback::seek`] holds `&mut UrlPlayback`.
#[derive(Clone)]
pub struct UrlCancelHandle {
    source: Arc<HttpRangeSource>,
}

impl UrlCancelHandle {
    /// Cancel any in-flight HTTP range request and every future read on the session.
    pub fn cancel(&self) {
        self.source.cancel();
    }

    /// Whether cancellation has been requested.
    pub fn is_cancelled(&self) -> bool {
        self.source.is_cancelled()
    }
}

impl std::fmt::Debug for UrlCancelHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UrlCancelHandle")
            .field("label", &self.source.label())
            .field("cancelled", &self.source.is_cancelled())
            .finish()
    }
}

/// Cumulative counters for one [`UrlPlayback`] session.
#[derive(Clone, Copy, Debug, Default)]
pub struct UrlPlaybackStats {
    /// Video frames delivered to the caller via [`UrlPlayback::next_output`].
    pub video_frames: u64,
    /// Audio blocks delivered to the caller via [`UrlPlayback::next_output`].
    pub audio_blocks: u64,
    /// Audio sample frames delivered to the caller via [`UrlPlayback::next_output`].
    pub audio_frames: u64,
    /// Preroll video frames / audio blocks decoded and discarded internally during seeks.
    pub preroll_frames_discarded: u64,
    /// Media/codec decode errors returned by [`UrlPlayback::next_output`] (excludes transport/source errors).
    pub decode_errors: u64,
    /// Transport/HTTP range source errors encountered during [`UrlPlayback::next_output`].
    pub source_errors: u64,
    /// Failed [`UrlPlayback::seek`] calls.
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

/// Adapter around [`HttpRangeSource`] that chunks reads to `source.max_read()`
/// and captures typed [`SourceError`] values before Symphonia converts them to
/// `io::Error` / container errors.
struct TrackedRangeSource {
    inner: Arc<HttpRangeSource>,
    last_error: Mutex<Option<SourceError>>,
}

impl TrackedRangeSource {
    fn new(inner: Arc<HttpRangeSource>) -> Self {
        Self {
            inner,
            last_error: Mutex::new(None),
        }
    }

    fn take_error(&self) -> Option<SourceError> {
        self.last_error.lock().ok().and_then(|mut g| g.take())
    }

    fn clear_error(&self) {
        if let Ok(mut g) = self.last_error.lock() {
            *g = None;
        }
    }
}

fn clone_source_error(err: &SourceError) -> SourceError {
    match err {
        SourceError::Io(e) => SourceError::Io(io::Error::new(e.kind(), e.to_string())),
        SourceError::HttpStatus(code) => SourceError::HttpStatus(*code),
        SourceError::Transport(cat) => SourceError::Transport(cat),
        SourceError::Timeout => SourceError::Timeout,
        SourceError::Cancelled => SourceError::Cancelled,
        SourceError::RedirectLimit => SourceError::RedirectLimit,
        SourceError::RedirectRejected(reason) => SourceError::RedirectRejected(reason),
        SourceError::InvalidUrl => SourceError::InvalidUrl,
        SourceError::UnsupportedScheme => SourceError::UnsupportedScheme,
        SourceError::RangeIgnored => SourceError::RangeIgnored,
        SourceError::RangeMismatch => SourceError::RangeMismatch,
        SourceError::RangeNotSatisfiable => SourceError::RangeNotSatisfiable,
        SourceError::HeaderMismatch => SourceError::HeaderMismatch,
        SourceError::LengthMismatch { expected, actual } => SourceError::LengthMismatch {
            expected: *expected,
            actual: *actual,
        },
        SourceError::ShortBody { expected, received } => SourceError::ShortBody {
            expected: *expected,
            received: *received,
        },
        SourceError::ReadTooLarge { max } => SourceError::ReadTooLarge { max: *max },
        SourceError::OffsetOverflow => SourceError::OffsetOverflow,
        SourceError::Poisoned => SourceError::Poisoned,
        SourceError::FileTruncated => SourceError::FileTruncated,
        SourceError::InvalidFinalLength { current, final_len } => SourceError::InvalidFinalLength {
            current: *current,
            final_len: *final_len,
        },
        SourceError::AlreadyFinalized {
            existing,
            requested,
        } => SourceError::AlreadyFinalized {
            existing: *existing,
            requested: *requested,
        },
        SourceError::FileChanged => SourceError::FileChanged,
        SourceError::InvalidPlaylist(reason) => SourceError::InvalidPlaylist(reason),
        SourceError::PlaylistTooLarge { max } => SourceError::PlaylistTooLarge { max: *max },
    }
}

impl ByteSource for TrackedRangeSource {
    fn len(&self) -> Option<u64> {
        self.inner.len()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize, SourceError> {
        if buf.is_empty() {
            return Ok(0);
        }
        let chunk_cap = self.inner.max_read().max(1);
        let mut total = 0usize;
        while total < buf.len() {
            let step = (buf.len() - total).min(chunk_cap);
            let cur_offset = offset
                .checked_add(total as u64)
                .ok_or(SourceError::OffsetOverflow)?;
            match self
                .inner
                .read_at(cur_offset, &mut buf[total..total + step])
            {
                Ok(0) => break,
                Ok(n) => {
                    total += n;
                    if n < step {
                        break;
                    }
                }
                Err(err) => {
                    if let Ok(mut g) = self.last_error.lock() {
                        *g = Some(clone_source_error(&err));
                    }
                    return Err(err);
                }
            }
        }
        Ok(total)
    }

    fn is_finalized(&self) -> bool {
        self.inner.is_finalized()
    }

    fn cancel(&self) {
        self.inner.cancel();
    }
}

/// A decoded HTTP/URL media session over `nova-source` range reads.
///
/// Open on one thread, grab a [`UrlCancelHandle`] via [`Self::cancel_handle`],
/// then keep the session on the decode worker. `seek` does not fetch the whole
/// resource: it asks the container reader for an accurate position and lets the
/// range source serve only the bytes the demuxer needs.
pub struct UrlPlayback {
    media: MediaFile,
    source: Arc<HttpRangeSource>,
    tracked: Arc<TrackedRangeSource>,
    buffered: VecDeque<MediaOutput>,
    label: String,
    stats: UrlPlaybackStats,
}

impl UrlPlayback {
    /// Open with the default HTTP timeout and read cap.
    pub fn open(url: impl Into<String>) -> Result<Self, UrlPlaybackError> {
        Self::open_with_config(url, HttpConfig::default())
    }

    /// Open rejecting all private, loopback, and link-local IP addresses on initial and redirected hops.
    pub fn open_public(url: impl Into<String>) -> Result<Self, UrlPlaybackError> {
        Self::open_public_with_config(url, HttpConfig::default())
    }

    /// Open with explicit HTTP limits while rejecting all private, loopback, and link-local destinations.
    pub fn open_public_with_config(
        url: impl Into<String>,
        http: HttpConfig,
    ) -> Result<Self, UrlPlaybackError> {
        let source = Arc::new(HttpRangeSource::open_public_with_config(url, http)?);
        Self::from_range_source(source)
    }

    /// Open with explicit HTTP limits. Redirects are followed inside the
    /// range source; `max_read` must be non-zero and is clamped to [`nova_source::MAX_READ`].
    pub fn open_with_config(
        url: impl Into<String>,
        http: HttpConfig,
    ) -> Result<Self, UrlPlaybackError> {
        let source = Arc::new(HttpRangeSource::open_with_config(url, http)?);
        Self::from_range_source(source)
    }

    fn from_range_source(source: Arc<HttpRangeSource>) -> Result<Self, UrlPlaybackError> {
        let hint = source.path_extension();
        let label = source.label().to_owned();
        let tracked = Arc::new(TrackedRangeSource::new(Arc::clone(&source)));
        let byte_source: Arc<dyn ByteSource> = Arc::clone(&tracked) as Arc<dyn ByteSource>;
        let media = match MediaFile::open_arc_source(byte_source, hint.as_deref()) {
            Ok(media) => media,
            Err(media_err) => {
                if let Some(src_err) = tracked.take_error() {
                    return Err(UrlPlaybackError::Source(src_err));
                }
                return Err(UrlPlaybackError::Media(media_err));
            }
        };
        Ok(Self {
            media,
            source,
            tracked,
            buffered: VecDeque::new(),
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

    /// Shareable cancellation handle that can interrupt blocked `next_output` / `seek` calls from another thread.
    pub fn cancel_handle(&self) -> UrlCancelHandle {
        UrlCancelHandle {
            source: Arc::clone(&self.source),
        }
    }

    /// Next decoded output in ascending PTS order.
    pub fn next_output(&mut self) -> Result<Option<MediaOutput>, UrlPlaybackError> {
        if let Some(output) = self.buffered.pop_front() {
            self.stats.record(&output);
            return Ok(Some(output));
        }
        self.tracked.clear_error();
        match self.media.next_output() {
            Ok(Some(output)) => {
                self.stats.record(&output);
                Ok(Some(output))
            }
            Ok(None) => Ok(None),
            Err(error) => {
                if let Some(src_err) = self.tracked.take_error() {
                    self.stats.source_errors += 1;
                    Err(UrlPlaybackError::Source(src_err))
                } else {
                    self.stats.decode_errors += 1;
                    Err(UrlPlaybackError::Media(error))
                }
            }
        }
    }

    /// Accurate seek. The first output afterwards is at/after the target; the
    /// returned outcome reports where it actually landed.
    ///
    /// On failure, the session preserves its prior playback position and buffered outputs.
    pub fn seek(&mut self, position_seconds: f64) -> Result<SeekOutcome, UrlPlaybackError> {
        self.tracked.clear_error();
        let mut outcome = match self.media.seek(position_seconds) {
            Ok(outcome) => outcome,
            Err(error) => {
                self.stats.seek_errors += 1;
                if let Some(src_err) = self.tracked.take_error() {
                    return Err(UrlPlaybackError::Source(src_err));
                }
                return Err(UrlPlaybackError::Media(error));
            }
        };

        // Prune any overlapping pre-target video frame (`pts < position_seconds`)
        // so the first output returned after `seek` is strictly at or after `position_seconds`
        // whenever a frame at/after `position_seconds` exists.
        let mut newly_buffered: VecDeque<MediaOutput> = VecDeque::new();
        let mut extra_discarded = 0usize;
        let mut found_video_at_or_after = false;
        let has_selected_video = self
            .media
            .tracks()
            .iter()
            .any(|t| matches!(t.kind, TrackKind::Video));

        for _ in 0..64 {
            self.tracked.clear_error();
            match self.media.next_output() {
                Ok(Some(out)) => {
                    let pts_sec = output_pts_seconds(&out, self.media.tracks());
                    if matches!(out, MediaOutput::Video(_))
                        && pts_sec + SEEK_TARGET_EPSILON_SECONDS < position_seconds
                    {
                        extra_discarded += 1;
                        continue;
                    }
                    if matches!(out, MediaOutput::Video(_)) {
                        found_video_at_or_after = true;
                    }
                    newly_buffered.push_back(out);
                    if !has_selected_video || found_video_at_or_after {
                        break;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    if let Some(src_err) = self.tracked.take_error() {
                        self.stats.seek_errors += 1;
                        return Err(UrlPlaybackError::Source(src_err));
                    }
                    self.stats.seek_errors += 1;
                    return Err(UrlPlaybackError::Media(MediaError::Seek(err.to_string())));
                }
            }
        }

        outcome.preroll_frames_discarded = outcome
            .preroll_frames_discarded
            .saturating_add(extra_discarded);
        if let Some(first) = newly_buffered.front() {
            let first_sec = output_pts_seconds(first, self.media.tracks());
            outcome.actual_seconds = first_sec;
            outcome.track_id = first.track_id();
            outcome.exact = (first_sec - position_seconds).abs() <= SEEK_TARGET_EPSILON_SECONDS;
        }
        if let Some(v_pts) = newly_buffered.iter().find_map(|o| match o {
            MediaOutput::Video(f) => Some(f.pts),
            _ => None,
        }) {
            outcome.first_video_pts = Some(v_pts);
        }
        if let Some(a_pts) = newly_buffered.iter().find_map(|o| match o {
            MediaOutput::Audio(b) => Some(b.pts),
            _ => None,
        }) {
            outcome.first_audio_pts = Some(a_pts);
        }

        self.buffered = newly_buffered;
        self.stats.preroll_frames_discarded = self
            .stats
            .preroll_frames_discarded
            .saturating_add(outcome.preroll_frames_discarded as u64);
        self.stats.last_seek = Some(outcome);
        Ok(outcome)
    }

    pub fn stats(&self) -> UrlPlaybackStats {
        self.stats
    }

    /// Cancel in-flight range reads and every future read on this session.
    /// Prefer [`Self::cancel_handle`] to cancel from another thread while a read is blocked.
    pub fn cancel(&self) {
        self.source.cancel();
    }
}

fn output_pts_seconds(output: &MediaOutput, tracks: &[Track]) -> f64 {
    let tick = tracks
        .iter()
        .find(|t| t.id == output.track_id())
        .and_then(|t| t.time_base)
        .map_or(0.0, |(n, d)| if d == 0 { 0.0 } else { n as f64 / d as f64 });
    output.pts() as f64 * tick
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
