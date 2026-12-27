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
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use truongclips_core::{CaptionSegment, CaptionWord};
use truongclips_media::{
    locate_binary, run_binary_cancellable_background,
    run_binary_cancellable_background_with_stderr_lines, run_ffmpeg_cancellable,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CaptionEngine {
    #[default]
    Whisper,
    Parakeet,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WhisperModelSpec {
    pub id: String,
    #[serde(default)]
    pub engine: CaptionEngine,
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
        "parakeet-tdt-110m-en" => {
            Some("f628312e9fdf8686374cb01a69425c41732529d540860311f16f37cbc32cfe9b")
        }
        "parakeet-tdt-0.6b-v2" => {
            Some("6fc4426b54aa549a0019b8a75b8dea59164e71790a37ac56a045ad57f915f714")
        }
        "parakeet-tdt-0.6b-v3" => {
            Some("1495e91b59d7fc53ddca91f3431758ec99f8fa253fdb0e1e851be0f72b14b0f9")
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

fn has_valid_bzip2_magic(prefix: &[u8]) -> bool {
    prefix.len() >= 3 && &prefix[..3] == b"BZh"
}

const PARAKEET_REQUIRED_FILES: [(&str, u64); 4] = [
    ("encoder.int8.onnx", 20 * 1024 * 1024),
    ("decoder.int8.onnx", 100 * 1024),
    ("joiner.int8.onnx", 50 * 1024),
    ("tokens.txt", 100),
];

fn is_valid_installed_model(path: &Path, spec: &WhisperModelSpec) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if meta.file_type().is_symlink() {
        return false;
    }
    match spec.engine {
        CaptionEngine::Whisper => {
            if !meta.is_file() || meta.len() < min_expected_model_bytes(spec.size_mb) {
                return false;
            }
            let Ok(mut f) = fs::File::open(path) else {
                return false;
            };
            let mut prefix = [0u8; 4];
            f.read_exact(&mut prefix).is_ok() && has_valid_ggml_magic(&prefix)
        }
        CaptionEngine::Parakeet => {
            if !meta.is_dir() {
                return false;
            }
            PARAKEET_REQUIRED_FILES.iter().all(|(name, min_len)| {
                let p = path.join(name);
                fs::symlink_metadata(&p).is_ok_and(|m| {
                    m.is_file() && !m.file_type().is_symlink() && m.len() >= *min_len
                })
            })
        }
    }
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
            engine: CaptionEngine::Whisper,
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
            engine: CaptionEngine::Whisper,
            label: "Base (Multilingual, fast)".into(),
            size_mb: 142,
            filename: "ggml-base.bin".into(),
            download_url:
                "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin".into(),
            multilingual: true,
            installed: false,
        },
        WhisperModelSpec {
            id: "small.en".into(),
            engine: CaptionEngine::Whisper,
            label: "Small (English, balanced)".into(),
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
            engine: CaptionEngine::Whisper,
            label: "Large v3 Turbo Q5 (Multilingual, highest accuracy)".into(),
            size_mb: 547,
            filename: "ggml-large-v3-turbo-q5_0.bin".into(),
            download_url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-large-v3-turbo-q5_0.bin".into(),
            multilingual: true,
            installed: false,
        },
        WhisperModelSpec {
            id: "parakeet-tdt-110m-en".into(),
            engine: CaptionEngine::Parakeet,
            label: "Parakeet TDT 110M (English, fastest)".into(),
            size_mb: 103,
            filename: "parakeet-tdt-110m-en".into(),
            download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet_tdt_transducer_110m-en-36000-int8.tar.bz2".into(),
            multilingual: false,
            installed: false,
        },
        WhisperModelSpec {
            id: "parakeet-tdt-0.6b-v2".into(),
            engine: CaptionEngine::Parakeet,
            label: "Parakeet TDT 0.6B v2 (English, balanced)".into(),
            size_mb: 460,
            filename: "parakeet-tdt-0.6b-v2".into(),
            download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v2-int8.tar.bz2".into(),
            multilingual: false,
            installed: false,
        },
        WhisperModelSpec {
            id: "parakeet-tdt-0.6b-v3".into(),
            engine: CaptionEngine::Parakeet,
            label: "Parakeet TDT 0.6B v3 (25 languages, highest accuracy)".into(),
            size_mb: 465,
            filename: "parakeet-tdt-0.6b-v3".into(),
            download_url: "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/sherpa-onnx-nemo-parakeet-tdt-0.6b-v3-int8.tar.bz2".into(),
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
        match spec.engine {
            CaptionEngine::Whisper => {
                let dest_for_hash = dest.clone();
                let existing_sha =
                    tokio::task::spawn_blocking(move || sha256_regular_file(&dest_for_hash))
                        .await
                        .ok()
                        .and_then(Result::ok);
                if existing_sha.as_deref() == Some(expected_sha) {
                    return Ok(dest);
                }
            }
            CaptionEngine::Parakeet => {
                return Ok(dest);
            }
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
                return attempt.error("Too many redirects while downloading captions model");
            }
            let host = attempt.url().host_str().unwrap_or("").to_ascii_lowercase();
            let allowed = host == "huggingface.co"
                || host.ends_with(".huggingface.co")
                || host == "hf.co"
                || host.ends_with(".hf.co")
                || host == "github.com"
                || host.ends_with(".githubusercontent.com")
                || host.ends_with(".cloudfront.net")
                || (host.contains(".s3.") && host.ends_with(".amazonaws.com"));
            if allowed && attempt.url().scheme() == "https" {
                attempt.follow()
            } else {
                attempt.error("Blocked redirect to untrusted host during model download")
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

    let magic_ok = |buf: &[u8]| match spec.engine {
        CaptionEngine::Whisper => has_valid_ggml_magic(buf),
        CaptionEngine::Parakeet => has_valid_bzip2_magic(buf),
    };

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
            if header_buf.len() == 4 && !magic_ok(&header_buf) {
                return Err(AiError::DownloadFailed(match spec.engine {
                    CaptionEngine::Whisper => {
                        "Downloaded file does not have a valid GGML Whisper model header.".into()
                    }
                    CaptionEngine::Parakeet => {
                        "Downloaded file is not a valid Parakeet .tar.bz2 model archive.".into()
                    }
                }));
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

    if downloaded < min_bytes || !magic_ok(&header_buf) {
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

    if spec.engine == CaptionEngine::Parakeet {
        let archive_for_extract = part_path.clone();
        let stage_dir = models_dir.join(format!(
            "{}.{}.{}.stage",
            spec.filename,
            std::process::id(),
            seq
        ));
        let stage_for_extract = stage_dir.clone();
        let dest_for_swap = dest.clone();
        let spec_for_check = spec.clone();
        tokio::task::spawn_blocking(move || -> Result<(), AiError> {
            extract_parakeet_archive(&archive_for_extract, &stage_for_extract)?;
            if !is_valid_installed_model(&stage_for_extract, &spec_for_check) {
                let _ = fs::remove_dir_all(&stage_for_extract);
                return Err(AiError::DownloadFailed(
                    "Extracted Parakeet model is missing required ONNX files.".into(),
                ));
            }
            if dest_for_swap.exists() {
                if fs::symlink_metadata(&dest_for_swap).is_ok_and(|m| m.file_type().is_symlink()) {
                    let _ = fs::remove_dir_all(&stage_for_extract);
                    return Err(AiError::DownloadFailed(
                        "Refusing to overwrite symlinked Parakeet directory.".into(),
                    ));
                }
                let _ = fs::remove_dir_all(&dest_for_swap);
            }
            if let Err(err) = fs::rename(&stage_for_extract, &dest_for_swap) {
                let _ = fs::remove_dir_all(&stage_for_extract);
                return Err(AiError::Io(err));
            }
            Ok(())
        })
        .await
        .map_err(|e| AiError::DownloadFailed(e.to_string()))??;
        // Let `part_guard` clean up the downloaded .tar.bz2 archive automatically.
        return Ok(dest);
    }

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

/// Safely extracts ONLY the 4 required regular Parakeet ONNX files (`encoder.int8.onnx`,
/// `decoder.int8.onnx`, `joiner.int8.onnx`, `tokens.txt`) from a verified `.tar.bz2` archive,
/// rejecting symlinks, path traversal, and oversized files.
fn extract_parakeet_archive(archive_path: &Path, stage_dir: &Path) -> Result<(), AiError> {
    const MAX_SINGLE_FILE_BYTES: u64 = 1_500 * 1024 * 1024;
    fs::create_dir_all(stage_dir)?;
    let file = fs::File::open(archive_path)?;
    let decoder = bzip2::read::BzDecoder::new(file);
    let mut archive = tar::Archive::new(decoder);

    for entry_res in archive.entries()? {
        let entry = entry_res?;
        if !entry.header().entry_type().is_file() {
            continue;
        }
        let size = entry.header().size()?;
        if size > MAX_SINGLE_FILE_BYTES {
            return Err(AiError::DownloadFailed(
                "Parakeet archive contains an unexpectedly large file.".into(),
            ));
        }
        let path = entry.path()?;
        let Some(leaf) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !PARAKEET_REQUIRED_FILES.iter().any(|(req, _)| *req == leaf) {
            continue;
        }
        let out_path = stage_dir.join(leaf);
        let mut out_file = fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(&out_path)?;
        std::io::copy(&mut entry.take(MAX_SINGLE_FILE_BYTES + 1), &mut out_file)?;
        out_file.sync_all()?;
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TranscriptionProgress {
    pub stage: String,
    pub progress_pct: u8,
    pub detail: String,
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
    transcribe_clip_track_with_progress(
        clip_path,
        track_index,
        models_dir,
        model_id,
        work_dir,
        cancel,
        |_| {},
    )
}

/// Same as [`transcribe_clip_track`], emitting real-time stage & percentage progress updates,
/// skipping long silent sections via adaptive RMS speech detection so large models never anchor
/// captions to `0:00` across leading silence, and suppressing non-speech hallucination artifacts.
pub fn transcribe_clip_track_with_progress<F>(
    clip_path: &Path,
    track_index: u32,
    models_dir: &Path,
    model_id: &str,
    work_dir: &Path,
    cancel: Option<&AtomicBool>,
    on_progress: F,
) -> Result<Vec<CaptionSegment>, AiError>
where
    F: FnMut(TranscriptionProgress) + Send + 'static,
{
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
    let runtime_bin = match spec.engine {
        CaptionEngine::Whisper => locate_binary("whisper-cli").ok_or(AiError::RuntimeNotFound)?,
        CaptionEngine::Parakeet => {
            locate_binary("sherpa-onnx-offline").ok_or(AiError::RuntimeNotFound)?
        }
    };

    let progress_cb = Arc::new(Mutex::new(on_progress));
    let emit = |stage: &str, pct: u8, detail: String| {
        if let Ok(mut cb) = progress_cb.lock() {
            cb(TranscriptionProgress {
                stage: stage.to_string(),
                progress_pct: pct.min(100),
                detail,
            });
        }
    };

    emit("extracting", 5, "Extracting audio track…".into());

    fs::create_dir_all(work_dir)?;
    verify_safe_dir(work_dir)?;
    let seq = WORK_SEQ.fetch_add(1, Ordering::Relaxed);
    let run_dir = work_dir.join(format!("whisper_run_{}_{}", std::process::id(), seq));
    fs::create_dir(&run_dir)?;
    let _dir_guard = TempDirGuard(run_dir.clone());

    let wav_path = run_dir.join("input_16k.wav");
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

    emit("analyzing", 14, "Detecting speech…".into());

    // Analyze 16 kHz mono PCM samples to locate active speech clusters and build an RMS envelope.
    let mut audio = CaptionAudio::open(&wav_path)?;
    let total_ms = (audio.bytes / 32) as i64;
    let rms_frames = audio.envelope(cancel)?;
    let speech_analysis = detect_speech_clusters(&rms_frames, total_ms);

    if matches!(speech_analysis.clusters, SpeechClusters::Silent) {
        emit("done", 100, "No speech detected.".into());
        return Ok(Vec::new());
    }

    let threads = std::thread::available_parallelism()
        .map(|n| (n.get() / 2).clamp(2, 8))
        .unwrap_or(4)
        .to_string();

    if spec.engine == CaptionEngine::Parakeet {
        let segments = transcribe_parakeet_chunks(
            &runtime_bin,
            &model_path,
            &wav_path,
            &mut audio,
            total_ms,
            &speech_analysis.clusters,
            &run_dir,
            &threads,
            cancel,
            &emit,
        )?;
        emit("formatting", 97, "Preparing captions…".into());
        return Ok(segments);
    }

    let clusters: Vec<(i64, i64)> = match speech_analysis.clusters {
        SpeechClusters::Silent => unreachable!(),
        SpeechClusters::Regions(regions) => regions,
        SpeechClusters::FullTrack => vec![(0, total_ms.max(1))],
    };

    let lang = if spec.multilingual { "auto" } else { "en" };

    let total_clusters = clusters.len().max(1);
    let mut all_segments: Vec<CaptionSegment> = Vec::new();

    for (cluster_idx, &(cluster_start_ms, cluster_end_ms)) in clusters.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(AiError::Media(truongclips_media::MediaError::Cancelled));
        }

        let base_pct = 18u8 + ((cluster_idx * 76) / total_clusters) as u8;
        let next_pct = 18u8 + (((cluster_idx + 1) * 76) / total_clusters) as u8;
        let chunk_label = if total_clusters > 1 {
            format!(
                "Transcribing speech ({}/{})…",
                cluster_idx + 1,
                total_clusters
            )
        } else {
            "Transcribing speech…".into()
        };
        emit("transcribing", base_pct, chunk_label.clone());

        let (input_wav, cluster_audio_secs) = if cluster_start_ms == 0
            && cluster_end_ms >= total_ms.saturating_sub(100)
        {
            (wav_path.clone(), (total_ms.max(0) / 1_000) as u64)
        } else {
            let sub_wav = run_dir.join(format!("speech_{cluster_idx}.wav"));
            let count = audio.write_range(&sub_wav, cluster_start_ms, cluster_end_ms, cancel)?;
            if count == 0 {
                continue;
            }
            let secs = count / 16_000;
            (sub_wav, secs)
        };

        let out_prefix = run_dir.join(format!("captions_out_{cluster_idx}"));
        let whisper_timeout =
            Duration::from_secs((cluster_audio_secs.saturating_mul(4) + 5 * 60).max(15 * 60));

        let build_whisper_args = |disable_gpu: bool| -> Vec<OsString> {
            let mut args: Vec<OsString> = vec![
                OsString::from("-m"),
                model_path.as_os_str().to_os_string(),
                OsString::from("-f"),
                input_wav.as_os_str().to_os_string(),
                OsString::from("-l"),
                OsString::from(lang),
                OsString::from("-t"),
                OsString::from(&threads),
                OsString::from("-sns"),
                OsString::from("-ml"),
                OsString::from("60"),
                OsString::from("-sow"),
                OsString::from("-pp"),
                OsString::from("-osrt"),
                OsString::from("-of"),
                out_prefix.as_os_str().to_os_string(),
            ];
            if disable_gpu {
                args.push(OsString::from("-ng"));
            }
            args
        };

        let run_whisper = |disable_gpu: bool| {
            let args = build_whisper_args(disable_gpu);
            let cb_for_stderr = Arc::clone(&progress_cb);
            let span = next_pct.saturating_sub(base_pct);
            let label_for_stderr = if disable_gpu {
                format!("{chunk_label} (CPU fallback)")
            } else {
                chunk_label.clone()
            };
            run_binary_cancellable_background_with_stderr_lines(
                &runtime_bin,
                &args,
                whisper_timeout,
                cancel,
                64 * 1024,
                64 * 1024,
                move |line| {
                    if let Some(local_pct) = parse_whisper_progress_line(line) {
                        let mapped =
                            base_pct + ((u16::from(local_pct) * u16::from(span)) / 100) as u8;
                        if let Ok(mut cb) = cb_for_stderr.lock() {
                            cb(TranscriptionProgress {
                                stage: "transcribing".into(),
                                progress_pct: mapped.min(95),
                                detail: label_for_stderr.clone(),
                            });
                        }
                    }
                },
            )
        };

        // Run GPU-accelerated `whisper-cli` (Vulkan on Windows, Metal on macOS) and automatically
        // fall back to CPU (`-ng`) if a GPU driver or VRAM limit causes a failure.
        let (mut status, mut stdout, mut stderr) = run_whisper(false)?;
        if !status.success() && !cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            let (fb_status, fb_stdout, fb_stderr) = run_whisper(true)?;
            status = fb_status;
            stdout = fb_stdout;
            stderr = fb_stderr;
        }

        if !status.success() {
            return Err(AiError::ExecutionFailed(summarize_cli_error(
                &stderr,
                &stdout,
                "whisper-cli",
                status,
            )));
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
        for mut seg in parse_srt_segments(&raw_srt) {
            if is_non_speech_artifact(&seg.text) {
                continue;
            }
            seg.start_ms = seg.start_ms.saturating_add(cluster_start_ms).max(0);
            seg.end_ms = seg.end_ms.saturating_add(cluster_start_ms);
            if total_ms > 0 {
                seg.end_ms = seg.end_ms.min(total_ms);
            }
            if seg.end_ms <= seg.start_ms {
                continue;
            }
            if let Some((tight_start, tight_end)) = tighten_segment_to_speech(
                seg.start_ms,
                seg.end_ms,
                &rms_frames,
                speech_analysis.low_thr,
            ) {
                seg.start_ms = tight_start;
                seg.end_ms = tight_end;
            }
            all_segments.push(seg);
        }
    }

    all_segments.sort_by_key(|s| (s.start_ms, s.end_ms));
    for (idx, seg) in all_segments.iter_mut().enumerate() {
        seg.id = (idx + 1) as u32;
    }

    emit("formatting", 97, "Preparing captions…".into());
    Ok(all_segments)
}

const RMS_FRAME_MS: i64 = 50;
const RMS_FRAME_SAMPLES: usize = 800; // 50 ms at 16 kHz

enum SpeechClusters {
    Silent,
    Regions(Vec<(i64, i64)>),
    FullTrack,
}

struct SpeechAnalysis {
    clusters: SpeechClusters,
    low_thr: f32,
}

/// FFmpeg writes 16 kHz mono PCM. Keep only the speech envelope (20 floats
/// per second). Loading both a WAV and an i16 copy cost ~220 MiB per hour.
struct CaptionAudio {
    file: fs::File,
    data: u64,
    bytes: u64,
}

impl CaptionAudio {
    fn open(path: &Path) -> Result<Self, AiError> {
        use std::io::{Seek, SeekFrom};
        let mut file = fs::File::open(path)?;
        let size = file.metadata()?.len();
        let mut riff = [0; 12];
        file.read_exact(&mut riff)?;
        let invalid = || AiError::ExecutionFailed("Invalid extracted audio.".into());
        if &riff[..4] != b"RIFF" || &riff[8..] != b"WAVE" {
            return Err(invalid());
        }
        let mut header = [0; 8];
        loop {
            file.read_exact(&mut header)?;
            let len = u64::from(u32::from_le_bytes(header[4..].try_into().unwrap()));
            let data = file.stream_position()?;
            if len > size.saturating_sub(data) {
                return Err(invalid());
            }
            if &header[..4] == b"data" {
                return Ok(Self {
                    file,
                    data,
                    bytes: len & !1,
                });
            }
            file.seek(SeekFrom::Current((len + len % 2) as i64))?;
        }
    }

    fn check(cancel: Option<&AtomicBool>) -> Result<(), AiError> {
        if cancel.is_some_and(|c| c.load(Ordering::Acquire)) {
            return Err(AiError::Media(truongclips_media::MediaError::Cancelled));
        }
        Ok(())
    }

    fn envelope(&mut self, cancel: Option<&AtomicBool>) -> Result<Vec<f32>, AiError> {
        use std::io::{Seek, SeekFrom};
        self.file.seek(SeekFrom::Start(self.data))?;
        let stride = 2 * RMS_FRAME_SAMPLES;
        let mut scratch = vec![0u8; stride * 64];
        let count = self.bytes as usize / stride;
        let mut frames = Vec::with_capacity(count);
        while frames.len() < count {
            Self::check(cancel)?;
            let take = (count - frames.len()).min(64) * stride;
            self.file.read_exact(&mut scratch[..take])?;
            for frame in scratch[..take].chunks_exact(stride) {
                let sum: f64 = frame
                    .chunks_exact(2)
                    .map(|b| {
                        let f = f64::from(i16::from_le_bytes([b[0], b[1]])) / 32768.0;
                        f * f
                    })
                    .sum();
                frames.push((sum / RMS_FRAME_SAMPLES as f64).sqrt() as f32);
            }
        }
        Ok(frames)
    }

    fn write_range(
        &mut self,
        dest: &Path,
        from: i64,
        to: i64,
        cancel: Option<&AtomicBool>,
    ) -> Result<u64, AiError> {
        use std::io::{Seek, SeekFrom, Write};
        let offset = |ms: i64| (ms.max(0) as u64).saturating_mul(32).min(self.bytes);
        let start = offset(from);
        let mut remain = offset(to).saturating_sub(start);
        let samples = remain / 2;
        if remain == 0 {
            return Ok(0);
        }
        Self::check(cancel)?;
        self.file.seek(SeekFrom::Start(self.data + start))?;
        let mut out = fs::File::create(dest)?;
        out.write_all(&pcm_header(remain as u32, 16_000))?;
        let mut buf = [0u8; 64 * 1024];
        while remain > 0 {
            Self::check(cancel)?;
            let n = remain.min(buf.len() as u64) as usize;
            self.file.read_exact(&mut buf[..n])?;
            out.write_all(&buf[..n])?;
            remain -= n as u64;
        }
        Ok(samples)
    }
}

#[test]
fn caption_streaming_preserves_rms_sample_ranges_and_cancellation() {
    let path = std::env::temp_dir().join(format!(
        "tc-{}-envelope-{}.wav",
        std::process::id(),
        WORK_SEQ.fetch_add(1, Ordering::Relaxed)
    ));
    let output = path.with_extension("clip.wav");
    let _guard = TempFileGuard::new(path.clone());
    let _out_guard = TempFileGuard::new(output.clone());
    let mut wave = pcm_header(320_006, 16_000);
    wave.extend((0..160003).flat_map(|i| (if i < 800 { 0i16 } else { -16384i16 }).to_le_bytes()));
    fs::write(&path, &wave).unwrap();
    let mut pcm = CaptionAudio::open(&path).unwrap();
    let env = pcm.envelope(None).unwrap();
    assert_eq!(env.len(), 200);
    assert_eq!(env[0], 0.0);
    assert!(env[1..].iter().all(|v| *v == 0.5));
    assert_eq!(pcm.write_range(&output, 27, 8150, None).unwrap(), 8123 * 16);
    assert_eq!(
        &fs::read(&output).unwrap()[44..],
        &wave[44 + 27 * 32..44 + 8150 * 32]
    );
    let cancel = AtomicBool::new(true);
    assert!(pcm.envelope(Some(&cancel)).is_err());
    assert!(pcm.write_range(&output, 0, 100, Some(&cancel)).is_err());
}

fn pcm_header(data_len: u32, rate: u32) -> Vec<u8> {
    let mut out = Vec::with_capacity(44);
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
    out
}

fn detect_speech_clusters(rms_frames: &[f32], total_ms: i64) -> SpeechAnalysis {
    if rms_frames.is_empty() || total_ms <= 0 {
        return SpeechAnalysis {
            clusters: SpeechClusters::FullTrack,
            low_thr: 0.0025,
        };
    }
    // Select the same percentiles without sorting an hour of 50 ms windows.
    let mut sorted = rms_frames.to_vec();
    let len = sorted.len();
    let p25 = *sorted.select_nth_unstable_by(len / 4, f32::total_cmp).1;
    let p95 = *sorted
        .select_nth_unstable_by(len * 95 / 100, f32::total_cmp)
        .1;
    // Voice chat is often silent for more than 95% of a long clip. In
    // that case look for a sustained callout rather than treating the
    // entire track as silence. Isolated clicks should still be ignored.
    let sparse = p95 < 0.0018;
    let high_thr = (p25 * 4.5).max(p95 * 0.14).clamp(0.0038, 0.025);
    let low_thr = (high_thr * 0.55).max(0.0022);

    let mut active = vec![false; rms_frames.len()];
    let mut in_speech = false;
    for (i, &r) in rms_frames.iter().enumerate() {
        if !in_speech && r >= high_thr {
            in_speech = true;
        } else if in_speech && r < low_thr {
            in_speech = false;
        }
        active[i] = in_speech;
    }

    let mut raw: Vec<(i64, i64)> = Vec::new();
    let mut i = 0usize;
    while i < active.len() {
        if active[i] {
            let mut j = i;
            while j < active.len() && active[j] {
                j += 1;
            }
            let s_ms = ((i as i64) * RMS_FRAME_MS - 300).max(0);
            let e_ms = ((j as i64) * RMS_FRAME_MS + 350).min(total_ms);
            if e_ms - s_ms >= 250 && (!sparse || j - i >= 3) {
                raw.push((s_ms, e_ms));
            }
            i = j;
        } else {
            i += 1;
        }
    }

    if raw.is_empty() {
        return SpeechAnalysis {
            clusters: SpeechClusters::Silent,
            low_thr,
        };
    }

    let merge_with_gap = |gap_ms: i64| -> Vec<(i64, i64)> {
        let mut merged: Vec<(i64, i64)> = Vec::new();
        for (s, e) in &raw {
            if let Some(last) = merged.last_mut() {
                if s - last.1 <= gap_ms && e - last.0 <= 28_000 {
                    last.1 = *e;
                    continue;
                }
            }
            merged.push((*s, *e));
        }
        merged
    };

    // Merge short pauses so natural sentences stay in one Whisper call, while splitting across
    // multi-second dead silence. If a clip has lots of continuous/noisy audio (>5 clusters),
    // widen the merge window or pass the whole track to avoid redundant model reloads.
    let mut clusters = merge_with_gap(2_200);
    if clusters.len() > 5 {
        clusters = merge_with_gap(5_000);
    }
    if clusters.len() > 6 {
        return SpeechAnalysis {
            clusters: SpeechClusters::FullTrack,
            low_thr,
        };
    }

    SpeechAnalysis {
        clusters: SpeechClusters::Regions(clusters),
        low_thr,
    }
}

/// Trims leading and trailing dead silence off a Whisper caption segment using the actual 50 ms
/// RMS envelope, keeping a comfortable speech pad (~150 ms) on both sides.
fn tighten_segment_to_speech(
    start_ms: i64,
    end_ms: i64,
    rms_frames: &[f32],
    low_thr: f32,
) -> Option<(i64, i64)> {
    if rms_frames.is_empty() || end_ms <= start_ms {
        return None;
    }
    let first_idx = ((start_ms.max(0) / RMS_FRAME_MS) as usize).min(rms_frames.len() - 1);
    let last_idx = (((end_ms.max(start_ms) + RMS_FRAME_MS - 1) / RMS_FRAME_MS) as usize)
        .saturating_sub(1)
        .min(rms_frames.len() - 1);
    if last_idx < first_idx {
        return None;
    }
    let active_first = (first_idx..=last_idx).find(|&idx| rms_frames[idx] >= low_thr)?;
    let active_last = (first_idx..=last_idx)
        .rev()
        .find(|&idx| rms_frames[idx] >= low_thr)?;
    let tightened_start = ((active_first as i64) * RMS_FRAME_MS - 150).max(start_ms);
    let tightened_end = (((active_last + 1) as i64) * RMS_FRAME_MS + 200).min(end_ms);
    if tightened_end > tightened_start {
        Some((tightened_start, tightened_end))
    } else {
        None
    }
}

/// Filters out pure non-speech Whisper artifacts such as `[BLANK_AUDIO]`, `>> [BLANK_AUDIO]`,
/// `(keyboard clicking)`, `[Music]`, or `(silence)` while preserving real spoken captions.
fn is_non_speech_artifact(text: &str) -> bool {
    let trimmed = text.trim().trim_start_matches('>').trim();
    if trimmed.is_empty() {
        return true;
    }
    let is_bracketed = (trimmed.starts_with('[') && trimmed.ends_with(']'))
        || (trimmed.starts_with('(') && trimmed.ends_with(')'));
    if !is_bracketed {
        return false;
    }
    let inner = trimmed[1..trimmed.len() - 1].trim().to_ascii_lowercase();
    inner.is_empty()
        || inner.contains("blank_audio")
        || inner.contains("blank audio")
        || inner.contains("silence")
        || inner.contains("inaudible")
        || inner.contains("clicking")
        || inner.contains("keyboard")
        || inner.contains("music")
        || inner.contains("applause")
        || inner.contains("static")
        || inner.contains("noise")
        || inner.contains("no_speech")
        || inner.contains("no speech")
}

fn parse_whisper_progress_line(line: &str) -> Option<u8> {
    let idx = line.find("progress =")?;
    let after = line[idx + "progress =".len()..].trim();
    let num_str = after.strip_suffix('%').unwrap_or(after).trim();
    let pct: u16 = num_str.parse().ok()?;
    Some(pct.min(100) as u8)
}

#[derive(Debug, Deserialize)]
struct ParakeetJsonOutput {
    #[serde(default)]
    text: String,
    #[serde(default)]
    tokens: Vec<String>,
    #[serde(default)]
    timestamps: Vec<f64>,
    #[serde(default)]
    durations: Vec<f64>,
}

/// Runs bundled `sherpa-onnx-offline` with an installed NVIDIA Parakeet TDT ONNX model.
/// Processes normal clips (<= 75 s) in a single pass and chunks longer clips into <= 75 s
/// windows passed in one invocation so the ONNX model only loads once.
#[allow(clippy::too_many_arguments)]
fn transcribe_parakeet_chunks<E>(
    sherpa_bin: &Path,
    model_dir: &Path,
    full_wav_path: &Path,
    audio: &mut CaptionAudio,
    total_ms: i64,
    speech: &SpeechClusters,
    run_dir: &Path,
    threads: &str,
    cancel: Option<&AtomicBool>,
    emit: &E,
) -> Result<Vec<CaptionSegment>, AiError>
where
    E: Fn(&str, u8, String),
{
    const MAX_CHUNK_MS: i64 = 75_000;
    let mut chunk_specs: Vec<(PathBuf, i64, i64)> = Vec::new();
    // Sparse chat can span many minutes. Keep the detector's padded
    // intervals and original offsets. Send all windows to one model load.
    let sparse = match speech {
        SpeechClusters::Regions(r)
            if total_ms > 20_000
                && r.iter().map(|(a, b)| b - a).sum::<i64>() < total_ms / 4
                && r.iter().all(|(a, b)| b - a <= MAX_CHUNK_MS) =>
        {
            Some(r)
        }
        _ => None,
    };
    if let Some(ranges) = sparse {
        for (idx, &(start, end)) in ranges.iter().enumerate() {
            let path = run_dir.join(format!("parakeet_chunk_{idx}.wav"));
            if audio.write_range(&path, start, end, cancel)? > 0 {
                chunk_specs.push((path, start, end));
            }
        }
    } else if total_ms <= MAX_CHUNK_MS || audio.bytes == 0 {
        chunk_specs.push((full_wav_path.to_path_buf(), 0, total_ms.max(1)));
    } else {
        let mut offset_ms = 0i64;
        let mut idx = 0usize;
        while offset_ms < total_ms {
            let end_ms = (offset_ms + MAX_CHUNK_MS).min(total_ms);
            let chunk_wav = run_dir.join(format!("parakeet_chunk_{idx}.wav"));
            if audio.write_range(&chunk_wav, offset_ms, end_ms, cancel)? > 0 {
                chunk_specs.push((chunk_wav, offset_ms, end_ms));
                idx += 1;
            }
            offset_ms = end_ms;
        }
    }

    emit(
        "transcribing",
        28,
        "Transcribing with NVIDIA Parakeet…".into(),
    );

    let mut enc_arg = OsString::from("--encoder=");
    enc_arg.push(model_dir.join("encoder.int8.onnx").as_os_str());
    let mut dec_arg = OsString::from("--decoder=");
    dec_arg.push(model_dir.join("decoder.int8.onnx").as_os_str());
    let mut join_arg = OsString::from("--joiner=");
    join_arg.push(model_dir.join("joiner.int8.onnx").as_os_str());
    let mut tok_arg = OsString::from("--tokens=");
    tok_arg.push(model_dir.join("tokens.txt").as_os_str());

    let build_parakeet_args = |provider: &str| -> Vec<OsString> {
        let mut args: Vec<OsString> = vec![
            enc_arg.clone(),
            dec_arg.clone(),
            join_arg.clone(),
            tok_arg.clone(),
            OsString::from("--model-type=nemo_transducer"),
            OsString::from("--decoding-method=greedy_search"),
            OsString::from(format!("--provider={provider}")),
            OsString::from(format!("--num-threads={threads}")),
        ];
        for (wav, _, _) in &chunk_specs {
            args.push(wav.as_os_str().to_os_string());
        }
        args
    };

    let audio_secs = (total_ms.max(0) / 1_000) as u64;
    let timeout = Duration::from_secs((audio_secs.saturating_mul(2) + 5 * 60).max(10 * 60));

    // On Apple Silicon macOS, try CoreML acceleration first and fall back seamlessly to CPU if
    // the ONNX Runtime build or model op rejects CoreML.
    let (status, stdout, stderr) = if cfg!(target_os = "macos") {
        let coreml_args = build_parakeet_args("coreml");
        let res = run_binary_cancellable_background(
            sherpa_bin,
            &coreml_args,
            timeout,
            cancel,
            4 * 1024 * 1024,
            128 * 1024,
        )?;
        if res.0.success() {
            res
        } else {
            let cpu_args = build_parakeet_args("cpu");
            run_binary_cancellable_background(
                sherpa_bin,
                &cpu_args,
                timeout,
                cancel,
                4 * 1024 * 1024,
                128 * 1024,
            )?
        }
    } else {
        let cpu_args = build_parakeet_args("cpu");
        run_binary_cancellable_background(
            sherpa_bin,
            &cpu_args,
            timeout,
            cancel,
            4 * 1024 * 1024,
            128 * 1024,
        )?
    };

    if !status.success() {
        return Err(AiError::ExecutionFailed(summarize_cli_error(
            &stderr,
            &stdout,
            "sherpa-onnx-offline",
            status,
        )));
    }

    emit("transcribing", 92, "Formatting captions…".into());

    let stdout_str = String::from_utf8_lossy(&stdout);
    let parsed_outputs = parse_parakeet_stdout_results(&stdout_str);
    if parsed_outputs.len() != chunk_specs.len() {
        // Without all results the remaining cues cannot be assigned to
        // a safe source time. Never replace a transcript with shifted text.
        return Err(AiError::ExecutionFailed(
            "Incomplete caption results. Try again or choose another model.".into(),
        ));
    }
    let mut all_segments = Vec::new();
    for (idx, parsed) in parsed_outputs.into_iter().enumerate() {
        let (chunk_start_ms, chunk_end_ms) = chunk_specs
            .get(idx)
            .map_or((0, total_ms.max(1)), |(_, s, e)| (*s, *e));
        let mut segs = group_parakeet_tokens_to_captions(&parsed, chunk_start_ms, chunk_end_ms);
        all_segments.append(&mut segs);
    }

    all_segments.sort_by_key(|s| (s.start_ms, s.end_ms));
    for (idx, seg) in all_segments.iter_mut().enumerate() {
        seg.id = (idx + 1) as u32;
    }
    Ok(all_segments)
}

fn summarize_cli_error_text(stderr_str: &str, stdout_str: &str, fallback: &str) -> String {
    const MAX_LEN: usize = 260;

    let raw = if !stderr_str.trim().is_empty() {
        stderr_str
    } else if !stdout_str.trim().is_empty() {
        stdout_str
    } else {
        return fallback.to_string();
    };

    let is_noise_line = |line: &str| -> bool {
        line.starts_with("OfflineRecognizerConfig(")
            || line.starts_with("model_config=")
            || line.starts_with("feat_config=")
            || line.starts_with("lm_config=")
            || line.starts_with("ctc_fst_decoder_config=")
            || line.starts_with("hr=")
            || line.contains("parse-options.cc:")
            || line.contains("ModelConfig(")
    };

    let cleaned: Vec<String> = raw
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !is_noise_line(l))
        .map(|l| {
            if let Some(idx) = l.find("Creating recognizer ...") {
                let tail = l[idx + "Creating recognizer ...".len()..].trim();
                if !tail.is_empty() {
                    return tail.to_string();
                }
            }
            l.to_string()
        })
        .collect();

    let summary = if cleaned.is_empty() {
        raw.lines()
            .rev()
            .map(str::trim)
            .find(|l| !l.is_empty())
            .unwrap_or(fallback)
            .to_string()
    } else {
        let take_n = cleaned.len().min(2);
        cleaned[cleaned.len() - take_n..].join(" ")
    };

    if summary.chars().count() <= MAX_LEN {
        summary
    } else {
        let truncated: String = summary.chars().take(MAX_LEN - 1).collect();
        format!("{truncated}…")
    }
}

fn summarize_cli_error(
    stderr: &[u8],
    stdout: &[u8],
    binary: &str,
    status: std::process::ExitStatus,
) -> String {
    let fallback = format!(
        "{binary} exited with status {}",
        status
            .code()
            .map_or_else(|| "terminated by signal".to_string(), |c| c.to_string())
    );
    summarize_cli_error_text(
        &String::from_utf8_lossy(stderr),
        &String::from_utf8_lossy(stdout),
        &fallback,
    )
}

fn parse_parakeet_stdout_results(stdout: &str) -> Vec<ParakeetJsonOutput> {
    let mut out = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim();
        if trimmed.starts_with('{') && trimmed.ends_with('}') {
            if let Ok(parsed) = serde_json::from_str::<ParakeetJsonOutput>(trimmed) {
                out.push(parsed);
            }
        }
    }
    out
}

/// Converts Parakeet's SentencePiece/BPE tokens and native per-token timestamps/durations into
/// clean, natural 1–2 line subtitle cues aligned tightly to actual speech.
fn group_parakeet_tokens_to_captions(
    result: &ParakeetJsonOutput,
    offset_ms: i64,
    max_end_ms: i64,
) -> Vec<CaptionSegment> {
    const MAX_CUE_CHARS: usize = 54;
    const MAX_CUE_MS: i64 = 4_500;
    const PAUSE_SPLIT_MS: i64 = 750;
    const SENTENCE_PAUSE_MS: i64 = 250;

    if result.tokens.is_empty() || result.timestamps.is_empty() {
        let trimmed = result.text.trim();
        if trimmed.is_empty() || is_non_speech_artifact(trimmed) {
            return Vec::new();
        }
        return vec![CaptionSegment {
            id: 1,
            start_ms: offset_ms.max(0),
            end_ms: max_end_ms.max(offset_ms + 500),
            text: trimmed.to_string(),
            words: Vec::new(),
        }];
    }

    struct WordSpan {
        text: String,
        start_ms: i64,
        end_ms: i64,
    }

    let n = result.tokens.len().min(result.timestamps.len());
    let mut words: Vec<WordSpan> = Vec::new();
    let mut boundary = false;

    for i in 0..n {
        let raw_tok = result.tokens[i].replace('\u{2581}', " ");
        if raw_tok.is_empty() {
            continue;
        }
        let start_s = result.timestamps[i];
        if !start_s.is_finite() || start_s < 0.0 {
            continue;
        }
        let dur_s = result
            .durations
            .get(i)
            .copied()
            .filter(|d| d.is_finite() && *d > 0.0)
            .unwrap_or(0.08);
        let tok_start = offset_ms.saturating_add((start_s * 1_000.0).round() as i64);
        let tok_end = offset_ms
            .saturating_add(((start_s + dur_s) * 1_000.0).round() as i64)
            .max(tok_start + 40);

        // Parakeet emits a standalone space before some words (especially
        // digits). Carry that boundary forward to the next timed token.
        let starts_new_word =
            boundary || raw_tok.starts_with(char::is_whitespace) || words.is_empty();
        boundary = raw_tok.ends_with(char::is_whitespace);
        let piece = raw_tok.trim();
        if piece.is_empty() {
            continue;
        }
        let is_attached_punct = piece.len() == 1
            && matches!(
                piece.as_bytes()[0],
                b'.' | b',' | b'!' | b'?' | b';' | b':' | b'\'' | b')' | b']'
            );

        if starts_new_word && !is_attached_punct {
            words.push(WordSpan {
                text: piece.to_string(),
                start_ms: tok_start,
                end_ms: tok_end,
            });
        } else if let Some(last) = words.last_mut() {
            last.text.push_str(piece);
            last.end_ms = last.end_ms.max(tok_end);
        } else {
            words.push(WordSpan {
                text: piece.to_string(),
                start_ms: tok_start,
                end_ms: tok_end,
            });
        }
    }

    if words.is_empty() {
        return Vec::new();
    }

    let mut cues: Vec<CaptionSegment> = Vec::new();
    let mut cur_text = String::new();
    let mut cur_start = 0i64;
    let mut cur_end = 0i64;
    let mut cur_words: Vec<CaptionWord> = Vec::new();

    let flush_cue = |cues: &mut Vec<CaptionSegment>,
                     text: &mut String,
                     start: i64,
                     end: i64,
                     cue_words: &mut Vec<CaptionWord>| {
        let clean = text.trim().to_string();
        text.clear();
        let taken_words = std::mem::take(cue_words);
        if clean.is_empty() || is_non_speech_artifact(&clean) {
            return;
        }
        let clamped_start = start.max(0);
        let clamped_end = end
            .min(max_end_ms.max(clamped_start + 200))
            .max(clamped_start + 200);
        let words: Vec<CaptionWord> = taken_words
            .into_iter()
            .map(|mut w| {
                w.start_ms = w.start_ms.clamp(clamped_start, clamped_end);
                w.end_ms = w
                    .end_ms
                    .clamp(w.start_ms, clamped_end)
                    .max(w.start_ms + 20)
                    .min(clamped_end);
                w
            })
            .collect();
        cues.push(CaptionSegment {
            id: (cues.len() + 1) as u32,
            start_ms: clamped_start,
            end_ms: clamped_end,
            text: clean,
            words,
        });
    };

    for (idx, w) in words.iter().enumerate() {
        if cur_words.is_empty() {
            cur_text.push_str(&w.text);
            cur_start = w.start_ms;
            cur_end = w.end_ms;
            cur_words.push(CaptionWord {
                text: w.text.clone(),
                start_ms: w.start_ms,
                end_ms: w.end_ms,
            });
        } else {
            let gap = w.start_ms - cur_end;
            let projected_len = cur_text.len() + 1 + w.text.len();
            let projected_dur = w.end_ms - cur_start;
            let prev_ended_sentence = cur_text.ends_with(['.', '!', '?']);
            let should_split = gap >= PAUSE_SPLIT_MS
                || projected_len > MAX_CUE_CHARS
                || projected_dur > MAX_CUE_MS
                || (prev_ended_sentence && (cur_words.len() >= 3 || gap >= SENTENCE_PAUSE_MS));
            if should_split {
                flush_cue(
                    &mut cues,
                    &mut cur_text,
                    cur_start,
                    cur_end.saturating_add(120).min(w.start_ms),
                    &mut cur_words,
                );
                cur_text.push_str(&w.text);
                cur_start = w.start_ms;
                cur_end = w.end_ms;
                cur_words.push(CaptionWord {
                    text: w.text.clone(),
                    start_ms: w.start_ms,
                    end_ms: w.end_ms,
                });
            } else {
                cur_text.push(' ');
                cur_text.push_str(&w.text);
                cur_end = cur_end.max(w.end_ms);
                cur_words.push(CaptionWord {
                    text: w.text.clone(),
                    start_ms: w.start_ms,
                    end_ms: w.end_ms,
                });
            }
        }
        if idx + 1 == words.len() {
            flush_cue(
                &mut cues,
                &mut cur_text,
                cur_start,
                cur_end.saturating_add(180),
                &mut cur_words,
            );
        }
    }

    cues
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
            words: Vec::new(),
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
    // A BELOW_NORMAL process can get no time slice for the whole 15 s
    // deadline in a CPU-bound game. On Windows give only short, VAD-gated
    // commands one normal-priority thread. Captions stay in the background.
    #[cfg(windows)]
    let threads = String::from("1");
    #[cfg(not(windows))]
    let threads = std::thread::available_parallelism()
        .map(|n| n.get().min(2))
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
        // Keep background wake-word listening on CPU so it never competes with fullscreen games for GPU/VRAM.
        "-ng".into(),
    ];
    if let Some(phrase) = prompt_phrase.map(str::trim).filter(|p| !p.is_empty()) {
        args.push("--prompt".into());
        args.push(format!("{phrase}.").into());
    }
    #[cfg(windows)]
    let run_check = truongclips_media::run_binary_cancellable;
    #[cfg(not(windows))]
    let run_check = run_binary_cancellable_background;
    let (status, stdout, stderr) = run_check(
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

    pub fn cooling_down(&self, now_ms: i64) -> bool {
        self.last_trigger_ms.is_some_and(|last| {
            now_ms < last || now_ms.abs_diff(last) < self.cooldown_ms.max(0) as u64
        })
    }

    pub fn check_utterance(&mut self, utterance: &str, now_ms: i64) -> bool {
        if !self.enabled || self.phrase_tokens.is_empty() || self.cooling_down(now_ms) {
            return false;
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
    fn sparse_voice_chat_keeps_short_callouts_and_ignores_isolated_clicks() {
        let mut frames = vec![0.0001; 1700]; // 85 seconds
        frames[10] = 0.7;
        frames[1200..1202].fill(0.2);
        assert!(matches!(
            detect_speech_clusters(&frames, 85000).clusters,
            SpeechClusters::Silent
        ));
        frames[30..54].fill(0.07);
        frames[1600..1624].fill(0.08);
        let SpeechClusters::Regions(regions) = detect_speech_clusters(&frames, 85000).clusters
        else {
            panic!("quiet track lost real callouts");
        };
        assert_eq!(regions, [(1200, 3050), (79700, 81550)]);
    }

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
    fn wake_cooldown_can_be_checked_before_launching_a_worker() {
        let mut guard = WakeWordGuard::new("save that", true);
        assert!(!guard.cooling_down(0));
        assert!(guard.check_utterance("save that!", 150));
        assert!(guard.cooling_down(4149));
        assert!(!guard.cooling_down(4150));
        assert!(guard.check_utterance("please save that", 4150));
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

    #[test]
    fn speech_clustering_skips_leading_silence_and_tightens_stretched_timestamps() {
        // 18 seconds at 50 ms per frame = 360 frames: silence 0..10s, speech 10..12s & 15..17.5s.
        let mut rms = vec![0.0002f32; 360];
        for frame in &mut rms[200..240] {
            *frame = 0.015;
        }
        for frame in &mut rms[300..350] {
            *frame = 0.020;
        }
        let analysis = detect_speech_clusters(&rms, 18_000);
        match analysis.clusters {
            SpeechClusters::Regions(regions) => {
                assert_eq!(regions.len(), 2);
                assert!(regions[0].0 >= 9_500 && regions[0].0 <= 10_000);
                assert!(regions[1].0 >= 14_500 && regions[1].0 <= 15_000);
            }
            _ => panic!("expected 2 distinct speech regions"),
        }

        // If Whisper returned a stretched 0..18s segment, tightening clamps it to actual speech.
        let (ts, te) = tighten_segment_to_speech(0, 18_000, &rms, analysis.low_thr).unwrap();
        assert!((9_800..=10_000).contains(&ts), "tightened start was {ts}");
        assert!((17_500..=17_800).contains(&te), "tightened end was {te}");

        // Purely silent track skips Whisper cleanly.
        let silent = detect_speech_clusters(&vec![0.0001f32; 200], 10_000);
        assert!(matches!(silent.clusters, SpeechClusters::Silent));
    }

    #[test]
    fn filters_non_speech_artifacts_and_parses_whisper_progress_lines() {
        assert!(is_non_speech_artifact("[BLANK_AUDIO]"));
        assert!(is_non_speech_artifact(">> [BLANK_AUDIO]"));
        assert!(is_non_speech_artifact("(keyboard clicking)"));
        assert!(is_non_speech_artifact("[Music]"));
        assert!(!is_non_speech_artifact("Clip that!"));
        assert!(!is_non_speech_artifact("Test test test"));

        assert_eq!(
            parse_whisper_progress_line("whisper_print_progress_callback: progress =  45%"),
            Some(45)
        );
        assert_eq!(
            parse_whisper_progress_line("whisper_print_progress_callback: progress = 100%"),
            Some(100)
        );
        assert_eq!(parse_whisper_progress_line("unrelated log line"), None);
    }

    #[test]
    fn parakeet_catalog_and_token_timestamp_caption_grouping_work_end_to_end() {
        let models = available_whisper_models(None);
        let parakeet_models: Vec<_> = models
            .iter()
            .filter(|m| m.engine == CaptionEngine::Parakeet)
            .collect();
        assert_eq!(parakeet_models.len(), 3);
        for m in &parakeet_models {
            assert!(
                expected_model_sha256(&m.id).is_some(),
                "missing pinned SHA-256 for {}",
                m.id
            );
        }

        // Exact stdout JSON captured from live `sherpa-onnx-offline` Parakeet TDT run
        let raw = r#"{"lang": "", "emotion": "", "event": "", "text": "Test, test, test. Clip that.", "timestamps": [15.84, 16.00, 16.16, 16.24, 16.32, 16.48, 16.64, 16.72, 17.20, 17.36, 17.44, 17.60, 17.84, 17.92], "durations": [0.16, 0.08, 0.08, 0.08, 0.08, 0.08, 0.08, 0.16, 0.16, 0.08, 0.08, 0.08, 0.08, 0.08], "tokens":[" T", "est", ",", " t", "est", ",", " t", "est", ".", " C", "l", "ip", " that", "."]}"#;
        let parsed = parse_parakeet_stdout_results(raw);
        assert_eq!(parsed.len(), 1);
        let cues = group_parakeet_tokens_to_captions(&parsed[0], 0, 18_500);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "Test, test, test.");
        assert_eq!(cues[0].start_ms, 15_840);
        assert!(cues[0].end_ms <= 17_360);
        assert_eq!(cues[1].text, "Clip that.");
        assert_eq!(cues[1].start_ms, 17_360);
        assert!(cues[1].end_ms >= 18_000);
    }

    #[test]
    fn parakeet_preserves_spaces_between_token_groups_in_spoken_durations() {
        let output = r#"{"text":"Clip 30 seconds ago.","timestamps":[0.00,0.16,0.32,0.48,0.56,0.72,0.80,0.96,1.12,1.28,1.44,2.08],"tokens":[" C","li","p"," ","3","0"," sec","ond","s"," a","go","."]}"#;
        let rows = parse_parakeet_stdout_results(output);
        let cues = group_parakeet_tokens_to_captions(&rows[0], 0, 2500);
        assert_eq!(cues[0].text, "Clip 30 seconds ago.");
        assert_eq!(cues[0].words.len(), 4);
        assert_eq!(cues[0].words[1].start_ms, 560);
    }

    #[test]
    fn summarizes_verbose_sherpa_stderr_concisely() {
        let verbose = "\
D:\\a\\sherpa-onnx\\csrc\\parse-options.cc:Read:374 'sherpa-onnx-offline.exe' '--encoder=foo'\n\
OfflineRecognizerConfig(feat_config=FeatureExtractorConfig(sampling_rate=16000))\n\
model_config=OfflineModelConfig(transducer=OfflineTransducerModelConfig(encoder=\"foo\"))\n\
Creating recognizer ... The requested API version [28] is not available.\n";
        let summary = summarize_cli_error_text(verbose, "", "fallback");
        assert_eq!(summary, "The requested API version [28] is not available.");
        assert!(summary.len() <= 260);
    }
}
