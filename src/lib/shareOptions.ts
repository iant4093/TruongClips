import type { ClipEditPayload, ClipTrackMeta, ExportPreset } from '../types/ipc';

export const discordSizes = [10, 25, 50];
const preference = 'truongclips.quickShareSize';

export function discordSize(fallback = 10) {
  try {
    const saved = Number(localStorage.getItem(preference));
    if (discordSizes.includes(saved)) return saved;
  } catch {
    /* optional preference */
  }
  return discordSizes.includes(fallback) ? fallback : 10;
}

export function rememberDiscordSize(n: number) {
  if (!discordSizes.includes(n)) return;
  try {
    localStorage.setItem(preference, String(n));
  } catch {
    /* optional preference */
  }
}

export function discordPreset(size: number): ExportPreset {
  return size === 50 ? 'discord50_mb' : size === 25 ? 'discord25_mb' : 'discord10_mb';
}

// Saved transcripts predate per-track provenance. Treat any excluded stem
// or spot mute as potentially sensitive. A disabled duplicate mix is normal.
export function hasExcludedSpeech(edit: ClipEditPayload, tracks: ClipTrackMeta[]) {
  return tracks.some((t) => {
    if (tracks.length > 1 && t.role === 'mix') return false;
    const s = edit.tracks.find((v) => v.track_index === t.index);
    return !s || s.muted || s.volume === 0 || s.spot_mutes.length > 0;
  });
}

// Only play the original audio when it represents exactly what's selected.
// Otherwise render once and reuse the prepared file for Copy.
export function sourcePreview(
  edit: ClipEditPayload,
  tracks: ClipTrackMeta[],
  hdr: boolean,
): 'audio' | 'silent' | null {
  if (
    hdr ||
    edit.burn_captions ||
    edit.middle_cuts.length ||
    edit.ducking.enabled ||
    edit.auto_normalize_lufs !== null
  )
    return null;
  return sourceAudio(edit, tracks);
}

// The recorder writes its normal playback mix on track zero. Use that
// single decoder until the user makes a change that needs separate tracks.
export function sourceAudio(
  edit: ClipEditPayload,
  tracks: ClipTrackMeta[],
): 'audio' | 'silent' | null {
  if (!tracks.length || edit.tracks.every((t) => t.muted || t.volume === 0)) return 'silent';
  if (edit.ducking.enabled) return null;
  const first = tracks.find((t) => t.index === 0);
  if (!first || (tracks.length > 1 && first.role !== 'mix')) return null;
  const plain = (s: ClipEditPayload['tracks'][number]) =>
    s.volume === 1 && !s.sync_offset_ms && !s.spot_mutes.length && !s.fade_in_ms && !s.fade_out_ms;
  const main = edit.tracks.find((t) => t.track_index === 0);
  if (
    main &&
    !main.muted &&
    plain(main) &&
    edit.tracks.every((t) => t.track_index === 0 || t.muted)
  )
    return 'audio';
  if (
    main?.muted &&
    tracks.length > 1 &&
    edit.tracks.length === tracks.length &&
    edit.tracks.every((t) => t.track_index === 0 || (!t.muted && plain(t)))
  )
    return 'audio';
  return null;
}
