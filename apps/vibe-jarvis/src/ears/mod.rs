//! Jarvis's ears: an always-on microphone (the user wears headphones, so
//! no echo cancellation) listening for "hey Jarvis" / "yo Jarvis".
//!
//! - [`listener`]: the listening thread: the microphone drained into a
//!   [`ring::Ring`], the wake word spotter on every chunk, what follows;
//! - [`engines`]: the spotter, transcriber and voice check it runs on
//!   (sherpa-onnx, or fakes in tests); [`vad`]: is someone talking?
//!
//! The thread only hears; this module decides what to do about it
//! ([`crate::app::Jarvis::run_ears`]) and keeps the ears' part of the
//! status ([`EarsView`]).
//!
//! The wake word (or the hotkey, or a reply after he spoke up) opens a
//! conversation ([`conversation`]): the user talks without the wake word
//! until they dismiss him, the brain says it's done, or it goes quiet.

pub mod addressee;
pub mod conversation;
pub mod engines;
pub mod enroll;
pub mod hotkey;
pub mod listener;
pub mod phrases;
pub mod ring;
pub mod stt;
pub mod vad;

use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc::UnboundedReceiver;
use vibe_client::jarvis::{DebugKind, EarsSettings, EarsState};

use crate::app::Jarvis;
use conversation::Close;
use engines::{Engines, SherpaEngines};
use listener::{
    Control, EarsEvent, Listener, ListenerConfig, MicFn, Trigger, Utterance, VoiceScore,
};

/// How the app's ears are set up ([`crate::app::Config::ears`]).
#[derive(Clone)]
pub struct EarsSetup {
    /// Where the ears' settings are kept (`jarvis.json`); `None`: not kept.
    pub settings_path: Option<PathBuf>,
    /// Where the user's voiceprint is kept; `None`: not kept (tests).
    pub voiceprint_path: Option<PathBuf>,
    /// The microphone.
    pub mic: MicFn,
    pub engines: Arc<dyn Engines>,
    pub listener: ListenerConfig,
    /// The "talking to me?" model check.
    pub check: addressee::CheckConfig,
    /// The GUI's settings file, for "same as dictation" speech to text;
    /// `None`: none (that's local then).
    pub gui_settings: Option<PathBuf>,
}

impl std::fmt::Debug for EarsSetup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EarsSetup")
            .field("settings_path", &self.settings_path)
            .field("listener", &self.listener)
            .finish_non_exhaustive()
    }
}

impl EarsSetup {
    /// The real thing: the system's microphone, sherpa-onnx, settings in
    /// `settings_path`.
    pub fn real(settings_path: Option<PathBuf>) -> Self {
        Self {
            settings_path,
            voiceprint_path: Some(enroll::default_path()),
            mic: Arc::new(|device: &str| {
                let device = (!device.is_empty()).then(|| device.to_string());
                Box::new(vibe_voice::CpalSource::new(device)) as Box<dyn vibe_voice::AudioSource>
            }),
            engines: Arc::new(SherpaEngines::default()),
            listener: ListenerConfig::default(),
            check: addressee::CheckConfig::default(),
            gui_settings: stt::gui_settings_path(),
        }
    }
}

/// The running ears.
pub struct Ears {
    pub setup: EarsSetup,
    pub control: Arc<Control>,
    settings: Mutex<EarsSettings>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Starting and stopping the listener, one at a time (off then on:
    /// the off lands first).
    lifecycle: Arc<tokio::sync::Mutex<()>>,
    /// Bumped by every off / on: a stale listener's events are dropped.
    generation: std::sync::atomic::AtomicU64,
    /// One brain turn from the ears at a time.
    turn_lock: tokio::sync::Mutex<()>,
}

impl Ears {
    pub fn new(setup: EarsSetup) -> Arc<Self> {
        let settings = setup
            .settings_path
            .as_deref()
            .map(|p| crate::settings::JarvisSettings::load_from(p).ears)
            .unwrap_or_default();
        let control = Arc::new(Control::default());
        *control.device.lock().unwrap_or_else(|e| e.into_inner()) = settings.input_device.clone();
        control.set_voice_threshold(settings.voice_threshold);
        control.set_conversation_idle(idle_of(&settings));
        control.set_stt(stt::SttConfig::of(&settings, setup.gui_settings.clone()));
        let print = setup
            .voiceprint_path
            .as_deref()
            .and_then(enroll::Voiceprint::load);
        *control.voiceprint.lock().unwrap_or_else(|e| e.into_inner()) = print.map(|p| p.embedding);
        Arc::new(Self {
            setup,
            control,
            settings: Mutex::new(settings),
            thread: Mutex::new(None),
            lifecycle: Arc::new(tokio::sync::Mutex::new(())),
            generation: std::sync::atomic::AtomicU64::new(0),
            turn_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn settings(&self) -> EarsSettings {
        self.settings
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// People are talking: someone's voice was heard within `within`,
    /// wake word or not (#211 waits for a gap before speaking up).
    pub fn voice_active(&self, within: std::time::Duration) -> bool {
        self.control.voice_active(within)
    }

    /// When someone last talked (Unix ms; `None`: nobody yet).
    pub fn last_voice_ms(&self) -> Option<u64> {
        self.control.last_voice_ms()
    }

    /// Stop the listening thread (quitting, tests).
    pub fn shut_down(&self) {
        self.control.stop.store(true, Ordering::SeqCst);
        let t = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take();
        if let Some(t) = t {
            let _ = t.join();
        }
    }
}

impl Drop for Ears {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::SeqCst);
    }
}

/// The settings' hotkey, parsed (`None`: none set).
pub fn hotkey_of(settings: &EarsSettings) -> Result<Option<hotkey::Hotkey>, String> {
    if !settings.enabled || settings.hotkey.trim().is_empty() {
        return Ok(None);
    }
    hotkey::parse(&settings.hotkey).map(Some)
}

/// The hotkey the tray should register ("" for none).
pub fn hotkey_spec(settings: &EarsSettings) -> String {
    match hotkey_of(settings) {
        Ok(Some(_)) => settings.hotkey.trim().to_string(),
        _ => String::new(),
    }
}

/// A conversation's quiet spell, from the settings.
pub fn idle_of(settings: &EarsSettings) -> std::time::Duration {
    std::time::Duration::from_secs(u64::from(settings.conversation_idle_secs.clamp(2, 600)))
}

/// What he says when he didn't get it.
pub const SAY_AGAIN: &str = "Say again?";

/// How an utterance was heard, for the model check.
pub fn how_heard(u: &Utterance, last_said: &str) -> String {
    let mut how = match u.trigger {
        Trigger::Wake(p) => format!("right after the wake phrase \"{}\"", p.text()),
        Trigger::Hotkey => "the user pressed the push-to-talk key".to_string(),
        Trigger::FollowUp => format!(
            "no wake phrase: in the seconds after Jarvis told the user \"{}\"",
            last_said.trim()
        ),
        Trigger::Conversation => "no wake phrase needed: in a conversation with Jarvis (the \
                                  user called him a moment ago and they are talking)"
            .to_string(),
    };
    if u.speech_before {
        how.push_str("; someone was already talking just before the wake phrase");
    }
    how
}

/// An utterance's particulars, for the debug log.
pub fn describe(u: &Utterance) -> String {
    let how = match u.trigger {
        Trigger::Wake(p) => format!("after \"{}\"", p.text()),
        Trigger::Hotkey => "push-to-talk".to_string(),
        Trigger::FollowUp => "in the follow-up window".to_string(),
        Trigger::Conversation => "in the conversation".to_string(),
    };
    let conf = u.confidence.map_or_else(
        || "confidence unknown".to_string(),
        |c| format!("confidence {c:.2}"),
    );
    let voice = u.voice.label();
    let mut d = format!("{how}, {:.1} s, {conf}, {voice}", u.secs);
    if u.speech_before {
        d.push_str(", someone was talking just before the wake word");
    }
    if u.barged {
        d.push_str(", cut in while he talked");
    }
    if !u.stt.is_empty() {
        d.push_str(&format!(
            "; heard by {}, the text {:.2}s after the speech ended",
            u.stt, u.latency
        ));
    }
    d
}

impl Jarvis {
    /// The ears' life: prepare the engines (downloads), start the
    /// listening thread, and act on what it hears until it stops.
    pub async fn run_ears(self: Arc<Self>) {
        let Some(ears) = self.ears.clone() else {
            return;
        };
        let lifecycle = ears.lifecycle.lock().await;
        let generation = ears.generation.load(Ordering::SeqCst);
        if !ears.settings().enabled {
            self.set_ears_state(EarsState::Off, "");
            return;
        }
        self.set_ears_state(EarsState::Starting, "");
        // A listener still stopping (turned off and on again) goes first.
        let old = Arc::clone(&ears);
        let _ = tokio::task::spawn_blocking(move || old.shut_down()).await;
        ears.control.stop.store(false, Ordering::SeqCst);
        // A fresh listener: no conversation, no turns left from the old
        // one's lines (dropped as stale on the way).
        ears.control.close_conversation();
        self.hub.update_status(|s| s.ears.conversation = false);
        // The microphones to pick from (the panel's Ears tab).
        if let Ok(Ok(devices)) = tokio::task::spawn_blocking(vibe_voice::list_input_devices).await {
            let names: Vec<String> = devices.into_iter().map(|d| d.name).collect();
            self.hub.update_status(|s| s.ears.devices = names);
        }
        let engines = Arc::clone(&ears.setup.engines);
        let hub = Arc::clone(&self.hub);
        let prepared = tokio::task::spawn_blocking(move || {
            engines.prepare(&mut |line: &str| {
                hub.update_status(|s| {
                    s.ears.state = EarsState::Downloading;
                    s.ears.detail = line.to_string();
                });
            })
        })
        .await
        .unwrap_or_else(|e| Err(e.to_string()));
        let stt = stt::resolve(&ears.control.stt_config()).label();
        self.hub.update_status(|s| {
            s.ears.enrolled = ears.control.voiceprint().is_some();
            s.ears.stt = stt;
        });
        if let Err(why) = prepared {
            self.hub
                .debug(DebugKind::Ears, "the ears can't start", &why);
            self.set_ears_state(EarsState::Broken, &why);
            return;
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let hub = Arc::clone(&self.hub);
        let listener = match Listener::new(
            ears.setup.listener.clone(),
            Arc::clone(&ears.setup.mic),
            Arc::clone(&ears.setup.engines),
            Arc::clone(&ears.control),
            Arc::new(move || hub.is_speaking()),
            tx,
        ) {
            Ok(l) => l,
            Err(why) => {
                self.hub
                    .debug(DebugKind::Ears, "the ears can't start", &why);
                self.set_ears_state(EarsState::Broken, &why);
                return;
            }
        };
        match std::thread::Builder::new()
            .name("jarvis-ears".into())
            .spawn(move || listener.run())
        {
            Ok(t) => {
                *ears.thread.lock().unwrap_or_else(|e| e.into_inner()) = Some(t);
                let settings = ears.settings();
                if let Err(e) = hotkey_of(&settings) {
                    self.hub
                        .debug(DebugKind::Ears, "the push-to-talk hotkey won't do", &e);
                }
                self.hub.ui().hotkey(&hotkey_spec(&settings));
            }
            Err(e) => {
                self.set_ears_state(EarsState::Broken, &e.to_string());
                return;
            }
        }
        drop(lifecycle);
        self.ears_events(rx, generation).await;
    }

    async fn ears_events(self: &Arc<Self>, mut rx: UnboundedReceiver<EarsEvent>, generation: u64) {
        while let Some(ev) = rx.recv().await {
            // Turned off (and maybe on again) since: not this listener's.
            let Some(ears) = &self.ears else { return };
            if ears.generation.load(Ordering::SeqCst) != generation {
                return;
            }
            match ev {
                EarsEvent::State(state, detail) => {
                    let was = self.hub.status().ears.state;
                    self.set_ears_state(state, &detail);
                    self.mic_notice(was, state, &detail);
                }
                EarsEvent::Debug(text, detail) => self.hub.debug(DebugKind::Ears, &text, &detail),
                EarsEvent::Heard(u) => self.heard(u),
                EarsEvent::EnrollProgress(p) => {
                    self.hub
                        .update_status(|s| s.ears.enroll_progress = p.min(1.0));
                }
                EarsEvent::Enrolled(made) => self.enrolled(made),
                EarsEvent::FollowUp(open) => self.hub.update_status(|s| s.ears.follow_up = open),
                EarsEvent::ConversationClosed(why) => self.conversation_closed(why),
                EarsEvent::Barge { phrase, .. } => {
                    // Cut him off at once; "hold up" / "Jarvis, stop" then
                    // listen for what the user wants (a wake phrase, or
                    // plain talk, is already being heard). The user cutting
                    // in stops a computer-use run too.
                    self.hub.stop_speaking();
                    self.stop_computer("the user cut in");
                    if phrase.is_some_and(|p| !p.wakes()) {
                        self.follow_up();
                    }
                }
                EarsEvent::Stt(label) => {
                    self.hub
                        .debug(DebugKind::Ears, &format!("speech to text: {label}"), "");
                    self.hub.update_status(|s| s.ears.stt = label);
                }
            }
        }
    }

    /// An utterance: what to do about it (on its own task: the
    /// "talking to me?" check may ask a model).
    fn heard(self: &Arc<Self>, u: Utterance) {
        let me = Arc::clone(self);
        tokio::spawn(async move { me.act_on(u).await });
    }

    async fn act_on(self: Arc<Self>, u: Utterance) {
        let Some(ears) = self.ears.clone() else {
            return;
        };
        // "End of speech → first sound" is timed from the end of the
        // speech (the text came `latency` after it).
        let heard = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs_f32(
                u.latency.clamp(0.0, 30.0),
            ))
            .unwrap_or_else(std::time::Instant::now);
        let users = self.users_line(&ears, &u);
        if users && !self.act(&ears, &u, heard).await {
            // The user's words, taken here (a dismiss, a hold phrase, a
            // line for someone else, "Say again?"): they confirm nothing
            // the brain read back.
            self.swallowed(&u.text);
        }
        // In a conversation a line of the user's ends listening on (the
        // quiet spell counted again once he's done talking); anyone else's
        // leaves the spell running.
        if users && ears.control.in_conversation() {
            self.follow_up();
        }
        if u.turn {
            ears.control.end_turn();
        }
    }

    /// The line is the user's, to act on: their voice (the hotkey is their
    /// own hand), and a conversation line while it's still open. Else
    /// logged "ignored: ...".
    fn users_line(&self, ears: &Ears, u: &Utterance) -> bool {
        let log = |text: &str, detail: &str| self.hub.debug(DebugKind::Ears, text, detail);
        log(&format!("heard: \"{}\"", u.text), &describe(u));
        // Only the user: other voices (someone in the room, the TV) are
        // dropped.
        let threshold = ears.settings().voice_threshold;
        let voice_ok = match (u.trigger, &u.voice) {
            (Trigger::Hotkey, _) => true,
            (_, VoiceScore::Score(v)) if *v < threshold => {
                log(
                    &format!("ignored: another voice ({v:.2} < {threshold:.2})"),
                    &u.text,
                );
                false
            }
            // Enrolled but unchecked: never taken for the user.
            (_, VoiceScore::Failed(why)) => {
                log(
                    &format!("ignored: couldn't check the voice ({why})"),
                    &u.text,
                );
                false
            }
            (_, VoiceScore::Score(v)) => {
                log(&format!("accepted: the user's voice ({v:.2})"), "");
                true
            }
            // Without the wake word, anyone's voice would do: only with a
            // voiceprint.
            (Trigger::Conversation | Trigger::FollowUp, VoiceScore::NotEnrolled) => {
                log(
                    "ignored: no voiceprint, conversation lines need one",
                    &u.text,
                );
                false
            }
            (_, VoiceScore::NotEnrolled) => {
                log(
                    "accepted: no voiceprint to check against yet",
                    "teach me the user's voice (the tray's \"Teach Jarvis my voice\")",
                );
                true
            }
        };
        // The user's, but heard just before a dismiss, a mute or the
        // brain's end: words that confirm nothing.
        if voice_ok && u.trigger == Trigger::Conversation && !ears.control.in_conversation() {
            log("ignored: the conversation closed", &u.text);
            self.swallowed(&u.text);
            return false;
        }
        voice_ok
    }

    /// A line of the user's: what to do about it. True when the brain
    /// heard it (else the words were taken here).
    async fn act(
        self: &Arc<Self>,
        ears: &Arc<Ears>,
        u: &Utterance,
        heard: std::time::Instant,
    ) -> bool {
        let log = |text: &str, detail: &str| self.hub.debug(DebugKind::Ears, text, detail);
        let in_conv = u.trigger == Trigger::Conversation || ears.control.in_conversation();
        // A call: the wake word or the hotkey (it opens a conversation).
        let call = matches!(u.trigger, Trigger::Wake(_) | Trigger::Hotkey);
        let settings = ears.settings();
        // "Later Jarvis", "thanks Jarvis": the end of the conversation.
        if in_conv && phrases::sign_off(&u.text) {
            self.obey(phrases::Command::Dismiss, &u.text);
            return false;
        }
        let (text, vocative) = phrases::strip_wake(&u.text);
        // About him ("I told Jarvis to go quiet"), or to someone else
        // ("hold on babe"): never a command, and a conversation stays open.
        let rules = addressee::rules(&text, vocative, u.trigger, u.speech_before);
        match rules {
            Some(addressee::Verdict::AboutMe) => {
                log("talking to me? about me, by the rules", "");
                log("ignored: talking about me, not to me", &text);
                return false;
            }
            Some(addressee::Verdict::Others) => {
                log("talking to me? to someone else, by the rules", "");
                log("ignored: talking to someone else", &text);
                return false;
            }
            _ => {}
        }
        // Dismissed, muted, stopped: at once, no questions asked.
        if let Some(c) = phrases::command(&text) {
            self.obey(c, &text);
            return false;
        }
        // "Not right now" / "what you got?" after he spoke up: at once too.
        if let Some(reply) = self.on_hold_phrase(&text) {
            log(&format!("hold phrase: \"{text}\""), "");
            self.hub.user_spoke(&text);
            if !reply.is_empty() {
                self.hub.jarvis_said(&reply);
            }
            return false;
        }
        if text.is_empty() {
            if matches!(u.trigger, Trigger::Wake(_)) {
                // Just the wake word: he's listening.
                self.open_conversation(u);
                self.hub.jarvis_said("Yes, boss?");
                self.follow_up();
            }
            return false;
        }
        // Never a guess: a mumble gets "Say again?".
        if let Some(c) = u.confidence
            && c < settings.min_confidence
        {
            log(
                &format!(
                    "not sure what I heard ({c:.2} < {:.2}): asking again",
                    settings.min_confidence
                ),
                &text,
            );
            if call {
                self.open_conversation(u);
            }
            self.say_again();
            return false;
        }
        // Talking to him, or about him?
        let verdict = match rules {
            Some(v) => {
                log(&format!("talking to me? {}, by the rules", v.label()), "");
                v
            }
            None => {
                let check = addressee::Check {
                    cfg: ears.setup.check.clone(),
                };
                let dir = self.cfg.brain.work_dir.join("ears");
                match check
                    .ask(
                        &self.brain.claude(),
                        &dir,
                        &u.text,
                        &how_heard(u, &self.last_spoken()),
                        &self.last_exchange(),
                    )
                    .await
                {
                    Ok(v) => {
                        log(&format!("talking to me? {}, the model says", v.label()), "");
                        v
                    }
                    // In a conversation the default is "to me".
                    Err(e) if in_conv => {
                        log(
                            "talking to me? couldn't check: to me (in a conversation)",
                            &e,
                        );
                        addressee::Verdict::ToMe
                    }
                    Err(e) => {
                        log("talking to me? couldn't check: unclear", &e);
                        addressee::Verdict::Unclear
                    }
                }
            }
        };
        match verdict {
            addressee::Verdict::AboutMe => {
                log("ignored: talking about me, not to me", &text);
                return false;
            }
            addressee::Verdict::Others => {
                log("ignored: talking to someone else", &text);
                return false;
            }
            addressee::Verdict::Unclear => {
                log("unclear: asking again", &text);
                if call {
                    self.open_conversation(u);
                }
                self.say_again();
                return false;
            }
            addressee::Verdict::ToMe => {}
        }
        // While a turn of the user's runs, their words go straight into
        // it.
        if !(u.trigger == Trigger::Conversation && !ears.control.in_conversation())
            && let Some(_turn) = self.try_add(&text, heard)
        {
            log("accepted (into the running turn)", &text);
            self.open_conversation(u);
            return true;
        }
        // Else one brain turn at a time; a conversation line waiting for
        // its turn is dropped if the conversation closed meanwhile.
        let _turn = ears.turn_lock.lock().await;
        if u.trigger == Trigger::Conversation && !ears.control.in_conversation() {
            log("ignored: the conversation closed", &text);
            return false;
        }
        log("accepted", &text);
        self.open_conversation(u);
        let turn = self.converse_at(&text, heard).await;
        if turn.end {
            match self.pending_question() {
                Some(why) => log(
                    &format!("the brain would end the conversation, but {why}: listening on"),
                    "",
                ),
                None => {
                    self.close_conversation(Close::BrainEnded);
                }
            }
        } else if !ears.control.in_conversation() && self.last_spoken().trim_end().ends_with('?') {
            // Closed meanwhile, and he asked something back: listen for
            // the answer.
            self.follow_up();
        }
        true
    }

    /// The user's words didn't go to the brain: the gate hears them, and
    /// they authorize nothing and answer no confirm question.
    fn swallowed(&self, text: &str) {
        self.gate.heard(text);
        self.gate.spend();
    }

    /// Something the user still has to answer: he asked a question, a
    /// risky action waits for its confirm question's yes, or a yes is pending (a Fable offer,
    /// a retry). `None`: nothing.
    fn pending_question(&self) -> Option<&'static str> {
        if self.gate.latest_hold().is_some() {
            return Some("a confirm question is pending");
        }
        if self.jobs.pending().is_some() {
            return Some("a yes is pending");
        }
        if self.last_spoken().trim_end().ends_with('?') {
            return Some("he asked a question");
        }
        None
    }

    /// The last exchange, for the "talking to me?" model check: the
    /// user's last line and what he said back.
    fn last_exchange(&self) -> String {
        let panel = self.hub.panel();
        let mut lines = Vec::new();
        for c in panel.conversation.iter().rev() {
            let text = if c.spoken.is_empty() {
                crate::ui::lead(&c.text).to_string()
            } else {
                c.spoken.clone()
            };
            match c.who {
                vibe_client::jarvis::Who::Jarvis | vibe_client::jarvis::Who::Notice
                    if lines.is_empty() =>
                {
                    lines.push(format!("Jarvis: {}", crate::hub::clip(text.trim(), 400)));
                }
                vibe_client::jarvis::Who::User => {
                    lines.push(format!("User: {}", crate::hub::clip(text.trim(), 400)));
                    break;
                }
                _ => {}
            }
            if lines.len() == 2 {
                break;
            }
        }
        lines.reverse();
        lines.join("\n")
    }

    /// Open a conversation (the user called him, or replied after he
    /// spoke up): from now on he takes what they say without the wake
    /// word.
    fn open_conversation(&self, u: &Utterance) {
        let Some(ears) = &self.ears else {
            return;
        };
        // Only a call or a reply opens one; never while muted, nor without
        // a voiceprint (its lines couldn't be checked): one-shot then.
        if u.trigger == Trigger::Conversation || ears.control.muted() {
            return;
        }
        if ears.control.voiceprint().is_none() {
            self.hub.debug(
                DebugKind::Ears,
                "no conversation: teach me your voice first",
                "without a voiceprint every line needs the wake word",
            );
            return;
        }
        if ears.control.open_conversation() {
            ears.control.cancel_follow_up();
            self.hub
                .debug(DebugKind::Ears, "conversation opened", &describe(u));
            self.hub.update_status(|s| {
                s.ears.conversation = true;
                s.ears.follow_up = false;
            });
        }
    }

    /// Close the conversation (dismissed, the brain is done, muted...):
    /// true when one was open.
    pub fn close_conversation(&self, why: Close) -> bool {
        let Some(ears) = &self.ears else {
            return false;
        };
        if !ears.control.close_conversation() {
            return false;
        }
        self.conversation_closed(why);
        true
    }

    /// The conversation is over: say so in the status and the log, and let
    /// what waits to be said come.
    fn conversation_closed(&self, why: Close) {
        self.hub.debug(
            DebugKind::Ears,
            &format!("conversation closed: {}", why.label()),
            "",
        );
        self.hub.update_status(|s| s.ears.conversation = false);
        // Gone quiet: nothing risky stays confirmable.
        if why == Close::Idle {
            let dropped = self.gate.cancel_all();
            if dropped > 0 {
                self.hub.debug(
                    DebugKind::Action,
                    &format!(
                        "the conversation went quiet: dropped {dropped} question(s) waiting for \
                         a yes"
                    ),
                    "",
                );
            }
        }
        self.announcer.poke();
    }

    /// In a conversation with the user right now.
    pub fn in_conversation(&self) -> bool {
        self.ears
            .as_ref()
            .is_some_and(|e| e.control.in_conversation())
    }

    /// What he last said out loud (his newest answer's spoken part).
    fn last_spoken(&self) -> String {
        let panel = self.hub.panel();
        panel
            .conversation
            .iter()
            .rev()
            .find(|c| c.who == vibe_client::jarvis::Who::Jarvis)
            .map(|c| {
                if c.spoken.is_empty() {
                    crate::ui::lead(&c.text).to_string()
                } else {
                    c.spoken.clone()
                }
            })
            .unwrap_or_default()
    }

    /// Once he's done talking, listen without the wake word: in a
    /// conversation, until it goes quiet; else for the follow-up window (a
    /// reply opens a conversation).
    pub fn follow_up(&self) {
        let Some(ears) = &self.ears else {
            return;
        };
        let settings = ears.settings();
        let open_for = if ears.control.in_conversation() {
            idle_of(&settings)
        } else {
            std::time::Duration::from_secs(u64::from(settings.follow_up_secs.clamp(1, 60)))
        };
        ears.control.request_follow_up(open_for);
    }

    /// The microphone went (grey icon, a toast) or came back (a toast).
    fn mic_notice(&self, was: EarsState, now: EarsState, why: &str) {
        let text = match (was, now) {
            (EarsState::MicLost, EarsState::MicLost) => return,
            (EarsState::Starting | EarsState::Downloading, EarsState::MicLost) => format!(
                "I can't hear you, boss: no microphone ({why}). I'll start listening when one's \
                 there."
            ),
            (_, EarsState::MicLost) => format!(
                "I lost the microphone, boss ({why}). I'll pick it back up by myself when it's back."
            ),
            (EarsState::MicLost, _) => "Got the microphone back, boss. I'm listening.".to_string(),
            _ => return,
        };
        self.hub.ui().toast("Jarvis", &text);
    }

    /// What the user told him to do with himself.
    fn obey(&self, c: phrases::Command, text: &str) {
        use phrases::Command;
        let Some(ears) = &self.ears else {
            return;
        };
        self.hub
            .debug(DebugKind::Ears, &format!("command: {c:?}"), text);
        match c {
            Command::Dismiss => {
                // Stop at once, drop the question; a conversation ends
                // with a soft chime, nothing said.
                self.hub.stop_speaking();
                self.stop_computer("the user dismissed me");
                ears.control.cancel_follow_up();
                // "We're good": whatever was read back won't be done.
                let dropped = self.gate.cancel_all();
                if dropped > 0 {
                    self.hub.debug(
                        DebugKind::Action,
                        &format!("dismissed: dropped {dropped} question(s) waiting for a yes"),
                        text,
                    );
                }
                if self.close_conversation(Close::Dismissed) {
                    self.hub.chime();
                }
            }
            Command::Stop => {
                self.hub.stop_speaking();
                self.stop_computer("the user said stop");
                self.follow_up();
            }
            Command::Quiet(minutes) => {
                self.hub.stop_speaking();
                self.stop_computer("the user told me to go quiet");
                ears.control.cancel_follow_up();
                self.mute(minutes);
                let until = self.hub.status().ears.muted_until_ms;
                let hotkey = hotkey_spec(&ears.settings());
                let key = if hotkey.is_empty() {
                    "the tray's Listen now".to_string()
                } else {
                    hotkey
                };
                self.hub.jarvis_said(&format!(
                    "Going quiet till {}, boss. {key} still gets me.",
                    crate::context::clock(until)
                ));
            }
            Command::Unmute => {
                self.mute(0);
                self.hub.jarvis_said("I'm all ears, boss.");
            }
        }
    }

    /// He didn't get it: "Say again?" (and he listens for the answer).
    fn say_again(&self) {
        self.hub.jarvis_said(SAY_AGAIN);
        self.follow_up();
    }

    /// A request about the ears (the panel, the tray).
    pub fn ears_request(self: &Arc<Self>, req: vibe_client::jarvis::Request) {
        use vibe_client::jarvis::Request;
        let Some(ears) = &self.ears else {
            log::info!("ears: {req:?} (no ears in this build)");
            return;
        };
        match req {
            Request::SetEars { settings } => self.set_ears(settings),
            Request::Mute { minutes } => self.mute(minutes),
            Request::Listen => self.listen_now(),
            Request::Enroll => self.enroll(),
            Request::CancelEnroll => {
                ears.control
                    .enroll
                    .store(listener::ENROLL_CANCEL, Ordering::SeqCst);
                self.hub.update_status(|s| {
                    s.ears.enroll_lines.clear();
                    s.ears.enroll_progress = 0.0;
                });
            }
            other => log::info!("ears: {other:?}"),
        }
    }

    /// Start learning the user's voice: the lines to read go to the
    /// panel (shown), and he listens for about 30 seconds of speech.
    pub fn enroll(&self) {
        let Some(ears) = &self.ears else {
            self.hub.notice("I've got no ears in this build, boss.");
            return;
        };
        let state = self.hub.status().ears.state;
        if !matches!(
            state,
            EarsState::Listening | EarsState::Hearing | EarsState::Enrolling
        ) {
            self.hub.notice(
                "I can't learn your voice right now, boss: my ears aren't working (see my \
                 panel's Ears tab).",
            );
            return;
        }
        self.hub.update_status(|s| {
            s.ears.enroll_lines = enroll::LINES.iter().map(|l| l.to_string()).collect();
            s.ears.enroll_progress = 0.0;
        });
        ears.control
            .enroll
            .store(listener::ENROLL_START, Ordering::SeqCst);
        self.hub.show_panel();
        self.hub.notice(
            "Read the lines in my panel out loud, boss, in your normal voice. I'll say when \
             I've got you.",
        );
    }

    /// Enrollment is over.
    fn enrolled(&self, made: Result<enroll::Voiceprint, String>) {
        let Some(ears) = &self.ears else {
            return;
        };
        self.hub.update_status(|s| {
            s.ears.enroll_lines.clear();
            s.ears.enroll_progress = 0.0;
        });
        match made {
            Ok(print) => {
                if let Some(path) = &ears.setup.voiceprint_path
                    && let Err(e) = print.save(path)
                {
                    log::warn!("saving {}: {e}", path.display());
                }
                self.hub.debug(
                    DebugKind::Ears,
                    &format!(
                        "enrolled the user's voice ({:.0} s of speech)",
                        print.seconds
                    ),
                    "",
                );
                *ears
                    .control
                    .voiceprint
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(print.embedding);
                self.hub.update_status(|s| s.ears.enrolled = true);
                self.hub
                    .notice("Got your voice, boss. From now on I only answer you.");
            }
            Err(why) => {
                self.hub.debug(DebugKind::Ears, "enrollment failed", &why);
                self.hub.notice(&format!(
                    "I couldn't learn your voice, boss ({why}). Try again from the tray when \
                     it's quiet."
                ));
            }
        }
    }

    /// Push-to-talk (the hotkey, the panel): listen now, without the wake
    /// word, muted or not; stop talking first.
    pub fn listen_now(&self) {
        let Some(ears) = &self.ears else {
            self.hub.notice("I've got no ears in this build, boss.");
            return;
        };
        if self.hub.is_speaking() {
            self.hub.stop_speaking();
        }
        self.hub.debug(DebugKind::Ears, "push-to-talk", "");
        self.hub.touch();
        ears.control.listen_now.store(true, Ordering::SeqCst);
    }

    /// Change how Jarvis listens, and keep it.
    pub fn set_ears(self: &Arc<Self>, settings: EarsSettings) {
        let Some(ears) = self.ears.clone() else {
            return;
        };
        let was = ears.settings();
        log::info!("ears: settings now {settings:?}");
        if let Err(e) = hotkey_of(&settings) {
            self.hub
                .notice(&format!("That hotkey won't do, boss: {e}."));
            return;
        }
        if settings.hotkey != was.hotkey || settings.enabled != was.enabled {
            self.hub.ui().hotkey(&hotkey_spec(&settings));
        }
        *ears
            .control
            .device
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = settings.input_device.clone();
        ears.control.set_voice_threshold(settings.voice_threshold);
        ears.control.set_conversation_idle(idle_of(&settings));
        ears.control.set_stt(stt::SttConfig::of(
            &settings,
            ears.setup.gui_settings.clone(),
        ));
        *ears.settings.lock().unwrap_or_else(|e| e.into_inner()) = settings.clone();
        if let Some(path) = &ears.setup.settings_path {
            let mut s = crate::settings::JarvisSettings::load_from(path);
            s.ears = settings.clone();
            if let Err(e) = s.save_to(path) {
                log::warn!("saving {}: {e}", path.display());
            }
        }
        let enabled = settings.enabled;
        let stt = stt::resolve(&ears.control.stt_config()).label();
        self.hub.update_status(|s| {
            s.ears.settings = settings;
            s.ears.stt = stt;
        });
        // Turned off: stop the listening thread (and let the microphone
        // go); on again: start it.
        match (was.enabled, enabled) {
            (true, false) => {
                self.close_conversation(Close::Off);
                ears.generation.fetch_add(1, Ordering::SeqCst);
                ears.control.stop.store(true, Ordering::SeqCst);
                let me = Arc::clone(self);
                // Holding the lifecycle lock before anything awaits: a
                // quick "on" again waits for this "off" to land.
                let Ok(guard) = Arc::clone(&ears.lifecycle).try_lock_owned() else {
                    // A start is in progress: it sees the stop flag / the
                    // settings and ends; the listener is shut down below.
                    tokio::spawn(async move {
                        let _g = ears.lifecycle.lock().await;
                        let e = Arc::clone(&ears);
                        let _ = tokio::task::spawn_blocking(move || e.shut_down()).await;
                        if !ears.settings().enabled {
                            me.set_ears_state(EarsState::Off, "");
                        }
                    });
                    return;
                };
                tokio::spawn(async move {
                    let e = Arc::clone(&ears);
                    let _ = tokio::task::spawn_blocking(move || e.shut_down()).await;
                    me.set_ears_state(EarsState::Off, "");
                    me.hub.debug(DebugKind::Ears, "the ears are off", "");
                    drop(guard);
                });
            }
            (false, true) => {
                ears.generation.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(Arc::clone(self).run_ears());
            }
            _ => {}
        }
    }

    /// Mute the wake word for `minutes` (0: unmute).
    pub fn mute(&self, minutes: u32) {
        let Some(ears) = &self.ears else {
            return;
        };
        let until = if minutes == 0 {
            0
        } else {
            vibe_client::jarvis::now_ms() + u64::from(minutes) * 60_000
        };
        ears.control.muted_until_ms.store(until, Ordering::SeqCst);
        if until != 0 {
            self.close_conversation(Close::Muted);
        }
        self.hub.debug(
            DebugKind::Ears,
            &if until == 0 {
                "the wake word is on again".to_string()
            } else {
                format!(
                    "the wake word is muted until {}",
                    crate::context::clock(until)
                )
            },
            "",
        );
        self.hub.update_status(|s| s.ears.muted_until_ms = until);
    }

    /// The ears' state, into the status.
    pub fn set_ears_state(&self, state: EarsState, detail: &str) {
        let settings = self.ears.as_ref().map(|e| e.settings()).unwrap_or_default();
        self.hub.update_status(|s| {
            s.ears.state = state;
            s.ears.detail = detail.to_string();
            s.ears.settings = settings;
        });
    }
}
