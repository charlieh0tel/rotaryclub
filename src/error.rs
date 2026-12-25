use thiserror::Error;

#[derive(Error, Debug)]
pub enum RdfError {
    #[error("Audio device error: {0}")]
    AudioDevice(String),

    #[error("Audio stream error: {0}")]
    AudioStream(String),

    #[error("Filter design failed: {0}")]
    FilterDesign(String),

    #[error("Configuration error: {0}")]
    Config(String),

    #[error("WAV read error: {0}")]
    Wav(#[from] hound::Error),

    #[error("Unsupported WAV file: {0}")]
    UnsupportedWav(String),
}

pub type Result<T> = std::result::Result<T, RdfError>;
