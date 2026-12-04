use crate::bitstream::BitstreamFormat;

#[derive(Clone, Debug)]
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
    pub width: Option<u16>,
    pub height: Option<u16>,
    pub sample_rate: Option<u32>,
    pub channels: Option<u16>,
    pub time_base: Option<(u32, u32)>,
    pub extra_data: Option<Vec<u8>>,
    /// Declared by the container/codec config (never guessed from packet bytes).
    pub bitstream_format: Option<BitstreamFormat>,
}
