//! A finished recording: mono 16 kHz PCM, plus WAV encoding.

use std::path::Path;
use std::time::Duration;

use crate::dsp;

/// The sample rate every [`Recording`] uses (what speech models expect).
pub const SAMPLE_RATE: u32 = 16_000;

/// Mono 16 kHz audio, as `f32` samples nominally in `-1.0..=1.0`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Recording {
    samples: Vec<f32>,
}

impl Recording {
    /// Wraps mono samples that are already at [`SAMPLE_RATE`].
    pub fn from_samples(samples: Vec<f32>) -> Self {
        Self { samples }
    }

    /// The `f32` samples (mono, [`SAMPLE_RATE`] Hz).
    pub fn samples(&self) -> &[f32] {
        &self.samples
    }

    /// Consumes the recording, returning its samples.
    pub fn into_samples(self) -> Vec<f32> {
        self.samples
    }

    /// The samples as 16-bit PCM.
    pub fn to_i16(&self) -> Vec<i16> {
        dsp::to_i16(&self.samples)
    }

    /// Always [`SAMPLE_RATE`].
    pub fn sample_rate(&self) -> u32 {
        SAMPLE_RATE
    }

    /// Length of the audio.
    pub fn duration(&self) -> Duration {
        Duration::from_secs_f64(self.samples.len() as f64 / f64::from(SAMPLE_RATE))
    }

    /// True when there are no samples.
    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Overall RMS level, `0.0..=1.0`.
    pub fn rms(&self) -> f32 {
        dsp::rms(&self.samples)
    }

    /// Largest absolute sample. Exactly `0.0` on macOS usually means the
    /// app was denied microphone access (the OS feeds silence, not an error).
    pub fn peak(&self) -> f32 {
        self.samples.iter().fold(0.0f32, |m, s| m.max(s.abs()))
    }

    /// A complete WAV file: RIFF, 16-bit PCM, mono, 16 kHz.
    pub fn to_wav_bytes(&self) -> Vec<u8> {
        encode_wav_i16(&self.to_i16(), SAMPLE_RATE, 1)
    }

    /// Writes [`to_wav_bytes`](Self::to_wav_bytes) to `path`.
    pub fn write_wav(&self, path: impl AsRef<Path>) -> std::io::Result<()> {
        std::fs::write(path, self.to_wav_bytes())
    }
}

/// Encodes interleaved 16-bit PCM as a canonical 44-byte-header WAV file.
pub fn encode_wav_i16(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let bits: u16 = 16;
    let block_align = channels * bits / 8;
    let byte_rate = sample_rate * u32::from(block_align);
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_bytes() {
        let rec = Recording::from_samples(vec![0.0, 1.0, -1.0]);
        let wav = rec.to_wav_bytes();
        assert_eq!(wav.len(), 44 + 6);
        let expected_header: [u8; 44] = [
            b'R', b'I', b'F', b'F', 42, 0, 0, 0, // 36 + 6
            b'W', b'A', b'V', b'E', b'f', b'm', b't', b' ', //
            16, 0, 0, 0, // fmt size
            1, 0, // PCM
            1, 0, // mono
            0x80, 0x3E, 0, 0, // 16000
            0x00, 0x7D, 0, 0, // byte rate 32000
            2, 0, // block align
            16, 0, // bits
            b'd', b'a', b't', b'a', 6, 0, 0, 0,
        ];
        assert_eq!(&wav[..44], &expected_header);
        assert_eq!(&wav[44..], &[0, 0, 0xFF, 0x7F, 0x01, 0x80]);
    }

    #[test]
    fn empty_wav_is_just_a_header() {
        let wav = Recording::default().to_wav_bytes();
        assert_eq!(wav.len(), 44);
        assert_eq!(&wav[4..8], &36u32.to_le_bytes());
        assert_eq!(&wav[40..44], &0u32.to_le_bytes());
    }

    #[test]
    fn duration_and_levels() {
        let rec = Recording::from_samples(vec![0.5; 8000]);
        assert_eq!(rec.duration(), Duration::from_millis(500));
        assert!((rec.rms() - 0.5).abs() < 1e-6);
        assert_eq!(rec.peak(), 0.5);
        assert!(!rec.is_empty());
    }
}
