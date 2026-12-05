//! OS-level global hotkey listener for the headless daemon (works inside fullscreen games
//! with zero UI process running and zero injection/hooking).

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(target_os = "windows")]
use std::sync::Arc;
use tokio::sync::mpsc;
use truongclips_core::config::HotkeyConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SaveReplay,
    ToggleRecording,
    DropBookmark,
    TogglePrivacyMode,
}

/// Handle to reload or shut down the OS global hotkey thread cleanly (keeping the thread's
/// `JoinHandle` alive prevents Win32 TID recycling until joined, and at-most-once shutdown
/// guarantees `WM_QUIT` is never posted to an unrelated thread).
#[derive(Default)]
pub struct HotkeyController {
    #[cfg(target_os = "windows")]
    reload_tx: Option<std::sync::mpsc::Sender<Option<HotkeyConfig>>>,
    #[cfg(target_os = "windows")]
    thread_id: Arc<AtomicU32>,
    #[cfg(target_os = "windows")]
    handle: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    #[cfg(target_os = "windows")]
    stopped: AtomicBool,
}

impl HotkeyController {
    pub fn reload(&self, config: HotkeyConfig) {
        #[cfg(target_os = "windows")]
        {
            // Hold `self.handle` across `stopped` check, `is_finished()`, and `PostThreadMessageW`
            // so `shutdown()` cannot join/close the OS thread handle and allow Win32 TID reuse
            // while we are posting the reload message.
            let Ok(guard) = self.handle.lock() else {
                return;
            };
            if self.stopped.load(Ordering::Acquire) {
                return;
            }
            if guard.as_ref().is_none_or(|h| h.is_finished()) {
                return;
            }
            let tid = self.thread_id.load(Ordering::Acquire);
            if tid != 0 {
                if let Some(tx) = &self.reload_tx {
                    let _ = tx.send(Some(config));
                    use windows::Win32::Foundation::{LPARAM, WPARAM};
                    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_APP};
                    let _ = unsafe { PostThreadMessageW(tid, WM_APP + 1, WPARAM(0), LPARAM(0)) };
                }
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
            let join_handle = self.handle.lock().ok().and_then(|mut g| g.take());
            if let Some(handle) = join_handle {
                if handle.is_finished() {
                    let _ = handle.join();
                    return;
                }
                if let Some(tx) = &self.reload_tx {
                    let _ = tx.send(None);
                }
                // Wait briefly for the OS thread to publish its Win32 TID if still starting up.
                let mut tid = self.thread_id.load(Ordering::Acquire);
                for _ in 0..25 {
                    if tid != 0 || handle.is_finished() {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    tid = self.thread_id.load(Ordering::Acquire);
                }
                let mut posted = false;
                if tid != 0 && !handle.is_finished() {
                    use windows::Win32::Foundation::{LPARAM, WPARAM};
                    use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
                    for _ in 0..10 {
                        if unsafe { PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0)) }.is_ok()
                        {
                            posted = true;
                            break;
                        }
                        if handle.is_finished() {
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(10));
                    }
                }
                if posted || handle.is_finished() {
                    let _ = handle.join();
                }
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
        let shared_tid = Arc::new(AtomicU32::new(0));
        let thread_tid = Arc::clone(&shared_tid);

        let join_handle = std::thread::spawn(move || {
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
            let tid = unsafe { GetCurrentThreadId() };
            thread_tid.store(tid, Ordering::Release);
            let _ = tid_tx.send(tid);

            fn register_all(cfg: &HotkeyConfig) -> Vec<(i32, HotkeyAction)> {
                let bindings: &[(i32, &str, HotkeyAction)] = &[
                    (1, &cfg.save_replay, HotkeyAction::SaveReplay),
                    (2, &cfg.toggle_recording, HotkeyAction::ToggleRecording),
                    (3, &cfg.drop_bookmark, HotkeyAction::DropBookmark),
                    (4, &cfg.toggle_privacy_mode, HotkeyAction::TogglePrivacyMode),
                ];

                let mut registered = Vec::new();
                let mut seen_combos = std::collections::HashSet::new();
                for &(id, combo, action) in bindings {
                    match parse_windows_hotkey(combo) {
                        Some((mods, vk)) => {
                            if !seen_combos.insert((mods, vk)) {
                                warn!(
                                    "Duplicate global hotkey binding '{combo}' for {action:?}; skipping redundant registration"
                                );
                                continue;
                            }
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
                        "WIN" | "SUPER" | "META" | "CMD" | "COMMAND" => mods |= MOD_WIN.0,
                        key_tok => {
                            // Reject invalid multi-key combos like "F1+A" or "Ctrl+A+B".
                            if vk.is_some() {
                                return None;
                            }
                            let (code, fn_key) = match key_tok {
                                "F1" => (0x70, true),
                                "F2" => (0x71, true),
                                "F3" => (0x72, true),
                                "F4" => (0x73, true),
                                "F5" => (0x74, true),
                                "F6" => (0x75, true),
                                "F7" => (0x76, true),
                                "F8" => (0x77, true),
                                "F9" => (0x78, true),
                                "F10" => (0x79, true),
                                "F11" => (0x7A, true),
                                "F12" => (0x7B, true),
                                "F13" => (0x7C, true),
                                "F14" => (0x7D, true),
                                "F15" => (0x7E, true),
                                "F16" => (0x7F, true),
                                "F17" => (0x80, true),
                                "F18" => (0x81, true),
                                "F19" => (0x82, true),
                                "F20" => (0x83, true),
                                "F21" => (0x84, true),
                                "F22" => (0x85, true),
                                "F23" => (0x86, true),
                                "F24" => (0x87, true),
                                "PRINTSCREEN" | "SNAPSHOT" => (0x2C, true),
                                "INSERT" => (0x2D, false),
                                "DELETE" => (0x2E, false),
                                "HOME" => (0x24, false),
                                "END" => (0x23, false),
                                "PAGEUP" => (0x21, false),
                                "PAGEDOWN" => (0x22, false),
                                "SPACE" => (0x20, false),
                                "NUMPAD0" => (0x60, false),
                                "NUMPAD1" => (0x61, false),
                                "NUMPAD2" => (0x62, false),
                                "NUMPAD3" => (0x63, false),
                                "NUMPAD4" => (0x64, false),
                                "NUMPAD5" => (0x65, false),
                                "NUMPAD6" => (0x66, false),
                                "NUMPAD7" => (0x67, false),
                                "NUMPAD8" => (0x68, false),
                                "NUMPAD9" => (0x69, false),
                                "NUMPADMULTIPLY" => (0x6A, false),
                                "NUMPADADD" => (0x6B, false),
                                "NUMPADSUBTRACT" => (0x6D, false),
                                "NUMPADDECIMAL" => (0x6E, false),
                                "NUMPADDIVIDE" => (0x6F, false),
                                "VOLUMEMUTE" => (0xAD, true),
                                "VOLUMEDOWN" => (0xAE, true),
                                "VOLUMEUP" => (0xAF, true),
                                "MEDIANEXTTRACK" => (0xB0, true),
                                "MEDIAPREVTRACK" => (0xB1, true),
                                "MEDIASTOP" => (0xB2, true),
                                "MEDIAPLAYPAUSE" => (0xB3, true),
                                s if s.len() == 1 => {
                                    let b = s.as_bytes()[0];
                                    if b.is_ascii_alphanumeric() {
                                        (u32::from(b), false)
                                    } else {
                                        return None;
                                    }
                                }
                                _ => return None,
                            };
                            vk = Some(code);
                            is_fn_key = fn_key;
                        }
                    }
                }
                let key = vk?;
                if mods == 0 && !is_fn_key {
                    return None;
                }
                Some((mods, key))
            }
        });

        let _ = tid_rx.recv_timeout(std::time::Duration::from_secs(2));
        HotkeyController {
            reload_tx: Some(reload_tx),
            thread_id: shared_tid,
            handle: std::sync::Mutex::new(Some(join_handle)),
            stopped: AtomicBool::new(false),
        }
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hotkeys, tx);
        HotkeyController::default()
    }
}
