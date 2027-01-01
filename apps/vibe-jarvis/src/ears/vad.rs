//! Voice activity: is someone talking? An energy detector over 20 ms
//! frames against a tracked noise floor. Good enough to end an
//! utterance after about a second of silence, open a follow-up, and
//! gather enrollment speech; the words are the transcriber's business.
//! (#211 waits for a gap in the user's talk with it.)

/// 20 ms at 16 kHz.
pub const FRAME: usize = 320;

/// Quietest speech counted (RMS), whatever the floor.
const MIN_RMS: f32 = 0.008;
/// Speech is this many times the noise floor.
const OVER_FLOOR: f32 = 4.0;

#[derive(Debug, Clone)]
pub struct Vad {
    floor: f32,
    partial: Vec<f32>,
}

impl Default for Vad {
    fn default() -> Self {
        Self {
            floor: 0.002,
            partial: Vec::with_capacity(FRAME),
        }
    }
}

impl Vad {
    /// Samples waiting for the rest of their frame.
    pub fn pending(&self) -> usize {
        self.partial.len()
    }

    /// Feed audio; `on_frame(voiced)` for each whole 20 ms frame.
    pub fn feed(&mut self, samples: &[f32], mut on_frame: impl FnMut(bool)) {
        for &s in samples {
            self.partial.push(s);
            if self.partial.len() == FRAME {
                let rms = (self.partial.iter().map(|v| v * v).sum::<f32>() / FRAME as f32).sqrt();
                self.partial.clear();
                let voiced = rms > MIN_RMS.max(self.floor * OVER_FLOOR);
                // The floor falls fast and rises slowly (speech doesn't
                // drag it up; a noisier room does, over seconds).
                if rms < self.floor {
                    self.floor = self.floor * 0.7 + rms * 0.3;
                } else if !voiced {
                    self.floor += (rms - self.floor) * 0.02;
                } else {
                    self.floor += (rms - self.floor) * 0.0005;
                }
                self.floor = self.floor.max(1e-5);
                on_frame(voiced);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frames(vad: &mut Vad, s: &[f32]) -> Vec<bool> {
        let mut out = Vec::new();
        vad.feed(s, |v| out.push(v));
        out
    }

    #[test]
    fn speech_stands_out_of_the_noise() {
        let mut vad = Vad::default();
        let noise: Vec<f32> = (0..FRAME * 20)
            .map(|i| ((i * 7919 % 200) as f32 / 200.0 - 0.5) * 0.004)
            .collect();
        assert!(frames(&mut vad, &noise).iter().all(|v| !v));
        let speech: Vec<f32> = (0..FRAME * 5)
            .map(|i| (i as f32 * 0.05).sin() * 0.2)
            .collect();
        assert!(frames(&mut vad, &speech).iter().all(|v| *v));
        assert!(frames(&mut vad, &noise).iter().all(|v| !v));
        // Partial frames wait for the rest.
        assert!(frames(&mut vad, &speech[..100]).is_empty());
        assert_eq!(frames(&mut vad, &speech[..FRAME]).len(), 1);
    }
}
