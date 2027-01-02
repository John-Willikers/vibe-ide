//! The ears' test rig: a scripted microphone (WAV clips or tones, four
//! times real time, faint noise between), a voice that talks until
//! stopped, and the app with the ears on them.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use vibe_client::jarvis::{DebugKind, EarsState, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::ears::EarsSetup;
use vibe_jarvis::ears::addressee::CheckConfig;
use vibe_jarvis::ears::engines::Engines;
use vibe_jarvis::ears::enroll::Voiceprint;
use vibe_jarvis::ears::listener::ListenerConfig;
use vibe_jarvis::voice::VoiceSetup;
use vibe_jarvis::voice::engine::{
    LOCAL_ENGINE, PcmSink, Registry, SpeakOptions, TtsEngine, TtsError, VoiceChoice,
};
use vibe_jarvis::voice::output::{AudioOut, Playback};
use vibe_voice::{AudioSink, AudioSource, SourceHandle, VoiceError};

use super::*;

/// A fixture clip's samples (16 kHz mono s16).
pub fn clip(name: &str) -> Vec<f32> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/ears")
        .join(format!("{name}.wav"));
    let bytes = std::fs::read(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    let data = bytes.windows(4).position(|w| w == b"data").unwrap();
    bytes[data + 8..]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
        .collect()
}

/// A microphone the test talks into: clips queued with [`ScriptedMic::say`]
/// are played (faster than real time), with faint noise between them.
#[derive(Clone, Default)]
pub struct ScriptedMic {
    pub queue: Arc<Mutex<VecDeque<f32>>>,
    /// Opening it fails (the headset is unplugged).
    pub gone: Arc<AtomicBool>,
    /// The open stream fails (pulled mid-stream).
    pub fail_now: Arc<AtomicBool>,
    /// It sends exact zeros (muted, or another app took it).
    pub zeros: Arc<AtomicBool>,
    pub opens: Arc<std::sync::atomic::AtomicUsize>,
}

impl ScriptedMic {
    /// Play fixture clip `name`, then two seconds of quiet.
    pub fn say(&self, name: &str) {
        self.play(&clip(name));
    }

    /// Play `samples`, then two seconds of quiet.
    pub fn play(&self, samples: &[f32]) {
        let mut q = self.queue.lock().unwrap();
        q.extend(samples);
        // A pause after it, like a person's.
        q.extend(std::iter::repeat_n(0.0, 16_000 * 2));
    }

    pub fn idle(&self) -> bool {
        self.queue.lock().unwrap().is_empty()
    }
}

pub struct Source(pub ScriptedMic);

impl AudioSource for Source {
    fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle, VoiceError> {
        let mic = self.0;
        if mic.gone.load(Ordering::SeqCst) {
            return Err(VoiceError::NoMicrophone);
        }
        mic.opens.fetch_add(1, Ordering::SeqCst);
        let stop = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&stop);
        let thread = std::thread::spawn(move || {
            let mut n = 0u64;
            while !flag.load(Ordering::SeqCst) {
                if mic.fail_now.swap(false, Ordering::SeqCst) {
                    sink.error("the device was unplugged");
                    return;
                }
                // 80 ms of audio every 20 ms: four times real time.
                let mut chunk = Vec::with_capacity(1280);
                {
                    let mut q = mic.queue.lock().unwrap();
                    for _ in 0..1280 {
                        n += 1;
                        // Faint noise: a real microphone is never all zeros.
                        let noise = ((n * 7919 % 211) as f32 / 211.0 - 0.5) * 0.0008;
                        let s = q.pop_front().unwrap_or(0.0) + noise;
                        chunk.push(if mic.zeros.load(Ordering::SeqCst) {
                            0.0
                        } else {
                            s
                        });
                    }
                }
                sink.push(&chunk, 1, 16_000);
                std::thread::sleep(Duration::from_millis(20));
            }
        });
        Ok(SourceHandle::from_thread(stop, thread))
    }
}

pub struct Rig {
    pub _tmp: tempfile::TempDir,
    pub jarvis: Arc<Jarvis>,
    pub mic: ScriptedMic,
    pub ui: Arc<RecordingUi>,
}

/// A voice that talks until stopped: every utterance plays for 20 s.
pub struct SlowEngine;

impl TtsEngine for SlowEngine {
    fn id(&self) -> &str {
        LOCAL_ENGINE
    }
    fn label(&self) -> String {
        "Slow".into()
    }
    fn voices(&self) -> Vec<VoiceChoice> {
        Vec::new()
    }
    fn check(&self) -> Result<(), TtsError> {
        Ok(())
    }
    fn synthesize(
        &self,
        _text: &str,
        _o: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        if sink(&[0.1; 240], 24_000) {
            Ok(())
        } else {
            Err(TtsError::Stopped)
        }
    }
}

pub struct SlowOut;

pub struct SlowPlayback;

impl Playback for SlowPlayback {
    fn write(&mut self, _samples: &[f32], _rate: u32) -> Result<(), String> {
        Ok(())
    }
    fn drain(&mut self, stop: &AtomicBool) -> Result<(), String> {
        let until = std::time::Instant::now() + Duration::from_secs(20);
        while std::time::Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
    fn clear(&mut self) {}
}

impl AudioOut for SlowOut {
    fn devices(&self) -> Vec<String> {
        vec!["Headphones".into()]
    }
    fn open(&self, _device: &str) -> Result<Box<dyn Playback>, String> {
        Ok(Box::new(SlowPlayback))
    }
}

/// How the rig is set up.
pub struct RigOpts {
    pub engines: Arc<dyn Engines>,
    /// The user's voiceprint (enrolled), or none.
    pub voiceprint: Option<Voiceprint>,
    /// A voice that talks (20 s per line, until stopped) instead of toasts.
    pub talking: bool,
}

/// The app with the ears on a scripted microphone.
pub async fn ears_rig(opts: RigOpts) -> Rig {
    ears_rig_with(opts, |_| {}).await
}

/// [`ears_rig`] with the listener's timings changed by `tweak`.
pub async fn ears_rig_with(opts: RigOpts, tweak: impl FnOnce(&mut ListenerConfig)) -> Rig {
    setup_env();
    let tmp = tempfile::tempdir().unwrap();
    let print_path = tmp.path().join("voiceprint.json");
    if let Some(p) = &opts.voiceprint {
        p.save(&print_path).unwrap();
    }
    let mic = ScriptedMic::default();
    let mut cfg = app_config(tmp.path(), vec![]);
    let state = tmp.path().join("fake-state");
    let m = mic.clone();
    cfg.ears = Some(EarsSetup {
        settings_path: None,
        voiceprint_path: Some(print_path),
        mic: Arc::new(move |_device: &str| Box::new(Source(m.clone())) as Box<dyn AudioSource>),
        engines: opts.engines,
        check: CheckConfig {
            extra_args: vec![format!("--fake-state={}", state.display())],
            ..CheckConfig::default()
        },
        listener: {
            let mut l = ListenerConfig {
                mic_retry: Duration::from_millis(100),
                enroll_speech: Duration::from_secs(15),
                ..ListenerConfig::default()
            };
            tweak(&mut l);
            l
        },
        gui_settings: None,
    });
    if opts.talking {
        cfg.voice = Some(VoiceSetup {
            settings_path: None,
            registry: Arc::new(|| {
                let mut r = Registry::new();
                r.register_engine(Arc::new(SlowEngine));
                r
            }),
            out: Arc::new(SlowOut),
            kokoro: None,
        });
    }
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();
    wait_for("the ears to listen", || {
        jarvis.hub.status().ears.state == EarsState::Listening
    })
    .await;
    Rig {
        _tmp: tmp,
        jarvis,
        mic,
        ui,
    }
}

impl Rig {
    pub fn ears_log(&self) -> Vec<String> {
        self.jarvis
            .hub
            .panel()
            .debug
            .iter()
            .filter(|d| d.kind == DebugKind::Ears)
            .map(|d| format!("{} | {}", d.text, d.detail))
            .collect()
    }

    pub async fn wait_log(&self, needle: &str) {
        self.wait(&format!("\"{needle}\" in the ears' log"), || {
            self.ears_log().iter().any(|l| l.contains(needle))
        })
        .await;
    }

    /// Wait for `cond`; on a timeout, show the ears' log and the
    /// conversation.
    pub async fn wait(&self, what: &str, mut cond: impl FnMut() -> bool) {
        let start = std::time::Instant::now();
        while !cond() {
            if start.elapsed() > T {
                panic!(
                    "timed out waiting for {what}\nears: {:#?}\nconversation: {:#?}",
                    self.ears_log(),
                    self.conv()
                );
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// The conversation: `(who, text)`.
    pub fn conv(&self) -> Vec<(Who, String)> {
        self.jarvis
            .hub
            .panel()
            .conversation
            .iter()
            .map(|c| (c.who, c.text.clone()))
            .collect()
    }

    pub async fn wait_said(&self, who: Who, needle: &str) {
        self.wait(&format!("{who:?} saying \"{needle}\""), || {
            self.conv()
                .iter()
                .any(|(w, t)| *w == who && t.contains(needle))
        })
        .await;
    }

    pub async fn wait_idle(&self) {
        wait_for("the clips to play", || self.mic.idle()).await;
    }
}

impl Drop for Rig {
    fn drop(&mut self) {
        if let Some(e) = &self.jarvis.ears {
            e.shut_down();
        }
    }
}
