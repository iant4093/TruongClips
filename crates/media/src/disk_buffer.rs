use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum DiskBufferError {
    #[error("Disk buffer I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "Low-disk safety brake triggered: {available_gb:.2} GB free < {threshold_gb} GB threshold"
    )]
    LowDiskSpace {
        available_gb: f64,
        threshold_gb: u32,
    },
}

#[derive(Debug, Clone)]
pub struct DiskSegment {
    pub index: u64,
    pub path: PathBuf,
    pub duration_secs: f32,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LowDiskAction {
    Continue,
    FallbackToRam,
    PauseRecording,
}

/// Crash-safe rolling disk ring buffer storing 5-second `.mkv` / fragmented `.mp4` segments.
pub struct DiskRingBuffer {
    root_dir: PathBuf,
    segment_secs: u32,
    max_duration_secs: u32,
    low_disk_threshold_gb: u32,
    segments: VecDeque<DiskSegment>,
    next_index: u64,
    total_bytes: u64,
}

impl DiskRingBuffer {
    pub fn open(
        root_dir: PathBuf,
        segment_secs: u32,
        max_duration_secs: u32,
        low_disk_threshold_gb: u32,
    ) -> Result<Self, DiskBufferError> {
        fs::create_dir_all(&root_dir)?;
        let mut buf = Self {
            root_dir,
            segment_secs: segment_secs.max(2),
            max_duration_secs: max_duration_secs.max(15),
            low_disk_threshold_gb,
            segments: VecDeque::new(),
            next_index: 1,
            total_bytes: 0,
        };
        buf.recover_existing_segments()?;
        Ok(buf)
    }

    /// Scans the buffer directory on startup so segments survive unexpected crashes.
    fn recover_existing_segments(&mut self) -> Result<(), DiskBufferError> {
        let mut found: Vec<(u64, PathBuf, u64)> = Vec::new();
        for entry in fs::read_dir(&self.root_dir)? {
            let entry = entry?;
            let path = entry.path();
            let valid_ext = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| matches!(e.to_ascii_lowercase().as_str(), "mkv" | "mp4"));
            if !valid_ext {
                continue;
            }
            if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                if let Some(num_str) = stem.strip_prefix("seg_") {
                    if let Ok(idx) = num_str.parse::<u64>() {
                        let size = entry.metadata().map(|m| m.len()).unwrap_or(0);
                        if size == 0 {
                            let _ = fs::remove_file(&path);
                            continue;
                        }
                        found.push((idx, path, size));
                    }
                }
            }
        }
        found.sort_by_key(|(idx, _, _)| *idx);
        for (idx, path, size) in found {
            self.next_index = self.next_index.max(idx.saturating_add(1));
            self.total_bytes = self.total_bytes.saturating_add(size);
            self.segments.push_back(DiskSegment {
                index: idx,
                path,
                duration_secs: self.segment_secs as f32,
                size_bytes: size,
            });
        }
        self.prune_old_segments();
        Ok(())
    }

    pub fn evaluate_low_disk_brake(
        &self,
        available_bytes: u64,
        can_fallback_to_ram: bool,
    ) -> LowDiskAction {
        let threshold_bytes = u64::from(self.low_disk_threshold_gb) * 1024 * 1024 * 1024;
        if available_bytes >= threshold_bytes {
            LowDiskAction::Continue
        } else if can_fallback_to_ram {
            LowDiskAction::FallbackToRam
        } else {
            LowDiskAction::PauseRecording
        }
    }

    pub fn allocate_next_segment_path(&mut self, extension: &str) -> (u64, PathBuf) {
        let idx = self.next_index;
        self.next_index = self.next_index.checked_add(1).unwrap_or(1);
        let path = self.root_dir.join(format!("seg_{idx:08}.{extension}"));
        (idx, path)
    }

    pub fn commit_segment(
        &mut self,
        index: u64,
        path: PathBuf,
        duration_secs: f32,
    ) -> Result<(), DiskBufferError> {
        let size_bytes = fs::metadata(&path)?.len();
        if size_bytes == 0 {
            let _ = fs::remove_file(&path);
            return Err(DiskBufferError::Io(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "Refusing to commit empty 0-byte segment",
            )));
        }
        let safe_dur = if duration_secs.is_finite() {
            duration_secs.max(0.0)
        } else {
            0.0
        };
        self.total_bytes = self.total_bytes.saturating_add(size_bytes);
        self.segments.push_back(DiskSegment {
            index,
            path,
            duration_secs: safe_dur,
            size_bytes,
        });
        self.prune_old_segments();
        Ok(())
    }

    fn prune_old_segments(&mut self) {
        let max_segments = (self.max_duration_secs / self.segment_secs).max(2) as usize + 1;
        while self.segments.len() > max_segments {
            if let Some(old) = self.segments.pop_front() {
                self.total_bytes = self.total_bytes.saturating_sub(old.size_bytes);
                let _ = fs::remove_file(&old.path);
            }
        }
    }

    pub fn segments(&self) -> &VecDeque<DiskSegment> {
        &self.segments
    }

    pub fn total_bytes(&self) -> u64 {
        self.total_bytes
    }

    pub fn buffered_secs(&self) -> f32 {
        self.segments.iter().map(|s| s.duration_secs).sum()
    }

    /// Writes an FFmpeg concat demuxer manifest for lossless remuxing of the active ring.
    pub fn write_concat_manifest(&self, dest: &Path) -> Result<usize, DiskBufferError> {
        let mut lines = String::new();
        for seg in &self.segments {
            let raw = seg.path.to_string_lossy();
            if raw.contains('\n') || raw.contains('\r') || raw.contains('\0') {
                return Err(DiskBufferError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    "Segment path contains unsupported control characters",
                )));
            }
            let escaped = raw.replace('\\', "/").replace('\'', "'\\''");
            lines.push_str(&format!("file '{escaped}'\n"));
        }
        fs::write(dest, lines)?;
        Ok(self.segments.len())
    }

    pub fn clear(&mut self) {
        for seg in self.segments.drain(..) {
            let _ = fs::remove_file(seg.path);
        }
        self.total_bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rolls_and_recovers_crash_safe_segments() {
        let dir = tempdir().expect("tempdir");
        let mut buf = DiskRingBuffer::open(dir.path().to_path_buf(), 5, 15, 5).expect("open");
        for _ in 0..6 {
            let (idx, path) = buf.allocate_next_segment_path("mkv");
            fs::write(&path, b"segment-data").expect("write");
            buf.commit_segment(idx, path, 5.0).expect("commit");
        }
        // max_duration 15 / seg 5 = 3 + 1 = 4 retained segments
        assert_eq!(buf.segments().len(), 4);

        // Simulate crash recovery by re-opening the same directory.
        let recovered = DiskRingBuffer::open(dir.path().to_path_buf(), 5, 15, 5).expect("reopen");
        assert_eq!(recovered.segments().len(), 4);
        assert_eq!(
            recovered.evaluate_low_disk_brake(1024, true),
            LowDiskAction::FallbackToRam
        );
        assert_eq!(
            recovered.evaluate_low_disk_brake(1024, false),
            LowDiskAction::PauseRecording
        );
    }
}
