//! Error type for capture and transcription.

/// Everything that can go wrong while recording or transcribing.
///
/// The `Display` text is meant to be shown to the user as-is.
#[derive(Debug, thiserror::Error)]
pub enum VoiceError {
    /// The system has no audio input device at all.
    #[error("no microphone found: connect a microphone or enable one in the system sound settings")]
    NoMicrophone,

    /// A specific device was asked for by name but is not present.
    #[error("microphone \"{0}\" not found (it may have been unplugged)")]
    DeviceNotFound(String),

    /// The OS refused microphone access.
    #[error("microphone permission denied: {0}")]
    PermissionDenied(String),

    /// The device is in exclusive use by another application.
    #[error("microphone is busy (another application may be using it)")]
    DeviceBusy,

    /// The device's native sample format is one we do not convert.
    #[error("unsupported microphone sample format: {0}")]
    UnsupportedFormat(String),

    /// Any other audio backend failure.
    #[error("audio error: {0}")]
    Audio(String),

    /// The recording contains no audio.
    #[error("nothing was recorded")]
    EmptyRecording,

    /// The device delivered only exact zeros: what an OS privacy block
    /// (Windows "Let desktop apps access your microphone", macOS) or a
    /// hardware mute looks like.
    #[error(
        "the microphone sent only silence: {}",
        crate::error::silent_input_hint()
    )]
    SilentInput,

    /// A step of the voice pipeline took longer than its limit (it was
    /// cancelled; the app stays usable).
    #[error("{step} timed out after {secs} s")]
    Timeout {
        /// What was running ("Loading the model", ...).
        step: String,
        /// The limit.
        secs: u64,
    },

    /// A bug: a worker panicked or stopped without an answer.
    #[error("internal error: {0}")]
    Internal(String),

    /// No API key is configured for a hosted transcription service.
    #[error(
        "no speech-to-text API key: set the {0} environment variable or add a key in the voice settings"
    )]
    MissingApiKey(String),

    /// The transcription request could not be sent or the response could not be read.
    #[error("transcription request failed: {0}")]
    Http(String),

    /// The transcription service answered with a non-success status.
    #[error("transcription service returned HTTP {status}: {message}")]
    Api {
        /// HTTP status code.
        status: u16,
        /// The service's error message (or a body excerpt).
        message: String,
    },

    /// Cloud live dictation failed (connecting, the key, the session).
    #[error("cloud dictation: {0}")]
    Cloud(String),

    /// Local (whisper.cpp) transcription failed.
    #[error("local transcription failed: {0}")]
    Local(String),

    /// The local Whisper model isn't downloaded yet: offer
    /// [`crate::models::ensure`] ("Download model (141 MB)").
    #[error("the {} speech model isn't downloaded yet ({})", .kind.label(), crate::models::size_label(*.size_bytes))]
    ModelMissing {
        /// The model to download.
        kind: crate::models::ModelKind,
        /// Its download size.
        size_bytes: u64,
    },

    /// Downloading a model failed (network, disk, checksum).
    #[error("model download failed: {0}")]
    Download(String),

    /// A download was cancelled.
    #[error("download cancelled")]
    Cancelled,

    /// The voice settings are invalid or name a provider this build lacks.
    #[error("voice settings: {0}")]
    Config(String),

    /// I/O error (e.g. writing a WAV file).
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

/// What to check when the microphone delivers only digital silence.
pub fn silent_input_hint() -> &'static str {
    if cfg!(windows) {
        "Windows may be blocking it. Turn on Settings \u{2192} Privacy & security \u{2192} \
         Microphone \u{2192} \"Let desktop apps access your microphone\", and check the mic isn't muted"
    } else if cfg!(target_os = "macos") {
        "allow Vibe in System Settings \u{2192} Privacy & Security \u{2192} Microphone, and check the input isn't muted"
    } else {
        "check that the input device is the right one and isn't muted"
    }
}

/// `Result` alias for this crate.
pub type Result<T, E = VoiceError> = std::result::Result<T, E>;
