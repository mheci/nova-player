use std::fmt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AudioError {
    NoDevice,
    Device(String),
    Format(String),
    Resampler(String),
    InvalidConfig(String),
    /// `AudioOutput::start()` was called before the prefill target was reached.
    NotPrefilled,
    /// A ring/resampler reset was attempted while the device callback was live.
    NotPaused,
    Headless,
}

impl fmt::Display for AudioError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            AudioError::NoDevice => write!(f, "no output audio device available"),
            AudioError::Device(s) => write!(f, "audio device error: {s}"),
            AudioError::Format(s) => write!(f, "unsupported audio format: {s}"),
            AudioError::Resampler(s) => write!(f, "resampler error: {s}"),
            AudioError::InvalidConfig(s) => write!(f, "invalid audio config: {s}"),
            AudioError::NotPrefilled => {
                write!(f, "output started before prefill target was reached")
            }
            AudioError::NotPaused => write!(f, "output is still playing; pause before clearing"),
            AudioError::Headless => write!(f, "headless mode: no device"),
        }
    }
}

impl std::error::Error for AudioError {}
