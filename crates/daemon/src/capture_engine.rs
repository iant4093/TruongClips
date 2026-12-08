//! Live cross-platform screen/game capture & hardware encoding supervisor.
//! Runs zero-injection OS capture (DXGI ddagrab / gdigrab on Windows, AVFoundation on macOS)
//! into crash-safe rolling `.mkv` segments with automatic encoder fallback and watchdog recovery.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tracing::{info, warn};
use truongclips_capture_traits::MonitorInfo;
use truongclips_core::{AppConfig, CaptureTarget, EncoderBackend, GpuCapabilities, VideoCodec};
use truongclips_media::{encoder_quality_args, ffmpeg_video_encoder_name, locate_binary};

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;

#[cfg(target_os = "windows")]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

static MANIFEST_SEQ: AtomicU64 = AtomicU64::new(1);

/// Pre-probed platform capture devices so callers can enumerate devices off-lock
/// inside `spawn_blocking` before acquiring the daemon state write lock.
#[derive(Debug, Clone, Default)]
pub struct PreprobedCaptureDevices {
    #[cfg(target_os = "macos")]
    avfoundation: Option<(String, Option<String>)>,
}

impl PreprobedCaptureDevices {
    pub fn is_populated(&self) -> bool {
        #[cfg(target_os = "macos")]
        {
            self.avfoundation.is_some()
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    }
}

/// Spawns the full-session FFmpeg recording child completely off-lock inside `spawn_blocking`
/// so directory creation, binary lookup, and process spawning never stall `DaemonState` locks.
pub fn spawn_session_recording_off_lock(
    dest_mp4: PathBuf,
    game_name: String,
    config: &AppConfig,
    gpu: &GpuCapabilities,
    monitors: &[MonitorInfo],
    preprobed: &PreprobedCaptureDevices,
) -> Result<(Child, PathBuf, PathBuf, String), String> {
    let Some(ffmpeg) = locate_binary("ffmpeg") else {
        return Err("FFmpeg binary not found for full-session recording.".into());
    };
    if let Some(parent) = dest_mp4.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let temp_mkv = dest_mp4.with_extension("session.mkv");
    let args = build_single_file_capture_args(&temp_mkv, config, gpu, monitors, preprobed);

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
    Ok((child, temp_mkv, dest_mp4, game_name))
}

/// Probes platform capture device indices (AVFoundation on macOS; no-op elsewhere).
pub fn probe_capture_devices(
    target: &CaptureTarget,
    cancel: Option<&AtomicBool>,
) -> PreprobedCaptureDevices {
    #[cfg(target_os = "macos")]
    {
        PreprobedCaptureDevices {
            avfoundation: Some(probe_avfoundation_indices(target, cancel)),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = (target, cancel);
        PreprobedCaptureDevices::default()
    }
}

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

/// RAII wrapper around a detached ring-capture `ffmpeg` child process.
/// Keeps `LiveCaptureSupervisor::stopping_ring_children > 0` until the child has been fully
/// stopped and reaped, ensuring concurrent `remux_snapshot()` calls continue excluding the
/// still-flushing newest `.mkv` segment.
pub struct DetachedRingChild {
    child: Option<Child>,
    stopping_counter: Arc<AtomicUsize>,
}

impl DetachedRingChild {
    pub fn stop_blocking(mut self) {
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
    }
}

impl Drop for DetachedRingChild {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
        self.stopping_counter.fetch_sub(1, Ordering::Release);
    }
}

pub struct LiveCaptureSupervisor {
    ring_dir: PathBuf,
    segment_secs: u32,
    max_duration_secs: u32,
    generation: u64,
    child: Option<Child>,
    stopping_ring_children: Arc<AtomicUsize>,
    started_at: Option<Instant>,
    profiles: Vec<CaptureProfile>,
    active_profile_idx: usize,
    consecutive_failures: u32,
    next_retry_at: Option<Instant>,
    paused: bool,
    session_child: Option<(Child, PathBuf, PathBuf, String)>,
}

impl LiveCaptureSupervisor {
    pub fn new(
        ring_dir: PathBuf,
        config: &AppConfig,
        gpu: &GpuCapabilities,
        monitors: &[MonitorInfo],
    ) -> Self {
        let _ = fs::create_dir_all(&ring_dir);
        sweep_ring_dir(&ring_dir);
        let segment_secs = config.buffer.disk_segment_secs.clamp(2, 5);
        let max_duration_secs = config.buffer.duration_secs.max(15);
        let generation = 0;
        let preprobed = probe_capture_devices(&config.recording.capture_target, None);
        let profiles = build_capture_profiles(segment_secs, config, gpu, monitors, &preprobed);
        Self {
            ring_dir,
            segment_secs,
            max_duration_secs,
            generation,
            child: None,
            stopping_ring_children: Arc::new(AtomicUsize::new(0)),
            started_at: None,
            profiles,
            active_profile_idx: 0,
            consecutive_failures: 0,
            next_retry_at: None,
            paused: false,
            session_child: None,
        }
    }

    pub fn ring_dir(&self) -> &Path {
        &self.ring_dir
    }

    pub fn active_profile(&self) -> Option<&CaptureProfile> {
        self.profiles.get(self.active_profile_idx)
    }

    /// Detaches the active ring-capture child so callers can stop it off-lock in `spawn_blocking`.
    /// Increments `stopping_ring_children` until the returned `DetachedRingChild` is stopped/dropped.
    pub fn take_ring_child(&mut self) -> Option<DetachedRingChild> {
        self.started_at = None;
        self.child.take().map(|child| {
            self.stopping_ring_children.fetch_add(1, Ordering::AcqRel);
            DetachedRingChild {
                child: Some(child),
                stopping_counter: Arc::clone(&self.stopping_ring_children),
            }
        })
    }

    /// Checks whether an active full-session `ffmpeg` process exited unexpectedly on its own.
    /// If `try_wait()` fails fatally, returns `Some(child)` so the caller kills/reaps it off-lock
    /// before salvaging `temp_mkv`.
    pub fn poll_session_exited(&mut self) -> Option<(Option<Child>, PathBuf, PathBuf, String)> {
        enum PollState {
            Running,
            ExitedCleanly,
            FatalError,
        }
        let state = match self.session_child.as_mut() {
            Some((child, _, _, _)) => match child.try_wait() {
                Ok(Some(_)) => PollState::ExitedCleanly,
                Ok(None) => PollState::Running,
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => PollState::Running,
                Err(_) => PollState::FatalError,
            },
            None => PollState::Running,
        };
        match state {
            PollState::Running => None,
            PollState::ExitedCleanly => self
                .session_child
                .take()
                .map(|(_, temp_mkv, dest_mp4, game_name)| (None, temp_mkv, dest_mp4, game_name)),
            PollState::FatalError => {
                self.session_child
                    .take()
                    .map(|(child, temp_mkv, dest_mp4, game_name)| {
                        (Some(child), temp_mkv, dest_mp4, game_name)
                    })
            }
        }
    }

    pub fn reconfigure(
        &mut self,
        config: &AppConfig,
        gpu: &GpuCapabilities,
        monitors: &[MonitorInfo],
        preprobed: &PreprobedCaptureDevices,
    ) -> Option<DetachedRingChild> {
        let prev = self.take_ring_child();
        // Bump generation immediately so `ring_stats()` ignores segments from the dying child;
        // stale previous-generation files are safely swept by `prune_old_segments()` once handles close.
        self.generation = self.generation.saturating_add(1);
        self.segment_secs = config.buffer.disk_segment_secs.clamp(2, 5);
        self.max_duration_secs = config.buffer.duration_secs.max(15);
        self.profiles = build_capture_profiles(self.segment_secs, config, gpu, monitors, preprobed);
        self.active_profile_idx = 0;
        self.consecutive_failures = 0;
        self.next_retry_at = None;
        prev
    }

    pub fn set_paused(&mut self, paused: bool) -> Option<DetachedRingChild> {
        if self.paused == paused {
            return None;
        }
        self.paused = paused;
        if paused {
            self.take_ring_child()
        } else {
            self.active_profile_idx = 0;
            self.consecutive_failures = 0;
            self.next_retry_at = None;
            None
        }
    }

    fn clear_ring_segments(&self) {
        if let Ok(entries) = fs::read_dir(&self.ring_dir) {
            for entry in entries.flatten() {
                let p = entry.path();
                if p.extension().and_then(|e| e.to_str()) == Some("mkv") {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }

    pub fn tick(&mut self) -> Option<DetachedRingChild> {
        self.prune_old_segments();

        if self.paused || capture_disabled_by_env() {
            return None;
        }

        let mut orphaned_child: Option<DetachedRingChild> = None;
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

                    if ran_for < Duration::from_secs(6) {
                        if self.active_profile_idx + 1 < self.profiles.len() {
                            self.active_profile_idx += 1;
                            self.clear_ring_segments();
                            info!(
                                "Falling back to capture profile: {}",
                                self.profiles[self.active_profile_idx].label
                            );
                        } else {
                            self.active_profile_idx = 0;
                            self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                            let backoff_secs = (2u64 << self.consecutive_failures.min(4)).min(30);
                            self.next_retry_at =
                                Some(Instant::now() + Duration::from_secs(backoff_secs));
                            warn!(
                                "All capture profiles exited quickly; retrying in {backoff_secs}s"
                            );
                        }
                    } else {
                        self.consecutive_failures = 0;
                        self.next_retry_at = None;
                    }
                }
                Ok(None) => {
                    if self
                        .started_at
                        .is_some_and(|t| t.elapsed() >= Duration::from_secs(10))
                    {
                        self.consecutive_failures = 0;
                    }
                    return None;
                }
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {
                    return None;
                }
                Err(_) => {
                    orphaned_child = self.take_ring_child();
                }
            }
        }

        if let Some(retry_at) = self.next_retry_at {
            if Instant::now() < retry_at {
                return orphaned_child;
            }
            self.next_retry_at = None;
        }

        self.spawn_ring_capture();
        orphaned_child
    }

    fn spawn_ring_capture(&mut self) {
        let Some(ffmpeg) = locate_binary("ffmpeg") else {
            return;
        };
        let Some(profile) = self.profiles.get(self.active_profile_idx) else {
            return;
        };

        // Always advance generation on every worker spawn (including pause/resume and watchdog
        // restarts) so new `seg_g<gen>_000000.mkv` files never collide with or mis-sort against
        // older segments in `ring_dir`. Run with `current_dir(&self.ring_dir)` and a relative
        // segment pattern so `%` characters inside `ring_dir` never break FFmpeg's segment muxer.
        self.generation = self.generation.saturating_add(1);
        let pattern = format!("seg_g{:06}_%06d.mkv", self.generation);

        let _ = fs::create_dir_all(&self.ring_dir);
        let mut cmd = Command::new(ffmpeg);
        cmd.current_dir(&self.ring_dir)
            .args(&profile.args)
            .arg(&pattern)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(target_os = "windows")]
        cmd.creation_flags(CREATE_NO_WINDOW);

        match cmd.spawn() {
            Ok(child) => {
                info!(
                    "Started live ring-buffer capture (PID {}, gen {}) using '{}'",
                    child.id(),
                    self.generation,
                    profile.label
                );
                self.child = Some(child);
                self.started_at = Some(Instant::now());
            }
            Err(err) => {
                warn!("Failed to spawn capture worker '{}': {err}", profile.label);
                self.consecutive_failures = self.consecutive_failures.saturating_add(1);
                let backoff_secs = (2u64 << self.consecutive_failures.min(4)).min(30);
                self.next_retry_at = Some(Instant::now() + Duration::from_secs(backoff_secs));
            }
        }
    }

    pub fn stop_ring_capture(&mut self) {
        if let Some(mut child) = self.child.take() {
            graceful_stop_ffmpeg(&mut child);
        }
        self.started_at = None;
    }

    fn current_generation_prefix(&self) -> String {
        format!("seg_g{:06}_", self.generation)
    }

    pub fn ring_stats(&self) -> RingStats {
        let gen_prefix = self.current_generation_prefix();
        let mut segs: Vec<(u64, String, PathBuf, u64)> = Vec::new();
        if let Ok(entries) = fs::read_dir(&self.ring_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("mkv") {
                    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    let Some(seq) = parse_segment_seq(name, &gen_prefix) else {
                        continue;
                    };
                    if let Ok(meta) = entry.metadata() {
                        segs.push((seq, name.to_string(), path, meta.len()));
                    }
                }
            }
        }
        // Sort numerically by segment sequence number so sorting stays monotonic past 1,000,000.
        segs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let total_bytes: u64 = segs.iter().map(|(_, _, _, sz)| *sz).sum();
        let segments: Vec<PathBuf> = segs.into_iter().map(|(_, _, p, _)| p).collect();
        let count = segments.len();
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
        let gen_prefix = self.current_generation_prefix();
        // Best-effort cleanup of stale segments from prior generations once old FFmpeg exits.
        if let Ok(entries) = fs::read_dir(&self.ring_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("mkv") {
                    let matches_current = path
                        .file_name()
                        .and_then(|n| n.to_str())
                        .is_some_and(|n| n.starts_with(&gen_prefix));
                    if !matches_current {
                        let _ = fs::remove_file(path);
                    }
                }
            }
        }

        let stats = self.ring_stats();
        let max_keep = ((self.max_duration_secs / self.segment_secs).max(2) + 2) as usize;
        if stats.segments.len() > max_keep {
            let to_drop = stats.segments.len() - max_keep;
            for old in stats.segments.iter().take(to_drop) {
                let _ = fs::remove_file(old);
            }
        }
    }

    /// Captures lightweight metadata so segment scanning and hard-link/copy staging can run
    /// completely off-lock inside `spawn_blocking`.
    pub fn remux_snapshot(&self) -> RemuxSnapshot {
        RemuxSnapshot {
            ring_dir: self.ring_dir.clone(),
            generation: self.generation,
            segment_secs: self.segment_secs,
            max_duration_secs: self.max_duration_secs,
            is_capturing: self.child.is_some()
                || self.stopping_ring_children.load(Ordering::Acquire) > 0,
        }
    }

    /// Stages finalized segments into a dedicated temp directory via hard-links (fallback copy)
    /// so live pruning or profile reconfiguration cannot delete files while off-lock remux runs.
    pub fn stage_remux_segments(&self) -> Result<(PathBuf, Vec<PathBuf>, f32), String> {
        stage_remux_segments_off_lock(&self.remux_snapshot())
    }

    pub fn remux_ring_to_mp4(&self, dest_mp4: &Path) -> Result<usize, String> {
        let (stage_dir, segments, _) = self.stage_remux_segments()?;
        remux_staged_segments_to_mp4(&stage_dir, &segments, dest_mp4, None)
    }

    pub fn install_session_recording(
        &mut self,
        handle: (Child, PathBuf, PathBuf, String),
    ) -> Result<(), Box<(Child, PathBuf, PathBuf, String)>> {
        if self.session_child.is_some() {
            return Err(Box::new(handle));
        }
        self.session_child = Some(handle);
        Ok(())
    }

    pub fn take_session_recording(&mut self) -> Option<(Child, PathBuf, PathBuf, String)> {
        self.session_child.take()
    }

    pub fn stop_session_recording(&mut self) -> Result<Option<(PathBuf, String)>, String> {
        let Some(handle) = self.session_child.take() else {
            return Ok(None);
        };
        finalize_session_recording(handle, None)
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

#[derive(Debug, Clone)]
pub struct RemuxSnapshot {
    pub ring_dir: PathBuf,
    pub generation: u64,
    pub segment_secs: u32,
    pub max_duration_secs: u32,
    pub is_capturing: bool,
}

fn parse_segment_seq(name: &str, gen_prefix: &str) -> Option<u64> {
    let rest = name.strip_prefix(gen_prefix)?;
    let num = rest.strip_suffix(".mkv")?;
    num.parse::<u64>().ok()
}

/// Scans `ring_dir` for finalized segments matching `snap.generation` and stages them into a
/// dedicated temp directory via hard-links (fallback copy), safe to invoke inside `spawn_blocking`.
pub fn stage_remux_segments_off_lock(
    snap: &RemuxSnapshot,
) -> Result<(PathBuf, Vec<PathBuf>, f32), String> {
    let gen_prefix = format!("seg_g{:06}_", snap.generation);
    let mut segs: Vec<(u64, String, PathBuf)> = Vec::new();
    if let Ok(entries) = fs::read_dir(&snap.ring_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|e| e.to_str()) == Some("mkv") {
                if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
                    if let Some(seq) = parse_segment_seq(name, &gen_prefix) {
                        segs.push((seq, name.to_string(), path));
                    }
                }
            }
        }
    }
    segs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    let segments: Vec<PathBuf> = segs.into_iter().map(|(_, _, p)| p).collect();
    let buffered_secs =
        (segments.len() as f32 * snap.segment_secs as f32).min(snap.max_duration_secs as f32);

    if segments.is_empty() {
        return Err("No captured ring-buffer segments available yet.".into());
    }

    let usable: &[PathBuf] = if snap.is_capturing {
        if segments.len() < 2 {
            return Err(
                "Waiting for the first finalized ring-buffer segment. Try again in 2–5 seconds."
                    .into(),
            );
        }
        &segments[..segments.len() - 1]
    } else {
        &segments[..]
    };

    let non_empty: Vec<&PathBuf> = usable
        .iter()
        .filter(|p| fs::metadata(p).is_ok_and(|m| m.len() > 1024))
        .collect();

    if non_empty.is_empty() {
        return Err(
            "Ring-buffer segments are still initializing (< 1 KB). Wait 2–3 seconds and try again."
                .into(),
        );
    }

    let seq = MANIFEST_SEQ.fetch_add(1, Ordering::Relaxed);
    let stage_dir = snap
        .ring_dir
        .join(format!("remux_stage_{}_{}", std::process::id(), seq));
    fs::create_dir_all(&stage_dir).map_err(|e| e.to_string())?;

    let mut staged = Vec::with_capacity(non_empty.len());
    for (i, seg) in non_empty.iter().enumerate() {
        let dst = stage_dir.join(format!("seg_{i:06}.mkv"));
        match fs::hard_link(seg, &dst) {
            Ok(()) => staged.push(dst),
            Err(link_err) if link_err.kind() == std::io::ErrorKind::NotFound => {
                // Oldest segment was pruned concurrently by the watcher tick; skip cleanly.
                continue;
            }
            Err(_) => match fs::copy(seg, &dst) {
                Ok(_) => staged.push(dst),
                Err(copy_err) if copy_err.kind() == std::io::ErrorKind::NotFound => continue,
                Err(copy_err) => {
                    let _ = fs::remove_dir_all(&stage_dir);
                    return Err(format!(
                        "Failed to stage ring-buffer segment {} for remux: {copy_err}",
                        seg.display()
                    ));
                }
            },
        }
    }
    if staged.is_empty() {
        let _ = fs::remove_dir_all(&stage_dir);
        return Err("All candidate ring-buffer segments were rotated; try again.".into());
    }

    Ok((stage_dir, staged, buffered_secs))
}

struct StageDirGuard(PathBuf);
impl Drop for StageDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn sweep_ring_dir(ring_dir: &Path) {
    if let Ok(entries) = fs::read_dir(ring_dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_dir() {
                if p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.starts_with("remux_stage_"))
                {
                    let _ = fs::remove_dir_all(p);
                }
            } else if matches!(
                p.extension().and_then(|e| e.to_str()),
                Some("mkv") | Some("txt")
            ) {
                let _ = fs::remove_file(p);
            }
        }
    }
}

pub fn stop_child_blocking(mut child: Child) {
    graceful_stop_ffmpeg(&mut child);
}

struct AtomicTmpGuard(Option<PathBuf>);
impl AtomicTmpGuard {
    fn new(path: PathBuf) -> Self {
        Self(Some(path))
    }
    fn disarm(&mut self) {
        self.0 = None;
    }
}
impl Drop for AtomicTmpGuard {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = fs::remove_file(p);
        }
    }
}

fn make_sibling_temp_mp4(dest_mp4: &Path) -> PathBuf {
    static REMUX_SEQ: AtomicU64 = AtomicU64::new(1);
    let seq = REMUX_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut os = dest_mp4.as_os_str().to_os_string();
    os.push(format!(".{}.{}.tmp.mp4", std::process::id(), seq));
    PathBuf::from(os)
}

fn commit_temp_mp4(tmp: &Path, dest: &Path) -> Result<(), String> {
    if fs::rename(tmp, dest).is_ok() {
        return Ok(());
    }
    let _ = fs::remove_file(dest);
    fs::rename(tmp, dest).map_err(|e| e.to_string())
}

pub fn remux_staged_segments_to_mp4(
    stage_dir: &Path,
    segments: &[PathBuf],
    dest_mp4: &Path,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<usize, String> {
    let _stage_guard = StageDirGuard(stage_dir.to_path_buf());
    if segments.is_empty() {
        return Err("No captured ring-buffer segments available yet.".into());
    }
    if let Some(parent) = dest_mp4.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }

    let manifest_path = stage_dir.join("concat.txt");
    let mut content = String::new();
    for seg in segments {
        let raw = seg.to_string_lossy();
        if raw.contains('\n') || raw.contains('\r') || raw.contains('\0') {
            return Err("Staged segment path contains unsupported control characters.".into());
        }
        let escaped = raw.replace('\\', "/").replace('\'', "'\\''");
        content.push_str(&format!("file '{escaped}'\n"));
    }
    fs::write(&manifest_path, content).map_err(|e| e.to_string())?;

    let tmp_mp4 = make_sibling_temp_mp4(dest_mp4);
    let mut tmp_guard = AtomicTmpGuard::new(tmp_mp4.clone());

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
        "-map".into(),
        "0:v?".into(),
        "-map".into(),
        "0:a?".into(),
        "-c".into(),
        "copy".into(),
        "-avoid_negative_ts".into(),
        "make_zero".into(),
        "-movflags".into(),
        "+faststart".into(),
        tmp_mp4.to_string_lossy().into_owned(),
    ];

    truongclips_media::run_ffmpeg_cancellable(&args, Duration::from_secs(30 * 60), cancel)
        .map_err(|e| e.to_string())?;
    commit_temp_mp4(&tmp_mp4, dest_mp4)?;
    tmp_guard.disarm();
    Ok(segments.len())
}

pub fn salvage_session_mkv(
    temp_mkv: PathBuf,
    dest_mp4: PathBuf,
    game_name: String,
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Option<(PathBuf, String)>, String> {
    if temp_mkv.is_file() && fs::metadata(&temp_mkv).is_ok_and(|m| m.len() > 1024) {
        if let Some(parent) = dest_mp4.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let tmp_mp4 = make_sibling_temp_mp4(&dest_mp4);
        let mut tmp_guard = AtomicTmpGuard::new(tmp_mp4.clone());
        let args = vec![
            "-y".into(),
            "-v".into(),
            "error".into(),
            "-i".into(),
            temp_mkv.to_string_lossy().into_owned(),
            "-map".into(),
            "0:v?".into(),
            "-map".into(),
            "0:a?".into(),
            "-c".into(),
            "copy".into(),
            "-avoid_negative_ts".into(),
            "make_zero".into(),
            "-movflags".into(),
            "+faststart".into(),
            tmp_mp4.to_string_lossy().into_owned(),
        ];
        truongclips_media::run_ffmpeg_cancellable(&args, Duration::from_secs(30 * 60), cancel)
            .map_err(|e| e.to_string())?;
        commit_temp_mp4(&tmp_mp4, &dest_mp4)?;
        tmp_guard.disarm();
        let _ = fs::remove_file(&temp_mkv);
        return Ok(Some((dest_mp4, game_name)));
    }
    let _ = fs::remove_file(&temp_mkv);
    Ok(None)
}

pub fn finalize_session_recording(
    (mut child, temp_mkv, dest_mp4, game_name): (Child, PathBuf, PathBuf, String),
    cancel: Option<&std::sync::atomic::AtomicBool>,
) -> Result<Option<(PathBuf, String)>, String> {
    graceful_stop_ffmpeg(&mut child);
    salvage_session_mkv(temp_mkv, dest_mp4, game_name, cancel)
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

#[cfg(target_os = "windows")]
fn gdigrab_input_spec(target: &CaptureTarget) -> String {
    match target {
        CaptureTarget::Window { title, .. } if !title.trim().is_empty() => {
            format!("title={}", title.trim())
        }
        _ => "desktop".to_string(),
    }
}

#[cfg(target_os = "windows")]
fn resolve_windows_monitor<'a>(
    monitors: &'a [MonitorInfo],
    target: &CaptureTarget,
) -> Option<(usize, &'a MonitorInfo)> {
    if let CaptureTarget::Monitor { id, .. } = target {
        if let Some(hit) = monitors.iter().enumerate().find(|(_, m)| m.id == *id) {
            return Some(hit);
        }
    }
    monitors
        .iter()
        .enumerate()
        .find(|(_, m)| m.is_primary)
        .or_else(|| monitors.first().map(|m| (0, m)))
}

#[cfg(target_os = "macos")]
fn probe_avfoundation_indices(
    target: &CaptureTarget,
    cancel: Option<&AtomicBool>,
) -> (String, Option<String>) {
    let desired_screen_num: usize = match target {
        CaptureTarget::Monitor { id, .. } => id
            .strip_prefix("screen-")
            .and_then(|n| n.parse::<usize>().ok())
            .unwrap_or(0),
        _ => 0,
    };

    if let Some(ffmpeg) = locate_binary("ffmpeg") {
        let probe_args: Vec<std::ffi::OsString> = [
            "-hide_banner",
            "-f",
            "avfoundation",
            "-list_devices",
            "true",
            "-i",
            "",
        ]
        .into_iter()
        .map(std::ffi::OsString::from)
        .collect();
        if let Ok((_, _, stderr_bytes)) = truongclips_media::run_binary_cancellable(
            &ffmpeg,
            &probe_args,
            Duration::from_secs(10),
            cancel,
            64 * 1024,
            128 * 1024,
        ) {
            let stderr = String::from_utf8_lossy(&stderr_bytes);
            let mut in_video = false;
            let mut in_audio = false;
            let mut first_screen: Option<String> = None;
            let mut matched_screen: Option<String> = None;
            let mut first_audio: Option<String> = None;
            let target_label = format!("Capture screen {desired_screen_num}");

            for line in stderr.lines() {
                if line.contains("AVFoundation video devices:") {
                    in_video = true;
                    in_audio = false;
                    continue;
                }
                if line.contains("AVFoundation audio devices:") {
                    in_video = false;
                    in_audio = true;
                    continue;
                }
                // Parse `[N] Device Name` strictly after the `[AVFoundation ...]` log prefix so
                // bracketed device names like `[0] USB Audio [Stereo]` are never skipped.
                let after_prefix = line.find(']').map(|p| &line[p + 1..]).unwrap_or(line);
                if let Some(idx_start) = after_prefix.find('[') {
                    if let Some(idx_rel_end) = after_prefix[idx_start + 1..].find(']') {
                        let idx_str =
                            after_prefix[idx_start + 1..idx_start + 1 + idx_rel_end].trim();
                        if idx_str.chars().all(|c| c.is_ascii_digit()) && !idx_str.is_empty() {
                            let rest = after_prefix[idx_start + 1 + idx_rel_end + 1..].trim();
                            if in_video && rest.starts_with("Capture screen") {
                                if first_screen.is_none() {
                                    first_screen = Some(idx_str.to_string());
                                }
                                if rest == target_label {
                                    matched_screen = Some(idx_str.to_string());
                                }
                            } else if in_audio && first_audio.is_none() {
                                first_audio = Some(idx_str.to_string());
                            }
                        }
                    }
                }
            }
            if let Some(screen) = matched_screen.or(first_screen) {
                return (screen, first_audio);
            }
        }
    }
    ("1".to_string(), Some("0".to_string()))
}

fn is_hardware_encoder_backend(backend: EncoderBackend) -> bool {
    matches!(
        backend,
        EncoderBackend::Nvenc
            | EncoderBackend::Amf
            | EncoderBackend::Qsv
            | EncoderBackend::VideoToolbox
    )
}

fn capture_pixel_format(backend: EncoderBackend) -> &'static str {
    match backend {
        EncoderBackend::Nvenc | EncoderBackend::Amf | EncoderBackend::Qsv => "nv12",
        EncoderBackend::VideoToolbox | EncoderBackend::SvtAv1 | EncoderBackend::X264 => "yuv420p",
    }
}

fn build_capture_profiles(
    segment_secs: u32,
    config: &AppConfig,
    gpu: &GpuCapabilities,
    monitors: &[MonitorInfo],
    preprobed: &PreprobedCaptureDevices,
) -> Vec<CaptureProfile> {
    #[cfg(not(target_os = "macos"))]
    let _ = preprobed;
    let fps = config.recording.fps.clamp(15, 240);
    // 1-second GOP divides every segment_secs (2..=15) cleanly so segments split on schedule.
    let gop = fps;
    let cqp = config.recording.cqp.clamp(14, 38);
    let mut profiles = Vec::new();

    if std::env::var("TRUONGCLIPS_SYNTHETIC_CAPTURE")
        .map(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        .unwrap_or(false)
    {
        let hw_backend = gpu
            .available_backends
            .iter()
            .copied()
            .find(|b| is_hardware_encoder_backend(*b));
        let codec = pick_preferred_codec(config, gpu);
        if let Some(backend) = hw_backend {
            let enc = ffmpeg_video_encoder_name(backend, codec);
            let pix_fmt = capture_pixel_format(backend);
            let mut args = vec![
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
                pix_fmt.into(),
                "-c:v".into(),
                enc.into(),
            ];
            args.extend(encoder_quality_args(backend, codec, cqp, true));
            args.extend([
                "-g".into(),
                gop.to_string(),
                "-bf".into(),
                "0".into(),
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
            ]);
            profiles.push(CaptureProfile {
                label: format!("Synthetic 1080p60 + {enc}"),
                backend,
                codec,
                args,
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
                "-bf".into(),
                "0".into(),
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
            .find(|b| is_hardware_encoder_backend(*b));
        let codec = pick_preferred_codec(config, gpu);
        let target_w = config.recording.width.max(640) & !1;
        let target_h = config.recording.height.max(360) & !1;
        let x264_scale_vf = if config.recording.gpu_downscale {
            format!("scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format=yuv420p")
        } else {
            "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p".to_string()
        };
        let gdi_input = gdigrab_input_spec(&config.recording.capture_target);
        let is_window_target = matches!(
            config.recording.capture_target,
            CaptureTarget::Window { .. }
        );
        let selected_mon = resolve_windows_monitor(monitors, &config.recording.capture_target);

        if let Some(backend) = hw_backend {
            let enc = ffmpeg_video_encoder_name(backend, codec);
            let hw_pix_fmt = capture_pixel_format(backend);
            let hw_scale_vf = if config.recording.gpu_downscale {
                format!("scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format={hw_pix_fmt}")
            } else {
                format!("scale=trunc(iw/2)*2:trunc(ih/2)*2,format={hw_pix_fmt}")
            };

            if !is_window_target {
                let (adapter_idx, output_idx) = selected_mon
                    .and_then(|(_, m)| {
                        truongclips_platform_win::dxgi_adapter_and_output_for_device(&m.id)
                    })
                    .unwrap_or_else(|| (0, selected_mon.map_or(0, |(idx, _)| idx as u32)));
                let dda_filter = if config.recording.gpu_downscale {
                    format!(
                        "ddagrab=output_idx={output_idx}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra,scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format={hw_pix_fmt}"
                    )
                } else {
                    format!("ddagrab=output_idx={output_idx}:framerate={fps}:draw_mouse=1,hwdownload,format=bgra,scale=trunc(iw/2)*2:trunc(ih/2)*2,format={hw_pix_fmt}")
                };
                let mut args = vec!["-hide_banner".into(), "-loglevel".into(), "warning".into()];
                if adapter_idx > 0 {
                    args.extend([
                        "-init_hw_device".into(),
                        format!("d3d11va=dda:{adapter_idx}"),
                        "-filter_hw_device".into(),
                        "dda".into(),
                    ]);
                }
                args.extend([
                    "-filter_complex".into(),
                    dda_filter,
                    "-fps_mode".into(),
                    "cfr".into(),
                    "-r".into(),
                    fps.to_string(),
                    "-c:v".into(),
                    enc.into(),
                ]);
                args.extend(encoder_quality_args(backend, codec, cqp, true));
                args.extend([
                    "-g".into(),
                    gop.to_string(),
                    "-bf".into(),
                    "0".into(),
                    "-f".into(),
                    "segment".into(),
                    "-segment_time".into(),
                    segment_secs.to_string(),
                    "-reset_timestamps".into(),
                    "1".into(),
                    "-segment_format".into(),
                    "matroska".into(),
                ]);
                profiles.push(CaptureProfile {
                    label: format!("Windows DXGI ddagrab (monitor {output_idx}) + {enc}"),
                    backend,
                    codec,
                    args,
                });
            }

            let mut gdi_args = vec![
                "-hide_banner".into(),
                "-loglevel".into(),
                "warning".into(),
                "-f".into(),
                "gdigrab".into(),
                "-framerate".into(),
                fps.to_string(),
                "-draw_mouse".into(),
                "1".into(),
            ];
            if !is_window_target {
                if let Some((_, m)) = selected_mon {
                    gdi_args.extend([
                        "-offset_x".into(),
                        m.offset_x.to_string(),
                        "-offset_y".into(),
                        m.offset_y.to_string(),
                        "-video_size".into(),
                        format!("{}x{}", m.width.max(640), m.height.max(360)),
                    ]);
                }
            }
            gdi_args.extend([
                "-i".into(),
                gdi_input.clone(),
                "-vf".into(),
                hw_scale_vf,
                "-fps_mode".into(),
                "cfr".into(),
                "-r".into(),
                fps.to_string(),
                "-c:v".into(),
                enc.into(),
            ]);
            gdi_args.extend(encoder_quality_args(backend, codec, cqp, true));
            gdi_args.extend([
                "-g".into(),
                gop.to_string(),
                "-bf".into(),
                "0".into(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                segment_secs.to_string(),
                "-reset_timestamps".into(),
                "1".into(),
                "-segment_format".into(),
                "matroska".into(),
            ]);
            profiles.push(CaptureProfile {
                label: format!("Windows gdigrab + {enc}"),
                backend,
                codec,
                args: gdi_args,
            });
        }

        let mut x264_args = vec![
            "-hide_banner".into(),
            "-loglevel".into(),
            "warning".into(),
            "-f".into(),
            "gdigrab".into(),
            "-framerate".into(),
            fps.to_string(),
            "-draw_mouse".into(),
            "1".into(),
        ];
        if !is_window_target {
            if let Some((_, m)) = selected_mon {
                x264_args.extend([
                    "-offset_x".into(),
                    m.offset_x.to_string(),
                    "-offset_y".into(),
                    m.offset_y.to_string(),
                    "-video_size".into(),
                    format!("{}x{}", m.width.max(640), m.height.max(360)),
                ]);
            }
        }
        x264_args.extend([
            "-i".into(),
            gdi_input,
            "-vf".into(),
            x264_scale_vf,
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
            "-bf".into(),
            "0".into(),
            "-f".into(),
            "segment".into(),
            "-segment_time".into(),
            segment_secs.to_string(),
            "-reset_timestamps".into(),
            "1".into(),
            "-segment_format".into(),
            "matroska".into(),
        ]);
        profiles.push(CaptureProfile {
            label: "Windows gdigrab + CPU x264 ultrafast".into(),
            backend: EncoderBackend::X264,
            codec: VideoCodec::H264,
            args: x264_args,
        });
    }

    #[cfg(target_os = "macos")]
    {
        let _ = monitors;
        let codec = pick_preferred_codec(config, gpu);
        let vt_enc = ffmpeg_video_encoder_name(EncoderBackend::VideoToolbox, codec);
        let target_w = config.recording.width.max(640) & !1;
        let target_h = config.recording.height.max(360) & !1;
        let scale_vf = if config.recording.gpu_downscale {
            format!("scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format=yuv420p")
        } else {
            "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p".to_string()
        };
        let (screen_idx, audio_idx) = preprobed
            .avfoundation
            .clone()
            .unwrap_or_else(|| probe_avfoundation_indices(&config.recording.capture_target, None));

        if !config.audio.privacy_mode_active {
            if let Some(ref a_idx) = audio_idx {
                let av_input = format!("{screen_idx}:{a_idx}");
                let mut vt_args = vec![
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
                    av_input,
                    "-vf".into(),
                    scale_vf.clone(),
                    "-fps_mode".into(),
                    "cfr".into(),
                    "-r".into(),
                    fps.to_string(),
                    "-c:v".into(),
                    vt_enc.into(),
                ];
                vt_args.extend(encoder_quality_args(
                    EncoderBackend::VideoToolbox,
                    codec,
                    cqp,
                    true,
                ));
                vt_args.extend([
                    "-c:a".into(),
                    "aac".into(),
                    "-b:a".into(),
                    "192k".into(),
                    "-g".into(),
                    gop.to_string(),
                    "-bf".into(),
                    "0".into(),
                    "-f".into(),
                    "segment".into(),
                    "-segment_time".into(),
                    segment_secs.to_string(),
                    "-reset_timestamps".into(),
                    "1".into(),
                    "-segment_format".into(),
                    "matroska".into(),
                ]);
                profiles.push(CaptureProfile {
                    label: format!("macOS AVFoundation + {vt_enc}"),
                    backend: EncoderBackend::VideoToolbox,
                    codec,
                    args: vt_args,
                });
            }
        }

        let av_video_only = format!("{screen_idx}:none");
        let mut vt_no_audio = vec![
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
            av_video_only.clone(),
            "-vf".into(),
            scale_vf.clone(),
            "-fps_mode".into(),
            "cfr".into(),
            "-r".into(),
            fps.to_string(),
            "-c:v".into(),
            vt_enc.into(),
        ];
        vt_no_audio.extend(encoder_quality_args(
            EncoderBackend::VideoToolbox,
            codec,
            cqp,
            true,
        ));
        vt_no_audio.extend([
            "-g".into(),
            gop.to_string(),
            "-bf".into(),
            "0".into(),
            "-f".into(),
            "segment".into(),
            "-segment_time".into(),
            segment_secs.to_string(),
            "-reset_timestamps".into(),
            "1".into(),
            "-segment_format".into(),
            "matroska".into(),
        ]);
        profiles.push(CaptureProfile {
            label: format!("macOS AVFoundation (video-only) + {vt_enc}"),
            backend: EncoderBackend::VideoToolbox,
            codec,
            args: vt_no_audio,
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
                av_video_only,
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
                "-bf".into(),
                "0".into(),
                "-f".into(),
                "segment".into(),
                "-segment_time".into(),
                segment_secs.to_string(),
                "-reset_timestamps".into(),
                "1".into(),
                "-segment_format".into(),
                "matroska".into(),
            ],
        });
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (
            fps,
            gop,
            cqp,
            config,
            gpu,
            monitors,
            pick_preferred_codec,
            ffmpeg_video_encoder_name,
            encoder_quality_args,
        );
    }

    profiles
}

fn build_single_file_capture_args(
    dest_mkv: &Path,
    config: &AppConfig,
    gpu: &GpuCapabilities,
    monitors: &[MonitorInfo],
    preprobed: &PreprobedCaptureDevices,
) -> Vec<String> {
    #[cfg(not(target_os = "macos"))]
    let _ = preprobed;
    let fps = config.recording.fps.clamp(15, 240);
    let gop = fps;
    let cqp = config.recording.cqp.clamp(14, 38);
    let codec = pick_preferred_codec(config, gpu);
    let backend = gpu
        .available_backends
        .first()
        .copied()
        .unwrap_or(EncoderBackend::X264);
    let enc = ffmpeg_video_encoder_name(backend, codec);

    #[cfg(target_os = "windows")]
    {
        let pix_fmt = capture_pixel_format(backend);
        let target_w = config.recording.width.max(640) & !1;
        let target_h = config.recording.height.max(360) & !1;
        let scale_vf = if config.recording.gpu_downscale {
            format!("scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format={pix_fmt}")
        } else {
            format!("scale=trunc(iw/2)*2:trunc(ih/2)*2,format={pix_fmt}")
        };
        let gdi_input = gdigrab_input_spec(&config.recording.capture_target);
        let is_window_target = matches!(
            config.recording.capture_target,
            CaptureTarget::Window { .. }
        );
        let selected_mon = resolve_windows_monitor(monitors, &config.recording.capture_target);

        let mut args = vec![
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
        ];
        if !is_window_target {
            if let Some((_, m)) = selected_mon {
                args.extend([
                    "-offset_x".into(),
                    m.offset_x.to_string(),
                    "-offset_y".into(),
                    m.offset_y.to_string(),
                    "-video_size".into(),
                    format!("{}x{}", m.width.max(640), m.height.max(360)),
                ]);
            }
        }
        args.extend([
            "-i".into(),
            gdi_input,
            "-vf".into(),
            scale_vf,
            "-fps_mode".into(),
            "cfr".into(),
            "-r".into(),
            fps.to_string(),
            "-c:v".into(),
            enc.into(),
        ]);
        args.extend(encoder_quality_args(backend, codec, cqp, true));
        args.extend([
            "-g".into(),
            gop.to_string(),
            dest_mkv.to_string_lossy().into_owned(),
        ]);
        args
    }
    #[cfg(target_os = "macos")]
    {
        let _ = monitors;
        let target_w = config.recording.width.max(640) & !1;
        let target_h = config.recording.height.max(360) & !1;
        let scale_vf = if config.recording.gpu_downscale {
            format!("scale={target_w}:{target_h}:force_original_aspect_ratio=decrease,pad={target_w}:{target_h}:(ow-iw)/2:(oh-ih)/2,format=yuv420p")
        } else {
            "scale=trunc(iw/2)*2:trunc(ih/2)*2,format=yuv420p".to_string()
        };
        let (screen_idx, audio_idx) = preprobed
            .avfoundation
            .clone()
            .unwrap_or_else(|| probe_avfoundation_indices(&config.recording.capture_target, None));
        let av_input = match (config.audio.privacy_mode_active, audio_idx) {
            (false, Some(a)) => format!("{screen_idx}:{a}"),
            _ => format!("{screen_idx}:none"),
        };
        let include_audio = !av_input.ends_with(":none");
        let mut args = vec![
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
            av_input,
            "-vf".into(),
            scale_vf,
            "-fps_mode".into(),
            "cfr".into(),
            "-r".into(),
            fps.to_string(),
            "-c:v".into(),
            enc.into(),
        ];
        args.extend(encoder_quality_args(backend, codec, cqp, true));
        if include_audio {
            args.extend(["-c:a".into(), "aac".into(), "-b:a".into(), "192k".into()]);
        }
        args.extend([
            "-g".into(),
            gop.to_string(),
            dest_mkv.to_string_lossy().into_owned(),
        ]);
        args
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        let _ = (fps, gop, cqp, enc, backend, codec, dest_mkv, monitors);
        Vec::new()
    }
}
