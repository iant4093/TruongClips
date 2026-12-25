//! macOS 14.2+ Apple Silicon platform backend:
//! - VideoToolbox + Metal / SVT-AV1 / x264 GPU capability probing
//! - Real Core Audio device enumeration (`system_profiler SPAudioDataType -json`)
//! - Non-TCC frontmost app detection (`lsappinfo`, details cached per app), fullscreen check from
//!   window bounds, display listing (`SPDisplaysDataType`), Volume UUID (`df -k` + `diskutil
//!   info`, cached) and free space (`statfs`)
//! - Zero-overlay `afplay` audio chime playback & Finder/Discord POSIX file clipboard copy
//! - Real CoreGraphics Screen Recording TCC preflight + ad-hoc post-update marker check
//! - `launchd` LaunchAgent plist generator pointing inside `TruongClips.app`

pub mod audio_capture;
#[cfg(target_os = "macos")]
mod window_probe;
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
pub const INPUT_MONITORING_SETTINGS_URL: &str =
    "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent";

#[cfg(target_os = "macos")]
#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
    fn CGPreflightListenEventAccess() -> bool;
    fn CGRequestListenEventAccess() -> bool;
}

#[cfg(target_os = "macos")]
#[link(name = "AVFoundation", kind = "framework")]
extern "C" {}

/// Returns macOS `AVAuthorizationStatus` for audio (`"soun"`):
/// `0` = NotDetermined, `1` = Restricted, `2` = Denied, `3` = Authorized.
#[cfg(target_os = "macos")]
pub(crate) fn microphone_authorization_status() -> isize {
    use std::ffi::{c_char, c_void, CString};
    type Id = *mut c_void;
    type Sel = *const c_void;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    let pool = unsafe { objc_autoreleasePoolPush() };
    let status = (|| {
        let av_cls = unsafe { objc_getClass(c"AVCaptureDevice".as_ptr()) };
        let ns_str_cls = unsafe { objc_getClass(c"NSString".as_ptr()) };
        if av_cls.is_null() || ns_str_cls.is_null() {
            return 3;
        }
        let sel_utf8 = unsafe { sel_registerName(c"stringWithUTF8String:".as_ptr()) };
        let sel_auth = unsafe { sel_registerName(c"authorizationStatusForMediaType:".as_ptr()) };
        let Ok(soun) = CString::new("soun") else {
            return 3;
        };
        let make_str: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        let media_type = unsafe { make_str(ns_str_cls, sel_utf8, soun.as_ptr()) };
        if media_type.is_null() {
            return 3;
        }
        let get_status: unsafe extern "C" fn(Id, Sel, Id) -> isize =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { get_status(av_cls, sel_auth, media_type) }
    })();
    unsafe { objc_autoreleasePoolPop(pool) };
    status
}

#[cfg(target_os = "macos")]
fn probe_macos_mic_permission() -> TccGrantState {
    if microphone_authorization_status() == 3 {
        TccGrantState::Granted
    } else {
        TccGrantState::DeniedOrStale
    }
}

/// Triggers the native macOS microphone permission dialog when status is `NotDetermined` (0) so
/// macOS actually registers TruongClips in System Settings > Privacy & Security > Microphone.
/// Must be called off the main AppKit thread (e.g. inside `spawn_blocking`).
#[cfg(target_os = "macos")]
fn request_macos_mic_permission() -> bool {
    use std::ffi::{c_char, c_void, CString};
    use std::sync::mpsc;
    use std::time::Duration;
    type Id = *mut c_void;
    type Sel = *const c_void;

    let status = microphone_authorization_status();
    if status == 3 {
        return true;
    }
    // Only `NotDetermined` (0) triggers a native prompt; Restricted (1) / Denied (2) are already
    // registered in System Settings and must be toggled there.
    if status != 0 {
        return false;
    }

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    let (tx, rx) = mpsc::channel::<bool>();
    let pool = unsafe { objc_autoreleasePoolPush() };
    let dispatched = (|| {
        let av_cls = unsafe { objc_getClass(c"AVCaptureDevice".as_ptr()) };
        let ns_str_cls = unsafe { objc_getClass(c"NSString".as_ptr()) };
        if av_cls.is_null() || ns_str_cls.is_null() {
            return false;
        }
        let sel_utf8 = unsafe { sel_registerName(c"stringWithUTF8String:".as_ptr()) };
        let sel_req =
            unsafe { sel_registerName(c"requestAccessForMediaType:completionHandler:".as_ptr()) };
        let Ok(soun) = CString::new("soun") else {
            return false;
        };
        let make_str: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        let media_type = unsafe { make_str(ns_str_cls, sel_utf8, soun.as_ptr()) };
        if media_type.is_null() {
            return false;
        }
        let block = block2::RcBlock::new(move |granted: objc2::runtime::Bool| {
            let _ = tx.send(granted.as_bool());
        });
        let block_ptr: *const c_void = (&*block as *const block2::Block<_>).cast();
        let req_access: unsafe extern "C" fn(Id, Sel, Id, *const c_void) =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { req_access(av_cls, sel_req, media_type, block_ptr) };
        // Keep `block` alive until after `requestAccessForMediaType:completionHandler:` copies it.
        drop(block);
        true
    })();
    unsafe { objc_autoreleasePoolPop(pool) };

    if !dispatched {
        return false;
    }
    rx.recv_timeout(Duration::from_secs(120)).unwrap_or(false)
}

/// Returns `true` if macOS Screen Recording permission is currently granted to this process.
pub fn has_screen_recording_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { CGPreflightScreenCaptureAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Returns `true` if macOS Input Monitoring permission is currently granted to this process.
pub fn has_input_monitoring_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        unsafe { CGPreflightListenEventAccess() }
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// Returns `true` if macOS Microphone permission is currently granted to this process.
pub fn has_microphone_permission() -> bool {
    #[cfg(target_os = "macos")]
    {
        microphone_authorization_status() == 3
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

#[cfg(target_os = "macos")]
fn running_bundle_id() -> Option<String> {
    use std::ffi::{c_char, c_void, CStr};
    type Id = *mut c_void;
    type Sel = *const c_void;

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    let pool = unsafe { objc_autoreleasePoolPush() };
    let res = (|| {
        let bundle_cls = unsafe { objc_getClass(c"NSBundle".as_ptr()) };
        if bundle_cls.is_null() {
            return None;
        }
        let send0: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        let main_bundle = unsafe { send0(bundle_cls, sel_registerName(c"mainBundle".as_ptr())) };
        if main_bundle.is_null() {
            return None;
        }
        let bid = unsafe { send0(main_bundle, sel_registerName(c"bundleIdentifier".as_ptr())) };
        if bid.is_null() {
            return None;
        }
        let to_utf8: unsafe extern "C" fn(Id, Sel) -> *const c_char =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        let cstr = unsafe { to_utf8(bid, sel_registerName(c"UTF8String".as_ptr())) };
        if cstr.is_null() {
            return None;
        }
        unsafe { CStr::from_ptr(cstr) }
            .to_str()
            .ok()
            .map(str::to_string)
    })();
    unsafe { objc_autoreleasePoolPop(pool) };
    res
}

/// Clears a stale ad-hoc TCC entry strictly for TruongClips's own bundle ID (`com.truong.clips`)
/// so macOS binds the current binary's CDHash instead of leaving a broken ON toggle from an older
/// update. Never runs outside the signed/ad-hoc `com.truong.clips` app bundle.
#[cfg(target_os = "macos")]
fn reset_tcc_service(service: &str) -> bool {
    const ALLOWED_SERVICES: [&str; 4] =
        ["ScreenCapture", "ListenEvent", "Microphone", "AudioCapture"];
    if !ALLOWED_SERVICES.contains(&service) {
        return false;
    }
    if running_bundle_id().as_deref() != Some("com.truong.clips") {
        return false;
    }
    std::process::Command::new("/usr/bin/tccutil")
        .args(["reset", service, "com.truong.clips"])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Resets all four TruongClips TCC permissions (`ScreenCapture`, `AudioCapture`, `Microphone`,
/// `ListenEvent`) for `com.truong.clips` so stale post-update ad-hoc grants can be re-authorized
/// cleanly from System Settings.
pub fn reset_tcc_permissions() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        for service in ["ScreenCapture", "AudioCapture", "Microphone", "ListenEvent"] {
            let _ = reset_tcc_service(service);
        }
        audio_capture::reset_system_tap_permission_state();
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        Ok(())
    }
}

/// Requests a specific macOS TCC permission (`"screen"`, `"audio"`, `"microphone"`, or
/// `"input_monitoring"`), clearing any stale ad-hoc post-update TCC entry for `com.truong.clips`
/// first when not currently granted, then triggering the native OS consent dialog. Returns
/// `Ok(true)` if the permission is now granted, or `Ok(false)` if the user still needs to toggle
/// it in System Settings (and restart the app for Screen Recording / Input Monitoring).
pub fn request_tcc_permission(kind: &str) -> Result<bool, String> {
    #[cfg(target_os = "macos")]
    {
        match kind {
            "microphone" => {
                let status = microphone_authorization_status();
                if status == 3 {
                    return Ok(true);
                }
                if status != 0 {
                    let _ = reset_tcc_service("Microphone");
                }
                Ok(request_macos_mic_permission())
            }
            "screen" => {
                if unsafe { CGPreflightScreenCaptureAccess() } {
                    return Ok(true);
                }
                let _ = reset_tcc_service("ScreenCapture");
                let _ = unsafe { CGRequestScreenCaptureAccess() };
                Ok(unsafe { CGPreflightScreenCaptureAccess() })
            }
            "audio" => {
                if audio_capture::probe_or_request_system_tap_access() {
                    return Ok(true);
                }
                if reset_tcc_service("AudioCapture") {
                    audio_capture::reset_system_tap_permission_state();
                    return Ok(audio_capture::probe_or_request_system_tap_access());
                }
                Ok(false)
            }
            "input_monitoring" => {
                if unsafe { CGPreflightListenEventAccess() } {
                    return Ok(true);
                }
                let _ = reset_tcc_service("ListenEvent");
                let _ = unsafe { CGRequestListenEventAccess() };
                Ok(unsafe { CGPreflightListenEventAccess() })
            }
            other => Err(format!("Unsupported macOS permission kind: {other}")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = kind;
        Ok(true)
    }
}

/// Stops orphaned copies of a bundled helper binary (`ffmpeg`, `whisper-cli`) whose parent died
/// and reparented to `launchd` (PID 1). Never touches unrelated PATH binaries.
pub fn stop_orphaned_copies(exe: &Path) -> usize {
    #[cfg(target_os = "macos")]
    {
        use std::ffi::c_void;
        use std::path::PathBuf;

        let Ok(want_path) = exe.canonicalize() else {
            return 0;
        };
        let bytes = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return 0;
        }
        let cap = (bytes as usize / std::mem::size_of::<libc::pid_t>()) + 64;
        let mut pids = vec![0 as libc::pid_t; cap];
        let filled = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr() as *mut c_void,
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if filled <= 0 {
            return 0;
        }
        let me = std::process::id() as libc::pid_t;
        let count = (filled as usize).min(pids.len());
        let mut path_buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        let mut stopped = 0usize;
        for &pid in &pids[..count] {
            if pid <= 1 || pid == me {
                continue;
            }
            let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    &mut bsd as *mut libc::proc_bsdinfo as *mut c_void,
                    std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
                )
            };
            if got <= 0 || bsd.pbi_ppid != 1 {
                continue;
            }
            let plen = unsafe {
                libc::proc_pidpath(
                    pid,
                    path_buf.as_mut_ptr() as *mut c_void,
                    path_buf.len() as u32,
                )
            };
            if plen <= 0 {
                continue;
            }
            let raw_path =
                String::from_utf8_lossy(&path_buf[..(plen as usize).min(path_buf.len())]);
            let cand = PathBuf::from(raw_path.as_ref());
            if cand.canonicalize().ok().as_ref() == Some(&want_path)
                && unsafe { libc::kill(pid, libc::SIGTERM) } == 0
            {
                stopped += 1;
            }
        }
        stopped
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = exe;
        0
    }
}

/// Identifies known competing screen recorders on macOS from an executable path.
pub fn match_mac_competing_recorder(exe_path: &str) -> Option<(&'static str, &'static str)> {
    let lower = exe_path.to_ascii_lowercase();
    let base = lower.rsplit('/').next().unwrap_or(&lower);
    if base == "obs" || lower.contains("/obs.app/contents/macos/obs") {
        Some(("OBS Studio", "OBS"))
    } else if base == "screenflow" || lower.contains("/screenflow.app/contents/macos/") {
        Some(("ScreenFlow", "ScreenFlow"))
    } else if base == "cleanshot x" || lower.contains("/cleanshot x.app/contents/macos/") {
        Some(("CleanShot X", "CleanShot X"))
    } else if base == "loom" || lower.contains("/loom.app/contents/macos/loom") {
        Some(("Loom", "Loom"))
    } else if base == "kap" || lower.contains("/kap.app/contents/macos/kap") {
        Some(("Kap", "Kap"))
    } else if base == "screencapture" {
        Some(("macOS Screen Capture", "screencapture"))
    } else {
        None
    }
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

/// Plays a synthesized PCM WAV chime asynchronously on macOS via `/usr/bin/afplay`
/// through a single bounded worker thread (capacity 4) so rapid events cannot spawn unbounded processes.
pub fn play_wav_chime_async(wav_bytes: Vec<u8>) {
    #[cfg(target_os = "macos")]
    {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::sync::mpsc::SyncSender;
        use std::sync::OnceLock;
        static CHIME_COUNTER: AtomicU64 = AtomicU64::new(1);
        static CHIME_TX: OnceLock<SyncSender<Vec<u8>>> = OnceLock::new();

        if wav_bytes.len() < 44 || &wav_bytes[..4] != b"RIFF" || &wav_bytes[8..12] != b"WAVE" {
            return;
        }
        let tx = CHIME_TX.get_or_init(|| {
            let (tx, rx) = std::sync::mpsc::sync_channel::<Vec<u8>>(4);
            std::thread::spawn(move || {
                while let Ok(buf) = rx.recv() {
                    use std::io::Write;
                    use std::os::unix::fs::OpenOptionsExt;

                    let dir = truongclips_core::config::default_cache_dir().join("chimes");
                    if std::fs::create_dir_all(&dir).is_err() {
                        continue;
                    }
                    if std::fs::symlink_metadata(&dir)
                        .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
                    {
                        continue;
                    }
                    let seq = CHIME_COUNTER.fetch_add(1, Ordering::Relaxed);
                    let tmp = dir.join(format!("chime_{}_{}.wav", std::process::id(), seq));
                    let written = std::fs::OpenOptions::new()
                        .write(true)
                        .create_new(true)
                        .mode(0o600)
                        .open(&tmp)
                        .and_then(|mut f| f.write_all(&buf))
                        .is_ok();
                    if written {
                        let _ = std::process::Command::new("/usr/bin/afplay")
                            .arg(&tmp)
                            .stdin(std::process::Stdio::null())
                            .stdout(std::process::Stdio::null())
                            .stderr(std::process::Stdio::null())
                            .status();
                        let _ = std::fs::remove_file(&tmp);
                    }
                }
            });
            tx
        });
        let _ = tx.try_send(wav_bytes);
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = wav_bytes;
    }
}

/// Copies a file onto the macOS pasteboard the way Finder's Copy does, so it pastes into Discord
/// as an attachment. Falls back to AppleScript's file copy if the first way fails.
pub fn copy_file_to_clipboard(path: &Path) -> Result<(), CaptureError> {
    #[cfg(target_os = "macos")]
    {
        let canonical = std::fs::canonicalize(path)
            .map_err(|e| CaptureError::Backend(format!("Clipboard file does not exist: {e}")))?;
        // The path goes in through the environment so no quoting or argument parsing can bend it.
        const WRITE_FILE_URL: &str = "ObjC.import('AppKit'); \
            var p = $.NSProcessInfo.processInfo.environment.objectForKey('TRUONGCLIPS_CLIP_PATH').js; \
            var pb = $.NSPasteboard.generalPasteboard; \
            pb.clearContents; \
            if (!pb.writeObjects($.NSArray.arrayWithObject($.NSURL.fileURLWithPath(p)))) { \
                throw new Error('pasteboard write failed'); \
            }";
        let jxa = std::process::Command::new("/usr/bin/osascript")
            .args(["-l", "JavaScript", "-e", WRITE_FILE_URL])
            .env("TRUONGCLIPS_CLIP_PATH", &canonical)
            .output();
        if matches!(&jxa, Ok(out) if out.status.success()) {
            return Ok(());
        }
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

/// Checks macOS Screen Recording / System Audio / Microphone / Input Monitoring TCC readiness.
pub fn check_tcc_permissions(data_dir: &Path) -> MacPermissionStatus {
    #[cfg(target_os = "macos")]
    {
        let marker_path = data_dir.join("post_update_relaunch");
        let post_update = marker_path.exists();
        let screen_granted = unsafe { CGPreflightScreenCaptureAccess() };
        let input_granted = unsafe { CGPreflightListenEventAccess() };
        let mic_state = probe_macos_mic_permission();
        let screen_state = if screen_granted {
            TccGrantState::Granted
        } else {
            TccGrantState::DeniedOrStale
        };
        let audio_state = match audio_capture::system_tap_permission_state() {
            Some(true) => TccGrantState::Granted,
            Some(false) => TccGrantState::DeniedOrStale,
            None if post_update => TccGrantState::DeniedOrStale,
            None => TccGrantState::Granted,
        };
        let input_state = if input_granted {
            TccGrantState::Granted
        } else {
            TccGrantState::DeniedOrStale
        };
        let any_needed = screen_state != TccGrantState::Granted
            || audio_state != TccGrantState::Granted
            || mic_state != TccGrantState::Granted
            || input_state != TccGrantState::Granted;
        if post_update && !any_needed {
            let _ = std::fs::remove_file(&marker_path);
        }
        MacPermissionStatus {
            screen_recording: screen_state,
            system_audio: audio_state,
            microphone: mic_state,
            input_monitoring: input_state,
            post_update_regrant_recommended: any_needed,
            screen_settings_url: SCREEN_SETTINGS_URL.into(),
            audio_settings_url: AUDIO_SETTINGS_URL.into(),
            mic_settings_url: MIC_SETTINGS_URL.into(),
            input_monitoring_settings_url: INPUT_MONITORING_SETTINGS_URL.into(),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = data_dir;
        MacPermissionStatus {
            screen_recording: TccGrantState::NotApplicable,
            system_audio: TccGrantState::NotApplicable,
            microphone: TccGrantState::NotApplicable,
            input_monitoring: TccGrantState::NotApplicable,
            post_update_regrant_recommended: false,
            screen_settings_url: SCREEN_SETTINGS_URL.into(),
            audio_settings_url: AUDIO_SETTINGS_URL.into(),
            mic_settings_url: MIC_SETTINGS_URL.into(),
            input_monitoring_settings_url: INPUT_MONITORING_SETTINGS_URL.into(),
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
  <key>AssociatedBundleIdentifiers</key>
  <string>com.truong.clips</string>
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
  <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// Configures or removes `~/Library/LaunchAgents/com.truong.clips.daemon.plist` on macOS.
/// When enabling, writes the plist atomically for next login without tearing down an active
/// recording daemon (avoiding `launchd` `KeepAlive` crash-loops against a GUI-spawned daemon).
pub fn configure_launch_agent_autostart(
    enabled: bool,
    daemon_binary: &Path,
    delay_secs: u32,
) -> Result<(), CaptureError> {
    let content = if enabled {
        let bin = agent_binary_path(daemon_binary, |n| n == "truongclips-daemon")?;
        Some(render_launch_agent_plist(&bin, delay_secs))
    } else {
        None
    };
    write_launch_agent("com.truong.clips.daemon", content, true)
}

/// `launchd` plist that opens the TruongClips app at login, hidden in the menu bar.
pub fn render_app_login_plist(app_binary: &Path) -> String {
    let bin = xml_escape(&app_binary.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>com.truong.clips.app</string>
  <key>AssociatedBundleIdentifiers</key>
  <string>com.truong.clips</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>--autostart</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>ProcessType</key>
  <string>Interactive</string>
</dict>
</plist>
"#
    )
}

/// Opens the TruongClips app (menu bar icon) at login with `--autostart`, or stops doing so.
pub fn configure_app_login_item(enabled: bool, app_binary: &Path) -> Result<(), CaptureError> {
    let content = if enabled {
        let bin = agent_binary_path(app_binary, |n| n.eq_ignore_ascii_case("truongclips"))?;
        Some(render_app_login_plist(&bin))
    } else {
        None
    };
    // Never stop the running app: turning this off in Settings must not quit the window.
    write_launch_agent("com.truong.clips.app", content, false)
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn agent_binary_path(
    binary: &Path,
    name_ok: impl Fn(&str) -> bool,
) -> Result<std::path::PathBuf, CaptureError> {
    let canonical = std::fs::canonicalize(binary)
        .map_err(|e| CaptureError::Backend(format!("Program missing for LaunchAgent: {e}")))?;
    if !canonical
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(name_ok)
    {
        return Err(CaptureError::Backend(
            "Refusing to register unexpected binary name in LaunchAgent".into(),
        ));
    }
    let Some(canon_str) = canonical.to_str() else {
        return Err(CaptureError::Backend(
            "Program path is not valid UTF-8 for LaunchAgent plist".into(),
        ));
    };
    if canon_str.chars().any(|c| c.is_control()) {
        return Err(CaptureError::Backend(
            "Program path contains invalid control characters".into(),
        ));
    }
    Ok(canonical)
}

/// Writes `~/Library/LaunchAgents/<label>.plist` atomically (`Some`), or stops and removes it
/// (`None`). Writing never restarts a running copy; it takes effect at the next login. When
/// removing, `stop_running` also stops a copy that launchd started.
fn write_launch_agent(
    label: &str,
    content: Option<String>,
    stop_running: bool,
) -> Result<(), CaptureError> {
    #[cfg(target_os = "macos")]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        use std::process::Stdio;

        extern "C" {
            fn geteuid() -> u32;
        }

        let home =
            std::env::var_os("HOME").ok_or_else(|| CaptureError::Backend("HOME not set".into()))?;
        let home_path = Path::new(&home);
        let uid = unsafe { geteuid() };
        let service_target = format!("gui/{uid}/{label}");

        let library_dir = home_path.join("Library");
        let agents_dir = library_dir.join("LaunchAgents");
        for dir in [&library_dir, &agents_dir] {
            if let Ok(meta) = std::fs::symlink_metadata(dir) {
                if meta.file_type().is_symlink() || !meta.is_dir() {
                    return Err(CaptureError::Backend(format!(
                        "Refusing to traverse symlinked LaunchAgents directory: {}",
                        dir.display()
                    )));
                }
            }
        }
        let plist_path = agents_dir.join(format!("{label}.plist"));
        if let Ok(meta) = std::fs::symlink_metadata(&plist_path) {
            if meta.file_type().is_symlink() {
                return Err(CaptureError::Backend(
                    "Refusing to modify symlinked LaunchAgent plist".into(),
                ));
            }
        }

        if let Some(content) = content {
            if let Ok(existing) = std::fs::read_to_string(&plist_path) {
                if existing == content {
                    return Ok(());
                }
            }

            std::fs::create_dir_all(&agents_dir)
                .map_err(|e| CaptureError::Backend(format!("LaunchAgents mkdir failed: {e}")))?;
            if std::fs::symlink_metadata(&agents_dir)
                .is_ok_and(|m| m.file_type().is_symlink() || !m.is_dir())
            {
                return Err(CaptureError::Backend(
                    "LaunchAgents directory is not a safe directory".into(),
                ));
            }

            use std::sync::atomic::{AtomicU64, Ordering};
            static PLIST_SEQ: AtomicU64 = AtomicU64::new(1);
            let seq = PLIST_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = agents_dir.join(format!(".{label}.{}.{}.tmp", std::process::id(), seq));
            let write_res = std::fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&tmp_path)
                .and_then(|mut f| f.write_all(content.as_bytes()));
            if let Err(e) = write_res {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(CaptureError::Backend(format!(
                    "Write LaunchAgent failed: {e}"
                )));
            }
            if let Err(e) = std::fs::rename(&tmp_path, &plist_path) {
                let _ = std::fs::remove_file(&tmp_path);
                return Err(CaptureError::Backend(format!(
                    "Atomic LaunchAgent rename failed: {e}"
                )));
            }
        } else {
            if std::fs::symlink_metadata(&plist_path).is_err() {
                return Ok(());
            }
            if stop_running {
                let _ = std::process::Command::new("/bin/launchctl")
                    .args(["bootout", &service_target])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status();
            }
            match std::fs::remove_file(&plist_path) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => {
                    return Err(CaptureError::Backend(format!(
                        "Remove LaunchAgent plist failed: {e}"
                    )));
                }
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (label, content, stop_running);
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
                                                id: name.clone(),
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

impl MacAppDetector {
    /// Stops a known competing screen recorder on macOS after verifying its live executable path
    /// still matches our allowlist (preventing arbitrary PID termination).
    pub fn stop_competing_recorder(pid: u32) -> Result<(), CaptureError> {
        #[cfg(target_os = "macos")]
        {
            use std::ffi::c_void;
            if pid <= 1 || pid == std::process::id() || pid > i32::MAX as u32 {
                return Err(CaptureError::Backend(
                    "Refusing to stop invalid PID.".into(),
                ));
            }
            let mut path_buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let plen = unsafe {
                libc::proc_pidpath(
                    pid as libc::pid_t,
                    path_buf.as_mut_ptr() as *mut c_void,
                    path_buf.len() as u32,
                )
            };
            if plen <= 0 {
                return Err(CaptureError::TargetUnavailable(
                    "That recorder is no longer running.".into(),
                ));
            }
            let raw = String::from_utf8_lossy(&path_buf[..(plen as usize).min(path_buf.len())]);
            if match_mac_competing_recorder(raw.as_ref()).is_none() {
                return Err(CaptureError::PermissionDenied(
                    "Process is not a recognized competing recorder.".into(),
                ));
            }
            if unsafe { libc::kill(pid as libc::pid_t, libc::SIGTERM) } != 0 {
                return Err(CaptureError::Backend(
                    "Couldn't stop the other recorder.".into(),
                ));
            }
            Ok(())
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = pid;
            Err(CaptureError::Unsupported(
                "macOS competing recorder control is only available on macOS.".into(),
            ))
        }
    }
}

impl AppDetector for MacAppDetector {
    fn foreground_app(&self) -> Result<Option<ForegroundApp>, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            // Check session screen lock in-process first (handles Ctrl+Cmd+Q even when `lsappinfo`
            // still reports the previous app as frontmost).
            if window_probe::is_session_screen_locked() {
                return Ok(Some(ForegroundApp {
                    pid: 0,
                    executable_or_bundle_id: "com.apple.loginwindow".into(),
                    display_name: "Lock Screen".into(),
                    window_title: "Lock Screen".into(),
                    is_fullscreen: false,
                    is_lock_screen: true,
                }));
            }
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
            // The app's details only change when another app comes to the front, so reuse them
            // and spare a second `lsappinfo` process on every 2-second check.
            static LAST_FRONT: std::sync::Mutex<Option<(String, ForegroundApp)>> =
                std::sync::Mutex::new(None);
            let cached = LAST_FRONT.lock().ok().and_then(|g| {
                g.as_ref()
                    .filter(|(a, _)| *a == asn)
                    .map(|(_, app)| app.clone())
            });
            if let Some(mut app) = cached {
                app.is_fullscreen =
                    !app.is_lock_screen && window_probe::pid_has_fullscreen_window(app.pid);
                return Ok(Some(app));
            }
            // Do NOT chain multiple `-only` flags (lsappinfo only honors one `-only` key).
            let info = std::process::Command::new("/usr/bin/lsappinfo")
                .args(["info", &asn])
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
                let trimmed = line.trim();
                if let Some((key, val)) = trimmed.split_once('=') {
                    let k = key.trim();
                    let clean = val.trim().trim_matches('"');
                    if k.contains("LSDisplayName")
                        || (display_name.is_empty() && k.contains("CFBundleName"))
                    {
                        display_name = clean.to_string();
                    } else if k.contains("CFBundleIdentifier") || k == "bundleID" {
                        bundle_id = clean.to_string();
                    } else if k == "pid" || k == "\"pid\"" {
                        let num_str = clean.split_whitespace().next().unwrap_or("");
                        pid = num_str.parse::<u32>().unwrap_or(0);
                    }
                } else if display_name.is_empty() && trimmed.starts_with('"') {
                    // Header line often begins with `"App Name" ASN:0x...:`
                    if let Some(end_q) = trimmed[1..].find('"') {
                        display_name = trimmed[1..1 + end_q].to_string();
                    }
                }
            }
            if display_name.is_empty() && bundle_id.is_empty() {
                return Ok(None);
            }
            let lower_bundle = bundle_id.to_ascii_lowercase();
            let lower_name = display_name.to_ascii_lowercase();
            let is_lock_screen = lower_bundle.contains("loginwindow")
                || lower_bundle.contains("screensaver.engine")
                || lower_bundle.contains("screensaverengine")
                || lower_name == "loginwindow"
                || lower_name == "screensaverengine";
            let app = ForegroundApp {
                pid,
                executable_or_bundle_id: bundle_id,
                display_name: display_name.clone(),
                window_title: display_name,
                is_fullscreen: !is_lock_screen && window_probe::pid_has_fullscreen_window(pid),
                is_lock_screen,
            };
            if let Ok(mut g) = LAST_FRONT.lock() {
                *g = Some((asn, app.clone()));
            }
            Ok(Some(app))
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(None)
        }
    }

    fn list_monitors(&self) -> Result<Vec<MonitorInfo>, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            let mut monitors: Vec<MonitorInfo> = window_probe::active_displays()
                .into_iter()
                .enumerate()
                .map(|(idx, d)| {
                    let base = if d.is_builtin {
                        "Built-in screen".to_string()
                    } else {
                        format!("Screen {}", idx + 1)
                    };
                    MonitorInfo {
                        id: format!("screen-{idx}"),
                        name: if d.is_main {
                            format!("{base} (Main)")
                        } else {
                            base
                        },
                        width: d.width,
                        height: d.height,
                        offset_x: d.offset_x,
                        offset_y: d.offset_y,
                        refresh_hz: d.refresh_hz,
                        is_primary: d.is_main,
                    }
                })
                .collect();
            if monitors.is_empty() {
                monitors.push(MonitorInfo {
                    id: "screen-0".into(),
                    name: "Screen 1 (Main)".into(),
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
        #[cfg(target_os = "macos")]
        {
            use std::ffi::c_void;
            let bytes = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
            if bytes <= 0 {
                return Ok(Vec::new());
            }
            let cap = (bytes as usize / std::mem::size_of::<libc::pid_t>()) + 64;
            let mut pids = vec![0 as libc::pid_t; cap];
            let filled = unsafe {
                libc::proc_listallpids(
                    pids.as_mut_ptr() as *mut c_void,
                    (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
                )
            };
            if filled <= 0 {
                return Ok(Vec::new());
            }
            let me = std::process::id() as libc::pid_t;
            let count = (filled as usize).min(pids.len());
            let mut path_buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
            let mut found = Vec::new();
            let mut seen_names = std::collections::HashSet::new();
            for &pid in &pids[..count] {
                if pid <= 1 || pid == me {
                    continue;
                }
                let plen = unsafe {
                    libc::proc_pidpath(
                        pid,
                        path_buf.as_mut_ptr() as *mut c_void,
                        path_buf.len() as u32,
                    )
                };
                if plen <= 0 {
                    continue;
                }
                let raw = String::from_utf8_lossy(&path_buf[..(plen as usize).min(path_buf.len())]);
                let Some((friendly, proc_name)) = match_mac_competing_recorder(raw.as_ref()) else {
                    continue;
                };
                if seen_names.insert(friendly) {
                    found.push(CompetingRecorder {
                        name: friendly.to_string(),
                        process_name: proc_name.to_string(),
                        pid: pid as u32,
                    });
                }
            }
            Ok(found)
        }
        #[cfg(not(target_os = "macos"))]
        {
            Ok(Vec::new())
        }
    }

    fn resolve_volume_for_path(&self, path: &Path) -> Result<Option<VolumeInfo>, CaptureError> {
        #[cfg(target_os = "macos")]
        {
            // If the path targets an external volume under `/Volumes/<name>/...` that is currently
            // unmounted, do NOT walk up to `/Volumes` (which sits on root APFS `/` and would
            // falsely report Macintosh HD's UUID and free space).
            let mut comps = path.components();
            if matches!(comps.next(), Some(std::path::Component::RootDir))
                && matches!(
                    comps.next(),
                    Some(std::path::Component::Normal(v)) if v == "Volumes"
                )
            {
                if let Some(std::path::Component::Normal(vol_name)) = comps.next() {
                    let mount_root = Path::new("/Volumes").join(vol_name);
                    if !mount_root.exists() {
                        return Ok(None);
                    }
                }
            }

            // Walk up to nearest existing directory so df/diskutil work even if output_dir isn't
            // created yet, and key the cache by parent directory (not unique file path) so bulk
            // folder imports achieve ~100% cache hit rates instead of spawning 2 processes/file.
            let mut probe_path = if path.is_file() {
                path.parent().unwrap_or(path)
            } else {
                path
            };
            while !probe_path.exists() {
                match probe_path.parent() {
                    Some(p) if !p.as_os_str().is_empty() => probe_path = p,
                    _ => break,
                }
            }

            // Free space comes from `statfs` every time; the volume's identity (two child
            // processes) is looked up again only once a minute per folder.
            type VolumeCache = Vec<(std::path::PathBuf, std::time::Instant, VolumeInfo)>;
            static VOLUMES: std::sync::Mutex<VolumeCache> = std::sync::Mutex::new(Vec::new());
            let free = window_probe::available_bytes(probe_path);
            if let Ok(cache) = VOLUMES.lock() {
                if let Some((_, _, info)) = cache.iter().find(|(p, at, _)| {
                    p.as_path() == probe_path && at.elapsed() < std::time::Duration::from_secs(60)
                }) {
                    if free.is_some() {
                        return Ok(Some(VolumeInfo {
                            available_bytes: free,
                            ..info.clone()
                        }));
                    }
                }
            }
            let remember = |info: VolumeInfo| {
                if let Ok(mut cache) = VOLUMES.lock() {
                    cache.retain(|(p, _, _)| p.as_path() != probe_path);
                    cache.truncate(7);
                    cache.push((
                        probe_path.to_path_buf(),
                        std::time::Instant::now(),
                        info.clone(),
                    ));
                }
                Ok(Some(info))
            };

            // Use POSIX `-kP` for guaranteed single-line output; anchor strictly on the numeric
            // `<digits>%` Capacity column (>= index 3) so filesystems with spaces never shift
            // indices, and slice the raw line after that token to preserve consecutive spaces in
            // mount point names.
            let df_parsed = std::process::Command::new("/bin/df")
                .args(["-kP", "--"])
                .arg(probe_path)
                .output()
                .ok()
                .filter(|o| o.status.success())
                .and_then(|o| {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let line = stdout.lines().nth(1)?;
                    let mut token_spans: Vec<(usize, usize, &str)> = Vec::new();
                    let bytes = line.as_bytes();
                    let mut idx = 0usize;
                    while idx < bytes.len() {
                        while idx < bytes.len() && bytes[idx].is_ascii_whitespace() {
                            idx += 1;
                        }
                        if idx >= bytes.len() {
                            break;
                        }
                        let start = idx;
                        while idx < bytes.len() && !bytes[idx].is_ascii_whitespace() {
                            idx += 1;
                        }
                        token_spans.push((start, idx, &line[start..idx]));
                    }
                    let cap_idx = token_spans
                        .iter()
                        .enumerate()
                        .find_map(|(i, (_, _, tok))| {
                            if i < 3 {
                                return None;
                            }
                            let num = tok.strip_suffix('%')?;
                            if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) {
                                Some(i)
                            } else {
                                None
                            }
                        })?;
                    let avail_kb = token_spans
                        .get(cap_idx.checked_sub(1)?)?
                        .2
                        .parse::<u64>()
                        .ok()?;
                    let avail_bytes = avail_kb.saturating_mul(1024);
                    let (_, cap_end, _) = token_spans[cap_idx];
                    let mount_raw = line[cap_end..].trim_start();
                    let mount_pt = if mount_raw.is_empty() {
                        "/".to_string()
                    } else {
                        mount_raw.to_string()
                    };
                    let dev_or_mount = token_spans
                        .first()
                        .map(|(_, _, s)| *s)
                        .filter(|s| s.starts_with("/dev/"))
                        .map(String::from)
                        .unwrap_or_else(|| mount_pt.clone());
                    Some((avail_bytes, mount_pt, dev_or_mount))
                });

            let Some((avail_bytes, mount_pt, diskutil_target)) = df_parsed else {
                return Ok(None);
            };

            let out = std::process::Command::new("/usr/sbin/diskutil")
                .args(["info", &diskutil_target])
                .output();
            if let Ok(o) = out {
                if o.status.success() {
                    let stdout = String::from_utf8_lossy(&o.stdout);
                    let mut uuid = None;
                    let mut mount = None;
                    for line in stdout.lines() {
                        let trimmed = line.trim();
                        if let Some(val) = trimmed.strip_prefix("Volume UUID:") {
                            let clean = val.trim();
                            if !clean.is_empty() {
                                uuid = Some(clean.to_string());
                            }
                        } else if let Some(val) = trimmed.strip_prefix("Mount Point:") {
                            let clean = val.trim();
                            if !clean.is_empty() {
                                mount = Some(clean.to_string());
                            }
                        }
                    }
                    if let Some(drive_uuid) = uuid {
                        return remember(VolumeInfo {
                            mount_point: mount.unwrap_or(mount_pt),
                            drive_uuid,
                            available_bytes: Some(avail_bytes),
                        });
                    }
                }
            }

            remember(VolumeInfo {
                mount_point: mount_pt,
                drive_uuid: "macos-root".into(),
                available_bytes: Some(avail_bytes),
            })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = path;
            Ok(None)
        }
    }
}

static SYSTEM_ENDING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// True once macOS has said it's logging out, restarting or shutting down, so a quit then
/// shouldn't stop to ask anything.
pub fn system_is_ending() -> bool {
    SYSTEM_ENDING.load(std::sync::atomic::Ordering::Acquire)
}

/// Starts listening for macOS logging out, restarting or shutting down (see
/// [`system_is_ending`]). Call once, on the main thread.
pub fn watch_for_system_ending() {
    #[cfg(target_os = "macos")]
    watch_workspace_notice(c"NSWorkspaceWillPowerOffNotification", || {
        SYSTEM_ENDING.store(true, std::sync::atomic::Ordering::Release);
    });
}

/// Receive application activations without polling LaunchServices more often
/// or requesting Accessibility permissions.
#[cfg(target_os = "macos")]
pub fn watch_app_activation(notify: fn()) {
    watch_workspace_notice(c"NSWorkspaceDidActivateApplicationNotification", notify);
}

#[cfg(target_os = "macos")]
fn watch_workspace_notice(notification: &std::ffi::CStr, notify: fn()) {
    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}
    {
        use std::ffi::{c_char, c_void};
        type Id = *mut c_void;
        type Sel = *const c_void;

        #[link(name = "objc")]
        extern "C" {
            fn objc_getClass(name: *const c_char) -> Id;
            fn sel_registerName(name: *const c_char) -> Sel;
            fn objc_msgSend();
        }
        unsafe {
            let ws_cls = objc_getClass(c"NSWorkspace".as_ptr());
            let str_cls = objc_getClass(c"NSString".as_ptr());
            if ws_cls.is_null() || str_cls.is_null() {
                return;
            }
            let send0: unsafe extern "C" fn(Id, Sel) -> Id =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let make_str: unsafe extern "C" fn(Id, Sel, *const c_char) -> Id =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            let workspace = send0(ws_cls, sel_registerName(c"sharedWorkspace".as_ptr()));
            if workspace.is_null() {
                return;
            }
            let center = send0(workspace, sel_registerName(c"notificationCenter".as_ptr()));
            let name = make_str(
                str_cls,
                sel_registerName(c"stringWithUTF8String:".as_ptr()),
                notification.as_ptr(),
            );
            if center.is_null() || name.is_null() {
                return;
            }
            let block = block2::RcBlock::new(move |_note: *mut objc2::runtime::AnyObject| {
                notify();
            });
            let block_ptr: *const c_void = (&*block as *const block2::Block<_>).cast();
            let add: unsafe extern "C" fn(Id, Sel, Id, Id, Id, *const c_void) -> Id =
                std::mem::transmute(objc_msgSend as unsafe extern "C" fn());
            // The center copies the block and keeps the observer for the life of the app.
            let _ = add(
                center,
                sel_registerName(c"addObserverForName:object:queue:usingBlock:".as_ptr()),
                name,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                block_ptr,
            );
            drop(block);
        }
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

    #[test]
    fn app_login_plist_opens_the_app_in_the_menu_bar_only_once() {
        let plist = render_app_login_plist(Path::new(
            "/Applications/TruongClips.app/Contents/MacOS/TruongClips",
        ));
        assert!(plist.contains("<string>com.truong.clips.app</string>"));
        assert!(plist.contains("<string>--autostart</string>"));
        assert!(plist.contains("<key>RunAtLoad</key>"));
        assert!(!plist.contains("KeepAlive"));
    }

    #[test]
    fn matches_known_macos_competing_recorders() {
        assert_eq!(
            match_mac_competing_recorder("/Applications/OBS.app/Contents/MacOS/OBS"),
            Some(("OBS Studio", "OBS"))
        );
        assert_eq!(
            match_mac_competing_recorder(
                "/Applications/CleanShot X.app/Contents/MacOS/CleanShot X"
            ),
            Some(("CleanShot X", "CleanShot X"))
        );
        assert_eq!(
            match_mac_competing_recorder("/Applications/Safari.app/Contents/MacOS/Safari"),
            None
        );
    }
}
