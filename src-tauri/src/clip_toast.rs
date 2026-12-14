//! Non-intrusive corner toast overlay shown briefly after a replay/clip is saved.
//!
//! - Lazily created on first clip save and closed after 60s hidden so its WebView costs zero RAM
//!   while idle.
//! - Shown WITHOUT stealing focus from fullscreen/borderless games (`SW_SHOWNOACTIVATE` on Windows,
//!   `orderFrontRegardless` + `CanJoinAllSpaces | FullScreenAuxiliary` on macOS).
//! - Provides instant one-click Edit, Rename, Favorite, and Copy for Discord actions.

use std::sync::atomic::{AtomicU64, Ordering};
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

static TOAST_SHOWN: AtomicU64 = AtomicU64::new(0);
static LATEST_TOAST_CLIP: parking_lot::Mutex<Option<ClipRecord>> = parking_lot::Mutex::new(None);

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
        .always_on_top(true)
        .skip_taskbar(true)
        .focused(false)
        .visible(false)
        .theme(Some(tauri::Theme::Dark))
        .build()
        .map_err(|err| tracing::warn!("clip toast window build failed: {err}"))
        .ok()?;
    #[cfg(target_os = "macos")]
    configure_macos_nonactivating(&window);
    Some(window)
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

    if let Ok(hwnd) = window.hwnd() {
        let raw = hwnd.0 as isize;
        // SAFETY: Win32 show/topmost without activating the window so games keep focus.
        unsafe {
            ShowWindow(raw, SW_SHOWNOACTIVATE);
            SetWindowPos(
                raw,
                HWND_TOPMOST,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
            );
        }
    } else {
        let _ = window.show();
    }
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

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
fn show_without_focus(window: &WebviewWindow) {
    let _ = window.show();
}

pub fn hide_toast(app: &AppHandle) {
    let Some(toast) = app.get_webview_window(TOAST_LABEL) else {
        return;
    };
    let _ = toast.hide();
    let shown = TOAST_SHOWN.load(Ordering::Acquire);
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(TOAST_IDLE_CLOSE).await;
        if TOAST_SHOWN.load(Ordering::Acquire) == shown && !toast.is_visible().unwrap_or(true) {
            let _ = toast.close();
        }
    });
}

pub fn show_clip_toast(app: &AppHandle, clip: ClipRecord) {
    *LATEST_TOAST_CLIP.lock() = Some(clip.clone());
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
    let size = PhysicalSize::new(
        (TOAST_WIDTH * scale).round() as u32,
        (TOAST_HEIGHT * scale).round() as u32,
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

    TOAST_SHOWN.fetch_add(1, Ordering::AcqRel);
    let _ = toast.emit("clip-toast-payload", &clip);
    show_without_focus(&toast);
}

#[tauri::command]
pub fn get_latest_toast_clip() -> Option<ClipRecord> {
    LATEST_TOAST_CLIP.lock().clone()
}

#[tauri::command]
pub fn dismiss_clip_toast(app: AppHandle) {
    hide_toast(&app);
}

#[tauri::command]
pub fn focus_clip_toast(app: AppHandle) {
    if let Some(toast) = app.get_webview_window(TOAST_LABEL) {
        let _ = toast.set_focus();
    }
}

#[tauri::command]
pub fn open_clip_from_toast(app: AppHandle, clip_id: String) {
    hide_toast(&app);
    if let Some(main) = app.get_webview_window("main") {
        let _ = main.show();
        let _ = main.unminimize();
        let _ = main.set_focus();
        let _ = main.emit("open-clip-in-editor", clip_id);
    }
}
