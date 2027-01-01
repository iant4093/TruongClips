use crate::types::{
    BufferMode, CaptureTarget, EncoderBackend, MacPermissionStatus, PlatformKind, VideoCodec,
};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

pub const IPC_PROTOCOL_VERSION: u32 = 1;
pub const MAX_IPC_FRAME_BYTES: usize = 256 * 1024;

fn default_true() -> bool {
    true
}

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

/// Color processing of the running encoder, independent of the user's preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptureColor {
    Sdr,
    Hdr,
    HdrToSdr,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HealthSnapshot {
    pub dropped_frames: u64,
    pub avg_fps: f32,
    /// Frame cadence including held images. avg_fps counts source updates.
    #[serde(default)]
    pub encoded_fps: Option<f32>,
    #[serde(default)]
    pub recording_encoded_fps: Option<f32>,
    #[serde(default)]
    pub reconnecting: bool,
    #[serde(default)]
    pub recording_reconnecting: bool,
    #[serde(default)]
    pub recording_interrupted: bool,
    /// None when the native Windows capture path is not applicable.
    #[serde(default)]
    pub native_capture: Option<bool>,
    #[serde(default)]
    pub display_missing: bool,
    #[serde(default)]
    pub capture_color: Option<CaptureColor>,
    #[serde(default)]
    pub capture_retrying: bool,
    #[serde(default)]
    pub active_mic_id: Option<String>,
    #[serde(default)]
    pub fps_measured: bool,
    #[serde(default)]
    pub recording_fps: Option<f32>,
    #[serde(default)]
    pub recording_stalled: bool,
    /// Recent severely degraded gameplay capture, retained briefly across Alt+Tab.
    #[serde(default)]
    pub recent_low_fps: Option<u32>,
    #[serde(default)]
    pub duplicated_frames: u64,
    #[serde(default)]
    pub capture_stalled: bool,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SavePhase {
    Collecting,
    Preparing,
    Queued,
    Saving,
    Finishing,
    FinishingFacecam,
    Indexing,
    Ready,
    Failed,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SaveStatus {
    pub id: String,
    pub game: String,
    pub created_ms: i64,
    pub session: bool,
    pub phase: SavePhase,
    pub requested_secs: u32,
    pub wait_ms: u64,
    #[serde(default)]
    pub progress_pct: Option<u8>,
    pub remaining_ms: u64,
    pub can_undo: bool,
    pub clip_id: Option<String>,
    pub file_path: Option<String>,
    pub detail: Option<String>,
}

/// Clip-specific warnings survive delayed indexing. Only send the reason,
/// never a private window title, process name or drive path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum SaveWarning {
    LowDisk,
    Privacy,
    DisplayChanged,
    WorkerExited,
    MissingEnd { ms: u64 },
    TimingUnknown,
}

impl SaveWarning {
    pub fn saved_message(self) -> String {
        match self {
            Self::LowDisk => "Saved early · low disk space".into(),
            Self::Privacy => "Saved early · privacy pause".into(),
            Self::DisplayChanged => "Saved early · display changed".into(),
            Self::WorkerExited => "Partial recording saved".into(),
            Self::MissingEnd { ms } => format!("Saved · last {:.1}s missing", ms as f64 / 1000.0),
            Self::TimingUnknown => "Saved · check the ending".into(),
        }
    }
}

/// A tray notification never needs the clip path, game title or library.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveNotice {
    pub id: String,
    pub session: bool,
    #[serde(default)]
    pub interrupted: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<SaveWarning>,
    pub phase: SavePhase,
    pub clip_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SaveUpdate {
    pub pid: u32,
    pub revision: u64,
    pub clips_saved: u64,
    pub in_game: bool,
    pub enabled: bool,
    pub seconds: u32,
    pub discord_mb: u32,
    pub notices: Vec<SaveNotice>,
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
    /// Unlike active_game, this does not include the post-exit naming grace period.
    #[serde(default)]
    pub game_in_foreground: bool,
    pub capture_target: CaptureTarget,
    pub privacy_mode_active: bool,
    pub buffer: BufferStatus,
    pub health: HealthSnapshot,
    #[serde(default)]
    pub facecam: crate::facecam::FacecamStatus,
    pub gpu: GpuCapabilities,
    pub competing_recorders: Vec<CompetingRecorderSummary>,
    /// Clips added to the library since the daemon started, so the app can refresh when a
    /// hotkey saves one.
    #[serde(default)]
    pub clips_saved: u64,
    #[serde(default)]
    pub recovered_clips: u64,
    /// Plain words on the spoken "save a replay" phrase: listening, or what it still needs.
    /// `None` when it's off.
    #[serde(default)]
    pub voice_trigger: Option<String>,
    /// Whether background Instant Replay buffering is currently enabled by the user.
    #[serde(default = "default_true")]
    pub replay_enabled: bool,
    /// True while the daemon is actively staging/remuxing a triggered Save Replay clip.
    #[serde(default)]
    pub saving_replay: bool,
    #[serde(default)]
    pub saves: Vec<SaveStatus>,
    #[serde(default)]
    pub last_indexed_id: Option<String>,
    #[serde(default)]
    pub recording_secs: Option<u64>,
    #[serde(default)]
    pub recording_bytes: u64,
    #[serde(default)]
    pub recording_transition: bool,
    #[serde(default)]
    pub replay_pause: Option<String>,
    #[serde(default)]
    pub shortcut_states: std::collections::BTreeMap<String, String>,
    #[serde(default)]
    pub shortcut_test: Option<(u64, Option<String>)>,
    #[serde(default)]
    pub voice_test: Option<(u64, Option<String>)>,
    /// Recent input level, 0 to 100. Present only during a user-requested test.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub voice_test_level: Option<u8>,
    /// True on macOS when the daemon lacks Screen Recording permission and is waiting before
    /// starting capture (so the UI can explain why the buffer is empty instead of looking stuck).
    #[serde(default)]
    pub screen_permission_missing: bool,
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
    WaitForSave { pid: u32, revision: u64 },
    ReloadConfig,
    RetryCamera,
    RetryMicrophone { device_id: String },
    StopCamera,
    RefreshVoiceModel,
    TriggerSaveReplay { tag: Option<String> },
    ToggleRecording,
    SetRecording { enabled: bool },
    UndoSave { id: String },
    ProtectSave { clip_id: String },
    TestVoice,
    TestShortcuts { active: bool },
    SetReplayEnabled { enabled: bool },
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
    SaveUpdate(Box<SaveUpdate>),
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
        // Scope pipe name per Windows user SID (avoiding DOMAINA\user vs DOMAINB\user collisions
        // and USERNAME env drift); falls back to USERNAME only if token query fails.
        let identity = current_win_user_sid().unwrap_or_else(|| {
            std::env::var("USERNAME")
                .unwrap_or_else(|_| "user".into())
                .to_ascii_lowercase()
        });
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in identity.as_bytes() {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        format!(r"\\.\pipe\truongclips-daemon-v1-{hash:016x}")
    }
    #[cfg(not(target_os = "windows"))]
    {
        // Place the socket inside a private per-UID 0o700 directory (never directly in shared /tmp)
        // using geteuid() so launchd and GUI sessions always agree without relying on $USER.
        extern "C" {
            fn geteuid() -> u32;
        }
        let uid = unsafe { geteuid() };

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
        // Nest inside a dedicated `tc-u<uid>` dir so the server can enforce strict 0o700 ownership.
        let candidate = std::env::temp_dir()
            .join(format!("tc-u{uid}"))
            .join("v1.sock");
        if candidate.to_string_lossy().len() < 96 {
            candidate.to_string_lossy().into_owned()
        } else {
            format!("/tmp/tc-u{uid}/v1.sock")
        }
    }
}

#[cfg(target_os = "windows")]
fn current_win_user_sid() -> Option<String> {
    use std::ffi::c_void;
    const TOKEN_QUERY: u32 = 0x0008;
    const TOKEN_USER_CLASS: u32 = 1;

    #[link(name = "advapi32")]
    extern "system" {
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

    let mut token: *mut c_void = std::ptr::null_mut();
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0
        || token.is_null()
    {
        return None;
    }
    struct OwnedHandle(*mut c_void);
    impl Drop for OwnedHandle {
        fn drop(&mut self) {
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
    let _tok = OwnedHandle(token);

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
    let sid_ptr = unsafe { *(buf.as_ptr().cast::<*mut c_void>()) };
    if sid_ptr.is_null() {
        return None;
    }
    let mut wide_ptr: *mut u16 = std::ptr::null_mut();
    if unsafe { ConvertSidToStringSidW(sid_ptr, &mut wide_ptr) } == 0 || wide_ptr.is_null() {
        return None;
    }
    struct OwnedLocal(*mut c_void);
    impl Drop for OwnedLocal {
        fn drop(&mut self) {
            unsafe {
                LocalFree(self.0);
            }
        }
    }
    let _wide = OwnedLocal(wide_ptr.cast::<c_void>());
    let mut len = 0usize;
    unsafe {
        while *wide_ptr.add(len) != 0 && len < 256 {
            len += 1;
        }
        Some(String::from_utf16_lossy(std::slice::from_raw_parts(
            wide_ptr, len,
        )))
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
