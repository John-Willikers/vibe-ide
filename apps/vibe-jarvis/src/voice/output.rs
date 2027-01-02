//! Where speech is played: [`AudioOut`] opens a [`Playback`] on an output
//! device. [`CpalOut`] is the real one (cpal, the system's default output
//! or one by name); tests use their own.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// Output devices and opening one.
pub trait AudioOut: Send + Sync {
    /// The output devices' names (for the settings).
    fn devices(&self) -> Vec<String>;
    /// Open `device` (empty: the system default; a name that isn't there
    /// also gets the default, logged).
    fn open(&self, device: &str) -> Result<Box<dyn Playback>, String>;
}

/// An open output stream.
pub trait Playback: Send {
    /// Queue mono `samples` at `rate` Hz.
    fn write(&mut self, samples: &[f32], rate: u32) -> Result<(), String>;
    /// Wait until what is queued has played, or `stop` is set.
    fn drain(&mut self, stop: &AtomicBool) -> Result<(), String>;
    /// Drop what is queued (stopped).
    fn clear(&mut self);
    /// Like [`drain`](Self::drain), but back at once (what is queued
    /// still playing) as soon as `more()` says there's more to say: it's
    /// made and queued behind, without a gap. The default just drains.
    fn drain_or(&mut self, stop: &AtomicBool, more: &dyn Fn() -> bool) -> Result<(), String> {
        let _ = more;
        self.drain(stop)
    }
}

/// How long to wait for the audio thread to open the device.
const OPEN_TIMEOUT: Duration = Duration::from_secs(10);

/// The system's audio output, via cpal.
#[derive(Debug, Default)]
pub struct CpalOut;

fn device_name(d: &cpal::Device) -> String {
    use cpal::traits::DeviceTrait;
    d.description()
        .map(|desc| desc.name().to_string())
        .unwrap_or_else(|_| d.to_string())
}

impl AudioOut for CpalOut {
    fn devices(&self) -> Vec<String> {
        use cpal::traits::HostTrait;
        // On a thread of its own: WASAPI sets up COM on the calling
        // thread, which mustn't be one of tokio's.
        std::thread::spawn(|| {
            cpal::default_host()
                .output_devices()
                .map(|ds| ds.map(|d| device_name(&d)).collect())
                .unwrap_or_default()
        })
        .join()
        .unwrap_or_default()
    }

    fn open(&self, device: &str) -> Result<Box<dyn Playback>, String> {
        let shared = Arc::new(Shared::default());
        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let wanted = device.to_string();
        let s = Arc::clone(&shared);
        // A cpal stream isn't Send everywhere: it lives on its own thread
        // (which also gets its own COM apartment on Windows).
        std::thread::Builder::new()
            .name("jarvis-voice-out".into())
            .spawn(move || match open_stream(&wanted, Arc::clone(&s)) {
                Ok((stream, rate)) => {
                    let _ = ready_tx.send(Ok(rate));
                    let _ = stop_rx.recv();
                    drop(stream);
                }
                Err(e) => {
                    let _ = ready_tx.send(Err(e));
                }
            })
            .map_err(|e| format!("could not start the audio thread: {e}"))?;
        match ready_rx.recv_timeout(OPEN_TIMEOUT) {
            Ok(Ok(rate)) => Ok(Box::new(CpalPlayback {
                shared,
                rate,
                resampler: Resampler::default(),
                _stop: stop_tx,
            })),
            Ok(Err(e)) => Err(e),
            Err(_) => Err("timed out opening the audio output".into()),
        }
    }
}

/// What the audio callback and the writer share.
#[derive(Default)]
struct Shared {
    /// Mono samples at the device's rate, waiting to be played.
    queue: Mutex<VecDeque<f32>>,
    /// The device failed (unplugged): why.
    error: Mutex<Option<String>>,
}

fn open_stream(wanted: &str, shared: Arc<Shared>) -> Result<(cpal::Stream, u32), String> {
    use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
    let host = cpal::default_host();
    let named = if wanted.is_empty() {
        None
    } else {
        let found = host
            .output_devices()
            .ok()
            .and_then(|mut ds| ds.find(|d| device_name(d) == wanted));
        if found.is_none() {
            log::warn!("voice: no output device \"{wanted}\"; using the default");
        }
        found
    };
    let device = match named {
        Some(d) => d,
        None => host
            .default_output_device()
            .ok_or_else(|| "no audio output device".to_string())?,
    };
    let supported = device
        .default_output_config()
        .map_err(|e| format!("audio output: {e}"))?;
    let format = supported.sample_format();
    let config = supported.config();
    let rate = config.sample_rate;
    log::info!(
        "voice: playing on {:?} ({rate} Hz, {} ch, {format})",
        device_name(&device),
        config.channels
    );
    let stream = match format {
        cpal::SampleFormat::F32 => build::<f32>(&device, config, shared),
        cpal::SampleFormat::I16 => build::<i16>(&device, config, shared),
        cpal::SampleFormat::U16 => build::<u16>(&device, config, shared),
        cpal::SampleFormat::I32 => build::<i32>(&device, config, shared),
        cpal::SampleFormat::F64 => build::<f64>(&device, config, shared),
        other => return Err(format!("unsupported output format {other}")),
    }?;
    stream.play().map_err(|e| format!("audio output: {e}"))?;
    Ok((stream, rate))
}

fn build<T>(
    device: &cpal::Device,
    config: cpal::StreamConfig,
    shared: Arc<Shared>,
) -> Result<cpal::Stream, String>
where
    T: cpal::SizedSample + cpal::FromSample<f32>,
{
    use cpal::traits::DeviceTrait;
    let channels = config.channels.max(1) as usize;
    let errs = Arc::clone(&shared);
    device
        .build_output_stream::<T, _, _>(
            config,
            move |data: &mut [T], _| {
                let mut q = shared.queue.lock().unwrap_or_else(|e| e.into_inner());
                for frame in data.chunks_mut(channels) {
                    let s = q.pop_front().unwrap_or(0.0);
                    for c in frame {
                        *c = T::from_sample(s);
                    }
                }
            },
            move |e| match e.kind() {
                cpal::ErrorKind::Xrun | cpal::ErrorKind::RealtimeDenied => {
                    log::debug!("voice: output notice: {e}");
                }
                _ => {
                    log::warn!("voice: output error: {e}");
                    *errs.error.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.to_string());
                }
            },
            None,
        )
        .map_err(|e| format!("audio output: {e}"))
}

struct CpalPlayback {
    shared: Arc<Shared>,
    rate: u32,
    resampler: Resampler,
    /// Dropped with the playback: the audio thread closes the stream.
    _stop: mpsc::Sender<()>,
}

impl CpalPlayback {
    fn error(&self) -> Option<String> {
        self.shared
            .error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Playback for CpalPlayback {
    fn write(&mut self, samples: &[f32], rate: u32) -> Result<(), String> {
        if let Some(e) = self.error() {
            return Err(format!("the audio output failed: {e}"));
        }
        let out = self.resampler.run(samples, rate, self.rate);
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .extend(out);
        Ok(())
    }

    fn drain(&mut self, stop: &AtomicBool) -> Result<(), String> {
        self.drain_or(stop, &|| false)
    }

    fn drain_or(&mut self, stop: &AtomicBool, more: &dyn Fn() -> bool) -> Result<(), String> {
        loop {
            if let Some(e) = self.error() {
                self.clear();
                return Err(format!("the audio output failed: {e}"));
            }
            if stop.load(Ordering::SeqCst) {
                self.clear();
                return Ok(());
            }
            if more() {
                return Ok(());
            }
            let left = self
                .shared
                .queue
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .len();
            if left == 0 {
                // The device's own buffer: let its last block out.
                std::thread::sleep(Duration::from_millis(60));
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(15));
        }
    }

    fn clear(&mut self) {
        self.shared
            .queue
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
        self.resampler = Resampler::default();
    }
}

/// A linear resampler that carries its position across chunks.
#[derive(Debug, Default, Clone)]
pub struct Resampler {
    /// Position of the next output sample, in input samples, relative to
    /// the start of the next chunk (can be negative: between the last
    /// sample of the previous chunk and the first of this one).
    pos: f64,
    last: Option<f32>,
}

impl Resampler {
    /// `input` at `from` Hz as `to` Hz.
    pub fn run(&mut self, input: &[f32], from: u32, to: u32) -> Vec<f32> {
        if from == to || from == 0 || to == 0 {
            return input.to_vec();
        }
        if input.is_empty() {
            return Vec::new();
        }
        let step = from as f64 / to as f64;
        let mut out = Vec::with_capacity((input.len() as f64 / step) as usize + 2);
        let at = |i: isize| -> f32 {
            if i < 0 {
                self.last.unwrap_or(input[0])
            } else {
                input[i as usize]
            }
        };
        let mut pos = self.pos;
        while pos <= (input.len() - 1) as f64 {
            let i = pos.floor() as isize;
            let frac = (pos - i as f64) as f32;
            let a = at(i);
            let b = input[(i + 1).clamp(0, input.len() as isize - 1) as usize];
            out.push(a + (b - a) * frac);
            pos += step;
        }
        self.pos = pos - input.len() as f64;
        self.last = input.last().copied();
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_keeps_the_length_ratio_across_chunks() {
        let mut r = Resampler::default();
        let input: Vec<f32> = (0..2400).map(|i| (i as f32 / 100.0).sin()).collect();
        let mut out = Vec::new();
        for chunk in input.chunks(700) {
            out.extend(r.run(chunk, 24_000, 48_000));
        }
        // Twice as many samples, give or take the last one.
        assert!((out.len() as i64 - 4800).abs() <= 2, "{}", out.len());
        // Smooth: no jumps at chunk edges.
        let worst = out
            .windows(2)
            .map(|w| (w[1] - w[0]).abs())
            .fold(0.0f32, f32::max);
        assert!(worst < 0.02, "{worst}");
        assert_eq!(r.run(&[1.0, 2.0], 48_000, 48_000), [1.0, 2.0]);
        let down = Resampler::default().run(&vec![0.5; 4800], 48_000, 24_000);
        assert!((down.len() as i64 - 2400).abs() <= 1);
    }

    #[test]
    fn listing_output_devices_does_not_panic() {
        // The server has no sound card; this only checks the call is safe.
        let _ = CpalOut.devices();
    }
}
