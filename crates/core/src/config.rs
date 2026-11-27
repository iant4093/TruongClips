use crate::types::{AudioCodec, BufferMode, CaptureTarget, PlatformKind, VideoCodec};
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error accessing config: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unsupported config schema version: {0}")]
    UnsupportedVersion(u32),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordingConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub cqp: u8,
    pub codec_preference: Vec<VideoCodec>,
    pub hdr_enabled: bool,
    pub gpu_downscale: bool,
    pub capture_target: CaptureTarget,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            cqp: 22,
            codec_preference: vec![VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
            hdr_enabled: false,
            gpu_downscale: true,
            capture_target: CaptureTarget::ActiveGameOrDisplay,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BufferConfig {
    pub mode: BufferMode,
    pub duration_secs: u32,
    pub ram_cap_mb: u32,
    pub disk_segment_secs: u32,
    pub low_disk_threshold_gb: u32,
    pub post_exit_grace_secs: u32,
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            mode: BufferMode::RamOnly,
            duration_secs: 120,
            ram_cap_mb: 2048,
            disk_segment_secs: 5,
            low_disk_threshold_gb: 5,
            post_exit_grace_secs: 150,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AudioConfig {
    pub codec: AudioCodec,
    pub bitrate_kbps: u32,
    pub mic_device_id: Option<String>,
    pub mic_soft_limiter: bool,
    pub include_system_catchall: bool,
    pub privacy_mode_active: bool,
    pub voice_apps: Vec<String>,
    pub music_apps: Vec<String>,
}

impl Default for AudioConfig {
    fn default() -> Self {
        Self {
            codec: AudioCodec::Aac,
            bitrate_kbps: 192,
            mic_device_id: None,
            mic_soft_limiter: true,
            include_system_catchall: false,
            privacy_mode_active: false,
            voice_apps: vec![
                "Discord".into(),
                "TeamSpeak".into(),
                "Mumble".into(),
                "Slack".into(),
            ],
            music_apps: vec!["Spotify".into(), "Apple Music".into(), "Music".into()],
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HotkeyConfig {
    pub save_replay: String,
    pub toggle_recording: String,
    pub drop_bookmark: String,
    pub toggle_privacy_mode: String,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        match PlatformKind::current() {
            PlatformKind::MacOs => Self {
                save_replay: "Cmd+Shift+F10".into(),
                toggle_recording: "Cmd+Shift+F9".into(),
                drop_bookmark: "Cmd+Shift+F8".into(),
                toggle_privacy_mode: "Cmd+Shift+M".into(),
            },
            _ => Self {
                save_replay: "Alt+F10".into(),
                toggle_recording: "Alt+F9".into(),
                drop_bookmark: "Alt+F8".into(),
                toggle_privacy_mode: "Alt+Shift+M".into(),
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonConfig {
    pub autostart: bool,
    pub startup_delay_secs: u32,
    pub idle_afk_pause_mins: u32,
    pub sensitive_window_auto_pause: bool,
    pub sensitive_window_blacklist: Vec<String>,
    pub audio_chimes_enabled: bool,
    pub borderless_toast_enabled: bool,
    pub prevent_sleep_while_active: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            autostart: false,
            startup_delay_secs: 20,
            idle_afk_pause_mins: 10,
            sensitive_window_auto_pause: true,
            sensitive_window_blacklist: vec![
                "1Password".into(),
                "Bitwarden".into(),
                "KeePassXC".into(),
                "Keychain Access".into(),
            ],
            audio_chimes_enabled: true,
            borderless_toast_enabled: true,
            prevent_sleep_while_active: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExportConfig {
    pub discord_default_target_mb: u32,
    pub strip_metadata_on_share: bool,
    pub pause_queue_on_game_launch: bool,
    pub smart_cut_default: bool,
}

impl Default for ExportConfig {
    fn default() -> Self {
        Self {
            discord_default_target_mb: 10,
            strip_metadata_on_share: true,
            pause_queue_on_game_launch: true,
            smart_cut_default: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AiConfig {
    pub whisper_model: String,
    pub wake_word_enabled: bool,
    pub wake_word_phrase: String,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            whisper_model: "small.en".into(),
            wake_word_enabled: false,
            wake_word_phrase: "Clip that".into(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppConfig {
    pub schema_version: u32,
    pub output_dir: PathBuf,
    pub naming_template: String,
    pub nvidia_folder_structure: bool,
    pub trash_retention_days: u32,
    pub recording: RecordingConfig,
    pub buffer: BufferConfig,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
    pub daemon: DaemonConfig,
    pub export: ExportConfig,
    pub ai: AiConfig,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            output_dir: default_videos_dir(),
            naming_template: "{game} {date} - {time}.{ms}.DVR.mp4".into(),
            nvidia_folder_structure: true,
            trash_retention_days: 30,
            recording: RecordingConfig::default(),
            buffer: BufferConfig::default(),
            audio: AudioConfig::default(),
            hotkeys: HotkeyConfig::default(),
            daemon: DaemonConfig::default(),
            export: ExportConfig::default(),
            ai: AiConfig::default(),
        }
    }
}

impl AppConfig {
    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let cfg: Self = serde_json::from_str(&raw)?;
        if cfg.schema_version > CONFIG_SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedVersion(cfg.schema_version));
        }
        Ok(cfg)
    }

    /// Writes configuration atomically (temp file + rename) so sudden crashes never corrupt settings.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_string_pretty(self)?;
        let tmp_path = path.with_extension("json.tmp");
        fs::write(&tmp_path, payload)?;
        if path.exists() {
            let _ = fs::remove_file(path);
        }
        fs::rename(&tmp_path, path)?;
        Ok(())
    }

    pub fn export_portable_json(&self) -> Result<String, ConfigError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn import_portable_json(raw: &str) -> Result<Self, ConfigError> {
        let cfg: Self = serde_json::from_str(raw)?;
        if cfg.schema_version > CONFIG_SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedVersion(cfg.schema_version));
        }
        Ok(cfg)
    }
}

pub fn default_data_dir() -> PathBuf {
    if let Some(dirs) = ProjectDirs::from("com", "truong", "TruongClips") {
        return dirs.data_local_dir().to_path_buf();
    }
    std::env::temp_dir().join("TruongClips")
}

pub fn default_config_path() -> PathBuf {
    default_data_dir().join("config.json")
}

pub fn default_db_path() -> PathBuf {
    default_data_dir().join("library.db")
}

pub fn default_videos_dir() -> PathBuf {
    if let Some(user_dirs) = UserDirs::new() {
        if let Some(videos) = user_dirs.video_dir() {
            return videos.join("TruongClips");
        }
        return user_dirs.home_dir().join("Videos").join("TruongClips");
    }
    PathBuf::from("TruongClips")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn config_round_trip_atomic_save() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let mut cfg = AppConfig::default();
        cfg.recording.fps = 120;
        cfg.buffer.duration_secs = 300;
        cfg.save_atomic(&path).expect("save");

        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert_eq!(loaded, cfg);

        let portable = loaded.export_portable_json().expect("export");
        let imported = AppConfig::import_portable_json(&portable).expect("import");
        assert_eq!(imported, cfg);
    }

    #[test]
    fn config_rejects_future_schema_version() {
        let cfg = AppConfig {
            schema_version: CONFIG_SCHEMA_VERSION + 10,
            ..Default::default()
        };
        let json = serde_json::to_string(&cfg).expect("json");
        let err = AppConfig::import_portable_json(&json).unwrap_err();
        assert!(matches!(err, ConfigError::UnsupportedVersion(_)));
    }
}
