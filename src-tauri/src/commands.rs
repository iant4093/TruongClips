use crate::ipc_client;
use crate::state::AppState;
use crate::updater::UpdaterAppState;
use chrono::Utc;
use serde::Serialize;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::{Command, Stdio};
use tauri::{AppHandle, Emitter, Manager, State};
use truongclips_ai_local::{
    available_whisper_models, download_whisper_model as dl_whisper_model,
    transcribe_clip_track_with_progress, WhisperModelSpec,
};
use truongclips_capture_traits::AppDetector;
use truongclips_core::config::{
    has_unsafe_windows_component, has_windows_verbatim_or_device_prefix, is_unc_or_network_path,
};
use truongclips_core::facecam::CameraState;
use truongclips_core::{
    normalize_clip_path, AppConfig, AudioDeviceSummary, BookmarkRecord, CaptionSegment,
    CaptureTarget, ClipEditPayload, ClipEditRecord, ClipRecord, CollectionRecord,
    CompetingRecorderSummary, DaemonStatus, ExportJobRecord, ExportPreset, IpcRequest, IpcResponse,
    LibrarySearchHit, LiveBufferInfo, MacPermissionStatus, MonitorSummary, NewClip, PlatformKind,
    StorageBreakdownEntry, TagRecord, TccGrantState, TranscriptRecord,
};

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub platform: PlatformKind,
    pub ipc_endpoint: String,
    pub releases_url: String,
    pub ffmpeg_available: bool,
    pub ffprobe_available: bool,
    pub whisper_available: bool,
    pub parakeet_available: bool,
    pub default_cache_dir: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct DaemonConnectionResult {
    pub connected: bool,
    pub status: Option<DaemonStatus>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PingResult {
    pub ok: bool,
    pub daemon_version: Option<String>,
    pub pid: Option<u32>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ImportFolderResult {
    pub scanned: usize,
    pub imported: usize,
    pub skipped_existing: usize,
}

#[tauri::command]
pub fn get_app_info(app: AppHandle, state: State<'_, AppState>) -> AppInfo {
    AppInfo {
        name: "TruongClips".into(),
        version: app.package_info().version.to_string(),
        platform: PlatformKind::current(),
        ipc_endpoint: state.ipc_endpoint().to_string(),
        releases_url: "https://github.com/iant4093/TruongClips/releases".into(),
        ffmpeg_available: truongclips_media::locate_binary("ffmpeg").is_some(),
        ffprobe_available: truongclips_media::locate_binary("ffprobe").is_some(),
        whisper_available: truongclips_media::locate_binary("whisper-cli").is_some(),
        parakeet_available: truongclips_media::locate_binary("sherpa-onnx-offline").is_some(),
        default_cache_dir: state
            .cache_dir()
            .join("ring_segments")
            .to_string_lossy()
            .into_owned(),
    }
}

pub(crate) fn is_bare_filesystem_root(path: &Path) -> bool {
    !path.components().any(|c| matches!(c, Component::Normal(_)))
}

fn strip_win_verbatim_prefix(path: &Path) -> PathBuf {
    #[cfg(target_os = "windows")]
    {
        let s = path.to_string_lossy();
        if let Some(rest) = s.strip_prefix(r"\\?\UNC\") {
            return PathBuf::from(format!(r"\\{rest}"));
        }
        if let Some(rest) = s.strip_prefix(r"\\?\") {
            let b = rest.as_bytes();
            if b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' {
                return PathBuf::from(rest);
            }
        }
    }
    path.to_path_buf()
}

fn normalized_components(path: &Path) -> Vec<String> {
    let stripped = strip_win_verbatim_prefix(path);
    stripped
        .components()
        .map(|c| {
            let s = c.as_os_str().to_string_lossy().into_owned();
            if cfg!(target_os = "windows") {
                s.to_ascii_lowercase()
            } else {
                s
            }
        })
        .collect()
}

fn path_is_within_dir(child: &Path, dir: &Path) -> bool {
    let c = normalized_components(child);
    let d = normalized_components(dir);
    !d.is_empty() && c.len() >= d.len() && c[..d.len()] == d[..]
}

fn paths_overlap(a: &Path, b: &Path) -> bool {
    path_is_within_dir(a, b) || path_is_within_dir(b, a)
}

/// Resolves the nearest existing ancestor via `fs::canonicalize` and rejects mapped network/SMB drives
/// (whose canonical path becomes `\\?\UNC\...`), then reattaches any non-existent trailing components.
pub(crate) fn resolve_path_with_existing_ancestor(path: &Path) -> Result<PathBuf, String> {
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = Some(path);
    while let Some(cur) = cursor {
        match fs::canonicalize(cur) {
            Ok(canon) => {
                if is_unc_or_network_path(&canon) {
                    return Err("Mapped network/UNC paths are not allowed.".into());
                }
                let mut resolved = strip_win_verbatim_prefix(&canon);
                for seg in tail.into_iter().rev() {
                    resolved.push(seg);
                }
                return Ok(resolved);
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                if let Some(name) = cur.file_name() {
                    tail.push(name.to_os_string());
                }
                cursor = cur.parent();
            }
            Err(e) => {
                return Err(format!(
                    "Failed to resolve path ancestor {}: {e}",
                    cur.display()
                ));
            }
        }
    }
    Err(format!(
        "Path has no existing local filesystem root: {}",
        path.display()
    ))
}

fn canonical_dir(dir: &Path) -> PathBuf {
    fs::canonicalize(dir)
        .map(|p| strip_win_verbatim_prefix(&p))
        .unwrap_or_else(|_| strip_win_verbatim_prefix(dir))
}

/// TruongClips's own folder (settings, library, cache, logs): nothing outside the app writes here.
fn canonical_data_dir(state: &AppState) -> PathBuf {
    canonical_dir(state.home_dir())
}

/// Where stills, audio previews and buffer snapshots go.
fn canonical_cache_dir(state: &AppState) -> PathBuf {
    canonical_dir(state.cache_dir())
}

fn validate_capture_target(target: &CaptureTarget) -> Result<(), String> {
    match target {
        CaptureTarget::ActiveGameOrDisplay => Ok(()),
        CaptureTarget::Monitor { id, name } => {
            if id.trim().is_empty()
                || id.chars().count() > 256
                || id.chars().any(|c| c.is_control())
            {
                return Err("That screen isn't available.".into());
            }
            if name.trim().is_empty()
                || name.chars().count() > 256
                || name.chars().any(|c| c.is_control())
            {
                return Err("That screen isn't available.".into());
            }
            Ok(())
        }
        CaptureTarget::Window { title, .. } => {
            if title.trim().is_empty()
                || title.chars().count() > 256
                || title.chars().any(|c| c.is_control())
            {
                return Err("That window isn't available.".into());
            }
            Ok(())
        }
    }
}

fn verify_no_symlink_ancestors(path: &Path) -> Result<(), String> {
    let mut current = PathBuf::new();
    for comp in path.components() {
        current.push(comp);
        if matches!(comp, Component::Prefix(_) | Component::RootDir) {
            continue;
        }
        // On macOS, `/tmp`, `/var`, and `/etc` are standard OS root compatibility symlinks
        // (`-> private/tmp`, `private/var`, `private/etc`); allow only those exact OS root links.
        #[cfg(target_os = "macos")]
        {
            if current == Path::new("/tmp")
                || current == Path::new("/var")
                || current == Path::new("/etc")
            {
                continue;
            }
        }
        match fs::symlink_metadata(&current) {
            Ok(meta) => {
                // In Rust 1.94, `file_type().is_symlink()` detects POSIX symlinks AND Windows symlinks
                // + NTFS junctions without falsely rejecting OneDrive Cloud Files / CompactOS reparse points.
                if meta.file_type().is_symlink() {
                    return Err(format!(
                        "Refusing to traverse or modify symlink/junction path: {}",
                        current.display()
                    ));
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(format!(
                    "Failed to inspect ancestor path {}: {e}",
                    current.display()
                ));
            }
        }
    }
    Ok(())
}

fn validate_media_input_path(raw: &str) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || raw.chars().any(|c| c.is_control()) {
        return Err("Invalid media file path.".into());
    }
    let lower = trimmed.to_ascii_lowercase();
    for scheme in [
        "http://", "https://", "file://", "ftp://", "lavfi:", "concat:", "pipe:",
    ] {
        if lower.starts_with(scheme) {
            return Err("Remote or virtual FFmpeg protocol inputs are not allowed.".into());
        }
    }
    let pb = PathBuf::from(trimmed);
    if !pb.is_absolute() {
        return Err("Media input path must be an absolute path.".into());
    }
    if pb.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Media input path must not contain parent directory traversal ('..').".into());
    }
    if is_unc_or_network_path(&pb)
        || has_windows_verbatim_or_device_prefix(&pb)
        || has_unsafe_windows_component(&pb)
    {
        return Err("Network, device, or unsafe media paths are not allowed.".into());
    }
    verify_no_symlink_ancestors(&pb)?;
    let canonical = fs::canonicalize(&pb).map_err(|e| format!("Can't open this file: {e}"))?;
    if is_unc_or_network_path(&canonical) {
        return Err("Mapped network/UNC media paths are not allowed.".into());
    }
    if !canonical.is_file() {
        return Err("Media path must point to a regular file.".into());
    }
    Ok(strip_win_verbatim_prefix(&canonical))
}

fn validate_output_path(
    raw: &str,
    allowed_exts: &[&str],
    data_dir: &Path,
) -> Result<PathBuf, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with('-') || raw.chars().any(|c| c.is_control()) {
        return Err("Invalid output path.".into());
    }
    let pb = PathBuf::from(trimmed);
    if pb.components().any(|c| {
        c.as_os_str()
            .eq_ignore_ascii_case(truongclips_core::facecam::CAMERA_FOLDER)
    }) {
        return Err("Choose a folder outside the camera files.".into());
    }
    if !pb.is_absolute() {
        return Err("Output path must be an absolute path.".into());
    }
    if is_unc_or_network_path(&pb)
        || has_windows_verbatim_or_device_prefix(&pb)
        || has_unsafe_windows_component(&pb)
        || is_bare_filesystem_root(&pb)
    {
        return Err("Output path must be a safe local non-root path.".into());
    }
    if pb.components().any(|c| matches!(c, Component::ParentDir)) {
        return Err("Output path must not contain parent directory traversal ('..').".into());
    }
    let ext = pb
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !allowed_exts.iter().any(|allowed| *allowed == ext) {
        return Err(format!(
            "Can't save as .{ext}. Use {}",
            allowed_exts.join(", ")
        ));
    }
    verify_no_symlink_ancestors(&pb)?;
    let resolved = resolve_path_with_existing_ancestor(&pb)?;
    if is_bare_filesystem_root(&resolved) {
        return Err("Output path must not target a filesystem root.".into());
    }
    let canon_data = fs::canonicalize(data_dir)
        .map(|p| strip_win_verbatim_prefix(&p))
        .unwrap_or_else(|_| strip_win_verbatim_prefix(data_dir));
    if path_is_within_dir(&resolved, &canon_data) {
        return Err("Output path cannot write inside TruongClips internal data directory.".into());
    }
    Ok(resolved)
}

fn allowed_exts_for_preset(preset: ExportPreset) -> &'static [&'static str] {
    match preset {
        ExportPreset::Gif => &["gif"],
        ExportPreset::AnimatedWebp => &["webp"],
        ExportPreset::AudioMp3 => &["mp3"],
        ExportPreset::AudioWav => &["wav"],
        _ => &["mp4", "mkv", "mov"],
    }
}

/// Locates the bundled or dev `truongclips-daemon` binary (never PATH) and launches it detached if offline.
pub fn spawn_daemon_if_offline(endpoint: &str) -> Result<String, String> {
    let exe_name = if cfg!(target_os = "windows") {
        "truongclips-daemon.exe"
    } else {
        "truongclips-daemon"
    };

    let Some(bin) = truongclips_media::locate_bundled_daemon() else {
        return Err(format!(
            "Part of TruongClips is missing ({exe_name}). Reinstall TruongClips."
        ));
    };

    let mut cmd = Command::new(&bin);
    cmd.env("TRUONGCLIPS_IPC_ENDPOINT", endpoint)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }

    let child = cmd
        .spawn()
        .map_err(|e| format!("Couldn't start the recorder: {e}"))?;
    #[cfg(unix)]
    {
        // Reap the spawned daemon child on a lightweight detached thread so it never becomes a
        // `<defunct>` zombie if it exits (e.g., during QuiesceForUpdate) while the UI stays open.
        std::thread::spawn(move || {
            let mut c = child;
            let _ = c.wait();
        });
    }
    #[cfg(not(unix))]
    drop(child);
    Ok("Recorder started.".to_string())
}

#[tauri::command]
pub async fn start_daemon(state: State<'_, AppState>) -> Result<String, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let _start_guard = state.daemon_start_lock().lock().await;
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let expected_version =
        option_env!("TRUONGCLIPS_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    let ping = IpcRequest::Ping {
        client_version: expected_version.into(),
    };
    if let Ok(IpcResponse::Pong {
        protocol_version,
        daemon_version,
        pid,
    }) = ipc_client::send_request(state.ipc_endpoint(), &ping).await
    {
        if protocol_version == truongclips_core::IPC_PROTOCOL_VERSION
            && daemon_version == expected_version
        {
            return Ok("The recorder is already running.".to_string());
        }
        // Stale daemon version still running after update — replace it cleanly.
        let _ = ipc_client::send_request_with_timeout(
            state.ipc_endpoint(),
            &IpcRequest::Shutdown,
            std::time::Duration::from_secs(5),
        )
        .await;
        let _ = tokio::task::spawn_blocking(move || {
            crate::updater::wait_for_process_exit_pub(pid, std::time::Duration::from_secs(6))
        })
        .await;
    }
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }

    let ep = state.ipc_endpoint().to_string();
    let msg = tokio::task::spawn_blocking(move || spawn_daemon_if_offline(&ep))
        .await
        .map_err(|e| e.to_string())??;
    // Wait up to 5s wall clock under `daemon_start_lock` until IPC is reachable.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    let mut ready = false;
    while std::time::Instant::now() < deadline {
        if state.is_shutting_down() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        if ipc_client::send_request_with_timeout(
            state.ipc_endpoint(),
            &ping,
            std::time::Duration::from_millis(400),
        )
        .await
        .is_ok()
        {
            ready = true;
            break;
        }
    }
    if !ready && !state.is_shutting_down() {
        return Err(
            "The recorder started slowly and did not respond yet. Try again in a moment.".into(),
        );
    }
    Ok(msg)
}

#[tauri::command]
pub async fn get_daemon_status(
    state: State<'_, AppState>,
) -> Result<DaemonConnectionResult, String> {
    match ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::GetStatus).await {
        Ok(IpcResponse::Status(status)) => Ok(DaemonConnectionResult {
            connected: true,
            status: Some(*status),
            error: None,
        }),
        Ok(IpcResponse::Error { message, .. }) => Ok(DaemonConnectionResult {
            connected: false,
            status: None,
            error: Some(message),
        }),
        Ok(other) => Ok(DaemonConnectionResult {
            connected: false,
            status: None,
            error: Some(format!("Unexpected IPC response: {other:?}")),
        }),
        Err(err) => Ok(DaemonConnectionResult {
            connected: false,
            status: None,
            error: Some(err),
        }),
    }
}

#[tauri::command]
pub async fn ping_daemon(state: State<'_, AppState>) -> Result<PingResult, String> {
    let req = IpcRequest::Ping {
        client_version: option_env!("TRUONGCLIPS_BUILD_VERSION")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .into(),
    };
    match ipc_client::send_request(state.ipc_endpoint(), &req).await {
        Ok(IpcResponse::Pong {
            daemon_version,
            pid,
            ..
        }) => Ok(PingResult {
            ok: true,
            daemon_version: Some(daemon_version),
            pid: Some(pid),
            error: None,
        }),
        Ok(IpcResponse::Error { message, .. }) => Ok(PingResult {
            ok: false,
            daemon_version: None,
            pid: None,
            error: Some(message),
        }),
        Ok(other) => Ok(PingResult {
            ok: false,
            daemon_version: None,
            pid: None,
            error: Some(format!("Unexpected IPC response: {other:?}")),
        }),
        Err(err) => Ok(PingResult {
            ok: false,
            daemon_version: None,
            pid: None,
            error: Some(err),
        }),
    }
}

#[tauri::command]
pub async fn trigger_save_replay(
    state: State<'_, AppState>,
    tag: Option<String>,
) -> Result<String, String> {
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::TriggerSaveReplay { tag },
        std::time::Duration::from_secs(60),
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub fn preview_command(config: AppConfig, text: String) -> Result<String, String> {
    use truongclips_core::commands::{Action, Matched, Matcher};
    config.validate().map_err(|e| e.to_string())?;
    let commands = &config.hotkeys.commands;
    let matcher = Matcher::new(&config.ai.wake_word_phrase, commands);
    Ok(match matcher.recognize(&text) {
        None => "No matching phrase".into(),
        Some(Matched::Discard) => "Correction · no clip saved".into(),
        Some(Matched::DefaultReplay) => {
            format!("Default replay · {}s", config.buffer.duration_secs)
        }
        Some(Matched::Custom {
            index,
            seconds,
            offset,
        }) => {
            let cmd = &commands[index];
            if cmd.action == Action::Replay {
                let (before, after, ago) = cmd.window(seconds, offset);
                let start = before + ago;
                let end = if after > ago {
                    format!("+{}s", after - ago)
                } else if after == ago {
                    "now".into()
                } else {
                    format!("−{}s", ago - after)
                };
                format!(
                    "{} · −{start}s to {end}{}",
                    cmd.name,
                    if start > config.buffer.duration_secs {
                        " · exceeds replay length"
                    } else {
                        ""
                    }
                )
            } else {
                cmd.name.clone()
            }
        }
    })
}

#[tauri::command]
pub async fn capture_control(
    state: State<'_, AppState>,
    action: String,
    id: Option<String>,
) -> Result<String, String> {
    let req = match action.as_str() {
        "start" => IpcRequest::SetRecording { enabled: true },
        "stop" => IpcRequest::SetRecording { enabled: false },
        "test" => IpcRequest::TestVoice,
        "test_keys" => IpcRequest::TestShortcuts { active: true },
        "end_test_keys" => IpcRequest::TestShortcuts { active: false },
        "undo" => IpcRequest::UndoSave {
            id: id.ok_or("Missing save id")?,
        },
        "protect" => IpcRequest::ProtectSave {
            clip_id: id.ok_or("Missing clip id")?,
        },
        _ => return Err("Unknown capture action".into()),
    };
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &req,
        std::time::Duration::from_secs(if action == "stop" { 300 } else { 30 }),
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        _ => Err("Unexpected recorder response".into()),
    }
}

#[tauri::command]
pub async fn toggle_recording(
    state: State<'_, AppState>,
    enabled: Option<bool>,
) -> Result<String, String> {
    let request = enabled.map_or(IpcRequest::ToggleRecording, |enabled| {
        IpcRequest::SetRecording { enabled }
    });
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &request,
        std::time::Duration::from_secs(if enabled == Some(false) { 300 } else { 60 }),
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn set_replay_enabled(
    state: State<'_, AppState>,
    enabled: bool,
) -> Result<String, String> {
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::SetReplayEnabled { enabled },
        std::time::Duration::from_secs(10),
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn set_privacy_mode(state: State<'_, AppState>, enabled: bool) -> Result<String, String> {
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::SetPrivacyMode { enabled },
        std::time::Duration::from_secs(10),
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn drop_bookmark_live(
    state: State<'_, AppState>,
    note: String,
) -> Result<String, String> {
    match ipc_client::send_request(
        state.ipc_endpoint(),
        &IpcRequest::DropBookmark {
            note,
            source: "manual".into(),
        },
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn set_capture_target(
    state: State<'_, AppState>,
    target: CaptureTarget,
) -> Result<String, String> {
    validate_capture_target(&target)?;
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::SetCaptureTarget { target },
        std::time::Duration::from_secs(10),
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn list_monitors(state: State<'_, AppState>) -> Result<Vec<MonitorSummary>, String> {
    if let Ok(IpcResponse::Monitors { items }) = ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::ListMonitors,
        std::time::Duration::from_secs(10),
    )
    .await
    {
        return Ok(items);
    }
    tokio::task::spawn_blocking(|| {
        let det = platform_detector();
        det.list_monitors()
            .map(|items| {
                items
                    .into_iter()
                    .map(|m| MonitorSummary {
                        id: m.id,
                        name: m.name,
                        width: m.width,
                        height: m.height,
                        offset_x: m.offset_x,
                        offset_y: m.offset_y,
                        refresh_hz: m.refresh_hz,
                        is_primary: m.is_primary,
                    })
                    .collect()
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Camera permission is requested exclusively from the explicit Find cameras
/// action. Startup, the generic permissions screen and loading settings never ask.
#[tauri::command]
pub async fn list_cameras(
    state: State<'_, AppState>,
) -> Result<Vec<truongclips_core::facecam::CameraDevice>, String> {
    let cancel = state.cancel_flag();
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        if !truongclips_platform_mac::request_camera_permission() {
            return Err(
                "Allow TruongClips in System Settings → Privacy & Security → Camera, then try again."
                    .into(),
            );
        }
        truongclips_media::camera::list_cameras(Some(&cancel))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn test_camera(
    state: State<'_, AppState>,
    device: truongclips_core::facecam::CameraDevice,
) -> Result<tauri::ipc::Response, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing.".into());
    }
    if let Ok(IpcResponse::Status(status)) = ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::GetStatus,
        std::time::Duration::from_millis(600),
    )
    .await
    {
        if status.replay_pause.is_some() {
            return Err("Camera test is paused with the recorder.".into());
        }
        if matches!(
            status.facecam.state,
            CameraState::Starting | CameraState::Live | CameraState::Stopping
        ) {
            return Err("The recorder is using the camera. Switch off facecam and save before testing another frame.".into());
        }
    }
    let cancel = state.cancel_flag();
    tokio::task::spawn_blocking(move || {
        #[cfg(target_os = "macos")]
        if !truongclips_platform_mac::has_camera_permission() {
            return Err("Choose Find cameras to request camera access first.".to_string());
        }
        truongclips_media::camera::test_frame(&device, Some(&cancel)).map(tauri::ipc::Response::new)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn verified_camera(clip: &ClipRecord) -> Result<Option<truongclips_media::CameraSource>, String> {
    use truongclips_core::facecam::FacecamTrack;
    let Some(track) = FacecamTrack::from_health(&clip.health_json) else {
        return Ok(None);
    };
    let missing = "Facecam file unavailable. Restore the camera file or hide facecam to export clean gameplay.";
    let path = track.path(Path::new(&clip.file_path)).ok_or(missing)?;
    let path = validate_media_input_path(path.to_str().ok_or(missing)?).map_err(|_| missing)?;
    if !fs::metadata(&path).is_ok_and(|m| m.len() == track.bytes) {
        return Err(missing.into());
    }
    Ok(Some(truongclips_media::CameraSource {
        path,
        offset_ms: track.offset_ms,
        duration_ms: track.duration_ms,
    }))
}

fn camera_for_export(
    clip: &ClipRecord,
    edit: &ClipEditPayload,
    preset: ExportPreset,
) -> Result<Option<truongclips_media::CameraSource>, String> {
    if !edit.facecam.is_some_and(|p| p.visible)
        || matches!(
            preset,
            ExportPreset::AudioWav | ExportPreset::AudioMp3 | ExportPreset::LosslessKeyframeCopy
        )
    {
        return Ok(None);
    }
    verified_camera(clip)
}

fn active_clip(st: &AppState, clip_id: &str) -> Result<ClipRecord, String> {
    st.db()
        .lock()
        .map_err(|_| "Library busy")?
        .get_clip(clip_id)
        .map_err(|e| e.to_string())?
        .filter(|c| c.deleted_at.is_none())
        .ok_or_else(|| "This clip is no longer in the library.".into())
}

#[derive(Serialize)]
pub struct ClipMedia {
    #[serde(flatten)]
    ticket: crate::playback::Ticket,
    peaks: Option<Vec<f32>>,
    compact_audio: bool,
}

#[tauri::command]
pub async fn open_clip_media(
    app: AppHandle,
    clip_id: String,
    expected_path: String,
    editor: bool,
) -> Result<ClipMedia, String> {
    let prep = app.clone();
    let id = clip_id.clone();
    let requested = expected_path.clone();
    let (file, mime, peaks, compact_audio, duration_ms) = tokio::task::spawn_blocking(move || {
        let st = prep.state::<AppState>();
        let clip = active_clip(&st, &id)?;
        if clip.file_path != requested {
            return Err("This clip moved. Refresh your library.".to_string());
        }
        let path = validate_media_input_path(&clip.file_path)?;
        if path_is_within_dir(&path, &canonical_data_dir(&st)) {
            return Err("Invalid clip folder.".into());
        }
        let mime = match path
            .extension()
            .and_then(|s| s.to_str())
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "mp4" | "m4v" => "video/mp4",
            "mov" => "video/quicktime",
            "webm" => "video/webm",
            "mkv" => "video/x-matroska",
            _ => return Err("Unsupported clip format.".into()),
        };
        let file = fs::File::open(&path).map_err(|e| e.to_string())?;
        let (peaks, compact) = if editor {
            let dir =
                clip_audio_stems_dir(&canonical_cache_dir(&st), &id).ok_or("Invalid clip ID.")?;
            verify_no_symlink_ancestors(&dir)?;
            truongclips_media::ffmpeg::editor_audio_cache(&path, &dir, clip.duration_ms)
        } else {
            (None, false)
        };
        Ok((file, mime, peaks, compact, clip.duration_ms))
    })
    .await
    .map_err(|e| e.to_string())??;
    let st = app.state::<AppState>();
    let ticket = st
        .playback
        .open(clip_id.clone(), file, mime, duration_ms, editor)
        .await?;
    if !active_clip(&st, &clip_id).is_ok_and(|clip| clip.file_path == expected_path) {
        st.playback.close(&ticket.token);
        return Err("This clip changed. Refresh your library.".into());
    }
    Ok(ClipMedia {
        ticket,
        peaks,
        compact_audio,
    })
}

#[tauri::command]
pub fn release_media(state: State<'_, AppState>, tokens: Vec<String>) {
    for token in tokens {
        state.playback.close(&token);
    }
}

#[tauri::command]
pub async fn facecam_source(
    app: AppHandle,
    clip_id: String,
) -> Result<Option<crate::playback::Ticket>, String> {
    let prep = app.clone();
    let id = clip_id.clone();
    let file = tokio::task::spawn_blocking(move || {
        let st = prep.state::<AppState>();
        let clip = active_clip(&st, &id)?;
        let Some(source) = verified_camera(&clip)? else {
            return Ok(None);
        };
        if path_is_within_dir(&source.path, &canonical_data_dir(&st)) {
            return Err("Invalid camera folder.".into());
        }
        fs::File::open(source.path)
            .map(|file| Some((file, source.duration_ms, clip.file_path)))
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    let Some((file, duration_ms, path)) = file else {
        return Ok(None);
    };
    let st = app.state::<AppState>();
    let ticket = st
        .playback
        .open(clip_id.clone(), file, "video/mp4", duration_ms, false)
        .await?;
    if !active_clip(&st, &clip_id).is_ok_and(|clip| clip.file_path == path) {
        st.playback.close(&ticket.token);
        return Err("This clip changed. Refresh your library.".into());
    }
    Ok(Some(ticket))
}

fn remove_camera_file(clip: &ClipRecord) -> Result<(), String> {
    let Some(track) = truongclips_core::facecam::FacecamTrack::from_health(&clip.health_json)
    else {
        return Ok(());
    };
    let path = track
        .path(Path::new(&clip.file_path))
        .ok_or("Invalid facecam path.")?;
    let _camera = check_media_for_removal(&path, Some(track.bytes))?;
    remove_regular_file_if_exists(&path)
}

#[tauri::command]
pub async fn list_audio_devices(
    state: State<'_, AppState>,
) -> Result<Vec<AudioDeviceSummary>, String> {
    if let Ok(IpcResponse::AudioDevices { items }) =
        ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::ListAudioDevices).await
    {
        return Ok(items);
    }
    let list = tokio::task::spawn_blocking(|| {
        #[cfg(target_os = "windows")]
        let raw = truongclips_platform_win::WinAppDetector::new().list_audio_devices();
        #[cfg(target_os = "macos")]
        let raw = truongclips_platform_mac::MacAppDetector::new().list_audio_devices();
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let raw = truongclips_platform_win::WinAppDetector::new().list_audio_devices();
        raw
    })
    .await
    .map_err(|e| e.to_string())?;

    Ok(list
        .into_iter()
        .map(|d| AudioDeviceSummary {
            id: d.id,
            name: d.name,
            is_default: d.is_default,
            is_input: d.is_input,
            is_bluetooth_hfp: d.is_bluetooth_hfp,
        })
        .collect())
}

#[tauri::command]
pub async fn detect_competing_recorders(
    state: State<'_, AppState>,
) -> Result<Vec<CompetingRecorderSummary>, String> {
    if let Ok(IpcResponse::CompetingRecorders { items }) =
        ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::DetectCompetingRecorders).await
    {
        return Ok(items);
    }
    tokio::task::spawn_blocking(|| {
        let det = platform_detector();
        det.detect_competing_recorders()
            .map(|items| {
                items
                    .into_iter()
                    .map(|r| CompetingRecorderSummary {
                        name: r.name,
                        process_name: r.process_name,
                        pid: r.pid,
                    })
                    .collect()
            })
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn stop_competing_recorder(
    state: State<'_, AppState>,
    pid: u32,
) -> Result<String, String> {
    match ipc_client::send_request(
        state.ipc_endpoint(),
        &IpcRequest::StopCompetingRecorder { pid },
    )
    .await
    {
        Ok(IpcResponse::Ack { message }) => return Ok(message),
        Ok(IpcResponse::Error { message, .. }) => return Err(message),
        _ => {}
    }
    #[cfg(target_os = "windows")]
    {
        tokio::task::spawn_blocking(move || {
            truongclips_platform_win::WinAppDetector::stop_competing_recorder(pid)
                .map_err(|e| e.to_string())?;
            Ok::<String, String>(format!("Stopped the other recorder (PID {pid})."))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(target_os = "macos")]
    {
        tokio::task::spawn_blocking(move || {
            truongclips_platform_mac::MacAppDetector::stop_competing_recorder(pid)
                .map_err(|e| e.to_string())?;
            Ok::<String, String>(format!("Stopped the other recorder (PID {pid})."))
        })
        .await
        .map_err(|e| e.to_string())?
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = pid;
        Ok("Not supported on this platform.".into())
    }
}

#[tauri::command]
pub async fn create_live_snapshot(state: State<'_, AppState>) -> Result<LiveBufferInfo, String> {
    match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::CreateLiveSnapshot,
        std::time::Duration::from_secs(30),
    )
    .await?
    {
        IpcResponse::LiveBuffer(info) => Ok(info),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[cfg(target_os = "macos")]
fn daemon_tcc_lags_gui(gui: &MacPermissionStatus, daemon: &MacPermissionStatus) -> bool {
    (gui.screen_recording == TccGrantState::Granted
        && daemon.screen_recording == TccGrantState::DeniedOrStale)
        || (gui.input_monitoring == TccGrantState::Granted
            && daemon.input_monitoring == TccGrantState::DeniedOrStale)
        || (gui.microphone == TccGrantState::Granted
            && daemon.microphone == TccGrantState::DeniedOrStale)
        || (gui.system_audio == TccGrantState::Granted
            && daemon.system_audio == TccGrantState::DeniedOrStale)
}

#[cfg(target_os = "macos")]
pub(crate) async fn daemon_permissions_lag_behind_gui(endpoint: &str, data_dir: &Path) -> bool {
    let gui = truongclips_platform_mac::check_tcc_permissions(data_dir);
    if let Ok(IpcResponse::MacPermissions(daemon)) = ipc_client::send_request_with_timeout(
        endpoint,
        &IpcRequest::GetMacPermissions,
        std::time::Duration::from_millis(800),
    )
    .await
    {
        return daemon_tcc_lags_gui(&gui, &daemon);
    }
    false
}

/// Restarts the bundled recorder daemon cleanly so it inherits refreshed OS permissions.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) async fn restart_daemon_cleanly(state: &AppState) -> Result<(), String> {
    if state.is_quiescing_or_shutting_down() {
        return Ok(());
    }
    let _start_guard = state.daemon_start_lock().lock().await;
    if state.is_quiescing_or_shutting_down() {
        return Ok(());
    }
    let endpoint = state.ipc_endpoint().to_string();
    let expected_version =
        option_env!("TRUONGCLIPS_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
    let ping = IpcRequest::Ping {
        client_version: expected_version.into(),
    };
    if let Ok(IpcResponse::Pong { pid, .. }) =
        ipc_client::send_request_with_timeout(&endpoint, &ping, std::time::Duration::from_secs(2))
            .await
    {
        let _ = ipc_client::send_request_with_timeout(
            &endpoint,
            &IpcRequest::Shutdown,
            std::time::Duration::from_secs(5),
        )
        .await;
        let _ = tokio::task::spawn_blocking(move || {
            crate::updater::wait_for_process_exit_pub(pid, std::time::Duration::from_secs(6))
        })
        .await;
    }
    if state.is_quiescing_or_shutting_down() {
        return Ok(());
    }
    let ep = endpoint.clone();
    tokio::task::spawn_blocking(move || spawn_daemon_if_offline(&ep))
        .await
        .map_err(|e| e.to_string())??;
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if state.is_shutting_down() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(120)).await;
        if ipc_client::send_request_with_timeout(
            &endpoint,
            &ping,
            std::time::Duration::from_millis(400),
        )
        .await
        .is_ok()
        {
            break;
        }
    }
    Ok(())
}

async fn merged_mac_permissions(state: &AppState) -> MacPermissionStatus {
    let mut status = truongclips_platform_mac::check_tcc_permissions(state.data_dir());
    #[cfg_attr(not(target_os = "macos"), allow(unused_mut))]
    let mut daemon_perm = match ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::GetMacPermissions,
        std::time::Duration::from_millis(800),
    )
    .await
    {
        Ok(IpcResponse::MacPermissions(d)) => Some(d),
        _ => None,
    };

    #[cfg(target_os = "macos")]
    if let Some(ref d) = daemon_perm {
        if daemon_tcc_lags_gui(&status, d) {
            use std::sync::atomic::{AtomicU64, Ordering};
            static LAST_RESYNC_SECS: AtomicU64 = AtomicU64::new(0);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |t| t.as_secs());
            let prev = LAST_RESYNC_SECS.load(Ordering::Relaxed);
            if now.saturating_sub(prev) >= 15
                && LAST_RESYNC_SECS
                    .compare_exchange(prev, now, Ordering::SeqCst, Ordering::Relaxed)
                    .is_ok()
            {
                let _ = restart_daemon_cleanly(state).await;
                daemon_perm = match ipc_client::send_request_with_timeout(
                    state.ipc_endpoint(),
                    &IpcRequest::GetMacPermissions,
                    std::time::Duration::from_millis(800),
                )
                .await
                {
                    Ok(IpcResponse::MacPermissions(fresh)) => Some(fresh),
                    _ => None,
                };
            }
        }
    }

    if let Some(daemon_status) = daemon_perm {
        if daemon_status.screen_recording == TccGrantState::DeniedOrStale {
            status.screen_recording = TccGrantState::DeniedOrStale;
            status.post_update_regrant_recommended = true;
        }
        if daemon_status.system_audio == TccGrantState::DeniedOrStale {
            status.system_audio = TccGrantState::DeniedOrStale;
            status.post_update_regrant_recommended = true;
        }
        if daemon_status.microphone == TccGrantState::DeniedOrStale {
            status.microphone = TccGrantState::DeniedOrStale;
            status.post_update_regrant_recommended = true;
        }
        if daemon_status.input_monitoring == TccGrantState::DeniedOrStale {
            status.input_monitoring = TccGrantState::DeniedOrStale;
            status.post_update_regrant_recommended = true;
        }
    }
    status
}

#[tauri::command]
pub async fn get_mac_permissions(
    state: State<'_, AppState>,
) -> Result<MacPermissionStatus, String> {
    Ok(merged_mac_permissions(&state).await)
}

#[tauri::command]
pub async fn request_mac_permission(
    state: State<'_, AppState>,
    kind: String,
) -> Result<MacPermissionStatus, String> {
    let kind_owned = kind.trim().to_ascii_lowercase();
    let granted = tokio::task::spawn_blocking(move || {
        truongclips_platform_mac::request_tcc_permission(&kind_owned)
    })
    .await
    .map_err(|e| e.to_string())??;
    if granted {
        let marker = state.data_dir().join("post_update_relaunch");
        if marker.exists() {
            let gui = truongclips_platform_mac::check_tcc_permissions(state.data_dir());
            if !gui.post_update_regrant_recommended {
                let _ = fs::remove_file(marker);
            }
        }
    }
    Ok(merged_mac_permissions(&state).await)
}

#[tauri::command]
pub async fn reset_mac_permissions(
    state: State<'_, AppState>,
) -> Result<MacPermissionStatus, String> {
    tokio::task::spawn_blocking(truongclips_platform_mac::reset_tcc_permissions)
        .await
        .map_err(|e| e.to_string())??;
    let marker = state.data_dir().join("post_update_relaunch");
    if marker.exists() {
        let _ = fs::remove_file(marker);
    }
    #[cfg(target_os = "macos")]
    {
        let _ = restart_daemon_cleanly(&state).await;
    }
    Ok(merged_mac_permissions(&state).await)
}

#[tauri::command]
pub async fn restart_app(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    if state.is_updating() {
        return Err("An update is currently installing.".into());
    }
    let endpoint = state.ipc_endpoint().to_string();
    let ping = IpcRequest::Ping {
        client_version: option_env!("TRUONGCLIPS_BUILD_VERSION")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .into(),
    };
    state.begin_shutdown();
    if let Ok(IpcResponse::Pong { pid, .. }) =
        ipc_client::send_request_with_timeout(&endpoint, &ping, std::time::Duration::from_secs(2))
            .await
    {
        let _ = ipc_client::send_request_with_timeout(
            &endpoint,
            &IpcRequest::Shutdown,
            std::time::Duration::from_secs(3),
        )
        .await;
        let _ = tokio::task::spawn_blocking(move || {
            crate::updater::wait_for_process_exit_pub(pid, std::time::Duration::from_secs(5))
        })
        .await;
    }
    crate::updater::relaunch_after_update(&app, false);
}

#[tauri::command]
pub fn dismiss_post_update_marker(state: State<'_, AppState>) -> Result<(), String> {
    let marker = state.data_dir().join("post_update_relaunch");
    if marker.exists() {
        fs::remove_file(marker).map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Remembers the screen the window is on, so the next launch opens there. Saves only this one
/// choice and doesn't disturb the recorder.
#[tauri::command]
pub fn set_last_page(state: State<'_, AppState>, page: Option<String>) -> Result<(), String> {
    let page = page
        .map(|p| p.trim().to_string())
        .filter(|p| !p.is_empty() && p.len() <= 200 && !p.chars().any(char::is_control));
    let _lock = state
        .config_lock()
        .lock()
        .map_err(|_| "Config mutex poisoned".to_string())?;
    let mut cfg = AppConfig::load_or_default(state.config_path()).map_err(|e| e.to_string())?;
    if cfg.last_page == page {
        return Ok(());
    }
    cfg.last_page = page;
    cfg.save_atomic(state.config_path())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn set_caption_model(state: State<'_, AppState>, model_id: String) -> Result<(), String> {
    if !truongclips_ai_local::available_whisper_models(None)
        .iter()
        .any(|m| m.id == model_id)
    {
        return Err("Unknown caption model.".into());
    }
    let _lock = state
        .config_lock()
        .lock()
        .map_err(|_| "Config mutex poisoned".to_string())?;
    let mut cfg = AppConfig::load_or_default(state.config_path()).map_err(|e| e.to_string())?;
    if cfg.ai.whisper_model != model_id {
        cfg.ai.whisper_model = model_id;
        cfg.save_atomic(state.config_path())
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn confirm_camera_off(endpoint: &str) -> Result<(), String> {
    // Acknowledging a reload is different from releasing the camera.
    // Wait outside the daemon and settings locks.
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        match ipc_client::send_request(endpoint, &IpcRequest::GetStatus).await {
            Ok(IpcResponse::Status(status)) if status.facecam.state == CameraState::Off => break,
            Ok(IpcResponse::Status(status))
                if status.facecam.state == CameraState::Stopping
                    && tokio::time::Instant::now() < until =>
            {
                tokio::time::sleep(std::time::Duration::from_millis(80)).await
            }
            _ => return Err("Camera shutdown could not be confirmed. Retry in Recorder.".into()),
        }
    }
    Ok(())
}

// This is a privacy control. A disconnected output disk, a broken cache
// path, or a busy monitor probe must not block the camera stop request.
#[tauri::command]
pub async fn stop_camera(app: AppHandle, state: State<'_, AppState>) -> Result<AppConfig, String> {
    let write = tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let _lock = st
            .config_lock()
            .lock()
            .map_err(|_| "Settings are busy.".to_string())?;
        let mut cfg = AppConfig::load_or_default(st.config_path()).map_err(|e| e.to_string())?;
        cfg.facecam.replay = false;
        cfg.facecam.recording = false;
        cfg.save_atomic(st.config_path())
            .map_err(|e| e.to_string())?;
        Ok::<AppConfig, String>(cfg)
    });
    let endpoint = state.ipc_endpoint();
    let first = ipc_client::send_request(endpoint, &IpcRequest::StopCamera).await;
    let saved = write.await.map_err(|e| e.to_string()).and_then(|r| r);
    if !matches!(first, Ok(IpcResponse::Ack { .. }))
        && (saved.is_err()
            || !matches!(
                ipc_client::send_request(endpoint, &IpcRequest::ReloadConfig).await,
                Ok(IpcResponse::Ack { .. })
            ))
    {
        return Err("Camera shutdown could not be confirmed. Retry in Recorder.".into());
    }
    // Fence a settings reload started while the first stop was in flight.
    if saved.is_ok() && matches!(first, Ok(IpcResponse::Ack { .. })) {
        ipc_client::send_request(endpoint, &IpcRequest::StopCamera).await?;
    }
    confirm_camera_off(endpoint).await?;
    saved.map_err(|e| format!("Camera stopped, but the startup settings could not be saved. {e}"))
}

#[tauri::command]
pub async fn retry_microphone(state: State<'_, AppState>, device_id: String) -> Result<(), String> {
    match ipc_client::send_request(
        state.ipc_endpoint(),
        &IpcRequest::RetryMicrophone { device_id },
    )
    .await?
    {
        IpcResponse::Ack { .. } => Ok(()),
        IpcResponse::Error { message, .. } => Err(message),
        _ => Err("The recorder did not confirm the microphone retry.".into()),
    }
}

#[tauri::command]
pub async fn retry_camera(state: State<'_, AppState>) -> Result<(), String> {
    match ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::RetryCamera).await? {
        IpcResponse::Ack { .. } => Ok(()),
        IpcResponse::Error { message, .. } => Err(message),
        _ => Err("The recorder did not confirm the camera retry.".into()),
    }
}

#[tauri::command]
pub fn get_config(state: State<'_, AppState>) -> Result<AppConfig, String> {
    let _lock = state
        .config_lock()
        .lock()
        .map_err(|_| "Config mutex poisoned".to_string())?;
    AppConfig::load_or_default(state.config_path()).map_err(|e| e.to_string())
}

pub(crate) fn sync_daemon_autostart(config: &AppConfig) {
    // The window app (tray icon) starts at login too, so the tray is there whenever the
    // recorder is.
    if let Ok(app_exe) = std::env::current_exe() {
        #[cfg(target_os = "windows")]
        let _ = truongclips_platform_win::configure_hkcu_app_autostart(
            config.daemon.autostart,
            &app_exe,
        );
        #[cfg(target_os = "macos")]
        let _ =
            truongclips_platform_mac::configure_app_login_item(config.daemon.autostart, &app_exe);
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        let _ = app_exe;
    }
    let daemon_bin = if config.daemon.autostart {
        let Some(bin) = truongclips_media::locate_bundled_daemon() else {
            return;
        };
        bin
    } else {
        // Removal does not need the daemon binary to exist on disk.
        PathBuf::new()
    };
    #[cfg(target_os = "windows")]
    let _ = truongclips_platform_win::configure_hkcu_daemon_autostart(
        config.daemon.autostart,
        &daemon_bin,
        config.daemon.startup_delay_secs,
    );
    #[cfg(target_os = "macos")]
    {
        // On macOS, `com.truong.clips.app` launches TruongClips.app hidden in the menu bar and
        // spawns `truongclips-daemon` as its child so TCC attributes Screen Recording, Audio,
        // Microphone, and Input Monitoring to `com.truong.clips`. Remove any legacy standalone
        // daemon LaunchAgent so launchd never starts an unattributed daemon outside the app tree.
        let _ = truongclips_platform_mac::configure_launch_agent_autostart(false, &daemon_bin, 0);
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    let _ = (config, daemon_bin);
}

/// Rejects sensitive OS system or user credential directories (defense-in-depth so `output_dir`
/// or `cache_dir` can never be pointed at `~/.ssh`, `~/.aws`, `C:\Windows`, `/etc`, etc.).
fn is_sensitive_system_or_cred_dir(path: &Path) -> bool {
    let norm = strip_win_verbatim_prefix(path);
    let lower = norm
        .to_string_lossy()
        .replace('\\', "/")
        .to_ascii_lowercase();
    for seg in ["/.ssh", "/.aws", "/.gnupg", "/.kube"] {
        if lower.ends_with(seg) || lower.contains(&format!("{seg}/")) {
            return true;
        }
    }
    #[cfg(target_os = "windows")]
    {
        for prefix in [
            "c:/windows",
            "c:/program files",
            "c:/program files (x86)",
            "c:/programdata",
        ] {
            if lower == prefix || lower.starts_with(&format!("{prefix}/")) {
                return true;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for prefix in ["/system", "/etc", "/private/etc", "/usr", "/bin", "/sbin"] {
            if lower == prefix || lower.starts_with(&format!("{prefix}/")) {
                return true;
            }
        }
    }
    false
}

/// Atomically writes `bytes` to a unique sibling temp file created with `create_new(true)` and
/// commits it to `dest` after re-verifying no symlink ancestors or symlink target (closing TOCTOU).
fn write_file_atomic_no_symlink(dest: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write;
    verify_no_symlink_ancestors(dest)?;
    if fs::symlink_metadata(dest).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err("Refusing to overwrite a symlinked file.".into());
    }
    static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    let mut tmp_os = dest.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{seq}.{nanos}.tmp", std::process::id()));
    let tmp_pb = PathBuf::from(tmp_os);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_pb)
        .map_err(|e| e.to_string())?;
    if let Err(err) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        drop(file);
        let _ = fs::remove_file(&tmp_pb);
        return Err(err.to_string());
    }
    drop(file);
    verify_no_symlink_ancestors(dest).inspect_err(|_| {
        let _ = fs::remove_file(&tmp_pb);
    })?;
    if fs::symlink_metadata(dest).is_ok_and(|m| m.file_type().is_symlink()) {
        let _ = fs::remove_file(&tmp_pb);
        return Err("Refusing to overwrite a symlinked file.".into());
    }
    if let Err(err) = fs::rename(&tmp_pb, dest) {
        let _ = fs::remove_file(&tmp_pb);
        return Err(err.to_string());
    }
    Ok(())
}

/// Checks whether `canonical` is an indexed library clip, an export job output, or resides inside
/// `output_dir`, `cache_dir`, or `data_dir/live_snapshots` (while rejecting `data_dir` internals).
fn is_allowed_user_artifact_path(state: &AppState, canonical: &Path) -> Result<bool, String> {
    let canon_data = canonical_data_dir(state);
    let canon_cache = canonical_cache_dir(state);
    let snap_dir = canon_cache.join("live_snapshots");
    let ring_dir = canon_cache.join("ring_buffer");
    if path_is_within_dir(canonical, &snap_dir) || path_is_within_dir(canonical, &ring_dir) {
        return Ok(true);
    }
    if path_is_within_dir(canonical, &canon_data) {
        return Ok(false);
    }
    let cfg = {
        let _lock = state
            .config_lock()
            .lock()
            .map_err(|_| "Config mutex poisoned".to_string())?;
        AppConfig::load_or_default(state.config_path()).unwrap_or_default()
    };
    if let Ok(out_dir) = resolve_path_with_existing_ancestor(&cfg.output_dir) {
        if path_is_within_dir(canonical, &out_dir) {
            return Ok(true);
        }
    }
    if let Some(ref cache_dir) = cfg.buffer.cache_dir {
        if let Ok(resolved_cache) = resolve_path_with_existing_ancestor(cache_dir) {
            if path_is_within_dir(canonical, &resolved_cache) {
                return Ok(true);
            }
        }
    }
    let norm = normalize_clip_path(canonical);
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    if db
        .find_clip_id_by_path(&norm)
        .map_err(|e| e.to_string())?
        .is_some()
    {
        return Ok(true);
    }
    let jobs = db.list_export_jobs().map_err(|e| e.to_string())?;
    let in_exports = jobs.iter().any(|j| {
        let cand = normalize_clip_path(Path::new(&j.output_path));
        if cfg!(target_os = "windows") {
            cand.eq_ignore_ascii_case(&norm)
        } else {
            cand == norm
        }
    });
    Ok(in_exports)
}

#[tauri::command]
pub async fn update_config(
    app: AppHandle,
    state: State<'_, AppState>,
    config: AppConfig,
    preserve_facecam: Option<bool>,
) -> Result<AppConfig, String> {
    config.validate().map_err(|e| e.to_string())?;
    verify_no_symlink_ancestors(&config.output_dir)?;
    let resolved_out = resolve_path_with_existing_ancestor(&config.output_dir)?;
    if fs::symlink_metadata(&resolved_out).is_ok_and(|m| !m.is_dir()) {
        return Err("That path is a file, not a folder.".into());
    }
    let canon_data = canonical_data_dir(&state);
    if is_bare_filesystem_root(&resolved_out)
        || paths_overlap(&resolved_out, &canon_data)
        || is_sensitive_system_or_cred_dir(&resolved_out)
    {
        return Err("Pick a different folder for clips.".into());
    }
    if let Some(ref cache_dir) = config.buffer.cache_dir {
        verify_no_symlink_ancestors(cache_dir)?;
        let resolved_cache = resolve_path_with_existing_ancestor(cache_dir)?;
        if fs::symlink_metadata(&resolved_cache).is_ok_and(|m| !m.is_dir()) {
            return Err("That cache path is a file, not a folder.".into());
        }
        if is_bare_filesystem_root(&resolved_cache)
            || paths_overlap(&resolved_cache, &canon_data)
            || is_sensitive_system_or_cred_dir(&resolved_cache)
        {
            return Err("Pick a different folder for the replay buffer cache.".into());
        }
    }
    let save_app = app.clone();
    let mut cfg_to_save = config;
    let saved = tokio::task::spawn_blocking(move || {
        let st = save_app.state::<AppState>();
        {
            let _lock = st
                .config_lock()
                .lock()
                .map_err(|_| "Config mutex poisoned".to_string())?;
            // Privacy mode, replay enabled toggle, and capture target can be changed outside
            // Settings (hotkey, tray, live view) and saved by the daemon; preserve those values.
            if let Ok(current) = AppConfig::load_or_default(st.config_path()) {
                cfg_to_save.audio.privacy_mode_active = current.audio.privacy_mode_active;
                cfg_to_save.recording.capture_target = current.recording.capture_target;
                cfg_to_save.buffer.enabled = current.buffer.enabled;
                cfg_to_save.last_page = current.last_page;
                cfg_to_save.theme = current.theme;
                cfg_to_save.ai.whisper_model = current.ai.whisper_model;
                if preserve_facecam.unwrap_or(false) {
                    cfg_to_save.facecam = current.facecam;
                }
            }
            cfg_to_save
                .save_atomic(st.config_path())
                .map_err(|e| e.to_string())?;
        }
        let _auto_lock = st
            .autostart_lock()
            .lock()
            .map_err(|_| "Autostart mutex poisoned".to_string())?;
        // Reload the latest persisted config under `config_lock` before writing OS autostart
        // so concurrent `update_config` calls always converge to the final `config.json` state.
        let latest_cfg = {
            let _lock = st
                .config_lock()
                .lock()
                .map_err(|_| "Config mutex poisoned".to_string())?;
            AppConfig::load_or_default(st.config_path()).unwrap_or_else(|_| cfg_to_save.clone())
        };
        sync_daemon_autostart(&latest_cfg);
        Ok::<AppConfig, String>(cfg_to_save)
    })
    .await
    .map_err(|e| e.to_string())??;
    let reload = ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::ReloadConfig,
        std::time::Duration::from_secs(10),
    )
    .await;
    match reload {
        Ok(IpcResponse::Ack { .. }) => {}
        Ok(IpcResponse::Error { message, .. }) => return Err(message),
        _ => return Err("Preferences saved, but the recorder did not confirm them. Check camera status and retry.".into()),
    }
    if !saved.facecam.replay && !saved.facecam.recording {
        confirm_camera_off(state.ipc_endpoint()).await?;
    }
    Ok(saved)
}

#[tauri::command]
pub fn export_portable_config(state: State<'_, AppState>) -> Result<String, String> {
    let _lock = state
        .config_lock()
        .lock()
        .map_err(|_| "Config mutex poisoned".to_string())?;
    let cfg = AppConfig::load_or_default(state.config_path()).map_err(|e| e.to_string())?;
    cfg.export_portable_json().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn import_portable_config(
    app: AppHandle,
    state: State<'_, AppState>,
    raw_json: String,
) -> Result<AppConfig, String> {
    const MAX_PORTABLE_JSON_BYTES: usize = 1024 * 1024;
    if raw_json.len() > MAX_PORTABLE_JSON_BYTES {
        return Err("Backup JSON is too large (max 1 MB).".into());
    }
    let save_app = app.clone();
    let cfg = tokio::task::spawn_blocking(move || {
        let mut cfg = AppConfig::import_portable_json(&raw_json).map_err(|e| e.to_string())?;
        let st = save_app.state::<AppState>();
        {
            let _lock = st
                .config_lock()
                .lock()
                .map_err(|_| "Config mutex poisoned".to_string())?;
            // Preserve machine-local and privacy/security-sensitive fields rather than letting
            // an imported JSON redirect output_dir, unmute a muted mic, disable password-manager
            // auto-pause, silently enable always-on wake-word listening, or enable OS autostart.
            let existing = AppConfig::load_or_default(st.config_path()).unwrap_or_default();
            cfg.output_dir = existing.output_dir;
            cfg.buffer.cache_dir = existing.buffer.cache_dir;
            cfg.facecam = existing.facecam;
            cfg.daemon.autostart = existing.daemon.autostart;
            cfg.daemon.sensitive_window_auto_pause = existing.daemon.sensitive_window_auto_pause;
            cfg.audio.privacy_mode_active = existing.audio.privacy_mode_active;
            cfg.ai.wake_word_enabled = existing.ai.wake_word_enabled;
            cfg.recording.capture_target = existing.recording.capture_target;
            cfg.last_page = existing.last_page;
            if cfg.theme.is_none() {
                cfg.theme = existing.theme;
            }
            cfg.validate().map_err(|e| e.to_string())?;
            cfg.save_atomic(st.config_path())
                .map_err(|e| e.to_string())?;
        }
        // Sync updated `startup_delay_secs` to the OS autostart registration if autostart is active.
        let _auto_lock = st
            .autostart_lock()
            .lock()
            .map_err(|_| "Autostart mutex poisoned".to_string())?;
        let latest_cfg = {
            let _lock = st
                .config_lock()
                .lock()
                .map_err(|_| "Config mutex poisoned".to_string())?;
            AppConfig::load_or_default(st.config_path()).unwrap_or_else(|_| cfg.clone())
        };
        if latest_cfg.daemon.autostart {
            sync_daemon_autostart(&latest_cfg);
        }
        Ok::<AppConfig, String>(cfg)
    })
    .await
    .map_err(|e| e.to_string())??;
    let _ = ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::ReloadConfig,
        std::time::Duration::from_secs(10),
    )
    .await;
    Ok(cfg)
}

#[tauri::command]
pub async fn save_portable_config_file(
    app: AppHandle,
    state: State<'_, AppState>,
    output_path: String,
) -> Result<String, String> {
    let data_dir = state.home_dir().to_path_buf();
    let out_pb = tokio::task::spawn_blocking(move || {
        let out_pb = validate_output_path(&output_path, &["json"], &data_dir)?;
        let st = app.state::<AppState>();
        let payload = {
            let _lock = st
                .config_lock()
                .lock()
                .map_err(|_| "Config mutex poisoned".to_string())?;
            let cfg = AppConfig::load_or_default(st.config_path()).map_err(|e| e.to_string())?;
            cfg.export_portable_json().map_err(|e| e.to_string())?
        };
        if let Some(parent) = out_pb.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        write_file_atomic_no_symlink(&out_pb, payload.as_bytes())?;
        Ok::<PathBuf, String>(out_pb)
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(out_pb.to_string_lossy().into_owned())
}

#[tauri::command]
pub async fn load_portable_config_file(
    app: AppHandle,
    state: State<'_, AppState>,
    input_path: String,
) -> Result<AppConfig, String> {
    const MAX_BACKUP_BYTES: usize = 1024 * 1024;
    let raw_json = tokio::task::spawn_blocking(move || {
        use std::io::Read;
        let canonical = validate_media_input_path(&input_path)?;
        let ext = canonical
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if ext != "json" {
            return Err("Backup file must have a .json extension.".into());
        }
        let mut buf = Vec::new();
        let file = fs::File::open(&canonical).map_err(|e| e.to_string())?;
        file.take((MAX_BACKUP_BYTES + 1) as u64)
            .read_to_end(&mut buf)
            .map_err(|e| e.to_string())?;
        if buf.len() > MAX_BACKUP_BYTES {
            return Err("Backup file is too large (max 1 MB).".into());
        }
        String::from_utf8(buf).map_err(|_| "Backup file is not valid UTF-8 JSON.".to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    import_portable_config(app, state, raw_json).await
}

#[tauri::command]
pub async fn reveal_in_folder(app: AppHandle, path: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let trimmed = path.trim();
        if trimmed.is_empty() || trimmed.starts_with('-') || path.chars().any(|c| c.is_control()) {
            return Err("Invalid path.".into());
        }
        let pb = PathBuf::from(trimmed);
        if !pb.is_absolute()
            || pb.components().any(|c| matches!(c, Component::ParentDir))
            || is_unc_or_network_path(&pb)
            || has_windows_verbatim_or_device_prefix(&pb)
            || has_unsafe_windows_component(&pb)
        {
            return Err("Only local absolute paths can be revealed.".into());
        }
        verify_no_symlink_ancestors(&pb)?;
        let canonical =
            fs::canonicalize(&pb).map_err(|e| format!("File or folder could not be found: {e}"))?;
        if is_unc_or_network_path(&canonical) {
            return Err("Network paths are not allowed.".into());
        }
        let st = app.state::<AppState>();
        if !is_allowed_user_artifact_path(&st, &canonical)? {
            return Err("Only clip, export, or configured recording folders can be opened.".into());
        }
        let clean = strip_win_verbatim_prefix(&canonical);
        let is_file = clean.is_file();

        #[cfg(target_os = "windows")]
        {
            use std::os::windows::process::CommandExt;
            let explorer = std::env::var_os("SystemRoot")
                .or_else(|| std::env::var_os("WINDIR"))
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
                .join("explorer.exe");
            let win_path = clean.to_string_lossy().replace('/', "\\");
            if win_path.contains('"') || win_path.chars().any(char::is_control) {
                return Err("File path contains unsupported characters.".into());
            }
            let mut cmd = Command::new(explorer);
            if is_file {
                // Windows explorer.exe requires `/select,"C:\path with spaces\file.mp4"` —
                // quoting the whole token as `"/select,C:\..."` causes explorer to fall back to Documents.
                cmd.raw_arg(format!("/select,\"{win_path}\""));
            } else {
                cmd.raw_arg(format!("\"{win_path}\""));
            }
            cmd.stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Couldn't open File Explorer: {e}"))?;
            Ok(())
        }
        #[cfg(target_os = "macos")]
        {
            // Never pass a macOS bundle directory (.app, .pkg, .workflow, .scptd, etc.) to `open`
            // without `-R`, which would execute the bundle instead of revealing it in Finder.
            let is_bundle = clean.extension().and_then(|e| e.to_str()).is_some_and(|e| {
                matches!(
                    e.to_ascii_lowercase().as_str(),
                    "app" | "pkg" | "workflow" | "scptd" | "action" | "bundle" | "command"
                )
            });
            let mut cmd = Command::new("/usr/bin/open");
            if is_file || is_bundle {
                cmd.arg("-R");
            } else {
                cmd.args(["-a", "Finder"]);
            }
            cmd.arg("--")
                .arg(&clean)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .map_err(|e| format!("Couldn't open Finder: {e}"))?;
            Ok(())
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = (clean, is_file);
            Err("Reveal in folder is only supported on Windows and macOS.".into())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Debug, Clone, Serialize)]
pub struct MissingClipsReport {
    pub missing_cameras: usize,
    pub missing_count: usize,
    pub missing_clip_ids: Vec<String>,
    pub sample_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelinkMatchItem {
    pub clip_id: String,
    pub label: String,
    pub old_path: String,
    pub new_path: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelinkPreview {
    pub incomplete_pairs: usize,
    pub folder_path: String,
    pub total_missing: usize,
    pub matched_count: usize,
    pub sample_matches: Vec<RelinkMatchItem>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RelinkResult {
    pub relinked_count: usize,
    pub still_missing_count: usize,
}

fn validate_relink_folder(folder_path: &str, canon_data: &Path) -> Result<PathBuf, String> {
    let raw_pb = PathBuf::from(folder_path.trim());
    if folder_path.trim().is_empty()
        || folder_path.chars().any(|c| c.is_control())
        || !raw_pb.is_absolute()
        || raw_pb
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        || is_unc_or_network_path(&raw_pb)
        || has_windows_verbatim_or_device_prefix(&raw_pb)
        || has_unsafe_windows_component(&raw_pb)
        || is_bare_filesystem_root(&raw_pb)
    {
        return Err("Choose a local folder on this computer or external drive.".into());
    }
    verify_no_symlink_ancestors(&raw_pb)?;
    let canonical =
        fs::canonicalize(&raw_pb).map_err(|_| format!("Folder not found: {folder_path}"))?;
    if is_unc_or_network_path(&canonical) {
        return Err("Refusing to relink from a mapped network/UNC folder.".into());
    }
    let root = strip_win_verbatim_prefix(&canonical);
    if !root.is_dir()
        || is_bare_filesystem_root(&root)
        || path_is_within_dir(&root, canon_data)
        || is_sensitive_system_or_cred_dir(&root)
    {
        return Err(format!("Cannot relink from this folder: {folder_path}"));
    }
    Ok(root)
}

fn camera_missing(clip: &ClipRecord) -> bool {
    if !clip.health_json.contains("\"facecam\"") {
        return false;
    }
    let Some(track) = truongclips_core::facecam::FacecamTrack::from_health(&clip.health_json)
    else {
        return false;
    };
    track.path(Path::new(&clip.file_path)).is_none_or(|p| {
        !fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() == track.bytes)
    })
}

fn paired_relink_valid(clip: &ClipRecord, new_path: &Path) -> bool {
    let mut moved = clip.clone();
    moved.file_path = normalize_clip_path(new_path);
    validate_media_input_path(&moved.file_path).is_ok()
        && (clip.file_size_bytes <= 0
            || fs::metadata(new_path).is_ok_and(|m| m.len() == clip.file_size_bytes as u64))
        && matches!(verified_camera(&moved), Ok(Some(_)))
}

fn find_missing_clips_sync(clips: Vec<ClipRecord>) -> Vec<ClipRecord> {
    clips
        .into_iter()
        .filter(|clip| {
            let p = Path::new(&clip.file_path);
            !fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
                || camera_missing(clip)
        })
        .collect()
}

fn match_missing_clips_in_folder(
    missing: &[ClipRecord],
    root: &Path,
    canon_data: &Path,
    cancel: &std::sync::atomic::AtomicBool,
) -> (Vec<(ClipRecord, PathBuf)>, usize) {
    let video_files = collect_video_files(root, canon_data, Some(cancel));
    let mut by_name: std::collections::HashMap<String, Vec<(PathBuf, u64)>> =
        std::collections::HashMap::new();
    for path in video_files {
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let size = fs::metadata(&path).map_or(0, |m| m.len());
        by_name
            .entry(fname.to_ascii_lowercase())
            .or_default()
            .push((path, size));
    }

    let mut used_targets = std::collections::HashSet::new();
    let mut matched = Vec::new();
    let mut incomplete = 0;
    for clip in missing {
        let Some(fname) = Path::new(&clip.file_path)
            .file_name()
            .and_then(|n| n.to_str())
        else {
            continue;
        };
        let Some(candidates) = by_name.get(&fname.to_ascii_lowercase()) else {
            continue;
        };
        if truongclips_core::facecam::FacecamTrack::from_health(&clip.health_json).is_some() {
            // Match a complete pair even when multiple gameplay files share
            // the same name. A missing or ambiguous pair stays retryable.
            let mut complete = candidates
                .iter()
                .filter(|(p, _)| !used_targets.contains(p) && paired_relink_valid(clip, p));
            match (complete.next(), complete.next()) {
                (Some((path, _)), None) => {
                    used_targets.insert(path.clone());
                    matched.push((clip.clone(), path.clone()));
                }
                _ => incomplete += 1,
            }
            continue;
        }
        let exact_size = if clip.file_size_bytes > 0 {
            let want = clip.file_size_bytes as u64;
            let sized: Vec<&(PathBuf, u64)> = candidates
                .iter()
                .filter(|(p, sz)| *sz == want && !used_targets.contains(p))
                .collect();
            if sized.len() == 1 {
                Some(sized[0].0.clone())
            } else {
                None
            }
        } else {
            None
        };
        let chosen = exact_size.or_else(|| {
            let unused: Vec<&(PathBuf, u64)> = candidates
                .iter()
                .filter(|(p, _)| !used_targets.contains(p))
                .collect();
            if unused.len() == 1 {
                Some(unused[0].0.clone())
            } else {
                None
            }
        });
        if let Some(new_pb) = chosen {
            used_targets.insert(new_pb.clone());
            matched.push((clip.clone(), new_pb));
        }
    }
    (matched, incomplete)
}

#[tauri::command]
pub async fn check_missing_clips(
    background: Option<bool>,
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<MissingClipsReport, String> {
    if state.is_quiescing_or_shutting_down() {
        return Ok(MissingClipsReport {
            missing_count: 0,
            missing_cameras: 0,
            missing_clip_ids: Vec::new(),
            sample_paths: Vec::new(),
        });
    }
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        let st = app_clone.state::<AppState>();
        // Drop the database lock between pages, before touching any drive.
        // An explicit relink check can finish even if an editor is open.
        let mut report = MissingClipsReport {
            missing_count: 0,
            missing_cameras: 0,
            missing_clip_ids: Vec::new(),
            sample_paths: Vec::new(),
        };
        let mut before: Option<(i64, String)> = None;
        const PAGE: u32 = 64;
        loop {
            if st.is_quiescing_or_shutting_down()
                || (background.unwrap_or(false) && st.playback.is_editing())
            {
                return Err("Library check interrupted.".to_string());
            }
            let clips = st
                .db()
                .lock()
                .map_err(|_| "DB poisoned".to_string())?
                .active_clip_page(before.as_ref().map(|(at, id)| (*at, id.as_str())), PAGE)
                .map_err(|e| e.to_string())?;
            let complete = clips.len() < PAGE as usize;
            before = clips.last().map(|last| (last.created_at, last.id.clone()));
            for clip in clips {
                let camera = camera_missing(&clip);
                if !camera
                    && fs::symlink_metadata(&clip.file_path)
                        .is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
                {
                    continue;
                }
                if report.sample_paths.len() < 5 {
                    report.sample_paths.push(clip.file_path);
                }
                report.missing_clip_ids.push(clip.id);
                report.missing_cameras += usize::from(camera);
            }
            if complete {
                break;
            }
        }
        report.missing_count = report.missing_clip_ids.len();
        Ok(report)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn preview_relink_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_path: String,
) -> Result<RelinkPreview, String> {
    let canon_data = canonical_data_dir(&state);
    let root = validate_relink_folder(&folder_path, &canon_data)?;
    let cancel_flag = state.cancel_flag();
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        let st = app_clone.state::<AppState>();
        let clips = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            db.list_clips(false).map_err(|e| e.to_string())?
        };
        let missing = find_missing_clips_sync(clips);
        let total_missing = missing.len();
        let (matched, incomplete_pairs) =
            match_missing_clips_in_folder(&missing, &root, &canon_data, &cancel_flag);
        let sample_matches = matched
            .iter()
            .take(12)
            .map(|(clip, new_pb)| RelinkMatchItem {
                clip_id: clip.id.clone(),
                label: clip
                    .title
                    .as_deref()
                    .map(str::trim)
                    .filter(|t| !t.is_empty())
                    .unwrap_or(&clip.game_name)
                    .to_string(),
                old_path: clip.file_path.clone(),
                new_path: normalize_clip_path(new_pb),
            })
            .collect();
        Ok(RelinkPreview {
            folder_path: root.to_string_lossy().into_owned(),
            total_missing,
            matched_count: matched.len(),
            incomplete_pairs,
            sample_matches,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn apply_relink_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_path: String,
) -> Result<RelinkResult, String> {
    let _bg_guard = state.try_lock_bg_op()?;
    let canon_data = canonical_data_dir(&state);
    let root = validate_relink_folder(&folder_path, &canon_data)?;
    let cancel_flag = state.cancel_flag();
    let app_clone = app.clone();
    tokio::task::spawn_blocking(move || {
        let st = app_clone.state::<AppState>();
        let clips = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            db.list_clips(false).map_err(|e| e.to_string())?
        };
        let missing = find_missing_clips_sync(clips);
        let total_missing = missing.len();
        let (matched, _) =
            match_missing_clips_in_folder(&missing, &root, &canon_data, &cancel_flag);
        let drive_uuid = platform_detector()
            .resolve_volume_for_path(&root)
            .ok()
            .flatten()
            .map(|v| v.drive_uuid);

        let mut relinked_count = 0usize;
        {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            for (clip, new_pb) in matched {
                let Ok(_clip_guard) = st.try_lock_clip_op(&clip.id) else {
                    continue;
                };
                if !db.get_clip(&clip.id).is_ok_and(|current| {
                    current.is_some_and(|c| {
                        c.deleted_at.is_none()
                            && c.file_path == clip.file_path
                            && c.health_json == clip.health_json
                    })
                }) {
                    continue;
                }
                let norm = normalize_clip_path(&new_pb);
                if db
                    .update_clip_path(&clip.id, &norm, drive_uuid.as_deref())
                    .unwrap_or(false)
                {
                    relinked_count += 1;
                    st.playback.revoke(&clip.id);
                }
            }
        }
        Ok(RelinkResult {
            relinked_count,
            still_missing_count: total_missing.saturating_sub(relinked_count),
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn list_clips(
    state: State<'_, AppState>,
    include_deleted: Option<bool>,
    before: Option<(i64, String)>,
    page_size: Option<u32>,
) -> Result<Vec<ClipRecord>, String> {
    let db = state
        .db()
        .lock()
        .map_err(|_| "Database mutex poisoned".to_string())?;
    if let (Some(size), false) = (page_size, include_deleted.unwrap_or(false)) {
        return db
            .active_clip_page(before.as_ref().map(|(at, id)| (*at, id.as_str())), size)
            .map_err(|e| e.to_string());
    }
    db.list_clips(include_deleted.unwrap_or(false))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_trashed_clips(state: State<'_, AppState>) -> Result<Vec<ClipRecord>, String> {
    let db = state
        .db()
        .lock()
        .map_err(|_| "Database mutex poisoned".to_string())?;
    db.list_trashed_clips().map_err(|e| e.to_string())
}

/// Imports an existing NVIDIA ShadowPlay / video folder in place (zero copying).
#[tauri::command]
pub async fn import_folder(
    app: AppHandle,
    state: State<'_, AppState>,
    folder_path: String,
) -> Result<ImportFolderResult, String> {
    let _bg_guard = state.try_lock_bg_op()?;
    let raw_pb = PathBuf::from(folder_path.trim());
    if folder_path.trim().is_empty()
        || folder_path.chars().any(|c| c.is_control())
        || !raw_pb.is_absolute()
        || raw_pb
            .components()
            .any(|c| matches!(c, Component::ParentDir))
        || is_unc_or_network_path(&raw_pb)
        || has_windows_verbatim_or_device_prefix(&raw_pb)
        || has_unsafe_windows_component(&raw_pb)
        || is_bare_filesystem_root(&raw_pb)
    {
        return Err("Refusing to import a relative, unsafe, network UNC, or root path.".into());
    }
    verify_no_symlink_ancestors(&raw_pb)?;
    let canonical =
        fs::canonicalize(&raw_pb).map_err(|_| format!("Folder not found: {folder_path}"))?;
    if is_unc_or_network_path(&canonical) {
        return Err("Refusing to import a mapped network/UNC folder.".into());
    }
    let root = strip_win_verbatim_prefix(&canonical);
    let canon_data = canonical_data_dir(&state);
    if !root.is_dir() || is_bare_filesystem_root(&root) || path_is_within_dir(&root, &canon_data) {
        return Err(format!("Not a folder: {folder_path}"));
    }

    let skip_data_dir = canon_data.clone();
    let cancel_flag = state.cancel_flag();
    // Clips already in the library are skipped before probing, so adding the same big folder
    // again is quick instead of re-reading every file.
    let known_paths = {
        let db = state
            .db()
            .lock()
            .map_err(|_| "Database mutex poisoned".to_string())?;
        db.all_clip_path_keys().map_err(|e| e.to_string())?
    };
    let (probed_clips, already_known) = tokio::task::spawn_blocking(move || {
        let video_files = collect_video_files(&root, &skip_data_dir, Some(&cancel_flag));
        if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
            return Err(
                "TruongClips is closing or updating. Try again after it restarts.".to_string(),
            );
        }
        let detector = platform_detector();
        let mut results = Vec::with_capacity(video_files.len());
        let mut already_known = 0usize;
        for path in video_files {
            if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err(
                    "TruongClips is closing or updating. Try again after it restarts.".to_string(),
                );
            }
            // Re-verify each discovered file immediately before probing/scoping to defeat
            // symlink/junction swaps between directory walk and asset-scope registration.
            if verify_no_symlink_ancestors(&path).is_err() {
                continue;
            }
            let Ok(sym_meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if !sym_meta.is_file() || sym_meta.file_type().is_symlink() {
                continue;
            }
            let Ok(canon) = fs::canonicalize(&path) else {
                continue;
            };
            if is_unc_or_network_path(&canon) {
                continue;
            }
            let stripped = strip_win_verbatim_prefix(&canon);
            let ext_ok = stripped
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|ext| {
                    matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "mp4" | "mkv" | "mov" | "webm"
                    )
                });
            if !ext_ok
                || !path_is_within_dir(&stripped, &root)
                || path_is_within_dir(&stripped, &skip_data_dir)
            {
                continue;
            }
            let file_path = normalize_clip_path(&stripped);
            if known_paths.contains(&truongclips_core::db::clip_path_key(&file_path)) {
                already_known += 1;
                continue;
            }
            let game_name = stripped
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str())
                .unwrap_or("Desktop")
                .to_string();

            let drive_uuid = detector
                .resolve_volume_for_path(&stripped)
                .ok()
                .flatten()
                .map(|v| v.drive_uuid);

            let probed =
                truongclips_media::probe_clip_cancellable(&stripped, Some(&cancel_flag)).ok();
            if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err(
                    "TruongClips is closing or updating. Try again after it restarts.".to_string(),
                );
            }
            let meta = fs::symlink_metadata(&stripped).ok();
            let file_size_bytes = meta.as_ref().map_or(0, |m| m.len() as i64);
            let created_at = meta
                .and_then(|m| m.modified().ok())
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or_else(|| Utc::now().timestamp(), |d| d.as_secs() as i64);

            results.push(NewClip {
                file_path,
                drive_uuid,
                game_name,
                session_id: Some(format!("import-{}", created_at / 14_400)),
                created_at,
                duration_ms: probed.as_ref().map_or(0, |p| p.duration_ms),
                width: probed.as_ref().map_or(1920, |p| p.width),
                height: probed.as_ref().map_or(1080, |p| p.height),
                fps: probed.as_ref().map_or(60.0, |p| p.fps),
                codec: probed
                    .as_ref()
                    .map_or_else(|| "h264".into(), |p| p.codec.clone()),
                is_hdr: probed.as_ref().is_some_and(|p| p.is_hdr),
                file_size_bytes,
                tracks_json: probed
                    .as_ref()
                    .and_then(|p| serde_json::to_string(&p.tracks).ok())
                    .unwrap_or_else(|| "[]".into()),
                health_json: r#"{"dropped_frames":0,"avg_fps":60.0,"warnings":[]}"#.into(),
            });
        }
        Ok::<(Vec<NewClip>, usize), String>((results, already_known))
    })
    .await
    .map_err(|e| e.to_string())??;

    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }

    let new_found = probed_clips.len();
    let db_app = app.clone();
    let imported = tokio::task::spawn_blocking(move || {
        let st = db_app.state::<AppState>();
        if st.is_quiescing_or_shutting_down() {
            return Err(
                "TruongClips is closing or updating. Try again after it restarts.".to_string(),
            );
        }
        let db = st
            .db()
            .lock()
            .map_err(|_| "Database mutex poisoned".to_string())?;
        db.insert_clips_batch(&probed_clips)
            .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    let skipped_existing = already_known + new_found.saturating_sub(imported);
    let scanned = new_found + already_known;

    Ok(ImportFolderResult {
        scanned,
        imported,
        skipped_existing,
    })
}

fn collect_video_files(
    root: &Path,
    skip_data_dir: &Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Vec<PathBuf> {
    const MAX_DEPTH: usize = 8;
    const MAX_FILES: usize = 50_000;
    let mut out = Vec::new();
    let mut stack = vec![(root.to_path_buf(), 0usize)];
    while let Some((dir, depth)) = stack.pop() {
        if out.len() >= MAX_FILES
            || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
        {
            break;
        }
        if path_is_within_dir(&dir, skip_data_dir)
            || dir.components().any(|c| {
                c.as_os_str()
                    .eq_ignore_ascii_case(truongclips_core::facecam::CAMERA_FOLDER)
            })
        {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= MAX_FILES
                || cancel.is_some_and(|c| c.load(std::sync::atomic::Ordering::Acquire))
            {
                break;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let path = entry.path();
            if ft.is_dir() {
                let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if depth < MAX_DEPTH && !name.starts_with('.') {
                    stack.push((path, depth + 1));
                }
            } else if ft.is_file() {
                if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
                    if matches!(
                        ext.to_ascii_lowercase().as_str(),
                        "mp4" | "mkv" | "mov" | "webm"
                    ) {
                        out.push(path);
                    }
                }
            }
        }
    }
    out
}

#[tauri::command]
pub fn mark_clip_watched(state: State<'_, AppState>, clip_id: String) -> Result<bool, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.mark_clip_watched(&clip_id, Utc::now().timestamp())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn toggle_favorite(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<bool, String> {
    let fav = {
        let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
        db.toggle_favorite(&clip_id).map_err(|e| e.to_string())?
    };
    if window.label() != "main" {
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.emit("clips-updated", ());
        }
    }
    Ok(fav)
}

#[tauri::command]
pub async fn set_cover_frame(
    revision: String,
    state: State<'_, AppState>,
    clip_id: String,
    cover_frame_ms: i64,
) -> Result<bool, String> {
    verify_edit_revision(&state, &clip_id, &revision)?;
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.set_cover_frame(&clip_id, cover_frame_ms)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rename_clip(
    app: AppHandle,
    window: tauri::WebviewWindow,
    state: State<'_, AppState>,
    clip_id: String,
    title: Option<String>,
) -> Result<bool, String> {
    let ok = {
        let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
        db.rename_clip(&clip_id, title.as_deref())
            .map_err(|e| e.to_string())?
    };
    if ok && window.label() != "main" {
        if let Some(main) = app.get_webview_window("main") {
            let _ = main.emit("clips-updated", ());
        }
    }
    Ok(ok)
}

#[tauri::command]
pub fn soft_delete_clip(state: State<'_, AppState>, clip_id: String) -> Result<bool, String> {
    let _guard = state.try_lock_clip_op(&clip_id)?;
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    let deleted = db
        .soft_delete_clip(&clip_id, Utc::now().timestamp())
        .map_err(|e| e.to_string())?;
    if deleted {
        state.playback.revoke(&clip_id);
    }
    Ok(deleted)
}

#[tauri::command]
pub async fn trash_clips(
    state: State<'_, AppState>,
    ids: Vec<String>,
) -> Result<Vec<String>, String> {
    // Do not move a clip out from under an in-progress trim or export.
    let mut guards = Vec::new();
    let mut available = Vec::new();
    for id in ids {
        if let Ok(guard) = state.try_lock_clip_op(&id) {
            guards.push(guard);
            available.push(id);
        }
    }
    let changed = state
        .db()
        .lock()
        .map_err(|_| "Library busy")?
        .trash_clips(&available, Utc::now().timestamp())
        .map_err(|e| e.to_string())?;
    for id in &changed {
        state.playback.revoke(id);
    }
    Ok(changed)
}

#[tauri::command]
pub fn restore_clip(state: State<'_, AppState>, clip_id: String) -> Result<bool, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.restore_clip(&clip_id).map_err(|e| e.to_string())
}

// Check both members before deleting either one. On Windows hold a DELETE
// handle through the unlink. A player with a sharing lock fails this check
// before the other member is touched.
fn check_media_for_removal(path: &Path, expected: Option<u64>) -> Result<Option<fs::File>, String> {
    check_removal_path(path)?;
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("Can't check {}. {e}", path.display())),
        Ok(meta) => meta,
    };
    if !meta.is_file() || expected.is_some_and(|size| size != meta.len()) {
        return Err(
            "A video changed outside TruongClips. It was kept. Check the file before retrying."
                .into(),
        );
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        const DELETE: u32 = 0x0001_0000;
        fs::OpenOptions::new()
            .access_mode(DELETE)
            .open(path)
            .map(Some)
            .map_err(|e| {
                format!(
                    "Can't delete {}. Close any app using it and retry. {e}",
                    path.display()
                )
            })
    }
    #[cfg(not(windows))]
    Ok(None)
}

pub(crate) fn remove_clip_files(clip: &ClipRecord, keep_camera: bool) -> Result<(), String> {
    let path = Path::new(&clip.file_path);
    let size = (clip.file_size_bytes > 0).then_some(clip.file_size_bytes as u64);
    let _game = check_media_for_removal(path, size)?;
    if !path.parent().is_some_and(Path::is_dir) {
        return Err("Clip folder unavailable. Reconnect the drive and retry.".into());
    }
    if !keep_camera {
        remove_camera_file(clip)?;
    }
    remove_regular_file_if_exists(path)
}

fn check_removal_path(path: &Path) -> Result<(), String> {
    if !path.is_absolute()
        || path.components().any(|c| matches!(c, Component::ParentDir))
        || is_unc_or_network_path(path)
        || has_windows_verbatim_or_device_prefix(path)
        || has_unsafe_windows_component(path)
    {
        return Err(format!(
            "Refusing to delete unsafe, relative, or network path: {}",
            path.display()
        ));
    }
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "mp4" | "mkv" | "mov" | "webm") {
        return Err(format!(
            "Refusing to delete non-media file: {}",
            path.display()
        ));
    }
    verify_no_symlink_ancestors(path)?;
    let _ = resolve_path_with_existing_ancestor(path)?;
    Ok(())
}
fn remove_regular_file_if_exists(path: &Path) -> Result<(), String> {
    check_removal_path(path)?;
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(format!(
            "Refusing to delete symlink target: {}",
            path.display()
        )),
        Ok(meta) if meta.is_file() => fs::remove_file(path)
            .map_err(|e| format!("Failed to delete file {}: {e}", path.display())),
        Ok(_) => Err("Expected a video file. Nothing was removed.".into()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("Failed to inspect file {}: {e}", path.display())),
    }
}

fn clip_thumb_dir(data_dir: &Path, clip_id: &str) -> Option<PathBuf> {
    let safe_id: String = clip_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe_id.is_empty() {
        return None;
    }
    Some(data_dir.join("previews").join("thumbs").join(safe_id))
}

fn clip_audio_stems_dir(data_dir: &Path, clip_id: &str) -> Option<PathBuf> {
    let safe_id: String = clip_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if safe_id.is_empty() {
        return None;
    }
    Some(data_dir.join("previews").join("audio_stems").join(safe_id))
}

/// Removes the cached library stills and audio preview stems of a clip that is gone for good.
pub fn remove_clip_thumbnails(data_dir: &Path, clip_id: &str) {
    if let Some(dir) = clip_audio_stems_dir(data_dir, clip_id) {
        truongclips_media::ffmpeg::discard_editor_input(&dir);
    }
    for dir in [
        clip_thumb_dir(data_dir, clip_id),
        clip_audio_stems_dir(data_dir, clip_id),
    ]
    .into_iter()
    .flatten()
    {
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink()) {
            let _ = fs::remove_dir_all(dir);
        }
    }
}

/// Returns the path of a small JPEG still for the clip's card in the library, making it once
/// and reusing it after that. A grid of stills costs far less memory and CPU than a grid of
/// video players, and still shows a picture for clips the app's player cannot decode.
/// A clip's still is named after its size and cover frame, so a trim or a new cover makes a new one.
fn clip_thumb_name(clip: &ClipRecord) -> String {
    let cover = clip.cover_frame_ms.filter(|ms| *ms > 0);
    format!(
        "{}_{}.jpg",
        clip.file_size_bytes,
        cover.map_or_else(|| "auto".to_string(), |ms| ms.to_string())
    )
}

#[tauri::command]
pub async fn clip_thumbnail(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<Option<String>, String> {
    if state.is_quiescing_or_shutting_down() {
        return Ok(None);
    }
    // A still that already exists comes back straight away instead of queueing behind new ones.
    let lookup_app = app.clone();
    let lookup_id = clip_id.clone();
    let cached = tokio::task::spawn_blocking(move || -> Option<String> {
        let st = lookup_app.state::<AppState>();
        let clip = st.db().lock().ok()?.get_clip(&lookup_id).ok()??;
        let out = clip_thumb_dir(&canonical_cache_dir(&st), &clip.id)?.join(clip_thumb_name(&clip));
        fs::metadata(&out)
            .is_ok_and(|m| m.is_file() && m.len() > 0)
            .then(|| out.to_string_lossy().into_owned())
    })
    .await
    .ok()
    .flatten();
    if cached.is_some() {
        return Ok(cached);
    }
    // At most two FFmpeg stills at once, so opening a big library never floods the CPU.
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    let _permit = GATE
        .get_or_init(|| tokio::sync::Semaphore::new(2))
        .acquire()
        .await
        .map_err(|e| e.to_string())?;
    let cancel_flag = state.cancel_flag();
    tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let clip = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            match db.get_clip(&clip_id).map_err(|e| e.to_string())? {
                Some(c) => c,
                None => return Ok(None),
            }
        };
        // The canonical folder, because that is the one the viewer is allowed to load from.
        let Some(dir) = clip_thumb_dir(&canonical_cache_dir(&st), &clip.id) else {
            return Ok(None);
        };
        let cover = clip.cover_frame_ms.filter(|ms| *ms > 0);
        let name = clip_thumb_name(&clip);
        let out = dir.join(&name);
        if fs::metadata(&out).is_ok_and(|m| m.is_file() && m.len() > 0) {
            return Ok(Some(out.to_string_lossy().into_owned()));
        }
        let Ok(input) = validate_media_input_path(&clip.file_path) else {
            return Ok(None);
        };
        if !input.is_file() {
            return Ok(None);
        }
        if fs::symlink_metadata(&dir).is_ok_and(|m| m.file_type().is_symlink()) {
            return Ok(None);
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        // Skip the first moments, which are often a black or half-drawn frame.
        let ts = cover.unwrap_or_else(|| (clip.duration_ms / 4).clamp(0, 3000));
        truongclips_media::extract_thumbnail_cancellable(&input, ts, &out, 480, Some(&cancel_flag))
            .map_err(|e| e.to_string())?;
        // Drop stills of older versions of this clip (before a trim or a new cover).
        if let Ok(entries) = fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry
                    .file_type()
                    .is_ok_and(|ft| ft.is_file() && !ft.is_symlink())
                    && entry.file_name().to_string_lossy() != name.as_str()
                {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
        Ok(Some(out.to_string_lossy().into_owned()))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn permanently_delete_clip(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_id: String,
    delete_file_on_disk: Option<bool>,
) -> Result<bool, String> {
    let _clip_guard = state.try_lock_clip_op(&clip_id)?;
    let delete_disk = delete_file_on_disk.unwrap_or(false);

    // Atomically verify `deleted_at IS NOT NULL`, delete DB row + FTS, and unlink off the Tokio runtime.
    tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let deleted = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            db.permanently_delete_trashed_clip(&clip_id, |clip, keep_camera| {
                if delete_disk {
                    remove_clip_files(clip, keep_camera)
                } else {
                    Ok(())
                }
            })
            .map_err(|e| e.to_string())?
        };
        if deleted {
            remove_clip_thumbnails(st.cache_dir(), &clip_id);
        }
        Ok(deleted)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn empty_trash(
    app: AppHandle,
    delete_files_on_disk: Option<bool>,
) -> Result<usize, String> {
    let delete_disk = delete_files_on_disk.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let trashed = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            db.list_trashed_clips().map_err(|e| e.to_string())?
        };
        let mut removed = 0usize;
        let mut errors = Vec::new();
        for clip in trashed {
            let Ok(_clip_guard) = st.try_lock_clip_op(&clip.id) else {
                errors.push(format!(
                    "{} is busy exporting or saving, so it was skipped.",
                    clip.game_name
                ));
                continue;
            };
            let deleted = {
                let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
                match db.permanently_delete_trashed_clip(&clip.id, |row, keep_camera| {
                    if delete_disk {
                        remove_clip_files(row, keep_camera)
                    } else {
                        Ok(())
                    }
                }) {
                    Ok(v) => v,
                    Err(e) => {
                        errors.push(e.to_string());
                        continue;
                    }
                }
            };
            if deleted {
                removed += 1;
                remove_clip_thumbnails(st.cache_dir(), &clip.id);
            }
        }

        if !errors.is_empty() {
            return Err(format!(
                "Removed {removed} clip(s). {} couldn't be removed: {}",
                errors.len(),
                errors[0]
            ));
        }
        Ok(removed)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn search_library(
    state: State<'_, AppState>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<LibrarySearchHit>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.search_fts(&query, limit.unwrap_or(50))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_collections(state: State<'_, AppState>) -> Result<Vec<CollectionRecord>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_collections().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn create_collection(
    state: State<'_, AppState>,
    name: String,
) -> Result<CollectionRecord, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.create_collection(&name, Utc::now().timestamp())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_clip_to_collection(
    state: State<'_, AppState>,
    collection_id: String,
    clip_id: String,
) -> Result<(), String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.add_clip_to_collection(&collection_id, &clip_id, Utc::now().timestamp())
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn rename_collection(
    state: State<'_, AppState>,
    collection_id: String,
    name: String,
) -> Result<(), String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.rename_collection(&collection_id, &name)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_collection(state: State<'_, AppState>, collection_id: String) -> Result<(), String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.delete_collection(&collection_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn remove_clip_from_collection(
    state: State<'_, AppState>,
    collection_id: String,
    clip_id: String,
) -> Result<(), String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.remove_clip_from_collection(&collection_id, &clip_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_collection_clip_ids(
    state: State<'_, AppState>,
    collection_id: String,
) -> Result<Vec<String>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_collection_clip_ids(&collection_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_clip_collection_ids(
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<Vec<String>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_clip_collection_ids(&clip_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_tags(state: State<'_, AppState>) -> Result<Vec<TagRecord>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_tags().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn upsert_tag(
    state: State<'_, AppState>,
    name: String,
    tag_type: String,
) -> Result<TagRecord, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.upsert_tag(&name, &tag_type).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn tag_clip(state: State<'_, AppState>, clip_id: String, tag_id: String) -> Result<(), String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.tag_clip(&clip_id, &tag_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn untag_clip(
    state: State<'_, AppState>,
    clip_id: String,
    tag_id: String,
) -> Result<(), String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.untag_clip(&clip_id, &tag_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_clip_tags(
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<Vec<TagRecord>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_clip_tags(&clip_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn storage_breakdown(state: State<'_, AppState>) -> Result<Vec<StorageBreakdownEntry>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.storage_breakdown().map_err(|e| e.to_string())
}

#[tauri::command]
pub fn list_cleanup_candidates(
    state: State<'_, AppState>,
    older_than_days: u32,
) -> Result<Vec<ClipRecord>, String> {
    let cutoff = Utc::now().timestamp() - i64::from(older_than_days) * 86_400;
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_cleanup_candidates(cutoff)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_clip_edit(
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<Option<ClipEditRecord>, String> {
    state
        .db()
        .lock()
        .map_err(|_| "DB poisoned".to_string())?
        .get_clip_edit(&clip_id)
        .map_err(|e| e.to_string())
}

fn verify_edit_revision(state: &AppState, id: &str, revision: &str) -> Result<String, String> {
    verified_edit_source(state, id, revision).map(|(clip, _)| clip.file_path)
}

fn verified_edit_source(
    state: &AppState,
    id: &str,
    revision: &str,
) -> Result<(ClipRecord, PathBuf), String> {
    let clip = active_clip(state, id)?;
    let path = validate_media_input_path(&clip.file_path)?;
    if path_is_within_dir(&path, &canonical_data_dir(state)) {
        return Err("Invalid clip folder.".into());
    }
    let identity = truongclips_core::media_revision::at(&path).map_err(|e| e.to_string())?;
    if identity != revision {
        return Err("The file changed. Reopen the clip before saving.".into());
    }
    Ok((clip, path))
}

#[tauri::command]
pub async fn save_clip_edit(
    state: State<'_, AppState>,
    clip_id: String,
    edit: ClipEditPayload,
    revision: String,
    segments: Option<Vec<CaptionSegment>>,
) -> Result<ClipEditRecord, String> {
    let record = ClipEditRecord {
        clip_id,
        trim_start_ms: edit.trim_start_ms,
        trim_end_ms: edit.trim_end_ms,
        middle_cuts_json: serde_json::to_string(&edit.middle_cuts).map_err(|e| e.to_string())?,
        track_settings_json: serde_json::to_string(&serde_json::json!({
            "tracks": edit.tracks,
            "auto_normalize_lufs": edit.auto_normalize_lufs,
            "ducking": edit.ducking,
            "hdr_to_sdr": edit.hdr_to_sdr,
            "burn_captions": edit.burn_captions,
            "caption_font": edit.caption_font,
            "caption_style": edit.caption_style,
            "facecam": edit.facecam,
        }))
        .map_err(|e| e.to_string())?,
        crop_json: serde_json::to_string(&edit.crop).map_err(|e| e.to_string())?,
        updated_at: Utc::now().timestamp(),
    };
    let path = verify_edit_revision(&state, &record.clip_id, &revision)?;
    let transcript = segments
        .map(|s| make_transcript(record.clip_id.clone(), s))
        .transpose()?;
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.save_edit_snapshot(&record.clip_id, &path, Some(&record), transcript.as_ref())
        .map_err(|e| e.to_string())?;
    Ok(record)
}

#[tauri::command]
pub fn list_bookmarks(
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<Vec<BookmarkRecord>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_bookmarks(&clip_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub fn add_bookmark(
    state: State<'_, AppState>,
    clip_id: String,
    timestamp_ms: i64,
    note: String,
    source: Option<String>,
) -> Result<BookmarkRecord, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.add_bookmark(
        &clip_id,
        timestamp_ms,
        &note,
        source.as_deref().unwrap_or("manual"),
    )
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn delete_bookmark(state: State<'_, AppState>, bookmark_id: String) -> Result<bool, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.delete_bookmark(&bookmark_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn grab_frame(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_id: String,
    revision: String,
    timestamp_ms: i64,
    output_path: String,
) -> Result<String, String> {
    let _bg_guard = state.try_lock_bg_op()?;
    let cancel_flag = state.cancel_flag();
    let out_for_ret = output_path.clone();
    tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let (_, input) = verified_edit_source(&st, &clip_id, &revision)?;
        let output =
            validate_output_path(&output_path, &["png", "webp", "jpg", "jpeg"], st.home_dir())?;
        truongclips_media::extract_frame_grab_cancellable(
            &input,
            timestamp_ms,
            &output,
            Some(&cancel_flag),
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(out_for_ret)
}

fn should_fallback_to_x264(selected_encoder: &str) -> bool {
    !matches!(
        selected_encoder,
        "libx264" | "copy" | "gif" | "libwebp" | "libmp3lame" | "pcm_s16le"
    )
}

fn run_export_plan_with_x264_fallback(
    primary_plan: &truongclips_media::ExportPlan,
    build_fallback: impl FnOnce()
        -> Result<truongclips_media::ExportPlan, truongclips_media::MediaError>,
    tmp_output: &Path,
    timeout: std::time::Duration,
    cancel_flag: &std::sync::atomic::AtomicBool,
    progress: Option<truongclips_media::ffmpeg::MediaProgress>,
) -> Result<(), truongclips_media::MediaError> {
    match truongclips_media::ffmpeg::run_export_with_progress(
        &primary_plan.args,
        timeout,
        Some(cancel_flag),
        progress.clone(),
    ) {
        Ok(()) => Ok(()),
        Err(truongclips_media::MediaError::CommandFailed { .. })
            if !cancel_flag.load(std::sync::atomic::Ordering::Acquire)
                && should_fallback_to_x264(&primary_plan.selected_encoder) =>
        {
            let _ = fs::remove_file(tmp_output);
            let fallback_plan = build_fallback()?;
            truongclips_media::ffmpeg::run_export_with_progress(
                &fallback_plan.args,
                timeout,
                Some(cancel_flag),
                progress,
            )
        }
        Err(err) => Err(err),
    }
}

fn cached_clip_audio_tracks(clip: &ClipRecord) -> Option<usize> {
    let arr = serde_json::from_str::<Vec<serde_json::Value>>(&clip.tracks_json).ok()?;
    if !arr.is_empty() || clip.duration_ms > 0 {
        Some(arr.len())
    } else {
        None
    }
}

async fn resolve_clip_audio_tracks(
    clip: &ClipRecord,
    validated_path: &Path,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<usize, String> {
    if let Some(count) = cached_clip_audio_tracks(clip) {
        return Ok(count);
    }
    let path = validated_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        truongclips_media::probe_clip_cancellable(&path, Some(&cancel_flag))
            .map(|p| p.tracks.len())
            .map_err(|e| format!("Failed to probe clip audio tracks: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn resolve_clip_audio_tracks_meta(
    clip: &ClipRecord,
    validated_path: &Path,
    cancel_flag: std::sync::Arc<std::sync::atomic::AtomicBool>,
) -> Result<Vec<truongclips_core::ClipTrackMeta>, String> {
    if let Ok(parsed) =
        serde_json::from_str::<Vec<truongclips_core::ClipTrackMeta>>(&clip.tracks_json)
    {
        if !parsed.is_empty() || clip.duration_ms > 0 {
            return Ok(parsed);
        }
    }
    let path = validated_path.to_path_buf();
    tokio::task::spawn_blocking(move || {
        truongclips_media::probe_clip_cancellable(&path, Some(&cancel_flag))
            .map(|p| p.tracks)
            .map_err(|e| format!("Failed to probe clip audio tracks: {e}"))
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub fn cancel_audio_preview(state: State<'_, AppState>, request_id: String) -> bool {
    state.audio_previews.cancel(&request_id)
}

#[derive(Serialize)]
pub struct PreviewTrack {
    track_index: u32,
    key: String,
}

/// Extracts separate audio tracks into lightweight cached `.m4a` stems so the editor preview can
/// play back the live multi-track audio mix (volumes, mutes, sync offset, spot-mutes, ducking).
#[tauri::command]
pub async fn prepare_audio_preview_tracks(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_id: String,
    waveform: tauri::ipc::Channel<Vec<f32>>,
    request_id: String,
    mix_single: bool,
    token: String,
) -> Result<Vec<PreviewTrack>, String> {
    let (source, revision) = state
        .playback
        .for_clip(&token, &clip_id)
        .ok_or("Player closed.")?;
    let request = state.audio_previews.register(request_id)?;
    let _bg_guard = state.try_lock_bg_op()?;
    let cancel_flag = request.flag.clone();
    let _permit = state
        .stem_sem()
        .acquire_owned()
        .await
        .map_err(|_| "Audio preview worker shut down.".to_string())?;
    if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Canceled.".into());
    }
    let prep_app = app.clone();
    let prep_id = clip_id.clone();
    let (clip, orig, stems_dir) = tokio::task::spawn_blocking(move || {
        let st = prep_app.state::<AppState>();
        let clip = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            db.get_clip(&prep_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Clip not found.".to_string())?
        };
        let orig = validate_media_input_path(&clip.file_path)?;
        if !truongclips_core::media_revision::at(&orig).is_ok_and(|value| value == revision) {
            return Err("The clip changed. Reopen it to load the audio.".into());
        }
        let Some(dir) = clip_audio_stems_dir(&canonical_cache_dir(&st), &clip.id) else {
            return Err("Invalid clip ID.".into());
        };
        verify_no_symlink_ancestors(&dir)?;
        if clip.deleted_at.is_some() {
            return Err("Clip removed.".into());
        }
        Ok::<(ClipRecord, PathBuf, PathBuf), String>((clip, orig, dir))
    })
    .await
    .map_err(|e| e.to_string())??;

    let all_tracks = resolve_clip_audio_tracks_meta(&clip, &orig, cancel_flag.clone()).await?;
    if all_tracks.is_empty() {
        return Ok(Vec::new());
    }
    let has_separate = all_tracks
        .iter()
        .any(|t| t.role != truongclips_core::AudioTrackRole::Mix);
    let target_tracks: Vec<truongclips_core::ClipTrackMeta> =
        if all_tracks.len() == 1 && !mix_single {
            Vec::new()
        } else if has_separate {
            all_tracks
                .into_iter()
                .filter(|t| t.role != truongclips_core::AudioTrackRole::Mix)
                .collect()
        } else {
            all_tracks
        };
    let stems_root = canonical_cache_dir(&state)
        .join("previews")
        .join("audio_stems");
    tokio::task::spawn_blocking(move || {
        let before = fs::metadata(&stems_dir).and_then(|m| m.modified()).ok();
        let result = truongclips_media::ffmpeg::prepare_prioritized_audio(
            &orig,
            &target_tracks,
            &stems_dir,
            clip.duration_ms,
            Some(&cancel_flag),
            move |peaks| {
                let _ = waveform.send(peaks);
            },
            source.scan(),
        )
        .map_err(|e| e.to_string());
        if result.is_ok() && before != fs::metadata(&stems_dir).and_then(|m| m.modified()).ok() {
            // Avoid scanning every clip directory on a cache hit.
            prune_audio_stems_lru(
                &stems_root,
                &stems_dir,
                truongclips_media::ffmpeg::STEM_BUDGET,
            );
        }
        let mut handles = std::collections::HashMap::new();
        let mut tracks = Vec::new();
        for stem in result? {
            let path = Path::new(&stem.file_path);
            if path.parent() != Some(stems_dir.as_path()) {
                return Err("Invalid audio cache path.".to_string());
            }
            verify_no_symlink_ancestors(path)?;
            let file = fs::File::open(path).map_err(|e| e.to_string())?;
            let key = format!("audio-{}", stem.track_index);
            handles.insert(
                key.clone(),
                crate::playback::Source::new(file, "audio/mp4").map_err(|e| e.to_string())?,
            );
            tracks.push(PreviewTrack {
                track_index: stem.track_index,
                key,
            });
        }
        if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
            return Err("Canceled.".into());
        }
        app.state::<AppState>()
            .playback
            .attach_tracks(&token, handles)?;
        Ok(tracks)
    })
    .await
    .map_err(|e| e.to_string())?
}

fn prune_audio_stems_lru(stems_root: &Path, keep_dir: &Path, max_bytes: u64) {
    let Ok(entries) = fs::read_dir(stems_root) else {
        return;
    };
    let mut dirs: Vec<(PathBuf, u64, std::time::SystemTime)> = Vec::new();
    let mut total = 0u64;
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_symlink() || !ft.is_dir() {
            continue;
        }
        let p = entry.path();
        let mut dir_bytes = 0u64;
        let mut newest = entry
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(std::time::UNIX_EPOCH);
        if let Ok(files) = fs::read_dir(&p) {
            for f in files.flatten() {
                if f.file_type().is_ok_and(|t| t.is_file() && !t.is_symlink()) {
                    if let Ok(m) = f.metadata() {
                        dir_bytes = dir_bytes.saturating_add(m.len());
                        if let Ok(mt) = m.modified() {
                            if mt > newest {
                                newest = mt;
                            }
                        }
                    }
                }
            }
        }
        total = total.saturating_add(dir_bytes);
        if p != keep_dir {
            dirs.push((p, dir_bytes, newest));
        }
    }
    if total <= max_bytes {
        return;
    }
    dirs.sort_by_key(|(_, _, modified)| *modified);
    for (p, bytes, _) in dirs {
        if total <= max_bytes {
            break;
        }
        if fs::remove_dir_all(&p).is_ok() {
            total = total.saturating_sub(bytes);
        }
    }
}

#[tauri::command]
pub async fn replace_original_lossless_trim(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_id: String,
    edit: ClipEditPayload,
    smart_cut: bool,
    revision: String,
) -> Result<String, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let _clip_guard = state.try_lock_clip_op(&clip_id)?;
    let prep_app = app.clone();
    let prep_id = clip_id.clone();
    let expected = revision.clone();
    let (clip, orig) = tokio::task::spawn_blocking(move || {
        verified_edit_source(&prep_app.state::<AppState>(), &prep_id, &expected)
    })
    .await
    .map_err(|e| e.to_string())??;
    state.playback.revoke(&clip_id);
    if truongclips_core::facecam::FacecamTrack::from_health(&clip.health_json).is_some() {
        return Err("This clip has a separate camera track. Use the saved edit or Export Clip to keep both originals aligned.".into());
    }
    let ext = orig
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "mp4" | "mov" | "mkv") {
        return Err("Trim only works on MP4, MOV and MKV clips. Use Export instead.".into());
    }

    static TRIM_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = TRIM_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut tmp_os = orig.as_os_str().to_os_string();
    tmp_os.push(format!(
        ".{}.{}.{}.trimmed.tmp.{ext}",
        std::process::id(),
        seq,
        nanos
    ));
    let tmp = PathBuf::from(tmp_os);
    if !smart_cut && !edit.middle_cuts.is_empty() {
        return Err(
            "Enable Smart Cut to remove sections in the middle, or use Export Clip.".into(),
        );
    }
    if clip.is_hdr && smart_cut && !edit.hdr_to_sdr {
        return Err("Smart Cut produces an 8-bit file. Enable HDR conversion or use keyframe trimming to preserve HDR.".into());
    }
    let input_tracks = resolve_clip_audio_tracks_meta(&clip, &orig, state.cancel_flag()).await?;
    let caps = state.gpu_caps();
    let plan = truongclips_media::build_multitrack_trim_plan(
        &orig,
        &tmp,
        clip.duration_ms,
        &input_tracks,
        &edit,
        smart_cut,
        &caps.available_backends,
        &caps.supported_codecs,
    )
    .map_err(|e| e.to_string())?;

    let orig_for_swap = orig.clone();
    let tmp_for_swap = tmp.clone();
    let edit_for_fallback = edit.clone();
    let tracks_for_fallback = input_tracks.clone();
    let clip_dur_for_fallback = clip.duration_ms;
    let cancel_flag = state.cancel_flag();
    let probed = tokio::task::spawn_blocking(move || {
        if let Err(err) = run_export_plan_with_x264_fallback(
            &plan,
            || {
                truongclips_media::build_multitrack_trim_plan(
                    &orig_for_swap,
                    &tmp_for_swap,
                    clip_dur_for_fallback,
                    &tracks_for_fallback,
                    &edit_for_fallback,
                    smart_cut,
                    &[truongclips_core::EncoderBackend::X264],
                    &[truongclips_core::VideoCodec::H264],
                )
            },
            &tmp_for_swap,
            truongclips_media::encode_timeout_for(clip_dur_for_fallback),
            &cancel_flag,
            None,
        ) {
            let _ = fs::remove_file(&tmp_for_swap);
            return Err(err);
        }
        truongclips_media::ffmpeg::replace_verified_revision(
            &orig_for_swap,
            &tmp_for_swap,
            Some(&cancel_flag),
            Some(&revision),
        )
    })
    .await
    .map_err(|e| {
        let _ = fs::remove_file(&tmp);
        e.to_string()
    })?
    .map_err(|e| e.to_string())?;

    let tracks_json = serde_json::to_string(&probed.tracks).unwrap_or_else(|_| "[]".into());
    let file_size_bytes = probed.file_size_bytes;
    let orig_dur_ms = clip.duration_ms;
    let bookmark_edit = edit;
    tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        if let Some(stems_dir) = clip_audio_stems_dir(&canonical_cache_dir(&st), &clip_id) {
            truongclips_media::ffmpeg::discard_editor_input(&stems_dir);
            if fs::symlink_metadata(&stems_dir)
                .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
            {
                let _ = fs::remove_dir_all(stems_dir);
            }
        }
        let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
        db.update_clip_after_replace(
            &clip_id,
            probed.duration_ms,
            probed.width,
            probed.height,
            probed.fps,
            &probed.codec,
            probed.is_hdr,
            probed.file_size_bytes,
            &tracks_json,
            Some((&bookmark_edit, orig_dur_ms)),
        )
        .map_err(|e| format!("The clip was trimmed, but its details didn't update: {e}"))
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(format!(
        "Trimmed. The clip is now {:.1} MB.",
        file_size_bytes as f64 / (1024.0 * 1024.0)
    ))
}

#[tauri::command]
pub fn list_export_jobs(state: State<'_, AppState>) -> Result<Vec<ExportJobRecord>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.list_export_jobs().map_err(|e| e.to_string())
}

#[derive(Debug, Clone, Serialize)]
pub struct CustomCaptionFont {
    pub id: String,
    pub family: String,
    pub file_path: String,
}

#[tauri::command]
pub fn list_custom_caption_fonts(
    state: State<'_, AppState>,
) -> Result<Vec<CustomCaptionFont>, String> {
    let fonts_dir = state.data_dir().join("fonts");
    let Ok(entries) = fs::read_dir(&fonts_dir) else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let id = format!("custom:{fname}");
        if let Some((family, valid_path)) =
            truongclips_media::resolve_custom_caption_font(&fonts_dir, &id)
        {
            out.push(CustomCaptionFont {
                id,
                family,
                file_path: valid_path.to_string_lossy().into_owned(),
            });
        }
    }
    out.sort_by(|a, b| a.family.to_lowercase().cmp(&b.family.to_lowercase()));
    Ok(out)
}

#[tauri::command]
pub async fn import_caption_font(
    app: AppHandle,
    state: State<'_, AppState>,
    source_path: String,
) -> Result<CustomCaptionFont, String> {
    const MAX_FONT_BYTES: u64 = 25 * 1024 * 1024;
    let fonts_dir = state.data_dir().join("fonts");
    let imported = tokio::task::spawn_blocking(move || -> Result<CustomCaptionFont, String> {
        let src = PathBuf::from(source_path.trim());
        if !src.is_absolute()
            || src
                .components()
                .any(|c| matches!(c, std::path::Component::ParentDir))
            || truongclips_core::config::is_unc_or_network_path(&src)
            || truongclips_core::config::has_windows_verbatim_or_device_prefix(&src)
            || truongclips_core::config::has_unsafe_windows_component(&src)
        {
            return Err("Font file must be a local .ttf or .otf file.".into());
        }
        verify_no_symlink_ancestors(&src)?;
        let ext = src
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .unwrap_or_default();
        if ext != "ttf" && ext != "otf" {
            return Err(
                "Only TrueType (.ttf) and OpenType (.otf) font files are supported.".into(),
            );
        }
        let meta =
            fs::symlink_metadata(&src).map_err(|e| format!("Could not read font file: {e}"))?;
        if !meta.is_file() || meta.file_type().is_symlink() {
            return Err("Selected path is not a regular font file.".into());
        }
        if meta.len() == 0 || meta.len() > MAX_FONT_BYTES {
            return Err("Font file must be smaller than 25 MB.".into());
        }
        let bytes = fs::read(&src).map_err(|e| format!("Failed to read font file: {e}"))?;
        let family = truongclips_media::parse_sfnt_font_family(&bytes).ok_or_else(|| {
            "File is not a valid TrueType (.ttf) or OpenType (.otf) font.".to_string()
        })?;

        fs::create_dir_all(&fonts_dir)
            .map_err(|e| format!("Failed to create fonts folder: {e}"))?;
        verify_no_symlink_ancestors(&fonts_dir)?;

        let raw_stem = src
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("custom_font");
        let safe_stem: String = raw_stem
            .chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | ' ') {
                    c
                } else {
                    '_'
                }
            })
            .collect();
        let trimmed_stem = safe_stem.trim().trim_end_matches('.');
        let base_stem = if trimmed_stem.is_empty() {
            "custom_font"
        } else {
            trimmed_stem
        };
        let safe_fname = format!("{}.{ext}", base_stem.chars().take(100).collect::<String>());
        let dest = fonts_dir.join(&safe_fname);
        if has_unsafe_windows_component(Path::new(&safe_fname)) {
            return Err("Font filename uses a reserved system name.".into());
        }
        write_file_atomic_no_symlink(&dest, &bytes)
            .map_err(|e| format!("Failed to store font file: {e}"))?;

        Ok(CustomCaptionFont {
            id: format!("custom:{safe_fname}"),
            family,
            file_path: dest.to_string_lossy().into_owned(),
        })
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Ok(canon) = fs::canonicalize(&imported.file_path) {
        let _ = app.asset_protocol_scope().allow_file(&canon);
    }
    Ok(imported)
}

#[tauri::command]
pub fn delete_custom_caption_font(
    state: State<'_, AppState>,
    font_id: String,
) -> Result<(), String> {
    let fonts_dir = state.data_dir().join("fonts");
    let (_, path) = truongclips_media::resolve_custom_caption_font(&fonts_dir, &font_id)
        .ok_or_else(|| "Custom font not found.".to_string())?;
    fs::remove_file(&path).map_err(|e| format!("Failed to remove font: {e}"))?;
    Ok(())
}

#[tauri::command]
pub fn cancel_export(state: State<'_, AppState>, request_id: String) -> bool {
    state.exports.cancel(&request_id)
}

fn share_edit(mut edit: ClipEditPayload, preset: ExportPreset, is_hdr: bool) -> ClipEditPayload {
    // Preview, editor, toast and software fallback must agree. Captures that
    // were already mapped to SDR by the recorder are tagged SDR.
    // The camera is BT.709 SDR. Composite it only after converting an HDR
    // gameplay source so highlights and camera colors use the same space.
    if preset.discord_target_mb().is_some() || edit.facecam.is_some_and(|p| p.visible) {
        edit.hdr_to_sdr = is_hdr;
    }
    edit
}

fn respects_game_pause(preset: ExportPreset, pause_enabled: bool) -> bool {
    pause_enabled && preset.discord_target_mb().is_none()
}

fn check_export_size(preset: ExportPreset, bytes: u64) -> Result<(), String> {
    if bytes == 0 {
        return Err("The encoder produced an empty file.".into());
    }
    if let Some(mb) = preset.discord_target_mb() {
        if bytes > u64::from(mb) * 1_000_000 {
            return Err(format!(
                "The clip exceeds {mb} MB. Trim it or choose a larger Discord preset."
            ));
        }
    }
    Ok(())
}

// A clipboard retry can happen minutes after export. Keep enough information
// to distinguish the prepared MP4 from a deleted, truncated or replaced file
// without reading the entire video a second time.
fn discord_file_stamp(path: &Path) -> Result<String, String> {
    use std::io::Read;
    let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut header = [0u8; 12];
    file.read_exact(&mut header).map_err(|e| e.to_string())?;
    if &header[4..8] != b"ftyp" {
        return Err("The Discord export does not have a readable MP4 header.".into());
    }
    truongclips_core::media_revision::of(&file).map_err(|e| e.to_string())
}

#[derive(serde::Serialize)]
pub struct FinishedExport {
    #[serde(flatten)]
    job: ExportJobRecord,
    stamp: Option<String>,
    playback: Option<crate::playback::Ticket>,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_and_run_export(
    app: AppHandle,
    webview: tauri::Webview,
    on_progress: Option<tauri::ipc::JavaScriptChannelId>,
    state: State<'_, AppState>,
    request_id: String,
    clip_id: String,
    preset: ExportPreset,
    output_path: String,
    edit: ClipEditPayload,
    quick_share: Option<bool>,
    preview_only: Option<bool>,
    source_revision: Option<String>,
) -> Result<FinishedExport, String> {
    let quick_share = quick_share.unwrap_or(false);
    let preview_only = preview_only.unwrap_or(false);
    if (preview_only && !quick_share)
        || (quick_share && (webview.label() != "main" || preset.discord_target_mb().is_none()))
    {
        return Err("Quick Share needs a Discord video preset.".into());
    }
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let request = state.exports.register(request_id)?;
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let channel = on_progress.map(|id| id.channel_on::<_, serde_json::Value>(webview));
    let progress: Option<truongclips_media::ffmpeg::MediaProgress> =
        channel.clone().map(|channel| {
            std::sync::Arc::new(move |ms: u64| {
                let _ = channel.send(serde_json::Value::from(ms));
            }) as truongclips_media::ffmpeg::MediaProgress
        });
    let cancel_flag = request.flag.clone();
    let config_app = app.clone();
    let cfg = tokio::task::spawn_blocking(move || {
        let st = config_app.state::<AppState>();
        let _cfg_lock = st
            .config_lock()
            .lock()
            .map_err(|_| "Config mutex poisoned".to_string())?;
        Ok::<_, String>(AppConfig::load_or_default(st.config_path()).unwrap_or_default())
    })
    .await
    .map_err(|e| e.to_string())??;

    // The corner popup can start a share without opening the main window.
    // Disarm voice undo for that exact file before waiting or encoding.
    // Offline library exports must still work without a running recorder.
    if cfg.ai.wake_word_enabled {
        let _ = ipc_client::send_request_with_timeout(
            state.ipc_endpoint(),
            &IpcRequest::ProtectSave {
                clip_id: clip_id.clone(),
            },
            std::time::Duration::from_millis(250),
        )
        .await;
    }

    // Discord is an explicit share action, including from the corner popup.
    // For other exports allow the recorder one foreground poll to catch up
    // after Alt+Tab. Never wait on the post-game name or hold a clip lock here.
    if respects_game_pause(preset, cfg.export.pause_queue_on_game_launch) {
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_millis(2500);
        loop {
            if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
                return Err("Canceled.".into());
            }
            let playing = matches!(
                ipc_client::send_request_with_timeout(state.ipc_endpoint(), &IpcRequest::GetStatus,
                    std::time::Duration::from_millis(400)).await,
                Ok(IpcResponse::Status(status)) if status.game_in_foreground
            );
            if !playing {
                break;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(
                    "A fullscreen game is still in front. Switch to TruongClips and try again."
                        .into(),
                );
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }
    if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Canceled.".into());
    }
    let clip_guard = state.try_lock_clip_op(&clip_id)?;

    // Offload validation and job enqueue onto a blocking thread so SQLite/FS I/O
    // never stalls Tokio async worker threads.
    let prep_app = app.clone();
    let prep_clip_id = clip_id.clone();
    let prep_edit = edit.clone();
    let (out_path, clip, job, timeline, source_revision) = tokio::task::spawn_blocking(move || {
        let st = prep_app.state::<AppState>();
        let out_path = if preview_only {
            let active = st.playback.active_previews()?;
            let _ = crate::share_cache::maintain(
                st.cache_dir(),
                &active,
                crate::share_cache::Cleanup::Prune,
            );
            crate::share_cache::destination(st.cache_dir()).map_err(|e| e.to_string())?
        } else {
            validate_output_path(&output_path, allowed_exts_for_preset(preset), st.home_dir())?
        };
        let source_revision = if let Some(revision) = source_revision {
            verify_edit_revision(&st, &prep_clip_id, &revision)?;
            revision
        } else {
            // The corner popup does not have an editor playback session.
            let clip = active_clip(&st, &prep_clip_id)?;
            truongclips_core::media_revision::at(&validate_media_input_path(&clip.file_path)?)
                .map_err(|e| e.to_string())?
        };
        let now = Utc::now().timestamp();
        let (clip, job, timeline) = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            let clip = db
                .get_clip(&prep_clip_id)
                .map_err(|e| e.to_string())?
                .filter(|c| c.deleted_at.is_none())
                .ok_or_else(|| "Clip not found.".to_string())?;
            let timeline =
                truongclips_core::timeline::EditTimeline::new(&prep_edit, clip.duration_ms)?;
            let norm_out = normalize_clip_path(&out_path);
            let clip_pb = PathBuf::from(&clip.file_path);
            let clip_canon = fs::canonicalize(&clip_pb)
                .map(|p| strip_win_verbatim_prefix(&p))
                .unwrap_or(clip_pb);
            if normalized_components(&out_path) == normalized_components(&clip_canon)
                || db
                    .find_clip_id_by_path(&norm_out)
                    .map_err(|e| e.to_string())?
                    .is_some()
            {
                return Err(
                    "That name is taken by a clip in your library. Pick another name.".into(),
                );
            }
            let job = if preview_only {
                ExportJobRecord {
                    id: uuid::Uuid::new_v4().to_string(),
                    clip_id: prep_clip_id.clone(),
                    preset: preset.as_str().into(),
                    output_path: String::new(),
                    status: "running".into(),
                    progress_pct: 0.0,
                    error_message: None,
                    created_at: now,
                    updated_at: now,
                }
            } else {
                db.enqueue_export_job(
                    &prep_clip_id,
                    preset.as_str(),
                    &out_path.to_string_lossy(),
                    now,
                )
                .map_err(|e| e.to_string())?
            };
            (clip, job, timeline)
        };
        Ok::<_, String>((out_path, clip, job, timeline, source_revision))
    })
    .await
    .map_err(|e| e.to_string())??;

    if let Some(channel) = channel.filter(|_| !preview_only) {
        let _ = channel.send(serde_json::json!(&job));
    }
    let caps = state.gpu_caps();
    let edit = share_edit(edit, preset, clip.is_hdr);
    let can_burn_subs = !matches!(
        preset,
        ExportPreset::AudioMp3 | ExportPreset::AudioWav | ExportPreset::LosslessKeyframeCopy
    );

    // Prepare media input, output directory, and optional burned-in SRT file completely off-lock.
    let stage_app = app.clone();
    let stage_clip = clip.clone();
    let stage_edit = edit.clone();
    let stage_out_path = out_path.clone();
    let stage_job_id = job.id.clone();
    let stage_clip_id = clip_id.clone();
    let (input_path, srt_temp_path, camera) = tokio::task::spawn_blocking(move || {
        let st = stage_app.state::<AppState>();
        let mark_failed = |msg: &str| {
            if let Ok(db) = st.db().lock() {
                if !preview_only {
                    let _ = db.update_export_job_status(
                        &stage_job_id,
                        "failed",
                        0.0,
                        Some(msg),
                        Utc::now().timestamp(),
                    );
                }
            }
        };
        let input_path = match validate_media_input_path(&stage_clip.file_path) {
            Ok(p) => p,
            Err(err) => {
                mark_failed(&err);
                return Err(err);
            }
        };
        if let Some(parent) = stage_out_path.parent() {
            if let Err(err) = fs::create_dir_all(parent) {
                let msg = err.to_string();
                mark_failed(&msg);
                return Err(msg);
            }
        }
        let camera =
            camera_for_export(&stage_clip, &stage_edit, preset).inspect_err(|e| mark_failed(e))?;
        let mut srt_path_opt: Option<PathBuf> = None;
        if stage_edit.burn_captions && can_burn_subs {
            let transcript_opt = {
                let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
                db.get_transcript(&stage_clip_id).ok().flatten()
            };
            if let Some(tr) = transcript_opt {
                if let Ok(segs) = serde_json::from_str::<Vec<CaptionSegment>>(&tr.segments_json) {
                    let trim_start = timeline.start;
                    if stage_edit.caption_style != truongclips_core::CaptionStyle::Classic {
                        let fonts_dir = st.data_dir().join("fonts");
                        let (font_name, bold, base_size) = stage_edit
                            .caption_font
                            .as_deref()
                            .and_then(|id| {
                                truongclips_media::resolve_custom_caption_font(&fonts_dir, id)
                                    .map(|(fam, _)| (fam, false, 20u32))
                            })
                            .unwrap_or_else(|| {
                                let (fam, b, sz) = truongclips_media::caption_preset_font_info(
                                    stage_edit.caption_font.as_deref(),
                                );
                                (fam.to_string(), b, sz)
                            });
                        let rendered = truongclips_media::render_ass_for_intervals(
                            &segs,
                            trim_start,
                            Some(&timeline.kept),
                            stage_edit.caption_style,
                            &font_name,
                            bold,
                            base_size,
                        );
                        if !rendered.is_empty() {
                            let p = st.data_dir().join(format!("burn_{}.ass", stage_job_id));
                            if let Err(err) = fs::write(&p, rendered) {
                                let msg = err.to_string();
                                mark_failed(&msg);
                                return Err(msg);
                            }
                            srt_path_opt = Some(p);
                        }
                    } else {
                        let rendered = truongclips_media::render_srt_for_intervals(
                            &segs,
                            trim_start,
                            &timeline.kept,
                        );
                        if !rendered.is_empty() {
                            let p = st.data_dir().join(format!("burn_{}.srt", stage_job_id));
                            if let Err(err) = fs::write(&p, rendered) {
                                let msg = err.to_string();
                                mark_failed(&msg);
                                return Err(msg);
                            }
                            srt_path_opt = Some(p);
                        }
                    }
                }
            }
        }
        Ok::<_, String>((input_path, srt_path_opt, camera))
    })
    .await
    .map_err(|e| e.to_string())??;

    let audio_tracks_res = resolve_clip_audio_tracks(&clip, &input_path, cancel_flag.clone()).await;
    let input_audio_tracks = match audio_tracks_res {
        Ok(n) if matches!(preset, ExportPreset::AudioMp3 | ExportPreset::AudioWav) && n == 0 => {
            let msg = "This clip has no sound to export.".to_string();
            let fail_app = app.clone();
            let fail_job_id = job.id.clone();
            let fail_msg = msg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(p) = srt_temp_path {
                    let _ = fs::remove_file(p);
                }
                let st = fail_app.state::<AppState>();
                if let Ok(db) = st.db().lock() {
                    if !preview_only {
                        let _ = db.update_export_job_status(
                            &fail_job_id,
                            "failed",
                            0.0,
                            Some(&fail_msg),
                            Utc::now().timestamp(),
                        );
                    }
                };
            })
            .await;
            return Err(msg);
        }
        Ok(n) => n,
        Err(msg) => {
            let canceled = cancel_flag.load(std::sync::atomic::Ordering::Acquire);
            let msg = if canceled {
                "Canceled.".to_string()
            } else {
                msg
            };
            let fail_app = app.clone();
            let fail_job_id = job.id.clone();
            let fail_msg = msg.clone();
            let _ = tokio::task::spawn_blocking(move || {
                if let Some(p) = srt_temp_path {
                    let _ = fs::remove_file(p);
                }
                let st = fail_app.state::<AppState>();
                if let Ok(db) = st.db().lock() {
                    if !preview_only {
                        let _ = db.update_export_job_status(
                            &fail_job_id,
                            if canceled { "cancelled" } else { "failed" },
                            0.0,
                            Some(&fail_msg),
                            Utc::now().timestamp(),
                        );
                    }
                };
            })
            .await;
            return Err(msg);
        }
    };

    let tmp_out_path = crate::state::export_temp_path(&out_path, &job.id);

    let fonts_dir = state.data_dir().join("fonts");
    let plan = truongclips_media::build_export_plan_with_facecam(
        &input_path,
        &tmp_out_path,
        clip.duration_ms,
        input_audio_tracks,
        &edit,
        preset,
        &caps.available_backends,
        &caps.supported_codecs,
        cfg.export.strip_metadata_on_share,
        srt_temp_path.as_deref(),
        Some(&fonts_dir),
        false,
        camera.as_ref(),
    );

    let run_app = app.clone();
    let run_job_id = job.id.clone();
    let final_for_commit = out_path.clone();
    let strip_meta = cfg.export.strip_metadata_on_share;
    let clip_dur_for_export = clip.duration_ms;
    let expected_revision = source_revision.clone();
    let expected_clip = clip_id.clone();
    let join_res = tokio::task::spawn_blocking(move || {
        // Keep the clip protected until FFmpeg has exited and its temporary
        // files are gone, including when the requesting window closes.
        let _clip_guard = clip_guard;
        let _request = request;
        struct BlockingTempGuard(Option<PathBuf>);
        impl Drop for BlockingTempGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let srt_guard = BlockingTempGuard(srt_temp_path);
        let mut out_tmp_guard = BlockingTempGuard(Some(tmp_out_path.clone()));

        let st = run_app.state::<AppState>();
        {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            if !preview_only {
                let _ = db.update_export_job_status(
                    &run_job_id,
                    "running",
                    15.0,
                    None,
                    Utc::now().timestamp(),
                );
            }
        }

        let exec_res = (|| -> Result<Option<String>, String> {
            let canceled = || cancel_flag.load(std::sync::atomic::Ordering::Acquire);
            if canceled() {
                return Err("Canceled.".into());
            }
            let plan = plan.map_err(|e| e.to_string())?;
            let fallback = || {
                truongclips_media::build_export_plan_with_facecam(
                    &input_path,
                    &tmp_out_path,
                    clip_dur_for_export,
                    input_audio_tracks,
                    &edit,
                    preset,
                    &[truongclips_core::EncoderBackend::X264],
                    &[truongclips_core::VideoCodec::H264],
                    strip_meta,
                    srt_guard.0.as_deref(),
                    Some(&fonts_dir),
                    false,
                    camera.as_ref(),
                )
            };
            let timeout = truongclips_media::encode_timeout_for(clip_dur_for_export);
            run_export_plan_with_x264_fallback(
                &plan,
                fallback,
                &tmp_out_path,
                timeout,
                &cancel_flag,
                progress.clone(),
            )
            .map_err(|e| e.to_string())?;
            let size = || {
                fs::metadata(&tmp_out_path)
                    .map(|m| m.len())
                    .map_err(|e| e.to_string())
            };
            let bytes = size()?;
            if let Some(mb) = preset.discord_target_mb() {
                let limit = u64::from(mb) * 1_000_000;
                if bytes > limit && !canceled() {
                    // Hardware encoders can overshoot on high-motion footage.
                    // Retry once with the original edits and a smaller rate budget.
                    let mut retry = fallback().map_err(|e| e.to_string())?;
                    retry.reduce_discord_bitrate(limit, bytes);
                    truongclips_media::ffmpeg::run_export_with_progress(
                        &retry.args,
                        timeout,
                        Some(&cancel_flag),
                        progress.clone(),
                    )
                    .map_err(|e| e.to_string())?;
                }
            }
            if canceled() {
                return Err("Canceled.".into());
            }
            verify_edit_revision(&st, &expected_clip, &expected_revision)?;
            check_export_size(preset, size()?)?;
            let stamp = preset
                .discord_target_mb()
                .map(|_| discord_file_stamp(&tmp_out_path))
                .transpose()?;
            if canceled() {
                return Err("Canceled.".into());
            }
            fs::rename(&tmp_out_path, &final_for_commit).map_err(|e| e.to_string())?;
            out_tmp_guard.0 = None;
            Ok(stamp)
        })();

        let updated_at = Utc::now().timestamp();
        match exec_res {
            Ok(stamp) => {
                if let Ok(db) = st.db().lock() {
                    if !preview_only {
                        let _ = db.update_export_job_status(
                            &run_job_id,
                            "completed",
                            100.0,
                            None,
                            updated_at,
                        );
                    }
                }
                Ok((updated_at, stamp))
            }
            Err(msg) => {
                if let Ok(db) = st.db().lock() {
                    if !preview_only {
                        let _ = db.update_export_job_status(
                            &run_job_id,
                            if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
                                "cancelled"
                            } else {
                                "failed"
                            },
                            0.0,
                            Some(&msg),
                            updated_at,
                        );
                    }
                }
                Err(msg)
            }
        }
    })
    .await;

    let res = match join_res {
        Ok(inner) => inner,
        Err(join_err) => Err(join_err.to_string()),
    };

    match res {
        Ok((updated_at, stamp)) => {
            // The app copies Discord exports to the clipboard itself (`copy_file_to_clipboard`),
            // so it can say whether the copy worked.
            let playback = if quick_share {
                let file = fs::File::open(&out_path).map_err(|e| e.to_string())?;
                let ticket = state
                    .playback
                    .open(clip_id.clone(), file, "video/mp4", 0, false)
                    .await?;
                if preview_only {
                    let preview = crate::share_cache::Preview {
                        clip_id,
                        source_revision,
                        preset: preset.as_str().into(),
                        path: out_path,
                        stamp: stamp.clone().ok_or("Preview did not finish.")?,
                    };
                    state.playback.mark_preview(&ticket.token, preview)?;
                }
                Some(ticket)
            } else {
                None
            };
            Ok(FinishedExport {
                stamp,
                playback,
                job: ExportJobRecord {
                    status: "completed".into(),
                    progress_pct: 100.0,
                    updated_at,
                    ..job
                },
            })
        }
        Err(msg) => Err(msg),
    }
}

#[tauri::command]
pub async fn share_preview_usage(
    app: AppHandle,
    clear: bool,
) -> Result<crate::share_cache::Usage, String> {
    tokio::task::spawn_blocking(move || {
        use crate::share_cache::{maintain, Cleanup};
        let st = app.state::<AppState>();
        if clear && st.exports.busy() {
            return Err("Wait for the current export to finish.".into());
        }
        let active = st.playback.active_previews()?;
        maintain(
            st.cache_dir(),
            &active,
            if clear {
                Cleanup::Clear
            } else {
                Cleanup::Inspect
            },
        )
        .map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

fn copy_render(
    preview: &crate::share_cache::Preview,
    dest: &Path,
    id: &str,
) -> Result<String, String> {
    use std::io::Read;
    let source = &preview.path;
    verify_no_symlink_ancestors(source)?;
    if discord_file_stamp(source).as_ref() != Ok(&preview.stamp) {
        return Err("prepared_file_changed".into());
    }
    let parent = dest.parent().ok_or("Missing destination folder.")?;
    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    verify_no_symlink_ancestors(dest)?;
    let temp = crate::state::export_temp_path(dest, id);
    let mut input = fs::File::open(source)
        .map_err(|e| e.to_string())?
        .take(64 * 1024 * 1024 + 1);
    let mut output = fs::File::create_new(&temp).map_err(|e| e.to_string())?;
    let result = (|| {
        let copied = std::io::copy(&mut input, &mut output).map_err(|e| e.to_string())?;
        output.sync_all().map_err(|e| e.to_string())?;
        drop(output);
        if copied > 64 * 1024 * 1024 || discord_file_stamp(source).as_ref() != Ok(&preview.stamp) {
            return Err("prepared_file_changed".into());
        }
        let stamp = discord_file_stamp(&temp)?;
        fs::rename(&temp, dest).map_err(|e| e.to_string())?;
        Ok(stamp)
    })();
    if result.is_err() {
        let _ = fs::remove_file(temp);
    }
    result
}

// A preview is promoted only after an explicit Save or Copy. The renderer
// supplies a live playback ticket, never an input path in the cache.
#[tauri::command]
pub async fn keep_share_preview(
    app: AppHandle,
    token: String,
    output_path: String,
) -> Result<FinishedExport, String> {
    tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let _guard = st.try_lock_bg_op()?;
        let preview = st.playback.preview(&token).ok_or("prepared_file_changed")?;
        let _clip = st.try_lock_clip_op(&preview.clip_id)?;
        let path = validate_output_path(&output_path, &["mp4"], st.home_dir())?;
        verify_edit_revision(&st, &preview.clip_id, &preview.source_revision)?;
        let job = {
            let db = st.db().lock().map_err(|_| "Library busy")?;
            if db
                .find_clip_id_by_path(&normalize_clip_path(&path))
                .map_err(|e| e.to_string())?
                .is_some()
            {
                return Err("Choose a name outside your library clips.".into());
            }
            db.enqueue_export_job(
                &preview.clip_id,
                &preview.preset,
                &path.to_string_lossy(),
                Utc::now().timestamp(),
            )
            .map_err(|e| e.to_string())?
        };
        let result = copy_render(&preview, &path, &job.id);
        let at = Utc::now().timestamp();
        let (status, pct) = if result.is_ok() {
            ("completed", 100.)
        } else {
            ("failed", 0.)
        };
        st.db()
            .lock()
            .map_err(|_| "Library busy")?
            .update_export_job_status(
                &job.id,
                status,
                pct,
                result.as_ref().err().map(String::as_str),
                at,
            )
            .map_err(|e| e.to_string())?;
        Ok(FinishedExport {
            stamp: Some(result?),
            playback: None,
            job: ExportJobRecord {
                status: status.into(),
                progress_pct: pct,
                updated_at: at,
                ..job
            },
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
pub async fn preview_export_sample(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_id: String,
    preset: ExportPreset,
    edit: ClipEditPayload,
) -> Result<String, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let _clip_guard = state.try_lock_clip_op(&clip_id)?;
    let prep_id = clip_id.clone();
    let requested_edit = edit.clone();
    let (clip, input_path, preview_dir, camera) = tokio::task::spawn_blocking(move || {
        let st = app.state::<AppState>();
        let clip = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            db.get_clip(&prep_id)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| "Clip not found.".to_string())?
        };
        let input_path = validate_media_input_path(&clip.file_path)?;
        let preview_dir = st.cache_dir().join("previews");
        let _ = fs::create_dir_all(&preview_dir);
        let camera = camera_for_export(&clip, &requested_edit, preset)?;
        Ok::<_, String>((clip, input_path, preview_dir, camera))
    })
    .await
    .map_err(|e| e.to_string())??;
    let input_audio_tracks =
        resolve_clip_audio_tracks(&clip, &input_path, state.cancel_flag()).await?;
    if matches!(preset, ExportPreset::AudioMp3 | ExportPreset::AudioWav) && input_audio_tracks == 0
    {
        return Err("This clip has no sound to play.".into());
    }
    let safe_id: String = clip_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    let edit = share_edit(edit, preset, clip.is_hdr);
    let preview_ext = match preset {
        ExportPreset::Gif => "gif",
        ExportPreset::AnimatedWebp => "webp",
        ExportPreset::AudioMp3 => "mp3",
        ExportPreset::AudioWav => "wav",
        _ => "mp4",
    };
    let final_path = preview_dir.join(format!("sample_{safe_id}.{preview_ext}"));
    static PREVIEW_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = PREVIEW_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp_path = preview_dir.join(format!(
        "sample_{safe_id}.{}.{}.tmp.{preview_ext}",
        std::process::id(),
        seq
    ));
    let caps = state.gpu_caps();
    let plan = truongclips_media::build_export_plan_with_facecam(
        &input_path,
        &tmp_path,
        clip.duration_ms,
        input_audio_tracks,
        &edit,
        preset,
        &caps.available_backends,
        &caps.supported_codecs,
        true,
        None,
        None,
        true,
        camera.as_ref(),
    )
    .map_err(|e| e.to_string())?;
    let cancel_flag = state.cancel_flag();
    let tmp_for_task = tmp_path.clone();
    let final_for_task = final_path.clone();
    let clip_dur_for_preview = clip.duration_ms;
    tokio::task::spawn_blocking(move || {
        let res = run_export_plan_with_x264_fallback(
            &plan,
            || {
                truongclips_media::build_export_plan_with_facecam(
                    &input_path,
                    &tmp_for_task,
                    clip_dur_for_preview,
                    input_audio_tracks,
                    &edit,
                    preset,
                    &[truongclips_core::EncoderBackend::X264],
                    &[truongclips_core::VideoCodec::H264],
                    true,
                    None,
                    None,
                    true,
                    camera.as_ref(),
                )
            },
            &tmp_for_task,
            std::time::Duration::from_secs(120),
            &cancel_flag,
            None,
        );
        if let Err(err) = res {
            let _ = fs::remove_file(&tmp_for_task);
            return Err(err.to_string());
        }
        if let Err(err) = fs::rename(&tmp_for_task, &final_for_task) {
            let _ = fs::remove_file(&tmp_for_task);
            return Err(err.to_string());
        }
        Ok(())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(final_path.to_string_lossy().into_owned())
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct MontageItemInput {
    pub clip_id: String,
    #[serde(default)]
    pub trim_start_ms: Option<i64>,
    #[serde(default)]
    pub trim_end_ms: Option<i64>,
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
pub async fn stitch_montage(
    app: AppHandle,
    state: State<'_, AppState>,
    clip_ids: Vec<String>,
    output_path: String,
    items: Option<Vec<MontageItemInput>>,
    transition: Option<String>,
    transition_ms: Option<u32>,
    title: Option<String>,
) -> Result<String, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let resolved_items: Vec<MontageItemInput> = match items {
        Some(list) if !list.is_empty() => list,
        _ => clip_ids
            .into_iter()
            .map(|clip_id| MontageItemInput {
                clip_id,
                trim_start_ms: None,
                trim_end_ms: None,
            })
            .collect(),
    };
    if resolved_items.len() < 2 {
        return Err("Pick at least two clips to join.".into());
    }
    if resolved_items.len() > 64 {
        return Err("You can join up to 64 clips.".into());
    }
    let transition_mode = match transition.as_deref() {
        Some("crossfade") => truongclips_media::MontageTransition::Crossfade,
        _ => truongclips_media::MontageTransition::Cut,
    };
    let fade_ms = transition_ms.unwrap_or(400).clamp(100, 1500);
    // Acquire per-clip operation locks in deterministic sorted order to prevent delete/replace races.
    let mut sorted_unique_ids: Vec<String> =
        resolved_items.iter().map(|i| i.clip_id.clone()).collect();
    sorted_unique_ids.sort();
    sorted_unique_ids.dedup();
    let mut _clip_guards = Vec::with_capacity(sorted_unique_ids.len());
    for id in &sorted_unique_ids {
        _clip_guards.push(state.try_lock_clip_op(id)?);
    }
    let prep_app = app.clone();
    let (out_pb, input_specs) = tokio::task::spawn_blocking(move || {
        let st = prep_app.state::<AppState>();
        let out_pb = validate_output_path(&output_path, &["mp4", "mkv", "mov"], st.home_dir())?;
        let (raw_entries, existing_out_clip) = {
            let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
            let existing = db
                .find_clip_id_by_path(&normalize_clip_path(&out_pb))
                .map_err(|e| e.to_string())?;
            let mut out = Vec::new();
            for item in &resolved_items {
                if let Some(clip) = db.get_clip(&item.clip_id).map_err(|e| e.to_string())? {
                    out.push((clip.file_path, item.trim_start_ms, item.trim_end_ms));
                }
            }
            (out, existing)
        };
        if existing_out_clip.is_some() {
            return Err("That name is taken by a clip in your library. Pick another name.".into());
        }
        let mut specs = Vec::with_capacity(raw_entries.len());
        for (raw, trim_start_ms, trim_end_ms) in raw_entries {
            let valid = validate_media_input_path(&raw)?;
            specs.push(truongclips_media::MontageInputSpec {
                path: valid,
                trim_start_ms,
                trim_end_ms,
            });
        }
        if specs
            .iter()
            .any(|s| normalized_components(&s.path) == normalized_components(&out_pb))
        {
            return Err(
                "That name is taken by one of the clips you picked. Pick another name.".into(),
            );
        }
        Ok::<(PathBuf, Vec<truongclips_media::MontageInputSpec>), String>((out_pb, specs))
    })
    .await
    .map_err(|e| e.to_string())??;
    let work_dir = state.data_dir().join("montage_work");
    static MONTAGE_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let seq = MONTAGE_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let out_ext = out_pb.extension().and_then(|e| e.to_str()).unwrap_or("mp4");
    let mut tmp_os = out_pb.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{}.tmp.{out_ext}", std::process::id(), seq));
    let tmp_out = PathBuf::from(tmp_os);
    let out_for_task = out_pb.clone();
    let cancel_flag = state.cancel_flag();
    let caps = state.gpu_caps().clone();
    let (probed, size, drive_uuid) = tokio::task::spawn_blocking(move || {
        struct MontageTempGuard(Option<PathBuf>);
        impl Drop for MontageTempGuard {
            fn drop(&mut self) {
                if let Some(p) = self.0.take() {
                    let _ = fs::remove_file(p);
                }
            }
        }
        let mut tmp_guard = MontageTempGuard(Some(tmp_out.clone()));
        if let Some(parent) = out_for_task.parent() {
            fs::create_dir_all(parent).map_err(|e| format!("Couldn't create the folder: {e}"))?;
        }
        truongclips_media::stitch_montage_with_options_cancellable(
            &input_specs,
            &tmp_out,
            &work_dir,
            transition_mode,
            fade_ms,
            &caps.available_backends,
            &caps.supported_codecs,
            Some(&cancel_flag),
        )
        .map_err(|e| e.to_string())?;
        if fs::symlink_metadata(&out_for_task).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err("Refusing to overwrite symlink montage destination.".into());
        }
        fs::rename(&tmp_out, &out_for_task)
            .map_err(|e| format!("Couldn't save the joined video: {e}"))?;
        tmp_guard.0 = None;
        let probed =
            truongclips_media::probe_clip_cancellable(&out_for_task, Some(&cancel_flag)).ok();
        let size = fs::metadata(&out_for_task).map_or(0, |m| m.len() as i64);
        let drive_uuid = platform_detector()
            .resolve_volume_for_path(&out_for_task)
            .ok()
            .flatten()
            .map(|v| v.drive_uuid);
        Ok::<_, String>((probed, size, drive_uuid))
    })
    .await
    .map_err(|e| e.to_string())??;

    let normalized_out = normalize_clip_path(&out_pb);
    let clean_title = title
        .as_deref()
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .map(|t| t.chars().take(120).collect::<String>());
    let new_clip = NewClip {
        file_path: normalized_out.clone(),
        drive_uuid,
        game_name: "Montage".into(),
        session_id: Some("montages".into()),
        created_at: Utc::now().timestamp(),
        duration_ms: probed.as_ref().map_or(0, |p| p.duration_ms),
        width: probed.as_ref().map_or(1920, |p| p.width),
        height: probed.as_ref().map_or(1080, |p| p.height),
        fps: probed.as_ref().map_or(60.0, |p| p.fps),
        codec: probed
            .as_ref()
            .map_or_else(|| "h264".into(), |p| p.codec.clone()),
        is_hdr: probed.as_ref().is_some_and(|p| p.is_hdr),
        file_size_bytes: size,
        tracks_json: probed
            .as_ref()
            .and_then(|p| serde_json::to_string(&p.tracks).ok())
            .unwrap_or_else(|| "[]".into()),
        health_json: r#"{"dropped_frames":0,"avg_fps":60.0,"warnings":[]}"#.into(),
    };
    let db_app = app.clone();
    tokio::task::spawn_blocking(move || {
        let st = db_app.state::<AppState>();
        let db = st.db().lock().map_err(|_| "DB poisoned".to_string())?;
        if let Ok(saved) = db.upsert_clip_by_path(&new_clip) {
            if let Some(ref t) = clean_title {
                let _ = db.rename_clip(&saved.id, Some(t));
            }
        }
        Ok::<(), String>(())
    })
    .await
    .map_err(|e| e.to_string())??;
    Ok(normalized_out)
}

#[tauri::command]
pub fn list_whisper_models(state: State<'_, AppState>) -> Vec<WhisperModelSpec> {
    let models_dir = state.data_dir().join("models");
    available_whisper_models(Some(&models_dir))
}

#[tauri::command]
pub fn cancel_captions(state: State<'_, AppState>, request_id: String) -> bool {
    state.captions.cancel(&request_id)
}

#[tauri::command]
pub async fn download_whisper_model(
    app: AppHandle,
    request_id: Option<String>,
    state: State<'_, AppState>,
    model_id: String,
) -> Result<String, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let _dl_guard = state.try_lock_model_download(&model_id)?;
    let models_dir = state.data_dir().join("models");
    let emit_app = app.clone();
    let emit_id = model_id.clone();
    let request = request_id
        .map(|id| state.captions.register(id))
        .transpose()?;
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing.".into());
    }
    let cancel_flag = request
        .as_ref()
        .map_or_else(|| state.cancel_flag(), |r| std::sync::Arc::clone(&r.flag));
    let dest = dl_whisper_model(
        &models_dir,
        &model_id,
        Some(&cancel_flag),
        move |downloaded, total| {
            let _ = emit_app.emit(
                "whisper-download-progress",
                serde_json::json!({
                    "model_id": emit_id,
                    "downloaded": downloaded,
                    "total": total,
                }),
            );
        },
    )
    .await
    .map_err(|e| e.to_string())?;
    // The recorder's voice trigger waits for a model; let it pick up the new one now.
    let _ = ipc_client::send_request_with_timeout(
        state.ipc_endpoint(),
        &IpcRequest::RefreshVoiceModel,
        std::time::Duration::from_secs(5),
    )
    .await;
    Ok(dest.to_string_lossy().into_owned())
}

#[tauri::command]
pub fn has_captions(state: State<'_, AppState>, clip_id: String) -> Result<bool, String> {
    state
        .db()
        .lock()
        .map_err(|_| "DB poisoned".to_string())?
        .has_captions(&clip_id)
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn get_transcript(
    state: State<'_, AppState>,
    clip_id: String,
) -> Result<Option<TranscriptRecord>, String> {
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.get_transcript(&clip_id).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn save_transcript(
    state: State<'_, AppState>,
    clip_id: String,
    segments: Vec<CaptionSegment>,
    revision: String,
) -> Result<TranscriptRecord, String> {
    let path = verify_edit_revision(&state, &clip_id, &revision)?;
    let record = make_transcript(clip_id, segments)?;
    let db = state.db().lock().map_err(|_| "DB poisoned".to_string())?;
    db.save_edit_snapshot(&record.clip_id, &path, None, Some(&record))
        .map_err(|e| e.to_string())?;
    Ok(record)
}

fn make_transcript(
    clip_id: String,
    segments: Vec<CaptionSegment>,
) -> Result<TranscriptRecord, String> {
    const MAX_SEGMENTS: usize = 10_000;
    const MAX_SEGMENT_CHARS: usize = 1_000;
    const MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;

    if segments.len() > MAX_SEGMENTS {
        return Err(format!(
            "Transcript exceeds maximum allowed length ({MAX_SEGMENTS} segments)."
        ));
    }
    let mut sanitized: Vec<CaptionSegment> = Vec::with_capacity(segments.len());
    let mut total_bytes = 0usize;
    for seg in segments {
        if seg.start_ms < 0 || seg.end_ms <= seg.start_ms {
            continue;
        }
        let text: String = seg.text.trim().chars().take(MAX_SEGMENT_CHARS).collect();
        total_bytes = total_bytes.saturating_add(text.len());
        if total_bytes > MAX_TOTAL_BYTES {
            return Err("Captions are too long to save.".into());
        }
        let words: Vec<truongclips_core::CaptionWord> = seg
            .words
            .into_iter()
            .take(128)
            .filter_map(|w| {
                if w.start_ms < 0 || w.end_ms <= w.start_ms {
                    return None;
                }
                let wt: String = w.text.trim().chars().take(120).collect();
                if wt.is_empty() {
                    return None;
                }
                Some(truongclips_core::CaptionWord {
                    text: wt,
                    start_ms: w.start_ms.clamp(seg.start_ms, seg.end_ms),
                    end_ms: w.end_ms.clamp(seg.start_ms, seg.end_ms),
                })
            })
            .filter(|w| w.end_ms > w.start_ms)
            .collect();
        sanitized.push(CaptionSegment {
            id: seg.id,
            start_ms: seg.start_ms,
            end_ms: seg.end_ms,
            text,
            words,
        });
    }
    let full_text = sanitized
        .iter()
        .map(|s| s.text.as_str())
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join(" ");
    let record = TranscriptRecord {
        clip_id,
        segments_json: serde_json::to_string(&sanitized).map_err(|e| e.to_string())?,
        full_text,
        updated_at: Utc::now().timestamp(),
    };
    Ok(record)
}

#[tauri::command]
pub async fn generate_captions(
    revision: String,
    app: AppHandle,
    request_id: String,
    state: State<'_, AppState>,
    clip_id: String,
    track_index: u32,
    model_id: String,
) -> Result<Vec<CaptionSegment>, String> {
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }
    let _clip_guard = state.try_lock_clip_op(&clip_id)?;
    let request = state.captions.register(request_id)?;
    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing.".into());
    }
    let cancel_flag = std::sync::Arc::clone(&request.flag);
    let prep_app = app.clone();
    let prep_id = clip_id.clone();
    let expected = revision.clone();
    let (clip, clip_path) = tokio::task::spawn_blocking(move || {
        verified_edit_source(&prep_app.state::<AppState>(), &prep_id, &expected)
    })
    .await
    .map_err(|e| e.to_string())??;

    let audio_tracks =
        resolve_clip_audio_tracks(&clip, &clip_path, std::sync::Arc::clone(&cancel_flag)).await?;
    if cancel_flag.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Canceled.".into());
    }
    if audio_tracks == 0 {
        return Err("This clip has no sound to caption.".into());
    }
    if track_index as usize >= audio_tracks {
        return Err(format!(
            "Audio track index {track_index} is out of range (clip has {audio_tracks} audio track(s))."
        ));
    }

    let models_dir = state.data_dir().join("models");
    let work_dir = state.data_dir().join("whisper_work");
    let emit_app = app.clone();
    let emit_clip_id = clip_id.clone();

    let segments = tokio::task::spawn_blocking(move || {
        transcribe_clip_track_with_progress(
            &clip_path,
            track_index,
            &models_dir,
            &model_id,
            &work_dir,
            Some(&cancel_flag),
            move |prog| {
                let _ = emit_app.emit(
                    "whisper-transcribe-progress",
                    serde_json::json!({
                        "clip_id": emit_clip_id,
                        "stage": prog.stage,
                        "progress_pct": prog.progress_pct,
                        "detail": prog.detail,
                    }),
                );
            },
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;

    if state.is_quiescing_or_shutting_down() {
        return Err("TruongClips is closing or updating. Try again after it restarts.".into());
    }

    // Generated lines are a draft. A silent track, canceled job, or a
    // rejected replacement must never overwrite a corrected transcript.
    if request.flag.load(std::sync::atomic::Ordering::Acquire) {
        return Err("Canceled.".into());
    }
    verify_edit_revision(&state, &clip_id, &revision)?;
    Ok(segments)
}

fn platform_detector() -> Box<dyn AppDetector> {
    #[cfg(target_os = "windows")]
    {
        Box::new(truongclips_platform_win::WinAppDetector::new())
    }
    #[cfg(target_os = "macos")]
    {
        Box::new(truongclips_platform_mac::MacAppDetector::new())
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        Box::new(truongclips_platform_win::WinAppDetector::new())
    }
}

/// Observe only the OS change counter, never the contents of the clipboard.
#[tauri::command]
pub fn clipboard_revision() -> Option<i64> {
    #[cfg(windows)]
    {
        truongclips_platform_win::clipboard::revision()
    }
    #[cfg(target_os = "macos")]
    {
        Some(truongclips_platform_mac::clipboard::revision())
    }
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        None
    }
}

/// Where "Copy for Discord" saves its file: a `Discord` folder inside the clips folder.
#[tauri::command]
pub async fn discord_copy_path(
    state: State<'_, AppState>,
    game_name: String,
) -> Result<String, String> {
    let config_path = state.config_path().to_path_buf();
    let cfg = {
        let _cfg_lock = state
            .config_lock()
            .lock()
            .map_err(|_| "Config mutex poisoned".to_string())?;
        AppConfig::load_or_default(&config_path).unwrap_or_default()
    };
    static DISCORD_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = format!(
        "{}_{}_{}_discord.mp4",
        truongclips_core::sanitize_filename_segment(&game_name),
        chrono::Local::now().format("%Y-%m-%d_%H-%M-%S-%3f"),
        DISCORD_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    );
    Ok(cfg
        .output_dir
        .join("Discord")
        .join(name)
        .to_string_lossy()
        .into_owned())
}

/// Puts a validated media file on the clipboard the way the file manager does, so it pastes into
/// Discord (or a chat, email or folder) as an attachment. Restricted strictly to allowlisted media
/// extensions belonging to library clips, exports, or the configured clips folder.
#[tauri::command]
pub async fn copy_file_to_clipboard(
    app: AppHandle,
    window: tauri::WebviewWindow,
    path: String,
    expected: Option<i64>,
    stamp: Option<String>,
) -> Result<(), String> {
    #[cfg(target_os = "windows")]
    let owner = window.hwnd().map_err(|e| e.to_string())?.0 as isize;
    #[cfg(not(target_os = "windows"))]
    let _ = window;
    tokio::task::spawn_blocking(move || {
        let file = validate_media_input_path(&path).map_err(|e| {
            if stamp.is_some() {
                "prepared_file_changed".to_string()
            } else {
                e
            }
        })?;
        let ext_ok = file.extension().and_then(|e| e.to_str()).is_some_and(|e| {
            matches!(
                e.to_ascii_lowercase().as_str(),
                "mp4"
                    | "mkv"
                    | "mov"
                    | "webm"
                    | "gif"
                    | "webp"
                    | "mp3"
                    | "wav"
                    | "png"
                    | "jpg"
                    | "jpeg"
            )
        });
        if !ext_ok {
            return Err("Only clip and export media files can be copied to the clipboard.".into());
        }
        let st = app.state::<AppState>();
        if !is_allowed_user_artifact_path(&st, &file)? {
            return Err("Only library clips and exports can be copied to the clipboard.".into());
        }
        if let Some(original) = stamp {
            if discord_file_stamp(&file).as_ref() != Ok(&original) {
                return Err("prepared_file_changed".into());
            }
        }
        #[cfg(target_os = "windows")]
        {
            truongclips_platform_win::clipboard::copy_file(&file, owner, expected)
                .map_err(String::from)
        }
        #[cfg(target_os = "macos")]
        {
            truongclips_platform_mac::clipboard::copy_file(&file, expected).map_err(String::from)
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = expected;
            Err("Copying files works on Windows and Mac.".into())
        }
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_retry_rechecks_the_finished_file_without_decoding_it() {
        let path = std::env::temp_dir().join(format!(
            "tc-copy-{}-{}.mp4",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));
        fs::write(&path, b"\0\0\0\x20ftypisomdata").unwrap();
        let stamp = discord_file_stamp(&path).unwrap();
        assert_eq!(stamp, discord_file_stamp(&path).unwrap());
        fs::write(&path, b"\0\0\0\x20ftypisomdifferent").unwrap();
        assert_ne!(stamp, discord_file_stamp(&path).unwrap());
        fs::write(&path, b"truncated").unwrap();
        assert!(discord_file_stamp(&path).is_err());
        fs::remove_file(&path).unwrap();
        assert!(discord_file_stamp(&path).is_err());
    }

    #[test]
    fn discord_never_waits_for_a_game_and_checks_the_final_file() {
        for preset in [
            ExportPreset::Discord10Mb,
            ExportPreset::Discord25Mb,
            ExportPreset::Discord50Mb,
        ] {
            let hdr = share_edit(ClipEditPayload::default(), preset, true);
            assert!(hdr.hdr_to_sdr);
            assert!(!share_edit(hdr, preset, false).hdr_to_sdr);
            assert!(!respects_game_pause(preset, true));
            let limit = u64::from(preset.discord_target_mb().unwrap()) * 1_000_000;
            assert!(check_export_size(preset, limit).is_ok());
            assert!(check_export_size(preset, limit + 1).is_err());
            assert!(check_export_size(preset, 0).is_err());
        }
        assert!(!respects_game_pause(ExportPreset::OriginalQuality, false));
        assert!(respects_game_pause(ExportPreset::OriginalQuality, true));
    }

    fn sample_clip(duration_ms: i64, tracks_json: &str) -> ClipRecord {
        ClipRecord {
            id: "clip-1".into(),
            file_path: "sample.mp4".into(),
            drive_uuid: None,
            game_name: "Game".into(),
            session_id: None,
            created_at: 0,
            duration_ms,
            width: 1920,
            height: 1080,
            fps: 60.0,
            codec: "h264".into(),
            is_hdr: false,
            file_size_bytes: 1024,
            cover_frame_ms: None,
            tracks_json: tracks_json.into(),
            health_json: "{}".into(),
            watched_at: None,
            is_favorite: false,
            deleted_at: None,
            title: None,
        }
    }

    #[test]
    fn camera_file_is_private_to_the_clip_and_optional_for_clean_exports() {
        use truongclips_core::facecam::{FacecamEdit, FacecamTrack, CAMERA_FOLDER};
        let root = std::env::temp_dir().join(format!(
            "tc-layer-{}-{}",
            std::process::id(),
            Utc::now().timestamp_micros()
        ));
        let game = root.join("game.mp4");
        let folder = root.join(CAMERA_FOLDER);
        fs::create_dir_all(&folder).unwrap();
        fs::write(&game, b"clean source").unwrap();
        let mut clip = sample_clip(5_000, "[]");
        clip.file_path = game.to_string_lossy().into_owned();
        clip.health_json=r#"{"facecam":{"id":"03d0a3ff-e466-4d0e-a153-20efce57685a","offset_ms":-125,"duration_ms":5125,"bytes":6}}"#.into();
        let path = FacecamTrack::from_health(&clip.health_json)
            .unwrap()
            .path(&game)
            .unwrap();
        let edit = ClipEditPayload {
            facecam: Some(FacecamEdit::default()),
            ..Default::default()
        };
        let preset = ExportPreset::OriginalQuality;
        clip.file_size_bytes = 12;
        let skip = root.join("private-data");
        let match_pair = || {
            match_missing_clips_in_folder(
                std::slice::from_ref(&clip),
                &root,
                &skip,
                &std::sync::atomic::AtomicBool::new(false),
            )
        };
        assert!(camera_missing(&clip));
        assert_eq!(match_pair(), (vec![], 1));
        assert!(camera_for_export(&clip, &edit, preset).is_err());
        assert!(
            camera_for_export(&clip, &ClipEditPayload::default(), preset)
                .unwrap()
                .is_none()
        );
        for mode in [
            ExportPreset::LosslessKeyframeCopy,
            ExportPreset::AudioMp3,
            ExportPreset::AudioWav,
        ] {
            assert!(camera_for_export(&clip, &edit, mode).unwrap().is_none());
        }
        assert!(share_edit(edit.clone(), preset, true).hdr_to_sdr);
        assert!(!share_edit(edit.clone(), preset, false).hdr_to_sdr);
        fs::write(&path, b"camera").unwrap();
        let layer = camera_for_export(&clip, &edit, preset).unwrap().unwrap();
        assert_eq!((layer.offset_ms, layer.duration_ms), (-125, 5125));
        assert_eq!(fs::read(layer.path).unwrap(), b"camera");
        assert!(!camera_missing(&clip));
        assert_eq!(match_pair(), (vec![(clip.clone(), game.clone())], 0));
        #[cfg(windows)]
        for locked in [&path, &game] {
            use std::os::windows::fs::OpenOptionsExt;
            let hold = fs::OpenOptions::new()
                .read(true)
                .share_mode(1)
                .open(locked)
                .unwrap();
            assert!(remove_clip_files(&clip, false).is_err());
            assert!(path.exists() && game.exists());
            drop(hold);
        }
        fs::write(&game, b"replaced").unwrap();
        assert!(remove_clip_files(&clip, false).is_err());
        assert!(path.exists() && game.exists());
        assert_eq!(match_pair(), (vec![], 1));
        fs::write(&game, b"clean source").unwrap();
        assert_eq!(collect_video_files(&root, &skip, None), vec![game.clone()]);
        assert!(collect_video_files(&folder, &skip, None).is_empty());
        assert!(validate_output_path(path.to_str().unwrap(), &["mp4"], &skip).is_err());
        fs::write(&path, b"changed externally").unwrap();
        assert!(verified_camera(&clip).is_err());
        assert_eq!(match_pair(), (vec![], 1));
        assert!(remove_camera_file(&clip).is_err());
        assert!(path.is_file());
        fs::write(&path, b"camera").unwrap();
        remove_camera_file(&clip).unwrap();
        remove_camera_file(&clip).unwrap();
        assert!(!path.exists());
        assert_eq!(fs::read(&game).unwrap(), b"clean source");
        fs::remove_file(game).unwrap();
        fs::remove_dir(folder).unwrap();
        fs::remove_dir(root).unwrap();
    }

    #[test]
    fn cached_audio_tracks_requires_probe_for_unprobed_zero_duration_clips() {
        assert_eq!(cached_clip_audio_tracks(&sample_clip(0, "[]")), None);
        assert_eq!(
            cached_clip_audio_tracks(&sample_clip(10_000, "[]")),
            Some(0)
        );
        assert_eq!(
            cached_clip_audio_tracks(&sample_clip(0, r#"[{"index":0},{"index":1}]"#)),
            Some(2)
        );
        assert_eq!(
            cached_clip_audio_tracks(&sample_clip(10_000, "not-json")),
            None
        );
    }

    #[test]
    fn x264_fallback_triggers_only_for_hw_and_svtav1_encoders() {
        for enc in [
            "h264_nvenc",
            "hevc_nvenc",
            "av1_nvenc",
            "h264_amf",
            "hevc_qsv",
            "h264_videotoolbox",
            "libsvtav1",
        ] {
            assert!(
                should_fallback_to_x264(enc),
                "{enc} should fall back to libx264 on encoder failure"
            );
        }
        for enc in [
            "libx264",
            "copy",
            "gif",
            "libwebp",
            "libmp3lame",
            "pcm_s16le",
        ] {
            assert!(
                !should_fallback_to_x264(enc),
                "{enc} should not trigger redundant libx264 retry"
            );
        }
    }
}
