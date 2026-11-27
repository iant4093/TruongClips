use crate::power::{is_on_battery, SleepGuard};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{watch, RwLock};
use tracing::{info, warn};
use truongclips_core::{
    config::default_config_path, read_frame, write_frame, AppConfig, BufferStatus, DaemonStatus,
    GpuCapabilities, HealthSnapshot, IpcRequest, IpcResponse, LiveBufferInfo, PlatformKind,
    RecorderState, IPC_PROTOCOL_VERSION,
};

pub struct DaemonState {
    started_at: Instant,
    config_path: PathBuf,
    config: AppConfig,
    recorder_state: RecorderState,
    privacy_mode: bool,
    gpu: GpuCapabilities,
    sleep_guard: Option<SleepGuard>,
    saved_replay_count: u64,
}

impl DaemonState {
    pub fn new(config_path: PathBuf) -> Self {
        let config = AppConfig::load_or_default(&config_path).unwrap_or_default();
        let gpu = probe_platform_gpu();
        let privacy_mode = config.audio.privacy_mode_active;
        Self {
            started_at: Instant::now(),
            config_path,
            config,
            recorder_state: RecorderState::Buffering,
            privacy_mode,
            gpu,
            sleep_guard: None,
            saved_replay_count: 0,
        }
    }

    pub fn snapshot(&self) -> DaemonStatus {
        DaemonStatus {
            protocol_version: IPC_PROTOCOL_VERSION,
            daemon_version: env!("CARGO_PKG_VERSION").to_string(),
            pid: std::process::id(),
            platform: PlatformKind::current(),
            uptime_secs: self.started_at.elapsed().as_secs(),
            state: self.recorder_state,
            active_game: None,
            privacy_mode_active: self.privacy_mode,
            buffer: BufferStatus {
                mode: self.config.buffer.mode,
                buffered_secs: 0.0,
                target_secs: self.config.buffer.duration_secs,
                memory_bytes: 0,
                disk_bytes: 0,
            },
            health: HealthSnapshot {
                dropped_frames: 0,
                avg_fps: 0.0,
                encoder_load_pct: None,
                active_encoder: self.gpu.available_backends.first().copied(),
                active_codec: self.gpu.supported_codecs.first().copied(),
                on_battery: is_on_battery(),
                sleep_guard_active: self.sleep_guard.as_ref().is_some_and(SleepGuard::is_active),
            },
            gpu: self.gpu.clone(),
        }
    }

    pub fn handle_request(
        &mut self,
        request: IpcRequest,
        shutdown_tx: &watch::Sender<bool>,
    ) -> IpcResponse {
        match request {
            IpcRequest::Ping { .. } => IpcResponse::Pong {
                protocol_version: IPC_PROTOCOL_VERSION,
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                pid: std::process::id(),
            },
            IpcRequest::GetStatus => IpcResponse::Status(self.snapshot()),
            IpcRequest::ReloadConfig => match AppConfig::load_or_default(&self.config_path) {
                Ok(cfg) => {
                    self.privacy_mode = cfg.audio.privacy_mode_active;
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
            IpcRequest::TriggerSaveReplay { tag } => {
                self.saved_replay_count += 1;
                let suffix = tag.map(|t| format!(" (tag: {t})")).unwrap_or_default();
                IpcResponse::Ack {
                    message: format!(
                        "Stub replay save #{} queued{suffix} — capture pipeline activates in Phase 2.",
                        self.saved_replay_count
                    ),
                }
            }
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
                        message: "Full-session recording started (Phase 1 stub).".into(),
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
            IpcRequest::GetLiveBufferInfo => IpcResponse::LiveBuffer(LiveBufferInfo {
                available: false,
                snapshot_path: None,
                buffered_secs: 0.0,
            }),
            IpcRequest::QuiesceForUpdate => {
                self.recorder_state = RecorderState::Idle;
                self.sleep_guard = None;
                IpcResponse::Ack {
                    message: "Daemon quiesced for update.".into(),
                }
            }
            IpcRequest::Shutdown => {
                self.recorder_state = RecorderState::Idle;
                self.sleep_guard = None;
                let _ = shutdown_tx.send(true);
                IpcResponse::Ack {
                    message: "Daemon shutting down.".into(),
                }
            }
        }
    }
}

fn probe_platform_gpu() -> GpuCapabilities {
    #[cfg(target_os = "windows")]
    {
        truongclips_platform_win::probe_stub_capabilities()
    }
    #[cfg(target_os = "macos")]
    {
        truongclips_platform_mac::probe_stub_capabilities()
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        truongclips_platform_win::probe_stub_capabilities()
    }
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
            let response = {
                let mut guard = state.write().await;
                guard.handle_request(request, &shutdown_tx)
            };
            if let Err(err) = write_frame(&mut stream, &response).await {
                warn!("failed to write IPC response: {err}");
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
