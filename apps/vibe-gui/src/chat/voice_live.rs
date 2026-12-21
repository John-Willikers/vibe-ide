//! The streaming engine's feed for live dictation: a thread that reads the
//! recording as it grows ([`vibe_voice::AudioTap`]), pushes it through the
//! streaming recognizer every few tens of milliseconds and publishes the
//! text for the UI's timer to pick up. Stopping it hands back the stream,
//! so the final step can push the last samples and flush it.

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use vibe_voice::job::{self, Job, Step};
use vibe_voice::models::{self, StreamingModel};
use vibe_voice::streaming::{LiveStream, StreamingRecognizer};
use vibe_voice::{AudioTap, Recording, VoiceError};

/// How often the feed pushes new audio.
const FEED_EVERY: Duration = Duration::from_millis(40);

#[derive(Default)]
struct Shared {
    text: String,
    generation: u64,
    ready: bool,
    error: Option<String>,
}

/// What the UI learns at a poll.
#[derive(Debug, PartialEq)]
pub enum FeedNews {
    /// The model is still loading.
    Loading,
    /// Nothing new.
    Same,
    /// New live text.
    Text(String),
    /// The engine failed (once).
    Failed(String),
}

type FeedResult = vibe_voice::Result<(LiveStream, usize)>;

pub struct StreamFeed {
    stop: Arc<AtomicBool>,
    shared: Arc<Mutex<Shared>>,
    handle: Option<JoinHandle<FeedResult>>,
    seen: u64,
    reported: bool,
}

/// Whether the streaming engine can run now: its libraries load and its
/// model is downloaded.
pub fn streaming_ready() -> Result<(), String> {
    if !models::Model::from(StreamingModel::default()).is_installed() {
        return Err("model not downloaded".into());
    }
    if !vibe_voice::streaming::available() {
        return Err("sherpa-onnx libraries not found next to the app".into());
    }
    Ok(())
}

impl StreamFeed {
    /// Loads the streaming model (cached after the first time) and starts
    /// feeding it from `tap`.
    pub fn start(tap: AudioTap) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let shared = Arc::new(Mutex::new(Shared::default()));
        let (s, sh) = (stop.clone(), shared.clone());
        let handle = std::thread::Builder::new()
            .name("vibe-voice-stream".into())
            .spawn(move || {
                let r =
                    catch_unwind(AssertUnwindSafe(|| feed(tap, &s, &sh))).unwrap_or_else(|_| {
                        Err(VoiceError::Internal(
                            "the streaming recognizer crashed".into(),
                        ))
                    });
                if let Err(e) = &r {
                    log::warn!("voice: streaming feed: {e}");
                    lock(&sh).error = Some(e.to_string());
                }
                r
            })
            .ok();
        if handle.is_none() {
            lock(&shared).error = Some("could not start the streaming thread".into());
        }
        Self {
            stop,
            shared,
            handle,
            seen: 0,
            reported: false,
        }
    }

    /// The latest news for the UI.
    pub fn poll(&mut self) -> FeedNews {
        let s = lock(&self.shared);
        if let Some(e) = &s.error {
            if self.reported {
                return FeedNews::Same;
            }
            self.reported = true;
            return FeedNews::Failed(e.clone());
        }
        if !s.ready {
            return FeedNews::Loading;
        }
        if s.generation == self.seen {
            return FeedNews::Same;
        }
        self.seen = s.generation;
        FeedNews::Text(s.text.clone())
    }

    /// The model is loaded and the feed runs.
    pub fn ready(&self) -> bool {
        let s = lock(&self.shared);
        s.ready || s.error.is_some()
    }

    /// The live text so far.
    pub fn text(&self) -> String {
        lock(&self.shared).text.clone()
    }

    /// Stops feeding (the thread ends on its own).
    pub fn stop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    /// Stops feeding, then (as a bounded job) pushes what the feed hadn't
    /// read yet of `audio` and flushes the recognizer: the final text.
    pub fn finish_job(mut self, audio: Arc<Recording>) -> Job<String> {
        self.stop();
        let handle = self.handle.take();
        let limits = job::Limits {
            transcribe: Duration::from_secs(20),
            ..job::Limits::default()
        };
        Job::spawn("live-final", Step::Transcribing, limits, move |_| {
            let handle =
                handle.ok_or_else(|| VoiceError::Internal("no streaming thread".into()))?;
            let (mut stream, fed) = handle
                .join()
                .map_err(|_| VoiceError::Internal("the streaming recognizer crashed".into()))??;
            let rest = audio.samples().get(fed..).unwrap_or_default();
            stream.push(rest);
            Ok(stream.finish())
        })
    }
}

impl Drop for StreamFeed {
    fn drop(&mut self) {
        self.stop();
    }
}

fn lock(m: &Mutex<Shared>) -> std::sync::MutexGuard<'_, Shared> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn feed(tap: AudioTap, stop: &AtomicBool, shared: &Mutex<Shared>) -> FeedResult {
    let t = Instant::now();
    let dir = models::streaming_dir(StreamingModel::default())?;
    let rec = StreamingRecognizer::cached(&dir)?;
    log::info!("voice: streaming model ready in {:.2?}", t.elapsed());
    lock(shared).ready = true;
    let mut stream = rec.stream();
    let mut fed = 0usize;
    let mut last = String::new();
    while !stop.load(Ordering::SeqCst) {
        let samples = tap.snapshot(fed);
        fed += samples.len();
        if !samples.is_empty() {
            let text = stream.push(&samples);
            if text != last {
                let mut s = lock(shared);
                s.text = text.clone();
                s.generation += 1;
                last = text;
            }
        }
        std::thread::sleep(FEED_EVERY);
    }
    Ok((stream, fed))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn news_reports_errors_once() {
        let mut f = StreamFeed {
            stop: Arc::new(AtomicBool::new(false)),
            shared: Arc::new(Mutex::new(Shared::default())),
            handle: None,
            seen: 0,
            reported: false,
        };
        assert_eq!(f.poll(), FeedNews::Loading);
        {
            let mut s = lock(&f.shared);
            s.ready = true;
            s.text = "hello".into();
            s.generation = 1;
        }
        assert_eq!(f.poll(), FeedNews::Text("hello".into()));
        assert_eq!(f.poll(), FeedNews::Same);
        lock(&f.shared).error = Some("boom".into());
        assert_eq!(f.poll(), FeedNews::Failed("boom".into()));
        assert_eq!(f.poll(), FeedNews::Same);
        // No thread: the final job reports it instead of waiting.
        let err = f
            .finish_job(Arc::new(Recording::default()))
            .wait()
            .unwrap_err();
        assert!(matches!(err, VoiceError::Internal(_)), "{err}");
    }
}
