//! The panel's state and its subscribers: the conversation, the debug
//! log, and the [`Status`] (hosts, brain, held items, jobs) that decides
//! the tray icon. Every change is broadcast to the GUIs watching over the
//! pipe ([`Hub::subscribe`]).

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use tokio::sync::broadcast;
use vibe_client::jarvis::{
    BrainState, ConvEntry, DebugEntry, DebugKind, Event, Health, HostState, PanelState, Status,
    Who, now_ms,
};

use crate::ui::{Speaker, Ui, health_tip};

/// Conversation lines kept.
pub const MAX_CONVERSATION: usize = 300;
/// Debug-log lines kept.
pub const MAX_DEBUG: usize = 600;
/// How long an "Open panel" waits for a GUI to start and subscribe.
pub const PANEL_REQUEST_TTL: std::time::Duration = std::time::Duration::from_secs(90);
/// Longest debug detail kept (a tool's whole result can be long).
pub const MAX_DETAIL: usize = 16 * 1024;

pub struct Hub {
    inner: Mutex<Inner>,
    tx: broadcast::Sender<Event>,
    ui: Arc<dyn Ui>,
    speaker: Arc<dyn Speaker>,
    /// Where [`speak_up`](Hub::speak_up) items go (the announcer).
    speak_up: Mutex<Option<SpeakUp>>,
    /// When the user last talked or typed to him.
    last_user: Mutex<Option<std::time::Instant>>,
    /// Woken when the user talks or types to him.
    user_active: tokio::sync::Notify,
    /// Bumped by every [`stop_speaking`](Hub::stop_speaking): speech still
    /// streaming in from before it is dropped ([`crate::app`]).
    speech_epoch: std::sync::atomic::AtomicU64,
    /// The line being answered: when it was heard, for "end of speech →
    /// first sound".
    probe: Mutex<Option<Probe>>,
    /// The latest of those times (tests, the debug log).
    latencies: Mutex<VecDeque<Latency>>,
    /// Which ack to say ([`crate::ack`]).
    acks: Mutex<crate::ack::Acks>,
    /// The last line timed's number.
    lines: std::sync::atomic::AtomicU64,
    /// Follows sent to the GUIs ([`crate::follow`]) waiting for their
    /// answers, by id.
    follows: Mutex<std::collections::HashMap<u64, FollowTx>>,
    next_follow: std::sync::atomic::AtomicU64,
}

type FollowTx = tokio::sync::mpsc::UnboundedSender<crate::follow::FollowAck>;

/// A line of the user's waiting for its first sound.
#[derive(Debug, Clone, Copy)]
struct Probe {
    /// Which line (the tag its speech is said with).
    line: u64,
    at: std::time::Instant,
    /// The ack's sound was counted.
    ack: bool,
    /// Its answer comes from the brain (else only an ack is counted).
    answer: bool,
}

/// How long a line waits for its first sound before it's forgotten.
const PROBE_TTL: std::time::Duration = std::time::Duration::from_secs(300);
/// Latencies kept.
const LATENCIES: usize = 50;

/// "End of speech → first sound" for one line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Latency {
    /// The sound was the ack (else the answer's first words).
    pub ack: bool,
    pub took: std::time::Duration,
}

/// Takes what Jarvis wants to bring up on his own ([`Hub::speak_up`]).
pub type SpeakUp = Arc<dyn Fn(crate::announce::Item) + Send + Sync>;

#[derive(Default)]
struct Inner {
    /// "Open panel" with no GUI watching: the GUI started for it shows
    /// the panel when it subscribes (within [`PANEL_REQUEST_TTL`]).
    panel_requested: Option<std::time::Instant>,
    status: Status,
    conversation: VecDeque<ConvEntry>,
    debug: VecDeque<DebugEntry>,
}

impl Hub {
    pub fn new(ui: Arc<dyn Ui>, speaker: Arc<dyn Speaker>) -> Arc<Self> {
        let (tx, _) = broadcast::channel(1024);
        let hub = Arc::new(Self {
            inner: Mutex::new(Inner::default()),
            tx,
            ui,
            speaker,
            speak_up: Mutex::new(None),
            last_user: Mutex::new(None),
            user_active: tokio::sync::Notify::new(),
            speech_epoch: std::sync::atomic::AtomicU64::new(0),
            probe: Mutex::new(None),
            latencies: Mutex::new(VecDeque::new()),
            acks: Mutex::new(crate::ack::Acks::new()),
            lines: std::sync::atomic::AtomicU64::new(0),
            follows: Mutex::new(std::collections::HashMap::new()),
            next_follow: std::sync::atomic::AtomicU64::new(0),
        });
        hub.ui.health(Health::Ok, health_tip(Health::Ok));
        hub
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn ui(&self) -> &Arc<dyn Ui> {
        &self.ui
    }

    /// The panel as it is now, and every change from here on (taken
    /// together, so nothing falls between them).
    pub fn subscribe(&self) -> (PanelState, broadcast::Receiver<Event>) {
        let inner = self.lock();
        let rx = self.tx.subscribe();
        let panel = PanelState {
            status: inner.status.clone(),
            conversation: inner.conversation.iter().cloned().collect(),
            debug: inner.debug.iter().cloned().collect(),
        };
        (panel, rx)
    }

    /// A copy of the panel (tests, the context snapshot).
    pub fn panel(&self) -> PanelState {
        self.subscribe().0
    }

    pub fn status(&self) -> Status {
        self.lock().status.clone()
    }

    fn push_conv(&self, who: Who, text: &str, spoken: &str) {
        let entry = ConvEntry {
            at_ms: now_ms(),
            who,
            text: text.to_string(),
            spoken: spoken.to_string(),
        };
        let mut inner = self.lock();
        if inner.conversation.len() == MAX_CONVERSATION {
            inner.conversation.pop_front();
        }
        inner.conversation.push_back(entry.clone());
        let _ = self.tx.send(Event::Said(entry));
    }

    /// The user is at it: talked or typed to him, pressed the hotkey.
    pub fn touch(&self) {
        *self.last_user.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
        self.user_active.notify_one();
    }

    /// How long since the user last talked or typed to him (`None`: not
    /// yet).
    pub fn since_user(&self) -> Option<std::time::Duration> {
        self.last_user
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .map(|t| t.elapsed())
    }

    /// Wait until the user talks or types to him.
    pub async fn user_active(&self) {
        self.user_active.notified().await;
    }

    /// The user typed (or, from #208, said) `text`.
    pub fn user_said(&self, text: &str) {
        self.touch();
        log::info!("user: {text}");
        self.push_conv(Who::User, text, "");
        self.debug(DebugKind::Heard, &format!("typed: {text}"), "");
    }

    /// The user said `text` out loud (the ears heard it).
    pub fn user_spoke(&self, text: &str) {
        self.touch();
        log::info!("user (spoken): {text}");
        self.push_conv(Who::User, text, "");
        self.debug(DebugKind::Heard, &format!("said: {text}"), "");
    }

    /// Jarvis's answer: all of it in the panel, its lead spoken.
    pub fn jarvis_said(&self, text: &str) {
        self.jarvis_answered(text, crate::ui::lead(text));
    }

    /// Jarvis's answer: `full` in the panel, `spoken` said out loud (a
    /// toast when the voice can't).
    pub fn jarvis_answered(&self, full: &str, spoken: &str) {
        log::info!("jarvis: {full}");
        let spoken = spoken.trim();
        let kept = if spoken == crate::ui::lead(full) {
            ""
        } else {
            spoken
        };
        self.push_conv(Who::Jarvis, full, kept);
        let tag = self.answer_tag();
        self.speaker
            .say_tagged(if spoken.is_empty() { full } else { spoken }, tag);
        self.handed_over(tag);
    }

    /// Jarvis's answer whose `spoken` part was already said as it came
    /// ([`say_part`](Self::say_part)): `full` into the panel, nothing
    /// said again.
    pub fn jarvis_answered_quietly(&self, full: &str, spoken: &str) {
        log::info!("jarvis (streamed): {full}");
        let spoken = spoken.trim();
        let kept = if spoken == crate::ui::lead(full) {
            ""
        } else {
            spoken
        };
        self.push_conv(Who::Jarvis, full, kept);
    }

    /// One sentence of an answer the brain is still writing, said now.
    pub fn say_part(&self, text: &str) {
        let tag = self.answer_tag();
        self.speaker.say_tagged(text, tag);
        self.handed_over(tag);
    }

    /// Answers can be said a sentence at a time as they come.
    pub fn streams(&self) -> bool {
        self.speaker.streams()
    }

    /// Say a ready-made ack (no panel line: the answer follows).
    pub fn say_ack(&self, text: &str) {
        self.debug(DebugKind::Voice, &format!("ack: \"{text}\""), "");
        let tag = self.probe().map_or(0, |p| p.line);
        self.speaker.say_ack(text, tag);
    }

    /// The ack for a line of `kind` (`None`: none this time).
    pub fn pick_ack(&self, kind: crate::ack::Kind) -> Option<&'static str> {
        self.acks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pick(kind)
    }

    /// Make the acks' audio ahead of time.
    pub fn prepare_acks(&self) {
        self.speaker.prepare(&crate::ack::all_phrases());
    }

    /// A line heard (or typed) at `at` is being answered: its first sound
    /// is timed. `answer`: the brain answers it (else only its ack counts).
    pub fn time_line(&self, at: std::time::Instant, answer: bool) {
        let line = self.lines.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        *self.probe.lock().unwrap_or_else(|e| e.into_inner()) = Some(Probe {
            line,
            at,
            ack: false,
            answer,
        });
    }

    fn probe(&self) -> Option<Probe> {
        *self.probe.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The tag for an answer's speech: the line being timed, while its
    /// answer hasn't sounded yet (0: none).
    fn answer_tag(&self) -> u64 {
        self.probe().filter(|p| p.answer).map_or(0, |p| p.line)
    }

    /// Sound went out for what was said with `tag` (`ack`: an ack): the
    /// line it answers, when it's the one being timed, is timed.
    pub fn sounded(&self, ack: bool, tag: u64) {
        if tag == 0 {
            return;
        }
        let took = {
            let mut probe = self.probe.lock().unwrap_or_else(|e| e.into_inner());
            let Some(p) = probe.as_mut().filter(|p| p.line == tag) else {
                return;
            };
            if p.at.elapsed() > PROBE_TTL {
                *probe = None;
                return;
            }
            let took = p.at.elapsed();
            if ack {
                if p.ack {
                    return;
                }
                p.ack = true;
                if !p.answer {
                    *probe = None;
                }
            } else if !p.answer {
                return;
            } else {
                *probe = None;
            }
            took
        };
        if !ack {
            self.acks
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .answer_took(took);
        }
        {
            let mut l = self.latencies.lock().unwrap_or_else(|e| e.into_inner());
            if l.len() == LATENCIES {
                l.pop_front();
            }
            l.push_back(Latency { ack, took });
        }
        self.debug(
            DebugKind::Voice,
            &format!(
                "end of speech → first sound: {} ms ({})",
                took.as_millis(),
                if ack { "the ack" } else { "the answer" }
            ),
            "",
        );
    }

    /// The latest "end of speech → first sound" times, oldest first.
    pub fn latencies(&self) -> Vec<Latency> {
        self.latencies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .copied()
            .collect()
    }

    /// Words were handed to the speaker: when it can't tell when sound
    /// starts (toasts), this is the moment.
    fn handed_over(&self, tag: u64) {
        if !self.speaker.reports_sound() {
            self.sounded(false, tag);
        }
    }

    /// Stop talking (the tray's "Stop talking", barge-in).
    pub fn stop_speaking(&self) {
        self.speech_epoch
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.speaker.stop();
    }

    /// How many times he was stopped: an answer streaming in notices a
    /// stop by this changing.
    pub fn speech_epoch(&self) -> u64 {
        self.speech_epoch.load(std::sync::atomic::Ordering::SeqCst)
    }

    /// A soft chime (a reminder, "I've got something").
    pub fn chime(&self) {
        log::info!("chime");
        self.speaker.chime();
    }

    /// Talking right now.
    pub fn is_speaking(&self) -> bool {
        self.speaker.is_speaking()
    }

    /// Jarvis speaking up on his own (a host lost or back, the brain).
    pub fn notice(&self, text: &str) {
        log::info!("notice: {text}");
        self.push_conv(Who::Notice, text, "");
        self.speaker.say(text);
    }

    /// Bring `item` up when it's a good time ([`crate::announce`]); with
    /// no announcer, at once.
    pub fn speak_up(&self, item: crate::announce::Item) {
        let sink = self
            .speak_up
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        match sink {
            Some(f) => f(item),
            None => self.notice(&crate::announce::brief(&item)),
        }
    }

    /// Where [`speak_up`](Self::speak_up) items go from now on.
    pub fn set_speak_up(&self, f: SpeakUp) {
        *self.speak_up.lock().unwrap_or_else(|e| e.into_inner()) = Some(f);
    }

    /// A debug-log line (also logged).
    pub fn debug(&self, kind: DebugKind, text: &str, detail: &str) {
        if detail.is_empty() {
            log::info!("[{kind:?}] {text}");
        } else {
            log::info!("[{kind:?}] {text}: {}", clip(detail, 2000));
        }
        let entry = DebugEntry {
            at_ms: now_ms(),
            kind,
            text: text.to_string(),
            detail: clip(detail, MAX_DETAIL),
        };
        let mut inner = self.lock();
        if inner.debug.len() == MAX_DEBUG {
            inner.debug.pop_front();
        }
        inner.debug.push_back(entry.clone());
        let _ = self.tx.send(Event::Debug(entry));
    }

    /// Change the status; the tray icon follows its health.
    pub fn update_status(&self, change: impl FnOnce(&mut Status)) {
        let (before, status) = {
            let mut inner = self.lock();
            let before = inner.status.clone();
            change(&mut inner.status);
            inner.status.health = health_of(&inner.status);
            if inner.status == before {
                return;
            }
            (before, inner.status.clone())
        };
        let tip = tip_of(&status);
        if status.health != before.health || tip != tip_of(&before) {
            self.ui.health(status.health, tip);
        }
        if status.voice.state != before.voice.state || status.voice.detail != before.voice.detail {
            self.ui.voice(status.voice.state, &status.voice.detail);
        }
        let (e, b) = (&status.ears, &before.ears);
        if e.state != b.state || e.detail != b.detail || e.muted_until_ms != b.muted_until_ms {
            self.ui.ears(e.state, &e.detail, e.muted_until_ms);
        }
        let _ = self.tx.send(Event::Status(Box::new(status)));
    }

    /// Ask the GUIs watching to show the panel. Returns false when none
    /// watches: the request waits for the next one to subscribe.
    pub fn show_panel(&self) -> bool {
        let mut inner = self.lock();
        if self.tx.receiver_count() > 0 {
            inner.panel_requested = None;
            let _ = self.tx.send(Event::ShowPanel);
            true
        } else {
            inner.panel_requested = Some(std::time::Instant::now());
            false
        }
    }

    /// Ask the GUIs watching to open `req` ("work on AOS-Godot"). False
    /// when none watches (start one instead).
    pub fn open_project(&self, req: vibe_client::jarvis::OpenProject) -> bool {
        if self.tx.receiver_count() == 0 {
            return false;
        }
        self.tx.send(Event::Open(req)).is_ok()
    }

    /// Ask the GUIs watching to show `open` (`what` Jarvis just started,
    /// [`crate::follow`]): its id, how many watch, and where their answers
    /// come. `None` when none watches (nothing is sent).
    pub fn follow(
        &self,
        what: &str,
        open: vibe_client::jarvis::OpenProject,
    ) -> Option<(
        u64,
        usize,
        tokio::sync::mpsc::UnboundedReceiver<crate::follow::FollowAck>,
    )> {
        let watchers = self.tx.receiver_count();
        if watchers == 0 {
            return None;
        }
        let id = self
            .next_follow
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        self.follows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id, tx);
        let ev = Event::Follow(Box::new(vibe_client::jarvis::Follow {
            id,
            what: what.to_string(),
            open,
        }));
        if self.tx.send(ev).is_err() {
            self.forget_follow(id);
            return None;
        }
        Some((id, watchers, rx))
    }

    /// A GUI answered follow `id` (late or unknown ones are dropped).
    pub fn followed(&self, id: u64, ack: crate::follow::FollowAck) {
        if let Some(tx) = self
            .follows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&id)
        {
            let _ = tx.send(ack);
        }
    }

    /// Follow `id` is settled: later answers are dropped.
    pub fn forget_follow(&self, id: u64) {
        self.follows
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&id);
    }

    /// A panel request waiting for a GUI ([`show_panel`](Self::show_panel)),
    /// taken.
    pub fn take_panel_request(&self) -> bool {
        self.lock()
            .panel_requested
            .take()
            .is_some_and(|at| at.elapsed() < PANEL_REQUEST_TTL)
    }

    /// How many GUIs (and other subscribers) watch.
    pub fn watchers(&self) -> usize {
        self.tx.receiver_count()
    }
}

/// The icon's state: the brain first (nothing works without it), then
/// any host that can't be reached.
pub fn health_of(s: &Status) -> Health {
    if matches!(s.brain.state, BrainState::GaveUp | BrainState::Missing) {
        return Health::BrainDown;
    }
    if s.hosts
        .iter()
        .any(|h| matches!(h.state, HostState::Down | HostState::VersionMismatch))
    {
        return Health::HostDown;
    }
    Health::Ok
}

/// The tray tooltip: "thinking…" while a question is being answered,
/// "in a conversation" while he takes what the user says without the
/// wake word, else the health.
pub fn tip_of(s: &Status) -> &'static str {
    if s.health == Health::Ok && s.brain.state == BrainState::Thinking {
        "Jarvis: thinking…"
    } else if s.health == Health::Ok && s.ears.conversation {
        "Jarvis: in a conversation (no wake word needed)"
    } else {
        health_tip(s.health)
    }
}

/// `s` cut to at most `max` bytes (on a char boundary), with `…`.
pub fn clip(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    let mut cut = max;
    while !s.is_char_boundary(cut) {
        cut -= 1;
    }
    format!("{}…", &s[..cut])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use vibe_client::jarvis::HostView;

    /// Records what the core asked of the UI.
    #[derive(Default)]
    pub struct RecordingUi {
        pub toasts: Mutex<Vec<String>>,
        pub health: Mutex<Vec<Health>>,
    }

    impl Ui for RecordingUi {
        fn toast(&self, _title: &str, text: &str) {
            self.toasts.lock().unwrap().push(text.to_string());
        }
        fn health(&self, health: Health, _tip: &str) {
            self.health.lock().unwrap().push(health);
        }
        fn quit(&self) {}
    }

    pub fn hub() -> (Arc<Hub>, Arc<RecordingUi>) {
        let ui = Arc::new(RecordingUi::default());
        let speaker = Arc::new(crate::ui::ToastSpeaker::new(ui.clone()));
        (Hub::new(ui.clone(), speaker), ui)
    }

    #[test]
    fn health_follows_the_status() {
        let (hub, ui) = hub();
        let (_, mut rx) = hub.subscribe();
        hub.update_status(|s| {
            s.brain.state = BrainState::Ready;
            s.hosts.push(HostView {
                key: "box".into(),
                state: HostState::Up,
                ..Default::default()
            });
        });
        hub.update_status(|s| s.hosts[0].state = HostState::Down);
        hub.update_status(|s| s.brain.state = BrainState::GaveUp);
        // No change: no event, no icon update.
        hub.update_status(|_| {});
        assert_eq!(
            *ui.health.lock().unwrap(),
            [Health::Ok, Health::HostDown, Health::BrainDown]
        );
        let mut statuses = 0;
        while let Ok(ev) = rx.try_recv() {
            assert!(matches!(ev, Event::Status(_)));
            statuses += 1;
        }
        assert_eq!(statuses, 3);
    }

    #[test]
    fn conversation_and_debug_are_kept_and_capped() {
        let (hub, ui) = hub();
        for i in 0..MAX_CONVERSATION + 5 {
            hub.notice(&format!("n{i}"));
        }
        hub.user_said("what's running?");
        let panel = hub.panel();
        assert_eq!(panel.conversation.len(), MAX_CONVERSATION);
        assert_eq!(panel.conversation.last().unwrap().who, Who::User);
        assert_eq!(panel.debug.last().unwrap().kind, DebugKind::Heard);
        // Notices are spoken; the user's own words aren't.
        assert_eq!(ui.toasts.lock().unwrap().len(), MAX_CONVERSATION + 5);
        assert_eq!(clip("héllo", 2), "h…");
    }

    #[test]
    fn a_panel_request_waits_for_a_gui() {
        let (hub, _) = hub();
        assert!(!hub.show_panel());
        assert!(hub.take_panel_request());
        assert!(!hub.take_panel_request());
        let (_, mut rx) = hub.subscribe();
        assert!(hub.show_panel());
        assert_eq!(rx.try_recv().unwrap(), Event::ShowPanel);
        assert!(!hub.take_panel_request());
    }
}
