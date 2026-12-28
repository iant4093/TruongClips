import { restoreCameraEdit } from './framing';
import type {
  ClipTrackMeta,
  ClipEditPayload,
  TrackEditSettings,
  CropPreset,
  ClipEditRecord,
} from '../types/ipc';
import {
  loadCaptionFont,
  loadCaptionStyle,
  isValidCaptionFont,
  isValidCaptionStyle,
} from './playerPrefs';

export function parseClipTracks(tracksJson: string | undefined): ClipTrackMeta[] {
  if (!tracksJson) return [];
  try {
    const parsed = JSON.parse(tracksJson) as ClipTrackMeta[];
    if (
      Array.isArray(parsed) &&
      parsed.every(
        (t) =>
          t &&
          Number.isInteger(t.index) &&
          t.index >= 0 &&
          t.index < parsed.length &&
          typeof t.role === 'string' &&
          typeof t.label === 'string',
      ) &&
      new Set(parsed.map((t) => t.index)).size === parsed.length
    )
      return parsed;
  } catch {
    // Editor can open the video even when its track list is unavailable.
  }
  return [];
}

export function defaultEdit(durationMs: number, tracks: ClipTrackMeta[]): ClipEditPayload {
  // Keep the composite muted when individual tracks are available, even
  // for imported files that list their combined audio after the stems.
  const hasMix = tracks.length > 1 && tracks.some((t) => t.role === 'mix');
  const micTrack =
    tracks.find((t) => t.role === 'mic') ??
    tracks.find((t) => t.role === 'voice') ??
    tracks[1] ??
    tracks[0];
  const gameTrack =
    tracks.find((t) => t.role === 'game' && t.index !== micTrack?.index) ??
    tracks.find((t) => t.index !== micTrack?.index) ??
    tracks[0];
  return {
    trim_start_ms: 0,
    trim_end_ms: durationMs > 0 ? durationMs : null,
    middle_cuts: [],
    tracks: tracks.map((t) => ({
      track_index: t.index,
      volume: 1.0,
      muted: hasMix && t.role === 'mix',
      sync_offset_ms: 0,
      fade_in_ms: 0,
      fade_out_ms: 0,
      spot_mutes: [],
    })),
    crop: { preset: 'none', x: 0, y: 0, width: 1, height: 1, zoom: 1 },
    auto_normalize_lufs: null,
    ducking: {
      enabled: false,
      trigger_track_index: micTrack?.index ?? 0,
      target_track_index: gameTrack?.index ?? 0,
      attenuation_db: -8,
    },
    hdr_to_sdr: false,
    burn_captions: false,
    caption_font: loadCaptionFont(),
    caption_style: loadCaptionStyle(),
  };
}

const validRange = (v: unknown): v is { start_ms: number; end_ms: number } => {
  if (!v || typeof v !== 'object') return false;
  const { start_ms: a, end_ms: b } = v as { start_ms: number; end_ms: number };
  return Number.isSafeInteger(a) && Number.isSafeInteger(b) && a >= 0 && b > a;
};

export const MAX_RANGES = 64;

export function editRangeIssue(edit: ClipEditPayload) {
  if (edit.middle_cuts.length > MAX_RANGES)
    return 'Remove or combine cuts. A clip can have up to 64 cuts.';
  if (edit.tracks.some((t) => t.spot_mutes.length > MAX_RANGES))
    return 'Remove or combine mutes. Each track can have up to 64 muted sections.';
  if (
    !edit.middle_cuts.every(validRange) ||
    edit.tracks.some((t) => !t.spot_mutes.every(validRange))
  )
    return 'Check the start and end of each cut and muted section.';
  return null;
}

export function restoreEdit(
  savedEdit: ClipEditRecord,
  parsedTracks: ClipTrackMeta[],
  base: ClipEditPayload,
  strictAudio = false,
) {
  const rawTrackCfg: unknown = JSON.parse(savedEdit.track_settings_json);
  const parsedTrackCfg =
    rawTrackCfg && typeof rawTrackCfg === 'object'
      ? (rawTrackCfg as {
          tracks?: unknown;
          facecam?: unknown;
          auto_normalize_lufs?: unknown;
          ducking?: unknown;
          hdr_to_sdr?: unknown;
          burn_captions?: unknown;
          caption_font?: unknown;
          caption_style?: unknown;
        })
      : {};
  const validIdxSet = new Set(parsedTracks.map((t) => t.index));
  const rawTracks = Array.isArray(parsedTrackCfg.tracks) ? parsedTrackCfg.tracks : base.tracks;
  const sanitizedTracks: TrackEditSettings[] = rawTracks
    .filter(
      (t): t is Record<string, unknown> =>
        Boolean(t) &&
        typeof t === 'object' &&
        typeof (t as { track_index?: unknown }).track_index === 'number' &&
        validIdxSet.has((t as { track_index: number }).track_index),
    )
    .map((t) => ({
      track_index: Number(t.track_index),
      volume: Number.isFinite(Number(t.volume)) ? Number(t.volume) : 1.0,
      muted: Boolean(t.muted),
      sync_offset_ms: Number.isFinite(Number(t.sync_offset_ms))
        ? Math.trunc(Number(t.sync_offset_ms))
        : 0,
      fade_in_ms: Number.isFinite(Number(t.fade_in_ms))
        ? Math.max(0, Math.trunc(Number(t.fade_in_ms)))
        : 0,
      fade_out_ms: Number.isFinite(Number(t.fade_out_ms))
        ? Math.max(0, Math.trunc(Number(t.fade_out_ms)))
        : 0,
      spot_mutes: Array.isArray(t.spot_mutes) ? t.spot_mutes.filter(validRange) : [],
    }));

  if (
    strictAudio &&
    ((parsedTrackCfg.tracks != null && !Array.isArray(parsedTrackCfg.tracks)) ||
      rawTracks.some(
        (t) =>
          t?.spot_mutes != null &&
          (!Array.isArray(t.spot_mutes) || !t.spot_mutes.every(validRange)),
      ) ||
      sanitizedTracks.length !== rawTracks.length ||
      new Set(sanitizedTracks.map((t) => t.track_index)).size !== sanitizedTracks.length)
  ) {
    throw new Error(
      'Saved audio settings do not match this clip. Review the tracks in the editor.',
    );
  }

  const rawCuts: unknown = JSON.parse(savedEdit.middle_cuts_json);
  const safeCuts = Array.isArray(rawCuts) ? rawCuts.filter(validRange) : [];
  if (
    strictAudio &&
    (!Array.isArray(rawCuts) ||
      safeCuts.length !== rawCuts.length ||
      !Number.isSafeInteger(savedEdit.trim_start_ms) ||
      savedEdit.trim_start_ms < 0 ||
      (savedEdit.trim_end_ms !== null &&
        (!Number.isSafeInteger(savedEdit.trim_end_ms) ||
          savedEdit.trim_end_ms <= savedEdit.trim_start_ms)))
  ) {
    throw new Error('Saved cuts or trim times could not be verified.');
  }

  const rawCrop: unknown = JSON.parse(savedEdit.crop_json);
  const cropObj =
    rawCrop && typeof rawCrop === 'object' ? (rawCrop as Record<string, unknown>) : null;
  const safeCrop: ClipEditPayload['crop'] =
    cropObj && typeof cropObj.preset === 'string'
      ? {
          preset: cropObj.preset as CropPreset,
          x: Number.isFinite(Number(cropObj.x)) ? Number(cropObj.x) : base.crop.x,
          y: Number.isFinite(Number(cropObj.y)) ? Number(cropObj.y) : base.crop.y,
          width: Number.isFinite(Number(cropObj.width)) ? Number(cropObj.width) : base.crop.width,
          height: Number.isFinite(Number(cropObj.height))
            ? Number(cropObj.height)
            : base.crop.height,
          zoom: Number.isFinite(Number(cropObj.zoom)) ? Number(cropObj.zoom) : base.crop.zoom,
        }
      : base.crop;

  const duckObj =
    parsedTrackCfg.ducking && typeof parsedTrackCfg.ducking === 'object'
      ? (parsedTrackCfg.ducking as Record<string, unknown>)
      : null;
  const safeDucking: ClipEditPayload['ducking'] = duckObj
    ? {
        enabled: Boolean(duckObj.enabled),
        trigger_track_index: Number.isFinite(Number(duckObj.trigger_track_index))
          ? Math.trunc(Number(duckObj.trigger_track_index))
          : base.ducking.trigger_track_index,
        target_track_index: Number.isFinite(Number(duckObj.target_track_index))
          ? Math.trunc(Number(duckObj.target_track_index))
          : base.ducking.target_track_index,
        attenuation_db: Number.isFinite(Number(duckObj.attenuation_db))
          ? Number(duckObj.attenuation_db)
          : base.ducking.attenuation_db,
      }
    : base.ducking;

  const safeTrimStart = Number.isFinite(savedEdit.trim_start_ms)
    ? Math.max(0, savedEdit.trim_start_ms)
    : 0;
  const safeTrimEnd =
    savedEdit.trim_end_ms !== null && Number.isFinite(savedEdit.trim_end_ms)
      ? savedEdit.trim_end_ms
      : null;

  const loadedEdit: ClipEditPayload = {
    trim_start_ms: safeTrimStart,
    trim_end_ms: safeTrimEnd,
    middle_cuts: safeCuts,
    tracks: sanitizedTracks.length > 0 || parsedTracks.length === 0 ? sanitizedTracks : base.tracks,
    crop: safeCrop,
    facecam: restoreCameraEdit(parsedTrackCfg.facecam, base.facecam),
    auto_normalize_lufs:
      typeof parsedTrackCfg.auto_normalize_lufs === 'number' &&
      Number.isFinite(parsedTrackCfg.auto_normalize_lufs)
        ? parsedTrackCfg.auto_normalize_lufs
        : null,
    ducking: safeDucking,
    hdr_to_sdr: Boolean(parsedTrackCfg.hdr_to_sdr),
    burn_captions: Boolean(parsedTrackCfg.burn_captions),
    caption_font: isValidCaptionFont(parsedTrackCfg.caption_font)
      ? parsedTrackCfg.caption_font
      : base.caption_font,
    caption_style: isValidCaptionStyle(parsedTrackCfg.caption_style)
      ? parsedTrackCfg.caption_style
      : base.caption_style,
  };
  return loadedEdit;
}

// Never replace an unreadable track list or a stale muted selection with
// the exporter's default mix when sharing without opening the editor.
export function shareEdit(
  clip: { duration_ms: number; tracks_json: string },
  tracks: ClipTrackMeta[],
  saved: ClipEditRecord | null,
) {
  if (!tracks.length && !/^\s*\[\s*\]\s*$/.test(clip.tracks_json)) {
    throw new Error('The audio tracks could not be verified. Check the file in the editor.');
  }
  const base = defaultEdit(clip.duration_ms, tracks);
  return saved ? restoreEdit(saved, tracks, base, true) : base;
}

// Map a selection on the edited (post-cut) timeline to source time. Keep spot
// mutes, captions and cuts in absolute source coordinates for the shared exporter.
export function shareTimeline(edit: ClipEditPayload, duration: number) {
  const issue = editRangeIssue(edit);
  if (issue) throw new Error(issue);
  const start = Math.max(0, edit.trim_start_ms),
    end = Math.min(edit.trim_end_ms ?? duration, duration);
  const spans: Array<{ from: number; to: number }> = [];
  let cursor = start;
  for (const cut of edit.middle_cuts.slice().sort((a, b) => a.start_ms - b.start_ms)) {
    const a = Math.max(start, cut.start_ms),
      b = Math.min(end, cut.end_ms);
    if (b <= a) continue;
    if (a > cursor) spans.push({ from: cursor, to: a });
    cursor = Math.max(cursor, b);
  }
  if (cursor < end) spans.push({ from: cursor, to: end });
  const length = spans.reduce((sum, s) => sum + s.to - s.from, 0);
  function sourceAt(ms: number, isEnd = false) {
    let rest = Math.max(0, ms);
    for (const { from, to } of spans) {
      const size = to - from;
      if (rest < size || (isEnd && rest === size)) return from + rest;
      rest -= size;
    }
    return spans.at(-1)?.to ?? end;
  }
  return {
    length,
    sourceAt,
    // Choose the first visible camera frame on the edited timeline. This is
    // a preview position only and never moves a trim or reintroduces a cut.
    firstLayerFrame: (from: number, to: number, startMs: number, endMs: number) => {
      const low = Math.max(sourceAt(from), startMs);
      const high = Math.min(sourceAt(to, true), endMs);
      for (const span of spans) {
        const a = Math.max(low, span.from),
          b = Math.min(high, span.to);
        if (b > a) return Math.min(a + 40, (a + b) / 2);
      }
      return null;
    },
    range: (from: number, to: number): ClipEditPayload => {
      if (from < 0 || to > length || to - from < 200 || !Number.isFinite(to - from))
        throw new Error('Choose at least 0.2 seconds of the edit.');
      const trim_start_ms = sourceAt(from),
        trim_end_ms = sourceAt(to, true);
      return {
        ...edit,
        trim_start_ms,
        trim_end_ms,
        middle_cuts: edit.middle_cuts.filter(
          (c) => c.start_ms < trim_end_ms && c.end_ms > trim_start_ms,
        ),
      };
    },
  };
}
