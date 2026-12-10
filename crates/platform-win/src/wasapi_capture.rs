//! Minimal WASAPI shared-mode capture used to feed game (loopback) and microphone audio into the
//! capture FFmpeg process. Each `PcmCapture` must be opened, read and dropped on the same thread.

/// Interleaved 32-bit float PCM capture from the default render device (loopback) or the default
/// microphone, in the device's own mix format.
pub struct PcmCapture {
    #[cfg(target_os = "windows")]
    inner: imp::WasapiStream,
}

impl PcmCapture {
    /// Opens loopback capture of the default output device (everything the PC is playing).
    pub fn open_system_loopback() -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            imp::WasapiStream::open(true).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("System audio capture is only implemented on Windows in this crate.".into())
        }
    }

    /// Opens capture of the default microphone.
    pub fn open_default_mic() -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        {
            imp::WasapiStream::open(false).map(|inner| Self { inner })
        }
        #[cfg(not(target_os = "windows"))]
        {
            Err("Microphone capture is only implemented on Windows in this crate.".into())
        }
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

#[cfg(target_os = "windows")]
mod imp {
    use windows::core::GUID;
    use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
    use windows::Win32::Media::Audio::{
        eCapture, eConsole, eRender, EDataFlow, IAudioCaptureClient, IAudioClient, IMMDevice,
        IMMDeviceEnumerator, MMDeviceEnumerator, AUDCLNT_BUFFERFLAGS_SILENT,
        AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_LOOPBACK, WAVEFORMATEX, WAVEFORMATEXTENSIBLE,
    };
    use windows::Win32::System::Com::{
        CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, CLSCTX_ALL,
        COINIT_MULTITHREADED,
    };

    const WAVE_FORMAT_PCM: u16 = 1;
    const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;
    const WAVE_FORMAT_EXTENSIBLE: u16 = 0xFFFE;
    // KSDATAFORMAT_SUBTYPE_IEEE_FLOAT
    const SUBTYPE_IEEE_FLOAT: GUID = GUID::from_u128(0x00000003_0000_0010_8000_00aa00389b71);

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
        enumerator: IMMDeviceEnumerator,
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

    impl WasapiStream {
        pub fn open(loopback: bool) -> Result<Self, String> {
            let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                return Err(format!("COM init failed: {hr:?}"));
            }
            let com = ComGuard(hr.is_ok());

            let enumerator: IMMDeviceEnumerator =
                unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }
                    .map_err(|e| e.to_string())?;
            let flow = if loopback { eRender } else { eCapture };
            let device = unsafe { enumerator.GetDefaultAudioEndpoint(flow, eConsole) }
                .map_err(|e| e.to_string())?;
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
                enumerator,
                flow,
                device_id,
                sample_rate,
                channels,
                kind,
                block_align,
                _com: com,
            })
        }

        pub fn default_changed(&self) -> bool {
            match unsafe { self.enumerator.GetDefaultAudioEndpoint(self.flow, eConsole) } {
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
