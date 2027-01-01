//! OS-level global hotkey listener for the headless daemon (works inside fullscreen games
//! with zero UI process running and zero injection/hooking).

#[cfg(target_os = "windows")]
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
#[cfg(target_os = "windows")]
use std::sync::Arc;
use tokio::sync::mpsc;
use truongclips_core::config::HotkeyConfig;

/// Coalesce foreground changes. Never inspect windows or wait on the recorder
/// from inside the OS callback.
pub static FOCUS_CHANGED: tokio::sync::Notify = tokio::sync::Notify::const_new();

#[cfg(windows)]
unsafe extern "system" fn foreground_changed(
    _: windows::Win32::UI::Accessibility::HWINEVENTHOOK,
    _: u32,
    _: windows::Win32::Foundation::HWND,
    _: i32,
    _: i32,
    _: u32,
    _: u32,
) {
    FOCUS_CHANGED.notify_one();
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyAction {
    SaveReplay(Option<std::time::Instant>),
    /// Triggered by spoken wake phrase ("Clip that"): chimes immediately on recognition, then
    /// cuts off cleanly at `phrase_ended_at + wake_word_post_secs` (trimming segment rollover tail).
    VoiceSaveReplay {
        phrase_ended_at: std::time::Instant,
    },
    Command {
        index: usize,
        binding_id: u64,
        pressed_at: Option<std::time::Instant>,
        seconds: Option<u32>,
        offset: bool,
        voice_at: Option<std::time::Instant>,
    },
    ToggleRecording,
    DropBookmark,
    TogglePrivacyMode,
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
impl HotkeyAction {
    fn pressed(mut self) -> Self {
        if let Self::Command { pressed_at, .. } | Self::SaveReplay(pressed_at) = &mut self {
            *pressed_at = Some(std::time::Instant::now());
        }
        self
    }
}

#[cfg(any(target_os = "windows", target_os = "macos"))]
fn all_bindings(cfg: &HotkeyConfig) -> impl Iterator<Item = (&str, HotkeyAction)> {
    [
        (cfg.save_replay.as_str(), HotkeyAction::SaveReplay(None)),
        (&cfg.toggle_recording, HotkeyAction::ToggleRecording),
        (&cfg.drop_bookmark, HotkeyAction::DropBookmark),
        (&cfg.toggle_privacy_mode, HotkeyAction::TogglePrivacyMode),
    ]
    .into_iter()
    .chain(
        cfg.commands
            .iter()
            .enumerate()
            .filter(|(_, c)| c.enabled && !c.shortcut.is_empty())
            .map(|(index, c)| {
                (
                    c.shortcut.as_str(),
                    HotkeyAction::Command {
                        index,
                        binding_id: c.binding_id(),
                        pressed_at: None,
                        seconds: None,
                        offset: false,
                        voice_at: None,
                    },
                )
            }),
    )
}

/// Handle to reload or shut down the OS global hotkey thread cleanly (keeping the thread's
/// `JoinHandle` alive prevents Win32 TID recycling until joined, and at-most-once shutdown
/// guarantees `WM_QUIT` is never posted to an unrelated thread).
#[derive(Default)]
pub struct HotkeyController {
    #[cfg(target_os = "windows")]
    states: Arc<std::sync::Mutex<std::collections::BTreeMap<String, String>>>,
    #[cfg(target_os = "windows")]
    reload_tx: Option<std::sync::mpsc::Sender<Option<HotkeyConfig>>>,
    #[cfg(target_os = "windows")]
    thread_id: Arc<AtomicU32>,
    #[cfg(target_os = "windows")]
    handle: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    #[cfg(target_os = "windows")]
    stopped: AtomicBool,
    #[cfg(target_os = "macos")]
    mac: Option<mac::MacHotkeys>,
}

impl HotkeyController {
    pub(crate) fn states(&self) -> std::collections::BTreeMap<String, String> {
        #[cfg(windows)]
        {
            self.states.lock().map(|s| s.clone()).unwrap_or_default()
        }
        #[cfg(target_os = "macos")]
        {
            self.mac.as_ref().map(|m| m.states()).unwrap_or_default()
        }
        #[cfg(not(any(windows, target_os = "macos")))]
        std::collections::BTreeMap::new()
    }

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
        #[cfg(target_os = "macos")]
        if let Some(mac) = &self.mac {
            mac.reload(&config);
        }
        #[cfg(not(any(target_os = "windows", target_os = "macos")))]
        {
            let _ = config;
        }
    }

    pub fn shutdown(&self) {
        #[cfg(target_os = "macos")]
        if let Some(mac) = &self.mac {
            mac.shutdown();
        }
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

#[cfg(windows)]
fn register_missing(
    cfg: &HotkeyConfig,
    registered: &mut Vec<(i32, HotkeyAction)>,
    first: bool,
    parse: impl Fn(&str) -> Option<(u32, u32)>,
    mut register: impl FnMut(i32, u32, u32) -> bool,
) -> bool {
    let mut seen = std::collections::HashSet::new();
    let mut pending = false;
    for (pos, (combo, action)) in all_bindings(cfg).enumerate() {
        let id = pos as i32 + 1;
        let Some((mods, vk)) = parse(combo).filter(|&key| seen.insert(key)) else {
            if first {
                tracing::warn!("Invalid or duplicate hotkey for {action:?}");
            }
            continue;
        };
        if registered.iter().any(|&(key, _)| key == id) {
            continue;
        }
        if register(id, mods, vk) {
            registered.push((id, action));
        } else {
            pending = true;
            if first {
                tracing::warn!("Global hotkey {combo} busy, will retry");
            }
        }
    }
    pending
}

#[cfg(windows)]
#[derive(Default)]
struct RetryTimer {
    id: usize,
    attempt: usize,
}

#[cfg(windows)]
impl RetryTimer {
    fn delay(&self) -> u32 {
        [2_000, 5_000, 15_000, 30_000, 60_000][self.attempt.min(4)]
    }

    fn arm(&mut self) {
        // A windowless timer posts to the existing hotkey thread. No polling
        // thread or periodic wakeup when all the bindings are registered.
        // SAFETY: called on the message loop thread, with no callback.
        self.id = unsafe {
            windows::Win32::UI::WindowsAndMessaging::SetTimer(None, 0, self.delay(), None)
        };
        self.attempt = self.attempt.saturating_add(1);
        if self.id == 0 {
            tracing::warn!("Could not schedule hotkey retry");
        }
    }

    fn cancel(&mut self) {
        if self.id != 0 {
            // SAFETY: kill only our thread's outstanding timer.
            let _ = unsafe { windows::Win32::UI::WindowsAndMessaging::KillTimer(None, self.id) };
            self.id = 0;
        }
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
        let states = Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new()));
        let worker_states = Arc::clone(&states);

        let join_handle = std::thread::spawn(move || {
            use tracing::warn;
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::Input::KeyboardAndMouse::{
                RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL,
                MOD_NOREPEAT, MOD_SHIFT, MOD_WIN,
            };
            use windows::Win32::UI::WindowsAndMessaging::{
                GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_APP, WM_HOTKEY, WM_TIMER,
            };

            let mut init_msg = MSG::default();
            let _ = unsafe { PeekMessageW(&mut init_msg, None, 0, 0, PM_NOREMOVE) };
            let tid = unsafe { GetCurrentThreadId() };
            thread_tid.store(tid, Ordering::Release);
            let _ = tid_tx.send(tid);

            let register = |cfg: &HotkeyConfig, registered: &mut Vec<_>, timer: &mut RetryTimer| {
                if register_missing(
                    cfg,
                    registered,
                    timer.attempt == 0,
                    parse_windows_hotkey,
                    |id, mods, vk| {
                        let flags = HOT_KEY_MODIFIERS(mods | MOD_NOREPEAT.0);
                        // SAFETY: thread-bound registrations with stable, unique ids.
                        unsafe { RegisterHotKey(None, id, flags, vk) }.is_ok()
                    },
                ) {
                    timer.arm();
                }
            };

            fn unregister_all(registered: &mut Vec<(i32, HotkeyAction)>) {
                for (id, _) in registered.drain(..) {
                    let _ = unsafe { UnregisterHotKey(None, id) };
                }
            }

            let mut hotkeys = hotkeys;
            let mut registered = Vec::new();
            let mut timer = RetryTimer::default();
            register(&hotkeys, &mut registered, &mut timer);

            // `RegisterHotKey` never fires while some fullscreen games have focus (games that
            // read the keyboard through raw input or exclusive input turn off app hotkeys). A
            // low-level keyboard hook sees every key press before the game does, so the clip
            // keys work there too. It only watches: keys still reach the game unchanged, and
            // this thread runs at high priority so it never holds up a key press.
            fn hook_bindings(cfg: &HotkeyConfig) -> Vec<(u32, u32, HotkeyAction)> {
                let mut out: Vec<(u32, u32, HotkeyAction)> = Vec::new();
                for (combo, action) in all_bindings(cfg) {
                    if let Some((mods, vk)) = parse_windows_hotkey(combo) {
                        if !out.iter().any(|&(m, v, _)| m == mods && v == vk) {
                            out.push((mods, vk, action));
                        }
                    }
                }
                out
            }
            {
                use windows::Win32::System::Threading::{
                    GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
                };
                let _ = unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) };
            }
            win_hook::set(hook_bindings(&hotkeys), tx.clone());
            let hook = win_hook::install();
            let publish = |cfg: &HotkeyConfig, registered: &[(i32, HotkeyAction)]| {
                let mut seen = std::collections::HashSet::new();
                let entries = all_bindings(cfg).enumerate().map(|(i, (combo, _))| {
                    let state = match parse_windows_hotkey(combo) {
                        Some(key) if seen.insert(key) => {
                            if registered.iter().any(|(id, _)| *id == i as i32 + 1) {
                                "registered"
                            } else if hook.is_some() {
                                "fallback"
                            } else {
                                "conflict"
                            }
                        }
                        _ => "conflict",
                    };
                    (combo.to_owned(), state.to_owned())
                });
                if let Ok(mut states) = worker_states.lock() {
                    *states = entries.collect();
                }
            };
            publish(&hotkeys, &registered);
            if hook.is_none() {
                warn!(
                    "Could not watch the keyboard in fullscreen games; using standard hotkeys only"
                );
            }

            use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent};
            use windows::Win32::UI::WindowsAndMessaging::{
                EVENT_SYSTEM_FOREGROUND, WINEVENT_OUTOFCONTEXT,
            };
            // An out-of-context hook delivers notifications on this existing message loop.
            let focus = unsafe {
                SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(foreground_changed),
                    0,
                    0,
                    WINEVENT_OUTOFCONTEXT,
                )
            };
            if focus.0.is_null() {
                warn!("Foreground notification unavailable, using periodic checks");
            }
            let mut msg = MSG::default();
            while unsafe { GetMessageW(&mut msg, None, 0, 0) }.0 > 0 {
                if msg.message == WM_HOTKEY {
                    let id = msg.wParam.0 as i32;
                    if let Some(&(_, action)) = registered.iter().find(|(rid, _)| *rid == id) {
                        // The keyboard hook already handled this press.
                        if hook.is_some() && win_hook::fired_recently(action) {
                            continue;
                        }
                        match tx.try_send(action.pressed()) {
                            Ok(()) => {}
                            Err(mpsc::error::TrySendError::Full(_)) => {
                                warn!("Dropping burst hotkey event {action:?} (queue full)");
                            }
                            Err(mpsc::error::TrySendError::Closed(_)) => break,
                        }
                    }
                } else if msg.message == WM_TIMER && timer.id != 0 && msg.wParam.0 == timer.id {
                    timer.cancel();
                    let before = registered.len();
                    register(&hotkeys, &mut registered, &mut timer);
                    if registered.len() != before {
                        publish(&hotkeys, &registered);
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
                        timer.cancel();
                        timer.attempt = 0;
                        unregister_all(&mut registered);
                        hotkeys = new_cfg;
                        register(&hotkeys, &mut registered, &mut timer);
                        publish(&hotkeys, &registered);
                        win_hook::set(hook_bindings(&hotkeys), tx.clone());
                    }
                }
            }

            timer.cancel();
            unregister_all(&mut registered);
            if !focus.0.is_null() {
                let _ = unsafe { UnhookWinEvent(focus) };
            }
            win_hook::uninstall(hook);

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
                                "TAB" => (0x09, false),
                                "BACKSPACE" => (0x08, false),
                                "ARROWLEFT" => (0x25, false),
                                "ARROWUP" => (0x26, false),
                                "ARROWRIGHT" => (0x27, false),
                                "ARROWDOWN" => (0x28, false),
                                "EQUAL" | "=" => (0xBB, false),
                                "MINUS" | "-" => (0xBD, false),
                                "BRACKETLEFT" | "[" => (0xDB, false),
                                "BRACKETRIGHT" | "]" => (0xDD, false),
                                "BACKSLASH" | "\\" => (0xDC, false),
                                "SEMICOLON" | ";" => (0xBA, false),
                                "QUOTE" | "'" => (0xDE, false),
                                "COMMA" | "," => (0xBC, false),
                                "PERIOD" | "." => (0xBE, false),
                                "SLASH" | "/" => (0xBF, false),
                                "BACKQUOTE" | "GRAVE" | "`" => (0xC0, false),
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
            states,
            reload_tx: Some(reload_tx),
            thread_id: shared_tid,
            handle: std::sync::Mutex::new(Some(join_handle)),
            stopped: AtomicBool::new(false),
        }
    }

    #[cfg(target_os = "macos")]
    {
        HotkeyController {
            mac: Some(mac::MacHotkeys::spawn(&hotkeys, tx)),
        }
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (hotkeys, tx);
        HotkeyController::default()
    }
}

/// Splits a combo like `Cmd+Shift+F10` into modifier bits (Alt 1, Ctrl 2, Shift 4, Cmd/Win 8) and
/// the upper-cased key name. Returns `None` for an empty token or more than one non-modifier key.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn split_combo(combo: &str) -> Option<(u32, String)> {
    let mut mods = 0u32;
    let mut key: Option<String> = None;
    for raw in combo.split('+') {
        let tok = raw.trim().to_ascii_uppercase();
        match tok.as_str() {
            "" => return None,
            "ALT" | "OPTION" => mods |= 1,
            "CTRL" | "CONTROL" => mods |= 2,
            "SHIFT" => mods |= 4,
            "WIN" | "SUPER" | "META" | "CMD" | "COMMAND" => mods |= 8,
            _ => {
                if key.is_some() {
                    return None;
                }
                key = Some(tok);
            }
        }
    }
    Some((mods, key?))
}

/// macOS virtual key code (ANSI layout) for a key name, and whether it may be used alone.
#[cfg_attr(not(any(target_os = "macos", test)), allow(dead_code))]
fn mac_keycode(key: &str) -> Option<(u16, bool)> {
    const LETTERS: [(u8, u16); 36] = [
        (b'A', 0),
        (b'S', 1),
        (b'D', 2),
        (b'F', 3),
        (b'H', 4),
        (b'G', 5),
        (b'Z', 6),
        (b'X', 7),
        (b'C', 8),
        (b'V', 9),
        (b'B', 11),
        (b'Q', 12),
        (b'W', 13),
        (b'E', 14),
        (b'R', 15),
        (b'Y', 16),
        (b'T', 17),
        (b'1', 18),
        (b'2', 19),
        (b'3', 20),
        (b'4', 21),
        (b'6', 22),
        (b'5', 23),
        (b'9', 25),
        (b'7', 26),
        (b'8', 28),
        (b'0', 29),
        (b'O', 31),
        (b'U', 32),
        (b'I', 34),
        (b'P', 35),
        (b'L', 37),
        (b'J', 38),
        (b'K', 40),
        (b'N', 45),
        (b'M', 46),
    ];
    if key.len() == 1 {
        let b = key.as_bytes()[0];
        if let Some(&(_, code)) = LETTERS.iter().find(|(c, _)| *c == b) {
            return Some((code, false));
        }
        return match b {
            b'=' => Some((24, false)),
            b'-' => Some((27, false)),
            b'[' => Some((33, false)),
            b']' => Some((30, false)),
            b'\\' => Some((42, false)),
            b';' => Some((41, false)),
            b'\'' => Some((39, false)),
            b',' => Some((43, false)),
            b'.' => Some((47, false)),
            b'/' => Some((44, false)),
            b'`' => Some((50, false)),
            _ => None,
        };
    }
    let code = match key {
        "F1" => 122,
        "F2" => 120,
        "F3" => 99,
        "F4" => 118,
        "F5" => 96,
        "F6" => 97,
        "F7" => 98,
        "F8" => 100,
        "F9" => 101,
        "F10" => 109,
        "F11" => 103,
        "F12" => 111,
        "F13" => 105,
        "F14" => 107,
        "F15" => 113,
        "F16" => 106,
        "F17" => 64,
        "F18" => 79,
        "F19" => 80,
        "F20" => 90,
        "SPACE" => 49,
        "TAB" => 48,
        "BACKSPACE" => 51,
        "ARROWLEFT" => 123,
        "ARROWRIGHT" => 124,
        "ARROWDOWN" => 125,
        "ARROWUP" => 126,
        "EQUAL" => 24,
        "MINUS" => 27,
        "BRACKETLEFT" => 33,
        "BRACKETRIGHT" => 30,
        "BACKSLASH" => 42,
        "SEMICOLON" => 41,
        "QUOTE" => 39,
        "COMMA" => 43,
        "PERIOD" => 47,
        "SLASH" => 44,
        "BACKQUOTE" | "GRAVE" => 50,
        "INSERT" | "HELP" => 114,
        "DELETE" => 117,
        "HOME" => 115,
        "END" => 119,
        "PAGEUP" => 116,
        "PAGEDOWN" => 121,
        "NUMPAD0" => 82,
        "NUMPAD1" => 83,
        "NUMPAD2" => 84,
        "NUMPAD3" => 85,
        "NUMPAD4" => 86,
        "NUMPAD5" => 87,
        "NUMPAD6" => 88,
        "NUMPAD7" => 89,
        "NUMPAD8" => 91,
        "NUMPAD9" => 92,
        "NUMPADMULTIPLY" => 67,
        "NUMPADADD" => 69,
        "NUMPADSUBTRACT" => 78,
        "NUMPADDECIMAL" => 65,
        "NUMPADDIVIDE" => 75,
        // PrintScreen maps to F13 (105) on macOS keyboards.
        "PRINTSCREEN" | "SNAPSHOT" => 105,
        // macOS NX_SYSDEFINED media keys (bit 15 marks NX key type so they never collide with 0..127).
        "VOLUMEUP" => 0x8000,
        "VOLUMEDOWN" => 0x8001,
        "VOLUMEMUTE" => 0x8007,
        "MEDIAPLAYPAUSE" => 0x8010,
        "MEDIANEXTTRACK" => 0x8011,
        "MEDIAPREVTRACK" => 0x8012,
        _ => return None,
    };
    let standalone = key.starts_with('F')
        || matches!(
            key,
            "PRINTSCREEN"
                | "SNAPSHOT"
                | "VOLUMEUP"
                | "VOLUMEDOWN"
                | "VOLUMEMUTE"
                | "MEDIAPLAYPAUSE"
                | "MEDIANEXTTRACK"
                | "MEDIAPREVTRACK"
        );
    Some((code, standalone))
}

#[cfg(target_os = "windows")]
mod win_hook {
    //! Low-level keyboard hook for the clip keys. Watch-only: every key goes on to the game.
    use super::HotkeyAction;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    use tokio::sync::mpsc;
    use windows::Win32::Foundation::{HINSTANCE, LPARAM, LRESULT, WPARAM};
    use windows::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState;
    use windows::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, SetWindowsHookExW, UnhookWindowsHookEx, HC_ACTION, HHOOK, KBDLLHOOKSTRUCT,
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    /// A press the hook saw also comes in as `WM_HOTKEY` when no game blocks hotkeys; that
    /// copy is ignored within this window.
    const SAME_PRESS: Duration = Duration::from_millis(750);

    struct State {
        /// (modifier bits as in `RegisterHotKey`, virtual key, action)
        bindings: Vec<(u32, u32, HotkeyAction)>,
        tx: Option<mpsc::Sender<HotkeyAction>>,
        /// The key of a combo that is held down, so holding it fires once.
        held: Option<u32>,
        fired: Vec<(HotkeyAction, Instant)>,
    }

    static STATE: Mutex<State> = Mutex::new(State {
        bindings: Vec::new(),
        tx: None,
        held: None,
        fired: Vec::new(),
    });

    pub fn set(bindings: Vec<(u32, u32, HotkeyAction)>, tx: mpsc::Sender<HotkeyAction>) {
        if let Ok(mut st) = STATE.lock() {
            st.bindings = bindings;
            st.tx = Some(tx);
            st.held = None;
        }
    }

    pub fn fired_recently(action: HotkeyAction) -> bool {
        STATE.lock().is_ok_and(|st| {
            st.fired
                .iter()
                .any(|&(a, at)| a == action && at.elapsed() < SAME_PRESS)
        })
    }

    pub fn install() -> Option<HHOOK> {
        let module = unsafe { GetModuleHandleW(None) }.ok().map(HINSTANCE::from);
        unsafe { SetWindowsHookExW(WH_KEYBOARD_LL, Some(keyboard_proc), module, 0) }.ok()
    }

    pub fn uninstall(hook: Option<HHOOK>) {
        if let Some(h) = hook {
            let _ = unsafe { UnhookWindowsHookEx(h) };
        }
        if let Ok(mut st) = STATE.lock() {
            st.bindings.clear();
            st.tx = None;
            st.held = None;
        }
    }

    fn is_down(vk: i32) -> bool {
        (unsafe { GetAsyncKeyState(vk) }) < 0
    }

    /// Modifier keys held right now, as `MOD_ALT` 1, `MOD_CONTROL` 2, `MOD_SHIFT` 4, `MOD_WIN` 8.
    fn modifiers_down() -> u32 {
        let mut mods = 0;
        if is_down(0x12) {
            mods |= 1;
        }
        if is_down(0x11) {
            mods |= 2;
        }
        if is_down(0x10) {
            mods |= 4;
        }
        if is_down(0x5B) || is_down(0x5C) {
            mods |= 8;
        }
        mods
    }

    unsafe extern "system" fn keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 && lparam.0 != 0 {
            // SAFETY: for `WH_KEYBOARD_LL`, `lparam` points to a `KBDLLHOOKSTRUCT` for this call.
            let vk = unsafe { (*(lparam.0 as *const KBDLLHOOKSTRUCT)).vkCode };
            let msg = wparam.0 as u32;
            // Never wait here: every key press on the PC waits for this function.
            if let Ok(mut st) = STATE.try_lock() {
                if msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN {
                    if st.held != Some(vk) {
                        let mods = modifiers_down();
                        let hit = st
                            .bindings
                            .iter()
                            .find(|&&(m, v, _)| v == vk && m == mods)
                            .map(|&(_, _, a)| a);
                        if let Some(action) = hit {
                            st.held = Some(vk);
                            let now = Instant::now();
                            st.fired
                                .retain(|&(_, at)| now.duration_since(at) < SAME_PRESS);
                            st.fired.push((action, now));
                            if let Some(tx) = st.tx.as_ref() {
                                let _ = tx.try_send(action.pressed());
                            }
                        }
                    }
                } else if (msg == WM_KEYUP || msg == WM_SYSKEYUP) && st.held == Some(vk) {
                    st.held = None;
                }
            }
        }
        unsafe { CallNextHookEx(None, code, wparam, lparam) }
    }
}

#[cfg(target_os = "macos")]
mod mac {
    //! Global hotkeys through a listen-only Quartz event tap on a dedicated run-loop thread.
    //! The tap only observes key presses and never changes or swallows them. macOS asks the user
    //! once to allow Input Monitoring; until they do, the thread checks again every few seconds.

    use super::{mac_keycode, split_combo, HotkeyAction};
    use std::ffi::c_void;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};
    use tokio::sync::mpsc;
    use tracing::{info, warn};
    use truongclips_core::config::HotkeyConfig;

    type CallbackFn = extern "C" fn(*mut c_void, u32, *mut c_void, *mut c_void) -> *mut c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGEventTapCreate(
            tap: u32,
            place: u32,
            options: u32,
            events_of_interest: u64,
            callback: CallbackFn,
            user_info: *mut c_void,
        ) -> *mut c_void;
        fn CGEventTapEnable(tap: *mut c_void, enable: bool);
        fn CGEventGetIntegerValueField(event: *mut c_void, field: u32) -> i64;
        fn CGEventGetFlags(event: *mut c_void) -> u64;
        fn CGPreflightListenEventAccess() -> bool;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFRunLoopCommonModes: *const c_void;
        fn CFMachPortCreateRunLoopSource(
            alloc: *const c_void,
            port: *mut c_void,
            order: isize,
        ) -> *mut c_void;
        fn CFRunLoopGetCurrent() -> *mut c_void;
        fn CFRunLoopAddSource(rl: *mut c_void, source: *mut c_void, mode: *const c_void);
        fn CFRunLoopRun();
        fn CFRunLoopStop(rl: *mut c_void);
        fn CFMachPortInvalidate(port: *mut c_void);
        fn CFRelease(cf: *const c_void);
    }

    const SESSION_TAP: u32 = 1;
    const HEAD_INSERT: u32 = 0;
    const LISTEN_ONLY: u32 = 1;
    const KEY_DOWN: u32 = 10;
    const NX_SYSDEFINED: u32 = 14;
    const TAP_DISABLED_BY_TIMEOUT: u32 = 0xFFFF_FFFE;
    const TAP_DISABLED_BY_USER_INPUT: u32 = 0xFFFF_FFFF;
    const FIELD_AUTOREPEAT: u32 = 8;
    const FIELD_KEYCODE: u32 = 9;
    const FLAG_SHIFT: u64 = 0x0002_0000;
    const FLAG_CONTROL: u64 = 0x0004_0000;
    const FLAG_ALT: u64 = 0x0008_0000;
    const FLAG_COMMAND: u64 = 0x0010_0000;

    #[link(name = "AppKit", kind = "framework")]
    extern "C" {}

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const std::ffi::c_char) -> *mut c_void;
        fn sel_registerName(name: *const std::ffi::c_char) -> *const c_void;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    /// Extracts `(0x8000 | nx_key)` on non-repeat key-down from a macOS `NX_SYSDEFINED` media key event.
    fn decode_nx_media_key_down(event: *mut c_void) -> Option<u16> {
        let pool = unsafe { objc_autoreleasePoolPush() };
        let res = (|| {
            let cls = unsafe { objc_getClass(c"NSEvent".as_ptr()) };
            if cls.is_null() {
                return None;
            }
            let sel_from_cg = unsafe { sel_registerName(c"eventWithCGEvent:".as_ptr()) };
            let from_cg: unsafe extern "C" fn(
                *mut c_void,
                *const c_void,
                *mut c_void,
            ) -> *mut c_void =
                unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
            let ns_ev = unsafe { from_cg(cls, sel_from_cg, event) };
            if ns_ev.is_null() {
                return None;
            }
            let sel_subtype = unsafe { sel_registerName(c"subtype".as_ptr()) };
            let get_subtype: unsafe extern "C" fn(*mut c_void, *const c_void) -> i16 =
                unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
            // NX_SUBTYPE_AUX_CONTROL_BUTTONS == 8
            if unsafe { get_subtype(ns_ev, sel_subtype) } != 8 {
                return None;
            }
            let sel_data1 = unsafe { sel_registerName(c"data1".as_ptr()) };
            let get_data1: unsafe extern "C" fn(*mut c_void, *const c_void) -> isize =
                unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
            let data1 = unsafe { get_data1(ns_ev, sel_data1) } as u64;
            let key_code = ((data1 & 0xFFFF_0000) >> 16) as u16;
            let key_flags = data1 & 0x0000_FFFF;
            let key_state = (key_flags & 0xFF00) >> 8;
            let is_repeat = (key_flags & 0x1) != 0;
            // 0x0A == NX_KEYDOWN
            if key_state == 0x0A && !is_repeat {
                Some(0x8000 | key_code)
            } else {
                None
            }
        })();
        unsafe { objc_autoreleasePoolPop(pool) };
        res
    }

    type Bindings = Arc<Mutex<Vec<(u64, u16, HotkeyAction)>>>;

    struct TapContext {
        tap: AtomicUsize,
        bindings: Bindings,
        tx: mpsc::Sender<HotkeyAction>,
    }

    pub struct MacHotkeys {
        bindings: Bindings,
        config: Mutex<HotkeyConfig>,
        run_loop: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Mutex<Option<std::thread::JoinHandle<()>>>,
    }

    fn build_bindings(cfg: &HotkeyConfig) -> Vec<(u64, u16, HotkeyAction)> {
        let entries = super::all_bindings(cfg);
        let mut out: Vec<(u64, u16, HotkeyAction)> = Vec::new();
        for (combo, action) in entries {
            let parsed = split_combo(combo)
                .and_then(|(mods, key)| mac_keycode(&key).map(|(code, alone)| (mods, code, alone)));
            match parsed {
                Some((mods, code, alone)) if mods != 0 || alone => {
                    let mut flags = 0u64;
                    if mods & 1 != 0 {
                        flags |= FLAG_ALT;
                    }
                    if mods & 2 != 0 {
                        flags |= FLAG_CONTROL;
                    }
                    if mods & 4 != 0 {
                        flags |= FLAG_SHIFT;
                    }
                    if mods & 8 != 0 {
                        flags |= FLAG_COMMAND;
                    }
                    if out.iter().any(|&(f, c, _)| f == flags && c == code) {
                        warn!("Duplicate global hotkey binding '{combo}' for {action:?}; skipping");
                        continue;
                    }
                    info!("Global hotkey {combo} -> {action:?}");
                    out.push((flags, code, action));
                }
                _ => warn!("Invalid or unsupported global hotkey binding '{combo}' for {action:?}"),
            }
        }
        out
    }

    extern "C" fn tap_callback(
        _proxy: *mut c_void,
        event_type: u32,
        event: *mut c_void,
        user_info: *mut c_void,
    ) -> *mut c_void {
        // SAFETY: `user_info` is the `TapContext` owned by the tap thread for the tap's lifetime.
        let ctx = unsafe { &*(user_info as *const TapContext) };
        if event_type == TAP_DISABLED_BY_TIMEOUT || event_type == TAP_DISABLED_BY_USER_INPUT {
            let tap = ctx.tap.load(Ordering::Acquire);
            if tap != 0 {
                unsafe { CGEventTapEnable(tap as *mut c_void, true) };
            }
            return event;
        }
        if event.is_null() {
            return event;
        }
        let code = if event_type == KEY_DOWN {
            if unsafe { CGEventGetIntegerValueField(event, FIELD_AUTOREPEAT) } != 0 {
                return event;
            }
            (unsafe { CGEventGetIntegerValueField(event, FIELD_KEYCODE) }) as u16
        } else if event_type == NX_SYSDEFINED {
            let Some(media_code) = decode_nx_media_key_down(event) else {
                return event;
            };
            media_code
        } else {
            return event;
        };
        let flags = unsafe { CGEventGetFlags(event) }
            & (FLAG_SHIFT | FLAG_CONTROL | FLAG_ALT | FLAG_COMMAND);
        let action = ctx.bindings.lock().ok().and_then(|b| {
            b.iter()
                .find(|&&(f, c, _)| f == flags && c == code)
                .map(|&(_, _, a)| a)
        });
        if let Some(action) = action {
            if let Err(mpsc::error::TrySendError::Full(_)) = ctx.tx.try_send(action.pressed()) {
                warn!("Dropping burst hotkey event {action:?} (queue full)");
            }
        }
        event
    }

    impl MacHotkeys {
        pub fn spawn(cfg: &HotkeyConfig, tx: mpsc::Sender<HotkeyAction>) -> Self {
            let bindings: Bindings = Arc::new(Mutex::new(build_bindings(cfg)));
            let run_loop = Arc::new(AtomicUsize::new(0));
            let stop = Arc::new(AtomicBool::new(false));
            let thread_bindings = Arc::clone(&bindings);
            let thread_run_loop = Arc::clone(&run_loop);
            let thread_stop = Arc::clone(&stop);
            let handle = std::thread::Builder::new()
                .name("mac-hotkeys".into())
                .spawn(move || run_tap(thread_bindings, tx, thread_run_loop, thread_stop))
                .ok();
            Self {
                bindings,
                config: Mutex::new(cfg.clone()),
                run_loop,
                stop,
                handle: Mutex::new(handle),
            }
        }

        pub fn states(&self) -> std::collections::BTreeMap<String, String> {
            let (Ok(cfg), Ok(active)) = (self.config.lock(), self.bindings.lock()) else {
                return Default::default();
            };
            let running = self.run_loop.load(Ordering::SeqCst) != 0;
            let states = super::all_bindings(&cfg)
                .map(|(combo, action)| {
                    let state = if running && active.iter().any(|(_, _, a)| *a == action) {
                        "registered"
                    } else {
                        "unavailable"
                    };
                    (combo.to_owned(), state.to_owned())
                })
                .collect();
            states
        }

        pub fn reload(&self, cfg: &HotkeyConfig) {
            if let Ok(mut current) = self.config.lock() {
                *current = cfg.clone();
            }
            if let Ok(mut b) = self.bindings.lock() {
                *b = build_bindings(cfg);
            }
        }

        pub fn shutdown(&self) {
            if self.stop.swap(true, Ordering::SeqCst) {
                return;
            }
            let Some(handle) = self.handle.lock().ok().and_then(|mut h| h.take()) else {
                return;
            };
            // Keep asking the run loop to stop until the thread ends (it may only just be
            // starting), but never hold up daemon shutdown for more than a few seconds.
            for _ in 0..100 {
                if handle.is_finished() {
                    let _ = handle.join();
                    return;
                }
                let rl = self.run_loop.load(Ordering::SeqCst);
                if rl != 0 {
                    unsafe { CFRunLoopStop(rl as *mut c_void) };
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
        }
    }

    fn run_tap(
        bindings: Bindings,
        tx: mpsc::Sender<HotkeyAction>,
        run_loop: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
    ) {
        let mut logged_wait = false;
        while !stop.load(Ordering::Acquire) {
            if !unsafe { CGPreflightListenEventAccess() } {
                // Never pop OS consent prompts from the background daemon on startup: ad-hoc
                // updates can leave stale TCC rows that must be reset from the GUI's Allow flow.
                if !logged_wait {
                    logged_wait = true;
                    warn!(
                        "Global hotkeys need Input Monitoring permission (System Settings > Privacy & Security > Input Monitoring)"
                    );
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
                continue;
            }

            let ctx = Box::new(TapContext {
                tap: AtomicUsize::new(0),
                bindings: Arc::clone(&bindings),
                tx: tx.clone(),
            });
            let ctx_ptr = Box::into_raw(ctx);
            let tap = unsafe {
                CGEventTapCreate(
                    SESSION_TAP,
                    HEAD_INSERT,
                    LISTEN_ONLY,
                    (1u64 << KEY_DOWN) | (1u64 << NX_SYSDEFINED),
                    tap_callback,
                    ctx_ptr.cast(),
                )
            };
            if tap.is_null() {
                // SAFETY: the tap was not created, so nothing else holds the context.
                drop(unsafe { Box::from_raw(ctx_ptr) });
                if !logged_wait {
                    logged_wait = true;
                    warn!("Could not start the global hotkey listener; retrying");
                }
                std::thread::sleep(std::time::Duration::from_secs(3));
                continue;
            }
            unsafe { (*ctx_ptr).tap.store(tap as usize, Ordering::Release) };
            let source = unsafe { CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0) };
            let rl = unsafe { CFRunLoopGetCurrent() };
            if !source.is_null() {
                unsafe {
                    CFRunLoopAddSource(rl, source, kCFRunLoopCommonModes);
                    CGEventTapEnable(tap, true);
                }
                run_loop.store(rl as usize, Ordering::SeqCst);
                info!("Global hotkey listener started");
                // `shutdown` may have set `stop` before the run loop was published.
                if !stop.load(Ordering::SeqCst) {
                    unsafe { CFRunLoopRun() };
                }
                run_loop.store(0, Ordering::SeqCst);
            }
            unsafe {
                CGEventTapEnable(tap, false);
                CFMachPortInvalidate(tap);
                if !source.is_null() {
                    CFRelease(source);
                }
                CFRelease(tap);
                // SAFETY: the tap is invalidated, so its callback can no longer run.
                drop(Box::from_raw(ctx_ptr));
            }
            break;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{mac_keycode, split_combo};

    #[cfg(windows)]
    #[test]
    fn busy_bindings_retry_without_replacing_active_or_duplicate_bindings() {
        use super::{register_missing, HotkeyAction, HotkeyConfig, RetryTimer};
        let cfg = HotkeyConfig {
            save_replay: "busy".into(),
            toggle_recording: "ready".into(),
            drop_bookmark: "duplicate".into(),
            toggle_privacy_mode: String::new(),
            commands: vec![],
            undo_seconds: 15,
        };
        let parse = |key: &str| match key {
            "busy" | "duplicate" => Some((1, 3)),
            "ready" => Some((1, 4)),
            _ => None,
        };
        let mut entries = vec![];
        assert!(register_missing(
            &cfg,
            &mut entries,
            true,
            parse,
            |id, _, _| id == 2
        ));
        assert_eq!(entries, vec![(2, HotkeyAction::ToggleRecording)]);
        let mut attempts = vec![];
        assert!(!register_missing(
            &cfg,
            &mut entries,
            false,
            parse,
            |id, _, _| {
                attempts.push(id);
                true
            }
        ));
        assert_eq!(attempts, vec![1]);
        assert_eq!(entries[1], (1, HotkeyAction::SaveReplay(None)));
        assert!(matches!(
            entries[1].1.pressed(),
            HotkeyAction::SaveReplay(Some(_))
        ));
        assert!(!register_missing(
            &cfg,
            &mut entries,
            false,
            parse,
            |_, _, _| panic!()
        ));
        let mut timer = RetryTimer::default();
        assert_eq!(timer.delay(), 2000);
        timer.attempt = 500;
        assert_eq!(timer.delay(), 60_000);
    }

    #[test]
    fn parses_mac_default_hotkeys() {
        assert_eq!(split_combo("Cmd+Shift+F10"), Some((8 | 4, "F10".into())));
        assert_eq!(mac_keycode("F10"), Some((109, true)));
        assert_eq!(split_combo("Cmd+Shift+M"), Some((8 | 4, "M".into())));
        assert_eq!(mac_keycode("M"), Some((46, false)));
        assert_eq!(split_combo("Alt+F9+F8"), None);
        assert_eq!(split_combo("Ctrl++A"), None);
        assert_eq!(mac_keycode("F25"), None);
    }

    #[test]
    fn parses_symbol_and_navigation_hotkeys() {
        assert_eq!(split_combo("Alt+Equal"), Some((1, "EQUAL".into())));
        assert_eq!(mac_keycode("EQUAL"), Some((24, false)));
        assert_eq!(mac_keycode("="), Some((24, false)));
        assert_eq!(mac_keycode("MINUS"), Some((27, false)));
        assert_eq!(mac_keycode("-"), Some((27, false)));
        assert_eq!(mac_keycode("BRACKETLEFT"), Some((33, false)));
        assert_eq!(mac_keycode("SLASH"), Some((44, false)));
        assert_eq!(mac_keycode("ARROWUP"), Some((126, false)));
        assert_eq!(mac_keycode("TAB"), Some((48, false)));
    }
}
