#[derive(Clone, Debug)]
pub struct Packet {
    pub track_id: u32,
    pub pts: i64,
    /// Packet duration in the track's timebase units.
    pub duration: u64,
    pub data: Vec<u8>,
}
