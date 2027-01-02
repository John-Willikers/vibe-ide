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

/// How long [`Recorder::stop`] waits for the audio backend to let go of
/// the device; the audio is already taken by then, so a backend that hangs
/// here only leaks its thread.
const STOP_TIMEOUT: Duration = Duration::from_secs(3);

/// Audio of exact zeros for this long means the OS (privacy settings) or a
/// hardware mute is blocking the microphone: see [`LevelMeter::only_zeros`].
pub const SILENT_INPUT_AFTER: Duration = Duration::from_secs(2);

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
    /// Set by `stop`: later audio is dropped.
    closed: AtomicBool,
    /// `f32` bits of the largest absolute input sample so far.
    peak: AtomicU32,
    error: Mutex<Option<String>>,
}

#[derive(Debug)]
struct Pipeline {
    resampler: Option<Resampler>,
    mono: Vec<f32>,
    out: Vec<f32>,
    max_samples: usize,
    /// Samples taken by [`Recorder::drain`] so far (no longer in `out`).
    drained: usize,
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
                    drained: 0,
                }),
                level: AtomicU32::new(0),
                captured: AtomicU64::new(0),
                full: AtomicBool::new(false),
                closed: AtomicBool::new(false),
                peak: AtomicU32::new(0),
                error: Mutex::new(None),
            }),
        }
    }

    /// Delivers interleaved `f32` frames of `channels` channels at
    /// `sample_rate` Hz. Ignored once the maximum duration is reached.
    pub fn push(&self, interleaved: &[f32], channels: u16, sample_rate: u32) {
        if channels == 0
            || sample_rate == 0
            || self.shared.full.load(Ordering::Relaxed)
            || self.shared.closed.load(Ordering::Relaxed)
        {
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
        let chunk_peak = p.mono.iter().fold(0.0f32, |m, v| m.max(v.abs()));
        if chunk_peak > f32::from_bits(self.shared.peak.load(Ordering::Relaxed)) {
            self.shared
                .peak
                .store(chunk_peak.to_bits(), Ordering::Relaxed);
        }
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
            .store((p.drained + p.out.len()) as u64, Ordering::Relaxed);
    }

    /// Reports a stream error (e.g. the device was unplugged). The first
    /// error is kept and surfaced by [`Recorder::error`] / [`Recorder::stop`].
    pub fn error(&self, message: impl Into<String>) {
        let mut e = lock(&self.shared.error);
        if e.is_none() {
            *e = Some(message.into());
        }
    }

    /// Mono 16 kHz samples captured so far from `start` on (for live
    /// transcription while recording; the resampler's tail is not flushed).
    fn snapshot(&self, start: usize) -> Vec<f32> {
        let p = lock(&self.shared.pipeline);
        p.out
            .get(start.min(p.out.len())..)
            .unwrap_or_default()
            .to_vec()
    }

    /// Takes the samples captured since the last drain (always-on
    /// capture: the buffer never fills while it is drained).
    fn drain(&self) -> Vec<f32> {
        let mut p = lock(&self.shared.pipeline);
        let out = std::mem::take(&mut p.out);
        p.drained += out.len();
        self.shared.full.store(false, Ordering::Relaxed);
        out
    }

    fn take_recording(&self) -> Recording {
        self.shared.closed.store(true, Ordering::SeqCst);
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

    /// Largest absolute input sample so far, `0.0..=1.0`.
    pub fn peak(&self) -> f32 {
        f32::from_bits(self.shared.peak.load(Ordering::Relaxed))
    }

    /// True once at least [`SILENT_INPUT_AFTER`] of audio arrived and every
    /// sample was exactly zero: the OS is feeding silence (Windows or macOS
    /// microphone privacy) or the input is muted in hardware. Real
    /// microphones always have some noise.
    pub fn only_zeros(&self) -> bool {
        self.recorded() >= SILENT_INPUT_AFTER && self.peak() == 0.0
    }

    /// 16 kHz samples captured so far.
    pub fn captured_samples(&self) -> usize {
        self.shared.captured.load(Ordering::Relaxed) as usize
    }
}

/// Reads a running recording's audio from any thread ([`Recorder::tap`]).
/// Empty once the recording was stopped.
#[derive(Clone, Debug)]
pub struct AudioTap {
    sink: AudioSink,
}

impl AudioTap {
    /// Mono 16 kHz samples from `start` on.
    pub fn snapshot(&self, start: usize) -> Vec<f32> {
        self.sink.snapshot(start)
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

    /// The mono 16 kHz audio captured so far from sample `start` on, while
    /// recording continues (live transcription).
    pub fn snapshot(&self, start: usize) -> Vec<f32> {
        self.sink.snapshot(start)
    }

    /// Takes the mono 16 kHz audio captured since the last call, for
    /// always-on listening: drained often enough, the recording never
    /// reaches its maximum duration (which then only bounds how much piles
    /// up between two drains). Don't mix with [`snapshot`](Self::snapshot)
    /// (its offsets count from the last drain).
    pub fn drain(&self) -> Vec<f32> {
        self.sink.drain()
    }

    /// A handle for reading the audio from another thread while recording
    /// (a streaming recognizer's feed).
    pub fn tap(&self) -> AudioTap {
        AudioTap {
            sink: self.sink.clone(),
        }
    }

    /// Stops capture and returns the audio as mono 16 kHz.
    ///
    /// The audio is taken first; the device is then released on another
    /// thread, waiting at most a few seconds for it (an audio driver that
    /// hangs while closing can't hold the recording hostage).
    ///
    /// Fails with the stream's error if nothing was captured because the
    /// device failed, or [`VoiceError::EmptyRecording`] if it was simply
    /// silent-and-empty.
    pub fn stop(self) -> Result<Recording> {
        let rec = self.sink.take_recording();
        if let Some(h) = lock(&self.handle).take() {
            stop_bounded(h, STOP_TIMEOUT);
        }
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
        self.sink.shared.closed.store(true, Ordering::SeqCst);
        if let Some(h) = lock(&self.handle).take() {
            stop_bounded(h, STOP_TIMEOUT);
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        if let Some(h) = lock(&self.handle).take() {
            stop_bounded(h, STOP_TIMEOUT);
        }
    }
}

/// Runs `handle.stop()` on its own thread and waits up to `limit` for it.
fn stop_bounded(handle: SourceHandle, limit: Duration) {
    let started = std::time::Instant::now();
    let (tx, rx) = std::sync::mpsc::channel::<()>();
    let spawned = std::thread::Builder::new()
        .name("vibe-voice-stop".into())
        .spawn(move || {
            handle.stop();
            let _ = tx.send(());
        });
    if spawned.is_err() {
        log::warn!("voice: could not start a thread to close the microphone");
        return;
    }
    match rx.recv_timeout(limit) {
        Ok(()) => log::info!("voice: microphone closed in {:?}", started.elapsed()),
        Err(_) => log::warn!(
            "voice: the audio backend did not close the microphone within {limit:?}; \
             continuing without it"
        ),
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

/// An [`AudioSource`] that plays a WAV file (16-bit PCM or 32-bit float,
/// any rate and channel count) as if it were a microphone: in real time by
/// default, then silence until stopped. For tests, demos and screenshots
/// without an audio device.
#[derive(Debug, Clone)]
pub struct WavSource {
    samples: Arc<Vec<f32>>,
    sample_rate: u32,
    channels: u16,
    /// Pace delivery in real time (like a device) instead of all at once.
    pub realtime: bool,
    /// Frames per pushed chunk.
    pub chunk_frames: usize,
}

impl WavSource {
    /// Reads a WAV file.
    pub fn open(path: impl AsRef<std::path::Path>) -> Result<Self> {
        Self::from_wav_bytes(&std::fs::read(path)?)
    }

    /// Parses WAV bytes.
    pub fn from_wav_bytes(bytes: &[u8]) -> Result<Self> {
        let bad = |why: &str| VoiceError::Audio(format!("not a usable WAV file: {why}"));
        if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WAVE" {
            return Err(bad("no RIFF/WAVE header"));
        }
        let mut pos = 12;
        let mut fmt: Option<(u16, u16, u32, u16)> = None;
        let mut data: Option<&[u8]> = None;
        while pos + 8 <= bytes.len() {
            let id = &bytes[pos..pos + 4];
            let len =
                u32::from_le_bytes(bytes[pos + 4..pos + 8].try_into().unwrap_or_default()) as usize;
            let body = &bytes[pos + 8..(pos + 8 + len).min(bytes.len())];
            match id {
                b"fmt " if body.len() >= 16 => {
                    let u16_at = |i: usize| u16::from_le_bytes([body[i], body[i + 1]]);
                    let rate = u32::from_le_bytes([body[4], body[5], body[6], body[7]]);
                    fmt = Some((u16_at(0), u16_at(2), rate, u16_at(14)));
                }
                b"data" => data = Some(body),
                _ => {}
            }
            pos += 8 + len + (len & 1);
        }
        let (format, channels, sample_rate, bits) = fmt.ok_or_else(|| bad("no fmt chunk"))?;
        let data = data.ok_or_else(|| bad("no data chunk"))?;
        if channels == 0 || sample_rate == 0 {
            return Err(bad("zero channels or rate"));
        }
        let samples: Vec<f32> = match (format, bits) {
            (1, 16) => data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| f32::from(i16::from_le_bytes(*c)) / 32768.0)
                .collect(),
            (3, 32) => data
                .as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect(),
            _ => return Err(bad(&format!("format {format} with {bits} bits"))),
        };
        Ok(Self {
            samples: Arc::new(samples),
            sample_rate,
            channels,
            realtime: true,
            chunk_frames: (sample_rate / 100).max(1) as usize,
        })
    }

    /// Length of the file's audio.
    pub fn duration(&self) -> Duration {
        let frames = self.samples.len() / usize::from(self.channels);
        Duration::from_secs_f64(frames as f64 / f64::from(self.sample_rate))
    }
}

impl AudioSource for WavSource {
    fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = stop.clone();
        let thread = std::thread::Builder::new()
            .name("vibe-voice-wav".into())
            .spawn(move || {
                let s = *self;
                let ch = usize::from(s.channels);
                let chunk = s.chunk_frames.max(1) * ch;
                let chunk_time = Duration::from_secs_f64(
                    s.chunk_frames.max(1) as f64 / f64::from(s.sample_rate),
                );
                let silence = vec![0.0f32; chunk];
                let started = std::time::Instant::now();
                let mut sent = 0usize;
                while !stop_flag.load(Ordering::SeqCst) {
                    let end = (sent + chunk).min(s.samples.len());
                    let data = if sent < end {
                        &s.samples[sent..end]
                    } else {
                        &silence[..]
                    };
                    sink.push(data, s.channels, s.sample_rate);
                    sent += chunk;
                    if s.realtime {
                        // Paced against the clock, not per-chunk sleeps (no drift).
                        let due = chunk_time.mul_f64((sent / chunk) as f64);
                        if let Some(wait) = due.checked_sub(started.elapsed()) {
                            std::thread::sleep(wait);
                        }
                    } else if sent >= s.samples.len() {
                        // Not real time: deliver the file once, then idle.
                        while !stop_flag.load(Ordering::SeqCst) {
                            std::thread::sleep(Duration::from_millis(2));
                        }
                    }
                }
            })
            .map_err(|e| VoiceError::Audio(format!("could not start audio thread: {e}")))?;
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
    fn zeros_are_flagged_as_blocked_input() {
        struct Zeros;
        impl AudioSource for Zeros {
            fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
                // 2.5 s of exact zeros, like Windows with microphone access off.
                for _ in 0..250 {
                    sink.push(&[0.0; 480], 1, 48_000);
                }
                Ok(SourceHandle::new(|| {}))
            }
        }
        let rec = Recorder::start_with_source(Box::new(Zeros), DEFAULT_MAX_DURATION).unwrap();
        assert!(rec.meter().only_zeros());
        let out = rec.stop().unwrap();
        assert_eq!(out.peak(), 0.0);

        // Any real signal (even faint noise) is not.
        let sink = AudioSink::new(DEFAULT_MAX_DURATION);
        let meter = LevelMeter {
            shared: sink.shared.clone(),
        };
        for _ in 0..250 {
            sink.push(&[0.0; 480], 1, 48_000);
        }
        sink.push(&[0.0001; 480], 1, 48_000);
        assert!(!meter.only_zeros());
    }

    #[test]
    fn stop_returns_even_if_the_backend_hangs() {
        struct Stuck;
        impl AudioSource for Stuck {
            fn start(self: Box<Self>, sink: AudioSink) -> Result<SourceHandle> {
                sink.push(&[0.25; 4800], 1, 48_000);
                // A driver that never lets go of the device.
                Ok(SourceHandle::new(|| {
                    std::thread::sleep(Duration::from_secs(3600))
                }))
            }
        }
        let rec = Recorder::start_with_source(Box::new(Stuck), DEFAULT_MAX_DURATION).unwrap();
        let started = Instant::now();
        let out = rec.stop().unwrap();
        assert!(started.elapsed() < STOP_TIMEOUT + Duration::from_secs(2));
        assert_eq!(out.samples().len(), 1600);
    }

    #[test]
    fn audio_after_stop_is_dropped_and_snapshots_track_capture() {
        let sink = AudioSink::new(DEFAULT_MAX_DURATION);
        sink.push(&[0.1; 4800], 1, 48_000);
        assert_eq!(
            sink.snapshot(0).len(),
            sink.shared.captured.load(Ordering::Relaxed) as usize
        );
        assert_eq!(sink.snapshot(1000).len() + 1000, sink.snapshot(0).len());
        assert!(sink.snapshot(1_000_000).is_empty());
        let rec = sink.take_recording();
        assert_eq!(rec.samples().len(), 1600);
        sink.push(&[0.1; 4800], 1, 48_000);
        assert!(sink.snapshot(0).is_empty());
    }

    #[test]
    fn draining_takes_new_audio_and_never_fills() {
        let tone = ToneSource {
            duration: Some(Duration::from_millis(300)),
            realtime: false,
            sample_rate: 16_000,
            ..ToneSource::default()
        };
        let rec = Recorder::start_with_source(Box::new(tone), Duration::from_millis(200)).unwrap();
        wait_until(|| rec.limit_reached());
        let first = rec.drain();
        assert_eq!(first.len(), 3200);
        assert!(!rec.limit_reached());
        assert!(rec.drain().is_empty());
        assert_eq!(rec.meter().captured_samples(), 3200);
        rec.cancel();
    }

    #[test]
    fn wav_source_plays_a_file() {
        let wav = include_bytes!("../tests/fixtures/hello.wav");
        let src = WavSource::from_wav_bytes(wav).unwrap();
        let secs = src.duration().as_secs_f64();
        assert!(secs > 1.0 && secs < 10.0, "{secs}");
        let fast = WavSource {
            realtime: false,
            ..src
        };
        let rec = Recorder::start_with_source(Box::new(fast), DEFAULT_MAX_DURATION).unwrap();
        wait_until(|| rec.recorded().as_secs_f64() >= secs - 0.02);
        let out = rec.stop().unwrap();
        assert!(out.peak() > 0.1);
        assert!(WavSource::from_wav_bytes(b"RIFF....WAVEjunk").is_err());
        assert!(WavSource::from_wav_bytes(b"nope").is_err());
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
