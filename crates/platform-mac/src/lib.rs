//! macOS 14.2+ Apple Silicon platform backend (ScreenCaptureKit, VideoToolbox + Metal,
//! Core Audio Process Taps, NSWorkspace active-app detection, DiskArbitration Volume UUID,
//! and TCC Screen/System Audio permission diagnostics).
//! Implemented in Phases 2 and 3.

use truongclips_core::{EncoderBackend, GpuCapabilities, VideoCodec};

pub fn probe_stub_capabilities() -> GpuCapabilities {
    GpuCapabilities {
        adapter_name: "Apple Silicon VideoToolbox (Phase 2 probe pending)".into(),
        available_backends: vec![EncoderBackend::VideoToolbox],
        supported_codecs: vec![VideoCodec::Hevc, VideoCodec::H264],
        software_fallback_only: false,
    }
}
