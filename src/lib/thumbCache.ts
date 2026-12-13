const MAX_THUMB_CACHE = 300;
const thumbCache = new Map<string, string>();

export function thumbCacheKey(
  clipId: string,
  fileSizeBytes: number,
  coverFrameMs?: number | null,
): string {
  return `${clipId}:${fileSizeBytes}:${coverFrameMs ?? 0}`;
}

export function getCachedThumbnail(key: string): string | null {
  return thumbCache.get(key) ?? null;
}

export function setCachedThumbnail(key: string, path: string): void {
  if (!path) return;
  if (thumbCache.has(key)) {
    thumbCache.delete(key);
  } else if (thumbCache.size >= MAX_THUMB_CACHE) {
    const oldest = thumbCache.keys().next().value;
    if (oldest !== undefined) thumbCache.delete(oldest);
  }
  thumbCache.set(key, path);
}
