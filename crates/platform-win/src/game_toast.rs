//! Tiny save status on the foreground monitor. Runs on the app's UI
//! thread so the existing message loop handles painting and dismissal.

use std::cell::Cell;
use std::sync::OnceLock;
use windows::core::{w, Result, HSTRING};
use windows::Win32::Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::*;

thread_local! {
    static POPUP: Cell<Option<HWND>> = const { Cell::new(None) };
}

/// Call from the main thread. A second save renews the timer on the same window.
pub fn show(message: &str, seconds: u32) -> Result<()> {
    // SAFETY: Only query the foreground window for monitor placement and DPI.
    unsafe {
        let game = GetForegroundWindow();
        let monitor = MonitorFromWindow(game, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        GetMonitorInfoW(monitor, &mut info).ok()?;
        let dpi = GetDpiForWindow(game).max(96) as i32;
        let px = |n| n * dpi / 96;
        let (width, height, margin) = (px(208), px(48), px(24));
        let x = info.rcMonitor.right - width - margin;
        let y = info.rcMonitor.bottom - height - margin;
        show_at(message, seconds, x, y, width, height)
    }
}

pub fn dismiss() {
    if let Some(hwnd) = POPUP.get() {
        // SAFETY: The popup and this thread share a message loop.
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
    }
}

fn show_at(message: &str, seconds: u32, x: i32, y: i32, width: i32, height: i32) -> Result<()> {
    static CLASS: OnceLock<u16> = OnceLock::new();
    // SAFETY: We create and manage only our own window on its message thread.
    unsafe {
        let instance = GetModuleHandleW(None)?.into();
        let name = w!("TruongClipsGameToast");
        if CLASS.get().is_none() {
            let atom = RegisterClassW(&WNDCLASSW {
                hInstance: instance,
                lpszClassName: name,
                lpfnWndProc: Some(window_proc),
                ..Default::default()
            });
            if atom == 0 {
                return Err(windows::core::Error::from_thread());
            }
            let _ = CLASS.set(atom);
        }
        let title = HSTRING::from(message);
        let hwnd = match POPUP.get() {
            Some(hwnd) => {
                SetWindowTextW(hwnd, &title)?;
                hwnd
            }
            None => {
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE
                        | WS_EX_TOOLWINDOW
                        | WS_EX_TOPMOST
                        | WS_EX_LAYERED
                        | WS_EX_TRANSPARENT,
                    name,
                    &title,
                    WS_POPUP,
                    x,
                    y,
                    width,
                    height,
                    None,
                    None,
                    Some(instance),
                    None,
                )?;
                // Keep the live confirmation out of the post-roll when
                // supported by the Windows compositor.
                let _ = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE);
                POPUP.set(Some(hwnd));
                hwnd
            }
        };
        let result = SetLayeredWindowAttributes(hwnd, COLORREF(0), 246, LWA_ALPHA)
            .and_then(|()| {
                SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    x,
                    y,
                    width,
                    height,
                    SWP_NOACTIVATE | SWP_SHOWWINDOW,
                )
            })
            .and_then(|()| {
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
                if SetTimer(Some(hwnd), 1, seconds.clamp(2, 30) * 1000, None) == 0 {
                    Err(windows::core::Error::from_thread())
                } else {
                    Ok(())
                }
            });
        if result.is_err() {
            let _ = DestroyWindow(hwnd);
        }
        result
    }
}

unsafe extern "system" fn window_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> LRESULT {
    // SAFETY: All handles are valid for the duration of this window message.
    // Restore the selected font before deleting it and pair BeginPaint with EndPaint.
    unsafe {
        match msg {
            WM_PAINT => {
                let mut paint = PAINTSTRUCT::default();
                let dc = BeginPaint(hwnd, &mut paint);
                let mut area = RECT::default();
                let _ = GetClientRect(hwnd, &mut area);
                let brush = HBRUSH(GetStockObject(DC_BRUSH).0);
                SetDCBrushColor(dc, COLORREF(0x231d19));
                FillRect(dc, &area, brush);
                SetDCBrushColor(dc, COLORREF(0x97d367));
                FillRect(
                    dc,
                    &RECT {
                        right: area.bottom / 10,
                        ..area
                    },
                    brush,
                );
                let font = CreateFontW(
                    -area.bottom / 3,
                    0,
                    0,
                    0,
                    600,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    ANTIALIASED_QUALITY,
                    0,
                    w!("Segoe UI"),
                );
                let previous = SelectObject(dc, font.into());
                SetBkMode(dc, TRANSPARENT);
                SetTextColor(dc, COLORREF(0xffffff));
                let mut text = [0u16; 64];
                let len = GetWindowTextW(hwnd, &mut text).max(0) as usize;
                DrawTextW(
                    dc,
                    &mut text[..len],
                    &mut area,
                    DT_SINGLELINE | DT_CENTER | DT_VCENTER,
                );
                SelectObject(dc, previous);
                let _ = DeleteObject(font.into());
                let _ = EndPaint(hwnd, &paint);
                LRESULT(0)
            }
            WM_TIMER => {
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            WM_NCDESTROY => {
                POPUP.set(None);
                DefWindowProcW(hwnd, msg, w, l)
            }
            _ => DefWindowProcW(hwnd, msg, w, l),
        }
    }
}

#[test]
#[ignore = "requires a Windows desktop"]
fn game_popup_is_nonactivating_click_through_and_dismisses() {
    // Exercise the real window and timer offscreen to avoid a spurious notification.
    show_at("Saving clip…", 2, -30_000, -30_000, 208, 48).unwrap();
    let hwnd = POPUP.get().unwrap();
    // SAFETY: All messages belong to this test thread's temporary window.
    unsafe {
        let mut text = [0; 64];
        let len = GetWindowTextW(hwnd, &mut text) as usize;
        assert_eq!(String::from_utf16_lossy(&text[..len]), "Saving clip…");
        show_at("Clip saved", 2, -30_000, -30_000, 208, 48).unwrap();
        assert_eq!(POPUP.get(), Some(hwnd));
        let len = GetWindowTextW(hwnd, &mut text) as usize;
        assert_eq!(String::from_utf16_lossy(&text[..len]), "Clip saved");
        assert!(IsWindowVisible(hwnd).as_bool());
        assert_ne!(GetForegroundWindow(), hwnd);
        let style = WINDOW_EX_STYLE(GetWindowLongW(hwnd, GWL_EXSTYLE) as u32);
        assert!(
            style.contains(WS_EX_NOACTIVATE | WS_EX_TOPMOST | WS_EX_LAYERED | WS_EX_TRANSPARENT)
        );
        let mut msg = MSG::default();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(4);
        while POPUP.get().is_some() && std::time::Instant::now() < deadline {
            if PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            } else {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        }
        assert!(POPUP.get().is_none());
    }
}
