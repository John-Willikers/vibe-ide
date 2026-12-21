//! Small DSP helpers: channel downmix, RMS level, and a streaming
//! windowed-sinc resampler.

use std::f64::consts::PI;

/// Averages interleaved frames of `channels` samples into one mono sample
/// per frame. A trailing partial frame is dropped.
pub fn downmix(interleaved: &[f32], channels: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(interleaved.len() / channels.max(1));
    downmix_into(interleaved, channels, &mut out);
    out
}

/// Like [`downmix`], appending to `out` instead of allocating.
pub fn downmix_into(interleaved: &[f32], channels: usize, out: &mut Vec<f32>) {
    match channels {
        0 => {}
        1 => out.extend_from_slice(interleaved),
        n => {
            let scale = 1.0 / n as f32;
            out.extend(
                interleaved
                    .chunks_exact(n)
                    .map(|frame| frame.iter().sum::<f32>() * scale),
            );
        }
    }
}

/// Root-mean-square of `samples`, clamped to `0.0..=1.0`. Empty input is 0.
pub fn rms(samples: &[f32]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
    ((sum / samples.len() as f64).sqrt() as f32).clamp(0.0, 1.0)
}

/// Converts `f32` samples (nominally `-1.0..=1.0`) to 16-bit PCM, clipping.
pub fn to_i16(samples: &[f32]) -> Vec<i16> {
    samples
        .iter()
        .map(|&s| (s.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16)
        .collect()
}

/// Streaming mono resampler using a Blackman-windowed sinc kernel.
///
/// Feed chunks with [`process`](Self::process) and call
/// [`finish`](Self::finish) once at the end; the total output length is
/// `ceil(input_len * out_rate / in_rate)`. When downsampling the kernel's
/// cutoff sits just under the output Nyquist frequency, so content above it
/// is filtered out instead of aliasing.
#[derive(Debug, Clone)]
pub struct Resampler {
    in_rate: u64,
    out_rate: u64,
    /// Kernel cutoff as a fraction of the input Nyquist frequency.
    cutoff: f64,
    /// Kernel half-width, in input samples.
    half: i64,
    /// Pending input; `buf[0]` is absolute input sample `buf_start`.
    buf: Vec<f32>,
    buf_start: i64,
    /// Total input samples received.
    total_in: i64,
    /// Output samples produced so far.
    produced: u64,
}

impl Resampler {
    /// A resampler from `in_rate` Hz to `out_rate` Hz.
    ///
    /// # Panics
    /// If either rate is zero.
    pub fn new(in_rate: u32, out_rate: u32) -> Self {
        assert!(in_rate > 0 && out_rate > 0, "sample rates must be non-zero");
        let ratio = f64::from(out_rate) / f64::from(in_rate);
        let cutoff = ratio.min(1.0) * 0.92;
        // ~16 zero crossings either side at the cutoff frequency.
        let half = (16.0 / cutoff).ceil() as i64;
        Self {
            in_rate: u64::from(in_rate),
            out_rate: u64::from(out_rate),
            cutoff,
            half,
            buf: Vec::new(),
            buf_start: 0,
            total_in: 0,
            produced: 0,
        }
    }

    /// Input rate in Hz.
    pub fn in_rate(&self) -> u32 {
        self.in_rate as u32
    }

    /// Feeds `input` and appends every output sample that can now be
    /// computed to `out`.
    pub fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        if self.in_rate == self.out_rate {
            out.extend_from_slice(input);
            self.total_in += input.len() as i64;
            self.produced += input.len() as u64;
            return;
        }
        self.buf.extend_from_slice(input);
        self.total_in += input.len() as i64;
        self.drain(out, false);
    }

    /// Flushes the tail (zero-padded) so the output covers all the input.
    pub fn finish(&mut self, out: &mut Vec<f32>) {
        if self.in_rate != self.out_rate {
            self.drain(out, true);
        }
        self.buf.clear();
    }

    /// Output length for `input_len` input samples.
    pub fn output_len(&self, input_len: u64) -> u64 {
        (input_len * self.out_rate).div_ceil(self.in_rate)
    }

    fn drain(&mut self, out: &mut Vec<f32>, flush: bool) {
        let buf_end = self.buf_start + self.buf.len() as i64;
        let target = self.output_len(self.total_in as u64);
        while self.produced < target {
            // Position of this output sample in input-sample units.
            let num = self.produced * self.in_rate;
            let center = (num / self.out_rate) as i64;
            let frac = (num % self.out_rate) as f64 / self.out_rate as f64;
            if !flush && center + self.half >= buf_end {
                break;
            }
            out.push(self.sample_at(center, frac));
            self.produced += 1;
        }
        // Drop history nothing will need again.
        let next_center = ((self.produced * self.in_rate) / self.out_rate) as i64;
        let keep_from = next_center - self.half;
        if keep_from > self.buf_start {
            let n = ((keep_from - self.buf_start) as usize).min(self.buf.len());
            self.buf.drain(..n);
            self.buf_start += n as i64;
        }
    }

    fn sample_at(&self, center: i64, frac: f64) -> f32 {
        let buf_end = self.buf_start + self.buf.len() as i64;
        let mut acc = 0.0f64;
        for k in (center - self.half + 1)..=(center + self.half) {
            if k < self.buf_start || k >= buf_end {
                continue; // before the start or past the end: silence
            }
            let x = f64::from(self.buf[(k - self.buf_start) as usize]);
            acc += x * self.kernel((k - center) as f64 - frac);
        }
        acc as f32
    }

    /// Windowed sinc evaluated `t` input samples from the output position.
    fn kernel(&self, t: f64) -> f64 {
        let half = self.half as f64;
        if t.abs() >= half {
            return 0.0;
        }
        let x = self.cutoff * t;
        let sinc = if x.abs() < 1e-9 {
            1.0
        } else {
            (PI * x).sin() / (PI * x)
        };
        // Blackman window over [-half, half].
        let blackman = 0.42 + 0.5 * (PI * t / half).cos() + 0.08 * (2.0 * PI * t / half).cos();
        self.cutoff * sinc * blackman
    }
}

/// Resamples a whole mono buffer in one go.
pub fn resample(input: &[f32], in_rate: u32, out_rate: u32) -> Vec<f32> {
    let mut r = Resampler::new(in_rate, out_rate);
    let mut out = Vec::with_capacity(r.output_len(input.len() as u64) as usize);
    r.process(input, &mut out);
    r.finish(&mut out);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sine(freq: f64, rate: u32, secs: f64, amp: f32) -> Vec<f32> {
        let n = (f64::from(rate) * secs) as usize;
        (0..n)
            .map(|i| amp * (2.0 * PI * freq * i as f64 / f64::from(rate)).sin() as f32)
            .collect()
    }

    /// Estimated frequency from rising zero crossings, ignoring the edges.
    fn zero_cross_freq(s: &[f32], rate: u32) -> f64 {
        let trim = s.len() / 10;
        let s = &s[trim..s.len() - trim];
        let crossings = s.windows(2).filter(|w| w[0] < 0.0 && w[1] >= 0.0).count();
        crossings as f64 * f64::from(rate) / s.len() as f64
    }

    #[test]
    fn downmix_averages_channels() {
        let stereo = [1.0, 0.0, 0.5, 0.5, -1.0, 1.0, 0.25];
        assert_eq!(downmix(&stereo, 2), vec![0.5, 0.5, 0.0]);
        assert_eq!(downmix(&[0.1, 0.2], 1), vec![0.1, 0.2]);
        let quad = [1.0, 1.0, 0.0, 0.0];
        assert_eq!(downmix(&quad, 4), vec![0.5]);
        assert!(downmix(&[1.0], 0).is_empty());
    }

    #[test]
    fn rms_of_known_signals() {
        assert_eq!(rms(&[]), 0.0);
        assert_eq!(rms(&[0.0; 100]), 0.0);
        assert!((rms(&[0.5, -0.5, 0.5, -0.5]) - 0.5).abs() < 1e-6);
        let s = sine(440.0, 16_000, 1.0, 1.0);
        assert!((rms(&s) - std::f32::consts::FRAC_1_SQRT_2).abs() < 1e-3);
        assert_eq!(rms(&[4.0, 4.0]), 1.0, "clamped");
    }

    #[test]
    fn to_i16_scales_and_clips() {
        assert_eq!(
            to_i16(&[0.0, 1.0, -1.0, 2.0, -2.0, 0.5]),
            vec![0, 32767, -32767, 32767, -32767, 16384]
        );
    }

    #[test]
    fn resample_lengths() {
        for (rate, n) in [(48_000u32, 48_000usize), (44_100, 44_100), (44_100, 12_345)] {
            let input = vec![0.1f32; n];
            let out = resample(&input, rate, 16_000);
            let expected = (n as u64 * 16_000).div_ceil(u64::from(rate)) as usize;
            assert_eq!(out.len(), expected, "{rate} Hz x {n}");
        }
        assert_eq!(resample(&[0.3; 1000], 16_000, 16_000), vec![0.3; 1000]);
        assert_eq!(resample(&[0.3; 1000], 8_000, 16_000).len(), 2000);
    }

    #[test]
    fn resample_preserves_sine_frequency() {
        for rate in [48_000u32, 44_100, 22_050, 8_000] {
            let input = sine(440.0, rate, 1.0, 0.8);
            let out = resample(&input, rate, 16_000);
            let f = zero_cross_freq(&out, 16_000);
            assert!((f - 440.0).abs() < 5.0, "{rate} Hz: got {f}");
            // Amplitude survives (passband gain ~1).
            let level = rms(&out[1000..out.len() - 1000]);
            assert!(
                (level - 0.8 * std::f32::consts::FRAC_1_SQRT_2).abs() < 0.02,
                "{rate}: {level}"
            );
        }
    }

    #[test]
    fn resample_filters_above_output_nyquist() {
        // 12 kHz is above 16 kHz's Nyquist (8 kHz): it must not alias in.
        let input = sine(12_000.0, 48_000, 0.5, 0.8);
        let out = resample(&input, 48_000, 16_000);
        assert!(rms(&out[500..out.len() - 500]) < 0.01);
    }

    #[test]
    fn streaming_matches_one_shot() {
        let input = sine(1000.0, 44_100, 0.3, 0.5);
        let whole = resample(&input, 44_100, 16_000);
        let mut r = Resampler::new(44_100, 16_000);
        let mut out = Vec::new();
        for chunk in input.chunks(333) {
            r.process(chunk, &mut out);
        }
        r.finish(&mut out);
        assert_eq!(out.len(), whole.len());
        for (a, b) in out.iter().zip(&whole) {
            assert!((a - b).abs() < 1e-6);
        }
    }
}
