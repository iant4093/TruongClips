use crate::ipc_client;
use crate::state::AppState;
use serde::Serialize;
use tauri::State;
use truongclips_core::{
    AppConfig, ClipRecord, DaemonStatus, IpcRequest, IpcResponse, LibrarySearchHit, PlatformKind,
};

#[derive(Debug, Clone, Serialize)]
pub struct AppInfo {
    pub name: String,
    pub version: String,
    pub platform: PlatformKind,
    pub ipc_endpoint: String,
    pub releases_url: String,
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

#[tauri::command]
pub fn get_app_info(state: State<'_, AppState>) -> AppInfo {
    AppInfo {
        name: "TruongClips".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        platform: PlatformKind::current(),
        ipc_endpoint: state.ipc_endpoint().to_string(),
        releases_url: "https://github.com/iant4093/TruongClips/releases".into(),
    }
}

#[tauri::command]
pub async fn get_daemon_status(
    state: State<'_, AppState>,
) -> Result<DaemonConnectionResult, String> {
    match ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::GetStatus).await {
        Ok(IpcResponse::Status(status)) => Ok(DaemonConnectionResult {
            connected: true,
            status: Some(status),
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
        client_version: env!("CARGO_PKG_VERSION").into(),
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
    match ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::TriggerSaveReplay { tag })
        .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn toggle_recording(state: State<'_, AppState>) -> Result<String, String> {
    match ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::ToggleRecording).await? {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub async fn set_privacy_mode(state: State<'_, AppState>, enabled: bool) -> Result<String, String> {
    match ipc_client::send_request(
        state.ipc_endpoint(),
        &IpcRequest::SetPrivacyMode { enabled },
    )
    .await?
    {
        IpcResponse::Ack { message } => Ok(message),
        IpcResponse::Error { message, .. } => Err(message),
        other => Err(format!("Unexpected IPC response: {other:?}")),
    }
}

#[tauri::command]
pub fn get_config(state: State<'_, AppState>) -> Result<AppConfig, String> {
    AppConfig::load_or_default(state.config_path()).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn update_config(
    state: State<'_, AppState>,
    config: AppConfig,
) -> Result<AppConfig, String> {
    config
        .save_atomic(state.config_path())
        .map_err(|e| e.to_string())?;
    let _ = ipc_client::send_request(state.ipc_endpoint(), &IpcRequest::ReloadConfig).await;
    Ok(config)
}

#[tauri::command]
pub fn list_clips(
    state: State<'_, AppState>,
    include_deleted: Option<bool>,
) -> Result<Vec<ClipRecord>, String> {
    let db = state
        .db()
        .lock()
        .map_err(|_| "Database mutex poisoned".to_string())?;
    db.list_clips(include_deleted.unwrap_or(false))
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub fn search_library(
    state: State<'_, AppState>,
    query: String,
    limit: Option<usize>,
) -> Result<Vec<LibrarySearchHit>, String> {
    let db = state
        .db()
        .lock()
        .map_err(|_| "Database mutex poisoned".to_string())?;
    db.search_fts(&query, limit.unwrap_or(50))
        .map_err(|e| e.to_string())
}
