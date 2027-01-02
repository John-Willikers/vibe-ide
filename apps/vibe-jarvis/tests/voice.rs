//! The voice, end to end: questions to the app, the fake claude
//! (`tests/fake-claude-jarvis.py`, its `report` answers) replying in the
//! style picked, the spoken part going to a fake [`TtsEngine`] and the
//! full text to the panel. Also: a failing engine falling back to the
//! local one, the real Kokoro engine without its model (answers become
//! toasts), stopping a long brief from the tray, and the voice settings.
#![cfg(unix)]

mod common;

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use common::*;
use vibe_client::jarvis::{DebugKind, Event, Request, VoiceSettings, VoiceState, Who};
use vibe_jarvis::app::Jarvis;
use vibe_jarvis::tray::Command;
use vibe_jarvis::voice::VoiceSetup;
use vibe_jarvis::voice::engine::{
    LOCAL_ENGINE, PcmSink, Registry, SpeakOptions, TtsEngine, TtsError, VoiceChoice,
};
use vibe_jarvis::voice::kokoro::KokoroEngine;
use vibe_jarvis::voice::output::{AudioOut, Playback};

/// A fake engine: one chunk per word; fails as told.
struct FakeEngine {
    id: String,
    fail: Mutex<Option<TtsError>>,
    said: Mutex<Vec<(String, SpeakOptions)>>,
}

impl FakeEngine {
    fn new(id: &str) -> Arc<Self> {
        Arc::new(Self {
            id: id.into(),
            fail: Mutex::new(None),
            said: Mutex::new(Vec::new()),
        })
    }

    /// What it was asked to say: a piece (a sentence or two) at a time.
    fn said(&self) -> Vec<String> {
        self.said
            .lock()
            .unwrap()
            .iter()
            .map(|(t, _)| t.clone())
            .collect()
    }

    /// The pieces from the `from`th on, joined: what was heard.
    fn spoken_from(&self, from: usize) -> String {
        self.said().get(from..).unwrap_or_default().join(" ")
    }

    fn spoken(&self) -> String {
        self.spoken_from(0)
    }
}

impl TtsEngine for FakeEngine {
    fn id(&self) -> &str {
        &self.id
    }
    fn label(&self) -> String {
        format!("Fake {}", self.id)
    }
    fn voices(&self) -> Vec<VoiceChoice> {
        vec![
            VoiceChoice {
                id: "deep".into(),
                label: "Deep".into(),
            },
            VoiceChoice {
                id: "bright".into(),
                label: "Bright".into(),
            },
        ]
    }
    fn check(&self) -> Result<(), TtsError> {
        self.fail.lock().unwrap().clone().map_or(Ok(()), Err)
    }
    fn synthesize(
        &self,
        text: &str,
        opts: &SpeakOptions,
        sink: PcmSink<'_>,
    ) -> Result<(), TtsError> {
        self.check()?;
        self.said
            .lock()
            .unwrap()
            .push((text.to_string(), opts.clone()));
        for w in text.split_whitespace() {
            if !sink(&vec![0.1; w.len() * 10], 24_000) {
                return Err(TtsError::Stopped);
            }
        }
        Ok(())
    }
}

/// A fake output: playing takes `drain_ms` per utterance (or until stopped).
#[derive(Default)]
struct FakeOut {
    drain_ms: u64,
    samples: Arc<Mutex<usize>>,
}

struct FakePlayback {
    drain_ms: u64,
    samples: Arc<Mutex<usize>>,
}

impl Playback for FakePlayback {
    fn write(&mut self, samples: &[f32], _rate: u32) -> Result<(), String> {
        *self.samples.lock().unwrap() += samples.len();
        Ok(())
    }
    fn drain(&mut self, stop: &AtomicBool) -> Result<(), String> {
        let until = Instant::now() + Duration::from_millis(self.drain_ms);
        while Instant::now() < until && !stop.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(())
    }
    fn clear(&mut self) {}
}

impl AudioOut for FakeOut {
    fn devices(&self) -> Vec<String> {
        vec!["Headphones".into(), "Speakers".into()]
    }
    fn open(&self, _device: &str) -> Result<Box<dyn Playback>, String> {
        Ok(Box::new(FakePlayback {
            drain_ms: self.drain_ms,
            samples: Arc::clone(&self.samples),
        }))
    }
}

/// A voice made of `engines`, playing on `out`, settings in `tmp`.
fn setup(tmp: &Path, engines: Vec<Arc<dyn TtsEngine>>, out: Arc<FakeOut>) -> VoiceSetup {
    VoiceSetup {
        settings_path: Some(tmp.join("jarvis.json")),
        registry: Arc::new(move || {
            let mut r = Registry::new();
            for e in &engines {
                r.register_engine(Arc::clone(e));
            }
            r
        }),
        out,
        kokoro: None,
    }
}

/// The app with the fake claude and `voice`.
async fn start(tmp: &Path, voice: VoiceSetup) -> (Arc<Jarvis>, Arc<RecordingUi>) {
    setup_env();
    let mut cfg = app_config(tmp, vec![]);
    cfg.voice = Some(voice);
    let ui = Arc::new(RecordingUi::default());
    let jarvis = Jarvis::start(cfg, ui.clone()).await.unwrap();
    (jarvis, ui)
}

/// Ask over the pipe (as the panel does): the answer's text.
async fn ask(jarvis: &Jarvis, id: u64, text: &str) -> String {
    let ev = vibe_client::jarvis::call(
        &jarvis.cfg.endpoint,
        Request::Ask {
            id,
            text: text.into(),
        },
    )
    .await
    .unwrap();
    let Event::Answer { text, is_error, .. } = ev else {
        panic!("{ev:?}")
    };
    assert!(!is_error, "{text}");
    text
}

fn sentences(s: &str) -> usize {
    s.matches(['.', '!', '?']).count()
}

fn has_debug(j: &Jarvis, kind: DebugKind, text: &str) -> bool {
    j.hub
        .panel()
        .debug
        .iter()
        .any(|d| d.kind == kind && d.text.contains(text))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_style_is_picked_spoken_and_shown_in_full() {
    let tmp = tempfile::tempdir().unwrap();
    let local = FakeEngine::new(LOCAL_ENGINE);
    let (jarvis, ui) = start(
        tmp.path(),
        setup(
            tmp.path(),
            vec![local.clone()],
            Arc::new(FakeOut::default()),
        ),
    )
    .await;

    // The brief, by default.
    let full = ask(&jarvis, 1, "report the server").await;
    assert_eq!(
        full,
        "Full text (brief) on the server:\n- detail one (src/main.rs)\n- detail two"
    );
    assert!(has_debug(&jarvis, DebugKind::Brain, "style: the brief"));
    let brief = "Here's the brief on the server, boss. One thing needs you. Next up is the merge.";
    wait_for("the brief spoken", || local.spoken() == brief).await;
    // Made a sentence or two at a time.
    assert_eq!(
        local.said(),
        [
            "Here's the brief on the server, boss.",
            "One thing needs you. Next up is the merge."
        ]
    );
    let spoken = &local.spoken();
    // The panel has the full text, and what was said.
    let line = jarvis.hub.panel().conversation.last().cloned().unwrap();
    assert_eq!(line.who, Who::Jarvis);
    assert_eq!(line.text, full);
    assert_eq!(&line.spoken, spoken);

    // The short and skinny: two sentences.
    let n = local.said().len();
    let full = ask(&jarvis, 2, "report the server, short and skinny").await;
    assert!(full.starts_with("Full text (short)"), "{full}");
    assert!(has_debug(
        &jarvis,
        DebugKind::Brain,
        "style: the short and skinny"
    ));
    wait_for("the short one spoken", || {
        local.spoken_from(n).ends_with("That's the whole of it.")
    })
    .await;
    assert_eq!(
        sentences(&local.spoken_from(n)),
        2,
        "{}",
        local.spoken_from(n)
    );

    // Tell me more: a drill into what was named.
    let n = local.said().len();
    let full = ask(&jarvis, 3, "report the merge. Tell me more about it").await;
    assert!(full.starts_with("Full text (more)"), "{full}");
    assert!(has_debug(&jarvis, DebugKind::Brain, "style: tell me more"));
    wait_for("the drill-down spoken", || {
        local.spoken_from(n).ends_with("And on.")
    })
    .await;
    assert!(
        local.spoken_from(n).starts_with("More about the merge"),
        "{}",
        local.spoken_from(n)
    );

    // The brain got the tag each time.
    assert_eq!(ask(&jarvis, 4, "style").await, "style: brief");
    assert_eq!(
        ask(&jarvis, 5, "style, the short version").await,
        "style: short"
    );
    // Spoken, so no toasts; and the voice never broke.
    assert!(ui.toasts.lock().unwrap().is_empty(), "{:?}", ui.toasts);
    assert!(!ui.voice.lock().unwrap().contains(&VoiceState::Broken));
    assert!(ui.voice.lock().unwrap().contains(&VoiceState::Speaking));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_failing_engine_falls_back_to_the_local_one_silently() {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::write(
        tmp.path().join("jarvis.json"),
        r#"{"voice":{"engine":"cloud","voice":"bright"}}"#,
    )
    .unwrap();
    let local = FakeEngine::new(LOCAL_ENGINE);
    let cloud = FakeEngine::new("cloud");
    *cloud.fail.lock().unwrap() = Some(TtsError::Unavailable("out of credit".into()));
    let (jarvis, ui) = start(
        tmp.path(),
        setup(
            tmp.path(),
            vec![local.clone(), cloud.clone()],
            Arc::new(FakeOut::default()),
        ),
    )
    .await;
    assert_eq!(jarvis.hub.status().voice.settings.engine, "cloud");
    ask(&jarvis, 1, "report the build").await;
    wait_for("spoken locally", || !local.said().is_empty()).await;
    assert!(cloud.said().is_empty());
    // The local engine gets its own default voice, not the cloud's.
    assert_eq!(local.said.lock().unwrap()[0].1.voice, "");
    wait_for("the fallback in the debug log", || {
        has_debug(
            &jarvis,
            DebugKind::Voice,
            "Fake cloud failed; Fake kokoro spoke instead",
        )
    })
    .await;
    // Silent: no toast, no breakage.
    assert!(ui.toasts.lock().unwrap().is_empty());
    assert_ne!(jarvis.hub.status().voice.state, VoiceState::Broken);
}

/// An empty models folder for the whole test binary (set once: tests run
/// in parallel threads).
fn no_models() -> &'static Path {
    static DIR: OnceLock<tempfile::TempDir> = OnceLock::new();
    DIR.get_or_init(|| {
        let d = tempfile::tempdir().unwrap();
        // SAFETY: set once, before the first Kokoro engine looks.
        unsafe { std::env::set_var("VIBE_MODELS_DIR", d.path()) };
        d
    })
    .path()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn without_the_kokoro_model_answers_are_toasts_and_in_the_panel() {
    let models = no_models();
    let tmp = tempfile::tempdir().unwrap();
    let kokoro: Arc<dyn TtsEngine> = Arc::new(KokoroEngine::default());
    let (jarvis, ui) = start(
        tmp.path(),
        setup(tmp.path(), vec![kokoro], Arc::new(FakeOut::default())),
    )
    .await;
    assert!(std::fs::read_dir(models).unwrap().next().is_none());
    let full = ask(&jarvis, 1, "report the server").await;
    // The toast has the spoken part; the panel the full text.
    wait_for("the answer as a toast", || {
        ui.toasts_with("Here's the brief on the server, boss.") == 1
    })
    .await;
    let panel = jarvis.hub.panel();
    assert!(
        panel
            .conversation
            .iter()
            .any(|c| c.who == Who::Jarvis && c.text == full)
    );
    // Said once: he can't talk (a notice in the panel, and a toast).
    wait_for("the voice broken", || {
        jarvis.hub.status().voice.state == VoiceState::Broken
    })
    .await;
    let status = jarvis.hub.status();
    assert!(
        status.voice.detail.contains("isn't downloaded"),
        "{}",
        status.voice.detail
    );
    wait_for("the notice", || {
        ui.toasts_with("I can't talk right now") == 1
    })
    .await;
    assert!(ui.voice.lock().unwrap().contains(&VoiceState::Broken));
    assert!(has_debug(&jarvis, DebugKind::Voice, "couldn't speak"));
    // The next answer is a toast too, with no second notice.
    ask(&jarvis, 2, "report the build, short and skinny").await;
    wait_for("the second toast", || {
        ui.toasts_with("Short and skinny on the build") == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(ui.toasts_with("I can't talk right now"), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_long_brief_can_be_stopped_from_the_tray_and_the_panel() {
    let tmp = tempfile::tempdir().unwrap();
    let local = FakeEngine::new(LOCAL_ENGINE);
    // Each utterance takes 20 s to play.
    let out = Arc::new(FakeOut {
        drain_ms: 20_000,
        ..Default::default()
    });
    let (jarvis, _ui) = start(tmp.path(), setup(tmp.path(), vec![local.clone()], out)).await;
    ask(&jarvis, 1, "report everything").await;
    wait_for("speaking", || {
        jarvis.hub.status().voice.state == VoiceState::Speaking
    })
    .await;
    assert!(jarvis.hub.is_speaking());
    let t = Instant::now();
    jarvis.handle(Command::StopSpeaking).await;
    wait_for("stopped", || !jarvis.hub.is_speaking()).await;
    assert!(t.elapsed() < Duration::from_secs(5));
    wait_for("ready again", || {
        jarvis.hub.status().voice.state == VoiceState::Ready
    })
    .await;

    // The panel's Stop talking (over the pipe).
    ask(&jarvis, 2, "report more things").await;
    wait_for("speaking again", || jarvis.hub.is_speaking()).await;
    vibe_client::jarvis::call(&jarvis.cfg.endpoint, Request::StopSpeaking)
        .await
        .unwrap();
    wait_for("stopped again", || !jarvis.hub.is_speaking()).await;
    // Two briefs begun (each a piece or two), nothing after them.
    let begun = local.said();
    assert_eq!(
        begun
            .iter()
            .filter(|s| s.starts_with("Here's the brief"))
            .count(),
        2,
        "{begun:?}"
    );
    assert!(begun.len() <= 4, "{begun:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn voice_settings_are_shown_changed_and_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let local = FakeEngine::new(LOCAL_ENGINE);
    let (jarvis, ui) = start(
        tmp.path(),
        setup(
            tmp.path(),
            vec![local.clone()],
            Arc::new(FakeOut::default()),
        ),
    )
    .await;
    let v = jarvis.hub.status().voice;
    assert_eq!(v.state, VoiceState::Ready);
    assert_eq!(v.settings, VoiceSettings::default());
    assert_eq!(v.engines.len(), 1);
    assert_eq!(v.engines[0].id, LOCAL_ENGINE);
    assert_eq!(v.voices[0].id, "deep");
    assert_eq!(v.devices, ["Headphones", "Speakers"]);

    // The panel changes them (speed kept in range).
    let wanted = VoiceSettings {
        voice: "bright".into(),
        speed: 9.0,
        output_device: "Headphones".into(),
        ..Default::default()
    };
    vibe_client::jarvis::call(
        &jarvis.cfg.endpoint,
        Request::SetVoice {
            settings: wanted.clone(),
        },
    )
    .await
    .unwrap();
    wait_for("the new settings shown", || {
        jarvis.hub.status().voice.settings.voice == "bright"
    })
    .await;
    assert_eq!(jarvis.hub.status().voice.settings.speed, 2.0);
    let kept = vibe_jarvis::settings::JarvisSettings::load_from(&tmp.path().join("jarvis.json"));
    assert_eq!(kept.voice.voice, "bright");
    assert_eq!(kept.voice.speed, 2.0);
    ask(&jarvis, 1, "report the plan").await;
    wait_for("spoken", || {
        local.spoken().ends_with("Next up is the merge.")
    })
    .await;
    let spoken = local.said().len();
    let opts = local.said.lock().unwrap()[0].1.clone();
    assert_eq!(opts.voice, "bright");
    assert_eq!(opts.speed, 2.0);

    // Off: toasts, nothing spoken.
    vibe_client::jarvis::call(
        &jarvis.cfg.endpoint,
        Request::SetVoice {
            settings: VoiceSettings {
                enabled: false,
                ..wanted
            },
        },
    )
    .await
    .unwrap();
    wait_for("off", || jarvis.hub.status().voice.state == VoiceState::Off).await;
    ask(&jarvis, 2, "report the queue").await;
    wait_for("a toast", || {
        ui.toasts_with("Here's the brief on the queue") == 1
    })
    .await;
    assert_eq!(local.said().len(), spoken);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn escalations_and_job_gists_are_spoken() {
    let tmp = tempfile::tempdir().unwrap();
    let local = FakeEngine::new(LOCAL_ENGINE);
    let (jarvis, _ui) = start(
        tmp.path(),
        setup(
            tmp.path(),
            vec![local.clone()],
            Arc::new(FakeOut::default()),
        ),
    )
    .await;
    let chew = vibe_jarvis::jobs::CHEW;
    // Through the brain: it calls `escalate`; "Let me chew on that" is
    // spoken whatever the brain's own words.
    let q = format!(
        "tool escalate {}",
        serde_json::json!({"request": "why is CI red?", "tier": "opus", "reason": "root cause"})
    );
    let (a, is_error) = jarvis.ask(&q).await;
    assert!(!is_error, "{a}");
    assert!(a.contains(chew), "{a}");
    wait_for("the chew spoken", || local.spoken().contains(chew)).await;
    // The job's gist comes back and is spoken too.
    wait_for("the gist spoken", || {
        local
            .said()
            .iter()
            .any(|s| s.starts_with("Here's the gist, boss: Gist: why is CI red?"))
    })
    .await;
    // An override phrase: the brain isn't asked; still spoken.
    let (a, _) = jarvis
        .ask("Think hard on this: why is the parser stuck?")
        .await;
    assert_eq!(a, chew);
    wait_for("the override's gist spoken", || {
        local
            .said()
            .iter()
            .any(|s| s.contains("Gist: why is the parser stuck?"))
    })
    .await;
    assert!(local.said().iter().any(|s| s.as_str() == chew));
}
