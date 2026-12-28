//! FFmpeg / FFprobe sidecar locator, metadata probing, non-destructive filtergraph builder,
//! AV1-first Discord target-size calculator, atomic Smart Cut write-verify-swap,
//! waveform peak generator, and hover-to-scrub sprite sheet generator.

use serde::{Deserialize, Serialize};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;
mod waveform;
use truongclips_core::{
    AudioCodec, AudioTrackRole, CaptionSegment, CaptionStyle, CaptionWord, ClipEditPayload,
    ClipTrackMeta, CropPreset, EncoderBackend, ExportPreset, TimeRangeMs, VideoCodec,
    MIX_TRACK_NAME,
};
pub use waveform::{cache_editor_input, discard_editor_input, prepare_editor_audio, STEM_BUDGET};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(target_os = "windows")]
fn hidden_command(bin: &Path) -> Command {
    let mut cmd = Command::new(bin);
    cmd.creation_flags(CREATE_NO_WINDOW);
    cmd
}

#[cfg(not(target_os = "windows"))]
fn hidden_command(bin: &Path) -> Command {
    Command::new(bin)
}

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("A video tool (FFmpeg) is missing. Reinstall TruongClips.")]
    FfmpegNotFound,
    #[error("A video tool (FFprobe) is missing. Reinstall TruongClips.")]
    FfprobeNotFound,
    #[error("The video tool failed ({status}): {stderr}")]
    CommandFailed { status: i32, stderr: String },
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("JSON parse error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("Can't do that with this clip: {0}")]
    InvalidInput(String),
    #[error("Canceled.")]
    Cancelled,
    #[error("Took too long (over {0}s) and stopped.")]
    TimedOut(u64),
}

fn read_bounded<R: Read>(mut reader: R, max_bytes: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(max_bytes.min(8192));
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let take = n.min(max_bytes - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    out
}

/// Executes an external binary with bounded stdout/stderr capture, timeout, and cooperative
/// cancellation (killing and reaping the child process if timed out or canceled).
pub fn run_binary_cancellable(
    bin: &Path,
    args: &[OsString],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), MediaError> {
    let mut cmd = hidden_command(bin);
    cmd.args(args);
    run_command_cancellable(cmd, timeout, cancel, max_stdout, max_stderr)
}

/// Same as [`run_binary_cancellable`], but at a lower CPU priority so background work (like
/// listening for the wake phrase or generating captions) never takes time from the game or UI.
pub fn run_binary_cancellable_background(
    bin: &Path,
    args: &[OsString],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), MediaError> {
    let cmd = build_background_command(bin, args);
    run_command_cancellable(cmd, timeout, cancel, max_stdout, max_stderr)
}

/// Same as [`run_binary_cancellable_background`], additionally invoking `on_stderr_line` for each
/// line emitted on stderr in real time (e.g. `whisper-cli -pp` progress callbacks).
pub fn run_binary_cancellable_background_with_stderr_lines<F>(
    bin: &Path,
    args: &[OsString],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    max_stdout: usize,
    max_stderr: usize,
    on_stderr_line: F,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), MediaError>
where
    F: FnMut(&str) + Send + 'static,
{
    let cmd = build_background_command(bin, args);
    run_command_cancellable_with_stderr(
        cmd,
        timeout,
        cancel,
        max_stdout,
        max_stderr,
        Some(on_stderr_line),
        None,
    )
}

pub(crate) fn build_background_command(bin: &Path, args: &[OsString]) -> Command {
    #[cfg(target_os = "windows")]
    {
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        let mut cmd = Command::new(bin);
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
        cmd.args(args);
        cmd
    }
    #[cfg(not(target_os = "windows"))]
    {
        // `nice` replaces itself with the program, so the child's id stays the same for kill.
        let nice = Path::new("/usr/bin/nice");
        if nice.is_file() {
            let mut cmd = Command::new(nice);
            cmd.args(["-n", "10"]).arg(bin).args(args);
            cmd
        } else {
            let mut cmd = Command::new(bin);
            cmd.args(args);
            cmd
        }
    }
}

fn read_bounded_lines<R: Read, F: FnMut(&str)>(
    mut reader: R,
    max_bytes: usize,
    mut on_line: F,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(max_bytes.min(8192));
    let mut line_buf = Vec::with_capacity(256);
    let mut buf = [0u8; 4096];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let take = n.min(max_bytes - out.len());
                    out.extend_from_slice(&buf[..take]);
                }
                for &b in &buf[..n] {
                    if b == b'\n' || b == b'\r' {
                        if !line_buf.is_empty() {
                            let line = String::from_utf8_lossy(&line_buf);
                            on_line(line.as_ref());
                            line_buf.clear();
                        }
                    } else if line_buf.len() < 4096 {
                        line_buf.push(b);
                    }
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    if !line_buf.is_empty() {
        let line = String::from_utf8_lossy(&line_buf);
        on_line(line.as_ref());
    }
    out
}

fn run_command_cancellable(
    cmd: Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    max_stdout: usize,
    max_stderr: usize,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), MediaError> {
    run_command_cancellable_with_stderr::<fn(&str)>(
        cmd, timeout, cancel, max_stdout, max_stderr, None, None,
    )
}

/// Receives the actual encoded output timestamp in milliseconds. This never
/// sends video frames or audio buffers to the UI.
pub type MediaProgress = std::sync::Arc<dyn Fn(u64) + Send + Sync>;

#[derive(Clone)]
struct ProgressWatch {
    // Saving an existing buffer is allowed to wait for CPU and disk time.
    // Only encodes have a separate no-progress deadline.
    stall_limit: Option<Duration>,
    on_time: Option<MediaProgress>,
}

impl ProgressWatch {
    fn replay(on_time: MediaProgress) -> Self {
        Self {
            stall_limit: None,
            on_time: Some(on_time),
        }
    }

    fn export(on_time: Option<MediaProgress>) -> Self {
        Self {
            stall_limit: Some(Duration::from_secs(90)),
            on_time,
        }
    }
}

fn run_command_cancellable_with_stderr<F>(
    mut cmd: Command,
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    max_stdout: usize,
    max_stderr: usize,
    on_stderr_line: Option<F>,
    watch: Option<ProgressWatch>,
) -> Result<(ExitStatus, Vec<u8>, Vec<u8>), MediaError>
where
    F: FnMut(&str) + Send + 'static,
{
    let stall_limit = watch.as_ref().and_then(|w| w.stall_limit);
    let pipe_stderr = max_stderr > 0 || on_stderr_line.is_some();
    cmd.stdin(Stdio::null())
        .stdout(if max_stdout > 0 || watch.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stderr(if pipe_stderr {
            Stdio::piped()
        } else {
            Stdio::null()
        });

    let mut child = cmd.spawn()?;
    let last_progress =
        stall_limit.map(|_| std::sync::Arc::new(std::sync::Mutex::new(Instant::now())));
    let tick = last_progress.clone();
    let stdout_handle = child.stdout.take().map(|s| {
        std::thread::spawn(move || {
            let Some(watch) = watch else {
                return read_bounded(s, max_stdout);
            };
            let mut last = 0i64;
            read_bounded_lines(s, 0, move |line| {
                if let Some(t) = line
                    .strip_prefix("out_time_us=")
                    .and_then(|v| v.parse::<i64>().ok())
                    .filter(|t| *t > last)
                {
                    last = t;
                    if let Some(mut at) = tick.as_ref().and_then(|time| time.lock().ok()) {
                        *at = Instant::now();
                    }
                    if let Some(progress) = watch.on_time.as_ref() {
                        progress(t as u64 / 1000);
                    }
                }
            })
        })
    });
    let stderr_handle = child.stderr.take().map(|s| {
        std::thread::spawn(move || match on_stderr_line {
            Some(cb) => read_bounded_lines(s, max_stderr, cb),
            None => read_bounded(s, max_stderr),
        })
    });

    let start = Instant::now();
    let status = loop {
        if let Some(flag) = cancel {
            if flag.load(Ordering::Relaxed) {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(MediaError::Cancelled);
            }
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                let stalled = stall_limit
                    .zip(last_progress.as_ref())
                    .is_some_and(|(limit, time)| time.lock().is_ok_and(|at| at.elapsed() >= limit));
                if stalled || start.elapsed() >= timeout {
                    let _ = child.kill();
                    let _ = child.wait();
                    if let Some(h) = stdout_handle {
                        let _ = h.join();
                    }
                    if let Some(h) = stderr_handle {
                        let _ = h.join();
                    }
                    let limit = if stalled {
                        stall_limit.unwrap_or(timeout)
                    } else {
                        timeout
                    };
                    return Err(MediaError::TimedOut(limit.as_secs().max(1)));
                }
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                if let Some(h) = stdout_handle {
                    let _ = h.join();
                }
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(MediaError::Io(e));
            }
        }
    };

    let stdout = stdout_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();
    Ok((status, stdout, stderr))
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
    /// An audio-only remux may use the same time origin only when an
    /// audio stream begins with the original file.
    #[serde(skip)]
    pub audio_starts_at_origin: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExportPlan {
    pub args: Vec<String>,
    pub selected_encoder: String,
    pub target_video_kbps: Option<u32>,
}

impl ExportPlan {
    /// A single retry retains the edit graph and audio bitrate. Keep some
    /// headroom for container overhead and the fixed audio portion.
    pub fn reduce_discord_bitrate(&mut self, limit: u64, actual: u64) {
        let Some(previous) = self.target_video_kbps else {
            return;
        };
        if actual <= limit {
            return;
        }
        let next = (f64::from(previous) * limit as f64 / actual as f64 * 0.90) as u32;
        let next = next.max(50);
        for i in 1..self.args.len() {
            if matches!(self.args[i - 1].as_str(), "-b:v" | "-maxrate" | "-bufsize") {
                self.args[i] = format!("{next}k");
            }
        }
        self.target_video_kbps = Some(next);
    }
}

/// Locates a bundled sidecar binary next to the executable or in `resources/bin`, falling back to
/// absolute directories in PATH (skipping empty/relative PATH entries to prevent CWD hijacking).
pub fn locate_binary(name: &str) -> Option<PathBuf> {
    static BIN_CACHE: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, PathBuf>>,
    > = std::sync::OnceLock::new();
    let cache = BIN_CACHE.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()));
    if let Ok(guard) = cache.lock() {
        if let Some(hit) = guard.get(name) {
            if hit.is_file() {
                return Some(hit.clone());
            }
        }
    }
    let found = locate_binary_uncached(name)?;
    if let Ok(mut guard) = cache.lock() {
        guard.insert(name.to_string(), found.clone());
    }
    Some(found)
}

fn locate_binary_uncached(name: &str) -> Option<PathBuf> {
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
                dir.join("../Resources/resources/bin").join(&exe_name),
            ];
            for cand in candidates {
                if cand.is_file() {
                    return Some(cand);
                }
            }
        }
    }

    // Check dev workspace resources folder in debug/test builds only (resolving from CARGO_MANIFEST_DIR
    // as well as CWD so `cargo test` and `tauri dev` always locate staged sidecars).
    #[cfg(debug_assertions)]
    {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dev_candidates = [
            workspace_root
                .join("src-tauri/resources/bin")
                .join(&exe_name),
            PathBuf::from("src-tauri/resources/bin").join(&exe_name),
        ];
        for cand in dev_candidates {
            if cand.is_file() {
                return Some(cand);
            }
        }
    }

    // Fallback to absolute PATH directories only (never resolve empty/relative entries against CWD).
    if let Ok(path_var) = std::env::var("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if dir.as_os_str().is_empty() || !dir.is_absolute() {
                continue;
            }
            let cand = dir.join(&exe_name);
            if cand.is_file() {
                return Some(cand);
            }
        }
    }
    None
}

/// Strictly locates the bundled `truongclips-daemon` executable adjacent to the running app
/// bundle without ever falling back to user `PATH` (preventing PATH hijacking & persistence hijack).
pub fn locate_bundled_daemon() -> Option<PathBuf> {
    let exe_name = if cfg!(target_os = "windows") {
        "truongclips-daemon.exe"
    } else {
        "truongclips-daemon"
    };

    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let candidates = [
                dir.join(exe_name),
                dir.join("bin").join(exe_name),
                dir.join("resources").join("bin").join(exe_name),
                dir.join("../Resources/bin").join(exe_name),
                dir.join("../Resources/resources/bin").join(exe_name),
            ];
            for cand in candidates {
                if let Ok(meta) = fs::symlink_metadata(&cand) {
                    if meta.file_type().is_file() {
                        return Some(cand);
                    }
                }
            }
        }
    }

    #[cfg(debug_assertions)]
    {
        let workspace_root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        let dev_candidates = [
            workspace_root.join("target/debug").join(exe_name),
            workspace_root.join("target/release").join(exe_name),
            workspace_root
                .join("src-tauri/resources/bin")
                .join(exe_name),
            PathBuf::from("target/debug").join(exe_name),
            PathBuf::from("target/release").join(exe_name),
            PathBuf::from("src-tauri/resources/bin").join(exe_name),
        ];
        for cand in dev_candidates {
            if let Ok(meta) = fs::symlink_metadata(&cand) {
                if meta.file_type().is_file() {
                    return Some(cand);
                }
            }
        }
    }

    None
}

/// Computes target video bitrate (kbps) to fit within a Discord file-size budget (10/25/50 MB).
/// Capped at 95,000 kbps so SVT-AV1 (which hard-errors above 100,000 kbps) never rejects short clips.
pub fn calculate_target_video_kbps(duration_secs: f64, target_mb: u32, audio_kbps: u32) -> u32 {
    let safe_dur = duration_secs.max(1.0);
    // Budget in decimal megabytes (the smaller reading of Discord's limit) and keep 8% back for
    // container overhead and hardware rate-control overshoot.
    let budget_bits = f64::from(target_mb) * 1_000_000.0 * 8.0 * 0.92;
    let total_kbps = (budget_bits / safe_dur / 1000.0).floor() as i64;
    let video_kbps = (total_kbps - i64::from(audio_kbps)).clamp(100, 95_000);
    video_kbps as u32
}

/// Audio bitrate for a Discord export: smaller for tight budgets so long clips still fit.
pub fn discord_audio_kbps(duration_secs: f64, target_mb: u32) -> u32 {
    let total_kbps = f64::from(target_mb) * 8_000.0 * 0.92 / duration_secs.max(1.0);
    if total_kbps < 1_000.0 {
        64
    } else if target_mb <= 10 {
        96
    } else {
        128
    }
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

/// Returns backend-appropriate constant-quality FFmpeg flags (never passing `-crf` to HW encoders).
pub fn encoder_quality_args(
    backend: EncoderBackend,
    codec: VideoCodec,
    cqp: u8,
    realtime: bool,
) -> Vec<String> {
    let q = cqp.clamp(14, 38);
    match backend {
        EncoderBackend::Nvenc => vec![
            "-rc".into(),
            "vbr".into(),
            "-cq".into(),
            q.to_string(),
            "-b:v".into(),
            "0".into(),
        ],
        EncoderBackend::Amf => {
            if codec == VideoCodec::Av1 {
                // `av1_amf` uses 0..255 for `-qp_i`/`-qp_p` but 0..51 for `-qvbr_quality_level`.
                vec![
                    "-rc".into(),
                    "qvbr".into(),
                    "-qvbr_quality_level".into(),
                    q.to_string(),
                ]
            } else {
                vec![
                    "-rc".into(),
                    "cqp".into(),
                    "-qp_i".into(),
                    q.to_string(),
                    "-qp_p".into(),
                    q.to_string(),
                ]
            }
        }
        EncoderBackend::Qsv => vec!["-global_quality".into(), q.to_string()],
        EncoderBackend::VideoToolbox => {
            if codec == VideoCodec::Av1 {
                vec![
                    "-crf".into(),
                    q.to_string(),
                    "-preset".into(),
                    if realtime { "10" } else { "8" }.into(),
                ]
            } else {
                // VideoToolbox `-q:v` runs 1..=100 (higher = better). The old `100 - 2q` mapping
                // gave 56 at the default and looked soft; this gives 70 at the default (20).
                let vt_q = (100u8.saturating_sub(q.saturating_mul(3) / 2)).clamp(40, 90);
                vec!["-q:v".into(), vt_q.to_string()]
            }
        }
        EncoderBackend::SvtAv1 => vec![
            "-crf".into(),
            q.to_string(),
            "-preset".into(),
            if realtime { "10" } else { "8" }.into(),
        ],
        EncoderBackend::X264 => vec![
            "-preset".into(),
            if realtime { "ultrafast" } else { "fast" }.into(),
            "-crf".into(),
            q.to_string(),
        ],
    }
}

fn backend_supports_codec(backend: EncoderBackend, codec: VideoCodec) -> bool {
    match backend {
        EncoderBackend::X264 => codec == VideoCodec::H264,
        EncoderBackend::SvtAv1 => codec == VideoCodec::Av1,
        EncoderBackend::VideoToolbox
        | EncoderBackend::Nvenc
        | EncoderBackend::Amf
        | EncoderBackend::Qsv => true,
    }
}

/// Selects the best encoder for a preset (H.264 for Discord; HEVC -> H.264 -> AV1 otherwise, x264 fallback).
pub fn choose_export_encoder(
    preset: ExportPreset,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
) -> (EncoderBackend, VideoCodec) {
    let codec_order: &[VideoCodec] = match preset {
        ExportPreset::Discord10Mb
        | ExportPreset::Discord25Mb
        | ExportPreset::Discord50Mb
        | ExportPreset::LosslessSmartCut => {
            // H.264 plays everywhere — on every Discord client AND in TruongClips's own Windows
            // WebView2 player (where HEVC renders as a black screen without paid OS codecs).
            &[VideoCodec::H264]
        }
        _ => &[VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
    };

    for &codec in codec_order {
        if supported_codecs.contains(&codec) {
            if let Some(&backend) = available_backends
                .iter()
                .find(|&&b| backend_supports_codec(b, codec))
            {
                return (backend, codec);
            }
        }
    }
    (EncoderBackend::X264, VideoCodec::H264)
}

/// Strips control characters and FFmpeg/ASS filter metacharacters from a font family name so it
/// can be interpolated safely into `subtitles=...:force_style='FontName=...'`.
pub fn sanitize_font_family_for_ass(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| {
            !c.is_control()
                && !matches!(
                    c,
                    '\'' | '"' | ':' | ',' | ';' | '\\' | '[' | ']' | '=' | '{' | '}'
                )
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.len() > 80 {
        trimmed.chars().take(80).collect()
    } else {
        trimmed.to_string()
    }
}

/// Validates TrueType (`.ttf`) or OpenType (`.otf`) SFNT magic bytes and extracts the font's
/// family name (`nameID == 1`, falling back to `nameID == 16`) from the `name` table.
pub fn parse_sfnt_font_family(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 12 {
        return None;
    }
    let sfnt = &bytes[0..4];
    let valid_magic = sfnt == [0x00, 0x01, 0x00, 0x00] || sfnt == b"OTTO" || sfnt == b"true";
    if !valid_magic {
        return None;
    }
    let num_tables = u16::from_be_bytes([bytes[4], bytes[5]]) as usize;
    let mut name_table: Option<(usize, usize)> = None;
    for i in 0..num_tables {
        let rec_off = 12usize.checked_add(i.checked_mul(16)?)?;
        if rec_off.checked_add(16)? > bytes.len() {
            break;
        }
        if &bytes[rec_off..rec_off + 4] == b"name" {
            let offset = u32::from_be_bytes([
                bytes[rec_off + 8],
                bytes[rec_off + 9],
                bytes[rec_off + 10],
                bytes[rec_off + 11],
            ]) as usize;
            let length = u32::from_be_bytes([
                bytes[rec_off + 12],
                bytes[rec_off + 13],
                bytes[rec_off + 14],
                bytes[rec_off + 15],
            ]) as usize;
            if offset.checked_add(length)? <= bytes.len() && length >= 6 {
                name_table = Some((offset, length));
            }
            break;
        }
    }
    let (tbl_off, tbl_len) = name_table?;
    let tbl = &bytes[tbl_off..tbl_off + tbl_len];
    let count = u16::from_be_bytes([tbl[2], tbl[3]]) as usize;
    let string_offset = u16::from_be_bytes([tbl[4], tbl[5]]) as usize;
    if string_offset > tbl.len() {
        return None;
    }

    let mut best: Option<(u8, String)> = None;
    for i in 0..count {
        let off = 6usize.checked_add(i.checked_mul(12)?)?;
        if off.checked_add(12)? > tbl.len() {
            break;
        }
        let platform_id = u16::from_be_bytes([tbl[off], tbl[off + 1]]);
        let encoding_id = u16::from_be_bytes([tbl[off + 2], tbl[off + 3]]);
        let name_id = u16::from_be_bytes([tbl[off + 6], tbl[off + 7]]);
        if name_id != 1 && name_id != 16 {
            continue;
        }
        let str_len = u16::from_be_bytes([tbl[off + 8], tbl[off + 9]]) as usize;
        let str_rel = u16::from_be_bytes([tbl[off + 10], tbl[off + 11]]) as usize;
        let s_start = string_offset.checked_add(str_rel)?;
        let s_end = s_start.checked_add(str_len)?;
        if s_end > tbl.len() || str_len == 0 {
            continue;
        }
        let slice = &tbl[s_start..s_end];
        let decoded = match (platform_id, encoding_id) {
            (3, _) | (0, _) => {
                if !slice.len().is_multiple_of(2) {
                    continue;
                }
                let units: Vec<u16> = slice
                    .chunks_exact(2)
                    .map(|c| u16::from_be_bytes([c[0], c[1]]))
                    .collect();
                String::from_utf16_lossy(&units)
            }
            (1, 0) => slice.iter().map(|&b| char::from(b)).collect(),
            _ => continue,
        };
        let clean = sanitize_font_family_for_ass(&decoded);
        if clean.is_empty() {
            continue;
        }
        // Prefer `nameID == 1` (Font Family) + Windows/Unicode UTF-16 over Mac Roman or Typographic.
        let score: u8 = (if name_id == 1 { 4 } else { 2 }) + if platform_id == 3 { 2 } else { 1 };
        if best.as_ref().is_none_or(|(s, _)| score > *s) {
            best = Some((score, clean));
        }
    }
    best.map(|(_, s)| s)
}

/// Validates a `custom:<filename>` caption font ID against `fonts_dir` and returns its safe
/// internal font family name and full file path. Rejects Windows drive-relative paths (`C:foo.ttf`),
/// Alternate Data Streams (`foo.ttf:bar`), reserved device names, and symlink escapes.
pub fn resolve_custom_caption_font(fonts_dir: &Path, font_id: &str) -> Option<(String, PathBuf)> {
    let fname = font_id.strip_prefix("custom:")?;
    if fname.is_empty()
        || fname.len() > 160
        || fname.contains('/')
        || fname.contains('\\')
        || fname.contains(':')
        || fname.contains("..")
        || fname.chars().any(|c| c.is_control())
    {
        return None;
    }
    let fname_path = Path::new(fname);
    let mut comps = fname_path.components();
    if !matches!(comps.next(), Some(std::path::Component::Normal(c)) if c == fname)
        || comps.next().is_some()
    {
        return None;
    }
    if truongclips_core::config::has_unsafe_windows_component(fname_path) {
        return None;
    }
    // Reject symlinked fonts_dir or ancestors before touching any file inside it.
    let mut anc = PathBuf::new();
    for comp in fonts_dir.components() {
        anc.push(comp.as_os_str());
        if let Ok(m) = fs::symlink_metadata(&anc) {
            if m.file_type().is_symlink() {
                return None;
            }
        }
    }
    let canon_fonts_dir = fs::canonicalize(fonts_dir).ok()?;
    let path = fonts_dir.join(fname);
    let ext_ok = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("ttf") || e.eq_ignore_ascii_case("otf"));
    if !ext_ok {
        return None;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > 25 * 1024 * 1024 {
        return None;
    }
    let canon_file = fs::canonicalize(&path).ok()?;
    if !canon_file.starts_with(&canon_fonts_dir) {
        return None;
    }
    let bytes = fs::read(&canon_file).ok()?;
    let family = parse_sfnt_font_family(&bytes).or_else(|| {
        canon_file
            .file_stem()
            .and_then(|s| s.to_str())
            .map(sanitize_font_family_for_ass)
            .filter(|s| !s.is_empty())
    })?;
    Some((family, canon_file))
}

/// Returns `(font_family, bold, base_font_size)` for a built-in caption font preset ID.
pub fn caption_preset_font_info(font_id: Option<&str>) -> (&'static str, bool, u32) {
    match font_id.unwrap_or("sans") {
        "impact" => ("Impact", false, 22),
        "rounded" => ("Trebuchet MS", true, 20),
        "serif" => ("Georgia", true, 20),
        "mono" => ("Courier New", true, 19),
        "playful" => ("Comic Sans MS", true, 20),
        _ => ("Arial", true, 20),
    }
}

/// Maps a user-selected caption font preset ID to a safe, allowlisted FFmpeg/libass `force_style`
/// string using cross-platform fonts present on both Windows and macOS.
fn caption_force_style(font_id: Option<&str>) -> &'static str {
    match font_id.unwrap_or("sans") {
        "impact" => "FontName=Impact,FontSize=22,Bold=0,Outline=2.2,Shadow=1,MarginV=22",
        "rounded" => "FontName=Trebuchet MS,FontSize=20,Bold=1,Outline=1.8,Shadow=0.8,MarginV=22",
        "serif" => "FontName=Georgia,FontSize=20,Bold=1,Outline=1.6,Shadow=0.8,MarginV=22",
        "mono" => "FontName=Courier New,FontSize=19,Bold=1,Outline=1.6,Shadow=0.8,MarginV=22",
        "playful" => "FontName=Comic Sans MS,FontSize=20,Bold=1,Outline=1.8,Shadow=0.8,MarginV=22",
        _ => "FontName=Arial,FontSize=20,Bold=1,Outline=1.8,Shadow=0.8,MarginV=22",
    }
}

/// Escapes a filesystem path for FFmpeg's `subtitles=filename='...'` single-quoted option.
/// Strips control characters and applies FFmpeg's two-level quoting (`'` -> `'\\\''`, `:` -> `\:`).
pub fn escape_ffmpeg_filter_path(path: &Path) -> String {
    let raw = path.to_string_lossy();
    #[cfg(target_os = "windows")]
    let normalized = raw.replace('\\', "/");
    #[cfg(not(target_os = "windows"))]
    let normalized = raw.into_owned();
    let mut out = String::with_capacity(normalized.len() + 8);
    for ch in normalized.chars() {
        if ch == '\r' || ch == '\n' || ch == '\0' {
            continue;
        }
        match ch {
            '\\' => out.push_str(r"\\"),
            ':' => out.push_str(r"\:"),
            '\'' => out.push_str(r"'\\\''"),
            c => out.push(c),
        }
    }
    out
}

/// Subtracts sorted, merged `middle_cuts` from `[trim_start_ms, trim_end_ms]` and returns the kept
/// intervals relative to `trim_start_ms` (in milliseconds).
pub fn compute_kept_intervals_rel(
    trim_start_ms: i64,
    trim_end_ms: i64,
    middle_cuts: &[TimeRangeMs],
) -> Vec<(i64, i64)> {
    let start = trim_start_ms.max(0);
    let end = trim_end_ms.max(start.saturating_add(200));
    let mut cuts: Vec<(i64, i64)> = middle_cuts
        .iter()
        .filter_map(|c| {
            let cs = c.start_ms.clamp(start, end);
            let ce = c.end_ms.clamp(start, end);
            if ce > cs {
                Some((cs, ce))
            } else {
                None
            }
        })
        .collect();
    cuts.sort_unstable_by_key(|&(s, _)| s);

    // Merge overlapping cuts
    let mut merged: Vec<(i64, i64)> = Vec::new();
    for (cs, ce) in cuts {
        if let Some(last) = merged.last_mut() {
            if cs <= last.1 {
                last.1 = last.1.max(ce);
                continue;
            }
        }
        merged.push((cs, ce));
    }

    let mut kept = Vec::new();
    let mut cursor = start;
    for (cs, ce) in merged {
        if cs > cursor {
            kept.push((cursor - start, cs - start));
        }
        cursor = cursor.max(ce);
    }
    if end > cursor {
        kept.push((cursor - start, end - start));
    }

    if kept.is_empty() {
        vec![(0, end - start)]
    } else {
        kept
    }
}

enum AudioGraphResult {
    Passthrough,
    MuteAll,
    Filter(String),
}

fn sanitize_finite(v: f32, fallback: f32) -> f32 {
    if v.is_finite() {
        v
    } else {
        fallback
    }
}

/// FFmpeg tags HEVC in MP4 as `hev1` by default, which Safari, QuickTime and the app's own
/// player on macOS refuse to play. `hvc1` plays everywhere.
const HEVC_MP4_TAG_ARGS: [&str; 2] = ["-tag:v", "hvc1"];

/// Extra output flags so an HEVC video stream copied into MP4 plays on macOS too. Probes
/// `input` and returns nothing for any other codec (forcing `hvc1` on H.264 would fail).
pub fn hevc_mp4_tag_args(input: &Path, cancel: Option<&AtomicBool>) -> Vec<String> {
    match probe_clip_cancellable(input, cancel) {
        Ok(info) if info.codec.eq_ignore_ascii_case("hevc") => {
            HEVC_MP4_TAG_ARGS.iter().map(|s| (*s).to_string()).collect()
        }
        _ => Vec::new(),
    }
}

fn supports_mp4_faststart(path: &Path) -> bool {
    matches!(
        path.extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_ascii_lowercase())
            .as_deref(),
        Some("mp4" | "mov" | "m4v" | "m4a") | None
    )
}

/// Only resolved from a validated companion in the library. The editor
/// payload itself can never supply another input path.
#[derive(Debug, Clone)]
pub struct CameraSource {
    pub path: PathBuf,
    pub offset_ms: i64,
    pub duration_ms: i64,
}

struct Layer {
    placement: truongclips_core::facecam::FacecamEdit,
    first_pts: f64,
    delay: f64,
    until: f64,
}

impl Layer {
    fn input(
        args: &mut Vec<String>,
        camera: Option<&CameraSource>,
        edit: &ClipEditPayload,
        preset: ExportPreset,
        seek_ms: i64,
        span_ms: i64,
    ) -> Option<Self> {
        if matches!(
            preset,
            ExportPreset::AudioMp3 | ExportPreset::AudioWav | ExportPreset::LosslessKeyframeCopy
        ) {
            return None;
        }
        let placement = edit.facecam.filter(|p| p.visible)?;
        let camera = camera?;
        let delta = camera
            .offset_ms
            .saturating_add(i64::from(placement.sync_ms.clamp(-2000, 2000)))
            .saturating_sub(seek_ms);
        let until = delta.saturating_add(camera.duration_ms);
        if until <= 0 || delta >= span_ms || camera.duration_ms <= 0 {
            return None;
        }
        // The silent companion is CFR 30. Retain the frame covering the
        // requested instant. Seeking to a fractional frame and rebasing to
        // zero would advance the camera by up to 33 ms.
        let frame = delta.min(0).unsigned_abs().saturating_mul(30) / 1000;
        let seek_secs = frame as f64 / 30.;
        if frame > 0 {
            // Round the seek down so even a 1 us overshoot cannot skip it.
            let seek_us = (seek_secs * 1_000_000.).floor() as u64;
            args.extend(["-ss".into(), format!("{seek_us}us")]);
        }
        args.extend([
            "-threads".into(),
            "1".into(),
            "-i".into(),
            camera.path.to_string_lossy().into_owned(),
        ]);
        Some(Self {
            placement,
            first_pts: delta as f64 / 1000. + seek_secs,
            delay: delta.max(0) as f64 / 1000.,
            until: until as f64 / 1000.,
        })
    }

    // Place the SDR camera on the cropped, tone-mapped picture before the
    // timeline split. The same cuts then apply to both sources. Captions and
    // the Discord size cap still apply to the final composite.
    fn graph(&self, filters: &mut Vec<String>, segments: usize) -> Vec<String> {
        let p = self.placement;
        let x = sanitize_finite(p.x, 0.97).clamp(0., 1.);
        let y = sanitize_finite(p.y, 0.96).clamp(0., 1.);
        let width = sanitize_finite(p.width, 0.24).clamp(0.1, 0.6);
        let mirror = if p.mirror { "hflip," } else { "" };
        let mut fc = Vec::new();
        let board = if filters.is_empty() {
            "[0:v:0]"
        } else {
            fc.push(format!("[0:v:0]{}[canvas]", filters.join(",")));
            filters.clear();
            "[canvas]"
        };
        // A seek to e.g. 733 ms is quantized to the nearest MP4 track
        // tick. Compensate for sub-millisecond rounding at both boundaries
        // so the first sample is included and the exact end is excluded.
        const TICK_TOLERANCE: f64 = 0.0001;
        let delay = (self.delay - TICK_TOLERANCE).max(0.);
        let until = self.until - TICK_TOLERANCE;
        let size = format!("min(iw*{width:.7},ih*1.6)");
        // Framesync passes through the main picture at the final camera
        // timestamp. Supply one look-ahead frame so the last sample stays
        // visible for its full duration. The overlay is still hard-limited
        // to the authorized interval, including an early camera stop.
        fc.push(format!(
            "[1:v:0]{mirror}tpad=stop_mode=clone:stop=1,settb=AVTB,setpts=PTS-STARTPTS+({:.6})/TB[camera]",
            self.first_pts - TICK_TOLERANCE
        ));
        fc.push(format!("[camera]{board}scale2ref=w='max(2,round({size}/2)*2)':h='max(2,round({size}*9/32)*2)'[scaled][base]"));
        fc.push("[scaled]setsar=1[layer]".into());
        let split = if segments > 1 {
            format!(",split={segments}")
        } else {
            String::new()
        };
        let outputs = (0..segments)
            .map(|i| format!("[framed{i}]"))
            .collect::<String>();
        fc.push(format!("[base][layer]overlay=x='(W-w)*{x:.7}':y='(H-h)*{y:.7}':eof_action=pass:repeatlast=0:enable='gte(t,{delay:.6})*lt(t,{until:.6})'{split}{outputs}"));
        fc
    }
}

/// Builds a complete FFmpeg argument vector for non-destructive edits, presets, tonemapping,
/// multi-track audio mixing, middle cuts, captions burn-in, and metadata stripping.
#[allow(clippy::too_many_arguments)]
pub fn build_export_plan(
    input_path: &Path,
    output_path: &Path,
    clip_duration_ms: i64,
    input_audio_tracks: usize,
    edit: &ClipEditPayload,
    preset: ExportPreset,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
    strip_metadata: bool,
    captions_srt_path: Option<&Path>,
    preview_3s_only: bool,
) -> ExportPlan {
    build_export_plan_with_fonts(
        input_path,
        output_path,
        clip_duration_ms,
        input_audio_tracks,
        edit,
        preset,
        available_backends,
        supported_codecs,
        strip_metadata,
        captions_srt_path,
        None,
        preview_3s_only,
    )
}

/// Same as [`build_export_plan`], with an optional `fonts_dir` containing user-imported `.ttf`/`.otf`
/// caption fonts so FFmpeg's `subtitles` filter can burn in custom fonts via `fontsdir`.
#[allow(clippy::too_many_arguments)]
pub fn build_export_plan_with_fonts(
    input_path: &Path,
    output_path: &Path,
    clip_duration_ms: i64,
    input_audio_tracks: usize,
    edit: &ClipEditPayload,
    preset: ExportPreset,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
    strip_metadata: bool,
    captions_srt_path: Option<&Path>,
    fonts_dir: Option<&Path>,
    preview_3s_only: bool,
) -> ExportPlan {
    build_export_plan_with_facecam(
        input_path,
        output_path,
        clip_duration_ms,
        input_audio_tracks,
        edit,
        preset,
        available_backends,
        supported_codecs,
        strip_metadata,
        captions_srt_path,
        fonts_dir,
        preview_3s_only,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn build_export_plan_with_facecam(
    input_path: &Path,
    output_path: &Path,
    clip_duration_ms: i64,
    input_audio_tracks: usize,
    edit: &ClipEditPayload,
    preset: ExportPreset,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
    strip_metadata: bool,
    captions_srt_path: Option<&Path>,
    fonts_dir: Option<&Path>,
    preview_3s_only: bool,
    camera: Option<&CameraSource>,
) -> ExportPlan {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-v".into(),
        "error".into(),
    ];

    const UNBOUNDED_END_MS: i64 = i64::MAX / 4;

    let trim_start_ms = edit.trim_start_ms.max(0);
    let min_end_ms = trim_start_ms.saturating_add(200);
    let unbounded_end = clip_duration_ms <= 0 && edit.trim_end_ms.is_none();
    let raw_end_ms = match edit.trim_end_ms {
        Some(end) if clip_duration_ms > 0 => {
            end.min(clip_duration_ms.max(min_end_ms)).max(min_end_ms)
        }
        Some(end) => end.max(min_end_ms),
        None if unbounded_end => UNBOUNDED_END_MS.max(min_end_ms),
        None => clip_duration_ms.max(min_end_ms),
    };

    let bounded_cuts = &edit.middle_cuts[..edit.middle_cuts.len().min(64)];
    let kept_rel = compute_kept_intervals_rel(trim_start_ms, raw_end_ms, bounded_cuts);
    let has_middle_cuts = kept_rel.len() >= 2;
    let open_tail_rel_ms = raw_end_ms.saturating_sub(trim_start_ms);
    let is_open_tail = |e_ms: i64| unbounded_end && e_ms >= open_tail_rel_ms;
    let total_kept_ms: i64 = kept_rel
        .iter()
        .map(|(s, e)| e.saturating_sub(*s).max(0))
        .fold(0i64, |acc, d| acc.saturating_add(d));
    // Avoid using the synthetic `UNBOUNDED_END_MS` sentinel for bitrate budgeting or audio fade-out.
    let full_kept_duration_secs = if unbounded_end {
        30.0
    } else {
        (total_kept_ms.max(200) as f64) / 1000.0
    };
    let effective_duration_secs = if preview_3s_only {
        full_kept_duration_secs.min(3.0)
    } else {
        full_kept_duration_secs
    };
    let known_duration_secs = if unbounded_end {
        None
    } else {
        Some(effective_duration_secs)
    };

    // If a single kept interval resulted after leading/trailing cuts, adjust seek directly
    let (seek_ms, span_secs) = if !has_middle_cuts {
        let (rel_s, rel_e) = kept_rel[0];
        let s_ms = trim_start_ms.saturating_add(rel_s);
        let dur = (rel_e.saturating_sub(rel_s).max(200) as f64) / 1000.0;
        let dur = if preview_3s_only { dur.min(3.0) } else { dur };
        (s_ms, dur)
    } else {
        let raw_span = (raw_end_ms.saturating_sub(trim_start_ms).max(200) as f64) / 1000.0;
        let dur = if preview_3s_only {
            raw_span.min(3.0)
        } else {
            raw_span
        };
        (trim_start_ms, dur)
    };

    let trim_start_secs = (seek_ms as f64) / 1000.0;
    if trim_start_secs > 0.0 {
        args.extend(["-ss".into(), format!("{trim_start_secs:.3}")]);
    }
    args.extend(["-i".into(), input_path.to_string_lossy().into_owned()]);
    let layer = Layer::input(
        &mut args,
        camera,
        edit,
        preset,
        seek_ms,
        raw_end_ms.saturating_sub(seek_ms),
    );
    let omit_duration_cap = !has_middle_cuts && is_open_tail(kept_rel[0].1) && !preview_3s_only;
    if !has_middle_cuts && !omit_duration_cap {
        args.extend(["-t".into(), format!("{span_secs:.3}")]);
    }

    if strip_metadata {
        args.extend(["-map_metadata".into(), "-1".into()]);
    }

    let capped_audio_tracks = input_audio_tracks.min(16);
    let ducking_active = edit.ducking.enabled
        && edit.ducking.trigger_track_index != edit.ducking.target_track_index
        && (edit.ducking.trigger_track_index as usize) < capped_audio_tracks
        && (edit.ducking.target_track_index as usize) < capped_audio_tracks;
    let force_mix_multitrack = input_audio_tracks > 1
        && (has_middle_cuts
            || edit.auto_normalize_lufs.is_some()
            || ducking_active
            || matches!(
                preset,
                ExportPreset::Discord10Mb
                    | ExportPreset::Discord25Mb
                    | ExportPreset::Discord50Mb
                    | ExportPreset::OriginalQuality
                    | ExportPreset::AudioMp3
                    | ExportPreset::AudioWav
            ));

    // When middle cuts are active, defer fades & loudnorm until AFTER atrim+concat so fade-out
    // targets the post-cut tail and loudnorm measures only kept audio.
    let audio_graph = build_audio_filtergraph(
        edit,
        seek_ms,
        known_duration_secs,
        input_audio_tracks,
        !has_middle_cuts,
        force_mix_multitrack,
    );
    let post_concat_audio_chain = if has_middle_cuts {
        build_post_concat_audio_mastering(edit, known_duration_secs, input_audio_tracks)
    } else {
        None
    };

    // Audio-only soundboard exports (respect track mixing, mutes, spot mutes, sync, fades, loudnorm, and middle cuts)
    match preset {
        ExportPreset::AudioMp3 | ExportPreset::AudioWav => {
            args.push("-vn".into());
            if has_middle_cuts {
                if matches!(audio_graph, AudioGraphResult::MuteAll) {
                    if preview_3s_only {
                        args.extend(["-t".into(), format!("{effective_duration_secs:.3}")]);
                    } else if let Some(dur) = known_duration_secs {
                        args.extend(["-t".into(), format!("{dur:.3}")]);
                    }
                    args.extend(["-af".into(), "volume=0".into()]);
                } else {
                    let mut fc_parts: Vec<String> = Vec::new();
                    let seg_audio_labels: Vec<String> = match audio_graph {
                        AudioGraphResult::Filter(af) => {
                            fc_parts.push(af);
                            let split_outs: Vec<String> =
                                (0..kept_rel.len()).map(|i| format!("[aout_{i}]")).collect();
                            fc_parts.push(format!(
                                "[aout]asplit={}{}",
                                kept_rel.len(),
                                split_outs.concat()
                            ));
                            split_outs
                        }
                        AudioGraphResult::Passthrough => {
                            vec!["[0:a:0]".to_string(); kept_rel.len()]
                        }
                        AudioGraphResult::MuteAll => unreachable!(),
                    };
                    let mut concat_inputs = String::new();
                    for (i, (s_ms, e_ms)) in kept_rel.iter().enumerate() {
                        let s = (*s_ms as f64) / 1000.0;
                        if is_open_tail(*e_ms) {
                            fc_parts.push(format!(
                                "{}atrim=start={s:.3},asetpts=PTS-STARTPTS[aseg{i}]",
                                seg_audio_labels[i]
                            ));
                        } else {
                            let e = (*e_ms as f64) / 1000.0;
                            fc_parts.push(format!(
                                "{}atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS[aseg{i}]",
                                seg_audio_labels[i]
                            ));
                        }
                        concat_inputs.push_str(&format!("[aseg{i}]"));
                    }
                    fc_parts.push(format!(
                        "{concat_inputs}concat=n={}:v=0:a=1[acat]",
                        kept_rel.len()
                    ));
                    let a_map = if let Some(ref post_af) = post_concat_audio_chain {
                        fc_parts.push(format!("[acat]{post_af}[afinal]"));
                        "[afinal]"
                    } else {
                        "[acat]"
                    };
                    args.extend([
                        "-filter_complex".into(),
                        fc_parts.join(";"),
                        "-map".into(),
                        a_map.into(),
                    ]);
                    if preview_3s_only {
                        args.extend(["-t".into(), format!("{effective_duration_secs:.3}")]);
                    }
                }
            } else {
                match audio_graph {
                    AudioGraphResult::Filter(af) => {
                        args.extend(["-filter_complex".into(), af, "-map".into(), "[aout]".into()]);
                    }
                    AudioGraphResult::MuteAll => {
                        args.extend(["-af".into(), "volume=0".into()]);
                    }
                    AudioGraphResult::Passthrough => {}
                }
            }

            if preset == ExportPreset::AudioMp3 {
                args.extend([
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
            } else {
                args.extend([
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
        }
        ExportPreset::LosslessKeyframeCopy => {
            if has_middle_cuts && (!unbounded_end || preview_3s_only) {
                // Stream-copy cannot run middle-cut filters; still bound to [trim_start, trim_end].
                args.extend(["-t".into(), format!("{span_secs:.3}")]);
            }
            // Preserve all video and multi-track audio streams during lossless stream-copy trim.
            args.extend([
                "-map".into(),
                "0:v?".into(),
                "-map".into(),
                "0:a?".into(),
                "-c".into(),
                "copy".into(),
            ]);
            if supports_mp4_faststart(output_path) {
                args.extend(["-movflags".into(), "+faststart".into()]);
            }
            args.push(output_path.to_string_lossy().into_owned());
            return ExportPlan {
                args,
                selected_encoder: "copy".into(),
                target_video_kbps: None,
            };
        }
        _ => {}
    }

    // Build video filter chain (all crop dimensions clamped to source & rounded to even integers)
    let mut vfilters: Vec<String> = Vec::new();
    match edit.crop.preset {
        CropPreset::None => {}
        CropPreset::Vertical9x16Center => {
            vfilters.push(
                r"crop=trunc(min(iw\,ih*9/16)/2)*2:trunc(ih/2)*2:max(0\,trunc((iw-trunc(min(iw\,ih*9/16)/2)*2)/2)):0"
                    .into(),
            );
        }
        CropPreset::Vertical9x16Left => {
            vfilters.push(r"crop=trunc(min(iw\,ih*9/16)/2)*2:trunc(ih/2)*2:0:0".into());
        }
        CropPreset::Vertical9x16Right => {
            vfilters.push(
                r"crop=trunc(min(iw\,ih*9/16)/2)*2:trunc(ih/2)*2:max(0\,iw-trunc(min(iw\,ih*9/16)/2)*2):0"
                    .into(),
            );
        }
        CropPreset::Custom => {
            let w = sanitize_finite(edit.crop.width, 1.).clamp(0.01, 1.);
            let h = sanitize_finite(edit.crop.height, 1.).clamp(0.01, 1.);
            let x = sanitize_finite(edit.crop.x, 0.).clamp(0., 1. - w);
            let y = sanitize_finite(edit.crop.y, 0.).clamp(0., 1. - h);
            vfilters.push(format!(
                r"crop=max(2\,min(trunc(iw/2)\,round(iw*{w:.8}/2))*2):max(2\,min(trunc(ih/2)\,round(ih*{h:.8}/2))*2):min(iw-ow\,round(iw*{x:.8}/2)*2):min(ih-oh\,round(ih*{y:.8}/2)*2)"
            ));
        }
        CropPreset::Zoom16x9 => {
            let zoom = sanitize_finite(edit.crop.zoom, 1.0).clamp(1.0, 4.0);
            let base_w = sanitize_finite(edit.crop.width, 1.0).clamp(0.1, 1.0);
            let base_h = sanitize_finite(edit.crop.height, 1.0).clamp(0.1, 1.0);
            let w = (base_w / zoom).clamp(0.1, 1.0);
            let h = (base_h / zoom).clamp(0.1, 1.0);
            let base_x = sanitize_finite(edit.crop.x, 0.0).clamp(0.0, 1.0 - base_w);
            let base_y = sanitize_finite(edit.crop.y, 0.0).clamp(0.0, 1.0 - base_h);
            let x = (base_x + (base_w - w) * 0.5).clamp(0.0, 1.0 - w);
            let y = (base_y + (base_h - h) * 0.5).clamp(0.0, 1.0 - h);
            vfilters.push(format!(
                r"crop=max(2\,trunc(iw*{w:.4}/2)*2):max(2\,trunc(ih*{h:.4}/2)*2):trunc(iw*{x:.4}/2)*2:trunc(ih*{y:.4}/2)*2"
            ));
        }
    }

    if edit.hdr_to_sdr {
        vfilters.push(HDR_SDR_FILTER.into());
    }

    let intro = layer
        .as_ref()
        .map(|l| l.graph(&mut vfilters, kept_rel.len()))
        .unwrap_or_default();
    let video_label = |idx: usize| {
        if layer.is_some() {
            format!("[framed{idx}]")
        } else {
            "[0:v:0]".to_string()
        }
    };
    let single_video = |args: &mut Vec<String>, chain: String| {
        if layer.is_some() {
            let mut parts = intro.clone();
            let label = if chain.is_empty() {
                "[framed0]"
            } else {
                parts.push(format!("[framed0]{chain}[vout]"));
                "[vout]"
            };
            args.extend([
                "-filter_complex".into(),
                parts.join(";"),
                "-map".into(),
                label.into(),
            ]);
        } else if !chain.is_empty() {
            args.extend(["-vf".into(), chain]);
        }
    };

    if edit.burn_captions {
        if let Some(sub_path) = captions_srt_path {
            let escaped = escape_ffmpeg_filter_path(sub_path);
            let is_ass = sub_path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e.eq_ignore_ascii_case("ass"));
            let custom_font = edit.caption_font.as_deref().and_then(|id| {
                fonts_dir.and_then(|d| resolve_custom_caption_font(d, id).map(|(fam, _)| (fam, d)))
            });
            if is_ass {
                if let Some((_, fdir)) = custom_font {
                    let escaped_dir = escape_ffmpeg_filter_path(fdir);
                    vfilters.push(format!(
                        "subtitles=filename='{escaped}':fontsdir='{escaped_dir}'"
                    ));
                } else {
                    vfilters.push(format!("subtitles=filename='{escaped}'"));
                }
            } else if let Some((custom_family, fdir)) = custom_font {
                let escaped_dir = escape_ffmpeg_filter_path(fdir);
                vfilters.push(format!(
                    "subtitles=filename='{escaped}':fontsdir='{escaped_dir}':force_style='FontName={custom_family},FontSize=20,Bold=0,Outline=1.8,Shadow=0.8,MarginV=22'"
                ));
            } else {
                let style = caption_force_style(edit.caption_font.as_deref());
                vfilters.push(format!(
                    "subtitles=filename='{escaped}':force_style='{style}'"
                ));
            }
        }
    }

    // GIF / Animated WebP presets (respecting middle cuts and preview_3s_only)
    if preset == ExportPreset::Gif {
        if has_middle_cuts {
            let mut fc_parts = intro.clone();
            let mut concat_inputs = String::new();
            for (i, (s_ms, e_ms)) in kept_rel.iter().enumerate() {
                let s = (*s_ms as f64) / 1000.0;
                if is_open_tail(*e_ms) {
                    fc_parts.push(format!(
                        "{}trim=start={s:.3},setpts=PTS-STARTPTS[vseg{i}]",
                        video_label(i)
                    ));
                } else {
                    let e = (*e_ms as f64) / 1000.0;
                    fc_parts.push(format!(
                        "{}trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[vseg{i}]",
                        video_label(i)
                    ));
                }
                concat_inputs.push_str(&format!("[vseg{i}]"));
            }
            fc_parts.push(format!(
                "{concat_inputs}concat=n={}:v=1:a=0[vcat]",
                kept_rel.len()
            ));
            let mut chain = vfilters.join(",");
            if !chain.is_empty() {
                chain.push(',');
            }
            chain.push_str("fps=15,scale=640:-1:flags=lanczos,split[s0][s1]");
            fc_parts.push(format!("[vcat]{chain}"));
            fc_parts.push("[s0]palettegen[p]".into());
            fc_parts.push("[s1][p]paletteuse[vout]".into());
            args.extend([
                "-filter_complex".into(),
                fc_parts.join(";"),
                "-map".into(),
                "[vout]".into(),
            ]);
            if preview_3s_only {
                args.extend(["-t".into(), format!("{effective_duration_secs:.3}")]);
            }
        } else {
            let mut chain = vfilters.join(",");
            if !chain.is_empty() {
                chain.push(',');
            }
            chain.push_str(
                "fps=15,scale=640:-1:flags=lanczos,split[s0][s1];[s0]palettegen[p];[s1][p]paletteuse",
            );
            single_video(&mut args, chain);
        }
        args.extend([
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
        if has_middle_cuts {
            let mut fc_parts = intro.clone();
            let mut concat_inputs = String::new();
            for (i, (s_ms, e_ms)) in kept_rel.iter().enumerate() {
                let s = (*s_ms as f64) / 1000.0;
                if is_open_tail(*e_ms) {
                    fc_parts.push(format!(
                        "{}trim=start={s:.3},setpts=PTS-STARTPTS[vseg{i}]",
                        video_label(i)
                    ));
                } else {
                    let e = (*e_ms as f64) / 1000.0;
                    fc_parts.push(format!(
                        "{}trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[vseg{i}]",
                        video_label(i)
                    ));
                }
                concat_inputs.push_str(&format!("[vseg{i}]"));
            }
            fc_parts.push(format!(
                "{concat_inputs}concat=n={}:v=1:a=0[vcat]",
                kept_rel.len()
            ));
            fc_parts.push(format!("[vcat]{}[vout]", vfilters.join(",")));
            args.extend([
                "-filter_complex".into(),
                fc_parts.join(";"),
                "-map".into(),
                "[vout]".into(),
            ]);
            if preview_3s_only {
                args.extend(["-t".into(), format!("{effective_duration_secs:.3}")]);
            }
        } else {
            single_video(&mut args, vfilters.join(","));
        }
        args.extend([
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

    // Guarantee even dimensions for 4:2:0 video codecs (H.264/HEVC/AV1) on odd-sized window captures.
    if edit.crop.preset == CropPreset::None {
        vfilters.insert(0, "scale=trunc(iw/2)*2:trunc(ih/2)*2".into());
    }
    // Discord budgets are small: cap the height so the bitrate goes into detail, not pixels.
    if let Some(target_mb) = preset.discord_target_mb() {
        let kbps = calculate_target_video_kbps(
            full_kept_duration_secs,
            target_mb,
            discord_audio_kbps(full_kept_duration_secs, target_mb),
        );
        let max_h = if kbps < 3_000 { 720 } else { 1080 };
        vfilters.push(format!("scale=-2:'min(ih,{max_h})':flags=lanczos"));
    }

    // Combine middle cuts + video filters + audio filtergraph cleanly without conflicting -vf/-filter_complex
    let mut muted_all_audio = false;
    if has_middle_cuts {
        let mut fc_parts = intro.clone();
        let has_audio_stream = !matches!(audio_graph, AudioGraphResult::MuteAll);
        let seg_audio_labels: Option<Vec<String>> = match audio_graph {
            AudioGraphResult::Filter(af) => {
                fc_parts.push(af);
                // Split internal `[aout]` pad with `asplit` so every kept segment receives mixed audio.
                let split_outs: Vec<String> =
                    (0..kept_rel.len()).map(|i| format!("[aout_{i}]")).collect();
                fc_parts.push(format!(
                    "[aout]asplit={}{}",
                    kept_rel.len(),
                    split_outs.concat()
                ));
                Some(split_outs)
            }
            AudioGraphResult::Passthrough => Some(vec!["[0:a:0]".to_string(); kept_rel.len()]),
            AudioGraphResult::MuteAll => {
                muted_all_audio = true;
                None
            }
        };

        let mut concat_inputs = String::new();
        for (i, (s_ms, e_ms)) in kept_rel.iter().enumerate() {
            let s = (*s_ms as f64) / 1000.0;
            let open_tail = is_open_tail(*e_ms);
            if open_tail {
                fc_parts.push(format!(
                    "{}trim=start={s:.3},setpts=PTS-STARTPTS[vseg{i}]",
                    video_label(i)
                ));
            } else {
                let e = (*e_ms as f64) / 1000.0;
                fc_parts.push(format!(
                    "{}trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[vseg{i}]",
                    video_label(i)
                ));
            }
            concat_inputs.push_str(&format!("[vseg{i}]"));
            if let Some(ref alabels) = seg_audio_labels {
                if open_tail {
                    fc_parts.push(format!(
                        "{}atrim=start={s:.3},asetpts=PTS-STARTPTS[aseg{i}]",
                        alabels[i]
                    ));
                } else {
                    let e = (*e_ms as f64) / 1000.0;
                    fc_parts.push(format!(
                        "{}atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS[aseg{i}]",
                        alabels[i]
                    ));
                }
                concat_inputs.push_str(&format!("[aseg{i}]"));
            }
        }
        let a_flag = if has_audio_stream { 1 } else { 0 };
        let concat_out = if has_audio_stream {
            "[vcat][acat]"
        } else {
            "[vcat]"
        };
        fc_parts.push(format!(
            "{concat_inputs}concat=n={}:v=1:a={a_flag}{concat_out}",
            kept_rel.len()
        ));

        let v_map = if vfilters.is_empty() {
            "[vcat]".to_string()
        } else {
            fc_parts.push(format!("[vcat]{}[vout]", vfilters.join(",")));
            "[vout]".to_string()
        };

        let a_map = if has_audio_stream {
            if let Some(ref post_af) = post_concat_audio_chain {
                fc_parts.push(format!("[acat]{post_af}[afinal]"));
                Some("[afinal]")
            } else {
                Some("[acat]")
            }
        } else {
            None
        };

        args.extend(["-filter_complex".into(), fc_parts.join(";")]);
        args.extend(["-map".into(), v_map]);
        if let Some(am) = a_map {
            args.extend(["-map".into(), am.into()]);
        } else {
            args.push("-an".into());
        }
        if preview_3s_only {
            args.extend(["-t".into(), format!("{effective_duration_secs:.3}")]);
        }
    } else {
        single_video(&mut args, vfilters.join(","));
        match audio_graph {
            AudioGraphResult::Filter(af) => {
                args.extend(["-filter_complex".into(), af]);
                if layer.is_none() {
                    args.extend(["-map".into(), "0:v:0".into()]);
                }
                args.extend(["-map".into(), "[aout]".into()]);
            }
            AudioGraphResult::MuteAll => {
                muted_all_audio = true;
                args.push("-an".into());
            }
            AudioGraphResult::Passthrough => {
                if layer.is_none() {
                    args.extend(["-map".into(), "0:v?".into()]);
                }
                args.extend(["-map".into(), "0:a?".into()]);
            }
        }
    }

    let is_mov_container = output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mov"));
    let filtered_codecs: Vec<VideoCodec>;
    let filtered_backends: Vec<EncoderBackend>;
    let (eff_backends, eff_codecs): (&[EncoderBackend], &[VideoCodec]) = if is_mov_container {
        // FFmpeg's `mov` muxer rejects AV1 (`av1 only supported in MP4 and AVIF`).
        filtered_codecs = supported_codecs
            .iter()
            .copied()
            .filter(|c| *c != VideoCodec::Av1)
            .collect();
        filtered_backends = available_backends
            .iter()
            .copied()
            .filter(|b| *b != EncoderBackend::SvtAv1)
            .collect();
        (&filtered_backends, &filtered_codecs)
    } else {
        (available_backends, supported_codecs)
    };

    let (backend, codec) = choose_export_encoder(preset, eff_backends, eff_codecs);
    let encoder_name = ffmpeg_video_encoder_name(backend, codec);
    let mut target_video_kbps = None;

    args.extend(["-c:v".into(), encoder_name.into()]);

    // Enforce compatible 8-bit 4:2:0 pixel format for H.264, QSV, Discord, and HDR->SDR exports
    // so 10-bit sources never fail hardware encoders or produce unplayable High-10 Discord clips.
    let is_discord = matches!(
        preset,
        ExportPreset::Discord10Mb | ExportPreset::Discord25Mb | ExportPreset::Discord50Mb
    );
    if backend == EncoderBackend::Qsv {
        args.extend(["-pix_fmt".into(), "nv12".into()]);
    } else if codec == VideoCodec::H264
        || encoder_name == "libx264"
        || is_discord
        || edit.hdr_to_sdr
    {
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    }

    match preset {
        ExportPreset::Discord10Mb | ExportPreset::Discord25Mb | ExportPreset::Discord50Mb => {
            let target_mb = preset.discord_target_mb().unwrap_or(10);
            let audio_kbps = if muted_all_audio {
                0u32
            } else {
                discord_audio_kbps(full_kept_duration_secs, target_mb)
            };
            // Compute Discord bitrate against the full kept duration (not the 3s preview cap)
            // so 3s preview samples accurately reflect the real export bitrate.
            let video_kbps =
                calculate_target_video_kbps(full_kept_duration_secs, target_mb, audio_kbps);
            target_video_kbps = Some(video_kbps);
            args.extend([
                "-b:v".into(),
                format!("{video_kbps}k"),
                "-maxrate".into(),
                // A sustained 15% peak can exhaust the entire 8% size reserve.
                format!("{video_kbps}k"),
                "-bufsize".into(),
                format!("{video_kbps}k"),
            ]);
            if !muted_all_audio {
                args.extend([
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    format!("{audio_kbps}k"),
                ]);
            }
        }
        ExportPreset::LosslessSmartCut | ExportPreset::OriginalQuality => {
            args.extend(encoder_quality_args(backend, codec, 20, false));
            if !muted_all_audio {
                args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
            }
        }
        _ => {}
    }

    if supports_mp4_faststart(output_path) {
        if codec == VideoCodec::Hevc {
            args.extend(HEVC_MP4_TAG_ARGS.iter().map(|s| (*s).to_string()));
        }
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(output_path.to_string_lossy().into_owned());

    ExportPlan {
        args,
        selected_encoder: encoder_name.into(),
        target_video_kbps,
    }
}

/// Builds an FFmpeg argument vector for in-place original clip trimming (`Trim File`).
/// Unlike share/Discord exports (which mix all audio down into a single stream), trimming a library
/// clip preserves EVERY audio track separately along with its original track title/handler name
/// (e.g. `Game + Microphone`, `Game / System audio`, `Microphone`) and always uses H.264 (`yuv420p`)
/// when re-encoding so the trimmed file stays 100% playable in the built-in preview player.
#[allow(clippy::too_many_arguments)]
pub fn build_multitrack_trim_plan(
    input_path: &Path,
    output_path: &Path,
    clip_duration_ms: i64,
    input_tracks: &[ClipTrackMeta],
    edit: &ClipEditPayload,
    smart_cut: bool,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
) -> ExportPlan {
    let mut args: Vec<String> = vec![
        "-y".into(),
        "-hide_banner".into(),
        "-nostats".into(),
        "-v".into(),
        "error".into(),
    ];

    const UNBOUNDED_END_MS: i64 = i64::MAX / 4;

    let trim_start_ms = edit.trim_start_ms.max(0);
    let min_end_ms = trim_start_ms.saturating_add(200);
    let unbounded_end = clip_duration_ms <= 0 && edit.trim_end_ms.is_none();
    let raw_end_ms = match edit.trim_end_ms {
        Some(end) if clip_duration_ms > 0 => {
            end.min(clip_duration_ms.max(min_end_ms)).max(min_end_ms)
        }
        Some(end) => end.max(min_end_ms),
        None if unbounded_end => UNBOUNDED_END_MS.max(min_end_ms),
        None => clip_duration_ms.max(min_end_ms),
    };

    let bounded_cuts = &edit.middle_cuts[..edit.middle_cuts.len().min(64)];
    let kept_rel = compute_kept_intervals_rel(trim_start_ms, raw_end_ms, bounded_cuts);
    let has_middle_cuts = kept_rel.len() >= 2;
    let open_tail_rel_ms = raw_end_ms.saturating_sub(trim_start_ms);
    let is_open_tail = |e_ms: i64| unbounded_end && e_ms >= open_tail_rel_ms;

    let (seek_ms, span_secs) = if !has_middle_cuts {
        let (rel_s, rel_e) = kept_rel[0];
        let s_ms = trim_start_ms.saturating_add(rel_s);
        let dur = (rel_e.saturating_sub(rel_s).max(200) as f64) / 1000.0;
        (s_ms, dur)
    } else {
        let raw_span = (raw_end_ms.saturating_sub(trim_start_ms).max(200) as f64) / 1000.0;
        (trim_start_ms, raw_span)
    };

    let trim_start_secs = (seek_ms as f64) / 1000.0;
    if trim_start_secs > 0.0 {
        args.extend(["-ss".into(), format!("{trim_start_secs:.3}")]);
    }
    args.extend(["-i".into(), input_path.to_string_lossy().into_owned()]);

    let omit_duration_cap = !has_middle_cuts && is_open_tail(kept_rel[0].1);
    if !has_middle_cuts && !omit_duration_cap {
        args.extend(["-t".into(), format!("{span_secs:.3}")]);
    }

    let capped_audio_count = input_tracks.len().min(16);

    let append_audio_track_metadata = |args: &mut Vec<String>| {
        for (out_idx, trk) in input_tracks.iter().take(capped_audio_count).enumerate() {
            let clean_label: String = trk.label.chars().filter(|c| !c.is_control()).collect();
            if !clean_label.is_empty() {
                args.extend([
                    format!("-metadata:s:a:{out_idx}"),
                    format!("title={clean_label}"),
                    format!("-metadata:s:a:{out_idx}"),
                    format!("handler_name={clean_label}"),
                ]);
            }
        }
    };

    // Keyframe stream-copy mode: fastest, zero re-encode, preserves all video + audio streams.
    if !smart_cut {
        if has_middle_cuts && !unbounded_end {
            args.extend(["-t".into(), format!("{span_secs:.3}")]);
        }
        args.extend([
            "-map".into(),
            "0:v:0?".into(),
            "-map".into(),
            "0:a?".into(),
            "-c".into(),
            "copy".into(),
        ]);
        append_audio_track_metadata(&mut args);
        if supports_mp4_faststart(output_path) {
            args.extend(["-movflags".into(), "+faststart".into()]);
        }
        args.push(output_path.to_string_lossy().into_owned());
        return ExportPlan {
            args,
            selected_encoder: "copy".into(),
            target_video_kbps: None,
        };
    }

    // Frame-accurate Smart Cut mode: always encodes H.264 yuv420p so trimmed library clips play
    // cleanly in WebView2, and keeps every audio track separate with its original track names.
    let mut vfilters: Vec<String> = vec!["scale=trunc(iw/2)*2:trunc(ih/2)*2".into()];
    if edit.hdr_to_sdr {
        vfilters.push(HDR_SDR_FILTER.into());
    }

    if has_middle_cuts {
        let mut fc_parts: Vec<String> = Vec::new();
        let mut v_concat_in = String::new();
        for (i, (s_ms, e_ms)) in kept_rel.iter().enumerate() {
            let s = (*s_ms as f64) / 1000.0;
            if is_open_tail(*e_ms) {
                fc_parts.push(format!(
                    "[0:v:0]trim=start={s:.3},setpts=PTS-STARTPTS[vseg{i}]"
                ));
            } else {
                let e = (*e_ms as f64) / 1000.0;
                fc_parts.push(format!(
                    "[0:v:0]trim=start={s:.3}:end={e:.3},setpts=PTS-STARTPTS[vseg{i}]"
                ));
            }
            v_concat_in.push_str(&format!("[vseg{i}]"));
        }
        fc_parts.push(format!(
            "{v_concat_in}concat=n={}:v=1:a=0[vcat]",
            kept_rel.len()
        ));
        fc_parts.push(format!("[vcat]{}[vout]", vfilters.join(",")));

        for t in 0..capped_audio_count {
            let mut a_concat_in = String::new();
            for (i, (s_ms, e_ms)) in kept_rel.iter().enumerate() {
                let s = (*s_ms as f64) / 1000.0;
                if is_open_tail(*e_ms) {
                    fc_parts.push(format!(
                        "[0:a:{t}]atrim=start={s:.3},asetpts=PTS-STARTPTS[a{t}_seg{i}]"
                    ));
                } else {
                    let e = (*e_ms as f64) / 1000.0;
                    fc_parts.push(format!(
                        "[0:a:{t}]atrim=start={s:.3}:end={e:.3},asetpts=PTS-STARTPTS[a{t}_seg{i}]"
                    ));
                }
                a_concat_in.push_str(&format!("[a{t}_seg{i}]"));
            }
            fc_parts.push(format!(
                "{a_concat_in}concat=n={}:v=0:a=1[aout_{t}]",
                kept_rel.len()
            ));
        }

        args.extend([
            "-filter_complex".into(),
            fc_parts.join(";"),
            "-map".into(),
            "[vout]".into(),
        ]);
        for t in 0..capped_audio_count {
            args.extend(["-map".into(), format!("[aout_{t}]")]);
        }
    } else {
        args.extend([
            "-vf".into(),
            vfilters.join(","),
            "-map".into(),
            "0:v:0".into(),
        ]);
        if capped_audio_count > 0 {
            for t in 0..capped_audio_count {
                args.extend(["-map".into(), format!("0:a:{t}")]);
            }
        } else {
            args.extend(["-map".into(), "0:a?".into()]);
        }
    }

    let (backend, codec) = choose_export_encoder(
        ExportPreset::LosslessSmartCut,
        available_backends,
        supported_codecs,
    );
    let encoder_name = ffmpeg_video_encoder_name(backend, codec);
    args.extend(["-c:v".into(), encoder_name.into()]);
    if backend == EncoderBackend::Qsv {
        args.extend(["-pix_fmt".into(), "nv12".into()]);
    } else {
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    }
    args.extend(encoder_quality_args(backend, codec, 20, false));

    if capped_audio_count > 0 {
        args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        append_audio_track_metadata(&mut args);
    }

    if supports_mp4_faststart(output_path) {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(output_path.to_string_lossy().into_owned());

    ExportPlan {
        args,
        selected_encoder: encoder_name.into(),
        target_video_kbps: None,
    }
}

/// Extracted single-track audio stem for real-time multi-track mixing in the editor preview.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AudioPreviewStem {
    pub track_index: u32,
    pub file_path: String,
}

/// Extracts separate audio tracks of a clip into lightweight cached `.m4a` stems in a single
/// FFmpeg pass (`-c:a copy` for AAC tracks, fast AAC re-encode otherwise) so the editor can mix
/// individual tracks live during video playback.
pub fn extract_audio_preview_stems_cancellable(
    input_path: &Path,
    tracks: &[ClipTrackMeta],
    out_dir: &Path,
    cache_prefix: &str,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<AudioPreviewStem>, MediaError> {
    prepare_stems(input_path, tracks, out_dir, cache_prefix, cancel, None)
}

fn prepare_stems(
    input_path: &Path,
    tracks: &[ClipTrackMeta],
    out_dir: &Path,
    cache_prefix: &str,
    cancel: Option<&AtomicBool>,
    waveform: Option<&mut waveform::Preview>,
) -> Result<Vec<AudioPreviewStem>, MediaError> {
    if tracks.is_empty() {
        return Ok(Vec::new());
    }
    fs::create_dir_all(out_dir)?;

    let mut targets: Vec<(&ClipTrackMeta, PathBuf)> = Vec::with_capacity(tracks.len());
    let mut missing: Vec<(&ClipTrackMeta, PathBuf, PathBuf)> = Vec::new();
    for trk in tracks.iter().take(16) {
        let final_path = out_dir.join(format!("{cache_prefix}_t{}.m4a", trk.index));
        if !fs::metadata(&final_path).is_ok_and(|m| m.is_file() && m.len() > 0) {
            let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
            let tmp_path = out_dir.join(format!(
                "{cache_prefix}_t{}.{}.{}.tmp.m4a",
                trk.index,
                std::process::id(),
                seq
            ));
            missing.push((trk, tmp_path, final_path.clone()));
        }
        targets.push((trk, final_path));
    }

    if !missing.is_empty() {
        // Sweep any stale stems belonging to older trims/sizes of this clip.
        if let Ok(entries) = fs::read_dir(out_dir) {
            for entry in entries.flatten() {
                let Ok(ft) = entry.file_type() else {
                    continue;
                };
                if ft.is_symlink() || !ft.is_file() {
                    continue;
                }
                let p = entry.path();
                if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                    if !name.starts_with(cache_prefix) {
                        let _ = fs::remove_file(&p);
                    }
                }
            }
        }

        let mut args: Vec<String> = vec![
            "-y".into(),
            "-hide_banner".into(),
            "-nostats".into(),
            "-v".into(),
            "error".into(),
            "-i".into(),
            input_path.to_string_lossy().into_owned(),
        ];
        for (trk, tmp_path, _) in &missing {
            args.extend([
                "-map".into(),
                format!("0:a:{}", trk.index),
                "-vn".into(),
                "-sn".into(),
                "-dn".into(),
            ]);
            if trk.codec == AudioCodec::Aac {
                args.extend(["-c:a".into(), "copy".into()]);
            } else {
                args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "128k".into()]);
            }
            args.extend([
                "-movflags".into(),
                "+faststart".into(),
                tmp_path.to_string_lossy().into_owned(),
            ]);
        }

        let res = if let Some(wave) = waveform.filter(|w| !w.ready) {
            wave.extract(input_path, &args, cancel)
        } else {
            // An advanced mix can request a stem after the waveform is cached.
            if input_path
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4"))
                && large_preview_input(input_path)
            {
                args.extend(DISCARD_VIDEO_PACKETS.map(String::from));
            }
            run_ffmpeg_background(&args, Duration::from_secs(60), cancel)
        };
        let res = if cancel.is_some_and(|flag| flag.load(Ordering::Acquire)) {
            Err(MediaError::Cancelled)
        } else {
            res
        };
        if let Err(err) = res {
            for (_, tmp_path, _) in &missing {
                let _ = fs::remove_file(tmp_path);
            }
            // Retry with AAC transcode if stream-copy failed (e.g. exotic audio codec tag in MKV).
            if matches!(err, MediaError::CommandFailed { .. }) {
                let mut fb_args: Vec<String> = vec![
                    "-y".into(),
                    "-hide_banner".into(),
                    "-nostats".into(),
                    "-v".into(),
                    "error".into(),
                    "-i".into(),
                    input_path.to_string_lossy().into_owned(),
                ];
                for (trk, tmp_path, _) in &missing {
                    fb_args.extend([
                        "-map".into(),
                        format!("0:a:{}", trk.index),
                        "-vn".into(),
                        "-sn".into(),
                        "-dn".into(),
                        "-c:a".into(),
                        "aac".into(),
                        "-b:a".into(),
                        "128k".into(),
                        "-movflags".into(),
                        "+faststart".into(),
                        tmp_path.to_string_lossy().into_owned(),
                    ]);
                }
                if let Err(fb_err) =
                    run_ffmpeg_background(&fb_args, Duration::from_secs(90), cancel)
                {
                    for (_, tmp_path, _) in &missing {
                        let _ = fs::remove_file(tmp_path);
                    }
                    return Err(fb_err);
                }
            } else {
                return Err(err);
            }
        }

        for (_, tmp_path, final_path) in &missing {
            if fs::rename(tmp_path, final_path).is_err() {
                let _ = fs::remove_file(final_path);
                if let Err(e) = fs::rename(tmp_path, final_path) {
                    let _ = fs::remove_file(tmp_path);
                    return Err(MediaError::Io(e));
                }
            }
        }
    }

    Ok(targets
        .into_iter()
        .map(|(trk, p)| AudioPreviewStem {
            track_index: trk.index,
            file_path: p.to_string_lossy().into_owned(),
        })
        .collect())
}

fn build_post_concat_audio_mastering(
    edit: &ClipEditPayload,
    known_duration_secs: Option<f64>,
    input_audio_tracks: usize,
) -> Option<String> {
    if input_audio_tracks == 0 {
        return None;
    }
    let mut ops = Vec::new();
    let max_fade_in_ms = edit
        .tracks
        .iter()
        .take(16)
        .filter(|t| !t.muted && (t.track_index as usize) < input_audio_tracks)
        .map(|t| t.fade_in_ms)
        .max()
        .unwrap_or(0);
    let max_fade_out_ms = edit
        .tracks
        .iter()
        .take(16)
        .filter(|t| !t.muted && (t.track_index as usize) < input_audio_tracks)
        .map(|t| t.fade_out_ms)
        .max()
        .unwrap_or(0);
    if max_fade_in_ms > 0 {
        let raw_d = (max_fade_in_ms as f64) / 1000.0;
        let d = known_duration_secs.map_or(raw_d, |dur| raw_d.min(dur.max(0.001)));
        ops.push(format!("afade=t=in:st=0:d={d:.3}"));
    }
    if max_fade_out_ms > 0 {
        if let Some(duration_secs) = known_duration_secs {
            let d = ((max_fade_out_ms as f64) / 1000.0).min(duration_secs.max(0.001));
            let st = (duration_secs - d).max(0.0);
            ops.push(format!("afade=t=out:st={st:.3}:d={d:.3}"));
        }
    }
    if let Some(raw_lufs) = edit.auto_normalize_lufs {
        let lufs = sanitize_finite(raw_lufs, -14.0).clamp(-30.0, -5.0);
        // `loudnorm` internally upsamples to 192 kHz and can emit NaN/Inf on pure digital silence
        // (crashing `aac` / `libmp3lame`); resample to 48 kHz and zero any non-finite samples.
        ops.push(format!(
            "loudnorm=I={lufs:.1}:TP=-1.0:LRA=11,aresample=48000,aeval='if(isnan(val(ch))+isinf(val(ch)),0,val(ch))':c=same"
        ));
    }
    if ops.is_empty() {
        None
    } else {
        Some(ops.join(","))
    }
}

fn build_audio_filtergraph(
    edit: &ClipEditPayload,
    trim_start_ms: i64,
    known_duration_secs: Option<f64>,
    input_audio_tracks: usize,
    include_post_mastering: bool,
    force_mix_multitrack: bool,
) -> AudioGraphResult {
    // Video-only clips (e.g. Windows screen capture or macOS privacy-mode capture) have 0 audio
    // streams; emitting MuteAll ensures `-an` and `concat=...:a=0` without referencing `[0:a:0]`.
    if input_audio_tracks == 0 {
        return AudioGraphResult::MuteAll;
    }

    let valid_tracks: Vec<truongclips_core::TrackEditSettings> = edit
        .tracks
        .iter()
        .take(16)
        .filter(|t| (t.track_index as usize) < input_audio_tracks)
        .cloned()
        .collect();

    let effective_tracks: Vec<truongclips_core::TrackEditSettings> = if valid_tracks.is_empty() {
        if !force_mix_multitrack && input_audio_tracks == 1 {
            if include_post_mastering && edit.auto_normalize_lufs.is_some() {
                let lufs = sanitize_finite(edit.auto_normalize_lufs.unwrap_or(-14.0), -14.0)
                    .clamp(-30.0, -5.0);
                return AudioGraphResult::Filter(format!(
                    "[0:a:0]loudnorm=I={lufs:.1}:TP=-1.0:LRA=11,aresample=48000,aeval='if(isnan(val(ch))+isinf(val(ch)),0,val(ch))':c=same[aout]"
                ));
            }
            return AudioGraphResult::Passthrough;
        }
        if !force_mix_multitrack {
            return AudioGraphResult::Passthrough;
        }
        // Synthesize default unity tracks so multi-track clips mix down cleanly for Discord,
        // middle cuts, loudnorm, and MP3/WAV exports even when `edit.tracks` is empty/stale.
        (0..input_audio_tracks.min(16))
            .map(|i| truongclips_core::TrackEditSettings {
                track_index: i as u32,
                ..Default::default()
            })
            .collect()
    } else {
        valid_tracks
    };

    let active_tracks: Vec<_> = effective_tracks.into_iter().filter(|t| !t.muted).collect();
    if active_tracks.is_empty() {
        return AudioGraphResult::MuteAll;
    }

    let mut chains = Vec::new();
    let mut track_labels: Vec<(u32, String)> = Vec::new();

    for (idx, trk) in active_tracks.iter().enumerate() {
        let mut ops = Vec::new();
        let sync_ms = trk.sync_offset_ms.clamp(-10_000, 10_000);
        if sync_ms > 0 {
            ops.push(format!("adelay={sync_ms}:all=1"));
        } else if sync_ms < 0 {
            let skip_secs = (i64::from(sync_ms).unsigned_abs() as f64) / 1000.0;
            ops.push(format!("atrim=start={skip_secs:.3},asetpts=PTS-STARTPTS"));
        }
        let vol = sanitize_finite(trk.volume, 1.0).clamp(0.0, 3.0);
        if (vol - 1.0).abs() > 0.01 {
            ops.push(format!("volume={vol:.3}"));
        }
        for mute in trk.spot_mutes.iter().take(64) {
            let shifted_end = mute.end_ms.saturating_sub(trim_start_ms);
            if shifted_end <= 0 {
                continue;
            }
            let shifted_start = mute.start_ms.saturating_sub(trim_start_ms).max(0);
            if shifted_end <= shifted_start {
                continue;
            }
            let s = (shifted_start as f64) / 1000.0;
            let e = (shifted_end as f64) / 1000.0;
            ops.push(format!("volume=enable='between(t,{s:.3},{e:.3})':volume=0"));
        }
        if include_post_mastering {
            if trk.fade_in_ms > 0 {
                let raw_d = (trk.fade_in_ms as f64) / 1000.0;
                let d = known_duration_secs.map_or(raw_d, |dur| raw_d.min(dur.max(0.001)));
                ops.push(format!("afade=t=in:st=0:d={d:.3}"));
            }
            if trk.fade_out_ms > 0 {
                if let Some(duration_secs) = known_duration_secs {
                    let d = ((trk.fade_out_ms as f64) / 1000.0).min(duration_secs.max(0.001));
                    let st = (duration_secs - d).max(0.0);
                    ops.push(format!("afade=t=out:st={st:.3}:d={d:.3}"));
                }
            }
        }
        let label = format!("[a{idx}]");
        let body = if ops.is_empty() {
            "anull".to_string()
        } else {
            ops.join(",")
        };
        chains.push(format!("[0:a:{}]{body}{label}", trk.track_index));
        track_labels.push((trk.track_index, label));
    }

    // Optional sidechain ducking when enabled and both trigger + target tracks are active & distinct.
    // Pad only `[duck_key]` with `apad` so a shorter/shifted trigger track never truncates target audio.
    if edit.ducking.enabled && edit.ducking.trigger_track_index != edit.ducking.target_track_index {
        let trig_pos = track_labels
            .iter()
            .position(|(ti, _)| *ti == edit.ducking.trigger_track_index);
        let targ_pos = track_labels
            .iter()
            .position(|(ti, _)| *ti == edit.ducking.target_track_index);
        if let (Some(tp), Some(gp)) = (trig_pos, targ_pos) {
            let trig_orig = track_labels[tp].1.clone();
            let targ_orig = track_labels[gp].1.clone();
            let atten_db = sanitize_finite(edit.ducking.attenuation_db, -8.0).clamp(-24.0, -1.0);
            let ratio = ((-atten_db) / 2.0).clamp(2.0, 12.0);
            chains.push(format!("{trig_orig}asplit=2[duck_key_raw][duck_trig]"));
            chains.push("[duck_key_raw]apad[duck_key]".to_string());
            chains.push(format!(
                "{targ_orig}[duck_key]sidechaincompress=threshold=0.05:ratio={ratio:.1}:attack=20:release=250[duck_targ]"
            ));
            track_labels[tp].1 = "[duck_trig]".to_string();
            track_labels[gp].1 = "[duck_targ]".to_string();
        }
    }

    let labels: Vec<String> = track_labels.into_iter().map(|(_, l)| l).collect();
    if labels.len() > 1 {
        chains.push(format!(
            "{}amix=inputs={}:duration=longest:dropout_transition=0:normalize=0[amixed]",
            labels.concat(),
            labels.len()
        ));
    } else {
        chains.push(format!("{}anull[amixed]", labels[0]));
    }

    let mut post = Vec::new();
    if include_post_mastering {
        if let Some(raw_lufs) = edit.auto_normalize_lufs {
            let lufs = sanitize_finite(raw_lufs, -14.0).clamp(-30.0, -5.0);
            post.push(format!(
                "loudnorm=I={lufs:.1}:TP=-1.0:LRA=11,aresample=48000,aeval='if(isnan(val(ch))+isinf(val(ch)),0,val(ch))':c=same"
            ));
        }
    }

    if post.is_empty() {
        chains.push("[amixed]anull[aout]".into());
    } else {
        chains.push(format!("[amixed]{}[aout]", post.join(",")));
    }

    AudioGraphResult::Filter(chains.join(";"))
}

fn parse_hms_duration_secs(raw: &str) -> Option<f64> {
    let mut parts = raw.trim().split(':');
    let h: f64 = parts.next()?.parse().ok()?;
    let m: f64 = parts.next()?.parse().ok()?;
    let s: f64 = parts.next()?.parse().ok()?;
    let total = h * 3600.0 + m * 60.0 + s;
    if total.is_finite() && total > 0.0 {
        Some(total)
    } else {
        None
    }
}

/// Probes a video file using `ffprobe` to extract dimensions, FPS, codec, HDR flag, and audio tracks.
pub fn probe_clip(path: &Path) -> Result<ProbedClipInfo, MediaError> {
    probe_clip_cancellable(path, None)
}

struct StitchStreamSig {
    coded_width: i32,
    coded_height: i32,
    rotation: i64,
    pix_fmt: String,
    audio_codec_names: Vec<String>,
}

/// Cancellable variant of `probe_clip`.
pub fn probe_clip_cancellable(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<ProbedClipInfo, MediaError> {
    probe_clip_with_sig_cancellable(path, cancel).map(|(info, _)| info)
}

fn probe_clip_with_sig_cancellable(
    path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(ProbedClipInfo, StitchStreamSig), MediaError> {
    if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
        return Err(MediaError::CommandFailed {
            status: -1,
            stderr: "Probe cancelled".into(),
        });
    }
    let ffprobe = locate_binary("ffprobe").ok_or(MediaError::FfprobeNotFound)?;
    let args: Vec<OsString> = vec![
        OsString::from("-v"),
        OsString::from("quiet"),
        OsString::from("-print_format"),
        OsString::from("json"),
        OsString::from("-show_format"),
        OsString::from("-show_streams"),
        path.as_os_str().to_os_string(),
    ];
    let (status, stdout, stderr) = run_binary_cancellable(
        &ffprobe,
        &args,
        Duration::from_secs(30),
        cancel,
        8 * 1024 * 1024,
        64 * 1024,
    )?;

    if !status.success() {
        return Err(MediaError::CommandFailed {
            status: status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }

    let val: serde_json::Value = serde_json::from_slice(&stdout)?;
    let file_size_bytes = fs::metadata(path).map(|m| m.len() as i64).unwrap_or(0);

    let mut duration_secs = val["format"]["duration"]
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .filter(|v| v.is_finite() && *v > 0.0)
        .unwrap_or(0.0);

    let mut width = 0i32;
    let mut height = 0i32;
    let mut coded_width = 0i32;
    let mut coded_height = 0i32;
    let mut rotation = 0i64;
    let mut pix_fmt = String::new();
    let mut fps = 60.0f64;
    let mut codec = "h264".to_string();
    let mut is_hdr = false;
    let mut tracks = Vec::new();
    let mut audio_codec_names = Vec::new();
    let mut audio_idx = 0u32;

    let mut max_stream_dur = 0.0f64;
    let start_time = |entry: &serde_json::Value| {
        entry["start_time"]
            .as_str()?
            .parse::<f64>()
            .ok()
            .filter(|t| t.is_finite())
    };
    let origin = start_time(&val["format"]);
    let mut audio_starts_at_origin = false;
    if let Some(streams) = val["streams"].as_array() {
        for s in streams {
            let stream_dur = s["duration"]
                .as_str()
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .or_else(|| {
                    s["tags"]["DURATION"]
                        .as_str()
                        .or_else(|| s["tags"]["duration"].as_str())
                        .and_then(parse_hms_duration_secs)
                });
            if let Some(sd) = stream_dur {
                max_stream_dur = max_stream_dur.max(sd);
            }

            match s["codec_type"].as_str() {
                Some("video")
                    if width == 0 && s["disposition"]["attached_pic"].as_i64() != Some(1) =>
                {
                    let mut raw_w = s["width"].as_i64().unwrap_or(0) as i32;
                    let mut raw_h = s["height"].as_i64().unwrap_or(0) as i32;
                    coded_width = raw_w;
                    coded_height = raw_h;
                    let rot = s["tags"]["rotate"]
                        .as_str()
                        .and_then(|r| r.parse::<i64>().ok())
                        .or_else(|| {
                            s["side_data_list"]
                                .as_array()
                                .and_then(|arr| arr.iter().find_map(|sd| sd["rotation"].as_i64()))
                        })
                        .unwrap_or(0);
                    rotation = rot.rem_euclid(360);
                    if rot.abs() % 180 == 90 {
                        std::mem::swap(&mut raw_w, &mut raw_h);
                    }
                    width = raw_w;
                    height = raw_h;
                    pix_fmt = s["pix_fmt"].as_str().unwrap_or("").to_string();
                    codec = s["codec_name"].as_str().unwrap_or("h264").to_string();
                    let avg_fps = s["avg_frame_rate"]
                        .as_str()
                        .and_then(parse_fraction)
                        .filter(|v| v.is_finite() && (1.0..=480.0).contains(v));
                    let r_fps = s["r_frame_rate"]
                        .as_str()
                        .and_then(parse_fraction)
                        .filter(|v| v.is_finite() && (1.0..=480.0).contains(v));
                    fps = avg_fps.or(r_fps).unwrap_or(60.0);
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
                    // MKV keeps track names in `title`, MP4 in `handler_name` (whose default
                    // values are generic and ignored).
                    let named = s["tags"]["title"].as_str().or_else(|| {
                        s["tags"]["handler_name"].as_str().filter(|n| {
                            !n.is_empty()
                                && !n.contains("SoundHandler")
                                && !n.contains("Core Media")
                        })
                    });
                    let role = match named {
                        Some("Microphone") => AudioTrackRole::Mic,
                        Some("Game / System audio") | Some("Game Audio") => AudioTrackRole::Game,
                        Some("Voice Chat") | Some("Discord / Voice") => AudioTrackRole::Voice,
                        Some("System Audio") => AudioTrackRole::SystemOther,
                        Some(MIX_TRACK_NAME) | Some("All Audio") => AudioTrackRole::Mix,
                        _ => role,
                    };
                    let label = named
                        .map(ToString::to_string)
                        .unwrap_or_else(|| match role {
                            AudioTrackRole::Game => "Game Audio".into(),
                            AudioTrackRole::Voice => "Voice Chat".into(),
                            AudioTrackRole::Music => "Music".into(),
                            AudioTrackRole::Mic => "Microphone".into(),
                            AudioTrackRole::SystemOther => "System Audio".into(),
                            AudioTrackRole::Mix => "All Audio".into(),
                        });
                    audio_starts_at_origin |= origin
                        .zip(start_time(s))
                        .is_some_and(|(file, audio)| (audio - file).abs() < 0.000_001);
                    let raw_audio_codec = s["codec_name"].as_str().unwrap_or("").to_string();
                    let audio_codec = if raw_audio_codec == "opus" {
                        AudioCodec::Opus
                    } else {
                        AudioCodec::Aac
                    };
                    audio_codec_names.push(raw_audio_codec);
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
    if duration_secs <= 0.0 && max_stream_dur > 0.0 {
        duration_secs = max_stream_dur;
    }

    Ok((
        ProbedClipInfo {
            duration_ms: (duration_secs * 1000.0).round() as i64,
            width,
            height,
            fps,
            codec,
            is_hdr,
            file_size_bytes,
            tracks,
            audio_starts_at_origin,
        },
        StitchStreamSig {
            coded_width,
            coded_height,
            rotation,
            pix_fmt,
            audio_codec_names,
        },
    ))
}

/// Runs an FFmpeg command synchronously with a bounded stderr capture, timeout, and optional
/// cooperative cancellation flag (designed to run inside `spawn_blocking`).
pub fn run_ffmpeg_cancellable(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    run_ffmpeg_with_priority(args, timeout, cancel, false)
}

/// Run a save job at lower priority than live capture and the foreground game.
pub fn run_ffmpeg_background(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    run_ffmpeg_with_priority(args, timeout, cancel, true)
}

const HDR_SDR_FILTER:&str="zscale=min=bt2020nc:pin=bt2020:rin=tv:t=linear:npl=100:m=bt709:p=bt709:r=tv,format=gbrpf32le,tonemap=tonemap=hable:desat=0,zscale=t=bt709:m=bt709:r=tv,format=yuv420p";

// Preserve the legacy manual conversion for untagged recordings. Normally
// zscale reads PQ or HLG directly from the decoded frames. Only retry when
// zscale cannot determine the source transfer, never on cancellation.
fn with_transfer_fallback(
    args: &[String],
    cancel: Option<&AtomicBool>,
    run: impl Fn(&[String]) -> Result<(), MediaError>,
) -> Result<(), MediaError> {
    let result = run(args);
    if matches!(&result,Err(MediaError::CommandFailed { stderr,.. }) if stderr.contains("no path between colorspaces"))
        && !cancel.is_some_and(|f| f.load(Ordering::Relaxed))
    {
        let mut fallback = args.to_vec();
        let mut changed = false;
        for i in 1..fallback.len() {
            if matches!(fallback[i - 1].as_str(), "-vf" | "-filter_complex")
                && fallback[i].contains(HDR_SDR_FILTER)
            {
                fallback[i] = fallback[i]
                    .replace("zscale=min=bt2020nc:", "zscale=tin=smpte2084:min=bt2020nc:");
                changed = true;
            }
        }
        if changed {
            return run(&fallback);
        }
    }
    result
}

/// Keep long, progressing encodes alive, but release the clip when an encoder
/// hangs. stdout is reserved for machine-readable progress on file exports.
pub fn run_export_background(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    run_export_with_progress(args, timeout, cancel, None)
}

/// Reuse the export watchdog's existing output stream. Timings are scoped
/// to one invocation and never cause a database write or a second probe.
pub fn run_export_with_progress(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_time: Option<MediaProgress>,
) -> Result<(), MediaError> {
    run_with_progress(args, timeout, cancel, ProgressWatch::export(on_time))
}

/// Stream copy uses the same overall deadline and cancellation as a save
/// without progress, even if a foreground game starves the background process.
pub fn run_replay_with_progress(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    on_time: MediaProgress,
) -> Result<(), MediaError> {
    run_with_progress(args, timeout, cancel, ProgressWatch::replay(on_time))
}

fn run_with_progress(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    watch: ProgressWatch,
) -> Result<(), MediaError> {
    let ffmpeg = locate_binary("ffmpeg").ok_or(MediaError::FfmpegNotFound)?;
    with_transfer_fallback(args, cancel, |args| {
        let mut os_args = vec![
            OsString::from("-progress"),
            OsString::from("pipe:1"),
            OsString::from("-stats_period"),
            OsString::from("2"),
        ];
        os_args.extend(args.iter().map(OsString::from));
        let cmd = build_background_command(&ffmpeg, &os_args);
        let (status, _, stderr) = run_command_cancellable_with_stderr::<fn(&str)>(
            cmd,
            timeout,
            cancel,
            0,
            64 * 1024,
            None,
            Some(watch.clone()),
        )?;
        if !status.success() {
            return Err(MediaError::CommandFailed {
                status: status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }
        Ok(())
    })
}

fn run_ffmpeg_with_priority(
    args: &[String],
    timeout: Duration,
    cancel: Option<&AtomicBool>,
    background: bool,
) -> Result<(), MediaError> {
    let ffmpeg = locate_binary("ffmpeg").ok_or(MediaError::FfmpegNotFound)?;
    with_transfer_fallback(args, cancel, |args| {
        let os_args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let run = if background {
            run_binary_cancellable_background
        } else {
            run_binary_cancellable
        };
        let (status, _stdout, stderr) = run(&ffmpeg, &os_args, timeout, cancel, 0, 64 * 1024)?;
        if !status.success() {
            return Err(MediaError::CommandFailed {
                status: status.code().unwrap_or(-1),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
            });
        }
        Ok(())
    })
}

/// Safety timeout for a re-encode of `duration_ms` of media: at least 30 minutes, and long enough
/// for a slow software encode (about six times the clip length) so long recordings are not killed.
pub fn encode_timeout_for(duration_ms: i64) -> Duration {
    let secs = u64::try_from(duration_ms.max(0) / 1000).unwrap_or(0);
    Duration::from_secs((secs.saturating_mul(6) + 10 * 60).max(30 * 60))
}

/// Runs an FFmpeg command synchronously with a 30-minute safety timeout (designed to run inside `spawn_blocking`).
pub fn run_ffmpeg(args: &[String]) -> Result<(), MediaError> {
    run_ffmpeg_cancellable(args, Duration::from_secs(30 * 60), None)
}

/// Atomic write-verify-swap replacement for "Replace Original with Lossless Trim" & Idle Archive Compression.
/// Verifies the replacement file via `ffprobe` (must be decodable with positive duration),
/// moves the original to `<original>.truongclips_bak`, swaps the new file into place, and removes `.bak`.
pub fn atomic_write_verify_swap(
    original_path: &Path,
    new_temp_path: &Path,
) -> Result<ProbedClipInfo, MediaError> {
    atomic_write_verify_swap_cancellable(original_path, new_temp_path, None)
}

/// Cancellable variant of `atomic_write_verify_swap` that honors `cancel` while verifying the
/// replacement clip via `ffprobe`.
pub fn atomic_write_verify_swap_cancellable(
    original_path: &Path,
    new_temp_path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<ProbedClipInfo, MediaError> {
    if let Ok(orig_meta) = fs::symlink_metadata(original_path) {
        if orig_meta.file_type().is_symlink() {
            let _ = fs::remove_file(new_temp_path);
            return Err(MediaError::InvalidInput(
                "Refusing to replace symlink target in-place.".into(),
            ));
        }
    }
    let meta = fs::metadata(new_temp_path)?;
    if meta.len() == 0 {
        let _ = fs::remove_file(new_temp_path);
        return Err(MediaError::InvalidInput(
            "Replacement file is empty; aborting swap to protect original clip.".into(),
        ));
    }

    // Never allow an unverified or video-less destructive replacement if ffprobe is unavailable.
    let probed = match probe_clip_cancellable(new_temp_path, cancel) {
        Ok(info) if info.duration_ms > 0 && info.width > 0 && info.height > 0 => info,
        Ok(_) => {
            let _ = fs::remove_file(new_temp_path);
            return Err(MediaError::InvalidInput(
                "Replacement clip reported zero duration or missing video stream; aborting swap to protect original clip."
                    .into(),
            ));
        }
        Err(MediaError::FfprobeNotFound) => {
            let _ = fs::remove_file(new_temp_path);
            return Err(MediaError::FfprobeNotFound);
        }
        Err(err) => {
            let _ = fs::remove_file(new_temp_path);
            return Err(MediaError::InvalidInput(format!(
                "Replacement clip failed verification ({err}); original clip preserved."
            )));
        }
    };

    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let mut backup_os: OsString = original_path.as_os_str().to_os_string();
    backup_os.push(format!(
        ".{}.{}.{}.truongclips_bak",
        std::process::id(),
        seq,
        nanos
    ));
    let backup_path = PathBuf::from(backup_os);

    if let Err(err) = fs::rename(original_path, &backup_path) {
        let _ = fs::remove_file(new_temp_path);
        return Err(MediaError::Io(err));
    }
    if let Err(err) = fs::rename(new_temp_path, original_path) {
        let _ = fs::rename(&backup_path, original_path);
        let _ = fs::remove_file(new_temp_path);
        return Err(MediaError::Io(err));
    }
    let _ = fs::remove_file(&backup_path);
    Ok(probed)
}

/// Extracts normalized audio waveform peaks (0.0..=1.0) for a given track via streaming FFmpeg PCM pipe
/// using O(1) memory (bounded coalescing sub-buckets, 128 MiB PCM cap, 60s timeout).
pub fn extract_waveform_peaks(
    input_path: &Path,
    track_index: u32,
    bucket_count: usize,
) -> Result<Vec<f32>, MediaError> {
    extract_waveform_peaks_cancellable(input_path, track_index, bucket_count, None)
}

/// Cancellable variant of `extract_waveform_peaks`.
pub fn extract_waveform_peaks_cancellable(
    input_path: &Path,
    track_index: u32,
    bucket_count: usize,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<f32>, MediaError> {
    waveform_pass(input_path, track_index, bucket_count, cancel, &[], None)
}

const DISCARD_VIDEO_PACKETS: [&str; 7] = ["-map", "0:v:0?", "-c:v", "copy", "-f", "null", "-"];

fn large_preview_input(input: &Path) -> bool {
    fs::metadata(input).is_ok_and(|f| f.len() > 32 * 1024 * 1024)
}

fn waveform_pass(
    input_path: &Path,
    track_index: u32,
    bucket_count: usize,
    cancel: Option<&AtomicBool>,
    stem_args: &[String],
    mut progress: Option<waveform::Progress>,
) -> Result<Vec<f32>, MediaError> {
    if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
        return Err(MediaError::Cancelled);
    }
    let ffmpeg = locate_binary("ffmpeg").ok_or(MediaError::FfmpegNotFound)?;
    let buckets = bucket_count.clamp(16, 1024);

    let mut cmd = build_background_command(&ffmpeg, &[]);
    // One demux for the timeline and mixer, even on the first
    // open. Avoid creating a thread pool for each FFmpeg filter output.
    cmd.args(["-nostdin", "-filter_threads", "1", "-threads", "1"]);
    // Our MP4s describe the audio streams in their headers. Skip decoding
    // large video keyframes just to rediscover that information. Keep a
    // normal probe available for files with incomplete headers.
    let retry = progress.as_ref().filter(|p| p.use_mp4_header).cloned();
    if retry.is_some() {
        cmd.arg("-nofind_stream_info");
    }
    if stem_args.is_empty() {
        cmd.args(["-v", "error", "-nostats", "-i"]).arg(input_path);
    } else {
        cmd.args(stem_args);
    }
    // On a cold, interleaved recording, seeking over every video packet
    // starves the player of disk bandwidth. Read in file order so the OS
    // can serve the player's next range from its read-ahead cache. The null
    // muxer discards compressed packets without decoding or writing video.
    // Keep the normal probe/retry path for unusual MP4s.
    if retry.is_some() && large_preview_input(input_path) {
        cmd.args(DISCARD_VIDEO_PACKETS);
    }
    cmd.args([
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
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped());

    let mut child = cmd.spawn()?;
    let stdout = child.stdout.take().ok_or_else(|| {
        MediaError::InvalidInput("Failed to capture FFmpeg waveform stdout pipe".into())
    })?;
    let stderr_handle = child
        .stderr
        .take()
        .map(|s| std::thread::spawn(move || read_bounded(s, 64 * 1024)));

    // Stream PCM samples on a dedicated reader thread so the calling thread can enforce the
    // 60s timeout via `child.try_wait()` and kill a stalled FFmpeg process immediately.
    const MAX_CELLS: usize = 4096;
    const MAX_PCM_BYTES: usize = 128 * 1024 * 1024;
    let cap_reached = std::sync::Arc::new(AtomicBool::new(false));
    let cap_for_reader = std::sync::Arc::clone(&cap_reached);
    let pcm_handle = std::thread::spawn(move || {
        let mut reader = stdout;
        let mut cells: Vec<f32> = Vec::with_capacity(MAX_CELLS);
        let mut stride: usize = 1;
        let mut cur_max: f32 = 0.0;
        let mut cur_count: usize = 0;
        let mut leftover_byte: Option<u8> = None;
        let mut total_bytes: usize = 0;
        let mut buf = [0u8; 16384];

        let push_sample = |val: f32,
                           cells: &mut Vec<f32>,
                           stride: &mut usize,
                           cur_max: &mut f32,
                           cur_count: &mut usize| {
            *cur_max = cur_max.max(val);
            *cur_count += 1;
            if *cur_count >= *stride {
                cells.push(*cur_max);
                *cur_max = 0.0;
                *cur_count = 0;
                if cells.len() >= MAX_CELLS {
                    let mut merged = Vec::with_capacity(MAX_CELLS / 2);
                    for pair in cells.chunks(2) {
                        let p = if pair.len() == 2 {
                            pair[0].max(pair[1])
                        } else {
                            pair[0]
                        };
                        merged.push(p);
                    }
                    *cells = merged;
                    *stride = stride.saturating_mul(2);
                }
            }
        };

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    total_bytes = total_bytes.saturating_add(n);
                    let mut i = 0;
                    if let Some(prev) = leftover_byte.take() {
                        let val =
                            i16::from_le_bytes([prev, buf[0]]).unsigned_abs() as f32 / 32768.0;
                        push_sample(val, &mut cells, &mut stride, &mut cur_max, &mut cur_count);
                        i = 1;
                    }
                    while i + 1 < n {
                        let val = i16::from_le_bytes([buf[i], buf[i + 1]]).unsigned_abs() as f32
                            / 32768.0;
                        push_sample(val, &mut cells, &mut stride, &mut cur_max, &mut cur_count);
                        i += 2;
                    }
                    if i < n {
                        leftover_byte = Some(buf[i]);
                    }
                    if let Some(progress) = &mut progress {
                        progress.update(&cells, stride);
                    }
                    if total_bytes >= MAX_PCM_BYTES {
                        cap_for_reader.store(true, Ordering::Release);
                        break;
                    }
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        if cur_count > 0 {
            cells.push(cur_max);
        }
        cells
    });

    let start = Instant::now();
    let timeout = Duration::from_secs(60);
    let mut hit_cap = false;
    let mut timed_out = false;
    let mut cancelled = false;
    let status = loop {
        if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
            cancelled = true;
            let _ = child.kill();
            break child.wait()?;
        }
        if cap_reached.load(Ordering::Acquire) {
            hit_cap = true;
            let _ = child.kill();
            break child.wait()?;
        }
        if start.elapsed() >= timeout {
            timed_out = true;
            let _ = child.kill();
            break child.wait()?;
        }
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => std::thread::sleep(Duration::from_millis(25)),
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = pcm_handle.join();
                if let Some(h) = stderr_handle {
                    let _ = h.join();
                }
                return Err(MediaError::Io(e));
            }
        }
    };

    let cells = pcm_handle.join().unwrap_or_default();
    let stderr = stderr_handle
        .and_then(|h| h.join().ok())
        .unwrap_or_default();

    if cancelled {
        return Err(MediaError::Cancelled);
    }
    if timed_out {
        return Err(MediaError::TimedOut(timeout.as_secs()));
    }
    if let Some(mut probe) = retry.filter(|_| cells.is_empty()) {
        probe.use_mp4_header = false;
        return waveform_pass(
            input_path,
            track_index,
            buckets,
            cancel,
            stem_args,
            Some(probe),
        );
    }
    if hit_cap && !stem_args.is_empty() {
        // Never publish partial stem files if the waveform safety cap fired.
        return Err(MediaError::CommandFailed {
            status: -1,
            stderr: "Audio too long for a combined preview".into(),
        });
    }
    if !hit_cap && !status.success() {
        return Err(MediaError::CommandFailed {
            status: status.code().unwrap_or(-1),
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
        });
    }

    Ok(waveform_buckets(&cells, cells.len(), buckets))
}

fn waveform_buckets(cells: &[f32], cell_count: usize, buckets: usize) -> Vec<f32> {
    if cell_count == 0 {
        return vec![0.0; buckets];
    }
    let mut peaks = Vec::with_capacity(buckets);
    for b in 0..buckets {
        let s = (b * cell_count) / buckets;
        let e = (((b + 1) * cell_count) / buckets)
            .max(s + 1)
            .min(cell_count);
        if e > cells.len() {
            // Leave unread time blank. Zero would mean known silence.
            peaks.resize(buckets, -1.);
            break;
        }
        let mut max_amp = 0.0f32;
        for &val in &cells[s..e] {
            if val > max_amp {
                max_amp = val;
            }
        }
        peaks.push(max_amp.clamp(0.0, 1.0));
    }
    peaks
}

/// Generates a 5x4 hover-to-scrub sprite sheet JPEG for instant gallery previewing.
pub fn generate_hover_sprite_sheet(
    input_path: &Path,
    output_jpg: &Path,
    duration_ms: i64,
) -> Result<(), MediaError> {
    if let Some(parent) = output_jpg.parent() {
        fs::create_dir_all(parent)?;
    }
    let dur_secs = (duration_ms as f64 / 1000.0).max(0.2);
    let fps = (20.0 / dur_secs).clamp(0.001, 30.0);
    let args = vec![
        "-y".into(),
        "-v".into(),
        "error".into(),
        "-i".into(),
        input_path.to_string_lossy().into_owned(),
        "-vf".into(),
        format!("fps={fps:.5},scale=320:180:force_original_aspect_ratio=decrease,pad=320:180:(ow-iw)/2:(oh-ih)/2,tile=5x4"),
        "-frames:v".into(),
        "1".into(),
        "-q:v".into(),
        "5".into(),
        output_jpg.to_string_lossy().into_owned(),
    ];
    run_ffmpeg(&args)
}

/// Extracts a lossless PNG or WebP still frame at `timestamp_ms`.
/// Falls back to grabbing the final frame (`-sseof -0.1`) if `timestamp_ms` lands at/past EOF.
pub fn extract_frame_grab(
    input_path: &Path,
    timestamp_ms: i64,
    output_path: &Path,
) -> Result<(), MediaError> {
    extract_frame_grab_cancellable(input_path, timestamp_ms, output_path, None)
}

/// Cancellable variant of `extract_frame_grab`.
pub fn extract_frame_grab_cancellable(
    input_path: &Path,
    timestamp_ms: i64,
    output_path: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    grab_one_frame(input_path, timestamp_ms, output_path, &[], cancel)
}

/// Writes a small JPEG still (at most `max_width` wide) for the library grid, so the grid
/// shows pictures instead of keeping a video decoder open per clip. Works for any codec
/// FFmpeg can decode, even ones the app's web view cannot play.
pub fn extract_thumbnail_cancellable(
    input_path: &Path,
    timestamp_ms: i64,
    output_path: &Path,
    max_width: u32,
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    let max_width = max_width.clamp(64, 1920);
    let extra = [
        "-vf".to_string(),
        format!("scale=w='min({max_width},iw)':h=-2,format=yuvj420p"),
        "-q:v".to_string(),
        "5".to_string(),
    ];
    grab_one_frame(input_path, timestamp_ms, output_path, &extra, cancel)
}

fn grab_one_frame(
    input_path: &Path,
    timestamp_ms: i64,
    output_path: &Path,
    extra_output_args: &[String],
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
        return Err(MediaError::CommandFailed {
            status: -1,
            stderr: "Frame grab cancelled".into(),
        });
    }
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let ext = output_path
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("png");
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut tmp_os = output_path.as_os_str().to_os_string();
    tmp_os.push(format!(".{}.{}.tmp.{ext}", std::process::id(), seq));
    let tmp_path = PathBuf::from(tmp_os);

    struct FrameTempGuard(Option<PathBuf>);
    impl Drop for FrameTempGuard {
        fn drop(&mut self) {
            if let Some(p) = self.0.take() {
                let _ = fs::remove_file(p);
            }
        }
    }
    let mut tmp_guard = FrameTempGuard(Some(tmp_path.clone()));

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
    ];
    let mut args = args;
    args.extend(extra_output_args.iter().cloned());
    args.push(tmp_path.to_string_lossy().into_owned());
    let first_res = run_ffmpeg_cancellable(&args, Duration::from_secs(120), cancel);
    let first_wrote_frame = first_res.is_ok() && fs::metadata(&tmp_path).is_ok_and(|m| m.len() > 0);
    if !first_wrote_frame {
        if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Err(first_res.err().unwrap_or(MediaError::Cancelled));
        }
        let _ = fs::remove_file(&tmp_path);
        let mut eof_args: Vec<String> = vec![
            "-y".into(),
            "-v".into(),
            "error".into(),
            "-sseof".into(),
            "-0.1".into(),
            "-i".into(),
            input_path.to_string_lossy().into_owned(),
            "-frames:v".into(),
            "1".into(),
        ];
        eof_args.extend(extra_output_args.iter().cloned());
        eof_args.push(tmp_path.to_string_lossy().into_owned());
        run_ffmpeg_cancellable(&eof_args, Duration::from_secs(120), cancel)?;
        if !fs::metadata(&tmp_path).is_ok_and(|m| m.len() > 0) {
            return Err(MediaError::InvalidInput(
                "Frame grab produced no video frame.".into(),
            ));
        }
    }

    if fs::symlink_metadata(output_path).is_ok_and(|m| m.file_type().is_symlink()) {
        return Err(MediaError::InvalidInput(
            "Refusing to overwrite symlink frame grab destination.".into(),
        ));
    }
    if fs::rename(&tmp_path, output_path).is_err() {
        if fs::symlink_metadata(output_path).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(MediaError::InvalidInput(
                "Refusing to overwrite symlink frame grab destination.".into(),
            ));
        }
        let _ = fs::remove_file(output_path);
        fs::rename(&tmp_path, output_path)?;
    }
    tmp_guard.0 = None;
    Ok(())
}

fn clips_stream_copy_compatible(probes: &[Option<(ProbedClipInfo, StitchStreamSig)>]) -> bool {
    let Some(Some((first, first_sig))) = probes.first() else {
        return false;
    };
    if first.width <= 0 || first.height <= 0 {
        return false;
    }
    let first_fps = first.fps.round() as i64;
    probes.iter().all(|item| {
        let Some((p, sig)) = item else {
            return false;
        };
        p.codec == first.codec
            && p.is_hdr == first.is_hdr
            && p.width == first.width
            && p.height == first.height
            && sig.coded_width == first_sig.coded_width
            && sig.coded_height == first_sig.coded_height
            && sig.rotation == first_sig.rotation
            && sig.pix_fmt == first_sig.pix_fmt
            && (p.fps.round() as i64 - first_fps).abs() <= 1
            && p.tracks.len() == first.tracks.len()
            && sig.audio_codec_names == first_sig.audio_codec_names
            && p.tracks.iter().zip(first.tracks.iter()).all(|(a, b)| {
                a.codec == b.codec
                    && a.sample_rate_hz == b.sample_rate_hz
                    && a.channels == b.channels
            })
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MontageTransition {
    #[default]
    Cut,
    Crossfade,
}

#[derive(Debug, Clone)]
pub struct MontageInputSpec {
    pub path: PathBuf,
    pub trim_start_ms: Option<i64>,
    pub trim_end_ms: Option<i64>,
}

/// Builds FFmpeg args to stitch multiple clips into a single seamless montage `.mp4`/`.mkv`/`.mov`.
pub fn stitch_montage_clips(
    input_paths: &[PathBuf],
    output_path: &Path,
    work_dir: &Path,
) -> Result<(), MediaError> {
    stitch_montage_clips_cancellable(input_paths, output_path, work_dir, None)
}

/// Cancellable variant of `stitch_montage_clips` that honors an `AtomicBool` cancel flag so
/// update quiesce / app shutdown can abort long re-encodes promptly.
pub fn stitch_montage_clips_cancellable(
    input_paths: &[PathBuf],
    output_path: &Path,
    work_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    let specs: Vec<MontageInputSpec> = input_paths
        .iter()
        .map(|p| MontageInputSpec {
            path: p.clone(),
            trim_start_ms: None,
            trim_end_ms: None,
        })
        .collect();
    stitch_montage_with_options_cancellable(
        &specs,
        output_path,
        work_dir,
        MontageTransition::Cut,
        0,
        &[EncoderBackend::X264],
        &[VideoCodec::H264],
        cancel,
    )
}

/// Stitches ordered clips with optional per-clip light trims and Cut / Crossfade transitions,
/// using fast lossless stream-copy when untrimmed & stream-compatible, or GPU-accelerated
/// (with CPU fallback) normalized concat / xfade otherwise.
#[allow(clippy::too_many_arguments)]
pub fn stitch_montage_with_options_cancellable(
    specs: &[MontageInputSpec],
    output_path: &Path,
    work_dir: &Path,
    transition: MontageTransition,
    transition_ms: u32,
    available_backends: &[EncoderBackend],
    supported_codecs: &[VideoCodec],
    cancel: Option<&AtomicBool>,
) -> Result<(), MediaError> {
    if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
        return Err(MediaError::CommandFailed {
            status: -1,
            stderr: "Montage stitch cancelled".into(),
        });
    }
    if specs.len() < 2 {
        return Err(MediaError::InvalidInput(
            "Select at least 2 clips to stitch a montage.".into(),
        ));
    }
    for spec in specs {
        let s = spec.path.to_string_lossy();
        if s.contains('\n') || s.contains('\r') || s.contains('\0') {
            return Err(MediaError::InvalidInput(
                "Clip path contains unsupported control characters.".into(),
            ));
        }
    }

    fs::create_dir_all(work_dir)?;
    if let Some(parent) = output_path.parent() {
        fs::create_dir_all(parent)?;
    }

    let mut probes: Vec<Option<(ProbedClipInfo, StitchStreamSig)>> =
        Vec::with_capacity(specs.len());
    for spec in specs {
        if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
            return Err(MediaError::CommandFailed {
                status: -1,
                stderr: "Montage stitch cancelled".into(),
            });
        }
        probes.push(probe_clip_with_sig_cancellable(&spec.path, cancel).ok());
    }
    if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
        return Err(MediaError::CommandFailed {
            status: -1,
            stderr: "Montage stitch cancelled".into(),
        });
    }

    // Resolve each clip's effective trim window `(start_ms, duration_ms)`.
    let mut has_any_trim = false;
    let mut resolved_windows: Vec<(i64, i64)> = Vec::with_capacity(specs.len());
    for (spec, probe) in specs.iter().zip(probes.iter()) {
        let full_ms = probe
            .as_ref()
            .map(|(i, _)| i.duration_ms.max(200))
            .unwrap_or(5_000);
        let raw_start = spec.trim_start_ms.unwrap_or(0).max(0);
        let start_ms = raw_start.min(full_ms.saturating_sub(200).max(0));
        let end_ms = match spec.trim_end_ms {
            Some(e) if e > start_ms => e.min(full_ms).max(start_ms + 200),
            _ => full_ms,
        };
        let dur_ms = (end_ms - start_ms).max(200);
        if start_ms > 0 || end_ms < full_ms {
            has_any_trim = true;
        }
        resolved_windows.push((start_ms, dur_ms));
    }

    let total_ms: i64 = resolved_windows.iter().map(|(_, d)| *d).sum();
    let montage_timeout = encode_timeout_for(total_ms);

    // Fast lossless stream-copy path when no trims, no transitions, single/no audio track, and matching streams.
    let can_stream_copy = transition == MontageTransition::Cut
        && !has_any_trim
        && clips_stream_copy_compatible(&probes)
        && probes
            .iter()
            .all(|p| p.as_ref().is_some_and(|(i, _)| i.tracks.len() <= 1));

    if can_stream_copy {
        let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let manifest = work_dir.join(format!("montage_concat_{}_{}.txt", std::process::id(), seq));
        let mut lines = String::new();
        for spec in specs {
            let escaped = spec
                .path
                .to_string_lossy()
                .replace('\\', "/")
                .replace('\'', "'\\''");
            lines.push_str(&format!("file '{escaped}'\n"));
        }
        fs::write(&manifest, lines)?;

        let mut copy_args = vec![
            "-y".into(),
            "-v".into(),
            "error".into(),
            "-f".into(),
            "concat".into(),
            "-safe".into(),
            "0".into(),
            "-i".into(),
            manifest.to_string_lossy().into_owned(),
            "-map".into(),
            "0:v?".into(),
            "-map".into(),
            "0:a?".into(),
            "-c".into(),
            "copy".into(),
        ];
        if supports_mp4_faststart(output_path) {
            copy_args.extend(["-movflags".into(), "+faststart".into()]);
        }
        copy_args.push(output_path.to_string_lossy().into_owned());

        let copy_res = run_ffmpeg_cancellable(&copy_args, montage_timeout, cancel);
        let _ = fs::remove_file(&manifest);
        if copy_res.is_ok() {
            return Ok(());
        }
        if cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
            let _ = fs::remove_file(output_path);
            return copy_res;
        }
    }

    // Auto-orient output canvas: vertical 1080x1920 when the first clip is vertical, else 1920x1080.
    let is_vertical = probes
        .first()
        .and_then(|p| p.as_ref())
        .is_some_and(|(info, _)| info.height > info.width && info.width > 0);
    let (canvas_w, canvas_h) = if is_vertical {
        (1080, 1920)
    } else {
        (1920, 1080)
    };

    let any_has_audio = probes
        .iter()
        .any(|p| p.as_ref().is_some_and(|(i, _)| !i.tracks.is_empty()));

    let build_fc_args = |backend: EncoderBackend, codec: VideoCodec| -> Vec<String> {
        let mut fc_args: Vec<String> = vec!["-y".into(), "-v".into(), "error".into()];

        for (idx, (spec, &(start_ms, dur_ms))) in
            specs.iter().zip(resolved_windows.iter()).enumerate()
        {
            let full_ms = probes[idx]
                .as_ref()
                .map(|(i, _)| i.duration_ms.max(200))
                .unwrap_or(dur_ms);
            if start_ms > 0 {
                fc_args.extend(["-ss".into(), format!("{:.3}", start_ms as f64 / 1000.0)]);
            }
            if start_ms + dur_ms < full_ms {
                fc_args.extend(["-t".into(), format!("{:.3}", dur_ms as f64 / 1000.0)]);
            }
            fc_args.extend(["-i".into(), spec.path.to_string_lossy().into_owned()]);
        }

        let mut fc_parts = Vec::new();
        for (idx, (probe, &(_, dur_ms))) in probes.iter().zip(resolved_windows.iter()).enumerate() {
            let dur_secs = (dur_ms.max(200) as f64) / 1000.0;
            fc_parts.push(format!(
                "[{idx}:v:0]scale={canvas_w}:{canvas_h}:force_original_aspect_ratio=decrease,pad={canvas_w}:{canvas_h}:(ow-iw)/2:(oh-ih)/2,setsar=1,fps=60,format=yuv420p,settb=1/60,setpts=PTS-STARTPTS[v{idx}]"
            ));
            if any_has_audio {
                let track_count = probe.as_ref().map_or(0, |(i, _)| {
                    if i.tracks
                        .first()
                        .is_some_and(|t| t.role == AudioTrackRole::Mix)
                    {
                        1
                    } else {
                        i.tracks.len().min(8)
                    }
                });
                if track_count > 1 {
                    let ins: String = (0..track_count).map(|t| format!("[{idx}:a:{t}]")).collect();
                    fc_parts.push(format!(
                        "{ins}amix=inputs={track_count}:duration=longest:normalize=0,aresample=48000,aformat=channel_layouts=stereo,atrim=0:{dur_secs:.3},asetpts=PTS-STARTPTS[a{idx}]"
                    ));
                } else if track_count == 1 {
                    fc_parts.push(format!(
                        "[{idx}:a:0]aresample=48000,aformat=channel_layouts=stereo,atrim=0:{dur_secs:.3},asetpts=PTS-STARTPTS[a{idx}]"
                    ));
                } else {
                    fc_parts.push(format!(
                        "anullsrc=r=48000:cl=stereo,atrim=0:{dur_secs:.3},asetpts=PTS-STARTPTS[a{idx}]"
                    ));
                }
            }
        }

        let req_fade_s = (f64::from(transition_ms.clamp(100, 1500)) / 1000.0).min(1.5);
        let use_crossfade = transition == MontageTransition::Crossfade && transition_ms > 0;

        if use_crossfade {
            let mut cur_v = "[v0]".to_string();
            let mut cur_a = "[a0]".to_string();
            let mut acc_dur = (resolved_windows[0].1.max(200) as f64) / 1000.0;

            for (idx, &(_, next_dur_ms)) in resolved_windows.iter().enumerate().skip(1) {
                let next_dur = (next_dur_ms.max(200) as f64) / 1000.0;
                let fade_s = req_fade_s.min(acc_dur * 0.4).min(next_dur * 0.4).max(0.05);
                let offset = (acc_dur - fade_s).max(0.0);
                let next_v = if idx + 1 == specs.len() {
                    "[vout]".to_string()
                } else {
                    format!("[vx{idx}]")
                };
                fc_parts.push(format!(
                    "{cur_v}[v{idx}]xfade=transition=fade:duration={fade_s:.3}:offset={offset:.3}{next_v}"
                ));
                cur_v = next_v;
                if any_has_audio {
                    let next_a = if idx + 1 == specs.len() {
                        "[aout]".to_string()
                    } else {
                        format!("[ax{idx}]")
                    };
                    fc_parts.push(format!(
                        "{cur_a}[a{idx}]acrossfade=d={fade_s:.3}:c1=tri:c2=tri{next_a}"
                    ));
                    cur_a = next_a;
                }
                acc_dur = (offset + next_dur).max(0.2);
            }
        } else {
            let mut concat_inputs = String::new();
            for idx in 0..specs.len() {
                concat_inputs.push_str(&format!("[v{idx}]"));
                if any_has_audio {
                    concat_inputs.push_str(&format!("[a{idx}]"));
                }
            }
            let a_flag = if any_has_audio { 1 } else { 0 };
            let out_labels = if any_has_audio {
                "[vout][aout]"
            } else {
                "[vout]"
            };
            fc_parts.push(format!(
                "{concat_inputs}concat=n={}:v=1:a={a_flag}{out_labels}",
                specs.len()
            ));
        }

        fc_args.extend(["-filter_complex".into(), fc_parts.join(";")]);
        fc_args.extend(["-map".into(), "[vout]".into()]);
        if any_has_audio {
            fc_args.extend(["-map".into(), "[aout]".into()]);
        } else {
            fc_args.push("-an".into());
        }
        fc_args.extend([
            "-c:v".into(),
            ffmpeg_video_encoder_name(backend, codec).into(),
        ]);
        fc_args.extend(encoder_quality_args(backend, codec, 21, false));
        if any_has_audio {
            fc_args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        }
        if supports_mp4_faststart(output_path) {
            fc_args.extend(["-movflags".into(), "+faststart".into()]);
        }
        fc_args.push(output_path.to_string_lossy().into_owned());
        fc_args
    };

    let (preferred_backend, preferred_codec) = choose_export_encoder(
        ExportPreset::LosslessSmartCut,
        available_backends,
        supported_codecs,
    );
    let primary_args = build_fc_args(preferred_backend, preferred_codec);
    let res = run_ffmpeg_cancellable(&primary_args, montage_timeout, cancel);
    let final_res = if res.is_err()
        && preferred_backend != EncoderBackend::X264
        && !cancel.is_some_and(|f| f.load(Ordering::Acquire))
    {
        let _ = fs::remove_file(output_path);
        let fallback_args = build_fc_args(EncoderBackend::X264, VideoCodec::H264);
        run_ffmpeg_cancellable(&fallback_args, montage_timeout, cancel)
    } else {
        res
    };
    if final_res.is_err() && cancel.is_some_and(|f| f.load(Ordering::Acquire)) {
        let _ = fs::remove_file(output_path);
    }
    final_res
}

fn sanitize_srt_text(raw: &str) -> String {
    let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
    normalized
        .lines()
        .map(|line| {
            let cleaned: String = line
                .chars()
                .filter(|&c| !c.is_control())
                .map(|c| match c {
                    '{' => '(',
                    '}' => ')',
                    '<' => '[',
                    '>' => ']',
                    '\\' => '/',
                    other => other,
                })
                .collect();
            cleaned.trim().to_string()
        })
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

/// Generates an `.srt` subtitle file from editable caption segments remapped onto kept post-cut
/// intervals (`compute_kept_intervals_rel`) so captions stay synchronized and monotonically ordered
/// even across overlapping segments and middle cuts.
pub fn render_srt_for_intervals(
    segments: &[CaptionSegment],
    trim_start_ms: i64,
    kept_rel: &[(i64, i64)],
) -> String {
    let trim_start = trim_start_ms.max(0);
    let mut cues: Vec<(i64, i64, String)> = Vec::new();

    for seg in segments {
        let text = sanitize_srt_text(&seg.text);
        if text.is_empty() {
            continue;
        }
        let seg_start_rel = seg.start_ms.saturating_sub(trim_start);
        let seg_end_rel = seg.end_ms.saturating_sub(trim_start);
        if seg_end_rel <= 0 || seg_end_rel <= seg_start_rel {
            continue;
        }

        let mut output_cursor_ms = 0i64;
        for &(k_start, k_end) in kept_rel {
            let k_dur = k_end.saturating_sub(k_start).max(0);
            let ov_start = seg_start_rel.max(k_start);
            let ov_end = seg_end_rel.min(k_end);
            if ov_end > ov_start {
                let mapped_start =
                    output_cursor_ms.saturating_add(ov_start.saturating_sub(k_start));
                let mapped_end = output_cursor_ms.saturating_add(ov_end.saturating_sub(k_start));
                if mapped_end > mapped_start {
                    cues.push((mapped_start, mapped_end, text.clone()));
                }
            }
            output_cursor_ms = output_cursor_ms.saturating_add(k_dur);
        }
    }

    cues.sort_by_key(|(start, end, _)| (*start, *end));

    let mut out = String::new();
    for (idx, (mapped_start, mapped_end, text)) in cues.into_iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_srt_ts(mapped_start),
            format_srt_ts(mapped_end),
            text
        ));
    }
    out
}

/// Generates an `.srt` subtitle file from editable caption segments for FFmpeg burn-in.
/// Optionally shifts timestamps backward by `trim_start_ms` when trimming a clip before burn-in.
pub fn render_srt_shifted(segments: &[CaptionSegment], trim_start_ms: i64) -> String {
    let trim_start = trim_start_ms.max(0);
    let mut cues: Vec<(i64, i64, String)> = Vec::new();
    for seg in segments {
        let text = sanitize_srt_text(&seg.text);
        if text.is_empty() {
            continue;
        }
        let end_ms = seg.end_ms.saturating_sub(trim_start);
        if end_ms <= 0 {
            continue;
        }
        let start_ms = seg.start_ms.saturating_sub(trim_start).max(0);
        if end_ms <= start_ms {
            continue;
        }
        cues.push((start_ms, end_ms, text));
    }
    cues.sort_by_key(|(start, end, _)| (*start, *end));
    let mut out = String::new();
    for (idx, (start_ms, end_ms, text)) in cues.into_iter().enumerate() {
        out.push_str(&format!(
            "{}\n{} --> {}\n{}\n\n",
            idx + 1,
            format_srt_ts(start_ms),
            format_srt_ts(end_ms),
            text
        ));
    }
    out
}

/// Generates an `.srt` subtitle file from editable caption segments for FFmpeg burn-in.
pub fn render_srt(segments: &[CaptionSegment]) -> String {
    render_srt_shifted(segments, 0)
}

fn format_srt_ts(ms: i64) -> String {
    let clamped = ms.max(0);
    let hrs = clamped / 3_600_000;
    let mins = (clamped % 3_600_000) / 60_000;
    let secs = (clamped % 60_000) / 1_000;
    let millis = clamped % 1_000;
    format!("{hrs:02}:{mins:02}:{secs:02},{millis:03}")
}

fn format_ass_ts(ms: i64) -> String {
    let clamped = ms.max(0);
    let hrs = clamped / 3_600_000;
    let mins = (clamped % 3_600_000) / 60_000;
    let secs = (clamped % 60_000) / 1_000;
    let centis = (clamped % 1_000) / 10;
    format!("{hrs}:{mins:02}:{secs:02}.{centis:02}")
}

fn sanitize_ass_word(raw: &str) -> String {
    raw.chars()
        .filter(|&c| !c.is_control() && !matches!(c, '{' | '}' | '\\'))
        .collect::<String>()
        .trim()
        .to_string()
}

fn segment_words_with_fallback(seg: &CaptionSegment) -> Vec<CaptionWord> {
    let explicit: Vec<CaptionWord> = seg
        .words
        .iter()
        .filter_map(|w| {
            let text = sanitize_ass_word(&w.text);
            if text.is_empty() || w.end_ms <= w.start_ms {
                return None;
            }
            Some(CaptionWord {
                text,
                start_ms: w.start_ms.clamp(seg.start_ms, seg.end_ms),
                end_ms: w.end_ms.clamp(seg.start_ms, seg.end_ms),
            })
        })
        .filter(|w| w.end_ms > w.start_ms)
        .collect();
    if !explicit.is_empty() {
        return explicit;
    }
    let clean = sanitize_srt_text(&seg.text);
    let parts: Vec<String> = clean
        .split_whitespace()
        .map(sanitize_ass_word)
        .filter(|w| !w.is_empty())
        .collect();
    if parts.is_empty() || seg.end_ms <= seg.start_ms {
        return Vec::new();
    }
    let total_chars: usize = parts.iter().map(|w| w.chars().count().max(1)).sum();
    let total_dur = seg.end_ms.saturating_sub(seg.start_ms).max(1);
    let mut out = Vec::with_capacity(parts.len());
    let mut acc_chars = 0usize;
    for (idx, word) in parts.into_iter().enumerate() {
        let weight = word.chars().count().max(1);
        let w_start = seg
            .start_ms
            .saturating_add((total_dur * acc_chars as i64) / total_chars.max(1) as i64);
        acc_chars += weight;
        let w_end = if idx + 1 == out.capacity() {
            seg.end_ms
        } else {
            seg.start_ms
                .saturating_add((total_dur * acc_chars as i64) / total_chars.max(1) as i64)
        };
        out.push(CaptionWord {
            text: word,
            start_ms: w_start,
            end_ms: w_end.max(w_start + 10).min(seg.end_ms),
        });
    }
    out
}

/// Renders an Advanced SubStation Alpha (`.ass`) subtitle script with word-by-word active-word
/// styling (`Highlight`, `Pop`, or `Pill`) synchronized across trims and middle cuts.
#[allow(clippy::too_many_arguments)]
pub fn render_ass_for_intervals(
    segments: &[CaptionSegment],
    trim_start_ms: i64,
    kept_rel: Option<&[(i64, i64)]>,
    style: CaptionStyle,
    font_name: &str,
    bold: bool,
    font_size_base: u32,
) -> String {
    let safe_font = {
        let s = sanitize_font_family_for_ass(font_name);
        if s.is_empty() {
            "Arial".to_string()
        } else {
            s
        }
    };
    let trim_start = trim_start_ms.max(0);
    // Scale relative to a 1920x1080 virtual canvas so libass renders crisp proportions across all resolutions.
    let font_size = ((font_size_base.clamp(16, 36) as f64) * 2.8).round() as u32;
    let bold_flag = if bold { -1 } else { 0 };

    let mut events: Vec<(i64, i64, String)> = Vec::new();

    for seg in segments {
        if seg.end_ms <= seg.start_ms {
            continue;
        }
        let words = segment_words_with_fallback(seg);
        if words.is_empty() {
            continue;
        }
        let seg_start_rel = seg.start_ms.saturating_sub(trim_start);
        let seg_end_rel = seg.end_ms.saturating_sub(trim_start);
        if seg_end_rel <= 0 || seg_end_rel <= seg_start_rel {
            continue;
        }

        // Collect mapped (output_start_ms, output_end_ms, mapped_words) slices for this segment.
        let mut mapped_slices: Vec<(i64, i64, Vec<CaptionWord>)> = Vec::new();
        if let Some(intervals) = kept_rel {
            let mut output_cursor_ms = 0i64;
            for &(k_start, k_end) in intervals {
                let k_dur = k_end.saturating_sub(k_start).max(0);
                let ov_start = seg_start_rel.max(k_start);
                let ov_end = seg_end_rel.min(k_end);
                if ov_end > ov_start {
                    let mapped_s =
                        output_cursor_ms.saturating_add(ov_start.saturating_sub(k_start));
                    let mapped_e = output_cursor_ms.saturating_add(ov_end.saturating_sub(k_start));
                    if mapped_e > mapped_s {
                        let slice_words: Vec<CaptionWord> = words
                            .iter()
                            .filter_map(|w| {
                                let ws_rel = w.start_ms.saturating_sub(trim_start).max(ov_start);
                                let we_rel = w.end_ms.saturating_sub(trim_start).min(ov_end);
                                if we_rel <= ws_rel {
                                    return None;
                                }
                                let ms_s =
                                    output_cursor_ms.saturating_add(ws_rel.saturating_sub(k_start));
                                let ms_e =
                                    output_cursor_ms.saturating_add(we_rel.saturating_sub(k_start));
                                if ms_e > ms_s {
                                    Some(CaptionWord {
                                        text: w.text.clone(),
                                        start_ms: ms_s,
                                        end_ms: ms_e,
                                    })
                                } else {
                                    None
                                }
                            })
                            .collect();
                        if !slice_words.is_empty() {
                            mapped_slices.push((mapped_s, mapped_e, slice_words));
                        }
                    }
                }
                output_cursor_ms = output_cursor_ms.saturating_add(k_dur);
            }
        } else {
            let mapped_s = seg_start_rel.max(0);
            let mapped_e = seg_end_rel;
            let slice_words: Vec<CaptionWord> = words
                .iter()
                .filter_map(|w| {
                    let ms_s = w.start_ms.saturating_sub(trim_start).max(mapped_s);
                    let ms_e = w.end_ms.saturating_sub(trim_start).min(mapped_e);
                    if ms_e > ms_s {
                        Some(CaptionWord {
                            text: w.text.clone(),
                            start_ms: ms_s,
                            end_ms: ms_e,
                        })
                    } else {
                        None
                    }
                })
                .collect();
            if !slice_words.is_empty() {
                mapped_slices.push((mapped_s, mapped_e, slice_words));
            }
        }

        for (slice_start, slice_end, slice_words) in mapped_slices {
            if style == CaptionStyle::Classic {
                let line = slice_words
                    .iter()
                    .map(|w| w.text.as_str())
                    .collect::<Vec<_>>()
                    .join(" ");
                events.push((slice_start, slice_end, line));
                continue;
            }
            for idx in 0..slice_words.len() {
                let ev_start = if idx == 0 {
                    slice_start
                } else {
                    slice_words[idx].start_ms.max(slice_start)
                };
                let ev_end = if idx + 1 < slice_words.len() {
                    slice_words[idx + 1]
                        .start_ms
                        .max(slice_words[idx].end_ms)
                        .min(slice_end)
                } else {
                    slice_end
                };
                if ev_end <= ev_start {
                    continue;
                }
                let mut line = String::new();
                for (w_idx, w) in slice_words.iter().enumerate() {
                    if w_idx > 0 {
                        line.push(' ');
                    }
                    if w_idx == idx {
                        match style {
                            CaptionStyle::Highlight => {
                                line.push_str(r"{\c&H004DE1FF&\b1}");
                                line.push_str(&w.text);
                                line.push_str(r"{\r}");
                            }
                            CaptionStyle::Pop => {
                                line.push_str(r"{\c&H004DE1FF&\fscx114\fscy114\b1}");
                                line.push_str(&w.text);
                                line.push_str(r"{\r}");
                            }
                            CaptionStyle::Pill => {
                                line.push_str(
                                    r"{\c&H00121212&\3c&H004DE1FF&\4c&H004DE1FF&\bord7\shad0\b1}",
                                );
                                line.push_str(&w.text);
                                line.push_str(r"{\r}");
                            }
                            CaptionStyle::Classic => {
                                line.push_str(&w.text);
                            }
                        }
                    } else if w_idx < idx {
                        line.push_str(r"{\c&H00DCDCDC&}");
                        line.push_str(&w.text);
                        line.push_str(r"{\r}");
                    } else {
                        line.push_str(&w.text);
                    }
                }
                events.push((ev_start, ev_end, line));
            }
        }
    }

    if events.is_empty() {
        return String::new();
    }
    events.sort_by_key(|(s, e, _)| (*s, *e));

    let mut out = format!(
        "[Script Info]\nScriptType: v4.00+\nPlayResX: 1920\nPlayResY: 1080\nWrapStyle: 0\nScaledBorderAndShadow: yes\n\n\
         [V4+ Styles]\nFormat: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding\n\
         Style: Default,{safe_font},{font_size},&H00FFFFFF,&H004DE1FF,&H00101010,&H80000000,{bold_flag},0,0,0,100,100,0,0,1,4.5,1.5,2,80,80,68,1\n\n\
         [Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n"
    );
    for (start_ms, end_ms, text) in events {
        out.push_str(&format!(
            "Dialogue: 0,{},{},Default,,0,0,0,,{}\n",
            format_ass_ts(start_ms),
            format_ass_ts(end_ms),
            text
        ));
    }
    out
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
    use truongclips_core::TrackEditSettings;

    #[test]
    fn replay_progress_waits_for_cpu_while_stalled_exports_time_out() {
        use std::sync::{atomic::AtomicU64, Arc};

        // A child test process stands in for a background writer that
        // receives no CPU time before its first timestamp.
        const CHILD: &str = "TC_TEST_DELAYED_WRITER";
        if let Some(mode) = std::env::var_os(CHILD) {
            std::thread::sleep(if mode == "stall" {
                Duration::from_secs(10)
            } else {
                Duration::from_millis(250)
            });
            println!("\nout_time_us=1234000\nout_time_us=990000");
            return;
        }
        let run = |watch: ProgressWatch, cancel: Option<&AtomicBool>| {
            let mut cmd = hidden_command(&std::env::current_exe().unwrap());
            let mode = if watch.stall_limit.is_some() {
                "stall"
            } else {
                "delay"
            };
            cmd.env(CHILD, mode).args([
                "--exact",
                "ffmpeg::tests::replay_progress_waits_for_cpu_while_stalled_exports_time_out",
                "--nocapture",
            ]);
            run_command_cancellable_with_stderr::<fn(&str)>(
                cmd,
                Duration::from_secs(20),
                cancel,
                0,
                0,
                None,
                Some(watch),
            )
        };
        let ms = Arc::new(AtomicU64::new(0));
        let writer = Arc::clone(&ms);
        let replay = ProgressWatch::replay(Arc::new(move |t| writer.store(t, Ordering::Relaxed)));
        assert!(replay.stall_limit.is_none());
        assert!(run(replay, None).unwrap().0.success());
        assert_eq!(ms.load(Ordering::Relaxed), 1234);
        let mut export = ProgressWatch::export(None);
        assert_eq!(export.stall_limit, Some(Duration::from_secs(90)));
        export.stall_limit = Some(Duration::from_millis(50));
        assert!(matches!(run(export, None), Err(MediaError::TimedOut(_))));
        assert!(matches!(
            run(
                ProgressWatch::replay(Arc::new(|_| {})),
                Some(&AtomicBool::new(true))
            ),
            Err(MediaError::Cancelled)
        ));
    }

    #[test]
    fn oversized_discord_retry_reduces_video_rates_but_keeps_audio() {
        let mut plan = ExportPlan {
            target_video_kbps: Some(1100),
            selected_encoder: "libx264".into(),
            args: [
                "-b:v", "1100k", "-maxrate", "1100k", "-bufsize", "1100k", "-b:a", "96k",
            ]
            .map(String::from)
            .into(),
        };
        plan.reduce_discord_bitrate(10_000_000, 11_000_000);
        assert_eq!(plan.target_video_kbps, Some(900));
        assert_eq!(
            plan.args,
            ["-b:v", "900k", "-maxrate", "900k", "-bufsize", "900k", "-b:a", "96k"]
        );
    }

    #[test]
    fn discord_bitrate_calculator_fits_target_budget() {
        let kbps = calculate_target_video_kbps(30.0, 10, 96);
        // 10 MB over 30s ≈ 2,450 kbps total after the reserve, minus 96k audio
        assert!((2200..=2400).contains(&kbps));
        // A five-minute clip still fits 10 MB: 300 s × (video + 64k audio) stays under the budget.
        let audio = discord_audio_kbps(300.0, 10);
        assert_eq!(audio, 64);
        let video = calculate_target_video_kbps(300.0, 10, audio);
        assert!(f64::from(video + audio) * 300.0 / 8.0 < 10_000_000.0 / 1000.0);
    }

    #[test]
    #[ignore = "requires FFmpeg with zscale and x264"]
    fn discord_exports_both_hdr_curves_and_leaves_sdr_alone() {
        let root = std::env::temp_dir().join(format!("tc-color-{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let timeout = Duration::from_secs(15);
        // A camera clip is already SDR. Tone-map the gameplay before
        // compositing, and make sure a subsequent overlay retains the tags.
        let camera = root.join("sdr-camera.mp4");
        run_ffmpeg_cancellable(
            &[
                "-v".into(),
                "error".into(),
                "-y".into(),
                "-f".into(),
                "lavfi".into(),
                "-i".into(),
                "color=red:s=640x360:r=30:d=1".into(),
                "-c:v".into(),
                "libx264".into(),
                "-threads:v".into(),
                "1".into(),
                camera.to_string_lossy().into_owned(),
            ],
            timeout,
            None,
        )
        .unwrap();
        let layer = CameraSource {
            path: camera,
            offset_ms: -125,
            duration_ms: 1000,
        };
        for curve in ["smpte2084", "arib-std-b67", "bt709"] {
            let hdr = curve != "bt709";
            let input = root.join(format!("{curve}.mkv"));
            let output = root.join(format!("{curve}.mp4"));
            let primaries = if hdr { "bt2020" } else { "bt709" };
            let matrix = if hdr { "bt2020nc" } else { "bt709" };
            let src=format!("testsrc2=s=192x112:r=10,format=yuv420p10le,setparams=color_primaries={primaries}:color_trc={curve}:colorspace={matrix}");
            run_ffmpeg_cancellable(
                &[
                    "-v".into(),
                    "error".into(),
                    "-y".into(),
                    "-f".into(),
                    "lavfi".into(),
                    "-i".into(),
                    src,
                    "-frames:v".into(),
                    "6".into(),
                    "-c:v".into(),
                    "ffv1".into(),
                    input.to_string_lossy().into_owned(),
                ],
                timeout,
                None,
            )
            .unwrap();
            let clip = probe_clip(&input).unwrap();
            assert_eq!(clip.is_hdr, hdr);
            let edit = ClipEditPayload {
                hdr_to_sdr: clip.is_hdr,
                ..Default::default()
            };
            let plan = build_export_plan(
                &input,
                &output,
                600,
                0,
                &edit,
                ExportPreset::Discord10Mb,
                &[EncoderBackend::X264],
                &[VideoCodec::H264],
                true,
                None,
                false,
            );
            assert_eq!(plan.args.join(" ").contains("tonemap="), hdr);
            run_export_background(&plan.args, timeout, None).unwrap();
            let result = probe_clip(&output).unwrap();
            assert!(!result.is_hdr);
            assert!(result.duration_ms >= 500);
            let report = hidden_command(&locate_binary("ffprobe").unwrap())
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=color_transfer,pix_fmt",
                ])
                .arg(&output)
                .output()
                .unwrap();
            let tags = String::from_utf8_lossy(&report.stdout);
            assert!(
                tags.contains("pix_fmt=yuv420p") && tags.contains("color_transfer=bt709"),
                "{tags}"
            );
            let layered = root.join(format!("{curve}-facecam.mp4"));
            let composited = ClipEditPayload {
                crop: truongclips_core::CropSettings {
                    preset: CropPreset::Custom,
                    x: 0.125,
                    y: 0.125,
                    width: 0.75,
                    height: 0.75,
                    zoom: 1.0,
                },
                facecam: Some(truongclips_core::facecam::FacecamEdit {
                    x: 0.,
                    y: 0.,
                    width: 0.5,
                    ..Default::default()
                }),
                ..edit
            };
            let plan = build_export_plan_with_facecam(
                &input,
                &layered,
                600,
                0,
                &composited,
                ExportPreset::Discord10Mb,
                &[EncoderBackend::X264],
                &[VideoCodec::H264],
                true,
                None,
                None,
                false,
                Some(&layer),
            );
            let command = plan.args.join(" ");
            assert_eq!(command.matches(HDR_SDR_FILTER).count(), usize::from(hdr));
            if hdr {
                assert!(command.find("tonemap=").unwrap() < command.find("overlay=").unwrap());
            }
            run_export_background(&plan.args, timeout, None).unwrap();
            let result = probe_clip(&layered).unwrap();
            assert!(!result.is_hdr);
            assert_eq!((result.width, result.height), (144, 84));
            let tags = hidden_command(&locate_binary("ffprobe").unwrap())
                .args([
                    "-v",
                    "error",
                    "-show_entries",
                    "stream=color_transfer,pix_fmt",
                ])
                .arg(&layered)
                .output()
                .unwrap();
            let tags = String::from_utf8_lossy(&tags.stdout);
            assert!(
                tags.contains("pix_fmt=yuv420p") && tags.contains("color_transfer=bt709"),
                "{curve} {tags}"
            );
            let rgb = hidden_command(&locate_binary("ffmpeg").unwrap())
                .args(["-v", "error", "-i"])
                .arg(&layered)
                .args([
                    "-frames:v",
                    "1",
                    "-pix_fmt",
                    "rgb24",
                    "-f",
                    "rawvideo",
                    "pipe:1",
                ])
                .output()
                .unwrap();
            assert_eq!(rgb.stdout.len(), 144 * 84 * 3);
            let i = (12 * 144 + 12) * 3;
            let pixel = &rgb.stdout[i..i + 3];
            assert!(
                pixel[0] > 220 && pixel[1] < 40 && pixel[2] < 40,
                "{curve} {pixel:?}"
            );
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn export_plan_uses_h264_for_discord_and_applies_tonemapping() {
        let mut edit = ClipEditPayload {
            hdr_to_sdr: true,
            ..Default::default()
        };
        edit.crop.preset = CropPreset::Vertical9x16Center;
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            30_000,
            2,
            &edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::Nvenc],
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            true,
            None,
            false,
        );
        assert_eq!(plan.selected_encoder, "h264_nvenc");
        let target = format!("{}k", plan.target_video_kbps.unwrap());
        for opt in ["-b:v", "-maxrate", "-bufsize"] {
            assert!(plan
                .args
                .windows(2)
                .any(|pair| pair[0] == opt && pair[1] == target));
        }
        assert!(plan
            .args
            .iter()
            .any(|a| a.contains("tonemap=tonemap=hable")));
        assert!(plan.args.iter().any(|a| a == "-map_metadata"));
    }

    #[test]
    fn nvenc_original_quality_uses_cq_not_crf() {
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            10_000,
            1,
            &ClipEditPayload::default(),
            ExportPreset::OriginalQuality,
            &[EncoderBackend::Nvenc],
            &[VideoCodec::Hevc, VideoCodec::H264],
            false,
            None,
            false,
        );
        assert_eq!(plan.selected_encoder, "hevc_nvenc");
        assert!(plan.args.iter().any(|a| a == "-cq"));
        assert!(!plan.args.iter().any(|a| a == "-crf"));
    }

    #[test]
    fn all_muted_tracks_emit_an_flag() {
        let edit = ClipEditPayload {
            tracks: vec![TrackEditSettings {
                track_index: 0,
                muted: true,
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            10_000,
            1,
            &edit,
            ExportPreset::OriginalQuality,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(plan.args.iter().any(|a| a == "-an"));
    }

    #[test]
    fn middle_cuts_generate_trim_and_concat_filter_complex() {
        let edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: Some(10_000),
            middle_cuts: vec![TimeRangeMs {
                start_ms: 3_000,
                end_ms: 6_000,
            }],
            ..Default::default()
        };
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            10_000,
            1,
            &edit,
            ExportPreset::OriginalQuality,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(plan.args.iter().any(|a| a.contains("concat=n=2:v=1:a=1")));
    }

    #[test]
    fn video_only_clip_omits_audio_streams_even_with_middle_cuts_and_stale_track_edits() {
        let edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: Some(10_000),
            middle_cuts: vec![TimeRangeMs {
                start_ms: 2_000,
                end_ms: 4_000,
            }],
            tracks: vec![TrackEditSettings {
                track_index: 0,
                volume: 1.0,
                muted: false,
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = build_export_plan(
            Path::new("video_only.mp4"),
            Path::new("out.mp4"),
            10_000,
            0,
            &edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(plan.args.iter().any(|a| a == "-an"));
        assert!(plan.args.iter().any(|a| a.contains("concat=n=2:v=1:a=0")));
        assert!(!plan.args.iter().any(|a| a.contains("[0:a:")));
    }

    #[test]
    fn audio_exports_and_keyframe_copy_bound_duration_when_middle_cuts_present() {
        let edit = ClipEditPayload {
            trim_start_ms: 1_000,
            trim_end_ms: Some(9_000),
            middle_cuts: vec![TimeRangeMs {
                start_ms: 3_000,
                end_ms: 5_000,
            }],
            ..Default::default()
        };
        let mp3_plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp3"),
            10_000,
            1,
            &edit,
            ExportPreset::AudioMp3,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(mp3_plan
            .args
            .iter()
            .any(|a| a.contains("concat=n=2:v=0:a=1[acat]")));

        let copy_plan = build_export_plan(
            Path::new("in.mkv"),
            Path::new("out.mkv"),
            10_000,
            1,
            &edit,
            ExportPreset::LosslessKeyframeCopy,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(copy_plan.args.iter().any(|a| a == "-t"));
        assert!(!copy_plan.args.iter().any(|a| a == "-movflags"));
    }

    #[test]
    fn srt_renderer_formats_and_shifts_timestamps() {
        let srt = render_srt_shifted(
            &[CaptionSegment {
                id: 1,
                start_ms: 5_250,
                end_ms: 10_430,
                text: "Nice shot!".into(),
                words: Vec::new(),
            }],
            4_000,
        );
        assert!(srt.contains("00:00:01,250 --> 00:00:06,430"));
        assert!(srt.contains("Nice shot!"));
    }

    #[test]
    fn middle_cuts_with_audio_edits_use_asplit_and_post_concat_mastering() {
        let edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: Some(10_000),
            middle_cuts: vec![TimeRangeMs {
                start_ms: 3_000,
                end_ms: 6_000,
            }],
            auto_normalize_lufs: Some(-14.0),
            tracks: vec![TrackEditSettings {
                track_index: 0,
                volume: 0.8,
                muted: false,
                fade_out_ms: 500,
                ..Default::default()
            }],
            ..Default::default()
        };
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            10_000,
            1,
            &edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        let fc = plan
            .args
            .iter()
            .find(|a| a.contains("asplit=2[aout_0][aout_1]"))
            .expect("must split [aout] across kept intervals");
        assert!(fc.contains("[aout_0]atrim="));
        assert!(fc.contains("[aout_1]atrim="));
        assert!(fc.contains("[acat]afade=t=out:st=6.500:d=0.500,loudnorm="));
    }

    #[test]
    fn escape_filter_path_handles_apostrophes_and_control_chars() {
        #[cfg(target_os = "windows")]
        {
            let escaped = escape_ffmpeg_filter_path(Path::new("C:\\Users\\O'Brien\\burn\n_1.srt"));
            assert_eq!(escaped, r"C\:/Users/O'\\\''Brien/burn_1.srt");
        }
        #[cfg(not(target_os = "windows"))]
        {
            let escaped =
                escape_ffmpeg_filter_path(Path::new("/Users/O'Brien/clip:1\\burn\n_1.srt"));
            assert_eq!(escaped, r"/Users/O'\\\''Brien/clip\:1\\burn_1.srt");
        }
        let amf_av1 = encoder_quality_args(EncoderBackend::Amf, VideoCodec::Av1, 22, true);
        assert!(amf_av1.contains(&"qvbr".to_string()));
        assert!(amf_av1.contains(&"-qvbr_quality_level".to_string()));
    }

    #[test]
    fn atomic_swap_rejects_corrupt_replacement_and_missing_ffprobe() {
        let dir = tempdir().expect("tempdir");
        let orig = dir.path().join("clip.mp4");
        let next = dir.path().join("clip.tmp.mp4");
        fs::write(&orig, b"original-good-bytes").expect("write orig");
        fs::write(&next, b"not-a-valid-mp4-file").expect("write next");

        let err = atomic_write_verify_swap(&orig, &next);
        assert!(
            err.is_err(),
            "corrupt or unverified replacement must be rejected"
        );
        assert_eq!(fs::read(&orig).expect("read"), b"original-good-bytes");
        assert!(!next.exists(), "temp file must be cleaned up on rejection");
    }

    #[test]
    fn render_srt_for_intervals_sorts_overlapping_cues_and_neutralizes_markup() {
        let segs = vec![
            CaptionSegment {
                id: 1,
                start_ms: 1_000,
                end_ms: 8_000,
                text: "{\\fs200}<b>Span</b> --> cue\0".into(),
                words: Vec::new(),
            },
            CaptionSegment {
                id: 2,
                start_ms: 2_000,
                end_ms: 3_000,
                text: "Inner cue".into(),
                words: Vec::new(),
            },
        ];
        // Cut 4s..6s out of 0..10s -> kept intervals: (0, 4000), (6000, 10000)
        let kept = compute_kept_intervals_rel(
            0,
            10_000,
            &[TimeRangeMs {
                start_ms: 4_000,
                end_ms: 6_000,
            }],
        );
        let srt = render_srt_for_intervals(&segs, 0, &kept);
        assert!(!srt.contains("{\\fs200}"));
        assert!(!srt.contains("<b>"));
        assert!(!srt.contains('\0'));
        // Cue 1 starts at 1s, Cue 2 starts at 2s (before Cue 1's post-cut piece at 4s)
        let pos_inner = srt.find("Inner cue").expect("inner cue");
        let pos_post_cut = srt
            .find("00:00:04,000 --> 00:00:06,000")
            .expect("post cut cue");
        assert!(
            pos_inner < pos_post_cut,
            "cues must be monotonically sorted:\n{srt}"
        );
    }

    #[test]
    fn discord_preview_uses_full_duration_bitrate_and_caps_ceiling() {
        assert!(calculate_target_video_kbps(1.0, 50, 128) <= 95_000);
        let edit = ClipEditPayload::default();
        let full_plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            60_000,
            1,
            &edit,
            ExportPreset::Discord50Mb,
            &[EncoderBackend::VideoToolbox, EncoderBackend::X264],
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            false,
            None,
            false,
        );
        let preview_plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("preview.mp4"),
            60_000,
            1,
            &edit,
            ExportPreset::Discord50Mb,
            &[EncoderBackend::VideoToolbox, EncoderBackend::X264],
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            false,
            None,
            true,
        );
        assert_eq!(preview_plan.selected_encoder, "h264_videotoolbox");
        assert!(preview_plan.args.windows(2).any(|w| w == ["-t", "3.000"]));
        assert_eq!(preview_plan.target_video_kbps, full_plan.target_video_kbps);
        assert!(preview_plan.target_video_kbps.unwrap_or(0) <= 95_000);
    }

    #[test]
    fn unknown_zero_duration_clip_respects_explicit_trim_end_ms() {
        let edit = ClipEditPayload {
            trim_start_ms: 1_000,
            trim_end_ms: Some(15_000),
            ..Default::default()
        };
        let plan = build_export_plan(
            Path::new("in.mkv"),
            Path::new("out.mp4"),
            0,
            1,
            &edit,
            ExportPreset::OriginalQuality,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(
            plan.args.windows(2).any(|w| w == ["-t", "14.000"]),
            "explicit trim_end_ms must not be truncated to 200ms when clip_duration_ms == 0: {:?}",
            plan.args
        );

        let full_unknown_discord = build_export_plan(
            Path::new("in.mkv"),
            Path::new("full.mp4"),
            0,
            1,
            &ClipEditPayload::default(),
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        let preview_plan = build_export_plan(
            Path::new("in.mkv"),
            Path::new("preview.mp4"),
            0,
            1,
            &ClipEditPayload::default(),
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            true,
        );
        assert!(
            preview_plan.args.windows(2).any(|w| w == ["-t", "3.000"]),
            "3s preview on unknown-duration clip must emit -t 3.000, not 0.200: {:?}",
            preview_plan.args
        );
        assert_eq!(
            preview_plan.target_video_kbps, full_unknown_discord.target_video_kbps,
            "3s preview on unknown-duration Discord clip must match full-export bitrate budget"
        );

        // 3s preview on unknown-duration clip with leading middle cut [0..5000] must skip the cut
        // and emit -ss 5.000 -t 3.000 rather than previewing the cut region.
        let leading_preview_edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: None,
            middle_cuts: vec![TimeRangeMs {
                start_ms: 0,
                end_ms: 5_000,
            }],
            ..Default::default()
        };
        let leading_preview_plan = build_export_plan(
            Path::new("in.mkv"),
            Path::new("preview_lead.mp4"),
            0,
            1,
            &leading_preview_edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            true,
        );
        assert!(leading_preview_plan
            .args
            .windows(2)
            .any(|w| w == ["-ss", "5.000"]));
        assert!(leading_preview_plan
            .args
            .windows(2)
            .any(|w| w == ["-t", "3.000"]));

        // 3s preview on unknown-duration clip with interior middle cut [1000..4000] + fade_out must
        // keep concat=n=2, omit afade=t=out, and cap output with -t 3.000.
        let interior_preview_edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: None,
            middle_cuts: vec![TimeRangeMs {
                start_ms: 1_000,
                end_ms: 4_000,
            }],
            tracks: vec![TrackEditSettings {
                track_index: 0,
                fade_in_ms: 500,
                fade_out_ms: 500,
                ..Default::default()
            }],
            ..Default::default()
        };
        let interior_preview_plan = build_export_plan(
            Path::new("in.mkv"),
            Path::new("preview_mid.mp4"),
            0,
            1,
            &interior_preview_edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            true,
        );
        let pfc = interior_preview_plan
            .args
            .iter()
            .find(|a| a.contains("concat=n=2"))
            .expect("3s preview with early interior cut must keep 2-segment concat");
        assert!(pfc.contains("[0:v:0]trim=start=0.000:end=1.000,setpts=PTS-STARTPTS[vseg0]"));
        assert!(pfc.contains("[0:v:0]trim=start=4.000,setpts=PTS-STARTPTS[vseg1]"));
        assert!(pfc.contains("afade=t=in:st=0:d=0.500"));
        assert!(!pfc.contains("afade=t=out"));
        assert!(interior_preview_plan
            .args
            .windows(2)
            .any(|w| w == ["-t", "3.000"]));
        assert_eq!(
            interior_preview_plan.target_video_kbps,
            full_unknown_discord.target_video_kbps
        );

        // Unknown-duration unbounded clip with an interior middle cut must leave the tail open-ended
        // (no synthetic :end=0.200 or -t 0.200) and omit unknown-tail fade-out while keeping fade-in.
        let mc_unbounded_edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: None,
            middle_cuts: vec![TimeRangeMs {
                start_ms: 2_000,
                end_ms: 4_000,
            }],
            tracks: vec![TrackEditSettings {
                track_index: 0,
                fade_in_ms: 600,
                fade_out_ms: 500,
                ..Default::default()
            }],
            ..Default::default()
        };
        let mc_unbounded = build_export_plan(
            Path::new("in.mkv"),
            Path::new("out.mp4"),
            0,
            1,
            &mc_unbounded_edit,
            ExportPreset::Discord10Mb,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        let fc = mc_unbounded
            .args
            .iter()
            .find(|a| a.contains("concat=n=2"))
            .expect("must build 2-segment concat");
        assert!(fc.contains("[0:v:0]trim=start=0.000:end=2.000,setpts=PTS-STARTPTS[vseg0]"));
        assert!(fc.contains("[0:v:0]trim=start=4.000,setpts=PTS-STARTPTS[vseg1]"));
        assert!(fc.contains("atrim=start=4.000,asetpts=PTS-STARTPTS[aseg1]"));
        assert!(fc.contains("afade=t=in:st=0:d=0.600"));
        assert!(!fc.contains("afade=t=out"));
        assert!(mc_unbounded.target_video_kbps.unwrap_or(0) > 1_000);
        assert!(!mc_unbounded.args.iter().any(|a| a == "-t"));

        // Unknown-duration unbounded clip with leading middle cut emits -ss 2.000 and NO -t.
        let leading_cut_edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: None,
            middle_cuts: vec![TimeRangeMs {
                start_ms: 0,
                end_ms: 2_000,
            }],
            ..Default::default()
        };
        let leading_plan = build_export_plan(
            Path::new("in.mkv"),
            Path::new("out.mp4"),
            0,
            1,
            &leading_cut_edit,
            ExportPreset::LosslessKeyframeCopy,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            None,
            false,
        );
        assert!(leading_plan.args.windows(2).any(|w| w == ["-ss", "2.000"]));
        assert!(!leading_plan.args.iter().any(|a| a == "-t"));
    }

    #[test]
    fn choose_export_encoder_respects_backend_codec_compatibility_and_mov_yuv420p() {
        let (backend, codec) = choose_export_encoder(
            ExportPreset::OriginalQuality,
            &[EncoderBackend::SvtAv1, EncoderBackend::X264],
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
        );
        assert_eq!((backend, codec), (EncoderBackend::X264, VideoCodec::H264));

        let mov_plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mov"),
            10_000,
            1,
            &ClipEditPayload::default(),
            ExportPreset::OriginalQuality,
            &[EncoderBackend::SvtAv1, EncoderBackend::X264],
            &[VideoCodec::Av1, VideoCodec::Hevc, VideoCodec::H264],
            false,
            None,
            false,
        );
        assert_eq!(mov_plan.selected_encoder, "libx264");
        assert!(mov_plan
            .args
            .windows(2)
            .any(|w| w == ["-pix_fmt", "yuv420p"]));
    }

    #[test]
    fn sidechain_ducking_applies_with_empty_tracks_on_original_and_smart_cut() {
        let edit = ClipEditPayload {
            ducking: truongclips_core::DuckingSettings {
                enabled: true,
                trigger_track_index: 1,
                target_track_index: 0,
                attenuation_db: -10.0,
            },
            ..Default::default()
        };
        for preset in [
            ExportPreset::OriginalQuality,
            ExportPreset::LosslessSmartCut,
        ] {
            let plan = build_export_plan(
                Path::new("in.mp4"),
                Path::new("out.mp4"),
                10_000,
                2,
                &edit,
                preset,
                &[EncoderBackend::X264],
                &[VideoCodec::H264],
                false,
                None,
                false,
            );
            assert!(
                plan.args.iter().any(|a| a.contains("sidechaincompress=")),
                "sidechain ducking must apply even when edit.tracks is empty for {preset:?}: {:?}",
                plan.args
            );
        }
    }

    #[test]
    fn multitrack_trim_plan_keeps_h264_and_all_audio_tracks_with_names() {
        let tracks = vec![
            ClipTrackMeta {
                index: 0,
                role: AudioTrackRole::Mix,
                label: MIX_TRACK_NAME.into(),
                codec: AudioCodec::Aac,
                sample_rate_hz: 48_000,
                channels: 2,
            },
            ClipTrackMeta {
                index: 1,
                role: AudioTrackRole::Game,
                label: "Game / System audio".into(),
                codec: AudioCodec::Aac,
                sample_rate_hz: 48_000,
                channels: 2,
            },
            ClipTrackMeta {
                index: 2,
                role: AudioTrackRole::Mic,
                label: "Microphone".into(),
                codec: AudioCodec::Aac,
                sample_rate_hz: 48_000,
                channels: 2,
            },
        ];
        let edit = ClipEditPayload {
            trim_start_ms: 2_000,
            trim_end_ms: Some(12_000),
            ..Default::default()
        };
        let plan = build_multitrack_trim_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            20_000,
            &tracks,
            &edit,
            true,
            &[EncoderBackend::Nvenc, EncoderBackend::X264],
            &[VideoCodec::Hevc, VideoCodec::H264, VideoCodec::Av1],
        );
        // Must pick H.264 (never HEVC) so trimmed library clips never black-screen in WebView2.
        assert_eq!(plan.selected_encoder, "h264_nvenc");
        assert!(plan.args.windows(2).any(|w| w == ["-pix_fmt", "yuv420p"]));
        // Must map all 3 audio tracks separately (never amix down to 1 track) and preserve names.
        assert!(plan.args.windows(2).any(|w| w == ["-map", "0:a:0"]));
        assert!(plan.args.windows(2).any(|w| w == ["-map", "0:a:1"]));
        assert!(plan.args.windows(2).any(|w| w == ["-map", "0:a:2"]));
        assert!(!plan.args.iter().any(|a| a.contains("amix=")));
        assert!(plan
            .args
            .iter()
            .any(|a| a == "handler_name=Game / System audio"));
        assert!(plan.args.iter().any(|a| a == "handler_name=Microphone"));

        // Middle cuts must also concat each audio track independently.
        let cut_edit = ClipEditPayload {
            trim_start_ms: 0,
            trim_end_ms: Some(10_000),
            middle_cuts: vec![TimeRangeMs {
                start_ms: 3_000,
                end_ms: 5_000,
            }],
            ..Default::default()
        };
        let cut_plan = build_multitrack_trim_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            10_000,
            &tracks,
            &cut_edit,
            true,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
        );
        assert!(cut_plan.args.windows(2).any(|w| w == ["-map", "[aout_0]"]));
        assert!(cut_plan.args.windows(2).any(|w| w == ["-map", "[aout_1]"]));
        assert!(cut_plan.args.windows(2).any(|w| w == ["-map", "[aout_2]"]));
        assert!(!cut_plan.args.iter().any(|a| a.contains("amix=")));
    }

    #[test]
    fn burn_captions_applies_allowlisted_font_force_style() {
        let edit = ClipEditPayload {
            burn_captions: true,
            caption_font: Some("impact".into()),
            ..Default::default()
        };
        let plan = build_export_plan(
            Path::new("in.mp4"),
            Path::new("out.mp4"),
            10_000,
            1,
            &edit,
            ExportPreset::OriginalQuality,
            &[EncoderBackend::X264],
            &[VideoCodec::H264],
            false,
            Some(Path::new("captions.srt")),
            false,
        );
        assert!(
            plan.args
                .iter()
                .any(|a| a.contains("subtitles=") && a.contains("FontName=Impact")),
            "expected Impact force_style in {:?}",
            plan.args
        );

        // Unknown / untrusted font IDs always fall back to safe allowlisted Arial.
        assert!(caption_force_style(Some("evil';drop")).contains("FontName=Arial"));
        assert_eq!(
            sanitize_font_family_for_ass("My'Font:Name;1"),
            "MyFontName1"
        );

        // Minimal synthetic TrueType SFNT with a single `name` table containing "Bangers".
        let name_utf16: Vec<u8> = "Bangers"
            .encode_utf16()
            .flat_map(|u| u.to_be_bytes())
            .collect();
        let mut name_tbl = Vec::new();
        name_tbl.extend_from_slice(&0u16.to_be_bytes()); // format
        name_tbl.extend_from_slice(&1u16.to_be_bytes()); // count
        name_tbl.extend_from_slice(&18u16.to_be_bytes()); // stringOffset (6 + 12)
        name_tbl.extend_from_slice(&3u16.to_be_bytes()); // platformID Windows
        name_tbl.extend_from_slice(&1u16.to_be_bytes()); // encodingID Unicode BMP
        name_tbl.extend_from_slice(&0x0409u16.to_be_bytes()); // languageID en-US
        name_tbl.extend_from_slice(&1u16.to_be_bytes()); // nameID Font Family
        name_tbl.extend_from_slice(&(name_utf16.len() as u16).to_be_bytes());
        name_tbl.extend_from_slice(&0u16.to_be_bytes()); // offset
        name_tbl.extend_from_slice(&name_utf16);

        let mut sfnt = Vec::new();
        sfnt.extend_from_slice(&[0x00, 0x01, 0x00, 0x00]); // TrueType magic
        sfnt.extend_from_slice(&1u16.to_be_bytes()); // numTables
        sfnt.extend_from_slice(&[0u8; 6]); // searchRange/entrySelector/rangeShift
        sfnt.extend_from_slice(b"name");
        sfnt.extend_from_slice(&0u32.to_be_bytes()); // checksum
        sfnt.extend_from_slice(&28u32.to_be_bytes()); // offset (12 + 16)
        sfnt.extend_from_slice(&(name_tbl.len() as u32).to_be_bytes());
        sfnt.extend_from_slice(&name_tbl);
        assert_eq!(parse_sfnt_font_family(&sfnt).as_deref(), Some("Bangers"));

        // Windows drive-relative paths (`C:evil.ttf`), Alternate Data Streams, and reserved device
        // names must always be rejected by `resolve_custom_caption_font`.
        let dir = std::env::temp_dir().join(format!("tc_font_sec_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        assert_eq!(resolve_custom_caption_font(&dir, "custom:C:evil.ttf"), None);
        assert_eq!(
            resolve_custom_caption_font(&dir, "custom:foo.ttf:ads.ttf"),
            None
        );
        assert_eq!(resolve_custom_caption_font(&dir, "custom:CON.ttf"), None);
        assert_eq!(
            resolve_custom_caption_font(&dir, "custom:../escape.ttf"),
            None
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn ass_karaoke_renderer_styles_words_and_neutralizes_overrides() {
        let segs = vec![CaptionSegment {
            id: 1,
            start_ms: 1_000,
            end_ms: 3_000,
            text: "Nice {\\fs99}shot!".into(),
            words: vec![
                CaptionWord {
                    text: "Nice".into(),
                    start_ms: 1_000,
                    end_ms: 1_800,
                },
                CaptionWord {
                    text: "{\\fs99}shot!".into(),
                    start_ms: 1_800,
                    end_ms: 3_000,
                },
            ],
        }];
        let ass_pop =
            render_ass_for_intervals(&segs, 0, None, CaptionStyle::Pop, "Impact", false, 22);
        assert!(ass_pop.contains("Style: Default,Impact,"));
        assert!(ass_pop.contains(r"{\c&H004DE1FF&\fscx114\fscy114\b1}Nice{\r}"));
        assert!(ass_pop.contains(r"{\c&H004DE1FF&\fscx114\fscy114\b1}fs99shot!{\r}"));
        assert!(!ass_pop.contains(r"{\fs99}"));

        // Fallback proportional word timing works when `words` is empty.
        let fallback_segs = vec![CaptionSegment {
            id: 1,
            start_ms: 0,
            end_ms: 2_000,
            text: "Clutch win".into(),
            words: Vec::new(),
        }];
        let ass_pill = render_ass_for_intervals(
            &fallback_segs,
            0,
            None,
            CaptionStyle::Pill,
            "Arial",
            true,
            20,
        );
        assert!(ass_pill.contains(r"\3c&H004DE1FF&"));
        assert!(ass_pill.contains("Clutch"));
        assert!(ass_pill.contains("win"));
    }
}
