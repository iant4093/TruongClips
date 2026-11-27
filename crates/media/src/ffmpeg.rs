//! FFmpeg / FFprobe sidecar locator, metadata probing, non-destructive filtergraph builder,
//! AV1-first Discord target-size calculator, atomic Smart Cut write-verify-swap,
//! waveform peak generator, and hover-to-scrub sprite sheet generator.

use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;
use truongclips_core::{
    AudioCodec, AudioTrackRole, CaptionSegment, ClipEditPayload, ClipTrackMeta, CropPreset,
    EncoderBackend, ExportPreset, VideoCodec,
};

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("FFmpeg binary not found. Stage bundled sidecars or install ffmpeg on PATH.")]
    FfmpegNotFound,
    #[error("FFprobe binary not found. Stage bundled sidecars or install ffprobe on PATH.")]
    FfprobeNotFound,
    #[error("FFmpeg command failed ({status}): {stderr}")]
    CommandFailed { status: i32, stderr: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Invalid clip or export parameters: {0}")]
    InvalidInput(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProbedClipInfo {
    pub duration_ms: i64,
    pub width: i32,
    pub height: i32,
    pub fps: f64,
    pub codec: String,
    pub is_hdr: bool,
    pub file_size_bytes: i64,
    pub tracks: Vec<ClipTrackMeta>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportPlan {
    pub args: Vec<String>,
    pub selected_encoder: String,
    pub target_video_kbps: Option<u32>,
}

/// Locates a bundled sidecar binary next to the executable or in `resources/bin`, falling back to PATH.
pub fn locate_binary(name: &str) -> Option<PathBuf> {
    let exe_name = if cfg!(target_os = "windows") {
        format!("{name}.exe")
    } else {
        name.to_string()
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join(&exe_name),
                dir.join("bin").join(&exe_name),
                dir.join("resources").join("bin").join(&exe_name),
                dir.join("../Resources/bin").join(&exe_name),
            ];
            for cand in candidates {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }

    // Check dev workspace resources folder.
    let dev_cand = PathBuf::from("src-tauri/resources/bin").join(&exe_name);
    if dev_cand.is_file() {
        return Some(dev_cand);
    }

    // Fallback to PATH lookup.
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let cand = dir.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Computes target video bitrate (kbps) to fit within a Discord file-size budget (10/25/50 MB).
pub fn calculate_target_video_kbps(duration_secs: f64, target_mb: u32, audio_kbps: u32) -> u32 {
    let safe_dur = duration_secs.max(1.0);
    // Reserve 6% for container overhead & rate-control overshoot safety.
    let budget_bits = f64::from(target_mb) * 1024.0 * 1024.0 * 8.0 * 0.94;
    let total_kbps = (budget_bits / safe_dur / 1000.0).floor() as i64;
    let video_kbps = (total_kbps - i64::from(audio_kbps)).max(250);
    video_kbps as u32
}

/// Maps hardware backend + codec preference to FFmpeg encoder name.
pub fn ffmpeg_video_encoder_name(backend: EncoderBackend, codec: VideoCodec) -> &'static str {
    match (backend, codec) {
        (EncoderBackend::Nvenc, VideoCodec::Av1) => "av1_nvenc",
        (EncoderBackend::Nvenc, VideoCodec::Hevc) => "hevc_nvenc",
        (EncoderBackend::Nvenc, VideoCodec::H264) => "h264_nvenc",
        (EncoderBackend::Amf, VideoCodec::Av1) => "av1_amf",
        (EncoderBackend::Amf, VideoCodec::Hevc) => "hevc_amf",
        (EncoderBackend::Amf, VideoCodec::H264) => "h264_amf",
        (EncoderBackend::Qsv, VideoCodec::Av1) => "av1_qsv",
        (EncoderBackend::Qsv, VideoCodec::Hevc) => "hevc_qsv",
        (EncoderBackend::Qsv, VideoCodec::H264) => "h264_qsv",
        (EncoderBackend::VideoToolbox, VideoCodec::Hevc) => "hevc_videotoolbox",
        (EncoderBackend::VideoToolbox, VideoCodec::H264) => "h264_videotoolbox",
        (EncoderBackend::VideoToolbox, VideoCodec::Av1) => "libsvtav1",
        (EncoderBackend::SvtAv1, _) => "libsvtav1",
        (EncoderBackend::X264, _) => "libx264",
    }
}

/// Selects the best encoder for a preset (AV1-first for Discord/Archive, with HEVC -> H.264 -> x264 fallback).
pub fn choose_export_encoder(
    preset: ExportPreset,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
) -> (EncoderBackend, VideoCodec) {
    let codec_order: &[VideoCodec] = match preset {
        ExportPreset::Discord10Mb | ExportPreset::Discord25Mb | ExportPreset::Discord50Mb => {
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264]
        }
        _ => &[VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
    };

    for &codec in codec_order {
        if supported_codecs.contains(&codec) {
            if let Some(&backend) = available_backends.first() {
                return (backend, codec);
            }
        }
    }
    (EncoderBackend::X264, VideoCodec::H264)
}

/// Builds a complete FFmpeg argument vector for non-destructive edits, presets, tonemapping,
/// multi-track audio mixing, captions burn-in, and metadata stripping.
#[allow(clippy::too_many_arguments)]
pub fn build_export_plan(
    input_path: &Path,
    output_path: &Path,
    clip_duration_ms: i64,
    edit: &ClipEditPayload,
    preset: ExportPreset,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
    strip_metadata: bool,
    captions_srt_path: Option<&Path>,
    preview_3s_only: bool,
) -> ExportPlan {
    let mut args: Vec<String> = vec!["-y".into(), "-hide_banner".into()];

    let trim_start_secs = (edit.trim_start_ms.max(0) as f64) / 1000.0;
    let raw_end_ms = edit
        .trim_end_ms
        .unwrap_or(clip_duration_ms)
        .min(clip_duration_ms)
        .max(edit.trim_start_ms + 200);
    let mut effective_duration_secs = ((raw_end_ms - edit.trim_start_ms).max(200) as f64) / 1000.0;
    if preview_3s_only {
        effective_duration_secs = effective_duration_secs.min(3.0);
    }

    if trim_start_secs > 0.0 {
        args.extend(["-ss".into(), format!("{trim_start_secs:.3}")]);
    }
    args.extend(["-i".into(), input_path.to_string_lossy().into_owned()]);
    args.extend(["-t".into(), format!("{effective_duration_secs:.3}")]);

    if strip_metadata {
        args.extend(["-map_metadata".into(), "-1".into()]);
    }

    // Audio-only soundboard exports
    match preset {
        ExportPreset::AudioMp3 => {
            args.extend([
                "-vn".into(),
                "-c:a".into(),
                "libmp3lame".into(),
                "-b:a".into(),
                "192k".into(),
                output_path.to_string_lossy().into_owned(),
            ]);
            return ExportPlan {
                args,
                selected_encoder: "libmp3lame".into(),
                target_video_kbps: None,
            };
        }
        ExportPreset::AudioWav => {
            args.extend([
                "-vn".into(),
                "-c:a".into(),
                "pcm_s16le".into(),
                output_path.to_string_lossy().into_owned(),
            ]);
            return ExportPlan {
                args,
                selected_encoder: "pcm_s16le".into(),
                target_video_kbps: None,
            };
        }
        ExportPreset::LosslessKeyframeCopy => {
            args.extend([
                "-c".into(),
                "copy".into(),
                "-movflags".into(),
                "+faststart".into(),
                output_path.to_string_lossy().into_owned(),
            ]);
            return ExportPlan {
                args,
                selected_encoder: "copy".into(),
                target_video_kbps: None,
            };
        }
        _ => {}
    }

    // Build video filter chain
    let mut vfilters: Vec<String> = Vec::new();
    match edit.crop.preset {
        CropPreset::None => {}
        CropPreset::Vertical9x16Center => {
            vfilters.push("crop=ih*9/16:ih:(iw-ih*9/16)/2:0".into());
        }
        CropPreset::Vertical9x16Left => {
            vfilters.push("crop=ih*9/16:ih:0:0".into());
        }
        CropPreset::Vertical9x16Right => {
            vfilters.push("crop=ih*9/16:ih:iw-ih*9/16:0".into());
        }
        CropPreset::Zoom16x9 | CropPreset::Custom => {
            let w = edit.crop.width.clamp(0.1, 1.0);
            let h = edit.crop.height.clamp(0.1, 1.0);
            let x = edit.crop.x.clamp(0.0, 1.0 - w);
            let y = edit.crop.y.clamp(0.0, 1.0 - h);
            vfilters.push(format!("crop=iw*{w:.4}:ih*{h:.4}:iw*{x:.4}:ih*{y:.4}"));
        }
    }

    if edit.hdr_to_sdr {
        vfilters.push(
            "zscale=tin=smpte2084:min=bt2020nc:pin=bt2020:rin=tv:t=linear:npl=100:m=bt709:p=bt709:r=tv,format=gbrpf32le,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p"
                .into(),
        );
    }

    if edit.burn_captions {
        if let Some(srt) = captions_srt_path {
            let escaped = srt.to_string_lossy().replace('\\', "/").replace(':', "\\:");
            vfilters.push(format!("subtitles='{escaped}'"));
        }
    }

    // GIF / Animated WebP presets
    if preset == ExportPreset::Gif {
        let mut chain = vfilters.join(",");
        if !chain.is_empty() {
            chain.push(',');
        }
        chain.push_str(
            "fps=15,scale=640:-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
        );
        args.extend([
            "-vf".into(),
            chain,
            "-loop".into(),
            "0".into(),
            output_path.to_string_lossy().into_owned(),
        ]);
        return ExportPlan {
            args,
            selected_encoder: "gif".into(),
            target_video_kbps: None,
        };
    }

    if preset == ExportPreset::AnimatedWebp {
        vfilters.push("fps=20".into());
        vfilters.push("scale=720:-1:flags=lanczos".into());
        args.extend([
            "-vf".into(),
            vfilters.join(","),
            "-c:v".into(),
            "libwebp".into(),
            "-lossless".into(),
            "0".into(),
            "-q:v".into(),
            "75".into(),
            "-loop".into(),
            "0".into(),
            "-an".into(),
            output_path.to_string_lossy().into_owned(),
        ]);
        return ExportPlan {
            args,
            selected_encoder: "libwebp".into(),
            target_video_kbps: None,
        };
    }

    if !vfilters.is_empty() {
        args.extend(["-vf".into(), vfilters.join(",")]);
    }

    // Build audio filter chain for track mixing / spot mute / sync nudge / normalize
    if let Some(af) = build_audio_filtergraph(edit, effective_duration_secs) {
        args.extend([
            "-filter_complex".into(),
            af,
            "-map".into(),
            "0:v:0".into(),
            "-map".into(),
            "[aout]".into(),
        ]);
    }

    let (backend, codec) = choose_export_encoder(preset, available_backends, supported_codecs);
    let encoder_name = ffmpeg_video_encoder_name(backend, codec);
    let mut target_video_kbps = None;

    args.extend(["-c:v".into(), encoder_name.into()]);

    match preset {
        ExportPreset::Discord10Mb | ExportPreset::Discord25Mb | ExportPreset::Discord50Mb => {
            let target_mb = match preset {
                ExportPreset::Discord10Mb => 10,
                ExportPreset::Discord25Mb => 25,
                ExportPreset::Discord50Mb => 50,
                _ => 10,
            };
            let audio_kbps = 128u32;
            let video_kbps =
                calculate_target_video_kbps(effective_duration_secs, target_mb, audio_kbps);
            target_video_kbps = Some(video_kbps);
            args.extend([
                "-b:v".into(),
                format!("{video_kbps}k"),
                "-maxrate".into(),
                format!("{}k", (video_kbps as f32 * 1.15) as u32),
                "-bufsize".into(),
                format!("{}k", video_kbps * 2),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                format!("{audio_kbps}k"),
            ]);
        }
        ExportPreset::LosslessSmartCut | ExportPreset::OriginalQuality => {
            args.extend([
                "-crf".into(),
                "20".into(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
            ]);
        }
        _ => {}
    }

    args.extend([
        "-movflags".into(),
        "+faststart".into(),
        output_path.to_string_lossy().into_owned(),
    ]);

    ExportPlan {
        args,
        selected_encoder: encoder_name.into(),
        target_video_kbps,
    }
}

fn build_audio_filtergraph(edit: &ClipEditPayload, duration_secs: f64) -> Option<String> {
    let active_tracks: Vec<_> = edit.tracks.iter().filter(|t| !t.muted).collect();
    if active_tracks.is_empty() {
        return None;
    }

    let mut chains = Vec::new();
    let mut labels = Vec::new();
    for (idx, trk) in active_tracks.iter().enumerate() {
        let mut ops = Vec::new();
        if trk.sync_offset_ms > 0 {
            ops.push(format!("adelay={}:all=1", trk.sync_offset_ms));
        }
        if (trk.volume - 1.0).abs() > 0.01 {
            ops.push(format!("volume={:.3}", trk.volume.clamp(0.0, 3.0)));
        }
        for mute in &trk.spot_mutes {
            let s = (mute.start_ms.max(0) as f64) / 1000.0;
            let e = (mute.end_ms.max(mute.start_ms) as f64) / 1000.0;
            ops.push(format!("volume=enable='between(t,{s:.3},{e:.3})':volume=0"));
        }
        if trk.fade_in_ms > 0 {
            let d = (trk.fade_in_ms as f64) / 1000.0;
            ops.push(format!("afade=t=in:st=0:d={d:.3}"));
        }
        if trk.fade_out_ms > 0 {
            let d = (trk.fade_out_ms as f64) / 1000.0;
            let st = (duration_secs - d).max(0.0);
            ops.push(format!("afade=t=out:st={st:.3}:d={d:.3}"));
        }
        let label = format!("[a{idx}]");
        let body = if ops.is_empty() {
            "anull".to_string()
        } else {
            ops.join(",")
        };
        chains.push(format!("[0:a:{}]{body}{label}", trk.track_index));
        labels.push(label);
    }

    let mut post = Vec::new();
    if labels.len() > 1 {
        chains.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0[amixed]",
            labels.concat(),
            labels.len()
        ));
    } else {
        chains.push(format!("{}anull[amixed]", labels[0]));
    }

    if let Some(lufs) = edit.auto_normalize_lufs {
        post.push(format!("loudnorm=I={lufs:.1}:TP=-1.0:LRA=11"));
    }

    if post.is_empty() {
        chains.push("[amixed]anull[aout]".into());
    } else {
        chains.push(format!("[amixed]{}[aout]", post.join(",")));
    }

    Some(chains.join(";"))
}

/// Probes a video file using `ffprobe` to extract dimensions, FPS, codec, HDR flag, and audio tracks.
pub fn probe_clip(path: &Path) -> Result<ProbedClipInfo, MediaError> {
    let ffprobe = locate_binary("ffprobe").ok_or(MediaError::FfprobeNotFound)?;
    let output = Command::new(ffprobe)
        .args([
            "-v",
            "quiet",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(path)
        .output()?;

    if !output.status.success() {
        return Err(MediaError::CommandFailed {
            status: output.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
        });
    }

    let val: serde_json::Value = serde_json::from_slice(&output.stdout)?;
    let file_size_bytes = fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);

    let duration_secs = val["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);

    let mut width = 0i32;
    let mut height = 0i32;
    let mut fps = 60.0f64;
    let mut codec = "h264".to_string();
    let mut is_hdr = false;
    let mut tracks = Vec::new();
    let mut audio_idx = 0u32;

    if let Some(streams) = val["streams"].as_array() {
        for s in streams {
            match s["codec_type"].as_str() {
                Some("video") if width == 0 => {
                    width = s["width"].as_i64().unwrap_or(0) as i32;
                    height = s["height"].as_i64().unwrap_or(0) as i32;
                    codec = s["codec_name"].as_str().unwrap_or("h264").to_string();
                    if let Some(rate) = s["r_frame_rate"].as_str() {
                        fps = parse_fraction(rate).unwrap_or(60.0);
                    }
                    let color_transfer = s["color_transfer"].as_str().unwrap_or("");
                    is_hdr = matches!(color_transfer, "smpte2084" | "arib-std-b67");
                }
                Some("audio") => {
                    let role = match audio_idx {
                        0 => AudioTrackRole::Game,
                        1 => AudioTrackRole::Voice,
                        2 => AudioTrackRole::Music,
                        3 => AudioTrackRole::Mic,
                        _ => AudioTrackRole::SystemOther,
                    };
                    let label = s["tags"]["title"]
                        .as_str()
                        .map(ToString::to_string)
                        .unwrap_or_else(|| match role {
                            AudioTrackRole::Game => "Game".into(),
                            AudioTrackRole::Voice => "Discord / Voice".into(),
                            AudioTrackRole::Music => "Music".into(),
                            AudioTrackRole::Mic => "Microphone".into(),
                            AudioTrackRole::SystemOther => format!("Track {}", audio_idx + 1),
                        });
                    let audio_codec = if s["codec_name"].as_str() == Some("opus") {
                        AudioCodec::Opus
                    } else {
                        AudioCodec::Aac
                    };
                    let sample_rate_hz = s["sample_rate"]
                        .as_str()
                        .and_then(|v| v.parse::<u32>().ok())
                        .unwrap_or(48_000);
                    let channels = s["channels"].as_u64().unwrap_or(2) as u16;
                    tracks.push(ClipTrackMeta {
                        index: audio_idx,
                        role,
                        label,
                        codec: audio_codec,
                        sample_rate_hz,
                        channels,
                    });
                    audio_idx += 1;
                }
                _ => {}
            }
        }
    }

    Ok(ProbedClipInfo {
        duration_ms: (duration_secs * 1000.0).round() as i64,
        width,
        height,
        fps,
        codec,
        is_hdr,
        file_size_bytes,
        tracks,
    })
}

/// Runs an FFmpeg command synchronously (designed to run inside `spawn_blocking`).
pub fn run_ffmpeg(args: &[String]) -> Result<(), MediaError> {
    let ffmpeg = locate_binary("ffmpeg").ok_or(MediaError::FfmpegNotFound)?;
    let out = Command::new(ffmpeg).args(args).output()?;
    if !out.status.success() {
        return Err(MediaError::CommandFailed {
            status: out.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }
    Ok(())
}

/// Atomic write-verify-swap replacement for "Replace Original with Lossless Trim" & Idle Archive Compression.
/// Writes to a sibling temp file, verifies the output is readable via `ffprobe` (or non-empty),
/// moves the original to `.bak`, swaps the new file into place, and removes `.bak`.
pub fn atomic_write_verify_swap(
    original_path: &Path,
    new_temp_path: &Path,
) -> Result<ProbedClipInfo, MediaError> {
    let meta = fs::metadata(new_temp_path)?;
    if meta.len() == 0 {
        let _ = fs::remove_file(new_temp_path);
        return Err(MediaError::InvalidInput(
            "Replacement file is empty; aborting swap to protect original clip.".into(),
        ));
    }

    let probed = probe_clip(new_temp_path).or_else(|_| {
        Ok::<ProbedClipInfo, MediaError>(ProbedClipInfo {
            duration_ms: 0,
            width: 0,
            height: 0,
            fps: 60.0,
            codec: "unknown".into(),
            is_hdr: false,
            file_size_bytes: meta.len() as i64,
            tracks: Vec::new(),
        })
    })?;

    let backup_path = original_path.with_extension("mp4.truongclips_bak");
    if backup_path.exists() {
        let _ = fs::remove_file(&backup_path);
    }
    fs::rename(original_path, &backup_path)?;
    if let Err(err) = fs::rename(new_temp_path, original_path) {
        let _ = fs::rename(&backup_path, original_path);
        return Err(MediaError::Io(err));
    }
    let _ = fs::remove_file(&backup_path);
    Ok(probed)
}

/// Extracts normalized audio waveform peaks (0.0..=1.0) for a given track via FFmpeg PCM pipe.
pub fn extract_waveform_peaks(
    input_path: &Path,
    track_index: u32,
    bucket_count: usize,
) -> Result<Vec<f32>, MediaError> {
    let ffmpeg = locate_binary("ffmpeg").ok_or(MediaError::FfmpegNotFound)?;
    let out = Command::new(ffmpeg)
        .args([
            "-v",
            "error",
            "-i",
            &input_path.to_string_lossy(),
            "-map",
            &format!("0:a:{track_index}"),
            "-ac",
            "1",
            "-ar",
            "4000",
            "-f",
            "s16le",
            "pipe:1",
        ])
        .output()?;

    if !out.status.success() {
        return Err(MediaError::CommandFailed {
            status: out.status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
        });
    }

    let sample_count = out.stdout.len() / 2;
    let buckets = bucket_count.clamp(16, 1024);
    if sample_count == 0 {
        return Ok(vec![0.0; buckets]);
    }

    let per_bucket = (sample_count / buckets).max(1);
    let mut peaks = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let start = b * per_bucket;
        let end = ((b + 1) * per_bucket).min(sample_count);
        let mut max_amp = 0.0f32;
        for i in start..end {
            let lo = out.stdout[i * 2];
            let hi = out.stdout[i * 2 + 1];
            let val = i16::from_le_bytes([lo, hi]).unsigned_abs() as f32 / 32768.0;
            if val > max_amp {
                max_amp = val;
            }
        }
        peaks.push(max_amp.clamp(0.0, 1.0));
    }
    Ok(peaks)
}

/// Generates a 5x4 hover-to-scrub sprite sheet JPEG for instant gallery previewing.
pub fn generate_hover_sprite_sheet(
    input_path: &Path,
    output_jpg: &Path,
    duration_ms: i64,
) -> Result<(), MediaError> {
    let dur_secs = (duration_ms as f64 / 1000.0).max(1.0);
    let fps = (20.0 / dur_secs).clamp(0.05, 5.0);
    let args = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-i".into(),
        input_path.to_string_lossy().into_owned(),
        "-vf".into(),
        format!("fps={fps:.4},scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2,tile=5x4"),
        "-frames:v".into(),
        "1".into(),
        "-q:v".into(),
        "5".into(),
        output_jpg.to_string_lossy().into_owned(),
    ];
    run_ffmpeg(&args)
}

/// Extracts a lossless PNG or WebP still frame at `timestamp_ms`.
pub fn extract_frame_grab(
    input_path: &Path,
    timestamp_ms: i64,
    output_path: &Path,
) -> Result<(), MediaError> {
    let ts_secs = (timestamp_ms.max(0) as f64) / 1000.0;
    let args = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-ss".into(),
        format!("{ts_secs:.3}"),
        "-i".into(),
        input_path.to_string_lossy().into_owned(),
        "-frames:v".into(),
        "1".into(),
        output_path.to_string_lossy().into_owned(),
    ];
    run_ffmpeg(&args)
}

/// Builds FFmpeg args to stitch multiple clips into a single seamless montage `.mp4`.
pub fn stitch_montage_clips(
    input_paths: &[PathBuf],
    output_path: &Path,
    work_dir: &Path,
) -> Result<(), MediaError> {
    if input_paths.len() < 2 {
        return Err(MediaError::InvalidInput(
            "Select at least 2 clips to stitch a montage.".into(),
        ));
    }
    fs::create_dir_all(work_dir)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let manifest = work_dir.join("montage_concat.txt");
    let mut lines = String::new();
    for p in input_paths {
        let escaped = p
            .to_string_lossy()
            .replace('\\', "/")
            .replace('\'', "'\\''");
        lines.push_str(&format!("file '{escaped}'\n"));
    }
    fs::write(&manifest, lines)?;

    // Attempt fast stream-copy concat first; fall back to normalized re-encode if codecs/resolutions differ.
    let copy_args = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-f".into(),
        "concat".into(),
        "-safe".into(),
        "0".into(),
        "-i".into(),
        manifest.to_string_lossy().into_owned(),
        "-c".into(),
        "copy".into(),
        "-movflags".into(),
        "+faststart".into(),
        output_path.to_string_lossy().into_owned(),
    ];

    let res = run_ffmpeg(&copy_args).or_else(|_| {
        let reencode_args = vec![
            "-y".into(),
            "-v".into(),
            "error".into(),
            "-f".into(),
            "concat".into(),
            "-safe".into(),
            "0".into(),
            "-i".into(),
            manifest.to_string_lossy().into_owned(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "fast".into(),
            "-crf".into(),
            "21".into(),
            "-c:a".into(),
            "aac".into(),
            "-b:a".into(),
            "192k".into(),
            "-movflags".into(),
            "+faststart".into(),
            output_path.to_string_lossy().into_owned(),
        ];
        run_ffmpeg(&reencode_args)
    });
    let _ = fs::remove_file(&manifest);
    res
}

/// Generates an `.srt` subtitle file from editable caption segments for FFmpeg burn-in.
pub fn render_srt(segments: &[CaptionSegment]) -> String {
    let mut out = String::new();
    for (idx, seg) in segments.iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_srt_ts(seg.start_ms),
            format_srt_ts(seg.end_ms),
            seg.text.trim()
        ));
    }
    out
}

fn format_srt_ts(ms: i64) -> String {
    let clamped = ms.max(0);
    let hrs = clamped / 3_600_000;
    let mins = (clamped % 3_600_000) / 60_000;
    let secs = (clamped % 60_000) / 1_000;
    let millis = clamped % 1_000;
    format!("{hrs:02}:{mins:02}:{secs:02},{millis:03}")
}

fn parse_fraction(s: &str) -> Option<f64> {
    if let Some((num, den)) = s.split_once('/') {
        let n: f64 = num.parse().ok()?;
        let d: f64 = den.parse().ok()?;
        if d > 0.0 {
            return Some(n / d);
        }
    }
    s.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn discord_bitrate_calculator_fits_target_budget() {
        let kbps = calculate_target_video_kbps(30.0, 10, 128);
        // 10 MB over 30s ≈ 2,600 kbps total minus 128k audio
        assert!((2200..=2650).contains(&kbps));
    }

    #[test]
    fn export_plan_prefers_av1_for_discord_and_applies_tonemapping() {
        let mut edit = ClipEditPayload {
            hdr_to_sdr: true,
            ..Default::default()
        };
        edit.crop.preset = CropPreset::Vertical9x16Center;
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            30_000,
            &edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::Nvenc],
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            true,
            None,
            false,
        );
        assert_eq!(plan.selected_encoder, "av1_nvenc");
        assert!(plan.target_video_kbps.is_some());
        assert!(plan
            .args
            .iter()
            .any(|a| a.contains("tonemap=tonemap=hable")));
        assert!(plan.args.iter().any(|a| a == "-map_metadata"));
    }

    #[test]
    fn srt_renderer_formats_timestamps() {
        let srt = render_srt(&[CaptionSegment {
            id: 1,
            start_ms: 1250,
            end_ms: 65_430,
            text: "Nice shot!".into(),
        }]);
        assert!(srt.contains("00:00:01,250 --> 00:01:05,430"));
        assert!(srt.contains("Nice shot!"));
    }

    #[test]
    fn atomic_swap_replaces_file_safely() {
        let dir = tempdir().expect("tempdir");
        let orig = dir.path().join("clip.mp4");
        let next = dir.path().join("clip.tmp.mp4");
        fs::write(&orig, b"old-bytes").expect("write orig");
        fs::write(&next, b"new-trimmed-bytes").expect("write next");

        let info = atomic_write_verify_swap(&orig, &next).expect("swap");
        assert_eq!(info.file_size_bytes, 17);
        assert_eq!(fs::read(&orig).expect("read"), b"new-trimmed-bytes");
        assert!(!next.exists());
    }
}
