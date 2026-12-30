//! Feeds separated Game, Voice Chat, System, and Microphone audio into the capture FFmpeg process.
//!
//! FFmpeg's screen inputs (ddagrab, gfxcapture, gdigrab, AVFoundation) carry no app sound, so the
//! daemon captures audio itself (WASAPI + per-process Application Loopback on Windows, Core Audio
//! on macOS) and streams 4 raw 48 kHz stereo float PCM feeds over loopback TCP (`Game`, `Voice`,
//! `System`, `Mic`).
//!
//! On Windows 10 20348+ / Windows 11, WASAPI Application Loopback cleanly isolates:
//! - **Game Audio**: active fullscreen game process tree (`INCLUDE_TARGET_PROCESS_TREE`)
//! - **Voice Chat**: talking apps matching `config.audio.voice_apps` (`INCLUDE_TARGET_PROCESS_TREE`)
//! - **System Audio**: everything else (`EXCLUDE_TARGET_PROCESS_TREE` when one tree is active, or
//!   active non-game/non-voice render audio sessions when both Game and Voice Chat run simultaneously)
//! - **Microphone**: remembered capture endpoint, shared with the wake-word listener
//!
//! Each feed keeps its stream paced to the wall clock (silence fills gaps)
//! and exits cleanly once FFmpeg disconnects or `stop()` is called.

use std::collections::HashMap;
use std::io::{ErrorKind, Write};
use std::net::{Ipv4Addr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};
use tracing::{info, warn};

#[cfg(target_os = "macos")]
use truongclips_platform_mac::audio_capture::{
    active_audio_session_roots, exe_matches_app_list, find_matching_process_roots,
    resolve_process_tree_root, supports_multi_exclude, PcmCapture,
};
#[cfg(not(target_os = "macos"))]
use truongclips_platform_win::wasapi_capture::{
    active_audio_session_roots, exe_matches_app_list, find_matching_process_roots,
    resolve_process_tree_root, supports_multi_exclude, PcmCapture,
};

/// Privacy mode: when set, the microphone device is closed and the mic track carries silence.
static LAST_MIC_PACKET: AtomicU64 = AtomicU64::new(0);
pub fn mic_missing() -> bool {
    !MIC_MUTED.load(Ordering::Relaxed)
        && chime_gate_now_ms().saturating_sub(LAST_MIC_PACKET.load(Ordering::Relaxed)) > 10_000
}

/// Used only at capture recovery. Never log sample data or device names.
#[cfg(all(windows, target_arch = "x86_64"))]
pub(crate) fn mic_packet_age_ms() -> Option<u64> {
    let at = LAST_MIC_PACKET.load(Ordering::Relaxed);
    (at != 0 && !MIC_MUTED.load(Ordering::Relaxed)).then(|| chime_gate_now_ms().saturating_sub(at))
}
static MIC_MUTED: AtomicBool = AtomicBool::new(false);

pub fn set_mic_muted(muted: bool) {
    MIC_MUTED.store(muted, Ordering::Relaxed);
}

mod microphone;
pub use microphone::{active_mic_id, init_mic, retry_mic, set_mic_device_id};

/// Active fullscreen game PID reported by the daemon watcher (`0` = no fullscreen game active).
static ACTIVE_GAME_PID: AtomicU32 = AtomicU32::new(0);

pub fn set_active_game_pid(pid: u32) {
    let prev = ACTIVE_GAME_PID.swap(pid, Ordering::Relaxed);
    if prev != pid {
        invalidate_routing_cache();
    }
}

/// Configured voice chat application tokens (e.g. `Discord`, `TeamSpeak`, `Mumble`, `Vesktop`).
static VOICE_APPS: OnceLock<Mutex<Vec<String>>> = OnceLock::new();

fn voice_apps_slot() -> &'static Mutex<Vec<String>> {
    VOICE_APPS.get_or_init(|| {
        Mutex::new(vec![
            "Discord".into(),
            "Vesktop".into(),
            "TeamSpeak".into(),
            "ts3client".into(),
            "ts5client".into(),
            "Mumble".into(),
            "Slack".into(),
            "Zoom".into(),
            "ms-teams".into(),
            "Guilded".into(),
        ])
    })
}

pub fn set_voice_apps(apps: Vec<String>) {
    if let Ok(mut slot) = voice_apps_slot().lock() {
        if *slot != apps {
            *slot = apps;
            drop(slot);
            invalidate_routing_cache();
        }
    }
}

/// Returns `true` if `exe_or_name` matches any configured voice chat app (used so a fullscreen
/// voice app window is never misclassified as the active game).
pub fn is_voice_app_exe(exe_or_name: &str) -> bool {
    voice_apps_slot()
        .lock()
        .map(|apps| exe_matches_app_list(exe_or_name, &apps))
        .unwrap_or(false)
}

/// Set if Windows rejects process loopback with an unsupported-OS error so System falls back to
/// full loopback instead of dropping desktop sound on older Windows 10 (< 20348) builds.
static PROCESS_LOOPBACK_DISABLED: AtomicBool = AtomicBool::new(false);

/// Monotonic epoch + millisecond deadline during which TruongClips itself is playing a UI/action
/// chime. Used by `System Audio` ONLY when the active OS loopback mode cannot natively exclude
/// our own chime process (e.g., Windows single-PID exclude when Discord or a game occupies the
/// sole exclude slot, or macOS `afplay` child process). Game Audio, Voice Chat, and Mic are never
/// gated.
static CHIME_GATE_EPOCH: OnceLock<Instant> = OnceLock::new();
static CHIME_GATE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

fn chime_gate_now_ms() -> u64 {
    let epoch = CHIME_GATE_EPOCH.get_or_init(Instant::now);
    epoch.elapsed().as_millis() as u64
}

pub fn notify_chime_playing(duration: Duration) {
    let now_ms = chime_gate_now_ms();
    let until_ms = now_ms.saturating_add(duration.as_millis() as u64);
    CHIME_GATE_UNTIL_MS.fetch_max(until_ms, Ordering::Relaxed);
}

fn is_chime_gate_active() -> bool {
    let until = CHIME_GATE_UNTIL_MS.load(Ordering::Relaxed);
    until > 0 && chime_gate_now_ms() < until
}

/// Smoothly attenuates interleaved stereo PCM to zero while `active` is true (15 ms linear ramp
/// down/up) so gating out a chime never causes clicks or pops.
struct ChimeGate {
    gain: f32,
}

impl Default for ChimeGate {
    fn default() -> Self {
        Self { gain: 1.0 }
    }
}

impl ChimeGate {
    fn apply(&mut self, stereo: &mut [f32], active: bool) {
        let target = if active { 0.0f32 } else { 1.0f32 };
        if (self.gain - target).abs() < 1e-5 {
            if target == 0.0 {
                stereo.fill(0.0);
            }
            return;
        }
        // 15 ms ramp at 48 kHz = 720 frames.
        let step = 1.0f32 / 720.0;
        for frame in stereo.chunks_exact_mut(2) {
            if self.gain > target {
                self.gain = (self.gain - step).max(target);
            } else if self.gain < target {
                self.gain = (self.gain + step).min(target);
            }
            frame[0] *= self.gain;
            frame[1] *= self.gain;
        }
    }
}

type VoiceTap = Mutex<Option<std::sync::mpsc::SyncSender<Vec<f32>>>>;
/// Where a copy of the microphone audio goes while the wake phrase listener runs.
static VOICE_TAP: VoiceTap = Mutex::new(None);
/// Lock-free fast-path gate so disabled wake-word triggers zero mutex locking at 100 Hz.
static VOICE_TAP_ACTIVE: AtomicBool = AtomicBool::new(false);

pub fn set_voice_tap(tap: Option<std::sync::mpsc::SyncSender<Vec<f32>>>) {
    let active = tap.is_some();
    if let Ok(mut slot) = VOICE_TAP.lock() {
        *slot = tap;
    }
    VOICE_TAP_ACTIVE.store(active, Ordering::Release);
}

// Several capture workers can overlap during a restart or full-session recording.
// Keep one live producer for the recognizer. A disconnected/stalled producer
// loses its lease so another feed can pick up without restarting recognition.
#[derive(Default)]
struct MicLease(Option<(std::thread::ThreadId, Instant)>);
impl MicLease {
    fn accepts(&mut self, id: std::thread::ThreadId, now: Instant) -> bool {
        if self.0.is_some_and(|(owner, last)| {
            owner != id && now.saturating_duration_since(last) < Duration::from_millis(150)
        }) {
            return false;
        }
        self.0 = Some((id, now));
        true
    }
}
static MIC_LEASE: Mutex<MicLease> = Mutex::new(MicLease(None));
fn send_to_voice_tap(stereo: &[f32]) {
    if stereo.is_empty() || !VOICE_TAP_ACTIVE.load(Ordering::Acquire) {
        return;
    }
    if !MIC_LEASE
        .lock()
        .is_ok_and(|mut lease| lease.accepts(std::thread::current().id(), Instant::now()))
    {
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
const ACCEPT_TIMEOUT: Duration = Duration::from_secs(8);
const REOPEN_DELAY: Duration = Duration::from_secs(3);
const DEFAULT_CHECK_EVERY: Duration = Duration::from_secs(3);
const ROUTING_REFRESH_EVERY: Duration = Duration::from_millis(1500);
const OTHER_SESSION_RETENTION: Duration = Duration::from_secs(30);
/// Consecutive empty 10 ms ticks before treating an idle loopback stream as silent and padding
/// directly to wall-clock `expected` (4 ticks = 40 ms: safely above 10–30 ms USB/Bluetooth
/// capture packet cadences so active mics never stutter, while keeping silent loopback feeds at
/// 0 ms lag relative to the microphone so audio resumption never creates a slapback echo).
const SILENCE_TICKS_BEFORE_PAD: u32 = 4;
/// Fill with silence once an active device has delivered this much less than real time (50 ms).
const MAX_BEHIND_FRAMES: u64 = RATE as u64 / 20;
/// Drop audio once the device has delivered this much more than real time (100 ms).
const MAX_AHEAD_FRAMES: u64 = RATE as u64 / 10;
/// Never queue more than this much unsent audio if FFmpeg stops reading (30 s ≈ 11.5 MB,
/// generous enough that brief static-screen or loading-screen stalls never drop raw PCM frames
/// and permanently shift audio behind video).
const MAX_PENDING_BYTES: usize = RATE as usize * BYTES_PER_FRAME * 30;
/// Hold extended backpressure in the feed queue to keep the socket small.
const SOCKET_BUFFER_BYTES: usize = 16_384;
/// Enough silence to probe a raw stereo f32 input before FFmpeg requests
/// the first video frame. All four feeds account for these same 21.3 ms.
const PROBE_FRAMES: usize = 1024;
const STARTUP_WINDOW: Duration = Duration::from_secs(5);

/// How the `System Audio` feed captures non-game, non-voice desktop audio without overlap.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum SystemCaptureMode {
    /// Neither a game nor a voice app is isolated (or process loopback isn't supported):
    /// capture the full default render loopback.
    #[default]
    FullSystemLoopback,
    /// Exclude one or more isolated process trees natively in a single stream (1 tree on Windows
    /// WASAPI; arbitrarily many trees simultaneously on macOS Core Audio `CATapDescription`).
    ExcludeTrees(Vec<u32>),
    /// Multiple trees are isolated on an OS that only supports single-PID exclusion (Windows):
    /// capture each active non-game, non-voice render audio session root directly.
    IncludeOtherRoots(Vec<u32>),
}

/// Synchronized audio routing snapshot shared by Game, Voice, and System capture threads so all
/// three switch targets together without transient double-capture windows.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct RoutingSnapshot {
    game_root: Option<u32>,
    voice_roots: Vec<u32>,
    system_mode: SystemCaptureMode,
}

struct RoutingCache {
    snapshot: Arc<RoutingSnapshot>,
    refreshed_at: Option<Instant>,
    recent_other_roots: HashMap<u32, Instant>,
}

static ROUTING_CACHE: OnceLock<Mutex<RoutingCache>> = OnceLock::new();
/// Single-flight guard preventing 3 concurrent 10 ms audio threads from stampeding into parallel
/// full OS process snapshots when the 1.5 s routing cache TTL expires.
static ROUTING_REFRESHING: AtomicBool = AtomicBool::new(false);

fn routing_cache() -> &'static Mutex<RoutingCache> {
    ROUTING_CACHE.get_or_init(|| {
        Mutex::new(RoutingCache {
            snapshot: Arc::new(RoutingSnapshot::default()),
            refreshed_at: None,
            recent_other_roots: HashMap::new(),
        })
    })
}

fn invalidate_routing_cache() {
    if let Ok(mut cache) = routing_cache().lock() {
        cache.refreshed_at = None;
    }
}

fn compute_routing_snapshot(
    game_root: Option<u32>,
    mut voice_roots: Vec<u32>,
    active_other_roots: Vec<u32>,
    self_pid: Option<u32>,
    process_loopback_disabled: bool,
    multi_exclude: bool,
) -> RoutingSnapshot {
    if process_loopback_disabled {
        return RoutingSnapshot {
            game_root: None,
            voice_roots: Vec::new(),
            system_mode: SystemCaptureMode::FullSystemLoopback,
        };
    }

    voice_roots.sort_unstable();
    voice_roots.dedup();
    // Never assign the same root PID to both Game and Voice.
    let game_root = game_root.filter(|g| !voice_roots.contains(g));

    let mut isolated: Vec<u32> = Vec::new();
    if let Some(g) = game_root {
        isolated.push(g);
    }
    isolated.extend_from_slice(&voice_roots);

    let system_mode = match isolated.as_slice() {
        [] => match self_pid {
            // Natively exclude TruongClips daemon itself so action chimes never bleed into clips
            // even while capturing 100% of desktop audio.
            Some(pid) if pid != 0 => SystemCaptureMode::ExcludeTrees(vec![pid]),
            _ => SystemCaptureMode::FullSystemLoopback,
        },
        [single] => {
            if multi_exclude {
                let mut ex = vec![*single];
                if let Some(pid) = self_pid.filter(|&p| p != 0 && p != *single) {
                    ex.push(pid);
                }
                SystemCaptureMode::ExcludeTrees(ex)
            } else {
                SystemCaptureMode::ExcludeTrees(vec![*single])
            }
        }
        _ if multi_exclude => {
            let mut ex = isolated;
            if let Some(pid) = self_pid.filter(|&p| p != 0 && !ex.contains(&p)) {
                ex.push(pid);
            }
            SystemCaptureMode::ExcludeTrees(ex)
        }
        _ => {
            let mut others: Vec<u32> = active_other_roots
                .into_iter()
                .filter(|pid| !isolated.contains(pid) && Some(*pid) != self_pid)
                .collect();
            others.sort_unstable();
            others.dedup();
            others.truncate(4);
            SystemCaptureMode::IncludeOtherRoots(others)
        }
    };

    RoutingSnapshot {
        game_root,
        voice_roots,
        system_mode,
    }
}

struct ClearOnDrop(&'static AtomicBool);
impl Drop for ClearOnDrop {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

fn current_routing_snapshot() -> Arc<RoutingSnapshot> {
    let now = Instant::now();
    let (cached_snap, stale, candidate_recent): (Arc<RoutingSnapshot>, bool, Vec<u32>) = {
        if let Ok(cache) = routing_cache().lock() {
            let fresh = cache
                .refreshed_at
                .is_some_and(|t| now.duration_since(t) < ROUTING_REFRESH_EVERY);
            if fresh {
                return Arc::clone(&cache.snapshot);
            }
            let recent = cache
                .recent_other_roots
                .iter()
                .filter(|(_, seen_at)| now.duration_since(**seen_at) <= OTHER_SESSION_RETENTION)
                .map(|(&pid, _)| pid)
                .collect();
            (Arc::clone(&cache.snapshot), true, recent)
        } else {
            (Arc::new(RoutingSnapshot::default()), true, Vec::new())
        }
    };
    if !stale {
        return cached_snap;
    }
    // Single-flight: if another audio thread is already refreshing OS process snapshots, keep
    // serving the last `Arc<RoutingSnapshot>` without blocking real-time audio capture.
    if ROUTING_REFRESHING
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
        .is_err()
    {
        return cached_snap;
    }
    let _refresh_guard = ClearOnDrop(&ROUTING_REFRESHING);

    let disabled = PROCESS_LOOPBACK_DISABLED.load(Ordering::Relaxed);
    let voice_apps = voice_apps_slot()
        .lock()
        .map(|v| v.clone())
        .unwrap_or_default();
    let raw_game_pid = ACTIVE_GAME_PID.load(Ordering::Relaxed);

    let (game_root, voice_roots, active_others, alive_recent) = if disabled {
        (None, Vec::new(), Vec::new(), Vec::new())
    } else {
        let v_roots = find_matching_process_roots(&voice_apps);
        let g_root = if raw_game_pid != 0 {
            resolve_process_tree_root(raw_game_pid).filter(|r| !v_roots.contains(r))
        } else {
            None
        };
        let mut isolated = Vec::new();
        if let Some(g) = g_root {
            isolated.push(g);
        }
        isolated.extend_from_slice(&v_roots);
        let others = if isolated.len() >= 2 && !supports_multi_exclude() {
            active_audio_session_roots(&isolated)
        } else {
            Vec::new()
        };
        // Check liveness of previously active non-game/non-voice apps OFF the routing_cache lock.
        let alive: Vec<u32> = if isolated.len() >= 2 && !supports_multi_exclude() {
            candidate_recent
                .into_iter()
                .filter(|&pid| {
                    g_root != Some(pid)
                        && !v_roots.contains(&pid)
                        && (others.contains(&pid) || resolve_process_tree_root(pid).is_some())
                })
                .collect()
        } else {
            Vec::new()
        };
        (g_root, v_roots, others, alive)
    };

    if let Ok(mut cache) = routing_cache().lock() {
        for &pid in &active_others {
            cache.recent_other_roots.insert(pid, now);
        }
        cache.recent_other_roots.retain(|&pid, seen_at| {
            now.duration_since(*seen_at) <= OTHER_SESSION_RETENTION
                && game_root != Some(pid)
                && !voice_roots.contains(&pid)
                && (active_others.contains(&pid) || alive_recent.contains(&pid))
        });
        let retained_others: Vec<u32> = cache.recent_other_roots.keys().copied().collect();
        let snap = Arc::new(compute_routing_snapshot(
            game_root,
            voice_roots,
            retained_others,
            Some(std::process::id()),
            disabled,
            supports_multi_exclude(),
        ));
        cache.snapshot = Arc::clone(&snap);
        cache.refreshed_at = Some(now);
        snap
    } else {
        Arc::new(compute_routing_snapshot(
            game_root,
            voice_roots,
            active_others,
            Some(std::process::id()),
            disabled,
            supports_multi_exclude(),
        ))
    }
}

/// How the video input's timestamps start, which decides how the audio is lined up with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioAnchor {
    /// D3D filter sources signal the first frame after FFmpeg opens all four PCM inputs.
    FfmpegStart,
    /// The video input is a demuxer whose first frame is taken while FFmpeg opens it
    /// (gdigrab, AVFoundation), so audio simply starts when FFmpeg connects.
    InputOpen,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Source {
    Game,
    Voice,
    System,
    Mic,
}

/// Reuse the packets already passing through the recorder. Store only
/// a short deadline. Mic and chat can be routed to unrelated devices.
#[derive(Default)]
struct OutputActivity(AtomicU64);
static OUTPUT_ACTIVITY: OutputActivity = OutputActivity(AtomicU64::new(0));

impl OutputActivity {
    fn observe(&self, source: Source, stereo: &[f32], now_ms: u64) {
        if matches!(source, Source::Game | Source::System)
            && stereo
                .chunks_exact(2)
                .step_by(16)
                .any(|p| p[0].abs().max(p[1].abs()) > 0.002)
        {
            self.0.store(now_ms.saturating_add(250), Ordering::Relaxed);
        }
    }

    fn recent(&self, now_ms: u64) -> bool {
        now_ms < self.0.load(Ordering::Relaxed)
    }
}

pub(crate) fn output_active() -> bool {
    cfg!(windows) && OUTPUT_ACTIVITY.recent(chime_gate_now_ms())
}

impl Source {
    fn label(self) -> &'static str {
        match self {
            Source::Game => "game audio",
            Source::Voice => "voice chat audio",
            Source::System => "system audio",
            Source::Mic => "microphone",
        }
    }
}

/// Shared origin of media PTS zero, published just once per capture worker.
#[derive(Clone, Default)]
pub struct MediaClock(Arc<OnceLock<Instant>>, #[cfg(test)] Arc<AtomicBool>);

impl MediaClock {
    #[cfg(test)]
    pub(crate) fn with_origin(origin: Instant) -> Self {
        Self(Arc::new(OnceLock::from(origin)), Default::default())
    }

    #[cfg(all(test, windows, target_arch = "x86_64"))]
    pub(crate) fn enable_sync_fixture(&self) {
        self.1.store(true, Ordering::Release);
    }

    pub fn origin(&self) -> Option<Instant> {
        self.0.get().copied()
    }

    pub(crate) fn start(&self) -> Instant {
        *self.0.get_or_init(Instant::now)
    }
}

/// Four listening audio feeds (`Game`, `Voice Chat`, `System`, `Microphone`). Dropping this does
/// not stop them; each feed ends by itself when FFmpeg disconnects, never connects, or `stop()` is
/// called.
pub struct AudioFeeds {
    ports: [u16; 4],
    stop: Arc<AtomicBool>,
    clock: MediaClock,
}

impl AudioFeeds {
    pub fn start(anchor: AudioAnchor) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let shared_clock = MediaClock::default();
        let mut ports = [0u16; 4];
        for (i, source) in [Source::Game, Source::Voice, Source::System, Source::Mic]
            .into_iter()
            .enumerate()
        {
            let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
            ports[i] = listener.local_addr()?.port();
            let thread_stop = Arc::clone(&stop);
            let thread_clock = shared_clock.clone();
            let spawned = std::thread::Builder::new()
                .name(format!("audio-feed-{i}"))
                .spawn(move || run_feed(listener, source, anchor, &thread_clock, &thread_stop));
            if let Err(e) = spawned {
                stop.store(true, Ordering::Relaxed);
                return Err(e);
            }
        }
        Ok(Self {
            ports,
            stop,
            clock: shared_clock,
        })
    }

    pub fn media_clock(&self) -> MediaClock {
        self.clock.clone()
    }

    /// The first video frame writes a single metadata record to the worker's stdout.
    /// Keep this off the supervisor thread even when a display takes seconds to open.
    pub fn watch_video_start(&self, mut pipe: std::process::ChildStdout) {
        let clock = self.clock.clone();
        let result = std::thread::Builder::new()
            .name("video-clock".into())
            .spawn(move || {
                use std::io::Read;
                if pipe.read_exact(&mut [0u8; 1]).is_ok() {
                    clock.start();
                }
            });
        if let Err(err) = result {
            warn!("Cannot watch first video frame: {err}");
            self.clock.start();
        }
    }

    /// FFmpeg input arguments for the four streams in order:
    /// `N`: Game Audio, `N+1`: Voice Chat, `N+2`: System Audio, `N+3`: Microphone.
    pub fn input_args(&self) -> Vec<String> {
        let use_input_tqs = ffmpeg_supports_input_thread_queue_size();
        let mut args = Vec::new();
        for port in self.ports {
            if use_input_tqs {
                args.extend(["-thread_queue_size".into(), "2048".into()]);
            }
            args.extend([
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
                format!("tcp://127.0.0.1:{port}?recv_buffer_size={SOCKET_BUFFER_BYTES}"),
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

/// FFmpeg 9.1 removed `-thread_queue_size` as a demuxer/input option (keeping it only on the
/// muxer/output side), so passing it before `-i` aborts FFmpeg immediately with exit code 234.
/// Detect once per process whether the located FFmpeg still accepts input `-thread_queue_size`.
fn parse_supports_input_thread_queue_size(help_output: &str) -> bool {
    help_output.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.contains("-thread_queue_size") && lower.contains("demuxer")
    })
}

fn ffmpeg_supports_input_thread_queue_size() -> bool {
    if cfg!(test) {
        return false;
    }
    static SUPPORTS_INPUT_TQS: OnceLock<bool> = OnceLock::new();
    *SUPPORTS_INPUT_TQS.get_or_init(|| {
        let Some(ffmpeg) = truongclips_media::locate_binary("ffmpeg") else {
            return false;
        };
        let args = [
            std::ffi::OsString::from("-hide_banner"),
            std::ffi::OsString::from("-h"),
            std::ffi::OsString::from("long"),
        ];
        match truongclips_media::run_binary_cancellable(
            &ffmpeg,
            &args,
            Duration::from_secs(5),
            None,
            512 * 1024,
            64 * 1024,
        ) {
            Ok((_, stdout, stderr)) => {
                let text = format!(
                    "{}\n{}",
                    String::from_utf8_lossy(&stdout),
                    String::from_utf8_lossy(&stderr)
                );
                parse_supports_input_thread_queue_size(&text)
            }
            Err(_) => false,
        }
    })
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

fn run_feed(
    listener: TcpListener,
    source: Source,
    anchor: AudioAnchor,
    shared_clock: &MediaClock,
    stop: &AtomicBool,
) {
    let Some(mut stream) = accept_ffmpeg(&listener, stop) else {
        return;
    };
    drop(listener);
    // Non-blocking TCP avoids Winsock2's fatal `SO_SNDTIMEO` socket-abort behavior: on Windows,
    // when a blocking `send()` with `SO_SNDTIMEO` times out (for example while FFmpeg initializes
    // Vulkan/`libplacebo` or pauses briefly), Winsock leaves the TCP stream in an aborted state
    // and permanently kills audio for the rest of the session. Non-blocking `write()` cleanly
    // returns `WouldBlock` and resumes intact as soon as FFmpeg reads again.
    let _ = stream.set_nodelay(true);
    let _ = socket2::SockRef::from(&stream).set_send_buffer_size(SOCKET_BUFFER_BYTES);

    // The device is opened and read on its own thread, so a slow or stuck open (a permission
    // prompt, a device that is switching) can never stop the paced silence FFmpeg needs.
    let captured = Arc::new(Mutex::new(Vec::<f32>::new()));
    let feed_done = Arc::new(AtomicBool::new(false));
    if !cfg!(test) {
        let captured = Arc::clone(&captured);
        let feed_done = Arc::clone(&feed_done);
        let spawned = std::thread::Builder::new()
            .name(format!("audio-cap-{}", source.label()))
            .spawn(move || run_capture(source, &captured, &feed_done));
        if let Err(e) = spawned {
            warn!(
                "Could not start {} capture (recording silence): {e}",
                source.label()
            );
        }
    }
    let _done_guard = SetOnDrop(Arc::clone(&feed_done));

    let (mut anchor_at, mut produced) = match anchor {
        AudioAnchor::InputOpen => (shared_clock.start(), 0),
        AudioAnchor::FfmpegStart => {
            // FFmpeg probes PCM before starting the video source. Sending real
            // audio here would queue the entire GPU startup delay in each track.
            let _ = stream.set_nonblocking(false);
            if stream
                .write_all(&[0; PROBE_FRAMES * BYTES_PER_FRAME])
                .is_err()
            {
                return;
            }
            let deadline = Instant::now() + STARTUP_WINDOW;
            let start = loop {
                if stop.load(Ordering::Relaxed) {
                    return;
                }
                if let Some(start) = shared_clock.origin() {
                    break start;
                }
                if Instant::now() >= deadline {
                    warn!("First video frame signal timed out, starting audio clock");
                    break shared_clock.start();
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            // The primer occupies the start of the track. Discard device
            // samples from initialization and that same brief interval.
            let probe = Duration::from_secs_f64(PROBE_FRAMES as f64 / f64::from(RATE));
            std::thread::sleep(probe.saturating_sub(start.elapsed()));
            if let Ok(mut buf) = captured.lock() {
                buf.clear();
            }
            (start, PROBE_FRAMES as u64)
        }
    };
    let _ = stream.set_nonblocking(true);
    let mut empty_ticks: u32 = 0;
    let mut stereo: Vec<f32> = Vec::new();
    let mut pending: Vec<u8> = Vec::new();
    let mut sent = 0usize;
    let mut stream_bytes: u64 = 0;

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
            if !stereo.is_empty() {
                LAST_MIC_PACKET.store(chime_gate_now_ms(), Ordering::Relaxed);
            }
            send_to_voice_tap(&stereo);
        } else if cfg!(windows) && !stereo.is_empty() {
            OUTPUT_ACTIVITY.observe(source, &stereo, chime_gate_now_ms());
        }

        // Keep the stream on the wall clock: guard against large OS sleep/wake jumps (>5 s) so
        // waking from hours of standby never attempts a multi-gigabyte silence allocation.
        let mut expected =
            (now.saturating_duration_since(anchor_at).as_secs_f64() * f64::from(RATE)) as u64;
        if expected.saturating_sub(produced) > u64::from(RATE) * 5 {
            anchor_at = now;
            produced = 0;
            expected = 0;
            empty_ticks = 0;
        }
        pace_frames(&mut stereo, &mut produced, expected, &mut empty_ticks);
        #[cfg(test)]
        if shared_clock.1.load(Ordering::Acquire) {
            // Test-only click at 0.5s, 1.5s, etc. Include the probe
            // silence in the position, just like a real capture.
            let first = produced.saturating_sub((stereo.len() / 2) as u64);
            for (i, frame) in stereo.chunks_exact_mut(2).enumerate() {
                let offset = (first + i as u64) % u64::from(RATE);
                if (24_000..24_480).contains(&offset) {
                    frame.fill(if offset % 48 < 24 { 0.16 } else { -0.16 });
                }
            }
        }
        append_f32_le_bytes(&mut pending, &stereo);

        // Send what FFmpeg will take without blocking for long.
        while sent < pending.len() {
            match stream.write(&pending[sent..]) {
                Ok(0) => return,
                Ok(n) => {
                    sent += n;
                    stream_bytes += n as u64;
                }
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock || e.kind() == ErrorKind::TimedOut => {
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

fn push_stereo(out: &Mutex<Vec<f32>>, stereo: &[f32]) {
    if stereo.is_empty() {
        return;
    }
    if let Ok(mut buf) = out.lock() {
        buf.extend_from_slice(stereo);
        // The feed drains this every 10 ms; never hold more than a second.
        let max = RATE as usize * 2;
        if buf.len() > max {
            let extra = buf.len() - max;
            buf.drain(..extra);
        }
    }
}

struct ManagedProcessStream {
    pid: u32,
    capture: PcmCapture,
    converter: Converter,
}

/// Manages 0..N `INCLUDE_TARGET_PROCESS_TREE` streams for a feed (`Game`, `Voice`, or `System`
/// when in `IncludeOtherRoots` mode), keeping unchanged PIDs open seamlessly and summing active
/// streams sample-by-sample into 48 kHz stereo.
struct MultiProcessCapture {
    label: &'static str,
    streams: Vec<ManagedProcessStream>,
    failed_until: HashMap<u32, Instant>,
    raw: Vec<f32>,
    part: Vec<f32>,
}

impl MultiProcessCapture {
    fn new(label: &'static str) -> Self {
        Self {
            label,
            streams: Vec::new(),
            failed_until: HashMap::new(),
            raw: Vec::new(),
            part: Vec::new(),
        }
    }

    fn clear(&mut self) {
        self.streams.clear();
    }

    fn sync_targets(&mut self, targets: &[u32], now: Instant) {
        self.streams.retain(|s| targets.contains(&s.pid));
        self.failed_until.retain(|pid, _| targets.contains(pid));

        for &pid in targets {
            if self.streams.iter().any(|s| s.pid == pid) {
                continue;
            }
            if self
                .failed_until
                .get(&pid)
                .is_some_and(|until| now < *until)
            {
                continue;
            }
            match PcmCapture::open_process_loopback(pid, true) {
                Ok(c) => {
                    info!(
                        "Recording {} (PID {}) at {} Hz, {} ch",
                        self.label,
                        pid,
                        c.sample_rate(),
                        c.channels()
                    );
                    let converter = Converter::new(c.sample_rate(), c.channels());
                    self.streams.push(ManagedProcessStream {
                        pid,
                        capture: c,
                        converter,
                    });
                    self.failed_until.remove(&pid);
                }
                Err(e) => {
                    warn!("Could not open {} for PID {pid}: {e}", self.label);
                    if looks_like_unsupported_os_error(&e) {
                        PROCESS_LOOPBACK_DISABLED.store(true, Ordering::Relaxed);
                        invalidate_routing_cache();
                    }
                    self.failed_until.insert(pid, now + REOPEN_DELAY);
                }
            }
        }
    }

    fn read_mixed(&mut self, stereo_out: &mut Vec<f32>, now: Instant) {
        stereo_out.clear();
        let mut dropped_pids = Vec::new();
        for s in &mut self.streams {
            self.raw.clear();
            if s.capture.read_into(&mut self.raw).is_err() {
                dropped_pids.push(s.pid);
                continue;
            }
            if self.raw.is_empty() {
                continue;
            }
            self.part.clear();
            s.converter.process(&self.raw, &mut self.part);
            if stereo_out.is_empty() {
                stereo_out.extend_from_slice(&self.part);
            } else {
                if self.part.len() > stereo_out.len() {
                    stereo_out.resize(self.part.len(), 0.0);
                }
                for (dst, &src) in stereo_out.iter_mut().zip(self.part.iter()) {
                    *dst = (*dst + src).clamp(-1.0, 1.0);
                }
            }
        }
        if !dropped_pids.is_empty() {
            self.streams.retain(|s| !dropped_pids.contains(&s.pid));
            for pid in dropped_pids {
                self.failed_until.insert(pid, now + REOPEN_DELAY);
            }
        }
    }
}

fn looks_like_unsupported_os_error(err: &str) -> bool {
    let low = err.to_ascii_lowercase();
    low.contains("e_nointerface")
        || low.contains("e_notimpl")
        || low.contains("0x80004002")
        || low.contains("0x80004001")
        || low.contains("not yet implemented")
}

/// Dispatches each feed's capture loop according to its role.
fn run_capture(source: Source, out: &Mutex<Vec<f32>>, done: &AtomicBool) {
    match source {
        Source::Mic => run_mic_capture(out, done),
        Source::Game => run_target_pid_capture(source, out, done),
        Source::Voice => run_target_pid_capture(source, out, done),
        Source::System => run_system_capture(out, done),
    }
}

fn run_mic_capture(out: &Mutex<Vec<f32>>, done: &AtomicBool) {
    let mut capture: Option<PcmCapture> = None;
    let mut next_open = Instant::now();
    let mut next_default_check = next_open + DEFAULT_CHECK_EVERY;
    let mut open_failed_logged = false;
    let mut seen_gen = microphone::generation();
    let mut converter = Converter::new(RATE, 2);
    let mut raw: Vec<f32> = Vec::new();
    let mut stereo: Vec<f32> = Vec::new();
    while !done.load(Ordering::Relaxed) {
        let now = Instant::now();
        let cur_gen = microphone::generation();
        if cur_gen != seen_gen {
            seen_gen = cur_gen;
            if capture.is_some() {
                info!("Switching microphone to newly selected device");
                capture = None;
            }
            next_open = now;
            open_failed_logged = false;
        }
        if MIC_MUTED.load(Ordering::Relaxed) {
            capture = None;
        } else if capture.is_none() && now >= next_open {
            let selected_id = microphone::target();
            match PcmCapture::open_mic(selected_id.as_deref()) {
                Ok(c) => {
                    if !microphone::accept(seen_gen, selected_id.as_deref(), c.mic_identity()) {
                        continue;
                    }
                    info!(
                        "Recording microphone at {} Hz, {} ch",
                        c.sample_rate(),
                        c.channels()
                    );
                    converter = Converter::new(c.sample_rate(), c.channels());
                    capture = Some(c);
                    open_failed_logged = false;
                    next_default_check = Instant::now() + DEFAULT_CHECK_EVERY;
                }
                Err(e) => {
                    if !open_failed_logged {
                        warn!("Could not open microphone (recording silence): {e}");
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
                lost = c.mic_unavailable();
            }
            if lost {
                info!("Reopening microphone after input loss");
                capture = None;
                next_open = now;
            } else {
                stereo.clear();
                converter.process(&raw, &mut stereo);
                push_stereo(out, &stereo);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_target_pid_capture(source: Source, out: &Mutex<Vec<f32>>, done: &AtomicBool) {
    let mut multi = MultiProcessCapture::new(source.label());
    let mut stereo: Vec<f32> = Vec::new();
    while !done.load(Ordering::Relaxed) {
        let now = Instant::now();
        let snap = current_routing_snapshot();
        match source {
            Source::Game => {
                if let Some(pid) = snap.game_root {
                    multi.sync_targets(&[pid], now);
                } else {
                    multi.clear();
                }
            }
            Source::Voice => {
                multi.sync_targets(&snap.voice_roots, now);
            }
            _ => {}
        }
        multi.read_mixed(&mut stereo, now);
        push_stereo(out, &stereo);
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_system_capture(out: &Mutex<Vec<f32>>, done: &AtomicBool) {
    #[derive(PartialEq, Eq)]
    enum ActiveSingleMode {
        Full,
        Exclude(Vec<u32>),
    }

    let mut single_mode: Option<ActiveSingleMode> = None;
    let mut single_capture: Option<PcmCapture> = None;
    let mut single_converter = Converter::new(RATE, 2);
    let mut next_open = Instant::now();
    let mut next_default_check = next_open + DEFAULT_CHECK_EVERY;
    let mut open_failed_logged = false;

    let mut multi = MultiProcessCapture::new("system audio");
    let mut raw: Vec<f32> = Vec::new();
    let mut stereo: Vec<f32> = Vec::new();
    let mut chime_gate = ChimeGate::default();
    let self_pid = std::process::id();

    while !done.load(Ordering::Relaxed) {
        let now = Instant::now();
        let snap = current_routing_snapshot();
        // On Windows, `ExcludeTrees([self_pid])` and `IncludeOtherRoots` already exclude our own
        // chimes natively at the WASAPI Audio Engine level without touching desktop audio. Only
        // engage the smooth chime gate when our own chime process isn't natively excluded (e.g.
        // Windows single-PID exclude occupied by Discord/Game, or macOS `afplay` child process).
        let self_natively_excluded = cfg!(target_os = "windows")
            && match &snap.system_mode {
                SystemCaptureMode::ExcludeTrees(pids) => pids.contains(&self_pid),
                SystemCaptureMode::IncludeOtherRoots(_) => true,
                SystemCaptureMode::FullSystemLoopback => false,
            };
        let gate_active = !self_natively_excluded && is_chime_gate_active();

        match &snap.system_mode {
            SystemCaptureMode::FullSystemLoopback => {
                multi.clear();
                if single_mode != Some(ActiveSingleMode::Full) {
                    single_capture = None;
                    single_mode = Some(ActiveSingleMode::Full);
                    next_open = now;
                }
                if single_capture.is_none() && now >= next_open {
                    match PcmCapture::open_system_loopback() {
                        Ok(c) => {
                            info!(
                                "Recording system audio (full loopback) at {} Hz, {} ch",
                                c.sample_rate(),
                                c.channels()
                            );
                            single_converter = Converter::new(c.sample_rate(), c.channels());
                            single_capture = Some(c);
                            open_failed_logged = false;
                            next_default_check = Instant::now() + DEFAULT_CHECK_EVERY;
                        }
                        Err(e) => {
                            if !open_failed_logged {
                                warn!("Could not open system audio (recording silence): {e}");
                                open_failed_logged = true;
                            }
                            next_open = Instant::now() + REOPEN_DELAY;
                        }
                    }
                }
                if let Some(c) = single_capture.as_mut() {
                    raw.clear();
                    let mut lost = c.read_into(&mut raw).is_err();
                    if !lost && now >= next_default_check {
                        next_default_check = now + DEFAULT_CHECK_EVERY;
                        lost = c.default_changed();
                    }
                    if lost {
                        info!("Switching system audio to the current default device");
                        single_capture = None;
                        next_open = now;
                    } else {
                        stereo.clear();
                        single_converter.process(&raw, &mut stereo);
                        chime_gate.apply(&mut stereo, gate_active);
                        push_stereo(out, &stereo);
                    }
                }
            }
            SystemCaptureMode::ExcludeTrees(excluded_pids) => {
                multi.clear();
                let mode_changed = !matches!(
                    single_mode.as_ref(),
                    Some(ActiveSingleMode::Exclude(cur)) if cur.as_slice() == excluded_pids.as_slice()
                );
                if mode_changed {
                    single_capture = None;
                    single_mode = Some(ActiveSingleMode::Exclude(excluded_pids.clone()));
                    next_open = now;
                }
                if single_capture.is_none() && now >= next_open {
                    match PcmCapture::open_multi_process_loopback(excluded_pids, false) {
                        Ok(c) => {
                            info!(
                                "Recording system audio (excluding PIDs {:?}) at {} Hz, {} ch",
                                excluded_pids,
                                c.sample_rate(),
                                c.channels()
                            );
                            single_converter = Converter::new(c.sample_rate(), c.channels());
                            single_capture = Some(c);
                            open_failed_logged = false;
                            next_default_check = Instant::now() + DEFAULT_CHECK_EVERY;
                        }
                        Err(e) => {
                            warn!(
                                "Could not open exclude-tree loopback for PIDs {:?}: {e}",
                                excluded_pids
                            );
                            if looks_like_unsupported_os_error(&e) {
                                PROCESS_LOOPBACK_DISABLED.store(true, Ordering::Relaxed);
                                invalidate_routing_cache();
                            }
                            next_open = Instant::now() + REOPEN_DELAY;
                        }
                    }
                }
                if let Some(c) = single_capture.as_mut() {
                    raw.clear();
                    let mut lost = c.read_into(&mut raw).is_err();
                    if !lost && now >= next_default_check {
                        next_default_check = now + DEFAULT_CHECK_EVERY;
                        lost = c.default_changed();
                    }
                    if lost {
                        single_capture = None;
                        next_open = now;
                    } else {
                        stereo.clear();
                        single_converter.process(&raw, &mut stereo);
                        chime_gate.apply(&mut stereo, gate_active);
                        push_stereo(out, &stereo);
                    }
                }
            }
            SystemCaptureMode::IncludeOtherRoots(other_roots) => {
                if single_capture.is_some() || single_mode.is_some() {
                    single_capture = None;
                    single_mode = None;
                }
                multi.sync_targets(other_roots, now);
                multi.read_mixed(&mut stereo, now);
                chime_gate.apply(&mut stereo, gate_active);
                push_stereo(out, &stereo);
            }
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Bulk-appends `f32` samples as little-endian bytes into `dst`.
fn append_f32_le_bytes(dst: &mut Vec<u8>, samples: &[f32]) {
    if samples.is_empty() {
        return;
    }
    #[cfg(target_endian = "little")]
    {
        // SAFETY: `f32` has no padding bytes and little-endian representation matches `to_le_bytes`.
        let bytes = unsafe {
            std::slice::from_raw_parts(
                samples.as_ptr() as *const u8,
                std::mem::size_of_val(samples),
            )
        };
        dst.extend_from_slice(bytes);
    }
    #[cfg(not(target_endian = "little"))]
    {
        dst.reserve(samples.len() * 4);
        for s in samples {
            dst.extend_from_slice(&s.to_le_bytes());
        }
    }
}

/// Hard upper bound on silence padded in a single 10 ms tick (1 second = 384 KB) so clock jumps
/// or OS sleep/wake discontinuities can never trigger a multi-gigabyte OOM allocation.
const MAX_PAD_FRAMES_PER_TICK: usize = RATE as usize;

/// Paces one 10 ms tick of captured stereo frames against the wall-clock `expected` frame count.
///
/// - When a loopback capture is idle (no packets for `SILENCE_TICKS_BEFORE_PAD` ticks), pads
///   directly up to `expected` (`0 ms` lag) so the instant sound starts it stays locked to the
///   continuous microphone track instead of landing 70–100 ms early (audible slapback echo).
/// - When active audio arrives after a stall (`total + MAX_BEHIND_FRAMES < expected`), prepends
///   silence *before* the new audio so the arriving frames sit at wall-clock `now`.
fn pace_frames(stereo: &mut Vec<f32>, produced: &mut u64, expected: u64, empty_ticks: &mut u32) {
    let mut new_frames = (stereo.len() / 2) as u64;
    if new_frames == 0 {
        *empty_ticks = empty_ticks.saturating_add(1);
        let should_pad = *produced < expected
            && (*empty_ticks >= SILENCE_TICKS_BEFORE_PAD
                || *produced + MAX_BEHIND_FRAMES < expected);
        if should_pad {
            let pad = ((expected - *produced) as usize).min(MAX_PAD_FRAMES_PER_TICK);
            stereo.resize(pad * 2, 0.0);
            new_frames = pad as u64;
        }
    } else {
        *empty_ticks = 0;
        let total = *produced + new_frames;
        if total + MAX_BEHIND_FRAMES < expected {
            let pad_frames = ((expected - total) as usize).min(MAX_PAD_FRAMES_PER_TICK);
            let pad_samples = pad_frames * 2;
            let orig_len = stereo.len();
            stereo.resize(orig_len + pad_samples, 0.0);
            stereo.copy_within(0..orig_len, pad_samples);
            stereo[..pad_samples].fill(0.0);
            new_frames += pad_frames as u64;
        } else if total > expected + MAX_AHEAD_FRAMES {
            let drop_frames = ((total - expected) as usize).min(stereo.len() / 2);
            stereo.drain(..drop_frames * 2);
            new_frames -= drop_frames as u64;
        }
    }
    *produced += new_frames;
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
    fn output_activity_expires_and_does_not_follow_the_mic_or_silence() {
        let activity = OutputActivity::default();
        assert!(!activity.recent(0));
        for source in [Source::Voice, Source::Mic] {
            activity.observe(source, &[0.5, 0.3], 10);
        }
        activity.observe(Source::Game, &[0.; 960], 20);
        activity.observe(Source::System, &[0.0001, -0.0001], 20);
        assert!(!activity.recent(21));
        activity.observe(Source::Game, &[0., 0.12], 25);
        assert!(activity.recent(125));
        activity.observe(Source::Game, &[0.; 960], 270);
        assert!(!activity.recent(275));
        activity.observe(Source::System, &[-0.03, 0.], 400);
        assert!(activity.recent(500));
    }

    #[test]
    fn routing_plan_separates_game_voice_and_system_without_overlap() {
        let me = Some(9999);
        // 1. Neither game nor voice app running -> excludes TruongClips daemon natively
        let idle = compute_routing_snapshot(None, vec![], vec![], me, false, false);
        assert_eq!(idle.game_root, None);
        assert!(idle.voice_roots.is_empty());
        assert_eq!(
            idle.system_mode,
            SystemCaptureMode::ExcludeTrees(vec![9999])
        );

        // 2. Discord running, no game -> Voice includes Discord, System excludes Discord
        let voice_only = compute_routing_snapshot(None, vec![4200], vec![999], me, false, false);
        assert_eq!(voice_only.game_root, None);
        assert_eq!(voice_only.voice_roots, vec![4200]);
        assert_eq!(
            voice_only.system_mode,
            SystemCaptureMode::ExcludeTrees(vec![4200])
        );

        // 3. Fullscreen game running, no voice app -> Game includes Game, System excludes Game
        let game_only = compute_routing_snapshot(Some(1337), vec![], vec![999], me, false, false);
        assert_eq!(game_only.game_root, Some(1337));
        assert!(game_only.voice_roots.is_empty());
        assert_eq!(
            game_only.system_mode,
            SystemCaptureMode::ExcludeTrees(vec![1337])
        );

        // 4. Both Game and Discord on Windows (single-PID exclude) -> IncludeOtherRoots (skips self)
        let both_win = compute_routing_snapshot(
            Some(1337),
            vec![4200],
            vec![4200, 8888, 9999, 1337],
            me,
            false,
            false,
        );
        assert_eq!(both_win.game_root, Some(1337));
        assert_eq!(both_win.voice_roots, vec![4200]);
        assert_eq!(
            both_win.system_mode,
            SystemCaptureMode::IncludeOtherRoots(vec![8888])
        );

        // 5. Both Game and Discord on macOS (multi-PID exclude) -> excludes Game, Discord, and self
        let both_mac =
            compute_routing_snapshot(Some(1337), vec![4200], vec![8888], me, false, true);
        assert_eq!(
            both_mac.system_mode,
            SystemCaptureMode::ExcludeTrees(vec![1337, 4200, 9999])
        );

        // 6. Fallback when process loopback disabled
        let fallback =
            compute_routing_snapshot(Some(1337), vec![4200], vec![8888], me, true, false);
        assert_eq!(fallback.game_root, None);
        assert!(fallback.voice_roots.is_empty());
        assert_eq!(fallback.system_mode, SystemCaptureMode::FullSystemLoopback);
    }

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
        let port = feeds.ports[2];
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
        let port = feeds.ports[2];
        let mut conn = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).expect("connect");
        let _ = socket2::SockRef::from(&conn).set_recv_buffer_size(16_384);
        conn.set_read_timeout(Some(Duration::from_secs(2))).unwrap();

        feeds.clock.start();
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

    #[test]
    fn silent_loopback_stays_at_zero_lag_while_active_30ms_devices_never_stutter() {
        let frames_10ms = (RATE / 100) as u64; // 480 frames

        // 1. Active USB/Bluetooth mic delivering 30 ms bursts every 3rd tick: zero silence gaps!
        let mut produced = 0u64;
        let mut empty_ticks = 0u32;
        for tick in 1..=9u64 {
            let expected = tick * frames_10ms;
            let mut stereo = if tick % 3 == 0 {
                vec![0.25f32; (frames_10ms * 3 * 2) as usize]
            } else {
                Vec::new()
            };
            pace_frames(&mut stereo, &mut produced, expected, &mut empty_ticks);
            if tick % 3 != 0 {
                assert!(stereo.is_empty(), "tick {tick} unexpectedly inserted gap");
            } else {
                assert_eq!(stereo.len(), (frames_10ms * 3 * 2) as usize);
                assert!(stereo.iter().all(|&s| (s - 0.25).abs() < 1e-6));
            }
        }
        assert_eq!(produced, 9 * frames_10ms);

        // 2. Idle WASAPI loopback (silent for 20 ticks = 200 ms): once past 40 ms, `produced`
        // tracks `expected` at 0 ms lag so newly arriving sound lands at `t = now`, not 70-95 ms
        // early.
        let mut lb_produced = 0u64;
        let mut lb_empty = 0u32;
        for tick in 1..=20u64 {
            let expected = tick * frames_10ms;
            let mut stereo = Vec::new();
            pace_frames(&mut stereo, &mut lb_produced, expected, &mut lb_empty);
            if tick >= u64::from(SILENCE_TICKS_BEFORE_PAD) {
                assert_eq!(
                    lb_produced, expected,
                    "silent loopback lagged at tick {tick}"
                );
            }
        }
        // Sound starts at tick 21 (10 ms packet): lands right at 210 ms with 0 ms offset.
        let mut sound = vec![0.5f32; (frames_10ms * 2) as usize];
        pace_frames(
            &mut sound,
            &mut lb_produced,
            21 * frames_10ms,
            &mut lb_empty,
        );
        assert_eq!(lb_produced, 21 * frames_10ms);
        assert_eq!(sound.len(), (frames_10ms * 2) as usize);
        assert!((sound[0] - 0.5).abs() < 1e-6);

        // 3. After a >50 ms stall, silence is prepended BEFORE the newly arrived audio so the
        // audio sits at the end (wall-clock `now`), not shifted into the past.
        let mut resumed = vec![0.75f32; (frames_10ms * 2) as usize];
        let mut stall_prod = 0u64;
        let mut stall_empty = 0u32;
        pace_frames(
            &mut resumed,
            &mut stall_prod,
            10 * frames_10ms,
            &mut stall_empty,
        );
        assert_eq!(stall_prod, 10 * frames_10ms);
        assert_eq!(resumed[0], 0.0, "leading gap must be silence");
        assert!(
            (*resumed.last().unwrap() - 0.75).abs() < 1e-6,
            "resumed audio must sit at the end (wall-clock now)"
        );
    }

    #[test]
    fn chime_gate_smoothly_silences_and_restores_audio() {
        let mut gate = ChimeGate::default();
        let mut buf = vec![0.5f32; 1000 * 2];
        gate.apply(&mut buf, true);
        // Ramps down smoothly from near 0.5 to 0.0 within 720 frames.
        assert!(buf[0] > 0.45);
        assert_eq!(*buf.last().unwrap(), 0.0);

        let mut buf2 = vec![0.5f32; 1000 * 2];
        gate.apply(&mut buf2, false);
        // Ramps back up smoothly from near 0.0 to 0.5.
        assert!(buf2[0] < 0.05);
        assert!((*buf2.last().unwrap() - 0.5).abs() < 1e-5);
    }

    #[test]
    fn four_feeds_only_send_probe_silence_until_the_first_video_frame() {
        use std::io::Read;
        let feeds = AudioFeeds::start(AudioAnchor::FfmpegStart).unwrap();
        let mut inputs = feeds.ports.map(|port| {
            let mut stream = TcpStream::connect((Ipv4Addr::LOCALHOST, port)).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(2)))
                .unwrap();
            let mut probe = [1; PROBE_FRAMES * BYTES_PER_FRAME];
            stream.read_exact(&mut probe).unwrap();
            assert!(probe.iter().all(|&byte| byte == 0));
            stream
        });
        std::thread::sleep(Duration::from_millis(250));
        assert!(feeds.media_clock().origin().is_none());
        for stream in &mut inputs {
            stream.set_nonblocking(true).unwrap();
            assert_eq!(
                stream.peek(&mut [0]).unwrap_err().kind(),
                ErrorKind::WouldBlock
            );
            stream.set_nonblocking(false).unwrap();
        }
        let start = feeds.clock.start();
        for stream in &mut inputs {
            stream.read_exact(&mut [0; 3840]).unwrap();
        }
        assert_eq!(feeds.media_clock().origin(), Some(start));
        feeds.stop();
    }

    #[test]
    fn pace_frames_caps_single_tick_padding_on_sleep_wake_jump() {
        // Simulate an 8-hour sleep discontinuity (1.38 billion frames expected in one tick):
        // must cap padding to <= 1 second (48,000 frames) instead of OOM-allocating gigabytes.
        let mut stereo = Vec::new();
        let mut produced = 0u64;
        let mut empty_ticks = 10u32;
        pace_frames(
            &mut stereo,
            &mut produced,
            u64::from(RATE) * 8 * 3600,
            &mut empty_ticks,
        );
        assert_eq!(stereo.len(), MAX_PAD_FRAMES_PER_TICK * 2);
        assert_eq!(produced, MAX_PAD_FRAMES_PER_TICK as u64);
    }

    #[test]
    fn detects_ffmpeg_input_thread_queue_size_support() {
        let ff8_help = "Advanced per-file options (input and output):\n\
                        -bitexact           bitexact mode\n\
                        -thread_queue_size  set the maximum number of queued packets from the demuxer\n";
        assert!(parse_supports_input_thread_queue_size(ff8_help));

        let ff91_help = "-attach <filename>  add an attachment to the output file\n\
                         -thread_queue_size  set the maximum number of queued packets per stream on the muxer\n\
                         -muxdelay <seconds> set the maximum demux-decode delay\n";
        assert!(!parse_supports_input_thread_queue_size(ff91_help));
    }
}

#[test]
fn overlapping_mic_feeds_have_one_owner_and_fail_over() {
    let mut lease = MicLease::default();
    let first = std::thread::current().id();
    let other = std::thread::spawn(|| std::thread::current().id())
        .join()
        .unwrap();
    let now = Instant::now();
    assert!(lease.accepts(first, now));
    assert!(!lease.accepts(other, now + Duration::from_millis(10)));
    assert!(lease.accepts(first, now + Duration::from_millis(20)));
    assert!(lease.accepts(other, now + Duration::from_millis(200)));
    assert!(!lease.accepts(first, now + Duration::from_millis(210)));
}

/// Feed a local fixture through the real voice tap, VAD and installed Whisper
/// model, using a private channel so this can never trigger a desktop recording.
#[test]
#[ignore = "needs whisper-cli, TC_TEST_MODEL and TC_TEST_CLIP_THAT_PCM (16 kHz mono s16le)"]
fn local_voice_phrase_triggers_one_replay() {
    let (Some(model), Some(file)) = (
        std::env::var_os("TC_TEST_MODEL"),
        std::env::var_os("TC_TEST_CLIP_THAT_PCM"),
    ) else {
        return;
    };
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let work = tempfile::tempdir().unwrap();
    let listener = crate::wake_word::WakeListener::start(
        "Clip that".into(),
        Vec::new(),
        model.clone().into(),
        work.path().to_owned(),
        tx,
    )
    .unwrap();
    let pcm = std::fs::read(file).unwrap();
    let samples: Vec<_> = pcm
        .chunks_exact(2)
        .flat_map(|v| [i16::from_le_bytes([v[0], v[1]]) as f32 / 32768.0; 6])
        .collect();
    for packet in samples.chunks(960) {
        send_to_voice_tap(packet);
        std::thread::sleep(Duration::from_millis(10));
    }
    let deadline = Instant::now() + Duration::from_secs(8);
    while rx.is_empty() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(
        matches!(
            rx.try_recv(),
            Ok(crate::hotkeys::HotkeyAction::VoiceSaveReplay { .. })
        ),
        "{}",
        listener.status_note()
    );
    assert!(rx.is_empty());

    let Some(dir) = std::env::var_os("TC_COMMAND_FIXTURES") else {
        return;
    };
    drop(listener);
    use crate::hotkeys::HotkeyAction;
    use truongclips_core::commands::{Action, Command};
    let mut commands = vec![
        Command {
            name: "Clutch".into(),
            phrases: vec!["Save the clutch".into()],
            ..Default::default()
        },
        Command {
            name: "Undo".into(),
            phrases: vec!["Scratch that".into()],
            action: Action::Undo,
            ..Default::default()
        },
        Command {
            name: "Earlier".into(),
            phrases: vec!["Clip {offset} ago".into()],
            ..Default::default()
        },
    ];
    commands.extend((3..20).map(|i| Command {
        name: format!("Highlight {i}"),
        phrases: vec![format!("Mark highlight {i}")],
        ..Default::default()
    }));
    let (tx, mut rx) = tokio::sync::mpsc::channel(4);
    let listener = crate::wake_word::WakeListener::start(
        "Clip that".into(),
        commands,
        model.into(),
        work.path().to_owned(),
        tx,
    )
    .unwrap();
    let send = |name: &str| {
        let bytes = std::fs::read(std::path::Path::new(&dir).join(format!("{name}.pcm"))).unwrap();
        let samples = bytes
            .chunks_exact(2)
            .flat_map(|v| [i16::from_le_bytes([v[0], v[1]]) as f32 / 32768.; 6])
            .collect::<Vec<_>>();
        for packet in samples.chunks(960) {
            send_to_voice_tap(packet);
            std::thread::sleep(Duration::from_millis(10));
        }
    };
    for (name, index) in [
        ("v2-save", 0),
        ("v2-undo", 1),
        ("v2-offset", 2),
        ("v1-speech", 3),
    ] {
        if index >= 2 {
            std::thread::sleep(Duration::from_secs(4));
        }
        send(name);
        let deadline = Instant::now() + Duration::from_secs(6);
        while rx.is_empty() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        let actual = rx.try_recv();
        eprintln!("{name} => {actual:?}");
        if index == 3 {
            assert!(matches!(actual, Ok(HotkeyAction::VoiceSaveReplay { .. })))
        } else {
            assert!(
                matches!(actual,Ok(HotkeyAction::Command{index:i,seconds,..}) if index==i && (index!=2||seconds==Some(30))),
                "{name} failed: {}",
                listener.status_note()
            )
        }
        assert!(rx.is_empty());
    }
    listener.test_mic();
    send("v2-undo");
    let deadline = Instant::now() + Duration::from_secs(6);
    while listener.test_status().is_some_and(|(_, s)| s.is_none()) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(listener
        .test_status()
        .is_some_and(|(_, s)| s.is_some_and(|s| s.contains("Undo"))));
    assert!(rx.is_empty());
}
