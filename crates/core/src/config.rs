use crate::types::{AudioCodec, BufferMode, CaptureTarget, PlatformKind, VideoCodec};
use directories::{ProjectDirs, UserDirs};
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const CONFIG_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("I/O error accessing config: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unsupported config schema version: {0}")]
    UnsupportedVersion(u32),
    #[error("Invalid configuration value: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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
#[serde(default)]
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

fn is_unc_or_network_path(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(p)) = path.components().next() {
            return matches!(
                p.kind(),
                Prefix::UNC(_, _) | Prefix::VerbatimUNC(_, _) | Prefix::DeviceNS(_)
            );
        }
        let s = path.to_string_lossy();
        (s.starts_with(r"\\") && !s.starts_with(r"\\?\")) || s.starts_with("//")
    }
    #[cfg(not(target_os = "windows"))]
    {
        let s = path.to_string_lossy();
        s.starts_with(r"\\") || s.starts_with("//")
    }
}

fn is_bare_filesystem_root(path: &Path) -> bool {
    let has_normal = path
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)));
    !has_normal
}

fn validate_hotkey_field(label: &str, binding: &str) -> Result<(), ConfigError> {
    let trimmed = binding.trim();
    if trimmed.is_empty() || trimmed.len() > 64 || trimmed.chars().any(|c| c.is_control()) {
        return Err(ConfigError::Validation(format!(
            "Hotkey '{label}' must be 1..=64 printable characters."
        )));
    }
    Ok(())
}

impl AppConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.schema_version == 0 || self.schema_version > CONFIG_SCHEMA_VERSION {
            return Err(ConfigError::UnsupportedVersion(self.schema_version));
        }
        let out_str = self.output_dir.to_string_lossy();
        if out_str.trim().is_empty()
            || out_str.chars().any(|c| c.is_control())
            || !self.output_dir.is_absolute()
            || self
                .output_dir
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || is_unc_or_network_path(&self.output_dir)
            || is_bare_filesystem_root(&self.output_dir)
        {
            return Err(ConfigError::Validation(
                "Output directory must be an absolute local non-root path without '..' or network UNC prefixes."
                    .into(),
            ));
        }
        if self.trash_retention_days == 0 || self.trash_retention_days > 365 {
            return Err(ConfigError::Validation(
                "Trash retention must be between 1 and 365 days.".into(),
            ));
        }
        if self.recording.width < 320
            || self.recording.height < 240
            || self.recording.width > 7680
            || self.recording.height > 4320
        {
            return Err(ConfigError::Validation(
                "Recording resolution must be between 320x240 and 7680x4320.".into(),
            ));
        }
        if self.recording.fps == 0 || self.recording.fps > 240 {
            return Err(ConfigError::Validation(
                "Recording FPS must be between 1 and 240.".into(),
            ));
        }
        if self.recording.cqp > 51 {
            return Err(ConfigError::Validation(
                "CQP quality must be between 0 and 51.".into(),
            ));
        }
        if self.recording.codec_preference.is_empty() {
            return Err(ConfigError::Validation(
                "Codec preference list cannot be empty.".into(),
            ));
        }
        if let CaptureTarget::Window { ref title, .. } = self.recording.capture_target {
            if title.len() > 256 || title.chars().any(|c| c.is_control()) {
                return Err(ConfigError::Validation(
                    "Capture window title must be <= 256 printable characters.".into(),
                ));
            }
        }
        if self.buffer.duration_secs < 5 || self.buffer.duration_secs > 3600 {
            return Err(ConfigError::Validation(
                "Replay buffer duration must be between 5 and 3600 seconds.".into(),
            ));
        }
        if self.buffer.disk_segment_secs < 2 || self.buffer.disk_segment_secs > 15 {
            return Err(ConfigError::Validation(
                "Disk segment duration must be between 2 and 15 seconds.".into(),
            ));
        }
        if self.buffer.ram_cap_mb < 64 || self.buffer.ram_cap_mb > 32_768 {
            return Err(ConfigError::Validation(
                "RAM buffer cap must be between 64 MB and 32768 MB.".into(),
            ));
        }
        if self.buffer.low_disk_threshold_gb == 0 || self.buffer.low_disk_threshold_gb > 1024 {
            return Err(ConfigError::Validation(
                "Low-disk safety threshold must be between 1 GB and 1024 GB.".into(),
            ));
        }
        if self.buffer.post_exit_grace_secs > 600 {
            return Err(ConfigError::Validation(
                "Post-exit grace period must be at most 600 seconds.".into(),
            ));
        }
        if self.audio.bitrate_kbps < 64 || self.audio.bitrate_kbps > 512 {
            return Err(ConfigError::Validation(
                "Audio bitrate must be between 64 and 512 kbps.".into(),
            ));
        }
        if self.daemon.startup_delay_secs > 120 {
            return Err(ConfigError::Validation(
                "Daemon startup delay must be at most 120 seconds.".into(),
            ));
        }
        if self.export.discord_default_target_mb == 0 || self.export.discord_default_target_mb > 500
        {
            return Err(ConfigError::Validation(
                "Discord target size must be between 1 MB and 500 MB.".into(),
            ));
        }
        let tpl = self.naming_template.trim();
        if tpl.is_empty()
            || tpl.len() > 160
            || tpl.contains("..")
            || tpl.contains('/')
            || tpl.contains('\\')
            || tpl.chars().any(|c| c.is_control())
        {
            return Err(ConfigError::Validation(
                "Naming template must be 1..=160 printable chars without path separators or '..'."
                    .into(),
            ));
        }
        validate_hotkey_field("save_replay", &self.hotkeys.save_replay)?;
        validate_hotkey_field("toggle_recording", &self.hotkeys.toggle_recording)?;
        validate_hotkey_field("drop_bookmark", &self.hotkeys.drop_bookmark)?;
        validate_hotkey_field("toggle_privacy_mode", &self.hotkeys.toggle_privacy_mode)?;
        Ok(())
    }

    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let cfg: Self = serde_json::from_str(&raw)?;
        cfg.validate()?;
        Ok(cfg)
    }

    /// Writes configuration durably and atomically (unique temp file + `sync_all` + atomic replace).
    /// Never removes the existing config file before replacement so power loss cannot wipe settings.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let payload = serde_json::to_string_pretty(self)?;
        let tmp_name = format!(".config-{}-{}.tmp", std::process::id(), Uuid::new_v4());
        let tmp_path = parent.join(tmp_name);

        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
        }

        if let Err(err) = replace_file_atomic(&tmp_path, path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(ConfigError::Io(err));
        }
        Ok(())
    }

    pub fn export_portable_json(&self) -> Result<String, ConfigError> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn import_portable_json(raw: &str) -> Result<Self, ConfigError> {
        let cfg: Self = serde_json::from_str(raw)?;
        cfg.validate()?;
        Ok(cfg)
    }
}

fn replace_file_atomic(src: &Path, dst: &Path) -> std::io::Result<()> {
    #[cfg(target_os = "windows")]
    {
        // Rust's `std::fs::rename` on Windows uses `SetFileInformationByHandle(FileRenameInfo)`
        // with `ReplaceIfExists = TRUE`, replacing `dst` in-place without an unlinked gap window.
        // Retry briefly on transient sharing/AV-scanner lock contention.
        let mut last_err = None;
        for attempt in 0..6u64 {
            match fs::rename(src, dst) {
                Ok(()) => return Ok(()),
                Err(err)
                    if matches!(
                        err.kind(),
                        std::io::ErrorKind::PermissionDenied | std::io::ErrorKind::WouldBlock
                    ) || matches!(err.raw_os_error(), Some(5 | 32 | 33)) =>
                {
                    last_err = Some(err);
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                }
                Err(err) => return Err(err),
            }
        }
        Err(last_err
            .unwrap_or_else(|| std::io::Error::other("Atomic config rename failed after retries")))
    }
    #[cfg(not(target_os = "windows"))]
    {
        fs::rename(src, dst)?;
        if let Some(parent) = dst.parent() {
            if let Ok(dir) = File::open(parent) {
                let _ = dir.sync_all();
            }
        }
        Ok(())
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
        // Second save exercises overwrite path on Windows/Unix
        cfg.recording.cqp = 18;
        cfg.save_atomic(&path).expect("overwrite save");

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

    #[test]
    fn config_rejects_invalid_naming_template_traversal() {
        let cfg = AppConfig {
            naming_template: "../evil.mp4".into(),
            ..Default::default()
        };
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
    }
}
