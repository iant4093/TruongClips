//! Listens for the spoken wake phrase ("Clip that") and saves a replay when it hears it.
//!
//! The microphone feed hands this module a copy of what it records. A cheap loudness check
//! finds when the player starts and stops talking; only then is the short stretch of speech
//! turned into text by `whisper-cli` with the smallest downloaded model. Silence costs almost
//! nothing, and nothing ever leaves the computer.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};
use truongclips_ai_local::{transcribe_wake_snippet, WakeWordGuard};

use crate::hotkeys::HotkeyAction;

const RATE: usize = 16_000;
/// 30 ms analysis frames.
const FRAME: usize = RATE * 30 / 1000;
/// Speech kept from just before the voice got loud, so the first word isn't cut.
const PRE_ROLL_FRAMES: usize = 12;
/// This much quiet ends an utterance.
const END_SILENCE_FRAMES: usize = 15;
/// The phrase is short, so long talking is cut into pieces this long.
const MAX_UTTERANCE_FRAMES: usize = 4_000 / 30;
/// Shorter bursts (a click, a cough) are ignored; 5 frames (150 ms) still catches crisp "Clip that".
const MIN_SPEECH_FRAMES: usize = 5;
/// Quietest level that can count as speech, tuned for real headset/USB mics.
const MIN_SPEECH_RMS: f32 = 0.0035;
/// At most this many voice checks a minute, so a noisy room or a loud game coming through the
/// mic can't keep the checker running nonstop in the background.
const MAX_CHECKS_PER_MINUTE: usize = 20;

/// A running listener. Dropping it stops the thread.
pub struct WakeListener {
    stop: Arc<AtomicBool>,
    status: Arc<Mutex<String>>,
    pub phrase: String,
    pub model: PathBuf,
}

impl Drop for WakeListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        crate::audio_feed::set_voice_tap(None);
    }
}

impl WakeListener {
    pub fn start(
        phrase: String,
        model: PathBuf,
        work_dir: PathBuf,
        tx: mpsc::Sender<HotkeyAction>,
    ) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(Mutex::new(format!("Listening for \"{phrase}\".")));
        let (sample_tx, sample_rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(256);
        {
            let stop = Arc::clone(&stop);
            let status = Arc::clone(&status);
            let phrase = phrase.clone();
            let model = model.clone();
            std::thread::Builder::new()
                .name("wake-word".into())
                .spawn(move || run(&phrase, &model, &work_dir, &sample_rx, &tx, &stop, &status))?;
        }
        crate::audio_feed::set_voice_tap(Some(sample_tx));
        info!("Listening for the wake phrase \"{phrase}\"");
        Ok(Self {
            stop,
            status,
            phrase,
            model,
        })
    }

    pub fn status_note(&self) -> String {
        self.status
            .lock()
            .map(|s| s.clone())
            .unwrap_or_else(|_| format!("Listening for \"{}\".", self.phrase))
    }
}

fn run(
    phrase: &str,
    model: &std::path::Path,
    work_dir: &std::path::Path,
    rx: &Receiver<Vec<f32>>,
    tx: &mpsc::Sender<HotkeyAction>,
    stop: &AtomicBool,
    status: &Mutex<String>,
) {
    let mut guard = WakeWordGuard::new(phrase, true);
    let started = Instant::now();
    let mut down = Downsampler::default();
    let mut vad = Detector::default();
    let mut mono = Vec::with_capacity(RATE);
    let mut failures = 0u32;
    let mut recent_checks: std::collections::VecDeque<Instant> =
        std::collections::VecDeque::with_capacity(MAX_CHECKS_PER_MINUTE);
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(stereo_48k) => {
                mono.clear();
                down.push(&stereo_48k, &mut mono);
                for utterance in vad.push(&mono) {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    let now = Instant::now();
                    while recent_checks
                        .front()
                        .is_some_and(|t| now.duration_since(*t) >= Duration::from_secs(60))
                    {
                        recent_checks.pop_front();
                    }
                    if recent_checks.len() >= MAX_CHECKS_PER_MINUTE {
                        continue;
                    }
                    recent_checks.push_back(now);
                    match transcribe_wake_snippet(&utterance, model, work_dir, Some(stop)) {
                        Ok(text) => {
                            if failures > 0 {
                                failures = 0;
                                if let Ok(mut s) = status.lock() {
                                    *s = format!("Listening for \"{phrase}\".");
                                }
                            }
                            let now_ms = started.elapsed().as_millis() as i64;
                            if guard.check_utterance(&text, now_ms) {
                                info!("Heard the wake phrase \"{text}\"; saving a replay");
                                let _ = tx.blocking_send(HotkeyAction::SaveReplay);
                            }
                        }
                        Err(e) => {
                            failures = failures.saturating_add(1);
                            warn!("Wake phrase check failed ({failures}): {e}");
                            if let Ok(mut s) = status.lock() {
                                *s = format!("Voice check error: {e}");
                            }
                            let backoff_ms = (500u64 * u64::from(failures.min(10))).min(5_000);
                            std::thread::sleep(Duration::from_millis(backoff_ms));
                        }
                    }
                }
            }
            // No mic audio (muted, or not recording): forget any half-heard speech.
            Err(RecvTimeoutError::Timeout) => vad.reset(),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

/// 48 kHz stereo to 16 kHz mono, averaging each group of three frames.
#[derive(Default)]
struct Downsampler {
    acc: f32,
    n: usize,
}

impl Downsampler {
    fn push(&mut self, stereo: &[f32], out: &mut Vec<f32>) {
        for frame in stereo.chunks_exact(2) {
            self.acc += (frame[0] + frame[1]) * 0.5;
            self.n += 1;
            if self.n == 3 {
                out.push(self.acc / 3.0);
                self.acc = 0.0;
                self.n = 0;
            }
        }
    }
}

/// Finds stretches of speech by loudness against the room's own background level.
struct Detector {
    frame: Vec<f32>,
    history: std::collections::VecDeque<Vec<f32>>,
    utterance: Vec<f32>,
    in_speech: bool,
    speech_frames: usize,
    silent_run: usize,
    loud_run: usize,
    noise_floor: f32,
}

impl Default for Detector {
    fn default() -> Self {
        Self {
            frame: Vec::with_capacity(FRAME),
            history: std::collections::VecDeque::with_capacity(PRE_ROLL_FRAMES + 1),
            utterance: Vec::new(),
            in_speech: false,
            speech_frames: 0,
            silent_run: 0,
            loud_run: 0,
            noise_floor: 0.002,
        }
    }
}

impl Detector {
    fn reset(&mut self) {
        let floor = self.noise_floor;
        *self = Self::default();
        self.noise_floor = floor;
    }

    /// Feeds 16 kHz mono samples; returns any utterances that just ended.
    fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        let mut done = Vec::new();
        for &s in samples {
            self.frame.push(s);
            if self.frame.len() == FRAME {
                let frame = std::mem::replace(&mut self.frame, Vec::with_capacity(FRAME));
                if let Some(u) = self.push_frame(frame) {
                    done.push(u);
                }
            }
        }
        done
    }

    fn push_frame(&mut self, frame: Vec<f32>) -> Option<Vec<f32>> {
        let rms = (frame.iter().map(|s| s * s).sum::<f32>() / frame.len() as f32).sqrt();
        let loud = rms > (self.noise_floor * 2.5).max(MIN_SPEECH_RMS);
        if !self.in_speech {
            if loud {
                self.loud_run += 1;
            } else {
                self.loud_run = 0;
                // Follow the background level slowly while nobody is talking.
                self.noise_floor = (self.noise_floor * 0.95 + rms * 0.05).clamp(0.0005, 0.05);
            }
            self.history.push_back(frame);
            if self.history.len() > PRE_ROLL_FRAMES {
                self.history.pop_front();
            }
            if self.loud_run >= 2 {
                self.in_speech = true;
                self.speech_frames = self.loud_run;
                self.silent_run = 0;
                self.utterance = self.history.drain(..).flatten().collect();
            }
            return None;
        }

        self.utterance.extend_from_slice(&frame);
        if loud {
            self.speech_frames += 1;
            self.silent_run = 0;
        } else {
            self.silent_run += 1;
        }
        let frames = self.utterance.len() / FRAME;
        if self.silent_run >= END_SILENCE_FRAMES || frames >= MAX_UTTERANCE_FRAMES {
            let enough = self.speech_frames >= MIN_SPEECH_FRAMES;
            let utterance = std::mem::take(&mut self.utterance);
            self.in_speech = false;
            self.loud_run = 0;
            self.speech_frames = 0;
            self.silent_run = 0;
            return enough.then_some(utterance);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tone(frames: usize, amp: f32) -> Vec<f32> {
        (0..frames * FRAME)
            .map(|i| amp * (i as f32 * 0.07).sin())
            .collect()
    }

    #[test]
    fn detector_finds_one_spoken_phrase_and_ignores_clicks() {
        let mut d = Detector::default();
        assert!(d.push(&tone(40, 0.001)).is_empty());
        // A click: too short to count.
        assert!(d.push(&tone(3, 0.3)).is_empty());
        assert!(d.push(&tone(30, 0.001)).is_empty());
        // About a second of talking, then quiet.
        assert!(d.push(&tone(33, 0.2)).is_empty());
        let got = d.push(&tone(30, 0.001));
        assert_eq!(got.len(), 1);
        let secs = got[0].len() as f32 / RATE as f32;
        assert!((1.0..2.0).contains(&secs), "utterance was {secs}s");
    }

    #[test]
    fn detector_cuts_long_talking_into_short_pieces() {
        let mut d = Detector::default();
        let got = d.push(&tone(300, 0.2));
        assert_eq!(got.len(), 2);
        assert!(got.iter().all(|u| u.len() <= MAX_UTTERANCE_FRAMES * FRAME));
    }

    #[test]
    fn downsampler_makes_one_mono_sample_per_three_stereo_frames() {
        let mut down = Downsampler::default();
        let mut out = Vec::new();
        down.push(&[1.0, 0.0, 1.0, 0.0, 1.0, 0.0, 0.5], &mut out);
        assert_eq!(out, vec![0.5]);
    }
}
