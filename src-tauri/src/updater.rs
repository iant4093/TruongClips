//! Tauri 2 signed GitHub Releases self-updater commands.
//! Sourced from TruongTemplate updater/tauri/updater.rs.

use crate::state::AppState;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager, State};
use tauri_plugin_updater::UpdaterExt;

#[derive(Debug, Clone, Serialize)]
pub struct UpdateFeedStatus {
    pub available: bool,
    pub version: Option<String>,
    pub notes: Option<String>,
}

/// Minimal state contract expected from the app's `AppState`.
pub trait UpdaterAppState: Send + Sync + 'static {
    fn try_lock_update(&self) -> Option<UpdateLockGuard>;
    fn enter_update_quiesce(&self) -> UpdateLockGuard;
    fn begin_shutdown(&self);
    fn cancel_all_and_wait(&self, timeout: Duration);
    fn data_dir(&self) -> &std::path::Path;
}

pub struct UpdateLockGuard {
    flag: Arc<AtomicBool>,
}

impl UpdateLockGuard {
    pub fn try_acquire(flag: &Arc<AtomicBool>) -> Option<Self> {
        flag.compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .ok()
            .map(|_| Self {
                flag: Arc::clone(flag),
            })
    }

    pub fn set_scoped(flag: &Arc<AtomicBool>) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self {
            flag: Arc::clone(flag),
        }
    }
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

/// Checks `latest.json` from GitHub Releases and returns availability + release notes.
#[tauri::command]
pub async fn check_update_feed(app: AppHandle) -> Result<UpdateFeedStatus, String> {
    let updater = match app
        .updater_builder()
        .timeout(Duration::from_secs(20))
        .build()
    {
        Ok(updater) => updater,
        Err(err) => {
            return Ok(UpdateFeedStatus {
                available: false,
                version: None,
                notes: Some(format!("Updater unavailable: {err}")),
            });
        }
    };

    match updater.check().await {
        Ok(Some(update)) => Ok(UpdateFeedStatus {
            available: true,
            version: Some(update.version),
            notes: update.body,
        }),
        Ok(None) => Ok(UpdateFeedStatus {
            available: false,
            version: None,
            notes: None,
        }),
        Err(err) => Ok(UpdateFeedStatus {
            available: false,
            version: None,
            notes: Some(format!("Update feed unavailable: {err}")),
        }),
    }
}

/// Downloads, verifies signature, shuts down active daemon cleanly, installs, and restarts the app.
#[tauri::command]
pub async fn install_native_update(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let Some(_update_guard) = state.try_lock_update() else {
        return Err("An update installation is already in progress.".into());
    };

    let exit_handle = app.clone();
    let updater = app
        .updater_builder()
        .timeout(Duration::from_secs(120))
        .on_before_exit(move || {
            if let Some(st) = exit_handle.try_state::<AppState>() {
                st.begin_shutdown();
                st.cancel_all_and_wait(Duration::from_secs(3));
            }
            exit_handle.cleanup_before_exit();
        })
        .build()
        .map_err(|e| format!("Updater unavailable: {e}"))?;

    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Failed to check for updates: {e}"))?
    else {
        return Err("No update available.".to_string());
    };

    let downloaded = Arc::new(AtomicU64::new(0));
    let last_emitted = Arc::new(AtomicU64::new(0));
    let progress_app = app.clone();
    let finish_app = app.clone();
    let dl_counter = Arc::clone(&downloaded);
    let emit_counter = Arc::clone(&last_emitted);

    let bytes = update
        .download(
            move |chunk_len, content_length| {
                let total_dl =
                    dl_counter.fetch_add(chunk_len as u64, Ordering::Relaxed) + chunk_len as u64;
                let prev = emit_counter.load(Ordering::Relaxed);
                let should_emit = total_dl.saturating_sub(prev) >= 256 * 1024
                    || content_length.is_some_and(|total| total_dl >= total);
                if should_emit {
                    emit_counter.store(total_dl, Ordering::Relaxed);
                    let _ = progress_app.emit(
                        "desktop-update-progress",
                        serde_json::json!({
                            "downloaded": total_dl,
                            "total": content_length,
                            "finished": false,
                        }),
                    );
                }
            },
            move || {
                let _ = finish_app.emit(
                    "desktop-update-progress",
                    serde_json::json!({
                        "downloaded": downloaded.load(Ordering::Relaxed),
                        "total": serde_json::Value::Null,
                        "finished": true,
                    }),
                );
            },
        )
        .await
        .map_err(|e| format!("Failed to download update: {e}"))?;

    // Quiesce & cleanly shut down the daemon while holding `daemon_start_lock` so no concurrent
    // startup can respawn the daemon while files are being swapped.
    let _quiesce_guard = state.enter_update_quiesce();
    let _daemon_guard = state.daemon_start_lock().lock().await;
    let endpoint = state.ipc_endpoint().to_string();
    let _ = crate::ipc_client::send_request_with_timeout(
        &endpoint,
        &truongclips_core::IpcRequest::QuiesceForUpdate,
        Duration::from_secs(10),
    )
    .await;

    // Wait briefly for the daemon IPC listener to terminate cleanly before replacing files.
    let ping = truongclips_core::IpcRequest::Ping {
        client_version: env!("CARGO_PKG_VERSION").into(),
    };
    for _ in 0..10 {
        if crate::ipc_client::send_request_with_timeout(
            &endpoint,
            &ping,
            Duration::from_millis(300),
        )
        .await
        .is_err()
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }

    let cancel_app = app.clone();
    let _ = tokio::task::spawn_blocking(move || {
        if let Some(st) = cancel_app.try_state::<AppState>() {
            st.cancel_all_and_wait(Duration::from_secs(5));
        }
    })
    .await;

    // Only write post_update_relaunch marker on macOS right before bundle swap.
    #[cfg(target_os = "macos")]
    let marker_path = {
        let _ = std::fs::create_dir_all(state.data_dir());
        let p = state.data_dir().join("post_update_relaunch");
        let _ = std::fs::write(&p, "1");
        p
    };

    let install_res = tokio::task::spawn_blocking(move || update.install(bytes))
        .await
        .map_err(|e| format!("Update install worker failed: {e}"))?;

    if let Err(e) = install_res {
        #[cfg(target_os = "macos")]
        let _ = std::fs::remove_file(&marker_path);
        // Restart the daemon cleanly so replay capture recovers if installation failed or was canceled.
        let ep_restart = endpoint.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = crate::commands::spawn_daemon_if_offline(&ep_restart);
        })
        .await;
        return Err(format!("Failed to install update: {e}"));
    }

    // Only mark permanent shutdown once installation succeeded and we are restarting.
    state.begin_shutdown();
    app.restart();
}
