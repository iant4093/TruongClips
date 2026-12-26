use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PlatformKind {
    Windows,
    MacOs,
    Other,
}

impl PlatformKind {
    pub const fn current() -> Self {
        #[cfg(target_os = "windows")]
        {
            Self::Windows
        }
        #[cfg(target_os = "macos")]
        {
            Self::MacOs
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            Self::Other
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    Hevc,
    H264,
    Av1,
}

impl VideoCodec {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hevc => "hevc",
            Self::H264 => "h264",
            Self::Av1 => "av1",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Aac,
    Opus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EncoderBackend {
    Nvenc,
    Amf,
    Qsv,
    VideoToolbox,
    SvtAv1,
    X264,
}

impl EncoderBackend {
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::Nvenc => "NVIDIA NVENC",
            Self::Amf => "AMD AMF",
            Self::Qsv => "Intel QSV",
            Self::VideoToolbox => "Apple VideoToolbox",
            Self::SvtAv1 => "SVT-AV1",
            Self::X264 => "CPU x264",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BufferMode {
    RamOnly,
    CrashSafeDisk,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CaptureTarget {
    ActiveGameOrDisplay,
    Monitor { id: String, name: String },
    Window { handle_id: u64, title: String },
}

/// Name of the first audio track of a recording: game and mic mixed, so every player plays both.
pub const MIX_TRACK_NAME: &str = "Game + Microphone";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioTrackRole {
    Game,
    Voice,
    Music,
    Mic,
    SystemOther,
    /// Game and mic mixed together: the track players play by default.
    Mix,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClipTrackMeta {
    pub index: u32,
    pub role: AudioTrackRole,
    pub label: String,
    pub codec: AudioCodec,
    pub sample_rate_hz: u32,
    pub channels: u16,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClipHealth {
    pub dropped_frames: u64,
    pub avg_fps: f32,
    pub encoder_load_pct: Option<f32>,
    pub encoder_backend: Option<EncoderBackend>,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportPreset {
    Discord10Mb,
    Discord25Mb,
    Discord50Mb,
    OriginalQuality,
    Gif,
    AnimatedWebp,
    AudioMp3,
    AudioWav,
    LosslessSmartCut,
    LosslessKeyframeCopy,
}

impl ExportPreset {
    pub const fn discord_target_mb(self) -> Option<u32> {
        match self {
            Self::Discord10Mb => Some(10),
            Self::Discord25Mb => Some(25),
            Self::Discord50Mb => Some(50),
            _ => None,
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Discord10Mb => "discord_10mb",
            Self::Discord25Mb => "discord_25mb",
            Self::Discord50Mb => "discord_50mb",
            Self::OriginalQuality => "original_quality",
            Self::Gif => "gif",
            Self::AnimatedWebp => "animated_webp",
            Self::AudioMp3 => "audio_mp3",
            Self::AudioWav => "audio_wav",
            Self::LosslessSmartCut => "lossless_smart_cut",
            Self::LosslessKeyframeCopy => "lossless_keyframe_copy",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeRangeMs {
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrackEditSettings {
    pub track_index: u32,
    pub volume: f32,
    pub muted: bool,
    pub sync_offset_ms: i32,
    pub fade_in_ms: u32,
    pub fade_out_ms: u32,
    pub spot_mutes: Vec<TimeRangeMs>,
}

impl Default for TrackEditSettings {
    fn default() -> Self {
        Self {
            track_index: 0,
            volume: 1.0,
            muted: false,
            sync_offset_ms: 0,
            fade_in_ms: 0,
            fade_out_ms: 0,
            spot_mutes: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CropPreset {
    None,
    Zoom16x9,
    Vertical9x16Center,
    Vertical9x16Left,
    Vertical9x16Right,
    Custom,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CropSettings {
    pub preset: CropPreset,
    /// Normalized 0.0..=1.0 crop box.
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub zoom: f32,
}

impl Default for CropSettings {
    fn default() -> Self {
        Self {
            preset: CropPreset::None,
            x: 0.0,
            y: 0.0,
            width: 1.0,
            height: 1.0,
            zoom: 1.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DuckingSettings {
    pub enabled: bool,
    pub trigger_track_index: u32,
    pub target_track_index: u32,
    pub attenuation_db: f32,
}

impl Default for DuckingSettings {
    fn default() -> Self {
        Self {
            enabled: false,
            trigger_track_index: 3,
            target_track_index: 0,
            attenuation_db: -8.0,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionStyle {
    #[default]
    Classic,
    Highlight,
    Pop,
    Pill,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ClipEditPayload {
    pub trim_start_ms: i64,
    pub trim_end_ms: Option<i64>,
    pub middle_cuts: Vec<TimeRangeMs>,
    pub tracks: Vec<TrackEditSettings>,
    pub crop: CropSettings,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub facecam: Option<crate::facecam::FacecamEdit>,
    pub auto_normalize_lufs: Option<f32>,
    pub ducking: DuckingSettings,
    pub hdr_to_sdr: bool,
    pub burn_captions: bool,
    #[serde(default)]
    pub caption_font: Option<String>,
    #[serde(default)]
    pub caption_style: CaptionStyle,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptionWord {
    pub text: String,
    pub start_ms: i64,
    pub end_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CaptionSegment {
    pub id: u32,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub words: Vec<CaptionWord>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StorageBreakdownEntry {
    pub game_name: String,
    pub clip_count: i64,
    pub total_bytes: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TccGrantState {
    Granted,
    DeniedOrStale,
    NotApplicable,
}

fn default_tcc_not_applicable() -> TccGrantState {
    TccGrantState::NotApplicable
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MacPermissionStatus {
    pub screen_recording: TccGrantState,
    pub system_audio: TccGrantState,
    pub microphone: TccGrantState,
    #[serde(default = "default_tcc_not_applicable")]
    pub input_monitoring: TccGrantState,
    pub post_update_regrant_recommended: bool,
    pub screen_settings_url: String,
    pub audio_settings_url: String,
    pub mic_settings_url: String,
    #[serde(default)]
    pub input_monitoring_settings_url: String,
}
