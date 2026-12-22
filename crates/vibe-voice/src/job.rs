//! Bounded background jobs for the voice pipeline: each step (opening the
//! microphone, finishing the recording, loading the model, transcribing)
//! runs on its own thread under a time limit, with panics caught, so a
//! caller polling it (a UI) always gets an answer: the result, an error,
//! a timeout, or "the worker died". Never a wait without end.
//!
//! ```no_run
//! use std::sync::Arc;
//! use vibe_voice::{job, Recording, VoiceConfig};
//!
//! let audio = Arc::new(Recording::from_samples(vec![0.1; 16_000]));
//! let mut j = job::transcribe(VoiceConfig::default(), audio);
//! loop {
//!     match j.poll() {
//!         job::Progress::Running { step, elapsed, .. } => {
//!             println!("{}… {:.1} s", step.label(), elapsed.as_secs_f32());
//!         }
//!         job::Progress::Done(result) => break println!("{result:?}"),
//!     }
//!     std::thread::sleep(std::time::Duration::from_millis(100));
//! }
//! ```

use std::panic::{AssertUnwindSafe, catch_unwind};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::capture::Recorder;
use crate::config::VoiceConfig;
use crate::error::{Result, VoiceError};
use crate::recording::Recording;
use crate::transcribe::{Segment, Transcriber};

/// A step of the pipeline, as shown to the user.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum Step {
    /// Opening the audio device.
    OpeningMic = 0,
    /// Taking the audio and closing the device.
    StoppingMic = 1,
    /// Finding the model file.
    CheckingModel = 2,
    /// Reading the model into memory (first use only; it stays cached).
    LoadingModel = 3,
    /// Running speech-to-text.
    Transcribing = 4,
}

impl Step {
    const ALL: [Step; 5] = [
        Self::OpeningMic,
        Self::StoppingMic,
        Self::CheckingModel,
        Self::LoadingModel,
        Self::Transcribing,
    ];

    /// "Loading the model", ...
    pub fn label(self) -> &'static str {
        match self {
            Self::OpeningMic => "Opening the microphone",
            Self::StoppingMic => "Finishing the recording",
            Self::CheckingModel => "Checking the speech model",
            Self::LoadingModel => "Loading the speech model",
            Self::Transcribing => "Transcribing",
        }
    }

    fn from_u8(n: u8) -> Self {
        Self::ALL
            .into_iter()
            .find(|s| *s as u8 == n)
            .unwrap_or(Self::Transcribing)
    }
}

/// Time limits per step.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Limits {
    pub open_mic: Duration,
    pub stop_mic: Duration,
    pub check_model: Duration,
    pub load_model: Duration,
    pub transcribe: Duration,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            open_mic: Duration::from_secs(10),
            stop_mic: Duration::from_secs(10),
            check_model: Duration::from_secs(10),
            load_model: Duration::from_secs(60),
            transcribe: Duration::from_secs(60),
        }
    }
}

impl Limits {
    /// Limits for transcribing `audio` with a model of `model_bytes`: a
    /// minute at least, twice the audio's length for long dictation, and
    /// two minutes to load a model over 1 GB.
    pub fn for_transcription(audio: Duration, model_bytes: u64) -> Self {
        let d = Self::default();
        Self {
            transcribe: d.transcribe.max(audio * 2),
            load_model: if model_bytes > 1_000_000_000 {
                d.load_model * 2
            } else {
                d.load_model
            },
            ..d
        }
    }

    /// The limit for `step`.
    pub fn of(&self, step: Step) -> Duration {
        match step {
            Step::OpeningMic => self.open_mic,
            Step::StoppingMic => self.stop_mic,
            Step::CheckingModel => self.check_model,
            Step::LoadingModel => self.load_model,
            Step::Transcribing => self.transcribe,
        }
    }
}

/// What a job's closure gets: report the current step, check for
/// cancellation.
#[derive(Debug)]
pub struct JobCtx {
    step: AtomicU8,
    step_since: Mutex<Instant>,
    cancel: Arc<AtomicBool>,
    name: &'static str,
    started: Instant,
}

impl JobCtx {
    fn new(name: &'static str, first: Step) -> Self {
        Self {
            step: AtomicU8::new(first as u8),
            step_since: Mutex::new(Instant::now()),
            cancel: Arc::new(AtomicBool::new(false)),
            name,
            started: Instant::now(),
        }
    }

    /// Enter `step` (its time limit starts now). Logged.
    pub fn step(&self, step: Step) {
        let at = self.started.elapsed();
        let prev = self.current();
        *self.step_since.lock().unwrap_or_else(|e| e.into_inner()) = Instant::now();
        self.step.store(step as u8, Ordering::SeqCst);
        log::info!(
            "voice {}: {} -> {} at {at:.2?}",
            self.name,
            prev.label(),
            step.label()
        );
    }

    /// The current step.
    pub fn current(&self) -> Step {
        Step::from_u8(self.step.load(Ordering::SeqCst))
    }

    fn step_elapsed(&self) -> Duration {
        self.step_since
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .elapsed()
    }

    /// True once the job was cancelled or timed out.
    pub fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::SeqCst)
    }

    /// The flag behind [`Self::cancelled`] (to pass to whisper).
    pub fn cancel_flag(&self) -> Arc<AtomicBool> {
        self.cancel.clone()
    }
}

/// How a job is doing.
#[derive(Debug)]
pub enum Progress<T> {
    /// Still working on `step`.
    Running {
        step: Step,
        /// Time in this step.
        step_elapsed: Duration,
        /// Time since the job started.
        elapsed: Duration,
    },
    /// Finished: the result, or why there is none.
    Done(Result<T>),
}

/// A pipeline step running on its own thread; [`poll`](Self::poll) it.
/// Dropping it cancels it (the thread is left to finish on its own).
pub struct Job<T> {
    ctx: Arc<JobCtx>,
    slot: Arc<Mutex<Option<Result<T>>>>,
    thread: Option<JoinHandle<()>>,
    limits: Limits,
    finished: bool,
}

impl<T> std::fmt::Debug for Job<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Job")
            .field("name", &self.ctx.name)
            .field("step", &self.ctx.current())
            .field("finished", &self.finished)
            .finish()
    }
}

fn panic_message(p: &(dyn std::any::Any + Send)) -> String {
    p.downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".into())
}

impl<T: Send + 'static> Job<T> {
    /// Runs `f` on a new thread, starting in step `first`.
    pub fn spawn(
        name: &'static str,
        first: Step,
        limits: Limits,
        f: impl FnOnce(&JobCtx) -> Result<T> + Send + 'static,
    ) -> Self {
        let ctx = Arc::new(JobCtx::new(name, first));
        log::info!("voice {name}: {}", first.label());
        let slot = Arc::new(Mutex::new(None));
        let spawned = {
            let ctx = ctx.clone();
            let slot = slot.clone();
            std::thread::Builder::new()
                .name(format!("vibe-voice-{name}"))
                .spawn(move || {
                    let r = catch_unwind(AssertUnwindSafe(|| f(&ctx))).unwrap_or_else(|p| {
                        let msg = panic_message(p.as_ref());
                        log::error!("voice {name}: panicked in {}: {msg}", ctx.current().label());
                        Err(VoiceError::Internal(format!(
                            "{} crashed ({msg})",
                            ctx.current().label()
                        )))
                    });
                    *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(r);
                })
        };
        let thread = match spawned {
            Ok(t) => Some(t),
            Err(e) => {
                *slot.lock().unwrap_or_else(|e| e.into_inner()) = Some(Err(VoiceError::Internal(
                    format!("could not start a worker thread: {e}"),
                )));
                None
            }
        };
        Self {
            ctx,
            slot,
            thread,
            limits,
            finished: false,
        }
    }

    /// Checks on the job (cheap; call it from a UI timer). After `Done`,
    /// further polls report an internal error.
    pub fn poll(&mut self) -> Progress<T> {
        if self.finished {
            return Progress::Done(Err(VoiceError::Internal("job already finished".into())));
        }
        let take =
            |slot: &Mutex<Option<Result<T>>>| slot.lock().unwrap_or_else(|e| e.into_inner()).take();
        let elapsed = self.ctx.started.elapsed();
        if let Some(r) = take(&self.slot) {
            return self.finish(r, elapsed);
        }
        if self.thread.as_ref().is_none_or(|t| t.is_finished()) {
            // The result is stored before the thread ends: look once more.
            let r = take(&self.slot).unwrap_or_else(|| {
                Err(VoiceError::Internal(
                    "the voice worker stopped without an answer".into(),
                ))
            });
            return self.finish(r, elapsed);
        }
        let step = self.ctx.current();
        let step_elapsed = self.ctx.step_elapsed();
        let limit = self.limits.of(step);
        if step_elapsed > limit {
            self.ctx.cancel.store(true, Ordering::SeqCst);
            let err = VoiceError::Timeout {
                step: step.label().to_string(),
                secs: limit.as_secs(),
            };
            return self.finish(Err(err), elapsed);
        }
        Progress::Running {
            step,
            step_elapsed,
            elapsed,
        }
    }

    fn finish(&mut self, r: Result<T>, elapsed: Duration) -> Progress<T> {
        self.finished = true;
        match &r {
            Ok(_) => log::info!("voice {}: done in {elapsed:.2?}", self.ctx.name),
            Err(VoiceError::Cancelled) => {
                log::info!("voice {}: cancelled after {elapsed:.2?}", self.ctx.name)
            }
            Err(e) => log::warn!(
                "voice {}: failed in {} after {elapsed:.2?}: {e}",
                self.ctx.name,
                self.ctx.current().label()
            ),
        }
        Progress::Done(r)
    }

    /// The step running now.
    pub fn step(&self) -> Step {
        self.ctx.current()
    }

    /// Asks the job to stop (whisper checks this between its passes).
    pub fn cancel(&self) {
        self.ctx.cancel.store(true, Ordering::SeqCst);
    }

    /// Blocks until the job is done, polling every 10 ms (tests, CLIs).
    pub fn wait(mut self) -> Result<T> {
        loop {
            if let Progress::Done(r) = self.poll() {
                return r;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        if !self.finished {
            self.ctx.cancel.store(true, Ordering::SeqCst);
        }
    }
}

/// Opens the microphone with `open` (e.g. `|| Recorder::start(None)`).
pub fn open_mic(open: impl FnOnce() -> Result<Recorder> + Send + 'static) -> Job<Recorder> {
    Job::spawn(
        "open-mic",
        Step::OpeningMic,
        Limits::default(),
        move |ctx| {
            let rec = open()?;
            if ctx.cancelled() {
                // Timed out meanwhile: nobody will take this recorder.
                rec.cancel();
                return Err(VoiceError::Cancelled);
            }
            Ok(rec)
        },
    )
}

/// Stops `recorder` and returns its audio; digital silence (exact zeros,
/// an OS privacy block) is an error with a hint.
pub fn stop_mic(recorder: Recorder) -> Job<Recording> {
    Job::spawn(
        "stop-mic",
        Step::StoppingMic,
        Limits::default(),
        move |_| {
            let error = recorder.error();
            let rec = recorder.stop()?;
            log::info!(
                "voice: recorded {:.2?} (peak {:.4}, rms {:.4}){}",
                rec.duration(),
                rec.peak(),
                rec.rms(),
                error
                    .map(|e| format!(", stream error: {e}"))
                    .unwrap_or_default()
            );
            if rec.peak() == 0.0 {
                return Err(VoiceError::SilentInput);
            }
            Ok(rec)
        },
    )
}

/// Transcribes `audio` as `cfg` says: checks (and logs) the model file,
/// loads it when it isn't in memory yet, then runs speech-to-text.
/// [`VoiceError::ModelMissing`] means: offer the download.
pub fn transcribe(cfg: VoiceConfig, audio: Arc<Recording>) -> Job<String> {
    let (limits, loaded) = limits_for(&cfg, audio.duration());
    transcribe_with(audio, limits, loaded, move |ctx| {
        make_transcriber(&cfg, ctx)
    })
}

/// Like [`transcribe`], but whisper's timed segments (live dictation's
/// final pass, see [`crate::live`]).
pub fn transcribe_segments(cfg: VoiceConfig, samples: Vec<f32>) -> Job<Vec<Segment>> {
    let secs = samples.len() as f64 / f64::from(crate::SAMPLE_RATE);
    let (limits, loaded) = limits_for(&cfg, Duration::from_secs_f64(secs));
    run_stt(
        "transcribe",
        limits,
        loaded,
        move |ctx| make_transcriber(&cfg, ctx),
        move |stt| stt.segments(&samples),
    )
}

/// Runs `run` with the transcriber `cfg` describes, as a bounded job with
/// the model check and loading steps of [`transcribe`].
pub fn with_transcriber<T: Send + 'static>(
    cfg: VoiceConfig,
    audio: Duration,
    run: impl FnOnce(&dyn Transcriber) -> Result<T> + Send + 'static,
) -> Job<T> {
    let (limits, loaded) = limits_for(&cfg, audio);
    run_stt(
        "transcribe",
        limits,
        loaded,
        move |ctx| make_transcriber(&cfg, ctx),
        run,
    )
}

fn limits_for(cfg: &VoiceConfig, audio: Duration) -> (Limits, bool) {
    let model_bytes = match crate::config::local_model_file(&cfg.provider) {
        Some(Ok(p)) => std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
        _ => 0,
    };
    (
        Limits::for_transcription(audio, model_bytes),
        cfg.model_loaded(),
    )
}

fn make_transcriber(cfg: &VoiceConfig, ctx: &JobCtx) -> Result<Box<dyn Transcriber>> {
    if let Some(found) = crate::config::local_model_file(&cfg.provider) {
        match &found {
            Ok(p) => log::info!(
                "voice: model {} ({}, {})",
                p.display(),
                if p.is_file() { "exists" } else { "missing" },
                crate::models::size_label(std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
            ),
            Err(e) => log::warn!("voice: model check: {e}"),
        }
        found?;
    }
    crate::config::transcriber_with_cancel(cfg, ctx.cancel_flag())
}

/// [`transcribe`] with any transcriber: `make` builds it (loading a model
/// when `loaded` is false).
pub fn transcribe_with(
    audio: Arc<Recording>,
    limits: Limits,
    loaded: bool,
    make: impl FnOnce(&JobCtx) -> Result<Box<dyn Transcriber>> + Send + 'static,
) -> Job<String> {
    run_stt("transcribe", limits, loaded, make, move |stt| {
        let t = Instant::now();
        let text = stt.transcribe(&audio)?;
        log::info!(
            "voice: transcribed {:.1?} of audio in {:.2?}: {} chars",
            audio.duration(),
            t.elapsed(),
            text.chars().count()
        );
        Ok(text)
    })
}

fn run_stt<T: Send + 'static>(
    name: &'static str,
    limits: Limits,
    loaded: bool,
    make: impl FnOnce(&JobCtx) -> Result<Box<dyn Transcriber>> + Send + 'static,
    run: impl FnOnce(&dyn Transcriber) -> Result<T> + Send + 'static,
) -> Job<T> {
    Job::spawn(name, Step::CheckingModel, limits, move |ctx| {
        if !loaded {
            ctx.step(Step::LoadingModel);
        }
        let t = Instant::now();
        let stt = make(ctx)?;
        if !loaded {
            log::info!("voice: model ready in {:.2?}", t.elapsed());
        }
        ctx.step(Step::Transcribing);
        run(stt.as_ref())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::capture::{AudioSink, AudioSource, SourceHandle};

    fn quick() -> Limits {
        Limits {
            open_mic: Duration::from_millis(300),
            stop_mic: Duration::from_millis(300),
            check_model: Duration::from_millis(300),
            load_model: Duration::from_millis(300),
            transcribe: Duration::from_millis(300),
        }
    }

    fn audio() -> Arc<Recording> {
        Arc::new(Recording::from_samples(vec![0.1; 16_000]))
    }

    struct Fixed(&'static str);
    impl Transcriber for Fixed {
        fn transcribe(&self, _: &Recording) -> Result<String> {
            Ok(self.0.into())
        }
    }

    struct Panics;
    impl Transcriber for Panics {
        fn transcribe(&self, _: &Recording) -> Result<String> {
            panic!("ggml exploded")
        }
    }

    /// Hangs until cancelled (like whisper with its abort callback).
    struct Hangs(Arc<AtomicBool>);
    impl Transcriber for Hangs {
        fn transcribe(&self, _: &Recording) -> Result<String> {
            while !self.0.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(VoiceError::Cancelled)
        }
    }

    #[test]
    fn a_result_comes_back_with_the_steps_seen() {
        let mut job = transcribe_with(audio(), quick(), false, |_| {
            std::thread::sleep(Duration::from_millis(50));
            Ok(Box::new(Fixed("hello")))
        });
        let mut seen = Vec::new();
        let text = loop {
            match job.poll() {
                Progress::Running { step, .. } => {
                    if seen.last() != Some(&step) {
                        seen.push(step);
                    }
                }
                Progress::Done(r) => break r.unwrap(),
            }
            std::thread::sleep(Duration::from_millis(2));
        };
        assert_eq!(text, "hello");
        assert!(seen.contains(&Step::LoadingModel), "{seen:?}");
        assert!(matches!(
            job.poll(),
            Progress::Done(Err(VoiceError::Internal(_)))
        ));
    }

    #[test]
    fn a_loaded_model_skips_the_loading_step() {
        let job = transcribe_with(audio(), quick(), true, |ctx| {
            assert_eq!(ctx.current(), Step::CheckingModel);
            Ok(Box::new(Fixed("hi")))
        });
        assert_eq!(job.wait().unwrap(), "hi");
    }

    #[test]
    fn a_panicking_transcriber_is_an_error_not_a_hang() {
        // With RUST_BACKTRACE set (CI), the panic hook symbolizes a backtrace
        // before unwinding, which can take seconds on Windows: don't let the
        // step limit win that race.
        let limits = Limits {
            transcribe: Duration::from_secs(30),
            ..quick()
        };
        let err = transcribe_with(audio(), limits, true, |_| Ok(Box::new(Panics)))
            .wait()
            .unwrap_err();
        assert!(matches!(err, VoiceError::Internal(_)), "{err}");
        assert!(err.to_string().contains("ggml exploded"), "{err}");
        assert!(err.to_string().contains("Transcribing"), "{err}");
    }

    #[test]
    fn a_hanging_transcriber_times_out_and_is_cancelled() {
        let flag = Arc::new(AtomicBool::new(false));
        let f = flag.clone();
        let started = Instant::now();
        let err = transcribe_with(audio(), quick(), true, move |ctx| {
            // The transcriber watches the job's cancel flag.
            let c = ctx.cancel_flag();
            std::thread::spawn(move || {
                while !c.load(Ordering::SeqCst) {
                    std::thread::sleep(Duration::from_millis(5));
                }
                f.store(true, Ordering::SeqCst);
            });
            Ok(Box::new(Hangs(ctx.cancel_flag())))
        })
        .wait()
        .unwrap_err();
        assert!(
            matches!(&err, VoiceError::Timeout { step, .. } if step == "Transcribing"),
            "{err}"
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(100));
        assert!(flag.load(Ordering::SeqCst), "whisper was told to stop");
    }

    #[test]
    fn a_hanging_model_load_times_out_as_loading() {
        let err = transcribe_with(audio(), quick(), false, |_| {
            std::thread::sleep(Duration::from_secs(3600));
            unreachable!()
        })
        .wait()
        .unwrap_err();
        assert!(
            matches!(&err, VoiceError::Timeout { step, .. } if step == "Loading the speech model"),
            "{err}"
        );
    }

    #[test]
    fn model_errors_pass_through() {
        let err = transcribe_with(audio(), quick(), false, |_| {
            Err(VoiceError::Local("loading x: out of memory".into()))
        })
        .wait()
        .unwrap_err();
        assert!(err.to_string().contains("out of memory"), "{err}");
    }

    #[test]
    fn a_dead_worker_is_reported() {
        // A job whose thread ends without storing a result (simulated by
        // emptying the slot before the thread finishes).
        let mut job: Job<()> = Job::spawn("dies", Step::Transcribing, quick(), |_| Ok(()));
        while !job.thread.as_ref().unwrap().is_finished() {
            std::thread::sleep(Duration::from_millis(1));
        }
        job.slot.lock().unwrap().take();
        match job.poll() {
            Progress::Done(Err(VoiceError::Internal(m))) => {
                assert!(m.contains("without an answer"))
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn mic_jobs_cover_the_failure_paths() {
        // A device that never opens.
        struct NeverOpens;
        impl AudioSource for NeverOpens {
            fn start(self: Box<Self>, _: AudioSink) -> Result<SourceHandle> {
                std::thread::sleep(Duration::from_secs(3600));
                unreachable!()
            }
        }
        let mut job = open_mic(|| {
            Recorder::start_with_source(Box::new(NeverOpens), crate::DEFAULT_MAX_DURATION)
        });
        job.limits = quick();
        assert!(matches!(job.wait(), Err(VoiceError::Timeout { .. })));

        // A device that errors.
        let err = open_mic(|| Err(VoiceError::NoMicrophone))
            .wait()
            .unwrap_err();
        assert!(matches!(err, VoiceError::NoMicrophone));

        // A device that yields only zeros (Windows privacy block).
        struct Zeros;
        impl AudioSource for Zeros {
            fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
                sink.push(&[0.0; 48_000], 1, 48_000);
                Ok(SourceHandle::new(|| {}))
            }
        }
        let rec =
            Recorder::start_with_source(Box::new(Zeros), crate::DEFAULT_MAX_DURATION).unwrap();
        let err = stop_mic(rec).wait().unwrap_err();
        assert!(matches!(err, VoiceError::SilentInput), "{err}");
        assert!(err.to_string().contains("only silence"), "{err}");

        // A device that never delivered anything.
        struct Nothing;
        impl AudioSource for Nothing {
            fn start(self: Box<Self>, _: AudioSink) -> Result<SourceHandle> {
                Ok(SourceHandle::new(|| {}))
            }
        }
        let rec =
            Recorder::start_with_source(Box::new(Nothing), crate::DEFAULT_MAX_DURATION).unwrap();
        assert!(matches!(
            stop_mic(rec).wait(),
            Err(VoiceError::EmptyRecording)
        ));
    }

    #[test]
    fn limits_scale_with_audio_and_model() {
        let l = Limits::for_transcription(Duration::from_secs(10), 150_000_000);
        assert_eq!(l.transcribe, Duration::from_secs(60));
        assert_eq!(l.load_model, Duration::from_secs(60));
        let l = Limits::for_transcription(Duration::from_secs(120), 1_600_000_000);
        assert_eq!(l.transcribe, Duration::from_secs(240));
        assert_eq!(l.load_model, Duration::from_secs(120));
        for s in Step::ALL {
            assert_eq!(Step::from_u8(s as u8), s);
        }
    }

    #[test]
    fn a_missing_model_is_reported_before_loading() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = VoiceConfig {
            provider: crate::VoiceProvider::Local {
                model: crate::models::ModelKind::BaseEn,
                model_path: Some(dir.path().join("nope.bin")),
            },
            ..VoiceConfig::default()
        };
        let err = transcribe(cfg, audio()).wait().unwrap_err();
        assert!(matches!(err, VoiceError::Config(_)), "{err}");
    }
}
