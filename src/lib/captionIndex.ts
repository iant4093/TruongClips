import type { CaptionSegment } from '../types/ipc';

// Keep original display order for overlapping captions. Cache the current
// interval and binary search on seeks, including jumps backwards.
export function indexCaptions(segments: CaptionSegment[]) {
  let latestEnd = -Infinity;
  const entries = segments
    .map((segment, order) => ({
      segment,
      order,
      until: Math.max(segment.start_ms + 1, segment.end_ms),
      lastEnd: 0,
    }))
    .sort((a, b) => a.segment.start_ms - b.segment.start_ms);
  for (const entry of entries) {
    latestEnd = Math.max(latestEnd, entry.until);
    entry.lastEnd = latestEnd;
  }
  let start = Infinity,
    end = -Infinity;
  let visible: CaptionSegment[] = [];
  return (ms: number) => {
    if (start <= ms && ms < end) return visible;
    let lo = 0,
      hi = entries.length;
    while (lo < hi) {
      const mid = (lo + hi) >>> 1;
      if (entries[mid].segment.start_ms <= ms) lo = mid + 1;
      else hi = mid;
    }
    start = ms;
    end = entries[lo]?.segment.start_ms ?? Infinity;
    const active = [];
    for (let i = lo - 1; i >= 0 && entries[i].lastEnd > ms; i--) {
      if (entries[i].until > ms) {
        end = Math.min(end, entries[i].until);
        active.push(entries[i]);
      }
    }
    visible = active.sort((a, b) => a.order - b.order).map((entry) => entry.segment);
    return visible;
  };
}
