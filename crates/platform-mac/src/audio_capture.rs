//! Core Audio capture used to feed separated Game, Voice Chat, System (macOS 14.2+ process taps)
//! and Microphone audio into the capture FFmpeg process. FFmpeg's AVFoundation input cannot record
//! system or per-app audio, so the daemon captures it itself and streams raw PCM to FFmpeg.

use std::sync::atomic::{AtomicU8, Ordering};

/// Tracks the most recent outcome of `AudioHardwareCreateProcessTap`:
/// `0` = not yet attempted, `1` = granted/succeeded, `2` = refused/failed.
static SYSTEM_TAP_STATUS: AtomicU8 = AtomicU8::new(0);

/// Returns `Some(true)` if a Core Audio process tap has succeeded in this process, `Some(false)`
/// if it was refused, or `None` if not yet attempted.
pub fn system_tap_permission_state() -> Option<bool> {
    match SYSTEM_TAP_STATUS.load(Ordering::Relaxed) {
        1 => Some(true),
        2 => Some(false),
        _ => None,
    }
}

/// Clears the cached process-tap permission outcome (e.g. after resetting TCC permissions).
pub fn reset_system_tap_permission_state() {
    SYSTEM_TAP_STATUS.store(0, Ordering::Relaxed);
}

/// Probes/triggers macOS System Audio Recording permission by creating and immediately destroying
/// a minimal global Core Audio process tap. Returns `true` if macOS allowed the tap.
pub fn probe_or_request_system_tap_access() -> bool {
    #[cfg(target_os = "macos")]
    {
        imp::probe_or_request_system_tap_access()
    }
    #[cfg(not(target_os = "macos"))]
    {
        true
    }
}

/// macOS `CATapDescription` natively excludes an arbitrary list of processes in a single tap.
pub const fn supports_multi_exclude() -> bool {
    cfg!(target_os = "macos")
}

/// Interleaved 32-bit float PCM capture in the device's own sample rate and channel count.
pub struct PcmCapture {
    #[cfg(target_os = "macos")]
    inner: imp::CoreAudioStream,
}

impl PcmCapture {
    /// Opens a global process tap of everything the Mac is playing (excluding TruongClips itself
    /// when present so audio chimes do not bleed into clips).
    pub fn open_system_loopback() -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            imp::CoreAudioStream::open_system_tap().map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("System audio capture is only implemented on macOS in this crate.".into())
        }
    }

    /// Opens the default input device (needs Microphone permission).
    pub fn open_default_mic() -> Result<Self, String> {
        Self::open_mic(None)
    }

    /// Opens a specific input microphone by Core Audio UID or device name, falling back to the
    /// default input device if `device_id` is `None` or unavailable.
    pub fn open_mic(device_id: Option<&str>) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            imp::CoreAudioStream::open_input(device_id).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = device_id;
            Err("Microphone capture is only implemented on macOS in this crate.".into())
        }
    }

    /// Opens a macOS 14.2+ Core Audio process tap targeting a single process tree
    /// (`include_tree = true` mixes only that tree; `include_tree = false` captures global audio
    /// excluding that tree).
    pub fn open_process_loopback(pid: u32, include_tree: bool) -> Result<Self, String> {
        Self::open_multi_process_loopback(&[pid], include_tree)
    }

    /// Opens a macOS 14.2+ Core Audio process tap targeting multiple process trees simultaneously
    /// (`include_tree = true` mixes only those trees; `include_tree = false` captures all system
    /// audio excluding all of those trees in a single native tap).
    pub fn open_multi_process_loopback(pids: &[u32], include_tree: bool) -> Result<Self, String> {
        #[cfg(target_os = "macos")]
        {
            imp::CoreAudioStream::open_process_tap(pids, include_tree).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = (pids, include_tree);
            Err("Per-process audio capture is only implemented on macOS in this crate.".into())
        }
    }

    pub fn sample_rate(&self) -> u32 {
        #[cfg(target_os = "macos")]
        {
            self.inner.sample_rate
        }
        #[cfg(not(target_os = "macos"))]
        {
            48_000
        }
    }

    pub fn channels(&self) -> u16 {
        #[cfg(target_os = "macos")]
        {
            self.inner.channels
        }
        #[cfg(not(target_os = "macos"))]
        {
            2
        }
    }

    pub fn mic_identity(&self) -> Option<(String, String)> {
        #[cfg(target_os = "macos")]
        {
            self.inner.mic_identity()
        }
        #[cfg(not(target_os = "macos"))]
        None
    }

    pub fn mic_unavailable(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.mic_unavailable()
        }
        #[cfg(not(target_os = "macos"))]
        false
    }

    /// True when macOS now uses a different default device than the one this capture follows,
    /// so the caller can reopen and follow the switch (headphones connected, and so on).
    pub fn default_changed(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.inner.default_changed()
        }
        #[cfg(not(target_os = "macos"))]
        {
            false
        }
    }

    /// Appends every captured frame that is ready (interleaved f32, `channels()` per frame).
    pub fn read_into(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        #[cfg(target_os = "macos")]
        {
            self.inner.read_into(out)
        }
        #[cfg(not(target_os = "macos"))]
        {
            let _ = out;
            Ok(())
        }
    }
}

/// Normalizes an executable, `.app` bundle name, or reverse-DNS bundle identifier for matching.
pub fn normalize_app_token(raw: &str) -> String {
    let trimmed = raw.trim();
    // If this is a path inside a macOS `.app` bundle, prefer the `.app` bundle name so helper
    // processes like `.../Discord.app/Contents/Frameworks/Discord Helper.app/...` still normalize
    // cleanly to `discord`.
    if let Some(app_end) = trimmed.find(".app") {
        let before = &trimmed[..app_end];
        let bundle = before.rsplit(['\\', '/']).next().unwrap_or(before).trim();
        if !bundle.is_empty() {
            return bundle.to_ascii_lowercase();
        }
    }
    let base = trimmed
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".app"))
        .unwrap_or(&base)
        .trim()
        .to_string()
}

/// Returns `true` when an executable path, app name, or macOS bundle identifier matches any
/// configured app token (e.g. `"Discord"`, `"TeamSpeak"`, `"ms-teams"`, `"Slack"`).
pub fn exe_matches_app_list(exe_or_bundle: &str, app_names: &[String]) -> bool {
    let raw_lower = exe_or_bundle.trim().to_ascii_lowercase();
    let proc_stem = normalize_app_token(exe_or_bundle);
    if proc_stem.is_empty() && raw_lower.is_empty() {
        return false;
    }
    // Common cross-platform aliases (e.g., Windows `ms-teams` -> macOS `microsoft teams` / `teams2`).
    let normalized_match = |candidate: &str, needle: &str| -> bool {
        if needle.len() < 3 {
            return false;
        }
        if candidate == needle || candidate.starts_with(needle) {
            return true;
        }
        // Match reverse-DNS bundle IDs like `com.hnc.discord` or `com.tinyspeck.slackmacgap`
        // on dot-separated segments.
        if candidate.contains('.')
            && candidate
                .split('.')
                .any(|seg| seg == needle || seg.starts_with(needle))
        {
            return true;
        }
        if needle == "ms-teams" {
            return candidate.contains("microsoft teams") || candidate.contains("teams2");
        }
        if needle == "ts3client" || needle == "ts5client" {
            return candidate.contains("teamspeak");
        }
        false
    };
    app_names.iter().any(|entry| {
        let needle = normalize_app_token(entry);
        normalized_match(&proc_stem, &needle) || normalized_match(&raw_lower, &needle)
    })
}

/// Returns root PIDs of all running process trees matching `app_names`.
pub fn find_matching_process_roots(app_names: &[String]) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        imp::find_matching_process_roots(app_names)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app_names;
        Vec::new()
    }
}

/// Resolves `pid` to the highest ancestor sharing the same `.app` bundle or executable name.
pub fn resolve_process_tree_root(pid: u32) -> Option<u32> {
    #[cfg(target_os = "macos")]
    {
        imp::resolve_process_tree_root(pid)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = pid;
        None
    }
}

/// Returns root PIDs of processes currently producing output audio on macOS whose process trees do
/// not descend from `exclude_roots`.
pub fn active_audio_session_roots(exclude_roots: &[u32]) -> Vec<u32> {
    #[cfg(target_os = "macos")]
    {
        imp::active_audio_session_roots(exclude_roots)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = exclude_roots;
        Vec::new()
    }
}

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals, non_snake_case)]
mod imp {
    use super::{exe_matches_app_list, normalize_app_token, SYSTEM_TAP_STATUS};
    use std::collections::{HashMap, HashSet};
    use std::ffi::{c_char, c_void, CStr, CString};
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Mutex};

    type AudioObjectID = u32;
    type OSStatus = i32;
    type CFTypeRef = *const c_void;
    type Id = *mut c_void;
    type Sel = *const c_void;

    const fn fourcc(s: &[u8; 4]) -> u32 {
        ((s[0] as u32) << 24) | ((s[1] as u32) << 16) | ((s[2] as u32) << 8) | (s[3] as u32)
    }

    const kAudioObjectSystemObject: AudioObjectID = 1;
    const kAudioHardwarePropertyDefaultInputDevice: u32 = fourcc(b"dIn ");
    const kAudioHardwarePropertyDefaultOutputDevice: u32 = fourcc(b"dOut");
    const kAudioHardwarePropertyDevices: u32 = fourcc(b"dev#");
    const kAudioHardwarePropertyProcessObjectList: u32 = fourcc(b"prs#");
    const kAudioObjectPropertyName: u32 = fourcc(b"lnam");
    const kAudioProcessPropertyPID: u32 = fourcc(b"ppid");
    const kAudioProcessPropertyBundleID: u32 = fourcc(b"pbid");
    const kAudioProcessPropertyIsRunningOutput: u32 = fourcc(b"piro");
    const kAudioDevicePropertyDeviceUID: u32 = fourcc(b"uid ");
    const kAudioDevicePropertyDeviceIsAlive: u32 = fourcc(b"livn");
    const kAudioDevicePropertyStreamFormat: u32 = fourcc(b"sfmt");
    const kAudioTapPropertyFormat: u32 = fourcc(b"tfmt");
    const kAudioObjectPropertyScopeGlobal: u32 = fourcc(b"glob");
    const kAudioObjectPropertyScopeInput: u32 = fourcc(b"inpt");
    const kAudioObjectPropertyElementMain: u32 = 0;
    const kAudioFormatLinearPCM: u32 = fourcc(b"lpcm");
    const kAudioFormatFlagIsFloat: u32 = 1;
    const kAudioFormatFlagIsSignedInteger: u32 = 1 << 2;
    const kCFStringEncodingUTF8: u32 = 0x0800_0100;
    const kCFNumberSInt32Type: isize = 3;
    /// Keep at most this many seconds of unread audio so a stalled reader can't grow memory.
    const MAX_QUEUED_SECS: usize = 2;

    #[derive(Clone, Copy)]
    enum SampleKind {
        F32,
        I16,
        I24,
        I32,
    }

    impl SampleKind {
        fn bytes_per_sample(self) -> usize {
            match self {
                Self::F32 | Self::I32 => 4,
                Self::I24 => 3,
                Self::I16 => 2,
            }
        }
    }

    #[repr(C)]
    struct AudioObjectPropertyAddress {
        mSelector: u32,
        mScope: u32,
        mElement: u32,
    }

    #[repr(C)]
    #[derive(Default, Clone, Copy)]
    struct AudioStreamBasicDescription {
        mSampleRate: f64,
        mFormatID: u32,
        mFormatFlags: u32,
        mBytesPerPacket: u32,
        mFramesPerPacket: u32,
        mBytesPerFrame: u32,
        mChannelsPerFrame: u32,
        mBitsPerChannel: u32,
        mReserved: u32,
    }

    #[repr(C)]
    struct AudioBuffer {
        mNumberChannels: u32,
        mDataByteSize: u32,
        mData: *mut c_void,
    }

    #[repr(C)]
    struct AudioBufferList {
        mNumberBuffers: u32,
        mBuffers: [AudioBuffer; 1],
    }

    type AudioDeviceIOProc = unsafe extern "C" fn(
        AudioObjectID,
        *const c_void,
        *const AudioBufferList,
        *const c_void,
        *mut AudioBufferList,
        *const c_void,
        *mut c_void,
    ) -> OSStatus;
    type AudioDeviceIOProcID = Option<AudioDeviceIOProc>;

    #[repr(C)]
    struct CFArrayCallBacks {
        version: isize,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
        equal: *const c_void,
    }

    #[repr(C)]
    struct CFDictionaryKeyCallBacks {
        version: isize,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
        equal: *const c_void,
        hash: *const c_void,
    }

    #[repr(C)]
    struct CFDictionaryValueCallBacks {
        version: isize,
        retain: *const c_void,
        release: *const c_void,
        copy_description: *const c_void,
        equal: *const c_void,
    }

    #[link(name = "CoreAudio", kind = "framework")]
    extern "C" {
        fn AudioObjectGetPropertyDataSize(
            object: AudioObjectID,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            out_data_size: *mut u32,
        ) -> OSStatus;
        fn AudioObjectGetPropertyData(
            object: AudioObjectID,
            address: *const AudioObjectPropertyAddress,
            qualifier_size: u32,
            qualifier: *const c_void,
            data_size: *mut u32,
            data: *mut c_void,
        ) -> OSStatus;
        fn AudioDeviceCreateIOProcID(
            device: AudioObjectID,
            proc_: AudioDeviceIOProc,
            client_data: *mut c_void,
            out_id: *mut AudioDeviceIOProcID,
        ) -> OSStatus;
        fn AudioDeviceDestroyIOProcID(device: AudioObjectID, id: AudioDeviceIOProcID) -> OSStatus;
        fn AudioDeviceStart(device: AudioObjectID, id: AudioDeviceIOProcID) -> OSStatus;
        fn AudioDeviceStop(device: AudioObjectID, id: AudioDeviceIOProcID) -> OSStatus;
        fn AudioHardwareCreateProcessTap(description: Id, out_tap: *mut AudioObjectID) -> OSStatus;
        fn AudioHardwareDestroyProcessTap(tap: AudioObjectID) -> OSStatus;
        fn AudioHardwareCreateAggregateDevice(
            description: CFTypeRef,
            out_device: *mut AudioObjectID,
        ) -> OSStatus;
        fn AudioHardwareDestroyAggregateDevice(device: AudioObjectID) -> OSStatus;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    extern "C" {
        static kCFTypeArrayCallBacks: CFArrayCallBacks;
        static kCFTypeDictionaryKeyCallBacks: CFDictionaryKeyCallBacks;
        static kCFTypeDictionaryValueCallBacks: CFDictionaryValueCallBacks;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFTypeRef;
        fn CFStringGetCString(
            the_string: CFTypeRef,
            buffer: *mut c_char,
            buffer_size: isize,
            encoding: u32,
        ) -> u8;
        fn CFArrayCreate(
            alloc: CFTypeRef,
            values: *const CFTypeRef,
            count: isize,
            callbacks: *const CFArrayCallBacks,
        ) -> CFTypeRef;
        fn CFDictionaryCreate(
            alloc: CFTypeRef,
            keys: *const CFTypeRef,
            values: *const CFTypeRef,
            count: isize,
            key_callbacks: *const CFDictionaryKeyCallBacks,
            value_callbacks: *const CFDictionaryValueCallBacks,
        ) -> CFTypeRef;
        fn CFNumberCreate(alloc: CFTypeRef, the_type: isize, value: *const c_void) -> CFTypeRef;
        fn CFRelease(cf: CFTypeRef);
    }

    #[link(name = "Foundation", kind = "framework")]
    extern "C" {}

    #[link(name = "objc")]
    extern "C" {
        fn objc_getClass(name: *const c_char) -> Id;
        fn sel_registerName(name: *const c_char) -> Sel;
        fn objc_msgSend();
        fn objc_autoreleasePoolPush() -> *mut c_void;
        fn objc_autoreleasePoolPop(pool: *mut c_void);
    }

    fn sel(name: &str) -> Sel {
        let c = CString::new(name).expect("selector");
        unsafe { sel_registerName(c.as_ptr()) }
    }

    fn class(name: &str) -> Id {
        let c = CString::new(name).expect("class");
        unsafe { objc_getClass(c.as_ptr()) }
    }

    unsafe fn send0(obj: Id, name: &str) -> Id {
        let f: unsafe extern "C" fn(Id, Sel) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { f(obj, sel(name)) }
    }

    unsafe fn send_id(obj: Id, name: &str, arg: Id) -> Id {
        let f: unsafe extern "C" fn(Id, Sel, Id) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { f(obj, sel(name), arg) }
    }

    unsafe fn send_u32(obj: Id, name: &str, arg: u32) -> Id {
        let f: unsafe extern "C" fn(Id, Sel, u32) -> Id =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { f(obj, sel(name), arg) }
    }

    unsafe fn send_bool(obj: Id, name: &str, arg: bool) {
        let f: unsafe extern "C" fn(Id, Sel, bool) =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { f(obj, sel(name), arg) }
    }

    unsafe fn send_isize(obj: Id, name: &str, arg: isize) {
        let f: unsafe extern "C" fn(Id, Sel, isize) =
            unsafe { std::mem::transmute(objc_msgSend as unsafe extern "C" fn()) };
        unsafe { f(obj, sel(name), arg) }
    }

    fn cf_str(s: &str) -> CFTypeRef {
        let c = CString::new(s).expect("cf string");
        unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), kCFStringEncodingUTF8) }
    }

    fn cf_string_to_rust(cf: CFTypeRef) -> Option<String> {
        if cf.is_null() {
            return None;
        }
        let mut buf = [0i8; 512];
        let ok = unsafe {
            CFStringGetCString(
                cf,
                buf.as_mut_ptr(),
                buf.len() as isize,
                kCFStringEncodingUTF8,
            )
        };
        if ok == 0 {
            return None;
        }
        let s = unsafe { CStr::from_ptr(buf.as_ptr()) }
            .to_string_lossy()
            .into_owned();
        (!s.is_empty()).then_some(s)
    }

    unsafe fn cf_dict(pairs: &[(CFTypeRef, CFTypeRef)]) -> CFTypeRef {
        let keys: Vec<CFTypeRef> = pairs.iter().map(|p| p.0).collect();
        let values: Vec<CFTypeRef> = pairs.iter().map(|p| p.1).collect();
        unsafe {
            CFDictionaryCreate(
                std::ptr::null(),
                keys.as_ptr(),
                values.as_ptr(),
                pairs.len() as isize,
                &kCFTypeDictionaryKeyCallBacks,
                &kCFTypeDictionaryValueCallBacks,
            )
        }
    }

    unsafe fn cf_array(items: &[CFTypeRef]) -> CFTypeRef {
        unsafe {
            CFArrayCreate(
                std::ptr::null(),
                items.as_ptr(),
                items.len() as isize,
                &kCFTypeArrayCallBacks,
            )
        }
    }

    fn get_property<T: Default>(object: AudioObjectID, selector: u32, scope: u32) -> Option<T> {
        let addr = AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: scope,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut value = T::default();
        let mut size = std::mem::size_of::<T>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                &mut value as *mut T as *mut c_void,
            )
        };
        (status == 0).then_some(value)
    }

    fn get_cfstring_property(object: AudioObjectID, selector: u32) -> Option<String> {
        let addr = AudioObjectPropertyAddress {
            mSelector: selector,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut raw: CFTypeRef = std::ptr::null();
        let mut size = std::mem::size_of::<CFTypeRef>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                object,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                &mut raw as *mut CFTypeRef as *mut c_void,
            )
        };
        if status != 0 || raw.is_null() {
            return None;
        }
        let s = cf_string_to_rust(raw);
        unsafe { CFRelease(raw) };
        s
    }

    /// Returns the device UID as an owned CFString (caller releases).
    fn device_uid(device: AudioObjectID) -> Option<CFTypeRef> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioDevicePropertyDeviceUID,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut uid: CFTypeRef = std::ptr::null();
        let mut size = std::mem::size_of::<CFTypeRef>() as u32;
        let status = unsafe {
            AudioObjectGetPropertyData(
                device,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                &mut uid as *mut CFTypeRef as *mut c_void,
            )
        };
        (status == 0 && !uid.is_null()).then_some(uid)
    }

    struct AudioProcessObject {
        object_id: AudioObjectID,
        pid: u32,
        bundle_id: Option<String>,
        is_running_output: bool,
    }

    fn list_audio_process_objects() -> Vec<AudioProcessObject> {
        let addr = AudioObjectPropertyAddress {
            mSelector: kAudioHardwarePropertyProcessObjectList,
            mScope: kAudioObjectPropertyScopeGlobal,
            mElement: kAudioObjectPropertyElementMain,
        };
        let mut size: u32 = 0;
        if unsafe {
            AudioObjectGetPropertyDataSize(
                kAudioObjectSystemObject,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
            )
        } != 0
            || size == 0
        {
            return Vec::new();
        }
        let count = size as usize / std::mem::size_of::<AudioObjectID>();
        let mut ids = vec![0u32; count];
        if unsafe {
            AudioObjectGetPropertyData(
                kAudioObjectSystemObject,
                &addr,
                0,
                std::ptr::null(),
                &mut size,
                ids.as_mut_ptr() as *mut c_void,
            )
        } != 0
        {
            return Vec::new();
        }
        let actual = (size as usize / std::mem::size_of::<AudioObjectID>()).min(ids.len());
        let mut out = Vec::with_capacity(actual);
        for &object_id in &ids[..actual] {
            let pid: i32 = get_property(
                object_id,
                kAudioProcessPropertyPID,
                kAudioObjectPropertyScopeGlobal,
            )
            .unwrap_or(0);
            if pid <= 0 {
                continue;
            }
            let bundle_id = get_cfstring_property(object_id, kAudioProcessPropertyBundleID);
            let running: u32 = get_property(
                object_id,
                kAudioProcessPropertyIsRunningOutput,
                kAudioObjectPropertyScopeGlobal,
            )
            .unwrap_or(0);
            out.push(AudioProcessObject {
                object_id,
                pid: pid as u32,
                bundle_id,
                is_running_output: running != 0,
            });
        }
        out
    }

    /// Snapshot of `(pid -> (ppid, exe_path))` using `libproc`.
    fn snapshot_processes() -> HashMap<u32, (u32, String)> {
        let mut map = HashMap::new();
        let bytes = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
        if bytes <= 0 {
            return map;
        }
        let cap = (bytes as usize / std::mem::size_of::<libc::pid_t>()) + 64;
        let mut pids = vec![0 as libc::pid_t; cap];
        let filled = unsafe {
            libc::proc_listallpids(
                pids.as_mut_ptr() as *mut c_void,
                (pids.len() * std::mem::size_of::<libc::pid_t>()) as libc::c_int,
            )
        };
        if filled <= 0 {
            return map;
        }
        let count = (filled as usize).min(pids.len());
        let mut path_buf = vec![0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
        for &pid in &pids[..count] {
            if pid <= 0 {
                continue;
            }
            let mut bsd: libc::proc_bsdinfo = unsafe { std::mem::zeroed() };
            let got = unsafe {
                libc::proc_pidinfo(
                    pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    &mut bsd as *mut libc::proc_bsdinfo as *mut c_void,
                    std::mem::size_of::<libc::proc_bsdinfo>() as libc::c_int,
                )
            };
            if got <= 0 {
                continue;
            }
            let plen = unsafe {
                libc::proc_pidpath(
                    pid,
                    path_buf.as_mut_ptr() as *mut c_void,
                    path_buf.len() as u32,
                )
            };
            let exe = if plen > 0 {
                String::from_utf8_lossy(&path_buf[..(plen as usize).min(path_buf.len())])
                    .into_owned()
            } else {
                let raw = unsafe { CStr::from_ptr(bsd.pbi_name.as_ptr()) };
                raw.to_string_lossy().into_owned()
            };
            map.insert(pid as u32, (bsd.pbi_ppid, exe));
        }
        map
    }

    fn same_app_root(pid: u32, procs: &HashMap<u32, (u32, String)>) -> Option<u32> {
        let (_, exe) = procs.get(&pid)?;
        let stem = normalize_app_token(exe);
        let mut cur = pid;
        let mut visited = HashSet::new();
        visited.insert(cur);
        for _ in 0..32 {
            let Some((parent, _)) = procs.get(&cur) else {
                break;
            };
            if *parent <= 1 || !visited.insert(*parent) {
                break;
            }
            if let Some((_, pexe)) = procs.get(parent) {
                if normalize_app_token(pexe) == stem {
                    cur = *parent;
                    continue;
                }
            }
            break;
        }
        Some(cur)
    }

    fn has_ancestor_in(
        pid: u32,
        roots: &HashSet<u32>,
        procs: &HashMap<u32, (u32, String)>,
    ) -> bool {
        let mut cur = pid;
        let mut visited = HashSet::new();
        for _ in 0..32 {
            if roots.contains(&cur) {
                return true;
            }
            if !visited.insert(cur) {
                break;
            }
            let Some((parent, _)) = procs.get(&cur) else {
                break;
            };
            if *parent <= 1 {
                break;
            }
            cur = *parent;
        }
        false
    }

    pub fn find_matching_process_roots(app_names: &[String]) -> Vec<u32> {
        if app_names.is_empty() {
            return Vec::new();
        }
        let procs = snapshot_processes();
        let audio_objs = list_audio_process_objects();
        let mut matched: HashSet<u32> = procs
            .iter()
            .filter(|(_, (_, exe))| exe_matches_app_list(exe, app_names))
            .map(|(pid, _)| *pid)
            .collect();
        for obj in &audio_objs {
            if obj
                .bundle_id
                .as_deref()
                .is_some_and(|b| exe_matches_app_list(b, app_names))
            {
                matched.insert(obj.pid);
            }
        }
        if matched.is_empty() {
            return Vec::new();
        }
        let mut roots: Vec<u32> = matched
            .iter()
            .copied()
            .filter(|&pid| {
                let mut cur = pid;
                let mut visited = HashSet::new();
                visited.insert(cur);
                for _ in 0..32 {
                    let Some((parent, _)) = procs.get(&cur) else {
                        break;
                    };
                    if *parent <= 1 || !visited.insert(*parent) {
                        break;
                    }
                    if matched.contains(parent) {
                        return false;
                    }
                    cur = *parent;
                }
                true
            })
            .collect();
        roots.sort_unstable();
        roots.dedup();
        roots
    }

    pub fn resolve_process_tree_root(pid: u32) -> Option<u32> {
        if pid == 0 {
            return None;
        }
        let procs = snapshot_processes();
        same_app_root(pid, &procs)
    }

    pub fn active_audio_session_roots(exclude_roots: &[u32]) -> Vec<u32> {
        let audio_objs = list_audio_process_objects();
        if audio_objs.is_empty() {
            return Vec::new();
        }
        let procs = snapshot_processes();
        let excluded: HashSet<u32> = exclude_roots.iter().copied().collect();
        let my_pid = std::process::id();
        let mut roots = Vec::new();
        for obj in audio_objs {
            if !obj.is_running_output
                || obj.pid == 0
                || obj.pid == my_pid
                || has_ancestor_in(obj.pid, &excluded, &procs)
            {
                continue;
            }
            let root = same_app_root(obj.pid, &procs).unwrap_or(obj.pid);
            if !excluded.contains(&root) {
                roots.push(root);
            }
        }
        roots.sort_unstable();
        roots.dedup();
        roots.truncate(4);
        roots
    }

    fn resolve_audio_object_ids_for_trees(target_roots: &[u32]) -> Vec<AudioObjectID> {
        if target_roots.is_empty() {
            return Vec::new();
        }
        let audio_objs = list_audio_process_objects();
        if audio_objs.is_empty() {
            return Vec::new();
        }
        let procs = snapshot_processes();
        let roots: HashSet<u32> = target_roots.iter().copied().collect();
        let mut out = Vec::new();
        for obj in audio_objs {
            if roots.contains(&obj.pid) || has_ancestor_in(obj.pid, &roots, &procs) {
                out.push(obj.object_id);
            }
        }
        out.sort_unstable();
        out.dedup();
        out
    }

    fn read_sample_at(ptr: *const u8, index: usize, kind: SampleKind) -> f32 {
        match kind {
            SampleKind::F32 => unsafe { *(ptr as *const f32).add(index) },
            SampleKind::I16 => unsafe { f32::from(*(ptr as *const i16).add(index)) / 32_768.0 },
            SampleKind::I24 => unsafe {
                let b = ptr.add(index * 3);
                let v = i32::from_le_bytes([0, *b, *b.add(1), *b.add(2)]) >> 8;
                v as f32 / 8_388_608.0
            },
            SampleKind::I32 => unsafe { *(ptr as *const i32).add(index) as f32 / 2_147_483_648.0 },
        }
    }

    struct Shared {
        queue: Mutex<Vec<f32>>,
        channels: usize,
        max_samples: usize,
        is_tap_aggregate: bool,
        kind: SampleKind,
    }

    unsafe extern "C" fn io_proc(
        _device: AudioObjectID,
        _now: *const c_void,
        input: *const AudioBufferList,
        _input_time: *const c_void,
        _output: *mut AudioBufferList,
        _output_time: *const c_void,
        client: *mut c_void,
    ) -> OSStatus {
        if input.is_null() || client.is_null() {
            return 0;
        }
        let shared = unsafe { &*(client as *const Shared) };
        let count = unsafe { (*input).mNumberBuffers } as usize;
        if count == 0 {
            return 0;
        }
        let buffers = unsafe { std::slice::from_raw_parts((*input).mBuffers.as_ptr(), count) };
        let Ok(mut queue) = shared.queue.lock() else {
            return 0;
        };
        let want = shared.channels;
        let bps = shared.kind.bytes_per_sample();

        // Tap aggregate devices append tap streams after sub-device inputs (read trailing buffers).
        // Standalone microphones/USB interfaces place primary input first (read leading buffers).
        let primary_idx = if shared.is_tap_aggregate {
            count - 1
        } else {
            0
        };
        let primary = &buffers[primary_idx];
        let planar_slice = if want > 1 && primary.mNumberChannels as usize != want && count >= want
        {
            if shared.is_tap_aggregate {
                Some(&buffers[count - want..])
            } else {
                Some(&buffers[..want])
            }
        } else {
            None
        };

        if let Some(planes) = planar_slice {
            let frames = planes
                .iter()
                .map(|b| b.mDataByteSize as usize / bps)
                .min()
                .unwrap_or(0);
            for i in 0..frames {
                for b in planes {
                    let v = if b.mData.is_null() {
                        0.0
                    } else {
                        read_sample_at(b.mData as *const u8, i, shared.kind)
                    };
                    queue.push(v);
                }
            }
        } else {
            if primary.mData.is_null() {
                return 0;
            }
            let total_samples = primary.mDataByteSize as usize / bps;
            let ch = primary.mNumberChannels.max(1) as usize;
            let ptr = primary.mData as *const u8;
            if ch == want {
                for i in 0..total_samples {
                    queue.push(read_sample_at(ptr, i, shared.kind));
                }
            } else {
                let frames = total_samples / ch;
                for f in 0..frames {
                    for c in 0..want {
                        queue.push(read_sample_at(ptr, f * ch + c.min(ch - 1), shared.kind));
                    }
                }
            }
        }
        if queue.len() > shared.max_samples {
            let excess = queue.len() - shared.max_samples;
            queue.drain(..excess);
        }
        0
    }

    pub struct CoreAudioStream {
        device: AudioObjectID,
        proc_id: AudioDeviceIOProcID,
        shared: *const Shared,
        aggregate: Option<AudioObjectID>,
        tap: Option<AudioObjectID>,
        tap_desc: Id,
        /// Default-device property this stream follows, and the device it was opened on.
        followed: (u32, AudioObjectID),
        /// For input microphones, whether TCC Microphone access was already granted when opened.
        /// If access is granted later while the stream is open, `mic_unavailable()` triggers a
        /// clean reopen so Core Audio exits its muted-zeros state immediately.
        mic_was_authorized: bool,
        pub sample_rate: u32,
        pub channels: u16,
    }

    impl CoreAudioStream {
        fn find_input_device(target: &str) -> Result<Option<AudioObjectID>, String> {
            let needle = target.trim();
            if needle.is_empty() {
                return Ok(None);
            }
            let addr = AudioObjectPropertyAddress {
                mSelector: kAudioHardwarePropertyDevices,
                mScope: kAudioObjectPropertyScopeGlobal,
                mElement: kAudioObjectPropertyElementMain,
            };
            let mut size = 0u32;
            let status = unsafe {
                AudioObjectGetPropertyDataSize(
                    kAudioObjectSystemObject,
                    &addr,
                    0,
                    std::ptr::null(),
                    &mut size,
                )
            };
            // Connecting another device can invalidate the size between
            // these calls. A failed enumeration is not evidence of removal.
            if status != 0 || size == 0 {
                return Err("Could not read the microphone list".into());
            }
            let count = (size as usize) / std::mem::size_of::<AudioObjectID>();
            let mut ids = vec![0u32; count];
            let status = unsafe {
                AudioObjectGetPropertyData(
                    kAudioObjectSystemObject,
                    &addr,
                    0,
                    std::ptr::null(),
                    &mut size,
                    ids.as_mut_ptr() as *mut c_void,
                )
            };
            if status != 0 {
                return Err("The microphone list changed. Retrying.".into());
            }
            for dev in ids {
                if dev == 0 {
                    continue;
                }
                let has_input = get_property::<AudioStreamBasicDescription>(
                    dev,
                    kAudioDevicePropertyStreamFormat,
                    kAudioObjectPropertyScopeInput,
                )
                .is_some_and(|f| f.mChannelsPerFrame > 0);
                if !has_input {
                    continue;
                }
                let uid_match = get_cfstring_property(dev, kAudioDevicePropertyDeviceUID)
                    .is_some_and(|u| u == needle);
                let name_match = get_cfstring_property(dev, kAudioObjectPropertyName)
                    .is_some_and(|n| n.eq_ignore_ascii_case(needle));
                // A disconnected device may still be enumerated briefly.
                if (uid_match || name_match)
                    && get_property::<u32>(
                        dev,
                        kAudioDevicePropertyDeviceIsAlive,
                        kAudioObjectPropertyScopeGlobal,
                    ) != Some(0)
                {
                    return Ok(Some(dev));
                }
            }
            Ok(None)
        }

        pub fn open_input(target_id: Option<&str>) -> Result<Self, String> {
            let mut pinned = false;
            let device: AudioObjectID =
                if let Some(req) = target_id.map(str::trim).filter(|s| !s.is_empty()) {
                    if let Some(found) = Self::find_input_device(req)? {
                        pinned = true;
                        found
                    } else {
                        get_property(
                            kAudioObjectSystemObject,
                            kAudioHardwarePropertyDefaultInputDevice,
                            kAudioObjectPropertyScopeGlobal,
                        )
                        .filter(|d| *d != 0)
                        .ok_or("No default microphone")?
                    }
                } else {
                    get_property(
                        kAudioObjectSystemObject,
                        kAudioHardwarePropertyDefaultInputDevice,
                        kAudioObjectPropertyScopeGlobal,
                    )
                    .filter(|d| *d != 0)
                    .ok_or("No default microphone")?
                };
            let fmt: AudioStreamBasicDescription = get_property(
                device,
                kAudioDevicePropertyStreamFormat,
                kAudioObjectPropertyScopeInput,
            )
            .ok_or("Could not read microphone format")?;
            let followed = if pinned {
                (0, device)
            } else {
                (kAudioHardwarePropertyDefaultInputDevice, device)
            };
            let mic_was_authorized = crate::microphone_authorization_status() == 3;
            Self::start(
                device,
                fmt,
                None,
                None,
                std::ptr::null_mut(),
                followed,
                mic_was_authorized,
            )
        }

        pub fn open_system_tap() -> Result<Self, String> {
            // Exclude TruongClips' own process if present so chimes don't bleed into clips.
            let own_ids = resolve_audio_object_ids_for_trees(&[std::process::id()]);
            let pool = unsafe { objc_autoreleasePoolPush() };
            let result = Self::open_tap_for_objects(&own_ids, false);
            unsafe { objc_autoreleasePoolPop(pool) };
            result
        }

        pub fn open_process_tap(pids: &[u32], include_tree: bool) -> Result<Self, String> {
            let mut target_roots = pids.to_vec();
            if !include_tree {
                target_roots.push(std::process::id());
            }
            let object_ids = resolve_audio_object_ids_for_trees(&target_roots);
            if include_tree && object_ids.is_empty() {
                return Err("Target process has no active Core Audio output object yet".into());
            }
            let pool = unsafe { objc_autoreleasePoolPush() };
            let result = Self::open_tap_for_objects(&object_ids, include_tree);
            unsafe { objc_autoreleasePoolPop(pool) };
            result
        }

        fn open_tap_for_objects(
            object_ids: &[AudioObjectID],
            include_objects: bool,
        ) -> Result<Self, String> {
            let tap_class = class("CATapDescription");
            if tap_class.is_null() {
                return Err("Process taps need macOS 14.2 or later".into());
            }
            let ns_array = unsafe {
                let arr = send0(class("NSMutableArray"), "array");
                let num_cls = class("NSNumber");
                for &oid in object_ids {
                    let num = send_u32(num_cls, "numberWithUnsignedInt:", oid);
                    if !num.is_null() {
                        send_id(arr, "addObject:", num);
                    }
                }
                arr
            };
            let desc = unsafe { send0(tap_class, "alloc") };
            let selector = if include_objects {
                "initStereoMixdownOfProcesses:"
            } else {
                "initStereoGlobalTapButExcludeProcesses:"
            };
            let desc = unsafe { send_id(desc, selector, ns_array) };
            if desc.is_null() {
                return Err("Could not create the system audio tap description".into());
            }
            unsafe {
                send_bool(desc, "setPrivate:", true);
                // CATapUnmuted: the user keeps hearing their game.
                send_isize(desc, "setMuteBehavior:", 0);
            }
            let mut tap: AudioObjectID = 0;
            let status = unsafe { AudioHardwareCreateProcessTap(desc, &mut tap) };
            if status != 0 || tap == 0 {
                SYSTEM_TAP_STATUS.store(2, Ordering::Relaxed);
                unsafe { send0(desc, "release") };
                return Err(format!(
                    "System audio tap was refused ({status}); allow TruongClips under System Audio Recording"
                ));
            }
            SYSTEM_TAP_STATUS.store(1, Ordering::Relaxed);
            let cleanup_tap = |desc: Id| unsafe {
                AudioHardwareDestroyProcessTap(tap);
                send0(desc, "release");
            };

            let fmt: AudioStreamBasicDescription = match get_property(
                tap,
                kAudioTapPropertyFormat,
                kAudioObjectPropertyScopeGlobal,
            ) {
                Some(f) => f,
                None => {
                    cleanup_tap(desc);
                    return Err("Could not read the system audio tap format".into());
                }
            };

            let uuid = unsafe { send0(desc, "UUID") };
            let tap_uid = if !uuid.is_null() {
                unsafe { send0(uuid, "UUIDString") as CFTypeRef }
            } else {
                std::ptr::null()
            };
            if tap_uid.is_null() {
                cleanup_tap(desc);
                return Err("Could not read the system audio tap UUID".into());
            }
            let output_dev: Option<AudioObjectID> = get_property(
                kAudioObjectSystemObject,
                kAudioHardwarePropertyDefaultOutputDevice,
                kAudioObjectPropertyScopeGlobal,
            );
            let followed = (
                kAudioHardwarePropertyDefaultOutputDevice,
                output_dev.unwrap_or_default(),
            );
            let output_uid = output_dev.and_then(device_uid);
            let Some(output_uid) = output_uid else {
                cleanup_tap(desc);
                return Err("No default output device for the system audio tap".into());
            };

            let agg_uid = format!("com.truongclips.systemtap.{}.{}", std::process::id(), tap);
            let k_uid = cf_str("uid");
            let k_name = cf_str("name");
            let k_master = cf_str("master");
            let k_private = cf_str("private");
            let k_stacked = cf_str("stacked");
            let k_autostart = cf_str("tapautostart");
            let k_subdevices = cf_str("subdevices");
            let k_taps = cf_str("taps");
            let k_drift = cf_str("drift");
            let v_agg_uid = cf_str(&agg_uid);
            let v_name = cf_str("TruongClips System Audio");
            let one: i32 = 1;
            let zero: i32 = 0;
            let v_one = unsafe {
                CFNumberCreate(
                    std::ptr::null(),
                    kCFNumberSInt32Type,
                    &one as *const i32 as *const c_void,
                )
            };
            let v_zero = unsafe {
                CFNumberCreate(
                    std::ptr::null(),
                    kCFNumberSInt32Type,
                    &zero as *const i32 as *const c_void,
                )
            };
            let sub = unsafe { cf_dict(&[(k_uid, output_uid)]) };
            let subs = unsafe { cf_array(&[sub]) };
            let tap_entry = unsafe { cf_dict(&[(k_uid, tap_uid), (k_drift, v_one)]) };
            let taps = unsafe { cf_array(&[tap_entry]) };
            let dict = unsafe {
                cf_dict(&[
                    (k_name, v_name),
                    (k_uid, v_agg_uid),
                    (k_master, output_uid),
                    (k_private, v_one),
                    (k_stacked, v_zero),
                    (k_autostart, v_one),
                    (k_subdevices, subs),
                    (k_taps, taps),
                ])
            };
            let mut aggregate: AudioObjectID = 0;
            let status = unsafe { AudioHardwareCreateAggregateDevice(dict, &mut aggregate) };
            unsafe {
                for obj in [
                    dict,
                    taps,
                    tap_entry,
                    subs,
                    sub,
                    v_zero,
                    v_one,
                    v_name,
                    v_agg_uid,
                    k_drift,
                    k_taps,
                    k_subdevices,
                    k_autostart,
                    k_stacked,
                    k_private,
                    k_master,
                    k_name,
                    k_uid,
                    output_uid,
                ] {
                    if !obj.is_null() {
                        CFRelease(obj);
                    }
                }
            }
            if status != 0 || aggregate == 0 {
                cleanup_tap(desc);
                return Err(format!(
                    "Could not create the system audio device ({status})"
                ));
            }

            // On failure `start` releases the aggregate device, tap and description itself.
            Self::start(
                aggregate,
                fmt,
                Some(aggregate),
                Some(tap),
                desc,
                followed,
                true,
            )
        }

        fn start(
            device: AudioObjectID,
            fmt: AudioStreamBasicDescription,
            aggregate: Option<AudioObjectID>,
            tap: Option<AudioObjectID>,
            tap_desc: Id,
            followed: (u32, AudioObjectID),
            mic_was_authorized: bool,
        ) -> Result<Self, String> {
            let release_all = || unsafe {
                if let Some(a) = aggregate {
                    AudioHardwareDestroyAggregateDevice(a);
                }
                if let Some(t) = tap {
                    AudioHardwareDestroyProcessTap(t);
                }
                if !tap_desc.is_null() {
                    send0(tap_desc, "release");
                }
            };
            let is_float = fmt.mFormatFlags & kAudioFormatFlagIsFloat != 0;
            let is_signed = fmt.mFormatFlags & kAudioFormatFlagIsSignedInteger != 0;
            let sample_kind = if fmt.mFormatID == kAudioFormatLinearPCM {
                match (is_float, is_signed, fmt.mBitsPerChannel) {
                    (true, _, 32) => Some(SampleKind::F32),
                    (false, true, 16) => Some(SampleKind::I16),
                    (false, true, 24) => Some(SampleKind::I24),
                    (false, true, 32) => Some(SampleKind::I32),
                    _ => None,
                }
            } else {
                None
            };
            let Some(kind) = sample_kind else {
                release_all();
                return Err(format!(
                    "Unsupported Core Audio stream format (bits={}, flags={})",
                    fmt.mBitsPerChannel, fmt.mFormatFlags
                ));
            };
            if fmt.mChannelsPerFrame == 0 || fmt.mSampleRate < 8_000.0 {
                release_all();
                return Err("Core Audio reported an empty stream format".into());
            }
            let channels = fmt.mChannelsPerFrame as usize;
            let sample_rate = fmt.mSampleRate.round() as u32;
            let shared = Arc::new(Shared {
                queue: Mutex::new(Vec::new()),
                channels,
                max_samples: sample_rate as usize * channels * MAX_QUEUED_SECS,
                is_tap_aggregate: aggregate.is_some(),
                kind,
            });
            let shared_ptr = Arc::into_raw(shared);
            let mut proc_id: AudioDeviceIOProcID = None;
            let status = unsafe {
                AudioDeviceCreateIOProcID(device, io_proc, shared_ptr as *mut c_void, &mut proc_id)
            };
            if status != 0 || proc_id.is_none() {
                unsafe { drop(Arc::from_raw(shared_ptr)) };
                release_all();
                return Err(format!("Could not attach to the audio device ({status})"));
            }
            let status = unsafe { AudioDeviceStart(device, proc_id) };
            if status != 0 {
                unsafe {
                    AudioDeviceDestroyIOProcID(device, proc_id);
                    drop(Arc::from_raw(shared_ptr));
                }
                release_all();
                return Err(format!("Could not start the audio device ({status})"));
            }
            Ok(Self {
                device,
                proc_id,
                shared: shared_ptr,
                aggregate,
                tap,
                tap_desc,
                followed,
                mic_was_authorized,
                sample_rate,
                channels: channels as u16,
            })
        }

        pub fn mic_identity(&self) -> Option<(String, String)> {
            let uid = get_cfstring_property(self.device, kAudioDevicePropertyDeviceUID)?;
            let name = get_cfstring_property(self.device, kAudioObjectPropertyName)
                .unwrap_or_else(|| uid.clone());
            Some((uid, name))
        }

        pub fn mic_unavailable(&self) -> bool {
            // Input callbacks can simply stop on removal. Follow the device
            // object, not the independently changing system default.
            (!self.mic_was_authorized && crate::microphone_authorization_status() == 3)
                || get_property::<u32>(
                    self.device,
                    kAudioDevicePropertyDeviceIsAlive,
                    kAudioObjectPropertyScopeGlobal,
                )
                .map_or_else(
                    || get_cfstring_property(self.device, kAudioDevicePropertyDeviceUID).is_none(),
                    |alive| alive == 0,
                )
        }

        pub fn default_changed(&self) -> bool {
            if !self.mic_was_authorized && crate::microphone_authorization_status() == 3 {
                return true;
            }
            if self.followed.0 == 0 {
                return false;
            }
            let current: Option<AudioObjectID> = get_property(
                kAudioObjectSystemObject,
                self.followed.0,
                kAudioObjectPropertyScopeGlobal,
            );
            current.is_some_and(|d| d != 0 && d != self.followed.1)
        }

        pub fn read_into(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
            let shared = unsafe { &*self.shared };
            if let Ok(mut queue) = shared.queue.lock() {
                if !queue.is_empty() {
                    out.extend_from_slice(&queue);
                    queue.clear();
                }
            }
            Ok(())
        }
    }

    pub fn probe_or_request_system_tap_access() -> bool {
        let pool = unsafe { objc_autoreleasePoolPush() };
        let ok = (|| {
            let tap_class = class("CATapDescription");
            if tap_class.is_null() {
                return false;
            }
            let empty = unsafe { send0(class("NSMutableArray"), "array") };
            let desc = unsafe { send0(tap_class, "alloc") };
            let desc = unsafe { send_id(desc, "initStereoGlobalTapButExcludeProcesses:", empty) };
            if desc.is_null() {
                return false;
            }
            unsafe {
                send_bool(desc, "setPrivate:", true);
                send_isize(desc, "setMuteBehavior:", 0);
            }
            let mut tap: AudioObjectID = 0;
            let status = unsafe { AudioHardwareCreateProcessTap(desc, &mut tap) };
            let granted = status == 0 && tap != 0;
            if granted {
                SYSTEM_TAP_STATUS.store(1, Ordering::Relaxed);
                unsafe { AudioHardwareDestroyProcessTap(tap) };
            } else {
                SYSTEM_TAP_STATUS.store(2, Ordering::Relaxed);
            }
            unsafe { send0(desc, "release") };
            granted
        })();
        unsafe { objc_autoreleasePoolPop(pool) };
        ok
    }

    impl Drop for CoreAudioStream {
        fn drop(&mut self) {
            unsafe {
                let _ = AudioDeviceStop(self.device, self.proc_id);
                let _ = AudioDeviceDestroyIOProcID(self.device, self.proc_id);
                if let Some(a) = self.aggregate {
                    let _ = AudioHardwareDestroyAggregateDevice(a);
                }
                if let Some(t) = self.tap {
                    let _ = AudioHardwareDestroyProcessTap(t);
                }
                if !self.tap_desc.is_null() {
                    send0(self.tap_desc, "release");
                }
                // Reclaim the Arc after the IOProc is destroyed so the callback can no longer run.
                drop(Arc::from_raw(self.shared));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_mac_app_bundles_and_matches_voice_apps() {
        let apps: Vec<String> = vec![
            "Discord".into(),
            "Slack".into(),
            "ms-teams".into(),
            "ts3client".into(),
        ];
        assert_eq!(
            normalize_app_token("/Applications/Discord.app/Contents/MacOS/Discord"),
            "discord"
        );
        assert_eq!(
            normalize_app_token(
                "/Applications/Discord.app/Contents/Frameworks/Discord Helper (Renderer).app/Contents/MacOS/Discord Helper (Renderer)"
            ),
            "discord"
        );
        assert!(exe_matches_app_list("com.hnc.Discord", &apps));
        assert!(exe_matches_app_list("com.tinyspeck.slackmacgap", &apps));
        assert!(exe_matches_app_list("com.microsoft.teams2", &apps));
        assert!(exe_matches_app_list(
            "/Applications/TeamSpeak 3 Client.app/Contents/MacOS/ts3client_mac",
            &apps
        ));
        assert!(!exe_matches_app_list("com.apple.Safari", &apps));
    }
}
