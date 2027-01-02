//! Speaker embeddings (feature `streaming`): sherpa-onnx's speaker
//! embedding extractor, through the same runtime-loaded libraries as
//! [`crate::streaming`]. A clip of speech becomes a vector; two clips of
//! the same voice have vectors pointing the same way ([`cosine`] near 1),
//! other voices don't. Jarvis enrolls the user once and checks every wake
//! against it.
//!
//! ```no_run
//! # fn main() -> vibe_voice::Result<()> {
//! use vibe_voice::speaker_id::{SpeakerEmbedder, cosine};
//! let model = vibe_voice::models::EarsModel::SpeakerCampplus.file()?;
//! let e = SpeakerEmbedder::new(&model)?;
//! let a = e.embed(&[0.0; 32000])?;
//! let b = e.embed(&[0.0; 32000])?;
//! println!("{:.2}", cosine(&a, &b));
//! # Ok(()) }
//! ```

use std::ffi::c_char;
use std::path::Path;
use std::sync::OnceLock;

use crate::error::{Result, VoiceError};
use crate::recording::SAMPLE_RATE;
use crate::streaming::cstring;
use crate::streaming::sys::OnlineStream;

/// `SpeakerEmbeddingExtractorConfig` in sherpa-onnx v2.0.4's `c-api.h`.
#[repr(C)]
struct ExtractorConfig {
    model: *const c_char,
    num_threads: i32,
    debug: i32,
    provider: *const c_char,
}

#[repr(C)]
struct Extractor {
    _private: [u8; 0],
}

type Ex = *const Extractor;
type Stream = *const OnlineStream;

struct Api {
    create: unsafe extern "C" fn(*const ExtractorConfig) -> Ex,
    destroy: unsafe extern "C" fn(Ex),
    dim: unsafe extern "C" fn(Ex) -> i32,
    create_stream: unsafe extern "C" fn(Ex) -> Stream,
    destroy_stream: unsafe extern "C" fn(Stream),
    accept: unsafe extern "C" fn(Stream, i32, *const f32, i32),
    input_finished: unsafe extern "C" fn(Stream),
    is_ready: unsafe extern "C" fn(Ex, Stream) -> i32,
    compute: unsafe extern "C" fn(Ex, Stream) -> *const f32,
    free: unsafe extern "C" fn(*const f32),
}

fn load_api() -> std::result::Result<Api, String> {
    let lib = &crate::streaming::libs()?.lib;
    macro_rules! sym {
        ($name:literal) => {
            // SAFETY: the signatures are sherpa-onnx-sys 2.0.4's, the
            // version build.rs ships.
            *unsafe { lib.get($name) }
                .map_err(|e| format!("{}: {e}", String::from_utf8_lossy($name)))?
        };
    }
    Ok(Api {
        create: sym!(b"SherpaOnnxCreateSpeakerEmbeddingExtractor\0"),
        destroy: sym!(b"SherpaOnnxDestroySpeakerEmbeddingExtractor\0"),
        dim: sym!(b"SherpaOnnxSpeakerEmbeddingExtractorDim\0"),
        create_stream: sym!(b"SherpaOnnxSpeakerEmbeddingExtractorCreateStream\0"),
        destroy_stream: sym!(b"SherpaOnnxDestroyOnlineStream\0"),
        accept: sym!(b"SherpaOnnxOnlineStreamAcceptWaveform\0"),
        input_finished: sym!(b"SherpaOnnxOnlineStreamInputFinished\0"),
        is_ready: sym!(b"SherpaOnnxSpeakerEmbeddingExtractorIsReady\0"),
        compute: sym!(b"SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding\0"),
        free: sym!(b"SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding\0"),
    })
}

fn api() -> Result<&'static Api> {
    static API: OnceLock<std::result::Result<Api, String>> = OnceLock::new();
    API.get_or_init(load_api)
        .as_ref()
        .map_err(|e| VoiceError::Local(format!("speaker verification is unavailable: {e}")))
}

/// Whether the speaker embedding functions can be loaded.
pub fn check() -> Result<()> {
    api().map(|_| ())
}

/// A loaded speaker embedding model.
pub struct SpeakerEmbedder {
    api: &'static Api,
    ptr: Ex,
    dim: usize,
}

// SAFETY: sherpa-onnx's extractor is safe to share between threads for
// distinct streams (its own Rust bindings declare the same); each
// `embed` makes its own stream.
unsafe impl Send for SpeakerEmbedder {}
unsafe impl Sync for SpeakerEmbedder {}

impl Drop for SpeakerEmbedder {
    fn drop(&mut self) {
        // SAFETY: created by `create`, destroyed once.
        unsafe { (self.api.destroy)(self.ptr) }
    }
}

impl std::fmt::Debug for SpeakerEmbedder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SpeakerEmbedder")
            .field("dim", &self.dim)
            .finish_non_exhaustive()
    }
}

/// Shortest clip that gives a usable embedding.
pub const MIN_SAMPLES: usize = SAMPLE_RATE as usize / 2;

impl SpeakerEmbedder {
    /// Loads the `.onnx` model at `model`.
    pub fn new(model: &Path) -> Result<Self> {
        if !model.is_file() {
            return Err(VoiceError::Config(format!(
                "no speaker model at {}",
                model.display()
            )));
        }
        let started = std::time::Instant::now();
        let path = cstring(model)?;
        let api = api()?;
        let config = ExtractorConfig {
            model: path.as_ptr(),
            num_threads: 1,
            debug: 0,
            provider: c"cpu".as_ptr(),
        };
        // SAFETY: the pointers outlive the call.
        let ptr = unsafe { (api.create)(&config) };
        if ptr.is_null() {
            return Err(VoiceError::Local(format!(
                "could not load the speaker model {}",
                model.display()
            )));
        }
        // SAFETY: a valid extractor.
        let dim = unsafe { (api.dim)(ptr) }.max(0) as usize;
        log::info!(
            "speaker: loaded {} in {:?} (dim {dim})",
            model.display(),
            started.elapsed()
        );
        Ok(Self { api, ptr, dim })
    }

    /// The embeddings' length.
    pub fn dim(&self) -> usize {
        self.dim
    }

    /// The embedding of 16 kHz mono `samples` (at least [`MIN_SAMPLES`]).
    pub fn embed(&self, samples: &[f32]) -> Result<Vec<f32>> {
        if samples.len() < MIN_SAMPLES {
            return Err(VoiceError::Local(
                "too little audio for a voice check".into(),
            ));
        }
        let api = self.api;
        // SAFETY: valid extractor; the stream is created and destroyed
        // here; `samples` outlives the call; the embedding holds `dim`
        // floats and is freed once.
        unsafe {
            let s = (api.create_stream)(self.ptr);
            if s.is_null() {
                return Err(VoiceError::Local("could not start a voice check".into()));
            }
            (api.accept)(
                s,
                SAMPLE_RATE as i32,
                samples.as_ptr(),
                samples.len() as i32,
            );
            (api.input_finished)(s);
            let out = if (api.is_ready)(self.ptr, s) == 0 {
                Err(VoiceError::Local(
                    "too little audio for a voice check".into(),
                ))
            } else {
                let v = (api.compute)(self.ptr, s);
                if v.is_null() {
                    Err(VoiceError::Local("the voice check failed".into()))
                } else {
                    let e = std::slice::from_raw_parts(v, self.dim).to_vec();
                    (api.free)(v);
                    Ok(e)
                }
            };
            (api.destroy_stream)(s);
            out
        }
    }
}

/// Cosine similarity of two embeddings (0 when either is empty or zero,
/// or their lengths differ).
pub fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f64, 0.0f64, 0.0f64);
    for (x, y) in a.iter().zip(b) {
        dot += f64::from(*x) * f64::from(*y);
        na += f64::from(*x) * f64::from(*x);
        nb += f64::from(*y) * f64::from(*y);
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    (dot / (na.sqrt() * nb.sqrt())) as f32
}

/// The mean of unit-length copies of `embeddings`, made unit length: one
/// voiceprint from several clips.
pub fn average(embeddings: &[Vec<f32>]) -> Vec<f32> {
    let Some(first) = embeddings.first() else {
        return Vec::new();
    };
    let mut sum = vec![0.0f64; first.len()];
    for e in embeddings.iter().filter(|e| e.len() == first.len()) {
        let n = e.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>().sqrt();
        if n == 0.0 {
            continue;
        }
        for (s, v) in sum.iter_mut().zip(e) {
            *s += f64::from(*v) / n;
        }
    }
    let n = sum.iter().map(|v| v * v).sum::<f64>().sqrt();
    if n == 0.0 {
        return vec![0.0; first.len()];
    }
    sum.iter().map(|v| (v / n) as f32).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cosine_and_average() {
        assert!((cosine(&[1.0, 0.0], &[2.0, 0.0]) - 1.0).abs() < 1e-6);
        assert!(cosine(&[1.0, 0.0], &[0.0, 3.0]).abs() < 1e-6);
        assert_eq!(cosine(&[1.0], &[1.0, 2.0]), 0.0);
        assert_eq!(cosine(&[0.0, 0.0], &[1.0, 2.0]), 0.0);
        let avg = average(&[vec![2.0, 0.0], vec![0.0, 5.0]]);
        let h = std::f32::consts::FRAC_1_SQRT_2;
        assert!((avg[0] - h).abs() < 1e-6 && (avg[1] - h).abs() < 1e-6);
        assert!(average(&[]).is_empty());
    }

    #[test]
    fn a_missing_model_is_a_config_error() {
        assert!(matches!(
            SpeakerEmbedder::new(Path::new("/nonexistent/model.onnx")),
            Err(VoiceError::Config(_))
        ));
    }
}
