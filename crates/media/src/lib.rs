//! Media pipeline: RAM-only bounded VecDeque ring buffer, crash-safe segmented disk buffer,
//! strict CFR muxer, FFmpeg export/Smart-Cut runner, audio waveforms, and hover-to-scrub sprites.
//! Implemented across Phases 2, 5, and 6.

pub const MEDIA_PIPELINE_VERSION: &str = env!("CARGO_PKG_VERSION");
