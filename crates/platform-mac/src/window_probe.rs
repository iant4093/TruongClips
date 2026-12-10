//! Cheap, in-process probes for the 2-second watcher loop: whether an app has a window covering a
//! whole display (fullscreen game or video), and free space on a volume. No child processes.

use std::ffi::c_void;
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

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGWindowOwnerPID: *const c_void;
    static kCGWindowLayer: *const c_void;
    static kCGWindowBounds: *const c_void;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to: u32) -> *const c_void;
    fn CGRectMakeWithDictionaryRepresentation(dict: *const c_void, rect: *mut CGRect) -> bool;
    fn CGGetActiveDisplayList(max: u32, displays: *mut u32, count: *mut u32) -> i32;
    fn CGDisplayBounds(display: u32) -> CGRect;
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFArrayGetCount(array: *const c_void) -> isize;
    fn CFArrayGetValueAtIndex(array: *const c_void, idx: isize) -> *const c_void;
    fn CFDictionaryGetValue(dict: *const c_void, key: *const c_void) -> *const c_void;
    fn CFNumberGetValue(number: *const c_void, the_type: isize, value: *mut c_void) -> bool;
    fn CFRelease(cf: *const c_void);
}

const ON_SCREEN_ONLY: u32 = 1;
const EXCLUDE_DESKTOP: u32 = 16;
const CF_NUMBER_SINT64: isize = 4;

fn dict_i64(dict: *const c_void, key: *const c_void) -> Option<i64> {
    let num = unsafe { CFDictionaryGetValue(dict, key) };
    if num.is_null() {
        return None;
    }
    let mut out = 0i64;
    let ok = unsafe { CFNumberGetValue(num, CF_NUMBER_SINT64, (&mut out as *mut i64).cast()) };
    ok.then_some(out)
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
