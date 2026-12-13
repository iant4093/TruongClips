const VOLUME_KEY = 'truongclips:previewVolume';
const MUTED_KEY = 'truongclips:previewMuted';

export function loadPreviewVolume(): number {
  try {
    const raw = window.localStorage.getItem(VOLUME_KEY);
    if (raw === null) return 1;
    const parsed = Number(raw);
    if (Number.isFinite(parsed)) {
      return Math.max(0, Math.min(1, parsed));
    }
  } catch {
    // ignore storage restrictions
  }
  return 1;
}

export function loadPreviewMuted(): boolean {
  try {
    return window.localStorage.getItem(MUTED_KEY) === 'true';
  } catch {
    return false;
  }
}

export function savePreviewVolume(volume: number): void {
  try {
    const clamped = Math.max(0, Math.min(1, Number.isFinite(volume) ? volume : 1));
    window.localStorage.setItem(VOLUME_KEY, String(clamped));
  } catch {
    // ignore storage restrictions
  }
}

export function savePreviewMuted(muted: boolean): void {
  try {
    window.localStorage.setItem(MUTED_KEY, muted ? 'true' : 'false');
  } catch {
    // ignore storage restrictions
  }
}
