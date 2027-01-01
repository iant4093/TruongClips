//! Tauri 2 signed GitHub Releases self-updater commands.
//! Sourced from TruongTemplate updater/tauri/updater.rs.

use crate::state::AppState;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tauri::{AppHandle, Emitter, Manager};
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
    fn enter_update_quiesce(&self) -> Result<UpdateLockGuard, String>;
    fn begin_shutdown(&self);
    fn cancel_all_and_wait(&self, timeout: Duration) -> bool;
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
}

impl Drop for UpdateLockGuard {
    fn drop(&mut self) {
        self.flag.store(false, Ordering::SeqCst);
    }
}

pub(crate) fn wait_for_process_exit_pub(pid: u32, timeout: Duration) -> bool {
    wait_for_process_exit(pid, timeout)
}

fn wait_for_process_exit(pid: u32, timeout: Duration) -> bool {
    if pid == 0 {
        return true;
    }
    #[cfg(target_os = "windows")]
    {
        use std::ffi::c_void;
        const SYNCHRONIZE: u32 = 0x0010_0000;
        const PROCESS_QUERY_LIMITED_INFORMATION: u32 = 0x1000;
        const WAIT_OBJECT_0: u32 = 0;
        const STILL_ACTIVE: u32 = 259;
        const ERROR_ACCESS_DENIED: u32 = 5;
        const ERROR_INVALID_PARAMETER: u32 = 87;

        #[link(name = "kernel32")]
        extern "system" {
            fn OpenProcess(
                desired_access: u32,
                inherit_handle: i32,
                process_id: u32,
            ) -> *mut c_void;
            fn WaitForSingleObject(handle: *mut c_void, milliseconds: u32) -> u32;
            fn GetExitCodeProcess(handle: *mut c_void, exit_code: *mut u32) -> i32;
            fn CloseHandle(handle: *mut c_void) -> i32;
            fn GetLastError() -> u32;
        }

        let handle = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
        if !handle.is_null() {
            let ms = timeout.as_millis().min(u32::MAX as u128) as u32;
            let res = unsafe { WaitForSingleObject(handle, ms) };
            unsafe {
                CloseHandle(handle);
            }
            return res == WAIT_OBJECT_0;
        }

        let err = unsafe { GetLastError() };
        if err == ERROR_INVALID_PARAMETER {
            return true;
        }
        if err != ERROR_ACCESS_DENIED {
            return false;
        }

        // Elevated (High-IL) daemon observed from Medium-IL UI denies SYNCHRONIZE; poll via
        // PROCESS_QUERY_LIMITED_INFORMATION / GetExitCodeProcess or until PID disappears.
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let qh = unsafe { OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid) };
            if qh.is_null() {
                if unsafe { GetLastError() } == ERROR_INVALID_PARAMETER {
                    return true;
                }
            } else {
                let mut exit_code: u32 = STILL_ACTIVE;
                let ok = unsafe { GetExitCodeProcess(qh, &mut exit_code) } != 0;
                unsafe {
                    CloseHandle(qh);
                }
                if ok && exit_code != STILL_ACTIVE {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let Ok(ip) = i32::try_from(pid) else {
            return true;
        };
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            let rc = unsafe { kill(ip, 0) };
            if rc == -1 {
                let errno = std::io::Error::last_os_error().raw_os_error();
                // ESRCH (3) on macOS/Linux means the process no longer exists.
                if errno == Some(3) {
                    return true;
                }
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        false
    }
    #[cfg(not(any(target_os = "windows", unix)))]
    {
        let _ = timeout;
        true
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
                notes: Some(format!("Updates aren't working right now: {err}")),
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
            notes: Some(format!("Couldn't reach GitHub: {err}")),
        }),
    }
}

/// Downloads, verifies signature, shuts down active daemon cleanly, installs, and restarts the app.
#[tauri::command]
pub async fn install_native_update(app: AppHandle) -> Result<(), String> {
    install_update(app, false).await
}

/// The install behind the Settings button (`auto` false) and automatic updates (`auto` true).
/// An automatic update checks that it can finish on its own before downloading, checks again
/// that nothing started meanwhile before stopping the recorder, and reopens the app as it was.
pub(crate) async fn install_update(app: AppHandle, auto: bool) -> Result<(), String> {
    let state = app.state::<AppState>();
    let Some(_update_guard) = state.try_lock_update() else {
        return Err("The update is already installing.".into());
    };
    if auto {
        crate::auto_update::can_install_unattended(&app)?;
    } else if let Some(reason) = crate::clips_work_reason(&app, false).await {
        return Err(format!("{reason}. Try again when it finishes."));
    }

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
        .map_err(|e| format!("Updates aren't working right now: {e}"))?;

    let Some(update) = updater
        .check()
        .await
        .map_err(|e| format!("Couldn't check for updates: {e}"))?
    else {
        return Err("You're up to date.".to_string());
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
        .map_err(|e| format!("Couldn't download the update: {e}"))?;

    let hidden = if auto {
        // A recording or export may have started during the download.
        let blocker = match app.try_state::<Arc<crate::auto_update::AutoUpdater>>() {
            Some(au) => au.blocker(&app).await,
            None => None,
        };
        if let Some(reason) = blocker {
            return Err(format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX));
        }
        Some(crate::auto_update::AutoUpdater::relaunch_hidden(&app))
    } else {
        None
    };

    // Check again after the download. Manual installs allow a game to
    // stay open, but never interrupt a save, recording or export.
    if !auto {
        if let Some(reason) = crate::clips_work_reason(&app, false).await {
            return Err(format!("{reason}. Try again when it finishes."));
        }
    }
    let busy = |reason: String| {
        if auto {
            format!("{}{reason}", crate::auto_update::BUSY_ERROR_PREFIX)
        } else {
            reason
        }
    };
    let _daemon_guard = state.daemon_start_lock().lock().await;
    if let Some(reason) = crate::window_work_reason(&app) {
        return Err(busy(reason));
    }
    let _quiesce_guard = state.enter_update_quiesce().map_err(&busy)?;
    let endpoint = state.ipc_endpoint().to_string();
    let ping = truongclips_core::IpcRequest::Ping {
        client_version: option_env!("TRUONGCLIPS_BUILD_VERSION")
            .unwrap_or(env!("CARGO_PKG_VERSION"))
            .into(),
    };
    let daemon_pid =
        match crate::ipc_client::send_if_running(&endpoint, &ping, Duration::from_secs(2)).await {
            Ok(Some(truongclips_core::IpcResponse::Pong { pid, .. })) => Some(pid),
            Ok(None) => None,
            _ => {
                return Err(busy(
                    "The recorder isn't responding. Try again shortly.".into(),
                ))
            }
        };

    async fn respawn_daemon_and_wait(endpoint: &str, state: &AppState) {
        let ep_restart = endpoint.to_string();
        let spawned = tokio::task::spawn_blocking(move || {
            crate::commands::spawn_daemon_if_offline(&ep_restart)
        })
        .await
        .is_ok_and(|r| r.is_ok());
        if spawned {
            let ping = truongclips_core::IpcRequest::Ping {
                client_version: option_env!("TRUONGCLIPS_BUILD_VERSION")
                    .unwrap_or(env!("CARGO_PKG_VERSION"))
                    .into(),
            };
            let deadline = std::time::Instant::now() + Duration::from_secs(5);
            while std::time::Instant::now() < deadline {
                if state.is_shutting_down() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(120)).await;
                if crate::ipc_client::send_request_with_timeout(
                    endpoint,
                    &ping,
                    Duration::from_millis(400),
                )
                .await
                .is_ok()
                {
                    break;
                }
            }
        }
    }

    if let Some(pid) = daemon_pid {
        let quiesce_res = crate::ipc_client::send_request_with_timeout(
            &endpoint,
            &truongclips_core::IpcRequest::QuiesceForUpdate,
            Duration::from_secs(25),
        )
        .await;
        match quiesce_res {
            Ok(truongclips_core::IpcResponse::Error { code, message }) if code == "update_busy" => {
                return Err(busy(message));
            }
            Ok(truongclips_core::IpcResponse::Error { message, .. }) => {
                // Daemon refused/timed out quiesce (e.g. a clip save didn't finish). Wait briefly
                // in case it exited anyway, and respawn if it did so capture isn't left dead.
                let exited = tokio::task::spawn_blocking(move || {
                    wait_for_process_exit(pid, Duration::from_secs(3))
                })
                .await
                .unwrap_or(false);
                if exited {
                    respawn_daemon_and_wait(&endpoint, &state).await;
                }
                return Err(message);
            }
            Err(err) => {
                // Even if the IPC reply timed out while finalizing, wait briefly on PID exit before failing.
                let exited = tokio::task::spawn_blocking(move || {
                    wait_for_process_exit(pid, Duration::from_secs(10))
                })
                .await
                .unwrap_or(false);
                if !exited {
                    return Err(format!(
                        "The recorder didn't stop in time ({err}). Stop any recording and try again."
                    ));
                }
            }
            Ok(_) => {
                let exited = tokio::task::spawn_blocking(move || {
                    wait_for_process_exit(pid, Duration::from_secs(10))
                })
                .await
                .unwrap_or(false);
                if !exited {
                    return Err(
                        "The recorder is still running. Stop any recording and try again.".into(),
                    );
                }
            }
        }
    }

    // On macOS, boot out any LaunchAgent service (including one still sleeping in `--delay-secs`
    // before IPC bind) so launchd cannot wake or respawn the daemon mid-bundle-swap.
    #[cfg(target_os = "macos")]
    {
        let _ = tokio::task::spawn_blocking(|| {
            extern "C" {
                fn geteuid() -> u32;
            }
            let target = format!("gui/{}/com.truong.clips.daemon", unsafe { geteuid() });
            let _ = std::process::Command::new("/bin/launchctl")
                .args(["bootout", &target])
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        })
        .await;
    }

    let cancel_app = app.clone();
    let drained = tokio::task::spawn_blocking(move || {
        cancel_app
            .try_state::<AppState>()
            .map(|st| st.cancel_all_and_wait(Duration::from_secs(5)))
            .unwrap_or(true)
    })
    .await
    .unwrap_or(false);
    if !drained {
        respawn_daemon_and_wait(&endpoint, &state).await;
        return Err(
            "An export or download is still running. Try the update again when it finishes.".into(),
        );
    }

    #[cfg(windows)]
    {
        let ready = tokio::task::spawn_blocking(|| {
            let Ok(exe) = std::env::current_exe() else {
                return true;
            };
            exe.parent().is_none_or(|dir| {
                wait_for_bundled_tools(&dir.join("resources/bin"), Duration::from_secs(2))
            })
        })
        .await
        .unwrap_or(false);
        if !ready {
            respawn_daemon_and_wait(&endpoint, &state).await;
            return Err(busy(
                "A recorder tool is still in use. Try again when it finishes.".into(),
            ));
        }
    }

    // The window can still receive edits while the daemon is shutting down.
    if let Some(reason) = crate::window_work_reason(&app) {
        respawn_daemon_and_wait(&endpoint, &state).await;
        return Err(busy(reason));
    }

    // Only write post_update_relaunch marker on macOS right before bundle swap.
    #[cfg(target_os = "macos")]
    let marker_path = {
        let _ = std::fs::create_dir_all(state.data_dir());
        let p = state.data_dir().join("post_update_relaunch");
        let _ = std::fs::write(&p, "1");
        p
    };

    // The copy that starts after the install opens the way this update asks.
    crate::post_update::mark(&app, hidden);
    let install_res: Result<(), String> =
        match tokio::task::spawn_blocking(move || update.install(bytes)).await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(e)) => Err(e.to_string()),
            Err(e) => Err(e.to_string()),
        };

    if let Err(e) = install_res {
        crate::post_update::clear(&app);
        #[cfg(target_os = "macos")]
        let _ = std::fs::remove_file(&marker_path);
        // Restart the daemon cleanly and wait for IPC readiness under `_daemon_guard` so an
        // immediate retry cannot miss the respawned daemon PID.
        respawn_daemon_and_wait(&endpoint, &state).await;
        return Err(format!("Couldn't install the update: {e}"));
    }

    // Only mark permanent shutdown once installation succeeded and we are restarting.
    state.begin_shutdown();
    relaunch_after_update(&app, auto);
}

/// Restarts the app after installing an update without spawning a duplicate macOS Dock icon.
///
/// Tauri's built-in `app.restart()` runs `/usr/bin/open -n <bundle>` *before* the old process
/// exits, forcing macOS LaunchServices to bind the updated app to a second Dock tile while the
/// pinned tile is still held by the exiting PID. On macOS we spawn a detached waiter
/// (`process_group(0)`) that polls until our PID exits, refreshes LaunchServices registration,
/// and opens the `.app` bundle with plain `/usr/bin/open` (no `-n`) so macOS reuses the pinned
/// Dock tile cleanly. Non-macOS targets (and dev builds outside a `.app`) fall back to `app.restart()`.
/// `background` keeps the new copy from coming to the front (an automatic update).
pub fn relaunch_after_update(app: &AppHandle, background: bool) -> ! {
    #[cfg(not(target_os = "macos"))]
    let _ = background;
    #[cfg(target_os = "macos")]
    {
        if let Ok(exe) = tauri::process::current_binary(&app.env()) {
            if let Some(bundle_root) = macos_app_bundle_root(&exe) {
                use std::os::unix::process::CommandExt;
                use std::process::{Command, Stdio};

                let pid = std::process::id().to_string();
                let script = "pid=\"$1\"; app=\"$2\"; i=0; \
                              while [ \"$i\" -lt 200 ] && kill -0 \"$pid\" 2>/dev/null; do \
                                sleep 0.05; i=$((i + 1)); \
                              done; \
                              /System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister -f \"$app\" >/dev/null 2>&1 || true; \
                              if [ \"$3\" = 1 ]; then /usr/bin/open -g \"$app\"; else /usr/bin/open \"$app\"; fi";
                let spawned = Command::new("/bin/sh")
                    .arg("-c")
                    .arg(script)
                    .arg("--")
                    .arg(&pid)
                    .arg(&bundle_root)
                    .arg(if background { "1" } else { "0" })
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .process_group(0)
                    .spawn();
                if spawned.is_ok() {
                    app.cleanup_before_exit();
                    std::process::exit(0);
                }
            }
        }
    }

    app.restart();
}

#[cfg(target_os = "macos")]
fn macos_app_bundle_root(exe: &std::path::Path) -> Option<std::path::PathBuf> {
    use std::ffi::OsStr;
    use std::path::Component;

    let macos_dir = exe.parent()?;
    if macos_dir.components().next_back() != Some(Component::Normal(OsStr::new("MacOS"))) {
        return None;
    }
    let contents_dir = macos_dir.parent()?;
    if contents_dir.components().next_back() != Some(Component::Normal(OsStr::new("Contents"))) {
        return None;
    }
    let bundle_root = contents_dir.parent()?;
    if bundle_root.extension() != Some(OsStr::new("app")) {
        return None;
    }
    Some(bundle_root.to_path_buf())
}

// NSIS replaces these executables in place. An outstanding FFmpeg process
// can otherwise bring up an Abort/Retry/Ignore dialog halfway through an
// unattended update. Never terminate someone else's process or touch its data.
#[cfg(windows)]
fn wait_for_bundled_tools(bin: &std::path::Path, timeout: Duration) -> bool {
    let deadline = std::time::Instant::now() + timeout;
    loop {
        let busy = [
            "ffmpeg.exe",
            "ffprobe.exe",
            "whisper-cli.exe",
            "sherpa-onnx-offline.exe",
            "truongclips-daemon.exe",
        ]
        .iter()
        .any(|name| {
            // OPEN_EXISTING, with no truncate or data writes. Missing tools
            // can be repaired by Setup. Only a sharing/lock violation is busy.
            std::fs::OpenOptions::new()
                .write(true)
                .open(bin.join(name))
                .is_err_and(|e| matches!(e.raw_os_error(), Some(32 | 33)))
        });
        if !busy {
            return true;
        }
        let remaining = deadline.saturating_duration_since(std::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

#[cfg(all(test, windows))]
#[test]
fn installer_waits_for_locked_helpers_without_modifying_the_files() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = std::env::temp_dir().join(format!("tc-update-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let path = dir.join("ffmpeg.exe");
    assert!(wait_for_bundled_tools(&dir, Duration::ZERO));
    assert!(!path.exists());
    std::fs::write(&path, b"fixture").unwrap();
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(1) // FILE_SHARE_READ
        .open(&path)
        .unwrap();
    assert!(!wait_for_bundled_tools(&dir, Duration::ZERO));
    std::thread::scope(|scope| {
        scope.spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            drop(held);
        });
        assert!(wait_for_bundled_tools(&dir, Duration::from_secs(2)));
    });
    assert_eq!(std::fs::read(&path).unwrap(), b"fixture");
    std::fs::remove_file(&path).unwrap();
    std::fs::remove_dir(dir).unwrap();
}
