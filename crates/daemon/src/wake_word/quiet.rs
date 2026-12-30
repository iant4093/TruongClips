//! A second chance for speech near the silence threshold. The normal
//! detector always wins. Never change the levels of the recorded mic.
use super::{END_SILENCE_FRAMES, FRAME, MAX_UTTERANCE_FRAMES, MIN_SPEECH_RMS};
use std::collections::VecDeque;

#[derive(Default)]
pub(super) struct QuietSpeech {
    samples: Vec<f32>,
    above: usize,
    below: usize,
}

impl QuietSpeech {
    pub fn active(&self) -> bool {
        !self.samples.is_empty()
    }

    pub fn reset(&mut self) {
        self.samples.clear();
        self.above = 0;
        self.below = 0;
    }

    pub fn push(
        &mut self,
        frame: &[f32],
        level: f32,
        floor: f32,
        history: &VecDeque<f32>,
    ) -> Option<Vec<f32>> {
        // Don't lower the required signal-to-noise ratio in a noisy room.
        let threshold = (floor * 2.4).max(0.00145);
        if threshold >= MIN_SPEECH_RMS {
            self.reset();
            return None;
        }
        if !self.active() {
            if level <= threshold {
                self.above = 0;
                return None;
            }
            self.above += 1;
            if self.above == 2 {
                self.samples.extend(history.iter().copied());
            }
            return None;
        }
        self.samples.extend_from_slice(frame);
        if level > (floor * 1.5).max(0.001) {
            self.above += 1;
            self.below = 0;
        } else {
            self.below += 1;
        }
        if self.below >= END_SILENCE_FRAMES {
            if self.above >= 4 && voiced(&self.samples) {
                let mut speech = std::mem::take(&mut self.samples);
                // Only this quiet copy gets extra gain before Whisper's
                // bounded normalization. No effect on the mix or mic track.
                for v in &mut speech {
                    *v *= 3.;
                }
                self.reset();
                return Some(speech);
            }
            self.reset();
        } else if self.samples.len() >= FRAME * MAX_UTTERANCE_FRAMES {
            // Persistent rumble should never start a transcription worker.
            self.reset();
        }
        None
    }
}

/// Require several periodic frames with changing energy. Cheap envelope
/// tests exclude silence. Use the variation across all voiced frames:
/// the attack and release of a constant hum can span two partial frames.
pub(super) fn voiced(samples: &[f32]) -> bool {
    let mut voiced = 0;
    let mut sum = 0.;
    let mut squared = 0.;
    for frame in samples.chunks_exact(FRAME) {
        let mean = frame.iter().sum::<f32>() / FRAME as f32;
        let centered: [f32; FRAME / 2] = std::array::from_fn(|i| frame[2 * i] - mean);
        let energy = centered.iter().map(|v| v * v).sum::<f32>();
        if energy < centered.len() as f32 * 0.0014f32.powi(2) {
            continue;
        }
        // Search for periodicity from about 73 to 400 Hz. Use the full
        // frame energy to avoid rewarding a single impulse at a long lag.
        let periodic = (20..110).any(|lag| {
            let corr = centered[lag..]
                .iter()
                .zip(&centered)
                .map(|(a, b)| a * b)
                .sum::<f32>();
            corr > 0.44 * energy
        });
        if periodic {
            voiced += 1;
            sum += energy;
            squared += energy * energy;
        }
    }
    // At least 20% relative standard deviation in voiced frame energies.
    voiced >= 3 && squared * voiced as f32 > 1.04 * sum * sum
}

/// A fan can start after a long quiet period, keeping the usual 6 s noise
/// floor too low. Look for a return to the same steady unvoiced sound
/// heard *before* a clear voice. Don't change gain or discard syllables.
pub(super) fn returned_to_room(samples: &[f32]) -> Option<f32> {
    const TAIL: usize = 15;
    if samples.len() < 50 * FRAME {
        return None;
    }
    let energy = |chunk: &[f32]| chunk.iter().map(|x| x * x).sum::<f32>() / FRAME as f32;
    let (prefix, tail) = samples.split_at(samples.len() - TAIL * FRAME);
    let mut low = f32::MAX;
    let mut high = 0.0_f32;
    for e in tail.chunks_exact(FRAME).map(energy) {
        low = low.min(e);
        high = high.max(e);
        if low < 0.0026_f32.powi(2) || high > low * 2.5 {
            return None;
        }
    }
    let before = prefix
        .chunks_exact(FRAME)
        .map(energy)
        .take_while(|&e| e < high * 25.)
        .filter(|&e| e >= low * 0.75 && e <= high * 1.25)
        .take(8)
        .count();
    if before < 8
        || !prefix.chunks_exact(FRAME).any(|c| energy(c) >= 25. * high)
        || voiced(tail)
        || !voiced(prefix)
    {
        return None;
    }
    Some(low.sqrt())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fan_before_and_after_speech_does_not_extend_the_request() {
        let mut seed = 17u32;
        let mut fan = || {
            (0..FRAME * 20)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed as i32 as f32 / i32::MAX as f32) * 0.009
                })
                .collect::<Vec<_>>()
        };
        let mut sample = fan();
        sample.extend(
            (0..FRAME * 20)
                .map(|i| (i as f32 * 0.07).sin() * if i < FRAME * 12 { 0.09 } else { 0.04 }),
        );
        sample.extend(fan());
        assert!(returned_to_room(&sample).is_some());
        sample[40 * FRAME..].fill(0.);
        assert!(returned_to_room(&sample).is_none());
        assert!(returned_to_room(&sample[..FRAME]).is_none());
        for (i, x) in sample[40 * FRAME..].iter_mut().enumerate() {
            *x = (i as f32 * 0.07).sin() * if i < 12 * FRAME { 0.006 } else { 0.008 };
        }
        assert!(returned_to_room(&sample).is_none());
    }

    #[test]
    fn ignores_constant_pitch_clicks_and_unvoiced_noise() {
        let mut seed = 3u32;
        let noise: Vec<_> = (0..FRAME * 15)
            .map(|_| {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                (seed as i32 as f32 / i32::MAX as f32) * 0.004
            })
            .collect();
        assert!(!voiced(&noise));
        let mut hum = (0..FRAME * 10)
            .map(|i| (i as f32 * 0.07).sin() * 0.003)
            .collect::<Vec<_>>();
        assert!(!voiced(&hum));
        let mut burst = vec![0.; FRAME / 2];
        for _ in 0..3 {
            burst.extend_from_slice(&hum);
        }
        burst.resize(FRAME * 31, 0.);
        assert!(!voiced(&burst));
        for sample in &mut hum[FRAME * 6..] {
            *sample *= 1.55;
        }
        assert!(voiced(&hum));
        let mut clicks = vec![0.; FRAME * 20];
        for i in (0..clicks.len()).step_by(FRAME * 2) {
            clicks[i] = 0.15;
        }
        assert!(!voiced(&clicks));
    }
}
