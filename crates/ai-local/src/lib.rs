//! On-demand offline AI services:
//! - Whisper (`whisper.cpp` GGML models) on-demand model downloader, catalog, transcription & SRT parsing
//! - Opt-in offline wake-word ("Clip that") guard with cooldown debouncing and word-boundary matching

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use truongclips_core::CaptionSegment;
use truongclips_media::{
    locate_binary, run_binary_cancellable, run_binary_cancellable_background,
    run_ffmpeg_cancellable,
};

pub const DEFAULT_WHISPER_MODEL: &str = "small.en";
static WORK_SEQ: AtomicU64 = AtomicU64::new(1);

#[derive(Debug, Error)]
pub enum AiError {
    #[error("Captions aren't installed. Reinstall TruongClips.")]
    RuntimeNotFound,
    #[error("Download the {0} model first.")]
    ModelNotDownloaded(String),
    #[error("Unknown model: {0}")]
    UnknownModel(String),
    #[error("Download failed: {0}")]
    DownloadFailed(String),
    #[error("Couldn't read the clip's sound: {0}")]
    Media(#[from] truongclips_media::MediaError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Captions failed: {0}")]
    ExecutionFailed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhisperModelSpec {
    pub id: String,
    pub label: String,
    pub size_mb: u32,
    pub filename: String,
    pub download_url: String,
    pub multilingual: bool,
    pub installed: bool,
}

fn min_expected_model_bytes(size_mb: u32) -> u64 {
    // At least 50% of nominal MB size (protects against 2 KB HTML captive-portal or truncated files)
    u64::from(size_mb.max(1)) * 512 * 1024
}

fn expected_model_sha256(model_id: &str) -> Option<&'static str> {
    match model_id {
        "tiny.en" => Some("921e4cf8686fdd993dcd081a5da5b6c365bfde1162e72b08d75ac75289920b1f"),
        "base" => Some("60ed5bc3dd14eea856493d334349b405782ddcaf0028d4b5df4088345fba2efe"),
        "small.en" => Some("c6138d6d58ecc8322097e0f987c32f1be8bb0a18532a3f88f734d1bbf9c41e5d"),
        "large-v3-turbo-q5_0" => {
            Some("394221709cd5ad1f40c46e6031ca61bce88931e6e088c188294c6d5a55ffa7e2")
        }
        _ => None,
    }
}

fn has_valid_ggml_magic(prefix: &[u8]) -> bool {
    if prefix.len() < 4 {
        return false;
    }
    matches!(
        &prefix[..4],
        b"lmgg" | b"ggml" | b"tjgg" | b"fmgg" | b"GGUF"
    )
}

fn is_valid_installed_model(path: &Path, spec: &WhisperModelSpec) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file()
        || meta.file_type().is_symlink()
        || meta.len() < min_expected_model_bytes(spec.size_mb)
    {
        return false;
    }
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    let mut prefix = [0u8; 4];
    f.read_exact(&mut prefix).is_ok() && has_valid_ggml_magic(&prefix)
}

fn verify_safe_dir(dir: &Path) -> Result<(), AiError> {
    let meta = fs::symlink_metadata(dir)?;
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Err(AiError::Io(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            format!(
                "Refusing to use symlink or non-directory: {}",
                dir.display()
            ),
        )));
    }
    Ok(())
}

fn sha256_regular_file(path: &Path) -> Result<String, std::io::Error> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.file_type().is_symlink() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::PermissionDenied,
            "Refusing to hash symlink or non-regular file",
        ));
    }
    let mut file = fs::File::open(path)?;
    let mut hasher = Sha256::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
    }
    Ok(hex_lower(&hasher.finalize()))
}

async fn race_cancel<T, F>(fut: F, cancel: Option<&AtomicBool>) -> Result<T, AiError>
where
    F: std::future::Future<Output = T>,
{
    let Some(flag) = cancel else {
        return Ok(fut.await);
    };
    if flag.load(Ordering::Acquire) {
        return Err(AiError::DownloadFailed("Download canceled".into()));
    }
    tokio::pin!(fut);
    let mut ticker = tokio::time::interval(Duration::from_millis(100));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            res = &mut fut => return Ok(res),
            _ = ticker.tick() => {
                if flag.load(Ordering::Acquire) {
                    return Err(AiError::DownloadFailed("Download canceled".into()));
                }
            }
        }
    }
}

fn hex_lower(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

pub fn available_whisper_models(models_dir: Option<&Path>) -> Vec<WhisperModelSpec> {
    let mut list = vec![
        WhisperModelSpec {
            id: "tiny.en".into(),
            label: "Tiny (English, fastest)".into(),
            size_mb: 75,
            filename: "ggml-tiny.en.bin".into(),
            download_url:
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin".into(),
            multilingual: false,
            installed: false,
        },
        WhisperModelSpec {
            id: "base".into(),
            label: "Base (Multilingual, balanced)".into(),
            size_mb: 142,
            filename: "ggml-base.bin".into(),
            download_url:
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin".into(),
            multilingual: true,
            installed: false,
        },
        WhisperModelSpec {
            id: "small.en".into(),
            label: "Small (English, recommended)".into(),
            size_mb: 466,
            filename: "ggml-small.en.bin".into(),
            download_url:
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin"
                    .into(),
            multilingual: false,
            installed: false,
        },
        WhisperModelSpec {
            id: "large-v3-turbo-q5_0".into(),
            label: "Large v3 Turbo Q5 (Multilingual, highest accuracy)".into(),
            size_mb: 547,
            filename: "ggml-large-v3-turbo-q5_0.bin".into(),
            download_url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin".into(),
            multilingual: true,
            installed: false,
        },
    ];
    if let Some(dir) = models_dir {
        for m in &mut list {
            let path = dir.join(&m.filename);
            m.installed = is_valid_installed_model(&path, m);
        }
    }
    list
}

pub fn resolve_model_path(models_dir: &Path, model_id: &str) -> Result<PathBuf, AiError> {
    let spec = available_whisper_models(None)
        .into_iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| AiError::UnknownModel(model_id.to_string()))?;
    Ok(models_dir.join(spec.filename))
}

struct TempFileGuard(Option<PathBuf>);
impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

struct TempDirGuard(PathBuf);
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Streams a Whisper GGML model from Hugging Face into `<models_dir>` using HTTPS-only,
/// connect/read timeouts, GGML header + SHA-256 verification, cooperative cancellation,
/// `sync_all`, and atomic rename.
pub async fn download_whisper_model<F>(
    models_dir: &Path,
    model_id: &str,
    cancel: Option<&AtomicBool>,
    mut on_progress: F,
) -> Result<PathBuf, AiError>
where
    F: FnMut(u64, Option<u64>),
{
    let spec = available_whisper_models(None)
        .into_iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| AiError::UnknownModel(model_id.to_string()))?;

    let expected_sha = expected_model_sha256(&spec.id).ok_or_else(|| {
        AiError::DownloadFailed(format!(
            "No pinned SHA-256 digest configured for Whisper model '{}'",
            spec.id
        ))
    })?;

    let is_canceled = || cancel.is_some_and(|c| c.load(Ordering::Acquire));
    if is_canceled() {
        return Err(AiError::DownloadFailed("Download canceled".into()));
    }

    tokio::fs::create_dir_all(models_dir).await?;
    verify_safe_dir(models_dir)?;
    let dest = models_dir.join(&spec.filename);
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(AiError::DownloadFailed(format!(
                "Refusing to read or overwrite symlinked model path: {}",
                dest.display()
            )));
        }
    }
    if is_valid_installed_model(&dest, &spec) {
        let dest_for_hash = dest.clone();
        let existing_sha = tokio::task::spawn_blocking(move || sha256_regular_file(&dest_for_hash))
            .await
            .ok()
            .and_then(Result::ok);
        if existing_sha.as_deref() == Some(expected_sha) {
            return Ok(dest);
        }
    }

    let seq = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let part_path = models_dir.join(format!(
        "{}.{}.{}.part",
        spec.filename,
        std::process::id(),
        seq
    ));
    let mut part_guard = TempFileGuard::new(part_path.clone());

    let client = reqwest::Client::builder()
        .user_agent("TruongClips/0.1")
        .https_only(true)
        .connect_timeout(Duration::from_secs(20))
        .read_timeout(Duration::from_secs(60))
        .redirect(reqwest::redirect::Policy::custom(|attempt| {
            if attempt.previous().len() >= 5 {
                return attempt.error("Too many redirects while downloading Whisper model");
            }
            let host = attempt.url().host_str().unwrap_or("").to_ascii_lowercase();
            let allowed = host == "huggingface.co"
                || host.ends_with(".huggingface.co")
                || host == "hf.co"
                || host.ends_with(".hf.co")
                || host.ends_with(".cloudfront.net")
                || (host.contains(".s3.") && host.ends_with(".amazonaws.com"));
            if allowed && attempt.url().scheme() == "https" {
                attempt.follow()
            } else {
                attempt.error("Blocked redirect to untrusted host during Whisper download")
            }
        }))
        .build()
        .map_err(|e| AiError::DownloadFailed(e.to_string()))?;

    let resp = race_cancel(client.get(&spec.download_url).send(), cancel)
        .await?
        .map_err(|e| AiError::DownloadFailed(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(AiError::DownloadFailed(format!("HTTP {}", resp.status())));
    }

    let total = resp.content_length();
    let min_bytes = min_expected_model_bytes(spec.size_mb);
    let max_bytes = u64::from(spec.size_mb.max(32)) * 2 * 1024 * 1024;
    if let Some(len) = total {
        if len < min_bytes || len > max_bytes {
            return Err(AiError::DownloadFailed(format!(
                "Server returned unexpected model size ({len} bytes); aborting."
            )));
        }
    }

    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&part_path)
        .await?;
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_reported = 0u64;
    let mut last_emit = Instant::now();
    let mut header_buf = Vec::with_capacity(4);
    let mut hasher = Sha256::new();

    while let Some(chunk) = race_cancel(stream.next(), cancel).await? {
        if is_canceled() {
            return Err(AiError::DownloadFailed("Download canceled".into()));
        }
        let bytes = chunk.map_err(|e| AiError::DownloadFailed(e.to_string()))?;
        downloaded = downloaded.saturating_add(bytes.len() as u64);
        if downloaded > max_bytes {
            return Err(AiError::DownloadFailed(format!(
                "Model download exceeded maximum allowed size ({max_bytes} bytes); aborting."
            )));
        }
        if header_buf.len() < 4 {
            let need = 4 - header_buf.len();
            header_buf.extend_from_slice(&bytes[..bytes.len().min(need)]);
            if header_buf.len() == 4 && !has_valid_ggml_magic(&header_buf) {
                return Err(AiError::DownloadFailed(
                    "Downloaded file does not have a valid GGML Whisper model header.".into(),
                ));
            }
        }
        hasher.update(&bytes);
        file.write_all(&bytes).await?;
        if downloaded.saturating_sub(last_reported) >= 512 * 1024
            && last_emit.elapsed() >= Duration::from_millis(100)
        {
            last_reported = downloaded;
            last_emit = Instant::now();
            on_progress(downloaded, total);
        }
    }
    if is_canceled() {
        return Err(AiError::DownloadFailed("Download canceled".into()));
    }
    file.flush().await?;
    file.sync_all().await?;
    drop(file);

    if downloaded < min_bytes || !has_valid_ggml_magic(&header_buf) {
        return Err(AiError::DownloadFailed(format!(
            "Incomplete or invalid model download ({downloaded} bytes)."
        )));
    }
    if let Some(expected) = total {
        if downloaded != expected {
            return Err(AiError::DownloadFailed(format!(
                "Truncated download: received {downloaded} of {expected} bytes."
            )));
        }
    }
    let actual_sha = hex_lower(&hasher.finalize());
    if actual_sha != expected_sha {
        return Err(AiError::DownloadFailed(format!(
            "SHA-256 integrity mismatch for '{}': expected {expected_sha}, got {actual_sha}",
            spec.id
        )));
    }

    verify_safe_dir(models_dir)?;
    if let Ok(meta) = fs::symlink_metadata(&dest) {
        if meta.file_type().is_symlink() {
            return Err(AiError::DownloadFailed(format!(
                "Refusing to overwrite symlinked model path: {}",
                dest.display()
            )));
        }
    }

    on_progress(downloaded, total);
    let mut last_err: Option<std::io::Error> = None;
    for attempt in 0..6u32 {
        match tokio::fs::rename(&part_path, &dest).await {
            Ok(()) => {
                part_guard.disarm();
                return Ok(dest);
            }
            Err(err) => {
                last_err = Some(err);
                tokio::time::sleep(Duration::from_millis(50 * u64::from(attempt + 1))).await;
            }
        }
    }
    Err(AiError::Io(last_err.unwrap_or_else(|| {
        std::io::Error::other("Failed to finalize downloaded Whisper model")
    })))
}

/// Runs on-demand offline Whisper transcription on a clip's audio track (e.g. Mic or Discord)
/// inside an isolated per-invocation temporary directory cleaned automatically on drop.
pub fn transcribe_clip_track(
    clip_path: &Path,
    track_index: u32,
    models_dir: &Path,
    model_id: &str,
    work_dir: &Path,
    cancel: Option<&AtomicBool>,
) -> Result<Vec<CaptionSegment>, AiError> {
    let spec = available_whisper_models(None)
        .into_iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| AiError::UnknownModel(model_id.to_string()))?;
    match fs::symlink_metadata(models_dir) {
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(AiError::ExecutionFailed(format!(
                "Models directory is not a safe directory: {}",
                models_dir.display()
            )));
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Err(AiError::ModelNotDownloaded(model_id.to_string()));
        }
        Err(e) => return Err(AiError::Io(e)),
    }
    let model_path = models_dir.join(&spec.filename);
    if !is_valid_installed_model(&model_path, &spec) {
        return Err(AiError::ModelNotDownloaded(model_id.to_string()));
    }
    // Strictly locate `whisper-cli` (whisper.cpp); do not fall back to OpenAI's Python `whisper` CLI.
    let whisper_bin = locate_binary("whisper-cli").ok_or(AiError::RuntimeNotFound)?;

    fs::create_dir_all(work_dir)?;
    verify_safe_dir(work_dir)?;
    let seq = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let run_dir = work_dir.join(format!("whisper_run_{}_{}", std::process::id(), seq));
    fs::create_dir(&run_dir)?;
    let _dir_guard = TempDirGuard(run_dir.clone());

    let wav_path = run_dir.join("input_16k.wav");
    let out_prefix = run_dir.join("captions_out");

    let extract_args = vec![
        "-y".into(),
        "-nostats".into(),
        "-v".into(),
        "error".into(),
        "-i".into(),
        clip_path.to_string_lossy().into_owned(),
        "-map".into(),
        format!("0:a:{track_index}"),
        "-ar".into(),
        "16000".into(),
        "-ac".into(),
        "1".into(),
        "-c:a".into(),
        "pcm_s16le".into(),
        wav_path.to_string_lossy().into_owned(),
    ];
    run_ffmpeg_cancellable(&extract_args, Duration::from_secs(10 * 60), cancel)?;
    // 16 kHz mono 16-bit PCM is 32,000 bytes per second of audio. Allow slow CPUs about three
    // times real time (at least 15 minutes) so long recordings are not cut off mid-transcription.
    let audio_secs = fs::metadata(&wav_path)
        .map(|m| m.len() / 32_000)
        .unwrap_or(0);
    let whisper_timeout = Duration::from_secs((audio_secs.saturating_mul(3) + 5 * 60).max(15 * 60));

    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(1, 4))
        .unwrap_or(2)
        .to_string();
    let lang = if spec.multilingual { "auto" } else { "en" };

    let whisper_args: Vec<OsString> = vec![
        OsString::from("-m"),
        model_path.as_os_str().to_os_string(),
        OsString::from("-f"),
        wav_path.as_os_str().to_os_string(),
        OsString::from("-l"),
        OsString::from(lang),
        OsString::from("-t"),
        OsString::from(&threads),
        OsString::from("-osrt"),
        OsString::from("-of"),
        out_prefix.as_os_str().to_os_string(),
    ];
    let (status, stdout, stderr) = run_binary_cancellable(
        &whisper_bin,
        &whisper_args,
        whisper_timeout,
        cancel,
        64 * 1024,
        64 * 1024,
    )?;

    if !status.success() {
        let stderr_str = String::from_utf8_lossy(&stderr).trim().to_string();
        let stdout_str = String::from_utf8_lossy(&stdout).trim().to_string();
        let detail = if !stderr_str.is_empty() {
            stderr_str
        } else if !stdout_str.is_empty() {
            stdout_str
        } else {
            format!(
                "whisper-cli exited with status {}",
                status
                    .code()
                    .map_or_else(|| "terminated by signal".to_string(), |c| c.to_string())
            )
        };
        return Err(AiError::ExecutionFailed(detail));
    }

    const MAX_SRT_BYTES: usize = 8 * 1024 * 1024;
    let mut srt_os: OsString = out_prefix.as_os_str().to_os_string();
    srt_os.push(".srt");
    let srt_path = PathBuf::from(srt_os);
    let srt_meta = fs::symlink_metadata(&srt_path)?;
    if srt_meta.file_type().is_symlink() || !srt_meta.is_file() {
        return Err(AiError::ExecutionFailed(
            "Whisper SRT output path is not a regular file.".into(),
        ));
    }
    let mut raw_bytes = Vec::new();
    let file = fs::File::open(&srt_path)?;
    file.take((MAX_SRT_BYTES + 1) as u64)
        .read_to_end(&mut raw_bytes)?;
    if raw_bytes.len() > MAX_SRT_BYTES {
        return Err(AiError::ExecutionFailed(
            "Whisper produced an oversized SRT output (>8 MB).".into(),
        ));
    }
    let raw_srt = String::from_utf8_lossy(&raw_bytes);
    Ok(parse_srt_segments(&raw_srt))
}

struct SrtLines<'a> {
    rem: &'a str,
}

impl<'a> Iterator for SrtLines<'a> {
    type Item = &'a str;

    fn next(&mut self) -> Option<Self::Item> {
        if self.rem.is_empty() {
            return None;
        }
        let bytes = self.rem.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\n' {
                let line = &self.rem[..i];
                self.rem = &self.rem[i + 1..];
                return Some(line);
            }
            if bytes[i] == b'\r' {
                let line = &self.rem[..i];
                let skip = if i + 1 < bytes.len() && bytes[i + 1] == b'\n' {
                    2
                } else {
                    1
                };
                self.rem = &self.rem[i + skip..];
                return Some(line);
            }
            i += 1;
        }
        let line = self.rem;
        self.rem = "";
        Some(line)
    }
}

/// Parses standard `.srt` subtitle output into structured editable `CaptionSegment` records.
/// Handles UTF-8 BOM, CRLF/CR/LF line endings, whitespace-only blank lines, trailing SRT positioning
/// metadata, and 1–3 digit fractional timestamps, enforcing the same safety caps as `save_transcript`.
pub fn parse_srt_segments(srt: &str) -> Vec<CaptionSegment> {
    const MAX_SEGMENTS: usize = 10_000;
    const MAX_SEGMENT_CHARS: usize = 1_000;
    const MAX_TOTAL_BYTES: usize = 2 * 1024 * 1024;

    let cleaned = srt.trim_start_matches('\u{FEFF}');
    let mut segments = Vec::new();
    let mut total_bytes = 0usize;
    let mut current: Vec<&str> = Vec::new();

    let mut flush_block = |lines: &mut Vec<&str>| -> bool {
        if lines.len() < 2 {
            lines.clear();
            return true;
        }
        // Support both numbered cues (`1\n00:00:01,000 --> ...`) and headerless timestamp cues.
        let (id, ts_idx) = if lines[0].contains("-->") {
            ((segments.len() + 1) as u32, 0usize)
        } else {
            if lines.len() < 3 {
                lines.clear();
                return true;
            }
            let parsed_id = lines[0]
                .parse::<u32>()
                .unwrap_or((segments.len() + 1) as u32);
            (parsed_id, 1usize)
        };

        let Some((start_str, end_raw)) = lines[ts_idx].split_once("-->") else {
            lines.clear();
            return true;
        };
        let end_token = end_raw.split_whitespace().next().unwrap_or("");
        let Some(start_ms) = parse_srt_ts(start_str.trim()) else {
            lines.clear();
            return true;
        };
        let Some(end_ms) = parse_srt_ts(end_token) else {
            lines.clear();
            return true;
        };
        if end_ms <= start_ms {
            lines.clear();
            return true;
        }
        let text: String = strip_srt_markup(&lines[ts_idx + 1..].join(" "))
            .chars()
            .take(MAX_SEGMENT_CHARS)
            .collect();
        lines.clear();
        if text.is_empty() {
            return true;
        }
        let next_bytes = total_bytes.saturating_add(text.len());
        if segments.len() >= MAX_SEGMENTS || next_bytes > MAX_TOTAL_BYTES {
            return false;
        }
        total_bytes = next_bytes;
        segments.push(CaptionSegment {
            id,
            start_ms,
            end_ms,
            text,
        });
        true
    };

    for line in (SrtLines { rem: cleaned }) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if !current.is_empty() && !flush_block(&mut current) {
                return segments;
            }
        } else if current.len() < 64 {
            current.push(trimmed);
        }
    }
    if !current.is_empty() {
        let _ = flush_block(&mut current);
    }
    segments
}

fn parse_srt_ts(ts: &str) -> Option<i64> {
    let (hms, frac) = ts.split_once(',').or_else(|| ts.split_once('.'))?;
    if frac.is_empty() || frac.len() > 3 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let mut parts = hms.split(':');
    let h_str = parts.next()?;
    let m_str = parts.next()?;
    let s_str = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !h_str.bytes().all(|b| b.is_ascii_digit())
        || !m_str.bytes().all(|b| b.is_ascii_digit())
        || !s_str.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    let h: i64 = h_str.parse().ok()?;
    let m: i64 = m_str.parse().ok()?;
    let s: i64 = s_str.parse().ok()?;
    if !(0..60).contains(&m) || !(0..60).contains(&s) {
        return None;
    }
    let raw_frac: i64 = frac.parse().ok()?;
    let ms = match frac.len() {
        1 => raw_frac * 100,
        2 => raw_frac * 10,
        3 => raw_frac,
        _ => return None,
    };
    h.checked_mul(3_600)?
        .checked_add(m.checked_mul(60)?)?
        .checked_add(s)?
        .checked_mul(1_000)?
        .checked_add(ms)
}

fn is_known_srt_html_tag(trimmed: &str) -> bool {
    if trimmed.is_empty() || trimmed.len() > 64 {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "b" | "/b" | "i" | "/i" | "u" | "/u" | "s" | "/s" | "font" | "/font"
    ) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("font") {
        return rest.starts_with(|c: char| c.is_ascii_whitespace());
    }
    false
}

fn is_combining_mark(ch: char) -> bool {
    matches!(
        ch,
        '\u{0300}'..='\u{036F}'
            | '\u{1AB0}'..='\u{1AFF}'
            | '\u{1DC0}'..='\u{1DFF}'
            | '\u{20D0}'..='\u{20FF}'
            | '\u{FE20}'..='\u{FE2F}'
    )
}

fn strip_srt_markup(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let chars: Vec<char> = raw.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '{' && i + 1 < chars.len() && chars[i + 1] == '\\' {
            let max_end = (i + 2 + 256).min(chars.len());
            if let Some(close) = chars[i + 2..max_end].iter().position(|&c| c == '}') {
                i += close + 3;
                continue;
            }
        } else if chars[i] == '<' {
            let max_end = (i + 1 + 66).min(chars.len());
            if let Some(close) = chars[i + 1..max_end].iter().position(|&c| c == '>') {
                let inner: String = chars[i + 1..i + 1 + close].iter().collect();
                if is_known_srt_html_tag(inner.trim()) {
                    i += close + 2;
                    continue;
                }
            }
        }
        out.push(chars[i]);
        i += 1;
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn tokenize_words(input: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();
    let chars: Vec<char> = input.chars().collect();
    for (idx, &ch) in chars.iter().enumerate() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else if is_combining_mark(ch) && !current.is_empty() {
            current.push(ch);
        } else if matches!(ch, '\'' | '\u{2019}' | '-')
            && !current.is_empty()
            && chars
                .get(idx + 1)
                .is_some_and(|next| next.is_alphanumeric())
        {
            current.push(if ch == '\u{2019}' { '\'' } else { ch });
        } else if !current.is_empty() {
            tokens.push(std::mem::take(&mut current));
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

/// The fastest installed model for listening for the wake phrase, or `None` when none is
/// downloaded yet. Prefers tiny/base for lowest latency, falling back to `small.en`.
pub fn wake_word_model(models_dir: &Path) -> Option<PathBuf> {
    let models = available_whisper_models(Some(models_dir));
    ["tiny.en", "base.en", "tiny", "base", "small.en"]
        .iter()
        .find_map(|id| {
            models
                .iter()
                .find(|m| m.id == *id && m.installed)
                .map(|m| models_dir.join(&m.filename))
        })
}

/// Normalizes a short 16 kHz wake-word speech snippet (removing DC bias, boosting quiet mics up
/// to 20x toward 0.85 peak) and pads 250 ms of silence on both ends so `whisper-cli` never clips
/// the first or last syllable.
fn prepare_wake_audio(samples_16k: &[f32]) -> Vec<f32> {
    const PAD_SAMPLES: usize = 16_000 / 4; // 250 ms at 16 kHz
    let mut sum = 0.0f64;
    let mut count = 0usize;
    for &s in samples_16k {
        if s.is_finite() {
            sum += f64::from(s);
            count += 1;
        }
    }
    let mean = if count > 0 {
        (sum / count as f64) as f32
    } else {
        0.0
    };
    let peak = samples_16k
        .iter()
        .copied()
        .filter(|s| s.is_finite())
        .map(|s| (s - mean).abs())
        .fold(0.0f32, f32::max);
    let gain = if peak > 1e-4 {
        (0.85 / peak).clamp(1.0, 20.0)
    } else {
        1.0
    };
    let mut out = Vec::with_capacity(samples_16k.len() + PAD_SAMPLES * 2);
    out.resize(PAD_SAMPLES, 0.0);
    for &s in samples_16k {
        let v = if s.is_finite() {
            ((s - mean) * gain).clamp(-1.0, 1.0)
        } else {
            0.0
        };
        out.push(v);
    }
    out.resize(out.len() + PAD_SAMPLES, 0.0);
    out
}

/// Turns a few seconds of 16 kHz mono speech into text, tuned for speed and reliability on short
/// wake phrases. Runs `whisper-cli` with greedy decoding, non-speech suppression, optional phrase
/// prompt biasing, and DC-corrected, normalized, silence-padded audio.
pub fn transcribe_wake_snippet(
    samples_16k: &[f32],
    model_path: &Path,
    work_dir: &Path,
    prompt_phrase: Option<&str>,
    cancel: Option<&AtomicBool>,
) -> Result<String, AiError> {
    let whisper_bin = locate_binary("whisper-cli").ok_or(AiError::RuntimeNotFound)?;
    verify_safe_dir(work_dir)?;
    let seq = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let wav_path = work_dir.join(format!("wake_{}_{seq}.wav", std::process::id()));
    let _guard = TempFileGuard::new(wav_path.clone());
    let prepared = prepare_wake_audio(samples_16k);
    fs::write(&wav_path, pcm16_wav_bytes(&prepared, 16_000))?;
    let is_en_only = model_path
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.contains(".en."));
    let lang = if is_en_only { "en" } else { "auto" };
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().clamp(2, 4))
        .unwrap_or(2)
        .to_string();
    let mut args: Vec<OsString> = vec![
        "-m".into(),
        model_path.as_os_str().to_os_string(),
        "-f".into(),
        wav_path.as_os_str().to_os_string(),
        "-l".into(),
        lang.into(),
        "-t".into(),
        threads.into(),
        "-bs".into(),
        "1".into(),
        "-bo".into(),
        "1".into(),
        "-nt".into(),
        "-np".into(),
        "-sns".into(),
    ];
    if let Some(phrase) = prompt_phrase.map(str::trim).filter(|p| !p.is_empty()) {
        args.push("--prompt".into());
        args.push(format!("{phrase}.").into());
    }
    let (status, stdout, stderr) = run_binary_cancellable_background(
        &whisper_bin,
        &args,
        Duration::from_secs(15),
        cancel,
        16 * 1024,
        16 * 1024,
    )?;
    if !status.success() {
        return Err(AiError::ExecutionFailed(format!(
            "whisper-cli exited with status {status}: {}",
            String::from_utf8_lossy(&stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&stdout).trim().to_string())
}

fn pcm16_wav_bytes(samples: &[f32], rate: u32) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let mut out = Vec::with_capacity(44 + samples.len() * 2);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes());
    out.extend_from_slice(&2u16.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        out.extend_from_slice(&v.to_le_bytes());
    }
    out
}

/// Opt-in offline wake-word trigger coordinator ("Clip that") with cooldown debouncing
/// and token-level word-boundary matching.
#[derive(Debug, Clone)]
pub struct WakeWordGuard {
    phrase: String,
    phrase_tokens: Vec<String>,
    pub enabled: bool,
    pub cooldown_ms: i64,
    last_trigger_ms: Option<i64>,
}

impl WakeWordGuard {
    pub fn new(phrase: impl Into<String>, enabled: bool) -> Self {
        let raw = phrase.into();
        let phrase_tokens = tokenize_words(&raw);
        let normalized = phrase_tokens.join(" ");
        Self {
            phrase: normalized,
            phrase_tokens,
            enabled,
            cooldown_ms: 4_000,
            last_trigger_ms: None,
        }
    }

    pub fn phrase(&self) -> &str {
        &self.phrase
    }

    pub fn set_phrase(&mut self, phrase: impl Into<String>) {
        let raw = phrase.into();
        self.phrase_tokens = tokenize_words(&raw);
        self.phrase = self.phrase_tokens.join(" ");
        self.last_trigger_ms = None;
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if self.enabled != enabled {
            self.enabled = enabled;
            self.last_trigger_ms = None;
        }
    }

    pub fn reset_cooldown(&mut self) {
        self.last_trigger_ms = None;
    }

    pub fn check_utterance(&mut self, utterance: &str, now_ms: i64) -> bool {
        if !self.enabled || self.phrase_tokens.is_empty() {
            return false;
        }
        let cooldown = self.cooldown_ms.max(0) as u64;
        if let Some(last) = self.last_trigger_ms {
            if now_ms < last || now_ms.abs_diff(last) < cooldown {
                return false;
            }
        }
        let words = tokenize_words(utterance);
        let matched = words.len() >= self.phrase_tokens.len()
            && words
                .windows(self.phrase_tokens.len())
                .any(|w| w == self.phrase_tokens.as_slice());
        if matched {
            self.last_trigger_ms = Some(now_ms);
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_srt_into_editable_caption_segments() {
        let srt = "\u{FEFF}1\r\n00:00:01,25 --> 00:00:03,800 X1:100 Y1:50\r\n<i>{\\an8}Nice clutch!</i>\r\n   \r\n2\n00:00:04.5 --> 00:00:06.100\n<b>  </b>\n\n3\n00:00:06.2 --> 00:00:08.000\nClip that!\n";
        let segs = parse_srt_segments(srt);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].start_ms, 1250);
        assert_eq!(segs[0].end_ms, 3800);
        assert_eq!(segs[0].text, "Nice clutch!");
        assert_eq!(segs[1].start_ms, 6200);
        assert_eq!(segs[1].text, "Clip that!");
    }

    #[test]
    fn rejects_malformed_or_inverted_srt_timestamps() {
        let bad = "1\n00:99:00,000 --> 00:00:05,000\nBad minute\n\n2\n00:00:05,000 --> 00:00:03,000\nInverted\n\n3\n-00:00:01,000 --> 00:00:02,000\nNegative\n";
        assert!(parse_srt_segments(bad).is_empty());
    }

    #[test]
    fn wake_snippet_wav_header_is_valid_pcm16_mono() {
        let wav = pcm16_wav_bytes(&[0.0, 1.0, -1.0, 2.0], 16_000);
        assert_eq!(wav.len(), 44 + 8);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u16::from_le_bytes([wav[22], wav[23]]), 1);
        assert_eq!(
            u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]),
            16_000
        );
        assert_eq!(i16::from_le_bytes([wav[46], wav[47]]), 32767);
        assert_eq!(i16::from_le_bytes([wav[50], wav[51]]), 32767);

        // Quiet speech is normalized up toward 0.85 peak (capped at 20x) and silence-padded.
        let padded = prepare_wake_audio(&[0.02, -0.02]);
        assert_eq!(padded.len(), 2 + 8_000);
        assert_eq!(padded[0], 0.0);
        assert!((padded[4_000] - 0.40).abs() < 0.01);
    }

    #[test]
    fn wake_word_respects_opt_in_word_boundaries_and_cooldown() {
        let mut ww = WakeWordGuard::new("Clip   that", false);
        assert!(!ww.check_utterance("yo clip that!", 0));
        ww.set_enabled(true);
        assert!(!ww.check_utterance("unclip thatcher", 0));
        assert!(!ww.check_utterance("clip that's crazy", 0));
        assert!(!ww.check_utterance("un-clip that", 0));
        assert!(ww.check_utterance("yo, Clip, that!", 0));
        assert!(!ww.check_utterance("clip that again", 2500));
        assert!(ww.check_utterance("clip  that now", 6000));

        // Changing phrase clears stale cooldown immediately
        ww.set_phrase("Save replay");
        assert!(ww.check_utterance("Save replay!", 6100));

        let mut punct_only = WakeWordGuard::new("!!!", true);
        assert!(!punct_only.check_utterance("anything !!!", 0));
    }
}
