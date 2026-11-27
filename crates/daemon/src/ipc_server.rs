use crate::power::{is_on_battery, SleepGuard};
use chrono::Local;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{watch, RwLock};
use tracing::{info, warn};
use truongclips_capture_traits::AppDetector;
use truongclips_core::config::{default_config_path, default_data_dir, default_db_path};
use truongclips_core::{
    read_frame, render_clip_path, write_frame, AppConfig, AudioDeviceSummary, BufferMode,
    BufferStatus, CaptureTarget, CompetingRecorderSummary, DaemonStatus, Database, GpuCapabilities,
    HealthSnapshot, IpcRequest, IpcResponse, LiveBufferInfo, MacPermissionStatus, MonitorSummary,
    NamingContext, NewClip, PlatformKind, RecorderState, IPC_PROTOCOL_VERSION,
};
use truongclips_media::{CfrPacer, DiskRingBuffer, LowDiskAction, RamRingBuffer};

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
    ram_buffer: RamRingBuffer,
    disk_buffer: Option<DiskRingBuffer>,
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
        let ram_buffer = RamRingBuffer::new(config.buffer.duration_secs, config.buffer.ram_cap_mb);
        let disk_buffer = if config.buffer.mode == BufferMode::CrashSafeDisk {
            DiskRingBuffer::open(
                data_dir.join("ring_segments"),
                config.buffer.disk_segment_secs,
                config.buffer.duration_secs,
                config.buffer.low_disk_threshold_gb,
            )
            .ok()
        } else {
            None
        };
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
            ram_buffer,
            disk_buffer,
            cfr_pacer,
            competing_recorders: Vec::new(),
            pending_bookmarks: Vec::new(),
            saved_replay_count: 0,
        }
    }

    /// Periodic watcher tick (called every ~2s): updates foreground game, sensitive-window pause,
    /// Post-Exit Buffer Grace Period, Low-Disk Safety Brake, and Competing Recorder Detector.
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
                }
            } else {
                if self.recorder_state == RecorderState::PausedSensitiveWindow {
                    self.recorder_state = RecorderState::Buffering;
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
            if let Some(ref disk_buf) = self.disk_buffer {
                match disk_buf.evaluate_low_disk_brake(vol.available_bytes, true) {
                    LowDiskAction::Continue => {
                        if self.recorder_state == RecorderState::PausedLowDisk {
                            self.recorder_state = RecorderState::Buffering;
                        }
                    }
                    LowDiskAction::FallbackToRam => {
                        warn!("Low-disk safety brake triggered; falling back to RAM-only ring buffer.");
                        self.config.buffer.mode = BufferMode::RamOnly;
                        self.disk_buffer = None;
                    }
                    LowDiskAction::PauseRecording => {
                        self.recorder_state = RecorderState::PausedLowDisk;
                    }
                }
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
    }

    pub fn snapshot(&self) -> DaemonStatus {
        let (buffered_secs, memory_bytes, disk_bytes) = match self.config.buffer.mode {
            BufferMode::RamOnly => (
                self.ram_buffer.buffered_secs(),
                self.ram_buffer.memory_bytes(),
                0,
            ),
            BufferMode::CrashSafeDisk => {
                let db = self.disk_buffer.as_ref();
                (
                    db.map_or(0.0, DiskRingBuffer::buffered_secs),
                    0,
                    db.map_or(0, DiskRingBuffer::total_bytes),
                )
            }
        };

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
                buffered_secs,
                target_secs: self.config.buffer.duration_secs,
                memory_bytes,
                disk_bytes,
            },
            health: HealthSnapshot {
                dropped_frames: self.cfr_pacer.dropped_frames(),
                avg_fps: self.cfr_pacer.target_fps() as f32,
                encoder_load_pct: None,
                active_encoder: self.gpu.available_backends.first().copied(),
                active_codec: self.gpu.supported_codecs.first().copied(),
                on_battery: is_on_battery(),
                sleep_guard_active: self.sleep_guard.as_ref().is_some_and(SleepGuard::is_active),
                silent_mic_warning: self.silent_mic_warning,
            },
            gpu: self.gpu.clone(),
            competing_recorders: self.competing_recorders.clone(),
        }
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
                    self.ram_buffer =
                        RamRingBuffer::new(cfg.buffer.duration_secs, cfg.buffer.ram_cap_mb);
                    self.cfr_pacer = CfrPacer::new(cfg.recording.fps);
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
            IpcRequest::ToggleRecording => {
                if self.recorder_state == RecorderState::RecordingSession {
                    self.recorder_state = RecorderState::Buffering;
                    self.sleep_guard = None;
                    IpcResponse::Ack {
                        message: "Full-session recording stopped; returned to replay buffer."
                            .into(),
                    }
                } else {
                    self.recorder_state = RecorderState::RecordingSession;
                    self.sleep_guard = Some(SleepGuard::acquire(
                        self.config.daemon.prevent_sleep_while_active,
                        "TruongClips active recording",
                    ));
                    IpcResponse::Ack {
                        message: "Full-session recording started.".into(),
                    }
                }
            }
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
                let offset_secs = self.ram_buffer.buffered_secs();
                self.pending_bookmarks.push(PendingBookmark {
                    offset_secs,
                    note: note.clone(),
                    source,
                });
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
            IpcRequest::GetLiveBufferInfo => IpcResponse::LiveBuffer(LiveBufferInfo {
                available: !self.ram_buffer.is_empty()
                    || self
                        .disk_buffer
                        .as_ref()
                        .is_some_and(|b| !b.segments().is_empty()),
                snapshot_path: None,
                buffered_secs: self.ram_buffer.buffered_secs(),
                packet_count: self.ram_buffer.len(),
            }),
            IpcRequest::CreateLiveSnapshot => {
                let snap_dir = self.data_dir.join("live_snapshots");
                let _ = std::fs::create_dir_all(&snap_dir);
                let snap_path = snap_dir.join("live_buffer_latest.mkv");
                if let Some(ref disk_buf) = self.disk_buffer {
                    let manifest = snap_dir.join("concat.txt");
                    if disk_buf.write_concat_manifest(&manifest).unwrap_or(0) > 0 {
                        let args = vec![
                            "-y".into(),
                            "-f".into(),
                            "concat".into(),
                            "-safe".into(),
                            "0".into(),
                            "-i".into(),
                            manifest.to_string_lossy().into_owned(),
                            "-c".into(),
                            "copy".into(),
                            snap_path.to_string_lossy().into_owned(),
                        ];
                        if truongclips_media::run_ffmpeg(&args).is_ok() {
                            return (
                                IpcResponse::LiveBuffer(LiveBufferInfo {
                                    available: true,
                                    snapshot_path: Some(snap_path.to_string_lossy().into_owned()),
                                    buffered_secs: disk_buf.buffered_secs(),
                                    packet_count: disk_buf.segments().len(),
                                }),
                                false,
                            );
                        }
                    }
                }
                IpcResponse::LiveBuffer(LiveBufferInfo {
                    available: false,
                    snapshot_path: None,
                    buffered_secs: self.ram_buffer.buffered_secs(),
                    packet_count: self.ram_buffer.len(),
                })
            }
            IpcRequest::GetMacPermissions => {
                IpcResponse::MacPermissions(platform_mac_permissions(&self.data_dir))
            }
            IpcRequest::QuiesceForUpdate => {
                self.recorder_state = RecorderState::Idle;
                self.sleep_guard = None;
                IpcResponse::Ack {
                    message: "Daemon quiesced cleanly for update.".into(),
                }
            }
            IpcRequest::Shutdown => {
                self.recorder_state = RecorderState::Idle;
                self.sleep_guard = None;
                trigger_shutdown = true;
                IpcResponse::Ack {
                    message: "Daemon shutting down.".into(),
                }
            }
        };
        (response, trigger_shutdown)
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

        // If disk segments exist and FFmpeg is available, remux cleanly into a CFR MP4 & index in SQLite.
        if let Some(ref disk_buf) = self.disk_buffer {
            if !disk_buf.segments().is_empty() {
                if let Some(parent) = dest.parent() {
                    let _ = std::fs::create_dir_all(parent);
                }
                let manifest = self.data_dir.join("save_concat.txt");
                if disk_buf.write_concat_manifest(&manifest).is_ok() {
                    let args = vec![
                        "-y".into(),
                        "-f".into(),
                        "concat".into(),
                        "-safe".into(),
                        "0".into(),
                        "-i".into(),
                        manifest.to_string_lossy().into_owned(),
                        "-c".into(),
                        "copy".into(),
                        "-movflags".into(),
                        "+faststart".into(),
                        dest.to_string_lossy().into_owned(),
                    ];
                    if truongclips_media::run_ffmpeg(&args).is_ok() {
                        self.index_saved_clip(&dest, &game);
                        return IpcResponse::Ack {
                            message: format!("Saved replay clip to {}", dest.display()),
                        };
                    }
                }
            }
        }

        IpcResponse::Ack {
            message: format!(
                "Replay save #{} target resolved to {} (buffer currently at {:.1}s).",
                self.saved_replay_count,
                dest.display(),
                self.ram_buffer.buffered_secs()
            ),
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
                .map_or_else(|| "hevc".into(), |p| p.codec.clone()),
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

        if let Ok(clip) = db.insert_clip(&new_clip) {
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
    let state = Arc::new(RwLock::new(DaemonState::new(
        config_path.unwrap_or_else(default_config_path),
    )));
    let mut shutdown_rx = shutdown_tx.subscribe();

    // Background OS watcher (foreground game, sensitive-window pause, competing recorders)
    let watcher_state = Arc::clone(&state);
    let mut watcher_shutdown = shutdown_tx.subscribe();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval_at(
            tokio::time::Instant::now() + Duration::from_secs(2),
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
