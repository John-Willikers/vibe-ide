//! Which transcriber hears a line ([`SttPlan`], from the ears' settings
//! and the GUI's dictation settings), and the cloud one ([`CloudStt`]):
//! the streaming session of live dictation ([`vibe_voice::cloud`]) on a
//! thread of its own, so the listening thread never waits on the network.
//!
//! Privacy: a cloud session is only opened for a line the wake word, the
//! hotkey or an open conversation / follow-up (both need a voiceprint)
//! started; nothing leaves the machine while he's idle. One session per
//! line: the ring buffer holds the audio while it connects, and AssemblyAI
//! bills a session's whole length, so none is kept open between lines.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use vibe_client::jarvis::{CloudSttSettings, EarsSettings, SttChoice};
use vibe_voice::cloud::{CLOUD_MODELS, CloudOptions, CloudStream, DEFAULT_CLOUD_MODEL};
use vibe_voice::{CloudConfig, LiveEngine, VoiceConfig};

use super::engines::{Heard, Stt};

/// Words the cloud should expect (AssemblyAI's key terms).
const KEYTERMS: [&str; 2] = ["Jarvis", "vibed"];

/// What the ears' settings say about speech to text, for the listener.
#[derive(Debug, Clone, Default)]
pub struct SttConfig {
    pub choice: SttChoice,
    pub cloud: CloudSttSettings,
    /// The GUI's settings file (its dictation settings); `None`: none
    /// (tests), so "same as dictation" is local.
    pub gui_settings: Option<PathBuf>,
}

impl SttConfig {
    pub fn of(settings: &EarsSettings, gui_settings: Option<PathBuf>) -> Self {
        Self {
            choice: settings.stt,
            cloud: settings.cloud_stt.clone(),
            gui_settings,
        }
    }
}

/// What transcribes the next line.
#[derive(Debug, Clone, PartialEq)]
pub enum SttPlan {
    /// The local Zipformer: why (set to local, no cloud key...).
    Local(String),
    /// A cloud streaming model; `from`: whose settings.
    Cloud {
        opts: CloudOptions,
        from: &'static str,
    },
}

impl SttPlan {
    /// For the panel and the debug log.
    pub fn label(&self) -> String {
        match self {
            Self::Local(why) => format!("local ({why})"),
            Self::Cloud { opts, from } => format!("cloud: {} ({from})", model_label(&opts.model)),
        }
    }
}

/// A model's name for people.
pub fn model_label(model: &str) -> String {
    CLOUD_MODELS
        .iter()
        .find(|(id, _, _)| *id == model.trim())
        .map_or_else(|| model.trim().to_string(), |m| m.1.to_string())
}

/// The plan for `cfg`: reads the GUI's dictation settings (a small file)
/// for "same as dictation", so a change there counts from the next line.
pub fn resolve(cfg: &SttConfig) -> SttPlan {
    match cfg.choice {
        SttChoice::Local => SttPlan::Local("set to local".into()),
        SttChoice::Dictation => {
            let Some(voice) = cfg
                .gui_settings
                .as_deref()
                .and_then(VoiceConfig::from_settings_file)
            else {
                return SttPlan::Local("no dictation settings".into());
            };
            if !voice.cloud_live() {
                return SttPlan::Local("dictation is local".into());
            }
            cloud_plan(&voice, "the dictation settings")
        }
        SttChoice::Cloud => {
            let model = if cfg.cloud.model.trim().is_empty() {
                DEFAULT_CLOUD_MODEL.to_string()
            } else {
                cfg.cloud.model.trim().to_string()
            };
            let base_url = if cfg.cloud.base_url.trim().is_empty() {
                vibe_voice::cloud::endpoint_of(&model).to_string()
            } else {
                cfg.cloud.base_url.trim().to_string()
            };
            let voice = VoiceConfig {
                live_engine: LiveEngine::Cloud,
                cloud: CloudConfig {
                    base_url,
                    model,
                    api_key_env: cfg.cloud.api_key_env.clone(),
                    api_key: cfg.cloud.api_key.clone(),
                },
                ..VoiceConfig::default()
            };
            cloud_plan(&voice, "Jarvis's own key")
        }
    }
}

/// The cloud session's options by the dictation's own rules (the key's
/// lookup, the model, the vocabulary), else local and why.
fn cloud_plan(voice: &VoiceConfig, from: &'static str) -> SttPlan {
    match voice.cloud_options() {
        Ok(mut opts) => {
            for t in KEYTERMS {
                if !opts.keyterms.iter().any(|k| k.eq_ignore_ascii_case(t)) {
                    opts.keyterms.push(t.to_string());
                }
            }
            SttPlan::Cloud { opts, from }
        }
        Err(e) => SttPlan::Local(format!("no cloud: {e}")),
    }
}

/// How long [`CloudStt::finish`] waits for the service's last words.
const FINISH_TIMEOUT: Duration = Duration::from_millis(2500);
/// How often the session's thread reads the service when no audio comes.
const READ_EVERY: Duration = Duration::from_millis(20);

#[derive(Default)]
struct Shared {
    text: String,
    /// The service ended the speaker's turn ([`CloudStream::turn_ended`]).
    ended: bool,
    failed: Option<String>,
    /// For the debug log, once (a text kept after a slow finish).
    note: Option<String>,
}

enum Cmd {
    Audio(Vec<f32>),
    Finish,
}

/// A line streamed to a cloud model: [`Stt`] over a session on its own
/// thread. It fails (see [`Stt::failed`]) when the session can't open or
/// breaks; the listener then hears the line locally.
pub struct CloudStt {
    tx: Option<mpsc::Sender<Cmd>>,
    done: mpsc::Receiver<Result<String, String>>,
    shared: Arc<Mutex<Shared>>,
    label: String,
    /// Nobody reads this line any more (it was heard locally, or dropped):
    /// the session's thread stops streaming (billed) audio and closes.
    cancelled: Arc<AtomicBool>,
}

fn lock(s: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    s.lock().unwrap_or_else(|e| e.into_inner())
}

impl CloudStt {
    /// Opens the session (on its thread: this returns at once).
    pub fn start(opts: CloudOptions) -> Self {
        let (tx, rx) = mpsc::channel();
        let (done_tx, done) = mpsc::channel();
        let shared = Arc::new(Mutex::new(Shared::default()));
        let label = format!("cloud: {}", model_label(&opts.model));
        let sh = Arc::clone(&shared);
        let cancelled = Arc::new(AtomicBool::new(false));
        let cancel = Arc::clone(&cancelled);
        let spawned = std::thread::Builder::new()
            .name("jarvis-ears-cloud".into())
            .spawn(move || {
                let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    session(&opts, &rx, &sh, &done_tx, &cancel)
                }));
                let why = match r {
                    Ok(Ok(())) => return,
                    Ok(Err(e)) => e,
                    Err(_) => "the cloud session crashed".to_string(),
                };
                log::warn!("ears: cloud speech to text: {why}");
                lock(&sh).failed = Some(why.clone());
                let _ = done_tx.send(Err(why));
            });
        if let Err(e) = spawned {
            lock(&shared).failed = Some(format!("couldn't start its thread: {e}"));
        }
        Self {
            tx: Some(tx),
            done,
            shared,
            label,
            cancelled,
        }
    }
}

impl Drop for CloudStt {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

/// The session's thread: connect, stream what comes, answer `Finish`.
fn session(
    opts: &CloudOptions,
    rx: &mpsc::Receiver<Cmd>,
    shared: &Mutex<Shared>,
    done: &mpsc::Sender<Result<String, String>>,
    cancelled: &AtomicBool,
) -> Result<(), String> {
    let t = Instant::now();
    let mut stream = CloudStream::connect(opts).map_err(|e| e.to_string())?;
    log::info!(
        "ears: cloud session open ({}) in {:.2?}",
        opts.model,
        t.elapsed()
    );
    let publish = |stream: &CloudStream| {
        let mut s = lock(shared);
        s.text = stream.text();
        s.ended = stream.turn_ended();
    };
    loop {
        // Opened too late, or given up on: the audio queued isn't sent.
        if cancelled.load(Ordering::SeqCst) {
            log::info!(
                "ears: cloud session: the line no longer needs it ({:.2?} after it began)",
                t.elapsed()
            );
            return Ok(());
        }
        match rx.recv_timeout(READ_EVERY) {
            Ok(Cmd::Audio(mut audio)) => {
                // Whatever else is queued goes in the same push.
                let mut finish = false;
                while let Ok(c) = rx.try_recv() {
                    match c {
                        Cmd::Audio(more) => audio.extend(more),
                        Cmd::Finish => {
                            finish = true;
                            break;
                        }
                    }
                }
                stream.push(&audio).map_err(|e| e.to_string())?;
                publish(&stream);
                if finish {
                    return end(stream, done);
                }
            }
            Ok(Cmd::Finish) => return end(stream, done),
            Err(mpsc::RecvTimeoutError::Timeout) => {
                stream.push(&[]).map_err(|e| e.to_string())?;
                publish(&stream);
            }
            // Dropped (the line was cancelled): the stream's drop ends the
            // session.
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
        }
    }
}

/// The line is over: at once when the service already ended the turn
/// (its text is final; the session is closed after answering), else
/// after asking for the last words.
fn end(mut stream: CloudStream, done: &mpsc::Sender<Result<String, String>>) -> Result<(), String> {
    if stream.turn_ended() {
        let _ = done.send(Ok(stream.text()));
        let _ = stream.finish();
        return Ok(());
    }
    let text = stream.finish().map_err(|e| e.to_string())?;
    if !stream.turn_ended() {
        // The last words never came (only the text so far): the line may
        // stop mid-sentence, so it's heard locally instead.
        return Err("the service never finished the turn".into());
    }
    let _ = done.send(Ok(text));
    Ok(())
}

impl Stt for CloudStt {
    fn push(&mut self, samples: &[f32]) {
        if samples.is_empty() {
            return;
        }
        if let Some(tx) = &self.tx
            && tx.send(Cmd::Audio(samples.to_vec())).is_err()
        {
            self.tx = None;
        }
    }

    fn finish(&mut self) -> Heard {
        let Some(tx) = self.tx.take() else {
            return Heard::default();
        };
        if tx.send(Cmd::Finish).is_err() {
            // The thread is gone: it failed (the reason is in `failed`).
            return Heard::default();
        }
        match self.done.recv_timeout(FINISH_TIMEOUT) {
            Ok(Ok(text)) => Heard {
                text,
                confidence: None,
            },
            Ok(Err(why)) => {
                lock(&self.shared).failed.get_or_insert(why);
                Heard::default()
            }
            Err(_) => {
                self.cancelled.store(true, Ordering::SeqCst);
                let mut s = lock(&self.shared);
                if s.failed.is_none() && s.ended && !s.text.trim().is_empty() {
                    // The service had finished the turn: its text stands.
                    s.note = Some(format!(
                        "the cloud's last words didn't come within {:.1} s: kept the turn it \
                         had finished",
                        FINISH_TIMEOUT.as_secs_f32()
                    ));
                    return Heard {
                        text: s.text.clone(),
                        confidence: None,
                    };
                }
                // A turn in progress: the text may stop mid-sentence, so
                // the whole line is heard locally instead.
                s.failed.get_or_insert_with(|| {
                    format!("no final text within {:.1} s", FINISH_TIMEOUT.as_secs_f32())
                });
                Heard::default()
            }
        }
    }

    fn turn_ended(&mut self) -> bool {
        lock(&self.shared).ended
    }

    fn failed(&mut self) -> Option<String> {
        lock(&self.shared).failed.clone()
    }

    fn take_note(&mut self) -> Option<String> {
        lock(&self.shared).note.take()
    }

    fn label(&self) -> String {
        self.label.clone()
    }
}

/// The GUI's settings file, where its dictation settings are.
pub fn gui_settings_path() -> Option<PathBuf> {
    vibe_client::hosts::gui_settings_path()
}

/// [`resolve`] for a settings file at `gui` (tests, the panel's line).
pub fn resolve_with(settings: &EarsSettings, gui: Option<&Path>) -> SttPlan {
    resolve(&SttConfig::of(settings, gui.map(Path::to_path_buf)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ears(stt: SttChoice) -> EarsSettings {
        EarsSettings {
            stt,
            ..EarsSettings::default()
        }
    }

    #[test]
    fn local_unless_a_cloud_is_set_up() {
        let dir = tempfile::tempdir().unwrap();
        let gui = dir.path().join("gui.json");
        assert_eq!(
            resolve_with(&ears(SttChoice::Local), Some(&gui)),
            SttPlan::Local("set to local".into())
        );
        // No GUI settings; the GUI dictates locally.
        assert_eq!(
            resolve_with(&ears(SttChoice::Dictation), Some(&gui)),
            SttPlan::Local("no dictation settings".into())
        );
        std::fs::write(&gui, r#"{"voice":{"live_engine":"streaming"}}"#).unwrap();
        assert_eq!(
            resolve_with(&ears(SttChoice::Dictation), Some(&gui)),
            SttPlan::Local("dictation is local".into())
        );
    }

    #[test]
    fn the_dictation_cloud_and_key_are_used() {
        let dir = tempfile::tempdir().unwrap();
        let gui = dir.path().join("gui.json");
        std::fs::write(
            &gui,
            r#"{"voice":{"live_engine":"cloud","vocabulary":["Dale"],
                "cloud":{"base_url":"wss://streaming.assemblyai.com/v3/ws",
                         "model":"assemblyai/assemblyai-stt-3-7-realtime","api_key":"aai"}}}"#,
        )
        .unwrap();
        let SttPlan::Cloud { opts, from } = resolve_with(&ears(SttChoice::Dictation), Some(&gui))
        else {
            panic!("not the cloud");
        };
        assert_eq!(from, "the dictation settings");
        assert_eq!(opts.api_key.as_deref(), Some("aai"));
        assert_eq!(opts.url, "wss://streaming.assemblyai.com/v3/ws");
        assert_eq!(opts.keyterms, ["Dale", "Jarvis", "vibed"]);
    }

    #[test]
    fn its_own_cloud_needs_a_key_unless_local() {
        let mut s = ears(SttChoice::Cloud);
        s.cloud_stt.api_key_env = Some("F17_NO_SUCH_KEY_VAR".into());
        match resolve_with(&s, None) {
            SttPlan::Local(why) => assert!(why.contains("F17_NO_SUCH_KEY_VAR"), "{why}"),
            p => panic!("{p:?}"),
        }
        // The model picks its endpoint.
        s.cloud_stt.model = vibe_voice::cloud::ASSEMBLYAI_MODEL.into();
        s.cloud_stt.api_key = Some("k".into());
        s.cloud_stt.api_key_env = None;
        let SttPlan::Cloud { opts, .. } = resolve_with(&s, None) else {
            panic!("not the cloud");
        };
        assert_eq!(opts.url, vibe_voice::cloud::ASSEMBLYAI_STREAMING_URL);
        // A local mock needs no key.
        s.cloud_stt.api_key = None;
        s.cloud_stt.base_url = "ws://127.0.0.1:9/v1".into();
        let p = resolve_with(&s, None);
        assert!(
            matches!(&p, SttPlan::Cloud { opts, .. } if opts.api_key.is_none()),
            "{p:?}"
        );
        assert!(p.label().starts_with("cloud: AssemblyAI"), "{}", p.label());
    }
}
