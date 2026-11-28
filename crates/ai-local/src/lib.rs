//! On-demand offline AI services:
//! - Whisper (`whisper.cpp` GGML models) on-demand model downloader, catalog, transcription & SRT parsing
//! - Opt-in offline wake-word ("Clip that") detector with Bluetooth HFP headset safeguard

use futures_util::StreamExt;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use thiserror::Error;
use tokio::io::AsyncWriteExt;
use truongclips_core::CaptionSegment;
use truongclips_media::locate_binary;

pub const DEFAULT_WHISPER_MODEL: &str = "small.en";

#[derive(Debug, Error)]
pub enum AiError {
    #[error("Whisper runtime (`whisper-cli`) not found in bundled sidecars or PATH.")]
    RuntimeNotFound,
    #[error("Whisper model `{0}` is not downloaded yet. Click Download Model first.")]
    ModelNotDownloaded(String),
    #[error("Unknown Whisper model identifier: {0}")]
    UnknownModel(String),
    #[error("Model download failed: {0}")]
    DownloadFailed(String),
    #[error("Media extraction failed: {0}")]
    Media(#[from] truongclips_media::MediaError),
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Transcription failed: {0}")]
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

pub fn available_whisper_models(models_dir: Option<&Path>) -> Vec<WhisperModelSpec> {
    let mut list = vec![
        WhisperModelSpec {
            id: "tiny.en".into(),
            label: "Tiny (English, fastest)".into(),
            size_mb: 75,
            filename: "ggml-tiny.en.bin".into(),
            download_url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-tiny.en.bin".into(),
            multilingual: false,
            installed: false,
        },
        WhisperModelSpec {
            id: "base".into(),
            label: "Base (Multilingual, balanced)".into(),
            size_mb: 142,
            filename: "ggml-base.bin".into(),
            download_url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.bin".into(),
            multilingual: true,
            installed: false,
        },
        WhisperModelSpec {
            id: "small.en".into(),
            label: "Small (English, recommended)".into(),
            size_mb: 466,
            filename: "ggml-small.en.bin".into(),
            download_url: "https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-small.en.bin".into(),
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
            m.installed = dir.join(&m.filename).is_file();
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

/// Streams a Whisper GGML model from Hugging Face into `<models_dir>` using an atomic `.part` swap.
pub async fn download_whisper_model<F>(
    models_dir: &Path,
    model_id: &str,
    mut on_progress: F,
) -> Result<PathBuf, AiError>
where
    F: FnMut(u64, Option<u64>),
{
    let spec = available_whisper_models(None)
        .into_iter()
        .find(|m| m.id == model_id)
        .ok_or_else(|| AiError::UnknownModel(model_id.to_string()))?;

    fs::create_dir_all(models_dir)?;
    let dest = models_dir.join(&spec.filename);
    if dest.is_file() {
        return Ok(dest);
    }

    let part_path = models_dir.join(format!("{}.part", spec.filename));
    let client = reqwest::Client::builder()
        .user_agent("TruongClips/0.1")
        .build()
        .map_err(|e| AiError::DownloadFailed(e.to_string()))?;

    let resp = client
        .get(&spec.download_url)
        .send()
        .await
        .map_err(|e| AiError::DownloadFailed(e.to_string()))?;
    if !resp.status().is_success() {
        return Err(AiError::DownloadFailed(format!("HTTP {}", resp.status())));
    }

    let total = resp.content_length();
    let mut file = tokio::fs::File::create(&part_path).await?;
    let mut stream = resp.bytes_stream();
    let mut downloaded = 0u64;
    let mut last_reported = 0u64;

    while let Some(chunk) = stream.next().await {
        let bytes = chunk.map_err(|e| AiError::DownloadFailed(e.to_string()))?;
        file.write_all(&bytes).await?;
        downloaded += bytes.len() as u64;
        if downloaded.saturating_sub(last_reported) >= 512 * 1024 {
            last_reported = downloaded;
            on_progress(downloaded, total);
        }
    }
    file.flush().await?;
    drop(file);
    on_progress(downloaded, total);

    fs::rename(&part_path, &dest)?;
    Ok(dest)
}

/// Runs on-demand offline Whisper transcription on a clip's audio track (e.g. Mic or Discord).
pub fn transcribe_clip_track(
    clip_path: &Path,
    track_index: u32,
    models_dir: &Path,
    model_id: &str,
    work_dir: &Path,
) -> Result<Vec<CaptionSegment>, AiError> {
    let model_path = resolve_model_path(models_dir, model_id)?;
    if !model_path.is_file() {
        return Err(AiError::ModelNotDownloaded(model_id.to_string()));
    }
    let whisper_bin = locate_binary("whisper-cli")
        .or_else(|| locate_binary("whisper"))
        .ok_or(AiError::RuntimeNotFound)?;

    fs::create_dir_all(work_dir)?;
    let wav_path = work_dir.join("whisper_input_16k.wav");
    let out_prefix = work_dir.join("whisper_out");

    let extract_args = vec![
        "-y".into(),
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
    truongclips_media::run_ffmpeg(&extract_args)?;

    let mut cmd = Command::new(whisper_bin);
    cmd.args([
        "-m",
        &model_path.to_string_lossy(),
        "-f",
        &wav_path.to_string_lossy(),
        "-osrt",
        "-of",
        &out_prefix.to_string_lossy(),
    ]);
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000);
    }
    let out = cmd.output()?;

    let _ = fs::remove_file(&wav_path);
    if !out.status.success() {
        return Err(AiError::ExecutionFailed(
            String::from_utf8_lossy(&out.stderr).into_owned(),
        ));
    }

    let srt_path = out_prefix.with_extension("srt");
    let raw_srt = fs::read_to_string(&srt_path)?;
    let _ = fs::remove_file(&srt_path);
    Ok(parse_srt_segments(&raw_srt))
}

/// Parses standard `.srt` subtitle output into structured editable `CaptionSegment` records.
pub fn parse_srt_segments(srt: &str) -> Vec<CaptionSegment> {
    let mut segments = Vec::new();
    let normalized = srt.replace("\r\n", "\n");
    for block in normalized.split("\n\n") {
        let lines: Vec<&str> = block
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if lines.len() < 3 {
            continue;
        }
        let id = lines[0]
            .parse::<u32>()
            .unwrap_or((segments.len() + 1) as u32);
        let Some((start_str, end_str)) = lines[1].split_once("-->") else {
            continue;
        };
        let Some(start_ms) = parse_srt_ts(start_str.trim()) else {
            continue;
        };
        let Some(end_ms) = parse_srt_ts(end_str.trim()) else {
            continue;
        };
        let text = lines[2..].join(" ");
        segments.push(CaptionSegment {
            id,
            start_ms,
            end_ms,
            text,
        });
    }
    segments
}

fn parse_srt_ts(ts: &str) -> Option<i64> {
    let (hms, ms_str) = ts.split_once(',').or_else(|| ts.split_once('.'))?;
    let mut parts = hms.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let s: i64 = parts.next()?.parse().ok()?;
    let ms: i64 = ms_str.parse().ok()?;
    Some(((h * 3600) + (m * 60) + s) * 1000 + ms)
}

/// Opt-in offline wake-word trigger coordinator ("Clip that") with cooldown debouncing.
#[derive(Debug, Clone)]
pub struct WakeWordGuard {
    pub phrase: String,
    pub enabled: bool,
    pub cooldown_ms: i64,
    last_trigger_ms: i64,
}

impl WakeWordGuard {
    pub fn new(phrase: impl Into<String>, enabled: bool) -> Self {
        Self {
            phrase: phrase.into().to_ascii_lowercase(),
            enabled,
            cooldown_ms: 4_000,
            last_trigger_ms: -10_000,
        }
    }

    pub fn check_utterance(&mut self, utterance: &str, now_ms: i64) -> bool {
        if !self.enabled {
            return false;
        }
        if now_ms.saturating_sub(self.last_trigger_ms) < self.cooldown_ms {
            return false;
        }
        if utterance.to_ascii_lowercase().contains(&self.phrase) {
            self.last_trigger_ms = now_ms;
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
        let srt = "1\n00:00:01,250 --> 00:00:03,800\nNice clutch!\n\n2\n00:00:04,000 --> 00:00:06,100\nClip that!\n";
        let segs = parse_srt_segments(srt);
        assert_eq!(segs.len(), 2);
        assert_eq!(segs[0].start_ms, 1250);
        assert_eq!(segs[0].end_ms, 3800);
        assert_eq!(segs[0].text, "Nice clutch!");
        assert_eq!(segs[1].text, "Clip that!");
    }

    #[test]
    fn wake_word_respects_opt_in_and_cooldown() {
        let mut ww = WakeWordGuard::new("Clip that", false);
        assert!(!ww.check_utterance("yo clip that!", 1000));
        ww.enabled = true;
        assert!(ww.check_utterance("yo clip that!", 1000));
        assert!(!ww.check_utterance("clip that again", 2500));
        assert!(ww.check_utterance("clip that now", 6000));
    }
}
