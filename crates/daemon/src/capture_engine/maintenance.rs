//! The watcher owns at most one outstanding directory pass. Directory reads,
//! expired file deletion, CSV reads and temporary cache handle changes all
//! happen on a blocking worker. Only counters and paths cross the state lock.
use super::*;

pub(crate) struct Maintenance {
    valid: Arc<AtomicBool>,
    ring_dir: PathBuf,
    generation: u64,
    generations: Vec<u64>,
    active: bool,
    segment_secs: u32,
    max_duration_secs: u32,
    max_disk_cache_bytes: u64,
    hold_until: Option<Instant>,
    meter: metrics::Meter,
    first_segment_pts: Option<f64>,
    #[cfg(windows)]
    cache: Arc<std::sync::Mutex<ring_cache::SegmentCache>>,
    #[cfg(windows)]
    ram_cap_mb: u32,
}

pub(crate) struct Scan {
    request: Maintenance,
    stats: Option<RingStats>,
    current: Vec<RingSegment>,
}

impl LiveCaptureSupervisor {
    pub(crate) fn begin_maintenance(&mut self) -> Option<Maintenance> {
        if self.scanning.upgrade().is_some() {
            return None;
        }
        let valid = Arc::new(AtomicBool::new(true));
        self.scanning = Arc::downgrade(&valid);
        Some(Maintenance {
            valid,
            ring_dir: self.ring_dir.clone(),
            generation: self.generation,
            generations: self.live_generations(),
            active: self.child.is_some(),
            segment_secs: self.segment_secs,
            max_duration_secs: self.max_duration_secs,
            max_disk_cache_bytes: self.max_disk_cache_bytes,
            hold_until: self.hold_until,
            meter: self.ring_meter.clone(),
            first_segment_pts: self.first_segment_pts,
            #[cfg(windows)]
            cache: self.cache.clone(),
            #[cfg(windows)]
            ram_cap_mb: self.ram_cap_mb,
        })
    }

    pub(super) fn invalidate_scan(&mut self) {
        if let Some(valid) = self.scanning.upgrade() {
            valid.store(false, Ordering::Release);
        }
    }

    #[cfg(windows)]
    pub(super) fn prepare_cache(&self, generation: u64) {
        // The worker may be unpinning old files on a busy disk. Temporary
        // caching is optional. Never wait for that operation on a restart.
        if let Ok(mut cache) = self.cache.try_lock() {
            cache.set_budget(self.ram_cap_mb);
            cache.prepare(&self.ring_dir, generation, 0);
        }
    }

    /// Evaluate the watchdog on the completed sample, never on a focus event.
    /// Otherwise a slow directory read can make a healthy worker look stuck.
    pub(crate) fn finish_maintenance(
        &mut self,
        scan: Scan,
        game_in_foreground: bool,
    ) -> Option<DetachedRingChild> {
        let readable = scan.stats.is_some();
        self.publish_scan(scan)?;
        if !self.ring_running() {
            return None;
        }
        // The regular watcher owns worker exits and their diagnostics.
        if !matches!(self.child.as_mut()?.try_wait(), Ok(None)) {
            return None;
        }
        let startup_stall = !self.produced_finalized_segment
            && self.started_at.is_some_and(|t| {
                t.elapsed() >= Duration::from_secs(u64::from(self.segment_secs * 3).max(10))
            });
        let last_progress = self.last_segment_progress_at.or(self.started_at);
        let runtime_stall = self.produced_finalized_segment
            && last_progress.is_some_and(|t| {
                t.elapsed() >= Duration::from_secs(u64::from(self.segment_secs * 5).max(16))
            });

        // A stalled relay never changes the hardware profile. Start
        // independent replay immediately. This worker is only a
        // packet copier, so no DXGI or audio device must be released.
        if self.shared_output_stalled() {
            warn!("Shared output stopped advancing. Resuming independent replay.");
            let orphaned_child = self.take_ring_child();
            if !capture_disabled_by_env() {
                self.spawn_ring_capture();
            }
            return orphaned_child;
        }

        // WGC can stop delivering frames for several seconds, then
        // advance several segments at once with CFR duplicates. This
        // evades the normal 16s hang timeout. Only intervene in a
        // foreground game when we have a DXGI alternative.
        if readable && !self.sharing && self.recover_stalled_game_fallback(game_in_foreground) {
            return self.take_ring_child();
        }
        if startup_stall || runtime_stall {
            // A live encoder with a backed-up pipe can still deliver every
            // frame. Stale samples and a stuck encoder get no extra time.
            if !self.sharing
                && self.ring_meter.draining()
                && last_progress.is_some_and(|t| {
                    t.elapsed() < Duration::from_secs(BURST_SECS + u64::from(self.segment_secs) + 2)
                })
            {
                return None;
            }
            let shared_copy = self.sharing;
            let reason = if startup_stall {
                "startup stall (no finalized segments)"
            } else {
                "runtime stall (segments stopped advancing)"
            };
            let orphaned_child = self.take_ring_child();
            if !shared_copy {
                self.record_profile_failure(reason);
            }
            return orphaned_child;
        }

        None
    }

    fn publish_scan(&mut self, scan: Scan) -> Option<Vec<RingSegment>> {
        let Scan {
            request,
            stats,
            current,
        } = scan;
        if !request.valid.load(Ordering::Acquire)
            || self.generation != request.generation
            || self.ring_dir != request.ring_dir
            || self.child.is_some() != request.active
        {
            return None;
        }
        let Some(stats) = stats else {
            return Some(Vec::new());
        };
        self.cached_ring_stats = stats;
        self.kept_gens.retain(|g| request.generations.contains(g));
        if request.active {
            self.first_segment_pts = request.first_segment_pts;
            self.produced_finalized_segment |= has_completed_segment(&current);
            if update_segment_progress(
                &current,
                &mut self.last_seen_newest_seq,
                &mut self.last_seen_newest_bytes,
            ) {
                self.last_segment_progress_at = Some(Instant::now());
            }
        }
        Some(current)
    }

    // Only for isolated fixtures or after the child has stopped.
    pub(super) fn prune_and_scan_segments(&mut self) -> Vec<RingSegment> {
        self.begin_maintenance()
            .and_then(Maintenance::run)
            .and_then(|scan| self.publish_scan(scan))
            .unwrap_or_default()
    }
}

impl Maintenance {
    pub(crate) fn run(mut self) -> Option<Scan> {
        let gens = &self.generations;
        let order = |g: u64| gens.iter().position(|&x| x == g).unwrap_or(0);
        let mut segs: Vec<RingSegment> = Vec::new();

        // Preserve the previous buffer on transient read failure. A failed
        // pass still counts as a sample without progress for the watchdog.
        let Ok(entries) = fs::read_dir(&self.ring_dir) else {
            return Some(Scan {
                request: self,
                stats: None,
                current: Vec::new(),
            });
        };
        for entry in entries {
            if !self.valid.load(Ordering::Acquire) {
                return None;
            }
            let Ok(entry) = entry else {
                return Some(Scan {
                    request: self,
                    stats: None,
                    current: Vec::new(),
                });
            };
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_file() {
                continue;
            }
            let path = entry.path();
            let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if let Some((seg_gen, seq)) = parse_segment_name(fname) {
                // A newer worker may already be writing into this directory.
                if seg_gen > self.generation {
                    continue;
                }
                if !gens.contains(&seg_gen) {
                    let _ = fs::remove_file(path);
                } else if let Some(meta) = segment_metadata(&entry) {
                    segs.push(RingSegment {
                        generation: seg_gen,
                        seq,
                        path,
                        bytes: meta.len(),
                        modified: meta.modified().ok(),
                    });
                }
            } else if let Some(csv_gen) = parse_segment_list_name(fname) {
                if csv_gen < self.generation && !gens.contains(&csv_gen) {
                    let _ = fs::remove_file(path);
                }
            }
        }
        segs.sort_by_key(|s| (order(s.generation), s.generation, s.seq));

        // A catching-up muxer can roll many segments between two scans.
        // Protect the start of the replay while the saver links its files.
        // The configured byte limit and low-space protection still take priority.
        let extra = if self.meter.draining() || self.hold_until.is_some_and(|t| Instant::now() < t)
        {
            30
        } else {
            0
        };
        let max_keep = ((self.max_duration_secs + extra)
            .div_ceil(self.segment_secs.max(1))
            .max(2)
            + 2) as usize;
        let max_age = Duration::from_secs(u64::from(
            self.max_duration_secs + extra + self.segment_secs,
        ));
        let excess = segs.len().saturating_sub(max_keep);
        let mut kept: Vec<RingSegment> = Vec::with_capacity(segs.len());
        for (i, seg) in segs.into_iter().enumerate() {
            let stale = seg.generation != self.generation
                && seg
                    .modified
                    .is_some_and(|m| m.elapsed().unwrap_or_default() > max_age);
            if !self.valid.load(Ordering::Acquire) {
                return None;
            }
            if i < excess || stale {
                let _ = fs::remove_file(&seg.path);
            } else {
                kept.push(seg);
            }
        }

        // Enforce optional max disk cache byte limit while always preserving the 2 newest segments.
        if self.max_disk_cache_bytes > 0 && kept.len() > 2 {
            let mut total_bytes: u64 = kept.iter().map(|s| s.bytes).sum();
            let mut drop_prefix = 0usize;
            let limit = kept.len() - 2;
            while drop_prefix < limit && total_bytes > self.max_disk_cache_bytes {
                if !self.valid.load(Ordering::Acquire) {
                    return None;
                }
                if fs::remove_file(&kept[drop_prefix].path).is_ok() {
                    total_bytes = total_bytes.saturating_sub(kept[drop_prefix].bytes);
                    drop_prefix += 1;
                } else {
                    break;
                }
            }
            if drop_prefix > 0 {
                kept.drain(..drop_prefix);
            }
        }

        // Forget runs that have no segments left.
        self.generations
            .retain(|g| kept.iter().any(|s| s.generation == *g));

        // Update cached RingStats from the surviving in-memory segment list (zero extra syscalls).
        let total_bytes: u64 = kept.iter().map(|s| s.bytes).sum();
        let ready_slice = if self.active && !kept.is_empty() {
            &kept[..kept.len() - 1]
        } else {
            &kept[..]
        };
        let ready_paths: Vec<PathBuf> = ready_slice
            .iter()
            .filter(|s| s.bytes > 1024)
            .map(|s| s.path.clone())
            .collect();
        let count = ready_paths.len();
        let buffered_secs =
            (count as f32 * self.segment_secs as f32).min(self.max_duration_secs as f32);
        let stats = RingStats {
            segment_count: count,
            buffered_secs,
            total_bytes,
            segments: ready_paths,
        };

        let cur_gen = self.generation;
        #[cfg(windows)]
        {
            // Unlink expired files before releasing their cache handles.
            let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if !self.valid.load(Ordering::Acquire) {
                return None;
            }
            cache.set_budget(self.ram_cap_mb);
            cache.sync(&self.ring_dir, &kept, cur_gen, self.active);
        }
        let current: Vec<_> = kept
            .into_iter()
            .filter(|s| s.generation == cur_gen)
            .collect();
        if self.active && self.first_segment_pts.is_none() && !current.is_empty() {
            self.first_segment_pts = read_segment_csv_first_start(&self.ring_dir, cur_gen);
        }
        Some(Scan {
            request: self,
            stats: Some(stats),
            current,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(dir: &Path) -> LiveCaptureSupervisor {
        let gpu = GpuCapabilities {
            adapter_name: "fixture".into(),
            available_backends: vec![],
            supported_codecs: vec![],
            software_fallback_only: true,
        };
        let mut ring = LiveCaptureSupervisor::new(dir.into(), &AppConfig::default(), &gpu, &[]);
        ring.generation = 2;
        ring.segment_secs = 2;
        ring.max_duration_secs = 6;
        ring
    }

    #[test]
    fn a_single_scan_never_unlinks_newer_files_or_publishes_across_pause() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let mut ring = fixture(root);
        let request = ring.begin_maintenance().unwrap();
        assert!(ring.begin_maintenance().is_none());
        for n in 1..=3 {
            fs::write(root.join(format!("seg_g{n:06}_000000.mkv")), [0; 2048]).unwrap();
            fs::write(root.join(format!("segments_g{n:06}.csv")), []).unwrap();
        }
        let update = request.run().unwrap();
        assert_eq!(update.stats.as_ref().unwrap().segment_count, 1);
        assert!(!root.join("seg_g000001_000000.mkv").exists());
        assert!(root.join("seg_g000003_000000.mkv").exists());
        assert!(root.join("segments_g000003.csv").exists());
        ring.set_paused(true);
        assert!(ring.finish_maintenance(update, true).is_none());
        assert_eq!(ring.ring_stats().segment_count, 0);
        assert!(ring.begin_maintenance().is_some());
    }

    #[test]
    fn reaction_protection_cancels_old_pruning_and_byte_limits_still_apply() {
        let dir = tempfile::tempdir().unwrap();
        let mut ring = fixture(dir.path());
        for n in 0..10 {
            fs::write(
                dir.path().join(format!("seg_g000002_{n:06}.mkv")),
                [0; 2048],
            )
            .unwrap();
        }
        let request = ring.begin_maintenance().unwrap();
        ring.retain_reactions(Instant::now() + Duration::from_secs(3));
        assert!(request.run().is_none());
        assert_eq!(ring.prune_and_scan_segments().len(), 10);
        ring.max_disk_cache_bytes = 4096;
        let current = ring.prune_and_scan_segments();
        assert_eq!(current.iter().map(|s| s.seq).collect::<Vec<_>>(), [8, 9]);
        assert_eq!(ring.ring_stats().total_bytes, 4096);
    }

    #[test]
    fn catch_up_preserves_pre_trigger_history_without_a_custom_command() {
        let dir = tempfile::tempdir().unwrap();
        let mut ring = fixture(dir.path());
        for n in 0..10 {
            fs::write(
                dir.path().join(format!("seg_g000002_{n:06}.mkv")),
                [0; 2048],
            )
            .unwrap();
        }
        let request = ring.begin_maintenance().unwrap();
        // A backlog that started during the scan must still protect the replay.
        ring.ring_meter
            .worker_sample("600 600 0 0 0 0 0 0 0 0 0 0 0 600 40000000 0 0 600");
        let update = request.run().unwrap();
        assert_eq!(update.current.len(), 10);
        assert!(ring.publish_scan(update).is_some());
        ring.ring_meter = metrics::Meter::default();
        assert_eq!(ring.prune_and_scan_segments().len(), 5);
    }

    #[test]
    fn canceled_wait_does_not_stage_or_block_on_a_stalled_generation() {
        let dir = tempfile::tempdir().unwrap();
        let ring = fixture(dir.path());
        fs::write(dir.path().join("seg_g000002_000000.mkv"), [0; 2048]).unwrap();
        let mut snap = ring.remux_snapshot();
        snap.is_capturing = true;
        let cancel = AtomicBool::new(false);
        std::thread::scope(|scope| {
            let task = scope.spawn(|| {
                stage_remux_segments_with_timing(&snap, true, None, Some(2.5), Some(&cancel))
            });
            std::thread::sleep(Duration::from_millis(30));
            let started = Instant::now();
            cancel.store(true, Ordering::Release);
            assert_eq!(
                task.join().unwrap().err().as_deref(),
                Some("Replay canceled.")
            );
            assert!(started.elapsed() < Duration::from_secs(2));
        });
        assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 1);
    }
}
