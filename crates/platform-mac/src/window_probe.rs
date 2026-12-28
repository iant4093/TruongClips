//! Cheap, in-process probes for the 2-second watcher loop: whether an app has a window covering a
//! whole display (fullscreen game or video), screen lock state, display geometry/rotation/ProMotion
//! refresh rates, and free space on a volume. No child processes.

use std::ffi::{c_char, c_void, CString};
use std::path::Path;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGPoint {
    x: f64,
    y: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGSize {
    width: f64,
    height: f64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CGRect {
    origin: CGPoint,
    size: CGSize,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct CVTime {
    time_value: i64,
    time_scale: i32,
    flags: i32,
}

const CV_TIME_IS_INDEFINITE: i32 = 1;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGWindowOwnerPID: *const c_void;
    static kCGWindowLayer: *const c_void;
    static kCGWindowBounds: *const c_void;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
    fn CGDisplayRotation(display: u32) -> f64;
    fn CGDisplayCreateUUIDFromDisplayID(display: u32) -> *const c_void;
    fn CGDisplayIsMain(display: u32) -> u32;
    fn CGDisplayIsBuiltin(display: u32) -> u32;
    fn CGDisplayCopyDisplayMode(display: u32) -> *const c_void;
    fn CGDisplayModeGetPixelWidth(mode: *const c_void) -> usize;
    fn CGDisplayModeGetPixelHeight(mode: *const c_void) -> usize;
    fn CGDisplayModeGetRefreshRate(mode: *const c_void) -> f64;
    fn CGDisplayModeRelease(mode: *const c_void);
    fn CGSessionCopyCurrentDictionary() -> *const c_void;
}

#[link(name = "CoreVideo", kind = "framework")]
extern "C" {
    fn CVDisplayLinkCreateWithCGDisplay(display_id: u32, out_link: *mut *mut c_void) -> i32;
    fn CVDisplayLinkGetNominalOutputVideoRefreshPeriod(link: *mut c_void) -> CVTime;
    fn CVDisplayLinkRelease(link: *mut c_void);
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value: *mut c_void) -> bool;
    fn CFBooleanGetValue(boolean: *const c_void) -> u8;
    fn CFStringCreateWithCString(
        alloc: *const c_void,
        c_str: *const c_char,
        encoding: u32,
    ) -> *const c_void;
    fn CFUUIDCreateString(allocator: *const c_void, uuid: *const c_void) -> *const c_void;
    fn CFStringGetCString(
        string: *const c_void,
        buffer: *mut c_char,
        size: isize,
        encoding: u32,
    ) -> u8;
    fn CFRelease(cf: *const c_void);
}

const ON_SCREEN_ONLY: u32 = 1;
const EXCLUDE_DESKTOP: u32 = 16;
const CF_NUMBER_SINT64: isize = 4;
const CF_STRING_UTF8: u32 = 0x0800_0100;

fn dict_i64(dict: *const c_void, key: *const c_void) -> Option<i64> {
    let num = unsafe { CFDictionaryGetValue(dict, key) };
    if num.is_null() {
        return None;
    }
    let mut out = 0i64;
    let ok = unsafe { CFNumberGetValue(num, CF_NUMBER_SINT64, (&mut out as *mut i64).cast()) };
    ok.then_some(out)
}

fn dict_bool(dict: *const c_void, name: &str) -> Option<bool> {
    let key_c = CString::new(name).ok()?;
    let key =
        unsafe { CFStringCreateWithCString(std::ptr::null(), key_c.as_ptr(), CF_STRING_UTF8) };
    if key.is_null() {
        return None;
    }
    let val = unsafe { CFDictionaryGetValue(dict, key) };
    let out = (!val.is_null()).then(|| unsafe { CFBooleanGetValue(val) } != 0);
    unsafe { CFRelease(key) };
    out
}

/// Returns `true` when the macOS user session screen is locked or switched off-console (e.g.,
/// `Ctrl+Cmd+Q`, Fast User Switching, or idle lock). Works in-process with zero TCC prompts.
pub fn is_session_screen_locked() -> bool {
    let dict = unsafe { CGSessionCopyCurrentDictionary() };
    if dict.is_null() {
        return false;
    }
    let screen_locked = dict_bool(dict, "CGSSessionScreenIsLocked") == Some(true);
    let off_console = dict_bool(dict, "kCGSessionOnConsoleKey") == Some(false);
    unsafe { CFRelease(dict) };
    screen_locked || off_console
}

fn nominal_refresh_hz(display_id: u32) -> Option<u32> {
    let mut link: *mut c_void = std::ptr::null_mut();
    if unsafe { CVDisplayLinkCreateWithCGDisplay(display_id, &mut link) } != 0 || link.is_null() {
        return None;
    }
    let period = unsafe { CVDisplayLinkGetNominalOutputVideoRefreshPeriod(link) };
    unsafe { CVDisplayLinkRelease(link) };
    if period.flags & CV_TIME_IS_INDEFINITE != 0 || period.time_value <= 0 || period.time_scale <= 0
    {
        return None;
    }
    let hz = (f64::from(period.time_scale) / period.time_value as f64).round() as u32;
    (15..=480).contains(&hz).then_some(hz)
}

fn display_rects() -> Vec<CGRect> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    if unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    ids[..(count as usize).min(16)]
        .iter()
        .map(|&id| unsafe { CGDisplayBounds(id) })
        .collect()
}

/// The AVFoundation screen number is a position in a list. A saved
/// selection must follow the display when that list is reordered.
fn display_key(id: u32) -> String {
    let fallback = || format!("display-{id}");
    // SAFETY: `id` is from CGGetActiveDisplayList. Both Create functions
    // return retained objects. The UUID text is 36 ASCII bytes plus NUL.
    unsafe {
        let uuid = CGDisplayCreateUUIDFromDisplayID(id);
        if uuid.is_null() {
            return fallback();
        }
        let text = CFUUIDCreateString(std::ptr::null(), uuid);
        CFRelease(uuid);
        if text.is_null() {
            return fallback();
        }
        let mut buf = [0u8; 37];
        let ok = CFStringGetCString(
            text,
            buf.as_mut_ptr().cast(),
            buf.len() as isize,
            CF_STRING_UTF8,
        );
        CFRelease(text);
        if ok == 0 {
            return fallback();
        }
        format!("display-{}", String::from_utf8_lossy(&buf[..36]))
    }
}

/// One screen as the recorder sees it.
pub struct ActiveDisplay {
    pub id: String,
    pub width: u32,
    pub height: u32,
    pub offset_x: i32,
    pub offset_y: i32,
    pub refresh_hz: u32,
    pub is_main: bool,
    pub is_builtin: bool,
}

/// Screens in the same order FFmpeg's screen grabber numbers them ("Capture screen N" is entry N
/// of the active display list), so a picked screen is the one that gets recorded.
pub fn active_displays() -> Vec<ActiveDisplay> {
    let mut ids = [0u32; 16];
    let mut count = 0u32;
    if unsafe { CGGetActiveDisplayList(16, ids.as_mut_ptr(), &mut count) } != 0 {
        return Vec::new();
    }
    ids[..(count as usize).min(16)]
        .iter()
        .map(|&id| {
            let bounds = unsafe { CGDisplayBounds(id) };
            let logical_w = bounds.size.width.max(0.0) as u32;
            let logical_h = bounds.size.height.max(0.0) as u32;
            let mut width = logical_w;
            let mut height = logical_h;
            let mut refresh_hz = 0u32;
            let rot = unsafe { CGDisplayRotation(id) }.rem_euclid(360.0);
            let rotated_portrait = (rot - 90.0).abs() < 1.0 || (rot - 270.0).abs() < 1.0;

            let mode = unsafe { CGDisplayCopyDisplayMode(id) };
            if !mode.is_null() {
                let (w, h, hz) = unsafe {
                    (
                        CGDisplayModeGetPixelWidth(mode),
                        CGDisplayModeGetPixelHeight(mode),
                        CGDisplayModeGetRefreshRate(mode),
                    )
                };
                if w > 0 && h > 0 {
                    let mut pw = u32::try_from(w).unwrap_or(width);
                    let mut ph = u32::try_from(h).unwrap_or(height);
                    // `CGDisplayModeGetPixelWidth/Height` returns unrotated physical panel dims on
                    // macOS even when rotated 90°/270°; align with logical orientation so portrait
                    // monitors report true portrait pixel dimensions (`height > width`).
                    let logical_is_portrait = logical_h > logical_w;
                    if (logical_is_portrait || rotated_portrait) && pw > ph {
                        std::mem::swap(&mut pw, &mut ph);
                    }
                    width = pw;
                    height = ph;
                }
                if hz >= 1.0 {
                    refresh_hz = hz.round() as u32;
                }
                unsafe { CGDisplayModeRelease(mode) };
            }
            if refresh_hz == 0 {
                // Built-in Apple Silicon ProMotion displays report 0.0 Hz from `CGDisplayModeGetRefreshRate`.
                refresh_hz = nominal_refresh_hz(id).unwrap_or(60);
            }
            ActiveDisplay {
                id: display_key(id),
                width,
                height,
                offset_x: bounds.origin.x as i32,
                offset_y: bounds.origin.y as i32,
                refresh_hz,
                is_main: unsafe { CGDisplayIsMain(id) } != 0,
                is_builtin: unsafe { CGDisplayIsBuiltin(id) } != 0,
            }
        })
        .collect()
}

/// True when `pid` has a normal-layer window covering a whole display (a fullscreen game, a
/// borderless-fullscreen game, or an app in macOS full screen). Window bounds and owners are
/// readable without Screen Recording permission.
pub fn pid_has_fullscreen_window(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    let displays = display_rects();
    if displays.is_empty() {
        return false;
    }
    let list = unsafe { CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP, 0) };
    if list.is_null() {
        return false;
    }
    let mut found = false;
    let n = unsafe { CFArrayGetCount(list) };
    for i in 0..n {
        let win = unsafe { CFArrayGetValueAtIndex(list, i) };
        if win.is_null() {
            continue;
        }
        let (owner_key, layer_key, bounds_key) =
            unsafe { (kCGWindowOwnerPID, kCGWindowLayer, kCGWindowBounds) };
        if dict_i64(win, owner_key) != Some(i64::from(pid)) || dict_i64(win, layer_key) != Some(0) {
            continue;
        }
        let bounds = unsafe { CFDictionaryGetValue(win, bounds_key) };
        let mut r = CGRect::default();
        if bounds.is_null() || !unsafe { CGRectMakeWithDictionaryRepresentation(bounds, &mut r) } {
            continue;
        }
        found = displays.iter().any(|d| {
            r.origin.x <= d.origin.x + 1.0
                && r.origin.y <= d.origin.y + 1.0
                && r.origin.x + r.size.width >= d.origin.x + d.size.width - 1.0
                && r.origin.y + r.size.height >= d.origin.y + d.size.height - 1.0
        });
        if found {
            break;
        }
    }
    unsafe { CFRelease(list) };
    found
}

/// Bytes free for the current user on the volume holding `path`.
pub fn available_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some(st.f_bavail.saturating_mul(u64::from(st.f_bsize)))
}
