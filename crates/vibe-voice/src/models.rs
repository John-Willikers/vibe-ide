//! Whisper models for local transcription: which ones exist, where they
//! live on disk, and a verified, resumable, cancellable download from the
//! official whisper.cpp repository on Hugging Face.
//!
//! ```no_run
//! use vibe_voice::models::{self, ModelKind};
//!
//! let path = models::ensure(ModelKind::BaseEn, |done, total| {
//!     println!("{done} / {total} bytes");
//! })?;
//! # let _ = path;
//! # Ok::<(), vibe_voice::VoiceError>(())
//! ```

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::error::{Result, VoiceError};

/// Where the ggml models are downloaded from.
pub const MODEL_BASE_URL: &str = "https://huggingface.co/ggerganov/whisper.cpp/resolve/main";

/// Overrides the models directory (tests, portable installs).
pub const MODELS_DIR_ENV: &str = "VIBE_MODELS_DIR";

/// A Whisper model from the whisper.cpp repository. `*En` models are
/// English-only: smaller vocabulary work, better English accuracy at the
/// same size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum ModelKind {
    /// 75 MB, fastest, rougher.
    #[serde(rename = "tiny.en")]
    TinyEn,
    /// 75 MB, multilingual.
    #[serde(rename = "tiny")]
    Tiny,
    /// 141 MB: the default (good dictation accuracy, fast on any CPU).
    #[default]
    #[serde(rename = "base.en")]
    BaseEn,
    /// 141 MB, multilingual.
    #[serde(rename = "base")]
    Base,
    /// 465 MB, more accurate, ~3x slower than base.
    #[serde(rename = "small.en")]
    SmallEn,
    /// 465 MB, multilingual.
    #[serde(rename = "small")]
    Small,
    /// 547 MB, multilingual, near large-v3 quality (quantized q5_0).
    #[serde(rename = "large-v3-turbo-q5_0")]
    LargeV3TurboQ5,
    /// 1.5 GB, multilingual, large-v3 quality (f16): slow on a CPU.
    #[serde(rename = "large-v3-turbo")]
    LargeV3Turbo,
}

impl ModelKind {
    /// Every model, smallest first.
    pub const ALL: [ModelKind; 8] = [
        Self::TinyEn,
        Self::Tiny,
        Self::BaseEn,
        Self::Base,
        Self::SmallEn,
        Self::Small,
        Self::LargeV3TurboQ5,
        Self::LargeV3Turbo,
    ];

    /// whisper.cpp's name, e.g. `base.en` (also the serde form).
    pub fn id(self) -> &'static str {
        match self {
            Self::TinyEn => "tiny.en",
            Self::Tiny => "tiny",
            Self::BaseEn => "base.en",
            Self::Base => "base",
            Self::SmallEn => "small.en",
            Self::Small => "small",
            Self::LargeV3TurboQ5 => "large-v3-turbo-q5_0",
            Self::LargeV3Turbo => "large-v3-turbo",
        }
    }

    /// The model for `id` (`base.en`, ...).
    pub fn from_id(id: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.id() == id)
    }

    /// A name for the settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::TinyEn => "Tiny (English)",
            Self::Tiny => "Tiny (multilingual)",
            Self::BaseEn => "Base (English)",
            Self::Base => "Base (multilingual)",
            Self::SmallEn => "Small (English)",
            Self::Small => "Small (multilingual)",
            Self::LargeV3TurboQ5 => "Large v3 Turbo q5 (multilingual)",
            Self::LargeV3Turbo => "Large v3 Turbo (multilingual)",
        }
    }

    /// `ggml-base.en.bin`.
    pub fn file_name(self) -> String {
        format!("ggml-{}.bin", self.id())
    }

    /// Download URL.
    pub fn url(self) -> String {
        format!("{MODEL_BASE_URL}/{}", self.file_name())
    }

    /// Exact file size in bytes.
    pub fn size_bytes(self) -> u64 {
        self.meta().0
    }

    /// SHA-256 of the file (lowercase hex): the Git LFS object id published
    /// by the Hugging Face repository. tiny.en and base.en were also checked
    /// by downloading and hashing them.
    pub fn sha256(self) -> &'static str {
        self.meta().1
    }

    fn meta(self) -> (u64, &'static str) {
        match self {
            Self::TinyEn => (
                77_704_715,
                "921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f",
            ),
            Self::Tiny => (
                77_691_713,
                "be07e048e1e599ad46341c8d2a135645097a538221678b7acdd1b1919c6e1b21",
            ),
            Self::BaseEn => (
                147_964_211,
                "a03779c86df3323075f5e796cb2ce5029f00ec8869eee3fdfb897afe36c6d002",
            ),
            Self::Base => (
                147_951_465,
                "60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe",
            ),
            Self::SmallEn => (
                487_614_201,
                "c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d",
            ),
            Self::Small => (
                487_601_967,
                "1be3a9b2063867b937e64e2ec7483364a79917e157fa98c5d94b5c1fffea987b",
            ),
            Self::LargeV3TurboQ5 => (
                574_041_195,
                "394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2",
            ),
            // Also downloaded and hashed (2026-12).
            Self::LargeV3Turbo => (
                1_624_555_275,
                "1fc70f774d38eb169993ac391eea357ef47c88757ef72ee5943879b7e8e2bc69",
            ),
        }
    }

    /// A large model: much slower than real time on most CPUs.
    pub fn is_large(self) -> bool {
        matches!(self, Self::LargeV3TurboQ5 | Self::LargeV3Turbo)
    }

    /// A short tag for the settings list.
    pub fn tag(self) -> Option<&'static str> {
        match self {
            Self::BaseEn => Some("Recommended"),
            Self::TinyEn => Some("Fastest"),
            _ => None,
        }
    }

    /// Memory while transcribing, in MB: measured (max RSS, whisper_bench,
    /// Linux x86-64) and in line with whisper.cpp's table (tiny ~273 MB,
    /// base ~388 MB, small ~852 MB).
    pub fn ram_mb(self) -> u32 {
        match self {
            Self::TinyEn | Self::Tiny => 220,
            Self::BaseEn | Self::Base => 340,
            Self::SmallEn | Self::Small => 790,
            Self::LargeV3TurboQ5 => 980,
            Self::LargeV3Turbo => 2_000,
        }
    }

    /// Time to transcribe a 7 s clip on a 6-core desktop CPU (Ryzen 5
    /// 5600X, 6 threads, whisper_bench); laptops are often 2-4x slower.
    pub fn cpu_latency(self) -> &'static str {
        match self {
            Self::TinyEn | Self::Tiny => "~0.4 s",
            Self::BaseEn | Self::Base => "~0.8 s",
            Self::SmallEn | Self::Small => "~3 s",
            Self::LargeV3TurboQ5 | Self::LargeV3Turbo => "10-20 s",
        }
    }

    /// One line on what the model costs: "~0.8 s per clip · 340 MB RAM",
    /// with a warning for the large ones.
    pub fn guidance(self) -> String {
        let ram = if self.ram_mb() >= 1_000 {
            format!("~{:.1} GB RAM", f64::from(self.ram_mb()) / 1000.0)
        } else {
            format!("~{} MB RAM", self.ram_mb())
        };
        if self.is_large() {
            format!(
                "Slow on CPU ({} per short clip) \u{b7} {} download \u{b7} {ram}",
                self.cpu_latency(),
                self.size_label()
            )
        } else {
            format!("{} per short clip \u{b7} {ram}", self.cpu_latency())
        }
    }

    /// English-only model (`*.en`).
    pub fn english_only(self) -> bool {
        self.id().ends_with(".en")
    }

    /// `141 MB` (binary megabytes, as file managers show them).
    pub fn size_label(self) -> String {
        size_label(self.size_bytes())
    }
}

impl std::fmt::Display for ModelKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

/// A streaming model for live dictation ([`crate::streaming`]): several
/// files from one Hugging Face repository, stored in their own folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum StreamingModel {
    /// sherpa-onnx streaming Zipformer, English, int8 (~70M parameters,
    /// 320 ms chunks): words appear ~0.2-0.5 s after they are spoken.
    #[default]
    #[serde(rename = "zipformer-en-2023-06-26")]
    ZipformerEn,
}

/// One file of a [`StreamingModel`]: name, size, SHA-256 (the Git LFS
/// object id; tokens.txt hashed after downloading it).
struct ModelFile {
    name: &'static str,
    size: u64,
    sha256: &'static str,
}

impl StreamingModel {
    /// Folder (and settings) name.
    pub fn id(self) -> &'static str {
        match self {
            Self::ZipformerEn => "zipformer-en-2023-06-26",
        }
    }

    /// A name for the settings UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::ZipformerEn => "Streaming Zipformer (English)",
        }
    }

    fn repo(self) -> &'static str {
        match self {
            Self::ZipformerEn => {
                "https://huggingface.co/csukuangfj/sherpa-onnx-streaming-zipformer-en-2023-06-26/resolve/main"
            }
        }
    }

    fn files(self) -> &'static [ModelFile] {
        match self {
            Self::ZipformerEn => &[
                ModelFile {
                    name: "encoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
                    size: 71_083_163,
                    sha256: "563fde436d16cf7607cf408cd6b30909819d03162652ef389c2450ced3f45ac1",
                },
                ModelFile {
                    name: "decoder-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
                    size: 1_307_236,
                    sha256: "98da299f471e38bb4e1a8df579b8cc9122d6039576a77e357b3c60f17dd83b02",
                },
                ModelFile {
                    name: "joiner-epoch-99-avg-1-chunk-16-left-128.int8.onnx",
                    size: 259_335,
                    sha256: "d944208d660d67c8d72cd2acaeac971fa5ceb8c80e76c1968148846fedd6e297",
                },
                ModelFile {
                    name: "tokens.txt",
                    size: 5_048,
                    sha256: "49e3c2646595fd907228b3c6787069658f67b17377c60aeb8619c4551b2316fb",
                },
            ],
        }
    }

    /// Total download size in bytes.
    pub fn size_bytes(self) -> u64 {
        self.files().iter().map(|f| f.size).sum()
    }

    /// `70 MB`.
    pub fn size_label(self) -> String {
        size_label(self.size_bytes())
    }
}

/// Where `model`'s files are (or will be).
pub fn streaming_dir(model: StreamingModel) -> Result<PathBuf> {
    Ok(models_dir()?.join(format!("streaming-{}", model.id())))
}

/// A text-to-speech voice model ([`crate::tts`]), stored in its own folder.
/// Kokoro ships as one `.tar.bz2` release asset: it is downloaded
/// (verified, resumable), the files needed are unpacked with the system's
/// `tar` (Windows 10+ has one), and the archive is deleted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub enum TtsModel {
    /// Kokoro 82M v1.0 (sherpa-onnx's multi-lang release), full precision,
    /// 24 kHz: 54 voices, of which the 28 English ones are offered, with
    /// the US and British lexicons sherpa-onnx 2.x reads (no espeak-ng).
    /// It replaced v0.19 int8, whose folder is deleted once it is in.
    #[default]
    #[serde(rename = "kokoro-multi-lang-v1_0")]
    KokoroV1,
}

/// A Kokoro voice.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TtsVoice {
    /// Kokoro's name (`am_michael`).
    pub id: &'static str,
    /// Its speaker id in the model.
    pub sid: u32,
    /// `Michael (American man)`.
    pub label: &'static str,
    /// Kokoro's own overall grade (VOICES.md: quality and amount of its
    /// training data), `A` best.
    pub grade: &'static str,
}

impl TtsVoice {
    /// A British voice: read with the British lexicon.
    pub fn is_british(&self) -> bool {
        self.id.starts_with('b')
    }
}

/// Folders of the TTS models replaced by [`TtsModel::KokoroV1`]: deleted
/// once it is installed (nothing reads them any more).
const RETIRED_TTS: &[&str] = &["tts-kokoro-int8-en-v0_19"];

/// The release the TTS archives come from.
const TTS_RELEASE: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/tts-models";

const fn voice(id: &'static str, sid: u32, label: &'static str, grade: &'static str) -> TtsVoice {
    TtsVoice {
        id,
        sid,
        label,
        grade,
    }
}

/// Kokoro v1.0's English voices, best graded first (speaker ids in the
/// model's `speaker_names` order: 0-19 American, 20-27 British).
const KOKORO_V1_VOICES: &[TtsVoice] = &[
    voice("af_heart", 3, "Heart (American woman)", "A"),
    voice("af_bella", 2, "Bella (American woman)", "A-"),
    voice("af_nicole", 6, "Nicole (American woman, soft)", "B-"),
    voice("bf_emma", 21, "Emma (British woman)", "B-"),
    voice("am_michael", 16, "Michael (American man)", "C+"),
    voice("am_fenrir", 14, "Fenrir (American man)", "C+"),
    voice("am_puck", 18, "Puck (American man)", "C+"),
    voice("af_aoede", 1, "Aoede (American woman)", "C+"),
    voice("af_kore", 5, "Kore (American woman)", "C+"),
    voice("af_sarah", 9, "Sarah (American woman)", "C+"),
    voice("bm_george", 26, "George (British man)", "C"),
    voice("bm_fable", 25, "Fable (British man)", "C"),
    voice("bf_isabella", 22, "Isabella (British woman)", "C"),
    voice("af_alloy", 0, "Alloy (American woman)", "C"),
    voice("af_nova", 7, "Nova (American woman)", "C"),
    voice("af_sky", 10, "Sky (American woman)", "C-"),
    voice("bm_lewis", 27, "Lewis (British man)", "D+"),
    voice("am_echo", 12, "Echo (American man)", "D"),
    voice("am_eric", 13, "Eric (American man)", "D"),
    voice("am_liam", 15, "Liam (American man)", "D"),
    voice("am_onyx", 17, "Onyx (American man)", "D"),
    voice("bm_daniel", 24, "Daniel (British man)", "D"),
    voice("af_jessica", 4, "Jessica (American woman)", "D"),
    voice("af_river", 8, "River (American woman)", "D"),
    voice("bf_alice", 20, "Alice (British woman)", "D"),
    voice("bf_lily", 23, "Lily (British woman)", "D"),
    voice("am_santa", 19, "Santa (American man)", "D-"),
    voice("am_adam", 11, "Adam (American man)", "F+"),
];

impl TtsModel {
    /// Folder (and settings) name.
    pub fn id(self) -> &'static str {
        match self {
            Self::KokoroV1 => "kokoro-multi-lang-v1_0",
        }
    }

    /// A name for settings.
    pub fn label(self) -> &'static str {
        match self {
            Self::KokoroV1 => "Kokoro v1.0",
        }
    }

    /// The archive: name, size, SHA-256 (GitHub's asset digest).
    fn archive(self) -> ModelFile {
        match self {
            Self::KokoroV1 => ModelFile {
                name: "kokoro-multi-lang-v1_0.tar.bz2",
                size: 349_894_751,
                sha256: "554078e536e7f426be00f3bda601307dbc26b3baa3607af962abe61fe167c25c",
            },
        }
    }

    /// The files unpacked from the archive (under its top folder). The
    /// Chinese lexicon, jieba dictionary, number FSTs and espeak-ng data
    /// stay in the archive: Jarvis speaks English.
    fn unpacked(self) -> &'static [ModelFile] {
        match self {
            Self::KokoroV1 => &[
                ModelFile {
                    name: "model.onnx",
                    size: 325_560_556,
                    sha256: "b40f62b166ac8164b0627ef48a0b358eda0985e272fb03ef5252e7206305da11",
                },
                ModelFile {
                    name: "voices.bin",
                    size: 28_200_960,
                    sha256: "1c5a5b983d3d50d8586d437a51f3faa2da7919ce76a013c081e65671a3447c29",
                },
                ModelFile {
                    name: "tokens.txt",
                    size: 687,
                    sha256: "6ebb6bb288f20f3ae8d004d3c2ca27697da27c037d75e81a60e2a6a663f95425",
                },
                ModelFile {
                    name: "lexicon-us-en.txt",
                    size: 5_956_885,
                    sha256: "7daaab53a181be9885b853a8582bf1838186317e5dadacbcef9c426d6fa0da14",
                },
                ModelFile {
                    name: "lexicon-gb-en.txt",
                    size: 6_366_635,
                    sha256: "c4cbb37316f62210dff52718a7afcaae24f50c032cc75ab47ae67b831d1049e7",
                },
                ModelFile {
                    name: "LICENSE",
                    size: 11_358,
                    sha256: "cfc7749b96f63bd31c3c42b5c471bf756814053e847c10f3eb003417bc523d30",
                },
            ],
        }
    }

    /// The archive's top folder.
    fn top(self) -> &'static str {
        self.id()
    }

    /// The voices offered, best graded first.
    pub fn voices(self) -> &'static [TtsVoice] {
        match self {
            Self::KokoroV1 => KOKORO_V1_VOICES,
        }
    }

    /// Voice `id`, if it has it.
    pub fn voice(self, id: &str) -> Option<&'static TtsVoice> {
        self.voices().iter().find(|v| v.id == id)
    }

    /// The lexicon file a voice is read with (in [`Self::dir`]).
    pub fn lexicon(self, british: bool) -> &'static str {
        match self {
            Self::KokoroV1 if british => "lexicon-gb-en.txt",
            Self::KokoroV1 => "lexicon-us-en.txt",
        }
    }

    /// Download size in bytes.
    pub fn size_bytes(self) -> u64 {
        self.archive().size
    }

    /// `350 MB`.
    pub fn size_label(self) -> String {
        size_label(self.size_bytes())
    }

    /// Where its files are (or will be).
    pub fn dir(self) -> Result<PathBuf> {
        Ok(models_dir()?.join(format!("tts-{}", self.id())))
    }

    /// Fully there (by size; hashes were checked on download).
    pub fn is_installed(self) -> bool {
        self.dir().is_ok_and(|d| {
            self.unpacked()
                .iter()
                .all(|f| file_ok(&d.join(f.name), f.size))
        })
    }

    /// Downloads and unpacks what is missing; `progress(done, total)`
    /// over the download. Blocking. Once it is in, the folders of the
    /// models it replaced are deleted.
    pub fn ensure_with(
        self,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<PathBuf> {
        let dir = self.dir()?;
        let total = self.size_bytes();
        if !self
            .unpacked()
            .iter()
            .all(|f| file_ok(&dir.join(f.name), f.size))
        {
            let a = self.archive();
            let archive = dir.join(a.name);
            if !file_ok(&archive, a.size) {
                let expected = Expected {
                    size: a.size,
                    sha256: a.sha256.to_string(),
                };
                let url = format!("{TTS_RELEASE}/{}", a.name);
                download(&url, &archive, &expected, cancel, |d, _| progress(d, total))?;
            }
            unpack(&dir, a.name, self.top(), self.unpacked())?;
            let _ = fs::remove_file(&archive);
        }
        progress(total, total);
        if let Some(models) = dir.parent() {
            remove_retired(models);
        }
        Ok(dir)
    }

    /// Deletes it (and any partial download).
    pub fn delete(self) -> std::io::Result<()> {
        let dir = self.dir().map_err(std::io::Error::other)?;
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Delete the retired TTS model folders in `models` (best effort).
fn remove_retired(models: &Path) {
    for old in RETIRED_TTS {
        let d = models.join(old);
        if d.is_dir() {
            match fs::remove_dir_all(&d) {
                Ok(()) => log::info!("tts: deleted the old voice model {}", d.display()),
                Err(e) => log::warn!("tts: couldn't delete {}: {e}", d.display()),
            }
        }
    }
}

/// The system's `tar`: Windows' own (bsdtar, reads bzip2), not a Git for
/// Windows GNU tar earlier on PATH (it takes `C:` for a remote host).
fn tar_command() -> std::process::Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let system = std::env::var_os("SystemRoot")
            .map(|r| PathBuf::from(r).join("System32").join("tar.exe"))
            .filter(|p| p.is_file());
        let mut cmd = std::process::Command::new(system.unwrap_or_else(|| "tar".into()));
        // No console window from the tray app.
        cmd.creation_flags(0x0800_0000);
        cmd
    }
    #[cfg(not(windows))]
    std::process::Command::new("tar")
}

/// Unpack `files` (under `top/`) from `archive` in `dir` into `dir`,
/// checking each one's size and SHA-256.
fn unpack(dir: &Path, archive: &str, top: &str, files: &[ModelFile]) -> Result<()> {
    let mut cmd = tar_command();
    cmd.arg("-xjf").arg(archive);
    for f in files {
        cmd.arg(format!("{top}/{}", f.name));
    }
    let out = cmd
        .current_dir(dir)
        .stdin(std::process::Stdio::null())
        .output()
        .map_err(|e| VoiceError::Download(format!("running tar to unpack {archive}: {e}")))?;
    let unpacked = dir.join(top);
    if !out.status.success() {
        let _ = fs::remove_dir_all(&unpacked);
        return Err(VoiceError::Download(format!(
            "unpacking {archive} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    for f in files {
        let from = unpacked.join(f.name);
        // Streamed: the model is 325 MB.
        let mut hasher = Sha256::new();
        let mut file = File::open(&from)?;
        let mut buf = vec![0u8; 1 << 20];
        let mut len = 0u64;
        loop {
            let n = file.read(&mut buf)?;
            if n == 0 {
                break;
            }
            hasher.update(&buf[..n]);
            len += n as u64;
        }
        drop(file);
        let actual = hex(&hasher.finalize());
        if len != f.size || !actual.eq_ignore_ascii_case(f.sha256) {
            let _ = fs::remove_dir_all(&unpacked);
            return Err(VoiceError::Download(format!(
                "{} in {archive} isn't the expected file",
                f.name
            )));
        }
        fs::rename(&from, dir.join(f.name))?;
    }
    let _ = fs::remove_dir_all(&unpacked);
    Ok(())
}

/// A model for Jarvis's ears ([`crate::kws`], [`crate::speaker_id`]):
/// wake-word spotting and speaker verification, each in its own folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EarsModel {
    /// sherpa-onnx keyword spotter, a 3.3M-parameter streaming Zipformer
    /// trained on GigaSpeech (English, BPE tokens), int8. One release
    /// archive, unpacked like Kokoro.
    #[serde(rename = "kws-zipformer-gigaspeech-3.3M-2024-01-01")]
    KwsGigaspeech,
    /// 3D-Speaker CAM++ speaker embeddings (VoxCeleb, English, 16 kHz):
    /// one `.onnx` file.
    #[serde(rename = "speaker-campplus-en-voxceleb-16k")]
    SpeakerCampplus,
}

/// The releases the ears' models come from.
const KWS_RELEASE: &str = "https://github.com/k2-fsa/sherpa-onnx/releases/download/kws-models";
const SPEAKER_RELEASE: &str =
    "https://github.com/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models";

impl EarsModel {
    pub const ALL: [EarsModel; 2] = [Self::KwsGigaspeech, Self::SpeakerCampplus];

    /// Folder (and settings) name.
    pub fn id(self) -> &'static str {
        match self {
            Self::KwsGigaspeech => "kws-zipformer-gigaspeech-3.3M-2024-01-01",
            Self::SpeakerCampplus => "speaker-campplus-en-voxceleb-16k",
        }
    }

    /// A name for settings and notices.
    pub fn label(self) -> &'static str {
        match self {
            Self::KwsGigaspeech => "wake word spotter",
            Self::SpeakerCampplus => "voice check",
        }
    }

    /// The archive (unpacked), if it comes as one.
    fn archive(self) -> Option<ModelFile> {
        match self {
            Self::KwsGigaspeech => Some(ModelFile {
                name: "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01.tar.bz2",
                size: 17_626_723,
                sha256: "f170013b4716e41b62b9bfd809687c207cef798ef9bc6534d524e17af9b6561a",
            }),
            Self::SpeakerCampplus => None,
        }
    }

    /// The archive's top folder.
    fn top(self) -> &'static str {
        "sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01"
    }

    /// The files it is made of (unpacked from the archive, or downloaded).
    fn files(self) -> &'static [ModelFile] {
        match self {
            Self::KwsGigaspeech => &[
                ModelFile {
                    name: "encoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
                    size: 4_807_159,
                    sha256: "1e721676515bcd42a186979733981213c66c80db680e1cc582dfedf3be76e678",
                },
                ModelFile {
                    name: "decoder-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
                    size: 277_985,
                    sha256: "e40ff43297abe815e8898494c17e71bba2152d9d40fa3eb803f75d0f7533329a",
                },
                ModelFile {
                    name: "joiner-epoch-12-avg-2-chunk-16-left-64.int8.onnx",
                    size: 163_380,
                    sha256: "eae9da0c7e1e6c6a3f4cc42d167899c388f6c6701b94cb96320e4f55df79624c",
                },
                ModelFile {
                    name: "tokens.txt",
                    size: 5_006,
                    sha256: "fd2ded4050a55d2b1578870ba8697d02371980217806b7558bd0a5cc60f3ba53",
                },
            ],
            Self::SpeakerCampplus => &[ModelFile {
                name: "3dspeaker_speech_campplus_sv_en_voxceleb_16k.onnx",
                size: 29_596_979,
                sha256: "98daf9bcf1c8abf3db374fec4c27a5eda7c58705bb3f180d057b085a72a88bb5",
            }],
        }
    }

    /// Download size in bytes.
    pub fn size_bytes(self) -> u64 {
        match self.archive() {
            Some(a) => a.size,
            None => self.files().iter().map(|f| f.size).sum(),
        }
    }

    /// `17 MB`.
    pub fn size_label(self) -> String {
        size_label(self.size_bytes())
    }

    /// Where its files are (or will be).
    pub fn dir(self) -> Result<PathBuf> {
        Ok(models_dir()?.join(format!("ears-{}", self.id())))
    }

    /// Its first file (the speaker model's one file).
    pub fn file(self) -> Result<PathBuf> {
        Ok(self.dir()?.join(self.files()[0].name))
    }

    /// Fully there (by size; hashes were checked on download).
    pub fn is_installed(self) -> bool {
        self.dir().is_ok_and(|d| {
            self.files()
                .iter()
                .all(|f| file_ok(&d.join(f.name), f.size))
        })
    }

    /// Downloads (and unpacks) what is missing; `progress(done, total)`.
    /// Blocking.
    pub fn ensure_with(
        self,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<PathBuf> {
        let dir = self.dir()?;
        let total = self.size_bytes();
        if self.is_installed() {
            progress(total, total);
            return Ok(dir);
        }
        match self.archive() {
            Some(a) => {
                let archive = dir.join(a.name);
                if !file_ok(&archive, a.size) {
                    let expected = Expected {
                        size: a.size,
                        sha256: a.sha256.to_string(),
                    };
                    download(
                        &format!("{KWS_RELEASE}/{}", a.name),
                        &archive,
                        &expected,
                        cancel,
                        &mut progress,
                    )?;
                }
                unpack(&dir, a.name, self.top(), self.files())?;
                let _ = fs::remove_file(&archive);
            }
            None => {
                let mut before = 0;
                for f in self.files() {
                    let dest = dir.join(f.name);
                    if !file_ok(&dest, f.size) {
                        let expected = Expected {
                            size: f.size,
                            sha256: f.sha256.to_string(),
                        };
                        download(
                            &format!("{SPEAKER_RELEASE}/{}", f.name),
                            &dest,
                            &expected,
                            cancel,
                            |d, _| progress(before + d, total),
                        )?;
                    }
                    before += f.size;
                }
            }
        }
        progress(total, total);
        Ok(dir)
    }

    /// Deletes it (and any partial download).
    pub fn delete(self) -> std::io::Result<()> {
        let dir = self.dir().map_err(std::io::Error::other)?;
        match fs::remove_dir_all(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

/// Any downloadable model: what the download UI tracks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Model {
    Whisper(ModelKind),
    Streaming(StreamingModel),
}

impl From<ModelKind> for Model {
    fn from(k: ModelKind) -> Self {
        Self::Whisper(k)
    }
}

impl From<StreamingModel> for Model {
    fn from(k: StreamingModel) -> Self {
        Self::Streaming(k)
    }
}

impl std::fmt::Display for Model {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.id())
    }
}

impl Model {
    /// `base.en`, `zipformer-en-2023-06-26`.
    pub fn id(self) -> &'static str {
        match self {
            Self::Whisper(k) => k.id(),
            Self::Streaming(k) => k.id(),
        }
    }

    /// Total download size.
    pub fn size_bytes(self) -> u64 {
        match self {
            Self::Whisper(k) => k.size_bytes(),
            Self::Streaming(k) => k.size_bytes(),
        }
    }

    /// `141 MB`.
    pub fn size_label(self) -> String {
        size_label(self.size_bytes())
    }

    /// Large enough to ask before downloading.
    pub fn is_large(self) -> bool {
        matches!(self, Self::Whisper(k) if k.is_large())
    }

    /// Fully downloaded (by size; hashes were checked on download).
    pub fn is_installed(self) -> bool {
        match self {
            Self::Whisper(k) => is_installed(k),
            Self::Streaming(k) => streaming_dir(k)
                .is_ok_and(|d| k.files().iter().all(|f| file_ok(&d.join(f.name), f.size))),
        }
    }

    /// The file or folder it is stored in.
    pub fn path(self) -> Result<PathBuf> {
        match self {
            Self::Whisper(k) => path(k),
            Self::Streaming(k) => streaming_dir(k),
        }
    }

    /// Downloads what is missing (verified, resumable); `progress(done,
    /// total)` over all files.
    pub fn ensure_with(
        self,
        cancel: &AtomicBool,
        mut progress: impl FnMut(u64, u64),
    ) -> Result<PathBuf> {
        match self {
            Self::Whisper(k) => ensure_with(k, cancel, progress),
            Self::Streaming(k) => {
                let dir = streaming_dir(k)?;
                let total = k.size_bytes();
                let mut before = 0;
                for f in k.files() {
                    let dest = dir.join(f.name);
                    if !file_ok(&dest, f.size) {
                        let expected = Expected {
                            size: f.size,
                            sha256: f.sha256.to_string(),
                        };
                        let url = format!("{}/{}", k.repo(), f.name);
                        download(&url, &dest, &expected, cancel, |d, _| {
                            progress(before + d, total)
                        })?;
                    }
                    before += f.size;
                    progress(before, total);
                }
                Ok(dir)
            }
        }
    }

    /// Deletes it (and any partial download).
    pub fn delete(self) -> std::io::Result<()> {
        let path = self.path().map_err(std::io::Error::other)?;
        let gone = |r: std::io::Result<()>| match r {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
        match self {
            Self::Whisper(_) => {
                let _ = fs::remove_file(part_path(&path));
                gone(fs::remove_file(&path))
            }
            Self::Streaming(_) => gone(fs::remove_dir_all(&path)),
        }
    }
}

/// `141 MB` for a byte count (MiB, rounded).
pub fn size_label(bytes: u64) -> String {
    let mib = bytes as f64 / (1024.0 * 1024.0);
    if mib >= 1024.0 {
        format!("{:.1} GB", mib / 1024.0)
    } else {
        format!("{} MB", mib.round() as u64)
    }
}

/// The models directory: `%LOCALAPPDATA%\Vibe IDE\models` on Windows,
/// `~/Library/Application Support/Vibe IDE/models` on macOS,
/// `~/.local/share/vibe-ide/models` elsewhere; `VIBE_MODELS_DIR` overrides.
pub fn models_dir() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os(MODELS_DIR_ENV).filter(|d| !d.is_empty()) {
        return Ok(PathBuf::from(dir));
    }
    let base = if cfg!(target_os = "macos") {
        dirs::data_dir()
    } else {
        dirs::data_local_dir()
    };
    base.map(|b| models_dir_in(&b, std::env::consts::OS))
        .ok_or_else(|| VoiceError::Config("no data directory to store voice models in".into()))
}

/// The models directory under the platform data dir `base` for `os`
/// (`std::env::consts::OS`).
fn models_dir_in(base: &Path, os: &str) -> PathBuf {
    let app = match os {
        "windows" | "macos" => "Vibe IDE",
        _ => "vibe-ide",
    };
    base.join(app).join("models")
}

/// Where `kind` is (or will be) stored.
pub fn path(kind: ModelKind) -> Result<PathBuf> {
    Ok(models_dir()?.join(kind.file_name()))
}

/// Whether `kind` is downloaded (by size; the hash was checked on download).
pub fn is_installed(kind: ModelKind) -> bool {
    path(kind).is_ok_and(|p| file_ok(&p, kind.size_bytes()))
}

fn file_ok(path: &Path, size: u64) -> bool {
    fs::metadata(path).is_ok_and(|m| m.is_file() && m.len() == size)
}

/// Returns the path of `kind`, downloading it first if it is missing.
/// Blocking: run it on a background thread. `progress(downloaded, total)`
/// is called as bytes arrive.
pub fn ensure(kind: ModelKind, progress: impl FnMut(u64, u64)) -> Result<PathBuf> {
    ensure_with(kind, &AtomicBool::new(false), progress)
}

/// [`ensure`], stopping with [`VoiceError::Cancelled`] once `cancel` is set.
/// A cancelled or interrupted download resumes where it stopped next time.
pub fn ensure_with(
    kind: ModelKind,
    cancel: &AtomicBool,
    progress: impl FnMut(u64, u64),
) -> Result<PathBuf> {
    let dest = path(kind)?;
    if file_ok(&dest, kind.size_bytes()) {
        return Ok(dest);
    }
    let expected = Expected {
        size: kind.size_bytes(),
        sha256: kind.sha256().to_string(),
    };
    download(&kind.url(), &dest, &expected, cancel, progress)?;
    Ok(dest)
}

/// What a download must turn out to be.
#[derive(Debug, Clone)]
pub(crate) struct Expected {
    pub size: u64,
    pub sha256: String,
}

/// Downloads `url` to `dest` through `dest.part`: resumes a partial file
/// (HTTP Range), checks size and SHA-256, then renames into place.
pub(crate) fn download(
    url: &str,
    dest: &Path,
    expected: &Expected,
    cancel: &AtomicBool,
    mut progress: impl FnMut(u64, u64),
) -> Result<()> {
    let dir = dest
        .parent()
        .ok_or_else(|| VoiceError::Config(format!("bad model path {}", dest.display())))?;
    fs::create_dir_all(dir)?;
    let part = part_path(dest);
    let total = expected.size;

    // Hash what an earlier attempt left (it is resumed, not refetched).
    let mut hasher = Sha256::new();
    let mut have = 0u64;
    if let Ok(mut f) = File::open(&part) {
        let len = f.metadata()?.len();
        if len > 0 && len <= total {
            have = copy_hashing(&mut f, &mut hasher, cancel)?;
        }
    }
    // A complete `.part` (never renamed, or corrupt) skips the request and
    // is verified below.

    let agent = ureq::Agent::config_builder()
        .timeout_connect(Some(Duration::from_secs(30)))
        .timeout_recv_response(Some(Duration::from_secs(60)))
        // No per-read idle timeout in ureq: bound the body by a slow
        // (100 kB/s) transfer of the whole file.
        .timeout_recv_body(Some(Duration::from_secs((total / 100_000).max(600))))
        .http_status_as_error(false)
        .user_agent(concat!("vibe-ide/", env!("CARGO_PKG_VERSION")))
        .tls_config(crate::transcribe::tls_config())
        .build()
        .new_agent();

    if have < total {
        let mut req = agent.get(url);
        if have > 0 {
            req = req.header("Range", format!("bytes={have}-"));
        }
        let resp = req
            .call()
            .map_err(|e| VoiceError::Download(format!("{url}: {e}")))?;
        let status = resp.status().as_u16();
        let mut file = match status {
            206 if have > 0 => {
                let mut f = OpenOptions::new().write(true).open(&part)?;
                f.set_len(have)?;
                f.seek(SeekFrom::End(0))?;
                f
            }
            200 => {
                // Full body (no resume support, or nothing to resume).
                hasher = Sha256::new();
                have = 0;
                File::create(&part)?
            }
            416 => {
                // The partial file is not a prefix of this one: restart.
                let _ = fs::remove_file(&part);
                return Err(VoiceError::Download(format!(
                    "{url}: server refused to resume (HTTP 416); try again"
                )));
            }
            s => {
                return Err(VoiceError::Download(format!("{url}: HTTP {s}")));
            }
        };
        progress(have, total);
        let mut body = resp.into_body();
        let mut reader = body.as_reader();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            if cancel.load(Ordering::Relaxed) {
                file.flush()?;
                return Err(VoiceError::Cancelled);
            }
            let n = match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    file.flush()?;
                    return Err(VoiceError::Download(format!(
                        "connection lost after {} of {}: {e}",
                        size_label(have),
                        size_label(total)
                    )));
                }
            };
            if have + n as u64 > total {
                drop(file);
                let _ = fs::remove_file(&part);
                return Err(VoiceError::Download(format!(
                    "{url}: more data than the expected {total} bytes"
                )));
            }
            file.write_all(&buf[..n])?;
            hasher.update(&buf[..n]);
            have += n as u64;
            progress(have, total);
        }
        file.sync_all()?;
    }

    if have != total {
        return Err(VoiceError::Download(format!(
            "download ended early: {} of {}",
            size_label(have),
            size_label(total)
        )));
    }
    let actual = hex(&hasher.finalize());
    if !actual.eq_ignore_ascii_case(&expected.sha256) {
        let _ = fs::remove_file(&part);
        return Err(VoiceError::Download(format!(
            "checksum mismatch for {} (expected {}, got {actual}); the file was deleted",
            dest.display(),
            expected.sha256
        )));
    }
    fs::rename(&part, dest)?;
    Ok(())
}

fn copy_hashing(f: &mut File, hasher: &mut Sha256, cancel: &AtomicBool) -> Result<u64> {
    let mut buf = vec![0u8; 1024 * 1024];
    let mut n_total = 0u64;
    loop {
        if cancel.load(Ordering::Relaxed) {
            return Err(VoiceError::Cancelled);
        }
        let n = f.read(&mut buf)?;
        if n == 0 {
            return Ok(n_total);
        }
        hasher.update(&buf[..n]);
        n_total += n as u64;
    }
}

fn part_path(dest: &Path) -> PathBuf {
    let mut name = dest.file_name().unwrap_or_default().to_os_string();
    name.push(".part");
    dest.with_file_name(name)
}

fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::TcpListener;
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    fn sha(data: &[u8]) -> String {
        hex(&Sha256::digest(data))
    }

    #[cfg(unix)]
    #[test]
    fn unpack_checks_each_file_by_its_streamed_hash() {
        let dir = tempfile::tempdir().unwrap();
        let top = dir.path().join("top");
        fs::create_dir(&top).unwrap();
        // Over one read buffer, so the hash is streamed in pieces.
        let data = vec![7u8; (1 << 20) + 123];
        fs::write(top.join("model.onnx"), &data).unwrap();
        let ok = std::process::Command::new("tar")
            .args(["-cjf", "a.tar.bz2", "top"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        assert!(ok.success());
        let good = ModelFile {
            name: "model.onnx",
            size: data.len() as u64,
            sha256: Box::leak(sha(&data).into_boxed_str()),
        };
        let bad = ModelFile {
            sha256: "00",
            ..good
        };
        fs::remove_dir_all(&top).unwrap();
        let e = unpack(dir.path(), "a.tar.bz2", "top", &[bad]).unwrap_err();
        assert!(e.to_string().contains("isn't the expected file"), "{e}");
        assert!(!dir.path().join("model.onnx").exists());
        unpack(dir.path(), "a.tar.bz2", "top", &[good]).unwrap();
        assert_eq!(fs::read(dir.path().join("model.onnx")).unwrap(), data);
        assert!(!top.exists());
    }

    /// How the mock server answers one request.
    #[derive(Clone, Copy)]
    enum Mode {
        /// Honors `Range`.
        Normal,
        /// Sends a `Content-Length` of the whole body but closes after
        /// `n` bytes.
        CutAfter(usize),
        /// Ignores `Range` (always 200 with the whole body).
        NoRanges,
    }

    /// A one-file HTTP/1.1 server on 127.0.0.1; `modes[i]` answers request
    /// `i` (the last one repeats). Returns the URL and the request count.
    fn serve(body: Vec<u8>, modes: Vec<Mode>) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let counter = count.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let i = counter.fetch_add(1, Ordering::SeqCst);
                let mode = modes[i.min(modes.len() - 1)];
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut range_start = None;
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                    let lower = line.to_ascii_lowercase();
                    if let Some(v) = lower.strip_prefix("range: bytes=") {
                        range_start = v.trim().trim_end_matches('-').parse::<usize>().ok();
                    }
                }
                let (status, slice) = match (mode, range_start) {
                    (Mode::NoRanges, _) | (_, None) => ("200 OK", &body[..]),
                    (_, Some(s)) => ("206 Partial Content", &body[s..]),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    slice.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let send = match mode {
                    Mode::CutAfter(n) => &slice[..n.min(slice.len())],
                    _ => slice,
                };
                let _ = stream.write_all(send);
                let _ = stream.flush();
            }
        });
        (format!("http://{addr}/ggml-test.bin"), count)
    }

    fn payload() -> Vec<u8> {
        (0..300_000u32).map(|i| (i * 7 % 251) as u8).collect()
    }

    #[test]
    fn model_table_is_consistent() {
        for k in ModelKind::ALL {
            assert_eq!(ModelKind::from_id(k.id()), Some(k));
            assert_eq!(k.sha256().len(), 64);
            assert!(k.url().ends_with(&format!("/ggml-{}.bin", k.id())));
            assert_eq!(
                serde_json::to_string(&k).unwrap(),
                format!("\"{}\"", k.id())
            );
        }
        assert_eq!(ModelKind::default(), ModelKind::BaseEn);
        assert_eq!(ModelKind::BaseEn.tag(), Some("Recommended"));
        assert_eq!(ModelKind::TinyEn.tag(), Some("Fastest"));
        assert!(ModelKind::LargeV3Turbo.is_large() && !ModelKind::SmallEn.is_large());
        assert_eq!(ModelKind::LargeV3Turbo.size_label(), "1.5 GB");
        let g = ModelKind::LargeV3Turbo.guidance();
        assert!(
            g.starts_with("Slow on CPU") && g.contains("1.5 GB download"),
            "{g}"
        );
        assert!(g.contains("~2.0 GB RAM"), "{g}");
        assert_eq!(
            ModelKind::BaseEn.guidance(),
            "~0.8 s per clip \u{b7} ~340 MB RAM".replace(" per clip", " per short clip")
        );
        assert_eq!(ModelKind::BaseEn.size_label(), "141 MB");
        assert_eq!(ModelKind::TinyEn.size_label(), "74 MB");
        assert!(ModelKind::BaseEn.english_only() && !ModelKind::Base.english_only());
        assert_eq!(
            ModelKind::BaseEn.url(),
            "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin"
        );
    }

    #[test]
    fn ears_model_table() {
        for m in EarsModel::ALL {
            assert!(!m.files().is_empty());
            for f in m.files() {
                assert_eq!(f.sha256.len(), 64);
            }
            assert!(m.dir().unwrap().ends_with(format!("ears-{}", m.id())));
            assert_eq!(
                serde_json::to_string(&m).unwrap(),
                format!("\"{}\"", m.id())
            );
        }
        assert_eq!(EarsModel::KwsGigaspeech.size_label(), "17 MB");
        assert_eq!(EarsModel::SpeakerCampplus.size_label(), "28 MB");
        assert!(
            EarsModel::KwsGigaspeech
                .files()
                .iter()
                .any(|f| f.name == "tokens.txt")
        );
    }

    #[test]
    fn streaming_model_table() {
        let m = StreamingModel::default();
        assert_eq!(m.size_bytes(), 72_654_782);
        assert_eq!(m.size_label(), "69 MB");
        for f in m.files() {
            assert_eq!(f.sha256.len(), 64);
        }
        assert!(m.files().iter().any(|f| f.name == "tokens.txt"));
        assert_eq!(Model::from(m).id(), "zipformer-en-2023-06-26");
        assert!(!Model::from(m).is_large());
        assert!(Model::from(ModelKind::LargeV3Turbo).is_large());
        assert_eq!(
            serde_json::to_string(&m).unwrap(),
            "\"zipformer-en-2023-06-26\""
        );
    }

    #[test]
    fn models_dir_per_platform() {
        let base = Path::new("/data");
        assert_eq!(
            models_dir_in(base, "windows"),
            Path::new("/data/Vibe IDE/models")
        );
        assert_eq!(
            models_dir_in(base, "macos"),
            Path::new("/data/Vibe IDE/models")
        );
        assert_eq!(
            models_dir_in(base, "linux"),
            Path::new("/data/vibe-ide/models")
        );
        // The real one ends the same way on this platform.
        if std::env::var_os(MODELS_DIR_ENV).is_none() {
            let p = path(ModelKind::TinyEn).unwrap();
            assert!(p.ends_with("models/ggml-tiny.en.bin"), "{}", p.display());
        }
    }

    #[test]
    fn download_verifies_and_renames() {
        let body = payload();
        let (url, _) = serve(body.clone(), vec![Mode::Normal]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("sub").join("m.bin");
        let exp = Expected {
            size: body.len() as u64,
            sha256: sha(&body),
        };
        let mut last = (0, 0);
        download(&url, &dest, &exp, &AtomicBool::new(false), |d, t| {
            assert!(d >= last.0);
            last = (d, t);
        })
        .unwrap();
        assert_eq!(last, (body.len() as u64, body.len() as u64));
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn hash_mismatch_deletes_the_file() {
        let body = payload();
        let (url, _) = serve(body.clone(), vec![Mode::Normal]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.bin");
        let exp = Expected {
            size: body.len() as u64,
            sha256: sha(b"something else"),
        };
        let err = download(&url, &dest, &exp, &AtomicBool::new(false), |_, _| {}).unwrap_err();
        assert!(err.to_string().contains("checksum mismatch"), "{err}");
        assert!(!dest.exists());
        assert!(!part_path(&dest).exists());
    }

    #[test]
    fn interrupted_download_resumes() {
        let body = payload();
        let (url, count) = serve(body.clone(), vec![Mode::CutAfter(100_000), Mode::Normal]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.bin");
        let exp = Expected {
            size: body.len() as u64,
            sha256: sha(&body),
        };
        let cancel = AtomicBool::new(false);
        let err = download(&url, &dest, &exp, &cancel, |_, _| {}).unwrap_err();
        assert!(matches!(err, VoiceError::Download(_)), "{err}");
        assert!(!dest.exists());
        assert_eq!(fs::metadata(part_path(&dest)).unwrap().len(), 100_000);

        // The second attempt asks for the rest only.
        let mut first = None;
        download(&url, &dest, &exp, &cancel, |d, _| {
            first.get_or_insert(d);
        })
        .unwrap();
        assert_eq!(first, Some(100_000));
        assert_eq!(fs::read(&dest).unwrap(), body);
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn resume_without_range_support_restarts() {
        let body = payload();
        let (url, _) = serve(body.clone(), vec![Mode::NoRanges]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.bin");
        fs::write(part_path(&dest), &body[..5000]).unwrap();
        let exp = Expected {
            size: body.len() as u64,
            sha256: sha(&body),
        };
        download(&url, &dest, &exp, &AtomicBool::new(false), |_, _| {}).unwrap();
        assert_eq!(fs::read(&dest).unwrap(), body);
    }

    #[test]
    fn cancel_stops_and_keeps_the_partial_file() {
        let body = payload();
        let (url, _) = serve(body.clone(), vec![Mode::Normal]);
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("m.bin");
        let exp = Expected {
            size: body.len() as u64,
            sha256: sha(&body),
        };
        let cancel = AtomicBool::new(false);
        let err = download(&url, &dest, &exp, &cancel, |d, _| {
            if d > 0 {
                cancel.store(true, Ordering::Relaxed);
            }
        })
        .unwrap_err();
        assert!(matches!(err, VoiceError::Cancelled), "{err}");
        assert!(!dest.exists());
    }

    #[test]
    fn http_errors_are_reported() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            if let Ok((mut s, _)) = listener.accept() {
                let mut buf = [0u8; 1024];
                let _ = s.read(&mut buf);
                let _ = s.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let exp = Expected {
            size: 10,
            sha256: sha(b"0123456789"),
        };
        let err = download(
            &format!("http://{addr}/x.bin"),
            &dir.path().join("x.bin"),
            &exp,
            &AtomicBool::new(false),
            |_, _| {},
        )
        .unwrap_err();
        assert!(err.to_string().contains("HTTP 404"), "{err}");
    }

    /// Downloads the real tiny.en (75 MB) into a temp dir:
    /// `cargo test -p vibe-voice -- --ignored real_download`
    #[test]
    #[ignore = "downloads 75 MB from huggingface.co"]
    fn real_download_tiny_en() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join(ModelKind::TinyEn.file_name());
        let kind = ModelKind::TinyEn;
        let exp = Expected {
            size: kind.size_bytes(),
            sha256: kind.sha256().into(),
        };
        download(&kind.url(), &dest, &exp, &AtomicBool::new(false), |_, _| {}).unwrap();
        assert_eq!(fs::metadata(&dest).unwrap().len(), kind.size_bytes());
    }
}
