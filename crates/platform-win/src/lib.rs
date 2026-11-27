//! Windows platform backend (WGC/DXGI capture, D3D11VA/NVENC/AMF/QSV/x264 encoding,
//! WASAPI Application Loopback, Win32 foreground game & competing-recorder detection).
//! Implemented in Phases 2 and 3.

use truongclips_core::{EncoderBackend, GpuCapabilities, VideoCodec};

pub fn probe_stub_capabilities() -> GpuCapabilities {
    GpuCapabilities {
        adapter_name: "Windows GPU (Phase 2 probe pending)".into(),
        available_backends: vec![EncoderBackend::X264],
        supported_codecs: vec![VideoCodec::H264],
        software_fallback_only: true,
    }
}
