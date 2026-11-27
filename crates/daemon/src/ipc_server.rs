use crate::capture_engine::LiveCaptureSupervisor;
use crate::hotkeys::{spawn_global_hotkeys, HotkeyAction};
use crate::power::{is_on_battery, SleepGuard};
use chrono::Local;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, watch, RwLock};
use tracing::{info, warn};
use truongclips_capture_traits::AppDetector;
use truongclips_core::config::{default_config_path, default_data_dir, default_db_path};
use truongclips_core::{
    read_frame, render_clip_path, write_frame, AppConfig, AudioDeviceSummary, BufferStatus,
    CaptureTarget, CompetingRecorderSummary, DaemonStatus, Database, GpuCapabilities,
    HealthSnapshot, IpcRequest, IpcResponse, LiveBufferInfo, MacPermissionStatus, MonitorSummary,
    NamingContext, NewClip, PlatformKind, RecorderState, IPC_PROTOCOL_VERSION,
};
use truongclips_media::{synthesize_chime_wav, CfrPacer, ChimeKind};

pub struct PendingBookmark {
    pub offset_secs: f32,
    pub note: String,
    pub source: String,
}

pub struct DaemonState {
    started_at: Instant,
    data_dir: PathBuf,
    config_path: PathBuf,
    config: AppConfig,
    recorder_state: RecorderState,
    active_game: Option<String>,
    last_game_seen_at: Option<Instant>,
    capture_target: CaptureTarget,
    privacy_mode: bool,
    silent_mic_warning: bool,
    gpu: GpuCapabilities,
    sleep_guard: Option<SleepGuard>,
    capture: LiveCaptureSupervisor,
    cfr_pacer: CfrPacer,
    competing_recorders: Vec<CompetingRecorderSummary>,
    pending_bookmarks: Vec<PendingBookmark>,
    saved_replay_count: u64,
}

impl DaemonState {
    pub fn new(config_path: PathBuf) -> Self {
        let data_dir = default_data_dir();
        let config = AppConfig::load_or_default(&config_path).unwrap_or_default();
        let gpu = probe_platform_gpu();
        let privacy_mode = config.audio.privacy_mode_active;
        let capture_target = config.recording.capture_target.clone();
        let capture = LiveCaptureSupervisor::new(data_dir.join("ring_segments"), &config, &gpu);
        let cfr_pacer = CfrPacer::new(config.recording.fps);

        Self {
            started_at: Instant::now(),
            data_dir,
            config_path,
            config,
            recorder_state: RecorderState::Buffering,
            active_game: None,
            last_game_seen_at: None,
            capture_target,
            privacy_mode,
            silent_mic_warning: false,
            gpu,
            sleep_guard: None,
            capture,
            cfr_pacer,
            competing_recorders: Vec::new(),
            pending_bookmarks: Vec::new(),
            saved_replay_count: 0,
        }
    }

    fn play_chime(&self, kind: ChimeKind) {
        if !self.config.daemon.audio_chimes_enabled || cfg!(test) {
            return;
        }
        let wav = synthesize_chime_wav(kind);
        #[cfg(target_os = "windows")]
        truongclips_platform_win::play_wav_chime_async(wav);
        #[cfg(target_os = "macos")]
        truongclips_platform_mac::play_wav_chime_async(wav);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = wav;
    }

    /// Periodic watchdog tick (~1-2s):
    /// - Keeps live capture running with auto-fallback & DXGI/stream recovery
    /// - Enforces Sensitive-Window Auto-Pause & Post-Exit Buffer Grace Period
    /// - Enforces Low-Disk Safety Brake & detects Windows Competing Recorders
    pub fn tick_watchers(&mut self) {
        let detector = platform_detector();

        // 1. Foreground app & Sensitive-Window Auto-Pause + Post-Exit Buffer Grace Period
        if let Ok(Some(fg)) = detector.foreground_app() {
            let blacklisted = fg.is_lock_screen
                || self.config.daemon.sensitive_window_auto_pause
                    && self
                        .config
                        .daemon
                        .sensitive_window_blacklist
                        .iter()
                        .any(|b| {
                            let needle = b.to_ascii_lowercase();
                            fg.display_name.to_ascii_lowercase().contains(&needle)
                                || fg
                                    .executable_or_bundle_id
                                    .to_ascii_lowercase()
                                    .contains(&needle)
                        });

            if blacklisted {
                if self.recorder_state == RecorderState::Buffering {
                    self.recorder_state = RecorderState::PausedSensitiveWindow;
                    self.capture.set_paused(true);
                }
            } else {
                if self.recorder_state == RecorderState::PausedSensitiveWindow {
                    self.recorder_state = RecorderState::Buffering;
                    self.capture.set_paused(false);
                }
                if fg.is_fullscreen {
                    self.active_game = Some(fg.display_name);
                    self.last_game_seen_at = Some(Instant::now());
                } else if let Some(last) = self.last_game_seen_at {
                    let grace =
                        Duration::from_secs(u64::from(self.config.buffer.post_exit_grace_secs));
                    if last.elapsed() > grace {
                        self.active_game = None;
                        self.last_game_seen_at = None;
                    }
                }
            }
        }

        // 2. Low-Disk Safety Brake
        if let Ok(Some(vol)) = detector.resolve_volume_for_path(&self.config.output_dir) {
            let threshold_bytes =
                u64::from(self.config.buffer.low_disk_threshold_gb) * 1024 * 1024 * 1024;
            if vol.available_bytes > 0 && vol.available_bytes < threshold_bytes {
                if self.recorder_state != RecorderState::PausedLowDisk {
                    warn!("Low-disk safety brake triggered; pausing ring buffer capture.");
                    self.recorder_state = RecorderState::PausedLowDisk;
                    self.capture.set_paused(true);
                    self.play_chime(ChimeKind::Warning);
                }
            } else if self.recorder_state == RecorderState::PausedLowDisk {
                self.recorder_state = RecorderState::Buffering;
                self.capture.set_paused(false);
            }
        }

        // 3. Competing Recorders (Windows only; empty on macOS)
        if let Ok(recorders) = detector.detect_competing_recorders() {
            self.competing_recorders = recorders
                .into_iter()
                .map(|r| CompetingRecorderSummary {
                    name: r.name,
                    process_name: r.process_name,
                    pid: r.pid,
                })
                .collect();
        }

        // 4. Advance live capture supervisor & prune rolling ring segments
        self.capture.tick();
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

        DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            platform: PlatformKind::current(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            state: self.recorder_state,
            active_game: self.active_game.clone(),
            capture_target: self.capture_target.clone(),
            privacy_mode_active: self.privacy_mode,
            buffer: BufferStatus {
                mode: self.config.buffer.mode,
                buffered_secs: stats.buffered_secs,
                target_secs: self.config.buffer.duration_secs,
                memory_bytes: 0,
                disk_bytes: stats.total_bytes,
            },
            health: HealthSnapshot {
                dropped_frames: self.cfr_pacer.dropped_frames(),
                avg_fps: self.cfr_pacer.target_fps() as f32,
                encoder_load_pct: None,
                active_encoder: active_enc,
                active_codec,
                on_battery: is_on_battery(),
                sleep_guard_active: self.sleep_guard.as_ref().is_some_and(SleepGuard::is_active),
                silent_mic_warning: self.silent_mic_warning,
            },
            gpu: self.gpu.clone(),
            competing_recorders: self.competing_recorders.clone(),
        }
    }

    pub fn handle_hotkey(&mut self, action: HotkeyAction) {
        let req = match action {
            HotkeyAction::SaveReplay => IpcRequest::TriggerSaveReplay { tag: None },
            HotkeyAction::ToggleRecording => IpcRequest::ToggleRecording,
            HotkeyAction::DropBookmark => IpcRequest::DropBookmark {
                note: "Hotkey bookmark".into(),
                source: "manual".into(),
            },
            HotkeyAction::TogglePrivacyMode => IpcRequest::SetPrivacyMode {
                enabled: !self.privacy_mode,
            },
        };
        let (resp, _) = self.handle_request(req);
        info!("Hotkey {action:?} handled -> {resp:?}");
    }

    pub fn handle_request(&mut self, request: IpcRequest) -> (IpcResponse, bool) {
        let mut trigger_shutdown = false;
        let response = match request {
            IpcRequest::Ping { .. } => IpcResponse::Pong {
                protocol_version: IPC_PROTOCOL_VERSION,
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
            },
            IpcRequest::GetStatus => IpcResponse::Status(Box::new(self.snapshot())),
            IpcRequest::ReloadConfig => match AppConfig::load_or_default(&self.config_path) {
                Ok(cfg) => {
                    self.privacy_mode = cfg.audio.privacy_mode_active;
                    self.capture_target = cfg.recording.capture_target.clone();
                    self.cfr_pacer = CfrPacer::new(cfg.recording.fps);
                    self.capture.reconfigure(&cfg, &self.gpu);
                    self.config = cfg;
                    IpcResponse::Ack {
                        message: "Configuration reloaded.".into(),
                    }
                }
                Err(err) => IpcResponse::Error {
                    code: "config_reload_failed".into(),
                    message: err.to_string(),
                },
            },
            IpcRequest::TriggerSaveReplay { tag } => self.save_replay_clip(tag),
            IpcRequest::ToggleRecording => self.toggle_full_session_recording(),
            IpcRequest::SetPrivacyMode { enabled } => {
                self.privacy_mode = enabled;
                IpcResponse::Ack {
                    message: if enabled {
                        "Audio-Only Privacy Mode enabled (Mic/Voice muted in recordings).".into()
                    } else {
                        "Audio-Only Privacy Mode disabled.".into()
                    },
                }
            }
            IpcRequest::DropBookmark { note, source } => {
                let offset_secs = self.capture.ring_stats().buffered_secs;
                self.pending_bookmarks.push(PendingBookmark {
                    offset_secs,
                    note: note.clone(),
                    source,
                });
                self.play_chime(ChimeKind::BookmarkDropped);
                IpcResponse::Ack {
                    message: format!("Bookmark dropped at {offset_secs:.1}s: {note}"),
                }
            }
            IpcRequest::SetCaptureTarget { target } => {
                self.capture_target = target;
                IpcResponse::Ack {
                    message: "Capture target updated.".into(),
                }
            }
            IpcRequest::ListMonitors => {
                let detector = platform_detector();
                match detector.list_monitors() {
                    Ok(list) => IpcResponse::Monitors {
                        items: list
                            .into_iter()
                            .map(|m| MonitorSummary {
                                id: m.id,
                                name: m.name,
                                width: m.width,
                                height: m.height,
                                refresh_hz: m.refresh_hz,
                                is_primary: m.is_primary,
                            })
                            .collect(),
                    },
                    Err(e) => IpcResponse::Error {
                        code: "list_monitors_failed".into(),
                        message: e.to_string(),
                    },
                }
            }
            IpcRequest::ListAudioDevices => IpcResponse::AudioDevices {
                items: platform_audio_devices(),
            },
            IpcRequest::DetectCompetingRecorders => {
                self.tick_watchers();
                IpcResponse::CompetingRecorders {
                    items: self.competing_recorders.clone(),
                }
            }
            IpcRequest::StopCompetingRecorder { pid } => {
                #[cfg(target_os = "windows")]
                {
                    match truongclips_platform_win::WinAppDetector::stop_competing_recorder(pid) {
                        Ok(()) => {
                            self.competing_recorders.retain(|r| r.pid != pid);
                            IpcResponse::Ack {
                                message: format!("Stopped competing recorder (PID {pid})."),
                            }
                        }
                        Err(err) => IpcResponse::Error {
                            code: "stop_recorder_failed".into(),
                            message: err.to_string(),
                        },
                    }
                }
                #[cfg(not(target_os = "windows"))]
                {
                    let _ = pid;
                    IpcResponse::Ack {
                        message: "Competing recorder stop is Windows-only.".into(),
                    }
                }
            }
            IpcRequest::GetLiveBufferInfo => {
                let stats = self.capture.ring_stats();
                IpcResponse::LiveBuffer(LiveBufferInfo {
                    available: stats.segment_count > 0,
                    snapshot_path: None,
                    buffered_secs: stats.buffered_secs,
                    packet_count: stats.segment_count,
                })
            }
            IpcRequest::CreateLiveSnapshot => {
                let snap_dir = self.data_dir.join("live_snapshots");
                let _ = std::fs::create_dir_all(&snap_dir);
                let snap_path = snap_dir.join("live_buffer_latest.mp4");
                let stats = self.capture.ring_stats();
                match self.capture.remux_ring_to_mp4(&snap_path) {
                    Ok(count) => IpcResponse::LiveBuffer(LiveBufferInfo {
                        available: true,
                        snapshot_path: Some(snap_path.to_string_lossy().into_owned()),
                        buffered_secs: stats.buffered_secs,
                        packet_count: count,
                    }),
                    Err(_) => IpcResponse::LiveBuffer(LiveBufferInfo {
                        available: false,
                        snapshot_path: None,
                        buffered_secs: stats.buffered_secs,
                        packet_count: stats.segment_count,
                    }),
                }
            }
            IpcRequest::GetMacPermissions => {
                IpcResponse::MacPermissions(platform_mac_permissions(&self.data_dir))
            }
            IpcRequest::QuiesceForUpdate => {
                self.recorder_state = RecorderState::Idle;
                self.capture.shutdown();
                self.sleep_guard = None;
                IpcResponse::Ack {
                    message: "Daemon quiesced cleanly for update.".into(),
                }
            }
            IpcRequest::Shutdown => {
                self.recorder_state = RecorderState::Idle;
                self.capture.shutdown();
                self.sleep_guard = None;
                trigger_shutdown = true;
                IpcResponse::Ack {
                    message: "Daemon shutting down.".into(),
                }
            }
        };
        (response, trigger_shutdown)
    }

    fn toggle_full_session_recording(&mut self) -> IpcResponse {
        if self.recorder_state == RecorderState::RecordingSession {
            self.recorder_state = RecorderState::Buffering;
            self.sleep_guard = None;
            match self.capture.stop_session_recording() {
                Ok(Some((dest, game))) => {
                    self.index_saved_clip(&dest, &game);
                    self.play_chime(ChimeKind::RecordingStopped);
                    IpcResponse::Ack {
                        message: format!("Saved full-session recording to {}", dest.display()),
                    }
                }
                Ok(None) => {
                    self.play_chime(ChimeKind::RecordingStopped);
                    IpcResponse::Ack {
                        message: "Full-session recording stopped; returned to replay buffer."
                            .into(),
                    }
                }
                Err(err) => IpcResponse::Error {
                    code: "session_stop_failed".into(),
                    message: err,
                },
            }
        } else {
            let game = self
                .active_game
                .clone()
                .unwrap_or_else(|| "Desktop".to_string());
            let mut ctx = NamingContext::new(&game, Local::now());
            ctx.tag = Some("Session".into());
            let dest = render_clip_path(
                &self.config.output_dir,
                self.config.nvidia_folder_structure,
                &self.config.naming_template,
                &ctx,
            );
            self.recorder_state = RecorderState::RecordingSession;
            self.sleep_guard = Some(SleepGuard::acquire(
                self.config.daemon.prevent_sleep_while_active,
                "TruongClips active recording",
            ));
            if !cfg!(test) {
                let _ = self
                    .capture
                    .start_session_recording(dest, game, &self.config, &self.gpu);
            }
            self.play_chime(ChimeKind::RecordingStarted);
            IpcResponse::Ack {
                message: "Full-session recording started.".into(),
            }
        }
    }

    fn save_replay_clip(&mut self, tag: Option<String>) -> IpcResponse {
        self.saved_replay_count += 1;
        let game = self
            .active_game
            .clone()
            .unwrap_or_else(|| "Desktop".to_string());
        let mut ctx = NamingContext::new(&game, Local::now());
        ctx.tag = tag;
        let dest = render_clip_path(
            &self.config.output_dir,
            self.config.nvidia_folder_structure,
            &self.config.naming_template,
            &ctx,
        );

        match self.capture.remux_ring_to_mp4(&dest) {
            Ok(seg_count) => {
                self.index_saved_clip(&dest, &game);
                self.play_chime(ChimeKind::ReplaySaved);
                IpcResponse::Ack {
                    message: format!(
                        "Saved replay clip ({seg_count} segments) to {}",
                        dest.display()
                    ),
                }
            }
            Err(err) => {
                self.play_chime(ChimeKind::Warning);
                IpcResponse::Error {
                    code: "save_replay_failed".into(),
                    message: err,
                }
            }
        }
    }

    fn index_saved_clip(&mut self, path: &std::path::Path, game_name: &str) {
        let Ok(db) = Database::open(&default_db_path()) else {
            return;
        };
        let detector = platform_detector();
        let drive_uuid = detector
            .resolve_volume_for_path(path)
            .ok()
            .flatten()
            .map(|v| v.drive_uuid);

        let probed = truongclips_media::probe_clip(path).ok();
        let size = std::fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);
        let new_clip = NewClip {
            file_path: path.to_string_lossy().into_owned(),
            drive_uuid,
            game_name: game_name.to_string(),
            session_id: Some(format!("session-{}", Local::now().format("%Y%m%d"))),
            created_at: Local::now().timestamp(),
            duration_ms: probed.as_ref().map_or(0, |p| p.duration_ms),
            width: probed
                .as_ref()
                .map_or(self.config.recording.width as i32, |p| p.width),
            height: probed
                .as_ref()
                .map_or(self.config.recording.height as i32, |p| p.height),
            fps: probed
                .as_ref()
                .map_or(f64::from(self.config.recording.fps), |p| p.fps),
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
                "dropped_frames": self.cfr_pacer.dropped_frames(),
                "avg_fps": self.cfr_pacer.target_fps(),
            })
            .to_string(),
        };

        if let Ok(Some(clip)) = db.insert_clip_ignore_duplicate(&new_clip) {
            for bm in self.pending_bookmarks.drain(..) {
                let _ = db.add_bookmark(
                    &clip.id,
                    (bm.offset_secs * 1000.0) as i64,
                    &bm.note,
                    &bm.source,
                );
            }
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
    match read_frame::<_, IpcRequest>(&mut stream).await {
        Ok(request) => {
            let (response, trigger_shutdown) = {
                let mut guard = state.write().await;
                guard.handle_request(request)
            };
            if let Err(err) = write_frame(&mut stream, &response).await {
                warn!("failed to write IPC response: {err}");
            }
            if trigger_shutdown {
                let _ = shutdown_tx.send(true);
            }
        }
        Err(err) => {
            warn!("failed to read IPC request: {err}");
        }
    }
}

pub async fn run_ipc_server(
    endpoint: String,
    config_path: Option<PathBuf>,
    shutdown_tx: watch::Sender<bool>,
) -> anyhow::Result<()> {
    let initial_state = DaemonState::new(config_path.unwrap_or_else(default_config_path));
    let hotkeys_cfg = initial_state.config.hotkeys.clone();
    let state = Arc::new(RwLock::new(initial_state));
    let mut shutdown_rx = shutdown_tx.subscribe();

    // Global OS hotkey listener
    let (hk_tx, mut hk_rx) = mpsc::unbounded_channel();
    spawn_global_hotkeys(hotkeys_cfg, hk_tx);
    let hk_state = Arc::clone(&state);
    let mut hk_shutdown = shutdown_tx.subscribe();
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = hk_shutdown.changed() => {
                    if *hk_shutdown.borrow() {
                        break;
                    }
                }
                Some(action) = hk_rx.recv() => {
                    let mut guard = hk_state.write().await;
                    guard.handle_hotkey(action);
                }
            }
        }
    });

    // Background capture supervisor & OS watcher (starts capture promptly at 500ms, then ticks every 2s)
    let watcher_state = Arc::clone(&state);
    let mut watcher_shutdown = shutdown_tx.subscribe();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_millis(500),
            Duration::from_secs(2),
        );
        loop {
            tokio::select! {
                _ = watcher_shutdown.changed() => {
                    if *watcher_shutdown.borrow() {
                        break;
                    }
                }
                _ = interval.tick() => {
                    let mut guard = watcher_state.write().await;
                    guard.tick_watchers();
                }
            }
        }
    });

    info!("truongclips-daemon IPC listening on {endpoint}");

    #[cfg(target_os = "windows")]
    {
        use tokio::net::windows::named_pipe::ServerOptions;

        let mut server = ServerOptions::new()
            .first_pipe_instance(true)
            .create(&endpoint)?;

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = server.connect() => {
                    res?;
                    let connected = server;
                    server = ServerOptions::new().create(&endpoint)?;
                    let state_clone = Arc::clone(&state);
                    let tx_clone = shutdown_tx.clone();
                    tokio::spawn(async move {
                        handle_connection(connected, state_clone, tx_clone).await;
                    });
                }
            }
        }
        let mut guard = state.write().await;
        guard.capture.shutdown();
        Ok(())
    }

    #[cfg(not(target_os = "windows"))]
    {
        use tokio::net::UnixListener;

        let sock_path = PathBuf::from(&endpoint);
        if sock_path.exists() {
            let _ = std::fs::remove_file(&sock_path);
        }
        if let Some(parent) = sock_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let listener = UnixListener::bind(&sock_path)?;

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = listener.accept() => {
                    let (stream, _) = res?;
                    let state_clone = Arc::clone(&state);
                    let tx_clone = shutdown_tx.clone();
                    tokio::spawn(async move {
                        handle_connection(stream, state_clone, tx_clone).await;
                    });
                }
            }
        }
        let mut guard = state.write().await;
        guard.capture.shutdown();
        let _ = std::fs::remove_file(&sock_path);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use truongclips_core::{read_frame, write_frame};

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
        #[cfg(target_os = "windows")]
        let endpoint = format!(r"\\.\pipe\truongclips-daemon-test-{unique}");
        #[cfg(not(target_os = "windows"))]
        let endpoint = std::env::temp_dir()
            .join(format!("truongclips-daemon-test-{unique}.sock"))
            .to_string_lossy()
            .into_owned();

        let (shutdown_tx, _) = watch::channel(false);
        let server_ep = endpoint.clone();
        let server_tx = shutdown_tx.clone();
        let handle = tokio::spawn(async move {
            run_ipc_server(server_ep, None, server_tx)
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
        match status {
            IpcResponse::Status(s) => {
                assert_eq!(s.state, RecorderState::Buffering);
                assert!(!s.privacy_mode_active);
            }
            other => panic!("expected Status, got {other:?}"),
        }

        let devices = send_once(&endpoint, &IpcRequest::ListAudioDevices).await;
        assert!(matches!(devices, IpcResponse::AudioDevices { items } if !items.is_empty()));

        let _ = send_once(&endpoint, &IpcRequest::SetPrivacyMode { enabled: true }).await;
        let _ = send_once(&endpoint, &IpcRequest::ToggleRecording).await;

        let status2 = send_once(&endpoint, &IpcRequest::GetStatus).await;
        match status2 {
            IpcResponse::Status(s) => {
                assert_eq!(s.state, RecorderState::RecordingSession);
                assert!(s.privacy_mode_active);
            }
            other => panic!("expected Status, got {other:?}"),
        }

        let _ = send_once(&endpoint, &IpcRequest::Shutdown).await;
        tokio::time::timeout(Duration::from_secs(3), handle)
            .await
            .expect("server stopped promptly")
            .expect("server join");
    }
}
