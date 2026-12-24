//! Listens for the spoken wake phrase ("Clip that") and saves a replay when it hears it.
//!
//! The microphone feed hands this module a copy of what it records. One lightweight thread runs
//! continuous percentile-based voice activity detection (never blocking or dropping audio even
//! while Whisper runs), and hands completed speech utterances to a background Whisper worker
//! thread. Silence and steady room/fan noise cost almost nothing, and nothing leaves the computer.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};
use truongclips_ai_local::{transcribe_wake_snippet, WakeWordGuard};

use crate::hotkeys::HotkeyAction;

const RATE: usize = 16_000;
/// 30 ms analysis frames.
const FRAME: usize = RATE * 30 / 1000;
/// Speech kept from just before the voice got loud, so the first word isn't cut.
const PRE_ROLL_FRAMES: usize = 12;
/// This much quiet ends an utterance (~300 ms — fast enough for responsive chimes while keeping
/// multi-word phrases like "Clip that" intact).
const END_SILENCE_FRAMES: usize = 10;
/// The phrase is short, so long talking is cut into ~3.6 s pieces with overlap.
const MAX_UTTERANCE_FRAMES: usize = 3_600 / 30;
/// Overlap kept into the next window when long speech hits `MAX_UTTERANCE_FRAMES` (~600 ms),
/// so a wake phrase spoken across a split boundary is never cut in half.
const SPLIT_OVERLAP_FRAMES: usize = 20;
/// Shorter bursts (a click, a cough) are ignored; 5 frames (150 ms) still catches crisp "Clip that".
const MIN_SPEECH_FRAMES: usize = 5;
/// Quietest level that can count as speech, tuned for real headset/USB mics.
const MIN_SPEECH_RMS: f32 = 0.004;
/// Rolling window (6.0 s) of frame RMS values used to track the room's true ambient noise floor.
const NOISE_WINDOW_FRAMES: usize = 200;
/// Cap the adaptive ambient floor at -29 dB so sustained loud speech can never blind the detector,
/// while steady PC fans, AC, and background music (-60 dB .. -30 dB) are still cleanly rejected.
const MAX_NOISE_FLOOR_RMS: f32 = 0.035;
/// Minimum frames before trusting the adaptive noise floor (~300 ms).
const NOISE_WARMUP_FRAMES: usize = 10;
/// At most this many voice checks a minute, so nonstop talking or loud game audio can't saturate CPU.
const MAX_CHECKS_PER_MINUTE: usize = 30;
/// Keep only the newest few pending utterances so Whisper never falls seconds behind live speech.
const MAX_QUEUED_UTTERANCES: usize = 3;

struct QueuedUtterance {
    samples: Vec<f32>,
    phrase_ended_at: Instant,
}

struct UtteranceQueue {
    items: Mutex<VecDeque<QueuedUtterance>>,
    ready: Condvar,
}

impl UtteranceQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::with_capacity(MAX_QUEUED_UTTERANCES)),
            ready: Condvar::new(),
        }
    }

    fn push_latest(&self, utterance: QueuedUtterance) {
        if let Ok(mut q) = self.items.lock() {
            while q.len() >= MAX_QUEUED_UTTERANCES {
                q.pop_front();
            }
            q.push_back(utterance);
            self.ready.notify_one();
        }
    }

    fn pop_wait(&self, stop: &AtomicBool) -> Option<QueuedUtterance> {
        let mut q = self.items.lock().ok()?;
        loop {
            if stop.load(Ordering::Relaxed) {
                return None;
            }
            if let Some(u) = q.pop_front() {
                return Some(u);
            }
            match self.ready.wait_timeout(q, Duration::from_millis(250)) {
                Ok((guard, _)) => q = guard,
                Err(_) => return None,
            }
        }
    }

    fn wake_all(&self) {
        self.ready.notify_all();
    }
}

/// A running listener. Dropping it stops both the VAD and Whisper worker threads.
pub struct WakeListener {
    stop: Arc<AtomicBool>,
    queue: Arc<UtteranceQueue>,
    status: Arc<Mutex<String>>,
    pub phrase: String,
    pub model: PathBuf,
}

impl Drop for WakeListener {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        self.queue.wake_all();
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
        let queue = Arc::new(UtteranceQueue::new());
        let status = Arc::new(Mutex::new(format!("Listening for \"{phrase}\".")));
        let (sample_tx, sample_rx) = std::sync::mpsc::sync_channel::<Vec<f32>>(256);

        {
            let stop = Arc::clone(&stop);
            let queue = Arc::clone(&queue);
            std::thread::Builder::new()
                .name("wake-vad".into())
                .spawn(move || run_vad(&sample_rx, &queue, &stop))?;
        }
        {
            let stop = Arc::clone(&stop);
            let queue = Arc::clone(&queue);
            let status = Arc::clone(&status);
            let phrase = phrase.clone();
            let model = model.clone();
            std::thread::Builder::new()
                .name("wake-whisper".into())
                .spawn(move || {
                    run_whisper(&phrase, &model, &work_dir, &queue, &tx, &stop, &status)
                })?;
        }

        crate::audio_feed::set_voice_tap(Some(sample_tx));
        info!("Listening for the wake phrase \"{phrase}\"");
        Ok(Self {
            stop,
            queue,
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

fn run_vad(rx: &Receiver<Vec<f32>>, queue: &UtteranceQueue, stop: &AtomicBool) {
    let mut down = Downsampler::default();
    let mut vad = Detector::default();
    let mut mono = Vec::with_capacity(RATE);
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(stereo_48k) => {
                mono.clear();
                down.push(&stereo_48k, &mut mono);
                for (samples, trailing_silence_frames) in vad.push_with_tail(&mono) {
                    if stop.load(Ordering::Relaxed) {
                        return;
                    }
                    // Keep ~280 ms of natural vocal decay after the final detected speech frame so
                    // soft trailing consonants ("Clip that") are never chopped off.
                    let silence_ms = (trailing_silence_frames as u64).saturating_mul(30);
                    let back_ms = silence_ms.saturating_sub(280);
                    let phrase_ended_at = Instant::now()
                        .checked_sub(Duration::from_millis(back_ms))
                        .unwrap_or_else(Instant::now);
                    queue.push_latest(QueuedUtterance {
                        samples,
                        phrase_ended_at,
                    });
                }
            }
            // No mic audio (muted, or not recording): forget any half-heard speech.
            Err(RecvTimeoutError::Timeout) => vad.reset(),
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn run_whisper(
    phrase: &str,
    model: &std::path::Path,
    work_dir: &std::path::Path,
    queue: &UtteranceQueue,
    tx: &mpsc::Sender<HotkeyAction>,
    stop: &AtomicBool,
    status: &Mutex<String>,
) {
    let mut guard = WakeWordGuard::new(phrase, true);
    let started = Instant::now();
    let mut failures = 0u32;
    let mut recent_checks: VecDeque<Instant> = VecDeque::with_capacity(MAX_CHECKS_PER_MINUTE);

    while let Some(utterance) = queue.pop_wait(stop) {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        // Speech captured during the refractory period cannot trigger another
        // replay. Keep listening throughout, but avoid starting a model for it.
        if guard.cooling_down(started.elapsed().as_millis() as i64) {
            continue;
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

        match transcribe_wake_snippet(
            &utterance.samples,
            model,
            work_dir,
            Some(phrase),
            Some(stop),
        ) {
            Ok(text) => {
                if failures > 0 {
                    failures = 0;
                    if let Ok(mut s) = status.lock() {
                        *s = format!("Listening for \"{phrase}\".");
                    }
                }
                if !text.is_empty() {
                    debug!("Wake listener heard: \"{text}\"");
                }
                let now_ms = started.elapsed().as_millis() as i64;
                if guard.check_utterance(&text, now_ms) {
                    info!("Heard the wake phrase \"{text}\"; saving a voice replay");
                    let _ = tx.blocking_send(HotkeyAction::VoiceSaveReplay {
                        phrase_ended_at: utterance.phrase_ended_at,
                    });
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

/// Finds stretches of speech by loudness against a continuous 20th-percentile ambient room noise
/// estimate (minimum-statistics VAD), with DC-offset removal and hysteresis.
///
/// Unlike a simple idle-only smoother, tracking the 20th percentile across the last 3 seconds
/// adapts automatically to steady room noise (PC fans, AC, quiet background music at -45..-30 dB)
/// without ever getting stuck permanently in `in_speech`.
struct Detector {
    frame: Vec<f32>,
    history: VecDeque<f32>,
    rms_window: VecDeque<f32>,
    rms_scratch: Vec<f32>,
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
            history: VecDeque::with_capacity((SPLIT_OVERLAP_FRAMES + 1) * FRAME),
            rms_window: VecDeque::with_capacity(NOISE_WINDOW_FRAMES + 1),
            rms_scratch: Vec::with_capacity(NOISE_WINDOW_FRAMES),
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
        // A muted microphone may time out repeatedly. Keep scratch storage.
        self.frame.clear();
        self.history.clear();
        self.rms_window.clear();
        self.utterance.clear();
        self.in_speech = false;
        self.speech_frames = 0;
        self.silent_run = 0;
        self.loud_run = 0;
    }

    /// Feeds 16 kHz mono samples; returns any utterances that just ended along with how many
    /// trailing 30 ms silence frames elapsed after the last speech frame.
    fn push_with_tail(&mut self, samples: &[f32]) -> Vec<(Vec<f32>, usize)> {
        let mut done = Vec::new();
        for &s in samples {
            self.frame.push(s);
            if self.frame.len() == FRAME {
                let mut frame = std::mem::take(&mut self.frame);
                if let Some(u) = self.push_frame(&frame) {
                    done.push(u);
                }
                frame.clear();
                self.frame = frame;
            }
        }
        done
    }

    #[cfg(test)]
    fn push(&mut self, samples: &[f32]) -> Vec<Vec<f32>> {
        self.push_with_tail(samples)
            .into_iter()
            .map(|(u, _)| u)
            .collect()
    }

    fn update_noise_floor(&mut self, rms: f32) {
        self.rms_window.push_back(rms);
        if self.rms_window.len() > NOISE_WINDOW_FRAMES {
            self.rms_window.pop_front();
        }
        if self.rms_window.len() < NOISE_WARMUP_FRAMES {
            return;
        }
        self.rms_scratch.clear();
        self.rms_scratch.extend(self.rms_window.iter().copied());
        // 15th percentile reflects the quiet pauses / steady room floor even during speech bursts
        // using O(N) quickselect with zero heap allocation per 30 ms frame.
        let idx = (self.rms_scratch.len() * 15) / 100;
        let (_, &mut nth, _) = self.rms_scratch.select_nth_unstable_by(idx, f32::total_cmp);
        let p15 = nth.clamp(0.0005, MAX_NOISE_FLOOR_RMS);
        self.noise_floor = p15;
    }

    fn push_frame(&mut self, frame: &[f32]) -> Option<(Vec<f32>, usize)> {
        // Subtract per-frame mean to eliminate USB microphone DC offset before measuring loudness.
        let mean = frame.iter().copied().sum::<f32>() / frame.len() as f32;
        let rms = (frame
            .iter()
            .map(|&s| {
                let d = s - mean;
                d * d
            })
            .sum::<f32>()
            / frame.len() as f32)
            .sqrt();

        self.update_noise_floor(rms);

        let enter_thresh = (self.noise_floor * 2.4).max(MIN_SPEECH_RMS);
        let exit_thresh = (self.noise_floor * 1.5).max(MIN_SPEECH_RMS * 0.65);

        if !self.in_speech {
            self.history.extend(frame.iter().copied());
            if self.history.len() > PRE_ROLL_FRAMES * FRAME {
                self.history.drain(..FRAME);
            }
            // Wait for brief ambient warmup so a loud room doesn't trigger on the first 60 ms.
            if self.rms_window.len() < NOISE_WARMUP_FRAMES {
                self.loud_run = 0;
                return None;
            }
            if rms > enter_thresh {
                self.loud_run += 1;
            } else {
                self.loud_run = 0;
            }
            if self.loud_run >= 2 {
                self.in_speech = true;
                self.speech_frames = self.loud_run;
                self.silent_run = 0;
                self.utterance.extend(self.history.drain(..));
            }
            return None;
        }

        self.utterance.extend_from_slice(frame);
        if rms > exit_thresh {
            self.speech_frames += 1;
            self.silent_run = 0;
        } else {
            self.silent_run += 1;
        }

        let frames = self.utterance.len() / FRAME;
        let hit_max = frames >= MAX_UTTERANCE_FRAMES;
        if self.silent_run >= END_SILENCE_FRAMES || hit_max {
            let enough = self.speech_frames >= MIN_SPEECH_FRAMES;
            let trailing_silence = self.silent_run;
            let utterance = std::mem::take(&mut self.utterance);
            self.in_speech = false;
            self.loud_run = 0;
            self.speech_frames = 0;
            self.silent_run = 0;

            if hit_max && utterance.len() > SPLIT_OVERLAP_FRAMES * FRAME {
                // Keep the tail as pre-roll so a phrase spanning a split boundary stays intact.
                let tail_start = utterance.len() - SPLIT_OVERLAP_FRAMES * FRAME;
                self.history.clear();
                self.history.extend(utterance[tail_start..].iter().copied());
            }
            return enough.then_some((utterance, trailing_silence));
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
    fn quiet_listening_reuses_storage_across_timeouts_and_keeps_pre_roll() {
        let mut d = Detector::default();
        let storage = (d.frame.as_ptr(), d.history.capacity());
        let quiet = tone(80, 0.001);
        for _ in 0..3 {
            assert!(d.push(&quiet).is_empty());
            assert_eq!(storage, (d.frame.as_ptr(), d.history.capacity()));
            d.reset();
        }
        d.push(&quiet);
        let speech = tone(20, 0.2);
        d.push(&speech);
        let got = d.push(&quiet);
        let prefix = (PRE_ROLL_FRAMES - 2) * FRAME;
        assert_eq!(&got[0][..prefix], &quiet[quiet.len() - prefix..]);
        assert_eq!(&got[0][prefix..prefix + speech.len()], &speech);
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
        assert!((1.0..2.2).contains(&secs), "utterance was {secs}s");
    }

    #[test]
    fn detector_adapts_to_steady_noisy_room_floor_and_catches_speech() {
        let mut d = Detector::default();
        // Steady -40 dB fan / background music floor (~0.01 RMS) should never spam false triggers.
        assert!(d.push(&tone(150, 0.012)).is_empty());
        // User speaks "Clip that" clearly above the room floor (~0.12 RMS) for ~0.9s, then pauses.
        assert!(d.push(&tone(30, 0.14)).is_empty());
        let got = d.push(&tone(30, 0.012));
        assert_eq!(got.len(), 1);
        let secs = got[0].len() as f32 / RATE as f32;
        assert!((0.8..2.2).contains(&secs), "utterance was {secs}s");
        // Returning to steady room noise emits nothing further.
        assert!(d.push(&tone(120, 0.012)).is_empty());
    }

    #[test]
    fn detector_ignores_dc_offset_on_usb_mic() {
        let mut d = Detector::default();
        let dc_silence = vec![0.05f32; 80 * FRAME];
        assert!(d.push(&dc_silence).is_empty());
        let speech_with_dc: Vec<f32> = tone(30, 0.15).into_iter().map(|s| s + 0.05).collect();
        assert!(d.push(&speech_with_dc).is_empty());
        let got = d.push(&vec![0.05f32; 30 * FRAME]);
        assert_eq!(got.len(), 1);
    }

    #[test]
    fn detector_cuts_long_talking_into_overlapping_pieces() {
        let mut d = Detector::default();
        // Warm up ambient floor first.
        assert!(d.push(&tone(20, 0.001)).is_empty());
        let got = d.push(&tone(260, 0.2));
        assert!(got.len() >= 2, "expected >= 2 pieces, got {}", got.len());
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
