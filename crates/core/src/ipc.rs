use crate::types::{
    BufferMode, CaptureTarget, EncoderBackend, MacPermissionStatus, PlatformKind, VideoCodec,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const IPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_IPC_FRAME_BYTES: usize = 256 * 1024;

#[derive(Debug, Error)]
pub enum IpcError {
    #[error("IPC I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("IPC JSON error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("IPC frame too large: {0} bytes (max {MAX_IPC_FRAME_BYTES})")]
    FrameTooLarge(usize),
    #[error("IPC connection closed unexpectedly")]
    Disconnected,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecorderState {
    Idle,
    Buffering,
    RecordingSession,
    PausedAfk,
    PausedSensitiveWindow,
    PausedLowDisk,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BufferStatus {
    pub mode: BufferMode,
    pub buffered_secs: f32,
    pub target_secs: u32,
    pub memory_bytes: u64,
    pub disk_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub dropped_frames: u64,
    pub avg_fps: f32,
    pub encoder_load_pct: Option<f32>,
    pub active_encoder: Option<EncoderBackend>,
    pub active_codec: Option<VideoCodec>,
    pub on_battery: bool,
    pub sleep_guard_active: bool,
    pub silent_mic_warning: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GpuCapabilities {
    pub adapter_name: String,
    pub available_backends: Vec<EncoderBackend>,
    pub supported_codecs: Vec<VideoCodec>,
    pub software_fallback_only: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorSummary {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    #[serde(default)]
    pub offset_x: i32,
    #[serde(default)]
    pub offset_y: i32,
    pub refresh_hz: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioDeviceSummary {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_input: bool,
    pub is_bluetooth_hfp: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompetingRecorderSummary {
    pub name: String,
    pub process_name: String,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub protocol_version: u32,
    pub daemon_version: String,
    pub pid: u32,
    pub platform: PlatformKind,
    pub uptime_secs: u64,
    pub state: RecorderState,
    pub active_game: Option<String>,
    pub capture_target: CaptureTarget,
    pub privacy_mode_active: bool,
    pub buffer: BufferStatus,
    pub health: HealthSnapshot,
    pub gpu: GpuCapabilities,
    pub competing_recorders: Vec<CompetingRecorderSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LiveBufferInfo {
    pub available: bool,
    pub snapshot_path: Option<String>,
    pub buffered_secs: f32,
    pub packet_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping { client_version: String },
    GetStatus,
    ReloadConfig,
    TriggerSaveReplay { tag: Option<String> },
    ToggleRecording,
    SetPrivacyMode { enabled: bool },
    DropBookmark { note: String, source: String },
    SetCaptureTarget { target: CaptureTarget },
    ListMonitors,
    ListAudioDevices,
    DetectCompetingRecorders,
    StopCompetingRecorder { pid: u32 },
    GetLiveBufferInfo,
    CreateLiveSnapshot,
    GetMacPermissions,
    QuiesceForUpdate,
    Shutdown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum IpcResponse {
    Pong {
        protocol_version: u32,
        daemon_version: String,
        pid: u32,
    },
    Status(Box<DaemonStatus>),
    Ack {
        message: String,
    },
    Monitors {
        items: Vec<MonitorSummary>,
    },
    AudioDevices {
        items: Vec<AudioDeviceSummary>,
    },
    CompetingRecorders {
        items: Vec<CompetingRecorderSummary>,
    },
    LiveBuffer(LiveBufferInfo),
    MacPermissions(MacPermissionStatus),
    Error {
        code: String,
        message: String,
    },
}

/// Returns the default OS-specific IPC endpoint (Named Pipe on Windows, Unix Domain Socket on macOS/Unix).
pub fn default_ipc_endpoint() -> String {
    if let Ok(custom) = std::env::var("TRUONGCLIPS_IPC_ENDPOINT") {
        if !custom.trim().is_empty() {
            return custom;
        }
    }

    #[cfg(target_os = "windows")]
    {
        // Scope pipe name per Windows user to avoid Fast User Switching collisions.
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "user".into());
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in user.to_ascii_lowercase().as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!(r"\\.\pipe\truongclips-daemon-v1-{hash:016x}")
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Place the socket inside a private per-user 0o700 directory (never directly in shared /tmp)
        // while staying well under macOS's 104-byte sockaddr_un.sun_path limit.
        let user = std::env::var("USER").unwrap_or_else(|_| "user".into());
        let mut hash: u32 = 0x811c_9dc5;
        for b in user.as_bytes() {
            hash ^= u32::from(*b);
            hash = hash.wrapping_mul(0x0100_0193);
        }

        if let Ok(xdg) = std::env::var("XDG_RUNTIME_DIR") {
            let trimmed = xdg.trim();
            if !trimmed.is_empty() {
                let p = std::path::PathBuf::from(trimmed)
                    .join("truongclips")
                    .join("v1.sock");
                if p.to_string_lossy().len() < 96 {
                    return p.to_string_lossy().into_owned();
                }
            }
        }

        // On macOS, std::env::temp_dir() resolves to per-user 0o700 $TMPDIR (/var/folders/.../T/).
        // Nest inside a dedicated `tc-<hash>` dir so the server can enforce strict 0o700 ownership.
        let candidate = std::env::temp_dir()
            .join(format!("tc-{hash:08x}"))
            .join("v1.sock");
        if candidate.to_string_lossy().len() < 96 {
            candidate.to_string_lossy().into_owned()
        } else {
            format!("/tmp/tc-{hash:08x}/v1.sock")
        }
    }
}

/// Writes a length-prefixed UTF-8 JSON frame (u32 big-endian length + payload).
pub async fn write_frame<W, T>(writer: &mut W, value: &T) -> Result<(), IpcError>
where
    W: AsyncWrite + Unpin,
    T: Serialize,
{
    let payload = serde_json::to_vec(value)?;
    if payload.len() > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(payload.len()));
    }
    let len = payload.len() as u32;
    let mut framed = Vec::with_capacity(4 + payload.len());
    framed.extend_from_slice(&len.to_be_bytes());
    framed.extend_from_slice(&payload);
    writer.write_all(&framed).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a length-prefixed UTF-8 JSON frame (u32 big-endian length + payload)
/// without eagerly allocating `len` bytes before data arrives.
pub async fn read_frame<R, T>(reader: &mut R) -> Result<T, IpcError>
where
    R: AsyncRead + Unpin,
    T: for<'de> Deserialize<'de>,
{
    let mut len_buf = [0u8; 4];
    match reader.read_exact(&mut len_buf).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(IpcError::Disconnected);
        }
        Err(err) => return Err(IpcError::Io(err)),
    }
    let len = u32::from_be_bytes(len_buf) as usize;
    if len > MAX_IPC_FRAME_BYTES {
        return Err(IpcError::FrameTooLarge(len));
    }
    let mut buf = Vec::with_capacity(len.min(4096));
    let mut limited = reader.take(len as u64);
    limited.read_to_end(&mut buf).await?;
    if buf.len() != len {
        return Err(IpcError::Disconnected);
    }
    Ok(serde_json::from_slice(&buf)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn frame_round_trip() {
        let (mut client, mut server) = tokio::io::duplex(4096);
        let req = IpcRequest::Ping {
            client_version: "0.1.0".into(),
        };
        write_frame(&mut client, &req).await.expect("write");
        let decoded: IpcRequest = read_frame(&mut server).await.expect("read");
        assert_eq!(decoded, req);
    }
}
