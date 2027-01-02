//! Push-to-talk voice input for Vibe IDE: microphone capture and
//! speech-to-text. GUI-independent; everything here is blocking or runs on
//! its own threads, so drive it from a background task.
//!
//! ```no_run
//! use vibe_voice::{Recorder, VoiceConfig, transcriber};
//!
//! let rec = Recorder::start(None)?;          // mic button pressed
//! let meter = rec.meter();                   // poll meter.level() for the UI
//! # std::thread::sleep(std::time::Duration::from_secs(2));
//! let audio = rec.stop()?;                   // mic button released
//! // The default is local Whisper (base.en): download it once.
//! vibe_voice::models::ensure(vibe_voice::models::ModelKind::BaseEn, |_, _| {})?;
//! let stt = transcriber(&VoiceConfig::default())?;
//! let text = stt.transcribe(&audio)?;        // background thread: blocks
//! # let _ = (meter, text);
//! # Ok::<(), vibe_voice::VoiceError>(())
//! ```

mod capture;
#[cfg(feature = "cloud")]
pub mod cloud;
mod config;
mod cpal_source;
pub mod dsp;
pub mod elevenlabs;
mod error;
#[cfg(feature = "tts")]
pub mod g2p;
pub mod job;
#[cfg(feature = "streaming")]
pub mod kws;
pub mod live;
pub mod models;
mod recording;
#[cfg(feature = "streaming")]
pub mod speaker_id;
#[cfg(feature = "streaming")]
pub mod streaming;
mod transcribe;
#[cfg(feature = "tts")]
pub mod tts;
#[cfg(feature = "local-whisper")]
mod whisper;

pub use capture::{
    AudioSink, AudioSource, AudioTap, DEFAULT_MAX_DURATION, LevelMeter, Recorder, RecorderOptions,
    SILENT_INPUT_AFTER, SourceHandle, ToneSource, WavSource,
};
#[cfg(feature = "local-whisper")]
pub use config::live_whisper_transcriber;
pub use config::{
    CloudConfig, FinalPass, LiveEngine, OPENAI_KEY_ENV, OPENROUTER_KEY_ENV, VIBE_KEY_ENV,
    VoiceConfig, VoiceProvider, live_whisper_model, local_language, local_model_file,
    resolve_api_key, transcriber, transcriber_with_cancel,
};
pub use cpal_source::{CpalSource, InputDevice, list_input_devices};
pub use error::{Result, VoiceError, silent_input_hint};
pub use recording::{Recording, SAMPLE_RATE, encode_wav_i16};
pub use transcribe::{
    DEFAULT_TIMEOUT, GROQ_BASE_URL, GROQ_MODEL, OPENAI_BASE_URL, OPENAI_MODEL,
    OpenAiCompatTranscriber, Segment, Transcriber,
};
#[cfg(feature = "local-whisper")]
pub use whisper::{WhisperTranscriber, cpu_summary, default_threads};

/// Whether this build includes local Whisper (feature `local-whisper`).
pub const LOCAL_WHISPER: bool = cfg!(feature = "local-whisper");
