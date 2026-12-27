#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::time::Duration;
use tokio::sync::watch;
use tracing::info;
use truongclips_core::default_ipc_endpoint;
use truongclips_daemon::ipc_server::run_ipc_server;

fn parse_delay_secs() -> u64 {
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--delay-secs" {
            if let Some(val) = args.next() {
                if let Ok(secs) = val.parse::<u64>() {
                    return secs.min(120);
                }
            }
        }
    }
    0
}

#[cfg(target_os = "windows")]
fn enable_per_monitor_dpi_awareness() {
    // DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2 == -4isize
    #[link(name = "user32")]
    extern "system" {
        fn SetProcessDpiAwarenessContext(value: isize) -> i32;
    }
    unsafe {
        let _ = SetProcessDpiAwarenessContext(-4);
    }
}

#[cfg(target_os = "windows")]
mod win_session_shutdown {
    use std::ffi::c_void;
    use std::sync::{Arc, Condvar, Mutex, OnceLock};
    use std::time::Duration;
    use tokio::sync::watch;
    use tracing::info;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{HINSTANCE, HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
        PostMessageW, PostQuitMessage, RegisterClassExW, TranslateMessage, CW_USEDEFAULT, MSG,
        WINDOW_EX_STYLE, WM_APP, WM_CLOSE, WM_DESTROY, WM_ENDSESSION, WM_QUERYENDSESSION,
        WNDCLASSEXW, WS_OVERLAPPEDWINDOW,
    };

    const WM_SESSION_GUARD_CLOSE: u32 = WM_APP + 1;

    struct ShutdownState {
        tx: watch::Sender<bool>,
        // `(done, hwnd)` guarded by the same mutex so `signal_done_and_close` can never miss
        // a concurrently created `HWND` and deadlock on `handle.join()`.
        sync: Arc<(Mutex<(bool, isize)>, Condvar)>,
    }

    static SESSION_STATE: OnceLock<ShutdownState> = OnceLock::new();

    unsafe extern "system" fn wnd_proc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let res = std::panic::catch_unwind(|| match msg {
            WM_QUERYENDSESSION => LRESULT(1),
            WM_ENDSESSION => {
                if wparam.0 != 0 {
                    info!("received Windows WM_ENDSESSION; finalizing daemon cleanly");
                    if let Some(st) = SESSION_STATE.get() {
                        let _ = st.tx.send(true);
                        let (lock, cvar) = &*st.sync;
                        if let Ok(mut guard) = lock.lock() {
                            let deadline = std::time::Instant::now() + Duration::from_millis(3500);
                            while !guard.0 {
                                let rem =
                                    deadline.saturating_duration_since(std::time::Instant::now());
                                if rem.is_zero() {
                                    break;
                                }
                                match cvar.wait_timeout(guard, rem) {
                                    Ok((g, _)) => guard = g,
                                    Err(_) => break,
                                }
                            }
                        }
                    }
                }
                LRESULT(0)
            }
            WM_SESSION_GUARD_CLOSE => {
                let _ = unsafe { DestroyWindow(hwnd) };
                LRESULT(0)
            }
            WM_CLOSE => {
                // External graceful close (e.g., `taskkill /IM` without /F, Restart Manager, or
                // installer): trigger daemon shutdown and keep the session window alive until
                // `signal_done_and_close()` tears it down via `WM_SESSION_GUARD_CLOSE`.
                info!("received Windows WM_CLOSE; initiating graceful daemon shutdown");
                if let Some(st) = SESSION_STATE.get() {
                    let _ = st.tx.send(true);
                }
                LRESULT(0)
            }
            WM_DESTROY => {
                unsafe { PostQuitMessage(0) };
                LRESULT(0)
            }
            _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
        });
        res.unwrap_or_else(|_| unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) })
    }

    pub struct SessionWindowGuard {
        sync: Arc<(Mutex<(bool, isize)>, Condvar)>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl SessionWindowGuard {
        pub fn spawn(shutdown_tx: watch::Sender<bool>) -> Self {
            let sync = Arc::new((Mutex::new((false, 0isize)), Condvar::new()));
            let _ = SESSION_STATE.set(ShutdownState {
                tx: shutdown_tx,
                sync: Arc::clone(&sync),
            });
            let sync_thread = Arc::clone(&sync);

            let handle = std::thread::spawn(move || {
                #[link(name = "kernel32")]
                extern "system" {
                    fn GetModuleHandleW(lp_module_name: *const u16) -> *mut c_void;
                }
                let class_name: Vec<u16> = "TruongClipsSessionWindow\0".encode_utf16().collect();
                let hinst = HINSTANCE(unsafe { GetModuleHandleW(std::ptr::null()) });
                let wc = WNDCLASSEXW {
                    cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
                    lpfnWndProc: Some(wnd_proc),
                    hInstance: hinst,
                    lpszClassName: PCWSTR(class_name.as_ptr()),
                    ..Default::default()
                };
                unsafe {
                    let _ = RegisterClassExW(&wc);
                    // Hidden top-level overlapped window (NOT HWND_MESSAGE) so Windows delivers
                    // broadcast WM_QUERYENDSESSION / WM_ENDSESSION on user logoff/shutdown.
                    let Ok(hwnd) = CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        PCWSTR(class_name.as_ptr()),
                        PCWSTR(class_name.as_ptr()),
                        WS_OVERLAPPEDWINDOW,
                        CW_USEDEFAULT,
                        CW_USEDEFAULT,
                        0,
                        0,
                        None,
                        None,
                        Some(hinst),
                        None,
                    ) else {
                        return;
                    };
                    // Publish `hwnd` atomically with checking `done` so fast exits never deadlock.
                    {
                        let (lock, _) = &*sync_thread;
                        match lock.lock() {
                            Ok(mut guard) => {
                                if guard.0 {
                                    let _ = DestroyWindow(hwnd);
                                    return;
                                }
                                guard.1 = hwnd.0 as isize;
                            }
                            Err(_) => {
                                let _ = DestroyWindow(hwnd);
                                return;
                            }
                        }
                    }
                    let mut msg = MSG::default();
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    let (lock, _) = &*sync_thread;
                    if let Ok(mut guard) = lock.lock() {
                        guard.1 = 0;
                    }
                }
            });

            Self {
                sync,
                handle: Some(handle),
            }
        }

        pub fn signal_done_and_close(mut self) {
            let raw_hwnd = {
                let (lock, cvar) = &*self.sync;
                match lock.lock() {
                    Ok(mut guard) => {
                        guard.0 = true;
                        let h = guard.1;
                        cvar.notify_all();
                        h
                    }
                    Err(_) => 0,
                }
            };
            if raw_hwnd != 0 {
                unsafe {
                    let _ = PostMessageW(
                        Some(HWND(raw_hwnd as *mut c_void)),
                        WM_SESSION_GUARD_CLOSE,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
            if let Some(h) = self.handle.take() {
                let _ = h.join();
            }
        }
    }
}

fn main() -> anyhow::Result<()> {
    #[cfg(all(windows, target_arch = "x86_64"))]
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--capture-d3d11")
    {
        enable_per_monitor_dpi_awareness();
        return truongclips_daemon::native_hdr::run();
    }
    recorder_main()
}

#[tokio::main]
async fn recorder_main() -> anyhow::Result<()> {
    #[cfg(target_os = "windows")]
    enable_per_monitor_dpi_awareness();

    truongclips_core::error_log::init_tracing("recorder", "info");
    truongclips_core::error_log::install_panic_hook("recorder");

    // Older versions kept everything in a folder named after the app id. Move it to the
    // standard TruongClips folder before anything opens the library or reads settings.
    match truongclips_core::layout::move_to_standard() {
        truongclips_core::layout::MoveOutcome::Failed(why) => {
            tracing::error!("Couldn't move data to the new folder, still using the old one: {why}")
        }
        truongclips_core::layout::MoveOutcome::Moved => info!("Moved data to the new folder"),
        _ => {}
    }

    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        // A crash or forced stop of an older recorder could leave its screen capture running
        // with nothing to stop it. Clear those out, then make sure it can't happen again.
        // Only ever the copies bundled with this app, never an FFmpeg found on the PATH.
        let app_dir = std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(std::path::Path::to_path_buf));
        #[cfg(target_os = "macos")]
        let app_root = app_dir
            .as_ref()
            .and_then(|dir| dir.parent().map(std::path::Path::to_path_buf));
        #[cfg(not(target_os = "macos"))]
        let app_root = app_dir;
        for tool in ["ffmpeg", "whisper-cli"] {
            let bundled = truongclips_media::locate_binary(tool)
                .filter(|exe| app_root.as_ref().is_some_and(|dir| exe.starts_with(dir)));
            if let Some(exe) = bundled {
                #[cfg(target_os = "windows")]
                let stopped = truongclips_platform_win::stop_orphaned_copies(&exe);
                #[cfg(target_os = "macos")]
                let stopped = truongclips_platform_mac::stop_orphaned_copies(&exe);
                if stopped > 0 {
                    tracing::warn!(
                        "Stopped {stopped} leftover {tool} process(es) from an earlier run"
                    );
                }
            }
        }
        #[cfg(target_os = "windows")]
        if let Err(e) = truongclips_platform_win::close_child_programs_on_exit() {
            tracing::warn!("Could not tie helper programs to the recorder's life: {e}");
        }
    }

    let delay_secs = parse_delay_secs();
    if delay_secs > 0 {
        info!(
            "Delayed silent startup active: waiting {delay_secs}s for USB/Bluetooth audio initialization"
        );
        tokio::time::sleep(Duration::from_secs(delay_secs)).await;
    }

    let endpoint = default_ipc_endpoint();
    let (shutdown_tx, _) = watch::channel(false);

    #[cfg(target_os = "windows")]
    let session_wnd = win_session_shutdown::SessionWindowGuard::spawn(shutdown_tx.clone());

    let ctrlc_tx = shutdown_tx.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            info!("received ctrl-c shutdown signal");
            let _ = ctrlc_tx.send(true);
        }
    });

    #[cfg(unix)]
    {
        let term_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) =
                tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            {
                sig.recv().await;
                info!("received Unix SIGTERM shutdown signal");
                let _ = term_tx.send(true);
            }
        });
    }

    #[cfg(target_os = "windows")]
    {
        let logoff_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) = tokio::signal::windows::ctrl_logoff() {
                sig.recv().await;
                info!("received Windows logoff signal");
                let _ = logoff_tx.send(true);
            }
        });
        let shutdown_sig_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) = tokio::signal::windows::ctrl_shutdown() {
                sig.recv().await;
                info!("received Windows shutdown signal");
                let _ = shutdown_sig_tx.send(true);
            }
        });
        let close_tx = shutdown_tx.clone();
        tokio::spawn(async move {
            if let Ok(mut sig) = tokio::signal::windows::ctrl_close() {
                sig.recv().await;
                info!("received Windows close signal");
                let _ = close_tx.send(true);
            }
        });
    }

    #[cfg(target_os = "macos")]
    truongclips_platform_mac::watch_app_activation(|| {
        truongclips_daemon::hotkeys::FOCUS_CHANGED.notify_one()
    });
    let res = run_ipc_server(endpoint, None, shutdown_tx).await;
    #[cfg(target_os = "windows")]
    session_wnd.signal_done_and_close();
    res
}
