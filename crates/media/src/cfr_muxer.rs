/// Strict Constant Frame Rate (CFR) monotonic PTS/DTS pacer.
/// Ensures zero VFR audio desync when importing TruongClips `.mp4` files into DaVinci Resolve or Premiere Pro.
#[derive(Debug, Clone)]
pub struct CfrPacer {
    target_fps: u32,
    frame_duration_ns: i64,
    start_source_pts_ns: Option<i64>,
    next_frame_index: u64,
    dropped_frames: u64,
    duplicated_frames: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PaceDecision {
    /// Drop this input frame because it arrived too early for the target CFR grid.
    DropTooEarly,
    /// Emit one or more CFR output PTS timestamps (length > 1 duplicates the frame across a stutter).
    Emit { pts_list_ns: Vec<i64> },
}

impl CfrPacer {
    pub fn new(target_fps: u32) -> Self {
        let fps = target_fps.max(1);
        Self {
            target_fps: fps,
            frame_duration_ns: 1_000_000_000 / i64::from(fps),
            start_source_pts_ns: None,
            next_frame_index: 0,
            dropped_frames: 0,
            duplicated_frames: 0,
        }
    }

    pub fn pace(&mut self, source_pts_ns: i64) -> PaceDecision {
        let base = *self.start_source_pts_ns.get_or_insert(source_pts_ns);
        let elapsed_ns = source_pts_ns.saturating_sub(base).max(0);
        let target_index = (elapsed_ns / self.frame_duration_ns) as u64;

        if self.next_frame_index > 0 && target_index < self.next_frame_index {
            self.dropped_frames += 1;
            return PaceDecision::DropTooEarly;
        }

        // Cap catch-up duplication to 1 second of frames so a huge pause does not stall the encoder.
        let max_emit = u64::from(self.target_fps);
        let emit_count = (target_index - self.next_frame_index + 1).min(max_emit);
        if emit_count > 1 {
            self.duplicated_frames += emit_count - 1;
        }

        let mut pts_list_ns = Vec::with_capacity(emit_count as usize);
        for _ in 0..emit_count {
            pts_list_ns.push(self.next_frame_index as i64 * self.frame_duration_ns);
            self.next_frame_index += 1;
        }

        PaceDecision::Emit { pts_list_ns }
    }

    pub fn dropped_frames(&self) -> u64 {
        self.dropped_frames
    }

    pub fn duplicated_frames(&self) -> u64 {
        self.duplicated_frames
    }

    pub fn emitted_frames(&self) -> u64 {
        self.next_frame_index
    }

    pub fn target_fps(&self) -> u32 {
        self.target_fps
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_strict_monotonic_cfr_grid() {
        let mut pacer = CfrPacer::new(60);
        // Frame at t=0
        assert_eq!(
            pacer.pace(0),
            PaceDecision::Emit {
                pts_list_ns: vec![0]
            }
        );
        // Too-early duplicate at t=2ms -> dropped
        assert_eq!(pacer.pace(2_000_000), PaceDecision::DropTooEarly);
        assert_eq!(pacer.dropped_frames(), 1);

        // Stutter jump to t=50ms (~3 frames at 60fps -> emits frames 1, 2, 3)
        match pacer.pace(50_000_000) {
            PaceDecision::Emit { pts_list_ns } => {
                assert_eq!(pts_list_ns.len(), 3);
                assert!(pts_list_ns.windows(2).all(|w| w[1] > w[0]));
            }
            PaceDecision::DropTooEarly => panic!("expected emit"),
        }
        assert_eq!(pacer.duplicated_frames(), 2);
    }
}
