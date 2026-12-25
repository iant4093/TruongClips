use crate::capture_engine::{
    finalize_session_recording, probe_capture_devices, remux_preview_segments_to_mp4,
    remux_staged_segments_to_mp4_with_tail_trim, salvage_session_mkv,
    spawn_session_recording_off_lock, stage_remux_segments_off_lock_limited,
    stage_remux_segments_with_timing, stop_child_blocking, CaptureProfile, Delivery,
    DetachedRingChild, LiveCaptureSupervisor, PreprobedCaptureDevices,
};
use crate::hotkeys::{spawn_global_hotkeys, HotkeyAction, HotkeyController};
use crate::power::{is_on_battery, SleepGuard};
use chrono::Local;
use std::path::PathBuf;
use std::process::Child;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch, RwLock, Semaphore};
use tracing::{info, warn};
use truongclips_capture_traits::{AppDetector, ForegroundApp, MonitorInfo, VolumeInfo};
use truongclips_core::config::{
    default_cache_dir, default_config_path, default_data_dir, default_db_path,
};
use truongclips_core::{
    normalize_clip_path, read_frame, render_clip_path, write_frame, AppConfig, AudioDeviceSummary,
    BufferMode, BufferStatus, CaptureTarget, CompetingRecorderSummary, DaemonStatus, Database,
    GpuCapabilities, HealthSnapshot, IpcRequest, IpcResponse, LiveBufferInfo, MacPermissionStatus,
    MonitorSummary, NamingContext, NewClip, PlatformKind, RecorderState, IPC_PROTOCOL_VERSION,
};
use truongclips_media::{synthesize_chime_wav, ChimeKind};

const MAX_CONCURRENT_IPC_CONNS: usize = 16;
const MAX_PENDING_BOOKMARKS: usize = 256;
const MAX_BOOKMARK_NOTE_CHARS: usize = 512;
const IPC_IO_TIMEOUT: Duration = Duration::from_secs(5);
const DAEMON_BUILD_VERSION: &str = match option_env!("TRUONGCLIPS_BUILD_VERSION") {
    Some(v) => v,
    None => env!("CARGO_PKG_VERSION"),
};
static SNAPSHOT_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Clone)]
pub struct PendingBookmark {
    pub dropped_at: Instant,
    pub note: String,
    pub source: String,
}

struct WatcherProbeResult {
    fg: Option<ForegroundApp>,
    volume: Option<VolumeInfo>,
    /// The drive that holds the replay cache, when it is not the one clips are saved to.
    cache_volume: Option<VolumeInfo>,
    slow_poll: Option<(bool, Vec<CompetingRecorderSummary>, Vec<MonitorInfo>)>,
}

struct JobGuard(Arc<AtomicUsize>);
impl JobGuard {
    fn acquire(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
}
impl Drop for JobGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct AtomicFlagGuard(Arc<AtomicUsize>);
impl AtomicFlagGuard {
    fn acquire(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::AcqRel);
        Self(Arc::clone(counter))
    }
    fn try_acquire(counter: &Arc<AtomicUsize>) -> Option<Self> {
        counter
            .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| Self(Arc::clone(counter)))
    }
}
impl Drop for AtomicFlagGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct TempFileGuard(Option<PathBuf>);
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

struct WatcherSideEffects {
    ring_children_to_stop: Vec<DetachedRingChild>,
    orphaned_ring_child: Option<DetachedRingChild>,
    sleep_guard_to_drop: Option<SleepGuard>,
    session_to_finalize: Option<(Child, PathBuf, PathBuf, String)>,
    crashed_session_to_salvage: Option<(Option<Child>, PathBuf, PathBuf, String)>,
    session_dest_reservation: Option<DestReservation>,
    bookmarks: Vec<PendingBookmark>,
    saved_at: Instant,
    meta: (u32, u32, u32, Delivery),
}

pub struct DaemonState {
    started_at: Instant,
    data_dir: PathBuf,
    /// Replay buffer, live snapshots and voice-check scratch files (rebuilt on demand).
    cache_dir: PathBuf,
    config_path: PathBuf,
    config: AppConfig,
    recorder_state: RecorderState,
    shutting_down: bool,
    replay_enabled: bool,
    sensitive_paused: bool,
    low_disk_paused: bool,
    session_finalizing: Arc<AtomicUsize>,
    in_flight_jobs: Arc<AtomicUsize>,
    cancel_snapshots: Arc<AtomicBool>,
    cancel_remux: Arc<AtomicBool>,
    reserved_dest_paths: Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
    session_dest_reservation: Option<DestReservation>,
    on_battery_cached: bool,
    last_slow_poll: Option<Instant>,
    monitors_cached: Vec<MonitorInfo>,
    active_game: Option<String>,
    game_in_foreground: bool,
    pause_recovery: Arc<AtomicBool>,
    last_game_seen_at: Option<Instant>,
    capture_target: CaptureTarget,
    privacy_mode: bool,
    gpu: GpuCapabilities,
    sleep_guard: Option<SleepGuard>,
    hotkey_controller: Option<HotkeyController>,
    capture: LiveCaptureSupervisor,
    competing_recorders: Vec<CompetingRecorderSummary>,
    pending_bookmarks: Vec<PendingBookmark>,
    saved_replay_count: u64,
    /// Where the wake phrase listener sends "save a replay".
    voice_tx: Option<mpsc::Sender<HotkeyAction>>,
    wake_listener: Option<crate::wake_word::WakeListener>,
    /// Plain words on the wake phrase's state, for the app.
    voice_trigger_note: Option<String>,
}

/// Clips added to the library since the daemon started.
static CLIPS_SAVED: AtomicU64 = AtomicU64::new(0);
/// Number of Save Replay operations currently being staged/remuxed.
static SAVING_IN_FLIGHT: AtomicUsize = AtomicUsize::new(0);

struct SavingInFlightGuard;
impl SavingInFlightGuard {
    fn acquire() -> Self {
        SAVING_IN_FLIGHT.fetch_add(1, Ordering::AcqRel);
        Self
    }
}
impl Drop for SavingInFlightGuard {
    fn drop(&mut self) {
        SAVING_IN_FLIGHT.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Saves a setting the daemon changes itself (privacy mode, capture target) so it survives a
/// restart. Best effort: a failure only means the old value returns after restart.
fn persist_config_change(path: &std::path::Path, change: impl FnOnce(&mut AppConfig)) {
    match AppConfig::load_or_default(path) {
        Ok(mut cfg) => {
            change(&mut cfg);
            if let Err(e) = cfg.save_atomic(path) {
                warn!("Could not save settings: {e}");
            }
        }
        Err(e) => warn!("Could not read settings to save a change: {e}"),
    }
}

fn effective_ring_dir(cache_dir: &std::path::Path, config: &AppConfig) -> PathBuf {
    config
        .buffer
        .cache_dir
        .clone()
        .unwrap_or_else(|| cache_dir.join("ring_segments"))
}

fn sweep_stale_daemon_temps(cache_dir: &std::path::Path) {
    let stale_after = Duration::from_secs(60);
    for (sub, prefix, suffix) in [
        ("live_snapshots", "live_buffer_latest.tmp.", ".mp4"),
        ("voice_work", "wake_", ".wav"),
    ] {
        let dir = cache_dir.join(sub);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !name.starts_with(prefix) || !name.ends_with(suffix) {
                continue;
            }
            let old = entry
                .metadata()
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(|m| m.elapsed().ok())
                .is_some_and(|age| age > stale_after);
            if old {
                let _ = std::fs::remove_file(path);
            }
        }
    }
}

fn private_window(config: &AppConfig, fg: &ForegroundApp) -> bool {
    if fg.is_lock_screen {
        return true;
    }
    if !config.daemon.sensitive_window_auto_pause {
        return false;
    }
    let name = fg.display_name.to_ascii_lowercase();
    let id = fg.executable_or_bundle_id.to_ascii_lowercase();
    config.daemon.sensitive_window_blacklist.iter().any(|b| {
        let needle = b.to_ascii_lowercase();
        !needle.is_empty() && (name.contains(&needle) || id.contains(&needle))
    })
}

impl DaemonState {
    pub fn new(config_path: PathBuf) -> Self {
        let data_dir = default_data_dir();
        let cache_dir = default_cache_dir();
        sweep_stale_daemon_temps(&cache_dir);
        let config = AppConfig::load_or_default(&config_path).unwrap_or_default();
        let gpu = probe_platform_gpu();
        let monitors_cached = platform_detector().list_monitors().unwrap_or_default();
        let privacy_mode = config.audio.privacy_mode_active;
        let replay_enabled = config.buffer.enabled;
        crate::audio_feed::set_mic_muted(privacy_mode);
        crate::audio_feed::set_mic_device_id(config.audio.mic_device_id.clone());
        crate::audio_feed::set_voice_apps(config.audio.voice_apps.clone());
        let capture_target = config.recording.capture_target.clone();
        let ring_dir = effective_ring_dir(&cache_dir, &config);
        let mut capture = LiveCaptureSupervisor::new(ring_dir, &config, &gpu, &monitors_cached);
        if !replay_enabled {
            let _ = capture.set_paused(true);
        }

        Self {
            started_at: Instant::now(),
            data_dir,
            cache_dir,
            config_path,
            config,
            recorder_state: if replay_enabled {
                RecorderState::Buffering
            } else {
                RecorderState::Idle
            },
            shutting_down: false,
            replay_enabled,
            sensitive_paused: false,
            low_disk_paused: false,
            session_finalizing: Arc::new(AtomicUsize::new(0)),
            in_flight_jobs: Arc::new(AtomicUsize::new(0)),
            cancel_snapshots: Arc::new(AtomicBool::new(false)),
            cancel_remux: Arc::new(AtomicBool::new(false)),
            reserved_dest_paths: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
            session_dest_reservation: None,
            on_battery_cached: false,
            last_slow_poll: None,
            monitors_cached,
            active_game: None,
            game_in_foreground: false,
            pause_recovery: Arc::new(AtomicBool::new(false)),
            last_game_seen_at: None,
            capture_target,
            privacy_mode,
            gpu,
            sleep_guard: None,
            hotkey_controller: None,
            capture,
            competing_recorders: Vec::new(),
            pending_bookmarks: Vec::new(),
            saved_replay_count: 0,
            voice_tx: None,
            wake_listener: None,
            voice_trigger_note: None,
        }
    }

    pub fn set_hotkey_controller(&mut self, controller: HotkeyController) {
        self.hotkey_controller = Some(controller);
    }

    pub fn set_voice_sender(&mut self, tx: mpsc::Sender<HotkeyAction>) {
        self.voice_tx = Some(tx);
        self.apply_wake_word();
    }

    /// Starts, restarts or stops the wake phrase listener to match the settings.
    fn apply_wake_word(&mut self) {
        let ai = &self.config.ai;
        let phrase = ai.wake_word_phrase.trim().to_string();
        if !ai.wake_word_enabled || phrase.is_empty() || self.shutting_down {
            self.wake_listener = None;
            self.voice_trigger_note = None;
            return;
        }
        let Some(model) = truongclips_ai_local::wake_word_model(&self.data_dir.join("models"))
        else {
            self.wake_listener = None;
            self.voice_trigger_note = Some("Download the voice model in Settings first.".into());
            return;
        };
        if truongclips_media::locate_binary("whisper-cli").is_none() {
            self.wake_listener = None;
            self.voice_trigger_note = Some("Voice isn't installed. Reinstall TruongClips.".into());
            return;
        }
        if self
            .wake_listener
            .as_ref()
            .is_some_and(|w| w.phrase == phrase && w.model == model)
        {
            return;
        }
        let Some(tx) = self.voice_tx.clone() else {
            return;
        };
        // Stop the old one before the new one takes the microphone copy.
        self.wake_listener = None;
        let work_dir = self.cache_dir.join("voice_work");
        if let Err(e) = std::fs::create_dir_all(&work_dir) {
            self.voice_trigger_note = Some(format!("Couldn't start listening: {e}"));
            return;
        }
        match crate::wake_word::WakeListener::start(phrase.clone(), model, work_dir, tx) {
            Ok(listener) => {
                self.wake_listener = Some(listener);
                self.voice_trigger_note = Some(format!("Listening for \"{phrase}\"."));
            }
            Err(e) => {
                self.voice_trigger_note = Some(format!("Couldn't start listening: {e}"));
            }
        }
    }

    fn apply_watcher_probe(&mut self, probe: WatcherProbeResult) -> WatcherSideEffects {
        let mut effects = WatcherSideEffects {
            ring_children_to_stop: Vec::new(),
            orphaned_ring_child: None,
            sleep_guard_to_drop: None,
            session_to_finalize: None,
            crashed_session_to_salvage: None,
            session_dest_reservation: None,
            bookmarks: Vec::new(),
            saved_at: Instant::now(),
            meta: (
                self.config.recording.width,
                self.config.recording.height,
                self.config.recording.fps,
                self.capture.session_health(),
            ),
        };
        if self.shutting_down {
            return effects;
        }

        // 1. Foreground app & Sensitive-Window Auto-Pause + Post-Exit Buffer Grace Period
        self.game_in_foreground = false;
        if let Some(fg) = probe.fg {
            let blacklisted = private_window(&self.config, &fg);
            self.sensitive_paused = blacklisted;
            if !blacklisted {
                // TruongClips itself in full screen is not a game (it would hold exports back).
                let own_app = {
                    let id = fg.executable_or_bundle_id.to_ascii_lowercase();
                    id.contains("truongclips") || id == "com.truong.clips"
                };
                let is_voice_app = crate::audio_feed::is_voice_app_exe(&fg.executable_or_bundle_id)
                    || crate::audio_feed::is_voice_app_exe(&fg.display_name);
                if fg.is_fullscreen && !own_app && !is_voice_app {
                    self.game_in_foreground = true;
                    self.active_game = Some(fg.display_name);
                    self.last_game_seen_at = Some(Instant::now());
                    crate::audio_feed::set_active_game_pid(fg.pid);
                } else if let Some(last) = self.last_game_seen_at {
                    let grace =
                        Duration::from_secs(u64::from(self.config.buffer.post_exit_grace_secs));
                    if last.elapsed() > grace {
                        self.active_game = None;
                        self.last_game_seen_at = None;
                        crate::audio_feed::set_active_game_pid(0);
                    }
                }
            }
        }
        // A focus transition or failed probe can temporarily report no window.
        // Keep the last privacy decision until a real foreground is observed.

        // 2. Low-Disk Safety Brake (uses Option<u64> so 0 bytes free stays paused!)
        // Both the drive clips are saved to and the drive that holds the replay cache count: a
        // full system drive makes all of Windows stall.
        let free = [probe.volume.as_ref(), probe.cache_volume.as_ref()]
            .into_iter()
            .flatten()
            .filter_map(|v| v.available_bytes)
            .min();
        if let Some(avail) = free {
            let threshold_bytes =
                u64::from(self.config.buffer.low_disk_threshold_gb) * 1024 * 1024 * 1024;
            let now_low = avail < threshold_bytes;
            if now_low && !self.low_disk_paused {
                warn!("Low-disk safety brake triggered ({avail} bytes free); pausing capture.");
                self.play_chime(ChimeKind::Warning);
            }
            self.low_disk_paused = now_low;
        }

        // 3. Slow-poll updates (battery + competing recorders + display geometry/HDR/rotation)
        let mut should_reconfigure = false;
        if let Some((on_batt, recorders, monitors)) = probe.slow_poll {
            self.last_slow_poll = Some(Instant::now());
            self.on_battery_cached = on_batt;
            self.competing_recorders = recorders;
            if !monitors.is_empty() {
                let monitors_changed = monitors != self.monitors_cached;
                if monitors_changed {
                    self.monitors_cached = monitors;
                }
                // On Windows, HDR state or display rotation can change without altering monitor
                // rectangles; on macOS, only reconfigure when display geometry actually changed
                // so we never spawn `ffmpeg -f avfoundation -list_devices` every 10s on-lock.
                should_reconfigure = cfg!(target_os = "windows") || monitors_changed;
            }
        }
        if should_reconfigure {
            let ring_dir = effective_ring_dir(&self.cache_dir, &self.config);
            if let Some(prev) = self.capture.reconfigure(
                ring_dir,
                &self.config,
                &self.gpu,
                &self.monitors_cached,
                &PreprobedCaptureDevices::default(),
            ) {
                effects.ring_children_to_stop.push(prev);
            }
        }

        // 4. Detect crashed full-session recording child so UI/SleepGuard don't stay stuck
        if self.recorder_state == RecorderState::RecordingSession {
            if let Some(salvage) = self.capture.poll_session_exited() {
                warn!("Full-session recording worker exited unexpectedly; recovering state.");
                self.recorder_state = if self.replay_enabled {
                    RecorderState::Buffering
                } else {
                    RecorderState::Idle
                };
                effects.sleep_guard_to_drop = self.sleep_guard.take();
                self.play_chime(ChimeKind::Warning);
                effects.bookmarks = self.pending_bookmarks.drain(..).collect();
                effects.saved_at = Instant::now();
                effects.crashed_session_to_salvage = Some(salvage);
                effects.session_dest_reservation = self.session_dest_reservation.take();
            }
        }

        // 5. Sync pause state cleanly (detaching any child to stop off-lock without clobbering
        //    a child already detached by display reconfiguration above)
        let should_pause = self.should_pause_ring();
        if let Some(prev) = self.capture.set_paused(should_pause) {
            effects.ring_children_to_stop.push(prev);
        }

        if self.low_disk_paused || self.sensitive_paused {
            if self.recorder_state == RecorderState::RecordingSession {
                effects.session_to_finalize = self.capture.take_session_recording();
                if effects.session_to_finalize.is_some() {
                    effects.bookmarks = self.pending_bookmarks.drain(..).collect();
                    effects.saved_at = Instant::now();
                    effects.session_dest_reservation = self.session_dest_reservation.take();
                }
                if effects.sleep_guard_to_drop.is_none() {
                    effects.sleep_guard_to_drop = self.sleep_guard.take();
                }
            }
            self.recorder_state = if self.low_disk_paused {
                RecorderState::PausedLowDisk
            } else {
                RecorderState::PausedSensitiveWindow
            };
        } else if !self.replay_enabled {
            if self.recorder_state != RecorderState::RecordingSession {
                self.recorder_state = RecorderState::Idle;
            }
        } else if matches!(
            self.recorder_state,
            RecorderState::Idle
                | RecorderState::PausedSensitiveWindow
                | RecorderState::PausedLowDisk
        ) {
            self.recorder_state = RecorderState::Buffering;
        }

        self.pause_recovery.store(
            self.game_in_foreground
                || self.sensitive_paused
                || self.low_disk_paused
                || self.recorder_state == RecorderState::RecordingSession,
            Ordering::Release,
        );
        // 6. Prune stale pending bookmarks
        let max_bm_age = Duration::from_secs(u64::from(self.config.buffer.duration_secs) + 30);
        self.pending_bookmarks
            .retain(|b| b.dropped_at.elapsed() <= max_bm_age);

        // 7. Advance live capture supervisor & prune rolling ring segments
        effects.orphaned_ring_child = self.tick_capture();

        effects
    }

    fn tick_capture(&mut self) -> Option<DetachedRingChild> {
        self.capture.tick(self.game_in_foreground)
    }

    fn should_pause_ring(&self) -> bool {
        !self.replay_enabled
            || self.sensitive_paused
            || self.low_disk_paused
            || (cfg!(target_os = "macos")
                && (self.recorder_state == RecorderState::RecordingSession
                    || self.session_finalizing.load(Ordering::Acquire) > 0))
    }

    fn play_chime(&self, kind: ChimeKind) {
        if !self.config.daemon.audio_chimes_enabled || cfg!(test) {
            return;
        }
        let wav = synthesize_chime_wav(kind);
        // Notify the System Audio capture feed of this chime's exact duration (+140 ms buffer for
        // Windows WinMM / macOS afplay start/teardown) so if our process isn't natively excluded
        // at the OS mixer level, System Audio smoothly gates out TruongClips's own feedback sound.
        let pcm_bytes = wav.len().saturating_sub(44);
        let chime_ms = ((pcm_bytes as u64) * 1000) / (44_100 * 2);
        crate::audio_feed::notify_chime_playing(Duration::from_millis(chime_ms + 140));
        #[cfg(target_os = "windows")]
        truongclips_platform_win::play_wav_chime_async(wav);
        #[cfg(target_os = "macos")]
        truongclips_platform_mac::play_wav_chime_async(wav);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = wav;
    }

    pub fn snapshot(&self) -> DaemonStatus {
        let stats = self.capture.ring_stats();
        let active_enc = self
            .capture
            .active_profile()
            .map(|p| p.backend)
            .or_else(|| self.gpu.available_backends.first().copied());
        let active_codec = self
            .capture
            .active_profile()
            .map(|p| p.codec)
            .or_else(|| self.gpu.supported_codecs.first().copied());

        let delivery = self.capture.live_health();
        DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            daemon_version: DAEMON_BUILD_VERSION.to_string(),
            pid: std::process::id(),
            platform: PlatformKind::current(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            state: self.recorder_state,
            active_game: self.active_game.clone(),
            game_in_foreground: self.game_in_foreground,
            capture_target: self.capture_target.clone(),
            privacy_mode_active: self.privacy_mode,
            buffer: BufferStatus {
                // Capture always writes rolling segments to disk.
                mode: BufferMode::CrashSafeDisk,
                buffered_secs: stats.buffered_secs,
                target_secs: self.config.buffer.duration_secs,
                memory_bytes: 0,
                disk_bytes: stats.total_bytes,
            },
            health: HealthSnapshot {
                dropped_frames: delivery.dropped,
                duplicated_frames: delivery.duplicated,
                capture_stalled: delivery.stalled,
                fps_measured: delivery.fps.is_some(),
                avg_fps: delivery.fps.unwrap_or_default(),
                encoder_load_pct: None,
                active_encoder: active_enc,
                active_codec,
                on_battery: self.on_battery_cached,
                sleep_guard_active: self.sleep_guard.as_ref().is_some_and(SleepGuard::is_active),
                silent_mic_warning: !self.privacy_mode
                    && delivery.fps.is_some()
                    && crate::audio_feed::mic_missing(),
            },
            gpu: self.gpu.clone(),
            competing_recorders: self.competing_recorders.clone(),
            clips_saved: CLIPS_SAVED.load(Ordering::Relaxed),
            recovered_clips: RECOVERED.load(Ordering::Relaxed),
            voice_trigger: self
                .wake_listener
                .as_ref()
                .map(|w| {
                    if self.privacy_mode {
                        format!("Mic is muted — unmute to listen for \"{}\".", w.phrase)
                    } else if !self.replay_enabled {
                        format!("Turn Instant Replay on to listen for \"{}\".", w.phrase)
                    } else {
                        w.status_note()
                    }
                })
                .or_else(|| self.voice_trigger_note.clone()),
            replay_enabled: self.replay_enabled,
            saving_replay: SAVING_IN_FLIGHT.load(Ordering::Acquire) > 0,
            screen_permission_missing: {
                #[cfg(target_os = "macos")]
                {
                    !truongclips_platform_mac::has_screen_recording_permission()
                }
                #[cfg(not(target_os = "macos"))]
                {
                    false
                }
            },
        }
    }
}

fn path_occupied(path: &std::path::Path) -> bool {
    // Use symlink_metadata so even dangling symlinks AND preserved `.session.mkv` siblings are
    // treated as occupied (never overwritten by Save Replay or a new full-session recording).
    std::fs::symlink_metadata(path).is_ok()
        || std::fs::symlink_metadata(path.with_extension("session.mkv")).is_ok()
}

struct DestReservation {
    path: PathBuf,
    reserved: Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
}

impl Drop for DestReservation {
    fn drop(&mut self) {
        if let Ok(mut set) = self.reserved.lock() {
            set.remove(&self.path);
        }
    }
}

fn reserve_unique_dest_path(
    mut path: PathBuf,
    reserved: &Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
) -> DestReservation {
    let mut set = reserved.lock().unwrap_or_else(|e| e.into_inner());
    let chosen = if !set.contains(&path) && !path_occupied(&path) {
        path
    } else {
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("clip")
            .to_string();
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mp4")
            .to_string();
        let mut picked = None;
        for idx in 1..=999 {
            path.set_file_name(format!("{stem}_{idx}.{ext}"));
            if !set.contains(&path) && !path_occupied(&path) {
                picked = Some(path.clone());
                break;
            }
        }
        picked.unwrap_or_else(|| {
            let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos();
            path.set_file_name(format!("{stem}_{}_{}.{ext}", nanos, seq));
            path
        })
    };
    set.insert(chosen.clone());
    DestReservation {
        path: chosen,
        reserved: Arc::clone(reserved),
    }
}

type BookmarkRows = Vec<(i64, String, String, i64)>;

fn persist_pending(
    dir: &std::path::Path,
    clip: &NewClip,
    rows: &BookmarkRows,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let id = format!(
        "{}-{}-{}",
        Local::now().timestamp_micros(),
        std::process::id(),
        SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.join(format!("{id}.part"));
    std::fs::write(&tmp, serde_json::to_vec(&(clip, rows))?)?;
    std::fs::rename(tmp, dir.join(format!("{id}.json")))
}

// Idempotent even if the daemon exited between committing the row and deleting the receipt.
fn retry_pending(
    dir: &std::path::Path,
    db_path: &std::path::Path,
    pending: &mut std::collections::HashSet<String>,
) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut added = 0;
    let mut busy = false;
    for entry in entries
        .flatten()
        .filter(|e| e.path().extension().is_some_and(|ext| ext == "json"))
    {
        if !entry.file_type().is_ok_and(|ft| ft.is_file()) {
            continue;
        }
        let Ok(bytes) = std::fs::read(entry.path()) else {
            continue;
        };
        let Ok((clip, rows)) = serde_json::from_slice::<(NewClip, BookmarkRows)>(&bytes) else {
            continue;
        };
        let path = std::path::Path::new(&clip.file_path);
        if !std::fs::symlink_metadata(path)
            .is_ok_and(|m| m.is_file() && m.len() as i64 == clip.file_size_bytes)
        {
            continue;
        }
        pending.insert(truongclips_core::db::clip_path_key(&clip.file_path));
        if busy || added >= 8 {
            continue;
        }
        let Ok(row) = Database::open_for_capture(db_path)
            .and_then(|db| db.insert_clip_with_bookmarks(&clip, &rows))
        else {
            busy = true;
            continue;
        };
        let _ = std::fs::remove_file(entry.path());
        if row.is_some() {
            added += 1;
        }
    }
    added
}

#[allow(clippy::too_many_arguments)]
fn index_saved_clip_detached(
    path: &std::path::Path,
    game_name: &str,
    default_width: u32,
    default_height: u32,
    default_fps: u32,
    delivery: Delivery,
    bookmarks: Vec<PendingBookmark>,
    saved_at: Instant,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    let detector = platform_detector();
    let drive_uuid = detector
        .resolve_volume_for_path(path)
        .ok()
        .flatten()
        .map(|v| v.drive_uuid);

    let probed = truongclips_media::probe_clip_cancellable(path, cancel).ok();
    let size = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
    let duration_ms = probed.as_ref().map_or(0, |p| p.duration_ms);
    let now_ts = Local::now().timestamp();
    let new_clip = NewClip {
        file_path: normalize_clip_path(path),
        drive_uuid,
        game_name: game_name.to_string(),
        session_id: Some(format!("session-{}", Local::now().format("%Y%m%d"))),
        created_at: now_ts,
        duration_ms,
        width: probed.as_ref().map_or(default_width as i32, |p| p.width),
        height: probed.as_ref().map_or(default_height as i32, |p| p.height),
        fps: probed.as_ref().map_or(f64::from(default_fps), |p| p.fps),
        codec: probed
            .as_ref()
            .map_or_else(|| "h264".into(), |p| p.codec.clone()),
        is_hdr: probed.as_ref().is_some_and(|p| p.is_hdr),
        file_size_bytes: size,
        tracks_json: probed
            .as_ref()
            .and_then(|p| serde_json::to_string(&p.tracks).ok())
            .unwrap_or_else(|| "[]".into()),
        health_json: serde_json::json!({
            "dropped_frames": delivery.dropped,
            "duplicated_frames": delivery.duplicated,
            "avg_fps": delivery.fps,
            "stalled": delivery.stalled,
        })
        .to_string(),
    };

    let mut bm_rows: Vec<(i64, String, String, i64)> = Vec::new();
    for bm in bookmarks {
        let age_ms = saved_at
            .saturating_duration_since(bm.dropped_at)
            .as_millis() as i64;
        if duration_ms > 0 && age_ms > duration_ms {
            continue;
        }
        let ts_ms = if duration_ms > 0 {
            (duration_ms - age_ms).max(0)
        } else {
            0
        };
        let safe_source = if bm.source == "voice" {
            "voice".to_string()
        } else {
            "manual".to_string()
        };
        bm_rows.push((ts_ms, bm.note, safe_source, now_ts));
    }

    match Database::open_for_capture(&default_db_path())
        .and_then(|db| db.insert_clip_with_bookmarks(&new_clip, &bm_rows))
    {
        Ok(row) => {
            if row.is_some() {
                CLIPS_SAVED.fetch_add(1, Ordering::Relaxed);
            }
            Ok(())
        }
        Err(err) => {
            warn!("Library update delayed for '{}': {err}", path.display());
            let detail = match persist_pending(
                &default_data_dir().join("pending-clips"),
                &new_clip,
                &bm_rows,
            ) {
                Ok(()) => "The library will retry automatically.",
                Err(e) => {
                    warn!("Could not queue library update: {e}");
                    "Import the file from its folder."
                }
            };
            Err(format!("File saved to {}. {detail}", path.display()))
        }
    }
}

// Only recognize the recorder's default filename, never arbitrary videos,
// exports, renamed clips, or links in a user-selected output directory.
fn dvr_name(name: &str) -> Option<(&str, chrono::NaiveDateTime)> {
    let stem = name.strip_suffix(".DVR.mp4")?;
    let (left, time) = stem.rsplit_once(" - ")?;
    let (game, date) = left.rsplit_once(' ')?;
    if game.is_empty() || date.len() != 10 || time.len() != 11 {
        return None;
    }
    let at =
        chrono::NaiveDateTime::parse_from_str(&format!("{date} {time}"), "%Y.%m.%d %H.%M.%S%.f")
            .ok()?;
    Some((game, at))
}

static RECOVERED: AtomicU64 = AtomicU64::new(0);
// A single idle scan per output folder. Keep the unprocessed tail across
// batches and pauses. Only consider files predating this daemon instance.
struct RecoveryScan {
    started: std::time::SystemTime,
    root: Option<PathBuf>,
    work: Vec<PathBuf>,
    published: std::collections::HashSet<PathBuf>,
}
impl RecoveryScan {
    fn new() -> Self {
        Self {
            started: std::time::SystemTime::now(),
            root: None,
            work: Vec::new(),
            published: Default::default(),
        }
    }

    fn discover(
        &mut self,
        root: &std::path::Path,
        db: &Database,
        pending: &std::collections::HashSet<String>,
        cancel: &AtomicBool,
    ) {
        use truongclips_core::db::clip_path_key;
        if !std::fs::symlink_metadata(root).is_ok_and(|m| m.is_dir()) {
            return;
        }
        let Ok(known) = db.all_clip_path_keys() else {
            return;
        };
        let mut dirs = vec![root.to_owned()];
        let mut work = Vec::new();
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else {
                if dir == root {
                    return;
                }
                continue;
            };
            for entry in entries.flatten() {
                if cancel.load(Ordering::Acquire) {
                    return;
                }
                let Ok(kind) = entry.file_type() else {
                    continue;
                };
                if kind.is_dir() && dir == root {
                    dirs.push(entry.path());
                    continue;
                }
                if !kind.is_file() {
                    continue;
                }
                let path = entry.path();
                let Some(name) = path.file_name().and_then(|s| s.to_str()) else {
                    continue;
                };
                if !name.ends_with(".session.mkv") && dvr_name(name).is_none() {
                    continue;
                }
                let key = clip_path_key(&path.to_string_lossy());
                if known.contains(&key) || pending.contains(&key) {
                    continue;
                }
                if entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .is_ok_and(|t| t < self.started)
                {
                    work.push(path);
                }
            }
        }
        self.root = Some(root.to_owned());
        self.work = work;
    }

    fn batch(
        &mut self,
        root: &std::path::Path,
        db_path: &std::path::Path,
        pending: &std::collections::HashSet<String>,
        cancel: &AtomicBool,
    ) -> u64 {
        if cancel.load(Ordering::Acquire) {
            return 0;
        }
        if self.root.as_deref() == Some(root) && self.work.is_empty() {
            return 0;
        }
        let Ok(db) = Database::open_for_capture(db_path) else {
            return 0;
        };
        if self.root.as_deref() != Some(root) {
            self.discover(root, &db, pending, cancel);
            if self.root.as_deref() != Some(root) {
                return 0;
            }
        }
        let mut added = 0;
        for _ in 0..16 {
            if cancel.load(Ordering::Acquire) {
                break;
            }
            let Some(source) = self.work.pop() else { break };
            let Some(name) = source.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let Ok(meta) = std::fs::symlink_metadata(&source) else {
                continue;
            };
            if !meta.is_file()
                || (!self.published.contains(&source)
                    && !meta.modified().is_ok_and(|t| t < self.started))
            {
                continue;
            }
            let path = match name.strip_suffix(".session.mkv") {
                Some(stem) => source.with_file_name(format!("{stem}.mp4")),
                None => source.clone(),
            };
            let key = truongclips_core::db::clip_path_key(&path.to_string_lossy());
            if pending.contains(&key) {
                continue;
            }
            if path != source {
                if std::fs::symlink_metadata(&path).is_ok()
                    || !matches!(db.find_clip_id_by_path(&path.to_string_lossy()), Ok(None))
                {
                    continue;
                }
                if let Err(e) =
                    crate::capture_engine::recover_interrupted_session(&source, &path, cancel)
                {
                    if cancel.load(Ordering::Acquire) {
                        self.work.push(source);
                        break;
                    }
                    warn!("Session recovery left the original in place: {e}");
                    continue;
                }
                self.published.insert(path.clone());
            }
            let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let (game, stamp) = dvr_name(name).unwrap_or_else(|| {
                let time: chrono::DateTime<Local> = meta.modified().unwrap_or(self.started).into();
                let game = path
                    .parent()
                    .filter(|dir| *dir != root)
                    .and_then(|p| p.file_name()?.to_str())
                    .unwrap_or("Desktop");
                (game, time.naive_local())
            });
            let Ok(p) = truongclips_media::probe_clip_cancellable(&path, Some(cancel)) else {
                if cancel.load(Ordering::Acquire) {
                    self.work.push(path);
                    break;
                }
                continue;
            };
            if p.width <= 0 || p.duration_ms <= 0 {
                continue;
            }
            let clip = NewClip {
                file_path: normalize_clip_path(&path),
                game_name: game.into(),
                drive_uuid: None,
                created_at: stamp
                    .and_local_timezone(Local)
                    .earliest()
                    .unwrap_or_else(Local::now)
                    .timestamp(),
                session_id: Some(format!("session-{}", stamp.format("%Y%m%d"))),
                duration_ms: p.duration_ms,
                width: p.width,
                height: p.height,
                fps: p.fps,
                codec: p.codec,
                is_hdr: p.is_hdr,
                file_size_bytes: p.file_size_bytes,
                tracks_json: serde_json::to_string(&p.tracks).unwrap_or_default(),
                health_json: "{}".into(),
            };

            match db.insert_clip_ignore_duplicate(&clip) {
                Ok(Some(_)) => added += 1,
                Ok(None) => {}
                Err(_) => {
                    self.work.push(path);
                    break;
                }
            }
        }
        added
    }
}

async fn run_watcher_cycle(state: &Arc<RwLock<DaemonState>>, focus_only: bool) {
    let (output_dir, ring_dir, do_slow_poll) = {
        let guard = state.read().await;
        if guard.shutting_down {
            return;
        }
        let slow = !focus_only
            && guard
                .last_slow_poll
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(10));
        (
            guard.config.output_dir.clone(),
            guard.capture.ring_dir().to_path_buf(),
            slow,
        )
    };

    // Execute all potentially blocking OS probes off the Tokio runtime and without holding any lock!
    // Disk free-space queries run on the 10 s slow poll (instead of every 2 s) so sleeping external
    // USB HDDs aren't constantly spun up and a stalled mapped drive can't stall the 2 s watchdog.
    let mut probe = tokio::task::spawn_blocking(move || {
        let detector = platform_detector();
        let (volume, cache_volume, slow_poll) = if do_slow_poll {
            let vol = detector.resolve_volume_for_path(&output_dir).ok().flatten();
            let cache_vol = detector
                .resolve_volume_for_path(&ring_dir)
                .ok()
                .flatten()
                .filter(|cache| {
                    vol.as_ref()
                        .is_none_or(|out| out.mount_point != cache.mount_point)
                });
            let on_batt = is_on_battery();
            let recorders = detector
                .detect_competing_recorders()
                .unwrap_or_default()
                .into_iter()
                .map(|r| CompetingRecorderSummary {
                    name: r.name,
                    process_name: r.process_name,
                    pid: r.pid,
                })
                .collect();
            let monitors = detector.list_monitors().unwrap_or_default();
            (vol, cache_vol, Some((on_batt, recorders, monitors)))
        } else {
            (None, None, None)
        };
        WatcherProbeResult {
            fg: detector.foreground_app().ok().flatten(),
            volume,
            cache_volume,
            slow_poll,
        }
    });
    // A slow volume (including a disconnected output drive) must not queue
    // privacy events behind a free-space check. Keep a single slow poll alive.
    let mut interrupted = false;
    loop {
        tokio::select! {
            result=&mut probe=>{
                let Ok(mut data)=result else{return};
                if interrupted {
                    data.fg=tokio::task::spawn_blocking(||platform_detector().foreground_app().ok().flatten()).await.ok().flatten();
                }
                apply_watcher_result(state,data).await;
                break;
            }
            _=crate::hotkeys::FOCUS_CHANGED.notified(), if do_slow_poll=>{
                interrupted=true;
                let fg=tokio::task::spawn_blocking(||platform_detector().foreground_app().ok().flatten()).await.ok().flatten();
                apply_watcher_result(state,WatcherProbeResult{fg,volume:None,cache_volume:None,slow_poll:None}).await;
            }
        }
    }
}

async fn apply_watcher_result(state: &Arc<RwLock<DaemonState>>, probe: WatcherProbeResult) {
    let (mut effects, watcher_job, watcher_fin, cancel_remux) = {
        let mut guard = state.write().await;
        if guard.shutting_down {
            return;
        }
        let eff = guard.apply_watcher_probe(probe);
        let has_side_effects = !eff.ring_children_to_stop.is_empty()
            || eff.orphaned_ring_child.is_some()
            || eff.sleep_guard_to_drop.is_some()
            || eff.session_to_finalize.is_some()
            || eff.crashed_session_to_salvage.is_some();
        let job_guard = if has_side_effects {
            Some(JobGuard::acquire(&guard.in_flight_jobs))
        } else {
            None
        };
        let fin_guard =
            if eff.session_to_finalize.is_some() || eff.crashed_session_to_salvage.is_some() {
                Some(AtomicFlagGuard::acquire(&guard.session_finalizing))
            } else {
                None
            };
        (eff, job_guard, fin_guard, Arc::clone(&guard.cancel_remux))
    };

    if watcher_job.is_none() {
        return;
    }
    // Keep listening for privacy events while old workers flush or large sessions
    // remux. Job guards still keep shutdown and macOS capture restart serialized.
    tokio::spawn(async move {
        let _guards = (watcher_job, watcher_fin);
        // Signal the session before waiting for the replay process to drain.
        if let Some((child, _, _, _)) = effects.session_to_finalize.as_mut() {
            if let Some(mut input) = child.stdin.take() {
                use std::io::Write;
                let _ = input.write_all(b"q\n");
            }
        }
        // Stop detached FFmpeg children, drop SleepGuard, or finalize/salvage recordings off-lock.
        if !effects.ring_children_to_stop.is_empty()
            || effects.orphaned_ring_child.is_some()
            || effects.sleep_guard_to_drop.is_some()
        {
            let children = effects.ring_children_to_stop;
            let c2 = effects.orphaned_ring_child;
            let sg = effects.sleep_guard_to_drop;
            let _ = tokio::task::spawn_blocking(move || {
                for child in children {
                    child.stop_blocking();
                }
                if let Some(child) = c2 {
                    child.stop_blocking();
                }
                drop(sg);
            })
            .await;
        }
        let mut bookmarks_opt = Some(effects.bookmarks);
        let mut session_res_opt = effects.session_dest_reservation;
        let saved_at = effects.saved_at;
        if let Some(session_handle) = effects.session_to_finalize {
            let (w, h, fps, delivery) = effects.meta;
            let bms = bookmarks_opt.take().unwrap_or_default();
            let res_guard = session_res_opt.take();
            let cancel_flag = Arc::clone(&cancel_remux);
            let _ = tokio::task::spawn_blocking(move || {
                let _dest_res = res_guard;
                if let Ok(Some((dest, game))) =
                    finalize_session_recording(session_handle, Some(&cancel_flag))
                {
                    let _ = index_saved_clip_detached(
                        &dest,
                        &game,
                        w,
                        h,
                        fps,
                        delivery,
                        bms,
                        saved_at,
                        Some(&cancel_flag),
                    );
                }
            })
            .await;
        }
        if let Some((fatal_child, temp_mkv, dest_mp4, game)) = effects.crashed_session_to_salvage {
            let (w, h, fps, delivery) = effects.meta;
            let bms = bookmarks_opt.take().unwrap_or_default();
            let res_guard = session_res_opt.take();
            let cancel_flag = Arc::clone(&cancel_remux);
            let _ = tokio::task::spawn_blocking(move || {
                let _dest_res = res_guard;
                if let Some(child) = fatal_child {
                    stop_child_blocking(child);
                }
                if let Ok(Some((dest, g))) =
                    salvage_session_mkv(temp_mkv, dest_mp4, game, Some(&cancel_flag))
                {
                    let _ = index_saved_clip_detached(
                        &dest,
                        &g,
                        w,
                        h,
                        fps,
                        delivery,
                        bms,
                        saved_at,
                        Some(&cancel_flag),
                    );
                }
            })
            .await;
        }
    });
}

async fn save_replay_inner(
    state: &Arc<RwLock<DaemonState>>,
    tag: Option<String>,
    target_cutoff_at: Option<Instant>,
) -> (IpcResponse, bool) {
    let saved_at = target_cutoff_at.unwrap_or_else(Instant::now);
    let (snap, _job, cancel_remux) = {
        let guard = state.read().await;
        if guard.shutting_down {
            return (
                IpcResponse::Error {
                    code: "shutting_down".into(),
                    message: "The recorder is restarting. Try again in a moment.".into(),
                },
                false,
            );
        }
        let stats = guard.capture.ring_stats();
        if !guard.replay_enabled {
            guard.play_chime(ChimeKind::Warning);
            return (
                IpcResponse::Error {
                    code: "replay_disabled".into(),
                    message: "Instant Replay is turned off. Turn it on in the Recorder tab to capture clips.".into(),
                },
                false,
            );
        }
        if guard.should_pause_ring() || guard.capture.is_paused() {
            return (
                IpcResponse::Error {
                    code: "replay_paused".into(),
                    message: "Instant Replay is paused. Resume capture before saving.".into(),
                },
                false,
            );
        }
        if stats.segment_count == 0 {
            guard.play_chime(ChimeKind::Warning);
            #[cfg(target_os = "macos")]
            if !truongclips_platform_mac::has_screen_recording_permission() {
                return (
                    IpcResponse::Error {
                        code: "screen_permission_missing".into(),
                        message: "Screen Recording permission is needed. Open Settings > Mac Permissions to allow TruongClips, then restart the app.".into(),
                    },
                    false,
                );
            }
            return (
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: "Nothing recorded yet. Try again in a few seconds.".into(),
                },
                false,
            );
        }
        // Acquire `JobGuard` while still holding the read lock so `QuiesceForUpdate`
        // cannot observe `in_flight_jobs == 0` between the shutdown check and job start.
        (
            guard.capture.remux_snapshot(),
            JobGuard::acquire(&guard.in_flight_jobs),
            Arc::clone(&guard.cancel_remux),
        )
    };
    let _saving_guard = SavingInFlightGuard::acquire();

    let active_codec = snap.active_codec;
    let fallback_seg_secs = f64::from(snap.segment_secs.max(1));
    let window_secs = snap.max_duration_secs;
    let target_media_end_secs = snap
        .media_clock_origin
        .filter(|origin| saved_at > *origin)
        .map(|origin| saved_at.duration_since(origin).as_secs_f64());
    // Stage finalized segments completely off-lock in `spawn_blocking` BEFORE draining bookmarks!
    let staged_res = tokio::task::spawn_blocking(move || {
        stage_remux_segments_with_timing(&snap, true, None, target_media_end_secs)
    })
    .await;
    let (stage_dir, segments, trim_tail_secs) = match staged_res {
        Ok(Ok(staged)) => {
            let trim_tail = match (target_media_end_secs, staged.last_segment_media_end_secs) {
                (Some(target), Some(seg_end)) if seg_end > target => Some(seg_end - target),
                _ => None,
            };
            (staged.stage_dir, staged.segments, trim_tail)
        }
        Ok(Err(err)) => {
            state.read().await.play_chime(ChimeKind::Warning);
            return (
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: err,
                },
                false,
            );
        }
        Err(err) => {
            state.read().await.play_chime(ChimeKind::Warning);
            return (
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: err.to_string(),
                },
                false,
            );
        }
    };

    let (raw_dest, reserved, game, w, h, fps, delivery, bookmarks) = {
        let mut guard = state.write().await;
        if guard.shutting_down {
            let _ = std::fs::remove_dir_all(&stage_dir);
            return (
                IpcResponse::Error {
                    code: "shutting_down".into(),
                    message: "The recorder is restarting. Try again in a moment.".into(),
                },
                false,
            );
        }
        guard.saved_replay_count += 1;
        let game = guard
            .active_game
            .clone()
            .unwrap_or_else(|| "Desktop".to_string());
        let mut ctx = NamingContext::new(&game, Local::now());
        ctx.tag = tag;
        let raw_dest = render_clip_path(
            &guard.config.output_dir,
            guard.config.nvidia_folder_structure,
            &guard.config.naming_template,
            &ctx,
        );
        let (bookmarks, later): (Vec<_>, Vec<_>) = guard
            .pending_bookmarks
            .drain(..)
            .partition(|b| b.dropped_at <= saved_at);
        guard.pending_bookmarks.extend(later);
        let reserved = Arc::clone(&guard.reserved_dest_paths);
        (
            raw_dest,
            reserved,
            game,
            guard.config.recording.width,
            guard.config.recording.height,
            guard.config.recording.fps,
            guard.capture.replay_health(),
            bookmarks,
        )
    };

    let game_for_task = game.clone();
    let bookmarks_backup = bookmarks.clone();
    // Pin each replay's segments before waiting. Concurrent voice, shortcut and UI
    // saves must not multiply the disk bandwidth or move a queued replay's cutoff.
    static REPLAY_WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _writer = REPLAY_WRITER.lock().await;
    let res = tokio::task::spawn_blocking(move || {
        let dest_reservation = reserve_unique_dest_path(raw_dest, &reserved);
        let dest = dest_reservation.path.clone();
        let count = remux_staged_segments_to_mp4_with_tail_trim(
            &stage_dir,
            &segments,
            &dest,
            active_codec,
            trim_tail_secs,
            Some(window_secs),
            fallback_seg_secs,
            Some(&cancel_remux),
        )?;
        let indexed = index_saved_clip_detached(
            &dest,
            &game_for_task,
            w,
            h,
            fps,
            delivery,
            bookmarks,
            saved_at,
            Some(&cancel_remux),
        );
        Ok::<_, String>((dest, count, indexed))
    })
    .await;

    match res {
        Ok(Ok((_, _, Err(message)))) => {
            state.read().await.play_chime(ChimeKind::Warning);
            (
                IpcResponse::Error {
                    code: "library_pending".into(),
                    message,
                },
                false,
            )
        }
        Ok(Ok((dest, _, Ok(())))) => {
            state.read().await.play_chime(ChimeKind::ReplaySaved);
            (
                IpcResponse::Ack {
                    message: format!(
                        "Replay saved: {}",
                        dest.file_name().map_or_else(
                            || dest.display().to_string(),
                            |n| n.to_string_lossy().into_owned()
                        )
                    ),
                },
                false,
            )
        }
        Ok(Err(err)) => {
            // Restore drained bookmarks if remux failed so user doesn't lose them.
            {
                let mut guard = state.write().await;
                for bm in bookmarks_backup {
                    if guard.pending_bookmarks.len() < MAX_PENDING_BOOKMARKS {
                        guard.pending_bookmarks.push(bm);
                    }
                }
                guard.play_chime(ChimeKind::Warning);
            }
            (
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: err,
                },
                false,
            )
        }
        Err(err) => {
            {
                let mut guard = state.write().await;
                for bm in bookmarks_backup {
                    if guard.pending_bookmarks.len() < MAX_PENDING_BOOKMARKS {
                        guard.pending_bookmarks.push(bm);
                    }
                }
                guard.play_chime(ChimeKind::Warning);
            }
            (
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: err.to_string(),
                },
                false,
            )
        }
    }
}

async fn dispatch_request(
    state: &Arc<RwLock<DaemonState>>,
    request: IpcRequest,
) -> (IpcResponse, bool) {
    match request {
        IpcRequest::Ping { .. } => (
            IpcResponse::Pong {
                protocol_version: IPC_PROTOCOL_VERSION,
                daemon_version: DAEMON_BUILD_VERSION.to_string(),
                pid: std::process::id(),
            },
            false,
        ),
        IpcRequest::GetStatus => {
            let guard = state.read().await;
            (IpcResponse::Status(Box::new(guard.snapshot())), false)
        }
        IpcRequest::ListAudioDevices => {
            let items = tokio::task::spawn_blocking(platform_audio_devices)
                .await
                .unwrap_or_default();
            (IpcResponse::AudioDevices { items }, false)
        }
        IpcRequest::ListMonitors => {
            let res = tokio::task::spawn_blocking(|| platform_detector().list_monitors()).await;
            match res {
                Ok(Ok(list)) => {
                    {
                        let mut guard = state.write().await;
                        guard.monitors_cached = list.clone();
                    }
                    (
                        IpcResponse::Monitors {
                            items: list
                                .into_iter()
                                .map(|m| MonitorSummary {
                                    id: m.id,
                                    name: m.name,
                                    width: m.width,
                                    height: m.height,
                                    offset_x: m.offset_x,
                                    offset_y: m.offset_y,
                                    refresh_hz: m.refresh_hz,
                                    is_primary: m.is_primary,
                                })
                                .collect(),
                        },
                        false,
                    )
                }
                Ok(Err(e)) => (
                    IpcResponse::Error {
                        code: "list_monitors_failed".into(),
                        message: e.to_string(),
                    },
                    false,
                ),
                Err(e) => (
                    IpcResponse::Error {
                        code: "list_monitors_failed".into(),
                        message: e.to_string(),
                    },
                    false,
                ),
            }
        }
        IpcRequest::DetectCompetingRecorders => {
            let items = tokio::task::spawn_blocking(|| {
                platform_detector()
                    .detect_competing_recorders()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|r| CompetingRecorderSummary {
                        name: r.name,
                        process_name: r.process_name,
                        pid: r.pid,
                    })
                    .collect::<Vec<_>>()
            })
            .await
            .unwrap_or_default();
            {
                let mut guard = state.write().await;
                guard.competing_recorders = items.clone();
            }
            (IpcResponse::CompetingRecorders { items }, false)
        }
        IpcRequest::StopCompetingRecorder { pid } => {
            #[cfg(target_os = "windows")]
            {
                let res = tokio::task::spawn_blocking(move || {
                    truongclips_platform_win::WinAppDetector::stop_competing_recorder(pid)
                })
                .await;
                match res {
                    Ok(Ok(())) => {
                        state
                            .write()
                            .await
                            .competing_recorders
                            .retain(|r| r.pid != pid);
                        (
                            IpcResponse::Ack {
                                message: "Stopped the other recorder.".into(),
                            },
                            false,
                        )
                    }
                    Ok(Err(err)) => (
                        IpcResponse::Error {
                            code: "stop_recorder_failed".into(),
                            message: err.to_string(),
                        },
                        false,
                    ),
                    Err(err) => (
                        IpcResponse::Error {
                            code: "stop_recorder_failed".into(),
                            message: err.to_string(),
                        },
                        false,
                    ),
                }
            }
            #[cfg(target_os = "macos")]
            {
                let res = tokio::task::spawn_blocking(move || {
                    truongclips_platform_mac::MacAppDetector::stop_competing_recorder(pid)
                })
                .await;
                match res {
                    Ok(Ok(())) => {
                        state
                            .write()
                            .await
                            .competing_recorders
                            .retain(|r| r.pid != pid);
                        (
                            IpcResponse::Ack {
                                message: "Stopped the other recorder.".into(),
                            },
                            false,
                        )
                    }
                    Ok(Err(err)) => (
                        IpcResponse::Error {
                            code: "stop_recorder_failed".into(),
                            message: err.to_string(),
                        },
                        false,
                    ),
                    Err(err) => (
                        IpcResponse::Error {
                            code: "stop_recorder_failed".into(),
                            message: err.to_string(),
                        },
                        false,
                    ),
                }
            }
            #[cfg(not(any(target_os = "windows", target_os = "macos")))]
            {
                let _ = pid;
                (
                    IpcResponse::Ack {
                        message: "Not supported on this platform.".into(),
                    },
                    false,
                )
            }
        }
        IpcRequest::ReloadConfig => {
            let (cfg_path, _probe_job, cancel_probe) = {
                let guard = state.read().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                (
                    guard.config_path.clone(),
                    JobGuard::acquire(&guard.in_flight_jobs),
                    Arc::clone(&guard.cancel_snapshots),
                )
            };
            let loaded = tokio::task::spawn_blocking(move || {
                let cfg = AppConfig::load_or_default(&cfg_path);
                let mons = platform_detector().list_monitors().unwrap_or_default();
                let preprobed = cfg
                    .as_ref()
                    .map(|c| {
                        probe_capture_devices(&c.recording.capture_target, Some(&cancel_probe))
                    })
                    .unwrap_or_default();
                (cfg, mons, preprobed)
            })
            .await;
            let Ok((Ok(cfg), mons, preprobed)) = loaded else {
                let msg = match loaded {
                    Ok((Err(e), _, _)) => e.to_string(),
                    Err(e) => e.to_string(),
                    _ => "Config reload failed".into(),
                };
                return (
                    IpcResponse::Error {
                        code: "config_reload_failed".into(),
                        message: msg,
                    },
                    false,
                );
            };
            let (prev_child, paused_child, _stop_job) = {
                let mut guard = state.write().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                guard.privacy_mode = cfg.audio.privacy_mode_active;
                guard.replay_enabled = cfg.buffer.enabled;
                crate::audio_feed::set_mic_muted(guard.privacy_mode);
                crate::audio_feed::set_mic_device_id(cfg.audio.mic_device_id.clone());
                crate::audio_feed::set_voice_apps(cfg.audio.voice_apps.clone());
                guard.capture_target = cfg.recording.capture_target.clone();
                guard.monitors_cached = mons;
                if let Some(ref hk) = guard.hotkey_controller {
                    hk.reload(cfg.hotkeys.clone());
                }
                let gpu = guard.gpu.clone();
                let mons_cached = guard.monitors_cached.clone();
                let ring_dir = effective_ring_dir(&guard.cache_dir, &cfg);
                let prev =
                    guard
                        .capture
                        .reconfigure(ring_dir, &cfg, &gpu, &mons_cached, &preprobed);
                let should_pause = guard.should_pause_ring();
                let paused_child = guard.capture.set_paused(should_pause);
                if !guard.replay_enabled && guard.recorder_state != RecorderState::RecordingSession
                {
                    guard.recorder_state = RecorderState::Idle;
                } else if guard.replay_enabled && guard.recorder_state == RecorderState::Idle {
                    guard.recorder_state = RecorderState::Buffering;
                }
                guard.config = cfg;
                guard.apply_wake_word();
                let job = (prev.is_some() || paused_child.is_some())
                    .then(|| JobGuard::acquire(&guard.in_flight_jobs));
                (prev, paused_child, job)
            };
            if prev_child.is_some() || paused_child.is_some() {
                let _ = tokio::task::spawn_blocking(move || {
                    if let Some(child) = prev_child {
                        child.stop_blocking();
                    }
                    if let Some(child) = paused_child {
                        child.stop_blocking();
                    }
                })
                .await;
                let mut guard = state.write().await;
                if !guard.shutting_down {
                    let _ = guard.tick_capture();
                }
            }
            (
                IpcResponse::Ack {
                    message: "Configuration reloaded.".into(),
                },
                false,
            )
        }
        IpcRequest::SetReplayEnabled { enabled } => {
            let (detached_child, _stop_job, config_path) = {
                let mut guard = state.write().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                guard.replay_enabled = enabled;
                guard.config.buffer.enabled = enabled;
                let should_pause = guard.should_pause_ring();
                let detached = guard.capture.set_paused(should_pause);
                if !enabled {
                    if guard.recorder_state != RecorderState::RecordingSession {
                        guard.recorder_state = RecorderState::Idle;
                    }
                } else if !guard.low_disk_paused
                    && !guard.sensitive_paused
                    && guard.recorder_state != RecorderState::RecordingSession
                {
                    guard.recorder_state = RecorderState::Buffering;
                }
                let job = detached
                    .as_ref()
                    .map(|_| JobGuard::acquire(&guard.in_flight_jobs));
                guard.play_chime(if enabled {
                    ChimeKind::ReplayEnabled
                } else {
                    ChimeKind::ReplayDisabled
                });
                (detached, job, guard.config_path.clone())
            };
            let _ = tokio::task::spawn_blocking(move || {
                persist_config_change(&config_path, |c| c.buffer.enabled = enabled);
                if let Some(child) = detached_child {
                    child.stop_blocking();
                }
            })
            .await;
            if enabled {
                let mut guard = state.write().await;
                if !guard.shutting_down {
                    let _ = guard.tick_capture();
                }
            }
            (
                IpcResponse::Ack {
                    message: if enabled {
                        "Instant Replay turned on.".into()
                    } else {
                        "Instant Replay turned off.".into()
                    },
                },
                false,
            )
        }
        IpcRequest::SetPrivacyMode { enabled } => {
            let config_path = {
                let mut guard = state.write().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                // The mic feed goes silent right away; the capture keeps running, so the
                // replay buffer is kept.
                guard.privacy_mode = enabled;
                guard.config.audio.privacy_mode_active = enabled;
                crate::audio_feed::set_mic_muted(enabled);
                guard.play_chime(if enabled {
                    ChimeKind::MicMuted
                } else {
                    ChimeKind::MicUnmuted
                });
                guard.config_path.clone()
            };
            let _ = tokio::task::spawn_blocking(move || {
                persist_config_change(&config_path, |c| c.audio.privacy_mode_active = enabled)
            })
            .await;
            (
                IpcResponse::Ack {
                    message: if enabled {
                        "Mic muted. Your voice won't be in recordings.".into()
                    } else {
                        "Mic unmuted.".into()
                    },
                },
                false,
            )
        }
        IpcRequest::SetCaptureTarget { target } => {
            if let Err(msg) = validate_capture_target(&target) {
                return (
                    IpcResponse::Error {
                        code: "invalid_capture_target".into(),
                        message: msg,
                    },
                    false,
                );
            }
            let (_probe_job, cancel_probe) = {
                let guard = state.read().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                (
                    JobGuard::acquire(&guard.in_flight_jobs),
                    Arc::clone(&guard.cancel_snapshots),
                )
            };
            let probe_target = target.clone();
            let (mons, preprobed) = tokio::task::spawn_blocking(move || {
                let mons = platform_detector().list_monitors().unwrap_or_default();
                let preprobed = probe_capture_devices(&probe_target, Some(&cancel_probe));
                (mons, preprobed)
            })
            .await
            .unwrap_or_default();
            let prev_child = {
                let mut guard = state.write().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                guard.capture_target = target.clone();
                guard.config.recording.capture_target = target.clone();
                guard.monitors_cached = mons;
                let cfg = guard.config.clone();
                let gpu = guard.gpu.clone();
                let cached = guard.monitors_cached.clone();
                let ring_dir = effective_ring_dir(&guard.cache_dir, &cfg);
                let prev = guard
                    .capture
                    .reconfigure(ring_dir, &cfg, &gpu, &cached, &preprobed);
                let job = prev
                    .as_ref()
                    .map(|_| JobGuard::acquire(&guard.in_flight_jobs));
                (prev, job, guard.config_path.clone())
            };
            let (prev_child, _stop_job, config_path) = prev_child;
            let _ = tokio::task::spawn_blocking(move || {
                persist_config_change(&config_path, |c| c.recording.capture_target = target);
                if let Some(child) = prev_child {
                    child.stop_blocking();
                }
            })
            .await;
            {
                let mut guard = state.write().await;
                if !guard.shutting_down {
                    let _ = guard.tick_capture();
                }
            }
            (
                IpcResponse::Ack {
                    message: "Recording the screen you picked.".into(),
                },
                false,
            )
        }
        IpcRequest::DropBookmark { note, source } => {
            let mut guard = state.write().await;
            let trimmed_note: String = note.chars().take(MAX_BOOKMARK_NOTE_CHARS).collect();
            let safe_source = if source == "voice" {
                "voice".to_string()
            } else {
                "manual".to_string()
            };
            if guard.pending_bookmarks.len() >= MAX_PENDING_BOOKMARKS {
                guard.pending_bookmarks.remove(0);
            }
            guard.pending_bookmarks.push(PendingBookmark {
                dropped_at: Instant::now(),
                note: trimmed_note.clone(),
                source: safe_source,
            });
            guard.play_chime(ChimeKind::BookmarkDropped);
            (
                IpcResponse::Ack {
                    message: format!("Bookmark added: {trimmed_note}"),
                },
                false,
            )
        }
        IpcRequest::GetLiveBufferInfo => {
            let guard = state.read().await;
            let stats = guard.capture.ring_stats();
            (
                IpcResponse::LiveBuffer(LiveBufferInfo {
                    available: stats.segment_count > 0,
                    snapshot_path: None,
                    buffered_secs: stats.buffered_secs,
                    packet_count: stats.segment_count,
                }),
                false,
            )
        }
        IpcRequest::GetMacPermissions => {
            let data_dir = state.read().await.data_dir.clone();
            (
                IpcResponse::MacPermissions(platform_mac_permissions(&data_dir)),
                false,
            )
        }
        IpcRequest::TriggerSaveReplay { tag } => save_replay_inner(state, tag, None).await,
        IpcRequest::CreateLiveSnapshot => {
            let (snap_dir, snap, stats, _job, cancel_snapshots) = {
                let guard = state.read().await;
                if guard.shutting_down || guard.should_pause_ring() || guard.capture.is_paused() {
                    return (
                        IpcResponse::LiveBuffer(LiveBufferInfo {
                            available: false,
                            snapshot_path: None,
                            buffered_secs: 0.0,
                            packet_count: 0,
                        }),
                        false,
                    );
                }
                (
                    guard.cache_dir.join("live_snapshots"),
                    guard.capture.remux_snapshot(),
                    guard.capture.ring_stats(),
                    JobGuard::acquire(&guard.in_flight_jobs),
                    Arc::clone(&guard.cancel_snapshots),
                )
            };
            let res = tokio::task::spawn_blocking(move || {
                // Quick preview only needs the most recent ~20 seconds and the primary mixed audio
                // track so users can check if a moment is worth clipping in ~0.4-0.5s.
                let (stage_dir, segments, buffered_secs) =
                    stage_remux_segments_off_lock_limited(&snap, false, Some(20))?;
                let _ = std::fs::create_dir_all(&snap_dir);
                let snap_path = snap_dir.join("live_buffer_latest.mp4");
                let seq = SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed);
                let tmp_path = snap_dir.join(format!(
                    "live_buffer_latest.tmp.{}.{}.mp4",
                    std::process::id(),
                    seq
                ));
                let mut tmp_guard = TempFileGuard::new(tmp_path.clone());
                let count = remux_preview_segments_to_mp4(
                    &stage_dir,
                    &segments,
                    &tmp_path,
                    snap.active_codec,
                    Some(&cancel_snapshots),
                )?;
                if std::fs::rename(&tmp_path, &snap_path).is_err() {
                    let _ = std::fs::remove_file(&snap_path);
                    std::fs::rename(&tmp_path, &snap_path).map_err(|e| e.to_string())?;
                }
                tmp_guard.disarm();
                Ok::<(PathBuf, usize, f32), String>((snap_path, count, buffered_secs))
            })
            .await;

            match res {
                Ok(Ok((snap_path, count, buffered_secs))) => (
                    IpcResponse::LiveBuffer(LiveBufferInfo {
                        available: true,
                        snapshot_path: Some(snap_path.to_string_lossy().into_owned()),
                        buffered_secs,
                        packet_count: count,
                    }),
                    false,
                ),
                _ => (
                    IpcResponse::LiveBuffer(LiveBufferInfo {
                        available: false,
                        snapshot_path: None,
                        buffered_secs: stats.buffered_secs,
                        packet_count: stats.segment_count,
                    }),
                    false,
                ),
            }
        }
        IpcRequest::ToggleRecording => {
            let (already_recording, target, _probe_job, cancel_probe) = {
                let guard = state.read().await;
                if guard.shutting_down {
                    return (
                        IpcResponse::Error {
                            code: "shutting_down".into(),
                            message: "The recorder is restarting. Try again in a moment.".into(),
                        },
                        false,
                    );
                }
                (
                    guard.recorder_state == RecorderState::RecordingSession,
                    guard.capture_target.clone(),
                    JobGuard::acquire(&guard.in_flight_jobs),
                    Arc::clone(&guard.cancel_snapshots),
                )
            };
            let mut preprobed = if !already_recording {
                let c = Arc::clone(&cancel_probe);
                let t = target.clone();
                tokio::task::spawn_blocking(move || probe_capture_devices(&t, Some(&c)))
                    .await
                    .unwrap_or_default()
            } else {
                PreprobedCaptureDevices::default()
            };

            enum TogglePlan {
                Stop {
                    _job: JobGuard,
                    _fin_guard: AtomicFlagGuard,
                    handle: Option<(Child, PathBuf, PathBuf, String)>,
                    dest_res: Option<DestReservation>,
                    sleep_guard: Option<SleepGuard>,
                    w: u32,
                    h: u32,
                    fps: u32,
                    delivery: Delivery,
                    bookmarks: Vec<PendingBookmark>,
                    cancel_remux: Arc<AtomicBool>,
                },
                Start {
                    _job: JobGuard,
                    _start_guard: AtomicFlagGuard,
                    ring_child_to_stop: Option<DetachedRingChild>,
                    raw_dest: PathBuf,
                    reserved: Arc<std::sync::Mutex<std::collections::HashSet<PathBuf>>>,
                    game: String,
                    profile: Option<CaptureProfile>,
                    config: Box<AppConfig>,
                    gpu: GpuCapabilities,
                    monitors: Vec<MonitorInfo>,
                    preprobed: PreprobedCaptureDevices,
                },
            }

            let plan = loop {
                let reprobe_target = {
                    let mut guard = state.write().await;
                    if guard.shutting_down {
                        return (
                            IpcResponse::Error {
                                code: "shutting_down".into(),
                                message: "The recorder is restarting. Try again in a moment."
                                    .into(),
                            },
                            false,
                        );
                    }
                    if guard.recorder_state == RecorderState::RecordingSession {
                        guard.recorder_state = if guard.replay_enabled {
                            RecorderState::Buffering
                        } else {
                            RecorderState::Idle
                        };
                        let job_guard = JobGuard::acquire(&guard.in_flight_jobs);
                        let fin_guard = AtomicFlagGuard::acquire(&guard.session_finalizing);
                        let handle = guard.capture.take_session_recording();
                        let dest_res = guard.session_dest_reservation.take();
                        let sleep_guard = guard.sleep_guard.take();
                        let bookmarks: Vec<PendingBookmark> =
                            guard.pending_bookmarks.drain(..).collect();
                        let cancel_remux = Arc::clone(&guard.cancel_remux);
                        break TogglePlan::Stop {
                            _job: job_guard,
                            _fin_guard: fin_guard,
                            handle,
                            dest_res,
                            sleep_guard,
                            w: guard.config.recording.width,
                            h: guard.config.recording.height,
                            fps: guard.config.recording.fps,
                            delivery: guard.capture.session_health(),
                            bookmarks,
                            cancel_remux,
                        };
                    } else if !preprobed.is_populated() {
                        // Session exited between the read and write lock; probe off-lock so we
                        // never run `ffmpeg -list_devices` while holding `state.write().await`.
                        guard.capture_target.clone()
                    } else {
                        let Some(start_guard) =
                            AtomicFlagGuard::try_acquire(&guard.session_finalizing)
                        else {
                            return (
                                IpcResponse::Error {
                                    code: "session_busy".into(),
                                    message: "The last recording is still finishing. Try again in a moment."
                                        .into(),
                                },
                                false,
                            );
                        };
                        if guard.sensitive_paused {
                            return (
                                IpcResponse::Error {
                                    code: "private_window".into(),
                                    message: "Close the private window before recording.".into(),
                                },
                                false,
                            );
                        }
                        if guard.low_disk_paused {
                            guard.play_chime(ChimeKind::Warning);
                            return (
                                IpcResponse::Error {
                                    code: "low_disk".into(),
                                    message: "The disk is almost full. Free up space to record."
                                        .into(),
                                },
                                false,
                            );
                        }
                        let game = guard
                            .active_game
                            .clone()
                            .unwrap_or_else(|| "Desktop".to_string());
                        let mut ctx = NamingContext::new(&game, Local::now());
                        ctx.tag = Some("Session".into());
                        let raw_dest = render_clip_path(
                            &guard.config.output_dir,
                            guard.config.nvidia_folder_structure,
                            &guard.config.naming_template,
                            &ctx,
                        );
                        // On macOS, ScreenCaptureKit (`SLSDisplayStreamCreateProxying`) stalls when
                        // two AVFoundation screen captures from the same app bundle run at once;
                        // pause and release the ring capture before spawning the session recorder.
                        let profile = guard.capture.active_profile().cloned();
                        let ring_child_to_stop = if cfg!(target_os = "macos") {
                            guard.capture.set_paused(true)
                        } else {
                            None
                        };
                        break TogglePlan::Start {
                            _job: JobGuard::acquire(&guard.in_flight_jobs),
                            _start_guard: start_guard,
                            ring_child_to_stop,
                            raw_dest,
                            reserved: Arc::clone(&guard.reserved_dest_paths),
                            game,
                            profile,
                            config: Box::new(guard.config.clone()),
                            gpu: guard.gpu.clone(),
                            monitors: guard.monitors_cached.clone(),
                            preprobed,
                        };
                    }
                };
                let c = Arc::clone(&cancel_probe);
                preprobed = tokio::task::spawn_blocking(move || {
                    probe_capture_devices(&reprobe_target, Some(&c))
                })
                .await
                .unwrap_or_default();
            };
            drop(_probe_job);

            match plan {
                TogglePlan::Start {
                    _job,
                    _start_guard,
                    ring_child_to_stop,
                    raw_dest,
                    reserved,
                    game,
                    profile,
                    config,
                    gpu,
                    monitors,
                    preprobed,
                } => {
                    let mut start_guard = Some(_start_guard);
                    // Reserve unique path + stop conflicting macOS ring stream + spawn FFmpeg +
                    // acquire SleepGuard completely off-lock.
                    let prevent_sleep = config.daemon.prevent_sleep_while_active;
                    let spawned_res = tokio::task::spawn_blocking(move || {
                        if let Some(prev_ring) = ring_child_to_stop {
                            prev_ring.stop_blocking();
                        }
                        let dest_res = reserve_unique_dest_path(raw_dest, &reserved);
                        let handle = if cfg!(test) {
                            None
                        } else {
                            // The foreground may have changed while probing devices or
                            // releasing the macOS ring. Recheck before opening the screen.
                            if platform_detector()
                                .foreground_app()
                                .ok()
                                .flatten()
                                .is_some_and(|fg| private_window(&config, &fg))
                            {
                                return Err(
                                    "Close the private window before recording.".to_string()
                                );
                            }
                            Some(spawn_session_recording_off_lock(
                                dest_res.path.clone(),
                                game,
                                profile,
                                &config,
                                &gpu,
                                &monitors,
                                &preprobed,
                            )?)
                        };
                        let sleep_guard =
                            SleepGuard::acquire(prevent_sleep, "TruongClips active recording");
                        Ok::<_, String>((handle, dest_res, sleep_guard))
                    })
                    .await;

                    let (handle, dest_res, sleep_guard) = match spawned_res {
                        Ok(Ok(v)) => v,
                        Ok(Err(err)) => {
                            drop(start_guard.take());
                            {
                                let mut guard = state.write().await;
                                let should_pause = guard.should_pause_ring();
                                let _ = guard.capture.set_paused(should_pause);
                                guard.play_chime(ChimeKind::Warning);
                            }
                            return (
                                IpcResponse::Error {
                                    code: "session_start_failed".into(),
                                    message: err,
                                },
                                false,
                            );
                        }
                        Err(err) => {
                            drop(start_guard.take());
                            {
                                let mut guard = state.write().await;
                                let should_pause = guard.should_pause_ring();
                                let _ = guard.capture.set_paused(should_pause);
                                guard.play_chime(ChimeKind::Warning);
                            }
                            return (
                                IpcResponse::Error {
                                    code: "session_start_failed".into(),
                                    message: err.to_string(),
                                },
                                false,
                            );
                        }
                    };

                    let abort_payload = {
                        let mut guard = state.write().await;
                        if guard.shutting_down || guard.low_disk_paused || guard.sensitive_paused {
                            Some((
                                handle,
                                sleep_guard,
                                dest_res,
                                if guard.shutting_down {
                                    (
                                        "shutting_down",
                                        "The recorder is restarting. Try again in a moment.",
                                    )
                                } else if guard.sensitive_paused {
                                    ("private_window", "Recording stopped for a private window.")
                                } else {
                                    (
                                        "low_disk",
                                        "The disk is almost full. Free up space to record.",
                                    )
                                },
                            ))
                        } else if let Some(h) = handle {
                            if let Err(dup) = guard.capture.install_session_recording(h) {
                                Some((
                                    Some(*dup),
                                    sleep_guard,
                                    dest_res,
                                    (
                                        "session_start_failed",
                                        "A full-session recording is already active.",
                                    ),
                                ))
                            } else {
                                guard.recorder_state = RecorderState::RecordingSession;
                                guard.session_dest_reservation = Some(dest_res);
                                guard.sleep_guard = Some(sleep_guard);
                                guard.play_chime(ChimeKind::RecordingStarted);
                                drop(start_guard.take());
                                None
                            }
                        } else {
                            guard.recorder_state = RecorderState::RecordingSession;
                            guard.session_dest_reservation = Some(dest_res);
                            guard.sleep_guard = Some(sleep_guard);
                            guard.play_chime(ChimeKind::RecordingStarted);
                            drop(start_guard.take());
                            None
                        }
                    };

                    if let Some((handle_opt, sg, res_guard, (code, msg))) = abort_payload {
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Some((child, temp_mkv, _, _)) = handle_opt {
                                stop_child_blocking(child);
                                let _ = std::fs::remove_file(&temp_mkv);
                            }
                            drop(sg);
                            drop(res_guard);
                        })
                        .await;
                        drop(start_guard.take());
                        if cfg!(target_os = "macos") {
                            let mut guard = state.write().await;
                            let should_pause = guard.should_pause_ring();
                            let _ = guard.capture.set_paused(should_pause);
                        }
                        return (
                            IpcResponse::Error {
                                code: code.into(),
                                message: msg.into(),
                            },
                            false,
                        );
                    }

                    (
                        IpcResponse::Ack {
                            message: "Recording started.".into(),
                        },
                        false,
                    )
                }
                TogglePlan::Stop {
                    _job,
                    _fin_guard,
                    handle,
                    dest_res,
                    sleep_guard,
                    w,
                    h,
                    fps,
                    delivery,
                    bookmarks,
                    cancel_remux,
                } => {
                    let saved_at = Instant::now();
                    let resp = if let Some(handle) = handle {
                        let res = tokio::task::spawn_blocking(move || {
                            let _keep_awake = sleep_guard;
                            let _dest_res = dest_res;
                            let out = finalize_session_recording(handle, Some(&cancel_remux))?;
                            if let Some((ref dest, ref game)) = out {
                                index_saved_clip_detached(
                                    dest,
                                    game,
                                    w,
                                    h,
                                    fps,
                                    delivery,
                                    bookmarks,
                                    saved_at,
                                    Some(&cancel_remux),
                                )?;
                            }
                            Ok::<Option<(PathBuf, String)>, String>(out)
                        })
                        .await;
                        state.read().await.play_chime(ChimeKind::RecordingStopped);
                        match res {
                            Ok(Ok(Some((dest, _)))) => IpcResponse::Ack {
                                message: format!(
                                    "Recording saved: {}",
                                    dest.file_name().map_or_else(
                                        || dest.display().to_string(),
                                        |n| n.to_string_lossy().into_owned()
                                    )
                                ),
                            },
                            Ok(Ok(None)) => IpcResponse::Ack {
                                message: "Recording stopped.".into(),
                            },
                            Ok(Err(err)) => IpcResponse::Error {
                                code: "session_stop_failed".into(),
                                message: err,
                            },
                            Err(err) => IpcResponse::Error {
                                code: "session_stop_failed".into(),
                                message: err.to_string(),
                            },
                        }
                    } else {
                        drop(sleep_guard);
                        drop(dest_res);
                        state.read().await.play_chime(ChimeKind::RecordingStopped);
                        IpcResponse::Ack {
                            message: "Recording stopped.".into(),
                        }
                    };
                    drop(_fin_guard);
                    if cfg!(target_os = "macos") {
                        let mut guard = state.write().await;
                        if !guard.shutting_down {
                            let should_pause = guard.should_pause_ring();
                            let _ = guard.capture.set_paused(should_pause);
                            let _ = guard.tick_capture();
                        }
                    }
                    (resp, false)
                }
            }
        }
        IpcRequest::QuiesceForUpdate | IpcRequest::Shutdown => {
            let is_update = matches!(request, IpcRequest::QuiesceForUpdate);
            let saved_at = Instant::now();
            let (
                ring_child,
                session_handle,
                session_dest_res,
                sleep_guard,
                hk_controller,
                bookmarks,
                meta,
                in_flight,
                cancel_remux,
                cleanup_job,
            ) = {
                let mut guard = state.write().await;
                guard.shutting_down = true;
                guard.pause_recovery.store(true, Ordering::Release);
                guard.wake_listener = None;
                guard.cancel_snapshots.store(true, Ordering::Release);
                guard.recorder_state = RecorderState::Idle;
                let rc = guard.capture.set_paused(true);
                let sh = guard.capture.take_session_recording();
                let sr = guard.session_dest_reservation.take();
                let sg = guard.sleep_guard.take();
                let hk = guard.hotkey_controller.take();
                let bms: Vec<PendingBookmark> = if sh.is_some() {
                    guard.pending_bookmarks.drain(..).collect()
                } else {
                    Vec::new()
                };
                let meta = (
                    guard.config.recording.width,
                    guard.config.recording.height,
                    guard.config.recording.fps,
                    guard.capture.session_health(),
                );
                let inflight = Arc::clone(&guard.in_flight_jobs);
                let cancel_rmx = Arc::clone(&guard.cancel_remux);
                let cleanup_guard = JobGuard::acquire(&guard.in_flight_jobs);
                (
                    rc,
                    sh,
                    sr,
                    sg,
                    hk,
                    bms,
                    meta,
                    inflight,
                    cancel_rmx,
                    cleanup_guard,
                )
            };
            // Move `cleanup_job` inside the spawned teardown task so `in_flight` tracks `session_handle`
            // finalization under the same `drain_deadline` + `cancel_remux` timeout as other jobs.
            let cancel_for_cleanup = Arc::clone(&cancel_remux);
            let teardown_handle = tokio::task::spawn_blocking(move || {
                let _job = cleanup_job;
                let _dest_res = session_dest_res;
                if let Some(hk) = hk_controller {
                    hk.shutdown();
                }
                if let Some(c) = ring_child {
                    c.stop_blocking();
                }
                if let Some(sh) = session_handle {
                    let (w, h, fps, delivery) = meta;
                    if let Ok(Some((dest, game))) =
                        finalize_session_recording(sh, Some(&cancel_for_cleanup))
                    {
                        let _ = index_saved_clip_detached(
                            &dest,
                            &game,
                            w,
                            h,
                            fps,
                            delivery,
                            bookmarks,
                            saved_at,
                            Some(&cancel_for_cleanup),
                        );
                    }
                }
                drop(sleep_guard);
            });

            // Wait for our teardown AND any other in-flight remux/finalize/salvage tasks to drain.
            let drain_deadline = Instant::now() + Duration::from_secs(15);
            while in_flight.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            if in_flight.load(Ordering::Acquire) > 0 {
                cancel_remux.store(true, Ordering::Release);
                let force_deadline = Instant::now() + Duration::from_secs(2);
                while in_flight.load(Ordering::Acquire) > 0 && Instant::now() < force_deadline {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                }
                if is_update && in_flight.load(Ordering::Acquire) > 0 {
                    return (
                        IpcResponse::Error {
                            code: "quiesce_timeout".into(),
                            message: "A clip is still saving. Try the update again in a moment."
                                .into(),
                        },
                        true,
                    );
                }
            }
            if teardown_handle.is_finished() {
                let _ = teardown_handle.await;
            }
            (
                IpcResponse::Ack {
                    message: if is_update {
                        "Daemon quiesced and exiting cleanly for update.".into()
                    } else {
                        "Daemon shutting down.".into()
                    },
                },
                true,
            )
        }
    }
}

fn validate_capture_target(target: &CaptureTarget) -> Result<(), String> {
    match target {
        CaptureTarget::ActiveGameOrDisplay => Ok(()),
        CaptureTarget::Monitor { id, name } => {
            if id.trim().is_empty()
                || id.chars().count() > 256
                || id.chars().any(|c| c.is_control())
            {
                return Err("That screen isn't available.".into());
            }
            if name.trim().is_empty()
                || name.chars().count() > 256
                || name.chars().any(|c| c.is_control())
            {
                return Err("That screen isn't available.".into());
            }
            Ok(())
        }
        CaptureTarget::Window { title, .. } => {
            if title.trim().is_empty()
                || title.chars().count() > 256
                || title.chars().any(|c| c.is_control())
            {
                return Err("That window isn't available.".into());
            }
            Ok(())
        }
    }
}

fn probe_platform_gpu() -> GpuCapabilities {
    #[cfg(target_os = "windows")]
    {
        truongclips_platform_win::probe_gpu_capabilities()
    }
    #[cfg(target_os = "macos")]
    {
        truongclips_platform_mac::probe_gpu_capabilities()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        truongclips_platform_win::probe_gpu_capabilities()
    }
}

fn platform_detector() -> Box<dyn AppDetector> {
    #[cfg(target_os = "windows")]
    {
        Box::new(truongclips_platform_win::WinAppDetector::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(truongclips_platform_mac::MacAppDetector::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Box::new(truongclips_platform_win::WinAppDetector::new())
    }
}

fn platform_audio_devices() -> Vec<AudioDeviceSummary> {
    #[cfg(target_os = "windows")]
    let raw = truongclips_platform_win::WinAppDetector::new().list_audio_devices();
    #[cfg(target_os = "macos")]
    let raw = truongclips_platform_mac::MacAppDetector::new().list_audio_devices();
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let raw = truongclips_platform_win::WinAppDetector::new().list_audio_devices();

    raw.into_iter()
        .map(|d| AudioDeviceSummary {
            id: d.id,
            name: d.name,
            is_default: d.is_default,
            is_input: d.is_input,
            is_bluetooth_hfp: d.is_bluetooth_hfp,
        })
        .collect()
}

fn platform_mac_permissions(data_dir: &std::path::Path) -> MacPermissionStatus {
    truongclips_platform_mac::check_tcc_permissions(data_dir)
}

async fn handle_connection<S>(
    mut stream: S,
    state: Arc<RwLock<DaemonState>>,
    shutdown_tx: watch::Sender<bool>,
) where
    S: AsyncRead + AsyncWrite + Unpin,
{
    match tokio::time::timeout(IPC_IO_TIMEOUT, read_frame::<_, IpcRequest>(&mut stream)).await {
        Ok(Ok(request)) => {
            let (response, trigger_shutdown) = dispatch_request(&state, request).await;
            if let Err(err) =
                tokio::time::timeout(IPC_IO_TIMEOUT, write_frame(&mut stream, &response)).await
            {
                warn!("IPC write timed out: {err}");
            }
            if trigger_shutdown {
                let _ = shutdown_tx.send(true);
            }
        }
        Ok(Err(err)) => {
            warn!("failed to read IPC request: {err}");
        }
        Err(_) => {
            warn!("IPC client read timed out");
        }
    }
}

async fn init_daemon_runtime(
    config_path: Option<PathBuf>,
    shutdown_tx: &watch::Sender<bool>,
) -> anyhow::Result<(
    Arc<RwLock<DaemonState>>,
    tokio::task::JoinHandle<()>,
    tokio::task::JoinHandle<()>,
)> {
    let maintain_library = config_path.is_none() && !cfg!(test);
    let cfg_path = config_path.unwrap_or_else(default_config_path);
    let (hk_tx, mut hk_rx) = mpsc::channel(16);
    let voice_tx = hk_tx.clone();
    let initial_state = tokio::task::spawn_blocking(move || {
        let mut st = DaemonState::new(cfg_path);
        let hk_controller = spawn_global_hotkeys(st.config.hotkeys.clone(), hk_tx);
        st.set_hotkey_controller(hk_controller);
        st.set_voice_sender(voice_tx);
        st
    })
    .await
    .map_err(|e| anyhow::anyhow!("Daemon initialization panicked: {e}"))?;

    let state = Arc::new(RwLock::new(initial_state));

    let hk_state = Arc::clone(&state);
    let mut hk_shutdown = shutdown_tx.subscribe();
    let hk_task = tokio::spawn(async move {
        let save_slots = Arc::new(Semaphore::new(4));
        loop {
            tokio::select! {
                _ = hk_shutdown.changed() => {
                    if *hk_shutdown.borrow() {
                        break;
                    }
                }
                Some(action) = hk_rx.recv() => {
                    if let HotkeyAction::VoiceSaveReplay { phrase_ended_at } = action {
                        // Wait only
                        // until `phrase_ended_at + wake_word_post_secs` (never an extra full
                        // segment!), and trim any segment rollover past `cutoff_at` during remux.
                        let plan = {
                            let guard = hk_state.read().await;
                            if guard.shutting_down {
                                None
                            } else {
                                let stats = guard.capture.ring_stats();
                                if guard.should_pause_ring() || guard.capture.is_paused() || stats.segment_count == 0 {
                                    guard.play_chime(ChimeKind::Warning);
                                    None
                                } else {
                                    let post_secs = u64::from(guard.config.ai.wake_word_post_secs);
                                    let cutoff_at =
                                        phrase_ended_at + Duration::from_secs(post_secs);
                                    Some((cutoff_at, JobGuard::acquire(&guard.in_flight_jobs)))
                                }
                            }
                        };
                        if let Some((cutoff_at, job_guard)) = plan {
                            let task_state = Arc::clone(&hk_state);
                            tokio::spawn(async move {
                                let _job = job_guard;
                                let _saving = SavingInFlightGuard::acquire();
                                while Instant::now() < cutoff_at {
                                    if task_state.read().await.shutting_down {
                                        return;
                                    }
                                    let rem = cutoff_at.saturating_duration_since(Instant::now());
                                    tokio::time::sleep(rem.min(Duration::from_millis(100))).await;
                                }
                                let (resp, _) =
                                    save_replay_inner(&task_state, None, Some(cutoff_at))
                                        .await;
                                info!("VoiceSaveReplay handled -> {resp:?}");
                            });
                        }
                        continue;
                    }
                    let req = match action {
                        HotkeyAction::SaveReplay => {
                            // Keep bookmarks and the privacy hotkey responsive while the
                            // previous save is writing. Bound pending snapshots on key spam.
                            let Ok(slot) = Arc::clone(&save_slots).try_acquire_owned() else {
                                hk_state.read().await.play_chime(ChimeKind::Warning);
                                continue;
                            };
                            let task_state = Arc::clone(&hk_state);
                            tokio::spawn(async move {
                                let _slot = slot;
                                let (resp, _) = save_replay_inner(&task_state, None, None).await;
                                info!("SaveReplay handled -> {resp:?}");
                            });
                            continue;
                        }
                        HotkeyAction::VoiceSaveReplay { .. } => unreachable!(),
                        HotkeyAction::ToggleRecording => IpcRequest::ToggleRecording,
                        HotkeyAction::DropBookmark => IpcRequest::DropBookmark {
                            note: "Hotkey bookmark".into(),
                            source: "manual".into(),
                        },
                        HotkeyAction::TogglePrivacyMode => {
                            let next_enabled = {
                                let mut guard = hk_state.write().await;
                                if guard.shutting_down {
                                    continue;
                                }
                                guard.privacy_mode = !guard.privacy_mode;
                                guard.privacy_mode
                            };
                            IpcRequest::SetPrivacyMode { enabled: next_enabled }
                        }
                    };
                    let (resp, _) = dispatch_request(&hk_state, req).await;
                    info!("Hotkey {action:?} handled -> {resp:?}");
                }
            }
        }
    });

    // Background capture supervisor & off-lock OS watcher
    let watcher_state = Arc::clone(&state);
    let mut watcher_shutdown = shutdown_tx.subscribe();
    let watcher_task = tokio::spawn(async move {
        #[cfg(windows)]
        let mut last_window = 0usize;
        let recovery = Arc::new(std::sync::Mutex::new(RecoveryScan::new()));
        let mut retry_timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(15),
        );
        retry_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut retry_task: Option<tokio::task::JoinHandle<()>> = None;
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(500),
            Duration::from_secs(2),
        );
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            tokio::select! {
                _ = watcher_shutdown.changed() => {
                    if *watcher_shutdown.borrow() {
                        break;
                    }
                }
                _ = retry_timer.tick(), if maintain_library => {
                    if retry_task.as_ref().is_none_or(|t| t.is_finished()) {
                        let guard = watcher_state.read().await;
                        if !guard.shutting_down {
                            let job = JobGuard::acquire(&guard.in_flight_jobs);
                            let scan=Arc::clone(&recovery);
                            let root=guard.config.output_dir.clone();
                            let cancel=Arc::clone(&guard.pause_recovery);
                            retry_task = Some(tokio::task::spawn_blocking(move || {
                                let _job=job;
                                let mut pending=std::collections::HashSet::new();
                                let db=default_db_path();
                                let n=retry_pending(&default_data_dir().join("pending-clips"),&db,&mut pending);
                                if n>0 {CLIPS_SAVED.fetch_add(n,Ordering::Relaxed);}
                                if let Ok(mut scan)=scan.lock(){
                                    let n=scan.batch(&root,&db,&pending,&cancel);
                                    if n>0 {RECOVERED.fetch_add(n,Ordering::Relaxed);}
                                }
                            }));
                        }
                    }
                }
                _ = crate::hotkeys::FOCUS_CHANGED.notified() => {
                    run_watcher_cycle(&watcher_state,true).await;
                    #[cfg(windows)]
                    { last_window=unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as usize; }
                }
                _ = interval.tick() => {
                    run_watcher_cycle(&watcher_state,false).await;
                }
                // A fullscreen transition can invalidate DXGI twice within a
                // second. Poll only the process handle, leaving disk scans and
                // OS probes on their usual schedule while capture is healthy.
                _ = tokio::time::sleep(Duration::from_millis(250)), if cfg!(target_os = "windows") => {
                    #[cfg(target_os = "windows")]
                    {
                        let exited = watcher_state.try_write()
                            .is_ok_and(|mut guard| guard.capture.ring_worker_exited());
                        // React to Alt+Tab and private windows without doing expensive OS
                        // probes on every fast tick while the same game stays in front.
                        let window = unsafe { windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow() }.0 as usize;
                        let changed = window != last_window;
                        last_window = window;
                        if exited || changed {
                            run_watcher_cycle(&watcher_state,true).await;
                            interval.reset();
                        }
                    }
                }
            }
        }
    });

    Ok((state, hk_task, watcher_task))
}

async fn finalize_daemon_shutdown(
    state: &Arc<RwLock<DaemonState>>,
    shutdown_tx: &watch::Sender<bool>,
    hk_task: tokio::task::JoinHandle<()>,
    watcher_task: tokio::task::JoinHandle<()>,
) {
    let _ = shutdown_tx.send(true);
    let saved_at = Instant::now();
    let (
        ring_child,
        session_handle,
        session_dest_res,
        sleep_guard,
        hk_controller,
        bookmarks,
        meta,
        in_flight,
        cancel_remux,
        teardown_job,
    ) = {
        let mut guard = state.write().await;
        guard.shutting_down = true;
        guard.pause_recovery.store(true, Ordering::Release);
        guard.wake_listener = None;
        guard.cancel_snapshots.store(true, Ordering::Release);
        guard.recorder_state = RecorderState::Idle;
        let rc = guard.capture.set_paused(true);
        let sh = guard.capture.take_session_recording();
        let sr = guard.session_dest_reservation.take();
        let sg = guard.sleep_guard.take();
        let hk = guard.hotkey_controller.take();
        let bms: Vec<PendingBookmark> = if sh.is_some() {
            guard.pending_bookmarks.drain(..).collect()
        } else {
            Vec::new()
        };
        let meta = (
            guard.config.recording.width,
            guard.config.recording.height,
            guard.config.recording.fps,
            guard.capture.session_health(),
        );
        let inflight = Arc::clone(&guard.in_flight_jobs);
        let cancel_rmx = Arc::clone(&guard.cancel_remux);
        let teardown_job = JobGuard::acquire(&guard.in_flight_jobs);
        (
            rc,
            sh,
            sr,
            sg,
            hk,
            bms,
            meta,
            inflight,
            cancel_rmx,
            teardown_job,
        )
    };

    // Start FFmpeg/hotkey/SleepGuard teardown IMMEDIATELY in parallel with joining background tasks
    // so short OS shutdown windows (e.g. 3.5s Windows WM_ENDSESSION) never stall behind hk/watcher.
    let cancel_for_fin = Arc::clone(&cancel_remux);
    let teardown_handle = tokio::task::spawn_blocking(move || {
        let _job = teardown_job;
        let _dest_res = session_dest_res;
        if let Some(hk) = hk_controller {
            hk.shutdown();
        }
        if let Some(c) = ring_child {
            c.stop_blocking();
        }
        if let Some(sh) = session_handle {
            let (w, h, fps, delivery) = meta;
            if let Ok(Some((dest, game))) = finalize_session_recording(sh, Some(&cancel_for_fin)) {
                let _ = index_saved_clip_detached(
                    &dest,
                    &game,
                    w,
                    h,
                    fps,
                    delivery,
                    bookmarks,
                    saved_at,
                    Some(&cancel_for_fin),
                );
            }
        }
        drop(sleep_guard);
    });

    let drain_fut = async {
        let drain_deadline = Instant::now() + Duration::from_secs(15);
        while in_flight.load(Ordering::Acquire) > 0 && Instant::now() < drain_deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        if in_flight.load(Ordering::Acquire) > 0 {
            cancel_remux.store(true, Ordering::Release);
            let force_deadline = Instant::now() + Duration::from_secs(2);
            while in_flight.load(Ordering::Acquire) > 0 && Instant::now() < force_deadline {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    };

    let _ = tokio::join!(
        tokio::time::timeout(Duration::from_secs(5), hk_task),
        tokio::time::timeout(Duration::from_secs(5), watcher_task),
        drain_fut,
    );
    if teardown_handle.is_finished() {
        let _ = teardown_handle.await;
    }
}

pub async fn run_ipc_server(
    endpoint: String,
    config_path: Option<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
) -> anyhow::Result<()> {
    let conn_limit = Arc::new(Semaphore::new(MAX_CONCURRENT_IPC_CONNS));
    let mut shutdown_rx = shutdown_tx.subscribe();

    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        use tokio::net::windows::named_pipe::{NamedPipeServer, ServerOptions};

        #[repr(C)]
        struct WinSecurityAttributes {
            n_length: u32,
            lp_security_descriptor: *mut c_void,
            b_inherit_handle: i32,
        }

        #[link(name = "advapi32")]
        extern "system" {
            fn ConvertStringSecurityDescriptorToSecurityDescriptorW(
                string_sd: *const u16,
                string_sd_revision: u32,
                security_descriptor: *mut *mut c_void,
                security_descriptor_size: *mut u32,
            ) -> i32;
            fn OpenProcessToken(
                process_handle: *mut c_void,
                desired_access: u32,
                token_handle: *mut *mut c_void,
            ) -> i32;
            fn GetTokenInformation(
                token_handle: *mut c_void,
                token_information_class: u32,
                token_information: *mut c_void,
                token_information_length: u32,
                return_length: *mut u32,
            ) -> i32;
            fn ConvertSidToStringSidW(sid: *mut c_void, string_sid: *mut *mut u16) -> i32;
        }
        #[link(name = "kernel32")]
        extern "system" {
            fn GetCurrentProcess() -> *mut c_void;
            fn CloseHandle(handle: *mut c_void) -> i32;
            fn LocalFree(hmem: *mut c_void) -> *mut c_void;
        }

        struct OwnedSecurityDescriptor(*mut c_void);
        impl Drop for OwnedSecurityDescriptor {
            fn drop(&mut self) {
                if !self.0.is_null() {
                    unsafe {
                        LocalFree(self.0);
                    }
                }
            }
        }

        fn current_user_sid_string() -> Option<String> {
            const TOKEN_QUERY: u32 = 0x0008;
            const TOKEN_USER_CLASS: u32 = 1;
            let mut token: *mut c_void = std::ptr::null_mut();
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
                || token.is_null()
            {
                return None;
            }
            struct OwnedToken(*mut c_void);
            impl Drop for OwnedToken {
                fn drop(&mut self) {
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
            let _tok = OwnedToken(token);

            let mut needed: u32 = 0;
            unsafe {
                GetTokenInformation(
                    token,
                    TOKEN_USER_CLASS,
                    std::ptr::null_mut(),
                    0,
                    &mut needed,
                );
            }
            if needed < std::mem::size_of::<*mut c_void>() as u32 {
                return None;
            }
            let mut buf = vec![0u64; (needed as usize).div_ceil(8)];
            if unsafe {
                GetTokenInformation(
                    token,
                    TOKEN_USER_CLASS,
                    buf.as_mut_ptr().cast::<c_void>(),
                    (buf.len() * 8) as u32,
                    &mut needed,
                )
            } == 0
            {
                return None;
            }
            // First field of TOKEN_USER is SID_AND_ATTRIBUTES { Sid: PSID, Attributes: DWORD }.
            let sid_ptr = unsafe { *(buf.as_ptr().cast::<*mut c_void>()) };
            if sid_ptr.is_null() {
                return None;
            }
            let mut wide_ptr: *mut u16 = std::ptr::null_mut();
            if unsafe { ConvertSidToStringSidW(sid_ptr, &mut wide_ptr) } == 0 || wide_ptr.is_null()
            {
                return None;
            }
            let _wide_guard = OwnedSecurityDescriptor(wide_ptr.cast::<c_void>());
            let mut len = 0usize;
            unsafe {
                while *wide_ptr.add(len) != 0 && len < 256 {
                    len += 1;
                }
                let slice = std::slice::from_raw_parts(wide_ptr, len);
                Some(String::from_utf16_lossy(slice))
            }
        }

        fn is_current_process_elevated() -> bool {
            const TOKEN_QUERY: u32 = 0x0008;
            const TOKEN_ELEVATION_CLASS: u32 = 20;
            let mut token: *mut c_void = std::ptr::null_mut();
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
                || token.is_null()
            {
                return false;
            }
            struct OwnedToken(*mut c_void);
            impl Drop for OwnedToken {
                fn drop(&mut self) {
                    unsafe {
                        CloseHandle(self.0);
                    }
                }
            }
            let _tok = OwnedToken(token);
            let mut elevation: u32 = 0;
            let mut needed: u32 = 0;
            if unsafe {
                GetTokenInformation(
                    token,
                    TOKEN_ELEVATION_CLASS,
                    (&mut elevation as *mut u32).cast::<c_void>(),
                    std::mem::size_of::<u32>() as u32,
                    &mut needed,
                )
            } == 0
            {
                return false;
            }
            elevation != 0
        }

        fn create_secure_named_pipe(
            endpoint: &str,
            first_instance: bool,
        ) -> std::io::Result<NamedPipeServer> {
            // Restrict pipe access explicitly to the current user's TokenUser SID + SYSTEM
            // without WRITE_DAC/WRITE_OWNER/DELETE (including `(A;;RC;;;OW)` OWNER_RIGHTS to
            // suppress Windows' implicit owner WRITE_DAC), and enforce a Medium-IL NO_READ_UP +
            // NO_WRITE_UP mandatory label (blocking Low-IL/AppContainer read-only DoS and
            // other local users). When the daemon runs elevated (High IL), withhold
            // FILE_CREATE_PIPE_INSTANCE (0x0004) from the non-elevated user SID (0x0012019b)
            // while granting Administrators (BA) + SYSTEM (SY) full pipe creation rights so
            // a Medium-IL process cannot squat additional server instances or alter the DACL.
            const SDDL_REVISION_1: u32 = 1;
            // Cache the current process's SDDL UTF-16 string once (SID and elevation never change
            // during process lifetime, avoiding 5 Win32 token syscalls on every 1 s IPC accept).
            static CACHED_SDDL: std::sync::OnceLock<Result<Vec<u16>, String>> =
                std::sync::OnceLock::new();
            let sddl = CACHED_SDDL
                .get_or_init(|| {
                    let sid = current_user_sid_string().ok_or_else(|| {
                        "Failed to resolve current user SID for Named Pipe security descriptor"
                            .to_string()
                    })?;
                    let sddl_str = if is_current_process_elevated() {
                        format!(
                            "O:{sid}D:P(A;;RC;;;OW)(A;;0x0012019b;;;{sid})(A;;GA;;;BA)(A;;GA;;;SY)S:(ML;;NRNW;;;ME)\0"
                        )
                    } else {
                        format!(
                            "O:{sid}D:P(A;;RC;;;OW)(A;;0x0012019f;;;{sid})(A;;GA;;;SY)S:(ML;;NRNW;;;ME)\0"
                        )
                    };
                    Ok(sddl_str.encode_utf16().collect())
                })
                .as_ref()
                .map_err(|msg| std::io::Error::new(std::io::ErrorKind::PermissionDenied, msg.clone()))?;
            let mut sd_ptr: *mut c_void = std::ptr::null_mut();
            let ok = unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd_ptr,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 || sd_ptr.is_null() {
                return Err(std::io::Error::last_os_error());
            }
            let _sd_guard = OwnedSecurityDescriptor(sd_ptr);
            let mut sa = WinSecurityAttributes {
                n_length: std::mem::size_of::<WinSecurityAttributes>() as u32,
                lp_security_descriptor: sd_ptr,
                b_inherit_handle: 0,
            };
            let mut opts = ServerOptions::new();
            opts.first_pipe_instance(first_instance)
                .max_instances(MAX_CONCURRENT_IPC_CONNS + 2)
                .reject_remote_clients(true);
            unsafe {
                opts.create_with_security_attributes_raw(
                    endpoint,
                    (&mut sa as *mut WinSecurityAttributes).cast::<c_void>(),
                )
            }
        }

        // Acquire single-instance Named Pipe FIRST before initializing capture/ring_dir/hotkeys.
        let mut server_opt: Option<NamedPipeServer> =
            Some(create_secure_named_pipe(&endpoint, true)?);
        let (state, hk_task, watcher_task) = init_daemon_runtime(config_path, &shutdown_tx).await?;
        info!("truongclips-daemon IPC listening on {endpoint}");

        let mut fatal_err: Option<anyhow::Error> = None;
        loop {
            if *shutdown_rx.borrow() {
                break;
            }
            if server_opt.is_none() {
                match create_secure_named_pipe(&endpoint, false) {
                    Ok(next) => server_opt = Some(next),
                    Err(err) if err.raw_os_error() == Some(231) => {
                        // Transient ERROR_PIPE_BUSY while active handlers finish and release handles.
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    break;
                                }
                            }
                            _ = tokio::time::sleep(Duration::from_millis(25)) => {}
                        }
                        continue;
                    }
                    Err(err) => {
                        fatal_err = Some(err.into());
                        let _ = shutdown_tx.send(true);
                        break;
                    }
                }
            }
            let server = server_opt.as_mut().expect("pipe server initialized above");
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = server.connect() => {
                    let connected = server_opt.take().expect("pipe server owned");
                    // Create the replacement listening instance BEFORE spawning or dropping `connected`
                    // so NPFS.SYS never sees 0 server handles (which would destroy the pipe name and
                    // cause transient ERROR_FILE_NOT_FOUND, skipped QuiesceForUpdate, or dual daemons).
                    match create_secure_named_pipe(&endpoint, false) {
                        Ok(next) => server_opt = Some(next),
                        Err(err) if err.raw_os_error() == Some(231) => {
                            // Transient ERROR_PIPE_BUSY when at max instances; handled on next loop tick.
                        }
                        Err(err) => {
                            drop(connected);
                            fatal_err = Some(err.into());
                            let _ = shutdown_tx.send(true);
                            break;
                        }
                    }
                    match res {
                        Ok(()) => {
                            if let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() {
                                let state_clone = Arc::clone(&state);
                                let tx_clone = shutdown_tx.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_connection(connected, state_clone, tx_clone).await;
                                });
                            } else {
                                drop(connected);
                                warn!("IPC connection limit ({MAX_CONCURRENT_IPC_CONNS}) reached; dropping client");
                            }
                        }
                        Err(err) => {
                            drop(connected);
                            warn!("Transient Named Pipe connect error: {err}; recreated pipe instance");
                            tokio::select! {
                                _ = shutdown_rx.changed() => {
                                    if *shutdown_rx.borrow() {
                                        break;
                                    }
                                }
                                _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                            }
                        }
                    }
                }
            }
        }
        // Release the listening Named Pipe instance BEFORE draining shutdown teardown so a fast
        // app restart or post-update daemon isn't blocked by a half-dead listening handle.
        drop(server_opt);
        finalize_daemon_shutdown(&state, &shutdown_tx, hk_task, watcher_task).await;
        if let Some(err) = fatal_err {
            return Err(err);
        }
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        use std::os::unix::fs::{
            DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt,
        };
        use std::os::unix::io::AsRawFd;
        use tokio::net::{UnixListener, UnixStream};

        extern "C" {
            fn geteuid() -> u32;
            fn flock(fd: i32, operation: i32) -> i32;
        }
        const LOCK_EX: i32 = 2;
        const LOCK_NB: i32 = 4;

        let expected_uid = unsafe { geteuid() };
        let sock_path = PathBuf::from(&endpoint);
        let parent = sock_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .ok_or_else(|| anyhow::anyhow!("IPC socket path must have a parent directory"))?;
        let is_shared_tmp = parent == std::path::Path::new("/")
            || parent == std::path::Path::new("/tmp")
            || parent == std::path::Path::new("/private/tmp")
            || parent == std::path::Path::new("/var/tmp");
        if is_shared_tmp {
            anyhow::bail!(
                "Refusing to bind IPC socket directly inside shared directory: {}",
                parent.display()
            );
        }

        // Atomically create private 0o700 directory and verify ownership/non-symlink BEFORE touching sock_path.
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(parent)?;
        let parent_meta = std::fs::symlink_metadata(parent)?;
        if parent_meta.file_type().is_symlink() || !parent_meta.is_dir() {
            anyhow::bail!(
                "IPC socket parent directory is not a safe directory: {}",
                parent.display()
            );
        }
        if parent_meta.uid() != expected_uid {
            anyhow::bail!("IPC socket parent directory is not owned by current user");
        }
        std::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))?;

        // Acquire an exclusive non-blocking flock inside the private 0o700 directory so two
        // concurrent daemon starts cannot race on stale socket unlinking.
        let lock_path = parent.join("daemon.lock");
        if let Ok(lm) = std::fs::symlink_metadata(&lock_path) {
            if lm.file_type().is_symlink() || !lm.is_file() {
                anyhow::bail!("Refusing to open non-regular IPC lock file");
            }
        }
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .open(&lock_path)?;
        let lock_meta = lock_file.metadata()?;
        if !lock_meta.is_file() || lock_meta.uid() != expected_uid {
            anyhow::bail!("IPC lock file is not a regular file owned by current user");
        }
        if unsafe { flock(lock_file.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
            // Exit cleanly (status 0) so macOS LaunchAgent (`KeepAlive -> SuccessfulExit: false`)
            // does not crash-loop when the GUI started the daemon during `--delay-secs`.
            info!("Another truongclips-daemon is already running on {endpoint}; exiting cleanly");
            return Ok(());
        }

        if let Ok(meta) = std::fs::symlink_metadata(&sock_path) {
            if !meta.file_type().is_socket() {
                anyhow::bail!("Refusing to unlink non-socket path at IPC endpoint: {endpoint}");
            }
            if UnixStream::connect(&sock_path).await.is_ok() {
                info!(
                    "Another truongclips-daemon is already listening on {endpoint}; exiting cleanly"
                );
                return Ok(());
            }
            std::fs::remove_file(&sock_path)?;
        }

        // Bind single-instance Unix socket FIRST before initializing capture/ring_dir/hotkeys.
        let listener = UnixListener::bind(&sock_path)?;
        std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
        if std::fs::symlink_metadata(&sock_path)?.uid() != expected_uid {
            let _ = std::fs::remove_file(&sock_path);
            anyhow::bail!("Bound IPC socket is not owned by current user");
        }

        let (state, hk_task, watcher_task) =
            match init_daemon_runtime(config_path, &shutdown_tx).await {
                Ok(v) => v,
                Err(err) => {
                    let _ = std::fs::remove_file(&sock_path);
                    return Err(err);
                }
            };
        info!("truongclips-daemon IPC listening on {endpoint}");

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let peer_ok = stream
                                .peer_cred()
                                .map(|cred| cred.uid() == expected_uid)
                                .unwrap_or(false);
                            if !peer_ok {
                                warn!("Rejected IPC client with mismatched Unix peer UID");
                                continue;
                            }
                            if let Ok(permit) = Arc::clone(&conn_limit).try_acquire_owned() {
                                let state_clone = Arc::clone(&state);
                                let tx_clone = shutdown_tx.clone();
                                tokio::spawn(async move {
                                    let _permit = permit;
                                    handle_connection(stream, state_clone, tx_clone).await;
                                });
                            } else {
                                warn!("IPC connection limit ({MAX_CONCURRENT_IPC_CONNS}) reached; dropping client");
                            }
                        }
                        Err(err) => {
                            warn!("Transient Unix socket accept error: {err}");
                            tokio::time::sleep(Duration::from_millis(50)).await;
                        }
                    }
                }
            }
        }
        // Drop the listener & unlink socket before draining teardown so a replacement daemon won't
        // connect to a dead socket during shutdown.
        drop(listener);
        let _ = std::fs::remove_file(&sock_path);
        finalize_daemon_shutdown(&state, &shutdown_tx, hk_task, watcher_task).await;
        drop(lock_file);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use truongclips_core::{read_frame, write_frame};

    #[test]
    fn private_window_ends_session_and_prevents_replay_even_when_buffer_was_off() {
        let root = std::env::temp_dir().join(format!("tc-private-{}", std::process::id()));
        let config_path = root.join("settings.json");
        let mut config = AppConfig::default();
        config.buffer.cache_dir = Some(root.join("ring"));
        config.daemon.sensitive_window_auto_pause = true;
        config.daemon.sensitive_window_blacklist = vec!["mockvault".into()];
        config.save_atomic(&config_path).unwrap();
        let mut state = DaemonState::new(config_path);
        for enabled in [true, false] {
            state.replay_enabled = enabled;
            state.recorder_state = RecorderState::RecordingSession;
            let probe = WatcherProbeResult {
                fg: Some(ForegroundApp {
                    pid: 42,
                    executable_or_bundle_id: "MockVault.exe".into(),
                    display_name: "Test".into(),
                    window_title: String::new(),
                    is_fullscreen: false,
                    is_lock_screen: false,
                }),
                volume: None,
                cache_volume: None,
                slow_poll: None,
            };
            let _ = state.apply_watcher_probe(probe);
            assert!(state.should_pause_ring());
            assert_eq!(state.recorder_state, RecorderState::PausedSensitiveWindow);
            let _ = state.apply_watcher_probe(WatcherProbeResult {
                fg: None,
                volume: None,
                cache_volume: None,
                slow_poll: None,
            });
            assert_ne!(state.recorder_state, RecorderState::RecordingSession);
            assert!(state.sensitive_paused);
            let _ = state.apply_watcher_probe(WatcherProbeResult {
                fg: Some(ForegroundApp {
                    pid: 43,
                    executable_or_bundle_id: "ordinary.exe".into(),
                    display_name: "Test".into(),
                    window_title: String::new(),
                    is_fullscreen: false,
                    is_lock_screen: false,
                }),
                volume: None,
                cache_volume: None,
                slow_poll: None,
            });
            assert_eq!(state.should_pause_ring(), !enabled);
        }
        drop(state);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    #[ignore = "requires ffmpeg and ffprobe"]
    fn interrupted_scan_resumes_past_sixteen_and_skips_only_pending_paths() {
        let root = std::env::temp_dir().join(format!(
            "tc-batch-{}-{}",
            std::process::id(),
            Local::now().timestamp_micros()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db = root.join("db.sqlite");
        let src = root.join("sample.mp4");
        truongclips_media::run_ffmpeg(&[
            "-v".into(),
            "error".into(),
            "-f".into(),
            "lavfi".into(),
            "-i".into(),
            "color=s=64x64:d=0.5".into(),
            "-c:v".into(),
            "libx264".into(),
            src.to_string_lossy().into_owned(),
        ])
        .unwrap();
        let mut pending = std::collections::HashSet::new();
        for n in 0..20 {
            let dest = root.join(format!("Test 2026.12.21 - 13.14.15.{n:02}.DVR.mp4"));
            std::fs::copy(&src, &dest).unwrap();
            if n == 0 {
                pending.insert(truongclips_core::db::clip_path_key(&dest.to_string_lossy()));
            }
        }
        let mut scan = RecoveryScan::new();
        scan.started += Duration::from_secs(1);
        let pause = AtomicBool::new(false);
        assert_eq!(scan.batch(&root, &db, &pending, &pause), 16);
        pause.store(true, Ordering::Release);
        assert_eq!(scan.batch(&root, &db, &pending, &pause), 0);
        pause.store(false, Ordering::Release);
        assert_eq!(scan.batch(&root, &db, &pending, &pause), 3);
        assert_eq!(scan.batch(&root, &db, &pending, &pause), 0);
        assert_eq!(
            Database::open(&db)
                .unwrap()
                .list_clips(false)
                .unwrap()
                .len(),
            19
        );
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn recovery_preserves_bookmarks_and_never_duplicates_clips() {
        let root = std::env::temp_dir().join(format!(
            "tc-retry-{}-{}",
            std::process::id(),
            Local::now().timestamp_micros()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let db_path = root.join("library.db");
        let dir = root.join("pending");
        let path = root.join("Test Game 2026.12.21 - 13.14.15.26.DVR.mp4");
        assert_eq!(
            dvr_name(path.file_name().unwrap().to_str().unwrap())
                .unwrap()
                .0,
            "Test Game"
        );
        assert!(dvr_name("manual.DVR.mp4").is_none());
        let clip = NewClip {
            file_path: normalize_clip_path(&path),
            drive_uuid: None,
            game_name: "Game".into(),
            session_id: None,
            created_at: 1,
            duration_ms: 5000,
            width: 1280,
            height: 720,
            fps: 60.0,
            codec: "h264".into(),
            is_hdr: false,
            file_size_bytes: 3,
            tracks_json: "[]".into(),
            health_json: "{}".into(),
        };
        for _ in 0..2 {
            persist_pending(
                &dir,
                &clip,
                &vec![(300, "action".into(), "voice".into(), 1)],
            )
            .unwrap();
        }
        assert_eq!(retry_pending(&dir, &db_path, &mut Default::default()), 0);
        std::fs::write(&path, b"vid").unwrap();
        assert_eq!(retry_pending(&dir, &db_path, &mut Default::default()), 1);
        assert_eq!(retry_pending(&dir, &db_path, &mut Default::default()), 0);
        let db = Database::open(&db_path).unwrap();
        let id = db.find_clip_id_by_path(&clip.file_path).unwrap().unwrap();
        assert_eq!(db.list_bookmarks(&id).unwrap().len(), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(root);
    }

    async fn send_once(endpoint: &str, req: &IpcRequest) -> IpcResponse {
        #[cfg(target_os = "windows")]
        {
            use tokio::net::windows::named_pipe::ClientOptions;
            let mut client = loop {
                match ClientOptions::new().open(endpoint) {
                    Ok(c) => break c,
                    Err(_) => tokio::time::sleep(Duration::from_millis(15)).await,
                }
            };
            write_frame(&mut client, req).await.expect("write");
            read_frame(&mut client).await.expect("read")
        }
        #[cfg(not(target_os = "windows"))]
        {
            use tokio::net::UnixStream;
            let mut client = loop {
                match UnixStream::connect(endpoint).await {
                    Ok(c) => break c,
                    Err(_) => tokio::time::sleep(Duration::from_millis(15)).await,
                }
            };
            write_frame(&mut client, req).await.expect("write");
            read_frame(&mut client).await.expect("read")
        }
    }

    #[tokio::test]
    async fn daemon_ipc_end_to_end_round_trip() {
        let unique = std::process::id();
        // The supervisor sweeps its ring on startup. Never point a test daemon at
        // the installed recorder's active replay buffer, even with capture disabled.
        let test_dir = std::env::temp_dir().join(format!("tc-test-{unique}"));
        let config_path = test_dir.join("settings.json");
        let mut config = AppConfig {
            output_dir: test_dir.join("clips"),
            ..AppConfig::default()
        };
        config.buffer.cache_dir = Some(test_dir.join("ring"));
        config.ai.wake_word_enabled = false;
        config.save_atomic(&config_path).unwrap();
        #[cfg(target_os = "windows")]
        let endpoint = format!(r"\\.\pipe\truongclips-daemon-test-{unique}");
        #[cfg(not(target_os = "windows"))]
        let endpoint = test_dir.join("v1.sock").to_string_lossy().into_owned();

        let (shutdown_tx, _) = watch::channel(false);
        let server_ep = endpoint.clone();
        let server_tx = shutdown_tx.clone();
        let handle = tokio::spawn(async move {
            run_ipc_server(server_ep, Some(config_path), server_tx)
                .await
                .expect("ipc server");
        });

        let pong = send_once(
            &endpoint,
            &IpcRequest::Ping {
                client_version: "0.1.0".into(),
            },
        )
        .await;
        assert!(matches!(pong, IpcResponse::Pong { .. }));

        let status = send_once(&endpoint, &IpcRequest::GetStatus).await;
        assert!(matches!(status, IpcResponse::Status(_)));

        let rec = send_once(&endpoint, &IpcRequest::ToggleRecording).await;
        assert!(matches!(rec, IpcResponse::Ack { .. }));

        let bm = send_once(
            &endpoint,
            &IpcRequest::DropBookmark {
                note: "Clutch ace".into(),
                source: "manual".into(),
            },
        )
        .await;
        assert!(matches!(bm, IpcResponse::Ack { .. }));

        let bye = send_once(&endpoint, &IpcRequest::Shutdown).await;
        assert!(matches!(bye, IpcResponse::Ack { .. }));
        let _ = handle.await;
        let _ = std::fs::remove_dir_all(&test_dir);
    }
}
