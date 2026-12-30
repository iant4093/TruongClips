//! Audio DSP safeguards: Built-in Mic Soft Limiter, Silent-Mic AC-RMS detector, and synthesized audio chimes.

use std::f32::consts::PI;

/// Smooth soft-knee limiter that prevents loud mic shouting from clipping past ceiling dBFS.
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
        let safe_ceiling_db = if ceiling_db.is_finite() {
            ceiling_db
        } else {
            -0.5
        };
        let safe_threshold_db = if threshold_db.is_finite() {
            threshold_db
        } else {
            -3.0
        };
        let ceiling = db_to_linear(safe_ceiling_db).clamp(0.02, 0.99);
        let threshold = db_to_linear(safe_threshold_db).clamp(0.0, ceiling - 0.01);
        Self { threshold, ceiling }
    }

    pub fn process_in_place(&self, samples: &mut [f32]) {
        let headroom = (self.ceiling - self.threshold).max(0.01);
        for s in samples.iter_mut() {
            if !s.is_finite() {
                *s = 0.0;
                continue;
            }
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

/// Detects dead/muted microphones by tracking sustained near-zero AC-RMS (DC-offset immune).
#[derive(Debug, Clone)]
pub struct SilentMicDetector {
    silence_threshold: f32,
    required_silent_ms: u64,
    accumulated_silent_ms: u64,
}

impl SilentMicDetector {
    pub fn new(required_silent_secs: u64) -> Self {
        Self {
            silence_threshold: 0.0005,
            required_silent_ms: required_silent_secs.max(1).saturating_mul(1000),
            accumulated_silent_ms: 0,
        }
    }

    pub fn feed(&mut self, samples: &[f32], duration_ms: u64) -> bool {
        if samples.is_empty() {
            self.accumulated_silent_ms = self.accumulated_silent_ms.saturating_add(duration_ms);
            return self.accumulated_silent_ms >= self.required_silent_ms;
        }
        let mut sum = 0.0f64;
        let mut count = 0usize;
        for &s in samples {
            if s.is_finite() {
                sum += f64::from(s);
                count += 1;
            }
        }
        if count == 0 {
            self.accumulated_silent_ms = self.accumulated_silent_ms.saturating_add(duration_ms);
            return self.accumulated_silent_ms >= self.required_silent_ms;
        }
        let mean = sum / count as f64;
        let var = samples
            .iter()
            .filter(|s| s.is_finite())
            .map(|&s| {
                let d = f64::from(s) - mean;
                d * d
            })
            .sum::<f64>()
            / count as f64;
        let ac_rms = var.sqrt() as f32;

        if ac_rms < self.silence_threshold {
            self.accumulated_silent_ms = self.accumulated_silent_ms.saturating_add(duration_ms);
        } else {
            self.accumulated_silent_ms = 0;
        }
        self.accumulated_silent_ms >= self.required_silent_ms
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChimeKind {
    ReplayAccepted,
    RecordingStarted,
    RecordingStopped,
    BookmarkDropped,
    ReplayEnabled,
    ReplayDisabled,
    MicMuted,
    MicUnmuted,
    Warning,
}

/// Synthesizes a soft, warm, studio-friendly PCM WAV chime in memory with overlapping harmonic
/// notes, gentle raised-cosine attack, natural exponential decay, and zero-padded tails so
/// playback never pops or startles over headphones.
pub fn synthesize_chime_wav(kind: ChimeKind) -> Vec<u8> {
    chime_wav(kind, 0.160)
}

/// A playing game usually keeps the output device awake. Keep enough
/// lead for the system loopback gate to finish its 15 ms fade before the
/// first transient. Preserve the full wake-up carrier after silence.
pub fn action_chime(kind: ChimeKind, output_active: bool) -> Vec<u8> {
    if output_active && kind == ChimeKind::ReplayAccepted {
        chime_wav(kind, 0.030)
    } else {
        synthesize_chime_wav(kind)
    }
}

fn chime_wav(kind: ChimeKind, lead_secs: f32) -> Vec<u8> {
    let sample_rate = 44_100u32;

    // Each note is `(start_secs, freq_hz, dur_secs, decay_rate, harmonic_warmth, gain)`.
    // Peak output is kept around -21 dBFS (~0.09) so chimes stay subtle and friendly.
    let notes: &[(f32, f32, f32, f32, f32, f32)] = match kind {
        // Warm, pleasant ascending fifth glassy bell (C5 -> G5)
        ChimeKind::ReplayAccepted => &[
            (0.00, 523.25, 0.22, 11.0, 0.14, 0.080),
            (0.075, 783.99, 0.30, 8.5, 0.12, 0.090),
        ],
        // Crisp, friendly rising triad pluck (E5 -> G#5 -> B5)
        ChimeKind::RecordingStarted => &[
            (0.00, 659.25, 0.14, 15.0, 0.16, 0.075),
            (0.065, 830.61, 0.15, 14.0, 0.14, 0.080),
            (0.130, 987.77, 0.22, 10.0, 0.10, 0.085),
        ],
        // Calm, soft descending settle (G5 -> E5 -> C5)
        ChimeKind::RecordingStopped => &[
            (0.00, 783.99, 0.14, 14.0, 0.12, 0.075),
            (0.070, 659.25, 0.15, 13.0, 0.12, 0.075),
            (0.145, 523.25, 0.24, 9.0, 0.14, 0.080),
        ],
        // Delicate crystal tick-ping (A5 + soft octave shimmer)
        ChimeKind::BookmarkDropped => &[
            (0.00, 880.00, 0.18, 16.0, 0.10, 0.080),
            (0.015, 1318.51, 0.14, 20.0, 0.04, 0.035),
        ],
        // Subtle rising power-on swell (D5 -> A5)
        ChimeKind::ReplayEnabled => &[
            (0.00, 587.33, 0.16, 13.0, 0.14, 0.070),
            (0.070, 880.00, 0.22, 10.0, 0.10, 0.075),
        ],
        // Subtle falling power-off pulse (A4 -> D4)
        ChimeKind::ReplayDisabled => &[
            (0.00, 440.00, 0.15, 14.0, 0.12, 0.070),
            (0.075, 293.66, 0.22, 10.5, 0.10, 0.070),
        ],
        // Soft muted wooden low double-tap (G4 -> D4)
        ChimeKind::MicMuted => &[
            (0.00, 392.00, 0.10, 22.0, 0.08, 0.075),
            (0.065, 293.66, 0.14, 18.0, 0.06, 0.070),
        ],
        // Light, airy unmute chirp (D5 -> G5)
        ChimeKind::MicUnmuted => &[
            (0.00, 587.33, 0.11, 20.0, 0.12, 0.070),
            (0.060, 783.99, 0.17, 14.0, 0.10, 0.080),
        ],
        // Mellow, non-jarring low-mid marimba double-tone (E4 -> C4)
        ChimeKind::Warning => &[
            (0.00, 329.63, 0.18, 12.0, 0.10, 0.080),
            (0.110, 261.63, 0.24, 9.5, 0.08, 0.080),
        ],
    };

    let tail_secs = 0.040f32;
    let total_secs = notes
        .iter()
        .map(|&(start, _, dur, _, _, _)| start + dur)
        .fold(0.0f32, f32::max)
        + lead_secs
        + tail_secs;
    let total_samples = (sample_rate as f32 * total_secs).ceil() as usize;
    let mut mix = vec![0.0f32; total_samples];

    // Ultra-quiet (-74 dBFS, ~6 LSB) smoothly tapered 220 Hz wake-up carrier during the lead-in so
    // hardware DACs that stay muted on pure digital zeros unmute before Note 1's first transient.
    let lead_samples = ((lead_secs * sample_rate as f32) as usize).min(mix.len());
    let fade_samples = ((0.015f32 * sample_rate as f32) as usize).max(1);
    for (i, slot) in mix.iter_mut().take(lead_samples).enumerate() {
        let fade_in = if i < fade_samples {
            0.5 - 0.5 * (PI * i as f32 / fade_samples as f32).cos()
        } else {
            1.0
        };
        let rem = lead_samples.saturating_sub(i);
        let fade_out = if rem < fade_samples {
            0.5 - 0.5 * (PI * rem as f32 / fade_samples as f32).cos()
        } else {
            1.0
        };
        let t = i as f32 / sample_rate as f32;
        *slot = (2.0 * PI * 220.0 * t).sin() * 0.0002 * fade_in * fade_out;
    }

    for &(start, freq, dur, decay, warmth, gain) in notes {
        let start_idx = ((lead_secs + start) * sample_rate as f32) as usize;
        let len = (dur * sample_rate as f32) as usize;
        let attack_secs = 0.007f32;
        let release_secs = 0.028f32;
        for i in 0..len {
            let idx = start_idx + i;
            if idx >= mix.len() {
                break;
            }
            let t = i as f32 / sample_rate as f32;
            // Smooth raised-cosine attack prevents click transients.
            let atk = if t < attack_secs {
                0.5 - 0.5 * (PI * t / attack_secs).cos()
            } else {
                1.0
            };
            let rel = if dur - t < release_secs {
                let r = ((dur - t) / release_secs).clamp(0.0, 1.0);
                0.5 - 0.5 * (PI * r).cos()
            } else {
                1.0
            };
            let env = atk * rel * (-t * decay).exp();
            // Fundamental + soft warm 2nd harmonic that decays faster like a real acoustic bell.
            let fundamental = (2.0 * PI * freq * t).sin();
            let overtone = (2.0 * PI * (freq * 2.0) * t).sin() * (-t * decay * 1.8).exp();
            let sample = (fundamental + warmth * overtone) * env * gain;
            mix[idx] += sample;
        }
    }

    let pcm: Vec<i16> = mix
        .into_iter()
        .map(|s| (s.clamp(-0.95, 0.95) * i16::MAX as f32) as i16)
        .collect();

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
    out.extend_from_slice(&1u16.to_le_bytes());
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
    fn soft_limiter_prevents_hard_clipping_and_sanitizes_nan() {
        let limiter = MicSoftLimiter::default();
        let mut buf = vec![0.1, -0.2, 1.8, -2.5, f32::NAN];
        limiter.process_in_place(&mut buf);
        assert!(buf.iter().all(|s| s.is_finite() && s.abs() < 1.0));
        assert!((buf[0] - 0.1).abs() < 1e-6);
    }

    #[test]
    fn silent_mic_detector_flags_prolonged_silence_and_dc_offset() {
        let mut det = SilentMicDetector::new(5);
        let dc_bias = vec![0.01; 480];
        assert!(!det.feed(&dc_bias, 3000));
        assert!(det.feed(&dc_bias, 2500));
        assert!(!det.feed(&[0.2, -0.2, 0.15], 100));
    }

    #[test]
    fn only_a_replay_over_active_output_shortens_the_wake_carrier() {
        fn onset(wav: &[u8]) -> usize {
            wav[44..]
                .chunks_exact(2)
                .position(|p| i16::from_le_bytes([p[0], p[1]]).unsigned_abs() > 65)
                .unwrap()
        }
        let idle = action_chime(ChimeKind::ReplayAccepted, false);
        let live = action_chime(ChimeKind::ReplayAccepted, true);
        let (a, b) = (onset(&idle), onset(&live));
        assert!((7000..7200).contains(&a));
        assert!((1323..1450).contains(&b));
        // Same first note, including level and attack.
        assert_eq!(
            &idle[44 + a * 2..44 + a * 2 + 6000],
            &live[44 + b * 2..44 + b * 2 + 6000]
        );
        assert_eq!(
            action_chime(ChimeKind::Warning, true),
            synthesize_chime_wav(ChimeKind::Warning)
        );
    }

    #[test]
    fn chime_wav_has_valid_riff_header() {
        let all = [
            ChimeKind::ReplayAccepted,
            ChimeKind::RecordingStarted,
            ChimeKind::RecordingStopped,
            ChimeKind::BookmarkDropped,
            ChimeKind::ReplayEnabled,
            ChimeKind::ReplayDisabled,
            ChimeKind::MicMuted,
            ChimeKind::MicUnmuted,
            ChimeKind::Warning,
        ];
        let mut rendered = Vec::with_capacity(all.len());
        for kind in all {
            let wav = synthesize_chime_wav(kind);
            assert_eq!(&wav[0..4], b"RIFF");
            assert_eq!(&wav[8..12], b"WAVE");
            assert!(wav.len() > 44);
            // Verify 160 ms DAC wake-up lead is present and inaudible (< 32 LSB) while carrying a
            // non-zero wake carrier before Note 1 starts.
            let lead_pcm: Vec<u16> = wav[44..44 + (44_100 * 15 / 100) * 2]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
                .collect();
            let lead_max = lead_pcm.iter().copied().max().unwrap_or(0);
            assert!(
                (1..32).contains(&lead_max),
                "{kind:?} wake-up lead amplitude unexpected: {lead_max}"
            );
            // Verify gentle, non-jarring peak amplitude (<= 0.25 full scale).
            let max_sample = wav[44..]
                .chunks_exact(2)
                .map(|c| i16::from_le_bytes([c[0], c[1]]).unsigned_abs())
                .max()
                .unwrap_or(0);
            assert!(
                max_sample > 500 && max_sample < (i16::MAX as u16) / 4,
                "{kind:?} peak sample out of gentle range: {max_sample}"
            );
            rendered.push(wav);
        }
        // Every action chime must be distinct.
        for i in 0..rendered.len() {
            for j in (i + 1)..rendered.len() {
                assert_ne!(rendered[i], rendered[j], "chimes {i} and {j} must differ");
            }
        }
    }
}
