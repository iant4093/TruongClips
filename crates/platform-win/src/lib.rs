//! Windows platform backend:
//! - DXGI GPU adapter & encoder capability probing (NVENC / AMF / QSV + x264 fallback)
//! - Real WASAPI audio capture & render device enumeration (with Bluetooth HFP detection)
//! - Win32 foreground game detection, monitor enumeration, competing-recorder detection
//! - Win32 Volume GUID matching (`\\?\Volume{GUID}\`) and free-space checks
//! - Zero-overlay Win32 memory WAV chime playback & HKCU delayed startup registration

#[cfg(target_os = "windows")]
pub mod game_toast;
pub mod wasapi_capture;
use std::path::Path;
use truongclips_capture_traits::{
    AppDetector, AudioDeviceInfo, CaptureError, CompetingRecorder, ForegroundApp, MonitorInfo,
    VolumeInfo,
};
use truongclips_core::{EncoderBackend, GpuCapabilities, VideoCodec};

/// True while Windows is signing out, restarting or shutting down, so a quit then shouldn't stop
/// to ask anything.
pub fn system_is_ending() -> bool {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::UI::WindowsAndMessaging::{GetSystemMetrics, SM_SHUTTINGDOWN};
        unsafe { GetSystemMetrics(SM_SHUTTINGDOWN) != 0 }
    }
    #[cfg(not(target_os = "windows"))]
    {
        false
    }
}

/// Makes Windows close every program this process starts (FFmpeg, the voice checker) when this
/// process ends for any reason, even a crash or a forced stop. Without this, a capture could keep
/// running with nothing left to stop it, and each one holds the GPU and fills the disk.
pub fn close_child_programs_on_exit() -> Result<(), String> {
    #[cfg(target_os = "windows")]
    {
        use windows::core::PCWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation,
            SetInformationJobObject, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
            JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows::Win32::System::Threading::GetCurrentProcess;

        let job = unsafe { CreateJobObjectW(None, PCWSTR::null()) }.map_err(|e| e.to_string())?;
        let mut limits = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let set = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                std::ptr::from_ref(&limits).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        let assigned =
            set.and_then(|()| unsafe { AssignProcessToJobObject(job, GetCurrentProcess()) });
        if let Err(e) = assigned {
            let _ = unsafe { CloseHandle(job) };
            return Err(e.to_string());
        }
        // The handle stays open for the life of this process on purpose: Windows closes it when
        // the process ends, and that is what stops the child programs.
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        Ok(())
    }
}

/// Stops copies of the program at `exe` whose parent program is no longer running (left behind
/// by a crash or a forced stop of an older version). Copies started by a running program, such
/// as an export from the app window, are left alone. Returns how many were stopped.
pub fn stop_orphaned_copies(exe: &Path) -> usize {
    #[cfg(target_os = "windows")]
    {
        use std::collections::HashSet;
        use std::path::PathBuf;
        use windows::core::PWSTR;
        use windows::Win32::Foundation::CloseHandle;
        use windows::Win32::System::Diagnostics::ToolHelp::{
            CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
            TH32CS_SNAPPROCESS,
        };
        use windows::Win32::System::Threading::{
            OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
            PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
        };

        let Some(want_name) = exe.file_name().and_then(|n| n.to_str()) else {
            return 0;
        };
        let want_path = exe.canonicalize().unwrap_or_else(|_| exe.to_path_buf());
        let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return 0;
        };
        let mut all = Vec::new();
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                all.push((entry.th32ProcessID, entry.th32ParentProcessID, name));
                if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                    break;
                }
            }
        }
        let _ = unsafe { CloseHandle(snap) };

        let running: HashSet<u32> = all.iter().map(|(pid, _, _)| *pid).collect();
        let me = std::process::id();
        let mut stopped = 0;
        for (pid, parent, name) in &all {
            if *pid == me || !name.eq_ignore_ascii_case(want_name) || running.contains(parent) {
                continue;
            }
            let Ok(handle) = (unsafe {
                OpenProcess(
                    PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    *pid,
                )
            }) else {
                continue;
            };
            let mut buf = vec![0u16; 1024];
            let mut size = buf.len() as u32;
            let same_program = unsafe {
                QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_WIN32,
                    PWSTR(buf.as_mut_ptr()),
                    &mut size,
                )
            }
            .is_ok()
                && {
                    let found = PathBuf::from(String::from_utf16_lossy(&buf[..size as usize]));
                    found.canonicalize().unwrap_or(found) == want_path
                };
            if same_program && unsafe { TerminateProcess(handle, 1) }.is_ok() {
                stopped += 1;
            }
            let _ = unsafe { CloseHandle(handle) };
        }
        stopped
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exe;
        0
    }
}

/// HDR status and Windows SDR content brightness (white level in nits) for a Windows display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowsDisplayHdrInfo {
    pub is_hdr: bool,
    /// Windows "SDR content brightness" white level in nits (default 240.0 if unavailable).
    /// In Windows scRGB (16-bit float linear), `1.0 = 80 nits`, so SDR white is `sdr_white_nits / 80.0`.
    pub sdr_white_nits: f32,
}

impl Default for WindowsDisplayHdrInfo {
    fn default() -> Self {
        Self {
            is_hdr: false,
            sdr_white_nits: 240.0,
        }
    }
}

/// Detects whether Windows HDR is currently active on `device_name` (e.g. `\\.\DISPLAY1`) via
/// `IDXGIOutput6::GetDesc1()` and reads the exact Windows SDR white level via `QueryDisplayConfig`.
pub fn windows_display_hdr_info(device_name: &str) -> WindowsDisplayHdrInfo {
    #[cfg(target_os = "windows")]
    {
        use windows::core::Interface;
        use windows::Win32::Devices::Display::{
            DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
            DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_HEADER,
            DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
            DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
        };
        use windows::Win32::Graphics::Dxgi::Common::DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1, IDXGIOutput6};

        let mut info = WindowsDisplayHdrInfo::default();

        if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            let mut adapter_idx = 0u32;
            'outer: while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                let mut out_idx = 0u32;
                while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                    if let Ok(desc) = unsafe { output.GetDesc() } {
                        let end = desc
                            .DeviceName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.DeviceName.len());
                        let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
                        if name.eq_ignore_ascii_case(device_name) {
                            if let Ok(out6) = output.cast::<IDXGIOutput6>() {
                                if let Ok(desc1) = unsafe { out6.GetDesc1() } {
                                    info.is_hdr = desc1.ColorSpace
                                        == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                                }
                            }
                            break 'outer;
                        }
                    }
                    out_idx += 1;
                }
                adapter_idx += 1;
            }
        }

        if info.is_hdr {
            let mut path_count = 0u32;
            let mut mode_count = 0u32;
            if unsafe {
                GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
            }
            .is_ok()
                && path_count > 0
            {
                let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
                let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
                if unsafe {
                    QueryDisplayConfig(
                        QDC_ONLY_ACTIVE_PATHS,
                        &mut path_count,
                        paths.as_mut_ptr(),
                        &mut mode_count,
                        modes.as_mut_ptr(),
                        None,
                    )
                }
                .is_ok()
                {
                    for path in &paths[..path_count as usize] {
                        let mut src_name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                            header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                                r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                                size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>()
                                    as u32,
                                adapterId: path.sourceInfo.adapterId,
                                id: path.sourceInfo.id,
                            },
                            ..Default::default()
                        };
                        if unsafe { DisplayConfigGetDeviceInfo(&mut src_name.header) } == 0 {
                            let end = src_name
                                .viewGdiDeviceName
                                .iter()
                                .position(|&c| c == 0)
                                .unwrap_or(src_name.viewGdiDeviceName.len());
                            let gdi_name =
                                String::from_utf16_lossy(&src_name.viewGdiDeviceName[..end]);
                            if gdi_name.eq_ignore_ascii_case(device_name) {
                                let mut sdr = DISPLAYCONFIG_SDR_WHITE_LEVEL {
                                    header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                                        r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                                        size: std::mem::size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>()
                                            as u32,
                                        adapterId: path.targetInfo.adapterId,
                                        id: path.targetInfo.id,
                                    },
                                    SDRWhiteLevel: 0,
                                };
                                if unsafe { DisplayConfigGetDeviceInfo(&mut sdr.header) } == 0
                                    && sdr.SDRWhiteLevel > 0
                                {
                                    // SDRWhiteLevel is encoded in units of 0.08 nits (1000 = 80 nits).
                                    let nits = (sdr.SDRWhiteLevel as f32) * 80.0 / 1000.0;
                                    info.sdr_white_nits = nits.clamp(80.0, 800.0);
                                }
                                break;
                            }
                        }
                    }
                }
            }
        }

        info
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = device_name;
        WindowsDisplayHdrInfo::default()
    }
}

/// Resolves the exact `(adapter_idx, output_idx)` pair in DXGI for a Windows display device name
/// (e.g. `\\.\DISPLAY2`), so FFmpeg `ddagrab` targets the right adapter and per-adapter output index
/// on multi-GPU / Optimus systems or when detached outputs precede attached ones.
pub fn dxgi_adapter_and_output_for_device(device_name: &str) -> Option<(u32, u32)> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
        let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }.ok()?;
        let mut adapter_idx = 0u32;
        while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
            let mut out_idx = 0u32;
            while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                if let Ok(desc) = unsafe { output.GetDesc() } {
                    let end = desc
                        .DeviceName
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.DeviceName.len());
                    let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
                    if name.eq_ignore_ascii_case(device_name) {
                        return Some((adapter_idx, out_idx));
                    }
                }
                out_idx += 1;
            }
            adapter_idx += 1;
        }
        None
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = device_name;
        None
    }
}

/// Returns the Windows DXGI display rotation in clockwise degrees (`0`, `90`, `180`, or `270`) for
/// `device_name` (e.g. `\\.\DISPLAY2`). Vertical/portrait monitors rotated in Windows Display
/// Settings report `90` or `270`; DXGI `ddagrab` captures the unrotated scanout buffer unless
/// rotated back or captured via WGC (`gfxcapture`), which delivers already-rotated portrait frames.
pub fn windows_display_rotation_deg(device_name: &str) -> u32 {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_MODE_ROTATION_ROTATE180, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
        };
        use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
        if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            let mut adapter_idx = 0u32;
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                let mut out_idx = 0u32;
                while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                    if let Ok(desc) = unsafe { output.GetDesc() } {
                        let end = desc
                            .DeviceName
                            .iter()
                            .position(|&c| c == 0)
                            .unwrap_or(desc.DeviceName.len());
                        let name = String::from_utf16_lossy(&desc.DeviceName[..end]);
                        if name.eq_ignore_ascii_case(device_name) {
                            return match desc.Rotation {
                                r if r == DXGI_MODE_ROTATION_ROTATE90 => 90,
                                r if r == DXGI_MODE_ROTATION_ROTATE180 => 180,
                                r if r == DXGI_MODE_ROTATION_ROTATE270 => 270,
                                _ => 0,
                            };
                        }
                    }
                    out_idx += 1;
                }
                adapter_idx += 1;
            }
        }
        0
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = device_name;
        0
    }
}

/// Classifies a Windows GPU adapter description & PCI vendor ID into hardware encoding capabilities.
/// Automatically detects encoder-less GPUs (e.g. GT 1030, RX 6400, RX 6500 XT) and falls back to x264.
pub fn classify_windows_gpu(vendor_id: u32, adapter_name: &str) -> GpuCapabilities {
    let lower = adapter_name.to_ascii_lowercase();

    let no_hw_encoder = lower.contains("gt 1030")
        || lower.contains("mx150")
        || lower.contains("mx250")
        || lower.contains("mx330")
        || lower.contains("mx450")
        || lower.contains("rx 6300")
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
        0x1002 => {
            let mut codecs = vec![VideoCodec::Hevc, VideoCodec::H264];
            // AV1 encoding: RDNA 3 and newer (RX 7000/9000, Radeon PRO W7000, and the
            // 780M/880M/890M and Strix Halo built-in graphics). Old "Radeon HD 7xxx" cards share
            // the model numbers but have no AV1 encoder.
            let rdna3_number = !lower.contains("hd ")
                && ["7900", "7800", "7700", "7600", "9070", "9060"]
                    .iter()
                    .any(|n| lower.contains(n));
            if lower.contains("rx 7")
                || lower.contains("rx 8")
                || lower.contains("rx 9")
                || rdna3_number
                || ["780m", "880m", "890m", "8060s", "8050s", "8040s"]
                    .iter()
                    .any(|n| lower.contains(n))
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
/// Prefers the hardware adapter with the largest dedicated VRAM so discrete NVIDIA/AMD/Arc GPUs
/// always take priority over integrated Ryzen/Intel iGPUs.
pub fn probe_gpu_capabilities() -> GpuCapabilities {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Graphics::Dxgi::{
            CreateDXGIFactory1, IDXGIFactory1, DXGI_ADAPTER_FLAG_SOFTWARE,
        };
        if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
            let mut best: Option<(usize, GpuCapabilities)> = None;
            let mut idx = 0u32;
            while let Ok(adapter) = unsafe { factory.EnumAdapters1(idx) } {
                if let Ok(desc) = unsafe { adapter.GetDesc1() } {
                    if (desc.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0 {
                        idx += 1;
                        continue;
                    }
                    let nul = desc
                        .Description
                        .iter()
                        .position(|&c| c == 0)
                        .unwrap_or(desc.Description.len());
                    let name = String::from_utf16_lossy(&desc.Description[..nul]);
                    let caps = classify_windows_gpu(desc.VendorId, &name);
                    let vram = desc.DedicatedVideoMemory;
                    let should_replace = match &best {
                        None => true,
                        Some((best_vram, best_caps)) => {
                            if best_caps.software_fallback_only && !caps.software_fallback_only {
                                true
                            } else if !best_caps.software_fallback_only
                                && caps.software_fallback_only
                            {
                                false
                            } else {
                                vram > *best_vram
                            }
                        }
                    };
                    if should_replace {
                        best = Some((vram, caps));
                    }
                }
                idx += 1;
            }
            if let Some((_, found)) = best {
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

/// Plays a synthesized PCM WAV chime directly from memory on Windows (zero external files)
/// via a single bounded worker thread (capacity 4) so rapid events cannot spawn unbounded threads.
pub fn play_wav_chime_async(wav_bytes: Vec<u8>) {
    #[cfg(target_os = "windows")]
    {
        use std::sync::mpsc::SyncSender;
        use std::sync::OnceLock;
        static CHIME_TX: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();

        if wav_bytes.len() < 44 || &wav_bytes[..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
            return;
        }
        let riff_len = u32::from_le_bytes([wav_bytes[4], wav_bytes[5], wav_bytes[6], wav_bytes[7]]);
        if (riff_len as usize)
            .checked_add(8)
            .is_none_or(|total| total > wav_bytes.len())
        {
            return;
        }
        let tx = CHIME_TX.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
            std::thread::spawn(move || {
                use windows::core::PCWSTR;
                use windows::Win32::Media::Audio::{
                    PlaySoundW, SND_MEMORY, SND_NODEFAULT, SND_SYNC,
                };
                while let Ok(buf) = rx.recv() {
                    // SND_SYNC keeps `buf` alive on this dedicated worker thread until playback finishes.
                    let _ = unsafe {
                        PlaySoundW(
                            PCWSTR(buf.as_ptr() as *const u16),
                            None,
                            SND_MEMORY | SND_SYNC | SND_NODEFAULT,
                        )
                    };
                }
            });
            tx
        });
        let _ = tx.try_send(wav_bytes);
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = wav_bytes;
    }
}

/// Copies a file path to the Windows file clipboard (`CF_HDROP` via PowerShell `Set-Clipboard -LiteralPath`)
/// passing the path strictly via environment variable (zero string interpolation / command injection).
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), CaptureError> {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;

        let raw = path.to_string_lossy();
        let cleaned = if let Some(rest) = raw.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                rest
            } else {
                &raw
            }
        } else {
            &raw
        };

        let sys_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        let ps_exe = Path::new(&sys_root)
            .join("System32")
            .join("WindowsPowerShell")
            .join("v1.0")
            .join("powershell.exe");

        // Bound the entire clipboard operation, including retries. A stalled
        // clipboard owner must not keep the editor in its Copying state.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(6);
        for attempt in 0..3u64 {
            let mut child = std::process::Command::new(&ps_exe)
                .env("TRUONGCLIPS_CLIP_PATH", cleaned)
                .args([
                    "-NoProfile",
                    "-NonInteractive",
                    "-Command",
                    "Set-Clipboard -LiteralPath $env:TRUONGCLIPS_CLIP_PATH -ErrorAction Stop",
                ])
                .creation_flags(CREATE_NO_WINDOW)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .spawn()
                .map_err(|e| CaptureError::Backend(format!("Clipboard copy failed: {e}")))?;
            loop {
                match child.try_wait() {
                    Ok(Some(status)) if status.success() => return Ok(()),
                    Ok(Some(_)) => break,
                    Ok(None) if std::time::Instant::now() < deadline => {
                        std::thread::sleep(std::time::Duration::from_millis(25));
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(CaptureError::Backend("Clipboard unavailable.".into()));
                    }
                }
            }
            if attempt < 2 {
                std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
            }
        }
        Err(CaptureError::Backend("Clipboard unavailable.".into()))
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        Ok(())
    }
}

/// Enumerates real active Windows WASAPI capture (microphone) and render (output/loopback) devices.
pub fn enumerate_wasapi_devices() -> Vec<AudioDeviceInfo> {
    #[cfg(target_os = "windows")]
    {
        use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
        use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
        use windows::Win32::Media::Audio::{
            eCapture, eConsole, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator,
            DEVICE_STATE_ACTIVE,
        };
        use windows::Win32::System::Com::{
            CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
            STGM_READ,
        };

        struct ComGuard(bool);
        impl Drop for ComGuard {
            fn drop(&mut self) {
                if self.0 {
                    unsafe { CoUninitialize() };
                }
            }
        }

        let com_init = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if com_init.is_err() && com_init != RPC_E_CHANGED_MODE {
            return default_wasapi_fallback();
        }
        let _com_guard = ComGuard(com_init.is_ok());

        let mut results = Vec::new();
        if let Ok(enumerator) = unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        } {
            for (flow, is_input) in [(eCapture, true), (eRender, false)] {
                let default_id = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                    .ok()
                    .and_then(|dev| device_id(&dev));

                if let Ok(collection) =
                    unsafe { enumerator.EnumAudioEndpoints(flow, DEVICE_STATE_ACTIVE) }
                {
                    let count = unsafe { collection.GetCount() }.unwrap_or(0);
                    for i in 0..count {
                        if let Ok(dev) = unsafe { collection.Item(i) } {
                            let id = device_id(&dev).unwrap_or_else(|| format!("wasapi-{i}"));
                            let name = device_friendly_name(&dev, &PKEY_Device_FriendlyName)
                                .unwrap_or_else(|| {
                                    if is_input {
                                        format!("Microphone #{i}")
                                    } else {
                                        format!("Audio Output #{i}")
                                    }
                                });
                            let lower = name.to_ascii_lowercase();
                            let is_bluetooth_hfp = lower.contains("hands-free")
                                || lower.contains("hfp")
                                || lower.contains("ag audio");
                            let is_default = default_id.as_deref() == Some(id.as_str());
                            results.push(AudioDeviceInfo {
                                id,
                                name,
                                is_default,
                                is_input,
                                is_bluetooth_hfp,
                            });
                        }
                    }
                }
            }
        }

        fn device_id(dev: &IMMDevice) -> Option<String> {
            let pwstr = unsafe { dev.GetId() }.ok()?;
            let s = unsafe { pwstr.to_string() }.ok();
            unsafe { windows::Win32::System::Com::CoTaskMemFree(Some(pwstr.0 as *const _)) };
            s
        }

        fn device_friendly_name(
            dev: &IMMDevice,
            key: &windows::Win32::Foundation::PROPERTYKEY,
        ) -> Option<String> {
            let store = unsafe { dev.OpenPropertyStore(STGM_READ) }.ok()?;
            let prop = unsafe { store.GetValue(key) }.ok()?;
            let text = prop.to_string();
            if text.trim().is_empty() {
                None
            } else {
                Some(text)
            }
        }

        if !results.is_empty() {
            return results;
        }
    }

    default_wasapi_fallback()
}

fn default_wasapi_fallback() -> Vec<AudioDeviceInfo> {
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
            name: "System Audio Loopback (WASAPI)".into(),
            is_default: true,
            is_input: false,
            is_bluetooth_hfp: false,
        },
    ]
}

/// Windows AppDetector implementation using Win32 APIs (strictly user-mode, 100% anti-cheat safe).
#[derive(Debug, Default)]
pub struct WinAppDetector;

impl WinAppDetector {
    pub fn new() -> Self {
        Self
    }

    pub fn stop_competing_recorder(pid: u32) -> Result<(), CaptureError> {
        #[cfg(target_os = "windows")]
        {
            use windows::core::PWSTR;
            use windows::Win32::Foundation::CloseHandle;
            use windows::Win32::System::Threading::{
                OpenProcess, QueryFullProcessImageNameW, TerminateProcess, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
            };

            if pid == 0 || pid == std::process::id() {
                return Err(CaptureError::Backend(format!(
                    "Refusing to terminate invalid or current PID {pid}"
                )));
            }

            let handle = unsafe {
                OpenProcess(
                    PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION,
                    false,
                    pid,
                )
            }
            .map_err(|e| CaptureError::Backend(format!("Unable to open process {pid}: {e}")))?;

            let mut path_buf = vec![0u16; 1024];
            let mut size = path_buf.len() as u32;
            let image_ok = unsafe {
                QueryFullProcessImageNameW(
                    handle,
                    PROCESS_NAME_WIN32,
                    PWSTR(path_buf.as_mut_ptr()),
                    &mut size,
                )
            }
            .is_ok();

            if !image_ok {
                let _ = unsafe { CloseHandle(handle) };
                return Err(CaptureError::Backend(format!(
                    "Unable to verify executable identity of PID {pid}; refusing to terminate"
                )));
            }

            let full_path = String::from_utf16_lossy(&path_buf[..size as usize]);
            let exe_name = Path::new(&full_path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("");
            if match_competing_recorder_name(exe_name).is_none() {
                let _ = unsafe { CloseHandle(handle) };
                return Err(CaptureError::Backend(format!(
                    "PID {pid} ('{exe_name}') is not a recognized competing recorder; refusing to terminate"
                )));
            }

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

    pub fn list_audio_devices(&self) -> Vec<AudioDeviceInfo> {
        enumerate_wasapi_devices()
    }
}

/// Plain names in list order ("Screen 1 (Main)", "Screen 2"), matching the Mac app, in place of
/// Windows device paths like `\\.\DISPLAY1`. The device path stays as the id.
#[cfg_attr(not(any(target_os = "windows", test)), allow(dead_code))]
fn name_screens(monitors: &mut [MonitorInfo]) {
    for (idx, m) in monitors.iter_mut().enumerate() {
        m.name = if m.is_primary {
            format!("Screen {} (Main)", idx + 1)
        } else {
            format!("Screen {}", idx + 1)
        };
    }
}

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
            use windows::Win32::Foundation::{CloseHandle, HANDLE, RECT};
            use windows::Win32::Graphics::Gdi::{
                GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTOPRIMARY,
            };
            use windows::Win32::System::StationsAndDesktops::{
                CloseDesktop, OpenInputDesktop, DESKTOP_ACCESS_FLAGS, DESKTOP_CONTROL_FLAGS,
            };
            use windows::Win32::System::Threading::{
                OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
                PROCESS_QUERY_LIMITED_INFORMATION,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                GetClassNameW, GetDesktopWindow, GetForegroundWindow, GetShellWindow,
                GetWindowLongW, GetWindowRect, GetWindowTextLengthW, GetWindowTextW,
                GetWindowThreadProcessId, GWL_STYLE, WS_CAPTION, WS_THICKFRAME,
            };

            struct OwnedHandle(HANDLE);
            impl Drop for OwnedHandle {
                fn drop(&mut self) {
                    let _ = unsafe { CloseHandle(self.0) };
                }
            }

            // Detect lock screen / UAC secure desktop cleanly without needing PPL process access.
            const DESKTOP_READOBJECTS: u32 = 0x0001;
            match unsafe {
                OpenInputDesktop(
                    DESKTOP_CONTROL_FLAGS(0),
                    false,
                    DESKTOP_ACCESS_FLAGS(DESKTOP_READOBJECTS),
                )
            } {
                Ok(hdesk) => {
                    let _ = unsafe { CloseDesktop(hdesk) };
                }
                Err(_) => {
                    return Ok(Some(ForegroundApp {
                        pid: 0,
                        executable_or_bundle_id: "LockApp.exe".into(),
                        display_name: "Windows Lock Screen".into(),
                        window_title: "Windows Lock Screen".into(),
                        is_fullscreen: false,
                        is_lock_screen: true,
                    }));
                }
            }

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

            let mut class_buf = [0u16; 128];
            let class_len = unsafe { GetClassNameW(hwnd, &mut class_buf) };
            let class_name = if class_len > 0 {
                String::from_utf16_lossy(&class_buf[..class_len as usize])
            } else {
                String::new()
            };

            let mut exe_name = String::new();
            if let Ok(proc_handle) =
                unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) }
            {
                let _guard = OwnedHandle(proc_handle);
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
            }

            let is_shell_or_desktop = hwnd == unsafe { GetDesktopWindow() }
                || hwnd == unsafe { GetShellWindow() }
                || matches!(
                    class_name.as_str(),
                    "Progman" | "WorkerW" | "Shell_TrayWnd" | "Shell_SecondaryTrayWnd"
                )
                || matches!(
                    exe_name.to_ascii_lowercase().as_str(),
                    "explorer.exe"
                        | "shellexperiencehost.exe"
                        | "startmenuexperiencehost.exe"
                        | "searchhost.exe"
                );

            let mut win_rect = RECT::default();
            let mut is_fullscreen = false;
            if !is_shell_or_desktop && unsafe { GetWindowRect(hwnd, &mut win_rect) }.is_ok() {
                let style = unsafe { GetWindowLongW(hwnd, GWL_STYLE) } as u32;
                let has_standard_frame =
                    (style & (WS_CAPTION.0 | WS_THICKFRAME.0)) == (WS_CAPTION.0 | WS_THICKFRAME.0);
                if !has_standard_frame {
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
            use windows::core::{BOOL, PCWSTR};
            use windows::Win32::Foundation::{LPARAM, RECT};
            use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
            use windows::Win32::Graphics::Gdi::{
                EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, DEVMODEW,
                ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
            };

            fn monitor_info_from_hmonitor(hmon: HMONITOR) -> Option<MonitorInfo> {
                let mut info = MONITORINFOEXW::default();
                info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
                // Derive pointer from the full MONITORINFOEXW so provenance covers `szDevice`.
                let ok = unsafe {
                    GetMonitorInfoW(hmon, std::ptr::addr_of_mut!(info).cast::<MONITORINFO>())
                }
                .as_bool();
                if !ok {
                    return None;
                }
                let r = info.monitorInfo.rcMonitor;
                let nul = info
                    .szDevice
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(info.szDevice.len());
                let dev_name = String::from_utf16_lossy(&info.szDevice[..nul]);
                let is_primary = (info.monitorInfo.dwFlags & 1) != 0;

                let mut dm = DEVMODEW {
                    dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                    ..Default::default()
                };
                let refresh_hz = if unsafe {
                    EnumDisplaySettingsW(
                        PCWSTR(info.szDevice.as_ptr()),
                        ENUM_CURRENT_SETTINGS,
                        &mut dm,
                    )
                }
                .as_bool()
                    && dm.dmDisplayFrequency > 1
                {
                    dm.dmDisplayFrequency
                } else {
                    60
                };

                Some(MonitorInfo {
                    id: dev_name.clone(),
                    name: dev_name,
                    width: (r.right - r.left).max(0) as u32,
                    height: (r.bottom - r.top).max(0) as u32,
                    offset_x: r.left,
                    offset_y: r.top,
                    refresh_hz,
                    is_primary,
                })
            }

            // Enumerate via DXGI adapter outputs first so slice indices match `ddagrab=output_idx`.
            let mut monitors: Vec<MonitorInfo> = Vec::new();
            if let Ok(factory) = unsafe { CreateDXGIFactory1::<IDXGIFactory1>() } {
                let mut adapter_idx = 0u32;
                while let Ok(adapter) = unsafe { factory.EnumAdapters1(adapter_idx) } {
                    let mut out_idx = 0u32;
                    while let Ok(output) = unsafe { adapter.EnumOutputs(out_idx) } {
                        if let Ok(desc) = unsafe { output.GetDesc() } {
                            if desc.AttachedToDesktop.as_bool() {
                                if let Some(mon) = monitor_info_from_hmonitor(desc.Monitor) {
                                    if !monitors.iter().any(|m| m.id == mon.id) {
                                        monitors.push(mon);
                                    }
                                }
                            }
                        }
                        out_idx += 1;
                    }
                    adapter_idx += 1;
                }
            }
            if !monitors.is_empty() {
                name_screens(&mut monitors);
                return Ok(monitors);
            }

            unsafe extern "system" fn enum_proc(
                hmon: HMONITOR,
                _hdc: HDC,
                _rect: *mut RECT,
                lparam: LPARAM,
            ) -> BOOL {
                if lparam.0 == 0 {
                    return BOOL(0);
                }
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let monitors = unsafe { &mut *(lparam.0 as *mut Vec<MonitorInfo>) };
                    if let Some(mon) = monitor_info_from_hmonitor(hmon) {
                        monitors.push(mon);
                    }
                }));
                BOOL(1)
            }

            let ptr = &mut monitors as *mut Vec<MonitorInfo> as isize;
            let _ = unsafe { EnumDisplayMonitors(None, None, Some(enum_proc), LPARAM(ptr)) };
            name_screens(&mut monitors);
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
            use std::os::windows::ffi::OsStrExt;
            use windows::core::PCWSTR;
            use windows::Win32::Storage::FileSystem::{
                GetDiskFreeSpaceExW, GetVolumeNameForVolumeMountPointW, GetVolumePathNameW,
            };

            let mut existing = path.to_path_buf();
            while !existing.exists() {
                if !existing.pop() {
                    break;
                }
            }
            let target_path = if existing.as_os_str().is_empty() {
                path
            } else {
                existing.as_path()
            };
            let wide_path: Vec<u16> = target_path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let mut mount_buf = vec![0u16; wide_path.len().max(260) + 1];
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
            let available_bytes = if unsafe {
                GetDiskFreeSpaceExW(
                    PCWSTR(mount_buf.as_ptr()),
                    Some(&mut free_avail),
                    None,
                    None,
                )
            }
            .is_ok()
            {
                Some(free_avail)
            } else {
                None
            };

            Ok(Some(VolumeInfo {
                mount_point,
                drive_uuid,
                available_bytes,
            }))
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = path;
            Ok(None)
        }
    }
}

pub fn configure_hkcu_daemon_autostart(
    enabled: bool,
    daemon_exe_path: &Path,
    delay_secs: u32,
) -> Result<(), CaptureError> {
    let cmd = if enabled {
        let exe = run_key_exe_path(daemon_exe_path, |name| {
            name.eq_ignore_ascii_case("truongclips-daemon.exe")
        })?;
        Some(format!("\"{exe}\" --delay-secs {}", delay_secs.min(120)))
    } else {
        None
    };
    set_hkcu_run_value("TruongClipsDaemon", cmd.as_deref())
}

/// Starts the TruongClips window app at sign-in, hidden in the tray (`--autostart`), so the tray
/// icon is there whenever the recorder is.
pub fn configure_hkcu_app_autostart(
    enabled: bool,
    app_exe_path: &Path,
) -> Result<(), CaptureError> {
    let cmd = if enabled {
        let exe = run_key_exe_path(app_exe_path, |name| {
            Path::new(name)
                .file_stem()
                .and_then(|s| s.to_str())
                .is_some_and(|s| s.eq_ignore_ascii_case("truongclips"))
                && name.to_ascii_lowercase().ends_with(".exe")
        })?;
        Some(format!("\"{exe}\" --autostart"))
    } else {
        None
    };
    set_hkcu_run_value("TruongClips", cmd.as_deref())
}

/// Checks a program path for a Run key entry: it must exist, have the expected file name, sit on
/// a local drive and be safe to quote. Returns the plain path (without `\\?\`).
fn run_key_exe_path(exe: &Path, name_ok: impl Fn(&str) -> bool) -> Result<String, CaptureError> {
    let canonical = std::fs::canonicalize(exe).map_err(|e| {
        CaptureError::Backend(format!(
            "Program path is invalid or missing ({}): {e}",
            exe.display()
        ))
    })?;
    let fname = canonical.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if !name_ok(fname) {
        return Err(CaptureError::Backend(format!(
            "Refusing to register unexpected autostart binary: {fname}"
        )));
    }
    let display = canonical.to_string_lossy().into_owned();
    if display.starts_with(r"\\?\UNC\")
        || display.starts_with(r"\\") && !display.starts_with(r"\\?\")
    {
        return Err(CaptureError::Backend(
            "Refusing to register a network/UNC program for autostart".into(),
        ));
    }
    let cleaned = if let Some(rest) = display.strip_prefix(r"\\?\") {
        let b = rest.as_bytes();
        if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
            rest.to_string()
        } else {
            return Err(CaptureError::Backend(
                "Program path must be on a local drive".into(),
            ));
        }
    } else {
        display
    };
    if cleaned.contains('"') || cleaned.ends_with('\\') || cleaned.chars().any(|c| c.is_control()) {
        return Err(CaptureError::Backend(
            "Program path contains unsafe characters for Run key".into(),
        ));
    }
    Ok(cleaned)
}

/// Writes (`Some`) or removes (`None`) a value under `HKCU\...\CurrentVersion\Run`.
fn set_hkcu_run_value(name: &str, cmd: Option<&str>) -> Result<(), CaptureError> {
    #[cfg(target_os = "windows")]
    {
        use windows::core::{w, HSTRING};
        use windows::Win32::Foundation::ERROR_FILE_NOT_FOUND;
        use windows::Win32::System::Registry::{
            RegCloseKey, RegCreateKeyExW, RegDeleteValueW, RegOpenKeyExW, RegSetValueExW, HKEY,
            HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ,
        };

        struct OwnedHkey(HKEY);
        impl Drop for OwnedHkey {
            fn drop(&mut self) {
                let _ = unsafe { RegCloseKey(self.0) };
            }
        }

        let mut hkey = HKEY::default();
        let status = if cmd.is_some() {
            unsafe {
                RegCreateKeyExW(
                    HKEY_CURRENT_USER,
                    w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
                    Some(0),
                    None,
                    REG_OPTION_NON_VOLATILE,
                    KEY_SET_VALUE,
                    None,
                    &mut hkey,
                    None,
                )
            }
        } else {
            unsafe {
                RegOpenKeyExW(
                    HKEY_CURRENT_USER,
                    w!(r"Software\Microsoft\Windows\CurrentVersion\Run"),
                    Some(0),
                    KEY_SET_VALUE,
                    &mut hkey,
                )
            }
        };
        if status.is_err() {
            if cmd.is_none() && status == ERROR_FILE_NOT_FOUND {
                return Ok(());
            }
            return Err(CaptureError::Backend(format!(
                "Failed to open HKCU Run key: {status:?}"
            )));
        }
        let _hkey_guard = OwnedHkey(hkey);

        let value_name = HSTRING::from(name);
        let res = if let Some(cmd) = cmd {
            let wide: Vec<u16> = cmd.encode_utf16().chain(std::iter::once(0)).collect();
            let bytes =
                unsafe { std::slice::from_raw_parts(wide.as_ptr() as *const u8, wide.len() * 2) };
            unsafe { RegSetValueExW(hkey, &value_name, Some(0), REG_SZ, Some(bytes)) }
        } else {
            unsafe { RegDeleteValueW(hkey, &value_name) }
        };
        if res.is_err() && (cmd.is_some() || res != ERROR_FILE_NOT_FOUND) {
            return Err(CaptureError::Backend(format!(
                "Failed to update HKCU Run key: {res:?}"
            )));
        }
        Ok(())
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = (name, cmd);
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

        let rx7800 = classify_windows_gpu(0x1002, "AMD Radeon RX 7800 XT");
        assert_eq!(rx7800.available_backends[0], EncoderBackend::Amf);
        assert!(rx7800.supported_codecs.contains(&VideoCodec::Av1));
        assert!(rx7800.supported_codecs.contains(&VideoCodec::H264));

        let igpu = classify_windows_gpu(0x1002, "AMD Radeon 780M Graphics");
        assert!(igpu.supported_codecs.contains(&VideoCodec::Av1));

        let rx6700 = classify_windows_gpu(0x1002, "AMD Radeon RX 6700 XT");
        assert_eq!(rx6700.available_backends[0], EncoderBackend::Amf);
        assert!(!rx6700.supported_codecs.contains(&VideoCodec::Av1));

        let old = classify_windows_gpu(0x1002, "AMD Radeon HD 7600M Series");
        assert!(!old.supported_codecs.contains(&VideoCodec::Av1));

        assert!(classify_windows_gpu(0x1002, "AMD Radeon RX 6300").software_fallback_only);
    }

    #[test]
    fn screens_get_plain_names_in_list_order() {
        let screen = |id: &str, is_primary: bool| MonitorInfo {
            id: id.into(),
            name: id.into(),
            width: 1920,
            height: 1080,
            offset_x: 0,
            offset_y: 0,
            refresh_hz: 60,
            is_primary,
        };
        let mut list = vec![
            screen(r"\\.\DISPLAY5", false),
            screen(r"\\.\DISPLAY1", true),
        ];
        name_screens(&mut list);
        assert_eq!(list[0].name, "Screen 1");
        assert_eq!(list[1].name, "Screen 2 (Main)");
        assert_eq!(list[1].id, r"\\.\DISPLAY1");
    }

    #[test]
    fn matches_known_competing_recorders() {
        assert!(match_competing_recorder_name("NVIDIA Share.exe").is_some());
        assert!(match_competing_recorder_name("RadeonSoftware.exe").is_some());
        assert!(match_competing_recorder_name("GameBar.exe").is_some());
        assert!(match_competing_recorder_name("notepad.exe").is_none());
    }
}
