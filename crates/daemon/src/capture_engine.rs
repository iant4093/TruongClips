//! Live cross-platform screen/game capture & hardware encoding supervisor.
//! Runs zero-injection OS capture (DXGI ddagrab / gdigrab on Windows, AVFoundation on macOS)
//! into crash-safe rolling `.mkv` segments with automatic encoder fallback and watchdog recovery.

use crate::audio_feed::{AudioAnchor, AudioFeeds, MediaClock};
mod editor_input;
pub(crate) use editor_input::EditorInput;
mod metrics;
#[cfg(windows)]
mod ring_cache;
mod shared_capture;
mod worker;
pub use worker::CaptureChild;
#[cfg(all(windows, target_arch = "x86_64"))]
type NativeInput = crate::native_hdr::Source;
#[cfg(not(all(windows, target_arch = "x86_64")))]
type NativeInput = ();
pub use metrics::Delivery;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use truongclips_capture_traits::MonitorInfo;
use truongclips_core::ipc::CaptureColor;
use truongclips_core::{AppConfig, CaptureTarget, EncoderBackend, GpuCapabilities, VideoCodec};
use truongclips_media::{encoder_quality_args, ffmpeg_video_encoder_name, locate_binary};

#[cfg(target_os = "macos")]
use std::os::unix::process::CommandExt as UnixCommandExt;
#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "macos")]
fn apply_low_cpu_priority(cmd: &mut Command) {
    extern "C" {
        fn setpriority(which: i32, who: u32, prio: i32) -> i32;
    }
    // SAFETY: `setpriority(PRIO_PROCESS = 0, 0, 10)` is async-signal-safe and only lowers the
    // spawned FFmpeg capture child's scheduling priority so games and UI stay responsive.
    unsafe {
        cmd.pre_exec(|| {
            let _ = setpriority(0, 0, 10);
            Ok(())
        });
    }
}

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(target_os = "windows")]
const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
#[cfg(target_os = "windows")]
pub(crate) const LIVE_CAPTURE_FLAGS: u32 = CREATE_NO_WINDOW | 0x20; // NORMAL_PRIORITY_CLASS

#[cfg(target_os = "windows")]
fn capture_creation_flags(profile: &CaptureProfile) -> u32 {
    // D3D capture has a deadline every frame, even with a hardware encoder. Starving its
    // submission thread leaves CFR filling the timeline with duplicates. Keep CPU-heavy
    // GDI and software capture below normal, and never elevate a worker above the game.
    if profile.anchor == AudioAnchor::FfmpegStart && is_hardware_encoder_backend(profile.backend) {
        LIVE_CAPTURE_FLAGS
    } else {
        CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
    }
}

static MANIFEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// Pre-probed platform capture devices so callers can enumerate devices off-lock
/// inside `spawn_blocking` before acquiring the daemon state write lock.
#[derive(Debug, Clone, Default)]
pub struct PreprobedCaptureDevices {
    #[cfg(windows)]
    display: Option<(String, truongclips_platform_win::WindowsDisplayHdrInfo)>,
}

impl PreprobedCaptureDevices {
    /// The Windows watcher can do the DXGI lookups off the capture lock.
    pub(crate) fn with_display(self, target: &CaptureTarget, monitors: &[MonitorInfo]) -> Self {
        #[cfg(windows)]
        {
            let display = resolve_monitor(monitors, target).map(|(_, m)| {
                (
                    m.id.clone(),
                    truongclips_platform_win::windows_display_hdr_info(&m.id),
                )
            });
            Self { display }
        }
        #[cfg(not(windows))]
        {
            let _ = (target, monitors);
            self
        }
    }
}

pub(crate) type SessionProcess = (CaptureChild, PathBuf, PathBuf, String);

pub(crate) struct SessionSource {
    pub profile: Option<CaptureProfile>,
    pub replay_dir: Option<PathBuf>,
}

/// Spawns the full-session FFmpeg recording child completely off-lock inside `spawn_blocking`
/// so directory creation, binary lookup, and process spawning never stall `DaemonState` locks.
/// It records with the same capture method as the replay buffer (`profile`, when the buffer is
/// running), with game/system audio and microphone tracks.
pub(crate) fn spawn_session_recording_off_lock(
    dest_mp4: PathBuf,
    game_name: String,
    source: SessionSource,
    config: &AppConfig,
    gpu: &GpuCapabilities,
    monitors: &[MonitorInfo],
    preprobed: &PreprobedCaptureDevices,
) -> Result<(SessionProcess, MediaClock, Option<String>), String> {
    #[cfg(target_os = "macos")]
    if !truongclips_platform_mac::has_screen_recording_permission() {
        return Err(
            "Screen Recording permission is needed. Open Settings > Mac Permissions to allow TruongClips, then restart the app."
                .into(),
        );
    }
    let Some(ffmpeg) = locate_binary("ffmpeg") else {
        return Err("FFmpeg binary not found for full-session recording.".into());
    };
    if display_missing(&config.recording.capture_target, monitors)
        || !layout_is_current(pinned_layout(&config.recording.capture_target, monitors).as_ref())
    {
        return Err("The selected display changed. Check the display in Recorder.".into());
    }
    // HDR can change between the watcher's last check and the user
    // starting a recording. Reuse the running encoder only when its
    // complete input and output settings are still valid.
    let needs_check =
        cfg!(windows) && (config.recording.hdr_enabled || config.recording.hdr_auto_tonemap);
    let profiles = (needs_check || source.profile.is_none())
        .then(|| build_capture_profiles(config, gpu, monitors, preprobed));
    let preferred = source.profile.filter(|old| {
        profiles.as_ref().is_none_or(|available| {
            let sig = old.signature(config.audio.bitrate_kbps);
            available
                .iter()
                .any(|p| p.signature(config.audio.bitrate_kbps) == sig)
        })
    });
    let Some(profile) = preferred.or_else(|| profiles?.into_iter().next()) else {
        return Err("No screen capture method is available on this system.".into());
    };
    if let Some(parent) = dest_mp4.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let temp_mkv = dest_mp4.with_extension("session.mkv");
    // Reserve the exact recovery source before FFmpeg can open it with -y.
    fs::File::create_new(&temp_mkv)
        .map_err(|e| format!("Couldn’t reserve the recording file: {e}"))?;
    let start = |profile: &CaptureProfile| -> Result<_, String> {
        // A stalled recording volume must never hold up replay on a faster disk.
        let can_share = config.buffer.enabled
            && profile.anchor == AudioAnchor::FfmpegStart
            && is_hardware_encoder_backend(profile.backend)
            && shared_capture::compatible_storage(source.replay_dir.as_deref(), &dest_mp4);
        let feeds = AudioFeeds::start(profile.anchor)
            .map_err(|e| format!("Couldn't start recording sound: {e}"))?;
        let mut args = vec!["-y".to_string()];
        args.extend(assemble_capture_args(
            profile,
            feeds.input_args(),
            config.audio.bitrate_kbps,
        ));
        // Only the Windows hardware path can share a live recording. Independent
        // recording and macOS continue to use the original Matroska output.
        let shared = can_share && shared_capture::add_output(&mut args, &temp_mkv, config);
        if !shared {
            args.push(temp_mkv.to_string_lossy().into_owned());
        }

        let mut cmd = Command::new(&ffmpeg);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(
                if profile.anchor == AudioAnchor::FfmpegStart
                    && (shared || profile.native.is_none())
                {
                    Stdio::piped()
                } else {
                    Stdio::null()
                },
            )
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(capture_creation_flags(profile));
        #[cfg(target_os = "macos")]
        apply_low_cpu_priority(&mut cmd);

        let mut child = CaptureChild::spawn(&mut cmd, profile, &feeds).map_err(|e| {
            feeds.stop();
            format!("Couldn't start recording: {e}")
        })?;
        if profile.input_args.iter().any(|s| s == "gdigrab") {
            child.fixed_region = pinned_layout(&config.recording.capture_target, monitors);
        }
        if !child.wait_for_video() {
            feeds.stop();
            return Err("Couldn’t start hardware HDR capture.".to_owned());
        }
        if !shared && profile.native.is_none() {
            if let Some(pipe) = child.mux.stdout.take() {
                feeds.watch_video_start(pipe);
            }
        }
        Ok((
            child,
            feeds.media_clock(),
            shared.then(|| profile.signature(config.audio.bitrate_kbps)),
        ))
    };
    // Replay has a supervisor to advance profiles, an independent recording
    // does not. Confirm an encoded packet before declaring it live. If the
    // driver rejected the new path, retry the same hardware, codec and HDR
    // conversion once while the session is still being opened off-lock.
    let (child, clock, shared) = start(&profile)
        .or_else(|error| {
            if profile.native.is_none() {
                return Err(error);
            }
            let fallback = build_capture_profiles(config, gpu, monitors, preprobed)
                .into_iter()
                .find(|p| profile.can_retry_with(p))
                .ok_or_else(|| error.clone())?;
            warn!("{error} Trying {}", fallback.label);
            start(&fallback)
        })
        .inspect_err(|_| {
            if fs::symlink_metadata(&temp_mkv).is_ok_and(|m| m.is_file() && m.len() == 0) {
                let _ = fs::remove_file(&temp_mkv);
            }
        })?;
    Ok(((child, temp_mkv, dest_mp4, game_name), clock, shared))
}

/// One way to capture the screen: FFmpeg inputs and video encoding. Audio inputs and the
/// output are added per run (see `assemble_capture_args`).
#[derive(Debug, Clone)]
pub struct CaptureProfile {
    pub(crate) native: Option<NativeInput>,
    pub(crate) color: CaptureColor,
    pub label: String,
    /// Global options and video input(s), plus `-filter_complex` for filter-source capture.
    pub input_args: Vec<String>,
    /// Number of video inputs. A separate D3D filter input opens after the four PCM feeds.
    pub video_inputs: usize,
    /// What `-map` selects for video (`[v]` for a filter-graph output, else `0:v`).
    pub video_map: String,
    pub video_args: Vec<String>,
    pub anchor: AudioAnchor,
    pub backend: EncoderBackend,
    pub codec: VideoCodec,
}

impl CaptureProfile {
    // A lavfi demuxer owns its own D3D device, independent of the Vulkan
    // filter device. Open audio first so it is primed before DXGI starts.
    fn separate_d3d_input(&self) -> bool {
        self.native.is_none() && self.video_inputs == 1 && self.anchor == AudioAnchor::FfmpegStart
    }

    fn can_retry_with(&self, candidate: &Self) -> bool {
        self.native.is_some()
            && candidate.native.is_none()
            && self.backend == candidate.backend
            && self.codec == candidate.codec
            && self.color == CaptureColor::HdrToSdr
            && candidate.color == self.color
    }

    fn is_dxgi(&self) -> bool {
        self.native.is_some() || self.uses_source("ddagrab=")
    }

    fn uses_source(&self, filter: &str) -> bool {
        self.input_args.iter().any(|arg| arg.starts_with(filter))
    }

    /// Identifies the exact encoded stream layout; segments from runs with the same signature
    /// can be joined into one clip.
    fn signature(&self, audio_kbps: u32) -> String {
        format!(
            "{}|{}|{}|{audio_kbps}",
            self.label,
            self.input_args.join(" "),
            self.video_args.join(" ")
        ) + &self
            .native
            .as_ref()
            .map(|s| format!("|{s:?}"))
            .unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default)]
pub struct RingStats {
    pub segment_count: usize,
    pub buffered_secs: f32,
    pub total_bytes: u64,
    pub segments: Vec<PathBuf>,
}

/// RAII wrapper around a detached ring-capture `ffmpeg` child process.
/// Keeps `LiveCaptureSupervisor::stopping_ring_children > 0` until the child has been fully
/// stopped and reaped, ensuring concurrent `remux_snapshot()` calls continue excluding the
/// still-flushing newest `.mkv` segment.
pub struct DetachedRingChild {
    child: Option<CaptureChild>,
    feed_stop: Option<Arc<AtomicBool>>,
    stopping_counter: Arc<AtomicUsize>,
}

impl DetachedRingChild {
    pub fn stop_blocking(mut self) {
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
        if let Some(stop) = self.feed_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
    }
}

impl Drop for DetachedRingChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
        if let Some(stop) = self.feed_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.stopping_counter.fetch_sub(1, Ordering::Release);
    }
}

/// How long a capture method that failed on startup is skipped before it is tried again.
const FAILED_PROFILE_RETRY: Duration = Duration::from_secs(10 * 60);

/// One automatic retry per outage. Trying an unsupported driver forever
/// would keep flushing the replay buffer. Wait out a full replay window
/// after a game, and never switch profiles mid-save or mid-recording.
#[derive(Default)]
struct NativeRetry {
    idle_since: Option<Instant>,
    attempted: bool,
}

impl NativeRetry {
    fn ready(&mut self, now: Instant, idle: bool, window: u32) -> bool {
        if !idle {
            self.idle_since = None;
            return false;
        }
        let since = *self.idle_since.get_or_insert(now);
        if self.attempted
            || now.duration_since(since) < Duration::from_secs(u64::from(window.max(60)))
        {
            return false;
        }
        self.attempted = true;
        true
    }
}

// FFmpeg's AVERROR_EXTERNAL, returned by ddagrab when AcquireNextFrame fails
// during a fullscreen mode change. It can also mean a genuine device failure.
const AVERROR_EXTERNAL: i32 = -i32::from_le_bytes(*b"EXT ");

#[derive(Default)]
struct DxgiRecovery {
    empty_retries: u8,
}

impl DxgiRecovery {
    fn retry(&mut self, dxgi: bool, code: Option<i32>, produced: bool) -> bool {
        if !dxgi || code != Some(AVERROR_EXTERNAL) {
            self.empty_retries = 0;
            return false;
        }
        // A completed segment proves this method worked, even if the user
        // switched straight back to the game within the startup window.
        if produced {
            self.empty_retries = 0;
            return true;
        }
        // Give Windows a short window to finish switching display modes.
        // Never loop indefinitely on a device that cannot open.
        if self.empty_retries >= 2 {
            return false;
        }
        self.empty_retries += 1;
        true
    }
}

pub struct LiveCaptureSupervisor {
    ring_dir: PathBuf,
    segment_secs: u32,
    max_duration_secs: u32,
    hold_until: Option<Instant>,
    max_disk_cache_bytes: u64,
    #[cfg(windows)]
    cache: ring_cache::SegmentCache,
    audio_kbps: u32,
    generation: u64,
    /// Earlier capture runs whose segments match the current run's stream layout, so a restart
    /// (pause/resume, watchdog, settings save) keeps the replay buffer instead of emptying it.
    kept_gens: Vec<u64>,
    last_spawn_sig: Option<String>,
    child: Option<CaptureChild>,
    feed_stop: Option<Arc<AtomicBool>>,
    media_clock: Option<MediaClock>,
    #[cfg(all(windows, target_arch = "x86_64"))]
    interrupted_at: Option<(Instant, Instant)>,
    stopping_ring_children: Arc<AtomicUsize>,
    started_at: Option<Instant>,
    last_segment_progress_at: Option<Instant>,
    last_seen_newest_seq: Option<u64>,
    last_seen_newest_bytes: u64,
    first_segment_pts: Option<f64>,
    cached_ring_stats: RingStats,
    produced_finalized_segment: bool,
    profiles: Vec<CaptureProfile>,
    target: CaptureTarget,
    pinned_layout: Option<DisplayPlacement>,
    active_profile_idx: usize,
    failed_profiles: HashMap<String, Instant>,
    native_retry: NativeRetry,
    dxgi_recovery: DxgiRecovery,
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
    paused: bool,
    #[cfg(target_os = "macos")]
    screen_permission_blocked: bool,
    sharing: bool,
    ring_meter: metrics::Meter,
    session_meter: metrics::Meter,
    session_child: Option<(CaptureChild, PathBuf, PathBuf, String)>,
}

impl LiveCaptureSupervisor {
    pub fn new(
        ring_dir: PathBuf,
        config: &AppConfig,
        gpu: &GpuCapabilities,
        monitors: &[MonitorInfo],
    ) -> Self {
        let _ = fs::create_dir_all(&ring_dir);
        sweep_ring_dir(&ring_dir);
        let preprobed = PreprobedCaptureDevices::default();
        let profiles = build_capture_profiles(config, gpu, monitors, &preprobed);
        Self {
            ring_dir,
            segment_secs: config.buffer.disk_segment_secs.clamp(2, 5),
            max_duration_secs: config.buffer.duration_secs.max(5),
            hold_until: None,
            max_disk_cache_bytes: u64::from(config.buffer.max_disk_cache_mb) * 1024 * 1024,
            #[cfg(windows)]
            cache: ring_cache::SegmentCache::new(config.buffer.ram_cap_mb),
            audio_kbps: config.audio.bitrate_kbps,
            generation: 0,
            kept_gens: Vec::new(),
            last_spawn_sig: None,
            child: None,
            feed_stop: None,
            media_clock: None,
            #[cfg(all(windows, target_arch = "x86_64"))]
            interrupted_at: None,
            stopping_ring_children: Arc::new(AtomicUsize::new(0)),
            started_at: None,
            last_segment_progress_at: None,
            last_seen_newest_seq: None,
            last_seen_newest_bytes: 0,
            first_segment_pts: None,
            cached_ring_stats: RingStats {
                segment_count: 0,
                buffered_secs: 0.0,
                total_bytes: 0,
                segments: Vec::new(),
            },
            produced_finalized_segment: false,
            profiles,
            target: config.recording.capture_target.clone(),
            pinned_layout: pinned_layout(&config.recording.capture_target, monitors),
            active_profile_idx: 0,
            failed_profiles: HashMap::new(),
            native_retry: NativeRetry::default(),
            dxgi_recovery: DxgiRecovery::default(),
            consecutive_failures: 0,
            next_retry_at: None,
            paused: false,
            #[cfg(target_os = "macos")]
            screen_permission_blocked: false,
            sharing: false,
            ring_meter: metrics::Meter::default(),
            session_meter: metrics::Meter::default(),
            session_child: None,
        }
    }

    // Stand in for a flushing FFmpeg child using a synthetic ring on disk.
    #[cfg(test)]
    pub(crate) fn use_fixture(&mut self, origin: Instant) {
        self.generation = 1;
        self.media_clock = Some(MediaClock::with_origin(origin));
        self.stopping_ring_children.store(1, Ordering::Release);
        self.prune_and_scan_segments();
    }

    pub fn ring_dir(&self) -> &Path {
        &self.ring_dir
    }

    pub fn active_profile(&self) -> Option<&CaptureProfile> {
        self.profiles.get(self.active_profile_idx)
    }

    pub fn capture_color(&self) -> Option<CaptureColor> {
        self.session_child
            .as_ref()
            .map(|(child, ..)| child)
            .or(self.child.as_ref())
            .map(|child| child.color)
    }

    pub fn session_region_changed(&self) -> bool {
        self.session_child
            .as_ref()
            .and_then(|(child, ..)| child.fixed_region.as_ref())
            .is_some_and(|old| !old.same_rectangle(self.pinned_layout.as_ref()))
    }

    pub fn capture_retrying(&self) -> bool {
        !self.paused
            && self.session_child.is_none()
            && self.child.is_none()
            && (self.next_retry_at.is_some() || self.profiles.is_empty())
    }

    pub fn native_capture_active(&self) -> Option<bool> {
        self.profiles.first()?.native.as_ref()?;
        if self.sharing || self.child.is_none() {
            self.session_child
                .as_ref()
                .map(|(child, ..)| child.native_meter.is_some())
        } else {
            self.child
                .as_ref()
                .map(|child| child.native_meter.is_some())
        }
    }

    /// Only poll the process handle between watcher cycles. Once a worker exits,
    /// the regular watcher re-checks foreground privacy and pause rules before
    /// starting another capture. Child::try_wait caches the exit status.
    #[cfg(target_os = "windows")]
    pub fn ring_worker_exited(&mut self) -> bool {
        self.child
            .as_mut()
            .is_some_and(|child| matches!(child.try_wait(), Ok(Some(_))))
            && self.active_profile().is_some_and(CaptureProfile::is_dxgi)
    }

    /// Detaches the active ring-capture child so callers can stop it off-lock in `spawn_blocking`.
    /// Increments `stopping_ring_children` until the returned `DetachedRingChild` is stopped/dropped.
    pub fn take_ring_child(&mut self) -> Option<DetachedRingChild> {
        #[cfg(all(windows, target_arch = "x86_64"))]
        {
            self.interrupted_at = None;
        }
        self.sharing = false;
        self.started_at = None;
        self.last_segment_progress_at = None;
        self.last_seen_newest_seq = None;
        self.last_seen_newest_bytes = 0;
        self.first_segment_pts = None;
        self.produced_finalized_segment = false;
        self.media_clock = None;
        let feed_stop = self.feed_stop.take();
        if let Some(child) = self.child.take() {
            self.stopping_ring_children.fetch_add(1, Ordering::AcqRel);
            Some(DetachedRingChild {
                child: Some(child),
                feed_stop,
                stopping_counter: Arc::clone(&self.stopping_ring_children),
            })
        } else {
            if let Some(stop) = feed_stop {
                stop.store(true, Ordering::Relaxed);
            }
            None
        }
    }

    /// Checks whether an active full-session `ffmpeg` process exited unexpectedly on its own.
    /// If `try_wait()` fails fatally, returns `Some(child)` so the caller kills/reaps it off-lock
    /// before salvaging `temp_mkv`.
    pub fn poll_session_exited(
        &mut self,
    ) -> Option<(Option<CaptureChild>, PathBuf, PathBuf, String)> {
        enum PollState {
            Running,
            ExitedCleanly,
            FatalError,
        }
        let state = match self.session_child.as_mut() {
            Some(_)
                if self
                    .session_meter
                    .recording_stalled_for(Duration::from_secs(30)) =>
            {
                warn!("Recording output stopped advancing; salvaging the partial file");
                PollState::FatalError
            }
            Some((child, _, _, _)) => match child.try_wait() {
                Ok(Some(_)) => PollState::ExitedCleanly,
                Ok(None) => PollState::Running,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => PollState::Running,
                Err(_) => PollState::FatalError,
            },
            None => PollState::Running,
        };
        match state {
            PollState::Running => None,
            PollState::ExitedCleanly => self
                .session_child
                .take()
                .map(|(_, temp_mkv, dest_mp4, game_name)| (None, temp_mkv, dest_mp4, game_name)),
            PollState::FatalError => {
                self.session_child
                    .take()
                    .map(|(child, temp_mkv, dest_mp4, game_name)| {
                        (Some(child), temp_mkv, dest_mp4, game_name)
                    })
            }
        }
    }

    /// Applies new settings. The capture is only restarted when the recorded stream itself
    /// changes, and the existing buffer is kept whenever the new stream can be joined to it.
    pub fn reconfigure(
        &mut self,
        ring_dir: PathBuf,
        config: &AppConfig,
        gpu: &GpuCapabilities,
        monitors: &[MonitorInfo],
        preprobed: &PreprobedCaptureDevices,
    ) -> Option<DetachedRingChild> {
        let segment_secs = config.buffer.disk_segment_secs.clamp(2, 5);
        let audio_kbps = config.audio.bitrate_kbps;
        let profiles = build_capture_profiles(config, gpu, monitors, preprobed);
        self.max_duration_secs = config.buffer.duration_secs.max(5);
        self.max_disk_cache_bytes = u64::from(config.buffer.max_disk_cache_mb) * 1024 * 1024;
        #[cfg(windows)]
        self.cache.set_budget(config.buffer.ram_cap_mb);
        let dir_changed = ring_dir != self.ring_dir;
        let pinned = pinned_layout(&config.recording.capture_target, monitors);
        let target_changed = self.target != config.recording.capture_target;
        let same_stream = !dir_changed
            && !target_changed
            && self.pinned_layout == pinned
            && segment_secs == self.segment_secs
            && profiles.len() == self.profiles.len()
            && profiles
                .iter()
                .zip(&self.profiles)
                .all(|(a, b)| a.signature(audio_kbps) == b.signature(self.audio_kbps));
        if same_stream {
            // The Windows watcher probes every 10s. Unchanged settings must not erase
            // a failed capture method's cooldown or bypass the restart backoff.
            return None;
        }
        let prev = self.take_ring_child();
        if target_changed {
            self.target = config.recording.capture_target.clone();
            self.kept_gens.clear();
            self.last_spawn_sig = None;
            self.generation = self.generation.saturating_add(1);
            self.cached_ring_stats = RingStats::default();
        }
        if dir_changed {
            let _ = fs::create_dir_all(&ring_dir);
            sweep_ring_dir(&ring_dir);
            self.ring_dir = ring_dir;
            self.kept_gens.clear();
            self.last_spawn_sig = None;
        }
        self.segment_secs = segment_secs;
        self.audio_kbps = audio_kbps;
        self.pinned_layout = pinned;
        self.profiles = profiles;
        self.native_retry = NativeRetry::default();
        self.dxgi_recovery = DxgiRecovery::default();
        self.active_profile_idx = 0;
        self.failed_profiles.clear();
        self.consecutive_failures = 0;
        self.next_retry_at = None;
        prev
    }

    pub(crate) fn ring_running(&self) -> bool {
        !self.paused && self.child.is_some()
    }

    pub fn is_paused(&self) -> bool {
        self.paused
    }

    pub fn set_paused(&mut self, paused: bool) -> Option<DetachedRingChild> {
        if self.paused == paused {
            return None;
        }
        self.paused = paused;
        self.native_retry = NativeRetry::default();
        self.dxgi_recovery = DxgiRecovery::default();
        if paused {
            // A deliberate pause is a hard boundary. Never bring back pre-pause
            // footage (including a final private-window frame) on resume.
            self.kept_gens.clear();
            self.last_spawn_sig = None;
            self.generation = self.generation.saturating_add(1);
            self.cached_ring_stats = RingStats::default();
            self.take_ring_child()
        } else {
            self.active_profile_idx = 0;
            self.failed_profiles.clear();
            self.consecutive_failures = 0;
            self.next_retry_at = None;
            None
        }
    }

    fn cool_down_active_profile(&mut self, reason: &str) {
        self.dxgi_recovery = DxgiRecovery::default();
        if let Some(p) = self.active_profile() {
            warn!("Marking capture profile '{}' failed ({reason})", p.label);
            self.failed_profiles.insert(p.label.clone(), Instant::now());
        }
    }

    fn record_profile_failure(&mut self, reason: &str) {
        self.cool_down_active_profile(reason);
        if self.active_profile_idx + 1 < self.profiles.len() {
            self.active_profile_idx += 1;
            info!(
                "Falling back to capture profile: {}",
                self.profiles[self.active_profile_idx].label
            );
        } else {
            // Every method failed: retry them all after a bounded backoff.
            self.active_profile_idx = 0;
            self.failed_profiles.clear();
            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
            let backoff_secs = (2u64 << self.consecutive_failures.min(4)).min(30);
            self.next_retry_at = Some(Instant::now() + Duration::from_secs(backoff_secs));
            warn!("All capture profiles failed ({reason}); retrying in {backoff_secs}s");
        }
    }

    fn handle_capture_exit(&mut self, code: Option<i32>, ran_for: Duration, produced: bool) {
        let dxgi = self.active_profile().is_some_and(CaptureProfile::is_dxgi);
        // An unsupported Vulkan/CUDA import can fail with the same error as an
        // Alt+Tab. Before the first successful segment, use regular DXGI immediately.
        let new_bridge = !produced
            && self
                .active_profile()
                .is_some_and(|p| p.native.is_some() || p.separate_d3d_input());
        if !new_bridge && self.dxgi_recovery.retry(dxgi, code, produced) {
            // Keep the same stream signature and replay history. The next
            // worker recreates duplication against the new desktop.
            info!("Reacquiring DXGI capture after external device error");
            self.next_retry_at = None;
        } else if ran_for < Duration::from_secs(6) || !produced {
            self.record_profile_failure("capture exited during startup");
        } else {
            self.consecutive_failures = 0;
            self.next_retry_at = None;
        }
    }

    pub fn tick(&mut self, game_in_foreground: bool, busy: bool) -> Option<DetachedRingChild> {
        let current_gen_segs = self.prune_and_scan_segments();

        if self.paused || capture_disabled_by_env() {
            return None;
        }

        // Never spawn a new FFmpeg while an old detached worker is still releasing DXGI/NVENC/audio.
        if self.stopping_ring_children.load(Ordering::Acquire) > 0 && self.child.is_none() {
            return None;
        }

        let mut orphaned_child: Option<DetachedRingChild> = None;
        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let ran_for = self
                        .started_at
                        .map(|t| t.elapsed())
                        .unwrap_or(Duration::ZERO);
                    // A short-lived worker may have rotated a segment since the
                    // last scan, before the watcher ever saw it running.
                    let produced =
                        self.produced_finalized_segment || has_completed_segment(&current_gen_segs);
                    let shared = std::mem::take(&mut self.sharing);
                    #[cfg(all(windows, target_arch = "x86_64"))]
                    if !shared && produced {
                        if let (Some(origin), Some(source)) = (
                            self.media_clock.as_ref().and_then(MediaClock::origin),
                            self.active_profile().and_then(|p| p.native.as_ref()),
                        ) {
                            if let Some(end) =
                                self.ring_meter.media_end(origin, source.settings.fps)
                            {
                                self.interrupted_at = Some((end, Instant::now()));
                            }
                        }
                    }
                    if !shared || !status.success() {
                        warn!("Capture worker exited ({status}) after {:.1}s (produced_segment={produced}) on profile '{}'",
                            ran_for.as_secs_f32(), self.active_profile().map_or("unknown", |p| p.label.as_str()));
                    }
                    self.child = None;
                    self.started_at = None;
                    self.last_segment_progress_at = None;
                    self.last_seen_newest_seq = None;
                    self.last_seen_newest_bytes = 0;
                    self.first_segment_pts = None;
                    self.produced_finalized_segment = false;
                    self.media_clock = None;
                    if let Some(stop) = self.feed_stop.take() {
                        stop.store(true, Ordering::Relaxed);
                    }

                    // End of a recording is an expected EOF for the copy
                    // worker. Never blacklist the hardware capture method.
                    if !shared {
                        self.handle_capture_exit(status.code(), ran_for, produced);
                    }
                }
                Ok(None) => {
                    #[cfg(all(windows, target_arch = "x86_64"))]
                    if let Some((last, exit)) = self.interrupted_at {
                        if let Some(first) = self.media_clock.as_ref().and_then(MediaClock::origin)
                        {
                            self.interrupted_at = None;
                            warn!(
                                "Capture resumed. Estimated video gap={} ms, restart={} ms, mic packet age ms={:?}",
                                first.saturating_duration_since(last).as_millis(),
                                first.saturating_duration_since(exit).as_millis(),
                                crate::audio_feed::mic_packet_age_ms()
                            );
                        }
                    }
                    // Capture the first segment's initial PTS once per generation so voice cutoff
                    // calculations remain accurate even after FFmpeg rotates older CSV lines out.
                    if self.first_segment_pts.is_none() && !current_gen_segs.is_empty() {
                        self.first_segment_pts =
                            read_segment_csv_first_start(&self.ring_dir, self.generation);
                    }
                    // Stall watchdog: ensure the active FFmpeg process is actually writing and
                    // rotating segments rather than silently hung on D3D11/WGC/AVFoundation/audio.
                    // Track the newest segment's monotonic sequence number and byte size (NOT
                    // total ring count/bytes, which stay flat or drop once pruning caps the ring).
                    if has_completed_segment(&current_gen_segs) {
                        self.produced_finalized_segment = true;
                    }
                    if update_segment_progress(
                        &current_gen_segs,
                        &mut self.last_seen_newest_seq,
                        &mut self.last_seen_newest_bytes,
                    ) {
                        self.last_segment_progress_at = Some(Instant::now());
                    }

                    let startup_stall = !self.produced_finalized_segment
                        && self.started_at.is_some_and(|t| {
                            t.elapsed()
                                >= Duration::from_secs(u64::from(self.segment_secs * 3).max(10))
                        });
                    let runtime_stall = self.produced_finalized_segment
                        && self
                            .last_segment_progress_at
                            .or(self.started_at)
                            .is_some_and(|t| {
                                t.elapsed()
                                    >= Duration::from_secs(u64::from(self.segment_secs * 5).max(16))
                            });

                    // A stalled relay never changes the hardware profile. Start
                    // independent replay immediately. This worker is only a
                    // packet copier, so no DXGI or audio device must be released.
                    if self.shared_output_stalled() {
                        warn!("Shared output stopped advancing. Resuming independent replay.");
                        orphaned_child = self.take_ring_child();
                        self.spawn_ring_capture();
                        return orphaned_child;
                    }

                    // WGC can stop delivering frames for several seconds, then
                    // advance several segments at once with CFR duplicates. This
                    // evades the normal 16s hang timeout. Only intervene in a
                    // foreground game when we have a DXGI alternative.
                    if !self.sharing && self.recover_stalled_game_fallback(game_in_foreground) {
                        orphaned_child = self.take_ring_child();
                        return orphaned_child;
                    }
                    if startup_stall || runtime_stall {
                        let shared_copy = self.sharing;
                        let reason = if startup_stall {
                            "startup stall (no finalized segments)"
                        } else {
                            "runtime stall (segments stopped advancing)"
                        };
                        orphaned_child = self.take_ring_child();
                        if !shared_copy {
                            self.record_profile_failure(reason);
                        }
                        return orphaned_child;
                    }

                    // If we fell back to a lower-priority profile (e.g. CPU libx264 after a sleep
                    // or transient GPU TDR), promote back to the preferred GPU profile once its
                    // cooldown has expired so the daemon doesn't stay stuck on CPU forever.
                    // A healthy standard DXGI path already has hardware encoding.
                    // Don't restart it every ten minutes on unsupported drivers.
                    let compatible = self
                        .profiles
                        .first()
                        .is_some_and(|p| p.native.is_some() || p.separate_d3d_input());
                    let normal_dxgi = compatible
                        && self
                            .active_profile()
                            .is_some_and(|p| p.native.is_none() && p.is_dxgi());
                    let idle = !self.sharing
                        && !game_in_foreground
                        && !busy
                        && self.session_child.is_none()
                        && self.active_profile_idx > 0;
                    let retry = self.native_retry.ready(
                        Instant::now(),
                        idle && normal_dxgi && self.produced_finalized_segment,
                        self.max_duration_secs,
                    );
                    if idle && (!normal_dxgi || retry) {
                        self.failed_profiles
                            .retain(|_, at| at.elapsed() < FAILED_PROFILE_RETRY);
                        let preferred_ready = self
                            .profiles
                            .first()
                            .is_some_and(|p| !self.failed_profiles.contains_key(&p.label));
                        if retry
                            || (preferred_ready
                                && self
                                    .started_at
                                    .is_some_and(|t| t.elapsed() >= FAILED_PROFILE_RETRY))
                        {
                            self.failed_profiles.remove(&self.profiles[0].label);
                            info!(
                                "Promoting capture back to preferred profile '{}' after fallback cooldown",
                                self.profiles[0].label
                            );
                            orphaned_child = self.take_ring_child();
                            self.dxgi_recovery = DxgiRecovery::default();
                            self.active_profile_idx = 0;
                            self.consecutive_failures = 0;
                            self.next_retry_at = None;
                            return orphaned_child;
                        }
                    }

                    if self.produced_finalized_segment
                        && self
                            .started_at
                            .is_some_and(|t| t.elapsed() >= Duration::from_secs(10))
                    {
                        self.consecutive_failures = 0;
                        if compatible && self.active_profile_idx == 0 && !self.sharing {
                            self.native_retry = NativeRetry::default();
                        }
                    }
                    return None;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    return None;
                }
                Err(_) => {
                    orphaned_child = self.take_ring_child();
                }
            }
        }

        if let Some(retry_at) = self.next_retry_at {
            if Instant::now() < retry_at {
                return orphaned_child;
            }
            self.next_retry_at = None;
        }

        self.spawn_ring_capture();
        orphaned_child
    }

    fn recover_stalled_game_fallback(&mut self, game_in_foreground: bool) -> bool {
        let stalled = game_in_foreground
            && self.active_profile_idx > 0
            && self.produced_finalized_segment
            && self
                .last_segment_progress_at
                .is_some_and(|t| t.elapsed() >= Duration::from_secs(4))
            && self.profiles.first().is_some_and(CaptureProfile::is_dxgi)
            && self
                .active_profile()
                .is_some_and(|p| p.uses_source("gfxcapture="));
        if stalled {
            self.cool_down_active_profile("WGC stopped advancing during gameplay");
            self.failed_profiles.remove(&self.profiles[0].label);
            self.active_profile_idx = 0;
            self.next_retry_at = None;
        }
        stalled
    }

    fn spawn_ring_capture(&mut self) {
        #[cfg(target_os = "macos")]
        {
            if !truongclips_platform_mac::has_screen_recording_permission() {
                if !self.screen_permission_blocked {
                    self.screen_permission_blocked = true;
                    warn!(
                        "Waiting for macOS Screen Recording permission before starting live capture"
                    );
                }
                return;
            }
            if self.screen_permission_blocked {
                self.screen_permission_blocked = false;
                self.failed_profiles.clear();
                self.active_profile_idx = 0;
                self.consecutive_failures = 0;
                self.next_retry_at = None;
            }
        }
        let Some(ffmpeg) = locate_binary("ffmpeg") else {
            return;
        };
        if self.profiles.is_empty() || !layout_is_current(self.pinned_layout.as_ref()) {
            // Never reopen an old output number on a rearranged desktop.
            // The watcher rebuilds the profiles for the current layout.
            return;
        }
        // Skip methods that recently failed to start (unless all of them did).
        self.failed_profiles
            .retain(|_, at| at.elapsed() < FAILED_PROFILE_RETRY);
        if let Some(idx) = (self.active_profile_idx..self.profiles.len())
            .find(|&i| !self.failed_profiles.contains_key(&self.profiles[i].label))
        {
            self.active_profile_idx = idx;
        } else {
            self.failed_profiles.clear();
            self.active_profile_idx = 0;
        }
        let Some(profile) = self.profiles.get(self.active_profile_idx) else {
            return;
        };

        let sig = profile.signature(self.audio_kbps);
        let next_gen = self.generation.saturating_add(1);
        let pattern = format!("seg_g{:06}_%06d.mkv", next_gen);
        let list_name = format!("segments_g{:06}.csv", next_gen);

        let feeds = match AudioFeeds::start(profile.anchor) {
            Ok(f) => f,
            Err(err) => {
                warn!("Failed to start audio capture: {err}");
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let backoff_secs = (2u64 << self.consecutive_failures.min(4)).min(30);
                self.next_retry_at = Some(Instant::now() + Duration::from_secs(backoff_secs));
                return;
            }
        };
        let list_size = ((self.max_duration_secs / self.segment_secs.max(1)) + 16).max(64);
        let mut args = assemble_capture_args(profile, feeds.input_args(), self.audio_kbps);
        args.extend(segment_output_args(
            self.segment_secs,
            &list_name,
            list_size,
        ));
        args.push(pattern);

        let _ = fs::create_dir_all(&self.ring_dir);
        #[cfg(windows)]
        self.cache.prepare(&self.ring_dir, next_gen, 0);
        let mut cmd = Command::new(ffmpeg);
        cmd.current_dir(&self.ring_dir)
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(
                if profile.native.is_none() && profile.anchor == AudioAnchor::FfmpegStart {
                    Stdio::piped()
                } else {
                    Stdio::null()
                },
            )
            .stderr(Stdio::piped());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(capture_creation_flags(profile));
        #[cfg(target_os = "macos")]
        apply_low_cpu_priority(&mut cmd);

        match CaptureChild::spawn(&mut cmd, profile, &feeds) {
            Ok(mut child) => {
                if profile.native.is_none() {
                    if let Some(pipe) = child.mux.stdout.take() {
                        feeds.watch_video_start(pipe);
                    }
                }
                // Keep earlier segments only if this run produces the exact same stream layout, so
                // a saved clip can join them with stream copy; commit only after spawn succeeds.
                if self.last_spawn_sig.as_deref() == Some(sig.as_str()) {
                    if self.generation > 0 {
                        self.kept_gens.push(self.generation);
                    }
                } else {
                    self.kept_gens.clear();
                }
                self.last_spawn_sig = Some(sig);
                self.generation = next_gen;

                info!(
                    "Started live ring-buffer capture (PID {}, gen {}) using '{}'",
                    child.mux.id(),
                    self.generation,
                    profile.label
                );
                let now = Instant::now();
                self.ring_meter.start(&mut child);
                self.child = Some(child);
                self.feed_stop = Some(feeds.stop_handle());
                self.media_clock = Some(feeds.media_clock());
                self.started_at = Some(now);
                self.last_segment_progress_at = Some(now);
                self.last_seen_newest_seq = None;
                self.last_seen_newest_bytes = 0;
                self.first_segment_pts = None;
                self.produced_finalized_segment = false;
            }
            Err(err) => {
                feeds.stop();
                warn!("Failed to spawn capture worker '{}': {err}", profile.label);
                if profile.native.is_some() {
                    self.record_profile_failure("native worker unavailable");
                    return;
                }
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let backoff_secs = (2u64 << self.consecutive_failures.min(4)).min(30);
                self.next_retry_at = Some(Instant::now() + Duration::from_secs(backoff_secs));
            }
        }
    }

    pub fn stop_ring_capture(&mut self) {
        self.sharing = false;
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
        if let Some(stop) = self.feed_stop.take() {
            stop.store(true, Ordering::Relaxed);
        }
        self.started_at = None;
        self.last_segment_progress_at = None;
        self.last_seen_newest_seq = None;
        self.last_seen_newest_bytes = 0;
        self.first_segment_pts = None;
        self.produced_finalized_segment = false;
        self.media_clock = None;
        let _ = self.prune_and_scan_segments();
    }

    /// Generations whose segments belong to the buffer, oldest first.
    fn live_generations(&self) -> Vec<u64> {
        let mut gens = self.kept_gens.clone();
        gens.push(self.generation);
        gens
    }

    /// Returns cached ring-buffer statistics updated on every 2 s supervisor tick (O(1), zero
    /// disk I/O under `DaemonState` locks during 1 s `GetStatus` polling).
    pub fn ring_stats(&self) -> RingStats {
        self.cached_ring_stats.clone()
    }

    /// Single-pass `read_dir` scan: removes stale/orphan segments, enforces count and disk-cache
    /// caps in-memory, refreshes `cached_ring_stats`, and returns segments belonging to the
    /// active generation for the stall watchdog.
    fn prune_and_scan_segments(&mut self) -> Vec<RingSegment> {
        let gens = self.live_generations();
        let order = |g: u64| gens.iter().position(|&x| x == g).unwrap_or(0);
        let mut segs: Vec<RingSegment> = Vec::new();

        if let Ok(entries) = fs::read_dir(&self.ring_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() || !ft.is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if let Some((seg_gen, seq)) = parse_segment_name(fname) {
                    if !gens.contains(&seg_gen) {
                        let _ = fs::remove_file(path);
                    } else if let Some(meta) = segment_metadata(&entry) {
                        segs.push(RingSegment {
                            generation: seg_gen,
                            seq,
                            path,
                            bytes: meta.len(),
                            modified: meta.modified().ok(),
                        });
                    }
                } else if let Some(csv_gen) = parse_segment_list_name(fname) {
                    if !gens.contains(&csv_gen) {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }

        segs.sort_by_key(|s| (order(s.generation), s.generation, s.seq));

        // Protect at most 30 seconds of requested reactions until staging.
        // The configured byte limit and low-space protection still take priority.
        let extra = if self.hold_until.is_some_and(|t| Instant::now() < t) {
            30
        } else {
            0
        };
        let max_keep = ((self.max_duration_secs + extra)
            .div_ceil(self.segment_secs.max(1))
            .max(2)
            + 2) as usize;
        let max_age = Duration::from_secs(u64::from(
            self.max_duration_secs + extra + self.segment_secs,
        ));
        let excess = segs.len().saturating_sub(max_keep);
        let mut kept: Vec<RingSegment> = Vec::with_capacity(segs.len());
        for (i, seg) in segs.into_iter().enumerate() {
            let stale = seg.generation != self.generation
                && seg
                    .modified
                    .is_some_and(|m| m.elapsed().unwrap_or_default() > max_age);
            if i < excess || stale {
                let _ = fs::remove_file(&seg.path);
            } else {
                kept.push(seg);
            }
        }

        // Enforce optional max disk cache byte limit while always preserving the 2 newest segments.
        if self.max_disk_cache_bytes > 0 && kept.len() > 2 {
            let mut total_bytes: u64 = kept.iter().map(|s| s.bytes).sum();
            let mut drop_prefix = 0usize;
            let limit = kept.len() - 2;
            while drop_prefix < limit && total_bytes > self.max_disk_cache_bytes {
                if fs::remove_file(&kept[drop_prefix].path).is_ok() {
                    total_bytes = total_bytes.saturating_sub(kept[drop_prefix].bytes);
                    drop_prefix += 1;
                } else {
                    break;
                }
            }
            if drop_prefix > 0 {
                kept.drain(..drop_prefix);
            }
        }

        // Forget runs that have no segments left.
        self.kept_gens
            .retain(|g| kept.iter().any(|s| s.generation == *g));

        // Update cached RingStats from the surviving in-memory segment list (zero extra syscalls).
        let total_bytes: u64 = kept.iter().map(|s| s.bytes).sum();
        let ready_slice = if self.child.is_some() && !kept.is_empty() {
            &kept[..kept.len() - 1]
        } else {
            &kept[..]
        };
        let ready_paths: Vec<PathBuf> = ready_slice
            .iter()
            .filter(|s| s.bytes > 1024)
            .map(|s| s.path.clone())
            .collect();
        let count = ready_paths.len();
        let buffered_secs =
            (count as f32 * self.segment_secs as f32).min(self.max_duration_secs as f32);
        self.cached_ring_stats = RingStats {
            segment_count: count,
            buffered_secs,
            total_bytes,
            segments: ready_paths,
        };

        let cur_gen = self.generation;
        #[cfg(windows)]
        {
            // Unlink expired files before releasing their cache handles.
            self.cache
                .sync(&self.ring_dir, &kept, cur_gen, self.child.is_some());
        }
        kept.into_iter()
            .filter(|s| s.generation == cur_gen)
            .collect()
    }

    pub fn retain_reactions(&mut self, cutoff: Instant) {
        let until = cutoff + Duration::from_secs(u64::from(self.segment_secs) + 2);
        self.hold_until = Some(self.hold_until.map_or(until, |old| old.max(until)));
    }

    /// Captures lightweight metadata so segment scanning and hard-link/copy staging can run
    /// completely off-lock inside `spawn_blocking`.
    pub fn remux_snapshot(&self) -> RemuxSnapshot {
        RemuxSnapshot {
            ring_dir: self.ring_dir.clone(),
            generations: self.live_generations(),
            current_generation: self.generation,
            segment_secs: self.segment_secs,
            max_duration_secs: self.max_duration_secs,
            is_capturing: self.child.is_some()
                || self.stopping_ring_children.load(Ordering::Acquire) > 0,
            active_codec: self.active_profile().map(|p| p.codec),
            media_clock_origin: self.media_clock.as_ref().and_then(MediaClock::origin),
            first_segment_pts: self.first_segment_pts,
        }
    }

    /// Stages finalized segments into a dedicated temp directory via hard-links (fallback copy)
    /// so live pruning or profile reconfiguration cannot delete files while off-lock remux runs.
    pub fn stage_remux_segments(&self) -> Result<(PathBuf, Vec<PathBuf>, f32), String> {
        stage_remux_segments_off_lock(&self.remux_snapshot(), false)
    }

    pub fn remux_ring_to_mp4(&self, dest_mp4: &Path) -> Result<usize, String> {
        let (stage_dir, segments, _) = self.stage_remux_segments()?;
        remux_staged_segments_to_mp4(&stage_dir, &segments, dest_mp4, None)
    }

    pub fn session_health(&self) -> Delivery {
        self.session_meter.read(None)
    }
    pub(crate) fn replay_health_reader(
        &self,
    ) -> impl FnOnce(Instant, u32) -> Delivery + Send + 'static {
        let meter = self.ring_meter.clone();
        move |end, secs| meter.between(end, secs)
    }

    pub(crate) fn live_session_health(&self) -> Delivery {
        if self.session_child.is_some() {
            let mut delivery = self.session_meter.read(Some(5));
            delivery.stalled |= self
                .session_meter
                .recording_stalled_for(Duration::from_secs(8));
            delivery
        } else {
            Delivery::default()
        }
    }
    pub(crate) fn slow_delivery(&self, target: u32) -> Option<f32> {
        let ring = self
            .child
            .as_ref()
            .and_then(|_| self.ring_meter.slow_delivery(target));
        if self.sharing || self.session_child.is_none() {
            return ring;
        }
        ring.into_iter()
            .chain(self.session_meter.slow_delivery(target))
            .reduce(f32::min)
    }

    pub fn live_health(&self) -> Delivery {
        if self.child.is_some() {
            self.ring_meter.read(Some(5))
        } else if self.session_child.is_some() {
            self.session_meter.read(Some(5))
        } else {
            Delivery::default()
        }
    }

    pub(crate) fn install_session_recording(
        &mut self,
        mut handle: SessionProcess,
        shared: Option<(String, MediaClock)>,
    ) -> Result<Option<DetachedRingChild>, Box<SessionProcess>> {
        if self.session_child.is_some() {
            return Err(Box::new(handle));
        }
        let old = if let Some((sig, clock)) = shared {
            self.session_meter
                .start_with_clock(&mut handle.0, Some((clock.clone(), handle.1.clone())));
            handle
                .0
                .mux
                .stdout
                .take()
                .and_then(|pipe| self.share_recording(pipe, clock, sig))
        } else {
            self.session_meter.start(&mut handle.0);
            None
        };
        self.session_child = Some(handle);
        Ok(old)
    }

    pub fn take_session_recording(&mut self) -> Option<(CaptureChild, PathBuf, PathBuf, String)> {
        self.session_child.take()
    }

    pub fn stop_session_recording(&mut self) -> Result<Option<(PathBuf, String)>, String> {
        let Some(handle) = self.session_child.take() else {
            return Ok(None);
        };
        finalize_session_recording(handle, None)
    }

    pub fn shutdown(&mut self) {
        self.stop_ring_capture();
        let _ = self.stop_session_recording();
    }
}

impl Drop for LiveCaptureSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Debug, Clone)]
pub struct RemuxSnapshot {
    pub ring_dir: PathBuf,
    /// Capture runs whose segments make up the buffer, oldest first.
    pub generations: Vec<u64>,
    /// Active generation currently being written by FFmpeg.
    pub current_generation: u64,
    pub segment_secs: u32,
    pub max_duration_secs: u32,
    pub is_capturing: bool,
    /// Known video codec of the active ring segments so remux can skip spawning `ffprobe`.
    pub active_codec: Option<VideoCodec>,
    /// Wall-clock `Instant` corresponding to media timestamp `0.000s` in `current_generation`.
    pub media_clock_origin: Option<Instant>,
    /// Recorded `start` PTS of the very first segment in `current_generation` (persisted across
    /// CSV line evictions so multi-hour/24h uptime never drifts `rel_end`).
    pub first_segment_pts: Option<f64>,
}

/// Parses `seg_g<gen>_<seq>.mkv`.
fn parse_segment_name(name: &str) -> Option<(u64, u64)> {
    let rest = name.strip_prefix("seg_g")?.strip_suffix(".mkv")?;
    let (generation, seq) = rest.split_once('_')?;
    Some((generation.parse().ok()?, seq.parse().ok()?))
}

/// Parses `segments_g<gen>.csv`.
fn parse_segment_list_name(name: &str) -> Option<u64> {
    name.strip_prefix("segments_g")?
        .strip_suffix(".csv")?
        .parse()
        .ok()
}

/// Reads exact per-segment durations (`seg_g<gen>_<seq>.mkv -> secs`) written by FFmpeg's
/// `-segment_list_type csv` muxer so `concat.txt` can specify exact segment boundaries and
/// eliminate the 25–58 ms Matroska audio gaps between consecutive ring segments.
fn read_segment_csv_durations(
    ring_dir: &Path,
    generations: &[u64],
) -> std::collections::HashMap<String, f64> {
    let mut map = std::collections::HashMap::new();
    for &gen in generations {
        let csv_path = ring_dir.join(format!("segments_g{gen:06}.csv"));
        let Ok(raw) = fs::read_to_string(&csv_path) else {
            continue;
        };
        let mut rows = raw.lines().peekable();
        while let Some(line) = rows.next() {
            let mut cols = line.split(',');
            let Some(name) = cols.next().map(str::trim) else {
                continue;
            };
            let Some(start) = cols.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
                continue;
            };
            let Some(end) = cols.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
                continue;
            };
            // Matroska can truncate the final frame's duration to whole
            // milliseconds (0.999 s at 60 fps). Prefer the next keyframe's
            // timestamp within one tick so this error cannot accumulate over
            // a long replay. Never bridge a real gap or another generation.
            let boundary = rows
                .peek()
                .and_then(|row| row.split(',').nth(1))
                .and_then(|value| value.trim().parse::<f64>().ok())
                .filter(|next| (next - end).abs() <= 0.001_001)
                .unwrap_or(end);
            let dur = boundary - start;
            if dur.is_finite() && (0.2..=60.0).contains(&dur) {
                map.insert(name.to_string(), dur);
            }
        }
    }
    map
}

/// Reads the initial `start` PTS from the first valid row of `segments_g<gen>.csv`.
fn read_segment_csv_first_start(ring_dir: &Path, generation: u64) -> Option<f64> {
    let csv_path = ring_dir.join(format!("segments_g{generation:06}.csv"));
    let raw = fs::read_to_string(&csv_path).ok()?;
    for line in raw.lines() {
        let mut cols = line.split(',');
        let _name = cols.next()?;
        let start = cols.next().and_then(|s| s.trim().parse::<f64>().ok())?;
        let end = cols.next().and_then(|s| s.trim().parse::<f64>().ok())?;
        if start.is_finite() && end.is_finite() && end > start {
            return Some(start);
        }
    }
    None
}

/// Reads each segment's exact media end timestamp relative to the generation's first frame
/// (`seg_g<gen>_<seq>.mkv -> end - origin`) from `segments_g<gen>.csv`, using the supervisor's
/// latched `known_origin` so rolling CSV eviction after hours of capture never resets `origin`.
fn read_segment_csv_rel_ends(
    ring_dir: &Path,
    generation: u64,
    known_origin: Option<f64>,
) -> HashMap<String, f64> {
    let mut map = HashMap::new();
    let csv_path = ring_dir.join(format!("segments_g{generation:06}.csv"));
    let Ok(raw) = fs::read_to_string(&csv_path) else {
        return map;
    };
    let mut first_start: Option<f64> = known_origin;
    for line in raw.lines() {
        let mut cols = line.split(',');
        let Some(name) = cols.next().map(str::trim) else {
            continue;
        };
        let Some(start) = cols.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        let Some(end) = cols.next().and_then(|s| s.trim().parse::<f64>().ok()) else {
            continue;
        };
        if !start.is_finite() || !end.is_finite() || end <= start {
            continue;
        }
        let origin = *first_start.get_or_insert(start);
        let rel_end = end - origin;
        if rel_end.is_finite() && rel_end > 0.0 {
            map.insert(name.to_string(), rel_end);
        }
    }
    map
}

struct RingSegment {
    generation: u64,
    seq: u64,
    path: PathBuf,
    bytes: u64,
    modified: Option<std::time::SystemTime>,
}

fn has_completed_segment(segments: &[RingSegment]) -> bool {
    segments
        .split_last()
        .is_some_and(|(_, closed)| closed.iter().any(|s| s.bytes > 1024))
}

/// Checks whether the active capture generation has advanced by looking at its newest segment's
/// strictly monotonic sequence number and current file size (unaffected by pruning old segments).
fn update_segment_progress(
    gen_segs: &[RingSegment],
    last_newest_seq: &mut Option<u64>,
    last_newest_bytes: &mut u64,
) -> bool {
    let Some(newest) = gen_segs.last() else {
        return false;
    };
    let progressed = *last_newest_seq != Some(newest.seq) || newest.bytes > *last_newest_bytes;
    if progressed {
        *last_newest_seq = Some(newest.seq);
        *last_newest_bytes = newest.bytes;
    }
    progressed
}

/// Both the supervisor and the independent save worker must agree about
/// which segment is open. Never count an unused cache reservation as a frame.
fn segment_metadata(entry: &fs::DirEntry) -> Option<fs::Metadata> {
    let meta = entry.metadata().ok()?;
    if !meta.is_file() || meta.is_symlink() {
        return None;
    }
    #[cfg(windows)]
    if meta.len() <= 1 {
        // NTFS can lag behind on directory metadata while a file is open.
        let live = fs::File::open(entry.path())
            .and_then(|f| f.metadata())
            .ok()?;
        return (live.len() != 1).then_some(live);
    }
    Some(meta)
}

// FFmpeg splits sequentially. While waiting for rollover, probe one path
// instead of enumerating and sorting up to 1,800 files every 80 ms.
fn next_segment(path: &Path, generation: u64) -> Option<PathBuf> {
    let (g, seq) = parse_segment_name(path.file_name()?.to_str()?)?;
    let next = if g == generation {
        seq.checked_add(1)?
    } else {
        0
    };
    Some(path.with_file_name(format!("seg_g{generation:06}_{next:06}.mkv")))
}

fn segment_opened(path: &Path) -> bool {
    // One-byte Windows lookahead reservations are not live segments.
    // Query the handle because NTFS directory lengths can be stale.
    fs::File::open(path)
        .and_then(|file| file.metadata())
        .is_ok_and(|m| m.is_file() && m.len() != 1)
}

/// Segments of the given capture runs, in recording order.
fn list_ring_segments(ring_dir: &Path, generations: &[u64]) -> Vec<RingSegment> {
    let mut segs = Vec::new();
    if let Ok(entries) = fs::read_dir(ring_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            let Some((generation, seq)) = path
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(parse_segment_name)
            else {
                continue;
            };
            if !generations.contains(&generation) {
                continue;
            }
            if let Some(meta) = segment_metadata(&entry) {
                segs.push(RingSegment {
                    generation,
                    seq,
                    path,
                    bytes: meta.len(),
                    modified: meta.modified().ok(),
                });
            }
        }
    }
    let order = |g: u64| generations.iter().position(|&x| x == g).unwrap_or(0);
    segs.sort_by_key(|s| (order(s.generation), s.generation, s.seq));
    segs
}

pub struct StagedRingSegments {
    pub stage_dir: PathBuf,
    pub segments: Vec<PathBuf>,
    pub buffered_secs: f32,
    /// Exact media end timestamp (seconds since `media_clock_origin`) of the last included segment
    /// in `current_generation`, read directly from `segments_g<gen>.csv` so tail trimming operates
    /// strictly in media PTS time (zero encode/mux pipeline latency error).
    pub last_segment_media_end_secs: Option<f64>,
}

/// Collects the buffer's finished segments and stages them into a dedicated temp directory via
/// hard-links (fallback copy); safe to invoke inside `spawn_blocking`.
///
/// While capture runs, the newest segment is still being written. With
/// `wait_for_current_segment`, this waits (up to one segment length) for FFmpeg to finish it so
/// the saved clip reaches the moment the user asked to save; otherwise it is left out.
pub fn stage_remux_segments_off_lock(
    snap: &RemuxSnapshot,
    wait_for_current_segment: bool,
) -> Result<(PathBuf, Vec<PathBuf>, f32), String> {
    let staged = stage_remux_segments_with_timing(snap, wait_for_current_segment, None, None)?;
    Ok((staged.stage_dir, staged.segments, staged.buffered_secs))
}

/// Same as [`stage_remux_segments_off_lock`], with an optional `max_tail_secs` cap so quick
/// live previews only stage and remux the most recent slice of the buffer.
pub fn stage_remux_segments_off_lock_limited(
    snap: &RemuxSnapshot,
    wait_for_current_segment: bool,
    max_tail_secs: Option<u32>,
) -> Result<(PathBuf, Vec<PathBuf>, f32), String> {
    let staged =
        stage_remux_segments_with_timing(snap, wait_for_current_segment, max_tail_secs, None)?;
    Ok((staged.stage_dir, staged.segments, staged.buffered_secs))
}

/// Stages finalized ring segments; when `target_media_end_secs` is supplied (voice triggers),
/// waits until FFmpeg finalizes the segment covering `target_media_end_secs` in `segments_g<gen>.csv`
/// and returns that segment's exact media end timestamp for zero-lag tail trimming.
pub fn stage_remux_segments_with_timing(
    snap: &RemuxSnapshot,
    wait_for_current_segment: bool,
    max_tail_secs: Option<u32>,
    target_media_end_secs: Option<f64>,
) -> Result<StagedRingSegments, String> {
    let list = || -> Vec<PathBuf> {
        list_ring_segments(&snap.ring_dir, &snap.generations)
            .into_iter()
            .map(|s| s.path)
            .collect()
    };
    let mut segments = list();
    if segments.is_empty() {
        return Err("Nothing recorded yet. Try again in a few seconds.".into());
    }

    let mut last_segment_media_end_secs: Option<f64> = None;
    if snap.is_capturing {
        let mut finished = false;
        if wait_for_current_segment {
            let csv_path = snap
                .ring_dir
                .join(format!("segments_g{:06}.csv", snap.current_generation));
            let deadline = Instant::now() + Duration::from_secs(u64::from(snap.segment_secs) + 2);
            let mut check_timing = true;
            let mut last_sig = None;
            let mut next = segments
                .last()
                .and_then(|p| next_segment(p, snap.current_generation));
            loop {
                let rolled = next.as_deref().is_some_and(segment_opened);
                if rolled {
                    segments = list();
                    next = segments
                        .last()
                        .and_then(|p| next_segment(p, snap.current_generation));
                    if target_media_end_secs.is_none() && segments.len() > 1 {
                        segments.pop();
                        finished = true;
                        break;
                    }
                }
                if let Some(target) = target_media_end_secs {
                    let sig = fs::metadata(&csv_path)
                        .ok()
                        .map(|m| (m.len(), m.modified().ok()));
                    if check_timing || rolled || sig != last_sig {
                        check_timing = false;
                        last_sig = sig;
                        let ends = read_segment_csv_rel_ends(
                            &snap.ring_dir,
                            snap.current_generation,
                            snap.first_segment_pts,
                        );
                        let finalized = segments.iter().take(segments.len().saturating_sub(1));
                        if let Some((i, end)) = finalized.enumerate().find_map(|(i, path)| {
                            let end = *ends.get(path.file_name()?.to_str()?)?;
                            (end >= target).then_some((i, end))
                        }) {
                            segments.truncate(i + 1);
                            last_segment_media_end_secs = Some(end);
                            finished = true;
                            break;
                        }
                    }
                }
                if Instant::now() >= deadline {
                    break;
                }
                std::thread::sleep(Duration::from_millis(80));
            }
        }
        if !finished {
            let now = list();
            if now.len() < 2 {
                return Err("Still starting up. Try again in a few seconds.".into());
            }
            segments = now[..now.len() - 1].to_vec();
            if target_media_end_secs.is_some() {
                let rel_ends = read_segment_csv_rel_ends(
                    &snap.ring_dir,
                    snap.current_generation,
                    snap.first_segment_pts,
                );
                last_segment_media_end_secs = segments
                    .last()
                    .and_then(|p| p.file_name()?.to_str())
                    .and_then(|name| rel_ends.get(name).copied());
            }
        }
    }
    if let Some(limit_secs) = max_tail_secs {
        let max_segs = (limit_secs.div_ceil(snap.segment_secs.max(1))).max(2) as usize;
        if segments.len() > max_segs {
            let drop_count = segments.len() - max_segs;
            segments.drain(..drop_count);
        }
    }
    let buffered_secs =
        (segments.len() as f32 * snap.segment_secs as f32).min(snap.max_duration_secs as f32);

    let non_empty: Vec<&PathBuf> = segments
        .iter()
        .filter(|p| fs::metadata(p).is_ok_and(|m| m.len() > 1024))
        .collect();

    if non_empty.is_empty() {
        return Err("Still starting up. Try again in a few seconds.".into());
    }

    let seq = MANIFEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_dir = snap
        .ring_dir
        .join(format!("remux_stage_{}_{}", std::process::id(), seq));
    fs::create_dir_all(&stage_dir).map_err(|e| e.to_string())?;

    let csv_durations = read_segment_csv_durations(&snap.ring_dir, &snap.generations);
    let mut staged = Vec::with_capacity(non_empty.len());
    let mut duration_lines = String::new();
    for (i, seg) in non_empty.iter().enumerate() {
        let dst_name = format!("seg_{i:06}.mkv");
        let dst = stage_dir.join(&dst_name);
        let staged_ok = match fs::hard_link(seg, &dst) {
            Ok(()) => true,
            Err(link_err) if link_err.kind() == std::io::ErrorKind::NotFound => {
                // Oldest segment was pruned concurrently by the watcher tick; skip cleanly.
                false
            }
            Err(_) => match fs::copy(seg, &dst) {
                Ok(_) => true,
                Err(copy_err) if copy_err.kind() == std::io::ErrorKind::NotFound => false,
                Err(copy_err) => {
                    let _ = fs::remove_dir_all(&stage_dir);
                    return Err(format!(
                        "Failed to stage ring-buffer segment {} for remux: {copy_err}",
                        seg.display()
                    ));
                }
            },
        };
        if staged_ok {
            let orig_name = seg.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if let Some(&dur) = csv_durations.get(orig_name) {
                duration_lines.push_str(&format!("{dst_name},{dur:.6}\n"));
            }
            staged.push(dst);
        }
    }
    if staged.is_empty() {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err("Couldn't save. Try again.".into());
    }
    if !duration_lines.is_empty() {
        let _ = fs::write(stage_dir.join("segment_durations.csv"), duration_lines);
    }

    Ok(StagedRingSegments {
        stage_dir,
        segments: staged,
        buffered_secs,
        last_segment_media_end_secs,
    })
}

struct StageDirGuard(PathBuf);
impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sweep_ring_dir(ring_dir: &Path) {
    if let Ok(entries) = fs::read_dir(ring_dir) {
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let p = entry.path();
            let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if ft.is_dir() {
                if name
                    .strip_prefix("remux_stage_")
                    .and_then(|tail| tail.split_once('_'))
                    .is_some_and(|(pid, seq)| {
                        pid.parse::<u32>().is_ok() && seq.parse::<u64>().is_ok()
                    })
                {
                    let _ = fs::remove_dir_all(p);
                }
            } else if ft.is_file()
                && (parse_segment_name(name).is_some() || parse_segment_list_name(name).is_some())
            {
                // Only ever remove TruongClips-owned rolling segment files (`seg_g<gen>_<seq>.mkv`
                // and `segments_g<gen>.csv`), so a user-selected cache directory never loses
                // unrelated files.
                let _ = fs::remove_file(p);
            }
        }
    }
}

pub fn stop_child_blocking(mut child: CaptureChild) {
    graceful_stop_ffmpeg(&mut child);
}

#[derive(Clone, Copy, PartialEq)]
enum RemuxMode {
    Fixed,
    Save,
    Preview,
}

fn make_sibling_temp_mp4(dest_mp4: &Path) -> Result<tempfile::TempPath, String> {
    tempfile::Builder::new()
        .prefix(".truongclips-")
        .suffix(".tmp.mp4")
        .tempfile_in(dest_mp4.parent().ok_or("Missing clip folder")?)
        .map(|f| f.into_temp_path())
        .map_err(|e| e.to_string())
}

/// A file may appear during a remux, even after the name was reserved.
/// Keep the completed capture alongside that file and return its real name.
fn commit_temp_mp4(
    tmp: tempfile::TempPath,
    dest: &Path,
    mode: RemuxMode,
) -> Result<PathBuf, String> {
    match tmp.persist_noclobber(dest) {
        Ok(()) => Ok(dest.to_owned()),
        Err(e)
            if mode == RemuxMode::Save
                && (e.error.kind() == std::io::ErrorKind::AlreadyExists
                    || fs::symlink_metadata(dest).is_ok()) =>
        {
            let stem = dest.file_stem().unwrap_or_default().to_string_lossy();
            let other =
                dest.with_file_name(format!("{stem}_{}.mp4", uuid::Uuid::new_v4().simple()));
            e.path
                .persist_noclobber(&other)
                .map_err(|e| e.to_string())?;
            Ok(other)
        }
        Err(e) => Err(e.to_string()),
    }
}

pub fn remux_staged_segments_to_mp4(
    stage_dir: &Path,
    segments: &[PathBuf],
    dest_mp4: &Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<usize, String> {
    remux_staged_segments_to_mp4_with_codec(stage_dir, segments, dest_mp4, None, cancel)
}

pub fn remux_staged_segments_to_mp4_with_codec(
    stage_dir: &Path,
    segments: &[PathBuf],
    dest_mp4: &Path,
    active_codec: Option<VideoCodec>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<usize, String> {
    remux_staged_segments_internal(
        stage_dir,
        segments,
        dest_mp4,
        active_codec,
        RemuxMode::Fixed,
        None,
        None,
        2.0,
        cancel,
        None,
        &mut EditorInput::default(),
    )
    .map(|(count, _)| count)
}

/// Remuxes staged segments with an optional tail trim (`trim_tail_secs`) so voice-triggered clips
/// end right at the user's chosen cutoff (`phrase_ended_at + wake_word_post_secs`) instead of
/// including 1–3 seconds of segment-boundary rollover past the phrase.
#[allow(clippy::too_many_arguments)]
pub(crate) fn remux_staged_segments_to_mp4_with_tail_trim(
    stage_dir: &Path,
    segments: &[PathBuf],
    dest_mp4: &Path,
    active_codec: Option<VideoCodec>,
    trim_tail_secs: Option<f64>,
    window_secs: Option<u32>,
    fallback_segment_secs: f64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    percent: Option<Arc<AtomicU8>>,
    editor_input: &mut EditorInput,
) -> Result<(usize, PathBuf), String> {
    remux_staged_segments_internal(
        stage_dir,
        segments,
        dest_mp4,
        active_codec,
        RemuxMode::Save,
        trim_tail_secs,
        window_secs,
        fallback_segment_secs,
        cancel,
        percent,
        editor_input,
    )
}

/// Fast preview remux: copies only the video stream and the primary mixed audio track (`0:a:0?`)
/// with minimal demux probing so quick Live Preview loads in ~300-500 ms.
pub fn remux_preview_segments_to_mp4(
    stage_dir: &Path,
    segments: &[PathBuf],
    dest_mp4: &Path,
    active_codec: Option<VideoCodec>,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<usize, String> {
    remux_staged_segments_internal(
        stage_dir,
        segments,
        dest_mp4,
        active_codec,
        RemuxMode::Preview,
        None,
        None,
        2.0,
        cancel,
        None,
        &mut EditorInput::default(),
    )
    .map(|(count, _)| count)
}

fn compute_tail_trimmed_duration(
    total_secs: f64,
    trim_tail_secs: Option<f64>,
    max_trim_secs: f64,
) -> Option<f64> {
    let trim = trim_tail_secs?;
    if !trim.is_finite() || trim <= 0.08 || !total_secs.is_finite() || total_secs <= 2.5 {
        return None;
    }
    let clamped = trim
        .min(max_trim_secs.max(0.0))
        .min((total_secs - 2.0).max(0.0));
    if clamped <= 0.08 {
        return None;
    }
    Some(total_secs - clamped)
}

#[allow(clippy::too_many_arguments)]
fn remux_staged_segments_internal(
    stage_dir: &Path,
    segments: &[PathBuf],
    dest_mp4: &Path,
    active_codec: Option<VideoCodec>,
    mode: RemuxMode,
    trim_tail_secs: Option<f64>,
    window_secs: Option<u32>,
    fallback_segment_secs: f64,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    percent: Option<Arc<AtomicU8>>,
    editor_input: &mut EditorInput,
) -> Result<(usize, PathBuf), String> {
    let _stage_guard = StageDirGuard(stage_dir.to_path_buf());
    if segments.is_empty() {
        return Err("Nothing recorded yet. Try again in a few seconds.".into());
    }
    if let Some(parent) = dest_mp4.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let mut seg_durations = std::collections::HashMap::<String, f64>::new();
    if let Ok(raw) = fs::read_to_string(stage_dir.join("segment_durations.csv")) {
        for line in raw.lines() {
            if let Some((name, dur_str)) = line.split_once(',') {
                if let Ok(dur) = dur_str.trim().parse::<f64>() {
                    if dur.is_finite() && (0.2..=60.0).contains(&dur) {
                        seg_durations.insert(name.trim().to_string(), dur);
                    }
                }
            }
        }
    }

    // Discard whole segments first. The remaining sub-GOP prefix is kept as
    // decoder preroll in an MP4 edit list, never re-encoded or shown on playback.
    let seg_fb = fallback_segment_secs.clamp(1.0, 10.0);
    let duration = |p: &PathBuf| {
        p.file_name()
            .and_then(|n| n.to_str())
            .and_then(|name| seg_durations.get(name).copied())
            .unwrap_or(seg_fb)
    };
    let total: f64 = segments.iter().map(duration).sum();
    let end =
        compute_tail_trimmed_duration(total, trim_tail_secs, seg_fb * 2.5 + 1.5).unwrap_or(total);
    let length = window_secs.map_or(end, |secs| end.min(f64::from(secs)));
    let mut skip = end - length;
    let mut segments = segments;
    while segments.len() > 1 && skip >= duration(&segments[0]) {
        skip -= duration(&segments[0]);
        segments = &segments[1..];
    }
    let manifest_path = stage_dir.join("concat.txt");
    let mut content = String::new();
    for (idx, seg) in segments.iter().enumerate() {
        let raw = seg.to_string_lossy();
        if raw.contains('\n') || raw.contains('\r') || raw.contains('\0') {
            return Err("The clips folder name has characters that can't be used.".into());
        }
        let escaped = raw.replace('\\', "/").replace('\'', "'\\''");
        content.push_str(&format!("file '{escaped}'\n"));
        // Specify exact FFmpeg segment split duration on every segment before the last so the
        // concat demuxer aligns audio packets seamlessly across boundaries (0 ms gap instead of
        // Matroska's 25–58 ms overhanging AAC tail inflation).
        if idx + 1 < segments.len() || skip > 0.001 {
            content.push_str(&format!("duration {:.6}\n", duration(seg)));
        }
    }
    fs::write(&manifest_path, content).map_err(|e| e.to_string())?;

    let tmp_mp4 = make_sibling_temp_mp4(dest_mp4)?;

    // Serialize saves at background priority, but never throttle the demuxer by media
    // timestamps. With many short MKVs and five audio tracks that can stall for tens of
    // seconds even when a single-file stream copy with the same readrate looks fast.
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-probesize".into(),
        "32768".into(),
        "-analyzeduration".into(),
        "0".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        manifest_path.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v?".into(),
        "-map".into(),
        if mode == RemuxMode::Preview {
            "0:a:0?".into()
        } else {
            "0:a?".into()
        },
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
    ];
    match active_codec {
        Some(VideoCodec::Hevc) => {
            args.push("-tag:v".into());
            args.push("hvc1".into());
        }
        Some(_) => {
            // Known H.264/AV1 ring segments need no `hvc1` tag; skip spawning `ffprobe`.
        }
        None => {
            args.extend(truongclips_media::hevc_mp4_tag_args(&segments[0], cancel));
        }
    }
    // Single-pass MP4 write (no `+faststart` second-pass full-file copy) cuts local Save Replay
    // disk I/O in half; local range-based players seek trailing `moov` atoms instantly, and share
    // exports apply `+faststart` when encoding for upload.
    if skip > 0.001 {
        let input = args.iter().position(|a| a == "-i").unwrap();
        args.splice(input..input, ["-ss".to_string(), format!("{skip:.6}")]);
        let mode = args.iter().position(|a| a == "make_zero").unwrap();
        args[mode] = "disabled".into();
        args.extend(["-use_editlist".into(), "1".into()]);
    }
    if length < total {
        args.extend(["-t".into(), format!("{length:.6}")]);
    }
    args.push(tmp_mp4.to_string_lossy().into_owned());

    let timeout = Duration::from_secs(30 * 60);
    // Short saves don't need a progress pipe. Longer saves publish only a
    // byte of measured progress and keep the same overall timeout.
    editor_input
        .run(&args, cancel, |output| {
            if let Some(percent) = percent.as_ref().filter(|_| length >= 120.0) {
                let percent = Arc::clone(percent);
                let progress = Arc::new(move |ms: u64| {
                    percent.store(
                        ((ms as f64 / (10.0 * length)) as u8).min(99),
                        Ordering::Relaxed,
                    );
                });
                truongclips_media::ffmpeg::run_replay_with_progress(
                    output, timeout, cancel, progress,
                )
            } else {
                truongclips_media::ffmpeg::run_ffmpeg_background(output, timeout, cancel)
            }
        })
        .map_err(|e| e.to_string())?;
    let output = commit_temp_mp4(tmp_mp4, dest_mp4, mode)?;
    Ok((segments.len(), output))
}

fn remux_session(
    temp_mkv: &Path,
    tmp_mp4: &Path,
    cancel: Option<&AtomicBool>,
    editor_input: &mut EditorInput,
) -> Result<(), String> {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-i".into(),
        temp_mkv.to_string_lossy().into_owned(),
        "-map".into(),
        "0:v?".into(),
        "-map".into(),
        "0:a?".into(),
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
    ];
    args.extend(truongclips_media::hevc_mp4_tag_args(temp_mkv, cancel));
    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        tmp_mp4.to_string_lossy().into_owned(),
    ]);
    editor_input
        .run(&args, cancel, |output| {
            truongclips_media::ffmpeg::run_ffmpeg_background(
                output,
                Duration::from_secs(30 * 60),
                cancel,
            )
        })
        .map_err(|e| e.to_string())?;

    Ok(())
}

/// Recover a previous daemon's session without ever replacing a destination
/// or deleting the only copy of a damaged recording.
pub(crate) fn recover_interrupted_session(
    source: &Path,
    dest: &Path,
    cancel: &AtomicBool,
    journal: Option<&truongclips_core::Database>,
) -> Result<truongclips_media::ProbedClipInfo, String> {
    if fs::symlink_metadata(dest).is_ok() {
        return Err("Destination in use".into());
    }
    let before = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !before.is_file() || before.len() <= 1024 {
        return Err("Incomplete recording".into());
    }
    let probe = truongclips_media::probe_clip_cancellable(source, Some(cancel))
        .map_err(|e| e.to_string())?;
    let names = [
        "All Audio",
        "Game Audio",
        "Voice Chat",
        "System Audio",
        "Microphone",
    ];
    if !probe.tracks.iter().map(|t| t.label.as_str()).eq(names) {
        return Err("Unrecognized session tracks".into());
    }
    let tmp = tempfile::Builder::new()
        .prefix(".truongclips-recovery-")
        .suffix(".mp4")
        .tempfile_in(dest.parent().ok_or("Missing session folder")?)
        .map_err(|e| e.to_string())?
        .into_temp_path();
    remux_session(source, &tmp, Some(cancel), &mut EditorInput::default())?;
    let out =
        truongclips_media::probe_clip_cancellable(&tmp, Some(cancel)).map_err(|e| e.to_string())?;
    let after = fs::symlink_metadata(source).map_err(|e| e.to_string())?;
    if !after.is_file()
        || before.len() != after.len()
        || before.modified().ok() != after.modified().ok()
        || out.width <= 0
        || out.duration_ms <= 0
        || out.duration_ms + 250 < probe.duration_ms
        || out.tracks.len() != probe.tracks.len()
        || out.codec != probe.codec
        || out.is_hdr != probe.is_hdr
        || cancel.load(Ordering::Acquire)
    {
        return Err("Recording changed or recovery could not be verified".into());
    }
    // Publish without clobbering another save. The source remains as a backup.
    if let Some(db) = journal {
        db.record_publication(source, &tmp)
            .map_err(|e| e.to_string())?;
    }
    tmp.persist_noclobber(dest).map_err(|e| e.to_string())?;
    Ok(out)
}

fn salvage_session_mkv(
    temp_mkv: PathBuf,
    dest_mp4: PathBuf,
    game_name: String,
    cancel: Option<&std::sync::atomic::AtomicBool>,
    editor_input: &mut EditorInput,
) -> Result<Option<(PathBuf, String)>, String> {
    if temp_mkv.is_file() && fs::metadata(&temp_mkv).is_ok_and(|m| m.len() > 1024) {
        if let Some(parent) = dest_mp4.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp_mp4 = make_sibling_temp_mp4(&dest_mp4)?;
        remux_session(&temp_mkv, &tmp_mp4, cancel, editor_input)?;
        let dest_mp4 = commit_temp_mp4(tmp_mp4, &dest_mp4, RemuxMode::Save)?;
        let _ = fs::remove_file(&temp_mkv);
        return Ok(Some((dest_mp4, game_name)));
    }
    let _ = fs::remove_file(&temp_mkv);
    Ok(None)
}

pub fn finalize_session_recording(
    session: (CaptureChild, PathBuf, PathBuf, String),
    cancel: Option<&AtomicBool>,
) -> Result<Option<(PathBuf, String)>, String> {
    finalize_session_with_preview(session, cancel, &mut EditorInput::default())
}

pub(crate) fn finalize_session_with_preview(
    (mut child, temp_mkv, dest_mp4, game_name): (CaptureChild, PathBuf, PathBuf, String),
    cancel: Option<&AtomicBool>,
    editor_input: &mut EditorInput,
) -> Result<Option<(PathBuf, String)>, String> {
    graceful_stop_ffmpeg(&mut child);
    salvage_session_mkv(temp_mkv, dest_mp4, game_name, cancel, editor_input)
}

fn graceful_stop_ffmpeg(worker: &mut CaptureChild) {
    if worker.stop_native() {
        return;
    }
    let child = &mut worker.mux;
    if child.stdin.is_none() {
        // A relay takes media on stdin, not commands. A deliberate replay
        // pause must disconnect it immediately, even during a long recording.
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    if let Some(ref mut stdin) = child.stdin {
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn capture_disabled_by_env() -> bool {
    cfg!(test)
        || std::env::var("TRUONGCLIPS_DISABLE_CAPTURE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

fn pick_preferred_codec(config: &AppConfig, gpu: &GpuCapabilities) -> VideoCodec {
    for &pref in &config.recording.codec_preference {
        if gpu.supported_codecs.contains(&pref) {
            return pref;
        }
    }
    VideoCodec::H264
}

#[cfg(target_os = "windows")]
fn gdigrab_input_spec(target: &CaptureTarget) -> String {
    match target {
        CaptureTarget::Window { title, .. } if !title.trim().is_empty() => {
            format!("title={}", title.trim())
        }
        _ => "desktop".to_string(),
    }
}

pub(crate) fn display_missing(target: &CaptureTarget, monitors: &[MonitorInfo]) -> bool {
    matches!(target, CaptureTarget::Monitor {id, ..} if !monitors.iter().any(|m| m.id == *id))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct DisplayPlacement {
    id: String,
    index: usize,
    rectangle: (i32, i32, u32, u32),
}

impl DisplayPlacement {
    fn find(id: &str, monitors: &[MonitorInfo]) -> Option<Self> {
        let (index, m) = monitors.iter().enumerate().find(|(_, m)| m.id == id)?;
        Some(Self {
            id: id.to_owned(),
            index,
            rectangle: (m.offset_x, m.offset_y, m.width, m.height),
        })
    }

    fn same_rectangle(&self, other: Option<&Self>) -> bool {
        other.is_some_and(|new| self.id == new.id && self.rectangle == new.rectangle)
    }
}

fn pinned_layout(target: &CaptureTarget, monitors: &[MonitorInfo]) -> Option<DisplayPlacement> {
    if let CaptureTarget::Monitor { id, .. } = target {
        DisplayPlacement::find(id, monitors)
    } else {
        None
    }
}

// Display indices may be reassigned before the next watcher tick.
// Refresh rate and the names of other screens do not affect the input.
fn layout_is_current(pinned: Option<&DisplayPlacement>) -> bool {
    pinned.is_none_or(|expected| {
        crate::ipc_server::platform_detector()
            .list_monitors()
            .is_ok_and(|now| DisplayPlacement::find(&expected.id, &now).as_ref() == Some(expected))
    })
}

#[cfg(any(windows, target_os = "macos", test))]
fn resolve_monitor<'a>(
    monitors: &'a [MonitorInfo],
    target: &CaptureTarget,
) -> Option<(usize, &'a MonitorInfo)> {
    if let CaptureTarget::Monitor { id, .. } = target {
        return monitors.iter().enumerate().find(|(_, m)| m.id == *id);
    }
    monitors
        .iter()
        .enumerate()
        .find(|(_, m)| m.is_primary)
        .or_else(|| monitors.first().map(|m| (0, m)))
}

// AVFoundation names screen inputs separately. Numeric device indices
// include cameras and can change when USB devices come and go.
#[cfg(any(target_os = "macos", test))]
fn avfoundation_screen(target: &CaptureTarget, monitors: &[MonitorInfo]) -> Option<String> {
    if display_missing(target, monitors) {
        return None;
    }
    let index = resolve_monitor(monitors, target).map_or(0, |(index, _)| index);
    Some(format!("Capture screen {index}"))
}

fn is_hardware_encoder_backend(backend: EncoderBackend) -> bool {
    matches!(
        backend,
        EncoderBackend::Nvenc
            | EncoderBackend::Amf
            | EncoderBackend::Qsv
            | EncoderBackend::VideoToolbox
    )
}

fn capture_pixel_format(backend: EncoderBackend) -> &'static str {
    match backend {
        EncoderBackend::Nvenc | EncoderBackend::Amf | EncoderBackend::Qsv => "nv12",
        EncoderBackend::VideoToolbox | EncoderBackend::SvtAv1 | EncoderBackend::X264 => "yuv420p",
    }
}

fn base_args() -> Vec<String> {
    vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()]
}

#[cfg(all(windows, target_arch = "x86_64"))]
fn native_profile(input: NativeInput) -> Option<CaptureProfile> {
    input.check().ok()?;
    let s = input.settings;
    let fps = s.fps;
    let mut args = base_args();
    args.extend(
        [
            "-nostdin",
            "-probesize",
            "32768",
            "-analyzeduration",
            "1",
            "-framerate",
            &fps.to_string(),
            // Annex B has no packet PTS. Prime FFmpeg's input scheduler so
            // -shortest can interleave audio while recording is in progress.
            // setts below replaces pipe arrival times with exact CFR ticks.
            "-use_wallclock_as_timestamps",
            "1",
            "-f",
            "h264",
            "-i",
            "pipe:0",
        ]
        .map(str::to_owned),
    );
    Some(CaptureProfile {
        color: CaptureColor::HdrToSdr,
        label: format!(
            "Windows DXGI HDR->SDR D3D11 (monitor {}) + h264_nvenc",
            s.output
        ),
        input_args: args,
        video_inputs: 1,
        video_map: "4:v:0".into(),
        // The worker supplies exactly one packet per tick, without B-frames.
        // Express ticks in the demuxer's time base before segment splitting.
        video_args: vec![
            "-c:v".into(),
            "copy".into(),
            "-bsf:v".into(),
            format!("setts=ts=N/({fps}*TB):duration=1/({fps}*TB)"),
            "-shortest".into(),
            // Preserve negative AAC priming timestamps. Shifting them to zero
            // also adds the codec delay to the first segment's CSV duration.
            "-avoid_negative_ts".into(),
            "disabled".into(),
        ],
        native: Some(input),
        anchor: AudioAnchor::FfmpegStart,
        backend: EncoderBackend::Nvenc,
        codec: VideoCodec::H264,
    })
}

/// Frame pacing, the encoder and its quality options, and a 1-second GOP (which divides every
/// segment length so segments split on schedule).
fn video_encode_args(
    vf: Option<String>,
    fps: u32,
    encoder: &str,
    quality: Vec<String>,
) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(vf) = vf {
        args.extend(["-vf".into(), vf]);
    }
    args.extend([
        "-fps_mode".into(),
        "cfr".into(),
        "-r".into(),
        fps.to_string(),
        "-c:v".into(),
        encoder.into(),
    ]);
    args.extend(quality);
    if encoder.ends_with("_nvenc") {
        // Keep live capture single-pass with no lookahead queue. Exports use their own settings.
        args.extend([
            "-preset".into(),
            "p3".into(),
            "-tune".into(),
            "ll".into(),
            "-multipass".into(),
            "disabled".into(),
            "-rc-lookahead".into(),
            "0".into(),
        ]);
    }
    args.extend(["-g".into(), fps.to_string(), "-bf".into(), "0".into()]);
    args
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn x264_quality(cqp: u8) -> Vec<String> {
    vec![
        "-preset".into(),
        "ultrafast".into(),
        "-crf".into(),
        cqp.to_string(),
    ]
}

fn segment_output_args(segment_secs: u32, list_name: &str, list_size: u32) -> Vec<String> {
    vec![
        "-f".into(),
        "segment".into(),
        "-segment_time".into(),
        segment_secs.to_string(),
        "-reset_timestamps".into(),
        "1".into(),
        "-segment_format".into(),
        "matroska".into(),
        "-segment_list".into(),
        list_name.into(),
        "-segment_list_type".into(),
        "csv".into(),
        "-segment_list_size".into(),
        list_size.to_string(),
    ]
}

/// Video inputs/encoding plus the four daemon audio feeds (`Game`, `Voice Chat`, `System`,
/// `Microphone`), ready for an output to be appended. Every recording gets the same five audio
/// tracks (All Audio mix + 4 isolated source tracks) so segments from any capture run stitch.
fn assemble_capture_args(
    profile: &CaptureProfile,
    audio_inputs: Vec<String>,
    audio_kbps: u32,
) -> Vec<String> {
    let mut args = profile.input_args.clone();
    args.extend([
        "-nostats".into(),
        "-stats_period".into(),
        "1".into(),
        "-progress".into(),
        "pipe:2".into(),
    ]);
    if profile.native.is_none() && profile.anchor == AudioAnchor::FfmpegStart {
        // Signal PTS zero immediately after the D3D source, before HDR conversion
        // and encoder queues. Only the first frame emits a record. This does not
        // read back any pixels or change the capture profile signature.
        const FIRST_FRAME: &str = concat!(
            "metadata=mode=add:key=tc:value=start:enable='eq(n,0)',",
            r"metadata=mode=print:key=tc:file='pipe\:1':direct=1:enable='eq(n,0)',",
        );
        if profile.separate_d3d_input() {
            if let Some(index) = args.iter().position(|arg| arg == "-i") {
                let source = &mut args[index + 1];
                source.push(',');
                source.push_str(FIRST_FRAME.trim_end_matches(','));
            }
        } else if let Some(index) = args.iter().position(|arg| arg == "-filter_complex") {
            let graph = &mut args[index + 1];
            if let Some(pos) = graph.find(',') {
                graph.insert_str(pos + 1, FIRST_FRAME);
            }
        }
    }
    let game = if profile.separate_d3d_input() || profile.native.is_some() {
        // Open audio first. The independent video source is stream 4.
        let video_start = if profile.native.is_some() {
            "-probesize"
        } else {
            "-f"
        };
        let index = args
            .iter()
            .position(|a| a == video_start)
            .expect("video input");
        args.splice(index..index, audio_inputs);
        0
    } else {
        args.extend(audio_inputs);
        profile.video_inputs
    };
    let voice = game + 1;
    let system = game + 2;
    let mic = game + 3;
    args.extend([
        // Track 1 mixes all four isolated source streams so standard players (browsers, Discord,
        // Windows Media Player) hear everything cleanly without double-counting. Tracks 2–5 keep
        // Game, Voice Chat, System, and Microphone apart for mixing and per-track captioning.
        "-filter_complex".into(),
        format!(
            "[{game}:a][{voice}:a][{system}:a][{mic}:a]amix=inputs=4:duration=longest:dropout_transition=0:normalize=0[mixa]"
        ),
        "-map".into(),
        profile.video_map.clone(),
        "-map".into(),
        "[mixa]".into(),
        "-map".into(),
        format!("{game}:a"),
        "-map".into(),
        format!("{voice}:a"),
        "-map".into(),
        format!("{system}:a"),
        "-map".into(),
        format!("{mic}:a"),
    ]);
    args.extend(profile.video_args.iter().cloned());
    args.extend([
        "-c:a".into(),
        "aac".into(),
        "-b:a".into(),
        format!("{}k", audio_kbps.clamp(64, 320)),
        // `title` names the tracks in MKV, `handler_name` survives the copy to MP4.
        "-metadata:s:a:0".into(),
        "title=All Audio".into(),
        "-metadata:s:a:0".into(),
        "handler_name=All Audio".into(),
        "-metadata:s:a:1".into(),
        "title=Game Audio".into(),
        "-metadata:s:a:1".into(),
        "handler_name=Game Audio".into(),
        "-metadata:s:a:2".into(),
        "title=Voice Chat".into(),
        "-metadata:s:a:2".into(),
        "handler_name=Voice Chat".into(),
        "-metadata:s:a:3".into(),
        "title=System Audio".into(),
        "-metadata:s:a:3".into(),
        "handler_name=System Audio".into(),
        "-metadata:s:a:4".into(),
        "title=Microphone".into(),
        "-metadata:s:a:4".into(),
        "handler_name=Microphone".into(),
    ]);
    args
}

/// Largest even size with the monitor's aspect ratio that fits in `max_w x max_h`, or `None`
/// when the monitor already fits.
#[cfg(any(target_os = "windows", test))]
fn fit_within(src_w: u32, src_h: u32, max_w: u32, max_h: u32) -> Option<(u32, u32)> {
    if src_w == 0 || src_h == 0 || (src_w <= max_w && src_h <= max_h) {
        return None;
    }
    let scale = (f64::from(max_w) / f64::from(src_w)).min(f64::from(max_h) / f64::from(src_h));
    let w = ((f64::from(src_w) * scale) as u32 & !1).max(2);
    let h = ((f64::from(src_h) * scale) as u32 & !1).max(2);
    Some((w, h))
}

/// Largest frame recorded when the user keeps the screen's own size: H.264 hardware encoders
/// top out around 4096 pixels wide, and bigger frames mostly cost encoder time.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
const NATIVE_MAX_W: u32 = 3840;
#[cfg(any(target_os = "windows", target_os = "macos", test))]
const NATIVE_MAX_H: u32 = 2160;
#[cfg(target_os = "windows")]
const CPU_CONVERT_MAX_W: u32 = 2560;
#[cfg(target_os = "windows")]
const CPU_CONVERT_MAX_H: u32 = 1440;
/// The CPU (x264) fallback cannot keep up above 1080p60, so it is always kept at or below it.
#[cfg(any(target_os = "windows", target_os = "macos"))]
const CPU_MAX_W: u32 = 1920;
#[cfg(any(target_os = "windows", target_os = "macos"))]
const CPU_MAX_H: u32 = 1080;

/// The box a recording must fit inside: the user's chosen size, or the screen's own size up to 4K.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn recording_box(config: &AppConfig) -> (u32, u32) {
    if config.recording.gpu_downscale {
        (
            config.recording.width.max(640) & !1,
            config.recording.height.max(360) & !1,
        )
    } else {
        (NATIVE_MAX_W, NATIVE_MAX_H)
    }
}

/// Rotates a landscape bounding box `(max_w, max_h)` into portrait `(max_h, max_w)` whenever the
/// captured monitor is vertical (`height > width`), so a 1440x2560 or 1080x1920 vertical monitor
/// records at true full portrait resolution instead of being crushed to a 16:9 landscape height cap.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn orient_box_for_monitor(max_w: u32, max_h: u32, mon: Option<&MonitorInfo>) -> (u32, u32) {
    if mon.is_some_and(|m| m.height > m.width) && max_w > max_h {
        (max_h, max_w)
    } else {
        (max_w, max_h)
    }
}

/// FFmpeg filter that restores an unrotated DXGI `ddagrab` scanout buffer back to upright desktop
/// orientation for a display rotated `rotation_deg` degrees clockwise in Windows Display Settings.
#[cfg(any(target_os = "windows", test))]
fn dxgi_unrotate_filter(rotation_deg: u32) -> Option<&'static str> {
    match rotation_deg {
        90 => Some("transpose=2"),
        180 => Some("hflip,vflip"),
        270 => Some("transpose=1"),
        _ => None,
    }
}

/// CPU scale filter that only ever shrinks the picture to fit `max_w`x`max_h`, keeps its shape
/// (no black bars) and keeps both sides even for the encoder.
#[cfg(any(target_os = "windows", target_os = "macos", test))]
fn shrink_to_fit_vf(max_w: u32, max_h: u32, pix_fmt: &str) -> String {
    format!(
        "scale=w='min({max_w},iw)':h='min({max_h},ih)':force_original_aspect_ratio=decrease:force_divisible_by=2,format={pix_fmt}"
    )
}

/// DXGI paces capture independently of WGC's frame delivery, which can stall under
/// fullscreen load. WGC still takes precedence when the desktop needs rotation.
#[cfg(any(target_os = "windows", test))]
fn hdr_sources(
    monitor: u32,
    output: u32,
    fps: u32,
    scaled: Option<(u32, u32)>,
    rotation: Option<&str>,
) -> [(&'static str, String); 2] {
    // Scale in WGC before downloading FP16 pixels. At native resolution each 1440p
    // frame is 28 MiB. DXGI scales in the tone mapper instead.
    let resize = scaled
        .map(|(w, h)| format!(":width={w}:height={h}:resize_mode=scale"))
        .unwrap_or_default();
    let wgc = format!(
        "gfxcapture=monitor_idx={monitor}:max_framerate={fps}:capture_cursor=1:display_border=0:output_fmt=16bit{resize},hwdownload,format=rgbaf16le"
    );
    // FFmpeg's FP16 DXGI pointer shader draws a black rectangle. Games draw their own reticle.
    let mut dxgi = format!(
        "ddagrab=output_idx={output}:framerate={fps}:draw_mouse=0:output_fmt=16bit,hwdownload,format=rgbaf16le"
    );
    if let Some(filter) = rotation {
        dxgi.push(',');
        dxgi.push_str(filter);
        [("WGC", wgc), ("DXGI", dxgi)]
    } else {
        [("DXGI", dxgi), ("WGC", wgc)]
    }
}

/// Keep tone-mapped NV12 on the GPU. The FP16 transfer before libplacebo
/// remains necessary with the bundled FFmpeg. Separate Vulkan planes let
/// CUDA import both NV12 planes without downloading them to the host.
/// Only the default adapter can be selected reliably inside a lavfi input.
#[cfg(any(target_os = "windows", test))]
fn nvenc_tonemap_input(graph: &str) -> Option<Vec<String>> {
    let (source, conversion) = graph.split_once(',')?;
    if !source.starts_with("ddagrab=")
        || !conversion.starts_with("hwdownload,format=rgbaf16le,libplacebo=")
    {
        return None;
    }
    let conversion = conversion.strip_suffix("[v]")?;
    let mut args = base_args();
    args.extend([
        "-init_hw_device".into(),
        "vulkan=tc:NVIDIA,disable_multiplane=1".into(),
        "-filter_hw_device".into(),
        "tc".into(),
        "-f".into(),
        "lavfi".into(),
        "-thread_queue_size".into(),
        "2".into(),
        "-i".into(),
        source.into(),
        "-filter_complex".into(),
        format!("[4:v]{conversion},format=vulkan,hwupload=derive_device=cuda,format=cuda[v]"),
    ]);
    Some(args)
}

/// Direct NVENC consumes the D3D11 texture. Avoid both the full-frame FP16
/// download / Vulkan upload and the optional D3D11 video processor (unsupported
/// for some desktop textures). On an HDR display the 8-bit texture has already
/// clipped highlights, so never take this shortcut when conversion is requested.
#[cfg(any(target_os = "windows", test))]
fn prefer_direct_nvenc(config: &AppConfig, hdr_display: bool) -> bool {
    !hdr_display || (!config.recording.hdr_enabled && !config.recording.hdr_auto_tonemap)
}

#[cfg(any(target_os = "windows", test))]
fn direct_nvenc_sources(
    dxgi: &str,
    wgc: &str,
    scaled: Option<(u32, u32)>,
    rotated: bool,
) -> Vec<(&'static str, String)> {
    let mut sources = Vec::with_capacity(2);
    if !rotated && scaled.is_none() {
        sources.push(("DXGI", dxgi.to_string()));
    }
    // WGC handles rotation itself and can resize inside its D3D11 capture pass.
    let resize = scaled
        .map(|(w, h)| format!(":width={w}:height={h}:resize_mode=scale"))
        .unwrap_or_default();
    sources.push(("WGC", format!("{wgc}{resize}")));
    sources
}

fn build_capture_profiles(
    config: &AppConfig,
    gpu: &GpuCapabilities,
    monitors: &[MonitorInfo],
    preprobed: &PreprobedCaptureDevices,
) -> Vec<CaptureProfile> {
    #[cfg(not(windows))]
    let _ = preprobed;
    let fps = config.recording.fps.clamp(15, 240);
    let cqp = config.recording.cqp.clamp(14, 38);
    let codec = pick_preferred_codec(config, gpu);
    let mut profiles = Vec::new();
    if display_missing(&config.recording.capture_target, monitors) {
        return profiles;
    }

    if std::env::var("TRUONGCLIPS_SYNTHETIC_CAPTURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        let mut input_args = base_args();
        input_args.extend([
            "-re".into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            format!("testsrc2=size=1920x1080:rate={fps}"),
        ]);
        let hw_backend = gpu
            .available_backends
            .iter()
            .copied()
            .find(|b| is_hardware_encoder_backend(*b));
        if let Some(backend) = hw_backend {
            let enc = ffmpeg_video_encoder_name(backend, codec);
            profiles.push(CaptureProfile {
                color: CaptureColor::Sdr,
                label: format!("Synthetic 1080p + {enc}"),
                input_args: input_args.clone(),
                video_inputs: 1,
                video_map: "0:v".into(),
                video_args: video_encode_args(
                    Some(format!("format={}", capture_pixel_format(backend))),
                    fps,
                    enc,
                    encoder_quality_args(backend, codec, cqp, true),
                ),
                native: None,
                anchor: AudioAnchor::InputOpen,
                backend,
                codec,
            });
        }
        profiles.push(CaptureProfile {
            color: CaptureColor::Sdr,
            label: "Synthetic 1080p + CPU x264".into(),
            input_args,
            video_inputs: 1,
            video_map: "0:v".into(),
            video_args: video_encode_args(
                Some("format=yuv420p".into()),
                fps,
                "libx264",
                vec![
                    "-preset".into(),
                    "ultrafast".into(),
                    "-crf".into(),
                    cqp.to_string(),
                ],
            ),
            native: None,
            anchor: AudioAnchor::InputOpen,
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
        });
        return profiles;
    }

    #[cfg(target_os = "windows")]
    {
        let hw_backend = gpu
            .available_backends
            .iter()
            .copied()
            .find(|b| is_hardware_encoder_backend(*b));
        let is_window_target = matches!(
            config.recording.capture_target,
            CaptureTarget::Window { .. }
        );
        let selected_mon = resolve_monitor(monitors, &config.recording.capture_target);
        let selected_mon_info = selected_mon.map(|(_, m)| m);
        let hdr_info = selected_mon_info
            .filter(|_| !is_window_target)
            .map(|m| {
                preprobed
                    .display
                    .as_ref()
                    .filter(|(id, _)| *id == m.id)
                    .map(|(_, info)| *info)
                    .unwrap_or_else(|| truongclips_platform_win::windows_display_hdr_info(&m.id))
            })
            .unwrap_or_default();
        let protect_color = !is_window_target
            && (config.recording.hdr_enabled || config.recording.hdr_auto_tonemap);
        // An unsuccessful query during a mode switch is not evidence of SDR.
        // Never reinterpret a pinned display's list index as an adapter output.
        if (protect_color && !hdr_info.color_known)
            || (matches!(
                config.recording.capture_target,
                CaptureTarget::Monitor { .. }
            ) && hdr_info.dxgi.is_none())
        {
            return profiles;
        }
        let convert = protect_color && hdr_info.is_hdr;
        let (raw_target_w, raw_target_h) = recording_box(config);
        let (target_w, target_h) =
            orient_box_for_monitor(raw_target_w, raw_target_h, selected_mon_info);
        let (cpu_conv_w, cpu_conv_h) =
            orient_box_for_monitor(CPU_CONVERT_MAX_W, CPU_CONVERT_MAX_H, selected_mon_info);
        let (cpu_max_w, cpu_max_h) =
            orient_box_for_monitor(CPU_MAX_W, CPU_MAX_H, selected_mon_info);
        // Paths that convert colour on the CPU stop at 1440p (or 1440x2560 on portrait screens),
        // so a 4K screen on those fallbacks doesn't eat a whole CPU core just reshuffling pixels.
        let cpu_scale_vf = |pix_fmt: &str| {
            shrink_to_fit_vf(target_w.min(cpu_conv_w), target_h.min(cpu_conv_h), pix_fmt)
        };
        let x264_scale_vf =
            shrink_to_fit_vf(target_w.min(cpu_max_w), target_h.min(cpu_max_h), "yuv420p");
        let mut gdi_input_args = base_args();
        gdi_input_args.extend([
            "-f".into(),
            "gdigrab".into(),
            "-framerate".into(),
            fps.to_string(),
            "-draw_mouse".into(),
            "1".into(),
        ]);
        if !is_window_target {
            if let Some((_, m)) = selected_mon {
                gdi_input_args.extend([
                    "-offset_x".into(),
                    m.offset_x.to_string(),
                    "-offset_y".into(),
                    m.offset_y.to_string(),
                    "-video_size".into(),
                    format!("{}x{}", m.width.max(640), m.height.max(360)),
                ]);
            }
        }
        gdi_input_args.extend([
            "-i".into(),
            gdigrab_input_spec(&config.recording.capture_target),
        ]);

        if let Some(backend) = hw_backend.or_else(|| convert.then_some(EncoderBackend::X264)) {
            let software = backend == EncoderBackend::X264;
            let codec = if software { VideoCodec::H264 } else { codec };
            let enc = ffmpeg_video_encoder_name(backend, codec);
            let hw_pix_fmt = capture_pixel_format(backend);

            if !is_window_target {
                let (adapter_idx, output_idx) = hdr_info
                    .dxgi
                    .unwrap_or_else(|| (0, selected_mon.map_or(0, |(idx, _)| idx as u32)));
                let rotation_deg = hdr_info.rotation_deg;
                let unrotate_vf = dxgi_unrotate_filter(rotation_deg);
                let mut dda_args = base_args();
                if adapter_idx > 0 {
                    dda_args.extend([
                        "-init_hw_device".into(),
                        format!("d3d11va=dda:{adapter_idx}"),
                        "-filter_hw_device".into(),
                        "dda".into(),
                    ]);
                }
                let grab = format!("ddagrab=output_idx={output_idx}:framerate={fps}:draw_mouse=1");
                // Windows Graphics Capture (`gfxcapture`) composites the real native cursor AND
                // delivers already-rotated logical portrait/landscape frames from DWM cleanly.
                let wgc_mon_idx = selected_mon.map_or(0, |(idx, _)| idx as u32);
                let grab_wgc_sdr = format!(
                    "gfxcapture=monitor_idx={wgc_mon_idx}:max_framerate={fps}:capture_cursor=1:display_border=0"
                );
                let scaled_dims = selected_mon
                    .and_then(|(_, m)| fit_within(m.width, m.height, target_w, target_h));
                if adapter_idx == 0
                    && backend == EncoderBackend::Nvenc
                    && prefer_direct_nvenc(config, hdr_info.is_hdr)
                {
                    for (kind, source) in direct_nvenc_sources(
                        &grab,
                        &grab_wgc_sdr,
                        scaled_dims,
                        unrotate_vf.is_some(),
                    ) {
                        // NVENC converts RGB to YUV420 internally. Tag each frame before
                        // encoding, since output flags alone can leave the RGB metadata
                        // in the MKV. setparams never copies or converts the texture.
                        let filter = format!(
                            "{source},setparams=range=limited:colorspace=bt709:color_trc=bt709:color_primaries=bt709[v]"
                        );
                        let mut input_args = dda_args.clone();
                        input_args.extend(["-filter_complex".into(), filter]);
                        let video_args = video_encode_args(
                            None,
                            fps,
                            enc,
                            encoder_quality_args(backend, codec, cqp, true),
                        );
                        profiles.push(CaptureProfile {
                            color: CaptureColor::Sdr,
                            label: format!("Windows {kind} direct (monitor {output_idx}) + {enc}"),
                            input_args,
                            video_inputs: 0,
                            video_map: "[v]".into(),
                            video_args,
                            native: None,
                            anchor: AudioAnchor::FfmpegStart,
                            backend,
                            codec,
                        });
                    }
                }
                let hdr_scaled_dims = selected_mon.and_then(|(_, m)| {
                    fit_within(
                        m.width,
                        m.height,
                        target_w.min(if software { cpu_max_w } else { cpu_conv_w }),
                        target_h.min(if software { cpu_max_h } else { cpu_conv_h }),
                    )
                });
                let placebo_size = hdr_scaled_dims
                    .map(|(w, h)| format!("w={w}:h={h}:"))
                    .unwrap_or_default();

                // FP16 preserves scRGB highlights that can clip with direct 8-bit capture.
                // Use the same conversion in and out of games to avoid restarting the ring.
                // Leave CFR to the encoder output. libplacebo's fps option would render
                // every missing frame through the GPU again when capture falls behind.
                if hdr_info.is_hdr {
                    let sources =
                        hdr_sources(wgc_mon_idx, output_idx, fps, hdr_scaled_dims, unrotate_vf);
                    if config.recording.hdr_enabled && !software {
                        let hdr_codec = if gpu.supported_codecs.contains(&VideoCodec::Hevc) {
                            VideoCodec::Hevc
                        } else if gpu.supported_codecs.contains(&VideoCodec::Av1) {
                            VideoCodec::Av1
                        } else {
                            codec
                        };
                        let hdr_enc = ffmpeg_video_encoder_name(backend, hdr_codec);
                        for (kind, grab_src) in &sources {
                            let filter = format!(
                                "{grab_src},libplacebo={placebo_size}format=p010le:colorspace=bt2020nc:\
                                 color_primaries=bt2020:color_trc=smpte2084:range=tv:\
                                 dithering=none:downscaler=bilinear:upscaler=bilinear:deband=false[v]"
                            );
                            let mut input_args = dda_args.clone();
                            input_args.extend(["-filter_complex".into(), filter]);
                            let mut video_args = video_encode_args(
                                None,
                                fps,
                                hdr_enc,
                                encoder_quality_args(backend, hdr_codec, cqp, true),
                            );
                            video_args.extend([
                                "-color_primaries".into(),
                                "bt2020".into(),
                                "-color_trc".into(),
                                "smpte2084".into(),
                                "-colorspace".into(),
                                "bt2020nc".into(),
                                "-color_range".into(),
                                "tv".into(),
                            ]);
                            profiles.push(CaptureProfile {
                                color: CaptureColor::Hdr,
                                label: format!(
                                    "Windows {kind} HDR10 (monitor {output_idx}) + {hdr_enc}"
                                ),
                                input_args,
                                video_inputs: 0,
                                video_map: "[v]".into(),
                                video_args,
                                native: None,
                                anchor: AudioAnchor::FfmpegStart,
                                backend,
                                codec: hdr_codec,
                            });
                        }
                    }

                    if config.recording.hdr_auto_tonemap || config.recording.hdr_enabled {
                        let sdr_scale = (80.0 / hdr_info.sdr_white_nits).clamp(0.10, 1.0);
                        #[cfg(all(windows, target_arch = "x86_64"))]
                        if backend == EncoderBackend::Nvenc
                            && codec == VideoCodec::H264
                            && adapter_idx == 0
                            && unrotate_vf.is_none()
                            && hdr_scaled_dims.is_none()
                            && !config.recording.hdr_enabled
                            && std::env::var("TRUONGCLIPS_NATIVE_HDR").as_deref() != Ok("0")
                        {
                            if let Some((_, monitor)) = selected_mon {
                                let settings = crate::native_hdr::Settings {
                                    adapter: adapter_idx,
                                    output: output_idx,
                                    width: monitor.width,
                                    height: monitor.height,
                                    white_scale: (sdr_scale * 10_000.).round() / 10_000.,
                                    fps,
                                    quality: cqp,
                                };
                                profiles.extend(native_profile(NativeInput {
                                    settings,
                                    monitor: monitor.id.clone(),
                                }));
                            }
                        }
                        for (kind, grab_src) in &sources {
                            let filter = format!(
                                "{grab_src},libplacebo={placebo_size}format={hw_pix_fmt}:colorspace=bt709:\
                                 color_primaries=bt709:color_trc=bt709:range=tv:\
                                 tonemapping=bt.2390:contrast={sdr_scale:.4}:peak_detect=false:\
                                 dithering=none:downscaler=bilinear:upscaler=bilinear:deband=false[v]"
                            );
                            let mut input_args = dda_args.clone();
                            input_args.extend(["-filter_complex".into(), filter.clone()]);
                            let mut video_args = video_encode_args(
                                None,
                                fps,
                                enc,
                                encoder_quality_args(backend, codec, cqp, true),
                            );
                            video_args.extend([
                                "-color_primaries".into(),
                                "bt709".into(),
                                "-color_trc".into(),
                                "bt709".into(),
                                "-colorspace".into(),
                                "bt709".into(),
                                "-color_range".into(),
                                "tv".into(),
                            ]);
                            if backend == EncoderBackend::Nvenc && adapter_idx == 0 {
                                if let Some(bridge) = nvenc_tonemap_input(&filter) {
                                    profiles.push(CaptureProfile {
                                        color: CaptureColor::HdrToSdr,
                                        label: format!(
                                            "Windows DXGI HDR->SDR CUDA (monitor {output_idx}, {:.0} nits) + {enc}",
                                            hdr_info.sdr_white_nits
                                        ),
                                        input_args: bridge,
                                        video_inputs: 1,
                                        video_map: "[v]".into(),
                                        video_args: video_args.clone(),
                                        native: None,
                                        anchor: AudioAnchor::FfmpegStart,
                                        backend,
                                        codec,
                                    });
                                }
                            }
                            profiles.push(CaptureProfile {
                                color: CaptureColor::HdrToSdr,
                                label: format!(
                                    "Windows {kind} HDR->SDR GPU (monitor {output_idx}, {:.0} nits) + {enc}",
                                    hdr_info.sdr_white_nits
                                ),
                                input_args,
                                video_inputs: 0,
                                video_map: "[v]".into(),
                                video_args,
                                native: None,
                                anchor: AudioAnchor::FfmpegStart,
                                backend,
                                codec,
                            });
                        }
                        // Keep every possible fallback in the requested color pipeline.
                        // Exhaustion goes through the normal bounded restart backoff.
                        return profiles;
                    }
                }

                // Fastest path for unrotated SDR displays: zero-copy `ddagrab` -> `scale_d3d11` on GPU.
                // For rotated displays (e.g. vertical/portrait monitors), `ddagrab` outputs the raw
                // sideways hardware scanout buffer; prefer WGC (`gfxcapture`), which delivers upright
                // portrait frames directly from DWM, with `ddagrab` + `transpose` as fallback.
                if let Some(rot_filter) = unrotate_vf {
                    let sdr_placebo_size = scaled_dims
                        .map(|(w, h)| format!("w={w}:h={h}:"))
                        .unwrap_or_default();
                    let wgc_gpu_filter = format!(
                        "{grab_wgc_sdr},hwdownload,format=bgra,\
                         libplacebo={sdr_placebo_size}format={hw_pix_fmt}:colorspace=bt709:\
                         color_primaries=bt709:color_trc=bt709:range=tv:\
                         dithering=none:downscaler=bilinear:upscaler=bilinear:deband=false[v]"
                    );
                    let mut wgc_gpu_input = base_args();
                    wgc_gpu_input.extend(["-filter_complex".into(), wgc_gpu_filter]);
                    let mut wgc_gpu_video = video_encode_args(
                        None,
                        fps,
                        enc,
                        encoder_quality_args(backend, codec, cqp, true),
                    );
                    wgc_gpu_video.extend([
                        "-color_primaries".into(),
                        "bt709".into(),
                        "-color_trc".into(),
                        "bt709".into(),
                        "-colorspace".into(),
                        "bt709".into(),
                        "-color_range".into(),
                        "tv".into(),
                    ]);
                    profiles.push(CaptureProfile {
                        color: CaptureColor::Sdr,
                        label: format!("Windows WGC Portrait GPU (monitor {wgc_mon_idx}) + {enc}"),
                        input_args: wgc_gpu_input,
                        video_inputs: 0,
                        video_map: "[v]".into(),
                        video_args: wgc_gpu_video,
                        native: None,
                        anchor: AudioAnchor::FfmpegStart,
                        backend,
                        codec,
                    });

                    let wgc_cpu_filter = format!(
                        "{grab_wgc_sdr},hwdownload,format=bgra,{}[v]",
                        cpu_scale_vf(hw_pix_fmt)
                    );
                    let mut wgc_cpu_input = base_args();
                    wgc_cpu_input.extend(["-filter_complex".into(), wgc_cpu_filter]);
                    profiles.push(CaptureProfile {
                        color: CaptureColor::Sdr,
                        label: format!("Windows WGC Portrait (monitor {wgc_mon_idx}) + {enc}"),
                        input_args: wgc_cpu_input,
                        video_inputs: 0,
                        video_map: "[v]".into(),
                        video_args: video_encode_args(
                            None,
                            fps,
                            enc,
                            encoder_quality_args(backend, codec, cqp, true),
                        ),
                        native: None,
                        anchor: AudioAnchor::FfmpegStart,
                        backend,
                        codec,
                    });

                    let dda_rot_filter = format!(
                        "{grab},hwdownload,format=bgra,{rot_filter},{}[v]",
                        cpu_scale_vf(hw_pix_fmt)
                    );
                    let mut input_args = dda_args;
                    input_args.extend(["-filter_complex".into(), dda_rot_filter]);
                    profiles.push(CaptureProfile {
                        color: CaptureColor::Sdr,
                        label: format!(
                            "Windows DXGI ddagrab rotated {rotation_deg}° (monitor {output_idx}) + {enc}"
                        ),
                        input_args,
                        video_inputs: 0,
                        video_map: "[v]".into(),
                        video_args: video_encode_args(
                            None,
                            fps,
                            enc,
                            encoder_quality_args(backend, codec, cqp, true),
                        ),
                        native: None,
                        anchor: AudioAnchor::FfmpegStart,
                        backend,
                        codec,
                    });
                } else {
                    // Only attempt zero-copy D3D11 -> NVENC/AMF on primary adapter 0; on multi-GPU
                    // laptops/desktops where `adapter_idx > 0`, D3D11 textures live on the other
                    // adapter and fail to import into the discrete GPU encoder.
                    if adapter_idx == 0
                        && matches!(backend, EncoderBackend::Nvenc | EncoderBackend::Amf)
                    {
                        let mut filter = grab.clone();
                        if let Some((w, h)) = scaled_dims {
                            filter.push_str(&format!(
                                ",scale_d3d11=width={w}:height={h}:format=nv12"
                            ));
                        } else {
                            // Convert to NV12 on the GPU at full size too, so the encoder gets the
                            // same video colour format as before instead of raw desktop RGB.
                            filter.push_str(",scale_d3d11=format=nv12");
                        }
                        filter.push_str("[v]");
                        let mut input_args = dda_args.clone();
                        input_args.extend(["-filter_complex".into(), filter]);
                        profiles.push(CaptureProfile {
                            color: CaptureColor::Sdr,
                            label: format!(
                                "Windows DXGI ddagrab GPU (monitor {output_idx}) + {enc}"
                            ),
                            input_args,
                            video_inputs: 0,
                            video_map: "[v]".into(),
                            video_args: video_encode_args(
                                None,
                                fps,
                                enc,
                                encoder_quality_args(backend, codec, cqp, true),
                            ),
                            native: None,
                            anchor: AudioAnchor::FfmpegStart,
                            backend,
                            codec,
                        });
                    }

                    let filter = format!(
                        "{grab},hwdownload,format=bgra,{}[v]",
                        cpu_scale_vf(hw_pix_fmt)
                    );
                    let mut input_args = dda_args;
                    input_args.extend(["-filter_complex".into(), filter]);
                    profiles.push(CaptureProfile {
                        color: CaptureColor::Sdr,
                        label: format!("Windows DXGI ddagrab (monitor {output_idx}) + {enc}"),
                        input_args,
                        video_inputs: 0,
                        video_map: "[v]".into(),
                        video_args: video_encode_args(
                            None,
                            fps,
                            enc,
                            encoder_quality_args(backend, codec, cqp, true),
                        ),
                        native: None,
                        anchor: AudioAnchor::FfmpegStart,
                        backend,
                        codec,
                    });
                }
            }

            profiles.push(CaptureProfile {
                color: CaptureColor::Sdr,
                label: format!("Windows gdigrab + {enc}"),
                input_args: gdi_input_args.clone(),
                video_inputs: 1,
                video_map: "0:v".into(),
                video_args: video_encode_args(
                    Some(cpu_scale_vf(hw_pix_fmt)),
                    fps,
                    enc,
                    encoder_quality_args(backend, codec, cqp, true),
                ),
                native: None,
                anchor: AudioAnchor::InputOpen,
                backend,
                codec,
            });
        }

        profiles.push(CaptureProfile {
            color: CaptureColor::Sdr,
            label: "Windows gdigrab + CPU x264 ultrafast".into(),
            input_args: gdi_input_args,
            video_inputs: 1,
            video_map: "0:v".into(),
            video_args: video_encode_args(Some(x264_scale_vf), fps, "libx264", x264_quality(cqp)),
            native: None,
            anchor: AudioAnchor::InputOpen,
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
        });
    }

    #[cfg(target_os = "macos")]
    {
        // Apple Silicon VideoToolbox supports hardware H.264 and HEVC encoding (AV1 is decode-only);
        // never route live VideoToolbox capture to CPU `libsvtav1`.
        let vt_codec = match codec {
            VideoCodec::Hevc => VideoCodec::Hevc,
            _ => VideoCodec::H264,
        };
        let vt_enc = ffmpeg_video_encoder_name(EncoderBackend::VideoToolbox, vt_codec);
        let selected_mon_info = match &config.recording.capture_target {
            CaptureTarget::Monitor { id, .. } => monitors.iter().find(|m| m.id == *id),
            _ => monitors
                .iter()
                .find(|m| m.is_primary)
                .or_else(|| monitors.first()),
        };
        let (raw_target_w, raw_target_h) = recording_box(config);
        let (target_w, target_h) =
            orient_box_for_monitor(raw_target_w, raw_target_h, selected_mon_info);
        let (cpu_max_w, cpu_max_h) =
            orient_box_for_monitor(CPU_MAX_W, CPU_MAX_H, selected_mon_info);
        // NV12 straight from the screen grabber is VideoToolbox's native format, which skips a
        // full-frame colour conversion on the CPU for every frame.
        let scale_vf = shrink_to_fit_vf(target_w, target_h, "nv12");
        let x264_scale_vf =
            shrink_to_fit_vf(target_w.min(cpu_max_w), target_h.min(cpu_max_h), "yuv420p");
        let Some(screen_idx) = avfoundation_screen(&config.recording.capture_target, monitors)
        else {
            return profiles;
        };
        // Sound comes from the daemon's own feeds (FFmpeg's AVFoundation input cannot record
        // system audio), so the screen is opened video-only.
        let mut input_args = base_args();
        input_args.extend([
            "-f".into(),
            "avfoundation".into(),
            "-framerate".into(),
            fps.to_string(),
            "-capture_cursor".into(),
            "1".into(),
            // FFmpeg falls back to a format the screen offers if this one is ever refused.
            "-pixel_format".into(),
            "nv12".into(),
            "-i".into(),
            format!("{screen_idx}:none"),
        ]);
        let bt709_tags = [
            "-color_primaries".to_string(),
            "bt709".to_string(),
            "-color_trc".to_string(),
            "bt709".to_string(),
            "-colorspace".to_string(),
            "bt709".to_string(),
            "-color_range".to_string(),
            "tv".to_string(),
        ];
        let mut vt_video_args = video_encode_args(
            Some(scale_vf.clone()),
            fps,
            vt_enc,
            encoder_quality_args(EncoderBackend::VideoToolbox, vt_codec, cqp, true),
        );
        vt_video_args.extend(["-realtime".into(), "true".into()]);
        vt_video_args.extend(bt709_tags.iter().cloned());
        profiles.push(CaptureProfile {
            color: CaptureColor::Sdr,
            label: format!("macOS AVFoundation + {vt_enc}"),
            input_args: input_args.clone(),
            video_inputs: 1,
            video_map: "0:v".into(),
            video_args: vt_video_args,
            native: None,
            anchor: AudioAnchor::InputOpen,
            backend: EncoderBackend::VideoToolbox,
            codec: vt_codec,
        });
        if vt_codec != VideoCodec::H264 {
            let mut h264_vt_args = video_encode_args(
                Some(scale_vf),
                fps,
                "h264_videotoolbox",
                encoder_quality_args(EncoderBackend::VideoToolbox, VideoCodec::H264, cqp, true),
            );
            h264_vt_args.extend(["-realtime".into(), "true".into()]);
            h264_vt_args.extend(bt709_tags.iter().cloned());
            profiles.push(CaptureProfile {
                color: CaptureColor::Sdr,
                label: "macOS AVFoundation + h264_videotoolbox".into(),
                input_args: input_args.clone(),
                video_inputs: 1,
                video_map: "0:v".into(),
                video_args: h264_vt_args,
                native: None,
                anchor: AudioAnchor::InputOpen,
                backend: EncoderBackend::VideoToolbox,
                codec: VideoCodec::H264,
            });
        }
        let mut x264_args =
            video_encode_args(Some(x264_scale_vf), fps, "libx264", x264_quality(cqp));
        x264_args.extend(bt709_tags);
        profiles.push(CaptureProfile {
            color: CaptureColor::Sdr,
            label: "macOS AVFoundation + CPU x264".into(),
            input_args,
            video_inputs: 1,
            video_map: "0:v".into(),
            video_args: x264_args,
            native: None,
            anchor: AudioAnchor::InputOpen,
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
        });
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (cqp, monitors, encoder_quality_args);
    }

    profiles
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn publish_preserves_a_file_created_during_remux() {
        let root = tempfile::tempdir().unwrap();
        let target = root.path().join("save.mp4");
        for mode in [RemuxMode::Save, RemuxMode::Fixed, RemuxMode::Preview] {
            let temp = make_sibling_temp_mp4(&target).unwrap();
            fs::write(&temp, b"new capture").unwrap();
            fs::write(&target, b"other clip").unwrap();
            let former = temp.to_path_buf();
            let result = commit_temp_mp4(temp, &target, mode);
            assert_eq!(fs::read(&target).unwrap(), b"other clip");
            assert!(!former.exists());
            if mode == RemuxMode::Save {
                let actual = result.unwrap();
                assert_ne!(actual, target);
                assert_eq!(fs::read(actual).unwrap(), b"new capture");
            } else {
                assert!(result.is_err());
            }
        }
    }

    #[test]
    fn native_retry_waits_out_gameplay_and_does_not_cycle_on_unsupported_hardware() {
        let now = Instant::now();
        let at = |secs| now + Duration::from_secs(secs);
        let mut retry = NativeRetry::default();
        assert!(!retry.ready(now, true, 90));
        assert!(!retry.ready(at(70), true, 90));
        assert!(!retry.ready(at(71), false, 90));
        assert!(!retry.ready(at(200), true, 90));
        assert!(!retry.ready(at(289), true, 90));
        assert!(retry.ready(at(290), true, 90));
        assert!(!retry.ready(at(900), true, 90));
        assert!(!retry.ready(at(901), false, 90));
        assert!(!retry.ready(at(1000), true, 90));
        assert!(!retry.ready(at(2000), true, 90));
    }

    #[test]
    fn alt_tab_reopens_dxgi_and_bounds_retries_when_the_display_stays_unavailable() {
        let dir = std::env::temp_dir().join(format!("tc_dxgi_{}", std::process::id()));
        let gpu = GpuCapabilities {
            adapter_name: "test".into(),
            available_backends: vec![],
            supported_codecs: vec![],
            software_fallback_only: true,
        };
        let mut capture = LiveCaptureSupervisor::new(dir.clone(), &AppConfig::default(), &gpu, &[]);
        capture.profiles = ["ddagrab", "gfxcapture"]
            .map(|source| CaptureProfile {
                color: CaptureColor::Sdr,
                label: source.into(),
                input_args: vec!["-filter_complex".into(), format!("{source}=test[v]")],
                video_inputs: 0,
                video_map: "[v]".into(),
                video_args: vec![],
                native: None,
                anchor: AudioAnchor::FfmpegStart,
                backend: EncoderBackend::Nvenc,
                codec: VideoCodec::H264,
            })
            .into();
        // The two exits in the PUBG log, plus a quick switch while the
        // desktop is still unavailable, must not blacklist the working source.
        let external = Some(0xdfab_a7bbu32 as i32);
        for (ms, produced) in [(477_600, true), (5_999, true), (250, false), (2_500, true)] {
            capture.handle_capture_exit(external, Duration::from_millis(ms), produced);
            assert_eq!(capture.active_profile_idx, 0);
            assert!(capture.failed_profiles.is_empty());
        }
        for expected in [0, 0, 1] {
            capture.handle_capture_exit(external, Duration::from_millis(250), false);
            assert_eq!(capture.active_profile_idx, expected);
        }
        assert!(capture.failed_profiles.contains_key("ddagrab"));

        // Don't interrupt a static desktop or a healthy game. A stalled
        // foreground fallback gets one fresh attempt at the preferred source.
        capture.produced_finalized_segment = true;
        capture.last_segment_progress_at = Some(Instant::now());
        assert!(!capture.recover_stalled_game_fallback(true));
        capture.last_segment_progress_at = Some(Instant::now() - Duration::from_secs(5));
        assert!(!capture.recover_stalled_game_fallback(false));
        assert!(capture.recover_stalled_game_fallback(true));
        assert_eq!(capture.active_profile_idx, 0);
        assert!(!capture.failed_profiles.contains_key("ddagrab"));
        assert!(capture.failed_profiles.contains_key("gfxcapture"));
        let old = capture.generation;
        capture.cached_ring_stats.segment_count = 2;
        let _ = capture.set_paused(true);
        assert_eq!(capture.ring_stats().segment_count, 0);
        let _ = capture.set_paused(false);
        assert!(!capture.live_generations().contains(&old));
        drop(capture);
        let _ = fs::remove_dir(&dir);
    }

    #[test]
    fn unrelated_capture_errors_do_not_get_dxgi_retries() {
        let mut recovery = DxgiRecovery::default();
        assert!(!recovery.retry(false, Some(AVERROR_EXTERNAL), true));
        assert!(!recovery.retry(true, Some(1), false));
        assert!(!recovery.retry(true, None, true));
    }

    #[test]
    fn display_selection_tracks_ids_and_coordinates_without_restarting_for_refresh_changes() {
        let mut displays = [
            MonitorInfo {
                id: "A".into(),
                name: "Panel".into(),
                width: 1920,
                height: 1080,
                offset_x: 0,
                offset_y: 0,
                refresh_hz: 144,
                is_primary: false,
            },
            MonitorInfo {
                id: "B".into(),
                name: "Desktop".into(),
                width: 1920,
                height: 1080,
                offset_x: 1920,
                offset_y: 0,
                refresh_hz: 60,
                is_primary: true,
            },
        ];
        let pin = CaptureTarget::Monitor {
            id: "A".into(),
            name: "Panel".into(),
        };
        let old = pinned_layout(&pin, &displays).unwrap();
        assert_eq!(
            avfoundation_screen(&CaptureTarget::ActiveGameOrDisplay, &displays).as_deref(),
            Some("Capture screen 1")
        );
        assert_eq!(
            avfoundation_screen(&pin, &displays).as_deref(),
            Some("Capture screen 0")
        );
        assert_eq!(avfoundation_screen(&pin, &displays[1..]), None);
        displays[0].refresh_hz = 60;
        displays[1].name = "Something else".into();
        assert_eq!(old, pinned_layout(&pin, &displays).unwrap());
        displays[0].offset_x = 1920;
        displays[1].offset_x = 0;
        assert!(!old.same_rectangle(pinned_layout(&pin, &displays).as_ref()));
        displays.swap(0, 1);
        assert_eq!(
            avfoundation_screen(&pin, &displays).as_deref(),
            Some("Capture screen 1")
        );
    }

    #[cfg(windows)]
    #[test]
    fn all_hdr_fallbacks_preserve_color_before_a_bounded_retry() {
        use truongclips_platform_win::WindowsDisplayHdrInfo;
        let monitor = MonitorInfo {
            id: "test".into(),
            name: "4K".into(),
            width: 3840,
            height: 2160,
            offset_x: 0,
            offset_y: 0,
            refresh_hz: 144,
            is_primary: true,
        };
        let monitors = [monitor];
        let mut cfg = AppConfig::default();
        cfg.recording.hdr_auto_tonemap = true;
        cfg.recording.codec_preference = vec![VideoCodec::H264];
        let mut gpu = GpuCapabilities {
            adapter_name: "test".into(),
            available_backends: vec![EncoderBackend::Nvenc],
            supported_codecs: vec![VideoCodec::H264, VideoCodec::Hevc],
            software_fallback_only: false,
        };
        let info = WindowsDisplayHdrInfo {
            dxgi: Some((0, 0)),
            rotation_deg: 0,
            color_known: true,
            is_hdr: true,
            sdr_white_nits: 192.0,
        };
        let display = |info| PreprobedCaptureDevices {
            display: Some(("test".to_owned(), info)),
        };
        let devices = display(info);
        let root = tempfile::tempdir().unwrap();
        let mut capture = LiveCaptureSupervisor::new(root.path().to_owned(), &cfg, &gpu, &[]);
        capture.reconfigure(root.path().to_owned(), &cfg, &gpu, &monitors, &devices);
        let count = capture.profiles.len();
        assert_eq!(count, 3);
        assert!(capture.profiles[0].separate_d3d_input());
        for i in 0..count {
            assert_eq!(capture.active_profile_idx, i);
            let p = capture.active_profile().unwrap();
            assert_eq!(p.color, CaptureColor::HdrToSdr);
            assert_eq!(
                (p.backend, p.codec),
                (EncoderBackend::Nvenc, VideoCodec::H264)
            );
            let source = p.input_args.join(" ");
            assert!(source.contains("tonemapping=bt.2390") && source.contains("color_trc=bt709"));
            assert!(source.contains("output_fmt=16bit") && !source.contains("gdigrab"));
            capture.record_profile_failure("injected error");
        }
        assert!(capture.capture_retrying());
        assert_eq!(capture.capture_color(), None);
        assert_eq!(capture.active_profile_idx, 0);
        assert!(capture.next_retry_at.unwrap() > Instant::now());
        capture.reconfigure(root.path().to_owned(), &cfg, &gpu, &monitors, &devices);
        assert!(capture.capture_retrying());
        // Unconfirmed HDR during an output switch mustn't enable raw SDR.
        let unknown = display(WindowsDisplayHdrInfo {
            color_known: false,
            is_hdr: false,
            ..info
        });
        assert!(build_capture_profiles(&cfg, &gpu, &monitors, &unknown).is_empty());
        let sdr = display(WindowsDisplayHdrInfo {
            is_hdr: false,
            ..info
        });
        capture.reconfigure(root.path().to_owned(), &cfg, &gpu, &monitors, &sdr);
        assert!(!capture.capture_retrying());
        assert_eq!(capture.active_profile().unwrap().color, CaptureColor::Sdr);
        cfg.recording.hdr_enabled = true;
        cfg.recording.hdr_auto_tonemap = false;
        let hdr = build_capture_profiles(&cfg, &gpu, &monitors, &devices);
        assert_eq!(hdr[0].color, CaptureColor::Hdr);
        assert!(hdr.iter().all(|p| p.color != CaptureColor::Sdr));
        cfg.recording.hdr_enabled = false;
        cfg.recording.hdr_auto_tonemap = true;
        gpu.available_backends.clear();
        let software = build_capture_profiles(&cfg, &gpu, &monitors, &devices);
        assert!(!software.is_empty());
        assert!(software
            .iter()
            .all(|p| p.backend == EncoderBackend::X264 && p.color == CaptureColor::HdrToSdr));
        cfg.recording.hdr_auto_tonemap = false;
        assert!(build_capture_profiles(&cfg, &gpu, &monitors, &devices)
            .iter()
            .all(|p| p.color == CaptureColor::Sdr));
    }

    #[test]
    fn direct_nvenc_never_bypasses_hdr_conversion_on_an_hdr_screen() {
        let mut config = AppConfig::default();
        assert!(prefer_direct_nvenc(&config, true));
        config.recording.hdr_auto_tonemap = true;
        assert!(!prefer_direct_nvenc(&config, true));
        assert!(prefer_direct_nvenc(&config, false));
        config.recording.hdr_enabled = true;
        assert!(!prefer_direct_nvenc(&config, true));
        config.recording.hdr_auto_tonemap = false;
        assert!(!prefer_direct_nvenc(&config, true));
    }

    #[test]
    fn direct_sources_keep_frames_on_the_gpu_and_respect_size_and_rotation() {
        let native = direct_nvenc_sources("ddagrab", "gfxcapture", None, false);
        assert_eq!(
            native,
            [("DXGI", "ddagrab".into()), ("WGC", "gfxcapture".into())]
        );
        let scaled = direct_nvenc_sources("ddagrab", "gfxcapture", Some((1920, 1080)), false);
        assert_eq!(
            scaled,
            [(
                "WGC",
                "gfxcapture:width=1920:height=1080:resize_mode=scale".into()
            )]
        );
        let portrait = direct_nvenc_sources("ddagrab", "gfxcapture", None, true);
        assert_eq!(portrait, [("WGC", "gfxcapture".into())]);
    }

    #[test]
    fn hdr_prefers_paced_dxgi_unless_windows_rotates_the_screen() {
        let [(first, grab), (_, fallback)] = hdr_sources(2, 1, 60, Some((1920, 1080)), None);
        assert_eq!(first, "DXGI");
        assert!(grab.starts_with("ddagrab=output_idx=1:framerate=60:"));
        assert!(grab.contains("output_fmt=16bit,hwdownload,format=rgbaf16le"));
        assert!(fallback.starts_with("gfxcapture=monitor_idx=2:max_framerate=60:"));
        assert!(fallback.contains("width=1920:height=1080:resize_mode=scale,hwdownload"));
        let [(first, grab), (_, fallback)] = hdr_sources(0, 0, 120, None, Some("transpose=2"));
        assert_eq!(first, "WGC");
        assert!(!grab.contains("resize_mode"));
        assert!(fallback.ends_with(",transpose=2"));
    }

    #[test]
    fn nvenc_bridge_keeps_hdr_conversion_and_first_frame_audio_sync() {
        let [(_, source), (_, wgc)] = hdr_sources(0, 1, 60, None, None);
        let tone = "libplacebo=format=nv12:colorspace=bt709:tonemapping=bt.2390:contrast=0.2000";
        let graph = format!("{source},{tone}[v]");
        assert!(nvenc_tonemap_input(&format!("{wgc},{tone}[v]")).is_none());
        let profile = CaptureProfile {
            color: CaptureColor::HdrToSdr,
            label: "bridge".into(),
            input_args: nvenc_tonemap_input(&graph).unwrap(),
            video_inputs: 1,
            video_map: "[v]".into(),
            video_args: video_encode_args(None, 60, "h264_nvenc", vec![]),
            native: None,
            anchor: AudioAnchor::FfmpegStart,
            backend: EncoderBackend::Nvenc,
            codec: VideoCodec::H264,
        };
        let args = assemble_capture_args(&profile, vec!["audio".into()], 192).join(" ");
        assert!(args.contains("audio -f lavfi"));
        assert!(args.contains("output_fmt=16bit,metadata=mode=add"));
        assert_eq!(args.matches("metadata=mode=print").count(), 1);
        assert!(args.contains(&format!("[4:v]hwdownload,format=rgbaf16le,{tone},format=vulkan,hwupload=derive_device=cuda,format=cuda[v]")));
        assert!(args.contains("[0:a][1:a][2:a][3:a]amix"));
        assert!(args.contains("-map [v]"));
        assert!(profile.uses_source("ddagrab="));

        let dir = std::env::temp_dir().join(format!("tc_bridge_{}", std::process::id()));
        let gpu = GpuCapabilities {
            adapter_name: "test".into(),
            available_backends: vec![],
            supported_codecs: vec![],
            software_fallback_only: true,
        };
        let mut capture = LiveCaptureSupervisor::new(dir.clone(), &AppConfig::default(), &gpu, &[]);
        let mut standard = profile.clone();
        standard.label = "standard".into();
        standard.input_args = vec!["-filter_complex".into(), graph];
        standard.video_inputs = 0;
        capture.profiles = vec![profile, standard];
        // A working device should reacquire on Alt+Tab. An unsupported device
        // should move directly to the standard path with the same tone map.
        capture.handle_capture_exit(Some(AVERROR_EXTERNAL), Duration::from_secs(90), true);
        assert_eq!(capture.active_profile_idx, 0);
        capture.handle_capture_exit(Some(AVERROR_EXTERNAL), Duration::from_secs(1), false);
        assert_eq!(capture.active_profile_idx, 1);
        assert!(capture.active_profile().unwrap().input_args[1].contains(tone));
        drop(capture);
        let _ = fs::remove_dir(dir);
    }

    #[test]
    fn live_nvenc_uses_low_latency_single_pass_with_output_cfr() {
        let args = video_encode_args(None, 60, "h264_nvenc", vec![]).join(" ");
        assert!(args.contains("-fps_mode cfr -r 60"));
        assert!(args.contains("-tune ll -multipass disabled -rc-lookahead 0"));
        let software = video_encode_args(None, 60, "libx264", vec![]);
        assert!(!software.iter().any(|a| a == "-multipass"));
    }

    #[test]
    fn recording_keeps_screen_size_unless_user_picks_smaller() {
        let mut cfg = AppConfig::default();
        assert_eq!(recording_box(&cfg), (NATIVE_MAX_W, NATIVE_MAX_H));
        cfg.recording.gpu_downscale = true;
        cfg.recording.width = 2560;
        cfg.recording.height = 1440;
        assert_eq!(recording_box(&cfg), (2560, 1440));
        let vf = shrink_to_fit_vf(2560, 1440, "yuv420p");
        assert!(vf.contains("min(2560,iw)") && !vf.contains("pad="));
    }

    #[test]
    fn fit_within_keeps_aspect_and_even_sizes() {
        assert_eq!(fit_within(2560, 1440, 1920, 1080), Some((1920, 1080)));
        assert_eq!(fit_within(3440, 1440, 1920, 1080), Some((1920, 802)));
        assert_eq!(fit_within(1920, 1080, 1920, 1080), None);
        assert_eq!(fit_within(1280, 720, 1920, 1080), None);
    }

    #[test]
    fn segment_names_parse_and_sort_across_runs() {
        assert_eq!(parse_segment_name("seg_g000012_000034.mkv"), Some((12, 34)));
        assert_eq!(parse_segment_name("seg_g000012_000034.txt"), None);
        assert_eq!(parse_segment_name("other.mkv"), None);

        let dir = std::env::temp_dir().join(format!("tc_ring_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        for name in [
            "seg_g000003_000000.mkv",
            "seg_g000002_000010.mkv",
            "seg_g000002_000009.mkv",
            "seg_g000001_000000.mkv",
        ] {
            fs::write(dir.join(name), vec![0u8; 2048]).unwrap();
        }
        let names: Vec<String> = list_ring_segments(&dir, &[2, 3])
            .into_iter()
            .map(|s| s.path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "seg_g000002_000009.mkv",
                "seg_g000002_000010.mkv",
                "seg_g000003_000000.mkv"
            ]
        );

        // While capturing, the newest segment is still being written and is left out when the
        // caller does not wait for it.
        let snap = RemuxSnapshot {
            ring_dir: dir.clone(),
            generations: vec![2, 3],
            current_generation: 3,
            segment_secs: 2,
            max_duration_secs: 60,
            is_capturing: true,
            active_codec: None,
            media_clock_origin: None,
            first_segment_pts: None,
        };
        let (stage, staged, _) = stage_remux_segments_off_lock(&snap, false).unwrap();
        assert_eq!(staged.len(), 2);
        let _ = fs::remove_dir_all(stage);

        let reservation = dir.join("seg_g000003_000001.mkv");
        fs::write(&reservation, [0]).unwrap();
        assert!(!segment_opened(&reservation));
        assert_eq!(
            next_segment(&dir.join("seg_g000003_000000.mkv"), 3),
            Some(reservation)
        );
        // Waiting picks up the in-progress segment once FFmpeg starts the next one.
        let dir2 = dir.clone();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            fs::write(dir2.join("seg_g000003_000001.mkv"), vec![0u8; 2048]).unwrap();
        });
        let (stage, staged, _) = stage_remux_segments_off_lock(&snap, true).unwrap();
        writer.join().unwrap();
        assert_eq!(staged.len(), 3);
        let _ = fs::remove_dir_all(stage);
        // A voice request may already be covered by a closed segment.
        fs::write(
            dir.join("segments_g000003.csv"),
            "seg_g000003_000000.mkv,0,2\n",
        )
        .unwrap();
        let staged = stage_remux_segments_with_timing(&snap, true, None, Some(1.4)).unwrap();
        assert_eq!(staged.last_segment_media_end_secs, Some(2.0));
        assert_eq!(staged.segments.len(), 3);
        let _ = fs::remove_dir_all(staged.stage_dir);
        let _ = fs::remove_dir_all(&dir);
    }

    /// Verify real FFmpeg can open all four PCM inputs and signal the first
    /// filter frame without waiting for the audio startup timeout.
    #[test]
    #[ignore]
    fn ffmpeg_first_frame_releases_all_four_audio_feeds() {
        let profile = CaptureProfile {
            color: CaptureColor::Sdr,
            label: "synthetic filter source".into(),
            input_args: vec![
                "-loglevel".into(),
                "error".into(),
                "-filter_complex".into(),
                "testsrc2=size=320x180:rate=60,format=yuv420p[v]".into(),
            ],
            video_inputs: 0,
            video_map: "[v]".into(),
            video_args: video_encode_args(
                None,
                60,
                "libx264",
                vec!["-preset".into(), "ultrafast".into()],
            ),
            native: None,
            anchor: AudioAnchor::FfmpegStart,
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
        };
        let feeds = AudioFeeds::start(profile.anchor).unwrap();
        let args = assemble_capture_args(&profile, feeds.input_args(), 128);
        let started = Instant::now();
        let mut child = Command::new(locate_binary("ffmpeg").expect("ffmpeg"))
            .args(args)
            .args(["-t", "0.5", "-f", "null", "-"])
            .stdout(Stdio::piped())
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        feeds.watch_video_start(child.stdout.take().unwrap());
        let status = child.wait().unwrap();
        feeds.stop();
        assert!(status.success());
        let first = feeds.media_clock().origin().expect("first frame signal");
        assert!(first.duration_since(started) < Duration::from_secs(4));
    }

    /// End-to-end check with a real FFmpeg: synthetic video plus four synthetic audio feeds, saved
    /// across two capture runs. Run with `cargo test -- --ignored` on a machine with FFmpeg.
    #[test]
    #[ignore]
    fn synthetic_capture_saves_clip_with_mix_game_and_mic_tracks() {
        let ffmpeg = locate_binary("ffmpeg").expect("ffmpeg");
        let dir = std::env::temp_dir().join(format!("tc_e2e_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let profile = CaptureProfile {
            color: CaptureColor::Sdr,
            label: "test".into(),
            input_args: vec![
                "-hide_banner".into(),
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "testsrc2=size=640x360:rate=30".into(),
            ],
            video_inputs: 1,
            video_map: "0:v".into(),
            video_args: video_encode_args(
                Some("format=yuv420p".into()),
                30,
                "libx264",
                vec!["-preset".into(), "ultrafast".into()],
            ),
            native: None,
            anchor: AudioAnchor::InputOpen,
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
        };
        #[cfg(windows)]
        let mut cache = ring_cache::SegmentCache::new(256);
        for generation in 1..=2u64 {
            #[cfg(windows)]
            cache.prepare(&dir, generation, 0);
            let audio_inputs = (1..=4)
                .flat_map(|i| {
                    [
                        "-f".into(),
                        "lavfi".into(),
                        "-i".into(),
                        format!("sine=frequency={}:sample_rate=48000", 220 * i),
                    ]
                })
                .collect();
            let mut args = assemble_capture_args(&profile, audio_inputs, 128);
            args.extend(["-t".into(), "5".into()]);
            args.extend(segment_output_args(
                2,
                &format!("segments_g{generation:06}.csv"),
                64,
            ));
            args.push(format!("seg_g{generation:06}_%06d.mkv"));
            let status = Command::new(&ffmpeg)
                .current_dir(&dir)
                .args(&args)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .status()
                .unwrap();
            assert!(status.success());
        }
        // Simulate a prior session interrupted before the MKV trailer. Verify
        // that recovery keeps all five tracks, the original, and existing files.
        let source = dir.join("Crash.session.mkv");
        fs::copy(dir.join("seg_g000001_000000.mkv"), &source).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&source).unwrap();
        file.set_len(file.metadata().unwrap().len() - 24).unwrap();
        drop(file);
        let bytes = fs::read(&source).unwrap();
        let dest = dir.join("Crash.mp4");
        let cancel = AtomicBool::new(true);
        assert!(recover_interrupted_session(&source, &dest, &cancel, None).is_err());
        assert!(!dest.exists());
        cancel.store(false, Ordering::Release);
        recover_interrupted_session(&source, &dest, &cancel, None).unwrap();
        let recovered = truongclips_media::probe_clip(&dest).unwrap();
        assert_eq!(recovered.tracks.len(), 5);
        assert!(recovered.duration_ms >= 1900);
        assert_eq!(bytes, fs::read(&source).unwrap());
        assert!(recover_interrupted_session(&source, &dest, &cancel, None).is_err());
        let snap = RemuxSnapshot {
            ring_dir: dir.clone(),
            generations: vec![1, 2],
            current_generation: 2,
            segment_secs: 2,
            max_duration_secs: 60,
            is_capturing: false,
            active_codec: Some(VideoCodec::H264),
            media_clock_origin: None,
            first_segment_pts: None,
        };
        let (stage, staged, _) = stage_remux_segments_off_lock(&snap, false).unwrap();
        assert_eq!(staged.len(), 6);
        let out = dir.join("clip.mp4");
        remux_staged_segments_to_mp4_with_tail_trim(
            &stage,
            &staged,
            &out,
            snap.active_codec,
            None,
            None,
            2.0,
            None,
            None,
            &mut EditorInput::default(),
        )
        .unwrap();
        let probe = Command::new(locate_binary("ffprobe").expect("ffprobe"))
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,duration,nb_frames:stream_tags=handler_name",
                "-of",
                "compact",
            ])
            .arg(&out)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&probe.stdout);
        println!("{text}");
        assert_eq!(text.matches("codec_type=audio").count(), 5, "{text}");
        for name in [
            "All Audio",
            "Game Audio",
            "Voice Chat",
            "System Audio",
            "Microphone",
        ] {
            assert!(text.contains(&format!("handler_name={name}")), "{text}");
        }
        assert!(
            text.lines()
                .any(|line| line.contains("codec_type=video") && line.contains("nb_frames=300")),
            "{text}"
        );
        let (stage, staged, _) = stage_remux_segments_off_lock(&snap, false).unwrap();
        let short = dir.join("short.mp4");
        let mut editor_input = EditorInput::new(&dir);
        remux_staged_segments_to_mp4_with_tail_trim(
            &stage,
            &staged,
            &short,
            snap.active_codec,
            Some(0.65),
            Some(5),
            2.0,
            None,
            None,
            &mut editor_input,
        )
        .unwrap();
        let summary = truongclips_media::probe_clip(&short).unwrap();
        let stems = &summary.tracks[1..];
        let target = dir.join("previews/audio_stems/mixer");
        editor_input.publish_test(&short, &target, summary.duration_ms);
        let preview = |target: &Path| {
            let (tx, rx) = std::sync::mpsc::channel();
            let tracks = truongclips_media::prepare_editor_audio(
                &short,
                stems,
                target,
                summary.duration_ms,
                None,
                move |v| tx.send(v).unwrap(),
            )
            .unwrap();
            let chunks = rx.into_iter().collect::<Vec<_>>();
            let tracks = tracks
                .into_iter()
                .map(|t| fs::read(t.file_path).unwrap())
                .collect::<Vec<_>>();
            (chunks, tracks)
        };
        let (fast, audio) = preview(&target);
        let (cold, original) = preview(&dir.join("direct"));
        assert_eq!(fast.len(), 1);
        assert_eq!(fast.last(), cold.last());
        assert!(audio == original, "cached replay mix changed audio samples");
        let probe = Command::new(locate_binary("ffprobe").unwrap())
            .args([
                "-v",
                "error",
                "-show_entries",
                "stream=codec_type,start_time,duration",
                "-of",
                "json",
            ])
            .arg(&short)
            .output()
            .unwrap();
        let info: serde_json::Value = serde_json::from_slice(&probe.stdout).unwrap();
        println!("{info}");
        let streams = info["streams"].as_array().unwrap();
        assert_eq!(streams.len(), 6);
        for stream in streams {
            let seconds = |key: &str| stream[key].as_str().unwrap().parse::<f64>().unwrap();
            assert!((seconds("duration") - 5.0).abs() < 0.12, "{info}");
            assert!(seconds("start_time").abs() < 0.08, "{info}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn portrait_monitor_orients_recording_box_and_maps_dxgi_rotation() {
        let portrait = MonitorInfo {
            id: r"\\.\DISPLAY2".into(),
            name: "Display 2".into(),
            width: 1440,
            height: 2560,
            offset_x: 2560,
            offset_y: 0,
            refresh_hz: 144,
            is_primary: false,
        };
        let landscape = MonitorInfo {
            width: 2560,
            height: 1440,
            ..portrait.clone()
        };

        assert_eq!(
            orient_box_for_monitor(3840, 2160, Some(&portrait)),
            (2160, 3840)
        );
        assert_eq!(
            orient_box_for_monitor(1920, 1080, Some(&portrait)),
            (1080, 1920)
        );
        assert_eq!(
            orient_box_for_monitor(3840, 2160, Some(&landscape)),
            (3840, 2160)
        );
        assert_eq!(fit_within(1440, 2560, 2160, 3840), None);
        assert_eq!(fit_within(1440, 2560, 1080, 1920), Some((1080, 1920)));

        assert_eq!(dxgi_unrotate_filter(0), None);
        assert_eq!(dxgi_unrotate_filter(90), Some("transpose=2"));
        assert_eq!(dxgi_unrotate_filter(180), Some("hflip,vflip"));
        assert_eq!(dxgi_unrotate_filter(270), Some("transpose=1"));
    }

    #[test]
    fn watchdog_detects_progress_when_full_ring_prunes_larger_old_segments() {
        // Regression test: once the 60s ring reaches max_keep (32 segments), every new 2s segment
        // causes an old segment to be pruned so total segment count stays constant and total ring
        // bytes can drop when transitioning from high-motion gameplay to a static desktop.
        let mk = |seq: u64, bytes: u64| RingSegment {
            path: PathBuf::from(format!("seg_g000001_{seq:06}.mkv")),
            generation: 1,
            seq,
            bytes,
            modified: None,
        };
        let mut last_seq = None;
        let mut last_bytes = 0u64;

        // Initial full ring of 32 large (4 MB) segments: seq 0..32
        let mut segs: Vec<RingSegment> = (0..32).map(|i| mk(i, 4_000_000)).collect();
        assert!(update_segment_progress(
            &segs,
            &mut last_seq,
            &mut last_bytes
        ));
        assert_eq!(last_seq, Some(31));
        assert_eq!(last_bytes, 4_000_000);

        // No change on same tick -> no progress (true stall detection still works).
        assert!(!update_segment_progress(
            &segs,
            &mut last_seq,
            &mut last_bytes
        ));

        // Prune oldest 4 MB segment (seq 0) and create a brand-new smaller 0-byte segment (seq 32):
        // total count stays 32 and total bytes DROP by 4 MB, yet seq advanced -> MUST be progress!
        segs.remove(0);
        segs.push(mk(32, 0));
        assert!(update_segment_progress(
            &segs,
            &mut last_seq,
            &mut last_bytes
        ));
        assert_eq!(last_seq, Some(32));
        assert_eq!(last_bytes, 0);

        // FFmpeg writes 300 KB into seq 32 -> progress!
        segs.last_mut().unwrap().bytes = 300_000;
        assert!(update_segment_progress(
            &segs,
            &mut last_seq,
            &mut last_bytes
        ));
        assert_eq!(last_bytes, 300_000);

        // Still stuck at seq 32, 300 KB -> no progress.
        assert!(!update_segment_progress(
            &segs,
            &mut last_seq,
            &mut last_bytes
        ));
    }

    #[test]
    fn tail_trim_cuts_voice_rollover_overshoot_with_safety_bounds() {
        // 46.0 s of staged segments where the last segment rolled over 2.25 s past "Clip that"
        let trimmed = compute_tail_trimmed_duration(46.0, Some(2.25), 6.5).unwrap();
        assert!((trimmed - 43.75).abs() < 1e-6, "got {trimmed}");

        // Tiny sub-80 ms overshoot is ignored.
        assert_eq!(compute_tail_trimmed_duration(46.0, Some(0.05), 6.5), None);

        // Huge overshoot (e.g. system sleep) is bounded by max_trim and never shrinks below 2 s.
        let bounded = compute_tail_trimmed_duration(46.0, Some(20.0), 6.5).unwrap();
        assert!((bounded - 39.5).abs() < 1e-6);
        let short_clip = compute_tail_trimmed_duration(3.5, Some(5.0), 6.5).unwrap();
        assert!((short_clip - 2.0).abs() < 1e-6);
    }

    #[test]
    fn segment_csv_uses_adjacent_starts_for_rounded_frame_ends() {
        let dir = tempfile::tempdir().unwrap();
        // A one-hour 60 fps replay. The last row is a partial segment.
        let mut csv = String::new();
        for i in 0..3600 {
            csv.push_str(&format!("seg{i}.mkv,{i}.000000,{i}.999000\n"));
        }
        csv.push_str("tail.mkv,3600.000000,3600.249000\n");
        fs::write(dir.path().join("segments_g000001.csv"), csv).unwrap();
        fs::write(
            dir.path().join("segments_g000002.csv"),
            "first.mkv,0,0.998\nafter-gap.mkv,1,2.001\nlast.mkv,2,3\n",
        )
        .unwrap();
        let durations = read_segment_csv_durations(dir.path(), &[1, 2]);
        let total: f64 = (0..3600).map(|i| durations[&format!("seg{i}.mkv")]).sum();
        assert_eq!(total, 3600.);
        assert!((durations["tail.mkv"] - 0.249).abs() < 1e-9);
        assert_eq!(durations["first.mkv"], 0.998);
        assert_eq!(durations["after-gap.mkv"], 1.);
        assert_eq!(durations["last.mkv"], 1.);
    }

    #[test]
    fn segment_csv_rel_ends_normalizes_nonzero_pts_origin() {
        let dir = std::env::temp_dir().join(format!("tc_csv_pts_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // Simulate macOS AVFoundation non-zero initial PTS (e.g. 5000.0s)
        fs::write(
            dir.join("segments_g000004.csv"),
            "seg_g000004_000000.mkv,5000.000000,5002.020000\nseg_g000004_000001.mkv,5002.020000,5004.020000\n",
        )
        .unwrap();
        let ends = read_segment_csv_rel_ends(&dir, 4, None);
        assert!((ends["seg_g000004_000000.mkv"] - 2.02).abs() < 1e-6);
        assert!((ends["seg_g000004_000001.mkv"] - 4.02).abs() < 1e-6);
        // After hours of capture when older CSV rows rotate out, passing the latched
        // `first_segment_pts` keeps `rel_end` anchored to generation start (0.0s).
        fs::write(
            dir.join("segments_g000004.csv"),
            "seg_g000004_002500.mkv,10000.000000,10002.000000\n",
        )
        .unwrap();
        let later = read_segment_csv_rel_ends(&dir, 4, Some(5000.0));
        assert!((later["seg_g000004_002500.mkv"] - 5002.0).abs() < 1e-6);
        let _ = fs::remove_dir_all(&dir);
    }
}
