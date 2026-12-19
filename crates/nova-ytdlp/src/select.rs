//! Format selection: turn validated metadata into tracks for playback.

use std::cmp::Ordering;
use std::fmt;

use crate::error::YtdlpError;
use crate::headers::Headers;
use crate::json::{Format, VideoInfo};
use crate::urls::StreamUrl;

/// Which advertised format to use.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FormatSelection {
    /// Best video, plus best audio when the video is not muxed.
    #[default]
    Best,
    /// Best video at or below this height, plus best audio when needed.
    MaxHeight(u32),
    /// Best audio-only format.
    AudioOnly,
    /// An exact format ID that already carries audio (progressive or audio-only).
    Format(String),
}

/// A resolved track to hand to the URL playback layer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
}

/// One direct media URL with the metadata needed to open it.
#[derive(Clone, PartialEq)]
pub struct Track {
    pub kind: TrackKind,
    pub format_id: String,
    pub video_codec: Option<String>,
    pub audio_codec: Option<String>,
    pub container: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<f64>,
    /// Total average bitrate in kbps, when known.
    pub bitrate_kbps: Option<f64>,
    pub language: Option<String>,
    pub sample_rate_hz: Option<u32>,
    pub channels: Option<u32>,
    pub filesize: Option<u64>,
    url: StreamUrl,
    headers: Headers,
}

impl Track {
    /// The direct media URL. Do not log it.
    pub fn url(&self) -> &StreamUrl {
        &self.url
    }

    /// Headers required for the request. Values are not logged.
    pub fn headers(&self) -> &Headers {
        &self.headers
    }

    pub fn has_video(&self) -> bool {
        self.video_codec.is_some()
    }

    pub fn has_audio(&self) -> bool {
        self.audio_codec.is_some()
    }
}

impl fmt::Debug for Track {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Track")
            .field("kind", &self.kind)
            .field("format_id", &self.format_id)
            .field("video_codec", &self.video_codec)
            .field("audio_codec", &self.audio_codec)
            .field("container", &self.container)
            .field("width", &self.width)
            .field("height", &self.height)
            .field("fps", &self.fps)
            .field("bitrate_kbps", &self.bitrate_kbps)
            .field("language", &self.language)
            .field("sample_rate_hz", &self.sample_rate_hz)
            .field("channels", &self.channels)
            .field("filesize", &self.filesize)
            .field("url", &self.url)
            .field("headers", &self.headers)
            .finish()
    }
}

impl Track {
    fn from_format(format: &Format, kind: TrackKind) -> Self {
        Self {
            kind,
            format_id: format.format_id.clone(),
            video_codec: format.video_codec.clone(),
            audio_codec: format.audio_codec.clone(),
            container: format.container.clone(),
            width: format.width,
            height: format.height,
            fps: format.fps,
            bitrate_kbps: match kind {
                TrackKind::Audio => format.audio_bitrate_kbps.or(format.total_bitrate_kbps),
                TrackKind::Video => format.total_bitrate_kbps,
            },
            language: format.language.clone(),
            sample_rate_hz: format.sample_rate_hz,
            channels: format.channels,
            filesize: format.filesize.or(format.filesize_approx),
            url: format.url().clone(),
            headers: format.headers().clone(),
        }
    }
}

/// Metadata plus direct tracks for one video.
#[derive(Clone, PartialEq)]
pub struct ResolvedStream {
    pub title: String,
    pub duration_secs: Option<f64>,
    pub is_live: bool,
    /// Video first, then its audio track when the video is not muxed.
    pub tracks: Vec<Track>,
}

impl ResolvedStream {
    /// Whether any track carries audio (a muxed video track counts).
    pub fn has_audio(&self) -> bool {
        self.tracks.iter().any(Track::has_audio)
    }

    /// The video track, if the selection includes video.
    pub fn video_track(&self) -> Option<&Track> {
        self.tracks
            .iter()
            .find(|track| track.kind == TrackKind::Video)
    }

    /// A separate audio track. A muxed video track is not returned here; use
    /// [`Self::has_audio`] to detect audio inside the video track.
    pub fn audio_track(&self) -> Option<&Track> {
        self.tracks
            .iter()
            .find(|track| track.kind == TrackKind::Audio)
    }
}

impl fmt::Debug for ResolvedStream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ResolvedStream")
            .field("title", &self.title)
            .field("duration_secs", &self.duration_secs)
            .field("is_live", &self.is_live)
            .field("tracks", &self.tracks)
            .finish()
    }
}

/// Select tracks from already-parsed metadata without invoking yt-dlp again.
pub fn select_stream(
    info: &VideoInfo,
    selection: FormatSelection,
) -> Result<ResolvedStream, YtdlpError> {
    // Handle exact format-ID lookup before the global playable-formats check so
    // callers distinguish an unknown ID (`FormatNotFound`) from a known but
    // unplayable format (`DrmProtected` / `FormatUnavailable`).
    if let FormatSelection::Format(format_id) = selection {
        let format = info
            .formats
            .iter()
            .find(|format| format.format_id == format_id)
            .ok_or(YtdlpError::FormatNotFound)?;
        if format.has_drm {
            return Err(YtdlpError::DrmProtected);
        }
        if !format.is_playable() {
            return Err(YtdlpError::FormatUnavailable);
        }
        if !format.has_audio() {
            return Err(YtdlpError::FormatHasNoAudio);
        }
        let kind = if format.has_video() {
            TrackKind::Video
        } else {
            TrackKind::Audio
        };
        return Ok(ResolvedStream {
            title: info.display_title().to_owned(),
            duration_secs: info.duration_secs,
            is_live: info.is_live,
            tracks: vec![Track::from_format(format, kind)],
        });
    }

    let usable: Vec<&Format> = info.playable_formats().collect();
    if usable.is_empty() {
        let non_storyboard: Vec<&Format> = info
            .formats
            .iter()
            .filter(|format| !format.is_storyboard && (format.has_video() || format.has_audio()))
            .collect();
        return if !non_storyboard.is_empty() && non_storyboard.iter().all(|format| format.has_drm) {
            Err(YtdlpError::DrmProtected)
        } else {
            Err(YtdlpError::NoPlayableFormats)
        };
    }

    let tracks = match selection {
        FormatSelection::AudioOnly => {
            let audio = usable
                .iter()
                .copied()
                .filter(|format| format.has_audio() && !format.has_video())
                .max_by(|a, b| audio_order(a, b))
                .ok_or(YtdlpError::NoAudioFormat)?;
            vec![Track::from_format(audio, TrackKind::Audio)]
        }
        FormatSelection::Format(_) => unreachable!("handled above"),
        FormatSelection::Best | FormatSelection::MaxHeight(_) => {
            let max_height = match selection {
                FormatSelection::MaxHeight(height) => Some(height),
                _ => None,
            };
            let videos: Vec<&Format> = usable
                .iter()
                .copied()
                .filter(|format| format.has_video())
                .collect();
            let Some(video) = pick_video(&videos, max_height)? else {
                let audio = usable
                    .iter()
                    .copied()
                    .filter(|format| format.has_audio() && !format.has_video())
                    .max_by(|a, b| audio_order(a, b))
                    .ok_or(YtdlpError::NoPlayableFormats)?;
                return Ok(ResolvedStream {
                    title: info.display_title().to_owned(),
                    duration_secs: info.duration_secs,
                    is_live: info.is_live,
                    tracks: vec![Track::from_format(audio, TrackKind::Audio)],
                });
            };
            let mut tracks = vec![Track::from_format(video, TrackKind::Video)];
            if !video.has_audio() {
                // Only attach an audio-only companion track, never a second muxed video stream.
                if let Some(audio) = usable
                    .iter()
                    .copied()
                    .filter(|format| format.has_audio() && !format.has_video())
                    .max_by(|a, b| audio_order(a, b))
                {
                    tracks.push(Track::from_format(audio, TrackKind::Audio));
                }
            }
            tracks
        }
    };

    Ok(ResolvedStream {
        title: info.display_title().to_owned(),
        duration_secs: info.duration_secs,
        is_live: info.is_live,
        tracks,
    })
}

fn pick_video<'a>(
    videos: &[&'a Format],
    max_height: Option<u32>,
) -> Result<Option<&'a Format>, YtdlpError> {
    if videos.is_empty() {
        return Ok(None);
    }
    let candidates: Vec<&Format> = match max_height {
        Some(height) => videos
            .iter()
            .copied()
            .filter(|format| format.height.is_some_and(|actual| actual <= height))
            .collect(),
        None => videos.to_vec(),
    };
    if candidates.is_empty() {
        return Err(YtdlpError::NoFormatAtHeight);
    }
    Ok(candidates.into_iter().max_by(|a, b| video_order(a, b)))
}

fn video_order(a: &Format, b: &Format) -> Ordering {
    a.height
        .unwrap_or(0)
        .cmp(&b.height.unwrap_or(0))
        .then_with(|| number_order(a.fps, b.fps))
        .then_with(|| a.has_audio().cmp(&b.has_audio()))
        .then_with(|| number_order(a.total_bitrate_kbps, b.total_bitrate_kbps))
        .then_with(|| a.filesize.unwrap_or(0).cmp(&b.filesize.unwrap_or(0)))
        .then_with(|| b.format_id.cmp(&a.format_id))
}

fn audio_order(a: &Format, b: &Format) -> Ordering {
    (a.has_audio() && !a.has_video())
        .cmp(&(b.has_audio() && !b.has_video()))
        .then_with(|| number_order(a.audio_bitrate_kbps, b.audio_bitrate_kbps))
        .then_with(|| number_order(a.total_bitrate_kbps, b.total_bitrate_kbps))
        .then_with(|| a.channels.unwrap_or(0).cmp(&b.channels.unwrap_or(0)))
        .then_with(|| b.format_id.cmp(&a.format_id))
}

fn number_order(a: Option<f64>, b: Option<f64>) -> Ordering {
    a.unwrap_or(0.0).total_cmp(&b.unwrap_or(0.0))
}

#[cfg(test)]
mod tests {
    use super::{select_stream, FormatSelection, TrackKind};
    use crate::error::YtdlpError;
    use crate::json::parse_metadata;

    fn info(json: &str) -> crate::json::VideoInfo {
        parse_metadata(json).unwrap()
    }

    fn basic() -> crate::json::VideoInfo {
        info(include_str!("../tests/fixtures/basic.json"))
    }

    #[test]
    fn best_prefers_video_and_pairs_missing_audio() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(&basic(), FormatSelection::Best).unwrap();
        assert_eq!(stream.tracks.len(), 2);
        assert_eq!(stream.tracks[0].kind, TrackKind::Video);
        assert_eq!(stream.tracks[0].format_id, "137");
        assert!(!stream.tracks[0].has_audio());
        assert_eq!(stream.tracks[1].kind, TrackKind::Audio);
        assert_eq!(stream.tracks[1].format_id, "140");
        assert!(stream.has_audio());
        assert!(stream.video_track().is_some());
        assert!(stream.audio_track().is_some());
    }

    #[test]
    fn companion_audio_never_selects_muxed_video_format() {
        std::env::set_var("NOVA_MUTE", "1");
        let video_plus_muxed = info(
            r#"{"formats":[
                {"format_id":"137","url":"https://e.test/v1080","protocol":"https","vcodec":"h264","acodec":"none","height":1080},
                {"format_id":"18","url":"https://e.test/v360","protocol":"https","vcodec":"h264","acodec":"aac","height":360}
            ]}"#,
        );
        let stream = select_stream(&video_plus_muxed, FormatSelection::Best).unwrap();
        assert_eq!(stream.tracks.len(), 1);
        assert_eq!(stream.tracks[0].kind, TrackKind::Video);
        assert_eq!(stream.tracks[0].format_id, "137");
        assert!(stream.audio_track().is_none());
    }

    #[test]
    fn max_height_never_selects_above_the_cap() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(&basic(), FormatSelection::MaxHeight(720)).unwrap();
        assert_eq!(stream.tracks.len(), 1);
        assert_eq!(stream.tracks[0].format_id, "18");
        assert_eq!(stream.tracks[0].height, Some(360));
        assert!(stream.tracks[0].has_audio());
    }

    #[test]
    fn max_height_reports_when_nothing_fits() {
        std::env::set_var("NOVA_MUTE", "1");
        assert!(matches!(
            select_stream(&basic(), FormatSelection::MaxHeight(240)),
            Err(YtdlpError::NoFormatAtHeight)
        ));
    }

    #[test]
    fn audio_only_requires_an_audio_only_format() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(&basic(), FormatSelection::AudioOnly).unwrap();
        assert_eq!(stream.tracks.len(), 1);
        assert_eq!(stream.tracks[0].kind, TrackKind::Audio);
        assert_eq!(stream.tracks[0].format_id, "140");
        assert_eq!(stream.tracks[0].sample_rate_hz, Some(44_100));
        assert_eq!(stream.tracks[0].channels, Some(2));
        assert!(select_stream(
            &info(include_str!("../tests/fixtures/dash.json")),
            FormatSelection::AudioOnly
        )
        .is_ok());
    }

    #[test]
    fn audio_only_error_when_muxed_only() {
        std::env::set_var("NOVA_MUTE", "1");
        let only_muxed = info(
            r#"{"formats":[{"format_id":"1","url":"https://e.test/v","protocol":"https","vcodec":"h264","acodec":"aac","height":720}]}"#,
        );
        assert!(matches!(
            select_stream(&only_muxed, FormatSelection::AudioOnly),
            Err(YtdlpError::NoAudioFormat)
        ));
    }

    #[test]
    fn exact_format_is_honored_even_when_no_formats_are_playable() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(&basic(), FormatSelection::Format("18".into())).unwrap();
        assert_eq!(stream.tracks.len(), 1);
        assert_eq!(stream.tracks[0].format_id, "18");
        assert!(stream.tracks[0].has_audio());

        assert!(matches!(
            select_stream(&basic(), FormatSelection::Format("137".into())),
            Err(YtdlpError::FormatHasNoAudio)
        ));
        assert!(matches!(
            select_stream(&basic(), FormatSelection::Format("hls-720".into())),
            Err(YtdlpError::FormatUnavailable)
        ));
        assert!(matches!(
            select_stream(&basic(), FormatSelection::Format("missing".into())),
            Err(YtdlpError::FormatNotFound)
        ));

        let hls_only = info(include_str!("../tests/fixtures/hls.json"));
        assert!(matches!(
            select_stream(&hls_only, FormatSelection::Format("missing".into())),
            Err(YtdlpError::FormatNotFound)
        ));
        assert!(matches!(
            select_stream(&hls_only, FormatSelection::Format("hls-720".into())),
            Err(YtdlpError::FormatUnavailable)
        ));
    }

    #[test]
    fn drm_and_hls_only_metadata_report_precise_errors() {
        std::env::set_var("NOVA_MUTE", "1");
        assert!(matches!(
            select_stream(
                &info(include_str!("../tests/fixtures/drm.json")),
                FormatSelection::Best
            ),
            Err(YtdlpError::DrmProtected)
        ));
        assert!(matches!(
            select_stream(
                &info(include_str!("../tests/fixtures/hls.json")),
                FormatSelection::Best
            ),
            Err(YtdlpError::NoPlayableFormats)
        ));

        // Mixed unplayable non-DRM (HLS) + DRM must report NoPlayableFormats rather than blaming DRM alone.
        let mixed = info(
            r#"{"formats":[
                {"format_id":"hls","url":"https://e.test/m.m3u8","protocol":"m3u8_native","vcodec":"h264","acodec":"aac"},
                {"format_id":"drm","url":"https://e.test/d.mp4","protocol":"https","vcodec":"h264","acodec":"aac","has_drm":true}
            ]}"#,
        );
        assert!(matches!(
            select_stream(&mixed, FormatSelection::Best),
            Err(YtdlpError::NoPlayableFormats)
        ));
    }

    #[test]
    fn dash_metadata_returns_two_tracks() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(
            &info(include_str!("../tests/fixtures/dash.json")),
            FormatSelection::Best,
        )
        .unwrap();
        assert_eq!(stream.tracks.len(), 2);
        assert_eq!(stream.tracks[0].kind, TrackKind::Video);
        assert_eq!(stream.tracks[0].format_id, "137");
        assert_eq!(stream.tracks[1].kind, TrackKind::Audio);
        assert_eq!(stream.tracks[1].format_id, "140");
    }

    #[test]
    fn audio_only_metadata_falls_back_to_audio_for_best() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(
            &info(include_str!("../tests/fixtures/audio.json")),
            FormatSelection::Best,
        )
        .unwrap();
        assert_eq!(stream.tracks.len(), 1);
        assert_eq!(stream.tracks[0].kind, TrackKind::Audio);
        assert_eq!(stream.tracks[0].format_id, "140");
    }

    #[test]
    fn selection_debug_never_leaks_stream_urls() {
        std::env::set_var("NOVA_MUTE", "1");
        let stream = select_stream(&basic(), FormatSelection::Best).unwrap();
        let debug = format!("{stream:?}");
        assert!(!debug.contains("SECRET"));
        assert!(!debug.contains("token="));
        assert!(debug.contains("cdn.fixture.test/…"));
    }
}
