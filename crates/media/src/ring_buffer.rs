use std::collections::VecDeque;
use truongclips_capture_traits::EncodedPacket;

/// Bounded RAM-only ring buffer storing encoded GOPs in memory for zero SSD wear.
/// Guarantees the oldest retained packet is always an IDR keyframe so every saved replay
/// or live-buffer scrub snapshot starts cleanly without macroblocking.
#[derive(Debug)]
pub struct RamRingBuffer {
    packets: VecDeque<EncodedPacket>,
    max_duration_ns: i64,
    max_bytes: usize,
    current_bytes: usize,
    dropped_gops: u64,
}

impl RamRingBuffer {
    pub fn new(duration_secs: u32, ram_cap_mb: u32) -> Self {
        Self {
            packets: VecDeque::new(),
            max_duration_ns: i64::from(duration_secs.max(5)) * 1_000_000_000,
            max_bytes: (ram_cap_mb.max(32) as usize) * 1024 * 1024,
            current_bytes: 0,
            dropped_gops: 0,
        }
    }

    pub fn push(&mut self, packet: EncodedPacket) {
        self.current_bytes += packet.data.len();
        self.packets.push_back(packet);
        self.evict_if_needed();
    }

    fn evict_if_needed(&mut self) {
        while self.exceeds_limits() {
            if !self.drop_oldest_gop() {
                break;
            }
        }
    }

    fn exceeds_limits(&self) -> bool {
        if self.current_bytes > self.max_bytes {
            return true;
        }
        if let (Some(first), Some(last)) = (self.packets.front(), self.packets.back()) {
            return last.pts_ns.saturating_sub(first.pts_ns) > self.max_duration_ns;
        }
        false
    }

    /// Drops one full GOP from the front while leaving the next keyframe at the head.
    fn drop_oldest_gop(&mut self) -> bool {
        if self.packets.is_empty() {
            return false;
        }
        // Find the second keyframe index so we keep at least one complete GOP.
        let next_kf = self
            .packets
            .iter()
            .enumerate()
            .skip(1)
            .find(|(_, p)| p.is_keyframe)
            .map(|(idx, _)| idx);

        let drop_count = match next_kf {
            Some(idx) => idx,
            None => return false,
        };

        for _ in 0..drop_count {
            if let Some(removed) = self.packets.pop_front() {
                self.current_bytes = self.current_bytes.saturating_sub(removed.data.len());
            }
        }
        self.dropped_gops += 1;
        true
    }

    pub fn clear(&mut self) {
        self.packets.clear();
        self.current_bytes = 0;
    }

    pub fn len(&self) -> usize {
        self.packets.len()
    }

    pub fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub fn memory_bytes(&self) -> u64 {
        self.current_bytes as u64
    }

    pub fn dropped_gops(&self) -> u64 {
        self.dropped_gops
    }

    pub fn buffered_secs(&self) -> f32 {
        match (self.packets.front(), self.packets.back()) {
            (Some(first), Some(last)) => {
                let span_ns = last.pts_ns.saturating_sub(first.pts_ns).max(0);
                (span_ns as f64 / 1_000_000_000.0) as f32
            }
            _ => 0.0,
        }
    }

    /// Extracts a snapshot starting from the first keyframe at or before the requested lookback.
    pub fn snapshot_packets(&self, lookback_secs: Option<u32>) -> Vec<EncodedPacket> {
        if self.packets.is_empty() {
            return Vec::new();
        }
        let Some(secs) = lookback_secs else {
            return self.packets.iter().cloned().collect();
        };
        let last_pts = self.packets.back().map_or(0, |p| p.pts_ns);
        let cutoff = last_pts.saturating_sub(i64::from(secs) * 1_000_000_000);

        let mut start_idx = 0;
        for (i, pkt) in self.packets.iter().enumerate() {
            if pkt.is_keyframe && pkt.pts_ns <= cutoff {
                start_idx = i;
            }
        }
        self.packets.iter().skip(start_idx).cloned().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_pkt(sec: i64, kf: bool, size: usize) -> EncodedPacket {
        EncodedPacket {
            pts_ns: sec * 1_000_000_000,
            dts_ns: sec * 1_000_000_000,
            is_keyframe: kf,
            data: vec![0xAA; size],
        }
    }

    #[test]
    fn evicts_full_gops_and_preserves_leading_keyframe() {
        let mut buf = RamRingBuffer::new(5, 64);
        for sec in 0..10 {
            let kf = sec % 2 == 0;
            buf.push(mk_pkt(sec, kf, 1024));
        }
        let snap = buf.snapshot_packets(None);
        assert!(!snap.is_empty());
        assert!(snap[0].is_keyframe);
        assert!(buf.buffered_secs() <= 6.0);
        assert!(buf.dropped_gops() >= 1);
    }

    #[test]
    fn respects_byte_cap() {
        let mut buf = RamRingBuffer::new(300, 32); // 32 MB cap
        let chunk = 10 * 1024 * 1024; // 10 MB per keyframe
        for sec in 0..6 {
            buf.push(mk_pkt(sec, true, chunk));
        }
        assert!(buf.memory_bytes() <= 32 * 1024 * 1024);
    }
}
