//! Capture pipeline: an [`AudioSource`] pushes interleaved device audio into
//! an [`AudioSink`], which downmixes to mono, resamples to 16 kHz, tracks the
//! level, and enforces the maximum duration. [`Recorder`] drives it.
//!
//! The real source is [`CpalSource`](crate::CpalSource); tests and GUI demos
//! can use [`ToneSource`] instead.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::thread::JoinHandle;
use std::time::Duration;

use crate::dsp::{self, Resampler};
use crate::error::{Result, VoiceError};
use crate::recording::{Recording, SAMPLE_RATE};

/// Default cap on one recording.
pub const DEFAULT_MAX_DURATION: Duration = Duration::from_secs(5 * 60);

/// How fast the level meter falls back after a peak (per audio chunk).
const LEVEL_DECAY: f32 = 0.85;

/// Something that produces microphone-like audio.
///
/// `start` must return once audio is flowing (or has failed to start). Audio
/// is delivered by calling [`AudioSink::push`] from any thread. Dropping the
/// returned [`SourceHandle`] must stop delivery.
pub trait AudioSource: Send {
    /// Begins delivering audio to `sink`.
    fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle>;
}

/// Keeps a started [`AudioSource`] running; stopping or dropping it ends
/// delivery.
pub struct SourceHandle {
    stop: Option<Box<dyn FnOnce() + Send>>,
}

impl SourceHandle {
    /// A handle that runs `stop` when stopped or dropped. `stop` should not
    /// return until the source will no longer call the sink.
    pub fn new(stop: impl FnOnce() + Send + 'static) -> Self {
        Self {
            stop: Some(Box::new(stop)),
        }
    }

    /// A handle for a source that runs on `thread` and exits when `flag` is
    /// set: stopping sets the flag and joins the thread.
    pub fn from_thread(flag: Arc<AtomicBool>, thread: JoinHandle<()>) -> Self {
        Self::new(move || {
            flag.store(true, Ordering::SeqCst);
            let _ = thread.join();
        })
    }

    /// Stops the source now.
    pub fn stop(mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

impl Drop for SourceHandle {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop();
        }
    }
}

impl std::fmt::Debug for SourceHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceHandle")
            .field("running", &self.stop.is_some())
            .finish()
    }
}

/// Receives device audio and turns it into a 16 kHz mono recording.
/// Cheap to clone; safe to call from an audio callback thread.
#[derive(Clone, Debug)]
pub struct AudioSink {
    shared: Arc<Shared>,
}

#[derive(Debug)]
struct Shared {
    pipeline: Mutex<Pipeline>,
    /// `f32` bits of the current meter level.
    level: AtomicU32,
    /// Output (16 kHz) samples captured so far.
    captured: AtomicU64,
    full: AtomicBool,
    error: Mutex<Option<String>>,
}

#[derive(Debug)]
struct Pipeline {
    resampler: Option<Resampler>,
    mono: Vec<f32>,
    out: Vec<f32>,
    max_samples: usize,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl AudioSink {
    fn new(max_duration: Duration) -> Self {
        let max_samples = (max_duration.as_secs_f64() * f64::from(SAMPLE_RATE)).ceil() as usize;
        Self {
            shared: Arc::new(Shared {
                pipeline: Mutex::new(Pipeline {
                    resampler: None,
                    mono: Vec::new(),
                    out: Vec::with_capacity(max_samples.min(SAMPLE_RATE as usize * 60)),
                    max_samples,
                }),
                level: AtomicU32::new(0),
                captured: AtomicU64::new(0),
                full: AtomicBool::new(false),
                error: Mutex::new(None),
            }),
        }
    }

    /// Delivers interleaved `f32` frames of `channels` channels at
    /// `sample_rate` Hz. Ignored once the maximum duration is reached.
    pub fn push(&self, interleaved: &[f32], channels: u16, sample_rate: u32) {
        if channels == 0 || sample_rate == 0 || self.shared.full.load(Ordering::Relaxed) {
            return;
        }
        let mut guard = lock(&self.shared.pipeline);
        let p = &mut *guard;
        // (Re)create the resampler on the first chunk or a rate change.
        if p.resampler.as_ref().map(Resampler::in_rate) != Some(sample_rate) {
            if let Some(mut old) = p.resampler.take() {
                old.finish(&mut p.out);
            }
            p.resampler = Some(Resampler::new(sample_rate, SAMPLE_RATE));
        }
        p.mono.clear();
        dsp::downmix_into(interleaved, usize::from(channels), &mut p.mono);

        let chunk_level = dsp::rms(&p.mono);
        let prev = f32::from_bits(self.shared.level.load(Ordering::Relaxed));
        let level = chunk_level.max(prev * LEVEL_DECAY);
        self.shared.level.store(level.to_bits(), Ordering::Relaxed);

        if let Some(r) = p.resampler.as_mut() {
            r.process(&p.mono, &mut p.out);
        }
        if p.out.len() >= p.max_samples {
            p.out.truncate(p.max_samples);
            self.shared.full.store(true, Ordering::Relaxed);
        }
        self.shared
            .captured
            .store(p.out.len() as u64, Ordering::Relaxed);
    }

    /// Reports a stream error (e.g. the device was unplugged). The first
    /// error is kept and surfaced by [`Recorder::error`] / [`Recorder::stop`].
    pub fn error(&self, message: impl Into<String>) {
        let mut e = lock(&self.shared.error);
        if e.is_none() {
            *e = Some(message.into());
        }
    }

    fn take_recording(&self) -> Recording {
        let mut p = lock(&self.shared.pipeline);
        let p = &mut *p;
        if !self.shared.full.load(Ordering::Relaxed)
            && let Some(r) = p.resampler.as_mut()
        {
            r.finish(&mut p.out);
        }
        p.resampler = None;
        p.out.truncate(p.max_samples);
        Recording::from_samples(std::mem::take(&mut p.out))
    }
}

/// A cheap, cloneable handle for polling the live microphone level from a
/// UI thread, independent of the [`Recorder`].
#[derive(Clone, Debug)]
pub struct LevelMeter {
    shared: Arc<Shared>,
}

impl LevelMeter {
    /// Current level: the RMS of the latest audio chunk, with a short decay
    /// so peaks stay visible. `0.0..=1.0`; speech typically sits at 0.02–0.3.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed))
    }

    /// Audio captured so far.
    pub fn recorded(&self) -> Duration {
        let n = self.shared.captured.load(Ordering::Relaxed);
        Duration::from_secs_f64(n as f64 / f64::from(SAMPLE_RATE))
    }

    /// True once the maximum duration was reached; later audio is dropped.
    pub fn limit_reached(&self) -> bool {
        self.shared.full.load(Ordering::Relaxed)
    }
}

/// Options for [`Recorder::start_with`].
#[derive(Debug, Clone)]
pub struct RecorderOptions {
    /// Input device name (from [`list_input_devices`](crate::list_input_devices));
    /// `None` uses the system default.
    pub device: Option<String>,
    /// Audio beyond this is dropped and [`Recorder::limit_reached`] turns true.
    pub max_duration: Duration,
}

impl Default for RecorderOptions {
    fn default() -> Self {
        Self {
            device: None,
            max_duration: DEFAULT_MAX_DURATION,
        }
    }
}

/// An in-progress recording.
///
/// `Recorder` is `Send + Sync`: start it on any thread, poll
/// [`level`](Self::level) from the UI, and call [`stop`](Self::stop) from
/// wherever. The platform audio stream lives on its own thread.
#[derive(Debug)]
pub struct Recorder {
    sink: AudioSink,
    handle: Mutex<Option<SourceHandle>>,
}

impl Recorder {
    /// Starts recording from the default (`None`) or named input device,
    /// with the default 5-minute limit.
    pub fn start(device: Option<String>) -> Result<Self> {
        Self::start_with(RecorderOptions {
            device,
            ..RecorderOptions::default()
        })
    }

    /// Starts recording from a microphone with explicit options.
    pub fn start_with(options: RecorderOptions) -> Result<Self> {
        Self::start_with_source(
            Box::new(crate::CpalSource::new(options.device)),
            options.max_duration,
        )
    }

    /// Starts recording from any [`AudioSource`].
    pub fn start_with_source(source: Box<dyn AudioSource>, max_duration: Duration) -> Result<Self> {
        let sink = AudioSink::new(max_duration);
        let handle = source.start(sink.clone())?;
        Ok(Self {
            sink,
            handle: Mutex::new(Some(handle)),
        })
    }

    /// Live level, `0.0..=1.0` (see [`LevelMeter::level`]).
    pub fn level(&self) -> f32 {
        self.meter().level()
    }

    /// A handle for polling the level from elsewhere.
    pub fn meter(&self) -> LevelMeter {
        LevelMeter {
            shared: self.sink.shared.clone(),
        }
    }

    /// Audio captured so far.
    pub fn recorded(&self) -> Duration {
        self.meter().recorded()
    }

    /// True once the maximum duration was reached. The UI should then call
    /// [`stop`](Self::stop) (the audio up to the limit is kept).
    pub fn limit_reached(&self) -> bool {
        self.meter().limit_reached()
    }

    /// The first stream error reported so far, if any.
    pub fn error(&self) -> Option<String> {
        lock(&self.sink.shared.error).clone()
    }

    /// Stops capture and returns the audio as mono 16 kHz.
    ///
    /// Fails with the stream's error if nothing was captured because the
    /// device failed, or [`VoiceError::EmptyRecording`] if it was simply
    /// silent-and-empty.
    pub fn stop(self) -> Result<Recording> {
        if let Some(h) = lock(&self.handle).take() {
            h.stop();
        }
        let rec = self.sink.take_recording();
        if rec.is_empty() {
            return Err(match self.error() {
                Some(e) => VoiceError::Audio(e),
                None => VoiceError::EmptyRecording,
            });
        }
        if let Some(e) = self.error() {
            log::warn!("voice capture ended with a stream error: {e}");
        }
        Ok(rec)
    }

    /// Stops capture and discards the audio.
    pub fn cancel(self) {
        if let Some(h) = lock(&self.handle).take() {
            h.stop();
        }
    }
}

/// A synthetic [`AudioSource`]: a sine tone delivered from a background
/// thread. Useful for tests and for exercising the UI without a microphone.
#[derive(Debug, Clone)]
pub struct ToneSource {
    /// Tone frequency in Hz.
    pub frequency: f32,
    /// Peak amplitude, `0.0..=1.0`.
    pub amplitude: f32,
    /// Simulated device rate.
    pub sample_rate: u32,
    /// Simulated channel count (the tone is copied to every channel).
    pub channels: u16,
    /// Frames per pushed chunk.
    pub chunk_frames: usize,
    /// Stop delivering after this much audio (`None`: until stopped).
    pub duration: Option<Duration>,
    /// Pace delivery in real time (like a real device) instead of as fast
    /// as possible.
    pub realtime: bool,
}

impl Default for ToneSource {
    fn default() -> Self {
        Self {
            frequency: 440.0,
            amplitude: 0.5,
            sample_rate: 48_000,
            channels: 2,
            chunk_frames: 480,
            duration: None,
            realtime: true,
        }
    }
}

impl AudioSource for ToneSource {
    fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<()>(1);
        let thread = std::thread::Builder::new()
            .name("vibe-voice-tone".into())
            .spawn(move || {
                let s = *self;
                let total = s
                    .duration
                    .map(|d| (d.as_secs_f64() * f64::from(s.sample_rate)) as u64);
                let chunk_time =
                    Duration::from_secs_f64(s.chunk_frames as f64 / f64::from(s.sample_rate));
                let step =
                    std::f64::consts::TAU * f64::from(s.frequency) / f64::from(s.sample_rate);
                let ch = usize::from(s.channels.max(1));
                let mut buf = Vec::with_capacity(s.chunk_frames * ch);
                let mut frame: u64 = 0;
                let _ = ready_tx.send(());
                while !stop_flag.load(Ordering::SeqCst) {
                    let n = match total {
                        Some(t) if frame >= t => {
                            std::thread::sleep(Duration::from_millis(2));
                            continue;
                        }
                        Some(t) => (t - frame).min(s.chunk_frames as u64),
                        None => s.chunk_frames as u64,
                    };
                    buf.clear();
                    for i in 0..n {
                        let v = s.amplitude * ((frame + i) as f64 * step).sin() as f32;
                        buf.extend(std::iter::repeat_n(v, ch));
                    }
                    frame += n;
                    sink.push(&buf, s.channels, s.sample_rate);
                    if s.realtime {
                        std::thread::sleep(chunk_time);
                    }
                }
            })
            .map_err(|e| VoiceError::Audio(format!("could not start audio thread: {e}")))?;
        let _ = ready_rx.recv();
        Ok(SourceHandle::from_thread(stop, thread))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    fn wait_until(mut cond: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !cond() {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(2));
        }
    }

    fn zero_cross_freq(s: &[f32]) -> f64 {
        let crossings = s.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f64 * f64::from(SAMPLE_RATE) / s.len() as f64
    }

    #[test]
    fn recorder_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<Recorder>();
        assert_send_sync::<LevelMeter>();
        assert_send_sync::<AudioSink>();
    }

    #[test]
    fn synthetic_stereo_48k_becomes_mono_16k() {
        let src = ToneSource {
            frequency: 300.0,
            amplitude: 0.6,
            sample_rate: 48_000,
            channels: 2,
            duration: Some(Duration::from_secs(1)),
            realtime: false,
            ..ToneSource::default()
        };
        let rec = Recorder::start_with_source(Box::new(src), DEFAULT_MAX_DURATION).unwrap();
        wait_until(|| rec.recorded() >= Duration::from_millis(990));
        let level = rec.level();
        assert!(
            (level - 0.6 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.05,
            "level {level}"
        );
        let out = rec.stop().unwrap();
        assert_eq!(out.samples().len(), 16_000);
        assert_eq!(out.duration(), Duration::from_secs(1));
        let f = zero_cross_freq(&out.samples()[1000..15000]);
        assert!((f - 300.0).abs() < 5.0, "freq {f}");
    }

    #[test]
    fn max_duration_guard_truncates_and_flags() {
        let src = ToneSource {
            sample_rate: 44_100,
            channels: 1,
            duration: Some(Duration::from_secs(3)),
            realtime: false,
            ..ToneSource::default()
        };
        let rec = Recorder::start_with_source(Box::new(src), Duration::from_millis(500)).unwrap();
        wait_until(|| rec.limit_reached());
        assert_eq!(rec.recorded(), Duration::from_millis(500));
        let out = rec.stop().unwrap();
        assert_eq!(out.samples().len(), 8_000);
    }

    #[test]
    fn stop_without_audio_is_an_error() {
        struct Silent;
        impl AudioSource for Silent {
            fn start(self: Box<Self>, _sink: AudioSink) -> Result<SourceHandle> {
                Ok(SourceHandle::new(|| {}))
            }
        }
        let rec = Recorder::start_with_source(Box::new(Silent), DEFAULT_MAX_DURATION).unwrap();
        assert_eq!(rec.level(), 0.0);
        assert!(matches!(rec.stop(), Err(VoiceError::EmptyRecording)));
    }

    #[test]
    fn stream_error_is_reported_when_nothing_was_captured() {
        struct Broken;
        impl AudioSource for Broken {
            fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
                sink.error("device unplugged");
                Ok(SourceHandle::new(|| {}))
            }
        }
        let rec = Recorder::start_with_source(Box::new(Broken), DEFAULT_MAX_DURATION).unwrap();
        assert_eq!(rec.error().as_deref(), Some("device unplugged"));
        let err = rec.stop().unwrap_err();
        assert!(err.to_string().contains("device unplugged"), "{err}");
    }

    #[test]
    fn start_errors_propagate() {
        struct NoMic;
        impl AudioSource for NoMic {
            fn start(self: Box<Self>, _sink: AudioSink) -> Result<SourceHandle> {
                Err(VoiceError::NoMicrophone)
            }
        }
        let err = Recorder::start_with_source(Box::new(NoMic), DEFAULT_MAX_DURATION).unwrap_err();
        assert!(err.to_string().contains("no microphone found"));
    }

    #[test]
    fn level_decays_toward_silence() {
        let sink = AudioSink::new(DEFAULT_MAX_DURATION);
        let meter = LevelMeter {
            shared: sink.shared.clone(),
        };
        sink.push(&[0.5; 480], 1, 48_000);
        assert!((meter.level() - 0.5).abs() < 1e-6);
        for _ in 0..40 {
            sink.push(&[0.0; 480], 1, 48_000);
        }
        assert!(meter.level() < 0.01);
    }

    #[test]
    fn cancel_stops_the_source() {
        let src = ToneSource::default();
        let rec = Recorder::start_with_source(Box::new(src), DEFAULT_MAX_DURATION).unwrap();
        let meter = rec.meter();
        rec.cancel();
        let at_cancel = meter.recorded();
        std::thread::sleep(Duration::from_millis(30));
        assert_eq!(meter.recorded(), at_cancel);
    }
}
