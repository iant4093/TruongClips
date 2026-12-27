use crate::types::{AudioCodec, BufferMode, CaptureTarget, PlatformKind, VideoCodec};
use directories::UserDirs;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;
use uuid::Uuid;

pub const CONFIG_SCHEMA_VERSION: u32 = 5;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("Couldn't read or save settings: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Unsupported config schema version: {0}")]
    UnsupportedVersion(u32),
    #[error("Invalid setting: {0}")]
    Validation(String),
}

fn default_true() -> bool {
    true
}

fn default_max_disk_cache_mb() -> u32 {
    4096
}

fn default_borderless_toast_secs() -> u32 {
    6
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
    /// Convert an HDR display to BT.709 SDR. Off by default. Compatible
    /// Direct3D 11 capture stays on the GPU. Other converters can require
    /// full-size CPU readbacks, which are expensive at 1440p and 4K.
    pub hdr_auto_tonemap: bool,
    pub gpu_downscale: bool,
    pub capture_target: CaptureTarget,
}

impl Default for RecordingConfig {
    fn default() -> Self {
        Self {
            width: 1920,
            height: 1080,
            fps: 60,
            cqp: 20,
            // H.264 first: the app's own player (WebView2 / WKWebView) cannot show HEVC on
            // many machines, which left the in-app player blank.
            codec_preference: vec![VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1],
            hdr_enabled: false,
            hdr_auto_tonemap: false,
            // Record at the screen's own size by default (capped at 4K); `width`/`height`
            // only apply when the user picks a smaller recording size.
            gpu_downscale: false,
            capture_target: CaptureTarget::ActiveGameOrDisplay,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BufferConfig {
    /// Whether background Instant Replay buffering is turned on.
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub mode: BufferMode,
    pub duration_secs: u32,
    pub ram_cap_mb: u32,
    pub disk_segment_secs: u32,
    pub low_disk_threshold_gb: u32,
    pub post_exit_grace_secs: u32,
    /// Optional custom directory for temporary rolling replay-buffer segments (`None` = app data `ring_buffer`).
    #[serde(default)]
    pub cache_dir: Option<PathBuf>,
    /// Maximum disk space (MB) the rolling replay cache may use (`0` = bounded only by `duration_secs`).
    #[serde(default = "default_max_disk_cache_mb")]
    pub max_disk_cache_mb: u32,
}

impl Default for BufferConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            mode: BufferMode::CrashSafeDisk,
            duration_secs: 120,
            ram_cap_mb: 2048,
            disk_segment_secs: 2,
            low_disk_threshold_gb: 5,
            post_exit_grace_secs: 150,
            cache_dir: None,
            max_disk_cache_mb: default_max_disk_cache_mb(),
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
                "Vesktop".into(),
                "TeamSpeak".into(),
                "ts3client".into(),
                "ts5client".into(),
                "Mumble".into(),
                "Slack".into(),
                "Zoom".into(),
                "ms-teams".into(),
                "Guilded".into(),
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
    pub commands: Vec<crate::commands::Command>,
    pub undo_seconds: u32,
}

impl Default for HotkeyConfig {
    fn default() -> Self {
        match PlatformKind::current() {
            PlatformKind::MacOs => Self {
                commands: Vec::new(),
                undo_seconds: 15,
                save_replay: "Cmd+Shift+F10".into(),
                toggle_recording: "Cmd+Shift+F9".into(),
                drop_bookmark: "Cmd+Shift+F8".into(),
                toggle_privacy_mode: "Cmd+Shift+M".into(),
            },
            _ => Self {
                commands: Vec::new(),
                undo_seconds: 15,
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
    #[serde(default = "default_borderless_toast_secs")]
    pub borderless_toast_secs: u32,
    pub prevent_sleep_while_active: bool,
    /// Hide the desktop window to the system tray when closed so the tray icon stays visible.
    #[serde(default = "default_true")]
    pub close_to_tray: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            autostart: true,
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
            borderless_toast_secs: default_borderless_toast_secs(),
            prevent_sleep_while_active: true,
            close_to_tray: true,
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
    /// Extra seconds to keep recording *after* the wake phrase finishes before cutting off the
    /// saved replay (0 = cut off right after the phrase is fully articulated; 1..=30 = keep
    /// reactions after saying the phrase).
    #[serde(default)]
    pub wake_word_post_secs: u32,
}

impl Default for AiConfig {
    fn default() -> Self {
        Self {
            whisper_model: "small.en".into(),
            wake_word_enabled: false,
            wake_word_phrase: "Clip that".into(),
            wake_word_post_secs: 0,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub schema_version: u32,
    pub output_dir: PathBuf,
    pub naming_template: String,
    /// By default sessions follow the existing per-app folder and file name.
    pub separate_recordings: bool,
    pub recording_name: String,
    pub nvidia_folder_structure: bool,
    pub trash_retention_days: u32,
    pub recording: RecordingConfig,
    pub buffer: BufferConfig,
    pub facecam: crate::facecam::FacecamConfig,
    pub audio: AudioConfig,
    pub hotkeys: HotkeyConfig,
    pub daemon: DaemonConfig,
    pub export: ExportConfig,
    pub ai: AiConfig,
    /// The screen the window showed when it was last closed (not Settings), to open on it again.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_page: Option<String>,
    /// Settings › Theme (a theme id such as `nord`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub theme: Option<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            schema_version: CONFIG_SCHEMA_VERSION,
            output_dir: default_videos_dir(),
            naming_template: "{game} {date} - {time}.{ms}.DVR.mp4".into(),
            separate_recordings: false,
            recording_name: String::new(),
            nvidia_folder_structure: true,
            trash_retention_days: 30,
            recording: RecordingConfig::default(),
            buffer: BufferConfig::default(),
            facecam: Default::default(),
            audio: AudioConfig::default(),
            hotkeys: HotkeyConfig::default(),
            daemon: DaemonConfig::default(),
            export: ExportConfig::default(),
            ai: AiConfig::default(),
            last_page: None,
            theme: None,
        }
    }
}

pub fn is_unc_or_network_path(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(p)) = path.components().next() {
            return !matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_));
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

pub fn has_windows_verbatim_or_device_prefix(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::path::{Component, Prefix};
        if let Some(Component::Prefix(p)) = path.components().next() {
            return matches!(
                p.kind(),
                Prefix::Verbatim(_)
                    | Prefix::VerbatimDisk(_)
                    | Prefix::VerbatimUNC(_, _)
                    | Prefix::DeviceNS(_)
            );
        }
        let s = path.to_string_lossy();
        s.starts_with(r"\\?\") || s.starts_with(r"\\.\")
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        false
    }
}

pub fn has_unsafe_windows_component(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        const RESERVED: &[&str] = &[
            "CON",
            "PRN",
            "AUX",
            "NUL",
            "CONIN$",
            "CONOUT$",
            "COM1",
            "COM2",
            "COM3",
            "COM4",
            "COM5",
            "COM6",
            "COM7",
            "COM8",
            "COM9",
            "COM\u{00B9}",
            "COM\u{00B2}",
            "COM\u{00B3}",
            "LPT1",
            "LPT2",
            "LPT3",
            "LPT4",
            "LPT5",
            "LPT6",
            "LPT7",
            "LPT8",
            "LPT9",
            "LPT\u{00B9}",
            "LPT\u{00B2}",
            "LPT\u{00B3}",
        ];
        for comp in path.components() {
            if let std::path::Component::Normal(seg) = comp {
                let s = seg.to_string_lossy();
                // Reject NTFS Alternate Data Streams (`foo.exe:bar.mp4`), trailing dots/spaces,
                // literal `..` inside verbatim paths, and Windows reserved device names.
                if s == ".." || s.contains(':') || s.ends_with('.') || s.ends_with(' ') {
                    return true;
                }
                let upper = s.to_ascii_uppercase();
                let stem = upper.split('.').next().unwrap_or("").trim();
                if RESERVED.contains(&stem) {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        false
    }
}

fn is_bare_filesystem_root(path: &Path) -> bool {
    let has_normal = path
        .components()
        .any(|c| matches!(c, std::path::Component::Normal(_)));
    !has_normal
}

fn parse_and_normalize_hotkey(label: &str, binding: &str) -> Result<String, ConfigError> {
    if binding.chars().any(|c| c.is_control()) {
        return Err(ConfigError::Validation(format!(
            "Hotkey '{label}' must not contain control characters."
        )));
    }
    let trimmed = binding.trim();
    if trimmed.is_empty() || trimmed.len() > 64 {
        return Err(ConfigError::Validation(format!(
            "Hotkey '{label}' must be 1..=64 printable characters."
        )));
    }
    let mut mods: Vec<&'static str> = Vec::new();
    let mut primary_key: Option<String> = None;
    let mut is_fn_key = false;
    for raw in trimmed.split('+') {
        let tok = raw.trim().to_ascii_uppercase();
        if tok.is_empty() {
            return Err(ConfigError::Validation(format!(
                "Hotkey '{label}' ('{trimmed}') contains an empty '+' segment."
            )));
        }
        match tok.as_str() {
            "ALT" | "OPTION" => {
                if !mods.contains(&"ALT") {
                    mods.push("ALT");
                }
            }
            "CTRL" | "CONTROL" => {
                if !mods.contains(&"CTRL") {
                    mods.push("CTRL");
                }
            }
            "SHIFT" => {
                if !mods.contains(&"SHIFT") {
                    mods.push("SHIFT");
                }
            }
            "WIN" | "SUPER" | "META" | "CMD" | "COMMAND" => {
                if !mods.contains(&"META") {
                    mods.push("META");
                }
            }
            key_tok => {
                if primary_key.is_some() {
                    return Err(ConfigError::Validation(format!(
                        "Hotkey '{label}' ('{trimmed}') must contain only one primary key."
                    )));
                }
                let (norm_key, fn_key) = match key_tok {
                    "F1" | "F2" | "F3" | "F4" | "F5" | "F6" | "F7" | "F8" | "F9" | "F10"
                    | "F11" | "F12" | "F13" | "F14" | "F15" | "F16" | "F17" | "F18" | "F19"
                    | "F20" | "F21" | "F22" | "F23" | "F24" | "VOLUMEMUTE" | "VOLUMEDOWN"
                    | "VOLUMEUP" | "MEDIANEXTTRACK" | "MEDIAPREVTRACK" | "MEDIASTOP"
                    | "MEDIAPLAYPAUSE" => (key_tok.to_string(), true),
                    "PRINTSCREEN" | "SNAPSHOT" => ("PRINTSCREEN".to_string(), true),
                    "INSERT" | "DELETE" | "HOME" | "END" | "PAGEUP" | "PAGEDOWN" | "SPACE"
                    | "TAB" | "BACKSPACE" | "ARROWLEFT" | "ARROWUP" | "ARROWRIGHT"
                    | "ARROWDOWN" | "NUMPAD0" | "NUMPAD1" | "NUMPAD2" | "NUMPAD3" | "NUMPAD4"
                    | "NUMPAD5" | "NUMPAD6" | "NUMPAD7" | "NUMPAD8" | "NUMPAD9"
                    | "NUMPADMULTIPLY" | "NUMPADADD" | "NUMPADSUBTRACT" | "NUMPADDECIMAL"
                    | "NUMPADDIVIDE" => (key_tok.to_string(), false),
                    "EQUAL" | "=" => ("EQUAL".to_string(), false),
                    "MINUS" | "-" => ("MINUS".to_string(), false),
                    "BRACKETLEFT" | "[" => ("BRACKETLEFT".to_string(), false),
                    "BRACKETRIGHT" | "]" => ("BRACKETRIGHT".to_string(), false),
                    "BACKSLASH" | "\\" => ("BACKSLASH".to_string(), false),
                    "SEMICOLON" | ";" => ("SEMICOLON".to_string(), false),
                    "QUOTE" | "'" => ("QUOTE".to_string(), false),
                    "COMMA" | "," => ("COMMA".to_string(), false),
                    "PERIOD" | "." => ("PERIOD".to_string(), false),
                    "SLASH" | "/" => ("SLASH".to_string(), false),
                    "BACKQUOTE" | "GRAVE" | "`" => ("BACKQUOTE".to_string(), false),
                    s if s.len() == 1 && s.as_bytes()[0].is_ascii_alphanumeric() => {
                        (s.to_string(), false)
                    }
                    _ => {
                        return Err(ConfigError::Validation(format!(
                            "Hotkey '{label}' ('{trimmed}') uses unsupported key '{key_tok}'."
                        )));
                    }
                };
                primary_key = Some(norm_key);
                is_fn_key = fn_key;
            }
        }
    }
    let Some(key) = primary_key else {
        return Err(ConfigError::Validation(format!(
            "Hotkey '{label}' ('{trimmed}') must include a primary key (not modifiers alone)."
        )));
    };
    if mods.is_empty() && !is_fn_key {
        return Err(ConfigError::Validation(format!(
            "Hotkey '{label}' ('{trimmed}') requires at least one modifier (Alt/Ctrl/Shift/Meta) for non-function keys."
        )));
    }
    mods.sort_unstable();
    let mut out = Vec::with_capacity(mods.len() + 1);
    out.extend(mods.into_iter().map(String::from));
    out.push(key);
    Ok(out.join("+"))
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
            || has_windows_verbatim_or_device_prefix(&self.output_dir)
            || is_unc_or_network_path(&self.output_dir)
            || has_unsafe_windows_component(&self.output_dir)
            || is_bare_filesystem_root(&self.output_dir)
        {
            return Err(ConfigError::Validation(
                "Output directory must be an absolute local non-root path without '..' or network UNC prefixes."
                    .into(),
            ));
        }
        if !self.facecam.valid() {
            return Err(ConfigError::Validation(
                "Choose a valid camera before enabling facecam.".into(),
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
        match &self.recording.capture_target {
            CaptureTarget::Window { title, .. } => {
                if title.len() > 256 || title.chars().any(|c| c.is_control()) {
                    return Err(ConfigError::Validation(
                        "Capture window title must be <= 256 printable characters.".into(),
                    ));
                }
            }
            CaptureTarget::Monitor { id, name } => {
                if id.len() > 256
                    || name.len() > 256
                    || id.chars().any(|c| c.is_control())
                    || name.chars().any(|c| c.is_control())
                {
                    return Err(ConfigError::Validation(
                        "Capture monitor identifier and name must be <= 256 printable characters."
                            .into(),
                    ));
                }
            }
            CaptureTarget::ActiveGameOrDisplay => {}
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
        if self.buffer.max_disk_cache_mb != 0
            && (self.buffer.max_disk_cache_mb < 256 || self.buffer.max_disk_cache_mb > 131_072)
        {
            return Err(ConfigError::Validation(
                "Buffer cache size limit must be 0 (unlimited) or between 256 MB and 131072 MB."
                    .into(),
            ));
        }
        if let Some(ref cache_dir) = self.buffer.cache_dir {
            let cache_str = cache_dir.to_string_lossy();
            if cache_str.trim().is_empty()
                || cache_str.chars().any(|c| c.is_control())
                || !cache_dir.is_absolute()
                || cache_dir
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir))
                || has_windows_verbatim_or_device_prefix(cache_dir)
                || is_unc_or_network_path(cache_dir)
                || has_unsafe_windows_component(cache_dir)
                || is_bare_filesystem_root(cache_dir)
            {
                return Err(ConfigError::Validation(
                    "Buffer cache directory must be an absolute local non-root path without '..' or network UNC prefixes."
                        .into(),
                ));
            }
        }
        if self.recording.codec_preference.len() > 8 {
            return Err(ConfigError::Validation(
                "Codec preference list must contain at most 8 entries.".into(),
            ));
        }
        for (list_name, list) in [
            ("voice_apps", &self.audio.voice_apps),
            ("music_apps", &self.audio.music_apps),
            (
                "sensitive_window_blacklist",
                &self.daemon.sensitive_window_blacklist,
            ),
        ] {
            if list.len() > 64 {
                return Err(ConfigError::Validation(format!(
                    "{list_name} must contain at most 64 entries."
                )));
            }
            for entry in list {
                let t = entry.trim();
                if t.is_empty() || t.len() > 128 || entry.chars().any(|c| c.is_control()) {
                    return Err(ConfigError::Validation(format!(
                        "{list_name} entries must be 1..=128 printable characters."
                    )));
                }
            }
        }
        if self.audio.bitrate_kbps < 64 || self.audio.bitrate_kbps > 512 {
            return Err(ConfigError::Validation(
                "Audio bitrate must be between 64 and 512 kbps.".into(),
            ));
        }
        if let Some(ref mic_id) = self.audio.mic_device_id {
            if mic_id.len() > 256 || mic_id.chars().any(|c| c.is_control()) {
                return Err(ConfigError::Validation(
                    "Microphone device ID must be <= 256 printable characters.".into(),
                ));
            }
        }
        if self.daemon.startup_delay_secs > 120 {
            return Err(ConfigError::Validation(
                "Daemon startup delay must be at most 120 seconds.".into(),
            ));
        }
        if self.daemon.idle_afk_pause_mins > 1440 {
            return Err(ConfigError::Validation(
                "Idle AFK pause duration must be at most 1440 minutes.".into(),
            ));
        }
        if !(2..=30).contains(&self.daemon.borderless_toast_secs) {
            return Err(ConfigError::Validation(
                "Corner popup duration must be between 2 and 30 seconds.".into(),
            ));
        }
        if self.export.discord_default_target_mb == 0 || self.export.discord_default_target_mb > 500
        {
            return Err(ConfigError::Validation(
                "Discord target size must be between 1 MB and 500 MB.".into(),
            ));
        }
        if self.ai.whisper_model.is_empty()
            || self.ai.whisper_model.len() > 64
            || self.ai.whisper_model.contains("..")
            || self.ai.whisper_model.contains('/')
            || self.ai.whisper_model.contains('\\')
            || self.ai.whisper_model.chars().any(|c| c.is_control())
        {
            return Err(ConfigError::Validation(
                "Whisper model identifier must be 1..=64 safe characters.".into(),
            ));
        }
        if self.ai.wake_word_phrase.len() > 128
            || self.ai.wake_word_phrase.chars().any(|c| c.is_control())
        {
            return Err(ConfigError::Validation(
                "Wake-word phrase must be <= 128 printable characters.".into(),
            ));
        }
        if self.ai.wake_word_post_secs > 30 {
            return Err(ConfigError::Validation(
                "Voice post-phrase buffer must be between 0 and 30 seconds.".into(),
            ));
        }
        let recording_name = (!self.recording_name.is_empty()).then_some(&self.recording_name);
        for name in std::iter::once(&self.naming_template).chain(recording_name) {
            if name.chars().any(|c| c.is_control()) {
                return Err(ConfigError::Validation(
                    "Naming template must not contain control characters.".into(),
                ));
            }
            let tpl = name.trim();
            if tpl.is_empty()
                || tpl.len() > 160
                || tpl.contains("..")
                || tpl.contains('/')
                || tpl.contains('\\')
            {
                return Err(ConfigError::Validation(
                "Naming template must be 1..=160 printable chars without path separators or '..'."
                    .into(),
            ));
            }
        }
        let mut seen_hotkeys = std::collections::HashSet::new();
        for (label, raw) in [
            ("save_replay", &self.hotkeys.save_replay),
            ("toggle_recording", &self.hotkeys.toggle_recording),
            ("drop_bookmark", &self.hotkeys.drop_bookmark),
            ("toggle_privacy_mode", &self.hotkeys.toggle_privacy_mode),
        ] {
            let norm = parse_and_normalize_hotkey(label, raw)?;
            if !seen_hotkeys.insert(norm) {
                return Err(ConfigError::Validation(format!(
                    "Duplicate hotkey binding detected for '{label}' ('{}'). Each action must use a unique shortcut.",
                    raw.trim()
                )));
            }
        }
        if self.hotkeys.commands.len() > 64 || !(5..=60).contains(&self.hotkeys.undo_seconds) {
            return Err(ConfigError::Validation(
                "Use up to 64 commands and an undo window of 5–60 seconds.".into(),
            ));
        }
        let mut phrases =
            std::collections::HashSet::from([crate::commands::words(&self.ai.wake_word_phrase)]);
        for command in &self.hotkeys.commands {
            command.validate().map_err(ConfigError::Validation)?;
            if !command.enabled {
                continue;
            }
            if !command.shortcut.is_empty()
                && !seen_hotkeys.insert(parse_and_normalize_hotkey(
                    &command.name,
                    &command.shortcut,
                )?)
            {
                return Err(ConfigError::Validation(format!(
                    "Shortcut already assigned: {}",
                    command.shortcut
                )));
            }
            for phrase in &command.phrases {
                let key = crate::commands::words(&phrase.replace("{offset}", "{duration}"));
                if !phrases.insert(key) {
                    return Err(ConfigError::Validation(format!(
                        "Voice phrase already assigned: {phrase}"
                    )));
                }
            }
        }
        if !self.hotkeys.commands.is_empty()
            && crate::commands::Matcher::new(&self.ai.wake_word_phrase, &self.hotkeys.commands)
                .template_collision()
        {
            return Err(ConfigError::Validation(
                "A fixed phrase also matches a time template. Choose a different phrase.".into(),
            ));
        }
        Ok(())
    }

    pub fn load_or_default(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = fs::read_to_string(path)?;
        let mut cfg: Self = serde_json::from_str(&raw)?;
        cfg.migrate();
        cfg.validate()?;
        Ok(cfg)
    }

    /// Moves settings saved by older versions onto the current defaults where the old value was
    /// only ever the old default (the app had no way to change it).
    fn migrate(&mut self) {
        if self.schema_version == 1 {
            let rec = &mut self.recording;
            if rec.codec_preference == [VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1] {
                rec.codec_preference = vec![VideoCodec::H264, VideoCodec::Hevc, VideoCodec::Av1];
            }
            if rec.gpu_downscale && rec.width == 1920 && rec.height == 1080 {
                rec.gpu_downscale = false;
            }
            if rec.cqp == 22 {
                rec.cqp = 20;
            }
            self.schema_version = 2;
        }
        if self.schema_version == 2 {
            // Converting HDR to normal color shipped on by default and could bog down or freeze
            // a PC with an HDR screen. It is now a choice in Settings, off unless picked again.
            self.recording.hdr_auto_tonemap = false;
            self.schema_version = 3;
        }
        if self.schema_version == 3 {
            // Shorter 2-second ring segments cut worst-case Save Replay rollover wait from 5s to 2s.
            if self.buffer.disk_segment_secs == 5 {
                self.buffer.disk_segment_secs = 2;
            }
            self.schema_version = 4;
        }
        if self.schema_version == 4 {
            // Start at login used to be off by default, so a recorder could be off when a game
            // started. It is now on unless turned off again in Settings.
            self.daemon.autostart = true;
            self.schema_version = 5;
        }
    }

    /// Writes configuration durably and atomically (unique temp file + `sync_all` + atomic replace).
    /// Never removes the existing config file before replacement so power loss cannot wipe settings.
    pub fn save_atomic(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let parent = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        fs::create_dir_all(parent)?;

        let payload = serde_json::to_string_pretty(self)?;
        let tmp_name = format!(".config-{}-{}.tmp", std::process::id(), Uuid::new_v4());
        let tmp_path = parent.join(tmp_name);

        struct TmpGuard(Option<PathBuf>);
        impl Drop for TmpGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let mut guard = TmpGuard(Some(tmp_path.clone()));

        {
            let mut file = File::create(&tmp_path)?;
            file.write_all(payload.as_bytes())?;
            file.sync_all()?;
        }

        replace_file_atomic(&tmp_path, path)?;
        guard.0 = None;
        Ok(())
    }

    /// Exports a portable JSON backup with machine-local fields stripped so backups transfer
    /// cleanly between Windows and macOS machines without leaking local paths or hardware IDs.
    pub fn export_portable_json(&self) -> Result<String, ConfigError> {
        self.validate()?;
        let mut portable = self.clone();
        portable.output_dir = PathBuf::new();
        portable.buffer.cache_dir = None;
        portable.recording.capture_target = CaptureTarget::ActiveGameOrDisplay;
        portable.audio.mic_device_id = None;
        portable.facecam = Default::default();
        portable.daemon.autostart = DaemonConfig::default().autostart;
        portable.last_page = None;
        Ok(serde_json::to_string_pretty(&portable)?)
    }

    /// Imports a portable JSON backup, resetting machine-local fields (`output_dir`, `cache_dir`,
    /// `autostart`, `capture_target`, `mic_device_id`) BEFORE validation so Windows <-> macOS transfers succeed.
    pub fn import_portable_json(raw: &str) -> Result<Self, ConfigError> {
        let mut cfg: Self = serde_json::from_str(raw)?;
        cfg.migrate();
        cfg.output_dir = default_videos_dir();
        cfg.buffer.cache_dir = None;
        cfg.recording.capture_target = CaptureTarget::ActiveGameOrDisplay;
        cfg.audio.mic_device_id = None;
        cfg.facecam = Default::default();
        cfg.daemon.autostart = DaemonConfig::default().autostart;
        cfg.last_page = None;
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

/// Files that can't be rebuilt: the clip library, fonts and caption models.
pub fn default_data_dir() -> PathBuf {
    crate::layout::active().data_dir.clone()
}

/// Files rebuilt on demand: the replay buffer, previews, chimes and temporary files.
pub fn default_cache_dir() -> PathBuf {
    crate::layout::active().cache_dir.clone()
}

/// The app's own folder (settings, data, cache and logs), shown by "Open data folder".
pub fn default_home_dir() -> PathBuf {
    crate::layout::active().home.clone()
}

pub fn default_logs_dir() -> PathBuf {
    crate::layout::active().logs_dir.clone()
}

pub fn default_config_path() -> PathBuf {
    crate::layout::active().settings_file.clone()
}

pub fn default_db_path() -> PathBuf {
    crate::layout::active().db_path()
}

pub fn default_videos_dir() -> PathBuf {
    if let Some(user_dirs) = UserDirs::new() {
        if let Some(videos) = user_dirs.video_dir() {
            return videos.join("TruongClips");
        }
        return user_dirs.home_dir().join("Videos").join("TruongClips");
    }
    std::env::temp_dir().join("TruongClips")
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn old_default_video_settings_move_to_new_defaults() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let mut old = AppConfig {
            schema_version: 1,
            ..AppConfig::default()
        };
        old.recording.codec_preference = vec![VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1];
        old.recording.gpu_downscale = true;
        old.recording.cqp = 22;
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert_eq!(loaded.schema_version, CONFIG_SCHEMA_VERSION);
        assert_eq!(loaded.recording, AppConfig::default().recording);

        // A choice the user made stays as it was.
        old.recording.cqp = 18;
        old.recording.width = 2560;
        old.recording.height = 1440;
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert_eq!(loaded.recording.cqp, 18);
        assert!(loaded.recording.gpu_downscale);
    }

    #[test]
    fn hdr_conversion_turns_off_once_then_stays_as_picked() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let mut old = AppConfig {
            schema_version: 2,
            ..AppConfig::default()
        };
        old.recording.hdr_auto_tonemap = true;
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert!(!loaded.recording.hdr_auto_tonemap);
        assert_eq!(loaded.schema_version, CONFIG_SCHEMA_VERSION);

        old.schema_version = CONFIG_SCHEMA_VERSION;
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert!(loaded.recording.hdr_auto_tonemap);
    }

    #[test]
    fn upgrade_from_v1_preserves_the_entire_profile_without_enabling_new_triggers() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.json");
        let mut cfg = AppConfig::default();
        cfg.ai.wake_word_enabled = true;
        cfg.ai.wake_word_phrase = "Save that play".into();
        cfg.ai.wake_word_post_secs = 8;
        cfg.hotkeys.save_replay = "Alt+F12".into();
        cfg.recording.hdr_auto_tonemap = true;
        cfg.recording.width = 2560;
        cfg.recording.height = 1440;
        cfg.recording.fps = 60;
        cfg.recording.cqp = 17;
        cfg.buffer.duration_secs = 90;
        cfg.trash_retention_days = 14;
        cfg.theme = Some("nord".into());
        cfg.last_page = Some("library".into());
        // v1.0.283 already used schema 5. Recreate its serialized shape.
        let mut old = serde_json::to_value(&cfg).unwrap();
        for field in ["separate_recordings", "recording_name"] {
            old.as_object_mut().unwrap().remove(field).unwrap();
        }
        for field in ["commands", "undo_seconds"] {
            old["hotkeys"]
                .as_object_mut()
                .unwrap()
                .remove(field)
                .unwrap();
        }
        fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
        let upgraded = AppConfig::load_or_default(&path).unwrap();
        assert_eq!(upgraded, cfg);
        assert!(upgraded.hotkeys.commands.is_empty());
        assert_eq!(upgraded.hotkeys.undo_seconds, 15);
        upgraded.save_atomic(&path).unwrap();
        assert_eq!(AppConfig::load_or_default(&path).unwrap(), cfg);
    }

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

    #[test]
    fn config_accepts_symbol_and_navigation_hotkeys_like_alt_equal() {
        let mut cfg = AppConfig::default();
        cfg.hotkeys.save_replay = "Alt+Equal".into();
        cfg.hotkeys.toggle_recording = "Alt+-".into();
        cfg.hotkeys.drop_bookmark = "Ctrl+BracketLeft".into();
        cfg.hotkeys.toggle_privacy_mode = "Alt+ArrowUp".into();
        cfg.validate()
            .expect("symbol and arrow hotkeys should validate");

        // Alias `=` normalizes identically to `Equal`, so duplicates are caught.
        cfg.hotkeys.toggle_recording = "Alt+=".into();
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));

        // Unmodified symbol keys are still rejected.
        cfg.hotkeys.toggle_recording = "Equal".into();
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
    }

    #[test]
    fn schema_v3_migrates_default_disk_segment_secs_to_2s() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("config.json");
        let mut old = AppConfig {
            schema_version: 3,
            ..AppConfig::default()
        };
        old.buffer.disk_segment_secs = 5;
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert_eq!(loaded.schema_version, CONFIG_SCHEMA_VERSION);
        assert_eq!(loaded.buffer.disk_segment_secs, 2);
        assert!(loaded.buffer.enabled);

        // Custom segment duration stays untouched.
        old.buffer.disk_segment_secs = 4;
        fs::write(&path, serde_json::to_string(&old).unwrap()).unwrap();
        let loaded = AppConfig::load_or_default(&path).expect("load");
        assert_eq!(loaded.buffer.disk_segment_secs, 4);
    }

    #[test]
    fn wake_word_post_secs_validates_range() {
        let mut cfg = AppConfig::default();
        assert_eq!(cfg.ai.wake_word_post_secs, 0);
        cfg.ai.wake_word_post_secs = 10;
        cfg.validate()
            .expect("10s post-phrase delay should validate");
        cfg.ai.wake_word_post_secs = 30;
        cfg.validate()
            .expect("30s post-phrase delay should validate");
        cfg.ai.wake_word_post_secs = 31;
        assert!(matches!(cfg.validate(), Err(ConfigError::Validation(_))));
    }
}
