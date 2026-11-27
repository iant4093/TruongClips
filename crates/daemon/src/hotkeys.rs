//! OS-level global hotkey listener for the headless daemon (works inside fullscreen games
//! with zero UI process running and zero injection/hooking).

use tokio::sync::mpsc;
use truongclips_core::config::HotkeyConfig;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SaveReplay,
    ToggleRecording,
    DropBookmark,
    TogglePrivacyMode,
}

/// Spawns a background global hotkey thread on Windows using Win32 `RegisterHotKey`.
pub fn spawn_global_hotkeys(hotkeys: HotkeyConfig, tx: mpsc::UnboundedSender<HotkeyAction>) {
    if cfg!(test)
        || std::env::var("TRUONGCLIPS_DISABLE_CAPTURE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
    {
        return;
    }

    #[cfg(target_os = "windows")]
    {
        std::thread::spawn(move || {
            use tracing::{info, warn};
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
                MOD_NOREPEAT, MOD_SHIFT,
            };
            use windows::Win32::UI::WindowsAndMessaging::{GetMessageW, MSG, WM_HOTKEY};

            let bindings: &[(i32, &str, HotkeyAction)] = &[
                (1, &hotkeys.save_replay, HotkeyAction::SaveReplay),
                (2, &hotkeys.toggle_recording, HotkeyAction::ToggleRecording),
                (3, &hotkeys.drop_bookmark, HotkeyAction::DropBookmark),
                (
                    4,
                    &hotkeys.toggle_privacy_mode,
                    HotkeyAction::TogglePrivacyMode,
                ),
            ];

            let mut registered = Vec::new();
            for &(id, combo, action) in bindings {
                if let Some((mods, vk)) = parse_windows_hotkey(combo) {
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
            }

            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.as_bool() {
                if msg.message == WM_HOTKEY {
                    let id = msg.wParam.0 as i32;
                    if let Some(&(_, action)) = registered.iter().find(|(rid, _)| *rid == id) {
                        if tx.send(action).is_err() {
                            break;
                        }
                    }
                }
            }

            for (id, _) in registered {
                let _ = unsafe { UnregisterHotKey(None, id) };
            }

            fn parse_windows_hotkey(combo: &str) -> Option<(u32, u32)> {
                let mut mods = 0u32;
                let mut vk: Option<u32> = None;
                for raw in combo.split('+') {
                    let tok = raw.trim().to_ascii_uppercase();
                    match tok.as_str() {
                        "ALT" | "OPTION" => mods |= MOD_ALT.0,
                        "CTRL" | "CONTROL" => mods |= MOD_CONTROL.0,
                        "SHIFT" => mods |= MOD_SHIFT.0,
                        "F1" => vk = Some(0x70),
                        "F2" => vk = Some(0x71),
                        "F3" => vk = Some(0x72),
                        "F4" => vk = Some(0x73),
                        "F5" => vk = Some(0x74),
                        "F6" => vk = Some(0x75),
                        "F7" => vk = Some(0x76),
                        "F8" => vk = Some(0x77),
                        "F9" => vk = Some(0x78),
                        "F10" => vk = Some(0x79),
                        "F11" => vk = Some(0x7A),
                        "F12" => vk = Some(0x7B),
                        s if s.len() == 1 => {
                            let b = s.as_bytes()[0];
                            if b.is_ascii_alphanumeric() {
                                vk = Some(u32::from(b));
                            }
                        }
                        _ => {}
                    }
                }
                vk.map(|key| (mods, key))
            }
        });
    }

    #[cfg(not(target_os = "windows"))]
    {
        let _ = (hotkeys, tx);
    }
}
