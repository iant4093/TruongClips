//! Audio DSP safeguards: Built-in Mic Soft Limiter, Silent-Mic detector, and synthesized audio chimes.

use std::f32::consts::PI;

/// Smooth soft-knee limiter that prevents loud mic shouting from clipping past `-1.0 dBFS`.
#[derive(Debug, Clone)]
pub struct MicSoftLimiter {
    threshold: f32,
    ceiling: f32,
}

impl Default for MicSoftLimiter {
    fn default() -> Self {
        Self::new(-3.0, -0.5)
    }
}

impl MicSoftLimiter {
    pub fn new(threshold_db: f32, ceiling_db: f32) -> Self {
        Self {
            threshold: db_to_linear(threshold_db),
            ceiling: db_to_linear(ceiling_db).min(0.99),
        }
    }

    pub fn process_in_place(&self, samples: &mut [f32]) {
        let headroom = (self.ceiling - self.threshold).max(0.01);
        for s in samples.iter_mut() {
            let abs = s.abs();
            if abs > self.threshold {
                let sign = s.signum();
                let excess = (abs - self.threshold) / headroom;
                let shaped = self.threshold + headroom * excess.tanh();
                *s = sign * shaped.min(self.ceiling);
            }
        }
    }
}

/// Detects dead/muted microphones by tracking sustained near-zero RMS across packets.
#[derive(Debug, Clone)]
pub struct SilentMicDetector {
    silence_threshold: f32,
    required_silent_ms: u64,
    accumulated_silent_ms: u64,
}

impl SilentMicDetector {
    pub fn new(required_silent_secs: u64) -> Self {
        Self {
            silence_threshold: 0.0005, // ~-66 dBFS
            required_silent_ms: required_silent_secs * 1000,
            accumulated_silent_ms: 0,
        }
    }

    /// Feeds an audio buffer and returns `true` when the mic has been dead longer than threshold.
    pub fn feed(&mut self, samples: &[f32], duration_ms: u64) -> bool {
        if samples.is_empty() {
            self.accumulated_silent_ms += duration_ms;
            return self.accumulated_silent_ms >= self.required_silent_ms;
        }
        let rms = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
        if rms < self.silence_threshold {
            self.accumulated_silent_ms += duration_ms;
        } else {
            self.accumulated_silent_ms = 0;
        }
        self.accumulated_silent_ms >= self.required_silent_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChimeKind {
    ReplaySaved,
    RecordingStarted,
    RecordingStopped,
    BookmarkDropped,
    Warning,
}

/// Synthesizes a subtle, zero-overlay PCM WAV audio chime in memory.
pub fn synthesize_chime_wav(kind: ChimeKind) -> Vec<u8> {
    let sample_rate = 44_100u32;
    let notes: &[(f32, f32)] = match kind {
        ChimeKind::ReplaySaved => &[(587.33, 0.08), (880.0, 0.14)], // D5 -> A5 crisp confirmation
        ChimeKind::RecordingStarted => &[(523.25, 0.09), (659.25, 0.11)], // C5 -> E5
        ChimeKind::RecordingStopped => &[(659.25, 0.09), (440.0, 0.12)], // E5 -> A4
        ChimeKind::BookmarkDropped => &[(783.99, 0.09)],            // G5 subtle tick
        ChimeKind::Warning => &[(330.0, 0.11), (261.63, 0.15)],     // E4 -> C4
    };

    let mut pcm = Vec::<i16>::new();
    for &(freq, dur_secs) in notes {
        let n = (sample_rate as f32 * dur_secs) as usize;
        for i in 0..n {
            let t = i as f32 / sample_rate as f32;
            let env = (t / 0.01).min(1.0) * ((dur_secs - t) / 0.025).clamp(0.0, 1.0);
            let sample = (2.0 * PI * freq * t).sin() * env * 0.22;
            pcm.push((sample * i16::MAX as f32) as i16);
        }
    }

    encode_pcm16_wav(&pcm, sample_rate, 1)
}

fn encode_pcm16_wav(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36 + data_bytes;
    let byte_rate = sample_rate * u32::from(channels) * 2;
    let block_align = channels * 2;

    let mut out = Vec::with_capacity((44 + data_bytes) as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&riff_size.to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

fn db_to_linear(db: f32) -> f32 {
    10.0f32.powf(db / 20.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn soft_limiter_prevents_hard_clipping() {
        let limiter = MicSoftLimiter::default();
        let mut buf = vec![0.1, -0.2, 1.8, -2.5];
        limiter.process_in_place(&mut buf);
        assert!(buf.iter().all(|s| s.abs() < 1.0));
        assert!((buf[0] - 0.1).abs() < 1e-6);
    }

    #[test]
    fn silent_mic_detector_flags_prolonged_silence() {
        let mut det = SilentMicDetector::new(5);
        let zeros = vec![0.0; 480];
        assert!(!det.feed(&zeros, 3000));
        assert!(det.feed(&zeros, 2500));
        assert!(!det.feed(&[0.2, -0.2, 0.15], 100));
    }

    #[test]
    fn chime_wav_has_valid_riff_header() {
        let wav = synthesize_chime_wav(ChimeKind::ReplaySaved);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert!(wav.len() > 44);
    }
}
