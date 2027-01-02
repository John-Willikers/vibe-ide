//! The last few seconds of the microphone, by absolute sample position:
//! when the wake word is heard (after it was said), the audio from just
//! before it is still here for the transcriber and the voice check.

use std::collections::VecDeque;

use vibe_voice::SAMPLE_RATE;

/// Samples in `secs` seconds at 16 kHz.
pub fn samples(secs: f32) -> usize {
    (secs * SAMPLE_RATE as f32) as usize
}

/// A ring buffer of 16 kHz mono audio.
#[derive(Debug)]
pub struct Ring {
    buf: VecDeque<f32>,
    /// The absolute position of `buf[0]`.
    start: u64,
    cap: usize,
}

impl Ring {
    /// Keeps the last `secs` seconds.
    pub fn new(secs: f32) -> Self {
        let cap = samples(secs).max(1);
        Self {
            buf: VecDeque::with_capacity(cap),
            start: 0,
            cap,
        }
    }

    pub fn push(&mut self, samples: &[f32]) {
        self.buf.extend(samples);
        let over = self.buf.len().saturating_sub(self.cap);
        if over > 0 {
            self.buf.drain(..over);
            self.start += over as u64;
        }
    }

    /// The position after the newest sample (samples heard so far).
    pub fn end(&self) -> u64 {
        self.start + self.buf.len() as u64
    }

    /// The audio from `pos` on (from the oldest kept, if `pos` is older).
    pub fn since(&self, pos: u64) -> Vec<f32> {
        let skip = pos.saturating_sub(self.start) as usize;
        self.buf.iter().skip(skip).copied().collect()
    }

    /// The position `secs` seconds before the end (not before the start).
    pub fn back(&self, secs: f32) -> u64 {
        self.end()
            .saturating_sub(samples(secs) as u64)
            .max(self.start)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_the_newest_by_position() {
        let mut r = Ring::new(0.001); // 16 samples
        r.push(&[1.0; 10]);
        assert_eq!(r.end(), 10);
        r.push(&[2.0; 10]);
        assert_eq!(r.end(), 20);
        let all = r.since(0);
        assert_eq!(all.len(), 16);
        assert_eq!(all[0], 1.0);
        assert_eq!(r.since(15), vec![2.0; 5]);
        assert!(r.since(25).is_empty());
        assert_eq!(r.back(1.0), 4);
    }
}
