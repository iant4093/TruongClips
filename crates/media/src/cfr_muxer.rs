/// Strict Constant Frame Rate (CFR) monotonic PTS/DTS pacer.
/// Ensures zero VFR audio desync when importing TruongClips `.mp4` files into DaVinci Resolve or Premiere Pro.
#[derive(Debug, Clone)]
pub struct CfrPacer {
    target_fps: u32,
    start_source_pts_ns: Option<i64>,
    last_source_pts_ns: Option<i64>,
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
        Self {
            target_fps: target_fps.max(1),
            start_source_pts_ns: None,
            last_source_pts_ns: None,
            next_frame_index: 0,
            dropped_frames: 0,
            duplicated_frames: 0,
        }
    }

    fn pts_for_index(&self, idx: u64) -> i64 {
        ((idx as i128 * 1_000_000_000i128) / i128::from(self.target_fps)) as i64
    }

    pub fn pace(&mut self, source_pts_ns: i64) -> PaceDecision {
        let mut base = *self.start_source_pts_ns.get_or_insert(source_pts_ns);
        // Handle backward PTS discontinuity (e.g. clock reset to 0 or capture restart) by
        // re-anchoring with ceiling division so the incoming frame lands cleanly on `next_frame_index`.
        if self.next_frame_index > 0
            && self
                .last_source_pts_ns
                .is_some_and(|last| source_pts_ns < last)
        {
            let expected_elapsed_ns = ((self.next_frame_index as i128 * 1_000_000_000i128
                + i128::from(self.target_fps)
                - 1)
                / i128::from(self.target_fps)) as i64;
            base = source_pts_ns.saturating_sub(expected_elapsed_ns);
            self.start_source_pts_ns = Some(base);
        }
        self.last_source_pts_ns = Some(source_pts_ns);
        let elapsed_ns = source_pts_ns.saturating_sub(base).max(0);
        let target_index =
            ((elapsed_ns as i128 * i128::from(self.target_fps)) / 1_000_000_000i128).max(0) as u64;

        if self.next_frame_index > 0 && target_index < self.next_frame_index {
            self.dropped_frames = self.dropped_frames.saturating_add(1);
            return PaceDecision::DropTooEarly;
        }

        let max_emit = u64::from(self.target_fps);
        let needed = target_index
            .saturating_sub(self.next_frame_index)
            .saturating_add(1);
        let emit_count = needed.min(max_emit);

        // If a multi-second pause exceeded `max_emit`, re-anchor `start_source_pts_ns`
        // so subsequent frames resume normal 1:1 pacing instead of bursting forever.
        if needed > max_emit {
            let skipped = needed - max_emit;
            let skipped_ns =
                ((skipped as i128 * 1_000_000_000i128) / i128::from(self.target_fps)) as i64;
            self.start_source_pts_ns = Some(base.saturating_add(skipped_ns));
        }

        if emit_count > 1 {
            self.duplicated_frames = self.duplicated_frames.saturating_add(emit_count - 1);
        }

        let mut pts_list_ns = Vec::with_capacity(emit_count as usize);
        for _ in 0..emit_count {
            pts_list_ns.push(self.pts_for_index(self.next_frame_index));
            self.next_frame_index = self.next_frame_index.saturating_add(1);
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
        assert_eq!(
            pacer.pace(0),
            PaceDecision::Emit {
                pts_list_ns: vec![0]
            }
        );
        assert_eq!(pacer.pace(2_000_000), PaceDecision::DropTooEarly);
        assert_eq!(pacer.dropped_frames(), 1);

        match pacer.pace(50_000_000) {
            PaceDecision::Emit { pts_list_ns } => {
                assert_eq!(pts_list_ns.len(), 3);
                assert!(pts_list_ns.windows(2).all(|w| w[1] > w[0]));
            }
            PaceDecision::DropTooEarly => panic!("expected emit"),
        }
        assert_eq!(pacer.duplicated_frames(), 2);

        // Long 10s freeze caps to 1s (60 frames) and re-anchors so the next frame emits 1 frame.
        match pacer.pace(10_050_000_000) {
            PaceDecision::Emit { pts_list_ns } => assert_eq!(pts_list_ns.len(), 60),
            PaceDecision::DropTooEarly => panic!("expected emit"),
        }
        match pacer.pace(10_066_700_000) {
            PaceDecision::Emit { pts_list_ns } => assert_eq!(pts_list_ns.len(), 1),
            PaceDecision::DropTooEarly => panic!("expected emit"),
        }
    }

    #[test]
    fn backward_pts_reset_to_zero_reanchors_without_dropping() {
        let mut pacer = CfrPacer::new(60);
        assert!(matches!(pacer.pace(0), PaceDecision::Emit { .. }));
        assert!(matches!(pacer.pace(17_000_000), PaceDecision::Emit { .. }));
        let before_drops = pacer.dropped_frames();
        // Capture restart resets source PTS back to 0 (equal to original base = 0).
        match pacer.pace(0) {
            PaceDecision::Emit { pts_list_ns } => {
                assert_eq!(pts_list_ns.len(), 1);
                assert!(pts_list_ns[0] > 16_666_666);
            }
            PaceDecision::DropTooEarly => panic!("reset to 0 must re-anchor and emit"),
        }
        assert_eq!(pacer.dropped_frames(), before_drops);
    }
}
