//! Live cross-platform screen/game capture & hardware encoding supervisor.
//! Runs zero-injection OS capture (DXGI ddagrab / gdigrab on Windows, AVFoundation on macOS)
//! into crash-safe rolling `.mkv` segments with automatic encoder fallback and watchdog recovery.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use tracing::{info, warn};
use truongclips_core::{AppConfig, EncoderBackend, GpuCapabilities, VideoCodec};
use truongclips_media::{ffmpeg_video_encoder_name, locate_binary};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Clone)]
pub struct CaptureProfile {
    pub label: String,
    pub args: Vec<String>,
    pub backend: EncoderBackend,
    pub codec: VideoCodec,
}

#[derive(Debug, Clone)]
pub struct RingStats {
    pub segment_count: usize,
    pub buffered_secs: f32,
    pub total_bytes: u64,
    pub segments: Vec<PathBuf>,
}

pub struct LiveCaptureSupervisor {
    ring_dir: PathBuf,
    segment_secs: u32,
    max_duration_secs: u32,
    child: Option<Child>,
    started_at: Option<Instant>,
    profiles: Vec<CaptureProfile>,
    active_profile_idx: usize,
    paused: bool,
    session_child: Option<(Child, PathBuf, PathBuf, String)>,
}

impl LiveCaptureSupervisor {
    pub fn new(ring_dir: PathBuf, config: &AppConfig, gpu: &GpuCapabilities) -> Self {
        let _ = fs::create_dir_all(&ring_dir);
        let segment_secs = config.buffer.disk_segment_secs.clamp(2, 5);
        let profiles = build_capture_profiles(&ring_dir, segment_secs, config, gpu);
        Self {
            ring_dir,
            segment_secs,
            max_duration_secs: config.buffer.duration_secs.max(15),
            child: None,
            started_at: None,
            profiles,
            active_profile_idx: 0,
            paused: false,
            session_child: None,
        }
    }

    pub fn active_profile(&self) -> Option<&CaptureProfile> {
        self.profiles.get(self.active_profile_idx)
    }

    pub fn reconfigure(&mut self, config: &AppConfig, gpu: &GpuCapabilities) {
        self.stop_ring_capture();
        self.segment_secs = config.buffer.disk_segment_secs.clamp(2, 5);
        self.max_duration_secs = config.buffer.duration_secs.max(15);
        self.profiles = build_capture_profiles(&self.ring_dir, self.segment_secs, config, gpu);
        self.active_profile_idx = 0;
    }

    pub fn set_paused(&mut self, paused: bool) {
        if self.paused == paused {
            return;
        }
        self.paused = paused;
        if paused {
            self.stop_ring_capture();
        } else {
            // Reset to preferred zero-copy hardware profile when resuming from lock screen / privacy pause
            self.active_profile_idx = 0;
        }
    }

    /// Called periodically (~1-2s) by the daemon watchdog:
    /// - Ensures the capture process is alive when not paused
    /// - Automatically falls back across GPU/CPU profiles if a driver/capture mode fails immediately
    /// - Prunes old rolling ring segments to stay within `max_duration_secs`
    pub fn tick(&mut self) {
        self.prune_old_segments();

        if self.paused || capture_disabled_by_env() {
            return;
        }

        if let Some(ref mut child) = self.child {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let ran_for = self
                        .started_at
                        .map(|t| t.elapsed())
                        .unwrap_or(Duration::ZERO);
                    warn!(
                        "Capture worker exited ({status}) after {:.1}s on profile '{}'",
                        ran_for.as_secs_f32(),
                        self.active_profile()
                            .map_or("unknown", |p| p.label.as_str())
                    );
                    self.child = None;
                    self.started_at = None;
                    // Fast exit (< 3s) means this capture/encoder profile is unsupported here -> advance fallback
                    if ran_for < Duration::from_secs(3)
                        && self.active_profile_idx + 1 < self.profiles.len()
                    {
                        self.active_profile_idx += 1;
                        info!(
                            "Falling back to capture profile: {}",
                            self.profiles[self.active_profile_idx].label
                        );
                    }
                }
                Ok(None) => return, // Still running cleanly!
                Err(_) => {
                    self.child = None;
                    self.started_at = None;
                }
            }
        }

        self.spawn_ring_capture();
    }

    fn spawn_ring_capture(&mut self) {
        let Some(ffmpeg) = locate_binary("ffmpeg") else {
            return;
        };
        let Some(profile) = self.profiles.get(self.active_profile_idx) else {
            return;
        };

        let _ = fs::create_dir_all(&self.ring_dir);
        let mut cmd = Command::new(ffmpeg);
        cmd.args(&profile.args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);

        match cmd.spawn() {
            Ok(child) => {
                info!(
                    "Started live ring-buffer capture (PID {}) using '{}'",
                    child.id(),
                    profile.label
                );
                self.child = Some(child);
                self.started_at = Some(Instant::now());
            }
            Err(err) => {
                warn!("Failed to spawn capture worker '{}': {err}", profile.label);
            }
        }
    }

    pub fn stop_ring_capture(&mut self) {
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
        self.started_at = None;
    }

    /// Scans `ring_dir` and returns live segment statistics.
    pub fn ring_stats(&self) -> RingStats {
        let mut segs: Vec<(u64, PathBuf, u64)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.ring_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("mkv") {
                    if let Ok(meta) = entry.metadata() {
                        let mtime = meta
                            .modified()
                            .ok()
                            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                            .map_or(0, |d| d.as_millis() as u64);
                        segs.push((mtime, path, meta.len()));
                    }
                }
            }
        }
        segs.sort_by_key(|(mtime, p, _)| (*mtime, p.clone()));
        let total_bytes: u64 = segs.iter().map(|(_, _, sz)| *sz).sum();
        let segments: Vec<PathBuf> = segs.into_iter().map(|(_, p, _)| p).collect();
        let count = segments.len();
        // Estimate buffered seconds from finalized segments
        let buffered_secs =
            (count as f32 * self.segment_secs as f32).min(self.max_duration_secs as f32);

        RingStats {
            segment_count: count,
            buffered_secs,
            total_bytes,
            segments,
        }
    }

    fn prune_old_segments(&self) {
        let stats = self.ring_stats();
        let max_keep = ((self.max_duration_secs / self.segment_secs).max(2) + 2) as usize;
        if stats.segments.len() > max_keep {
            let to_drop = stats.segments.len() - max_keep;
            for old in stats.segments.iter().take(to_drop) {
                let _ = fs::remove_file(old);
            }
        }
    }

    /// Remuxes the active rolling segments losslessly (`-c copy -movflags +faststart`) into `dest_mp4`.
    pub fn remux_ring_to_mp4(&self, dest_mp4: &Path) -> Result<usize, String> {
        let stats = self.ring_stats();
        if stats.segments.is_empty() {
            return Err("No captured ring-buffer segments available yet.".into());
        }

        // Prefer finalized segments (all except the currently-open last segment) if >= 2 exist,
        // otherwise use the single segment available.
        let usable: &[PathBuf] = if stats.segments.len() >= 2 {
            &stats.segments[..stats.segments.len() - 1]
        } else {
            &stats.segments[..]
        };

        let non_empty: Vec<&PathBuf> = usable
            .iter()
            .filter(|p| fs::metadata(p).is_ok_and(|m| m.len() > 1024))
            .collect();

        if non_empty.is_empty() {
            return Err("Ring-buffer segments are still initializing (< 1 KB). Wait 2–3 seconds and try again.".into());
        }

        if let Some(parent) = dest_mp4.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }

        let manifest_path = self.ring_dir.join("remux_concat.txt");
        let mut content = String::new();
        for seg in &non_empty {
            let escaped = seg
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            content.push_str(&format!("file '{escaped}'\n"));
        }
        fs::write(&manifest_path, content).map_err(|e| e.to_string())?;

        let args = vec![
            "-y".into(),
            "-v".into(),
            "error".into(),
            "-f".into(),
            "concat".into(),
            "-safe".into(),
            "0".into(),
            "-i".into(),
            manifest_path.to_string_lossy().into_owned(),
            "-c".into(),
            "copy".into(),
            "-movflags".into(),
            "+faststart".into(),
            dest_mp4.to_string_lossy().into_owned(),
        ];

        let res = truongclips_media::run_ffmpeg(&args);
        let _ = fs::remove_file(&manifest_path);
        res.map_err(|e| e.to_string())?;
        Ok(non_empty.len())
    }

    pub fn start_session_recording(
        &mut self,
        dest_mp4: PathBuf,
        game_name: String,
        config: &AppConfig,
        gpu: &GpuCapabilities,
    ) -> Result<(), String> {
        if self.session_child.is_some() {
            return Err("A full-session recording is already active.".into());
        }
        let Some(ffmpeg) = locate_binary("ffmpeg") else {
            return Err("FFmpeg binary not found for full-session recording.".into());
        };
        if let Some(parent) = dest_mp4.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }

        let temp_mkv = dest_mp4.with_extension("session.mkv");
        let args = build_single_file_capture_args(&temp_mkv, config, gpu);

        let mut cmd = Command::new(ffmpeg);
        cmd.args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);

        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start session recording: {e}"))?;
        self.session_child = Some((child, temp_mkv, dest_mp4, game_name));
        Ok(())
    }

    /// Stops an active full-session recording, remuxes `.mkv` -> `.mp4` (`+faststart`), and returns `(dest_mp4, game_name)`.
    pub fn stop_session_recording(&mut self) -> Result<Option<(PathBuf, String)>, String> {
        let Some((mut child, temp_mkv, dest_mp4, game_name)) = self.session_child.take() else {
            return Ok(None);
        };
        graceful_stop_ffmpeg(&mut child);

        if temp_mkv.is_file() && fs::metadata(&temp_mkv).is_ok_and(|m| m.len() > 1024) {
            let args = vec![
                "-y".into(),
                "-v".into(),
                "error".into(),
                "-i".into(),
                temp_mkv.to_string_lossy().into_owned(),
                "-c".into(),
                "copy".into(),
                "-movflags".into(),
                "+faststart".into(),
                dest_mp4.to_string_lossy().into_owned(),
            ];
            truongclips_media::run_ffmpeg(&args).map_err(|e| e.to_string())?;
            let _ = fs::remove_file(&temp_mkv);
            return Ok(Some((dest_mp4, game_name)));
        }
        let _ = fs::remove_file(&temp_mkv);
        Ok(None)
    }

    pub fn shutdown(&mut self) {
        self.stop_ring_capture();
        let _ = self.stop_session_recording();
    }
}

impl Drop for LiveCaptureSupervisor {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn graceful_stop_ffmpeg(child: &mut Child) {
    if let Some(ref mut stdin) = child.stdin {
        let _ = stdin.write_all(b"q\n");
        let _ = stdin.flush();
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if let Ok(Some(_)) = child.try_wait() {
            return;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn capture_disabled_by_env() -> bool {
    cfg!(test)
        || std::env::var("TRUONGCLIPS_DISABLE_CAPTURE")
            .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
            .unwrap_or(false)
}

fn pick_preferred_codec(config: &AppConfig, gpu: &GpuCapabilities) -> VideoCodec {
    for &pref in &config.recording.codec_preference {
        if gpu.supported_codecs.contains(&pref) {
            return pref;
        }
    }
    VideoCodec::H264
}

fn build_capture_profiles(
    ring_dir: &Path,
    segment_secs: u32,
    config: &AppConfig,
    gpu: &GpuCapabilities,
) -> Vec<CaptureProfile> {
    let fps = config.recording.fps.clamp(15, 240);
    let gop = fps * 2;
    let cqp = config.recording.cqp.clamp(14, 38);
    let pattern = ring_dir.join("seg_%06d.mkv").to_string_lossy().into_owned();
    let mut profiles = Vec::new();

    // Optional synthetic testsrc2 + sine audio source for headless/locked-screen CI & E2E verification
    if std::env::var("TRUONGCLIPS_SYNTHETIC_CAPTURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        let hw_backend = gpu
            .available_backends
            .iter()
            .copied()
            .find(|b| *b != EncoderBackend::X264);
        let codec = pick_preferred_codec(config, gpu);
        if let Some(backend) = hw_backend {
            let enc = ffmpeg_video_encoder_name(backend, codec);
            profiles.push(CaptureProfile {
                label: format!("Synthetic 1080p60 + {enc}"),
                backend,
                codec,
                args: vec![
                    "-hide_banner".into(),
                    "-loglevel".into(),
                    "warning".into(),
                    "-re".into(),
                    "-f".into(),
                    "lavfi".into(),
                    "-i".into(),
                    format!("testsrc2=size=1920x1080:rate={fps}"),
                    "-f".into(),
                    "lavfi".into(),
                    "-i".into(),
                    "sine=frequency=440:sample_rate=48000".into(),
                    "-fps_mode".into(),
                    "cfr".into(),
                    "-r".into(),
                    fps.to_string(),
                    "-pix_fmt".into(),
                    "yuv420p".into(),
                    "-c:v".into(),
                    enc.into(),
                    "-g".into(),
                    gop.to_string(),
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    "192k".into(),
                    "-f".into(),
                    "segment".into(),
                    "-segment_time".into(),
                    segment_secs.to_string(),
                    "-reset_timestamps".into(),
                    "1".into(),
                    "-segment_format".into(),
                    "matroska".into(),
                    pattern.clone(),
                ],
            });
        }
        profiles.push(CaptureProfile {
            label: "Synthetic 1080p60 + CPU x264".into(),
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
            args: vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "warning".into(),
                "-re".into(),
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                format!("testsrc2=size=1920x1080:rate={fps}"),
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "sine=frequency=440:sample_rate=48000".into(),
                "-fps_mode".into(),
                "cfr".into(),
                "-r".into(),
                fps.to_string(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "ultrafast".into(),
                "-crf".into(),
                cqp.to_string(),
                "-g".into(),
                gop.to_string(),
                "-c:a".into(),
                "aac".into(),
                "-b:a".into(),
                "192k".into(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                segment_secs.to_string(),
                "-reset_timestamps".into(),
                "1".into(),
                "-segment_format".into(),
                "matroska".into(),
                pattern,
            ],
        });
        return profiles;
    }

    #[cfg(target_os = "windows")]
    {
        let hw_backend = gpu
            .available_backends
            .iter()
            .copied()
            .find(|b| *b != EncoderBackend::X264);
        let codec = pick_preferred_codec(config, gpu);
        let target_w = config.recording.width.max(640) & !1;
        let target_h = config.recording.height.max(360) & !1;
        let scale_vf = if config.recording.gpu_downscale {
            format!("scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format=yuv420p")
        } else {
            "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p".to_string()
        };

        if let Some(backend) = hw_backend {
            let enc = ffmpeg_video_encoder_name(backend, codec);
            // Profile 1: True zero-copy DXGI Desktop Duplication (`ddagrab`) -> Hardware Encoder
            profiles.push(CaptureProfile {
                label: format!("Windows DXGI ddagrab (zero-copy) + {enc}"),
                backend,
                codec,
                args: vec![
                    "-hide_banner".into(),
                    "-loglevel".into(),
                    "warning".into(),
                    "-filter_complex".into(),
                    format!("ddagrab=framerate={fps}:draw_mouse=1"),
                    "-fps_mode".into(),
                    "cfr".into(),
                    "-r".into(),
                    fps.to_string(),
                    "-c:v".into(),
                    enc.into(),
                    "-g".into(),
                    gop.to_string(),
                    "-f".into(),
                    "segment".into(),
                    "-segment_time".into(),
                    segment_secs.to_string(),
                    "-reset_timestamps".into(),
                    "1".into(),
                    "-segment_format".into(),
                    "matroska".into(),
                    pattern.clone(),
                ],
            });

            // Profile 2: Primary-monitor GDI capture -> Hardware Encoder
            profiles.push(CaptureProfile {
                label: format!("Windows gdigrab + {enc}"),
                backend,
                codec,
                args: vec![
                    "-hide_banner".into(),
                    "-loglevel".into(),
                    "warning".into(),
                    "-f".into(),
                    "gdigrab".into(),
                    "-framerate".into(),
                    fps.to_string(),
                    "-draw_mouse".into(),
                    "1".into(),
                    "-offset_x".into(),
                    "0".into(),
                    "-offset_y".into(),
                    "0".into(),
                    "-i".into(),
                    "desktop".into(),
                    "-vf".into(),
                    scale_vf.clone(),
                    "-fps_mode".into(),
                    "cfr".into(),
                    "-r".into(),
                    fps.to_string(),
                    "-c:v".into(),
                    enc.into(),
                    "-g".into(),
                    gop.to_string(),
                    "-f".into(),
                    "segment".into(),
                    "-segment_time".into(),
                    segment_secs.to_string(),
                    "-reset_timestamps".into(),
                    "1".into(),
                    "-segment_format".into(),
                    "matroska".into(),
                    pattern.clone(),
                ],
            });
        }

        // Profile 3: Universal CPU x264 ultrafast fallback (GT 1030, RX 6400, VMs, RDP)
        profiles.push(CaptureProfile {
            label: "Windows gdigrab + CPU x264 ultrafast".into(),
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
            args: vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "warning".into(),
                "-f".into(),
                "gdigrab".into(),
                "-framerate".into(),
                fps.to_string(),
                "-draw_mouse".into(),
                "1".into(),
                "-offset_x".into(),
                "0".into(),
                "-offset_y".into(),
                "0".into(),
                "-i".into(),
                "desktop".into(),
                "-vf".into(),
                scale_vf,
                "-fps_mode".into(),
                "cfr".into(),
                "-r".into(),
                fps.to_string(),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "ultrafast".into(),
                "-crf".into(),
                cqp.to_string(),
                "-g".into(),
                gop.to_string(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                segment_secs.to_string(),
                "-reset_timestamps".into(),
                "1".into(),
                "-segment_format".into(),
                "matroska".into(),
                pattern,
            ],
        });
    }

    #[cfg(target_os = "macos")]
    {
        let codec = pick_preferred_codec(config, gpu);
        let vt_enc = ffmpeg_video_encoder_name(EncoderBackend::VideoToolbox, codec);
        profiles.push(CaptureProfile {
            label: format!("macOS AVFoundation + {vt_enc}"),
            backend: EncoderBackend::VideoToolbox,
            codec,
            args: vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "warning".into(),
                "-f".into(),
                "avfoundation".into(),
                "-framerate".into(),
                fps.to_string(),
                "-capture_cursor".into(),
                "1".into(),
                "-i".into(),
                "1:none".into(),
                "-fps_mode".into(),
                "cfr".into(),
                "-r".into(),
                fps.to_string(),
                "-c:v".into(),
                vt_enc.into(),
                "-g".into(),
                gop.to_string(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                segment_secs.to_string(),
                "-reset_timestamps".into(),
                "1".into(),
                "-segment_format".into(),
                "matroska".into(),
                pattern.clone(),
            ],
        });
        profiles.push(CaptureProfile {
            label: "macOS AVFoundation + CPU x264".into(),
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
            args: vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "warning".into(),
                "-f".into(),
                "avfoundation".into(),
                "-framerate".into(),
                fps.to_string(),
                "-capture_cursor".into(),
                "1".into(),
                "-i".into(),
                "1:none".into(),
                "-fps_mode".into(),
                "cfr".into(),
                "-r".into(),
                fps.to_string(),
                "-pix_fmt".into(),
                "yuv420p".into(),
                "-c:v".into(),
                "libx264".into(),
                "-preset".into(),
                "ultrafast".into(),
                "-crf".into(),
                cqp.to_string(),
                "-g".into(),
                gop.to_string(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                segment_secs.to_string(),
                "-reset_timestamps".into(),
                "1".into(),
                "-segment_format".into(),
                "matroska".into(),
                pattern,
            ],
        });
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (
            fps,
            gop,
            cqp,
            pattern,
            config,
            gpu,
            pick_preferred_codec,
            ffmpeg_video_encoder_name,
        );
    }

    profiles
}

fn build_single_file_capture_args(
    dest_mkv: &Path,
    config: &AppConfig,
    gpu: &GpuCapabilities,
) -> Vec<String> {
    let fps = config.recording.fps.clamp(15, 240);
    let gop = fps * 2;
    let cqp = config.recording.cqp.clamp(14, 38);
    let _ = gpu;

    #[cfg(target_os = "windows")]
    {
        vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "warning".into(),
            "-f".into(),
            "gdigrab".into(),
            "-framerate".into(),
            fps.to_string(),
            "-draw_mouse".into(),
            "1".into(),
            "-offset_x".into(),
            "0".into(),
            "-offset_y".into(),
            "0".into(),
            "-i".into(),
            "desktop".into(),
            "-vf".into(),
            "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p".into(),
            "-fps_mode".into(),
            "cfr".into(),
            "-r".into(),
            fps.to_string(),
            "-c:v".into(),
            "libx264".into(),
            "-preset".into(),
            "ultrafast".into(),
            "-crf".into(),
            cqp.to_string(),
            "-g".into(),
            gop.to_string(),
            dest_mkv.to_string_lossy().into_owned(),
        ]
    }
    #[cfg(target_os = "macos")]
    {
        let vt_q = (100u8.saturating_sub(cqp.saturating_mul(2))).clamp(35, 85);
        vec![
            "-y".into(),
            "-hide_banner".into(),
            "-loglevel".into(),
            "warning".into(),
            "-f".into(),
            "avfoundation".into(),
            "-framerate".into(),
            fps.to_string(),
            "-capture_cursor".into(),
            "1".into(),
            "-i".into(),
            "1:none".into(),
            "-fps_mode".into(),
            "cfr".into(),
            "-r".into(),
            fps.to_string(),
            "-c:v".into(),
            "h264_videotoolbox".into(),
            "-q:v".into(),
            vt_q.to_string(),
            "-g".into(),
            gop.to_string(),
            dest_mkv.to_string_lossy().into_owned(),
        ]
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (fps, gop, cqp, dest_mkv);
        Vec::new()
    }
}
