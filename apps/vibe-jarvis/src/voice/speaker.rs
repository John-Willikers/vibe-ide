//! [`VoiceSpeaker`]: the [`Speaker`] that talks. Utterances queue up and
//! are spoken one at a time on its own thread, through the engine picked
//! in the [`VoiceSettings`] ([`super::engine::speak_chunks`]: a failing
//! engine falls back to the local one) and played on the output device
//! picked. The text is cleaned for the ear first ([`super::text`]) and
//! made a sentence or two at a time, each queued to play as soon as it is
//! made, so a long brief starts at once and the next sentence is ready
//! before the current one ends.
//! [`Speaker::stop`] cuts the current one short and drops the queue (the
//! tray's "Stop talking", barge-in from #208).
//!
//! When nothing can speak (the model is missing, the device is gone) the
//! text goes to a toast instead, like the stub speaker, and the breakage
//! is reported ([`VoiceReport::Broken`]) for the tray and the panel.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use vibe_client::jarvis::VoiceSettings;

use super::engine::{Registry, SpeakOptions, TtsError, speak_chunks};
use super::output::{AudioOut, Playback};
use super::text::{chunks, speakable};
use crate::ui::{Speaker, Ui, lead, toast_text};

/// What the speaker tells the core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceReport {
    /// Started (true) or finished (false) talking.
    Speaking(bool),
    /// An utterance couldn't be spoken (it went to a toast): why.
    Broken(String),
    /// Spoke again after being broken.
    Recovered,
    /// A line for the debug log: `(text, detail)` (a silent fallback).
    Debug(String, String),
    /// An utterance's first sound went out (`ack`: a ready-made ack;
    /// `tag`: what it was said with, [`Speaker::say_tagged`]).
    Sound { ack: bool, tag: u64 },
}

/// What the speaker's thread plays.
#[derive(Debug, Clone, PartialEq)]
enum Utterance {
    /// Words, and the tag they were said with (0: none).
    Text(String, u64),
    /// A ready-made phrase (an ack): its audio from the cache when it was
    /// made ahead ([`Speaker::prepare`]), else made now.
    Ack(String, u64),
    /// The soft two-note chime ([`chime_samples`]).
    Chime,
    /// Make these phrases' audio ahead of time (only while nothing else
    /// waits; nothing is played).
    Prepare(Vec<String>),
}

/// A phrase's audio, made ahead: the samples and their rate.
type Made = Arc<(Vec<f32>, u32)>;

/// Where [`VoiceReport`]s go.
pub type Reporter = Arc<dyn Fn(VoiceReport) + Send + Sync>;

struct Shared {
    registry: Registry,
    out: Arc<dyn AudioOut>,
    ui: Arc<dyn Ui>,
    settings: Mutex<VoiceSettings>,
    queue: Mutex<VecDeque<Utterance>>,
    wake: Condvar,
    speaking: AtomicBool,
    /// The utterance being spoken's stop flag.
    current: Mutex<Arc<AtomicBool>>,
    reporter: Mutex<Option<Reporter>>,
    /// Why the last utterance couldn't be spoken (None: it could).
    broken: Mutex<Option<String>>,
    quit: AtomicBool,
    /// Phrases made ahead ([`cache_key`] to their audio).
    made: Mutex<std::collections::HashMap<String, Made>>,
}

/// The cache key of `text` spoken with `settings`: its audio depends on
/// the engine, the voice and the speed.
fn cache_key(settings: &VoiceSettings, text: &str) -> String {
    format!(
        "{}|{}|{}|{text}",
        settings.engine,
        settings.voice,
        settings.clamped_speed()
    )
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Shared {
    fn report(&self, r: VoiceReport) {
        let f = lock(&self.reporter).clone();
        match f {
            Some(f) => f(r),
            None => log::info!("voice: {r:?}"),
        }
    }

    fn toast(&self, text: &str) {
        self.ui.toast("Jarvis", &toast_text(lead(text)));
    }

    /// `text` couldn't be spoken because of `why`: a toast instead.
    fn broke(&self, text: &str, why: &str) {
        log::warn!("voice: couldn't speak ({why}); toasting instead");
        self.toast(text);
        *lock(&self.broken) = Some(why.to_string());
        self.report(VoiceReport::Broken(why.to_string()));
    }

    /// Like [`broke`](Self::broke), but an ack goes to no toast ("On it."
    /// as a notification is noise).
    fn broke_quietly(&self, text: &str, why: &str, ack: bool) {
        if !ack {
            return self.broke(text, why);
        }
        log::warn!("voice: couldn't say the ack ({why})");
        *lock(&self.broken) = Some(why.to_string());
        self.report(VoiceReport::Broken(why.to_string()));
    }

    /// Hand the settings to the engine picked (made now if need be) and
    /// the others made so far.
    fn configure(&self) {
        let settings = lock(&self.settings).clone();
        let _ = self.registry.get(&settings.engine);
        for e in self.registry.made() {
            e.configure(&settings);
        }
    }

    /// Engine `id`'s name (the id when it isn't registered).
    fn label(&self, id: &str) -> String {
        self.registry
            .engines()
            .into_iter()
            .find(|(i, _)| i == id)
            .map(|(_, l)| l)
            .unwrap_or_else(|| id.to_string())
    }

    fn spoke(&self) {
        if lock(&self.broken).take().is_some() {
            self.report(VoiceReport::Recovered);
        }
    }
}

/// The talking [`Speaker`].
pub struct VoiceSpeaker {
    shared: Arc<Shared>,
}

impl VoiceSpeaker {
    /// A speaker using `registry`'s engines and playing on `out`; `ui`
    /// gets the toasts when it can't speak. Starts its thread.
    pub fn new(
        registry: Registry,
        out: Arc<dyn AudioOut>,
        ui: Arc<dyn Ui>,
        settings: VoiceSettings,
    ) -> Arc<Self> {
        let shared = Arc::new(Shared {
            registry,
            out,
            ui,
            settings: Mutex::new(settings),
            queue: Mutex::new(VecDeque::new()),
            wake: Condvar::new(),
            speaking: AtomicBool::new(false),
            current: Mutex::new(Arc::new(AtomicBool::new(false))),
            reporter: Mutex::new(None),
            broken: Mutex::new(None),
            quit: AtomicBool::new(false),
            made: Mutex::new(std::collections::HashMap::new()),
        });
        shared.configure();
        let s = Arc::clone(&shared);
        if let Err(e) = std::thread::Builder::new()
            .name("jarvis-speaker".into())
            .spawn(move || worker(&s))
        {
            log::warn!("voice: couldn't start the speaker thread: {e}");
        }
        Arc::new(Self { shared })
    }

    /// Reports go to `f` from now on.
    pub fn set_reporter(&self, f: Reporter) {
        *lock(&self.shared.reporter) = Some(f);
    }

    pub fn settings(&self) -> VoiceSettings {
        lock(&self.shared.settings).clone()
    }

    /// Use `settings` from the next utterance on.
    pub fn set_settings(&self, settings: VoiceSettings) {
        *lock(&self.shared.settings) = settings;
        self.shared.configure();
    }

    /// How many of `phrases` are made ahead for the current settings
    /// (tests, the debug log).
    pub fn prepared(&self, phrases: &[String]) -> usize {
        let settings = self.settings();
        let made = lock(&self.shared.made);
        phrases
            .iter()
            .filter(|p| made.contains_key(&cache_key(&settings, &speakable(p))))
            .count()
    }

    pub fn registry(&self) -> &Registry {
        &self.shared.registry
    }

    /// The output devices.
    pub fn devices(&self) -> Vec<String> {
        self.shared.out.devices()
    }

    /// Why the last utterance couldn't be spoken, if it couldn't.
    pub fn broken(&self) -> Option<String> {
        lock(&self.shared.broken).clone()
    }
}

impl Drop for VoiceSpeaker {
    fn drop(&mut self) {
        self.shared.quit.store(true, Ordering::SeqCst);
        lock(&self.shared.current).store(true, Ordering::SeqCst);
        self.shared.wake.notify_all();
    }
}

impl Speaker for VoiceSpeaker {
    fn say(&self, text: &str) {
        self.say_tagged(text, 0);
    }

    fn say_tagged(&self, text: &str, tag: u64) {
        let spoken = speakable(text);
        if spoken.is_empty() {
            return;
        }
        lock(&self.shared.queue).push_back(Utterance::Text(spoken, tag));
        self.shared.wake.notify_all();
    }

    fn chime(&self) {
        lock(&self.shared.queue).push_back(Utterance::Chime);
        self.shared.wake.notify_all();
    }

    fn say_ack(&self, text: &str, tag: u64) {
        if !self.streams() {
            // A toast for "On it." is noise.
            return;
        }
        let spoken = speakable(text);
        if spoken.is_empty() {
            return;
        }
        lock(&self.shared.queue).push_back(Utterance::Ack(spoken, tag));
        self.shared.wake.notify_all();
    }

    fn prepare(&self, phrases: &[String]) {
        let phrases: Vec<String> = phrases
            .iter()
            .map(|p| speakable(p))
            .filter(|p| !p.is_empty())
            .collect();
        if phrases.is_empty() {
            return;
        }
        let mut q = lock(&self.shared.queue);
        // One pass at a time: a newer one replaces one not started.
        q.retain(|u| !matches!(u, Utterance::Prepare(_)));
        q.push_back(Utterance::Prepare(phrases));
        drop(q);
        self.shared.wake.notify_all();
    }

    fn streams(&self) -> bool {
        lock(&self.shared.settings).enabled && lock(&self.shared.broken).is_none()
    }

    fn reports_sound(&self) -> bool {
        true
    }

    fn stop(&self) {
        let dropped = {
            let mut q = lock(&self.shared.queue);
            let n = q.len();
            q.clear();
            lock(&self.shared.current).store(true, Ordering::SeqCst);
            n
        };
        for e in self.shared.registry.made() {
            e.stop();
        }
        if dropped > 0 || self.is_speaking() {
            log::info!("voice: stopped ({dropped} queued dropped)");
        }
    }

    fn is_speaking(&self) -> bool {
        self.shared.speaking.load(Ordering::SeqCst)
    }
}

/// The speaker's thread: speak what's queued, one at a time.
fn worker(s: &Shared) {
    loop {
        {
            let mut q = lock(&s.queue);
            while q.is_empty() && !s.quit.load(Ordering::SeqCst) {
                q = s.wake.wait(q).unwrap_or_else(|e| e.into_inner());
            }
        }
        if s.quit.load(Ordering::SeqCst) {
            return;
        }
        // Phrases to make ahead, when nothing else waits: no sound, not
        // "speaking".
        let prepare = {
            let mut q = lock(&s.queue);
            if q.iter().all(|u| matches!(u, Utterance::Prepare(_))) {
                match q.pop_front() {
                    Some(Utterance::Prepare(p)) => Some(p),
                    _ => None,
                }
            } else {
                None
            }
        };
        if let Some(phrases) = prepare {
            prepare_some(s, phrases);
            continue;
        }
        s.speaking.store(true, Ordering::SeqCst);
        s.report(VoiceReport::Speaking(true));
        // One output stream for a run of utterances, closed when the
        // queue is empty (or it failed: reopened for the next).
        let mut playback: Option<Box<dyn Playback>> = None;
        loop {
            // Taken with its stop flag under the queue's lock, so a stop
            // can't fall between them. Phrases to make ahead wait.
            let stop = Arc::new(AtomicBool::new(false));
            let utterance = {
                let mut q = lock(&s.queue);
                let Some(i) = q.iter().position(|u| !matches!(u, Utterance::Prepare(_))) else {
                    break;
                };
                let Some(u) = q.remove(i) else {
                    break;
                };
                *lock(&s.current) = Arc::clone(&stop);
                u
            };
            let settings = lock(&s.settings).clone();
            let (text, ack, tag) = match utterance {
                Utterance::Text(t, tag) => (t, false, tag),
                Utterance::Ack(t, tag) => (t, true, tag),
                Utterance::Prepare(_) => continue,
                // No voice, no chime (and no toast for it).
                Utterance::Chime if !settings.enabled => continue,
                Utterance::Chime => {
                    if playback.is_none() {
                        playback = s.out.open(&settings.output_device).ok();
                    }
                    if let Some(pb) = playback.as_mut() {
                        let played = pb
                            .write(&chime_samples(), CHIME_RATE)
                            .and_then(|()| pb.drain(&stop));
                        if let Err(e) = played {
                            log::warn!("voice: couldn't chime: {e}");
                            playback = None;
                        }
                    }
                    continue;
                }
            };
            if !settings.enabled {
                // A toast for "On it." is noise.
                if !ack {
                    s.toast(&text);
                }
                continue;
            }
            if playback.is_none() {
                match s.out.open(&settings.output_device) {
                    Ok(p) => playback = Some(p),
                    Err(e) => {
                        s.broke_quietly(&text, &e, ack);
                        continue;
                    }
                }
            }
            let pb = playback.as_mut().expect("opened");
            let made = if ack {
                lock(&s.made).get(&cache_key(&settings, &text)).cloned()
            } else {
                None
            };
            let said = match made {
                Some(audio) => play_made(s, pb.as_mut(), &audio, &stop, tag),
                None => say_one(s, pb.as_mut(), &settings, &text, &stop, (ack, tag)),
            };
            if let Err(why) = said {
                playback = None;
                s.broke_quietly(&text, &why, ack);
            }
        }
        drop(playback);
        s.speaking.store(false, Ordering::SeqCst);
        s.report(VoiceReport::Speaking(false));
    }
}

/// Something to say is waiting (other than phrases to make ahead).
fn more_waiting(s: &Shared) -> bool {
    lock(&s.queue)
        .iter()
        .any(|u| !matches!(u, Utterance::Prepare(_)))
}

/// Wait for what `pb` holds to play, unless more is waiting to be said:
/// then go on to it at once (it's made while this plays: no gap between
/// an ack and the answer, or between sentences coming one by one).
fn finish(s: &Shared, pb: &mut dyn Playback, stop: &AtomicBool) -> Result<(), String> {
    if more_waiting(s) {
        return Ok(());
    }
    pb.drain_or(stop, &|| more_waiting(s))?;
    if stop.load(Ordering::SeqCst) {
        // Stopped: what's queued in the output (the utterances made while
        // this one played) goes too.
        pb.clear();
    }
    Ok(())
}

/// Play a phrase made ahead.
fn play_made(
    s: &Shared,
    pb: &mut dyn Playback,
    audio: &(Vec<f32>, u32),
    stop: &AtomicBool,
    tag: u64,
) -> Result<(), String> {
    if stop.load(Ordering::SeqCst) {
        return Ok(());
    }
    pb.write(&audio.0, audio.1)?;
    s.report(VoiceReport::Sound { ack: true, tag });
    finish(s, pb, stop)?;
    s.spoke();
    Ok(())
}

/// Make `phrases`' audio with the current settings into the cache, one
/// at a time, giving way to anything to say (the rest goes back in the
/// queue, behind it).
fn prepare_some(s: &Shared, phrases: Vec<String>) {
    let settings = lock(&s.settings).clone();
    if !settings.enabled {
        return;
    }
    let opts = SpeakOptions {
        voice: settings.voice.clone(),
        speed: settings.clamped_speed(),
    };
    let never = AtomicBool::new(false);
    let mut made = 0;
    for (i, text) in phrases.iter().enumerate() {
        if s.quit.load(Ordering::SeqCst) {
            return;
        }
        if more_waiting(s) {
            let rest = phrases[i..].to_vec();
            let mut q = lock(&s.queue);
            if !q.iter().any(|u| matches!(u, Utterance::Prepare(_))) {
                q.push_back(Utterance::Prepare(rest));
            }
            return;
        }
        let key = cache_key(&settings, text);
        if lock(&s.made).contains_key(&key) {
            continue;
        }
        let mut samples = Vec::new();
        let mut rate = 0;
        let r = speak_chunks(
            &s.registry,
            &settings.engine,
            &chunks(text),
            &opts,
            &never,
            &mut |pcm, r| {
                rate = r;
                samples.extend_from_slice(pcm);
                true
            },
        );
        match r {
            // Made by another engine than the one picked (it fell back):
            // not kept, the next pass tries again.
            Ok(spoken) if spoken.fell_back.is_none() && rate > 0 && !samples.is_empty() => {
                lock(&s.made).insert(key, Arc::new((samples, rate)));
                made += 1;
            }
            Ok(_) => {}
            Err(e) => {
                log::warn!("voice: couldn't make \"{text}\" ahead: {e}");
                return;
            }
        }
    }
    if made > 0 {
        s.report(VoiceReport::Debug(
            format!("made {made} ack phrase(s) ahead"),
            String::new(),
        ));
    }
}

/// Speak `text` on `pb`. `Err`: why it couldn't (not for a stop).
fn say_one(
    s: &Shared,
    pb: &mut dyn Playback,
    settings: &VoiceSettings,
    text: &str,
    stop: &AtomicBool,
    (ack, tag): (bool, u64),
) -> Result<(), String> {
    let opts = SpeakOptions {
        voice: settings.voice.clone(),
        speed: settings.clamped_speed(),
    };
    let mut write_err = None;
    let mut sounded = false;
    // Sentence by sentence: the first plays while the next is made.
    let pieces = chunks(text);
    let result = speak_chunks(
        &s.registry,
        &settings.engine,
        &pieces,
        &opts,
        stop,
        &mut |pcm, rate| {
            if stop.load(Ordering::SeqCst) {
                return false;
            }
            match pb.write(pcm, rate) {
                Ok(()) => {
                    if !std::mem::replace(&mut sounded, true) {
                        s.report(VoiceReport::Sound { ack, tag });
                    }
                    true
                }
                Err(e) => {
                    write_err = Some(e);
                    false
                }
            }
        },
    );
    if let Some(e) = write_err {
        return Err(e);
    }
    match result {
        Ok(spoken) => {
            // Silent for the user (he heard the local voice); the debug
            // log says why. Nothing is kept: the next utterance tries the
            // engine picked again.
            if let Some(why) = spoken.fell_back {
                log::warn!(
                    "voice: {} failed, {} spoke instead: {why}",
                    settings.engine,
                    spoken.engine
                );
                s.report(VoiceReport::Debug(
                    format!(
                        "{} failed; {} spoke instead",
                        s.label(&settings.engine),
                        s.label(&spoken.engine)
                    ),
                    why,
                ));
            }
            finish(s, pb, stop)?;
            s.spoke();
            Ok(())
        }
        Err(TtsError::Stopped) => {
            pb.clear();
            Ok(())
        }
        Err(e) => Err(e.to_string()),
    }
}

/// The chime's sample rate.
pub const CHIME_RATE: u32 = 24_000;

/// A soft two-note chime (about half a second, quiet): "I've got
/// something" without words.
pub fn chime_samples() -> Vec<f32> {
    let note = |hz: f32, secs: f32| {
        let n = (CHIME_RATE as f32 * secs) as usize;
        (0..n).map(move |i| {
            let t = i as f32 / CHIME_RATE as f32;
            // A quick rise and a long fade.
            let env = (t / 0.01).min(1.0) * (-t * 7.0).exp();
            0.18 * env * (std::f32::consts::TAU * hz * t).sin()
        })
    };
    note(880.0, 0.22).chain(note(1318.5, 0.38)).collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::voice::engine::tests::FakeEngine;
    use crate::voice::engine::{LOCAL_ENGINE, PcmSink, TtsEngine, VoiceChoice};
    use crate::voice::text::PARAGRAPH_PAUSE_MS;
    use std::time::{Duration, Instant};

    /// A fake output: records samples; draining takes `drain_ms` (or until
    /// stopped); opening can fail.
    #[derive(Default)]
    pub struct FakeOut {
        pub played: Arc<Mutex<Vec<f32>>>,
        pub opened: Mutex<Vec<String>>,
        pub fail_open: Mutex<Option<String>>,
        pub drain_ms: u64,
        /// How many times what was queued was dropped.
        pub cleared: Arc<std::sync::atomic::AtomicUsize>,
    }

    struct FakePlayback {
        played: Arc<Mutex<Vec<f32>>>,
        cleared: Arc<std::sync::atomic::AtomicUsize>,
        drain_ms: u64,
    }

    impl Playback for FakePlayback {
        fn write(&mut self, samples: &[f32], _rate: u32) -> Result<(), String> {
            self.played.lock().unwrap().extend_from_slice(samples);
            Ok(())
        }
        fn drain(&mut self, stop: &AtomicBool) -> Result<(), String> {
            let until = Instant::now() + Duration::from_millis(self.drain_ms);
            while Instant::now() < until && !stop.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Ok(())
        }
        fn clear(&mut self) {
            self.cleared.fetch_add(1, Ordering::SeqCst);
        }
    }

    impl AudioOut for FakeOut {
        fn devices(&self) -> Vec<String> {
            vec!["Headphones".into(), "Speakers".into()]
        }
        fn open(&self, device: &str) -> Result<Box<dyn Playback>, String> {
            self.opened.lock().unwrap().push(device.to_string());
            if let Some(e) = self.fail_open.lock().unwrap().clone() {
                return Err(e);
            }
            Ok(Box::new(FakePlayback {
                played: Arc::clone(&self.played),
                cleared: Arc::clone(&self.cleared),
                drain_ms: self.drain_ms,
            }))
        }
    }

    #[derive(Default)]
    pub struct Toasts(pub Mutex<Vec<String>>);

    impl Ui for Toasts {
        fn toast(&self, _: &str, text: &str) {
            self.0.lock().unwrap().push(text.to_string());
        }
        fn health(&self, _: vibe_client::jarvis::Health, _: &str) {}
        fn quit(&self) {}
    }

    struct Rig {
        speaker: Arc<VoiceSpeaker>,
        local: Arc<FakeEngine>,
        out: Arc<FakeOut>,
        toasts: Arc<Toasts>,
        reports: Arc<Mutex<Vec<VoiceReport>>>,
    }

    fn rig(drain_ms: u64, settings: VoiceSettings) -> Rig {
        let local = FakeEngine::new(LOCAL_ENGINE);
        let mut reg = Registry::new();
        reg.register_engine(local.clone());
        let out = Arc::new(FakeOut {
            drain_ms,
            ..Default::default()
        });
        let toasts = Arc::new(Toasts::default());
        let speaker = VoiceSpeaker::new(reg, out.clone(), toasts.clone(), settings);
        let reports = Arc::new(Mutex::new(Vec::new()));
        let r = Arc::clone(&reports);
        speaker.set_reporter(Arc::new(move |x| r.lock().unwrap().push(x)));
        Rig {
            speaker,
            local,
            out,
            toasts,
            reports,
        }
    }

    fn wait(what: &str, cond: impl Fn() -> bool) {
        let start = Instant::now();
        while !cond() {
            assert!(start.elapsed() < Duration::from_secs(10), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn utterances_are_spoken_in_order_on_the_device_picked() {
        let r = rig(
            0,
            VoiceSettings {
                output_device: "Headphones".into(),
                voice: "v1".into(),
                speed: 9.0,
                ..Default::default()
            },
        );
        r.speaker.say("First **thing**.");
        r.speaker.say("Second `thing`.");
        wait("both spoken", || r.local.said.lock().unwrap().len() == 2);
        wait("done talking", || {
            r.reports.lock().unwrap().last() == Some(&VoiceReport::Speaking(false))
        });
        let said = r.local.said.lock().unwrap();
        assert_eq!(said[0].0, "First thing.");
        assert_eq!(said[1].0, "Second thing.");
        // Speed kept in range.
        assert_eq!(said[0].1.speed, 2.0);
        assert_eq!(said[0].1.voice, "v1");
        assert_eq!(r.out.opened.lock().unwrap()[0], "Headphones");
        assert!(!r.out.played.lock().unwrap().is_empty());
        assert!(r.toasts.0.lock().unwrap().is_empty());
        assert!(!r.speaker.is_speaking());
    }

    #[test]
    fn a_chime_plays_without_words_or_toasts() {
        let r = rig(0, VoiceSettings::default());
        r.speaker.chime();
        wait("chimed", || {
            r.out.played.lock().unwrap().len() == chime_samples().len()
        });
        assert!(r.local.said.lock().unwrap().is_empty());
        assert!(r.toasts.0.lock().unwrap().is_empty());
        // Soft: quiet, and about half a second.
        let c = chime_samples();
        assert!(c.iter().all(|x| x.abs() <= 0.2));
        assert!((0.4..0.8).contains(&(c.len() as f32 / CHIME_RATE as f32)));
        // With the voice off: nothing at all.
        let off = rig(
            0,
            VoiceSettings {
                enabled: false,
                ..Default::default()
            },
        );
        off.speaker.chime();
        off.speaker.say("After it.");
        wait("the toast", || off.toasts.0.lock().unwrap().len() == 1);
        assert!(off.out.played.lock().unwrap().is_empty());
    }

    #[test]
    fn stop_cuts_it_short_and_drops_the_queue() {
        let r = rig(5_000, VoiceSettings::default());
        r.speaker.say("A long brief.");
        r.speaker.say("Another one.");
        r.speaker.say("And a third.");
        wait("speaking", || r.speaker.is_speaking());
        // What's queued is made while the first plays (no gap between
        // them), and waits in the output.
        wait("all made", || r.local.said.lock().unwrap().len() == 3);
        let t = Instant::now();
        r.speaker.stop();
        wait("stopped", || !r.speaker.is_speaking());
        assert!(t.elapsed() < Duration::from_secs(3));
        assert!(r.local.stopped.load(Ordering::SeqCst));
        // What was queued in the output was dropped, not played out.
        assert!(r.out.cleared.load(Ordering::SeqCst) >= 1);
        // Nothing more made, spoken or toasted after the stop.
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(r.local.said.lock().unwrap().len(), 3);
        assert!(r.toasts.0.lock().unwrap().is_empty());
        // It talks again afterwards.
        r.speaker.say("Back again.");
        wait("spoken again", || r.local.said.lock().unwrap().len() == 4);
    }

    /// An engine that makes a piece's audio in one go, but holds any piece
    /// containing "Second" until the test lets it go.
    struct GatedEngine {
        made: Mutex<Vec<String>>,
        gate: Mutex<bool>,
        opened: Condvar,
    }

    impl TtsEngine for GatedEngine {
        fn id(&self) -> &str {
            LOCAL_ENGINE
        }
        fn label(&self) -> String {
            "Gated".into()
        }
        fn voices(&self) -> Vec<VoiceChoice> {
            Vec::new()
        }
        fn check(&self) -> Result<(), TtsError> {
            Ok(())
        }
        fn synthesize(
            &self,
            text: &str,
            _: &SpeakOptions,
            sink: PcmSink<'_>,
        ) -> Result<(), TtsError> {
            if text.contains("Second") {
                let mut open = self.gate.lock().unwrap();
                while !*open {
                    let (o, t) = self
                        .opened
                        .wait_timeout(open, Duration::from_secs(10))
                        .unwrap();
                    assert!(!t.timed_out(), "never let go");
                    open = o;
                }
            }
            self.made.lock().unwrap().push(text.to_string());
            if sink(&[0.5; 1_000], 24_000) {
                Ok(())
            } else {
                Err(TtsError::Stopped)
            }
        }
    }

    #[test]
    fn speaking_starts_before_the_whole_text_is_made() {
        let engine = Arc::new(GatedEngine {
            made: Mutex::new(Vec::new()),
            gate: Mutex::new(false),
            opened: Condvar::new(),
        });
        let mut reg = Registry::new();
        reg.register_engine(engine.clone());
        let out = Arc::new(FakeOut::default());
        let toasts = Arc::new(Toasts::default());
        let speaker = VoiceSpeaker::new(reg, out.clone(), toasts, VoiceSettings::default());
        speaker.say(
            "**First** of all, the build on the server went green.\n\n\
             Second, the Godot session is waiting on your review, boss.",
        );
        // The first sentence is playing (with its paragraph pause) while
        // the second is still being made.
        let pause = 24 * PARAGRAPH_PAUSE_MS as usize;
        wait("first sentence played", || {
            out.played.lock().unwrap().len() >= 1_000 + pause
        });
        assert!(speaker.is_speaking());
        assert_eq!(
            *engine.made.lock().unwrap(),
            ["First of all, the build on the server went green."]
        );
        let first = out.played.lock().unwrap().len();
        assert_eq!(first, 1_000 + pause);
        *engine.gate.lock().unwrap() = true;
        engine.opened.notify_all();
        wait("all made", || engine.made.lock().unwrap().len() == 2);
        wait("done", || !speaker.is_speaking());
        assert_eq!(out.played.lock().unwrap().len(), first + 1_000);
    }

    #[test]
    fn stop_between_sentences_drops_the_rest() {
        let engine = Arc::new(GatedEngine {
            made: Mutex::new(Vec::new()),
            gate: Mutex::new(false),
            opened: Condvar::new(),
        });
        let mut reg = Registry::new();
        reg.register_engine(engine.clone());
        let out = Arc::new(FakeOut {
            drain_ms: 5_000,
            ..Default::default()
        });
        let speaker = VoiceSpeaker::new(
            reg,
            out.clone(),
            Arc::new(Toasts::default()),
            VoiceSettings::default(),
        );
        speaker.say(
            "First of all, the build on the server went green. Second, the Godot \
             session is waiting. Third, nothing else needs you today.",
        );
        wait("first played", || !out.played.lock().unwrap().is_empty());
        speaker.stop();
        *engine.gate.lock().unwrap() = true;
        engine.opened.notify_all();
        wait("stopped", || !speaker.is_speaking());
        // The held sentence finished making but wasn't played; the third
        // was never made.
        std::thread::sleep(Duration::from_millis(50));
        assert!(engine.made.lock().unwrap().len() <= 2);
        assert!(
            !engine
                .made
                .lock()
                .unwrap()
                .iter()
                .any(|t| t.contains("Third"))
        );
    }

    /// What was written, and when.
    type Writes = Arc<Mutex<Vec<(Instant, Vec<f32>)>>>;

    /// An output that keeps what was written and when.
    #[derive(Default)]
    struct TimedOut {
        writes: Writes,
    }

    struct TimedPlayback(Writes);

    impl Playback for TimedPlayback {
        fn write(&mut self, samples: &[f32], _rate: u32) -> Result<(), String> {
            self.0
                .lock()
                .unwrap()
                .push((Instant::now(), samples.to_vec()));
            Ok(())
        }
        fn drain(&mut self, _: &AtomicBool) -> Result<(), String> {
            Ok(())
        }
        fn clear(&mut self) {}
    }

    impl AudioOut for TimedOut {
        fn devices(&self) -> Vec<String> {
            Vec::new()
        }
        fn open(&self, _: &str) -> Result<Box<dyn Playback>, String> {
            Ok(Box::new(TimedPlayback(Arc::clone(&self.writes))))
        }
    }

    /// The real thing: a markdown-laden brief through the cleaner, the
    /// splitter, the lexicon and Kokoro v1.0 (in `VIBE_MODELS_DIR`). Prints
    /// when the first sound was ready against the whole; writes the audio
    /// to `VIBE_TEST_WAV` when set (for an ear, or Whisper).
    #[test]
    #[ignore = "needs Kokoro v1.0 in VIBE_MODELS_DIR"]
    fn real_kokoro_streams_a_long_brief() {
        use crate::voice::kokoro::KokoroEngine;
        let kokoro = Arc::new(KokoroEngine::default());
        kokoro.check().expect("Kokoro v1.0 in VIBE_MODELS_DIR");
        let mut reg = Registry::new();
        reg.register_engine(kokoro);
        let out = Arc::new(TimedOut::default());
        let writes = Arc::clone(&out.writes);
        let speaker = VoiceSpeaker::new(
            reg,
            out,
            Arc::new(Toasts::default()),
            VoiceSettings::default(),
        );
        let brief = "## Where things stand\n\
            - **Godot** (`AOS-Godot`): the refactor in `src/world/chunks.rs` is done and it wants your review on PR #214.\n\
            - The server build for #212 failed twice (see https://github.com/x/y/actions/runs/1), so I asked Opus to dig in, e.g. the linker flags vs. the cache.\n\n\
            Nothing else needs you right now. Grab a coffee, boss; I'll holler at 3:30 if anything changes.";
        let t = Instant::now();
        speaker.say(brief);
        wait("speaking", || speaker.is_speaking());
        let start = Instant::now();
        while speaker.is_speaking() {
            assert!(start.elapsed() < Duration::from_secs(120));
            std::thread::sleep(Duration::from_millis(10));
        }
        let w = writes.lock().unwrap();
        let first = w[0].0 - t;
        let last = w.last().unwrap().0 - t;
        let samples: Vec<f32> = w.iter().flat_map(|(_, s)| s.iter().copied()).collect();
        let secs = samples.len() as f32 / 24_000.0;
        eprintln!(
            "spoken: {:?}\nfirst sound ready after {first:?}; all made after {last:?}; \
             {secs:.1}s of audio (real-time factor {:.2})",
            speakable(brief),
            last.as_secs_f32() / secs
        );
        assert!(first < last / 3, "{first:?} vs {last:?}");
        if let Some(path) = std::env::var_os("VIBE_TEST_WAV") {
            let pcm: Vec<i16> = samples
                .iter()
                .map(|s| (s.clamp(-1.0, 1.0) * i16::MAX as f32) as i16)
                .collect();
            std::fs::write(path, vibe_voice::encode_wav_i16(&pcm, 24_000, 1)).unwrap();
        }
    }

    #[test]
    fn voice_off_means_toasts() {
        let r = rig(
            0,
            VoiceSettings {
                enabled: false,
                ..Default::default()
            },
        );
        r.speaker.say("Quiet, boss.");
        wait("toasted", || r.toasts.0.lock().unwrap().len() == 1);
        assert!(r.local.said.lock().unwrap().is_empty());
        assert!(r.out.opened.lock().unwrap().is_empty());
    }
}
