use symphonia::core::codecs::audio::AudioCodecParameters;

use crate::bitstream::BitstreamFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrackKind {
    Video,
    Audio,
    Subtitle,
    Other,
}

#[derive(Clone, Debug)]
pub struct Track {
    pub id: u32,
    pub kind: TrackKind,
    pub codec: String,
    /// Language tag declared by the container, when available.
    pub language: Option<String>,
    /// Human-readable track title/name declared by the container, when available.
    pub title: Option<String>,
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    /// Decoded bit depth for audio tracks when declared by the container.
    pub bits_per_sample: Option<u32>,
    pub time_base: Option<(u32, u32)>,
    pub extra_data: Option<Vec<u8>>,
    /// Declared by the container/codec config (never guessed from packet bytes).
    pub bitstream_format: Option<BitstreamFormat>,
    /// Container default-track flag.
    pub is_default: bool,
    /// Container forced-track flag (e.g. forced subtitles).
    pub is_forced: bool,
    /// Container commentary-track flag.
    pub is_commentary: bool,
    /// Container hearing-impaired / SDH flag.
    pub is_hearing_impaired: bool,
    /// Full Symphonia audio codec parameters for instantiating pure-Rust decoders.
    pub(crate) audio_params: Option<AudioCodecParameters>,
}
