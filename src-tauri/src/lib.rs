mod about;
mod auto_update;
mod clip_toast;
#[cfg(test)]
mod command_check;
mod commands;
mod ipc_client;
mod post_update;
mod state;
mod theme;
mod tray_popover;
mod updater;

use state::AppState;
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use truongclips_core::AppConfig;
use updater::UpdaterAppState;

/// Let WebView2 reclaim hidden renderer resources without suspending JS.
/// Export completion, edits and update events still need to run in the tray.
#[cfg(windows)]
fn set_window_memory_target(window: &tauri::WebviewWindow, hidden: bool) {
    use webview2_com::Microsoft::Web::WebView2::Win32::{
        ICoreWebView2_19, COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW,
        COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL,
    };
    use windows_core::Interface;

    let _ = window.with_webview(move |webview| {
        // SAFETY: Tauri invokes this closure on the owning UI thread. Query
        // the interface first so older WebView2 runtimes simply opt out.
        unsafe {
            if let Ok(view) = webview
                .controller()
                .CoreWebView2()
                .and_then(|v| v.cast::<ICoreWebView2_19>())
            {
                let _ = view.SetMemoryUsageTargetLevel(if hidden {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_LOW
                } else {
                    COREWEBVIEW2_MEMORY_USAGE_TARGET_LEVEL_NORMAL
                });
            }
        }
    });
}

/// Shows and focuses the main window (tray menu, mini view's Open button).
fn show_main_window(app: &tauri::AppHandle) {
    #[cfg(target_os = "macos")]
    let _ = app.show();
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

/// Guard so `Cmd+Q` / `ExitRequested` triggers `quit_app` once and lets `ah.exit(0)` finish.
static QUITTING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Notify on each new save. Refreshing the library can wait until gameplay ends.
#[derive(Default)]
struct SaveNotifications {
    last: Option<u64>,
    pending_refresh: bool,
}

impl SaveNotifications {
    /// Returns (show notification, refresh library).
    fn poll(&mut self, current: u64, in_game: bool) -> (bool, bool) {
        let saved = self.last.replace(current).is_some_and(|old| current > old);
        self.pending_refresh |= saved;
        let refresh = !in_game && std::mem::take(&mut self.pending_refresh);
        (saved, refresh)
    }
}

/// True when the computer is signing out, restarting or shutting down: quit without asking.
fn system_is_ending() -> bool {
    #[cfg(target_os = "macos")]
    {
        truongclips_platform_mac::system_is_ending()
    }
    #[cfg(target_os = "windows")]
    {
        truongclips_platform_win::system_is_ending()
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        false
    }
}

/// Quits from the tray menu, the mini view's Quit button, Cmd+Q or Ctrl+Q. While something is
/// running (a recording, a clip save, an export, an update) it asks first; never while the
/// computer is shutting down.
fn quit_app(app: &tauri::AppHandle) {
    if QUITTING.swap(true, std::sync::atomic::Ordering::AcqRel) {
        return;
    }
    let ah = app.clone();
    tauri::async_runtime::spawn(async move {
        if !system_is_ending() {
            let updating = ah
                .try_state::<AppState>()
                .is_some_and(|st| st.is_updating());
            let reason = if updating {
                Some("An update is installing".to_string())
            } else {
                clips_busy_reason(ah.clone()).await
            };
            if let Some(reason) = reason {
                if !system_is_ending() && !confirm_quit(&ah, &reason).await {
                    QUITTING.store(false, std::sync::atomic::Ordering::Release);
                    return;
                }
            }
        }
        finish_quit(ah).await;
    });
}

/// Asks "Quit anyway?" with what's running. True to quit.
async fn confirm_quit(app: &tauri::AppHandle, reason: &str) -> bool {
    use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
    let (tx, rx) = tokio::sync::oneshot::channel();
    app.dialog()
        .message(format!("{reason}. Quitting now stops it."))
        .title("TruongClips is working. Quit anyway?")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Quit anyway".into(),
            "Keep running".into(),
        ))
        .show(move |quit| {
            let _ = tx.send(quit);
        });
    rx.await.unwrap_or(false)
}

/// Stops the recorder cleanly, then exits.
async fn finish_quit(ah: tauri::AppHandle) {
    if let Some(st) = ah.try_state::<AppState>() {
        st.begin_shutdown();
        let _ = ipc_client::send_request_with_timeout(
            st.ipc_endpoint(),
            &truongclips_core::IpcRequest::Shutdown,
            std::time::Duration::from_secs(2),
        )
        .await;
    }
    ah.exit(0);
}

/// Older versions kept everything in a folder named after the app id. Moves it to the standard
/// TruongClips folder once, before anything opens the library. The recorder has the library open,
/// so a running one (usually the previous version, still going after an update) is stopped first;
/// it's started again from the new folder right after.
fn move_data_to_new_folder() {
    use truongclips_core::layout::{self, MoveOutcome};
    if !layout::needs_move() {
        return;
    }
    let endpoint = truongclips_core::default_ipc_endpoint();
    tauri::async_runtime::block_on(async {
        let ping = truongclips_core::IpcRequest::Ping {
            client_version: env!("CARGO_PKG_VERSION").into(),
        };
        if let Ok(truongclips_core::IpcResponse::Pong { pid, .. }) =
            ipc_client::send_request_with_timeout(
                &endpoint,
                &ping,
                std::time::Duration::from_secs(2),
            )
            .await
        {
            let _ = ipc_client::send_request_with_timeout(
                &endpoint,
                &truongclips_core::IpcRequest::Shutdown,
                std::time::Duration::from_secs(5),
            )
            .await;
            let _ = tokio::task::spawn_blocking(move || {
                updater::wait_for_process_exit_pub(pid, std::time::Duration::from_secs(8))
            })
            .await;
        }
    });
    match layout::move_to_standard() {
        MoveOutcome::Moved => tracing::info!("Moved data to the new folder"),
        MoveOutcome::Failed(why) => {
            tracing::error!("Couldn't move data to the new folder, still using the old one: {why}");
        }
        MoveOutcome::Busy => {
            tracing::warn!("The recorder was still moving data; using the old folder for now");
        }
        MoveOutcome::NothingToMove => {}
    }
}

#[tauri::command]
fn show_main_window_cmd(app: tauri::AppHandle) {
    show_main_window(&app);
}

#[tauri::command]
fn quit_app_cmd(app: tauri::AppHandle) {
    quit_app(&app);
}

/// Ctrl+Q on Windows (the shared app shell's name for quitting).
#[tauri::command]
fn request_quit(app: tauri::AppHandle) {
    quit_app(&app);
}

/// The newest lines of `logs/errors.log` (up to 50), for Settings › About's "Copy details".
#[tauri::command]
fn recent_errors(limit: Option<usize>) -> Vec<String> {
    truongclips_core::error_log::recent(limit.unwrap_or(20).min(50))
}

/// A front-end error (an uncaught error or a crashed page) for `logs/errors.log`.
#[tauri::command]
fn log_error(source: String, message: String) {
    let source: String = source
        .chars()
        .filter(char::is_ascii_alphanumeric)
        .take(24)
        .collect();
    let message: String = message.chars().take(2000).collect();
    truongclips_core::error_log::record(&format!("window {source}"), &message);
}

/// What the main window keeps between launches: size, position, maximized and full screen.
pub(crate) const WINDOW_STATE: tauri_plugin_window_state::StateFlags =
    tauri_plugin_window_state::StateFlags::SIZE
        .union(tauri_plugin_window_state::StateFlags::POSITION)
        .union(tauri_plugin_window_state::StateFlags::MAXIMIZED)
        .union(tauri_plugin_window_state::StateFlags::FULLSCREEN);

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        // Must be the first plugin: a second launch focuses the open window and exits before it
        // touches the library, the export queue or temp files.
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
            show_main_window(app);
        }))
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(
            tauri_plugin_window_state::Builder::default()
                .with_state_flags(WINDOW_STATE)
                .with_filter(|label| label == "main")
                .build(),
        )
        .setup(|app| {
            truongclips_core::error_log::init_tracing("app", "info");
            truongclips_core::error_log::install_panic_hook("app");
            move_data_to_new_folder();
            #[cfg(target_os = "macos")]
            truongclips_platform_mac::watch_for_system_ending();
            // How this copy opens if an in-app update started it.
            let relaunch = post_update::take(app.handle());
            // Started by the login entry: open in the tray only, and give the recorder its usual
            // login delay before starting it (the recorder's own login entry normally has by then).
            let started_at_login = std::env::args_os().skip(1).any(|a| a == "--autostart");
            // Created here, after the single-instance check, because start-up housekeeping marks
            // running exports as failed and sweeps temp files.
            let app_state = AppState::initialize()
                .map_err(|e| format!("failed to initialize TruongClips state: {e}"))?;
            app.manage(app_state);
            // Scope asset protocol strictly to verified preview/snapshot subdirectories (never
            // exposing config.json or library.db), plus validated clip output_dir and indexed clip files.
            let state = app.state::<AppState>();
            let canon_data = std::fs::canonicalize(state.home_dir())
                .unwrap_or_else(|_| state.home_dir().to_path_buf());
            let previews_dir = state.cache_dir().join("previews");
            let snapshots_dir = state.cache_dir().join("live_snapshots");
            let fonts_dir = state.data_dir().join("fonts");
            let _ = std::fs::create_dir_all(&previews_dir);
            let _ = std::fs::create_dir_all(&snapshots_dir);
            let _ = std::fs::create_dir_all(&fonts_dir);
            for sub in [&previews_dir, &snapshots_dir, &fonts_dir] {
                if state::has_no_symlink_ancestors(sub)
                    && std::fs::symlink_metadata(sub)
                        .is_ok_and(|m| m.is_dir() && !m.file_type().is_symlink())
                {
                    if let Ok(canon_sub) = std::fs::canonicalize(sub) {
                        let _ = app.asset_protocol_scope().allow_directory(&canon_sub, true);
                    }
                }
            }
            let mut allowed_out_dir: Option<std::path::PathBuf> = None;
            if let Ok(cfg) = AppConfig::load_or_default(state.config_path()) {
                if state::has_no_symlink_ancestors(&cfg.output_dir) {
                    if let Ok(resolved_out) =
                        commands::resolve_path_with_existing_ancestor(&cfg.output_dir)
                    {
                        let overlaps_data =
                            state::path_is_within_canonical(&resolved_out, &canon_data)
                                || state::path_is_within_canonical(&canon_data, &resolved_out);
                        let existing_non_dir =
                            std::fs::symlink_metadata(&resolved_out).is_ok_and(|m| !m.is_dir());
                        if !overlaps_data
                            && !existing_non_dir
                            && !commands::is_bare_filesystem_root(&resolved_out)
                            && !truongclips_core::config::is_unc_or_network_path(&resolved_out)
                        {
                            let _ = app
                                .asset_protocol_scope()
                                .allow_directory(&resolved_out, true);
                            allowed_out_dir = Some(resolved_out);
                        }
                    }
                }
            }
            // Register external clips (outside `output_dir`) asynchronously off the UI startup
            // thread so libraries with thousands of clips never block window creation and never
            // bloat `asset_protocol_scope` with redundant per-file patterns already inside `output_dir`.
            let scope_app = app.handle().clone();
            let scope_data = canon_data.clone();
            tauri::async_runtime::spawn(async move {
                let _ = tokio::task::spawn_blocking(move || {
                    let Some(st) = scope_app.try_state::<AppState>() else {
                        return;
                    };
                    let clip_paths: Vec<String> = match st.db().lock() {
                        Ok(db) => db
                            .list_clips(true)
                            .map(|list| list.into_iter().map(|c| c.file_path).collect())
                            .unwrap_or_default(),
                        Err(_) => Vec::new(),
                    };
                    let mut allowed = std::collections::HashSet::new();
                    for raw_path in clip_paths {
                        let p = std::path::PathBuf::from(&raw_path);
                        let ext_ok = p.extension().and_then(|e| e.to_str()).is_some_and(|ext| {
                            matches!(
                                ext.to_ascii_lowercase().as_str(),
                                "mp4" | "mkv" | "mov" | "webm"
                            )
                        });
                        if !ext_ok
                            || !p.is_absolute()
                            || p.components()
                                .any(|comp| matches!(comp, std::path::Component::ParentDir))
                            || truongclips_core::config::is_unc_or_network_path(&p)
                            || truongclips_core::config::has_windows_verbatim_or_device_prefix(&p)
                            || truongclips_core::config::has_unsafe_windows_component(&p)
                            || !state::has_no_symlink_ancestors(&p)
                        {
                            continue;
                        }
                        if let Ok(meta) = std::fs::symlink_metadata(&p) {
                            if meta.is_file() && !meta.file_type().is_symlink() {
                                if let Ok(canon) = std::fs::canonicalize(&p) {
                                    // Skip clips already covered by `allow_directory(&resolved_out, true)`.
                                    if allowed_out_dir.as_ref().is_some_and(|out| {
                                        state::path_is_within_canonical(&canon, out)
                                    }) {
                                        continue;
                                    }
                                    if !truongclips_core::config::is_unc_or_network_path(&canon)
                                        && !state::path_is_within_canonical(&canon, &scope_data)
                                        && allowed.insert(canon.clone())
                                    {
                                        let _ = scope_app.asset_protocol_scope().allow_file(&canon);
                                    }
                                }
                            }
                        }
                    }
                })
                .await;
            });

            // Auto-start bundled headless daemon silently if it isn't already running.
            let startup_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let Some(st) = startup_app.try_state::<AppState>() else {
                    return;
                };
                // Make sure both login entries match the setting (on by default), so the tray
                // and the recorder start with the computer.
                {
                    let config_path = st.config_path().to_path_buf();
                    let sync_app = startup_app.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let Some(st) = sync_app.try_state::<AppState>() else {
                            return;
                        };
                        let Ok(_lock) = st.autostart_lock().lock() else {
                            return;
                        };
                        if let Ok(cfg) = AppConfig::load_or_default(&config_path) {
                            commands::sync_daemon_autostart(&cfg);
                        }
                    })
                    .await;
                }
                if started_at_login {
                    let delay = AppConfig::load_or_default(st.config_path())
                        .map_or(20, |c| c.daemon.startup_delay_secs.min(120));
                    let extra = if cfg!(target_os = "macos") { 0 } else { 5 };
                    tokio::time::sleep(std::time::Duration::from_secs(u64::from(delay) + extra))
                        .await;
                }
                if st.is_quiescing_or_shutting_down() {
                    return;
                }
                let _start_guard = st.daemon_start_lock().lock().await;
                if st.is_quiescing_or_shutting_down() {
                    return;
                }
                let endpoint = st.ipc_endpoint().to_string();
                let expected_version =
                    option_env!("TRUONGCLIPS_BUILD_VERSION").unwrap_or(env!("CARGO_PKG_VERSION"));
                let ping = truongclips_core::IpcRequest::Ping {
                    client_version: expected_version.into(),
                };
                let mut need_spawn = true;
                if let Ok(truongclips_core::IpcResponse::Pong {
                    protocol_version,
                    daemon_version,
                    pid,
                }) = ipc_client::send_request(&endpoint, &ping).await
                {
                    let version_ok = protocol_version == truongclips_core::IPC_PROTOCOL_VERSION
                        && daemon_version == expected_version;
                    #[cfg(target_os = "macos")]
                    let perms_stale = version_ok
                        && commands::daemon_permissions_lag_behind_gui(&endpoint, st.data_dir())
                            .await;
                    #[cfg(not(target_os = "macos"))]
                    let perms_stale = false;
                    if version_ok && !perms_stale {
                        need_spawn = false;
                    } else {
                        // A stale daemon from a prior version or pre-permission grant survived;
                        // stop it cleanly before launching a fresh child daemon.
                        let _ = ipc_client::send_request_with_timeout(
                            &endpoint,
                            &truongclips_core::IpcRequest::Shutdown,
                            std::time::Duration::from_secs(5),
                        )
                        .await;
                        let _ = tokio::task::spawn_blocking(move || {
                            updater::wait_for_process_exit_pub(
                                pid,
                                std::time::Duration::from_secs(6),
                            )
                        })
                        .await;
                    }
                }
                if need_spawn {
                    // Re-check after awaiting ping so an update quiesce cannot race with spawn.
                    if st.is_quiescing_or_shutting_down() {
                        return;
                    }
                    let ep = endpoint.clone();
                    let spawned =
                        tokio::task::spawn_blocking(move || commands::spawn_daemon_if_offline(&ep))
                            .await
                            .is_ok_and(|r| r.is_ok());
                    if spawned {
                        // Hold `daemon_start_lock` until IPC comes up (bounded by 5s wall clock)
                        // so neither `start_daemon` nor `install_update` can miss the new PID.
                        let deadline =
                            std::time::Instant::now() + std::time::Duration::from_secs(5);
                        while std::time::Instant::now() < deadline {
                            if st.is_shutting_down() {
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
                    }
                }
            });

            // The auto-update switch lives in the TruongClips folder's root, where
            // TruongLauncher looks for it. Older versions kept it in the app id folder.
            let update_home = truongclips_core::layout::standard_home();
            let _ = std::fs::create_dir_all(&update_home);
            if !update_home.join("auto_update.json").exists() {
                if let Ok(old_dir) = app.path().app_local_data_dir() {
                    let _ = std::fs::copy(
                        old_dir.join("auto_update.json"),
                        update_home.join("auto_update.json"),
                    );
                }
            }
            let auto_updater = auto_update::AutoUpdater::load(&update_home);
            app.manage(std::sync::Arc::clone(&auto_updater));
            auto_update::start(
                app.handle(),
                auto_updater,
                auto_update::busy_check(clips_busy_reason),
                auto_update::installer(|app| updater::install_update(app, true)),
            );

            #[allow(unused_mut)]
            let mut builder = WebviewWindowBuilder::new(app, "main", WebviewUrl::default())
                // An automatic update that ran while the window sat in the tray keeps it there.
                .visible(match relaunch {
                    Some(post_update::Relaunch::Hidden) => false,
                    Some(_) => true,
                    None => !started_at_login,
                })
                .title("TruongClips")
                .inner_size(1280.0, 820.0)
                .min_inner_size(960.0, 640.0)
                .background_color(tauri::window::Color(0x19, 0x19, 0x19, 0xff))
                .center();

            #[cfg(target_os = "windows")]
            {
                builder = builder.decorations(false).transparent(false);
            }

            #[cfg(target_os = "macos")]
            {
                builder = builder
                    .title_bar_style(tauri::TitleBarStyle::Overlay)
                    .hidden_title(true)
                    .traffic_light_position(tauri::LogicalPosition::new(20.0, 22.0));
            }

            let main_window = builder.build()?;
            // After an update the user started, bring the window to the front: macOS may start
            // the new copy behind other apps.
            if relaunch == Some(post_update::Relaunch::Open) {
                let _ = main_window.unminimize();
                let _ = main_window.set_focus();
            }

            // Intercept window close when `close_to_tray` is enabled so TruongClips stays visible
            // in the system tray and keeps recording replays in the background.
            let win_handle = main_window.clone();
            #[cfg(windows)]
            let low_memory = {
                let hidden = !main_window.is_visible().unwrap_or(true)
                    || main_window.is_minimized().unwrap_or(false);
                if hidden {
                    set_window_memory_target(&main_window, true);
                }
                std::sync::atomic::AtomicBool::new(hidden)
            };
            main_window.on_window_event(move |event| {
                #[cfg(windows)]
                {
                    let hidden = match event {
                        tauri::WindowEvent::Focused(true) => Some(false),
                        tauri::WindowEvent::Resized(_) | tauri::WindowEvent::Focused(false) => {
                            Some(
                                win_handle.is_minimized().unwrap_or(false)
                                    || !win_handle.is_visible().unwrap_or(true),
                            )
                        }
                        _ => None,
                    };
                    if let Some(hidden) = hidden {
                        if low_memory.swap(hidden, std::sync::atomic::Ordering::Relaxed) != hidden {
                            set_window_memory_target(&win_handle, hidden);
                        }
                    }
                }
                if let tauri::WindowEvent::CloseRequested { api, .. } = event {
                    let app_handle = win_handle.app_handle();
                    let Some(st) = app_handle.try_state::<AppState>() else {
                        return;
                    };
                    if st.is_quiescing_or_shutting_down() {
                        return;
                    }
                    let close_to_tray = AppConfig::load_or_default(st.config_path())
                        .map_or(true, |c| c.daemon.close_to_tray);
                    if close_to_tray {
                        api.prevent_close();
                        #[cfg(target_os = "macos")]
                        if win_handle.is_fullscreen().unwrap_or(false) {
                            let _ = win_handle.set_fullscreen(false);
                            let later = win_handle.clone();
                            std::thread::spawn(move || {
                                std::thread::sleep(std::time::Duration::from_millis(650));
                                let _ = later.hide();
                            });
                            return;
                        }
                        let _ = win_handle.hide();
                        #[cfg(windows)]
                        if !low_memory.swap(true, std::sync::atomic::Ordering::Relaxed) {
                            set_window_memory_target(&win_handle, true);
                        }
                    }
                }
            });

            // Build native system tray icon so users always see TruongClips is running and can
            // reopen the app, save a replay, toggle recording, or quit cleanly.
            let open_item =
                MenuItem::with_id(app, "tray_open", "Open TruongClips", true, None::<&str>)?;
            let save_item =
                MenuItem::with_id(app, "tray_save_replay", "Save Replay", true, None::<&str>)?;
            let toggle_replay_item = MenuItem::with_id(
                app,
                "tray_toggle_replay",
                "Toggle Instant Replay",
                true,
                None::<&str>,
            )?;
            let toggle_rec_item = MenuItem::with_id(
                app,
                "tray_toggle_recording",
                "Start / Stop Recording",
                true,
                None::<&str>,
            )?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item =
                MenuItem::with_id(app, "tray_quit", "Quit TruongClips", true, None::<&str>)?;
            let tray_menu = Menu::with_items(
                app,
                &[
                    &open_item,
                    &save_item,
                    &toggle_replay_item,
                    &toggle_rec_item,
                    &sep,
                    &quit_item,
                ],
            )?;

            let mut tray_builder = TrayIconBuilder::with_id("main-tray")
                .tooltip("TruongClips — Running in background")
                .menu(&tray_menu)
                .show_menu_on_left_click(false)
                .on_tray_icon_event(|tray, event| {
                    // Left click: the mini view. Right click: the menu.
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        rect,
                        ..
                    } = event
                    {
                        tray_popover::toggle_tray_popover(tray.app_handle(), rect);
                    }
                })
                .on_menu_event(|app_handle, event| match event.id().as_ref() {
                    "tray_open" => show_main_window(app_handle),
                    "tray_save_replay" => {
                        let ah = app_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(st) = ah.try_state::<AppState>() {
                                let _ = ipc_client::send_request(
                                    st.ipc_endpoint(),
                                    &truongclips_core::IpcRequest::TriggerSaveReplay { tag: None },
                                )
                                .await;
                            }
                        });
                    }
                    "tray_toggle_replay" => {
                        let ah = app_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(st) = ah.try_state::<AppState>() {
                                let next_enabled = match ipc_client::send_request(
                                    st.ipc_endpoint(),
                                    &truongclips_core::IpcRequest::GetStatus,
                                )
                                .await
                                {
                                    Ok(truongclips_core::IpcResponse::Status(s)) => {
                                        !s.replay_enabled
                                    }
                                    _ => true,
                                };
                                let _ = ipc_client::send_request(
                                    st.ipc_endpoint(),
                                    &truongclips_core::IpcRequest::SetReplayEnabled {
                                        enabled: next_enabled,
                                    },
                                )
                                .await;
                            }
                        });
                    }
                    "tray_toggle_recording" => {
                        let ah = app_handle.clone();
                        tauri::async_runtime::spawn(async move {
                            if let Some(st) = ah.try_state::<AppState>() {
                                let _ = ipc_client::send_request(
                                    st.ipc_endpoint(),
                                    &truongclips_core::IpcRequest::ToggleRecording,
                                )
                                .await;
                            }
                        });
                    }
                    "tray_quit" => quit_app(app_handle),
                    _ => {}
                });
            #[cfg(target_os = "macos")]
            {
                tray_builder =
                    tray_builder.icon_templated(tauri::include_image!("icons/tray-icon.png"));
            }
            #[cfg(not(target_os = "macos"))]
            if let Some(icon) = app.default_window_icon() {
                tray_builder = tray_builder.icon(icon.clone());
            }
            let _ = tray_builder.build(app)?;

            // A game confirmation needs only the daemon counter. Avoid loading the
            // clip library, decoding thumbnails or starting a WebView during play.
            let watcher_app = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                let mut notifications = SaveNotifications::default();
                let mut last_toasted_clip_id: Option<String> = None;
                loop {
                    tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                    let Some(st) = watcher_app.try_state::<AppState>() else {
                        break;
                    };
                    if st.is_shutting_down() {
                        break;
                    }
                    if st.is_quiescing_or_shutting_down() {
                        continue;
                    }
                    let Ok(truongclips_core::IpcResponse::Status(status)) =
                        ipc_client::send_request_with_timeout(
                            st.ipc_endpoint(),
                            &truongclips_core::IpcRequest::GetStatus,
                            std::time::Duration::from_millis(900),
                        )
                        .await
                    else {
                        continue;
                    };
                    let (notify, refresh) =
                        notifications.poll(status.clips_saved, status.game_in_foreground);
                    if refresh {
                        if let Some(main) = watcher_app.get_webview_window("main").filter(|w| {
                            w.is_visible().unwrap_or(false) && !w.is_minimized().unwrap_or(false)
                        }) {
                            // The visible app also polls status. Include the counter
                            // so the two observers do not reload the same library twice.
                            let _ = main.emit("clips-updated", (status.pid, status.clips_saved));
                        }
                    }
                    if !notify {
                        continue;
                    }
                    let indexed = status.last_indexed_id;
                    if indexed.is_some()
                        && status.saves.iter().any(|s| {
                            s.clip_id == indexed
                                && s.phase == truongclips_core::ipc::SavePhase::Canceled
                        })
                    {
                        continue;
                    }
                    let (toast_enabled, toast_secs, discord_mb) =
                        match AppConfig::load_or_default(st.config_path()) {
                            Ok(c) => (
                                c.daemon.borderless_toast_enabled,
                                c.daemon.borderless_toast_secs,
                                c.export.discord_default_target_mb,
                            ),
                            Err(_) => (false, 6, 10),
                        };
                    if !toast_enabled {
                        continue;
                    }
                    #[cfg(target_os = "windows")]
                    if status.game_in_foreground {
                        let _ = watcher_app.run_on_main_thread(move || {
                            if let Err(err) = truongclips_platform_win::game_toast::show(toast_secs)
                            {
                                tracing::warn!("Game clip popup unavailable: {err}");
                            }
                        });
                        continue;
                    }
                    let fetch_app = watcher_app.clone();
                    let newest_opt = tokio::task::spawn_blocking(move || {
                        let st = fetch_app.try_state::<AppState>()?;
                        let db = st.db().lock().ok()?;
                        if let Some(id) = indexed {
                            db.get_clip(&id)
                                .ok()
                                .flatten()
                                .filter(|c| c.deleted_at.is_none())
                        } else {
                            db.newest_active_clip().ok().flatten()
                        }
                    })
                    .await
                    .ok()
                    .flatten();
                    if let Some(newest) = newest_opt {
                        if last_toasted_clip_id.as_deref() != Some(newest.id.as_str()) {
                            last_toasted_clip_id = Some(newest.id.clone());
                            clip_toast::show_clip_toast(
                                &watcher_app,
                                newest,
                                toast_secs,
                                discord_mb,
                            );
                        }
                    }
                }
            });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            theme::get_theme,
            theme::set_theme,
            about::about_info,
            about::open_data_folder,
            about::open_release_notes,
            about::take_version_change,
            show_main_window_cmd,
            quit_app_cmd,
            request_quit,
            log_error,
            recent_errors,
            clip_toast::get_latest_toast_clip,
            clip_toast::dismiss_clip_toast,
            clip_toast::set_toast_paused,
            clip_toast::focus_clip_toast,
            clip_toast::open_clip_from_toast,
            updater::check_update_feed,
            updater::install_native_update,
            auto_update::get_auto_update,
            auto_update::set_auto_update,
            auto_update::set_auto_update_busy,
            commands::get_app_info,
            commands::discord_copy_path,
            commands::copy_file_to_clipboard,
            commands::start_daemon,
            commands::clip_thumbnail,
            commands::get_daemon_status,
            commands::ping_daemon,
            commands::trigger_save_replay,
            commands::toggle_recording,
            commands::capture_control,
            commands::clipboard_revision,
            commands::preview_command,
            commands::set_replay_enabled,
            commands::set_privacy_mode,
            commands::drop_bookmark_live,
            commands::set_capture_target,
            commands::list_monitors,
            commands::list_audio_devices,
            commands::list_cameras,
            commands::test_camera,
            commands::facecam_source,
            commands::detect_competing_recorders,
            commands::stop_competing_recorder,
            commands::list_custom_caption_fonts,
            commands::import_caption_font,
            commands::delete_custom_caption_font,
            commands::create_live_snapshot,
            commands::get_mac_permissions,
            commands::request_mac_permission,
            commands::reset_mac_permissions,
            commands::restart_app,
            commands::dismiss_post_update_marker,
            commands::get_config,
            commands::set_last_page,
            commands::set_caption_model,
            commands::retry_camera,
            commands::stop_camera,
            commands::update_config,
            commands::export_portable_config,
            commands::import_portable_config,
            commands::save_portable_config_file,
            commands::load_portable_config_file,
            commands::reveal_in_folder,
            commands::list_clips,
            commands::check_missing_clips,
            commands::preview_relink_folder,
            commands::apply_relink_folder,
            commands::list_trashed_clips,
            commands::import_folder,
            commands::mark_clip_watched,
            commands::toggle_favorite,
            commands::set_cover_frame,
            commands::rename_clip,
            commands::soft_delete_clip,
            commands::restore_clip,
            commands::permanently_delete_clip,
            commands::empty_trash,
            commands::search_library,
            commands::list_collections,
            commands::create_collection,
            commands::add_clip_to_collection,
            commands::list_collection_clip_ids,
            commands::list_clip_collection_ids,
            commands::rename_collection,
            commands::delete_collection,
            commands::remove_clip_from_collection,
            commands::list_tags,
            commands::upsert_tag,
            commands::tag_clip,
            commands::untag_clip,
            commands::list_clip_tags,
            commands::storage_breakdown,
            commands::list_cleanup_candidates,
            commands::get_clip_edit,
            commands::save_clip_edit,
            commands::list_bookmarks,
            commands::add_bookmark,
            commands::delete_bookmark,
            commands::extract_waveform,
            commands::grab_frame,
            commands::prepare_audio_preview_tracks,
            commands::replace_original_lossless_trim,
            commands::list_export_jobs,
            commands::enqueue_and_run_export,
            commands::cancel_export,
            commands::preview_export_sample,
            commands::stitch_montage,
            commands::list_whisper_models,
            commands::download_whisper_model,
            commands::has_captions,
            commands::get_transcript,
            commands::save_transcript,
            commands::generate_captions,
            commands::cancel_captions,
        ])
        .build(tauri::generate_context!())
        .expect("error while building TruongClips")
        .run(|app_handle, event| {
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen {
                has_visible_windows: false,
                ..
            } = &event
            {
                show_main_window(app_handle);
            }
            if let tauri::RunEvent::ExitRequested { api, code, .. } = &event {
                if code.is_none() && !QUITTING.load(std::sync::atomic::Ordering::Acquire) {
                    api.prevent_exit();
                    quit_app(app_handle);
                }
            }
            if let tauri::RunEvent::Exit = &event {
                if let Some(st) = app_handle.try_state::<AppState>() {
                    st.begin_shutdown();
                    st.cancel_all_and_wait(std::time::Duration::from_secs(3));
                }
            }
        });
}

/// What an automatic update must not cut short: an export, edit, import or download in this
/// window, a recording, or a replay buffer that is recording a game.
async fn clips_busy_reason(app: tauri::AppHandle) -> Option<String> {
    let st = app.try_state::<AppState>()?;
    if let Some(reason) = st.busy_reason() {
        return Some(reason);
    }
    let status = ipc_client::send_request_with_timeout(
        st.ipc_endpoint(),
        &truongclips_core::IpcRequest::GetStatus,
        std::time::Duration::from_secs(3),
    )
    .await;
    match status {
        Ok(truongclips_core::IpcResponse::Status(status)) => {
            if status.recording_transition {
                return Some("A recording is starting or finishing".into());
            }
            if status.saving_replay {
                return Some("A replay clip is being saved".into());
            }
            match status.state {
                truongclips_core::RecorderState::RecordingSession => {
                    Some("A recording is in progress".into())
                }
                truongclips_core::RecorderState::Buffering if status.active_game.is_some() => {
                    Some("A game is being recorded".into())
                }
                _ => None,
            }
        }
        // The recorder isn't running, so there is nothing to interrupt.
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn game_saves_notify_now_and_only_refresh_once_after_switching_away() {
        let mut watcher = super::SaveNotifications::default();
        assert_eq!(watcher.poll(3, false), (false, false));
        assert_eq!(watcher.poll(4, true), (true, false));
        assert_eq!(watcher.poll(4, true), (false, false));
        assert_eq!(watcher.poll(5, true), (true, false));
        assert_eq!(watcher.poll(5, false), (false, true));
        assert_eq!(watcher.poll(5, false), (false, false));
        assert_eq!(watcher.poll(0, true), (false, false));
        assert_eq!(watcher.poll(1, false), (true, true));
    }

    #[test]
    fn every_command_is_registered_listed_and_allowed() {
        crate::command_check::check(
            include_str!("lib.rs"),
            include_str!("../build.rs"),
            &[
                include_str!("../capabilities/main.json"),
                include_str!("../capabilities/tray.json"),
                include_str!("../capabilities/toast.json"),
            ],
        );
    }
}
