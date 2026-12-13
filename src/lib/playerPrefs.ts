import type { CaptionFontId } from '../types/ipc';

const VOLUME_KEY = 'truongclips:previewVolume';
const MUTED_KEY = 'truongclips:previewMuted';
const CAPTION_FONT_KEY = 'truongclips:captionFont';

export interface CaptionFontOption {
  id: CaptionFontId;
  label: string;
  fontFamily: string;
  fontWeight: number;
  letterSpacing?: string;
}

export const CAPTION_FONTS: readonly CaptionFontOption[] = [
  {
    id: 'sans',
    label: 'Clean Sans',
    fontFamily: "'Segoe UI', -apple-system, BlinkMacSystemFont, 'Helvetica Neue', Arial, sans-serif",
    fontWeight: 600,
  },
  {
    id: 'impact',
    label: 'Bold Impact',
    fontFamily: "Impact, 'Arial Black', Haettenschweiler, sans-serif",
    fontWeight: 400,
    letterSpacing: '0.025em',
  },
  {
    id: 'rounded',
    label: 'Rounded',
    fontFamily: "'Trebuchet MS', 'SF Pro Rounded', 'Arial Rounded MT Bold', Verdana, sans-serif",
    fontWeight: 700,
  },
  {
    id: 'serif',
    label: 'Classic Serif',
    fontFamily: "Georgia, 'Times New Roman', serif",
    fontWeight: 600,
  },
  {
    id: 'mono',
    label: 'Mono',
    fontFamily: "'Cascadia Mono', Consolas, 'SF Mono', 'Courier New', monospace",
    fontWeight: 600,
  },
  {
    id: 'playful',
    label: 'Playful',
    fontFamily: "'Comic Sans MS', 'Chalkboard SE', cursive, sans-serif",
    fontWeight: 700,
  },
];

export function isValidCaptionFont(value: unknown): value is CaptionFontId {
  return typeof value === 'string' && CAPTION_FONTS.some((f) => f.id === value);
}

export function getCaptionFontOption(fontId?: string | null): CaptionFontOption {
  return CAPTION_FONTS.find((f) => f.id === fontId) ?? CAPTION_FONTS[0];
}

export function loadCaptionFont(): CaptionFontId {
  try {
    const raw = window.localStorage.getItem(CAPTION_FONT_KEY);
    if (isValidCaptionFont(raw)) return raw;
  } catch {
    // ignore storage restrictions
  }
  return 'sans';
}

export function saveCaptionFont(font: CaptionFontId): void {
  try {
    window.localStorage.setItem(CAPTION_FONT_KEY, font);
  } catch {
    // ignore storage restrictions
  }
}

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
