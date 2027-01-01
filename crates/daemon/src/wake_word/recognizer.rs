//! A private, cancellable connection to the bundled Whisper process. Startup
//! runs in parallel with listening. The detector and matcher stay in Rust.
//! Neither the audio callback nor the recorder ever waits for model or pipe I/O.

use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SyncSender};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use truongclips_ai_local::prepare_wake_wave;
use truongclips_media::locate_binary;

const MAX_TEXT: usize = 16 * 1024;
const WAVE_HEADER: usize = 44;
const MAX_WAVE: usize = WAVE_HEADER + 5 * 16_000 * 2;
const START_LIMIT: Duration = Duration::from_secs(20);
const REQUEST_LIMIT: Duration = Duration::from_secs(15);
// Leave most of the original timeout for a CPU retry if a driver stalls.
const GPU_LIMIT: Duration = Duration::from_secs(2);
const POLL: Duration = Duration::from_millis(30);
const COLD_RETRY: Duration = Duration::from_secs(60);
const MEMORY_RECHECK: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Backend {
    Cpu,
    Integrated,
}

// A timeout or a burst of slow replies can coincide with a level load.
// Retry once after a quiet minute. Driver errors and a slow second
// attempt stay on CPU for the rest of this listener's lifetime.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Acceleration {
    Auto,
    CpuUntilQuiet,
    Retry,
    CpuOnly,
}

impl Acceleration {
    fn allowed(self) -> bool {
        matches!(self, Self::Auto | Self::Retry)
    }

    fn ready(&mut self, backend: Backend) {
        if self.allowed() && backend == Backend::Cpu {
            *self = Self::CpuOnly;
        }
    }
}

fn invalid() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "Unexpected voice helper reply")
}

fn put(w: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len()).map_err(|_| invalid())?;
    w.write_all(&len.to_le_bytes())?;
    w.write_all(bytes)
}

fn get(r: &mut impl Read) -> io::Result<String> {
    let mut len = [0; 4];
    r.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len) as usize;
    if len > MAX_TEXT {
        return Err(invalid());
    }
    let mut text = vec![0; len];
    r.read_exact(&mut text)?;
    String::from_utf8(text).map_err(|_| invalid())
}

fn english(model: &Path) -> bool {
    model
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.contains(".en."))
}

fn header(model: &Path, prompt: &str, auto: bool) -> io::Result<Vec<u8>> {
    let path = model.to_str().ok_or_else(invalid)?;
    if path.len() > 32768 || prompt.len() > 4096 {
        return Err(invalid());
    }
    let flags = u32::from(auto) | (u32::from(english(model)) << 1);
    let mut out = flags.to_le_bytes().to_vec();
    put(&mut out, path.as_bytes())?;
    put(&mut out, prompt.as_bytes())?;
    Ok(out)
}

struct Request {
    threads: u32,
    wave: Vec<u8>,
}

enum Reply {
    Ready(Backend),
    Text(String),
}

// Parent retains the process handle. A full stdin pipe, stalled driver or
// blocked stdout read must not prevent the owner from killing the process.
struct Worker {
    child: Child,
    requests: SyncSender<Request>,
    replies: Receiver<Reply>,
    started: Instant,
    ready: Option<Backend>,
}

impl Drop for Worker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn command(bin: &Path) -> Command {
    #[cfg(windows)]
    let mut cmd = {
        use std::os::windows::process::CommandExt;
        let mut cmd = Command::new(bin);
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        cmd
    };
    #[cfg(not(windows))]
    let mut cmd = if Path::new("/usr/bin/nice").is_file() {
        let mut nice = Command::new("/usr/bin/nice");
        nice.args(["-n", "10"]).arg(bin);
        nice
    } else {
        Command::new(bin)
    };
    cmd.env("TRUONGCLIPS_VOICE", "1")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    cmd
}

impl Worker {
    fn spawn(mut cmd: Command, initial: Option<Vec<u8>>) -> io::Result<Self> {
        let (requests, inbound) = mpsc::sync_channel(1);
        let (outbound, replies) = mpsc::sync_channel(1);
        let mut worker = Self {
            child: cmd.spawn()?,
            requests,
            replies,
            ready: None,
            started: Instant::now(),
        };
        let input = worker.child.stdin.take().ok_or_else(invalid)?;
        let output = worker.child.stdout.take().ok_or_else(invalid)?;
        std::thread::Builder::new()
            .name("voice-pipe".into())
            .spawn(move || {
                // Disconnect is also the error signal. Never copy diagnostic
                // output, command text or audio into a log.
                let _ = pump(input, output, initial, inbound, outbound);
            })?;
        Ok(worker)
    }

    fn request(
        &mut self,
        wave: Vec<u8>,
        threads: u32,
        stop: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<String> {
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        self.requests
            .try_send(Request { wave, threads })
            .map_err(|_| invalid())?;
        match self.receive(stop, deadline)? {
            Reply::Text(text) => Ok(text.trim().to_owned()),
            Reply::Ready(_) => Err(invalid()),
        }
    }

    fn receive(&self, stop: &AtomicBool, deadline: Instant) -> io::Result<Reply> {
        loop {
            if stop.load(Ordering::Acquire) {
                return Err(io::ErrorKind::Interrupted.into());
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(io::ErrorKind::TimedOut.into());
            }
            match self.replies.recv_timeout(left.min(POLL)) {
                Ok(reply) => return Ok(reply),
                Err(RecvTimeoutError::Timeout) => continue,
                Err(RecvTimeoutError::Disconnected) => return Err(invalid()),
            }
        }
    }
}

fn pump(
    mut input: impl Write,
    mut output: impl Read,
    initial: Option<Vec<u8>>,
    inbound: Receiver<Request>,
    outbound: SyncSender<Reply>,
) -> io::Result<()> {
    if let Some(initial) = initial {
        input.write_all(&initial)?;
        let mode = match get(&mut output)?.as_str() {
            "TCV1:integrated" => Backend::Integrated,
            "TCV1:cpu" => Backend::Cpu,
            _ => return Err(invalid()),
        };
        outbound.send(Reply::Ready(mode)).map_err(|_| invalid())?;
        for request in inbound {
            input.write_all(&request.threads.to_le_bytes())?;
            // The private protocol takes only the mono PCM16 samples.
            let pcm = request.wave.get(WAVE_HEADER..).ok_or_else(invalid)?;
            put(&mut input, pcm)?;
            outbound
                .send(Reply::Text(get(&mut output)?))
                .map_err(|_| invalid())?;
        }
    } else if let Ok(request) = inbound.recv() {
        // Stock CLI compatibility mode uses one complete in-memory WAV on
        // stdin. Closing it signals EOF. It never creates a microphone file.
        input.write_all(&request.wave)?;
        drop(input);
        let mut text = String::new();
        output
            .take((MAX_TEXT + 1) as u64)
            .read_to_string(&mut text)?;
        if text.len() > MAX_TEXT {
            return Err(invalid());
        }
        outbound.send(Reply::Text(text)).map_err(|_| invalid())?;
    }
    Ok(())
}

#[cfg(windows)]
fn memory_available(starting: bool) -> bool {
    use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    let mut status = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: dwLength identifies a valid writable MEMORYSTATUSEX.
    if unsafe { GlobalMemoryStatusEx(&mut status) }.is_err() {
        return false;
    }
    // Leave headroom for initialization, longer prompts and a CPU retry.
    // Hysteresis avoids repeatedly loading and evicting the worker.
    has_headroom(status.ullAvailPhys, status.ullAvailPageFile, starting)
}

#[cfg(any(windows, test))]
fn has_headroom(physical: u64, commit: u64, starting: bool) -> bool {
    let need = if starting { 2048 } else { 1280 };
    physical.min(commit) > need * 1024 * 1024
}

#[cfg(not(windows))]
fn memory_available(_starting: bool) -> bool {
    true
}

/// At most one command is in flight. Only a completed transcript reaches
/// the matcher, so retrying a crashed worker cannot duplicate a clip.
pub(super) struct Recognizer<'a> {
    model: &'a Path,
    prompt: String,
    worker: Option<Worker>,
    next_start: Instant,
    last_request: Instant,
    last_eviction: Option<Instant>,
    acceleration: Acceleration,
    slow: u8,
}

impl<'a> Recognizer<'a> {
    pub fn new(model: &'a Path, phrase: &str) -> Self {
        let now = Instant::now();
        Self {
            model,
            prompt: format!("{}.", phrase.trim()),
            worker: None,
            next_start: now,
            last_request: now,
            last_eviction: None,
            acceleration: if cfg!(windows) {
                Acceleration::Auto
            } else {
                Acceleration::CpuOnly
            },
            slow: 0,
        }
    }

    fn preload(&mut self) {
        if self.worker.is_some() || Instant::now() < self.next_start {
            return;
        }
        // A skipped preload costs nothing. Check again on the next idle
        // tick rather than forcing a full minute of one-shot CPU work.
        // Only eviction of a running worker or a failure needs backoff.
        if !memory_available(true) {
            return;
        }
        let start = || {
            let bin = locate_binary("whisper-cli").ok_or_else(invalid)?;
            let mut cmd = command(&bin);
            cmd.arg("--truongclips-voice-v1");
            if !self.acceleration.allowed() {
                cmd.env("GGML_DISABLE_VULKAN", "1");
            } else {
                // Keep CPU time available for the game while Vulkan finishes.
                cmd.env("TRUONGCLIPS_VOICE_GPU_WAIT", "1");
            }
            Worker::spawn(
                cmd,
                Some(header(
                    self.model,
                    &self.prompt,
                    self.acceleration.allowed(),
                )?),
            )
        };
        match start() {
            Ok(w) => self.worker = Some(w),
            Err(_) => self.next_start = Instant::now() + COLD_RETRY,
        }
    }

    fn failed(&mut self) {
        self.worker = None;
        // A failed GPU context must not be recreated for every sentence.
        if !self.acceleration.allowed() {
            self.next_start = Instant::now() + COLD_RETRY;
        }
        self.acceleration = Acceleration::CpuOnly;
        warn!("Voice helper unavailable, using CPU recognition");
    }

    fn request_failed(&mut self, mode: Backend, kind: io::ErrorKind) {
        let transient = self.acceleration == Acceleration::Auto
            && mode == Backend::Integrated
            && kind == io::ErrorKind::TimedOut;
        self.failed();
        if transient {
            self.acceleration = Acceleration::CpuUntilQuiet;
        }
    }

    fn integrated_reply(&mut self, elapsed: Duration) {
        self.slow = if elapsed > Duration::from_millis(950) {
            self.slow.saturating_add(1)
        } else {
            0
        };
        if self.slow >= 3 {
            self.acceleration = if self.acceleration == Acceleration::Auto {
                Acceleration::CpuUntilQuiet
            } else {
                Acceleration::CpuOnly
            };
            self.worker = None;
            info!("Using CPU for voice after slow integrated graphics");
        }
    }

    pub fn idle(&mut self, receiving: bool) {
        // Enabling voice without an active mic feed should cost no model
        // memory. Keep short capture restarts warm, and retry a deferred
        // preload after memory recovers, before the next spoken command.
        let quiet = self.last_request.elapsed() >= COLD_RETRY;
        if quiet && !receiving {
            self.worker = None;
            return;
        }
        if quiet && self.acceleration == Acceleration::CpuUntilQuiet {
            self.worker = None;
            self.acceleration = Acceleration::Retry;
            self.slow = 0;
        }
        self.maintain();
        if receiving && (self.acceleration.allowed() || !quiet) {
            self.preload();
        }
    }

    fn evict_for_memory(&mut self, now: Instant) {
        self.worker = None;
        // A level load can briefly consume the commit reserve. Check for
        // the full startup headroom at the next idle tick. If the worker
        // gets evicted again too soon, avoid repeated loads for a minute.
        let repeated = self
            .last_eviction
            .replace(now)
            .is_some_and(|last| now.saturating_duration_since(last) < COLD_RETRY);
        self.next_start = now + if repeated { COLD_RETRY } else { MEMORY_RECHECK };
    }

    fn maintain(&mut self) {
        let Some(worker) = &mut self.worker else {
            return;
        };
        if !memory_available(false) {
            self.evict_for_memory(Instant::now());
            return;
        }
        if worker.ready.is_none() {
            match worker.replies.try_recv() {
                Ok(Reply::Ready(mode)) => {
                    worker.ready = Some(mode);
                    self.acceleration.ready(mode);
                    info!("Voice recognizer ready ({mode:?})");
                }
                Err(mpsc::TryRecvError::Empty) if worker.started.elapsed() < START_LIMIT => {}
                _ => self.failed(),
            }
        } else if !matches!(worker.child.try_wait(), Ok(None)) {
            self.failed();
        } else if worker.ready == Some(Backend::Cpu) && self.last_request.elapsed() > COLD_RETRY {
            // CPU-only systems need no shader warmup. Release the cached
            // context after a quiet minute and reopen on the next request.
            self.worker = None;
        }
    }

    pub fn transcribe(
        &mut self,
        samples: &[f32],
        threads: usize,
        stop: &AtomicBool,
    ) -> io::Result<String> {
        if samples.len() > 4 * 16000 {
            return Err(invalid());
        }
        if stop.load(Ordering::Acquire) {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let now = Instant::now();
        self.last_request = now;
        self.maintain();
        self.preload();
        let deadline = now + REQUEST_LIMIT;
        let threads = threads.clamp(1, 2) as u32;
        let wave = prepare_wake_wave(samples);
        if wave.len() > MAX_WAVE {
            return Err(invalid());
        }

        if let Some(worker) = &mut self.worker {
            // Reopening a CPU model after a quiet minute is cheap. Avoid a
            // second model load while waiting for that startup, or whenever
            // another process would push memory below the reserve.
            if worker.ready.is_none() && (!self.acceleration.allowed() || !memory_available(true)) {
                match worker.receive(stop, now + GPU_LIMIT) {
                    Ok(Reply::Ready(mode)) => {
                        worker.ready = Some(mode);
                        self.acceleration.ready(mode);
                    }
                    Err(e) if stop.load(Ordering::Acquire) => return Err(e),
                    _ => {
                        self.failed();
                        return self.single(wave, threads, stop, deadline);
                    }
                }
            }
            if let Some(mode) = worker.ready {
                let sent = Instant::now();
                let until = if mode == Backend::Integrated {
                    (sent + GPU_LIMIT).min(deadline)
                } else {
                    deadline
                };
                match worker.request(wave.clone(), threads, stop, until) {
                    Ok(text) => {
                        // Deliver the finished request once, then retire an
                        // adapter that repeatedly misses the latency budget.
                        if mode == Backend::Integrated {
                            self.integrated_reply(sent.elapsed());
                        }
                        return Ok(text);
                    }
                    Err(e) if stop.load(Ordering::Acquire) => return Err(e),
                    Err(e) => self.request_failed(mode, e.kind()),
                }
            }
        }
        // Also handles the very first utterance during cold shader compilation.
        self.single(wave, threads, stop, deadline)
    }

    fn single(
        &self,
        wave: Vec<u8>,
        threads: u32,
        stop: &AtomicBool,
        deadline: Instant,
    ) -> io::Result<String> {
        if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let bin = locate_binary("whisper-cli").ok_or_else(invalid)?;
        let mut cmd = command(&bin);
        cmd.env("GGML_DISABLE_VULKAN", "1")
            .arg("-m")
            .arg(self.model)
            .args([
                "-f",
                "-", // pipe in the WAV
                "-otxt",
                "-of",
                "-", // CLI suppresses normal console text for stdin
                "-l",
                if english(self.model) { "en" } else { "auto" },
                "-t",
            ])
            .arg(threads.to_string())
            .args([
                "-bs", "1", "-bo", "1", "-nt", "-np", "-sns", "-ng", "--prompt",
            ])
            .arg(&self.prompt);
        let mut child = Worker::spawn(cmd, None)?;
        let text = child.request(wave, threads, stop, deadline)?;
        loop {
            if let Some(status) = child.child.try_wait()? {
                return if status.success() {
                    Ok(text)
                } else {
                    Err(invalid())
                };
            }
            if stop.load(Ordering::Acquire) || Instant::now() >= deadline {
                return Err(io::ErrorKind::Interrupted.into());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_needs_both_physical_and_commit_headroom() {
        let gib = 1024 * 1024 * 1024;
        assert!(has_headroom(3 * gib, 3 * gib, true));
        for (ram, commit) in [(gib, 4 * gib), (4 * gib, gib)] {
            assert!(!has_headroom(ram, commit, true));
            assert!(!has_headroom(ram, commit, false));
        }
        assert!(!has_headroom(2 * gib, 2 * gib, true));
        assert!(has_headroom(2 * gib, 2 * gib, false));
    }

    #[test]
    fn brief_memory_pressure_recovers_but_repeated_eviction_backs_off() {
        let mut r = Recognizer::new(Path::new("unloaded.en.bin"), "Test");
        let start = Instant::now();
        r.evict_for_memory(start);
        assert_eq!(r.next_start, start + MEMORY_RECHECK);
        let second = start + Duration::from_secs(12);
        r.evict_for_memory(second);
        assert_eq!(r.next_start, second + COLD_RETRY);
        let later = second + COLD_RETRY + Duration::from_secs(5);
        r.evict_for_memory(later);
        assert_eq!(r.next_start, later + MEMORY_RECHECK);
        assert!(r.worker.is_none());
    }

    #[test]
    fn slow_gpu_burst_gets_one_idle_retry_without_repeating_the_command() {
        let mut listener = Recognizer::new(Path::new("unloaded.en.bin"), "Test");
        listener.next_start = Instant::now() + COLD_RETRY;
        listener.acceleration = Acceleration::Auto;
        let slow = Duration::from_millis(980);
        listener.integrated_reply(slow);
        listener.integrated_reply(slow);
        listener.integrated_reply(Duration::from_millis(200));
        for _ in 0..2 {
            listener.integrated_reply(slow);
        }
        assert_eq!(listener.acceleration, Acceleration::Auto);
        listener.integrated_reply(slow);
        listener.acceleration.ready(Backend::Cpu);
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::CpuUntilQuiet);
        listener.last_request = Instant::now() - COLD_RETRY;
        listener.idle(false);
        assert_eq!(listener.acceleration, Acceleration::CpuUntilQuiet);
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::Retry);
        assert_eq!(listener.slow, 0);
        for _ in 0..3 {
            listener.integrated_reply(slow);
        }
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::CpuOnly);
        assert!(listener.worker.is_none());
    }

    #[test]
    fn only_an_isolated_gpu_timeout_gets_one_retry_after_a_quiet_minute() {
        let mut listener = Recognizer::new(Path::new("unloaded.en.bin"), "Test");
        listener.next_start = Instant::now() + COLD_RETRY;
        listener.acceleration = Acceleration::Auto;
        listener.request_failed(Backend::Integrated, io::ErrorKind::TimedOut);
        listener.acceleration.ready(Backend::Cpu);
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::CpuUntilQuiet);
        listener.last_request = Instant::now() - COLD_RETRY;
        listener.idle(false);
        assert!(!listener.acceleration.allowed());
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::Retry);
        listener.acceleration.ready(Backend::Integrated);
        listener.request_failed(Backend::Integrated, io::ErrorKind::TimedOut);
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::CpuOnly);

        listener.acceleration = Acceleration::Auto;
        listener.request_failed(Backend::Integrated, io::ErrorKind::BrokenPipe);
        listener.idle(true);
        assert_eq!(listener.acceleration, Acceleration::CpuOnly);
        listener.acceleration = Acceleration::Auto;
        listener.acceleration.ready(Backend::Cpu);
        assert_eq!(listener.acceleration, Acceleration::CpuOnly);
    }

    #[test]
    fn no_microphone_or_deferred_start_never_launches_a_helper() {
        let mut listener = Recognizer::new(Path::new("unloaded.en.bin"), "Test");
        listener.idle(false);
        assert!(listener.worker.is_none());
        listener.next_start = Instant::now() + COLD_RETRY;
        listener.idle(true);
        assert!(listener.worker.is_none());
        let stop = AtomicBool::new(true);
        let err = listener.transcribe(&[0.], 1, &stop).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::Interrupted);
        assert!(listener.worker.is_none());
    }

    #[test]
    fn header_keeps_the_full_model_path_and_prompt_out_of_the_arguments() {
        let model = "語音 models/ggml-tiny.en.bin";
        let prompt = "Save that play.";
        let data = header(Path::new(model), prompt, true).unwrap();
        assert_eq!(data[..4], 3_u32.to_le_bytes());
        let mut body = &data[4..];
        assert_eq!(get(&mut body).unwrap(), model);
        assert_eq!(get(&mut body).unwrap(), prompt);
        assert!(body.is_empty());
        let auto = header(Path::new("ggml-base.bin"), prompt, false).unwrap();
        assert_eq!(auto[..4], 0_u32.to_le_bytes());
        assert!(header(Path::new(model), &"a".repeat(4097), false).is_err());
    }

    #[test]
    fn oversized_truncated_and_non_utf8_replies_are_rejected() {
        for data in [
            vec![0; 3],
            u32::MAX.to_le_bytes().to_vec(),
            vec![2, 0, 0, 0, 1],
            vec![1, 0, 0, 0, 255],
        ] {
            assert!(get(&mut data.as_slice()).is_err());
        }
    }

    #[test]
    fn resident_protocol_separates_replies_and_sends_only_pcm() {
        let (requests, incoming) = mpsc::sync_channel(2);
        let (outgoing, replies) = mpsc::sync_channel(3);
        let mut mock = Vec::new();
        put(&mut mock, b"TCV1:integrated").unwrap();
        let wave = prepare_wake_wave(&[-0.4, 0.25, 0.15]);
        assert_eq!(&wave[36..40], b"data");
        let mut expected = vec![1, 2, 3];
        for (threads, result) in [(1_u32, ""), (2, "Clip that.")] {
            put(&mut mock, result.as_bytes()).unwrap();
            requests
                .send(Request {
                    threads,
                    wave: wave.clone(),
                })
                .unwrap();
            expected.extend_from_slice(&threads.to_le_bytes());
            put(&mut expected, &wave[44..]).unwrap();
        }
        drop(requests);
        let mut sent = Vec::new();
        pump(
            &mut sent,
            mock.as_slice(),
            Some(vec![1, 2, 3]),
            incoming,
            outgoing,
        )
        .unwrap();
        assert_eq!(sent, expected);
        assert!(matches!(
            replies.try_recv(),
            Ok(Reply::Ready(Backend::Integrated))
        ));
        assert!(matches!(replies.try_recv(), Ok(Reply::Text(t)) if t.is_empty()));
        assert!(matches!(replies.try_recv(), Ok(Reply::Text(t)) if t=="Clip that."));
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn an_unrecognized_handshake_gets_no_audio() {
        let (requests, incoming) = mpsc::sync_channel(1);
        let (outgoing, replies) = mpsc::sync_channel(2);
        let mut mock = Vec::new();
        put(&mut mock, b"TCV2:gpu").unwrap();
        requests
            .send(Request {
                threads: 1,
                wave: prepare_wake_wave(&[0.25]),
            })
            .unwrap();
        drop(requests);
        let mut sent = Vec::new();
        assert!(pump(
            &mut sent,
            mock.as_slice(),
            Some(vec![2]),
            incoming,
            outgoing
        )
        .is_err());
        assert_eq!(sent, [2]);
        assert!(replies.try_recv().is_err());
    }

    #[test]
    fn compatibility_path_uses_complete_wav_and_bounds_stdout() {
        let wave = prepare_wake_wave(&[0.1, -0.2]);
        for size in [4, MAX_TEXT + 1] {
            let (requests, incoming) = mpsc::sync_channel(1);
            let (outgoing, replies) = mpsc::sync_channel(1);
            requests
                .send(Request {
                    threads: 1,
                    wave: wave.clone(),
                })
                .unwrap();
            let mut sent = Vec::new();
            let result = pump(
                &mut sent,
                vec![b'a'; size].as_slice(),
                None,
                incoming,
                outgoing,
            );
            assert_eq!(sent, wave);
            assert_eq!(result.is_ok(), size <= MAX_TEXT);
            assert_eq!(replies.try_recv().is_ok(), size <= MAX_TEXT);
        }
    }

    #[test]
    #[ignore = "requires the bundled helper, TC_TEST_MODEL and TC_TEST_CLIP_THAT_PCM"]
    fn resident_cpu_reuses_the_model_and_matches_the_one_shot_fallback() {
        let model = std::path::PathBuf::from(std::env::var_os("TC_TEST_MODEL").unwrap());
        let bytes = std::fs::read(std::env::var_os("TC_TEST_CLIP_THAT_PCM").unwrap()).unwrap();
        let samples: Vec<_> = bytes
            .chunks_exact(2)
            .map(|p| i16::from_le_bytes([p[0], p[1]]) as f32 / 32768.)
            .collect();
        let stop = AtomicBool::new(false);
        let mut listener = Recognizer::new(&model, "Clip that");
        listener.acceleration = Acceleration::CpuOnly;
        let text = listener.transcribe(&samples, 1, &stop).unwrap();
        assert!(text.to_lowercase().contains("clip that"));
        let worker = listener.worker.as_ref().unwrap();
        let pid = worker.child.id();
        assert_eq!(worker.ready, Some(Backend::Cpu));
        assert_eq!(listener.transcribe(&samples, 2, &stop).unwrap(), text);
        assert_eq!(listener.worker.as_ref().unwrap().child.id(), pid);
        listener.last_request = Instant::now() - COLD_RETRY;
        listener.maintain();
        assert!(listener.worker.is_none());
        listener.next_start = Instant::now() + COLD_RETRY;
        assert_eq!(listener.transcribe(&samples, 1, &stop).unwrap(), text);
        assert!(listener.worker.is_none());

        // Requests can outgrow the initial decoder workspace. A long prompt
        // should work in the same process without truncation or a CPU retry.
        let phrase = format!(
            "{}Clip that",
            "One two three four five six seven eight nine ten. ".repeat(9)
        );
        let mut wide = Recognizer::new(&model, &phrase);
        wide.acceleration = Acceleration::CpuOnly;
        let first = wide.transcribe(&samples, 1, &stop).unwrap();
        assert!(!first.is_empty());
        let pid = wide.worker.as_ref().unwrap().child.id();
        assert_eq!(wide.transcribe(&samples, 1, &stop).unwrap(), first);
        assert_eq!(wide.worker.as_ref().unwrap().child.id(), pid);

        stop.store(true, Ordering::Release);
        assert_eq!(
            listener.transcribe(&samples, 1, &stop).unwrap_err().kind(),
            io::ErrorKind::Interrupted
        );
    }
}
