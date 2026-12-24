//! Keep a bounded number of rolling files eligible for Windows' temporary
//! file cache. The OS can write them back under pressure. FFmpeg, the CSV
//! timeline and the remuxer still use ordinary files and the original bytes.
use super::RingSegment;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

const MIB: u64 = 1024 * 1024;
const LOOKAHEAD: u64 = 3;
const FILE_ATTRIBUTE_TEMPORARY: u32 = 0x100;

pub(super) struct SegmentCache {
    // Closing the last handle before expiry forces Windows to flush the file.
    held: HashMap<PathBuf, File>,
    budget: u64,
    used: u64,
}

impl SegmentCache {
    pub(super) fn new(mb: u32) -> Self {
        Self {
            held: HashMap::new(),
            budget: u64::from(mb) * MIB,
            used: 0,
        }
    }

    pub(super) fn set_budget(&mut self, mb: u32) {
        self.budget = u64::from(mb) * MIB;
    }

    pub(super) fn sync(&mut self, dir: &Path, kept: &[RingSegment], generation: u64, active: bool) {
        let next = kept
            .last()
            .filter(|s| s.generation == generation)
            .map_or(0, |s| s.seq.saturating_add(1));
        let mut live: HashSet<&Path> = kept.iter().map(|s| s.path.as_path()).collect();
        let upcoming = if active {
            upcoming_paths(dir, generation, next)
        } else {
            vec![]
        };
        live.extend(upcoming.iter().map(PathBuf::as_path));
        self.held.retain(|path, _| live.contains(path.as_path()));
        self.used = kept
            .iter()
            .filter(|s| self.held.contains_key(&s.path))
            .map(|s| s.bytes)
            .sum();
        if active {
            self.reserve(dir, upcoming);
        }
    }

    pub(super) fn prepare(&mut self, dir: &Path, generation: u64, next: u64) {
        self.reserve(dir, upcoming_paths(dir, generation, next));
    }

    fn reserve(&mut self, dir: &Path, upcoming: Vec<PathBuf>) {
        // The budget is a soft watermark for whole compressed segments. Don't
        // force a burst of disk IO by flushing existing entries when memory dips.
        if self.used >= self.budget || !has_headroom() {
            return;
        }
        for path in upcoming {
            if self.held.contains_key(&path) {
                continue;
            }
            if let Ok(file) = reserve_file(dir, &path) {
                self.held.insert(path, file);
            }
        }
    }
}

fn has_headroom() -> bool {
    let mut memory = MEMORYSTATUSEX {
        dwLength: std::mem::size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    // SAFETY: memory is writable and dwLength describes the entire struct.
    unsafe { GlobalMemoryStatusEx(&mut memory) }.is_ok()
        && memory.ullAvailPhys > (memory.ullTotalPhys / 8).max(2048 * MIB)
}

fn upcoming_paths(dir: &Path, generation: u64, first: u64) -> Vec<PathBuf> {
    (first..first.saturating_add(LOOKAHEAD))
        .map(|seq| dir.join(format!("seg_g{generation:06}_{seq:06}.mkv")))
        .collect()
}

/// Publish a one-byte marker atomically. FFmpeg truncates it to zero on open,
/// before writing the Matroska header. A hard link cannot replace an existing
/// segment if the encoder gets here first. Unsupported volumes simply use disk.
fn reserve_file(dir: &Path, target: &Path) -> std::io::Result<File> {
    let seed = dir.join(format!("tc_cache_{}.tmp", std::process::id()));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .attributes(FILE_ATTRIBUTE_TEMPORARY)
        .open(&seed)?;
    let result = file
        .write_all(&[0])
        .and_then(|_| fs::hard_link(&seed, target));
    let _ = fs::remove_file(seed);
    result.map(|()| file)
}

#[cfg(test)]
mod tests {
    use super::super::list_ring_segments;
    use super::*;
    use std::os::windows::fs::MetadataExt;

    #[test]
    fn budget_stops_new_reservations_until_cached_files_expire() {
        let dir = std::env::temp_dir().join(format!("tc_budget_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let mut cache = SegmentCache::new(1);
        let paths = upcoming_paths(&dir, 1, 0);
        let handle = reserve_file(&dir, &paths[0]).unwrap();
        cache.held.insert(paths[0].clone(), handle);
        fs::write(&paths[0], vec![42; MIB as usize]).unwrap();
        cache.sync(&dir, &list_ring_segments(&dir, &[1]), 1, true);
        assert_eq!(cache.used, MIB);
        assert_eq!(cache.held.len(), 1);
        assert!(!paths[1].exists());
        fs::remove_file(&paths[0]).unwrap();
        cache.sync(&dir, &[], 1, false);
        assert_eq!(cache.used, 0);
        assert!(cache.held.is_empty());
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn reservations_never_advance_the_ring_or_replace_existing_bytes() {
        let dir = std::env::temp_dir().join(format!("tc_ring_cache_{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let paths = upcoming_paths(&dir, 1, 0);
        let first = &paths[0];
        let second = &paths[1];
        let handle = reserve_file(&dir, first).unwrap();
        let pending = reserve_file(&dir, second).unwrap();
        assert!(list_ring_segments(&dir, &[1]).is_empty());
        let writer = File::create(first).unwrap();
        assert_eq!(list_ring_segments(&dir, &[1]).len(), 1);
        drop(writer);
        fs::write(first, vec![42; 8192]).unwrap();
        assert!(reserve_file(&dir, first).is_err());
        assert_ne!(
            fs::metadata(first).unwrap().file_attributes() & FILE_ATTRIBUTE_TEMPORARY,
            0
        );
        assert_eq!(list_ring_segments(&dir, &[1])[0].bytes, 8192);
        let staged = dir.join("saved.mkv");
        fs::hard_link(first, &staged).unwrap();
        fs::remove_file(first).unwrap();
        drop(handle);
        assert_eq!(fs::read(staged).unwrap(), vec![42; 8192]);
        drop(pending);
        fs::remove_dir_all(dir).unwrap();
    }
}
