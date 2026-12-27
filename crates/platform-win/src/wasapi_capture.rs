//! Minimal WASAPI shared-mode capture used to feed game, voice-chat, system (loopback) and
//! microphone audio into the capture FFmpeg process. Each `PcmCapture` must be opened, read and
//! dropped on the same thread.

/// Windows WASAPI process loopback accepts one target PID per stream.
pub const fn supports_multi_exclude() -> bool {
    false
}

/// Interleaved 32-bit float PCM capture from the default render device (loopback), a specific
/// process tree (Windows 10 20348+ / Windows 11 application loopback), or the default microphone,
/// in the stream's own mix format.
pub struct PcmCapture {
    #[cfg(target_os = "windows")]
    inner: imp::WasapiStream,
}

impl PcmCapture {
    /// Opens loopback capture of the default output device (everything the PC is playing).
    pub fn open_system_loopback() -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            imp::WasapiStream::open(true, None).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("System audio capture is only implemented on Windows in this crate.".into())
        }
    }

    /// Opens Windows 10 20348+ / Windows 11 WASAPI Application Loopback capture for a target
    /// process tree (`include_tree = true` captures only that process tree; `include_tree = false`
    /// captures all desktop audio *except* that process tree).
    pub fn open_process_loopback(pid: u32, include_tree: bool) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            imp::WasapiStream::open_process_loopback(pid, include_tree).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = (pid, include_tree);
            Err("Process loopback capture is only implemented on Windows in this crate.".into())
        }
    }

    /// Multi-PID convenience wrapper (Windows supports one target PID per loopback client).
    pub fn open_multi_process_loopback(pids: &[u32], include_tree: bool) -> Result<Self, String> {
        match pids {
            [pid] => Self::open_process_loopback(*pid, include_tree),
            _ => Err("Windows WASAPI process loopback supports one target PID per client.".into()),
        }
    }

    /// Opens capture of the default microphone.
    pub fn open_default_mic() -> Result<Self, String> {
        Self::open_mic(None)
    }

    /// Opens capture of a specific microphone by WASAPI endpoint ID, falling back to the system
    /// default microphone when `device_id` is `None` or the requested device is unavailable.
    pub fn open_mic(device_id: Option<&str>) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            imp::WasapiStream::open(false, device_id).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = device_id;
            Err("Microphone capture is only implemented on Windows in this crate.".into())
        }
    }

    /// Stable endpoint ID and its identifier in the microphone picker.
    pub fn mic_identity(&self) -> Option<(String, String)> {
        #[cfg(windows)]
        if let Some(id) = self.inner.mic_id() {
            return Some((id.to_owned(), id.to_owned()));
        }
        None
    }

    pub fn mic_unavailable(&self) -> bool {
        #[cfg(windows)]
        {
            self.inner.mic_unavailable()
        }
        #[cfg(not(windows))]
        false
    }

    pub fn sample_rate(&self) -> u32 {
        #[cfg(target_os = "windows")]
        {
            self.inner.sample_rate
        }
        #[cfg(not(target_os = "windows"))]
        {
            48_000
        }
    }

    pub fn channels(&self) -> u16 {
        #[cfg(target_os = "windows")]
        {
            self.inner.channels
        }
        #[cfg(not(target_os = "windows"))]
        {
            2
        }
    }

    /// True when Windows now uses a different default device than the one this capture opened,
    /// so the caller can reopen and follow the switch (headset plugged in, and so on).
    /// Always `false` for virtual process-loopback streams (which automatically follow routing).
    pub fn default_changed(&self) -> bool {
        #[cfg(target_os = "windows")]
        {
            self.inner.default_changed()
        }
        #[cfg(not(target_os = "windows"))]
        {
            false
        }
    }

    /// Appends every captured frame that is ready (interleaved f32, `channels()` per frame).
    /// Returns an error when the device went away; reopen to follow the new default device.
    pub fn read_into(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
        #[cfg(target_os = "windows")]
        {
            self.inner.read_into(out)
        }
        #[cfg(not(target_os = "windows"))]
        {
            let _ = out;
            Ok(())
        }
    }
}

/// Normalizes an executable name or user-configured app token for matching (strips path
/// components, `.exe` suffix, and lowercases).
pub fn normalize_app_token(raw: &str) -> String {
    let base = raw
        .trim()
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    base.strip_suffix(".exe")
        .unwrap_or(&base)
        .trim()
        .to_string()
}

/// Returns `true` when an executable name (e.g. `DiscordPTB.exe`) matches any configured app
/// token (e.g. `"Discord"`, `"TeamSpeak"`, `"ts3client"`, `"Vesktop"`).
pub fn exe_matches_app_list(exe_name: &str, app_names: &[String]) -> bool {
    let proc_stem = normalize_app_token(exe_name);
    if proc_stem.is_empty() {
        return false;
    }
    app_names.iter().any(|entry| {
        let needle = normalize_app_token(entry);
        // Require at least 3 characters so accidental 1-2 char entries cannot match unrelated apps.
        needle.len() >= 3 && (proc_stem == needle || proc_stem.starts_with(&needle))
    })
}

/// Returns the root PIDs of all running process trees matching `app_names` (so multi-process apps
/// like Discord/Electron are captured once from their top-level process without double-counting).
pub fn find_matching_process_roots(app_names: &[String]) -> Vec<u32> {
    #[cfg(target_os = "windows")]
    {
        imp::find_matching_process_roots(app_names)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = app_names;
        Vec::new()
    }
}

/// Resolves a running process `pid` to the highest ancestor sharing the same executable name, or
/// returns `None` if the process is no longer running.
pub fn resolve_process_tree_root(pid: u32) -> Option<u32> {
    #[cfg(target_os = "windows")]
    {
        imp::resolve_process_tree_root(pid)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = pid;
        None
    }
}

/// Returns root PIDs of processes currently holding an active render audio session on the default
/// output device whose process trees do NOT descend from any PID in `exclude_roots`.
pub fn active_audio_session_roots(exclude_roots: &[u32]) -> Vec<u32> {
    #[cfg(target_os = "windows")]
    {
        imp::active_audio_session_roots(exclude_roots)
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = exclude_roots;
        Vec::new()
    }
}

#[cfg(target_os = "windows")]
mod imp {
    use super::{exe_matches_app_list, normalize_app_token};
    use std::collections::{HashMap, HashSet};
    use std::mem::ManuallyDrop;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};
    use windows::core::{implement, IUnknown, Interface, Result as WinResult, GUID};
    use windows::Win32::Foundation::{CloseHandle, RPC_E_CHANGED_MODE};
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, eRender, ActivateAudioInterfaceAsync, AudioSessionStateActive,
        EDataFlow, IActivateAudioInterfaceAsyncOperation, IActivateAudioInterfaceCompletionHandler,
        IActivateAudioInterfaceCompletionHandler_Impl, IAudioCaptureClient, IAudioClient,
        IAudioSessionControl2, IAudioSessionManager2, IMMDevice, IMMDeviceEnumerator,
        MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT, AUDCLNT_SHAREMODE_SHARED,
        AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM, AUDCLNT_STREAMFLAGS_LOOPBACK,
        AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, AUDIOCLIENT_ACTIVATION_PARAMS,
        AUDIOCLIENT_ACTIVATION_PARAMS_0, AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
        AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS, DEVICE_STATE_ACTIVE,
        PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE,
        PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE, VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
        WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::StructuredStorage::{
        PROPVARIANT, PROPVARIANT_0, PROPVARIANT_0_0, PROPVARIANT_0_0_0,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IAgileObject,
        IAgileObject_Impl, BLOB, CLSCTX_ALL, COINIT_MULTITHREADED,
    };
    use windows::Win32::System::Diagnostics::ToolHelp::{
        CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W,
        TH32CS_SNAPPROCESS,
    };
    use windows::Win32::System::Variant::VT_BLOB;

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);
    const ACTIVATE_TIMEOUT: Duration = Duration::from_secs(3);

    #[derive(Clone, Copy)]
    enum SampleKind {
        F32,
        I16,
        I24,
        I32,
    }

    pub struct WasapiStream {
        // Field order matters: COM objects must be released before `CoUninitialize`.
        client: IAudioClient,
        capture: IAudioCaptureClient,
        mic: Option<IMMDevice>,
        enumerator: Option<IMMDeviceEnumerator>,
        flow: EDataFlow,
        device_id: String,
        pub sample_rate: u32,
        pub channels: u16,
        kind: SampleKind,
        block_align: usize,
        _com: ComGuard,
    }

    fn device_id(device: &IMMDevice) -> Option<String> {
        let raw = unsafe { device.GetId() }.ok()?;
        let id = unsafe { raw.to_string() }.ok();
        unsafe { CoTaskMemFree(Some(raw.0 as *const _)) };
        id
    }

    struct ComGuard(bool);
    impl Drop for ComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe { CoUninitialize() };
            }
        }
    }

    /// `IAudioClient` obtained from `ActivateAudioInterfaceAsync` in MTA (`COINIT_MULTITHREADED`)
    /// is agile/free-threaded; transferring unique ownership from the completion callback back to
    /// the activating MTA thread is safe.
    struct SendAudioClient(IAudioClient);
    unsafe impl Send for SendAudioClient {}

    struct ActivationSignal {
        done: Mutex<Option<Result<SendAudioClient, String>>>,
        cv: Condvar,
    }

    #[implement(IActivateAudioInterfaceCompletionHandler, IAgileObject)]
    struct ProcessLoopbackCompletion {
        signal: Arc<ActivationSignal>,
    }

    impl IAgileObject_Impl for ProcessLoopbackCompletion_Impl {}

    impl IActivateAudioInterfaceCompletionHandler_Impl for ProcessLoopbackCompletion_Impl {
        fn ActivateCompleted(
            &self,
            activateoperation: windows::core::Ref<'_, IActivateAudioInterfaceAsyncOperation>,
        ) -> WinResult<()> {
            let outcome = match activateoperation.as_ref() {
                Some(op) => {
                    let mut hr = windows::core::HRESULT(0);
                    let mut unk: Option<IUnknown> = None;
                    match unsafe { op.GetActivateResult(&mut hr, &mut unk) } {
                        Ok(()) => {
                            if hr.is_err() {
                                Err(format!("Process loopback activation failed: {hr:?}"))
                            } else if let Some(u) = unk {
                                u.cast::<IAudioClient>()
                                    .map(SendAudioClient)
                                    .map_err(|e| format!("Cast IAudioClient failed: {e}"))
                            } else {
                                Err("Process loopback activation returned no IAudioClient.".into())
                            }
                        }
                        Err(e) => Err(format!("GetActivateResult failed: {e}")),
                    }
                }
                None => Err("ActivateCompleted received null operation.".into()),
            };
            if let Ok(mut guard) = self.signal.done.lock() {
                *guard = Some(outcome);
                self.signal.cv.notify_all();
            }
            Ok(())
        }
    }

    impl WasapiStream {
        pub fn open(loopback: bool, target_id: Option<&str>) -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(format!("COM init failed: {hr:?}"));
            }
            let com = ComGuard(hr.is_ok());

            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|e| e.to_string())?;
            let flow = if loopback { eRender } else { eCapture };
            let requested = target_id.map(str::trim).filter(|s| !s.is_empty());
            let device = if !loopback {
                if let Some(req_id) = requested {
                    let wide: Vec<u16> = req_id.encode_utf16().chain(std::iter::once(0)).collect();
                    match unsafe { enumerator.GetDevice(windows::core::PCWSTR(wide.as_ptr())) } {
                        // Unplugged devices often retain a valid endpoint
                        // object. Never change mics on a transient COM error.
                        Ok(dev)
                            if unsafe { dev.GetState() }.map_err(|e| e.to_string())?
                                == DEVICE_STATE_ACTIVE =>
                        {
                            dev
                        }
                        Err(e) if e.code().0 as u32 != 0x80070490 => return Err(e.to_string()),
                        _ => unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                            .map_err(|e| e.to_string())?,
                    }
                } else {
                    unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                        .map_err(|e| e.to_string())?
                }
            } else {
                unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                    .map_err(|e| e.to_string())?
            };
            let device_id = device_id(&device).unwrap_or_default();
            let client: IAudioClient =
                unsafe { device.Activate(CLSCTX_ALL, None) }.map_err(|e| e.to_string())?;

            let mix = unsafe { client.GetMixFormat() }.map_err(|e| e.to_string())?;
            if mix.is_null() {
                return Err("Audio device returned no mix format.".into());
            }
            let parsed = unsafe { parse_format(mix) };
            let init = parsed.and_then(|(rate, channels, kind, align)| {
                let flags = if loopback {
                    AUDCLNT_STREAMFLAGS_LOOPBACK
                } else {
                    0
                };
                // 1-second shared buffer: generous enough that a slow reader never loses audio.
                unsafe {
                    client.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, mix, None)
                }
                .map_err(|e| e.to_string())
                .map(|()| (rate, channels, kind, align))
            });
            unsafe { CoTaskMemFree(Some(mix as *const _)) };
            let (sample_rate, channels, kind, block_align) = init?;

            let capture: IAudioCaptureClient =
                unsafe { client.GetService() }.map_err(|e| e.to_string())?;
            unsafe { client.Start() }.map_err(|e| e.to_string())?;

            Ok(Self {
                client,
                capture,
                mic: (!loopback).then_some(device),
                enumerator: loopback.then_some(enumerator),
                flow,
                device_id,
                sample_rate,
                channels,
                kind,
                block_align,
                _com: com,
            })
        }

        pub fn open_process_loopback(pid: u32, include_tree: bool) -> Result<Self, String> {
            if pid == 0 {
                return Err("Invalid target PID 0 for process loopback.".into());
            }
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(format!("COM init failed: {hr:?}"));
            }
            let com = ComGuard(hr.is_ok());

            let mut params = AUDIOCLIENT_ACTIVATION_PARAMS {
                ActivationType: AUDIOCLIENT_ACTIVATION_TYPE_PROCESS_LOOPBACK,
                Anonymous: AUDIOCLIENT_ACTIVATION_PARAMS_0 {
                    ProcessLoopbackParams: AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS {
                        TargetProcessId: pid,
                        ProcessLoopbackMode: if include_tree {
                            PROCESS_LOOPBACK_MODE_INCLUDE_TARGET_PROCESS_TREE
                        } else {
                            PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE
                        },
                    },
                },
            };

            // Wrap in `ManuallyDrop` so `PROPVARIANT::drop` never invokes `CoTaskMemFree` on our
            // stack-allocated `AUDIOCLIENT_ACTIVATION_PARAMS`.
            let activation_pv = ManuallyDrop::new(PROPVARIANT {
                Anonymous: PROPVARIANT_0 {
                    Anonymous: ManuallyDrop::new(PROPVARIANT_0_0 {
                        vt: VT_BLOB,
                        wReserved1: 0,
                        wReserved2: 0,
                        wReserved3: 0,
                        Anonymous: PROPVARIANT_0_0_0 {
                            blob: BLOB {
                                cbSize: std::mem::size_of::<AUDIOCLIENT_ACTIVATION_PARAMS>() as u32,
                                pBlobData: std::ptr::from_mut(&mut params).cast::<u8>(),
                            },
                        },
                    }),
                },
            });

            let signal = Arc::new(ActivationSignal {
                done: Mutex::new(None),
                cv: Condvar::new(),
            });
            let handler: IActivateAudioInterfaceCompletionHandler = ProcessLoopbackCompletion {
                signal: Arc::clone(&signal),
            }
            .into();

            let _op = unsafe {
                ActivateAudioInterfaceAsync(
                    VIRTUAL_AUDIO_DEVICE_PROCESS_LOOPBACK,
                    &IAudioClient::IID,
                    Some(std::ptr::from_ref(&*activation_pv)),
                    &handler,
                )
            }
            .map_err(|e| format!("ActivateAudioInterfaceAsync failed: {e}"))?;

            let deadline = Instant::now() + ACTIVATE_TIMEOUT;
            let SendAudioClient(client) = {
                let mut guard = signal
                    .done
                    .lock()
                    .map_err(|_| "Process loopback activation mutex poisoned.".to_string())?;
                loop {
                    if let Some(res) = guard.take() {
                        break res?;
                    }
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    if remaining.is_zero() {
                        return Err("Process loopback activation timed out.".into());
                    }
                    let (next, _) = signal
                        .cv
                        .wait_timeout(guard, remaining)
                        .map_err(|_| "Process loopback activation wait poisoned.".to_string())?;
                    guard = next;
                }
            };

            // Process loopback `IAudioClient` does not implement `GetMixFormat`; initialize with an
            // explicit 48 kHz stereo format (preferring native IEEE float, falling back to PCM).
            let float_fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_IEEE_FLOAT,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 8,
                nBlockAlign: 8,
                wBitsPerSample: 32,
                cbSize: 0,
            };
            let pcm16_fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let auto_flags = AUDCLNT_STREAMFLAGS_LOOPBACK
                | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;

            let (kind, block_align) = if unsafe {
                client.Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_LOOPBACK,
                    10_000_000,
                    0,
                    &float_fmt,
                    None,
                )
            }
            .is_ok()
                || unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        auto_flags,
                        10_000_000,
                        0,
                        &float_fmt,
                        None,
                    )
                }
                .is_ok()
            {
                (SampleKind::F32, 8usize)
            } else {
                unsafe {
                    client.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        AUDCLNT_STREAMFLAGS_LOOPBACK,
                        10_000_000,
                        0,
                        &pcm16_fmt,
                        None,
                    )
                }
                .map_err(|e| format!("Process loopback Initialize failed: {e}"))?;
                (SampleKind::I16, 4usize)
            };

            let capture: IAudioCaptureClient =
                unsafe { client.GetService() }.map_err(|e| e.to_string())?;
            unsafe { client.Start() }.map_err(|e| e.to_string())?;

            Ok(Self {
                client,
                capture,
                mic: None,
                enumerator: None,
                flow: eRender,
                device_id: String::new(),
                sample_rate: 48_000,
                channels: 2,
                kind,
                block_align,
                _com: com,
            })
        }

        pub fn mic_id(&self) -> Option<&str> {
            (self.mic.is_some() && !self.device_id.is_empty()).then_some(self.device_id.as_str())
        }

        pub fn mic_unavailable(&self) -> bool {
            self.mic.as_ref().is_some_and(|device| {
                // SAFETY: the endpoint is owned by this COM capture thread.
                unsafe { device.GetState() }.is_ok_and(|state| state != DEVICE_STATE_ACTIVE)
            })
        }

        pub fn default_changed(&self) -> bool {
            let Some(enumerator) = self.enumerator.as_ref() else {
                return false;
            };
            match unsafe { enumerator.GetDefaultAudioEndpoint(self.flow, eConsole) } {
                Ok(device) => device_id(&device).is_some_and(|id| id != self.device_id),
                // No default device right now: keep the current stream until one appears.
                Err(_) => false,
            }
        }

        pub fn read_into(&mut self, out: &mut Vec<f32>) -> Result<(), String> {
            loop {
                let pending =
                    unsafe { self.capture.GetNextPacketSize() }.map_err(|e| e.to_string())?;
                if pending == 0 {
                    return Ok(());
                }
                let mut data: *mut u8 = std::ptr::null_mut();
                let mut frames: u32 = 0;
                let mut flags: u32 = 0;
                unsafe {
                    self.capture
                        .GetBuffer(&mut data, &mut frames, &mut flags, None, None)
                }
                .map_err(|e| e.to_string())?;
                let samples = frames as usize * self.channels as usize;
                if flags & (AUDCLNT_BUFFERFLAGS_SILENT.0 as u32) != 0 || data.is_null() {
                    out.resize(out.len() + samples, 0.0);
                } else {
                    let bytes = unsafe {
                        std::slice::from_raw_parts(data, frames as usize * self.block_align)
                    };
                    convert_samples(bytes, self.kind, out);
                }
                unsafe { self.capture.ReleaseBuffer(frames) }.map_err(|e| e.to_string())?;
            }
        }
    }

    impl Drop for WasapiStream {
        fn drop(&mut self) {
            let _ = unsafe { self.client.Stop() };
        }
    }

    /// Snapshot of `(pid -> (parent_pid, exe_name))`.
    fn snapshot_processes() -> HashMap<u32, (u32, String)> {
        let mut map = HashMap::new();
        let Ok(snap) = (unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }) else {
            return map;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if unsafe { Process32FirstW(snap, &mut entry) }.is_ok() {
            loop {
                let end = entry
                    .szExeFile
                    .iter()
                    .position(|&c| c == 0)
                    .unwrap_or(entry.szExeFile.len());
                let name = String::from_utf16_lossy(&entry.szExeFile[..end]);
                if entry.th32ProcessID != 0 {
                    map.insert(entry.th32ProcessID, (entry.th32ParentProcessID, name));
                }
                if unsafe { Process32NextW(snap, &mut entry) }.is_err() {
                    break;
                }
            }
        }
        let _ = unsafe { CloseHandle(snap) };
        map
    }

    fn same_exe_root(pid: u32, procs: &HashMap<u32, (u32, String)>) -> Option<u32> {
        let (_, exe) = procs.get(&pid)?;
        let stem = normalize_app_token(exe);
        let mut cur = pid;
        let mut visited = HashSet::new();
        visited.insert(cur);
        for _ in 0..32 {
            let Some((parent, _)) = procs.get(&cur) else {
                break;
            };
            if *parent == 0 || !visited.insert(*parent) {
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
            if *parent == 0 {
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
        let matched: HashSet<u32> = procs
            .iter()
            .filter(|(_, (_, name))| exe_matches_app_list(name, app_names))
            .map(|(pid, _)| *pid)
            .collect();
        if matched.is_empty() {
            return Vec::new();
        }
        let mut roots: Vec<u32> = matched
            .iter()
            .copied()
            .filter(|&pid| {
                // Keep only top-most matched ancestors so process-tree loopback never double-captures.
                let mut cur = pid;
                let mut visited = HashSet::new();
                visited.insert(cur);
                for _ in 0..32 {
                    let Some((parent, _)) = procs.get(&cur) else {
                        break;
                    };
                    if *parent == 0 || !visited.insert(*parent) {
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
        same_exe_root(pid, &procs)
    }

    pub fn active_audio_session_roots(exclude_roots: &[u32]) -> Vec<u32> {
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        if hr.is_err() && hr != RPC_E_CHANGED_MODE {
            return Vec::new();
        }
        let _com = ComGuard(hr.is_ok());

        let Ok(enumerator) = (unsafe {
            CoCreateInstance::<_, IMMDeviceEnumerator>(&MMDeviceEnumerator, None, CLSCTX_ALL)
        }) else {
            return Vec::new();
        };
        let Ok(device) = (unsafe { enumerator.GetDefaultAudioEndpoint(eRender, eConsole) }) else {
            return Vec::new();
        };
        let Ok(mgr) = (unsafe { device.Activate::<IAudioSessionManager2>(CLSCTX_ALL, None) })
        else {
            return Vec::new();
        };
        let Ok(sessions) = (unsafe { mgr.GetSessionEnumerator() }) else {
            return Vec::new();
        };
        let Ok(count) = (unsafe { sessions.GetCount() }) else {
            return Vec::new();
        };
        if count <= 0 {
            return Vec::new();
        }

        let procs = snapshot_processes();
        let excluded: HashSet<u32> = exclude_roots.iter().copied().collect();
        let my_pid = std::process::id();
        let mut roots = Vec::new();

        for i in 0..count {
            let Ok(ctrl) = (unsafe { sessions.GetSession(i) }) else {
                continue;
            };
            let Ok(state) = (unsafe { ctrl.GetState() }) else {
                continue;
            };
            if state != AudioSessionStateActive {
                continue;
            }
            let Ok(ctrl2) = ctrl.cast::<IAudioSessionControl2>() else {
                continue;
            };
            let Ok(pid) = (unsafe { ctrl2.GetProcessId() }) else {
                continue;
            };
            if pid == 0 || pid == my_pid || has_ancestor_in(pid, &excluded, &procs) {
                continue;
            }
            let root = same_exe_root(pid, &procs).unwrap_or(pid);
            if !excluded.contains(&root) {
                roots.push(root);
            }
        }
        roots.sort_unstable();
        roots.dedup();
        roots.truncate(4);
        roots
    }

    unsafe fn parse_format(
        fmt: *const WAVEFORMATEX,
    ) -> Result<(u32, u16, SampleKind, usize), String> {
        let f = unsafe { std::ptr::read_unaligned(fmt) };
        let tag = f.wFormatTag;
        let bits = f.wBitsPerSample;
        let is_float = match tag {
            WAVE_FORMAT_IEEE_FLOAT => true,
            WAVE_FORMAT_PCM => false,
            WAVE_FORMAT_EXTENSIBLE => {
                let ext = unsafe { std::ptr::read_unaligned(fmt as *const WAVEFORMATEXTENSIBLE) };
                let sub = ext.SubFormat;
                sub == SUBTYPE_IEEE_FLOAT
            }
            other => return Err(format!("Unsupported audio format tag {other}")),
        };
        let kind = match (is_float, bits) {
            (true, 32) => SampleKind::F32,
            (false, 16) => SampleKind::I16,
            (false, 24) => SampleKind::I24,
            (false, 32) => SampleKind::I32,
            _ => return Err(format!("Unsupported audio sample size {bits}")),
        };
        if f.nChannels == 0 || f.nSamplesPerSec == 0 || f.nBlockAlign == 0 {
            return Err("Audio device reported an empty format.".into());
        }
        Ok((f.nSamplesPerSec, f.nChannels, kind, f.nBlockAlign as usize))
    }

    fn convert_samples(bytes: &[u8], kind: SampleKind, out: &mut Vec<f32>) {
        match kind {
            SampleKind::F32 => out.extend(
                bytes
                    .chunks_exact(4)
                    .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]])),
            ),
            SampleKind::I16 => out.extend(
                bytes
                    .chunks_exact(2)
                    .map(|b| f32::from(i16::from_le_bytes([b[0], b[1]])) / 32_768.0),
            ),
            SampleKind::I24 => out.extend(bytes.chunks_exact(3).map(|b| {
                let v = i32::from_le_bytes([0, b[0], b[1], b[2]]) >> 8;
                v as f32 / 8_388_608.0
            })),
            SampleKind::I32 => out.extend(
                bytes
                    .chunks_exact(4)
                    .map(|b| i32::from_le_bytes([b[0], b[1], b[2], b[3]]) as f32 / 2_147_483_648.0),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exe_matcher_handles_discord_variants_and_extensions() {
        let apps: Vec<String> = vec![
            "Discord".into(),
            "TeamSpeak.exe".into(),
            "ts3client".into(),
            "Vesktop".into(),
            "a".into(),
        ];
        assert!(exe_matches_app_list("Discord.exe", &apps));
        assert!(exe_matches_app_list("DiscordPTB.exe", &apps));
        assert!(exe_matches_app_list("DiscordCanary.exe", &apps));
        assert!(exe_matches_app_list(
            "C:\\Users\\me\\AppData\\Discord.exe",
            &apps
        ));
        assert!(exe_matches_app_list("ts3client_win64.exe", &apps));
        assert!(exe_matches_app_list("Vesktop.exe", &apps));
        assert!(!exe_matches_app_list("Valorant.exe", &apps));
        assert!(!exe_matches_app_list("app.exe", &apps));
    }

    #[cfg(target_os = "windows")]
    #[test]
    fn process_loopback_include_and_exclude_open_and_read_cleanly() {
        let pid = std::process::id();
        assert_eq!(resolve_process_tree_root(pid), Some(pid));

        let mut inc = PcmCapture::open_process_loopback(pid, true)
            .expect("Windows 10 20348+ / Windows 11 should open INCLUDE process loopback");
        assert_eq!(inc.sample_rate(), 48_000);
        assert_eq!(inc.channels(), 2);
        let mut buf = Vec::new();
        inc.read_into(&mut buf)
            .expect("read_into INCLUDE should succeed");

        let mut exc = PcmCapture::open_process_loopback(pid, false)
            .expect("Windows 10 20348+ / Windows 11 should open EXCLUDE process loopback");
        assert_eq!(exc.sample_rate(), 48_000);
        assert_eq!(exc.channels(), 2);
        buf.clear();
        exc.read_into(&mut buf)
            .expect("read_into EXCLUDE should succeed");
    }
}
