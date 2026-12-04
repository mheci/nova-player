//! Windows D3D11VA hardware video decode spike for Nova.
//!
//! This crate talks to D3D11/DXVA directly through the `windows` crate. It
//! never links FFmpeg, mpv, or a C codec library, and it does not convert
//! colour on the CPU: decoded pictures stay NV12 textures on the GPU.
//!
//! H.264 and HEVC are decoded end-to-end for progressive 8-bit 4:2:0 streams
//! with short slice control. Interlaced/MBAFF, long-term references, HEVC SPS
//! RPS tables, tiles, scaling lists and 10-bit input are rejected with typed
//! errors. See the crate README for the exact limits.

use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErrorKind {
    Unsupported,
    Device,
    Bitstream,
    Decode,
}

#[derive(Debug, Clone)]
pub struct Error {
    kind: ErrorKind,
    message: String,
}

impl Error {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
        }
    }

    pub fn unsupported(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Unsupported, message)
    }

    pub fn device(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Device, message)
    }

    pub fn bitstream(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Bitstream, message)
    }

    pub fn decode(message: impl Into<String>) -> Self {
        Self::new(ErrorKind::Decode, message)
    }

    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    pub fn message(&self) -> &str {
        &self.message
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

pub type Result<T> = std::result::Result<T, Error>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Codec {
    H264,
    Hevc,
}

/// What `HwDecoder::probe` found on this machine. A negative result is data,
/// not an error: unsupported profiles come back as `Err(Unsupported)`.
#[derive(Clone, Debug)]
pub struct ProbeInfo {
    pub adapter: String,
    pub codec: Codec,
    pub profile: String,
    pub profile_guid: String,
    pub config_count: u32,
    pub config_bitstream_raw: u32,
    pub config_min_render_targets: u16,
    pub nv12_supported: bool,
    pub decoder_created: bool,
    pub texture_width: u32,
    pub texture_height: u32,
    pub shared_handle: bool,
    pub texture_bind_flags: u32,
    pub texture_misc_flags: u32,
}

/// One decoded picture. `slot` selects the array slice in the decoder-owned
/// NV12 texture. The frame holds a lease on that slot until it is dropped, so
/// the decoder never writes over a picture the caller still owns. Read it (or
/// wrap it) while the lease is alive.
#[derive(Debug)]
pub struct DecodedFrame {
    pub pts: i64,
    pub slot: u32,
    pub width: u32,
    pub height: u32,
    #[cfg(windows)]
    pub(crate) _lease: Option<d3d11::FrameLease>,
}

/// Visible luma plane copied back for verification only.
#[derive(Clone, Debug)]
pub struct LumaPlane {
    pub width: usize,
    pub height: usize,
    pub data: Vec<u8>,
    pub min: u8,
    pub max: u8,
    pub mean: f64,
    pub hash: u64,
}

#[cfg(windows)]
mod bitstream;
#[cfg(windows)]
mod d3d11;
#[cfg(windows)]
mod dxva;
#[cfg(windows)]
mod hevc;

#[cfg(windows)]
pub use d3d11::HwDecoder;

#[cfg(not(windows))]
mod stub;
#[cfg(not(windows))]
pub use stub::HwDecoder;
