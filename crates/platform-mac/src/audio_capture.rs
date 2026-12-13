//! Core Audio capture used to feed game/system audio (a macOS 14.2+ process tap) and the default
//! microphone into the capture FFmpeg process. FFmpeg's AVFoundation input cannot record system
//! audio, so the daemon captures it itself and streams raw PCM to FFmpeg.

/// Interleaved 32-bit float PCM capture in the device's own sample rate and channel count.
pub struct PcmCapture {
    #[cfg(target_os = "macos")]
    inner: imp::CoreAudioStream,
}

impl PcmCapture {
    /// Opens a global process tap of everything the Mac is playing (needs System Audio Recording
    /// permission).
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
        #[cfg(target_os = "macos")]
        {
            imp::CoreAudioStream::open_default_input().map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "macos"))]
        {
            Err("Microphone capture is only implemented on macOS in this crate.".into())
        }
    }

    /// Process-tree loopback stub on macOS (macOS currently routes all desktop audio through the
    /// global Core Audio tap on the System Audio track).
    pub fn open_process_loopback(pid: u32, include_tree: bool) -> Result<Self, String> {
        let _ = (pid, include_tree);
        Err("Per-process audio loopback is not yet implemented on macOS.".into())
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

/// Normalizes an executable/bundle name token for matching.
pub fn normalize_app_token(raw: &str) -> String {
    let base = raw
        .trim()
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

/// Returns `true` when an executable/bundle name matches any configured app token.
pub fn exe_matches_app_list(exe_name: &str, app_names: &[String]) -> bool {
    let proc_stem = normalize_app_token(exe_name);
    if proc_stem.is_empty() {
        return false;
    }
    app_names.iter().any(|entry| {
        let needle = normalize_app_token(entry);
        needle.len() >= 3 && (proc_stem == needle || proc_stem.starts_with(&needle))
    })
}

pub fn find_matching_process_roots(_app_names: &[String]) -> Vec<u32> {
    Vec::new()
}

pub fn resolve_process_tree_root(_pid: u32) -> Option<u32> {
    None
}

pub fn active_audio_session_roots(_exclude_roots: &[u32]) -> Vec<u32> {
    Vec::new()
}

#[cfg(target_os = "macos")]
#[allow(non_upper_case_globals, non_snake_case)]
mod imp {
    use std::ffi::{c_char, c_void, CString};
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
    const kAudioDevicePropertyDeviceUID: u32 = fourcc(b"uid ");
    const kAudioDevicePropertyStreamFormat: u32 = fourcc(b"sfmt");
    const kAudioTapPropertyFormat: u32 = fourcc(b"tfmt");
    const kAudioObjectPropertyScopeGlobal: u32 = fourcc(b"glob");
    const kAudioObjectPropertyScopeInput: u32 = fourcc(b"inpt");
    const kAudioObjectPropertyElementMain: u32 = 0;
    const kAudioFormatLinearPCM: u32 = fourcc(b"lpcm");
    const kAudioFormatFlagIsFloat: u32 = 1;
    const kCFStringEncodingUTF8: u32 = 0x0800_0100;
    const kCFNumberSInt32Type: isize = 3;
    /// Keep at most this many seconds of unread audio so a stalled reader can't grow memory.
    const MAX_QUEUED_SECS: usize = 2;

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
        static kCFBooleanTrue: CFTypeRef;
        static kCFBooleanFalse: CFTypeRef;
        fn CFStringCreateWithCString(
            alloc: CFTypeRef,
            c_str: *const c_char,
            encoding: u32,
        ) -> CFTypeRef;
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

    struct Shared {
        queue: Mutex<Vec<f32>>,
        channels: usize,
        max_samples: usize,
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
        // An aggregate device lists its sub-device's input streams before the tap's, so read the
        // trailing buffers: one interleaved buffer, or one mono buffer per channel.
        let want = shared.channels;
        let last = &buffers[count - 1];
        let planar_start = count.checked_sub(want).filter(|_| want > 1);
        if last.mNumberChannels as usize == want || planar_start.is_none() {
            if last.mData.is_null() {
                return 0;
            }
            let n = last.mDataByteSize as usize / 4;
            let src = unsafe { std::slice::from_raw_parts(last.mData as *const f32, n) };
            let ch = last.mNumberChannels.max(1) as usize;
            if ch == want {
                queue.extend_from_slice(src);
            } else {
                for frame in src.chunks_exact(ch) {
                    for c in 0..want {
                        queue.push(frame[c.min(ch - 1)]);
                    }
                }
            }
        } else if let Some(first) = planar_start {
            let planes = &buffers[first..];
            let frames = planes
                .iter()
                .map(|b| b.mDataByteSize as usize / 4)
                .min()
                .unwrap_or(0);
            for i in 0..frames {
                for b in planes {
                    let v = if b.mData.is_null() {
                        0.0
                    } else {
                        unsafe { *(b.mData as *const f32).add(i) }
                    };
                    queue.push(v);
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
        pub sample_rate: u32,
        pub channels: u16,
    }

    impl CoreAudioStream {
        pub fn open_default_input() -> Result<Self, String> {
            let device: AudioObjectID = get_property(
                kAudioObjectSystemObject,
                kAudioHardwarePropertyDefaultInputDevice,
                kAudioObjectPropertyScopeGlobal,
            )
            .filter(|d| *d != 0)
            .ok_or("No default microphone")?;
            let fmt: AudioStreamBasicDescription = get_property(
                device,
                kAudioDevicePropertyStreamFormat,
                kAudioObjectPropertyScopeInput,
            )
            .ok_or("Could not read microphone format")?;
            Self::start(
                device,
                fmt,
                None,
                None,
                std::ptr::null_mut(),
                (kAudioHardwarePropertyDefaultInputDevice, device),
            )
        }

        pub fn open_system_tap() -> Result<Self, String> {
            let pool = unsafe { objc_autoreleasePoolPush() };
            let result = Self::open_system_tap_inner();
            unsafe { objc_autoreleasePoolPop(pool) };
            result
        }

        fn open_system_tap_inner() -> Result<Self, String> {
            let tap_class = class("CATapDescription");
            if tap_class.is_null() {
                return Err("Process taps need macOS 14.2 or later".into());
            }
            let empty = unsafe { send0(class("NSArray"), "array") };
            let desc = unsafe { send0(tap_class, "alloc") };
            let desc = unsafe { send_id(desc, "initStereoGlobalTapButExcludeProcesses:", empty) };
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
                unsafe { send0(desc, "release") };
                return Err(format!(
                    "System audio tap was refused ({status}); allow TruongClips under System Audio Recording"
                ));
            }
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
            let tap_uid = unsafe { send0(uuid, "UUIDString") } as CFTypeRef;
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
            let v_one = unsafe {
                CFNumberCreate(
                    std::ptr::null(),
                    kCFNumberSInt32Type,
                    &one as *const i32 as *const c_void,
                )
            };
            let (t, f) = unsafe { (kCFBooleanTrue, kCFBooleanFalse) };
            let sub = unsafe { cf_dict(&[(k_uid, output_uid)]) };
            let subs = unsafe { cf_array(&[sub]) };
            let tap_entry = unsafe { cf_dict(&[(k_uid, tap_uid), (k_drift, v_one)]) };
            let taps = unsafe { cf_array(&[tap_entry]) };
            let dict = unsafe {
                cf_dict(&[
                    (k_name, v_name),
                    (k_uid, v_agg_uid),
                    (k_master, output_uid),
                    (k_private, t),
                    (k_stacked, f),
                    (k_autostart, t),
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
            Self::start(aggregate, fmt, Some(aggregate), Some(tap), desc, followed)
        }

        fn start(
            device: AudioObjectID,
            fmt: AudioStreamBasicDescription,
            aggregate: Option<AudioObjectID>,
            tap: Option<AudioObjectID>,
            tap_desc: Id,
            followed: (u32, AudioObjectID),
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
            let float_pcm = fmt.mFormatID == kAudioFormatLinearPCM
                && fmt.mFormatFlags & kAudioFormatFlagIsFloat != 0
                && fmt.mBitsPerChannel == 32;
            if !float_pcm || fmt.mChannelsPerFrame == 0 || fmt.mSampleRate < 8_000.0 {
                release_all();
                return Err("Unsupported Core Audio stream format".into());
            }
            let channels = fmt.mChannelsPerFrame as usize;
            let sample_rate = fmt.mSampleRate.round() as u32;
            let shared = Arc::new(Shared {
                queue: Mutex::new(Vec::new()),
                channels,
                max_samples: sample_rate as usize * channels * MAX_QUEUED_SECS,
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
                sample_rate,
                channels: channels as u16,
            })
        }

        pub fn default_changed(&self) -> bool {
            let (selector, opened_on) = self.followed;
            get_property::<AudioObjectID>(
                kAudioObjectSystemObject,
                selector,
                kAudioObjectPropertyScopeGlobal,
            )
            .is_some_and(|now| now != 0 && now != opened_on)
        }

        pub fn read_into(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
            let shared = unsafe { &*self.shared };
            let mut queue = shared
                .queue
                .lock()
                .map_err(|_| "audio queue poisoned".to_string())?;
            out.extend_from_slice(&queue);
            queue.clear();
            Ok(())
        }
    }

    impl Drop for CoreAudioStream {
        fn drop(&mut self) {
            unsafe {
                AudioDeviceStop(self.device, self.proc_id);
                AudioDeviceDestroyIOProcID(self.device, self.proc_id);
                drop(Arc::from_raw(self.shared));
                if let Some(a) = self.aggregate {
                    AudioHardwareDestroyAggregateDevice(a);
                }
                if let Some(t) = self.tap {
                    AudioHardwareDestroyProcessTap(t);
                }
                if !self.tap_desc.is_null() {
                    send0(self.tap_desc, "release");
                }
            }
        }
    }
}
