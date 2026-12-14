import type { ClipRecord } from '../types/ipc';

export const SEEN_CLIPS_STORAGE_KEY = 'truongclips.clips.seen.v1';

export interface SeenClipsWatermark {
  lastSeenCreatedAt: number;
  seenIds: string[];
}

export function loadSeenWatermark(): SeenClipsWatermark | null {
  try {
    const raw = window.localStorage.getItem(SEEN_CLIPS_STORAGE_KEY);
    if (!raw) return null;
    const parsed = JSON.parse(raw) as Partial<SeenClipsWatermark>;
    if (
      typeof parsed.lastSeenCreatedAt !== 'number' ||
      !Number.isFinite(parsed.lastSeenCreatedAt)
    ) {
      return null;
    }
    const seenIds = Array.isArray(parsed.seenIds)
      ? parsed.seenIds.filter((id): id is string => typeof id === 'string')
      : [];
    return { lastSeenCreatedAt: parsed.lastSeenCreatedAt, seenIds };
  } catch {
    return null;
  }
}

export function saveSeenWatermark(watermark: SeenClipsWatermark): void {
  try {
    window.localStorage.setItem(SEEN_CLIPS_STORAGE_KEY, JSON.stringify(watermark));
  } catch {
    // Ignore storage quota or restricted-context errors.
  }
}

export function buildBaselineWatermark(
  clips: ClipRecord[],
  nowSecs = Math.floor(Date.now() / 1000),
): SeenClipsWatermark {
  const maxCreatedAt = clips.reduce((max, c) => Math.max(max, c.created_at), nowSecs);
  const seenIds = clips.filter((c) => c.created_at === maxCreatedAt).map((c) => c.id);
  return { lastSeenCreatedAt: maxCreatedAt, seenIds };
}

export function computeUnseenClipIds(
  clips: ClipRecord[],
  watermark: SeenClipsWatermark,
): string[] {
  const seenSet = new Set(watermark.seenIds);
  return clips
    .filter((c) => c.created_at >= watermark.lastSeenCreatedAt && !seenSet.has(c.id))
    .map((c) => c.id);
}

export function markClipsSeenInWatermark(
  clips: ClipRecord[],
  watermark: SeenClipsWatermark,
  newlySeenIds: Iterable<string>,
): SeenClipsWatermark {
  const seenSet = new Set(watermark.seenIds);
  for (const id of newlySeenIds) {
    seenSet.add(id);
  }
  const remainingUnseen = clips.filter(
    (c) => c.created_at >= watermark.lastSeenCreatedAt && !seenSet.has(c.id),
  );
  if (remainingUnseen.length === 0) {
    const maxCreatedAt = clips.reduce(
      (max, c) => Math.max(max, c.created_at),
      watermark.lastSeenCreatedAt,
    );
    const idsAtMax = clips.filter((c) => c.created_at === maxCreatedAt).map((c) => c.id);
    return { lastSeenCreatedAt: maxCreatedAt, seenIds: idsAtMax };
  }
  const validIds = new Set(
    clips.filter((c) => c.created_at >= watermark.lastSeenCreatedAt).map((c) => c.id),
  );
  const filteredSeen = [...seenSet].filter((id) => validIds.has(id));
  // Bound `seenIds` in localStorage so an old filtered-out clip can never cause unbounded growth.
  const MAX_TRACKED_SEEN_IDS = 500;
  if (filteredSeen.length > MAX_TRACKED_SEEN_IDS) {
    const maxCreatedAt = clips.reduce(
      (max, c) => Math.max(max, c.created_at),
      watermark.lastSeenCreatedAt,
    );
    const idsAtMax = clips.filter((c) => c.created_at === maxCreatedAt).map((c) => c.id);
    return { lastSeenCreatedAt: maxCreatedAt, seenIds: idsAtMax };
  }
  return {
    lastSeenCreatedAt: watermark.lastSeenCreatedAt,
    seenIds: filteredSeen,
  };
}
