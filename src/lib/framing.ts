import type { CSSProperties } from 'react';
import type { CameraTrack, ClipRecord, CropPreset, CropSettings, FacecamEdit } from '../types/ipc';

export interface Size {
  width: number;
  height: number;
}
export interface Box extends Size {
  x: number;
  y: number;
}
export type Handle = 'move' | 'n' | 's' | 'w' | 'e' | 'nw' | 'ne' | 'sw' | 'se';

export const whole: CropSettings = { preset: 'none', x: 0, y: 0, width: 1, height: 1, zoom: 1 };
export const defaultCamera: FacecamEdit = {
  visible: true,
  x: 0.97,
  y: 0.96,
  width: 0.24,
  mirror: false,
  sync_ms: 0,
};
export const cropPresets: Array<{ id: CropPreset; label: string }> = [
  { id: 'none', label: 'No Crop' },
  { id: 'custom', label: 'Custom' },
  { id: 'zoom16x9', label: 'Zoom' },
  { id: 'vertical9x16_left', label: 'Vertical (Left)' },
  { id: 'vertical9x16_center', label: 'Vertical (Center)' },
  { id: 'vertical9x16_right', label: 'Vertical (Right)' },
];

export const clamp = (v: number, min: number, max: number) => Math.max(min, Math.min(max, v));
function clean(v: unknown, fallback: number) {
  return typeof v === 'number' && Number.isFinite(v) ? v : fallback;
}
const even = (n: number) => 2 * Math.round(n / 2);
const down = (n: number) => 2 * Math.floor(n / 2);
const minimum = (size: number) => Math.min(size, Math.max(16, 2 * Math.ceil(size * 0.005)));

export function canvasSize(w: number, h: number): Size {
  return w >= 2 && h >= 2 ? { width: down(w), height: down(h) } : { width: 1920, height: 1080 };
}

// Use even source pixels throughout editing and normalize only at the storage
// boundary. FFmpeg rounds these coordinates to 4:2:0 sample boundaries too.
export function constrain(b: Box, s: Size): Box {
  const width = clamp(even(clean(b.width, s.width)), minimum(s.width), s.width);
  const height = clamp(even(clean(b.height, s.height)), minimum(s.height), s.height);
  return {
    width,
    height,
    x: clamp(even(clean(b.x, 0)), 0, s.width - width),
    y: clamp(even(clean(b.y, 0)), 0, s.height - height),
  };
}
export function cropBox(crop: CropSettings, s: Size): Box {
  const { width: w, height: h } = s;
  if (crop.preset.startsWith('vertical9x16')) {
    const width = Math.max(2, down(Math.min(w, (h * 9) / 16)));
    return {
      width,
      height: h,
      y: 0,
      x:
        crop.preset === 'vertical9x16_left'
          ? 0
          : crop.preset === 'vertical9x16_right'
            ? w - width
            : down((w - width) / 2),
    };
  }
  if (crop.preset === 'zoom16x9') {
    const z = clamp(clean(crop.zoom, 1), 1, 4);
    const bw = clamp(clean(crop.width, 1), 0.1, 1);
    const bh = clamp(clean(crop.height, 1), 0.1, 1);
    const width = clamp(bw / z, 0.1, 1);
    const height = clamp(bh / z, 0.1, 1);
    const x = clamp(clean(crop.x, 0), 0, 1 - bw) + (bw - width) / 2;
    const y = clamp(clean(crop.y, 0), 0, 1 - bh) + (bh - height) / 2;
    const scaled = (dim: number, fraction: number) => down(dim * Number(fraction.toFixed(4)));
    return {
      x: scaled(w, x),
      y: scaled(h, y),
      width: Math.max(2, scaled(w, width)),
      height: Math.max(2, scaled(h, height)),
    };
  }
  if (crop.preset === 'custom')
    return constrain(
      { x: crop.x * w, y: crop.y * h, width: crop.width * w, height: crop.height * h },
      s,
    );
  return { x: 0, y: 0, width: w, height: h };
}

export function customCrop(b: Box, s: Size): CropSettings {
  const t = constrain(b, s);
  return {
    preset: 'custom',
    zoom: 1,
    x: t.x / s.width,
    y: t.y / s.height,
    width: t.width / s.width,
    height: t.height / s.height,
  };
}

export function ratioBox(b: Box, s: Size, ratio: number): Box {
  if (!ratio) return b;
  const maxWidth = Math.min(s.width, s.height * ratio);
  // Preserve the scale relative to the largest fitting frame. Cycling
  // between portrait and landscape must not repeatedly shrink a selection.
  const scale = Math.max(b.width / s.width, b.height / s.height);
  const width = clamp(
    maxWidth * scale,
    Math.max(minimum(s.width), minimum(s.height) * ratio),
    maxWidth,
  );
  const height = width / ratio;
  return constrain(
    { x: b.x + (b.width - width) / 2, y: b.y + (b.height - height) / 2, width, height },
    s,
  );
}

export function drawCrop(
  s: Size,
  fromX: number,
  fromY: number,
  dx: number,
  dy: number,
  ratio = 0,
): Box {
  const maxW = dx < 0 ? fromX : s.width - fromX;
  const maxH = dy < 0 ? fromY : s.height - fromY;
  let width = clamp(Math.abs(dx), minimum(s.width), maxW);
  let height = clamp(Math.abs(dy), minimum(s.height), maxH);
  if (ratio > 0) {
    const minW = Math.max(minimum(s.width), minimum(s.height) * ratio);
    width = clamp(Math.max(width, height * ratio), minW, Math.min(maxW, maxH * ratio));
    height = width / ratio;
  }
  return constrain(
    {
      x: fromX - (dx < 0 ? width : 0),
      y: fromY - (dy < 0 ? height : 0),
      width,
      height,
    },
    s,
  );
}

export function dragCrop(b: Box, s: Size, handle: Handle, dx: number, dy: number, ratio = 0): Box {
  if (handle === 'move') return constrain({ ...b, x: b.x + dx, y: b.y + dy }, s);
  const sx = handle.includes('w') ? -1 : handle.includes('e') ? 1 : 0;
  const sy = handle.includes('n') ? -1 : handle.includes('s') ? 1 : 0;
  const ax = b.x + ((1 - sx) * b.width) / 2;
  const ay = b.y + ((1 - sy) * b.height) / 2;
  const maxW = sx < 0 ? ax : sx > 0 ? s.width - ax : 2 * Math.min(ax, s.width - ax);
  const maxH = sy < 0 ? ay : sy > 0 ? s.height - ay : 2 * Math.min(ay, s.height - ay);
  let width = clamp(b.width + sx * dx, minimum(s.width), maxW);
  let height = clamp(b.height + sy * dy, minimum(s.height), maxH);
  if (ratio > 0) {
    const byX = sx !== 0 && (sy === 0 || Math.abs(dx) >= Math.abs(dy) * ratio);
    const high = Math.min(maxW, maxH * ratio);
    width = clamp(
      byX ? width : height * ratio,
      Math.min(high, Math.max(minimum(s.width), minimum(s.height) * ratio)),
      high,
    );
    height = width / ratio;
  }
  return constrain(
    { width, height, x: ax - ((1 - sx) * width) / 2, y: ay - ((1 - sy) * height) / 2 },
    s,
  );
}

export function frameStyle(b: Box, s: Size): CSSProperties {
  return {
    left: (100 * b.x) / s.width + '%',
    top: (100 * b.y) / s.height + '%',
    width: (100 * b.width) / s.width + '%',
    height: (100 * b.height) / s.height + '%',
  };
}
export function pictureStyle(b: Box, s: Size): CSSProperties {
  return {
    position: 'absolute',
    objectFit: 'fill',
    maxWidth: 'none',
    maxHeight: 'none',
    width: (100 * s.width) / b.width + '%',
    height: (100 * s.height) / b.height + '%',
    left: (-100 * b.x) / b.width + '%',
    top: (-100 * b.y) / b.height + '%',
  };
}
export function fitPicture(size: Size): CSSProperties {
  const aspect = size.width / size.height;
  return {
    width: 'min(100%, calc(100cqh * ' + aspect + '))',
    height: 'min(100%, calc(100cqw / ' + aspect + '))',
    aspectRatio: String(aspect),
  };
}

export function cameraTrack(raw?: string): CameraTrack | null {
  if (!raw?.includes('"facecam"')) return null;
  try {
    const track = JSON.parse(raw)?.facecam as CameraTrack | undefined;
    return typeof track?.id === 'string' &&
      track.id &&
      Number.isFinite(track.offset_ms) &&
      track.duration_ms > 0 &&
      Number.isFinite(track.duration_ms) &&
      Number.isSafeInteger(track.bytes) &&
      track.bytes > 0
      ? track
      : null;
  } catch {
    return null;
  }
}
// The primary file's size is a media-cache key. Only disk usage includes
// the optional companion, with one parse per immutable clip during sorting.
const companionSizes = new WeakMap<ClipRecord, number>();
export function clipStorageBytes(clip: ClipRecord) {
  if (!clip.health_json?.includes('"facecam"')) return clip.file_size_bytes;
  let bytes = companionSizes.get(clip);
  if (bytes === undefined) {
    bytes = cameraTrack(clip.health_json)?.bytes ?? 0;
    companionSizes.set(clip, bytes);
  }
  return clip.file_size_bytes + bytes;
}

export function restoreCameraEdit(value: unknown, fallback?: FacecamEdit): FacecamEdit | undefined {
  if (!value || typeof value !== 'object') return fallback;
  const item = value as Partial<FacecamEdit>;
  return {
    visible: item.visible === true,
    mirror: item.mirror === true,
    width: clamp(clean(item.width, defaultCamera.width), 0.1, 0.6),
    x: clamp(clean(item.x, defaultCamera.x), 0, 1),
    y: clamp(clean(item.y, defaultCamera.y), 0, 1),
    sync_ms: clamp(Math.round(clean(item.sync_ms, 0)), -2000, 2000),
  };
}

// The media filter receives Rust f32 values formatted to seven decimal
// places. Match that rounding (ties to even) before snapping to video pixels.
function cameraFraction(value: number) {
  const scaled = Math.fround(value) * 1e7;
  const floor = Math.floor(scaled);
  return (scaled - floor === 0.5 && floor % 2 === 0 ? floor : Math.round(scaled)) / 1e7;
}

export function cameraBox(p: FacecamEdit, s: Size): Box {
  const size = Math.min(s.width * cameraFraction(clamp(p.width, 0.1, 0.6)), s.height * 1.6);
  const width = Math.max(2, even(size));
  const height = Math.max(2, even((size * 9) / 16));
  return {
    width,
    height,
    x: down((s.width - width) * cameraFraction(p.x)),
    y: down((s.height - height) * cameraFraction(p.y)),
  };
}

export type CameraHandle = 'move' | 'nw' | 'ne' | 'sw' | 'se';

function cameraPosition(px: number, room: number) {
  if (room <= 0 || px <= 0) return 0;
  const target = even(px);
  if (target >= room) return 1;
  // The export filter floors positions to even pixels. Stay inside the
  // requested pixel pair after the edit is serialized as a float.
  return target === 0 ? 0 : (target + 0.5) / room;
}

export function placeCamera(p: FacecamEdit, s: Size, left: number, top: number): FacecamEdit {
  const box = cameraBox(p, s);
  return {
    ...p,
    x: cameraPosition(left, s.width - box.width),
    y: cameraPosition(top, s.height - box.height),
  };
}

export function moveCamera(p: FacecamEdit, s: Size, dx: number, dy: number): FacecamEdit {
  const b = cameraBox(p, s);
  const next = placeCamera(p, s, b.x + dx, b.y + dy);
  return {
    ...next,
    x: even(dx) ? next.x : p.x,
    y: even(dy) ? next.y : p.y,
  };
}

// Camera footage is always 16:9. Width stays relative to the final crop,
// so the same normalized placement works in the player and in Quick Share.
export function sizeCamera(p: FacecamEdit, s: Size, pixels: number): FacecamEdit {
  const width = clamp(even(pixels) + 0.01, s.width * 0.1, Math.min(s.height * 1.6, s.width * 0.6));
  return { ...p, width: clamp(width / s.width, 0.1, 0.6) };
}

export function dragCamera(
  p: FacecamEdit,
  s: Size,
  handle: CameraHandle,
  dx: number,
  dy: number,
): FacecamEdit {
  if (handle === 'move') return moveCamera(p, s, dx, dy);
  const b = cameraBox(p, s);
  const west = handle.endsWith('w');
  const north = handle.startsWith('n');
  const anchorX = west ? b.x + b.width : b.x;
  const anchorY = north ? b.y + b.height : b.y;
  const roomX = west ? anchorX : s.width - anchorX;
  const roomY = north ? anchorY : s.height - anchorY;
  const delta =
    Math.abs(dx) >= (Math.abs(dy) * 16) / 9 ? (west ? -dx : dx) : ((north ? -dy : dy) * 16) / 9;
  if (Math.abs(delta) < 1) return p;
  // Stay below a rounding boundary when the opposite edge is flush.
  const limit = Math.min(roomX, down(((roomY + 0.99) * 16) / 9));
  const next = sizeCamera(p, s, Math.min(b.width + delta, limit));
  const rect = cameraBox(next, s);
  if (rect.width === b.width && rect.height === b.height) return p;
  return placeCamera(
    next,
    s,
    west ? anchorX - rect.width : anchorX,
    north ? anchorY - rect.height : anchorY,
  );
}
