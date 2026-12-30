//! Listens for the spoken wake phrase ("Clip that") and saves a replay when it hears it.
//!
//! The microphone feed hands this module a copy of what it records. One lightweight thread runs
//! continuous percentile-based voice activity detection (never blocking or dropping audio even
//! while Whisper runs), and hands completed speech utterances to a background Whisper worker
//! thread. Silence and steady room/fan noise cost almost nothing, and nothing leaves the computer.

mod quiet;
mod recognizer;
mod schedule;
use quiet::QuietSpeech;
use schedule::{Budget, CpuSample};
use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tracing::{info, warn};
use truongclips_ai_local::WakeWordGuard;
use truongclips_core::commands::{Action, Command, Matched, Matcher};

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
/// Keep only the newest few pending utterances so Whisper never falls seconds behind live speech.
const MAX_QUEUED_UTTERANCES: usize = 3;
// Coalesce a backlog only after waiting longer than a typical full recognition.
const STALE_AFTER: Duration = Duration::from_millis(1_200);

struct QueuedUtterance {
    samples: Vec<f32>,
    phrase_ended_at: Instant,
    cpu_threads: usize,
    queued_cpu: Option<CpuSample>,
}

/// Only break ties when we would already have to skip a check. A later
/// keyboard burst shouldn't displace a recent command. Always prefer newer
/// voiced speech. An isolated request never has to pass this extra check.
fn prefer_pending_speech(pending: &QueuedUtterance, newer: &QueuedUtterance, now: Instant) -> bool {
    now.saturating_duration_since(pending.phrase_ended_at) <= Duration::from_secs(4)
        && !quiet::voiced(&newer.samples)
        && quiet::voiced(&pending.samples)
}

struct UtteranceQueue {
    items: Mutex<VecDeque<QueuedUtterance>>,
    ready: Condvar,
    receiving: AtomicBool,
    waiting: AtomicBool,
    superseded: Mutex<Option<Instant>>,
    peak: AtomicU32,
}

impl UtteranceQueue {
    fn new() -> Self {
        Self {
            items: Mutex::new(VecDeque::with_capacity(MAX_QUEUED_UTTERANCES)),
            ready: Condvar::new(),
            receiving: AtomicBool::new(false),
            waiting: AtomicBool::new(false),
            superseded: Mutex::new(None),
            peak: AtomicU32::new(0),
        }
    }

    fn push_latest(&self, utterance: QueuedUtterance) {
        if let Ok(mut q) = self.items.lock() {
            if q.len() >= MAX_QUEUED_UTTERANCES {
                q.pop_front();
                self.skipped();
            }
            q.push_back(utterance);
            self.ready.notify_one();
        }
    }

    // Only the detector changes this flag. Wake the owner once on the
    // first mic packet, without starting a process on the audio thread.
    fn input(&self, active: bool) {
        if self.receiving.load(Ordering::Relaxed) != active {
            self.receiving.store(active, Ordering::Release);
            self.wake_all();
        }
    }

    fn pop_wait(&self, stop: &AtomicBool, mut idle: impl FnMut(bool)) -> Option<QueuedUtterance> {
        let mut active = false;
        loop {
            let (mut q, _) = self
                .ready
                .wait_timeout_while(self.items.lock().ok()?, Duration::from_secs(2), |q| {
                    q.is_empty()
                        && !stop.load(Ordering::Acquire)
                        && self.receiving.load(Ordering::Acquire) == active
                })
                .ok()?;
            if stop.load(Ordering::Acquire) {
                return None;
            }
            if let Some(u) = q.pop_front() {
                return Some(u);
            }
            active = self.receiving.load(Ordering::Acquire);
            drop(q);
            idle(active);
        }
    }

    fn catch_up(&self, at: Instant, now: Instant) -> Option<QueuedUtterance> {
        if now.saturating_duration_since(at) < STALE_AFTER {
            return None;
        }
        self.items.lock().ok()?.pop_front()
    }

    /// Keep the final utterance through a short budget delay. If more speech
    /// arrives, prefer fresh audio over replaying a stale queue of commands.
    fn newer_before(&self, wait: Duration, stop: &AtomicBool) -> Option<QueuedUtterance> {
        let q = self.items.lock().ok()?;
        let (mut q, _) = self
            .ready
            .wait_timeout_while(q, wait, |q| q.is_empty() && !stop.load(Ordering::Acquire))
            .ok()?;
        let newest = q.pop_back();
        q.clear();
        newest
    }

    fn skipped(&self) {
        if let Ok(mut at) = self.superseded.lock() {
            *at = Some(Instant::now());
        }
    }

    fn recently_skipped(&self) -> bool {
        self.superseded
            .lock()
            .is_ok_and(|at| at.is_some_and(|t| t.elapsed() < Duration::from_secs(6)))
    }

    fn wake_all(&self) {
        // Synchronize with the wait predicate on shutdown.
        let _guard = self.items.lock();
        self.ready.notify_all();
    }
}

// A mic test borrows the same listener. Suppress the entire timed interval,
// including words still waiting for transcription when the timer ends.
#[derive(Default)]
struct Probe {
    start: Option<Instant>,
    result: Option<String>,
    peak_level: u8,
}
const PROBE_LEN: Duration = Duration::from_secs(12);
impl Probe {
    // Treat the whole utterance as a test when any part overlaps the timer.
    // In particular, never execute a long phrase that ends just after zero.
    fn overlaps(&self, from: Instant, to: Instant) -> bool {
        self.start
            .is_some_and(|start| to >= start && from <= start + PROBE_LEN)
    }
}
struct ListenerRules {
    commands: Vec<Command>,
    matcher: Matcher,
    probe: Mutex<Probe>,
}
impl ListenerRules {
    fn test(&self, from: Instant, at: Instant, text: &str, matched: Option<Matched>) -> bool {
        let mut probe = self.probe.lock().unwrap_or_else(|e| e.into_inner());
        if probe.overlaps(from, at) {
            if !text.is_empty() {
                let description = match matched {
                    Some(Matched::DefaultReplay) => "Default replay".to_string(),
                    Some(Matched::Discard) => "Correction · no save".to_string(),
                    Some(Matched::Custom {
                        index,
                        seconds,
                        offset,
                    }) => {
                        let cmd = &self.commands[index];
                        let (before, after, ago) = cmd.window(seconds, offset);
                        if cmd.action == Action::Replay {
                            format!(
                                "{} · {before}s before + {after}s after · {ago}s ago",
                                cmd.name
                            )
                        } else {
                            cmd.name.clone()
                        }
                    }
                    None => "No match".to_string(),
                };
                probe.result = Some(format!(
                    "“{}” → {description}",
                    text.chars().take(128).collect::<String>()
                ));
            }
            return true;
        }
        // Also drop speech queued before a new test started.
        probe.start.is_some_and(|s| at < s)
    }
}

/// A running listener. Dropping it stops both the VAD and Whisper worker threads.
pub struct WakeListener {
    stop: Arc<AtomicBool>,
    queue: Arc<UtteranceQueue>,
    status: Arc<Mutex<String>>,
    rules: Arc<ListenerRules>,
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
        commands: Vec<Command>,
        model: PathBuf,
        tx: mpsc::Sender<HotkeyAction>,
    ) -> std::io::Result<Self> {
        let rules = Arc::new(ListenerRules {
            matcher: Matcher::new(&phrase, &commands),
            commands,
            probe: Mutex::default(),
        });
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
            let rules = Arc::clone(&rules);
            let phrase = phrase.clone();
            let model = model.clone();
            std::thread::Builder::new()
                .name("wake-whisper".into())
                .spawn(move || run_whisper(&phrase, &model, &queue, &tx, &stop, &status, &rules))?;
        }

        crate::audio_feed::set_voice_tap(Some(sample_tx));
        info!("Listening for voice commands");
        Ok(Self {
            stop,
            queue,
            status,
            rules,
            phrase,
            model,
        })
    }

    pub fn commands(&self) -> &[Command] {
        &self.rules.commands
    }
    pub fn test_mic(&self) {
        let mut probe = self.rules.probe.lock().unwrap_or_else(|e| e.into_inner());
        self.queue.peak.store(0, Ordering::Relaxed);
        *probe = Probe {
            start: Some(Instant::now()),
            ..Probe::default()
        };
    }
    pub fn test_status(&self) -> Option<(u64, Option<String>)> {
        let mut probe = self.rules.probe.lock().ok()?;
        let elapsed = probe.start?.elapsed();
        if elapsed > PROBE_LEN + Duration::from_secs(10) {
            probe.result = None;
            return None;
        }
        if elapsed >= PROBE_LEN && probe.result.is_none() {
            let level = probe.peak_level.max(self.take_level());
            probe.result = Some(
                if self.queue.waiting.load(Ordering::Relaxed) {
                    "Voice is busy. Try again in a moment."
                } else if level == 0 {
                    "No input detected. Check the selected microphone."
                } else if level < 40 {
                    "Too quiet. Move closer to the microphone."
                } else {
                    "No words recognized. Try the phrase again."
                }
                .into(),
            );
        }
        Some((
            PROBE_LEN.saturating_sub(elapsed).as_millis() as u64,
            probe.result.clone(),
        ))
    }

    fn take_level(&self) -> u8 {
        let rms = f32::from_bits(self.queue.peak.swap(0, Ordering::Relaxed));
        // -72 to -12 dBFS, peak of 30 ms RMS frames since the last poll.
        ((20.0 * rms.log10() + 72.0) * (100.0 / 60.0)).clamp(0., 100.) as u8
    }

    pub fn test_level(&self) -> Option<u8> {
        let mut probe = self.rules.probe.lock().ok()?;
        if probe.start?.elapsed() >= PROBE_LEN {
            return None;
        }
        let current = self.take_level();
        probe.peak_level = probe.peak_level.max(current);
        Some(current)
    }
    pub fn status_note(&self) -> String {
        if self.queue.recently_skipped() {
            return "Voice was busy and skipped a phrase.".into();
        }
        if self.queue.waiting.load(Ordering::Relaxed) {
            return "Voice is busy. Checking your phrase shortly.".into();
        }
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
    let mut cpu = None;
    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        match rx.recv_timeout(Duration::from_millis(250)) {
            Ok(stereo_48k) => {
                queue.input(true);
                mono.clear();
                down.push(&stereo_48k, &mut mono);
                let utterances = vad.push_with_tail(&mono);
                if vad.peak > 0.0 {
                    queue.peak.fetch_max(vad.peak.to_bits(), Ordering::Relaxed);
                    vad.peak = 0.0;
                }
                for (samples, trailing_silence_frames) in utterances {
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
                        cpu_threads: CpuSample::threads(cpu.take()),
                        queued_cpu: CpuSample::read(),
                    });
                }
                if !vad.in_speech && !vad.quiet.active() {
                    cpu = None;
                } else if cpu.is_none() {
                    cpu = CpuSample::read();
                }
            }
            // No mic audio (muted, or not recording): forget any half-heard speech.
            Err(RecvTimeoutError::Timeout) => {
                queue.input(false);
                vad.reset();
                cpu = None;
            }
            Err(RecvTimeoutError::Disconnected) => return,
        }
    }
}

fn run_whisper(
    phrase: &str,
    model: &std::path::Path,
    queue: &UtteranceQueue,
    tx: &mpsc::Sender<HotkeyAction>,
    stop: &AtomicBool,
    status: &Mutex<String>,
    rules: &ListenerRules,
) {
    let mut guard = WakeWordGuard::new(phrase, true);
    let mut recognizer = recognizer::Recognizer::new(model, phrase);
    let started = Instant::now();
    let mut last_save: Option<Instant> = None;
    let mut last_custom: Option<(usize, Instant)> = None;
    let mut failures = 0u32;
    let mut budget = Budget::new(started);
    let mut deferred = None;
    loop {
        let Some(utterance) = deferred
            .take()
            .or_else(|| queue.pop_wait(stop, |active| recognizer.idle(active)))
        else {
            return;
        };
        queue.waiting.store(false, Ordering::Relaxed);
        if stop.load(Ordering::Acquire) {
            return;
        }
        let at = utterance.phrase_ended_at;
        let span = Duration::from_secs_f64(utterance.samples.len() as f64 / RATE as f64);
        let from = at.checked_sub(span).unwrap_or(at);
        let testing = {
            let probe = rules.probe.lock().unwrap_or_else(|e| e.into_inner());
            if probe.start.is_some_and(|s| at < s) {
                continue;
            }
            probe.overlaps(from, at)
        };
        // Measure cooldown between spoken requests. A queued check or
        // slow model must not extend the four-second duplicate guard.
        let phrase_ms = at.saturating_duration_since(started).as_millis() as i64;
        // Keep the v1 shortcut that skips model launches entirely during cooldown
        // when no custom commands need to handle an immediate follow-up.
        let repeat =
            last_save.is_some_and(|t| at.saturating_duration_since(t) < Duration::from_secs(4));
        if !testing
            && ((rules.matcher.empty() && guard.cooling_down(phrase_ms))
                || (repeat && !rules.matcher.has_follow_up))
        {
            continue;
        }
        let now = Instant::now();
        // Under sustained CPU pressure the model can fall behind even
        // with budget left. Catch up before spending another slot,
        // while preserving isolated requests and ordered custom actions.
        let replacement = if !testing && rules.matcher.empty() {
            queue.catch_up(at, now)
        } else {
            None
        };
        let newer = match replacement {
            Some(next) => Some(next),
            None => match budget.reserve(now, testing) {
                Ok(()) => None,
                Err(delay) => {
                    queue.waiting.store(true, Ordering::Relaxed);
                    let Some(next) = queue.newer_before(delay, stop) else {
                        deferred = Some(utterance);
                        continue;
                    };
                    Some(next)
                }
            },
        };
        if let Some(newer) = newer {
            queue.skipped();
            let same_session = !testing
                && rules
                    .probe
                    .lock()
                    .is_ok_and(|probe| probe.start.is_none_or(|s| at > s + PROBE_LEN));
            deferred = Some(
                if same_session && prefer_pending_speech(&utterance, &newer, Instant::now()) {
                    utterance
                } else {
                    newer
                },
            );
            continue;
        }
        let threads =
            if cfg!(windows) && now.saturating_duration_since(at) > Duration::from_millis(350) {
                // If speech waited for a credit, the first CPU sample can
                // be stale. Require headroom during the wait as well.
                utterance
                    .cpu_threads
                    .min(CpuSample::threads(utterance.queued_cpu))
            } else {
                utterance.cpu_threads
            };

        match recognizer.transcribe(&utterance.samples, threads, stop) {
            Ok(text) => {
                if failures > 0 {
                    failures = 0;
                    if let Ok(mut s) = status.lock() {
                        *s = format!("Listening for \"{phrase}\".");
                    }
                }
                if stop.load(Ordering::Acquire) {
                    return;
                }
                // The default v1 path already tokenizes the utterance in
                // WakeWordGuard. Only parse again for a test or custom rules.
                let matched = if testing || !rules.matcher.empty() {
                    rules.matcher.recognize(&text)
                } else {
                    None
                };
                if rules.test(from, at, &text, matched) {
                    continue;
                }
                let action = if rules.matcher.empty() {
                    if !guard.check_utterance(&text, phrase_ms) {
                        continue;
                    }
                    HotkeyAction::VoiceSaveReplay {
                        phrase_ended_at: at,
                    }
                } else {
                    match matched {
                        Some(Matched::DefaultReplay) if !repeat => {
                            last_save = Some(at);
                            HotkeyAction::VoiceSaveReplay {
                                phrase_ended_at: at,
                            }
                        }
                        Some(Matched::Custom {
                            index,
                            seconds,
                            offset,
                        }) => {
                            if rules.commands[index].action == Action::Replay {
                                if repeat {
                                    continue;
                                }
                                last_save = Some(at);
                            }
                            if last_custom.is_some_and(|(i, t)| {
                                i == index
                                    && at.saturating_duration_since(t) < Duration::from_millis(1200)
                            }) {
                                continue;
                            }
                            last_custom = Some((index, at));
                            HotkeyAction::Command {
                                index,
                                binding_id: rules.commands[index].binding_id(),
                                pressed_at: None,
                                seconds,
                                offset,
                                voice_at: Some(at),
                            }
                        }
                        _ => continue,
                    }
                };
                let _ = tx.blocking_send(action);
            }
            Err(_) if stop.load(Ordering::Acquire) => return,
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

/// Finds stretches of speech by loudness against a continuous 15th-percentile ambient room noise
/// estimate (minimum-statistics VAD), with DC-offset removal and hysteresis.
///
/// Unlike a simple idle-only smoother, tracking the 15th percentile across the last 6 seconds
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
    room_floor: f32,
    peak: f32,
    quiet: QuietSpeech,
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
            room_floor: 0.,
            peak: 0.,
            quiet: QuietSpeech::default(),
        }
    }
}

impl Detector {
    fn reset(&mut self) {
        // A muted microphone may time out repeatedly. Keep scratch storage.
        self.frame.clear();
        self.peak = 0.;
        self.quiet.reset();
        self.history.clear();
        self.rms_window.clear();
        self.room_floor = 0.;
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

        self.peak = self.peak.max(rms);
        self.update_noise_floor(rms);

        if rms < self.room_floor * 0.6 {
            self.room_floor = 0.;
        }
        let floor = self.noise_floor.max(self.room_floor);
        let enter_thresh = (floor * 2.4).max(MIN_SPEECH_RMS);
        let exit_thresh = (floor * 1.5).max(MIN_SPEECH_RMS * 0.65);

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
                self.quiet.reset();
                self.utterance.extend(self.history.drain(..));
            } else if let Some(samples) = self.quiet.push(frame, rms, floor, &self.history) {
                self.history.clear();
                return Some((samples, END_SILENCE_FRAMES));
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
        if !hit_max
            && self.silent_run == 0
            && frames.is_multiple_of(3)
            && rms < 0.012
            && self.speech_frames >= MIN_SPEECH_FRAMES
        {
            if let Some(level) = quiet::returned_to_room(&self.utterance) {
                self.room_floor = level;
                self.silent_run = END_SILENCE_FRAMES;
            }
        }
        if self.silent_run >= END_SILENCE_FRAMES || hit_max {
            let enough = self.speech_frames >= MIN_SPEECH_FRAMES;
            let trailing_silence = self.silent_run;
            let mut utterance = std::mem::take(&mut self.utterance);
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
            // A quiet first syllable can enter the normal path on the last
            // word and then miss its minimum. Use the same strict voicing
            // check on the pre-roll, never promote a loud transient.
            if !enough
                && !hit_max
                && self.noise_floor * 2.4 < MIN_SPEECH_RMS
                && utterance.iter().all(|v| v.abs() < 0.04)
                && quiet::voiced(&utterance)
            {
                for v in &mut utterance {
                    *v *= 3.;
                }
                return Some((utterance, trailing_silence));
            }
            return enough.then_some((utterance, trailing_silence));
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_keyboard_burst_does_not_displace_fresh_speech_at_the_limit() {
        let at = Instant::now();
        let mut voice = tone(10, 0.09);
        voice.extend(tone(8, 0.05));
        let packet = |samples| QueuedUtterance {
            samples,
            phrase_ended_at: at,
            cpu_threads: 1,
            queued_cpu: None,
        };
        let speech = packet(voice);
        let mut burst = vec![0.; FRAME * 12];
        for i in (0..burst.len()).step_by(FRAME * 2) {
            burst[i] = 0.2;
        }
        let keys = packet(burst);
        assert!(prefer_pending_speech(&speech, &keys, at));
        assert!(!prefer_pending_speech(&speech, &speech, at));
        assert!(!prefer_pending_speech(&keys, &speech, at));
        assert!(!prefer_pending_speech(&keys, &keys, at));
        assert!(!prefer_pending_speech(
            &speech,
            &keys,
            at + Duration::from_secs(5)
        ));
    }

    #[test]
    fn model_pressure_only_replaces_stale_work_with_a_pending_request() {
        let queue = UtteranceQueue::new();
        let at = Instant::now();
        let late = at + STALE_AFTER;
        assert!(queue.catch_up(at, late).is_none());
        queue.push_latest(QueuedUtterance {
            samples: vec![1.],
            phrase_ended_at: late,
            cpu_threads: 1,
            queued_cpu: None,
        });
        assert!(queue
            .catch_up(at, at + Duration::from_millis(400))
            .is_none());
        assert_eq!(queue.catch_up(at, late).unwrap().phrase_ended_at, late);
        assert!(queue.catch_up(at, late).is_none());
    }

    #[test]
    fn first_mic_packet_wakes_model_owner_without_holding_the_queue() {
        let queue = UtteranceQueue::new();
        let stop = AtomicBool::new(false);
        queue.input(true);
        let mut starts = 0;
        let item = queue.pop_wait(&stop, |receiving| {
            assert!(receiving);
            assert!(queue.items.try_lock().is_ok());
            starts += 1;
            queue.push_latest(QueuedUtterance {
                samples: vec![0.5],
                phrase_ended_at: Instant::now(),
                cpu_threads: 1,
                queued_cpu: None,
            });
        });
        assert_eq!(item.unwrap().samples, [0.5]);
        assert_eq!(starts, 1);
        queue.input(false);
        assert!(!queue.receiving.load(Ordering::Acquire));
    }

    #[test]
    fn budget_wait_keeps_the_final_phrase_and_stops_on_shutdown() {
        let queue = UtteranceQueue::new();
        let stop = AtomicBool::new(false);
        let time = Instant::now();
        for i in 0..=MAX_QUEUED_UTTERANCES {
            queue.push_latest(QueuedUtterance {
                samples: vec![i as f32],
                phrase_ended_at: time,
                cpu_threads: 1,
                queued_cpu: None,
            });
        }
        assert!(queue.recently_skipped());
        let newest = queue.newer_before(Duration::ZERO, &stop).unwrap();
        assert_eq!(newest.samples, [MAX_QUEUED_UTTERANCES as f32]);
        assert_eq!(newest.phrase_ended_at, time);
        assert!(queue.newer_before(Duration::ZERO, &stop).is_none());
        stop.store(true, Ordering::Release);
        assert!(queue.newer_before(Duration::from_secs(15), &stop).is_none());
        assert!(queue.pop_wait(&stop, |_| {}).is_none());
    }

    #[test]
    fn test_mode_catches_the_end_of_a_phrase_and_queued_audio() {
        let now = Instant::now();
        let rules = ListenerRules {
            commands: vec![],
            matcher: Matcher::new("clip that", &[]),
            probe: Mutex::new(Probe {
                start: Some(now),
                ..Probe::default()
            }),
        };
        let one = Duration::from_secs(1);
        let end = now + PROBE_LEN;
        let test = |a, b| rules.test(a, b, "clip that", Some(Matched::DefaultReplay));
        assert!(test(now - one, now - one));
        assert!(rules.probe.lock().unwrap().result.is_none());
        assert!(test(end - one, end + one));
        assert!(rules
            .probe
            .lock()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .contains("Default replay"));
        assert!(!test(end + one, end + one * 2));
    }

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
    fn quiet_speech_is_detected_without_changing_the_input_or_double_firing() {
        let mut detector = Detector::default();
        assert!(detector.push(&tone(40, 0.)).is_empty());
        let mut speech = tone(6, 0.0028);
        speech.extend(tone(6, 0.0048));
        speech.extend(tone(18, 0.));
        let unchanged = speech.clone();
        let found = detector.push_with_tail(&speech);
        assert_eq!(speech, unchanged);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].1, END_SILENCE_FRAMES);
        assert!(found[0].0.iter().any(|x| x.abs() > 0.01));
        assert!(detector.push(&tone(25, 0.)).is_empty());
    }

    #[test]
    fn a_new_steady_fan_after_silence_does_not_hold_or_retrigger_a_command() {
        let mut d = Detector::default();
        assert!(d.push(&tone(220, 0.)).is_empty());
        let mut seed = 23u32;
        let mut fan = |frames: usize| {
            (0..FRAME * frames)
                .map(|_| {
                    seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                    (seed as i32 as f32 / i32::MAX as f32) * 0.009
                })
                .collect::<Vec<_>>()
        };
        assert!(d.push(&fan(30)).is_empty());
        assert!(d.push(&tone(10, 0.09)).is_empty());
        assert!(d.push(&tone(10, 0.04)).is_empty());
        assert_eq!(d.push(&fan(20)).len(), 1);
        assert!(d.push(&fan(90)).is_empty());
        assert!(d.push(&tone(25, 0.)).is_empty());
        assert!(d.push(&tone(10, 0.007)).is_empty());
        assert_eq!(d.push(&tone(15, 0.)).len(), 1);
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
