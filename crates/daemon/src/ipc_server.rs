use crate::capture_engine::{
    display_missing, finalize_session_recording, recover_interrupted_session,
    remux_preview_segments_to_mp4, remux_staged_segments_to_mp4_with_tail_trim,
    spawn_session_recording_off_lock, stage_remux_segments_off_lock_limited,
    stage_remux_segments_with_timing, stop_child_blocking, Delivery, DetachedRingChild,
    LiveCaptureSupervisor, PreprobedCaptureDevices,
};
use crate::capture_engine::{finalize_session_with_preview, CaptureChild, EditorInput};
use crate::facecam::{Facecam, Window as CameraWindow};
use crate::hotkeys::{spawn_global_hotkeys, HotkeyAction, HotkeyController};
use crate::power::{is_on_battery, SleepGuard};
use crate::save_jobs::{Saves, Ticket};
use chrono::Local;
use std::path::PathBuf;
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
    commands::{Action, Command},
    db::SaveOptions,
    ipc::{SavePhase, SaveWarning},
};
use truongclips_core::{
    normalize_clip_path, read_frame, render_clip_path, write_frame, AppConfig, AudioDeviceSummary,
    BufferMode, BufferStatus, CaptureTarget, CompetingRecorderSummary, DaemonStatus, Database,
    GpuCapabilities, HealthSnapshot, IpcRequest, IpcResponse, LiveBufferInfo, MacPermissionStatus,
    MonitorSummary, NamingContext, NewClip, PlatformKind, RecorderState, IPC_PROTOCOL_VERSION,
};
use truongclips_media::ChimeKind;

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
    slow_poll: Option<(bool, Vec<CompetingRecorderSummary>)>,
    monitors: Option<(Vec<MonitorInfo>, PreprobedCaptureDevices)>,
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
    session_to_finalize: Option<crate::capture_engine::SessionProcess>,
    crashed_session_to_salvage: Option<(Option<CaptureChild>, PathBuf, PathBuf, String)>,
    session_dest_reservation: Option<DestReservation>,
    bookmarks: Vec<PendingBookmark>,
    saved_at: Instant,
    meta: (u32, u32, u32, Delivery),
}

pub struct DaemonState {
    #[cfg(test)]
    chimes: std::sync::Mutex<Vec<ChimeKind>>,
    started_at: Instant,
    session_started: Option<Instant>,
    // Recognition can finish after a manual stop, restart, or interruption.
    // Only recording controls are fenced by this timestamp.
    session_boundary: Instant,
    recording_interrupted: bool,
    voice_since: Instant,
    replay_boundary: Option<Instant>,
    saves: Saves,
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
    reserved_dest_paths: ReservedDestinations,
    session_dest_reservation: Option<DestReservation>,
    on_battery_cached: bool,
    last_slow_poll: Option<Instant>,
    monitors_cached: Vec<MonitorInfo>,
    active_game: Option<String>,
    game_history: std::collections::VecDeque<(Instant, Option<String>)>,
    game_in_foreground: bool,
    recent_slow_capture: Option<(Instant, u32, u32)>,
    camera_stop_generation: u64,
    pause_recovery: Arc<AtomicBool>,
    last_game_seen_at: Option<Instant>,
    capture_target: CaptureTarget,
    privacy_mode: bool,
    gpu: GpuCapabilities,
    sleep_guard: Option<SleepGuard>,
    hotkey_controller: Option<HotkeyController>,
    shortcut_test: Option<(Instant, Option<String>)>,
    capture: LiveCaptureSupervisor,
    facecam: Facecam,
    competing_recorders: Vec<CompetingRecorderSummary>,
    pending_bookmarks: Vec<PendingBookmark>,
    session_bookmarks: Vec<PendingBookmark>,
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
        ("previews/audio_stems", "mux-", ".tmp"),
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
        let (data_dir, cache_dir, db_path) = if cfg!(test) {
            let root = config_path.parent().expect("test configuration directory");
            (
                root.join("data"),
                root.join("cache"),
                root.join("data/library.db"),
            )
        } else {
            (default_data_dir(), default_cache_dir(), default_db_path())
        };
        sweep_stale_daemon_temps(&cache_dir);
        let config = AppConfig::load_or_default(&config_path).unwrap_or_default();
        let gpu = probe_platform_gpu();
        let monitors_cached = platform_detector().list_monitors().unwrap_or_default();
        let privacy_mode = config.audio.privacy_mode_active;
        let replay_enabled = config.buffer.enabled;
        crate::audio_feed::set_mic_muted(privacy_mode);
        crate::audio_feed::init_mic(&data_dir, config.audio.mic_device_id.clone());
        crate::audio_feed::set_voice_apps(config.audio.voice_apps.clone());
        let capture_target = config.recording.capture_target.clone();
        let ring_dir = effective_ring_dir(&cache_dir, &config);
        let mut capture = LiveCaptureSupervisor::new(ring_dir, &config, &gpu, &monitors_cached);
        if !replay_enabled || display_missing(&capture_target, &monitors_cached) {
            let _ = capture.set_paused(true);
        }

        Self {
            #[cfg(test)]
            chimes: std::sync::Mutex::default(),
            started_at: Instant::now(),
            session_started: None,
            session_boundary: Instant::now(),
            recording_interrupted: false,
            voice_since: Instant::now(),
            replay_boundary: None,
            saves: Saves::new(db_path),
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
            game_history: Default::default(),
            game_in_foreground: false,
            recent_slow_capture: None,
            camera_stop_generation: 0,
            pause_recovery: Arc::new(AtomicBool::new(false)),
            last_game_seen_at: None,
            capture_target,
            privacy_mode,
            gpu,
            sleep_guard: None,
            hotkey_controller: None,
            shortcut_test: None,
            capture,
            facecam: Facecam::default(),
            competing_recorders: Vec::new(),
            pending_bookmarks: Vec::new(),
            session_bookmarks: Vec::new(),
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
        if self.sensitive_paused || self.privacy_mode {
            // Dropping the tap also invalidates queued audio and cancels a
            // running transcription. Never resume a half-heard command.
            self.wake_listener = None;
            self.voice_trigger_note = Some(if self.sensitive_paused {
                "Voice paused for a private window.".into()
            } else {
                format!("Mic is muted — unmute to listen for \"{phrase}\".")
            });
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
        if self.wake_listener.as_ref().is_some_and(|w| {
            w.phrase == phrase && w.model == model && w.commands() == self.config.hotkeys.commands
        }) {
            return;
        }
        let Some(tx) = self.voice_tx.clone() else {
            return;
        };
        // Stop the old one before the new one takes the microphone copy.
        self.wake_listener = None;
        match crate::wake_word::WakeListener::start(
            phrase.clone(),
            self.config.hotkeys.commands.clone(),
            model,
            tx,
        ) {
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
            if self.sensitive_paused != blacklisted {
                self.voice_since = Instant::now();
                self.replay_boundary = Some(self.voice_since);
                self.saves.interrupt(false);
                self.sensitive_paused = blacklisted;
                self.apply_wake_word();
            }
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
        if self
            .game_history
            .back()
            .is_none_or(|(_, game)| game != &self.active_game)
        {
            if self.game_history.len() >= 128 {
                self.game_history.pop_front();
            }
            self.game_history
                .push_back((Instant::now(), self.active_game.clone()));
        }
        // A focus transition or failed probe can temporarily report no window.
        // Keep the last privacy decision until a real foreground is observed.

        // 2. Low-Disk Safety Brake (uses Option<u64> so 0 bytes free stays paused!)
        // Both the drive clips are saved to and the drive that holds the replay cache count: a
        // full system drive makes all of Windows stall.
        let out = probe.volume.as_ref().and_then(|v| v.available_bytes);
        let cache = probe.cache_volume.as_ref().and_then(|v| v.available_bytes);
        if out.is_some() || cache.is_some() {
            let threshold_bytes =
                u64::from(self.config.buffer.low_disk_threshold_gb) * 1024 * 1024 * 1024;
            // The temporary recording and its final MP4 coexist during
            // remux. Keep the user's free-space floor on each volume.
            let recording = self.session_dest_reservation.as_ref();
            let game = recording.map_or(0, |_| self.capture.session_health().bytes);
            let camera = recording
                .and_then(|r| r.camera.as_ref())
                .map_or(0, CameraWindow::spool_bytes);
            let now_low = low_space(out, cache, threshold_bytes, game, camera);
            if now_low && !self.low_disk_paused {
                warn!("Low disk while reserving space for the finished recording, pausing capture");
                self.play_chime(ChimeKind::Warning);
            }
            if now_low != self.low_disk_paused {
                self.replay_boundary = Some(Instant::now());
                self.saves.interrupt(false);
            }
            self.low_disk_paused = now_low;
        }

        // 3. Slow-poll updates (battery + competing recorders + display geometry/HDR/rotation)
        let mut reconfigure = None;
        let slow = probe.slow_poll.is_some();
        if let Some((on_batt, recorders)) = probe.slow_poll {
            self.last_slow_poll = Some(Instant::now());
            self.on_battery_cached = on_batt;
            self.competing_recorders = recorders;
        }
        if let Some((monitors, devices)) = probe.monitors {
            if !monitors.is_empty() || matches!(self.capture_target, CaptureTarget::Monitor { .. })
            {
                let monitors_changed = monitors != self.monitors_cached;
                if monitors_changed {
                    let was_missing = self.display_missing();
                    self.monitors_cached = monitors;
                    if was_missing != self.display_missing() {
                        self.replay_boundary = Some(Instant::now());
                        self.saves.interrupt(false);
                        if !was_missing {
                            self.play_chime(ChimeKind::Warning);
                        }
                    }
                }
                // On Windows, HDR state or display rotation can change without altering monitor
                // rectangles; on macOS, only reconfigure when display geometry actually changed
                // so we never spawn `ffmpeg -f avfoundation -list_devices` every 10s on-lock.
                if (cfg!(target_os = "windows") && slow) || monitors_changed {
                    reconfigure = Some(devices);
                }
            }
        }
        if let Some(devices) = reconfigure {
            let ring_dir = effective_ring_dir(&self.cache_dir, &self.config);
            if let Some(prev) = self.capture.reconfigure(
                ring_dir,
                &self.config,
                &self.gpu,
                &self.monitors_cached,
                &devices,
            ) {
                effects.ring_children_to_stop.push(prev);
            }
        }

        // 4. Detect crashed full-session recording child so UI/SleepGuard don't stay stuck
        if self.recorder_state == RecorderState::RecordingSession {
            if let Some(salvage) = self.capture.poll_session_exited() {
                warn!("Full-session recording worker exited unexpectedly; recovering state.");
                self.session_boundary = Instant::now();
                self.recording_interrupted = true;
                effects.meta.3.warning = Some(SaveWarning::WorkerExited);
                self.recorder_state = if self.replay_enabled {
                    RecorderState::Buffering
                } else {
                    RecorderState::Idle
                };
                effects.sleep_guard_to_drop = self.sleep_guard.take();
                self.play_chime(ChimeKind::Warning);
                effects.bookmarks = std::mem::take(&mut self.session_bookmarks);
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

        // GDI records a desktop rectangle. Its coordinates can belong to a
        // different display even though the selected screen is still connected.
        let moved = self.capture.session_region_changed();
        if self.low_disk_paused || self.sensitive_paused || self.display_missing() || moved {
            if self.recorder_state == RecorderState::RecordingSession {
                self.session_boundary = Instant::now();
                self.recording_interrupted = true;
                effects.meta.3.warning = Some(if self.low_disk_paused {
                    SaveWarning::LowDisk
                } else if self.sensitive_paused {
                    SaveWarning::Privacy
                } else {
                    SaveWarning::DisplayChanged
                });
                effects.session_to_finalize = self.capture.take_session_recording();
                if effects.session_to_finalize.is_some() {
                    effects.bookmarks = std::mem::take(&mut self.session_bookmarks);
                    effects.saved_at = Instant::now();
                    effects.session_dest_reservation = self.session_dest_reservation.take();
                }
                if effects.sleep_guard_to_drop.is_none() {
                    effects.sleep_guard_to_drop = self.sleep_guard.take();
                }
            }
            self.recorder_state = if self.low_disk_paused {
                RecorderState::PausedLowDisk
            } else if self.sensitive_paused {
                RecorderState::PausedSensitiveWindow
            } else if self.replay_enabled && !self.display_missing() {
                RecorderState::Buffering
            } else {
                RecorderState::Idle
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
        let busy = SAVING_IN_FLIGHT.load(Ordering::Acquire) != 0
            || self.session_finalizing.load(Ordering::Acquire) != 0;
        let previous = self.capture.tick(self.game_in_foreground, busy);
        if self.game_in_foreground && !self.sensitive_paused {
            let target = self.config.recording.fps.clamp(15, 240);
            if let Some(actual) = self.capture.slow_delivery(target) {
                self.recent_slow_capture = Some((Instant::now(), target, actual.round() as u32));
            }
        }
        self.sync_facecam();
        previous
    }

    fn detach_camera(&mut self) {
        self.facecam.detach();
        if let Some(res) = &mut self.session_dest_reservation {
            if res
                .camera
                .as_ref()
                .is_some_and(CameraWindow::failed_before_capture)
            {
                res.camera = None;
            } else if let Some(camera) = &mut res.camera {
                camera.seal();
            }
        }
    }

    fn sync_facecam(&mut self) {
        let cam = &self.config.facecam;
        let allowed = !self.shutting_down
            && !self.sensitive_paused
            && !self.low_disk_paused
            && !self.display_missing();
        let replay = allowed && self.replay_enabled && self.capture.ring_running();
        let recording = allowed
            && self.recorder_state == RecorderState::RecordingSession
            && self.session_dest_reservation.as_ref().is_some_and(|r| {
                r.clock.is_some() && r.camera.as_ref().is_none_or(CameraWindow::is_open)
            });
        self.facecam.sync(
            cam,
            replay,
            recording,
            self.config.buffer.duration_secs,
            self.capture.ring_dir(),
        );
        if let Some(res) = &mut self.session_dest_reservation {
            if !recording || !cam.recording {
                if let Some(window) = &mut res.camera {
                    window.seal();
                }
            } else if res.camera.is_none() {
                res.camera = res.clock.clone().and_then(|c| self.facecam.recording(c));
            }
        }
    }

    fn update_blocker(&self) -> Option<&'static str> {
        if self.shutting_down {
            Some("The recorder is already stopping.")
        } else if self.recorder_state == RecorderState::RecordingSession
            || self.session_finalizing.load(Ordering::Acquire) != 0
        {
            Some("Finish the recording before updating.")
        } else if self.saves.writing() {
            Some("Wait for the clip to finish saving before updating.")
        } else {
            None
        }
    }

    fn valid_session_trigger(&self, at: Instant, voice: bool) -> bool {
        at >= self.session_boundary
            && !(voice
                && (at < self.voice_since
                    || self.privacy_mode
                    || self.sensitive_paused
                    || (!self.replay_enabled
                        && self.recorder_state != RecorderState::RecordingSession)))
    }

    fn display_missing(&self) -> bool {
        display_missing(&self.capture_target, &self.monitors_cached)
    }

    fn should_pause_ring(&self) -> bool {
        !self.replay_enabled
            || self.display_missing()
            || self.sensitive_paused
            || self.low_disk_paused
            || (cfg!(target_os = "macos")
                && (self.recorder_state == RecorderState::RecordingSession
                    || self.session_finalizing.load(Ordering::Acquire) > 0))
    }

    fn play_chime(&self, kind: ChimeKind) {
        if !self.config.daemon.audio_chimes_enabled {
            return;
        }
        #[cfg(test)]
        self.chimes.lock().unwrap().push(kind);
        if cfg!(test) {
            return;
        }
        let wav =
            truongclips_media::audio_dsp::action_chime(kind, crate::audio_feed::output_active());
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
        let recording = self.capture.live_session_health();
        DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            daemon_version: DAEMON_BUILD_VERSION.to_string(),
            pid: std::process::id(),
            platform: PlatformKind::current(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            state: if self.display_missing() && self.recorder_state == RecorderState::Buffering {
                RecorderState::Idle
            } else {
                self.recorder_state
            },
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
                duplicated_frames: delivery.source_repeats.unwrap_or(delivery.duplicated),
                encoded_fps: delivery.encoded_fps,
                recording_encoded_fps: recording.encoded_fps,
                reconnecting: delivery.recovering,
                recording_reconnecting: recording.recovering,
                recording_interrupted: self.recording_interrupted,
                native_capture: self.capture.native_capture_active(),
                display_missing: self.display_missing(),
                capture_color: self.capture.capture_color(),
                capture_retrying: self.capture.capture_retrying(),
                active_mic_id: crate::audio_feed::active_mic_id(),
                capture_stalled: delivery.stalled,
                fps_measured: delivery.fps.is_some(),
                recording_fps: recording.fps,
                recording_stalled: recording.stalled,
                recent_low_fps: self
                    .recent_slow_capture
                    .filter(|(when, target, _)| {
                        when.elapsed() < Duration::from_secs(30)
                            && *target == self.config.recording.fps
                    })
                    .map(|(_, _, fps)| fps),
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
                    } else if !self.replay_enabled
                        && self.recorder_state != RecorderState::RecordingSession
                    {
                        format!("Turn Instant Replay on to listen for \"{}\".", w.phrase)
                    } else {
                        w.status_note()
                    }
                })
                .or_else(|| self.voice_trigger_note.clone()),
            replay_enabled: self.replay_enabled,
            facecam: self.facecam.status_with_recording(
                self.session_dest_reservation
                    .as_ref()
                    .and_then(|r| r.camera.as_ref()),
            ),
            saves: self.saves.snapshot(),
            last_indexed_id: self.saves.last_indexed(),
            recording_bytes: if self.recorder_state == RecorderState::RecordingSession {
                self.capture.session_health().bytes
            } else {
                0
            },
            recording_secs: self
                .session_started
                .filter(|_| self.recorder_state == RecorderState::RecordingSession)
                .map(|at| at.elapsed().as_secs()),
            recording_transition: self.session_finalizing.load(Ordering::Acquire) > 0,
            replay_pause: if self.sensitive_paused {
                Some("Private window".into())
            } else if self.low_disk_paused {
                Some("Low disk space".into())
            } else if self.display_missing() {
                Some("Waiting for the selected display".into())
            } else if self.replay_enabled && self.should_pause_ring() {
                Some("Recording in progress".into())
            } else {
                None
            },
            shortcut_states: self
                .hotkey_controller
                .as_ref()
                .map(HotkeyController::states)
                .unwrap_or_default(),
            shortcut_test: self.shortcut_test.as_ref().and_then(|(until, combo)| {
                until
                    .checked_duration_since(Instant::now())
                    .map(|t| (t.as_millis() as u64, combo.clone()))
            }),
            voice_test: if self.privacy_mode || self.sensitive_paused {
                None
            } else {
                self.wake_listener.as_ref().and_then(|w| w.test_status())
            },
            voice_test_level: if self.privacy_mode || self.sensitive_paused {
                None
            } else {
                self.wake_listener.as_ref().and_then(|w| w.test_level())
            },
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

fn session_destination(cfg: &AppConfig, game: &str) -> PathBuf {
    let mut ctx = NamingContext::new(game, Local::now());
    ctx.tag = Some("Session".into());
    let template = if cfg.recording_name.is_empty() {
        &cfg.naming_template
    } else {
        &cfg.recording_name
    };
    if cfg.separate_recordings {
        render_clip_path(&cfg.output_dir.join("Recordings"), false, template, &ctx)
    } else {
        render_clip_path(&cfg.output_dir, cfg.nvidia_folder_structure, template, &ctx)
    }
}

fn path_occupied(path: &std::path::Path) -> bool {
    // Use symlink_metadata so even dangling symlinks AND preserved `.session.mkv` siblings are
    // treated as occupied (never overwritten by Save Replay or a new full-session recording).
    std::fs::symlink_metadata(path).is_ok()
        || std::fs::symlink_metadata(path.with_extension("session.mkv")).is_ok()
}

type ReservedDestinations = Arc<std::sync::Mutex<std::collections::HashSet<String>>>;

struct DestReservation {
    key: String,
    path: PathBuf,
    clock: Option<crate::audio_feed::MediaClock>,
    camera: Option<CameraWindow>,
    reserved: ReservedDestinations,
}

fn low_space(output: Option<u64>, cache: Option<u64>, floor: u64, game: u64, camera: u64) -> bool {
    let reserve = game.saturating_add(camera);
    let required = floor.saturating_add(reserve).saturating_add(reserve / 100);
    output.is_some_and(|n| n < required) || cache.is_some_and(|n| n < floor)
}

impl Drop for DestReservation {
    fn drop(&mut self) {
        if let Ok(mut set) = self.reserved.lock() {
            set.remove(&self.key);
        }
    }
}

// Check both forms for pre-existing library rows that kept the path
// exactly as entered. New captures are indexed by the normalized name.
fn library_owns_path(
    db: &Database,
    path: &std::path::Path,
    normalized: &str,
) -> Result<bool, truongclips_core::DbError> {
    let raw = path.to_string_lossy();
    Ok(db.find_clip_id_by_path(normalized)?.is_some()
        || (raw != normalized && db.find_clip_id_by_path(&raw)?.is_some()))
}

fn reserve_unique_dest_path(
    path: PathBuf,
    reserved: &ReservedDestinations,
    db_path: &std::path::Path,
) -> DestReservation {
    use truongclips_core::db::clip_path_key;
    let db = Database::open_for_capture(db_path).ok();
    let parent = path
        .parent()
        .map(|p| PathBuf::from(normalize_clip_path(p)))
        .unwrap_or_default();
    let normalized = |p: &std::path::Path| {
        parent
            .join(p.file_name().unwrap_or_default())
            .to_string_lossy()
            .into_owned()
    };
    let mut set = reserved.lock().unwrap_or_else(|e| e.into_inner());
    let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("clip");
    let ext = path.extension().and_then(|s| s.to_str()).unwrap_or("mp4");
    let mut picked = None;
    if let Some(db) = db {
        for idx in 0..=999 {
            let name = if idx == 0 {
                path.clone()
            } else {
                path.with_file_name(format!("{stem}_{idx}.{ext}"))
            };
            let full = normalized(&name);
            if set.contains(&clip_path_key(&full)) || path_occupied(&name) {
                continue;
            }
            // The library can still own a path whose video was moved,
            // including an entry in Recently Deleted.
            match library_owns_path(&db, &name, &full) {
                Ok(false) => {
                    picked = Some(name);
                    break;
                }
                Ok(true) => {}
                Err(_) => break,
            }
        }
    }
    // A locked database must not cost the user the capture. Use a unique
    // name and let the existing durable indexing queue handle the retry.
    let chosen = picked.unwrap_or_else(|| {
        path.with_file_name(format!("{stem}_{}.{ext}", uuid::Uuid::new_v4().simple()))
    });
    let key = clip_path_key(&normalized(&chosen));
    set.insert(key.clone());
    DestReservation {
        key,
        path: chosen,
        clock: None,
        camera: None,
        reserved: Arc::clone(reserved),
    }
}

mod saved_media;

type BookmarkRows = Vec<(i64, String, String, i64)>;

fn persist_pending(
    dir: &std::path::Path,
    clip: &NewClip,
    rows: &BookmarkRows,
    options: &SaveOptions,
) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let id = format!(
        "{}-{}-{}",
        Local::now().timestamp_micros(),
        std::process::id(),
        SNAPSHOT_SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = dir.join(format!("{id}.part"));
    std::fs::write(&tmp, serde_json::to_vec(&(clip, rows, options))?)?;
    std::fs::rename(tmp, dir.join(format!("{id}.json")))
}

fn defer_index(
    dir: &std::path::Path,
    clip: &NewClip,
    rows: &BookmarkRows,
    mut options: SaveOptions,
    ticket: Option<&Ticket>,
) -> std::io::Result<()> {
    if ticket.is_some_and(Ticket::freeze_pending_undo) {
        options.undone_at = Some(Local::now().timestamp());
    }
    let result = persist_pending(dir, clip, rows, &options);
    if let Some(ticket) = ticket {
        if result.is_ok() {
            ticket.pending(
                clip.file_path.clone(),
                "The library will retry automatically.".into(),
            );
        } else {
            ticket
                .saves()
                .conflict(&options.job_id, "File saved. Import it from its folder.");
        }
    }
    result
}

#[cfg(test)]
fn retry_pending(
    dir: &std::path::Path,
    db_path: &std::path::Path,
    pending: &mut std::collections::HashSet<String>,
    saves: &Saves,
) -> u64 {
    retry_pending_batch(
        dir,
        db_path,
        pending,
        saves,
        &mut Default::default(),
        &AtomicBool::new(false),
    )
}

// Idempotent even if the daemon exited between committing the row and deleting the receipt.
fn retry_pending_batch(
    dir: &std::path::Path,
    db_path: &std::path::Path,
    pending: &mut std::collections::HashSet<String>,
    saves: &Saves,
    probes: &mut saved_media::ProbeRetries,
    cancel: &AtomicBool,
) -> u64 {
    let mut attempted = false;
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
        let Ok((mut clip, mut rows, mut options)) =
            serde_json::from_slice::<(NewClip, BookmarkRows, SaveOptions)>(&bytes).or_else(|_| {
                serde_json::from_slice::<(NewClip, BookmarkRows)>(&bytes)
                    .map(|(clip, rows)| (clip, rows, SaveOptions::default()))
            })
        else {
            continue;
        };
        let path = std::path::Path::new(&clip.file_path);
        // Unplugged drives are retryable. A different file at the same
        // name must not inherit the original's edits, camera or Undo.
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            continue;
        };
        let key = truongclips_core::db::clip_path_key(&clip.file_path);
        if !meta.is_file()
            || meta.len() as i64 != clip.file_size_bytes
            || options.file_identity.as_ref().is_some_and(|id| {
                truongclips_core::db::file_identity(&meta).is_ok_and(|current| &current != id)
            })
        {
            saves.conflict(
                &options.job_id,
                &truongclips_core::DbError::CaptureConflict.to_string(),
            );
            let _ = std::fs::remove_file(entry.path());
            continue;
        }
        pending.insert(key.clone());
        if busy || added >= 8 {
            continue;
        }
        if options.needs_probe {
            // Keep library retries moving even when one drive is slow.
            if attempted || !probes.due(&key) || cancel.load(Ordering::Acquire) {
                continue;
            }
            attempted = true;
            let Some(info) = probes.check(&key, path, cancel) else {
                continue;
            };
            saved_media::refresh(&mut clip, &mut rows, info);
            options.needs_probe = false;
        }
        let row = match Database::open_for_capture(db_path)
            .and_then(|db| index_with_options(&db, &clip, &rows, &options, Some(saves)))
        {
            Ok(row) => row,
            Err(e @ truongclips_core::DbError::CaptureConflict) => {
                saves.conflict(&options.job_id, &e.to_string());
                pending.remove(&key);
                warn!("{e}");
                None
            }
            Err(truongclips_core::DbError::Io(_)) => continue,
            Err(_) => {
                busy = true;
                continue;
            }
        };
        let _ = std::fs::remove_file(entry.path());
        if row.is_some() {
            added += 1;
        }
    }
    probes.prune(pending);
    added
}

fn index_with_options(
    db: &Database,
    clip: &NewClip,
    rows: &BookmarkRows,
    options: &SaveOptions,
    saves: Option<&Saves>,
) -> Result<Option<truongclips_core::ClipRecord>, truongclips_core::db::DbError> {
    let row = db.insert_capture(clip, rows, options)?;
    if options.undone_at.is_some() {
        if let Some(saves) = saves {
            saves.trashed(&options.job_id, true);
        }
        return Ok(None);
    }
    if let (Some(saves), Some(record)) = (saves, row.as_ref()) {
        let missing = options.collection_id.as_ref().is_some_and(|id| {
            db.list_clip_collection_ids(&record.id)
                .is_ok_and(|ids| !ids.contains(id))
        });
        if saves.indexed(&options.job_id, record, missing) {
            let removed = db
                .soft_delete_clip(&record.id, Local::now().timestamp())
                .unwrap_or(false);
            saves.trashed(&options.job_id, removed);
            if removed {
                // Do not notify the UI about the previous "newest" clip.
                return Ok(None);
            }
        }
    } else if let Some(saves) = saves {
        saves.already_indexed(&options.job_id);
    }
    Ok(row)
}

/// Return a preview cache target only for a newly indexed clip whose
/// original and audio-only muxes can safely share the same timeline.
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
    ticket: Option<&Ticket>,
    camera: Option<&CameraWindow>,
) -> Result<Option<truongclips_core::ClipRecord>, String> {
    let metadata = std::fs::symlink_metadata(path).ok();
    let detector = platform_detector();
    let drive_uuid = detector
        .resolve_volume_for_path(path)
        .ok()
        .flatten()
        .map(|v| v.drive_uuid);

    let probed = saved_media::probe(path, cancel);
    let metadata = metadata.or_else(|| std::fs::symlink_metadata(path).ok());
    let identity = metadata
        .as_ref()
        .and_then(|m| truongclips_core::db::file_identity(m).ok());
    let size = metadata
        .map(|m| m.len() as i64)
        .or_else(|| probed.as_ref().map(|p| p.file_size_bytes))
        .unwrap_or(0);
    let duration_ms = probed
        .as_ref()
        .map(|p| p.duration_ms)
        .or_else(|| {
            camera
                .filter(|_| !cancel.is_some_and(|c| c.load(Ordering::Acquire)))
                .and_then(|_| saved_media::movie_duration(path))
        })
        .unwrap_or(0);
    let mut health = serde_json::json!({
        "dropped_frames": delivery.dropped,
        "duplicated_frames": delivery.duplicated,
        "source_repeats": delivery.source_repeats,
        "encoded_fps": delivery.encoded_fps,
        "recording_interrupted": matches!(delivery.warning, Some(SaveWarning::LowDisk | SaveWarning::Privacy | SaveWarning::DisplayChanged | SaveWarning::WorkerExited)),
        "save_warning": delivery.warning,
        "avg_fps": delivery.fps,
        "stalled": delivery.stalled,
    });
    if let Some(camera) = camera {
        if let Some(ticket) = ticket {
            ticket.phase(SavePhase::FinishingFacecam);
        }
        match camera.save(path, saved_at, duration_ms, cancel) {
            Ok(Some(track)) => {
                // Ignore normal startup / fragment rounding at the edges.
                if track.offset_ms > 1000
                    || track.offset_ms.saturating_add(track.duration_ms) < duration_ms - 1000
                {
                    health["facecam_partial"] = true.into();
                }
                health["facecam"] = serde_json::json!(track);
            }
            error => {
                if let Err(e) = error {
                    warn!("Could not save optional facecam layer: {e}");
                }
                health["facecam_missing"] = serde_json::json!(true);
            }
        }
    }
    if let Some(ticket) = ticket {
        health["capture_id"] = serde_json::json!(&ticket.options.job_id);
    }
    let now_ts = ticket.map_or_else(|| Local::now().timestamp(), |t| t.created_ms / 1000);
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
        health_json: health.to_string(),
    };

    let mut bm_rows: Vec<(i64, String, String, i64)> = Vec::new();
    for bm in bookmarks {
        let age_ms = saved_at
            .saturating_duration_since(bm.dropped_at)
            .as_millis() as i64;
        let ts_ms = if probed.is_none() {
            age_ms // resolved once a retry knows the exact encoded duration
        } else if age_ms <= duration_ms {
            duration_ms - age_ms
        } else {
            continue;
        };
        let safe_source = if bm.source == "voice" {
            "voice".to_string()
        } else {
            "manual".to_string()
        };
        bm_rows.push((ts_ms, bm.note, safe_source, now_ts));
    }

    let mut options = ticket.map(|t| t.options.clone()).unwrap_or_default();
    options.file_identity = identity;
    let db_path = ticket.map_or_else(default_db_path, |t| t.saves().db_path().to_owned());
    if probed.is_none() {
        warn!("Deferring the saved clip's library entry until its metadata is readable");
        options.needs_probe = true;
        defer_index(
            &db_path.with_file_name("pending-clips"),
            &new_clip,
            &bm_rows,
            options,
            ticket,
        )
        .map_err(|e| format!("Clip saved, but the library couldn't queue it: {e}"))?;
        return Ok(None);
    }
    match Database::open_for_capture(&db_path).and_then(|db| {
        index_with_options(
            &db,
            &new_clip,
            &bm_rows,
            &options,
            ticket.map(Ticket::saves),
        )
    }) {
        Ok(row) => {
            if row.is_some() {
                CLIPS_SAVED.fetch_add(1, Ordering::Relaxed);
            }
            // FFmpeg's make_zero can shift an audio-only output when
            // video leads the earliest audio. Preserve the original gap.
            Ok(row.filter(|_| probed.is_some_and(|p| p.audio_starts_at_origin)))
        }
        Err(err @ truongclips_core::DbError::CaptureConflict) => {
            if let Some(ticket) = ticket {
                ticket.fail(&err.to_string());
            }
            Err(err.to_string())
        }
        Err(err) => {
            warn!("Library update delayed for '{}': {err}", path.display());
            let detail = match defer_index(
                &db_path.with_file_name("pending-clips"),
                &new_clip,
                &bm_rows,
                options,
                ticket,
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
}
impl RecoveryScan {
    fn new() -> Self {
        Self {
            started: std::time::SystemTime::now(),
            root: None,
            work: Vec::new(),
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
            let normalized_dir = PathBuf::from(normalize_clip_path(&dir));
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
                let full = clip_path_key(&normalized_dir.join(name).to_string_lossy());
                if known.contains(&key)
                    || pending.contains(&key)
                    || known.contains(&full)
                    || pending.contains(&full)
                {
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
        // pop() sessions first so an already published DVR is paired with
        // its verified backup before a normal MP4 scan can claim it.
        work.sort_unstable_by_key(|p| p.extension().is_some_and(|e| e == "mkv"));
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
            if !meta.is_file() || !meta.modified().is_ok_and(|t| t < self.started) {
                continue;
            }
            match db.recovery_excluded(&source) {
                Ok(true) => continue,
                Err(_) => {
                    self.work.push(source);
                    break;
                }
                Ok(false) => {}
            }
            let path = match name.strip_suffix(".session.mkv") {
                Some(stem) => source.with_file_name(format!("{stem}.mp4")),
                None => source.clone(),
            };
            let key = truongclips_core::db::clip_path_key(&path.to_string_lossy());
            let normalized = normalize_clip_path(&path);
            if pending.contains(&key)
                || pending.contains(&truongclips_core::db::clip_path_key(&normalized))
            {
                continue;
            }
            let backup = (path != source).then_some(source.as_path());
            let probe = || {
                truongclips_media::probe_clip_cancellable(&path, Some(cancel))
                    .map_err(|e| e.to_string())
            };
            let result = if backup.is_some() {
                match library_owns_path(&db, &path, &normalized) {
                    Ok(true) => continue,
                    Err(_) => {
                        self.work.push(source);
                        break;
                    }
                    Ok(false) => {}
                }
                match std::fs::symlink_metadata(&path) {
                    Ok(m) if m.is_file() => match db.published_by_recovery(&source, &path) {
                        Ok(true) => probe(),
                        Ok(false) => continue,
                        Err(_) => {
                            self.work.push(source);
                            break;
                        }
                    },
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        crate::capture_engine::recover_interrupted_session(
                            &source,
                            &path,
                            cancel,
                            Some(&db),
                        )
                    }
                    _ => continue,
                }
            } else {
                probe()
            };
            let p = match result {
                Ok(p) => p,
                Err(e) => {
                    if cancel.load(Ordering::Acquire) {
                        self.work.push(source);
                        break;
                    }
                    if backup.is_some() {
                        warn!("Session recovery left the original in place: {e}");
                    }
                    continue;
                }
            };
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
                health_json: if backup.is_some() {
                    r#"{"recording_interrupted":true}"#.into()
                } else {
                    "{}".into()
                },
            };

            match db.insert_recovered_clip(&clip, backup) {
                Ok(Some(_)) => added += 1,
                Ok(None) => {}
                Err(_) => {
                    self.work.push(source);
                    break;
                }
            }
        }
        added
    }
}

/// Directory work must advance even if an OS probe waits on an unplugged
/// volume or foreground changes keep resetting the window poll. Poll both
/// futures in one task so shutdown also stops scheduling new scans.
async fn watch_with_ring_maintenance(
    state: Arc<RwLock<DaemonState>>,
    mut scans: tokio::time::Interval,
    watcher: impl std::future::Future<Output = ()>,
) {
    scans.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let maintain = async {
        loop {
            scans.tick().await;
            start_ring_maintenance(&state).await;
        }
    };
    tokio::select! {
        _ = watcher => {}
        _ = maintain => {}
    }
}

async fn start_ring_maintenance(state: &Arc<RwLock<DaemonState>>) {
    let (request, job) = {
        let mut guard = state.write().await;
        if guard.shutting_down {
            return;
        }
        let Some(request) = guard.capture.begin_maintenance() else {
            return;
        };
        (request, JobGuard::acquire(&guard.in_flight_jobs))
    };
    let state = Arc::clone(state);
    tokio::spawn(async move {
        let _job = job;
        let Ok(Some(update)) = tokio::task::spawn_blocking(move || request.run()).await else {
            return;
        };
        let detached = {
            let mut guard = state.write().await;
            if guard.shutting_down {
                return;
            }
            let game = guard.game_in_foreground;
            let detached = guard.capture.finish_maintenance(update, game);
            if detached.is_some() {
                guard.sync_facecam();
            }
            detached
        };
        if let Some(child) = detached {
            let _ = tokio::task::spawn_blocking(move || child.stop_blocking()).await;
        }
    });
}

async fn run_watcher_cycle(state: &Arc<RwLock<DaemonState>>, focus_only: bool) {
    let (output_dir, ring_dir, do_slow_poll, probe_displays, target) = {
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
            slow || (!focus_only && matches!(guard.capture_target, CaptureTarget::Monitor { .. })),
            guard.capture_target.clone(),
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
            (vol, cache_vol, Some((on_batt, recorders)))
        } else {
            (None, None, None)
        };
        WatcherProbeResult {
            fg: detector.foreground_app().ok().flatten(),
            volume,
            cache_volume,
            slow_poll,
            monitors: probe_displays.then(|| {
                let list = detector.list_monitors().unwrap_or_default();
                let devices = PreprobedCaptureDevices::default();
                let devices = if do_slow_poll {
                    devices.with_display(&target, &list)
                } else {
                    devices
                };
                (list, devices)
            }),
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
                apply_watcher_result(state,WatcherProbeResult{fg,volume:None,cache_volume:None,slow_poll:None,monitors:None}).await;
            }
        }
    }
}

async fn apply_watcher_result(state: &Arc<RwLock<DaemonState>>, probe: WatcherProbeResult) {
    let (mut effects, watcher_job, watcher_fin, cancel_remux, saves) = {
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
        (
            eff,
            job_guard,
            fin_guard,
            Arc::clone(&guard.cancel_remux),
            guard.saves.clone(),
        )
    };

    if watcher_job.is_none() {
        return;
    }
    // Issue the interruption notice before any potentially slow child
    // shutdown. The same receipt follows this recording through recovery.
    let recovery = effects.crashed_session_to_salvage.take().map(|session| {
        let ticket = saves.recording(session.3.clone(), effects.saved_at, effects.meta.3.warning);
        (session, ticket)
    });
    let finalizing = effects.session_to_finalize.take().map(|session| {
        let ticket = saves.recording(session.3.clone(), effects.saved_at, effects.meta.3.warning);
        (session, ticket)
    });
    // Keep listening for privacy events while old workers flush or large sessions
    // remux. Job guards still keep shutdown and macOS capture restart serialized.
    tokio::spawn(async move {
        let _guards = (watcher_job, watcher_fin);
        let mut finalizing = finalizing;
        // Signal the session before waiting for the replay process to drain.
        if let Some(((child, _, _, _), _)) = finalizing.as_mut() {
            child.request_stop();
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
        if let Some((session_handle, ticket)) = finalizing {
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
                        Some(&ticket),
                        _dest_res.as_ref().and_then(|r| r.camera.as_ref()),
                    );
                }
            })
            .await;
        }
        if let Some(((fatal_child, temp_mkv, dest_mp4, game), ticket)) = recovery {
            let (w, h, fps, delivery) = effects.meta;
            let bms = bookmarks_opt.take().unwrap_or_default();
            let res_guard = session_res_opt.take();
            let cancel_flag = Arc::clone(&cancel_remux);
            let _ = tokio::task::spawn_blocking(move || {
                let _dest_res = res_guard;
                if let Some(child) = fatal_child {
                    stop_child_blocking(child);
                }
                if let Ok(meta) = std::fs::symlink_metadata(&temp_mkv) {
                    if meta.is_file() && meta.len() == 0 {
                        let _ = std::fs::remove_file(&temp_mkv);
                    }
                    if meta.len() <= 1024 {
                        ticket.fail("Recording stopped before any video was saved.");
                        return;
                    }
                }
                // A stopped writer can leave a readable header but a truncated
                // tail. Verify duration, audio tracks and color before retiring
                // the live temporary file. Leave it intact on any failure.
                let journal = Database::open_for_capture(ticket.saves().db_path()).ok();
                if let Err(e) = recover_interrupted_session(
                    &temp_mkv,
                    &dest_mp4,
                    &cancel_flag,
                    journal.as_ref(),
                ) {
                    warn!("Could not finish the interrupted recording: {e}");
                    ticket.fail(
                        "Recording interrupted. Check the recording folder for the original video.",
                    );
                    return;
                }
                if index_saved_clip_detached(
                    &dest_mp4,
                    &game,
                    w,
                    h,
                    fps,
                    delivery,
                    bms,
                    saved_at,
                    Some(&cancel_flag),
                    Some(&ticket),
                    _dest_res.as_ref().and_then(|r| r.camera.as_ref()),
                )
                .is_ok()
                    && std::fs::remove_file(&temp_mkv).is_ok()
                {
                    if let Some(db) = journal {
                        let _ = db.forget_publication(&temp_mkv);
                    }
                }
            })
            .await;
        }
    });
}

struct ReplayIntent {
    at: Instant,
    voice: bool,
    custom: Option<Command>,
}
fn save_error(message: impl Into<String>) -> (IpcResponse, bool) {
    (
        IpcResponse::Error {
            code: "save_replay_failed".into(),
            message: message.into(),
        },
        false,
    )
}

// Acknowledge the receipt immediately, regardless of the length of the
// transfer. Keep all heavy IO off the IPC connection and the shortcut loop.
async fn queue_replay(
    state: &Arc<RwLock<DaemonState>>,
    tag: Option<String>,
    intent: Option<ReplayIntent>,
) -> (IpcResponse, bool) {
    let shortcut = intent.as_ref().map(|intent| intent.at);
    match accept_replay(state, tag, intent).await {
        Ok(job) => {
            let state = Arc::clone(state);
            tokio::spawn(async move {
                let (response, _) = finish_replay(&state, job).await;
                info!("SaveReplay handled -> {response:?}");
            });
            (
                IpcResponse::Ack {
                    message: "Saving replay…".into(),
                },
                false,
            )
        }
        Err((code, message)) => {
            if let Some(trigger) = shortcut {
                let guard = state.read().await;
                if !guard.shutting_down && !guard.sensitive_paused && !guard.privacy_mode {
                    guard
                        .saves
                        .rejected(guard.active_game.as_deref(), &message, trigger);
                }
            }
            (
                IpcResponse::Error {
                    code: code.into(),
                    message,
                },
                false,
            )
        }
    }
}

struct AcceptedReplay {
    ticket: Arc<Ticket>,
    _job: JobGuard,
    _saving: SavingInFlightGuard,
    plan: ReplayPlan,
}

// Accept in input order. Only the slow part (reactions, staging, writing
// and indexing) runs asynchronously so immediate Undo always sees the job.
async fn accept_replay(
    state: &Arc<RwLock<DaemonState>>,
    tag: Option<String>,
    intent: Option<ReplayIntent>,
) -> Result<AcceptedReplay, (&'static str, String)> {
    let intent = intent.unwrap_or_else(|| ReplayIntent {
        at: Instant::now(),
        voice: false,
        custom: None,
    });
    let mut guard = state.write().await;
    if guard.shutting_down {
        return Err((
            "shutting_down",
            "The recorder is restarting. Try again in a moment.".into(),
        ));
    }
    let stats = guard.capture.ring_stats();
    if !guard.replay_enabled {
        guard.play_chime(ChimeKind::Warning);
        return Err((
            "replay_disabled",
            "Instant Replay is turned off. Turn it on in the Recorder tab to capture clips.".into(),
        ));
    }
    if guard.should_pause_ring() || guard.capture.is_paused() {
        return Err((
            "replay_paused",
            "Instant Replay is paused. Resume capture before saving.".into(),
        ));
    }
    if stats.segment_count == 0 {
        guard.play_chime(ChimeKind::Warning);
        #[cfg(target_os = "macos")]
        if !truongclips_platform_mac::has_screen_recording_permission() {
            return Err(("screen_permission_missing", "Screen Recording permission is needed. Open Settings > Mac Permissions to allow TruongClips, then restart the app.".into()));
        }
        return Err((
            "save_replay_failed",
            "Nothing recorded yet. Try again in a few seconds.".into(),
        ));
    }
    if intent.voice && (guard.voice_since > intent.at || guard.privacy_mode) {
        return Err(("save_replay_failed", "Voice capture is paused.".into()));
    }
    let duration = guard.config.buffer.duration_secs;
    let (cutoff, window, historical) = if let Some(ref c) = intent.custom {
        if c.offset_secs > 0
            && (c.offset_secs > duration || c.offset_secs as f32 > stats.buffered_secs + 1.0)
        {
            guard.play_chime(ChimeKind::Warning);
            return Err((
                "save_replay_failed",
                "That moment is no longer in the replay buffer.".into(),
            ));
        }
        let Some(center) = intent
            .at
            .checked_sub(Duration::from_secs(c.offset_secs.into()))
        else {
            return Err(("save_replay_failed", "Invalid replay time.".into()));
        };
        let end = center + Duration::from_secs(c.after_secs.into());
        (end, c.before_secs + c.after_secs, c.offset_secs != 0)
    } else {
        let after = if intent.voice {
            guard.config.ai.wake_word_post_secs
        } else {
            0
        };
        (
            intent.at + Duration::from_secs(after.into()),
            duration,
            false,
        )
    };
    // Custom windows may not cross an interval where capture was private
    // or suspended, even if prior generations are still in the ring.
    let mut limit = window;
    if let Some(c) = &intent.custom {
        limit = limit.min(duration.saturating_sub(c.offset_secs) + c.after_secs);
        if let Some(edge) = guard.replay_boundary {
            let usable = cutoff.saturating_duration_since(edge).as_secs().min(3630) as u32;
            limit = limit.min(usable);
        }
        if limit <= c.after_secs {
            return Err((
                "save_replay_failed",
                "That moment is outside the available replay.".into(),
            ));
        }
    }
    let moment = intent
        .custom
        .as_ref()
        .and_then(|c| {
            intent
                .at
                .checked_sub(Duration::from_secs(c.offset_secs.into()))
        })
        .unwrap_or(intent.at);
    let game = guard
        .game_history
        .iter()
        .rev()
        .find(|(since, _)| *since <= moment)
        .map_or(&guard.active_game, |(_, game)| game)
        .clone()
        .unwrap_or_else(|| "Desktop".into());
    let ticket = match guard.saves.begin(
        game.clone(),
        window,
        intent.at,
        cutoff,
        intent.voice.then_some(guard.config.hotkeys.undo_seconds),
        intent.custom.as_ref(),
    ) {
        Ok(t) => Arc::new(t),
        Err(e) => {
            guard.play_chime(ChimeKind::Warning);
            return Err(("save_replay_failed", e));
        }
    };
    // Acknowledge only a successfully reserved job, before any post-roll,
    // staging or disk work. The save receipt reports the final outcome.
    guard.play_chime(ChimeKind::ReplayAccepted);
    if intent.custom.is_some() && cutoff > Instant::now() {
        guard.capture.retain_reactions(cutoff);
    }
    Ok(AcceptedReplay {
        ticket,
        _job: JobGuard::acquire(&guard.in_flight_jobs),
        _saving: SavingInFlightGuard::acquire(),
        plan: ReplayPlan {
            // Lease before post-roll so the camera ring cannot prune the
            // start of a long reaction. Recheck consent at snapshot time.
            camera_lease: guard.facecam.replay(cutoff, limit),
            saved_at: cutoff,
            game,
            limit,
            historical,
            custom: intent.custom,
            tag,
        },
    })
}

async fn finish_replay(
    state: &Arc<RwLock<DaemonState>>,
    accepted: AcceptedReplay,
) -> (IpcResponse, bool) {
    let AcceptedReplay {
        ticket,
        plan,
        _job,
        _saving,
    } = accepted;
    let result = write_replay(state, plan, &ticket).await;
    if let IpcResponse::Error { message, .. } = &result.0 {
        ticket.fail(message);
    }
    if ticket.canceled() {
        (
            IpcResponse::Ack {
                message: "Replay canceled.".into(),
            },
            false,
        )
    } else {
        result
    }
}

struct ReplayPlan {
    camera_lease: Option<CameraWindow>,
    saved_at: Instant,
    game: String,
    limit: u32,
    historical: bool,
    custom: Option<Command>,
    tag: Option<String>,
}

async fn discard_staged(path: PathBuf) {
    let _ = tokio::task::spawn_blocking(move || std::fs::remove_dir_all(path)).await;
}

async fn restore_bookmarks(
    state: &Arc<RwLock<DaemonState>>,
    bookmarks: Vec<PendingBookmark>,
    warn: bool,
) {
    let mut guard = state.write().await;
    for bm in bookmarks {
        if guard.pending_bookmarks.len() < MAX_PENDING_BOOKMARKS {
            guard.pending_bookmarks.push(bm);
        }
    }
    if warn {
        guard.play_chime(ChimeKind::Warning);
    }
}

fn replay_warning(target: Option<f64>, actual: Option<f64>) -> Option<SaveWarning> {
    let target = target?;
    let Some(end) = actual else {
        return Some(SaveWarning::TimingUnknown);
    };
    // Ignore encoder priming and timestamp rounding at segment boundaries.
    let ms = ((target - end) * 1000.0).round() as u64;
    (ms > 250).then_some(SaveWarning::MissingEnd { ms })
}

async fn write_replay(
    state: &Arc<RwLock<DaemonState>>,
    plan: ReplayPlan,
    ticket: &Arc<Ticket>,
) -> (IpcResponse, bool) {
    let ReplayPlan {
        camera_lease,
        saved_at,
        game,
        limit,
        historical,
        custom,
        tag,
    } = plan;
    if saved_at > Instant::now() {
        // No periodic polling during post-roll. Privacy, cancellation and
        // shutdown all signal this receipt and leave the other jobs alone.
        tokio::select! {
            biased;
            _ = ticket.wait_for_cancel() => return save_error("Replay canceled."),
            _ = tokio::time::sleep_until(saved_at.into()) => {}
        }
    }
    ticket.phase(SavePhase::Preparing);
    let (snap, cancel_remux, mut camera, measure) = {
        let guard = state.read().await;
        if ticket.canceled()
            || guard.shutting_down
            || guard.should_pause_ring()
            || guard.capture.is_paused()
        {
            return save_error("Capture paused before this replay could finish.");
        }
        (
            guard.capture.remux_snapshot(),
            Arc::clone(&guard.cancel_remux),
            guard.facecam.replay(saved_at, limit),
            guard.capture.replay_health_reader(),
        )
    };
    // The snapshot now owns its own lease. A toggle or a display reset
    // must never attach footage from a previous consent interval.
    drop(camera_lease);
    let camera_origin = snap.media_clock_origin;
    let multiple_generations = snap.generations.len() > 1;
    let active_codec = snap.active_codec;
    let fallback_seg_secs = f64::from(snap.segment_secs.max(1));
    let target_media_end_secs = snap
        .media_clock_origin
        .filter(|origin| saved_at > *origin)
        .map(|origin| saved_at.duration_since(origin).as_secs_f64());
    if historical && target_media_end_secs.is_none() {
        return save_error("That moment predates this capture session.");
    }
    let tail = custom.as_ref().map(|_| limit + snap.segment_secs * 2);
    let center_from_end = custom.as_ref().map_or(0., |c| f64::from(c.after_secs));
    // Stage finalized segments completely off-lock in `spawn_blocking` BEFORE draining bookmarks!
    let staging = Arc::clone(ticket);
    let staged_res = tokio::task::spawn_blocking(move || {
        stage_remux_segments_with_timing(
            &snap,
            true,
            tail,
            target_media_end_secs,
            Some(&staging.cancel),
        )
    })
    .await;
    let (stage_dir, segments, trim_tail_secs, delivery, saved_at) = match staged_res {
        _ if ticket.canceled() => {
            if let Ok(Ok(staged)) = staged_res {
                discard_staged(staged.stage_dir).await;
            }
            return save_error("Replay canceled.");
        }
        Ok(Ok(staged)) => {
            let trim_tail = match (target_media_end_secs, staged.last_segment_media_end_secs) {
                (Some(target), Some(seg_end)) if seg_end > target => Some(seg_end - target),
                _ => None,
            };
            if ticket.canceled()
                || (historical
                    && !matches!((target_media_end_secs,staged.last_segment_media_end_secs),(Some(t),Some(e)) if e>=t-0.25 && e-t<=fallback_seg_secs*2.5 && staged.segments.len() as f64*fallback_seg_secs>e-t+center_from_end))
            {
                discard_staged(staged.stage_dir).await;
                return save_error("That moment is no longer available.");
            }
            if let Some(camera) = &mut camera {
                camera.align_replay(
                    camera_origin,
                    staged.last_segment_media_end_secs,
                    multiple_generations,
                );
            }
            let end = camera_origin
                .and_then(|origin| {
                    origin.checked_add(
                        Duration::try_from_secs_f64(staged.last_segment_media_end_secs?).ok()?,
                    )
                })
                .map_or(saved_at, |t| saved_at.min(t));
            let mut delivery =
                if multiple_generations && staged.last_segment_media_end_secs.is_none() {
                    Delivery::default()
                } else {
                    measure(end, limit)
                };
            if let Some(warning) =
                replay_warning(target_media_end_secs, staged.last_segment_media_end_secs)
            {
                delivery.warning = Some(warning);
                ticket.warn(warning);
            }
            (staged.stage_dir, staged.segments, trim_tail, delivery, end)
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

    let (raw_dest, reserved, w, h, fps, bookmarks, cache) = {
        let mut guard = state.write().await;
        if guard.shutting_down || ticket.canceled() {
            drop(guard);
            discard_staged(stage_dir).await;
            return (
                IpcResponse::Error {
                    code: "shutting_down".into(),
                    message: "The recorder is restarting. Try again in a moment.".into(),
                },
                false,
            );
        }
        guard.saved_replay_count += 1;
        let mut ctx = NamingContext::new(&game, Local::now());
        ctx.tag = tag;
        let raw_dest = render_clip_path(
            &guard.config.output_dir,
            guard.config.nvidia_folder_structure,
            &guard.config.naming_template,
            &ctx,
        );
        let (bookmarks, later): (Vec<_>, Vec<_>) =
            guard.pending_bookmarks.drain(..).partition(|b| {
                b.dropped_at <= saved_at
                    && saved_at.duration_since(b.dropped_at)
                        <= Duration::from_secs(u64::from(limit))
            });
        guard.pending_bookmarks.extend(later);
        let reserved = Arc::clone(&guard.reserved_dest_paths);
        (
            raw_dest,
            reserved,
            guard.config.recording.width,
            guard.config.recording.height,
            guard.config.recording.fps,
            bookmarks,
            guard.cache_dir.clone(),
        )
    };

    let game_for_task = game.clone();
    let bookmarks_backup = bookmarks.clone();
    // Pin each replay's segments before waiting. Concurrent voice, shortcut and UI
    // saves must not multiply the disk bandwidth or move a queued replay's cutoff.
    static REPLAY_WRITER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    ticket.phase(SavePhase::Queued);
    let _writer = tokio::select! {
        biased;
        _ = ticket.wait_for_cancel() => {
            discard_staged(stage_dir).await;
            restore_bookmarks(state, bookmarks_backup, false).await;
            return save_error("Replay canceled.");
        }
        lock = REPLAY_WRITER.lock() => lock,
    };
    ticket.phase(SavePhase::Saving);
    let writer = Arc::clone(ticket);
    let res = tokio::task::spawn_blocking(move || {
        let dest_reservation =
            reserve_unique_dest_path(raw_dest, &reserved, writer.saves().db_path());
        let dest = dest_reservation.path.clone();
        let mut editor_input = EditorInput::new(&cache);
        let (count, dest) = remux_staged_segments_to_mp4_with_tail_trim(
            &stage_dir,
            &segments,
            &dest,
            active_codec,
            trim_tail_secs,
            Some(limit),
            fallback_seg_secs,
            Some(&writer.cancel),
            Some(Arc::clone(&writer.percent)),
            &mut editor_input,
        )?;
        writer.phase(SavePhase::Finishing);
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
            Some(&writer),
            camera.as_ref(),
        )
        .map(|clip| {
            if let Some(row) = clip {
                editor_input.publish(&dest, &row);
            }
        });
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
        Ok(Ok((dest, _, Ok(())))) => (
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
        ),
        Ok(Err(err)) => {
            // Restore drained bookmarks if remux failed so user doesn't lose them.
            restore_bookmarks(state, bookmarks_backup, !ticket.canceled()).await;
            (
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: err,
                },
                false,
            )
        }
        Err(err) => {
            restore_bookmarks(state, bookmarks_backup, !ticket.canceled()).await;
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

async fn undo_replay(
    state: &Arc<RwLock<DaemonState>>,
    id: Option<&str>,
    at: Instant,
) -> (IpcResponse, bool) {
    let saves = state.read().await.saves.clone();
    let msg = match saves.undo(id, at) {
        Ok(None) => "Replay canceled.",
        Ok(Some((job, clip))) => {
            let db_path = saves.db_path().to_owned();
            let ok = tokio::task::spawn_blocking(move || {
                Database::open_for_capture(&db_path)
                    .and_then(|db| db.soft_delete_clip(&clip, Local::now().timestamp()))
                    .unwrap_or(false)
            })
            .await
            .unwrap_or(false);
            saves.trashed(&job, ok);
            if !ok {
                return save_error("Could not move this replay to Recently Deleted.");
            }
            "Replay moved to Recently Deleted."
        }
        Err(e) => return save_error(e),
    };
    (
        IpcResponse::Ack {
            message: msg.into(),
        },
        false,
    )
}

async fn drop_bookmark(
    state: &Arc<RwLock<DaemonState>>,
    note: String,
    source: String,
    dropped_at: Instant,
) -> (IpcResponse, bool) {
    let mut guard = state.write().await;
    let trimmed_note: String = note.chars().take(MAX_BOOKMARK_NOTE_CHARS).collect();
    let safe_source = if source == "voice" {
        "voice".to_string()
    } else {
        "manual".to_string()
    };
    if guard.shutting_down
        || guard.sensitive_paused
        || guard.low_disk_paused
        || (!guard.replay_enabled && guard.recorder_state != RecorderState::RecordingSession)
        || (safe_source == "voice" && (guard.privacy_mode || dropped_at < guard.voice_since))
    {
        return save_error("Start recording or enable replay before adding a bookmark.");
    }
    let bookmark = PendingBookmark {
        dropped_at,
        note: trimmed_note.clone(),
        source: safe_source,
    };
    if guard.recorder_state == RecorderState::RecordingSession
        && guard
            .session_started
            .is_some_and(|start| dropped_at >= start)
    {
        if guard.session_bookmarks.len() >= MAX_PENDING_BOOKMARKS {
            guard.session_bookmarks.remove(0);
        }
        guard.session_bookmarks.push(bookmark.clone());
    }
    if guard.replay_enabled && !guard.should_pause_ring() {
        if guard.pending_bookmarks.len() >= MAX_PENDING_BOOKMARKS {
            guard.pending_bookmarks.remove(0);
        }
        guard.pending_bookmarks.push(bookmark);
    }
    guard.play_chime(ChimeKind::BookmarkDropped);
    (
        IpcResponse::Ack {
            message: format!("Bookmark added: {trimmed_note}"),
        },
        false,
    )
}

async fn dispatch_request(
    state: &Arc<RwLock<DaemonState>>,
    request: IpcRequest,
) -> (IpcResponse, bool) {
    dispatch_at(state, request, Instant::now(), false).await
}

async fn dispatch_at(
    state: &Arc<RwLock<DaemonState>>,
    request: IpcRequest,
    triggered: Instant,
    voice: bool,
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
        IpcRequest::WaitForSave { pid, revision } => {
            // One short, interruptible wait in place of the tray's status
            // poll. Never hold the recorder lock while the tray is idle.
            let mut changes = state.read().await.saves.subscribe();
            let current_pid = std::process::id();
            if pid == current_pid && *changes.borrow_and_update() == revision {
                let _ = tokio::time::timeout(Duration::from_millis(1500), changes.changed()).await;
            }
            let guard = state.read().await;
            let latest = *changes.borrow();
            let changed = pid != current_pid || revision != latest;
            let update = truongclips_core::ipc::SaveUpdate {
                pid: current_pid,
                revision: latest,
                clips_saved: CLIPS_SAVED.load(Ordering::Relaxed),
                in_game: guard.game_in_foreground,
                enabled: guard.config.daemon.borderless_toast_enabled,
                seconds: guard.config.daemon.borderless_toast_secs,
                discord_mb: guard.config.export.discord_default_target_mb,
                notices: if changed {
                    guard.saves.notices()
                } else {
                    Vec::new()
                },
            };
            (IpcResponse::SaveUpdate(Box::new(update)), false)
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
                Ok(Ok(list)) => (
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
                ),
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
        IpcRequest::StopCamera => {
            let mut guard = state.write().await;
            guard.camera_stop_generation = guard.camera_stop_generation.wrapping_add(1);
            guard.config.facecam.replay = false;
            guard.config.facecam.recording = false;
            guard.detach_camera();
            (
                IpcResponse::Ack {
                    message: "Camera stop requested.".into(),
                },
                false,
            )
        }
        IpcRequest::RetryMicrophone { device_id } => {
            let mut guard = state.write().await;
            if !guard.shutting_down && guard.config.audio.mic_device_id.as_ref() == Some(&device_id)
            {
                guard.voice_since = Instant::now();
                crate::audio_feed::retry_mic(&device_id);
            }
            (
                IpcResponse::Ack {
                    message: "Microphone checked.".into(),
                },
                false,
            )
        }
        IpcRequest::RetryCamera => {
            let mut guard = state.write().await;
            if !guard.shutting_down && guard.facecam.failed() {
                guard.detach_camera();
                guard.sync_facecam();
            }
            (
                IpcResponse::Ack {
                    message: "Camera checked.".into(),
                },
                false,
            )
        }
        IpcRequest::RefreshVoiceModel => {
            let mut guard = state.write().await;
            if !guard.shutting_down && guard.wake_listener.is_none() {
                guard.apply_wake_word();
            }
            (
                IpcResponse::Ack {
                    message: "Voice model checked.".into(),
                },
                false,
            )
        }
        IpcRequest::ReloadConfig => {
            let (cfg_path, _probe_job, stop_generation) = {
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
                    guard.camera_stop_generation,
                )
            };
            let loaded = tokio::task::spawn_blocking(move || {
                let cfg = AppConfig::load_or_default(&cfg_path);
                let mons = platform_detector().list_monitors().unwrap_or_default();
                let preprobed = cfg
                    .as_ref()
                    .map(|c| {
                        PreprobedCaptureDevices::default()
                            .with_display(&c.recording.capture_target, &mons)
                    })
                    .unwrap_or_default();
                (cfg, mons, preprobed)
            })
            .await;
            let Ok((Ok(mut cfg), mons, preprobed)) = loaded else {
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
                // An older reload can finish probing monitors after a camera
                // stop. Don't reopen a device on the strength of its stale copy.
                if stop_generation != guard.camera_stop_generation {
                    cfg.facecam = guard.config.facecam.clone();
                }
                let voice_changed = guard.privacy_mode != cfg.audio.privacy_mode_active
                    || guard.config.audio.mic_device_id != cfg.audio.mic_device_id
                    || guard.config.ai.wake_word_enabled != cfg.ai.wake_word_enabled
                    || guard.config.ai.wake_word_phrase != cfg.ai.wake_word_phrase
                    || guard.config.hotkeys.commands != cfg.hotkeys.commands;
                if voice_changed || guard.replay_enabled != cfg.buffer.enabled {
                    guard.voice_since = Instant::now();
                }
                if guard.replay_enabled != cfg.buffer.enabled {
                    guard.replay_boundary = Some(guard.voice_since);
                    guard.saves.interrupt(false);
                }
                if cfg.audio.privacy_mode_active || !cfg.buffer.enabled {
                    guard.saves.disarm();
                }
                guard.privacy_mode = cfg.audio.privacy_mode_active;
                guard.replay_enabled = cfg.buffer.enabled;
                crate::audio_feed::set_mic_muted(guard.privacy_mode);
                crate::audio_feed::set_mic_device_id(cfg.audio.mic_device_id.clone());
                crate::audio_feed::set_voice_apps(cfg.audio.voice_apps.clone());
                if guard.capture_target != cfg.recording.capture_target {
                    if guard.recorder_state == RecorderState::RecordingSession
                        || guard.session_finalizing.load(Ordering::Acquire) != 0
                    {
                        cfg.recording.capture_target = guard.capture_target.clone();
                    } else {
                        guard.replay_boundary = Some(Instant::now());
                        guard.saves.interrupt(false);
                    }
                }
                guard.capture_target = cfg.recording.capture_target.clone();
                guard.monitors_cached = mons;
                if guard.config.hotkeys != cfg.hotkeys {
                    if let Some(ref hk) = guard.hotkey_controller {
                        hk.reload(cfg.hotkeys.clone());
                    }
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
                if guard.config.facecam.device != cfg.facecam.device || guard.facecam.failed() {
                    guard.detach_camera();
                }
                guard.config = cfg;
                guard.sync_facecam();
                if voice_changed || guard.wake_listener.is_none() {
                    guard.apply_wake_word();
                }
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
                guard.voice_since = Instant::now();
                if !enabled {
                    guard.saves.interrupt(false);
                }
                guard.replay_boundary = Some(Instant::now());
                guard.replay_enabled = enabled;
                guard.config.buffer.enabled = enabled;
                let should_pause = guard.should_pause_ring();
                let detached = guard.capture.set_paused(should_pause);
                guard.sync_facecam();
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
                guard.voice_since = Instant::now();
                guard.saves.disarm();
                guard.privacy_mode = enabled;
                guard.config.audio.privacy_mode_active = enabled;
                crate::audio_feed::set_mic_muted(enabled);
                guard.apply_wake_word();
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
            let _probe_job = {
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
                JobGuard::acquire(&guard.in_flight_jobs)
            };
            let probe_target = target.clone();
            let (mons, preprobed) = tokio::task::spawn_blocking(move || {
                let mons = platform_detector().list_monitors().unwrap_or_default();
                let preprobed =
                    PreprobedCaptureDevices::default().with_display(&probe_target, &mons);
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
                if guard.recorder_state == RecorderState::RecordingSession
                    || guard.session_finalizing.load(Ordering::Acquire) != 0
                {
                    return (
                        IpcResponse::Error {
                            code: "session_busy".into(),
                            message: "Finish the recording before switching displays.".into(),
                        },
                        false,
                    );
                }
                if display_missing(&target, &mons) {
                    return (
                        IpcResponse::Error {
                            code: "display_missing".into(),
                            message: "That display is no longer connected.".into(),
                        },
                        false,
                    );
                }
                if guard.capture_target != target {
                    guard.replay_boundary = Some(Instant::now());
                    guard.saves.interrupt(false);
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
                let paused = guard.should_pause_ring();
                let paused_child = guard.capture.set_paused(paused);
                let prev = prev.or(paused_child);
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
                    message: "Display selected.".into(),
                },
                false,
            )
        }
        IpcRequest::DropBookmark { note, source } => {
            drop_bookmark(state, note, source, Instant::now()).await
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
        IpcRequest::TestShortcuts { active } => {
            state.write().await.shortcut_test =
                active.then(|| (Instant::now() + Duration::from_secs(10), None));
            (
                IpcResponse::Ack {
                    message: "OK".into(),
                },
                false,
            )
        }
        IpcRequest::TestVoice => {
            let mut guard = state.write().await;
            if let Some(listener) = guard.wake_listener.as_ref().filter(|_| {
                !guard.privacy_mode
                    && !guard.sensitive_paused
                    && !guard.shutting_down
                    && (guard.replay_enabled
                        || guard.recorder_state == RecorderState::RecordingSession)
            }) {
                listener.test_mic();
                guard.voice_since = Instant::now();
                (
                    IpcResponse::Ack {
                        message: "Test mode for 12 seconds. No voice actions will run.".into(),
                    },
                    false,
                )
            } else {
                save_error("Enable voice, unmute your microphone and start capture before testing.")
            }
        }
        IpcRequest::UndoSave { id } => undo_replay(state, Some(&id), Instant::now()).await,
        IpcRequest::ProtectSave { clip_id } => {
            state.read().await.saves.protect(&clip_id);
            (
                IpcResponse::Ack {
                    message: "OK".into(),
                },
                false,
            )
        }
        IpcRequest::TriggerSaveReplay { tag } => queue_replay(state, tag, None).await,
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
        IpcRequest::ToggleRecording | IpcRequest::SetRecording { .. } => {
            let desired = if let IpcRequest::SetRecording { enabled } = request {
                Some(enabled)
            } else {
                None
            };
            let stale = || {
                (
                    IpcResponse::Error {
                        code: "stale_recording_command".into(),
                        message: "The recording changed before the command arrived.".into(),
                    },
                    false,
                )
            };
            enum TogglePlan {
                Stop {
                    _job: JobGuard,
                    _fin_guard: AtomicFlagGuard,
                    handle: Option<crate::capture_engine::SessionProcess>,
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
                    db_path: PathBuf,
                    reserved: ReservedDestinations,
                    game: String,
                    profile: crate::capture_engine::SessionSource,
                    config: Box<AppConfig>,
                    gpu: GpuCapabilities,
                    monitors: Vec<MonitorInfo>,
                },
            }

            let plan = {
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
                if !guard.valid_session_trigger(triggered, voice) {
                    return stale();
                }
                if desired == Some(guard.recorder_state == RecorderState::RecordingSession) {
                    return (
                        IpcResponse::Ack {
                            message: "Recording state already set.".into(),
                        },
                        false,
                    );
                }
                if guard.recorder_state == RecorderState::RecordingSession {
                    guard.session_boundary = Instant::now();
                    guard.recorder_state = if guard.replay_enabled {
                        RecorderState::Buffering
                    } else {
                        RecorderState::Idle
                    };
                    let job_guard = JobGuard::acquire(&guard.in_flight_jobs);
                    let fin_guard = AtomicFlagGuard::acquire(&guard.session_finalizing);
                    let handle = guard.capture.take_session_recording();
                    let dest_res = guard.session_dest_reservation.take();
                    guard.sync_facecam();
                    let sleep_guard = guard.sleep_guard.take();
                    let bookmarks: Vec<PendingBookmark> =
                        std::mem::take(&mut guard.session_bookmarks);
                    let cancel_remux = Arc::clone(&guard.cancel_remux);
                    TogglePlan::Stop {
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
                    }
                } else {
                    let Some(start_guard) = AtomicFlagGuard::try_acquire(&guard.session_finalizing)
                    else {
                        return (
                            IpcResponse::Error {
                                code: "session_busy".into(),
                                message:
                                    "The last recording is still finishing. Try again in a moment."
                                        .into(),
                            },
                            false,
                        );
                    };
                    if guard.display_missing() {
                        return (
                            IpcResponse::Error {
                                code: "display_missing".into(),
                                message: "Check the selected display in Recorder before starting."
                                    .into(),
                            },
                            false,
                        );
                    }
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
                                message: "The disk is almost full. Free up space to record.".into(),
                            },
                            false,
                        );
                    }
                    let game = guard
                        .active_game
                        .clone()
                        .unwrap_or_else(|| "Desktop".to_string());
                    let raw_dest = session_destination(&guard.config, &game);
                    // On macOS, ScreenCaptureKit (`SLSDisplayStreamCreateProxying`) stalls when
                    // two AVFoundation screen captures from the same app bundle run at once;
                    // pause and release the ring capture before spawning the session recorder.
                    let profile = crate::capture_engine::SessionSource {
                        profile: guard.capture.active_profile().cloned(),
                        replay_dir: guard
                            .capture
                            .ring_running()
                            .then(|| guard.capture.ring_dir().to_path_buf()),
                    };
                    let ring_child_to_stop = if cfg!(target_os = "macos") {
                        guard.saves.interrupt(false);
                        guard.replay_boundary = Some(Instant::now());
                        guard.capture.set_paused(true)
                    } else {
                        None
                    };
                    TogglePlan::Start {
                        _job: JobGuard::acquire(&guard.in_flight_jobs),
                        _start_guard: start_guard,
                        ring_child_to_stop,
                        raw_dest,
                        db_path: guard.saves.db_path().to_owned(),
                        reserved: Arc::clone(&guard.reserved_dest_paths),
                        game,
                        profile,
                        config: Box::new(guard.config.clone()),
                        gpu: guard.gpu.clone(),
                        monitors: guard.monitors_cached.clone(),
                    }
                }
            };

            match plan {
                TogglePlan::Start {
                    _job,
                    _start_guard,
                    ring_child_to_stop,
                    raw_dest,
                    db_path,
                    reserved,
                    game,
                    profile,
                    config,
                    gpu,
                    monitors,
                } => {
                    let target = config.recording.capture_target.clone();
                    let mut start_guard = Some(_start_guard);
                    // Reserve unique path + stop conflicting macOS ring stream + spawn FFmpeg +
                    // acquire SleepGuard completely off-lock.
                    let prevent_sleep = config.daemon.prevent_sleep_while_active;
                    let spawned_res = tokio::task::spawn_blocking(move || {
                        if let Some(prev_ring) = ring_child_to_stop {
                            prev_ring.stop_blocking();
                        }
                        let mut dest_res = reserve_unique_dest_path(raw_dest, &reserved, &db_path);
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
                            let (handle, clock, shared) = spawn_session_recording_off_lock(
                                dest_res.path.clone(),
                                game,
                                profile,
                                &config,
                                &gpu,
                                &monitors,
                                &PreprobedCaptureDevices::default(),
                            )?;
                            dest_res.clock = Some(clock.clone());
                            Some((handle, shared.map(|sig| (sig, clock))))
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
                        if guard.shutting_down
                            || guard.low_disk_paused
                            || guard.sensitive_paused
                            || guard.display_missing()
                            || guard.capture_target != target
                            || !guard.valid_session_trigger(triggered, voice)
                        {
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
                                } else if !guard.valid_session_trigger(triggered, voice) {
                                    (
                                        "stale_recording_command",
                                        "Recording canceled because the controls changed.",
                                    )
                                } else if guard.display_missing() || guard.capture_target != target
                                {
                                    (
                                        "display_missing",
                                        "Recording stopped because the selected display changed.",
                                    )
                                } else {
                                    (
                                        "low_disk",
                                        "The disk is almost full. Free up space to record.",
                                    )
                                },
                            ))
                        } else if let Some((h, shared)) = handle {
                            match guard.capture.install_session_recording(h, shared) {
                                Err(dup) => Some((
                                    Some((*dup, None)),
                                    sleep_guard,
                                    dest_res,
                                    (
                                        "session_start_failed",
                                        "A full-session recording is already active.",
                                    ),
                                )),
                                Ok(old) => {
                                    if let Some(old) = old {
                                        let job = JobGuard::acquire(&guard.in_flight_jobs);
                                        tokio::task::spawn_blocking(move || {
                                            let _job = job;
                                            old.stop_blocking();
                                        });
                                    }
                                    guard.session_boundary = Instant::now();
                                    guard.session_started = Some(guard.session_boundary);
                                    guard.recording_interrupted = false;
                                    guard.saves.disarm();
                                    guard.recorder_state = RecorderState::RecordingSession;
                                    guard.session_dest_reservation = Some(dest_res);
                                    guard.sync_facecam();
                                    guard.sleep_guard = Some(sleep_guard);
                                    guard.play_chime(ChimeKind::RecordingStarted);
                                    drop(start_guard.take());
                                    None
                                }
                            }
                        } else {
                            guard.session_boundary = Instant::now();
                            guard.session_started = Some(guard.session_boundary);
                            guard.recording_interrupted = false;
                            guard.saves.disarm();
                            guard.recorder_state = RecorderState::RecordingSession;
                            guard.session_dest_reservation = Some(dest_res);
                            guard.sync_facecam();
                            guard.sleep_guard = Some(sleep_guard);
                            guard.play_chime(ChimeKind::RecordingStarted);
                            drop(start_guard.take());
                            None
                        }
                    };

                    if let Some((handle_opt, sg, res_guard, (code, msg))) = abort_payload {
                        let _ = tokio::task::spawn_blocking(move || {
                            if let Some(((child, temp_mkv, _, _), _)) = handle_opt {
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
                        let (ticket, cache) = {
                            let st = state.read().await;
                            (
                                st.saves.recording(handle.3.clone(), saved_at, None),
                                st.cache_dir.clone(),
                            )
                        };
                        let ticket = Arc::new(ticket);
                        let worker_ticket = ticket.clone();
                        let res = tokio::task::spawn_blocking(move || {
                            let _keep_awake = sleep_guard;
                            let _dest_res = dest_res;
                            let mut editor_input = EditorInput::new(&cache);
                            let mut delivery = delivery;
                            let out = finalize_session_with_preview(
                                handle,
                                Some(&cancel_remux),
                                &mut editor_input,
                                &mut delivery,
                            )?;
                            if let Some(warning) = delivery.warning {
                                worker_ticket.warn(warning);
                            }
                            if let Some((ref dest, ref game)) = out {
                                if let Some(row) = index_saved_clip_detached(
                                    dest,
                                    game,
                                    w,
                                    h,
                                    fps,
                                    delivery,
                                    bookmarks,
                                    saved_at,
                                    Some(&cancel_remux),
                                    Some(&worker_ticket),
                                    _dest_res.as_ref().and_then(|r| r.camera.as_ref()),
                                )? {
                                    editor_input.publish(dest, &row);
                                }
                            }
                            Ok::<Option<(PathBuf, String)>, String>(out)
                        })
                        .await;
                        if let Ok(Err(msg)) = &res {
                            ticket.fail(msg);
                        }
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
                // Serialize the last check with replay acceptance and session
                // transitions. A refusal must leave the recorder untouched.
                if is_update {
                    if let Some(message) = guard.update_blocker() {
                        return (
                            IpcResponse::Error {
                                code: "update_busy".into(),
                                message: message.into(),
                            },
                            false,
                        );
                    }
                }
                guard.shutting_down = true;
                guard.pause_recovery.store(true, Ordering::Release);
                guard.wake_listener = None;
                guard.saves.interrupt(false);
                guard.cancel_snapshots.store(true, Ordering::Release);
                guard.recorder_state = RecorderState::Idle;
                let rc = guard.capture.set_paused(true);
                let sh = guard.capture.take_session_recording();
                let sr = guard.session_dest_reservation.take();
                guard.sync_facecam();
                let sg = guard.sleep_guard.take();
                let hk = guard.hotkey_controller.take();
                let bms: Vec<PendingBookmark> = if sh.is_some() {
                    std::mem::take(&mut guard.session_bookmarks)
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
                            None,
                            _dest_res.as_ref().and_then(|r| r.camera.as_ref()),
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
                state.read().await.saves.interrupt(true);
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

pub(crate) fn platform_detector() -> Box<dyn AppDetector> {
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

/// Test only already bound shortcuts. Never retain keystrokes or suppress voice commands.
fn test_shortcut(state: &mut DaemonState, action: HotkeyAction) -> bool {
    let Some((until, result)) = state.shortcut_test.as_mut() else {
        return false;
    };
    if *until <= Instant::now() {
        state.shortcut_test = None;
        return false;
    }
    let h = &state.config.hotkeys;
    let combo = match action {
        HotkeyAction::SaveReplay(_) => &h.save_replay,
        HotkeyAction::ToggleRecording => &h.toggle_recording,
        HotkeyAction::DropBookmark => &h.drop_bookmark,
        HotkeyAction::TogglePrivacyMode => &h.toggle_privacy_mode,
        HotkeyAction::Command {
            index,
            voice_at: None,
            ..
        } => {
            let Some(command) = h.commands.get(index) else {
                return true;
            };
            &command.shortcut
        }
        _ => return false,
    };
    // Freeze the first recognized binding until the UI acknowledges it.
    result.get_or_insert_with(|| combo.clone());
    true
}

async fn handle_hotkey(
    state: &Arc<RwLock<DaemonState>>,
    action: HotkeyAction,
    session_slot: &Arc<Semaphore>,
) {
    let testing = state.read().await.shortcut_test.is_some();
    if testing && test_shortcut(&mut *state.write().await, action) {
        return;
    }
    let mut at = Instant::now();
    let mut voice = false;
    let mut custom = None;
    let req = match action {
        HotkeyAction::Command { .. }
        | HotkeyAction::VoiceSaveReplay { .. }
        | HotkeyAction::SaveReplay(_) => {
            if let HotkeyAction::Command {
                index,
                binding_id,
                seconds,
                offset,
                voice_at,
                pressed_at,
            } = action
            {
                let guard = state.read().await;
                if guard.shutting_down
                    || voice_at.is_some_and(|t| {
                        guard.privacy_mode
                            || guard.sensitive_paused
                            || t < guard.voice_since
                            || (!guard.replay_enabled
                                && guard.recorder_state != RecorderState::RecordingSession)
                    })
                {
                    return;
                }
                let Some(mut cmd) = guard
                    .config
                    .hotkeys
                    .commands
                    .get(index)
                    .filter(|c| c.enabled && c.binding_id() == binding_id)
                    .cloned()
                else {
                    return;
                };
                (cmd.before_secs, cmd.after_secs, cmd.offset_secs) = cmd.window(seconds, offset);
                at = voice_at.or(pressed_at).unwrap_or(at);
                voice = voice_at.is_some();
                custom = Some(cmd);
            } else if let HotkeyAction::SaveReplay(Some(pressed)) = action {
                at = pressed;
            } else if let HotkeyAction::VoiceSaveReplay { phrase_ended_at } = action {
                at = phrase_ended_at;
                voice = true;
            }
            match custom.as_ref().map_or(Action::Replay, |cmd| cmd.action) {
                Action::Undo => {
                    let (result, _) = undo_replay(state, None, at).await;
                    if matches!(result, IpcResponse::Error { .. }) {
                        state.read().await.play_chime(ChimeKind::Warning);
                    }
                    return;
                }
                Action::Start => IpcRequest::SetRecording { enabled: true },
                Action::Stop => IpcRequest::SetRecording { enabled: false },
                Action::Mute => IpcRequest::SetPrivacyMode { enabled: true },
                Action::Bookmark => {
                    let source = if voice { "voice" } else { "manual" };
                    if let Some(command) = custom {
                        drop_bookmark(state, command.name, source.into(), at).await;
                    }
                    return;
                }
                Action::Replay => {
                    let intent = ReplayIntent { at, voice, custom };
                    queue_replay(state, None, Some(intent)).await;
                    return;
                }
            }
        }
        HotkeyAction::ToggleRecording => IpcRequest::ToggleRecording,
        HotkeyAction::DropBookmark => IpcRequest::DropBookmark {
            note: "Hotkey bookmark".into(),
            source: "manual".into(),
        },
        HotkeyAction::TogglePrivacyMode => IpcRequest::SetPrivacyMode {
            enabled: !state.read().await.privacy_mode,
        },
    };
    if matches!(
        req,
        IpcRequest::SetRecording { .. } | IpcRequest::ToggleRecording
    ) {
        // Stopping a long recording can take seconds. Keep mute, bookmark,
        // replay and undo responsive, without queueing accidental double taps.
        let Ok(slot) = Arc::clone(session_slot).try_acquire_owned() else {
            return;
        };
        let state = Arc::clone(state);
        tokio::spawn(async move {
            let _slot = slot;
            let (resp, _) = dispatch_at(&state, req, at, voice).await;
            info!("Recording control handled -> {resp:?}");
        });
    } else {
        let (resp, _) = dispatch_request(state, req).await;
        info!("Hotkey {action:?} handled -> {resp:?}");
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
        let session_slot = Arc::new(Semaphore::new(1));
        loop {
            tokio::select! {
                _ = hk_shutdown.changed() => {
                    if *hk_shutdown.borrow() {
                        break;
                    }
                }
                Some(action) = hk_rx.recv() => handle_hotkey(&hk_state, action, &session_slot).await,
            }
        }
    });

    // Background capture supervisor & off-lock OS watcher
    let watcher_state = Arc::clone(&state);
    let mut watcher_shutdown = shutdown_tx.subscribe();
    let watcher = async move {
        #[cfg(windows)]
        let mut last_window = 0usize;
        let recovery = Arc::new(std::sync::Mutex::new((
            RecoveryScan::new(),
            saved_media::ProbeRetries::default(),
        )));
        let mut retry_timer = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(5),
            Duration::from_secs(15),
        );
        retry_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut retry_task: Option<tokio::task::JoinHandle<()>> = None;
        let mut preview_task: Option<tokio::task::JoinHandle<()>> = None;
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
                            let saves=guard.saves.clone();
                            let root=guard.config.output_dir.clone();
                            let cancel = Arc::clone(&guard.pause_recovery);
                            let shutdown = Arc::clone(&guard.cancel_remux);
                            retry_task = Some(tokio::task::spawn_blocking(move || {
                                let _job = job;
                                let mut pending = std::collections::HashSet::new();
                                let db = default_db_path();
                                if let Ok(mut recovery) = scan.lock() {
                                    let (scanner, probes) = &mut *recovery;
                                    let n = retry_pending_batch(
                                        &default_data_dir().join("pending-clips"), &db,
                                        &mut pending, &saves, probes, &shutdown,
                                    );
                                    if n > 0 { CLIPS_SAVED.fetch_add(n, Ordering::Relaxed); }
                                    let n = scanner.batch(&root, &db, &pending, &cancel);
                                    if n > 0 { RECOVERED.fetch_add(n, Ordering::Relaxed); }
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
                    // Warm only the latest small audio cache, outside the save
                    // and without ever scanning the user's recording here.
                    if maintain_library && preview_task.as_ref().is_none_or(|t| t.is_finished()) {
                        let guard = watcher_state.read().await;
                        if !guard.shutting_down
                            && !guard.pause_recovery.load(Ordering::Acquire)
                            && guard.in_flight_jobs.load(Ordering::Acquire) == 0
                            && SAVING_IN_FLIGHT.load(Ordering::Acquire) == 0
                            && guard.session_finalizing.load(Ordering::Acquire) == 0
                        {
                            if let Some(mix) = EditorInput::next_preview() {
                                let job = JobGuard::acquire(&guard.in_flight_jobs);
                                let cancel = Arc::clone(&guard.pause_recovery);
                                preview_task = Some(tokio::task::spawn_blocking(move || {
                                    let _job = job;
                                    mix.prepare(&cancel);
                                }));
                            }
                        }
                    }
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
    };

    // Offset scans from the status/preview poll at 500 ms. A directory job
    // counts as in-flight and would otherwise suppress an idle audio warmup.
    let scans = tokio::time::interval_at(
        tokio::time::Instant::now() + Duration::from_millis(1500),
        Duration::from_secs(2),
    );
    let watcher_task = tokio::spawn(watch_with_ring_maintenance(state.clone(), scans, watcher));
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
        guard.saves.interrupt(false);
        guard.cancel_snapshots.store(true, Ordering::Release);
        guard.recorder_state = RecorderState::Idle;
        let rc = guard.capture.set_paused(true);
        let sh = guard.capture.take_session_recording();
        let sr = guard.session_dest_reservation.take();
        guard.sync_facecam();
        let sg = guard.sleep_guard.take();
        let hk = guard.hotkey_controller.take();
        let bms: Vec<PendingBookmark> = if sh.is_some() {
            std::mem::take(&mut guard.session_bookmarks)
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
                    None,
                    _dest_res.as_ref().and_then(|r| r.camera.as_ref()),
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
            state.read().await.saves.interrupt(true);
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

    #[tokio::test]
    async fn slow_watcher_does_not_starve_ring_progress_or_leave_a_scan_running() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut cfg = AppConfig {
            output_dir: dir.path().join("clips"),
            ..AppConfig::default()
        };
        cfg.buffer.cache_dir = Some(dir.path().join("ring"));
        cfg.save_atomic(&path).unwrap();
        let mut daemon = DaemonState::new(path);
        let ring = daemon.capture.ring_dir().to_owned();
        std::fs::create_dir_all(&ring).unwrap();
        daemon.capture.use_fixture(Instant::now());
        let state = Arc::new(RwLock::new(daemon));
        let watcher = async {
            // Stand in for an OS probe awaiting a drive. It can't return
            // until two independent scans have seen new completed files.
            for i in 1..=2 {
                let name = format!("seg_g000001_{i:06}.mkv");
                std::fs::write(ring.join(name), [0u8; 2048]).unwrap();
                loop {
                    let guard = state.read().await;
                    if guard.capture.ring_stats().total_bytes == i * 2048
                        && guard.in_flight_jobs.load(Ordering::Acquire) == 0
                    {
                        break;
                    }
                    drop(guard);
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            }
        };
        let scans = tokio::time::interval(Duration::from_millis(40));
        tokio::time::timeout(
            Duration::from_secs(5),
            watch_with_ring_maintenance(state.clone(), scans, watcher),
        )
        .await
        .unwrap();
        let guard = state.read().await;
        assert_eq!(guard.capture.ring_stats().total_bytes, 4096);
        assert_eq!(guard.in_flight_jobs.load(Ordering::Acquire), 0);
    }

    #[tokio::test]
    async fn replay_chime_and_tray_wake_at_acceptance_for_voice_and_keybind() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut cfg = AppConfig {
            output_dir: dir.path().join("clips"),
            ..AppConfig::default()
        };
        cfg.buffer.cache_dir = Some(dir.path().join("ring"));
        cfg.ai.wake_word_post_secs = 3;
        cfg.save_atomic(&path).unwrap();
        let st = DaemonState::new(path);
        let state = Arc::new(RwLock::new(st));
        assert!(accept_replay(&state, None, None).await.is_err());
        {
            let mut guard = state.write().await;
            assert!(!guard
                .chimes
                .lock()
                .unwrap()
                .contains(&ChimeKind::ReplayAccepted));
            guard.chimes.lock().unwrap().clear();
            let ring = guard.capture.ring_dir();
            std::fs::create_dir_all(ring).unwrap();
            std::fs::write(ring.join("seg_g000001_000000.mkv"), [0u8; 2048]).unwrap();
            guard
                .capture
                .use_fixture(Instant::now() - Duration::from_secs(5));
        }
        for (voice, enabled) in [(false, true), (true, true), (false, false)] {
            state.write().await.config.daemon.audio_chimes_enabled = enabled;
            let intent = ReplayIntent {
                at: Instant::now(),
                voice,
                custom: None,
            };
            let revision = *state.read().await.saves.subscribe().borrow();
            let wait = dispatch_request(
                &state,
                IpcRequest::WaitForSave {
                    pid: std::process::id(),
                    revision,
                },
            );
            // No main-window status polling. Wait just as the hidden tray
            // does, with no save worker allowed to finish the file.
            let receive_and_accept = async {
                tokio::join!(biased; wait, async {
                    tokio::task::yield_now().await;
                    accept_replay(&state, None, Some(intent)).await.unwrap()
                })
            };
            let ((response, _), job) =
                tokio::time::timeout(Duration::from_millis(800), receive_and_accept)
                    .await
                    .expect("tray should wake without waiting for polling or post-roll");
            let IpcResponse::SaveUpdate(update) = response else {
                panic!("expected tray update")
            };
            assert!(update.enabled);
            assert_ne!(revision, update.revision);
            assert_eq!(update.notices[0].id, job.ticket.options.job_id);
            assert!(matches!(
                update.notices[0].phase,
                SavePhase::Preparing | SavePhase::Collecting
            ));
            if voice {
                assert!(job.plan.saved_at > Instant::now());
            }
            let heard = std::mem::take(&mut *state.read().await.chimes.lock().unwrap());
            assert_eq!(heard, vec![ChimeKind::ReplayAccepted; usize::from(enabled)]);
            drop(job);
        }
    }

    #[tokio::test]
    async fn camera_stop_does_not_probe_storage_or_stop_other_capture() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut cfg = AppConfig::default();
        cfg.buffer.cache_dir = Some(dir.path().join("ring"));
        cfg.save_atomic(&path).unwrap();
        let mut st = DaemonState::new(path);
        st.config.output_dir = dir.path().join("no-longer-mounted");
        st.config.facecam.replay = true;
        st.config.facecam.recording = true;
        st.recorder_state = RecorderState::RecordingSession;
        let before = st.voice_since;
        let state = Arc::new(RwLock::new(st));
        for _ in 0..2 {
            let (result, shutdown) = dispatch_request(&state, IpcRequest::StopCamera).await;
            assert!(matches!(result, IpcResponse::Ack { .. }) && !shutdown);
            let guard = state.read().await;
            assert!(!guard.config.facecam.replay && !guard.config.facecam.recording);
            assert_eq!(guard.recorder_state, RecorderState::RecordingSession);
            assert_eq!(guard.voice_since, before);
            assert!(!guard.config.output_dir.exists());
        }
    }

    #[test]
    fn output_reserves_space_for_game_and_camera_without_charging_a_separate_cache() {
        assert!(!low_space(Some(1000), Some(101), 100, 700, 100));
        assert!(low_space(Some(900), Some(101), 100, 700, 100));
        assert!(!low_space(Some(900), None, 100, 700, 0));
        assert!(low_space(Some(1000), Some(99), 100, 0, 0));
        assert!(low_space(Some(0), None, 100, 0, 0));
        assert!(low_space(None, Some(0), 100, 0, 0));
    }

    #[tokio::test]
    async fn an_update_cannot_interrupt_an_accepted_save_or_recording() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut config = AppConfig::default();
        config.buffer.cache_dir = Some(dir.path().join("ring"));
        config.save_atomic(&path).unwrap();
        let state = Arc::new(RwLock::new(DaemonState::new(path)));
        let saves = state.read().await.saves.clone();
        let now = Instant::now();
        let ticket = saves
            .begin(
                "Game".into(),
                30,
                now,
                now + Duration::from_secs(10),
                Some(12),
                None,
            )
            .unwrap();
        let refuse = || async {
            let (response, exit) = dispatch_request(&state, IpcRequest::QuiesceForUpdate).await;
            assert!(matches!(response,IpcResponse::Error {code,..} if code=="update_busy"));
            assert!(!exit);
            let guard = state.read().await;
            assert!(!guard.shutting_down && !guard.cancel_remux.load(Ordering::Acquire));
            assert!(!guard.cancel_snapshots.load(Ordering::Acquire));
        };
        for phase in [
            SavePhase::Collecting,
            SavePhase::Saving,
            SavePhase::FinishingFacecam,
        ] {
            ticket.phase(phase);
            refuse().await;
            assert!(!ticket.canceled());
            assert_eq!(saves.snapshot()[0].phase, phase);
        }
        drop(ticket);
        {
            let transition = AtomicFlagGuard::acquire(&state.read().await.session_finalizing);
            refuse().await;
            drop(transition);
        }
        state.write().await.recorder_state = RecorderState::RecordingSession;
        refuse().await;
        assert_eq!(
            state.read().await.recorder_state,
            RecorderState::RecordingSession
        );
        state.write().await.recorder_state = RecorderState::Idle;
        let (ok, exit) = dispatch_request(&state, IpcRequest::QuiesceForUpdate).await;
        assert!(exit && matches!(ok, IpcResponse::Ack { .. }));
        assert!(state.read().await.shutting_down);
    }

    #[tokio::test]
    async fn delayed_spoken_stop_cannot_stop_a_new_session_or_restart_one_after_manual_stop() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("settings.json");
        let mut cfg = AppConfig::default();
        cfg.buffer.enabled = true;
        cfg.buffer.cache_dir = Some(root.path().join("ring"));
        let rule = Command {
            name: "Stop".into(),
            phrases: vec!["Stop recording".into()],
            action: Action::Stop,
            ..Default::default()
        };
        cfg.hotkeys.commands.push(rule.clone());
        cfg.save_atomic(&path).unwrap();
        let state = Arc::new(RwLock::new(DaemonState::new(path)));
        let slot = Arc::new(Semaphore::new(1));
        let before = Instant::now();
        let start = || IpcRequest::SetRecording { enabled: true };
        let stop = || IpcRequest::SetRecording { enabled: false };
        dispatch_request(&state, start()).await;
        let first = state.read().await.session_boundary;
        let old_stop = Instant::now();
        dispatch_request(&state, stop()).await;
        let (resp, _) = dispatch_at(&state, start(), before, true).await;
        assert!(matches!(resp,IpcResponse::Error{code,..} if code=="stale_recording_command"));
        assert_ne!(
            state.read().await.recorder_state,
            RecorderState::RecordingSession
        );
        dispatch_request(&state, start()).await;
        let second = state.read().await.session_boundary;
        assert!(second > first);
        let send = |when| HotkeyAction::Command {
            index: 0,
            binding_id: rule.binding_id(),
            pressed_at: None,
            seconds: None,
            offset: false,
            voice_at: Some(when),
        };
        handle_hotkey(&state, send(old_stop), &slot).await;
        drop(slot.acquire().await.unwrap());
        assert_eq!(
            state.read().await.recorder_state,
            RecorderState::RecordingSession
        );
        assert_eq!(state.read().await.session_boundary, second);
        handle_hotkey(&state, send(Instant::now()), &slot).await;
        drop(slot.acquire().await.unwrap());
        assert_ne!(
            state.read().await.recorder_state,
            RecorderState::RecordingSession
        );
    }

    #[tokio::test]
    async fn stale_commands_cannot_cross_settings_privacy_or_session_boundaries() {
        let root = std::env::temp_dir().join(format!("tc-controls-{}", uuid::Uuid::new_v4()));
        let config_path = root.join("settings.json");
        let mut cfg = AppConfig::default();
        cfg.buffer.cache_dir = Some(root.join("ring"));
        let rule = Command {
            name: "Ace".into(),
            phrases: vec!["Mark the ace".into()],
            shortcut: "Alt+F6".into(),
            action: Action::Bookmark,
            ..Default::default()
        };
        cfg.hotkeys.commands.push(rule.clone());
        cfg.save_atomic(&config_path).unwrap();
        let mut st = DaemonState::new(config_path);
        st.recorder_state = RecorderState::RecordingSession;
        st.session_started = Some(Instant::now());
        let at = Instant::now();
        let now = HotkeyAction::Command {
            index: 0,
            binding_id: rule.binding_id(),
            pressed_at: Some(at),
            seconds: None,
            offset: false,
            voice_at: None,
        };
        let spoken = HotkeyAction::Command {
            index: 0,
            binding_id: rule.binding_id(),
            pressed_at: None,
            seconds: None,
            offset: false,
            voice_at: Some(at),
        };
        st.shortcut_test = Some((at + Duration::from_secs(10), None));
        assert!(!test_shortcut(&mut st, spoken));
        assert!(test_shortcut(&mut st, HotkeyAction::SaveReplay(None)));
        assert_eq!(
            st.shortcut_test.as_ref().unwrap().1.as_ref().unwrap(),
            &st.config.hotkeys.save_replay
        );
        let state = Arc::new(RwLock::new(st));
        let slot = Arc::new(Semaphore::new(1));
        handle_hotkey(&state, now, &slot).await;
        {
            let mut guard = state.write().await;
            assert!(guard.session_bookmarks.is_empty());
            assert_eq!(
                guard.shortcut_test.as_ref().unwrap().1.as_deref(),
                Some(guard.config.hotkeys.save_replay.as_str())
            );
            guard.shortcut_test = Some((at, None));
        }
        handle_hotkey(&state, now, &slot).await;
        {
            let mut st = state.write().await;
            assert_eq!(st.session_bookmarks.len(), 1);
            assert_eq!(st.session_bookmarks[0].dropped_at, at);
            assert_eq!(st.session_bookmarks[0].note, "Ace");
            assert_eq!(
                st.pending_bookmarks.len(),
                usize::from(!st.should_pause_ring())
            );
            st.pending_bookmarks.clear();
            st.voice_since = at + Duration::from_millis(10);
        }
        // Speech heard before mute/unmute must never become a live command.
        handle_hotkey(&state, spoken, &slot).await;
        // A queued OS event belongs to its original binding, not the new row 0.
        state.write().await.config.hotkeys.commands[0].name = "New binding".into();
        handle_hotkey(&state, now, &slot).await;
        assert_eq!(state.read().await.session_bookmarks.len(), 1);
        assert!(state.read().await.pending_bookmarks.is_empty());
        drop(state);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[tokio::test]
    #[ignore = "requires ffmpeg and ffprobe"]
    async fn historical_save_indexes_the_requested_moment_then_undo_moves_only_that_file() {
        let root = std::env::temp_dir().join(format!("tc-history-{}", uuid::Uuid::new_v4()));
        let config_path = root.join("settings.json");
        let mut cfg = AppConfig {
            output_dir: root.join("clips"),
            ..AppConfig::default()
        };
        cfg.buffer.disk_segment_secs = 2;
        cfg.buffer.cache_dir = Some(root.join("ring"));
        cfg.ai.wake_word_enabled = false;
        cfg.save_atomic(&config_path).unwrap();
        let mut st = DaemonState::new(config_path);
        let db = Database::open_for_capture(st.saves.db_path()).unwrap();
        let collection = db.create_collection("Highlights", 1).unwrap();
        let ff = truongclips_media::locate_binary("ffmpeg").expect("ffmpeg");
        // Earlier action is pure white, most recent footage is black.
        let status = std::process::Command::new(&ff)
            .current_dir(st.capture.ring_dir())
            .args([
                "-nostdin",
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                r"color=black:s=160x90:r=60,drawbox=color=white:t=fill:enable=lt(t\,10)",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "20",
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-g",
                "120",
                "-c:a",
                "aac",
                "-f",
                "segment",
                "-segment_time",
                "2",
                "-reset_timestamps",
                "1",
                "-segment_list",
                "segments_g000001.csv",
                "seg_g000001_%06d.mkv",
            ])
            .status()
            .unwrap();
        assert!(status.success());
        let now = Instant::now();
        let ago = |secs| now - Duration::from_secs(secs);
        st.capture.use_fixture(ago(18));
        st.game_history.push_back((ago(18), Some("Siege".into())));
        st.game_history.push_back((ago(3), None));
        st.active_game = None;
        st.pending_bookmarks = [12, 2]
            .into_iter()
            .map(|secs| PendingBookmark {
                dropped_at: ago(secs),
                note: format!("{secs}s"),
                source: "voice".into(),
            })
            .collect();
        let saves = st.saves.clone();
        let state = Arc::new(RwLock::new(st));
        let command = Command {
            name: "Earlier".into(),
            offset_secs: 12,
            before_secs: 3,
            after_secs: 2,
            favorite: true,
            collection_id: Some(collection.id.clone()),
            ..Default::default()
        };
        let replay = |at| ReplayIntent {
            at,
            voice: true,
            custom: Some(command.clone()),
        };
        let (reply, _) = queue_replay(&state, None, Some(replay(now))).await;
        assert_eq!(
            *state.read().await.chimes.lock().unwrap(),
            [ChimeKind::ReplayAccepted]
        );
        tokio::time::timeout(Duration::from_secs(30), async {
            while !matches!(
                saves.snapshot()[0].phase,
                SavePhase::Ready | SavePhase::Failed
            ) {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(matches!(reply, IpcResponse::Ack { .. }), "{reply:?}");
        let receipts = saves.snapshot();
        let receipt = &receipts[0];
        assert_eq!(receipt.phase, SavePhase::Ready);
        assert_eq!(
            *state.read().await.chimes.lock().unwrap(),
            [ChimeKind::ReplayAccepted]
        );
        assert!(receipt.can_undo);
        let clip = db
            .get_clip(receipt.clip_id.as_ref().unwrap())
            .unwrap()
            .unwrap();
        assert_eq!(clip.game_name, "Siege");
        assert!(clip.is_favorite);
        assert_eq!(
            db.list_clip_collection_ids(&clip.id).unwrap(),
            std::slice::from_ref(&collection.id)
        );
        assert!(
            (4900..=5100).contains(&clip.duration_ms),
            "{}",
            clip.duration_ms
        );
        let marks = db.list_bookmarks(&clip.id).unwrap();
        assert_eq!(marks.len(), 1);
        assert_eq!(marks[0].note, "12s");
        assert!((2900..=3100).contains(&marks[0].timestamp_ms));
        assert_eq!(state.read().await.pending_bookmarks.len(), 1);
        let frames = std::process::Command::new(&ff)
            .args([
                "-v",
                "error",
                "-i",
                &clip.file_path,
                "-vf",
                "fps=10,scale=1:1,format=gray",
                "-f",
                "rawvideo",
                "-",
            ])
            .output()
            .unwrap();
        assert!(
            frames.status.success()
                && frames.stdout.len() >= 48
                && frames.stdout.iter().all(|&v| v > 230)
        );
        assert!(matches!(
            undo_replay(&state, None, Instant::now()).await.0,
            IpcResponse::Ack { .. }
        ));
        assert_eq!(saves.snapshot()[0].phase, SavePhase::Canceled);
        assert!(db.list_clips(false).unwrap().is_empty());
        assert_eq!(db.list_clips(true).unwrap().len(), 1);
        assert!(std::path::Path::new(&clip.file_path).is_file());
        // An acknowledged post-roll can be undone immediately. Waiting
        // for all 30 seconds or for the writer here would stall every input.
        let collecting = ReplayIntent {
            at: Instant::now(),
            voice: true,
            custom: Some(Command {
                name: "Reaction".into(),
                before_secs: 5,
                after_secs: 30,
                ..Default::default()
            }),
        };
        let (reply, _) = tokio::time::timeout(
            Duration::from_secs(2),
            queue_replay(&state, None, Some(collecting)),
        )
        .await
        .unwrap();
        assert!(matches!(reply, IpcResponse::Ack { .. }));
        assert_eq!(saves.snapshot()[0].phase, SavePhase::Collecting);
        assert_eq!(
            *state.read().await.chimes.lock().unwrap(),
            [ChimeKind::ReplayAccepted; 2]
        );
        assert!(matches!(
            undo_replay(&state, None, Instant::now()).await.0,
            IpcResponse::Ack { .. }
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while saves.snapshot()[0].phase != SavePhase::Canceled {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert_eq!(state.read().await.pending_bookmarks.len(), 1);
        assert_eq!(db.list_clips(true).unwrap().len(), 1);

        // A later privacy boundary invalidates that historical moment.
        state.read().await.chimes.lock().unwrap().clear();
        state.write().await.replay_boundary = Some(ago(5));
        assert!(matches!(
            queue_replay(&state, None, Some(replay(now))).await.0,
            IpcResponse::Error { .. }
        ));
        assert!(!state
            .read()
            .await
            .chimes
            .lock()
            .unwrap()
            .contains(&ChimeKind::ReplayAccepted));
        assert_eq!(db.list_clips(true).unwrap().len(), 1);
        drop(state);
        drop(db);
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn session_destination_preserves_v1_defaults_and_can_be_separated() {
        let mut cfg = AppConfig {
            output_dir: PathBuf::from("test-output"),
            naming_template: "{game}-{tag}.mp4".into(),
            nvidia_folder_structure: true,
            ..AppConfig::default()
        };
        assert_eq!(
            session_destination(&cfg, "Siege"),
            cfg.output_dir.join("Siege").join("Siege-Session.mp4")
        );
        cfg.separate_recordings = true;
        cfg.recording_name = "Full {game}.mp4".into();
        assert_eq!(
            session_destination(&cfg, "Siege"),
            cfg.output_dir.join("Recordings").join("Full Siege.mp4")
        );
        cfg.recording_name = "../bad.mp4".into();
        assert!(cfg.validate().is_err());
    }

    #[tokio::test]
    async fn a_missing_pinned_display_never_switches_to_the_primary_or_starts_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("settings.json");
        let mut cfg = AppConfig::default();
        cfg.buffer.cache_dir = Some(dir.path().join("ring"));
        cfg.buffer.enabled = true;
        cfg.recording.capture_target = CaptureTarget::Monitor {
            id: "pinned".into(),
            name: "Screen 2".into(),
        };
        cfg.save_atomic(&path).unwrap();
        let mut state = DaemonState::new(path);
        let monitor = |id: &str| MonitorInfo {
            id: id.into(),
            name: id.into(),
            width: 1920,
            height: 1080,
            offset_x: 0,
            offset_y: 0,
            refresh_hz: 60,
            is_primary: id == "primary",
        };
        let poll = |monitors| WatcherProbeResult {
            fg: None,
            volume: None,
            cache_volume: None,
            slow_poll: None,
            monitors: Some((monitors, PreprobedCaptureDevices::default())),
        };
        assert!(state.capture.is_paused());
        state.apply_watcher_probe(poll(vec![monitor("primary"), monitor("pinned")]));
        assert!(!state.capture.is_paused());
        assert!(state.snapshot().replay_pause.is_none());
        state.recorder_state = RecorderState::RecordingSession;
        for screens in [vec![monitor("primary")], vec![], vec![monitor("other")]] {
            state.apply_watcher_probe(poll(screens));
            let snapshot = state.snapshot();
            assert_eq!(snapshot.capture_target, cfg.recording.capture_target);
            assert!(snapshot.health.display_missing && snapshot.health.recording_interrupted);
            assert!(snapshot.replay_pause.is_some());
            assert_eq!(snapshot.state, RecorderState::Idle);
            assert!(state.should_pause_ring());
            assert!(state.capture.is_paused());
            assert!(state.capture.active_profile().is_none());
        }
        let state = Arc::new(RwLock::new(state));
        let (res, _) = dispatch_request(&state, IpcRequest::SetRecording { enabled: true }).await;
        assert!(matches!(res,IpcResponse::Error{code,..} if code=="display_missing"));
        let mut state = state.write().await;
        state.apply_watcher_probe(poll(vec![monitor("pinned"), monitor("primary")]));
        assert_eq!(state.snapshot().state, RecorderState::Buffering);
        assert!(!state.snapshot().health.display_missing);
        assert!(!state.should_pause_ring() && !state.capture.is_paused());
    }

    #[test]
    fn low_space_marks_only_the_interrupted_session() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("settings.json");
        let mut config = AppConfig::default();
        config.buffer.cache_dir = Some(dir.path().join("ring"));
        config.save_atomic(&config_path).unwrap();
        let mut state = DaemonState::new(config_path);
        state.recorder_state = RecorderState::RecordingSession;
        let probe = || WatcherProbeResult {
            fg: None,
            volume: Some(VolumeInfo {
                mount_point: "test".into(),
                drive_uuid: "disk".into(),
                available_bytes: Some(0),
            }),
            cache_volume: None,
            slow_poll: None,
            monitors: None,
        };
        let effects = state.apply_watcher_probe(probe());
        assert!(state.recording_interrupted);
        assert_eq!(state.recorder_state, RecorderState::PausedLowDisk);
        assert_eq!(effects.meta.3.warning, Some(SaveWarning::LowDisk));
        assert!(state.apply_watcher_probe(probe()).meta.3.warning.is_none());
    }

    #[test]
    fn replay_warning_compares_the_trigger_with_the_real_end_not_clip_length() {
        assert_eq!(
            replay_warning(Some(61.5), Some(60.0)),
            Some(SaveWarning::MissingEnd { ms: 1500 })
        );
        assert_eq!(
            replay_warning(Some(61.5), None),
            Some(SaveWarning::TimingUnknown)
        );
        assert_eq!(replay_warning(None, None), None);
        assert_eq!(replay_warning(Some(60.02), Some(60.0)), None);
        assert_eq!(replay_warning(Some(59.0), Some(60.0)), None);
    }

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
        state.config.ai.wake_word_enabled = true;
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
                monitors: None,
            };
            let effects = state.apply_watcher_probe(probe);
            assert_eq!(effects.meta.3.warning, Some(SaveWarning::Privacy));
            assert!(state.recording_interrupted);
            assert!(state.should_pause_ring());
            assert_eq!(state.recorder_state, RecorderState::PausedSensitiveWindow);
            assert!(state.wake_listener.is_none());
            assert!(state
                .snapshot()
                .voice_trigger
                .unwrap()
                .contains("private window"));
            let _ = state.apply_watcher_probe(WatcherProbeResult {
                fg: None,
                volume: None,
                cache_volume: None,
                slow_poll: None,
                monitors: None,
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
                monitors: None,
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
    fn reserved_names_include_missing_active_files_trash_and_outstanding_saves() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db_path = root.join("db.sqlite");
        let db = Database::open(&db_path).unwrap();
        let path = root.join("game.mp4");
        let saves = Saves::new(db_path.clone());
        let now = Instant::now();
        let replay = || {
            saves
                .begin("Game".into(), 30, now, now, Some(15), None)
                .unwrap()
        };
        let ticket = replay();
        std::fs::write(&path, b"vid").unwrap();
        let clip = NewClip {
            file_path: normalize_clip_path(&path),
            drive_uuid: None,
            game_name: "Game".into(),
            session_id: None,
            created_at: 1,
            duration_ms: 30000,
            width: 1280,
            height: 720,
            fps: 60.0,
            codec: "h264".into(),
            is_hdr: false,
            file_size_bytes: 3,
            tracks_json: "[]".into(),
            health_json: serde_json::json!({"capture_id":ticket.options.job_id}).to_string(),
        };
        let first = db.insert_clip(&clip).unwrap();
        let rows = vec![];
        // Only the retry for the exact receipt can report success.
        let retry = |t: &Ticket| index_with_options(&db, &clip, &rows, &t.options, Some(&saves));
        assert!(retry(&ticket).unwrap().is_none());
        assert_eq!(saves.snapshot()[0].phase, SavePhase::Ready);
        let other = replay();
        assert!(matches!(
            retry(&other),
            Err(truongclips_core::DbError::CaptureConflict)
        ));
        assert!(db.soft_delete_clip(&first.id, 5).unwrap());
        assert!(matches!(
            retry(&ticket),
            Err(truongclips_core::DbError::CaptureConflict)
        ));
        let pending = root.join("pending");
        persist_pending(&pending, &clip, &rows, &other.options).unwrap();
        assert_eq!(
            retry_pending(&pending, &db_path, &mut Default::default(), &saves),
            0
        );
        assert_eq!(std::fs::read_dir(pending).unwrap().count(), 0);
        assert!(saves
            .snapshot()
            .iter()
            .any(|s| s.id == other.options.job_id && s.phase == SavePhase::Failed));
        assert!(db
            .get_clip(&first.id)
            .unwrap()
            .unwrap()
            .deleted_at
            .is_some());

        std::fs::remove_file(&path).unwrap();
        db.insert_clip(&NewClip {
            file_path: root.join("game_1.mp4").to_string_lossy().into(),
            ..clip
        })
        .unwrap();
        std::fs::write(root.join("game_2.session.mkv"), b"backup").unwrap();
        let reserved = Default::default();
        let next = || reserve_unique_dest_path(path.clone(), &reserved, &db_path);
        let one = next();
        assert_eq!(one.path, root.join("game_3.mp4"));
        let sibling = root.join("sibling");
        std::fs::create_dir(&sibling).unwrap();
        let alias = sibling.join("..").join("game_3.mp4");
        // A second request may use a different spelling of the same folder.
        let alt = reserve_unique_dest_path(alias, &reserved, &db_path);
        assert_eq!(alt.path.file_name().unwrap(), "game_3_1.mp4");
        let two = next();
        assert_eq!(two.path, root.join("game_4.mp4"));
        drop(one);
        assert_eq!(next().path, root.join("game_3.mp4"));
    }

    #[test]
    fn deferred_undo_survives_restart_and_receipts_never_follow_replaced_files() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("library.sqlite");
        let dir = root.path().join("pending");
        let path = root.path().join("game.mp4");
        let offline = root.path().join("offline.mp4");
        let db = Database::open(&db_path).unwrap();
        let rows = vec![(10, "bookmark".into(), "manual".into(), 1)];
        for replacement in [true, false] {
            let saves = Saves::new(db_path.clone());
            let now = Instant::now();
            let ticket = saves
                .begin("Game".into(), 30, now, now, Some(15), None)
                .unwrap();
            let id = &ticket.options.job_id;
            std::fs::write(&path, b"old").unwrap();
            let clip = NewClip {
                file_path: normalize_clip_path(&path),
                drive_uuid: None,
                game_name: "Game".into(),
                session_id: None,
                created_at: 1,
                duration_ms: 1000,
                width: 640,
                height: 480,
                fps: 60.0,
                codec: "h264".into(),
                is_hdr: false,
                file_size_bytes: 3,
                tracks_json: "[]".into(),
                health_json: serde_json::json!({"capture_id":id,"facecam":"old"}).to_string(),
            };
            let mut options = ticket.options.clone();
            options.file_identity = Some(
                truongclips_core::db::file_identity(&std::fs::metadata(&path).unwrap()).unwrap(),
            );
            ticket.phase(SavePhase::FinishingFacecam);
            assert!(saves.undo(Some(id), Instant::now()).unwrap().is_none());
            defer_index(&dir, &clip, &rows, options, Some(&ticket)).unwrap();
            assert!(!saves.writing());
            assert!(saves.undo(Some(id), Instant::now()).is_err());
            drop(ticket);
            drop(saves);
            std::fs::rename(&path, &offline).unwrap();
            let restarted = Saves::new(db_path.clone());
            let mut pending = std::collections::HashSet::new();
            assert_eq!(retry_pending(&dir, &db_path, &mut pending, &restarted), 0);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
            if replacement {
                std::fs::write(&path, b"new").unwrap();
                std::fs::File::options()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(12345))
                    .unwrap();
                std::fs::remove_file(&offline).unwrap();
            } else {
                std::fs::rename(&offline, &path).unwrap();
            }
            assert_eq!(retry_pending(&dir, &db_path, &mut pending, &restarted), 0);
            assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
            assert!(db.list_clips(false).unwrap().is_empty());
            if replacement {
                assert!(pending.is_empty());
                assert!(db.list_clips(true).unwrap().is_empty());
            } else {
                let trash = db.list_clips(true).unwrap();
                assert_eq!(trash.len(), 1);
                assert!(trash[0].deleted_at.is_some());
                assert_eq!(db.list_bookmarks(&trash[0].id).unwrap().len(), 1);
            }
        }
    }

    #[test]
    #[ignore = "Requires FFmpeg and FFprobe. Generated video and camera only"]
    fn failed_probes_preserve_the_camera_bookmarks_and_all_audio_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let db_path = root.join("library.sqlite");
        let db = Database::open(&db_path).unwrap();
        let saves = Saves::new(db_path.clone());
        let (camera, end) = crate::facecam::tests::generated_replay(root);
        let mut args = [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=size=160x90:rate=30:d=3",
            "-f",
            "lavfi",
            "-i",
            "sine=d=3:sample_rate=48000",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-c:a",
            "aac",
            "-map",
            "0:v",
        ]
        .map(String::from)
        .to_vec();
        for _ in 0..5 {
            args.extend(["-map".into(), "1:a".into()]);
        }
        for failures in [1, 3] {
            let dest = root.join(format!("capture-{failures}.mp4"));
            let ticket = saves.begin("Game".into(), 3, end, end, None, None).unwrap();
            args.push(dest.to_string_lossy().into_owned());
            truongclips_media::run_ffmpeg(&args).unwrap();
            args.pop();
            let before = std::fs::read(&dest).unwrap();
            let duration = saved_media::movie_duration(&dest).unwrap();
            assert!((duration - 3000).abs() <= 50);
            saved_media::MISSED_PROBES.with(|n| n.set(failures));
            let bookmark = |secs| PendingBookmark {
                dropped_at: end - Duration::from_secs(secs),
                note: "Marker".into(),
                source: "manual".into(),
            };
            index_saved_clip_detached(
                &dest,
                "Game",
                1920,
                1080,
                60,
                Delivery::default(),
                vec![bookmark(1), bookmark(4)],
                end,
                None,
                Some(&ticket),
                Some(&camera),
            )
            .unwrap();
            assert_eq!(std::fs::read(&dest).unwrap(), before);
            if failures == 3 {
                assert_eq!(saves.snapshot()[0].phase, SavePhase::Indexing);
                assert!(db
                    .find_clip_id_by_path(&normalize_clip_path(&dest))
                    .unwrap()
                    .is_none());
                let restarted = Saves::new(db_path.clone());
                let pending = root.join("pending-clips");
                assert_eq!(
                    retry_pending(&pending, &db_path, &mut Default::default(), &restarted),
                    1
                );
                assert_eq!(
                    retry_pending(&pending, &db_path, &mut Default::default(), &restarted),
                    0
                );
            } else {
                assert_eq!(saves.snapshot()[0].phase, SavePhase::Ready);
            }
            let id = db
                .find_clip_id_by_path(&normalize_clip_path(&dest))
                .unwrap()
                .unwrap();
            let row = db.get_clip(&id).unwrap().unwrap();
            assert_eq!((row.width, row.height), (160, 90));
            assert!((row.duration_ms - duration).abs() < 40);
            assert_eq!(
                serde_json::from_str::<Vec<serde_json::Value>>(&row.tracks_json)
                    .unwrap()
                    .len(),
                5
            );
            let marks = db.list_bookmarks(&id).unwrap();
            assert_eq!(marks.len(), 1);
            assert_eq!(marks[0].timestamp_ms, row.duration_ms - 1000);
            let track =
                truongclips_core::facecam::FacecamTrack::from_health(&row.health_json).unwrap();
            let info = truongclips_media::probe_clip(&track.path(&dest).unwrap()).unwrap();
            assert!((info.duration_ms + track.offset_ms - row.duration_ms).abs() < 60);
        }
    }

    #[test]
    fn deleted_original_and_session_backup_stay_out_of_a_new_scan() {
        if truongclips_media::locate_binary("ffmpeg").is_none()
            || truongclips_media::locate_binary("ffprobe").is_none()
        {
            return;
        }
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let db_path = root.join("db.sqlite");
        let kept = root.join("Test Game 2026.12.21 - 13.14.15.11.DVR.mp4");
        let backup = root.join("Crash.session.mkv");
        let recovered = root.join("Crash.mp4");
        let mut args = [
            "-v",
            "error",
            "-f",
            "lavfi",
            "-i",
            "color=s=64x64:r=5:d=0.5",
            "-f",
            "lavfi",
            "-i",
            "sine=d=0.5:r=48000",
            "-map",
            "0:v",
            "-c:v",
            "libx264",
            "-threads",
            "1",
            "-c:a",
            "aac",
        ]
        .map(String::from)
        .to_vec();
        for (i, name) in [
            "All Audio",
            "Game Audio",
            "Voice Chat",
            "System Audio",
            "Microphone",
        ]
        .iter()
        .enumerate()
        {
            args.extend([
                "-map".into(),
                "1:a".into(),
                format!("-metadata:s:a:{i}"),
                format!("title={name}"),
            ]);
        }
        args.push(backup.to_string_lossy().into_owned());
        truongclips_media::run_ffmpeg(&args).unwrap();
        let original = std::fs::read(&backup).unwrap();
        let make_kept = |duration: &str| {
            truongclips_media::run_ffmpeg(
                &[
                    "-y",
                    "-v",
                    "error",
                    "-f",
                    "lavfi",
                    "-i",
                    duration,
                    "-c:v",
                    "libx264",
                    "-threads",
                    "1",
                    kept.to_str().unwrap(),
                ]
                .map(String::from),
            )
            .unwrap()
        };
        make_kept("color=s=64x64:d=0.8");
        let rescan = || {
            let mut scan = RecoveryScan::new();
            scan.started += Duration::from_secs(1);
            scan.batch(root, &db_path, &Default::default(), &AtomicBool::new(false))
        };
        // Crash after the verified no-clobber rename and before inserting
        // the library row. A different video's file must never be adopted.
        let db = Database::open(&db_path).unwrap();
        crate::capture_engine::recover_interrupted_session(
            &backup,
            &recovered,
            &AtomicBool::new(false),
            Some(&db),
        )
        .unwrap();
        assert!(db.published_by_recovery(&backup, &recovered).unwrap());
        let unrelated = root.join("other.mp4");
        std::fs::rename(&recovered, &unrelated).unwrap();
        std::fs::copy(&kept, &recovered).unwrap();
        assert!(!db.published_by_recovery(&backup, &recovered).unwrap());
        drop(db);
        assert_eq!(rescan(), 1);
        assert_eq!(
            std::fs::read(&kept).unwrap(),
            std::fs::read(&recovered).unwrap()
        );
        std::fs::remove_file(&recovered).unwrap();
        std::fs::rename(&unrelated, &recovered).unwrap();
        assert_eq!(rescan(), 1);
        let db = Database::open(&db_path).unwrap();
        assert!(!db.published_by_recovery(&backup, &recovered).unwrap());
        let stale = db.list_clips(false).unwrap();
        assert_eq!(stale.len(), 2);
        for row in &stale {
            assert!(db.soft_delete_clip(&row.id, 100).unwrap());
            assert!(db
                .permanently_delete_trashed_clip(&row.id, |clip, _| {
                    if clip.file_path == normalize_clip_path(&recovered) {
                        std::fs::remove_file(&recovered).unwrap();
                    }
                    Ok(())
                })
                .unwrap());
        }
        drop(db);
        assert!(kept.exists() && !recovered.exists());
        assert_eq!(rescan(), 0);
        assert!(!recovered.exists());
        assert_eq!(std::fs::read(&backup).unwrap(), original);
        make_kept("color=red:s=80x80:d=1.2");
        assert_eq!(rescan(), 1);
        let rows = Database::open(&db_path).unwrap().list_clips(false).unwrap();
        assert_eq!(rows[0].width, 80);
        assert_eq!(rescan(), 0);
    }

    #[test]
    fn failed_metadata_retries_are_bounded_and_rotate_without_blocking_normal_receipts() {
        let d = tempfile::tempdir().unwrap();
        let db_path = d.path().join("library.db");
        let dir = d.path().join("pending");
        let saves = Saves::new(db_path.clone());
        for i in 0..3 {
            let path = d.path().join(format!("media-{i}.mp4"));
            std::fs::write(&path, b"vid").unwrap();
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
            let options = SaveOptions {
                needs_probe: i < 2,
                ..Default::default()
            };
            persist_pending(&dir, &clip, &vec![], &options).unwrap();
        }
        saved_media::MISSED_PROBES.with(|n| n.set(3));
        let mut probes = saved_media::ProbeRetries::default();
        let mut batch = |cancel| {
            let mut pending = Default::default();
            let n = retry_pending_batch(
                &dir,
                &db_path,
                &mut pending,
                &saves,
                &mut probes,
                &AtomicBool::new(cancel),
            );
            assert!(pending.len() >= 2);
            (n, saved_media::MISSED_PROBES.with(|n| n.get()))
        };
        assert_eq!(batch(true), (1, 3));
        assert_eq!(batch(false), (0, 2));
        assert_eq!(batch(false), (0, 1));
        assert_eq!(batch(false), (0, 1));
        saved_media::MISSED_PROBES.with(|n| n.set(0));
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
        let rows: BookmarkRows = vec![(300, "action".into(), "voice".into(), 1)];
        persist_pending(&dir, &clip, &rows, &SaveOptions::default()).unwrap();
        // v1 left a two-element tuple after a failed database write.
        std::fs::write(
            dir.join("legacy.json"),
            serde_json::to_vec(&(&clip, &rows)).unwrap(),
        )
        .unwrap();
        assert_eq!(
            retry_pending(&dir, &db_path, &mut Default::default(), &Saves::default()),
            0
        );
        std::fs::write(&path, b"vid").unwrap();
        assert_eq!(
            retry_pending(&dir, &db_path, &mut Default::default(), &Saves::default()),
            1
        );
        assert_eq!(
            retry_pending(&dir, &db_path, &mut Default::default(), &Saves::default()),
            0
        );
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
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
