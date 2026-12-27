//! Non-intrusive corner toast overlay shown briefly after a replay/clip is saved.
//!
//! - Lazily created on first clip save and closed after 60s hidden so its WebView costs zero RAM
//!   while idle.
//! - Shown WITHOUT stealing focus from fullscreen/borderless games:
//!   - Windows: sets `WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST` + disables the Windows
//!     11 DWM outer rectangular border (`DWMWA_BORDER_COLOR = DWMWA_COLOR_NONE`,
//!     `DWMWA_WINDOW_CORNER_PREFERENCE = DWMWCP_DONOTROUND`, `.shadow(false)`), shows via
//!     `SW_SHOWNOACTIVATE`, and hides directly with `SW_HIDE`.
//!   - macOS: uses `NSStatusWindowLevel` + `CanJoinAllSpaces | FullScreenAuxiliary` +
//!     `orderFrontRegardless` / `orderOut`.
//! - Enforces a Rust-side auto-dismiss timer (pausable while hovered/renaming/exporting) so the
//!   popup ALWAYS disappears after the user's configured duration even if JS is throttled.

use serde::Serialize;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tauri::{
    AppHandle, Emitter, Manager, PhysicalPosition, PhysicalSize, Position, WebviewUrl,
    WebviewWindow, WebviewWindowBuilder,
};
use truongclips_core::ClipRecord;

const TOAST_LABEL: &str = "clip-toast";
const TOAST_WIDTH: f64 = 368.0;
const TOAST_HEIGHT: f64 = 152.0;
const TOAST_MARGIN: f64 = 16.0;
const TOAST_IDLE_CLOSE: std::time::Duration = std::time::Duration::from_secs(60);

#[derive(Debug, Clone, Serialize)]
pub struct ToastPayload {
    pub clip: Option<ClipRecord>,
    pub notice: Option<String>,
    pub duration_secs: u32,
    pub discord_mb: u32,
}

static TOAST_SHOWN: AtomicU64 = AtomicU64::new(0);
static TOAST_VISIBLE: AtomicBool = AtomicBool::new(false);
static TOAST_PAUSED: AtomicBool = AtomicBool::new(false);
static LATEST_TOAST_PAYLOAD: parking_lot::Mutex<Option<ToastPayload>> =
    parking_lot::Mutex::new(None);

fn toast_window(app: &AppHandle) -> Option<WebviewWindow> {
    if let Some(window) = app.get_webview_window(TOAST_LABEL) {
        return Some(window);
    }
    let window = WebviewWindowBuilder::new(app, TOAST_LABEL, WebviewUrl::App("toast.html".into()))
        .title("Clip Saved")
        .inner_size(TOAST_WIDTH, TOAST_HEIGHT)
        .resizable(false)
        .decorations(false)
        .transparent(true)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .visible(false)
        .theme(Some(tauri::Theme::Dark))
        .build()
        .map_err(|err| tracing::warn!("clip toast window build failed: {err}"))
        .ok()?;
    #[cfg(target_os = "windows")]
    {
        set_windows_no_activate(&window, true);
        disable_windows_dwm_border(&window);
    }
    #[cfg(target_os = "macos")]
    configure_macos_nonactivating(&window);
    Some(window)
}

#[cfg(target_os = "windows")]
fn set_windows_no_activate(window: &WebviewWindow, no_activate: bool) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongPtrW(hwnd: isize, index: i32) -> isize;
        fn SetWindowLongPtrW(hwnd: isize, index: i32, new_long: isize) -> isize;
    }
    const GWL_EXSTYLE: i32 = -20;
    const WS_EX_NOACTIVATE: isize = 0x0800_0000;
    const WS_EX_TOOLWINDOW: isize = 0x0000_0080;
    const WS_EX_TOPMOST: isize = 0x0000_0008;

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let raw = hwnd.0 as isize;
    // SAFETY: Standard Win32 extended-style toggle on our own live window HWND.
    unsafe {
        let cur = GetWindowLongPtrW(raw, GWL_EXSTYLE);
        let next = if no_activate {
            cur | WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST
        } else {
            (cur & !WS_EX_NOACTIVATE) | WS_EX_TOOLWINDOW | WS_EX_TOPMOST
        };
        SetWindowLongPtrW(raw, GWL_EXSTYLE, next);
    }
}

/// Removes the Windows 11 DWM rectangular outer border around our transparent rounded toast
/// so only the crisp rounded card renders (no highlighted outer square box).
#[cfg(target_os = "windows")]
fn disable_windows_dwm_border(window: &WebviewWindow) {
    #[link(name = "dwmapi")]
    unsafe extern "system" {
        fn DwmSetWindowAttribute(
            hwnd: isize,
            attribute: u32,
            pv_attribute: *const std::ffi::c_void,
            cb_attribute: u32,
        ) -> i32;
    }
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWA_BORDER_COLOR: u32 = 34;
    const DWMWCP_DONOTROUND: u32 = 1;
    const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

    let Ok(hwnd) = window.hwnd() else {
        return;
    };
    let raw = hwnd.0 as isize;
    // SAFETY: Standard Win32 DWM attributes on our own live window HWND.
    unsafe {
        let _ = DwmSetWindowAttribute(
            raw,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            std::ptr::from_ref(&DWMWCP_DONOTROUND).cast(),
            std::mem::size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            raw,
            DWMWA_BORDER_COLOR,
            std::ptr::from_ref(&DWMWA_COLOR_NONE).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

#[cfg(target_os = "macos")]
fn configure_macos_nonactivating(window: &WebviewWindow) {
    use objc2_app_kit::{NSStatusWindowLevel, NSWindow, NSWindowCollectionBehavior};

    let win = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(ptr) = win.ns_window() else {
            return;
        };
        if ptr.is_null() {
            return;
        }
        // SAFETY: `ns_window` returns this live window's `NSWindow`, and we are on the main thread.
        let ns_window = unsafe { &*ptr.cast::<NSWindow>() };
        ns_window.setCollectionBehavior(
            ns_window.collectionBehavior()
                | NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle,
        );
        ns_window.setLevel(NSStatusWindowLevel);
    });
}

#[cfg(target_os = "windows")]
fn show_without_focus(window: &WebviewWindow) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
        fn SetWindowPos(
            hwnd: isize,
            insert_after: isize,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            flags: u32,
        ) -> i32;
    }
    const SW_SHOWNOACTIVATE: i32 = 4;
    const HWND_TOPMOST: isize = -1;
    const SWP_NOMOVE: u32 = 0x0002;
    const SWP_NOSIZE: u32 = 0x0001;
    const SWP_NOACTIVATE: u32 = 0x0010;
    const SWP_SHOWWINDOW: u32 = 0x0040;
    const SWP_FRAMECHANGED: u32 = 0x0020;

    set_windows_no_activate(window, true);
    disable_windows_dwm_border(window);
    if let Ok(hwnd) = window.hwnd() {
        let raw = hwnd.0 as isize;
        // SAFETY: Win32 show/topmost with `WS_EX_NOACTIVATE` + `SW_SHOWNOACTIVATE` so fullscreen
        // and borderless games never lose input focus.
        unsafe {
            SetWindowPos(
                raw,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_FRAMECHANGED | SWP_SHOWWINDOW,
            );
            ShowWindow(raw, SW_SHOWNOACTIVATE);
        }
    } else {
        let _ = window.show();
    }
}

#[cfg(target_os = "windows")]
fn hide_native(window: &WebviewWindow) {
    #[link(name = "user32")]
    unsafe extern "system" {
        fn ShowWindow(hwnd: isize, cmd_show: i32) -> i32;
    }
    const SW_HIDE: i32 = 0;

    set_windows_no_activate(window, true);
    if let Ok(hwnd) = window.hwnd() {
        // SAFETY: Valid HWND belonging to this live window.
        unsafe {
            ShowWindow(hwnd.0 as isize, SW_HIDE);
        }
    }
    let _ = window.hide();
}

#[cfg(target_os = "macos")]
fn show_without_focus(window: &WebviewWindow) {
    use objc2_app_kit::NSWindow;

    let win = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(ptr) = win.ns_window() else {
            return;
        };
        if ptr.is_null() {
            return;
        }
        // SAFETY: `ns_window` returns this live window's `NSWindow`, and we are on the main thread.
        let ns_window = unsafe { &*ptr.cast::<NSWindow>() };
        ns_window.orderFrontRegardless();
    });
}

#[cfg(target_os = "macos")]
fn hide_native(window: &WebviewWindow) {
    use objc2_app_kit::NSWindow;

    let win = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(ptr) = win.ns_window() else {
            return;
        };
        if ptr.is_null() {
            return;
        }
        // SAFETY: `ns_window` returns this live window's `NSWindow`, and we are on the main thread.
        let ns_window = unsafe { &*ptr.cast::<NSWindow>() };
        ns_window.orderOut(None);
    });
    let _ = window.hide();
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn show_without_focus(window: &WebviewWindow) {
    let _ = window.show();
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn hide_native(window: &WebviewWindow) {
    let _ = window.hide();
}

pub fn hide_toast(app: &AppHandle) {
    TOAST_VISIBLE.store(false, Ordering::Release);
    TOAST_PAUSED.store(false, Ordering::Release);
    let Some(toast) = app.get_webview_window(TOAST_LABEL) else {
        return;
    };
    hide_native(&toast);
    let shown = TOAST_SHOWN.load(Ordering::Acquire);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(TOAST_IDLE_CLOSE).await;
        if TOAST_SHOWN.load(Ordering::Acquire) == shown && !TOAST_VISIBLE.load(Ordering::Acquire) {
            let _ = toast.close();
        }
    });
}

fn spawn_auto_hide_watchdog(app: AppHandle, shown_gen: u64, duration_secs: u32) {
    let total_ms = u64::from(duration_secs.clamp(2, 30)) * 1000;
    tauri::async_runtime::spawn(async move {
        let mut remaining_ms = total_ms;
        let step_ms = 100u64;
        loop {
            tokio::time::sleep(std::time::Duration::from_millis(step_ms)).await;
            if TOAST_SHOWN.load(Ordering::Acquire) != shown_gen
                || !TOAST_VISIBLE.load(Ordering::Acquire)
            {
                return;
            }
            if TOAST_PAUSED.load(Ordering::Acquire) {
                continue;
            }
            remaining_ms = remaining_ms.saturating_sub(step_ms);
            if remaining_ms == 0 {
                hide_toast(&app);
                return;
            }
        }
    });
}

pub fn show_clip_toast(
    app: &AppHandle,
    clip: ClipRecord,
    message: &str,
    duration_secs: u32,
    discord_mb: u32,
) {
    show(
        app,
        ToastPayload {
            clip: Some(clip),
            notice: Some(message.to_owned()),
            duration_secs: duration_secs.clamp(2, 30),
            discord_mb,
        },
    );
}

#[cfg(not(windows))]
pub fn show_notice(app: &AppHandle, text: &str, duration_secs: u32) {
    show(
        app,
        ToastPayload {
            clip: None,
            notice: Some(text.to_owned()),
            duration_secs: duration_secs.clamp(2, 30),
            discord_mb: 0,
        },
    );
}

fn show(app: &AppHandle, payload: ToastPayload) {
    let secs = payload.duration_secs;
    *LATEST_TOAST_PAYLOAD.lock() = Some(payload.clone());
    let Some(toast) = toast_window(app) else {
        return;
    };

    let monitor = app
        .primary_monitor()
        .ok()
        .flatten()
        .or_else(|| toast.current_monitor().ok().flatten());
    let scale = monitor
        .as_ref()
        .map(|m| m.scale_factor())
        .unwrap_or_else(|| toast.scale_factor().unwrap_or(1.0));
    let (width, height) = if payload.clip.is_some() {
        (TOAST_WIDTH, TOAST_HEIGHT)
    } else {
        (220.0, 52.0)
    };
    let size = PhysicalSize::new(
        (width * scale).round() as u32,
        (height * scale).round() as u32,
    );
    let margin = (TOAST_MARGIN * scale).round() as i32;
    if let Some(m) = monitor {
        let wa = m.work_area();
        let x = wa.position.x + wa.size.width as i32 - size.width as i32 - margin;
        let y = wa.position.y + wa.size.height as i32 - size.height as i32 - margin;
        let _ = toast.set_position(Position::Physical(PhysicalPosition::new(x, y)));
        let _ = toast.set_size(tauri::Size::Physical(size));
        let _ = toast.set_position(Position::Physical(PhysicalPosition::new(x, y)));
    }

    let shown_gen = TOAST_SHOWN.fetch_add(1, Ordering::AcqRel) + 1;
    TOAST_VISIBLE.store(true, Ordering::Release);
    TOAST_PAUSED.store(false, Ordering::Release);
    let _ = toast.emit("clip-toast-payload", &payload);
    show_without_focus(&toast);
    spawn_auto_hide_watchdog(app.clone(), shown_gen, secs);
}

#[tauri::command]
pub fn get_latest_toast_clip() -> Option<ToastPayload> {
    LATEST_TOAST_PAYLOAD.lock().clone()
}

#[tauri::command]
pub fn dismiss_clip_toast(app: AppHandle) {
    hide_toast(&app);
}

#[tauri::command]
pub fn set_toast_paused(paused: bool) {
    TOAST_PAUSED.store(paused, Ordering::Release);
}

#[tauri::command]
pub fn focus_clip_toast(app: AppHandle) {
    if let Some(toast) = app.get_webview_window(TOAST_LABEL) {
        #[cfg(target_os = "windows")]
        set_windows_no_activate(&toast, false);
        let _ = toast.set_focus();
    }
}

#[tauri::command]
pub fn open_clip_from_toast(app: AppHandle, clip_id: String) {
    hide_toast(&app);
    #[cfg(target_os = "macos")]
    let _ = app.show();
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.show();
        let _ = main.unminimize();
        let _ = main.set_focus();
        let _ = main.emit("open-clip-in-editor", clip_id);
    }
}
