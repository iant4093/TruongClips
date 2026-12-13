//! Feeds game/system audio and the microphone into the capture FFmpeg process.
//!
//! FFmpeg's screen inputs (ddagrab, gdigrab, AVFoundation screens) carry no game sound, so the
//! daemon captures both audio streams itself (WASAPI on Windows, Core Audio on macOS) and streams
//! them to FFmpeg as raw 48 kHz stereo float PCM over loopback TCP. FFmpeg connects to one local
//! port per stream (`-f f32le -i tcp://127.0.0.1:PORT`). Each feed thread keeps the stream paced
//! to the wall clock (silence fills gaps, such as when nothing is playing), follows default-device
//! changes, and exits by itself once FFmpeg closes the connection.

use std::io::{ErrorKind, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[cfg(target_os = "macos")]
use truongclips_platform_mac::audio_capture::PcmCapture;
#[cfg(not(target_os = "macos"))]
use truongclips_platform_win::wasapi_capture::PcmCapture;

/// Privacy mode: when set, the microphone device is closed and the mic track carries silence.
static MIC_MUTED: AtomicBool = AtomicBool::new(false);

pub fn set_mic_muted(muted: bool) {
    MIC_MUTED.store(muted, Ordering::Relaxed);
}

type VoiceTap = std::sync::Mutex<Option<std::sync::mpsc::SyncSender<Vec<f32>>>>;
/// Where a copy of the microphone audio goes while the wake phrase listener runs.
static VOICE_TAP: VoiceTap = std::sync::Mutex::new(None);

pub fn set_voice_tap(tap: Option<std::sync::mpsc::SyncSender<Vec<f32>>>) {
    if let Ok(mut slot) = VOICE_TAP.lock() {
        *slot = tap;
    }
}

fn send_to_voice_tap(stereo: &[f32]) {
    if stereo.is_empty() {
        return;
    }
    if let Ok(slot) = VOICE_TAP.lock() {
        if let Some(tx) = slot.as_ref() {
            // Never wait: if the listener is busy, it simply misses this bit.
            let _ = tx.try_send(stereo.to_vec());
        }
    }
}

const RATE: u32 = 48_000;
const BYTES_PER_FRAME: usize = 8; // stereo f32
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(20);
const REOPEN_DELAY: Duration = Duration::from_secs(3);
const DEFAULT_CHECK_EVERY: Duration = Duration::from_secs(3);
/// Fill with silence once the device has delivered this much less than real time.
const MAX_BEHIND_FRAMES: u64 = RATE as u64 / 10;
/// Drop audio once the device has delivered this much more than real time.
const MAX_AHEAD_FRAMES: u64 = RATE as u64 / 5;
/// Never queue more than this much unsent audio if FFmpeg stops reading (30 s ≈ 11.5 MB,
/// generous enough that brief static-screen or loading-screen stalls never drop raw PCM frames
/// and permanently shift audio behind video).
const MAX_PENDING_BYTES: usize = RATE as usize * BYTES_PER_FRAME * 30;

/// How the video input's timestamps start, which decides how the audio is lined up with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAnchor {
    /// The video clock starts when FFmpeg starts processing (ddagrab filter source), so the
    /// audio clock restarts when FFmpeg first starts reading after opening its inputs.
    FfmpegStart,
    /// The video input is a demuxer whose first frame is taken while FFmpeg opens it
    /// (gdigrab, AVFoundation), so audio simply starts when FFmpeg connects.
    InputOpen,
}

#[derive(Clone, Copy, Debug)]
enum Source {
    System,
    Mic,
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Source::System => "game/system audio",
            Source::Mic => "microphone",
        }
    }

    fn open(self) -> Result<PcmCapture, String> {
        match self {
            Source::System => PcmCapture::open_system_loopback(),
            Source::Mic => PcmCapture::open_default_mic(),
        }
    }
}

/// Two listening audio feeds. Dropping this does not stop them; each feed ends by itself when
/// FFmpeg disconnects, never connects, or `stop()` is called.
pub struct AudioFeeds {
    ports: [u16; 2],
    stop: Arc<AtomicBool>,
}

impl AudioFeeds {
    pub fn start(anchor: AudioAnchor) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut ports = [0u16; 2];
        for (i, source) in [Source::System, Source::Mic].into_iter().enumerate() {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            ports[i] = listener.local_addr()?.port();
            let thread_stop = Arc::clone(&stop);
            let spawned = std::thread::Builder::new()
                .name(format!("audio-feed-{i}"))
                .spawn(move || run_feed(listener, source, anchor, &thread_stop));
            if let Err(e) = spawned {
                stop.store(true, Ordering::Relaxed);
                return Err(e);
            }
        }
        Ok(Self { ports, stop })
    }

    /// FFmpeg input arguments for the two streams: input N is game/system audio, N+1 the mic.
    pub fn input_args(&self) -> Vec<String> {
        let mut args = Vec::new();
        for port in self.ports {
            args.extend([
                "-thread_queue_size".into(),
                "2048".into(),
                // Raw PCM needs no probing; this keeps FFmpeg from waiting on it at startup.
                "-probesize".into(),
                "32".into(),
                "-analyzeduration".into(),
                "0".into(),
                "-f".into(),
                "f32le".into(),
                "-ar".into(),
                RATE.to_string(),
                "-ac".into(),
                "2".into(),
                "-i".into(),
                format!("tcp://127.0.0.1:{port}?recv_buffer_size=262144"),
            ]);
        }
        args
    }

    pub fn stop_handle(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.stop)
    }

    pub fn stop(&self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

fn accept_ffmpeg(listener: &TcpListener, stop: &AtomicBool) -> Option<TcpStream> {
    listener.set_nonblocking(true).ok()?;
    let deadline = Instant::now() + ACCEPT_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => return Some(stream),
            Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::Interrupted => {
                if stop.load(Ordering::Relaxed) || Instant::now() >= deadline {
                    return None;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            Err(_) => return None,
        }
    }
}

fn run_feed(listener: TcpListener, source: Source, anchor: AudioAnchor, stop: &AtomicBool) {
    let Some(mut stream) = accept_ffmpeg(&listener, stop) else {
        return;
    };
    drop(listener);
    // Non-blocking TCP avoids Winsock2's fatal `SO_SNDTIMEO` socket-abort behavior: on Windows,
    // when a blocking `send()` with `SO_SNDTIMEO` times out (for example while FFmpeg initializes
    // Vulkan/`libplacebo` or pauses briefly), Winsock leaves the TCP stream in an aborted state
    // and permanently kills audio for the rest of the session. Non-blocking `write()` cleanly
    // returns `WouldBlock` and resumes intact as soon as FFmpeg reads again.
    let _ = stream.set_nonblocking(true);
    let _ = stream.set_nodelay(true);
    let _ = socket2::SockRef::from(&stream).set_send_buffer_size(262_144);

    // The device is opened and read on its own thread, so a slow or stuck open (a permission
    // prompt, a device that is switching) can never stop the paced silence FFmpeg needs.
    let captured = Arc::new(std::sync::Mutex::new(Vec::<f32>::new()));
    let feed_done = Arc::new(AtomicBool::new(false));
    {
        let captured = Arc::clone(&captured);
        let feed_done = Arc::clone(&feed_done);
        let spawned = std::thread::Builder::new()
            .name("audio-capture".into())
            .spawn(move || run_capture(source, &captured, &feed_done));
        if let Err(e) = spawned {
            warn!(
                "Could not start {} capture (recording silence): {e}",
                source.label()
            );
        }
    }
    let _done_guard = SetOnDrop(Arc::clone(&feed_done));

    let accepted_at = Instant::now();
    let mut anchor_at = accepted_at;
    let mut produced: u64 = 0;
    let mut stereo: Vec<f32> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut sent = 0usize;
    let mut stream_bytes: u64 = 0;
    let mut blocked_since: Option<Instant> = None;
    let mut did_startup_reanchor = false;

    loop {
        if stop.load(Ordering::Relaxed) {
            return;
        }
        let now = Instant::now();
        stereo.clear();
        if let Ok(mut buf) = captured.lock() {
            std::mem::swap(&mut *buf, &mut stereo);
        }
        if matches!(source, Source::Mic) {
            send_to_voice_tap(&stereo);
        }
        let mut new_frames = (stereo.len() / 2) as u64;

        // Keep the stream on the wall clock: fill gaps (loopback delivers nothing while the PC
        // is silent) and trim a device that runs fast.
        let expected = (now.duration_since(anchor_at).as_secs_f64() * f64::from(RATE)) as u64;
        let total = produced + new_frames;
        if total + MAX_BEHIND_FRAMES < expected {
            let pad = (expected - total) as usize;
            stereo.resize(stereo.len() + pad * 2, 0.0);
            new_frames += pad as u64;
        } else if total > expected + MAX_AHEAD_FRAMES {
            let drop_frames = ((total - expected) as usize).min(stereo.len() / 2);
            stereo.drain(..drop_frames * 2);
            new_frames -= drop_frames as u64;
        }
        produced += new_frames;
        pending.reserve(stereo.len() * 4);
        for s in &stereo {
            pending.extend_from_slice(&s.to_le_bytes());
        }

        // Send what FFmpeg will take without blocking for long.
        while sent < pending.len() {
            match stream.write(&pending[sent..]) {
                Ok(0) => return,
                Ok(n) => {
                    sent += n;
                    stream_bytes += n as u64;
                    if let Some(since) = blocked_since.take() {
                        let restarted = !did_startup_reanchor
                            && anchor == AudioAnchor::FfmpegStart
                            && since.duration_since(accepted_at) < Duration::from_secs(3)
                            && since.elapsed() >= Duration::from_millis(50);
                        if restarted {
                            // FFmpeg just started reading after opening its inputs: that moment
                            // is time zero for the ddagrab video, so start the audio clock there
                            // and drop what queued up while it was opening (once per feed).
                            did_startup_reanchor = true;
                            anchor_at = Instant::now();
                            produced = 0;
                            drop_unsent(&mut pending, &mut sent, stream_bytes, usize::MAX);
                        }
                    }
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
                    blocked_since.get_or_insert(now);
                    break;
                }
                // FFmpeg closed the connection: the capture ended.
                Err(e) => {
                    warn!("Audio feed ({}) disconnected: {e}", source.label());
                    return;
                }
            }
        }
        let unsent = pending.len() - sent;
        if unsent > MAX_PENDING_BYTES {
            // FFmpeg fell seconds behind; drop a single clean chunk down to half capacity instead
            // of micro-dropping 1-2 ms every 10 ms (which causes metallic/robotic distortion).
            let target = MAX_PENDING_BYTES / 2;
            drop_unsent(&mut pending, &mut sent, stream_bytes, unsent - target);
        }
        if sent == pending.len() {
            pending.clear();
            sent = 0;
        } else if sent > 64 * 1024 {
            pending.drain(..sent);
            sent = 0;
        }

        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Sets the flag when the feed ends, so its capture thread closes the device and exits.
struct SetOnDrop(Arc<AtomicBool>);

impl Drop for SetOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Opens, reads and converts one audio device to 48 kHz stereo, appending to `out`, and follows
/// default-device changes and mic privacy mode until `done` is set.
fn run_capture(source: Source, out: &std::sync::Mutex<Vec<f32>>, done: &AtomicBool) {
    let mut capture: Option<PcmCapture> = None;
    let mut next_open = Instant::now();
    let mut next_default_check = next_open + DEFAULT_CHECK_EVERY;
    let mut open_failed_logged = false;
    let mut converter = Converter::new(RATE, 2);
    let mut raw: Vec<f32> = Vec::new();
    let mut stereo: Vec<f32> = Vec::new();
    while !done.load(Ordering::Relaxed) {
        let now = Instant::now();
        let muted = matches!(source, Source::Mic) && MIC_MUTED.load(Ordering::Relaxed);
        if muted {
            capture = None;
        } else if capture.is_none() && now >= next_open {
            match source.open() {
                Ok(c) => {
                    info!(
                        "Recording {} at {} Hz, {} ch",
                        source.label(),
                        c.sample_rate(),
                        c.channels()
                    );
                    converter = Converter::new(c.sample_rate(), c.channels());
                    capture = Some(c);
                    open_failed_logged = false;
                    next_default_check = Instant::now() + DEFAULT_CHECK_EVERY;
                }
                Err(e) => {
                    // Log once per outage so a missing device can't grow the log.
                    if !open_failed_logged {
                        warn!("Could not open {} (recording silence): {e}", source.label());
                        open_failed_logged = true;
                    }
                    next_open = Instant::now() + REOPEN_DELAY;
                }
            }
        }
        if let Some(c) = capture.as_mut() {
            raw.clear();
            let mut lost = c.read_into(&mut raw).is_err();
            if !lost && now >= next_default_check {
                next_default_check = now + DEFAULT_CHECK_EVERY;
                lost = c.default_changed();
            }
            if lost {
                info!("Switching {} to the current default device", source.label());
                capture = None;
                next_open = now;
            } else {
                stereo.clear();
                converter.process(&raw, &mut stereo);
                if !stereo.is_empty() {
                    if let Ok(mut buf) = out.lock() {
                        buf.extend_from_slice(&stereo);
                        // The feed takes this every 10 ms; never hold more than a second.
                        let max = RATE as usize * 2;
                        if buf.len() > max {
                            let extra = buf.len() - max;
                            buf.drain(..extra);
                        }
                    }
                }
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Drops up to `max_bytes` (rounded up to whole frames) of queued, unsent audio while keeping the
/// byte stream aligned to frames: the rest of a partly sent frame is always kept.
fn drop_unsent(pending: &mut Vec<u8>, sent: &mut usize, stream_bytes: u64, max_bytes: usize) {
    let partial =
        (BYTES_PER_FRAME - (stream_bytes % BYTES_PER_FRAME as u64) as usize) % BYTES_PER_FRAME;
    let from = (*sent + partial).min(pending.len());
    let droppable = pending.len() - from;
    let count = max_bytes
        .div_ceil(BYTES_PER_FRAME)
        .saturating_mul(BYTES_PER_FRAME)
        .min(droppable);
    pending.drain(from..from + count);
    pending.drain(..*sent);
    *sent = 0;
}

/// Converts interleaved float audio of any rate and channel count to 48 kHz stereo.
struct Converter {
    channels: usize,
    step: f64,
    pos: f64,
    buf: Vec<[f32; 2]>,
}

impl Converter {
    fn new(rate: u32, channels: u16) -> Self {
        Self {
            channels: usize::from(channels.max(1)),
            step: f64::from(rate.max(1)) / f64::from(RATE),
            pos: 0.0,
            buf: Vec::new(),
        }
    }

    fn downmix(frame: &[f32]) -> [f32; 2] {
        let at = |i: usize| frame.get(i).copied().unwrap_or(0.0);
        let (l, r) = match frame.len() {
            1 => (at(0), at(0)),
            2 => (at(0), at(1)),
            // Quad: FL FR BL BR.
            4 => (at(0) + 0.5 * at(2), at(1) + 0.5 * at(3)),
            // 3.0 / 5.x / 7.x: FL FR FC [LFE] BL BR [SL SR].
            n => {
                let c = 0.707 * at(2);
                let (bl, br) = if n >= 6 { (at(4), at(5)) } else { (0.0, 0.0) };
                let (sl, sr) = if n >= 8 { (at(6), at(7)) } else { (0.0, 0.0) };
                (at(0) + c + 0.5 * (bl + sl), at(1) + c + 0.5 * (br + sr))
            }
        };
        [l.clamp(-1.0, 1.0), r.clamp(-1.0, 1.0)]
    }

    fn process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        let frames = input.chunks_exact(self.channels).map(Self::downmix);
        if (self.step - 1.0).abs() < f64::EPSILON {
            for [l, r] in frames {
                out.extend_from_slice(&[l, r]);
            }
            return;
        }
        // Linear resampling; `pos` is the read position within `buf`.
        self.buf.extend(frames);
        while self.pos + 1.0 < self.buf.len() as f64 {
            let i = self.pos as usize;
            let t = (self.pos - i as f64) as f32;
            let (a, b) = (self.buf[i], self.buf[i + 1]);
            out.push(a[0] + (b[0] - a[0]) * t);
            out.push(a[1] + (b[1] - a[1]) * t);
            self.pos += self.step;
        }
        let used = (self.pos as usize).min(self.buf.len());
        self.buf.drain(..used);
        self.pos -= used as f64;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dropping_unsent_audio_keeps_frames_aligned() {
        let mut pending: Vec<u8> = (0..40).collect();
        // 3 bytes of a frame already went out: the other 5 must stay.
        let mut sent = 3;
        drop_unsent(&mut pending, &mut sent, 3, usize::MAX);
        assert_eq!(pending, vec![3, 4, 5, 6, 7]);
        assert_eq!(sent, 0);

        let mut pending: Vec<u8> = (0..40).collect();
        let mut sent = 8;
        drop_unsent(&mut pending, &mut sent, 8, 9);
        assert_eq!(pending, (24..40).collect::<Vec<u8>>());
    }

    #[test]
    fn mono_is_duplicated_and_rate_kept() {
        let mut c = Converter::new(48_000, 1);
        let mut out = Vec::new();
        c.process(&[0.25, -0.5], &mut out);
        assert_eq!(out, vec![0.25, 0.25, -0.5, -0.5]);
    }

    #[test]
    fn resampling_44k_to_48k_keeps_duration() {
        let mut c = Converter::new(44_100, 2);
        let mut out = Vec::new();
        for _ in 0..10 {
            c.process(&vec![0.1; 4_410 * 2], &mut out);
        }
        let frames = out.len() / 2;
        assert!((47_900..=48_000).contains(&frames), "{frames}");
        assert!(out.iter().all(|s| (s - 0.1).abs() < 1e-6));
    }

    #[test]
    fn surround_downmix_stays_in_range() {
        let mixed = Converter::downmix(&[1.0, 1.0, 1.0, 1.0, 1.0, 1.0]);
        assert_eq!(mixed, [1.0, 1.0]);
        assert_eq!(Converter::downmix(&[0.2, 0.0, 0.0, 0.0]), [0.2, 0.0]);
    }

    #[test]
    fn feeds_send_paced_silence_and_stop_on_disconnect() {
        // No audio device in CI: the feed must still deliver wall-clock silence.
        let feeds = AudioFeeds::start(AudioAnchor::InputOpen).expect("listen");
        let port = feeds.ports[0];
        let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect");
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
        std::thread::sleep(Duration::from_millis(400));
        let mut total = 0usize;
        let mut buf = [0u8; 65536];
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(300) {
            match std::io::Read::read(&mut conn, &mut buf) {
                Ok(0) => break,
                Ok(n) => total += n,
                Err(_) => break,
            }
        }
        // Around 0.4-0.7 s of stereo float audio arrived.
        assert!(total > 48_000 * 8 / 4, "only {total} bytes");
        feeds.stop();
    }

    #[test]
    fn feeds_survive_reader_stall_without_aborting_tcp_socket() {
        // Simulates FFmpeg pausing reads during Vulkan/libplacebo startup until the TCP send
        // buffer completely fills: non-blocking writes must return WouldBlock and resume cleanly
        // (regression test for Winsock2 SO_SNDTIMEO aborting the socket and causing silent clips).
        let feeds = AudioFeeds::start(AudioAnchor::FfmpegStart).expect("listen");
        let port = feeds.ports[0];
        let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect");
        let _ = socket2::SockRef::from(&conn).set_recv_buffer_size(16_384);
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        // Stall reader for 1.5s (> 576 KB of 48kHz stereo f32 PCM, overflowing the TCP buffers).
        std::thread::sleep(Duration::from_millis(1500));

        // Drain queued data and verify audio keeps streaming continuously afterward (not EOF).
        let mut buf = [0u8; 65536];
        let mut after_resume = 0usize;
        let started = Instant::now();
        while started.elapsed() < Duration::from_millis(600) {
            match std::io::Read::read(&mut conn, &mut buf) {
                Ok(0) => panic!("audio feed prematurely closed TCP socket after reader stall"),
                Ok(n) => after_resume += n,
                Err(_) => break,
            }
        }
        assert!(
            after_resume > 48_000 * 8 / 2,
            "expected continuous audio after stall, got only {after_resume} bytes"
        );
        feeds.stop();
    }
}
