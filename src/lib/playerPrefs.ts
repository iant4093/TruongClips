import type {
  BuiltinCaptionFontId,
  CaptionFontId,
  CaptionStyle,
  CustomCaptionFont,
} from '../types/ipc';

const VOLUME_KEY = 'truongclips:previewVolume';
const MUTED_KEY = 'truongclips:previewMuted';
const CAPTION_FONT_KEY = 'truongclips:captionFont';
const CAPTION_STYLE_KEY = 'truongclips:captionStyle';

export const CAPTION_STYLES: ReadonlyArray<readonly [CaptionStyle, string]> = [
  ['classic', 'Classic'],
  ['highlight', 'Word Highlight'],
  ['pop', 'Word Pop'],
  ['pill', 'Word Pill'],
];

export function isValidCaptionStyle(value: unknown): value is CaptionStyle {
  return value === 'classic' || value === 'highlight' || value === 'pop' || value === 'pill';
}

export function loadCaptionStyle(): CaptionStyle {
  try {
    const raw = window.localStorage.getItem(CAPTION_STYLE_KEY);
    if (isValidCaptionStyle(raw)) return raw;
  } catch {
    // ignore storage restrictions
  }
  return 'classic';
}

export function saveCaptionStyle(style: CaptionStyle): void {
  try {
    window.localStorage.setItem(CAPTION_STYLE_KEY, style);
  } catch {
    // ignore storage restrictions
  }
}

export interface CaptionFontOption {
  id: BuiltinCaptionFontId;
  label: string;
  fontFamily: string;
  fontWeight: number;
  letterSpacing?: string;
}

export interface ResolvedCaptionFontStyle {
  label: string;
  fontFamily: string;
  fontWeight: number;
  letterSpacing?: string;
}

export const CAPTION_FONTS: readonly CaptionFontOption[] = [
  {
    id: 'sans',
    label: 'Clean Sans',
    fontFamily:
      "'Segoe UI', -apple-system, BlinkMacSystemFont, 'Helvetica Neue', Arial, sans-serif",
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

const loadedCustomFonts = new Set<string>();

export function forgetCustomCaptionFont(fontId: string): void {
  loadedCustomFonts.delete(fontId);
}

export function customFontCssFamily(fontId: string): string {
  const safe = fontId.replace(/[^a-zA-Z0-9_-]/g, '_');
  return `TruongClipsCustom_${safe}`;
}

/** Registers a user-imported `.ttf`/`.otf` font with the browser's FontFaceSet so live captions render immediately. */
export async function ensureCustomCaptionFontLoaded(
  font: CustomCaptionFont,
  assetUrl: string,
): Promise<void> {
  if (typeof FontFace === 'undefined' || typeof document === 'undefined' || !document.fonts) {
    return;
  }
  if (loadedCustomFonts.has(font.id)) return;
  try {
    const safeUrl = assetUrl
      .replace(/[\r\n\0]/g, '')
      .replace(/\\/g, '%5C')
      .replace(/"/g, '%22');
    if (
      !safeUrl ||
      (!safeUrl.startsWith('asset:') &&
        !safeUrl.startsWith('http://asset.localhost/') &&
        !safeUrl.startsWith('https://asset.localhost/') &&
        !safeUrl.startsWith('blob:'))
    ) {
      return;
    }
    const cssName = customFontCssFamily(font.id);
    const face = new FontFace(cssName, `url("${safeUrl}")`);
    const loaded = await face.load();
    document.fonts.add(loaded);
    loadedCustomFonts.add(font.id);
  } catch {
    // fallback font family will still render safely
  }
}

export function isValidCaptionFont(value: unknown): value is CaptionFontId {
  if (typeof value !== 'string') return false;
  if (CAPTION_FONTS.some((f) => f.id === value)) return true;
  return value.startsWith('custom:') && value.length > 7 && value.length <= 180;
}

export function getCaptionFontOption(
  fontId?: string | null,
  customFonts?: readonly CustomCaptionFont[],
): ResolvedCaptionFontStyle {
  if (fontId && fontId.startsWith('custom:')) {
    const hit = customFonts?.find((f) => f.id === fontId);
    if (hit) {
      return {
        label: hit.family,
        fontFamily: `'${customFontCssFamily(hit.id)}', '${hit.family.replace(/'/g, '')}', sans-serif`,
        fontWeight: 400,
      };
    }
  }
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
