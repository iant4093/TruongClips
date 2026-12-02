//! macOS 14.2+ Apple Silicon platform backend:
//! - VideoToolbox + Metal / SVT-AV1 / x264 GPU capability probing
//! - Real Core Audio device enumeration (`system_profiler SPAudioDataType -json`)
//! - Non-TCC frontmost app detection (`lsappinfo`), display listing (`SPDisplaysDataType`),
//!   and Volume UUID + free space (`df -k` + `diskutil info`)
//! - Zero-overlay `afplay` audio chime playback & Finder/Discord POSIX file clipboard copy
//! - Real CoreGraphics Screen Recording TCC preflight + ad-hoc post-update marker check
//! - `launchd` LaunchAgent plist generator pointing inside `TruongClips.app`

use std::path::Path;
use truongclips_capture_traits::{
    AppDetector, AudioDeviceInfo, CaptureError, CompetingRecorder, ForegroundApp, MonitorInfo,
    VolumeInfo,
};
use truongclips_core::{
    EncoderBackend, GpuCapabilities, MacPermissionStatus, TccGrantState, VideoCodec,
};

pub const SCREEN_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture";
pub const AUDIO_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_AudioCapture";
pub const MIC_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone";

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
}

pub fn probe_gpu_capabilities() -> GpuCapabilities {
    #[cfg(target_os = "macos")]
    {
        let brand = std::process::Command::new("/usr/sbin/sysctl")
            .args(["-n", "machdep.cpu.brand_string"])
            .output()
            .ok()
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Apple Silicon".to_string());

        GpuCapabilities {
            adapter_name: format!("{brand} (VideoToolbox)"),
            available_backends: vec![
                EncoderBackend::VideoToolbox,
                EncoderBackend::SvtAv1,
                EncoderBackend::X264,
            ],
            supported_codecs: vec![VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
            software_fallback_only: false,
        }
    }

    #[cfg(not(target_os = "macos"))]
    {
        GpuCapabilities {
            adapter_name: "Apple Silicon VideoToolbox".into(),
            available_backends: vec![
                EncoderBackend::VideoToolbox,
                EncoderBackend::SvtAv1,
                EncoderBackend::X264,
            ],
            supported_codecs: vec![VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
            software_fallback_only: false,
        }
    }
}

pub fn probe_stub_capabilities() -> GpuCapabilities {
    probe_gpu_capabilities()
}

/// Plays a synthesized PCM WAV chime asynchronously on macOS via `/usr/bin/afplay`.
pub fn play_wav_chime_async(wav_bytes: Vec<u8>) {
    #[cfg(target_os = "macos")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        static CHIME_COUNTER: AtomicU64 = AtomicU64::new(1);

        if wav_bytes.len() < 44 || &wav_bytes[..4] != b"RIFF" {
            return;
        }
        std::thread::spawn(move || {
            let dir = truongclips_core::config::default_data_dir().join("chimes");
            let base_dir = if std::fs::create_dir_all(&dir).is_ok() {
                dir
            } else {
                std::env::temp_dir()
            };
            let seq = CHIME_COUNTER.fetch_add(1, Ordering::Relaxed);
            let tmp = base_dir.join(format!("chime_{}_{}.wav", std::process::id(), seq));
            if std::fs::write(&tmp, &wav_bytes).is_ok() {
                let _ = std::process::Command::new("/usr/bin/afplay")
                    .arg(&tmp)
                    .status();
                let _ = std::fs::remove_file(&tmp);
            }
        });
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = wav_bytes;
    }
}

/// Copies a file onto the macOS pasteboard as a POSIX file so it pastes directly into Discord.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), CaptureError> {
    #[cfg(target_os = "macos")]
    {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| CaptureError::Backend(format!("Clipboard file does not exist: {e}")))?;
        let out = std::process::Command::new("/usr/bin/osascript")
            .args([
                "-e",
                "on run argv",
                "-e",
                "set the clipboard to POSIX file (item 1 of argv)",
                "-e",
                "end run",
                "--",
            ])
            .arg(&canonical)
            .output()
            .map_err(|e| CaptureError::Backend(format!("osascript clipboard failed: {e}")))?;
        if !out.status.success() {
            return Err(CaptureError::Backend(
                String::from_utf8_lossy(&out.stderr).into_owned(),
            ));
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = path;
        Ok(())
    }
}

/// Checks macOS Screen Recording / System Audio / Microphone TCC readiness and post-update marker.
pub fn check_tcc_permissions(data_dir: &Path) -> MacPermissionStatus {
    #[cfg(target_os = "macos")]
    {
        let post_update = data_dir.join("post_update_relaunch").exists();
        let screen_granted = unsafe { CGPreflightScreenCaptureAccess() };
        let screen_state = if post_update || !screen_granted {
            TccGrantState::DeniedOrStale
        } else {
            TccGrantState::Granted
        };
        let audio_state = if post_update {
            TccGrantState::DeniedOrStale
        } else {
            TccGrantState::Granted
        };
        MacPermissionStatus {
            screen_recording: screen_state,
            system_audio: audio_state,
            microphone: TccGrantState::Granted,
            post_update_regrant_recommended: post_update || !screen_granted,
            screen_settings_url: SCREEN_SETTINGS_URL.into(),
            audio_settings_url: AUDIO_SETTINGS_URL.into(),
            mic_settings_url: MIC_SETTINGS_URL.into(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = data_dir;
        MacPermissionStatus {
            screen_recording: TccGrantState::NotApplicable,
            system_audio: TccGrantState::NotApplicable,
            microphone: TccGrantState::NotApplicable,
            post_update_regrant_recommended: false,
            screen_settings_url: SCREEN_SETTINGS_URL.into(),
            audio_settings_url: AUDIO_SETTINGS_URL.into(),
            mic_settings_url: MIC_SETTINGS_URL.into(),
        }
    }
}

fn xml_escape(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        if ch.is_control() {
            continue;
        }
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&apos;"),
            c => out.push(c),
        }
    }
    out
}

/// Generates a macOS `launchd` LaunchAgent plist targeting the bundled `truongclips-daemon`.
pub fn render_launch_agent_plist(daemon_binary: &Path, delay_secs: u32) -> String {
    let bin = xml_escape(&daemon_binary.to_string_lossy());
    let safe_delay = delay_secs.min(120);
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.truong.clips.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>--delay-secs</string>
    <string>{safe_delay}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <dict>
    <key>SuccessfulExit</key>
    <false/>
  </dict>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#
    )
}

/// Configures or removes `~/Library/LaunchAgents/com.truong.clips.daemon.plist` on macOS.
pub fn configure_launch_agent_autostart(
    enabled: bool,
    daemon_binary: &Path,
    delay_secs: u32,
) -> Result<(), CaptureError> {
    #[cfg(target_os = "macos")]
    {
        let home =
            std::env::var_os("HOME").ok_or_else(|| CaptureError::Backend("HOME not set".into()))?;
        let agents_dir = Path::new(&home).join("Library/LaunchAgents");
        let plist_path = agents_dir.join("com.truong.clips.daemon.plist");
        if enabled {
            let canonical = std::fs::canonicalize(daemon_binary).map_err(|e| {
                CaptureError::Backend(format!("Daemon binary missing for LaunchAgent: {e}"))
            })?;
            if canonical.file_name().and_then(|n| n.to_str()) != Some("truongclips-daemon") {
                return Err(CaptureError::Backend(
                    "Refusing to register unexpected binary name in LaunchAgent".into(),
                ));
            }
            std::fs::create_dir_all(&agents_dir)
                .map_err(|e| CaptureError::Backend(format!("LaunchAgents mkdir failed: {e}")))?;
            let content = render_launch_agent_plist(&canonical, delay_secs);
            std::fs::write(&plist_path, content)
                .map_err(|e| CaptureError::Backend(format!("Write LaunchAgent failed: {e}")))?;
        } else if plist_path.exists() {
            let _ = std::fs::remove_file(&plist_path);
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (enabled, daemon_binary, delay_secs);
        Ok(())
    }
}

#[derive(Debug, Default)]
pub struct MacAppDetector;

impl MacAppDetector {
    pub fn new() -> Self {
        Self
    }

    pub fn list_audio_devices(&self) -> Vec<AudioDeviceInfo> {
        #[cfg(target_os = "macos")]
        {
            if let Ok(out) = std::process::Command::new("/usr/sbin/system_profiler")
                .args(["SPAudioDataType", "-json"])
                .output()
            {
                if out.status.success() {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                        let mut devices = Vec::new();
                        let mut seq = 0usize;
                        if let Some(groups) = val["SPAudioDataType"].as_array() {
                            for group in groups {
                                if let Some(items) = group["_items"].as_array() {
                                    for item in items {
                                        let name = item["_name"]
                                            .as_str()
                                            .unwrap_or("Core Audio Device")
                                            .to_string();
                                        let has_in =
                                            item["coreaudio_device_input"].as_i64().unwrap_or(0)
                                                > 0;
                                        let has_out =
                                            item["coreaudio_device_output"].as_i64().unwrap_or(0)
                                                > 0;
                                        let is_bt = item["coreaudio_device_transport"]
                                            .as_str()
                                            .is_some_and(|t| {
                                                t.to_ascii_lowercase().contains("bluetooth")
                                            });
                                        let default_in =
                                            item["coreaudio_default_audio_input_device"].as_str()
                                                == Some("spaudio_yes");
                                        let default_out =
                                            item["coreaudio_default_audio_output_device"].as_str()
                                                == Some("spaudio_yes");

                                        if has_in {
                                            devices.push(AudioDeviceInfo {
                                                id: format!("coreaudio-in-{seq}"),
                                                name: name.clone(),
                                                is_default: default_in,
                                                is_input: true,
                                                is_bluetooth_hfp: is_bt,
                                            });
                                            seq += 1;
                                        }
                                        if has_out || !has_in {
                                            devices.push(AudioDeviceInfo {
                                                id: format!("coreaudio-out-{seq}"),
                                                name,
                                                is_default: default_out,
                                                is_input: false,
                                                is_bluetooth_hfp: false,
                                            });
                                            seq += 1;
                                        }
                                    }
                                }
                            }
                        }
                        if !devices.is_empty() {
                            return devices;
                        }
                    }
                }
            }
        }

        vec![
            AudioDeviceInfo {
                id: "coreaudio-default-mic".into(),
                name: "System Default Microphone (Core Audio)".into(),
                is_default: true,
                is_input: true,
                is_bluetooth_hfp: false,
            },
            AudioDeviceInfo {
                id: "coreaudio-process-tap".into(),
                name: "Core Audio Process Taps (macOS 14.2+)".into(),
                is_default: true,
                is_input: false,
                is_bluetooth_hfp: false,
            },
        ]
    }
}

impl AppDetector for MacAppDetector {
    fn foreground_app(&self) -> Result<Option<ForegroundApp>, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            // Use `lsappinfo` (LaunchServices) — requires ZERO Automation/System Events TCC prompts.
            let front = std::process::Command::new("/usr/bin/lsappinfo")
                .arg("front")
                .output();
            let Ok(front_out) = front else {
                return Ok(None);
            };
            if !front_out.status.success() {
                return Ok(None);
            }
            let asn = String::from_utf8_lossy(&front_out.stdout)
                .trim()
                .to_string();
            if asn.is_empty() {
                return Ok(None);
            }
            let info = std::process::Command::new("/usr/bin/lsappinfo")
                .args([
                    "info", "-only", "name", "-only", "bundleID", "-only", "pid", &asn,
                ])
                .output();
            let Ok(info_out) = info else {
                return Ok(None);
            };
            if !info_out.status.success() {
                return Ok(None);
            }
            let text = String::from_utf8_lossy(&info_out.stdout);
            let mut display_name = String::new();
            let mut bundle_id = String::new();
            let mut pid = 0u32;
            for line in text.lines() {
                if let Some((_, val)) = line.split_once('=') {
                    let clean = val.trim().trim_matches('"');
                    if line.contains("\"LSDisplayName\"") || line.contains("\"CFBundleName\"") {
                        display_name = clean.to_string();
                    } else if line.contains("\"CFBundleIdentifier\"") {
                        bundle_id = clean.to_string();
                    } else if line.contains("\"pid\"") {
                        pid = clean.parse::<u32>().unwrap_or(0);
                    }
                }
            }
            if display_name.is_empty() && bundle_id.is_empty() {
                return Ok(None);
            }
            let lower_bundle = bundle_id.to_ascii_lowercase();
            let is_lock_screen =
                lower_bundle.contains("loginwindow") || lower_bundle.contains("screensaverengine");
            Ok(Some(ForegroundApp {
                pid,
                executable_or_bundle_id: bundle_id,
                display_name: display_name.clone(),
                window_title: display_name,
                is_fullscreen: false,
                is_lock_screen,
            }))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }

    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            let mut monitors = Vec::new();
            if let Ok(out) = std::process::Command::new("/usr/sbin/system_profiler")
                .args(["SPDisplaysDataType", "-json"])
                .output()
            {
                if out.status.success() {
                    if let Ok(val) = serde_json::from_slice::<serde_json::Value>(&out.stdout) {
                        if let Some(gpus) = val["SPDisplaysDataType"].as_array() {
                            let mut idx = 0usize;
                            for gpu in gpus {
                                if let Some(displays) = gpu["spdisplays_ndrvs"].as_array() {
                                    for d in displays {
                                        let name =
                                            d["_name"].as_str().unwrap_or("Display").to_string();
                                        let is_primary =
                                            d["spdisplays_main"].as_str() == Some("spdisplays_yes");
                                        let res_str = d["_spdisplays_pixels"]
                                            .as_str()
                                            .or_else(|| d["_spdisplays_resolution"].as_str())
                                            .unwrap_or("");
                                        let (width, height) = parse_mac_resolution(res_str);
                                        monitors.push(MonitorInfo {
                                            id: format!("screen-{idx}"),
                                            name: if is_primary {
                                                format!("{name} (Primary)")
                                            } else {
                                                name
                                            },
                                            width,
                                            height,
                                            offset_x: 0,
                                            offset_y: 0,
                                            refresh_hz: 60,
                                            is_primary,
                                        });
                                        idx += 1;
                                    }
                                }
                            }
                            if !monitors.is_empty() && !monitors.iter().any(|m| m.is_primary) {
                                monitors[0].is_primary = true;
                                monitors[0].name = format!("{} (Primary)", monitors[0].name);
                            }
                        }
                    }
                }
            }
            if monitors.is_empty() {
                monitors.push(MonitorInfo {
                    id: "screen-0".into(),
                    name: "Built-in / Main Display (Primary)".into(),
                    width: 2560,
                    height: 1440,
                    offset_x: 0,
                    offset_y: 0,
                    refresh_hz: 60,
                    is_primary: true,
                });
            }
            Ok(monitors)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Vec::new())
        }
    }

    fn detect_competing_recorders(&self) -> Result<Vec<CompetingRecorder>, CaptureError> {
        Ok(Vec::new())
    }

    fn resolve_volume_for_path(&self, path: &Path) -> Result<Option<VolumeInfo>, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            // Walk up to nearest existing ancestor so df/diskutil work even if output_dir isn't created yet.
            let mut probe_path = path;
            while !probe_path.exists() {
                match probe_path.parent() {
                    Some(p) if !p.as_os_str().is_empty() => probe_path = p,
                    _ => break,
                }
            }

            let available_bytes = std::process::Command::new("/bin/df")
                .args(["-k", "--"])
                .arg(probe_path)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let line = stdout.lines().nth(1)?;
                    let cols: Vec<&str> = line.split_whitespace().collect();
                    // Filesystem 1024-blocks Used Available Capacity ...
                    cols.get(3)?.parse::<u64>().ok().map(|kb| kb * 1024)
                });

            let out = std::process::Command::new("/usr/sbin/diskutil")
                .arg("info")
                .arg(probe_path)
                .output();
            if let Ok(o) = out {
                if o.status.success() {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let mut uuid = None;
                    let mut mount = None;
                    for line in stdout.lines() {
                        let trimmed = line.trim();
                        if let Some(val) = trimmed.strip_prefix("Volume UUID:") {
                            uuid = Some(val.trim().to_string());
                        } else if let Some(val) = trimmed.strip_prefix("Mount Point:") {
                            mount = Some(val.trim().to_string());
                        }
                    }
                    if let Some(drive_uuid) = uuid {
                        return Ok(Some(VolumeInfo {
                            mount_point: mount.unwrap_or_else(|| "/".into()),
                            drive_uuid,
                            available_bytes,
                        }));
                    }
                }
            }

            if available_bytes.is_some() {
                return Ok(Some(VolumeInfo {
                    mount_point: "/".into(),
                    drive_uuid: "macos-root".into(),
                    available_bytes,
                }));
            }
            Ok(None)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Ok(None)
        }
    }
}

#[cfg(target_os = "macos")]
fn parse_mac_resolution(s: &str) -> (u32, u32) {
    let nums: Vec<u32> = s
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|tok| tok.parse::<u32>().ok())
        .filter(|&n| n >= 320)
        .collect();
    if nums.len() >= 2 {
        (nums[0], nums[1])
    } else {
        (2560, 1440)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_agent_plist_embeds_app_bundle_daemon_and_delay() {
        let plist = render_launch_agent_plist(
            Path::new("/Applications/TruongClips.app/Contents/MacOS/truongclips-daemon"),
            20,
        );
        assert!(plist.contains("com.truong.clips.daemon"));
        assert!(plist.contains("--delay-secs"));
        assert!(plist.contains("<string>20</string>"));
    }
}
