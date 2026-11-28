use serde::{Deserialize, Serialize};
use thiserror::Error;
use truongclips_core::{
    AudioTrackRole, CaptureTarget, EncoderBackend, GpuCapabilities, VideoCodec,
};

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("OS permission missing: {0}")]
    PermissionDenied(String),
    #[error("Capture target unavailable or closed: {0}")]
    TargetUnavailable(String),
    #[error("Display/GPU device lost (requires watchdog recovery): {0}")]
    AccessLost(String),
    #[error("Unsupported capability on this platform: {0}")]
    Unsupported(String),
    #[error("Backend error: {0}")]
    Backend(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PixelFormat {
    Bgra8,
    Nv12,
    P010,
    Rgba16Float,
}

#[derive(Debug, Clone)]
pub struct VideoCaptureConfig {
    pub target: CaptureTarget,
    pub target_fps: u32,
    pub capture_cursor: bool,
    pub hdr: bool,
}

/// Platform-neutral handle to either a zero-copy GPU texture reference or CPU staging buffer.
#[derive(Debug, Clone)]
pub enum FrameSurface {
    /// Zero-copy platform handle (e.g., ID3D11Texture2D pointer token on Windows, IOSurface ID on macOS).
    NativeHandle(u64),
    /// Software fallback buffer (BGRA8 / NV12).
    CpuBuffer(Vec<u8>),
}

#[derive(Debug, Clone)]
pub struct VideoFrame {
    pub pts_ns: i64,
    pub width: u32,
    pub height: u32,
    pub format: PixelFormat,
    pub is_hdr: bool,
    pub surface: FrameSurface,
}

#[derive(Debug, Clone)]
pub enum CaptureEvent {
    Frame(VideoFrame),
    AccessLost,
    TargetClosed,
}

/// OS-agnostic video capture contract (WGC/DXGI on Windows, ScreenCaptureKit on macOS).
pub trait VideoCapturer: Send {
    fn start(&mut self, config: VideoCaptureConfig) -> Result<(), CaptureError>;
    fn next_event(&mut self) -> Result<Option<CaptureEvent>, CaptureError>;
    fn stop(&mut self) -> Result<(), CaptureError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioDeviceInfo {
    pub id: String,
    pub name: String,
    pub is_default: bool,
    pub is_input: bool,
    pub is_bluetooth_hfp: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AudioSourceSpec {
    ProcessTree {
        role: AudioTrackRole,
        executable_names: Vec<String>,
        pids: Vec<u32>,
    },
    InputDevice {
        device_id: Option<String>,
    },
    SystemLoopback,
}

#[derive(Debug, Clone)]
pub struct AudioPacket {
    pub role: AudioTrackRole,
    pub pts_ns: i64,
    pub sample_rate_hz: u32,
    pub channels: u16,
    pub samples_f32: Vec<f32>,
}

#[derive(Debug, Clone)]
pub enum AudioEvent {
    Packet(AudioPacket),
    DeviceDisconnected(String),
    DeviceReconnected(AudioDeviceInfo),
    SilentWarning(AudioTrackRole),
}

/// OS-agnostic audio capture contract (WASAPI Application Loopback on Windows, Core Audio Process Taps on macOS).
pub trait AudioCapturer: Send {
    fn list_devices(&self) -> Result<Vec<AudioDeviceInfo>, CaptureError>;
    fn start(&mut self, sources: Vec<AudioSourceSpec>) -> Result<(), CaptureError>;
    fn next_event(&mut self) -> Result<Option<AudioEvent>, CaptureError>;
    fn stop(&mut self) -> Result<(), CaptureError>;
}

#[derive(Debug, Clone)]
pub struct EncoderConfig {
    pub backend: EncoderBackend,
    pub codec: VideoCodec,
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub cqp: u8,
    pub keyframe_interval_secs: u32,
    pub is_hdr_10bit: bool,
}

#[derive(Debug, Clone)]
pub struct EncodedPacket {
    pub pts_ns: i64,
    pub dts_ns: i64,
    pub is_keyframe: bool,
    pub data: Vec<u8>,
}

/// Hardware / software video encoder contract (D3D11VA/libavcodec on Windows, VideoToolbox on macOS, x264 fallback).
pub trait HwEncoder: Send {
    fn probe_capabilities(&self) -> Result<GpuCapabilities, CaptureError>;
    fn configure(&mut self, config: EncoderConfig) -> Result<(), CaptureError>;
    fn encode_frame(&mut self, frame: &VideoFrame) -> Result<Vec<EncodedPacket>, CaptureError>;
    fn flush(&mut self) -> Result<Vec<EncodedPacket>, CaptureError>;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForegroundApp {
    pub pid: u32,
    pub executable_or_bundle_id: String,
    pub display_name: String,
    pub window_title: String,
    pub is_fullscreen: bool,
    pub is_lock_screen: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompetingRecorder {
    pub name: String,
    pub process_name: String,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeInfo {
    pub mount_point: String,
    pub drive_uuid: String,
    pub available_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub id: String,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub offset_x: i32,
    pub offset_y: i32,
    pub refresh_hz: u32,
    pub is_primary: bool,
}

/// OS-agnostic foreground game detection, volume UUID matching, and competing-recorder detector.
pub trait AppDetector: Send + Sync {
    fn foreground_app(&self) -> Result<Option<ForegroundApp>, CaptureError>;
    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError>;
    fn detect_competing_recorders(&self) -> Result<Vec<CompetingRecorder>, CaptureError>;
    fn resolve_volume_for_path(
        &self,
        path: &std::path::Path,
    ) -> Result<Option<VolumeInfo>, CaptureError>;
}
