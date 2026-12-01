//! OS-level global hotkey listener for the headless daemon (works inside fullscreen games
//! with zero UI process running and zero injection/hooking).

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::mpsc;
use truongclips_core::config::HotkeyConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SaveReplay,
    ToggleRecording,
    DropBookmark,
    TogglePrivacyMode,
}

/// Handle to reload or shut down the OS global hotkey thread cleanly (at-most-once shutdown
/// prevents posting WM_QUIT to a recycled Win32 thread ID).
#[derive(Default)]
pub struct HotkeyController {
    #[cfg(target_os = "windows")]
    reload_tx: Option<std::sync::mpsc::Sender<Option<HotkeyConfig>>>,
    #[cfg(target_os = "windows")]
    thread_id: Option<u32>,
    #[cfg(target_os = "windows")]
    stopped: AtomicBool,
}

impl HotkeyController {
    pub fn reload(&self, config: HotkeyConfig) {
        #[cfg(target_os = "windows")]
        {
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if let (Some(tx), Some(tid)) = (&self.reload_tx, self.thread_id) {
                let _ = tx.send(Some(config));
                use windows::Win32::Foundation::{LPARAM, WPARAM};
                use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
                let _ = unsafe { PostThreadMessageW(tid, WM_APP + 1, WPARAM(0), LPARAM(0)) };
            }
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = config;
        }
    }

    pub fn shutdown(&self) {
        #[cfg(target_os = "windows")]
        {
            if self.stopped.swap(true, Ordering::AcqRel) {
                return;
            }
            if let (Some(tx), Some(tid)) = (&self.reload_tx, self.thread_id) {
                let _ = tx.send(None);
                use windows::Win32::Foundation::{LPARAM, WPARAM};
                use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
                let _ = unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) };
            }
        }
    }
}

impl Drop for HotkeyController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Spawns a background global hotkey thread on Windows using Win32 `RegisterHotKey`.
pub fn spawn_global_hotkeys(
    hotkeys: HotkeyConfig,
    tx: mpsc::Sender<HotkeyAction>,
) -> HotkeyController {
    if cfg!(test)
        || std::env::var("TRUONGCLIPS_DISABLE_CAPTURE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return HotkeyController::default();
    }

    #[cfg(target_os = "windows")]
    {
        let (reload_tx, reload_rx) = std::sync::mpsc::channel::<Option<HotkeyConfig>>();
        let (tid_tx, tid_rx) = std::sync::mpsc::sync_channel::<u32>(1);

        std::thread::spawn(move || {
            use tracing::{info, warn};
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
                MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY,
            };

            let mut init_msg = MSG::default();
            let _ = unsafe { PeekMessageW(&mut init_msg, None, 0, 0, PM_NOREMOVE) };
            let _ = tid_tx.send(unsafe { GetCurrentThreadId() });

            fn register_all(cfg: &HotkeyConfig) -> Vec<(i32, HotkeyAction)> {
                let bindings: &[(i32, &str, HotkeyAction)] = &[
                    (1, &cfg.save_replay, HotkeyAction::SaveReplay),
                    (2, &cfg.toggle_recording, HotkeyAction::ToggleRecording),
                    (3, &cfg.drop_bookmark, HotkeyAction::DropBookmark),
                    (4, &cfg.toggle_privacy_mode, HotkeyAction::TogglePrivacyMode),
                ];

                let mut registered = Vec::new();
                for &(id, combo, action) in bindings {
                    match parse_windows_hotkey(combo) {
                        Some((mods, vk)) => {
                            let flags = HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0);
                            if unsafe { RegisterHotKey(None, id, flags, vk) }.is_ok() {
                                info!("Registered global hotkey {combo} -> {action:?}");
                                registered.push((id, action));
                            } else {
                                warn!(
                                    "Could not register global hotkey {combo} (may be held by another app)"
                                );
                            }
                        }
                        None => {
                            warn!("Invalid or unsupported global hotkey binding '{combo}' for {action:?}");
                        }
                    }
                }
                registered
            }

            fn unregister_all(registered: &mut Vec<(i32, HotkeyAction)>) {
                for (id, _) in registered.drain(..) {
                    let _ = unsafe { UnregisterHotKey(None, id) };
                }
            }

            let mut registered = register_all(&hotkeys);

            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                if msg.message == WM_HOTKEY {
                    let id = msg.wParam.0 as i32;
                    if let Some(&(_, action)) = registered.iter().find(|(rid, _)| *rid == id) {
                        match tx.try_send(action) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                warn!("Dropping burst hotkey event {action:?} (queue full)");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                } else if msg.message == WM_APP + 1 {
                    let mut latest = None;
                    let mut should_exit = false;
                    while let Ok(item) = reload_rx.try_recv() {
                        match item {
                            Some(cfg) => latest = Some(cfg),
                            None => should_exit = true,
                        }
                    }
                    if should_exit {
                        break;
                    }
                    if let Some(new_cfg) = latest {
                        unregister_all(&mut registered);
                        registered = register_all(&new_cfg);
                    }
                }
            }

            unregister_all(&mut registered);

            fn parse_windows_hotkey(combo: &str) -> Option<(u32, u32)> {
                let mut mods = 0u32;
                let mut vk: Option<u32> = None;
                let mut is_fn_key = false;
                for raw in combo.split('+') {
                    let tok = raw.trim().to_ascii_uppercase();
                    if tok.is_empty() {
                        return None;
                    }
                    match tok.as_str() {
                        "ALT" | "OPTION" => mods |= MOD_ALT.0,
                        "CTRL" | "CONTROL" => mods |= MOD_CONTROL.0,
                        "SHIFT" => mods |= MOD_SHIFT.0,
                        "WIN" | "SUPER" | "META" | "CMD" => mods |= MOD_WIN.0,
                        "F1" => {
                            vk = Some(0x70);
                            is_fn_key = true;
                        }
                        "F2" => {
                            vk = Some(0x71);
                            is_fn_key = true;
                        }
                        "F3" => {
                            vk = Some(0x72);
                            is_fn_key = true;
                        }
                        "F4" => {
                            vk = Some(0x73);
                            is_fn_key = true;
                        }
                        "F5" => {
                            vk = Some(0x74);
                            is_fn_key = true;
                        }
                        "F6" => {
                            vk = Some(0x75);
                            is_fn_key = true;
                        }
                        "F7" => {
                            vk = Some(0x76);
                            is_fn_key = true;
                        }
                        "F8" => {
                            vk = Some(0x77);
                            is_fn_key = true;
                        }
                        "F9" => {
                            vk = Some(0x78);
                            is_fn_key = true;
                        }
                        "F10" => {
                            vk = Some(0x79);
                            is_fn_key = true;
                        }
                        "F11" => {
                            vk = Some(0x7A);
                            is_fn_key = true;
                        }
                        "F12" => {
                            vk = Some(0x7B);
                            is_fn_key = true;
                        }
                        "F13" => {
                            vk = Some(0x7C);
                            is_fn_key = true;
                        }
                        "F14" => {
                            vk = Some(0x7D);
                            is_fn_key = true;
                        }
                        "F15" => {
                            vk = Some(0x7E);
                            is_fn_key = true;
                        }
                        "F16" => {
                            vk = Some(0x7F);
                            is_fn_key = true;
                        }
                        "F17" => {
                            vk = Some(0x80);
                            is_fn_key = true;
                        }
                        "F18" => {
                            vk = Some(0x81);
                            is_fn_key = true;
                        }
                        "F19" => {
                            vk = Some(0x82);
                            is_fn_key = true;
                        }
                        "F20" => {
                            vk = Some(0x83);
                            is_fn_key = true;
                        }
                        "F21" => {
                            vk = Some(0x84);
                            is_fn_key = true;
                        }
                        "F22" => {
                            vk = Some(0x85);
                            is_fn_key = true;
                        }
                        "F23" => {
                            vk = Some(0x86);
                            is_fn_key = true;
                        }
                        "F24" => {
                            vk = Some(0x87);
                            is_fn_key = true;
                        }
                        "PRINTSCREEN" | "SNAPSHOT" => {
                            vk = Some(0x2C);
                            is_fn_key = true;
                        }
                        "INSERT" => vk = Some(0x2D),
                        "DELETE" => vk = Some(0x2E),
                        "HOME" => vk = Some(0x24),
                        "END" => vk = Some(0x23),
                        "PAGEUP" => vk = Some(0x21),
                        "PAGEDOWN" => vk = Some(0x22),
                        "SPACE" => vk = Some(0x20),
                        s if s.len() == 1 => {
                            let b = s.as_bytes()[0];
                            if b.is_ascii_alphanumeric() {
                                vk = Some(u32::from(b));
                            } else {
                                return None;
                            }
                        }
                        _ => return None,
                    }
                }
                let key = vk?;
                if mods == 0 && !is_fn_key {
                    return None;
                }
                Some((mods, key))
            }
        });

        let thread_id = tid_rx.recv_timeout(std::time::Duration::from_secs(2)).ok();
        HotkeyController {
            reload_tx: Some(reload_tx),
            thread_id,
            stopped: AtomicBool::new(false),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hotkeys, tx);
        HotkeyController::default()
    }
}
