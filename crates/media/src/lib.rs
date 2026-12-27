pub mod audio_dsp;
pub mod camera;
pub mod cfr_muxer;
pub mod disk_buffer;
pub mod ffmpeg;
pub mod ring_buffer;

pub use audio_dsp::{synthesize_chime_wav, ChimeKind, MicSoftLimiter, SilentMicDetector};
pub use cfr_muxer::{CfrPacer, PaceDecision};
pub use disk_buffer::{DiskBufferError, DiskRingBuffer, DiskSegment, LowDiskAction};
pub use ffmpeg::{
    atomic_write_verify_swap, atomic_write_verify_swap_cancellable, build_export_plan,
    build_export_plan_with_facecam, build_export_plan_with_fonts, build_multitrack_trim_plan,
    calculate_target_video_kbps, caption_preset_font_info, choose_export_encoder,
    compute_kept_intervals_rel, encode_timeout_for, encoder_quality_args,
    extract_audio_preview_stems_cancellable, extract_frame_grab, extract_frame_grab_cancellable,
    extract_thumbnail_cancellable, extract_waveform_peaks, extract_waveform_peaks_cancellable,
    ffmpeg_video_encoder_name, generate_hover_sprite_sheet, hevc_mp4_tag_args, locate_binary,
    locate_bundled_daemon, parse_sfnt_font_family, prepare_editor_audio, probe_clip,
    probe_clip_cancellable, render_ass_for_intervals, render_srt, render_srt_for_intervals,
    render_srt_shifted, resolve_custom_caption_font, run_binary_cancellable,
    run_binary_cancellable_background, run_binary_cancellable_background_with_stderr_lines,
    run_ffmpeg, run_ffmpeg_cancellable, sanitize_font_family_for_ass, stitch_montage_clips,
    stitch_montage_clips_cancellable, stitch_montage_with_options_cancellable, AudioPreviewStem,
    CameraSource, ExportPlan, MediaError, MontageInputSpec, MontageTransition, ProbedClipInfo,
};
pub use ring_buffer::RamRingBuffer;

pub const MEDIA_PIPELINE_VERSION: &str = env!("CARGO_PKG_VERSION");
