use std::fmt;

#[derive(Debug)]
pub enum MediaError {
    Io(std::io::Error),
    Container(String),
    Bitstream(String),
    Decode(String),
    Unsupported(String),
}

impl fmt::Display for MediaError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            MediaError::Io(e) => write!(f, "io: {e}"),
            MediaError::Container(s) => write!(f, "container: {s}"),
            MediaError::Bitstream(s) => write!(f, "bitstream: {s}"),
            MediaError::Decode(s) => write!(f, "decode: {s}"),
            MediaError::Unsupported(s) => write!(f, "unsupported: {s}"),
        }
    }
}

impl std::error::Error for MediaError {}

impl From<std::io::Error> for MediaError {
    fn from(e: std::io::Error) -> Self {
        MediaError::Io(e)
    }
}
