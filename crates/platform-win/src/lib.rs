//! Windows platform backend:
//! - DXGI GPU adapter & encoder capability probing (NVENC / AMF / QSV + x264 fallback)
//! - Win32 foreground game detection, monitor enumeration, competing-recorder detection
//! - Win32 Volume GUID matching (`\\?\Volume{GUID}\`) and free-space checks
//! - HKCU delayed silent daemon startup registration
//! - WGC/DXGI DRM watchdog recovery policy

use std::path::Path;
use truongclips_capture_traits::{
    AppDetector, AudioDeviceInfo, CaptureError, CompetingRecorder, ForegroundApp, MonitorInfo,
    VolumeInfo,
};
use truongclips_core::{EncoderBackend, GpuCapabilities, VideoCodec};

/// Classifies a Windows GPU adapter description & PCI vendor ID into hardware encoding capabilities.
/// Automatically detects encoder-less GPUs (e.g. GT 1030, RX 6400, RX 6500 XT) and falls back to x264.
pub fn classify_windows_gpu(vendor_id: u32, adapter_name: &str) -> GpuCapabilities {
    let lower = adapter_name.to_ascii_lowercase();

    // Known encoder-less desktop/mobile GPUs that require CPU x264 fallback.
    let no_hw_encoder = lower.contains("gt 1030")
        || lower.contains("mx150")
        || lower.contains("mx250")
        || lower.contains("mx330")
        || lower.contains("mx450")
        || lower.contains("rx 6400")
        || lower.contains("rx 6500")
        || lower.contains("microsoft basic render");

    if no_hw_encoder {
        return GpuCapabilities {
            adapter_name: adapter_name.to_string(),
            available_backends: vec![EncoderBackend::X264],
            supported_codecs: vec![VideoCodec::H264],
            software_fallback_only: true,
        };
    }

    match vendor_id {
        // NVIDIA
        0x10DE => {
            let mut codecs = vec![VideoCodec::Hevc, VideoCodec::H264];
            if lower.contains("rtx 40")
                || lower.contains("rtx 50")
                || lower.contains("l40")
                || lower.contains("ada")
                || lower.contains("blackwell")
            {
                codecs.insert(0, VideoCodec::Av1);
            }
            GpuCapabilities {
                adapter_name: adapter_name.to_string(),
                available_backends: vec![EncoderBackend::Nvenc, EncoderBackend::X264],
                supported_codecs: codecs,
                software_fallback_only: false,
            }
        }
        // AMD
        0x1002 => {
            let mut codecs = vec![VideoCodec::Hevc, VideoCodec::H264];
            if lower.contains("rx 7")
                || lower.contains("rx 8")
                || lower.contains("rx 9")
                || lower.contains("7900")
                || lower.contains("7800")
                || lower.contains("7700")
                || lower.contains("7600")
                || lower.contains("9070")
            {
                codecs.insert(0, VideoCodec::Av1);
            }
            GpuCapabilities {
                adapter_name: adapter_name.to_string(),
                available_backends: vec![EncoderBackend::Amf, EncoderBackend::X264],
                supported_codecs: codecs,
                software_fallback_only: false,
            }
        }
        // Intel
        0x8086 => {
            let mut codecs = vec![VideoCodec::Hevc, VideoCodec::H264];
            if lower.contains("arc") || lower.contains("core ultra") || lower.contains("battlemage")
            {
                codecs.insert(0, VideoCodec::Av1);
            }
            GpuCapabilities {
                adapter_name: adapter_name.to_string(),
                available_backends: vec![EncoderBackend::Qsv, EncoderBackend::X264],
                supported_codecs: codecs,
                software_fallback_only: false,
            }
        }
        _ => GpuCapabilities {
            adapter_name: adapter_name.to_string(),
            available_backends: vec![EncoderBackend::X264],
            supported_codecs: vec![VideoCodec::H264],
            software_fallback_only: true,
        },
    }
}

/// Probes the primary hardware GPU on Windows via DXGI (`IDXGIFactory1::EnumAdapters1`).
pub fn probe_gpu_capabilities() -> GpuCapabilities {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
        if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            let mut best: Option<GpuCapabilities> = None;
            let mut idx = 0u32;
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
                if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                    let nul = desc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..nul]);
                    let caps = classify_windows_gpu(desc.VendorId, &name);
                    if !caps.software_fallback_only {
                        // Prefer discrete NVIDIA/AMD/Arc over integrated fallback
                        if best.is_none()
                            || (best.as_ref().is_some_and(|b| b.software_fallback_only))
                            || matches!(desc.VendorId, 0x10DE | 0x1002)
                        {
                            best = Some(caps);
                        }
                    } else if best.is_none() {
                        best = Some(caps);
                    }
                }
                idx += 1;
            }
            if let Some(found) = best {
                return found;
            }
        }
    }

    GpuCapabilities {
        adapter_name: "CPU Software Fallback".into(),
        available_backends: vec![EncoderBackend::X264],
        supported_codecs: vec![VideoCodec::H264],
        software_fallback_only: true,
    }
}

pub fn probe_stub_capabilities() -> GpuCapabilities {
    probe_gpu_capabilities()
}

/// Windows AppDetector implementation using Win32 APIs (strictly user-mode, 100% anti-cheat safe).
#[derive(Debug, Default)]
pub struct WinAppDetector;

impl WinAppDetector {
    pub fn new() -> Self {
        Self
    }

    /// Terminates a competing recorder process (one-click pause/quit from UI).
    pub fn stop_competing_recorder(pid: u32) -> Result<(), CaptureError> {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Threading::{
                OpenProcess, TerminateProcess, PROCESS_TERMINATE,
            };

            let handle = unsafe { OpenProcess(PROCESS_TERMINATE, false, pid) }
                .map_err(|e| CaptureError::Backend(format!("Unable to open process {pid}: {e}")))?;
            let res = unsafe { TerminateProcess(handle, 0) };
            let _ = unsafe { CloseHandle(handle) };
            res.map_err(|e| {
                CaptureError::Backend(format!("Unable to terminate process {pid}: {e}"))
            })?;
            Ok(())
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = pid;
            Err(CaptureError::Unsupported(
                "Windows competing recorder control is only available on Windows".into(),
            ))
        }
    }

    /// Lists audio endpoints (placeholder metadata until WASAPI stream engine binds active endpoints).
    pub fn list_audio_devices(&self) -> Vec<AudioDeviceInfo> {
        vec![
            AudioDeviceInfo {
                id: "default-mic".into(),
                name: "System Default Microphone (WASAPI)".into(),
                is_default: true,
                is_input: true,
                is_bluetooth_hfp: false,
            },
            AudioDeviceInfo {
                id: "default-loopback".into(),
                name: "Per-App WASAPI Application Loopback".into(),
                is_default: true,
                is_input: false,
                is_bluetooth_hfp: false,
            },
        ]
    }
}

/// Maps known Windows competing recorder process names to user-friendly labels.
pub fn match_competing_recorder_name(exe_name: &str) -> Option<&'static str> {
    match exe_name.to_ascii_lowercase().as_str() {
        "nvidia share.exe" | "nvsphelper64.exe" => Some("NVIDIA ShadowPlay / Overlay"),
        "radeonsoftware.exe" | "amdrsserv.exe" => Some("AMD Adrenalin (ReLive)"),
        "gamebar.exe" | "gamebarftserver.exe" => Some("Xbox Game Bar"),
        "obs64.exe" => Some("OBS Studio"),
        _ => None,
    }
}

impl AppDetector for WinAppDetector {
    fn foreground_app(&self) -> Result<Option<ForegroundApp>, CaptureError> {
        #[cfg(target_os = "windows")]
        {
            use windows::core::PWSTR;
            use windows::Win32::Foundation::{CloseHandle, RECT};
            use windows::Win32::Graphics::Gdi::{
                GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
            };
            use windows::Win32::System::Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                GetForegroundWindow, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
                GetWindowThreadProcessId,
            };

            let hwnd = unsafe { GetForegroundWindow() };
            if hwnd.0.is_null() {
                return Ok(None);
            }

            let mut pid = 0u32;
            unsafe {
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
            }
            if pid == 0 {
                return Ok(None);
            }

            let title_len = unsafe { GetWindowTextLengthW(hwnd) };
            let window_title = if title_len > 0 {
                let mut buf = vec![0u16; (title_len + 1) as usize];
                let copied = unsafe { GetWindowTextW(hwnd, &mut buf) };
                String::from_utf16_lossy(&buf[..copied.max(0) as usize])
            } else {
                String::new()
            };

            let mut exe_name = String::new();
            if let Ok(proc_handle) =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            {
                let mut path_buf = vec![0u16; 1024];
                let mut size = path_buf.len() as u32;
                if unsafe {
                    QueryFullProcessImageNameW(
                        proc_handle,
                        PROCESS_NAME_WIN32,
                        PWSTR(path_buf.as_mut_ptr()),
                        &mut size,
                    )
                }
                .is_ok()
                {
                    let full = String::from_utf16_lossy(&path_buf[..size as usize]);
                    if let Some(file_name) = Path::new(&full).file_name().and_then(|n| n.to_str()) {
                        exe_name = file_name.to_string();
                    }
                }
                let _ = unsafe { CloseHandle(proc_handle) };
            }

            let mut win_rect = RECT::default();
            let mut is_fullscreen = false;
            if unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok() {
                let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTOPRIMARY) };
                let mut mi = MONITORINFO {
                    cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                    ..Default::default()
                };
                if unsafe { GetMonitorInfoW(mon, &mut mi) }.as_bool() {
                    is_fullscreen = win_rect.left <= mi.rcMonitor.left
                        && win_rect.top <= mi.rcMonitor.top
                        && win_rect.right >= mi.rcMonitor.right
                        && win_rect.bottom >= mi.rcMonitor.bottom;
                }
            }

            let is_lock_screen = exe_name.eq_ignore_ascii_case("LockApp.exe")
                || exe_name.eq_ignore_ascii_case("LogonUI.exe");

            let display_name = if !window_title.trim().is_empty() {
                window_title.clone()
            } else if !exe_name.is_empty() {
                exe_name
                    .strip_suffix(".exe")
                    .unwrap_or(&exe_name)
                    .to_string()
            } else {
                "Desktop".to_string()
            };

            Ok(Some(ForegroundApp {
                pid,
                executable_or_bundle_id: exe_name,
                display_name,
                window_title,
                is_fullscreen,
                is_lock_screen,
            }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(None)
        }
    }

    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
        #[cfg(target_os = "windows")]
        {
            use windows::core::BOOL;
            use windows::Win32::Foundation::{LPARAM, RECT};
            use windows::Win32::Graphics::Gdi::{
                EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFOEXW,
            };

            unsafe extern "system" fn enum_proc(
                hmon: HMONITOR,
                _hdc: HDC,
                _rect: *mut RECT,
                lparam: LPARAM,
            ) -> BOOL {
                let monitors = &mut *(lparam.0 as *mut Vec<MonitorInfo>);
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                if GetMonitorInfoW(hmon, &mut info.monitorInfo as *mut _ as *mut _).as_bool() {
                    let r = info.monitorInfo.rcMonitor;
                    let nul = info
                        .szDevice
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(info.szDevice.len());
                    let dev_name = String::from_utf16_lossy(&info.szDevice[..nul]);
                    let is_primary = (info.monitorInfo.dwFlags & 1) != 0;
                    monitors.push(MonitorInfo {
                        id: dev_name.clone(),
                        name: if is_primary {
                            format!("{dev_name} (Primary)")
                        } else {
                            dev_name
                        },
                        width: (r.right - r.left).max(0) as u32,
                        height: (r.bottom - r.top).max(0) as u32,
                        refresh_hz: 60,
                        is_primary,
                    });
                }
                BOOL(1)
            }

            let mut monitors: Vec<MonitorInfo> = Vec::new();
            let ptr = &mut monitors as *mut Vec<MonitorInfo> as isize;
            let _ = unsafe { EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr)) };
            Ok(monitors)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(Vec::new())
        }
    }

    fn detect_competing_recorders(&self) -> Result<Vec<CompetingRecorder>, CaptureError> {
        #[cfg(target_os = "windows")]
        {
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Diagnostics::ToolHelp::{
                CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
                TH32CS_SNAPPROCESS,
            };

            let snap = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.map_err(|e| {
                CaptureError::Backend(format!("CreateToolhelp32Snapshot failed: {e}"))
            })?;

            let mut found = Vec::new();
            let mut entry = PROCESSENTRY32W {
                dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
                ..Default::default()
            };

            if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
                loop {
                    let nul = entry
                        .szExeFile
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(entry.szExeFile.len());
                    let exe = String::from_utf16_lossy(&entry.szExeFile[..nul]);
                    if let Some(label) = match_competing_recorder_name(&exe) {
                        found.push(CompetingRecorder {
                            name: label.to_string(),
                            process_name: exe,
                            pid: entry.th32ProcessID,
                        });
                    }
                    if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                        break;
                    }
                }
            }
            let _ = unsafe { CloseHandle(snap) };
            Ok(found)
        }
        #[cfg(not(target_os = "windows"))]
        {
            Ok(Vec::new())
        }
    }

    fn resolve_volume_for_path(&self, path: &Path) -> Result<Option<VolumeInfo>, CaptureError> {
        #[cfg(target_os = "windows")]
        {
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::{
                GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
            };

            let wide_path: Vec<u16> = path
                .to_string_lossy()
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            let mut mount_buf = vec![0u16; 260];
            if unsafe { GetVolumePathNameW(PCWSTR(wide_path.as_ptr()), &mut mount_buf) }.is_err() {
                return Ok(None);
            }
            let mount_nul = mount_buf
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(mount_buf.len());
            let mount_point = String::from_utf16_lossy(&mount_buf[..mount_nul]);

            let mut guid_buf = vec![0u16; 128];
            let drive_uuid = if unsafe {
                GetVolumeNameForVolumeMountPointW(PCWSTR(mount_buf.as_ptr()), &mut guid_buf)
            }
            .is_ok()
            {
                let nul = guid_buf
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(guid_buf.len());
                String::from_utf16_lossy(&guid_buf[..nul])
            } else {
                mount_point.clone()
            };

            let mut free_avail = 0u64;
            let _ = unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(mount_buf.as_ptr()),
                    Some(&mut free_avail),
                    None,
                    None,
                )
            };

            Ok(Some(VolumeInfo {
                mount_point,
                drive_uuid,
                available_bytes: free_avail,
            }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = path;
            Ok(None)
        }
    }
}

/// Registers or removes the delayed silent `truongclips-daemon` login entry under HKCU\...\Run.
pub fn configure_hkcu_daemon_autostart(
    enabled: bool,
    daemon_exe_path: &Path,
    delay_secs: u32,
) -> Result<(), CaptureError> {
    #[cfg(target_os = "windows")]
    {
        use windows::core::w;
        use windows::Win32::System::Registry::{
            RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY, HKEY_CURRENT_USER,
            KEY_SET_VALUE, REG_SZ,
        };

        let mut hkey = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
                Some(0),
                KEY_SET_VALUE,
                &mut hkey,
            )
        };
        if status.is_err() {
            return Err(CaptureError::Backend(format!(
                "Failed to open HKCU Run key: {status:?}"
            )));
        }

        let res = if enabled {
            let cmd = format!(
                "\"{}\" --delay-secs {}",
                daemon_exe_path.display(),
                delay_secs
            );
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes =
                unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
            unsafe { RegSetValueExW(hkey, w!("TruongClipsDaemon"), Some(0), REG_SZ, Some(bytes)) }
        } else {
            unsafe { RegDeleteValueW(hkey, w!("TruongClipsDaemon")) }
        };
        let _ = unsafe { RegCloseKey(hkey) };
        if res.is_err() && enabled {
            return Err(CaptureError::Backend(format!(
                "Failed to update HKCU Run key: {res:?}"
            )));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (enabled, daemon_exe_path, delay_secs);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_nvidia_amd_intel_and_encoderless_gpus() {
        let rtx = classify_windows_gpu(0x10DE, "NVIDIA GeForce RTX 4080");
        assert!(rtx.supported_codecs.contains(&VideoCodec::Av1));
        assert!(!rtx.software_fallback_only);

        let rx6400 = classify_windows_gpu(0x1002, "AMD Radeon RX 6400");
        assert!(rx6400.software_fallback_only);
        assert_eq!(rx6400.available_backends, vec![EncoderBackend::X264]);

        let gt1030 = classify_windows_gpu(0x10DE, "NVIDIA GeForce GT 1030");
        assert!(gt1030.software_fallback_only);

        let arc = classify_windows_gpu(0x8086, "Intel(R) Arc(TM) A770 Graphics");
        assert!(arc.supported_codecs.contains(&VideoCodec::Av1));
    }

    #[test]
    fn matches_known_competing_recorders() {
        assert!(match_competing_recorder_name("NVIDIA Share.exe").is_some());
        assert!(match_competing_recorder_name("RadeonSoftware.exe").is_some());
        assert!(match_competing_recorder_name("GameBar.exe").is_some());
        assert!(match_competing_recorder_name("notepad.exe").is_none());
    }
}
