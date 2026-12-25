import React, { useEffect, useMemo, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import {
  ArrowLeft,
  Bookmark,
  Camera,
  Check,
  ChevronDown,
  ChevronRight,
  Copy,
  Crop,
  Download,
  Film,
  FolderOpen,
  FolderPlus,
  Gamepad2,
  Headphones,
  Image as ImageIcon,
  Mic,
  Monitor,
  Pencil,
  RotateCcw,
  Scissors,
  Sparkles,
  Subtitles,
  Trash2,
  Upload,
  Volume2,
  VolumeX,
  X,
} from 'lucide-react';
import * as api from '../lib/tauri';
import { useClipExport } from '../lib/useClipExport';
import { getCachedThumbnail, setCachedThumbnail, thumbCacheKey } from '../lib/thumbCache';
import { useMultiTrackAudioPreview } from '../lib/audioPreview';
import {
  CAPTION_FONTS,
  CAPTION_STYLES,
  ensureCustomCaptionFontLoaded,
  forgetCustomCaptionFont,
  getCaptionFontOption,
  isValidCaptionFont,
  isValidCaptionStyle,
  loadCaptionFont,
  loadCaptionStyle,
  loadPreviewMuted,
  loadPreviewVolume,
  saveCaptionFont,
  saveCaptionStyle,
  savePreviewMuted,
  savePreviewVolume,
} from '../lib/playerPrefs';
import { VideoPlayer } from './VideoPlayer';
import { TimelineEditor } from './TimelineEditor';
import { Dropdown } from './Dropdown';
import { useShallow } from 'zustand/react/shallow';
import { useStudioStore } from '../store/useStudioStore';
import type {
  AudioPreviewStem,
  BookmarkRecord,
  CaptionEngine,
  CaptionFontId,
  CaptionSegment,
  ClipEditPayload,
  ClipTrackMeta,
  CropPreset,
  CustomCaptionFont,
  ExportPreset,
  TimeRangeMs,
  TrackEditSettings,
  WhisperModelSpec,
} from '../types/ipc';

function engineForModelId(id: string): CaptionEngine {
  return id.startsWith('parakeet-') ? 'parakeet' : 'whisper';
}

const FALLBACK_CAPTION_MODELS: Array<
  Pick<WhisperModelSpec, 'id' | 'engine' | 'label' | 'size_mb' | 'multilingual' | 'installed'>
> = [
  {
    id: 'tiny.en',
    engine: 'whisper',
    label: 'Fastest',
    size_mb: 75,
    multilingual: false,
    installed: false,
  },
  {
    id: 'base',
    engine: 'whisper',
    label: 'Fast',
    size_mb: 142,
    multilingual: true,
    installed: false,
  },
  {
    id: 'small.en',
    engine: 'whisper',
    label: 'Balanced',
    size_mb: 466,
    multilingual: false,
    installed: false,
  },
  {
    id: 'large-v3-turbo-q5_0',
    engine: 'whisper',
    label: 'Most accurate',
    size_mb: 547,
    multilingual: true,
    installed: false,
  },
  {
    id: 'parakeet-tdt-110m-en',
    engine: 'parakeet',
    label: 'Fast',
    size_mb: 103,
    multilingual: false,
    installed: false,
  },
  {
    id: 'parakeet-tdt-0.6b-v2',
    engine: 'parakeet',
    label: 'Balanced',
    size_mb: 460,
    multilingual: false,
    installed: false,
  },
  {
    id: 'parakeet-tdt-0.6b-v3',
    engine: 'parakeet',
    label: 'Most accurate',
    size_mb: 465,
    multilingual: true,
    installed: false,
  },
];

function friendlyWhisperTitle(m: Pick<WhisperModelSpec, 'id' | 'label' | 'installed'>): string {
  const friendly: Record<string, string> = {
    'tiny.en': 'Fastest',
    base: 'Fast',
    'small.en': 'Balanced',
    'large-v3-turbo-q5_0': 'Most accurate',
    'parakeet-tdt-110m-en': 'Fast',
    'parakeet-tdt-0.6b-v2': 'Balanced',
    'parakeet-tdt-0.6b-v3': 'Most accurate',
  };
  const name = friendly[m.id] ?? m.label;
  return m.installed ? `${name} ✓` : name;
}

function whisperModelDetails(
  id: string,
  spec?: Pick<WhisperModelSpec, 'size_mb' | 'installed' | 'multilingual'>,
): { title: string; meta: string; description: string } {
  const map: Record<string, { title: string; lang: string; description: string }> = {
    'tiny.en': {
      title: 'Whisper · Fastest',
      lang: 'English only',
      description: 'Quickest Whisper option for clear English speech. Uses very little disk space.',
    },
    base: {
      title: 'Whisper · Fast',
      lang: 'Any language',
      description:
        'Fast GPU-accelerated Whisper model that also understands non-English languages.',
    },
    'small.en': {
      title: 'Whisper · Balanced',
      lang: 'English only',
      description:
        'Solid everyday balance of speed and accuracy for English clips (GPU-accelerated).',
    },
    'large-v3-turbo-q5_0': {
      title: 'Whisper · Most accurate',
      lang: 'Any language',
      description:
        'Highest-accuracy Whisper model for noisy games, fast speech, or other languages (GPU-accelerated).',
    },
    'parakeet-tdt-110m-en': {
      title: 'NVIDIA Parakeet · Fast',
      lang: 'English only',
      description:
        'Ultra-fast lightweight NVIDIA Parakeet 110M model with tight native word-level timing.',
    },
    'parakeet-tdt-0.6b-v2': {
      title: 'NVIDIA Parakeet · Balanced',
      lang: 'English only',
      description:
        'NVIDIA Parakeet TDT 0.6B v2 — top open-source English accuracy with punctuation and crisp timestamps.',
    },
    'parakeet-tdt-0.6b-v3': {
      title: 'NVIDIA Parakeet · Most accurate',
      lang: '25 languages',
      description:
        'NVIDIA Parakeet TDT 0.6B v3 — top accuracy across 25 languages with fast native timing.',
    },
  };
  const info = map[id] ?? {
    title: id,
    lang: spec?.multilingual ? 'Any language' : 'English',
    description: 'Runs completely offline on this computer.',
  };
  const parts = [info.lang];
  if (spec?.size_mb) parts.push(`${spec.size_mb} MB`);
  if (spec) parts.push(spec.installed ? 'Downloaded' : 'Download required');
  return {
    title: info.title,
    meta: parts.join(' · '),
    description: info.description,
  };
}

function fileBasename(filePath: string): string {
  const parts = filePath.split(/[\\/]/);
  return parts[parts.length - 1] || filePath;
}

function parseClipTracks(tracksJson: string | undefined): ClipTrackMeta[] {
  if (!tracksJson) return [];
  try {
    const parsed = JSON.parse(tracksJson) as ClipTrackMeta[];
    if (Array.isArray(parsed)) return parsed;
  } catch {
    // malformed metadata falls back to video-only so exports never reference missing audio streams
  }
  return [];
}

function defaultEdit(durationMs: number, tracks: ClipTrackMeta[]): ClipEditPayload {
  // New recordings put a game + mic mix first (what players play) and keep game and mic as
  // separate tracks; exports mix the separate tracks, so the mix starts muted.
  const hasMix = tracks.length > 1 && tracks[0]?.role === 'mix';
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

function formatMs(ms: number): string {
  const s = Math.max(0, ms / 1000);
  const mins = Math.floor(s / 60);
  const rem = (s % 60).toFixed(1).padStart(4, '0');
  return `${mins}:${rem}`;
}

function sanitizeFilenamePart(name: string): string {
  const cleaned = name
    // Characters Windows and macOS don't allow in file names, and control characters.
    // eslint-disable-next-line no-control-regex
    .replace(/[<>:"/\\|?*\u0000-\u001f]+/g, '_')
    .replace(/\s+/g, ' ')
    .trim();
  return cleaned.length > 0 ? cleaned.slice(0, 64) : 'Clip';
}

type InspectorSectionKey = 'audio' | 'crop' | 'captions' | 'bookmarks' | 'export';

const INSPECTOR_COLLAPSED_STORAGE_KEY = 'truongclips.editor.collapsed.v1';
const DEFAULT_COLLAPSED_SECTIONS: Record<InspectorSectionKey, boolean> = {
  audio: false,
  crop: false,
  captions: false,
  bookmarks: false,
  export: false,
};

function loadCollapsedSections(): Record<InspectorSectionKey, boolean> {
  try {
    const raw = window.localStorage.getItem(INSPECTOR_COLLAPSED_STORAGE_KEY);
    if (!raw) return { ...DEFAULT_COLLAPSED_SECTIONS };
    const parsed = JSON.parse(raw) as Partial<Record<InspectorSectionKey, boolean>>;
    return {
      audio: Boolean(parsed.audio),
      crop: Boolean(parsed.crop),
      captions: Boolean(parsed.captions),
      bookmarks: Boolean(parsed.bookmarks),
      export: Boolean(parsed.export),
    };
  } catch {
    return { ...DEFAULT_COLLAPSED_SECTIONS };
  }
}

export const EditorView: React.FC = () => {
  const {
    appInfo,
    clips,
    collections,
    selectedClipId,
    whisperModels,
    config,
    setActiveView,
    refreshLibrary,
    renameClip,
    refreshWhisperModels,
    saveConfig,
    pushToast,
  } = useStudioStore(
    useShallow((s) => ({
      appInfo: s.appInfo,
      clips: s.clips,
      collections: s.collections,
      selectedClipId: s.selectedClipId,
      whisperModels: s.whisperModels,
      config: s.config,
      setActiveView: s.setActiveView,
      refreshLibrary: s.refreshLibrary,
      renameClip: s.renameClip,
      refreshWhisperModels: s.refreshWhisperModels,
      saveConfig: s.saveConfig,
      pushToast: s.pushToast,
    })),
  );

  const clip = useMemo(
    () => clips.find((c) => c.id === selectedClipId) ?? clips[0] ?? null,
    [clips, selectedClipId],
  );
  const clipId = clip?.id ?? null;
  const clipFilePath = clip?.file_path ?? null;
  const clipDurationMs = clip?.duration_ms ?? 0;
  const clipTracksJson = clip?.tracks_json;
  const clipCoverMs = clip?.cover_frame_ms ?? 0;
  const clipSizeBytes = clip?.file_size_bytes ?? 0;
  const thumbKey = clipId ? thumbCacheKey(clipId, clipSizeBytes, clipCoverMs) : null;
  const [clipThumb, setClipThumb] = useState<string | null>(() =>
    thumbKey ? getCachedThumbnail(thumbKey) : null,
  );

  const tracks = useMemo<ClipTrackMeta[]>(() => parseClipTracks(clipTracksJson), [clipTracksJson]);

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const fullscreenControlRef = useRef<(() => void) | null>(null);
  const [isPlaying, setIsPlaying] = useState(false);
  const [playerMuted, setPlayerMuted] = useState(() => loadPreviewMuted());
  const [playerVolume, setPlayerVolume] = useState(() => loadPreviewVolume());
  const [showCaptions, setShowCaptions] = useState(true);
  const activeClipIdRef = useRef<string | null>(clipId);
  activeClipIdRef.current = clipId;
  const [currentMs, setCurrentMs] = useState(0);
  const [mediaDurationMs, setMediaDurationMs] = useState(0);
  const [mediaVersion, setMediaVersion] = useState(0);
  const [videoSuspended, setVideoSuspended] = useState(false);
  const [playbackError, setPlaybackError] = useState<string | null>(null);
  const autoRetryCountRef = useRef(0);
  const pendingResumeSecRef = useRef<number | null>(null);
  const [abLoop, setAbLoop] = useState(false);
  const [confirmReplace, setConfirmReplace] = useState(false);
  const [edit, setEdit] = useState<ClipEditPayload>(() => defaultEdit(clipDurationMs, tracks));
  const [bookmarks, setBookmarks] = useState<BookmarkRecord[]>([]);
  const [bookmarkNote, setBookmarkNote] = useState('');
  const [captions, setCaptions] = useState<CaptionSegment[]>([]);
  const [customFonts, setCustomFonts] = useState<CustomCaptionFont[]>([]);
  const [selectedWhisperModel, setSelectedWhisperModel] = useState(
    config?.ai.whisper_model ?? 'small.en',
  );
  const [whisperTrackIdx, setWhisperTrackIdx] = useState<number>(0);
  const [whisperDlText, setWhisperDlText] = useState<string | null>(null);
  const [whisperDlPct, setWhisperDlPct] = useState<number | null>(null);
  const [transcribeProgress, setTranscribeProgress] = useState<{
    stage: string;
    pct: number;
    detail: string;
    startedAt: number;
    elapsedSec: number;
  } | null>(null);
  const [waveform, setWaveform] = useState<number[]>([]);
  const [audioStems, setAudioStems] = useState<AudioPreviewStem[]>([]);
  const [exportPreset, setExportPreset] = useState<ExportPreset>('original_quality');
  const [editingClipTitle, setEditingClipTitle] = useState(false);
  const [clipTitleDraft, setClipTitleDraft] = useState('');
  const [clipCollectionIds, setClipCollectionIds] = useState<string[]>([]);
  const [collectionsPopoverOpen, setCollectionsPopoverOpen] = useState(false);
  const [newCollectionDraft, setNewCollectionDraft] = useState('');
  const collectionsPopoverRef = useRef<HTMLDivElement | null>(null);

  useEffect(() => {
    setCollectionsPopoverOpen(false);
    if (!clipId || !api.isTauriRuntime()) {
      setClipCollectionIds([]);
      return;
    }
    let cancelled = false;
    api
      .listClipCollectionIds(clipId)
      .then((ids) => {
        if (!cancelled) setClipCollectionIds(ids);
      })
      .catch(() => {
        if (!cancelled) setClipCollectionIds([]);
      });
    return () => {
      cancelled = true;
    };
  }, [clipId, collections]);

  useEffect(() => {
    if (!collectionsPopoverOpen) return;
    const onPointerDown = (e: PointerEvent) => {
      if (
        collectionsPopoverRef.current &&
        !collectionsPopoverRef.current.contains(e.target as Node)
      ) {
        setCollectionsPopoverOpen(false);
      }
    };
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setCollectionsPopoverOpen(false);
    };
    window.addEventListener('pointerdown', onPointerDown);
    window.addEventListener('keydown', onKey);
    return () => {
      window.removeEventListener('pointerdown', onPointerDown);
      window.removeEventListener('keydown', onKey);
    };
  }, [collectionsPopoverOpen]);

  const handleToggleClipCollection = async (collectionId: string) => {
    if (!clipId) return;
    const exists = clipCollectionIds.includes(collectionId);
    try {
      if (exists) {
        await api.removeClipFromCollection(collectionId, clipId);
        setClipCollectionIds((prev) => prev.filter((id) => id !== collectionId));
      } else {
        await api.addClipToCollection(collectionId, clipId);
        setClipCollectionIds((prev) => [...prev, collectionId]);
      }
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleCreateAndAssignCollection = async () => {
    const name = newCollectionDraft.trim();
    if (!clipId || !name) return;
    try {
      const created = await api.createCollection(name);
      await api.addClipToCollection(created.id, clipId);
      setClipCollectionIds((prev) => [...prev, created.id]);
      setNewCollectionDraft('');
      pushToast('success', `Added clip to ${created.name}.`);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };
  const [collapsedSections, setCollapsedSections] = useState<Record<InspectorSectionKey, boolean>>(
    () => loadCollapsedSections(),
  );
  const toggleSection = (section: InspectorSectionKey) => {
    setCollapsedSections((prev) => {
      const next = { ...prev, [section]: !prev[section] };
      try {
        window.localStorage.setItem(INSPECTOR_COLLAPSED_STORAGE_KEY, JSON.stringify(next));
      } catch {
        // Ignore storage quota / private mode errors
      }
      return next;
    });
  };
  const clipExport = useClipExport();
  const [retryCopy, setRetryCopy] = useState<{ id: string; file: string } | null>(null);
  const copyDiscordFile = async (id: string, file: string) => {
    try {
      await api.copyFileToClipboard(file);
      setRetryCopy(null);
      pushToast('success', 'Copied. Paste it into Discord.');
    } catch {
      setRetryCopy({ id, file });
      pushToast(
        'info',
        'Clipboard unavailable. Retry copying without exporting again. File saved to ' + file,
      );
    }
  };
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [saveStatus, setSaveStatus] = useState<'saved' | 'saving' | 'error'>('saved');
  const [syncDrafts, setSyncDrafts] = useState<Record<number, string>>({});
  // Tracks which clipId has finished loading from SQLite and committed to React state,
  // so auto-save / unmount flush can never overwrite DB rows with pre-hydration empty defaults.
  const [hydratedClipId, setHydratedClipId] = useState<string | null>(null);
  const hydratedClipIdRef = useRef<string | null>(null);
  hydratedClipIdRef.current = hydratedClipId;
  // JSON of the edit/captions as last loaded or saved, used to detect unsaved changes
  const savedEditJsonRef = useRef('');
  const savedCaptionsJsonRef = useRef('[]');
  const latestEditRef = useRef<{
    clipId: string;
    edit: ClipEditPayload;
    normalized: ClipEditPayload;
    captions: CaptionSegment[];
  } | null>(null);

  // Reset auto-retry budget when switching to a different clip
  useEffect(() => {
    autoRetryCountRef.current = 0;
    pendingResumeSecRef.current = null;
    setEditingClipTitle(false);
  }, [clipId]);

  // A new clip (or a rewritten/retried file) gets a fresh chance to play
  useEffect(() => {
    setPlaybackError(null);
  }, [clipId, mediaVersion]);

  // Sync default whisper model when config hydrates after mount
  useEffect(() => {
    if (config?.ai.whisper_model) {
      setSelectedWhisperModel(config.ai.whisper_model);
    }
  }, [config?.ai.whisper_model]);

  // Load user-imported `.ttf`/`.otf` caption fonts and register them with FontFaceSet for live preview.
  useEffect(() => {
    if (!api.isTauriRuntime()) return;
    let cancelled = false;
    void api
      .listCustomCaptionFonts()
      .then((fonts) => {
        if (cancelled) return;
        setCustomFonts(fonts);
        for (const font of fonts) {
          void ensureCustomCaptionFontLoaded(font, api.toAssetUrl(font.file_path));
        }
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, []);

  const handleImportCaptionFont = async () => {
    if (!api.isTauriRuntime() || busyAction !== null) return;
    try {
      const picked = await api.pickOpenFile('Import caption font (.ttf or .otf)', [
        { name: 'Font Files', extensions: ['ttf', 'otf'] },
      ]);
      if (!picked) return;
      const imported = await api.importCaptionFont(picked);
      await ensureCustomCaptionFontLoaded(imported, api.toAssetUrl(imported.file_path));
      setCustomFonts((prev) =>
        [...prev.filter((f) => f.id !== imported.id), imported].sort((a, b) =>
          a.family.localeCompare(b.family),
        ),
      );
      saveCaptionFont(imported.id);
      setEdit((prev) => ({ ...prev, caption_font: imported.id }));
      pushToast('success', `Imported font "${imported.family}".`);
    } catch (err) {
      pushToast('error', `Couldn't import font: ${String(err)}`);
    }
  };

  const handleDeleteCustomFont = async (fontId: CaptionFontId) => {
    if (!api.isTauriRuntime() || !fontId.startsWith('custom:')) return;
    try {
      await api.deleteCustomCaptionFont(fontId);
      forgetCustomCaptionFont(fontId);
      setCustomFonts((prev) => prev.filter((f) => f.id !== fontId));
      saveCaptionFont('sans');
      setEdit((prev) => ({ ...prev, caption_font: 'sans' }));
      pushToast('info', 'Removed imported font.');
    } catch (err) {
      pushToast('error', `Couldn't remove font: ${String(err)}`);
    }
  };

  // StrictMode-safe Whisper download progress listener
  useEffect(() => {
    if (!api.isTauriRuntime()) return;
    let active = true;
    let unlisten: (() => void) | undefined;
    void listen<{ model_id: string; downloaded: number; total: number | null }>(
      'whisper-download-progress',
      (ev) => {
        if (!active || ev.payload.model_id !== selectedWhisperModel) return;
        if (ev.payload.total && ev.payload.total > 0) {
          const pct = Math.min(100, Math.round((ev.payload.downloaded / ev.payload.total) * 100));
          setWhisperDlText(`${pct}%`);
          setWhisperDlPct(pct);
        } else {
          setWhisperDlText(`${(ev.payload.downloaded / (1024 * 1024)).toFixed(1)} MB`);
          setWhisperDlPct(null);
        }
      },
    )
      .then((fn) => {
        if (!active) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [selectedWhisperModel]);

  // StrictMode-safe Whisper transcription progress listener + elapsed timer
  useEffect(() => {
    if (!api.isTauriRuntime() || !clipId) return;
    let active = true;
    let unlisten: (() => void) | undefined;
    void listen<{ clip_id: string; stage: string; progress_pct: number; detail: string }>(
      'whisper-transcribe-progress',
      (ev) => {
        if (!active || ev.payload.clip_id !== clipId) return;
        setTranscribeProgress((prev) => {
          const startedAt = prev?.startedAt ?? Date.now();
          return {
            stage: ev.payload.stage,
            pct: Math.max(prev?.pct ?? 0, Math.min(100, ev.payload.progress_pct)),
            detail: ev.payload.detail,
            startedAt,
            elapsedSec: Math.max(0, Math.floor((Date.now() - startedAt) / 1000)),
          };
        });
      },
    )
      .then((fn) => {
        if (!active) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, [clipId]);

  useEffect(() => {
    if (busyAction !== 'whisper') return;
    const id = window.setInterval(() => {
      setTranscribeProgress((prev) =>
        prev
          ? { ...prev, elapsedSec: Math.max(0, Math.floor((Date.now() - prev.startedAt) / 1000)) }
          : prev,
      );
    }, 1000);
    return () => window.clearInterval(id);
  }, [busyAction]);

  // Resolve cached poster thumbnail synchronously if already loaded in LibraryView, or fetch once
  // so opening a clip paints an instant frame instead of flashing while <video> decodes.
  useEffect(() => {
    if (!clipId || !thumbKey) {
      setClipThumb(null);
      return;
    }
    const cached = getCachedThumbnail(thumbKey);
    setClipThumb(cached);
    if (cached || !api.isTauriRuntime()) return;
    let cancelled = false;
    void api
      .clipThumbnail(clipId)
      .then((path) => {
        if (path) setCachedThumbnail(thumbKey, path);
        if (!cancelled) setClipThumb(path);
      })
      .catch(() => {});
    return () => {
      cancelled = true;
    };
  }, [clipId, thumbKey]);

  // Prepare lightweight per-track audio stems for multi-track clips so the preview plays the live mix.
  useEffect(() => {
    if (!clipId || tracks.length <= 1 || !api.isTauriRuntime()) {
      setAudioStems([]);
      return;
    }
    let cancelled = false;
    setAudioStems([]);
    void api
      .prepareAudioPreviewTracks(clipId)
      .then((stems) => {
        if (!cancelled) setAudioStems(stems);
      })
      .catch(() => {
        if (!cancelled) setAudioStems([]);
      });
    return () => {
      cancelled = true;
    };
  }, [clipId, clipSizeBytes, clipDurationMs, mediaVersion, tracks.length]);

  const videoMountKey = `${clipId ?? 'none'}-${clipSizeBytes}-${clipDurationMs}-${mediaVersion}`;
  const { active: multiTrackPreviewActive } = useMultiTrackAudioPreview({
    videoRef,
    stems: audioStems,
    tracks: edit.tracks,
    ducking: edit.ducking,
    masterVolume: playerVolume,
    masterMuted: playerMuted,
    mountKey: videoMountKey,
    suspended: videoSuspended,
  });

  // For single-track clips (or while multi-track stems load), sync track mute/volume/spot-mutes
  // combined with master preview volume directly to the <video> element.
  useEffect(() => {
    const v = videoRef.current;
    if (!v || multiTrackPreviewActive) return;
    if (edit.tracks.length === 0) {
      v.muted = playerMuted;
      v.volume = Math.min(1, Math.max(0, playerVolume));
      return;
    }
    const active = edit.tracks.filter((t) => !t.muted);
    if (active.length === 0 || playerMuted) {
      v.muted = true;
    } else {
      const inSpotMute = active.every((t) =>
        t.spot_mutes.some((m) => currentMs >= m.start_ms && currentMs <= m.end_ms),
      );
      if (inSpotMute) {
        v.muted = true;
      } else {
        v.muted = false;
        const avgVol = active.reduce((acc, t) => acc + t.volume, 0) / active.length;
        v.volume = Math.min(1, Math.max(0, avgVol * playerVolume));
      }
    }
  }, [
    edit.tracks,
    playerMuted,
    playerVolume,
    currentMs,
    multiTrackPreviewActive,
    videoSuspended,
    clipId,
    mediaVersion,
  ]);

  // Load SQLite metadata keyed ONLY on clipId + mediaVersion (never wiped on unrelated library refresh)
  useEffect(() => {
    if (!clipId) return;
    let cancelled = false;
    const parsedTracks = parseClipTracks(clipTracksJson);
    const base = defaultEdit(clipDurationMs, parsedTracks);
    setHydratedClipId(null);
    setSaveStatus('saved');
    setEdit(base);
    savedEditJsonRef.current = JSON.stringify(base);
    savedCaptionsJsonRef.current = '[]';
    setSyncDrafts({});
    setCurrentMs(0);
    setMediaDurationMs(0);
    setBookmarks([]);
    setCaptions([]);
    setWhisperTrackIdx(
      parsedTracks.find((t) => t.role === 'mic' || t.role === 'voice')?.index ??
        parsedTracks[0]?.index ??
        0,
    );

    if (!api.isTauriRuntime()) {
      setHydratedClipId(clipId);
      return;
    }

    void Promise.all([
      api.getClipEdit(clipId).catch(() => null),
      api.listBookmarks(clipId).catch(() => []),
      api.getTranscript(clipId).catch(() => null),
    ]).then(([savedEdit, bms, tr]) => {
      if (cancelled) return;
      if (savedEdit) {
        try {
          const rawTrackCfg: unknown = JSON.parse(savedEdit.track_settings_json);
          const parsedTrackCfg =
            rawTrackCfg && typeof rawTrackCfg === 'object'
              ? (rawTrackCfg as {
                  tracks?: unknown;
                  auto_normalize_lufs?: unknown;
                  ducking?: unknown;
                  hdr_to_sdr?: unknown;
                  burn_captions?: unknown;
                  caption_font?: unknown;
                  caption_style?: unknown;
                })
              : {};
          const validIdxSet = new Set(parsedTracks.map((t) => t.index));
          const rawTracks = Array.isArray(parsedTrackCfg.tracks)
            ? parsedTrackCfg.tracks
            : base.tracks;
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
              spot_mutes: Array.isArray(t.spot_mutes)
                ? t.spot_mutes.filter(
                    (m): m is { start_ms: number; end_ms: number } =>
                      Boolean(m) &&
                      typeof m === 'object' &&
                      Number.isFinite((m as { start_ms?: unknown }).start_ms) &&
                      Number.isFinite((m as { end_ms?: unknown }).end_ms),
                  )
                : [],
            }));

          const rawCuts: unknown = JSON.parse(savedEdit.middle_cuts_json);
          const safeCuts = Array.isArray(rawCuts)
            ? rawCuts.filter(
                (c): c is { start_ms: number; end_ms: number } =>
                  Boolean(c) &&
                  typeof c === 'object' &&
                  Number.isFinite((c as { start_ms?: unknown }).start_ms) &&
                  Number.isFinite((c as { end_ms?: unknown }).end_ms),
              )
            : [];

          const rawCrop: unknown = JSON.parse(savedEdit.crop_json);
          const cropObj =
            rawCrop && typeof rawCrop === 'object' ? (rawCrop as Record<string, unknown>) : null;
          const safeCrop: ClipEditPayload['crop'] =
            cropObj && typeof cropObj.preset === 'string'
              ? {
                  preset: cropObj.preset as CropPreset,
                  x: Number.isFinite(Number(cropObj.x)) ? Number(cropObj.x) : base.crop.x,
                  y: Number.isFinite(Number(cropObj.y)) ? Number(cropObj.y) : base.crop.y,
                  width: Number.isFinite(Number(cropObj.width))
                    ? Number(cropObj.width)
                    : base.crop.width,
                  height: Number.isFinite(Number(cropObj.height))
                    ? Number(cropObj.height)
                    : base.crop.height,
                  zoom: Number.isFinite(Number(cropObj.zoom))
                    ? Number(cropObj.zoom)
                    : base.crop.zoom,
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
            tracks:
              sanitizedTracks.length > 0 || parsedTracks.length === 0
                ? sanitizedTracks
                : base.tracks,
            crop: safeCrop,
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
          savedEditJsonRef.current = JSON.stringify(loadedEdit);
          setEdit(loadedEdit);
        } catch {
          savedEditJsonRef.current = JSON.stringify(base);
          setEdit(base);
        }
      }
      setBookmarks(Array.isArray(bms) ? bms : []);
      if (tr) {
        try {
          const parsedCaps: unknown = JSON.parse(tr.segments_json);
          const loadedCaps = Array.isArray(parsedCaps)
            ? parsedCaps.filter(
                (seg): seg is CaptionSegment =>
                  Boolean(seg) &&
                  typeof seg === 'object' &&
                  Number.isFinite((seg as { start_ms?: unknown }).start_ms) &&
                  Number.isFinite((seg as { end_ms?: unknown }).end_ms) &&
                  typeof (seg as { text?: unknown }).text === 'string',
              )
            : [];
          savedCaptionsJsonRef.current = JSON.stringify(loadedCaps);
          setCaptions(loadedCaps);
        } catch {
          setCaptions([]);
        }
      } else {
        savedCaptionsJsonRef.current = '[]';
        setCaptions([]);
      }
      setHydratedClipId(clipId);
    });

    return () => {
      cancelled = true;
    };
    // Intentionally keyed on clipId + mediaVersion so refreshing clips (e.g. Set Cover / Export)
    // never discards unsaved editor edits.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [clipId, mediaVersion]);

  // Decoupled slow FFmpeg waveform extraction with cancellation guard
  useEffect(() => {
    if (!clipId || !clipFilePath || tracks.length === 0) {
      setWaveform([]);
      return;
    }
    let cancelled = false;
    setWaveform([]);
    if (!api.isTauriRuntime()) return;

    void api
      .extractWaveform(clipFilePath, 0, 480)
      .then((peaks) => {
        if (!cancelled) setWaveform(peaks);
      })
      .catch(() => {
        if (!cancelled) setWaveform([]);
      });

    return () => {
      cancelled = true;
    };
  }, [clipId, clipFilePath, mediaVersion, tracks.length]);

  // If user switches to a video-only clip while an audio-only preset is selected, reset preset safely
  useEffect(() => {
    if (tracks.length === 0 && (exportPreset === 'audio_mp3' || exportPreset === 'audio_wav')) {
      setExportPreset('original_quality');
    }
  }, [tracks.length, exportPreset]);

  const knownDurationMs = Math.max(clipDurationMs, mediaDurationMs);
  const maxDurationMs = Math.max(
    knownDurationMs,
    edit.trim_end_ms ?? 0,
    edit.trim_start_ms + 250,
    1000,
  );
  const rawTrimEnd = edit.trim_end_ms ?? maxDurationMs;
  const trimEnd = Math.min(maxDurationMs, Math.max(rawTrimEnd, Math.min(maxDurationMs, 250)));
  const trimStart = Math.min(Math.max(0, edit.trim_start_ms), Math.max(0, trimEnd - 250));
  const trimEndUnbounded = knownDurationMs === 0 && edit.trim_end_ms === null;

  useEffect(() => {
    latestEditRef.current = clipId
      ? {
          clipId,
          edit,
          normalized: {
            ...edit,
            trim_start_ms: trimStart,
            trim_end_ms: trimEndUnbounded ? null : trimEnd,
          },
          captions,
        }
      : null;
  });

  // Continuously auto-save edits and captions after a short debounce (600 ms) once the clip has
  // finished loading from SQLite, and flush immediately on unmount, clip switch, or window close.
  const persistDirtyForClip = (targetClipId: string, showToastOnSuccess: boolean): boolean => {
    if (!api.isTauriRuntime() || hydratedClipIdRef.current !== targetClipId) return false;
    const latest = latestEditRef.current;
    if (!latest || latest.clipId !== targetClipId) return false;
    const editJson = JSON.stringify(latest.edit);
    const captionsJson = JSON.stringify(latest.captions);
    const jobs: Promise<unknown>[] = [];
    if (editJson !== savedEditJsonRef.current) {
      savedEditJsonRef.current = editJson;
      jobs.push(api.saveClipEdit(targetClipId, latest.normalized));
    }
    if (captionsJson !== savedCaptionsJsonRef.current) {
      savedCaptionsJsonRef.current = captionsJson;
      jobs.push(api.saveTranscript(targetClipId, latest.captions));
    }
    if (jobs.length === 0) return false;
    if (activeClipIdRef.current === targetClipId) {
      setSaveStatus('saving');
    }
    const { pushToast: toast } = useStudioStore.getState();
    void Promise.all(jobs).then(
      () => {
        if (activeClipIdRef.current === targetClipId) {
          setSaveStatus('saved');
        }
        if (showToastOnSuccess) {
          toast('info', 'All edits saved.');
        }
      },
      (err) => {
        // Restore dirty markers so the user can retry saving cleanly
        if (activeClipIdRef.current === targetClipId) {
          savedEditJsonRef.current = '';
          savedCaptionsJsonRef.current = '';
          setSaveStatus('error');
        }
        toast('error', `Couldn't save your edits: ${String(err)}`);
      },
    );
    return true;
  };

  useEffect(() => {
    if (!clipId || !api.isTauriRuntime() || hydratedClipId !== clipId) return;
    const editDirty = JSON.stringify(edit) !== savedEditJsonRef.current;
    const captionsDirty = JSON.stringify(captions) !== savedCaptionsJsonRef.current;
    if (!editDirty && !captionsDirty) return;
    setSaveStatus('saving');
    const timer = window.setTimeout(() => {
      persistDirtyForClip(clipId, false);
    }, 600);
    return () => window.clearTimeout(timer);
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [clipId, hydratedClipId, edit, captions]);

  useEffect(() => {
    if (!clipId || !api.isTauriRuntime()) return;
    const onBeforeUnload = (e: BeforeUnloadEvent) => {
      if (persistDirtyForClip(clipId, false)) e.preventDefault();
    };
    window.addEventListener('beforeunload', onBeforeUnload);
    return () => {
      window.removeEventListener('beforeunload', onBeforeUnload);
      persistDirtyForClip(clipId, false);
    };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [clipId]);

  // Editor keyboard transport shortcuts (Space, J/K/L, I/O, Left/Right).
  // Like a dedicated NLE, Spacebar ALWAYS toggles video play/pause even while adjusting audio mix
  // sliders, mute buttons, or toggle switches — only ignored while typing in a text/number field.
  useEffect(() => {
    if (!clipId) return;
    const isTextEntryTarget = (el: HTMLElement | null): boolean => {
      if (!el) return false;
      if (el.isContentEditable) return true;
      if (el.tagName === 'TEXTAREA' || el.tagName === 'SELECT') return true;
      if (el.tagName === 'INPUT') {
        const type = ((el as HTMLInputElement).type || 'text').toLowerCase();
        return !['range', 'checkbox', 'radio', 'button', 'submit', 'reset'].includes(type);
      }
      return false;
    };
    const onKeyDown = (e: KeyboardEvent) => {
      if (confirmReplace) {
        if (e.key === 'Escape') {
          e.preventDefault();
          setConfirmReplace(false);
        }
        return;
      }
      const target = e.target as HTMLElement | null;
      if (isTextEntryTarget(target)) {
        return;
      }
      // Allow keyboard navigation inside an actively opened dropdown menu.
      if (
        target?.getAttribute('role') === 'combobox' &&
        target.getAttribute('aria-expanded') === 'true'
      ) {
        return;
      }
      if (e.metaKey || e.ctrlKey || e.altKey) return;

      const v = videoRef.current;
      if (!v) return;

      if (e.key === ' ') {
        // Prevent Space from activating a focused button, checkbox, toggle, or slider.
        e.preventDefault();
        e.stopPropagation();
        if (v.paused) void v.play().catch(() => {});
        else v.pause();
        return;
      }

      // Let arrow keys continue nudging a focused range slider or timeline handle.
      const isSliderTarget =
        (target?.tagName === 'INPUT' &&
          ((target as HTMLInputElement).type || '').toLowerCase() === 'range') ||
        target?.getAttribute('role') === 'slider';
      if (isSliderTarget && (e.key === 'ArrowLeft' || e.key === 'ArrowRight')) {
        return;
      }

      if (e.key.toLowerCase() === 'k') {
        e.preventDefault();
        if (v.paused) void v.play().catch(() => {});
        else v.pause();
      } else if (e.key.toLowerCase() === 'j' || e.key === 'ArrowLeft') {
        e.preventDefault();
        const delta = e.key === 'ArrowLeft' ? 1 : 2.5;
        v.currentTime = Math.max(0, v.currentTime - delta);
      } else if (e.key.toLowerCase() === 'l' || e.key === 'ArrowRight') {
        e.preventDefault();
        const delta = e.key === 'ArrowRight' ? 1 : 2.5;
        const nextSec = v.currentTime + delta;
        v.currentTime = knownDurationMs > 0 ? Math.min(knownDurationMs / 1000, nextSec) : nextSec;
      } else if (e.key.toLowerCase() === 'i') {
        e.preventDefault();
        const ms = Math.round(v.currentTime * 1000);
        setEdit((prev) => {
          if (knownDurationMs === 0 && prev.trim_end_ms === null) {
            return { ...prev, trim_start_ms: Math.max(0, ms) };
          }
          const end = prev.trim_end_ms ?? maxDurationMs;
          return { ...prev, trim_start_ms: Math.min(ms, Math.max(0, end - 250)) };
        });
      } else if (e.key.toLowerCase() === 'o') {
        e.preventDefault();
        const ms = Math.round(v.currentTime * 1000);
        setEdit((prev) => {
          const minEnd =
            knownDurationMs > 0
              ? Math.min(knownDurationMs, prev.trim_start_ms + 250)
              : prev.trim_start_ms + 250;
          return { ...prev, trim_end_ms: Math.max(ms, minEnd) };
        });
      }
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [clipId, knownDurationMs, maxDurationMs, confirmReplace]);

  const keptDurationMs = useMemo(() => {
    if (trimEnd <= trimStart) return 0;
    const clamped = edit.middle_cuts
      .map((c) => ({
        start_ms: Math.max(trimStart, Math.min(trimEnd, c.start_ms)),
        end_ms: Math.max(trimStart, Math.min(trimEnd, c.end_ms)),
      }))
      .filter((c) => c.end_ms > c.start_ms)
      .sort((a, b) => a.start_ms - b.start_ms);
    let cutTotal = 0;
    let curS = -1;
    let curE = -1;
    for (const c of clamped) {
      if (curS < 0) {
        curS = c.start_ms;
        curE = c.end_ms;
      } else if (c.start_ms <= curE) {
        curE = Math.max(curE, c.end_ms);
      } else {
        cutTotal += curE - curS;
        curS = c.start_ms;
        curE = c.end_ms;
      }
    }
    if (curS >= 0) cutTotal += curE - curS;
    return Math.max(0, trimEnd - trimStart - cutTotal);
  }, [trimStart, trimEnd, edit.middle_cuts]);

  if (!clip) {
    return (
      <div className="view-content">
        <div className="empty-state">
          <Scissors size={28} />
          <div className="empty-state-title">Select a clip to edit</div>
          <div className="empty-state-description">
            Pick a clip in Clips to trim it, crop it or export it.
          </div>
          <button
            type="button"
            className="button button-primary"
            style={{ marginTop: 14 }}
            onClick={() => setActiveView('library')}
          >
            Back to Clips
          </button>
        </div>
      </div>
    );
  }

  const seekTo = (ms: number) => {
    const clamped =
      knownDurationMs > 0 ? Math.max(0, Math.min(knownDurationMs, ms)) : Math.max(0, ms);
    setCurrentMs(clamped);
    if (videoRef.current) {
      videoRef.current.currentTime = clamped / 1000;
    }
  };

  const handleTimeUpdate = () => {
    const v = videoRef.current;
    if (!v) return;
    const ms = Math.round(v.currentTime * 1000);
    setCurrentMs(ms);
    if (v.paused) return;

    let targetMs = ms;
    let advanced = true;
    let guard = 0;
    while (advanced && guard < edit.middle_cuts.length + 1) {
      advanced = false;
      guard += 1;
      for (const cut of edit.middle_cuts) {
        if (targetMs >= cut.start_ms && targetMs < cut.end_ms) {
          targetMs = cut.end_ms;
          advanced = true;
        }
      }
    }

    if (abLoop && (targetMs < trimStart || (!trimEndUnbounded && targetMs >= trimEnd))) {
      targetMs = trimStart;
    }

    if (targetMs !== ms) {
      const clampedTarget =
        knownDurationMs > 0
          ? Math.min(knownDurationMs, Math.max(0, targetMs))
          : Math.max(0, targetMs);
      v.currentTime = clampedTarget / 1000;
    }
  };

  const handleEnded = () => {
    const v = videoRef.current;
    if (abLoop && v) {
      v.currentTime = trimStart / 1000;
      void v.play().catch(() => {});
    }
  };

  const normalizedEdit: ClipEditPayload = {
    ...edit,
    trim_start_ms: trimStart,
    trim_end_ms: trimEndUnbounded ? null : trimEnd,
  };

  const handleRetrySave = async () => {
    if (!clip || !api.isTauriRuntime()) return;
    setSaveStatus('saving');
    const savedClipId = clip.id;
    const editJson = JSON.stringify(edit);
    const captionsJson = JSON.stringify(captions);
    try {
      await Promise.all([
        api.saveClipEdit(savedClipId, normalizedEdit),
        api.saveTranscript(savedClipId, captions),
      ]);
      if (activeClipIdRef.current === savedClipId) {
        savedEditJsonRef.current = editJson;
        savedCaptionsJsonRef.current = captionsJson;
        setSaveStatus('saved');
      }
      pushToast('success', 'All edits saved.');
    } catch (err) {
      if (activeClipIdRef.current === savedClipId) {
        setSaveStatus('error');
      }
      pushToast('error', String(err));
    }
  };

  const handleAddBookmark = async () => {
    const targetClipId = clip.id;
    const note = bookmarkNote.trim() || `Moment at ${formatMs(currentMs)}`;
    try {
      const bm = await api.addBookmark(targetClipId, currentMs, note);
      if (activeClipIdRef.current === targetClipId) {
        setBookmarks((prev) => [...prev, bm].sort((a, b) => a.timestamp_ms - b.timestamp_ms));
        setBookmarkNote('');
      }
      pushToast('success', 'Bookmark added.');
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleDeleteBookmark = async (id: string) => {
    try {
      await api.deleteBookmark(id);
      setBookmarks((prev) => prev.filter((b) => b.id !== id));
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleAddMiddleCutRange = (start: number, end: number) => {
    if (end <= start) return;
    setEdit((prev) => ({
      ...prev,
      middle_cuts: [...prev.middle_cuts, { start_ms: start, end_ms: end }],
    }));
  };

  const handleUpdateMiddleCut = (index: number, next: TimeRangeMs) => {
    setEdit((prev) => ({
      ...prev,
      middle_cuts: prev.middle_cuts.map((c, i) => (i === index ? next : c)),
    }));
  };

  const handleRemoveMiddleCut = (index: number) => {
    setEdit((prev) => ({
      ...prev,
      middle_cuts: prev.middle_cuts.filter((_, i) => i !== index),
    }));
  };

  const handleSelectWhisperModel = (modelId: string) => {
    setSelectedWhisperModel(modelId);
    if (config && config.ai.whisper_model !== modelId && api.isTauriRuntime()) {
      void saveConfig(
        {
          ...config,
          ai: { ...config.ai, whisper_model: modelId },
        },
        { silent: true },
      );
    }
  };

  const allCaptionModels = whisperModels.length > 0 ? whisperModels : FALLBACK_CAPTION_MODELS;
  const selectedEngine: CaptionEngine = engineForModelId(selectedWhisperModel);
  const engineModels = allCaptionModels.filter(
    (m) => (m.engine ?? engineForModelId(m.id)) === selectedEngine,
  );
  const handleSelectCaptionEngine = (nextEngine: CaptionEngine) => {
    if (nextEngine === selectedEngine) return;
    const candidates = allCaptionModels.filter(
      (m) => (m.engine ?? engineForModelId(m.id)) === nextEngine,
    );
    const preferredDefault = nextEngine === 'parakeet' ? 'parakeet-tdt-0.6b-v2' : 'small.en';
    const nextModel =
      candidates.find((m) => m.installed)?.id ??
      candidates.find((m) => m.id === preferredDefault)?.id ??
      candidates[0]?.id ??
      preferredDefault;
    handleSelectWhisperModel(nextModel);
  };

  const handleRevealFile = async () => {
    if (!api.isTauriRuntime()) return;
    try {
      await api.revealInFolder(clip.file_path);
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleGrabFrame = async () => {
    if (busyAction !== null) return;
    setBusyAction('grab');
    try {
      const out = await api.pickSavePath(
        'Save frame',
        `${sanitizeFilenamePart(clip.game_name)}_frame.png`,
        [{ name: 'Image', extensions: ['png', 'webp', 'jpg', 'jpeg'] }],
      );
      if (!out) return;
      await api.grabFrame(clip.file_path, currentMs, out);
      pushToast('success', 'Frame saved.');
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSetCoverFrame = async () => {
    try {
      await api.setCoverFrame(clip.id, currentMs);
      pushToast('success', 'Thumbnail updated.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleReplaceOriginal = async () => {
    setConfirmReplace(false);
    setBusyAction('replace');
    // Explicitly tear down the media element and yield briefly so Windows WebView2 releases any open file handle before atomic swap
    const v = videoRef.current;
    if (v) {
      v.pause();
      v.removeAttribute('src');
      v.load();
    }
    setVideoSuspended(true);
    await new Promise((resolve) => window.setTimeout(resolve, 60));
    try {
      const msg = await api.replaceOriginalLosslessTrim(
        clip.id,
        normalizedEdit,
        config?.export.smart_cut_default ?? true,
      );
      pushToast('success', msg);
      await refreshLibrary();
      setMediaVersion((ver) => ver + 1);
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setVideoSuspended(false);
      setBusyAction(null);
    }
  };

  const handleExport = async () => {
    if (busyAction !== null) return;
    const ext =
      exportPreset === 'gif'
        ? 'gif'
        : exportPreset === 'animated_webp'
          ? 'webp'
          : exportPreset === 'audio_mp3'
            ? 'mp3'
            : exportPreset === 'audio_wav'
              ? 'wav'
              : 'mp4';
    const filterExts = ext === 'mp4' ? ['mp4', 'mkv', 'mov'] : [ext];
    setBusyAction('export');
    let startedExport = false;
    try {
      const out = await api.pickSavePath(
        'Export clip',
        `${sanitizeFilenamePart(clip.game_name)}_${exportPreset}.${ext}`,
        [{ name: `${ext.toUpperCase()} Export`, extensions: filterExts }],
      );
      if (!out) return;
      startedExport = true;
      // Flush any edited captions before burning subtitles into the exported clip
      if (normalizedEdit.burn_captions && captions.length > 0 && api.isTauriRuntime()) {
        await api.saveTranscript(clip.id, captions);
      }
      const file = await clipExport.run(clip.id, exportPreset, out, normalizedEdit);
      if (exportPreset.startsWith('discord')) {
        await copyDiscordFile(clip.id, file);
      } else {
        pushToast('success', 'Export done.');
      }
    } catch (err) {
      if (String(err) === 'Canceled.') pushToast('info', 'Export canceled.');
      else pushToast('error', `Export failed. ${String(err)}`);
    } finally {
      setBusyAction(null);
      if (startedExport) void refreshLibrary().catch(() => {});
    }
  };

  // Exports at Discord's size and puts the file on the clipboard, ready to paste into a chat.
  const handleCopyForDiscord = async () => {
    if (busyAction !== null) return;
    const preset: ExportPreset = exportPreset.startsWith('discord') ? exportPreset : 'discord10_mb';
    setBusyAction('discord');
    let startedExport = false;
    try {
      const out = await api.discordCopyPath(clip.game_name);
      startedExport = true;
      if (normalizedEdit.burn_captions && captions.length > 0 && api.isTauriRuntime()) {
        await api.saveTranscript(clip.id, captions);
      }
      const file = await clipExport.run(clip.id, preset, out, normalizedEdit);
      await copyDiscordFile(clip.id, file);
    } catch (err) {
      if (String(err) === 'Canceled.') pushToast('info', 'Discord copy canceled.');
      else pushToast('error', `Couldn't copy for Discord. ${String(err)}`);
    } finally {
      setBusyAction(null);
      if (startedExport) void refreshLibrary().catch(() => {});
    }
  };

  const handleDownloadWhisperModel = async () => {
    setBusyAction('whisper-dl');
    setWhisperDlText('0%');
    setWhisperDlPct(0);
    try {
      await api.downloadWhisperModel(selectedWhisperModel);
      pushToast('success', 'Captions model downloaded.');
      await refreshWhisperModels();
    } catch (err) {
      pushToast('error', `Download failed: ${String(err)}`);
    } finally {
      setBusyAction(null);
      setWhisperDlText(null);
      setWhisperDlPct(null);
    }
  };

  const handleGenerateCaptions = async () => {
    const targetClipId = clip.id;
    setBusyAction('whisper');
    setTranscribeProgress({
      stage: 'extracting',
      pct: 4,
      detail: 'Preparing audio…',
      startedAt: Date.now(),
      elapsedSec: 0,
    });
    try {
      const segs = await api.generateCaptions(targetClipId, whisperTrackIdx, selectedWhisperModel);
      if (activeClipIdRef.current === targetClipId) {
        // generate_captions already stores the transcript in SQLite
        savedCaptionsJsonRef.current = JSON.stringify(segs);
        setCaptions(segs);
        setShowCaptions(true);
        setSaveStatus('saved');
      }
      pushToast(
        'success',
        segs.length > 0
          ? `Made ${segs.length} caption${segs.length === 1 ? '' : 's'}.`
          : 'No speech detected on that track.',
      );
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
      setTranscribeProgress(null);
    }
  };

  const updateTrack = (idx: number, patch: Partial<TrackEditSettings>) => {
    setEdit((prev) => ({
      ...prev,
      tracks: prev.tracks.map((t) => (t.track_index === idx ? { ...t, ...patch } : t)),
    }));
  };

  const cropPresets: Array<{ id: CropPreset; label: string }> = [
    { id: 'none', label: 'No Crop' },
    { id: 'zoom16x9', label: 'Zoom' },
    { id: 'vertical9x16_center', label: 'Vertical (Center)' },
    { id: 'vertical9x16_left', label: 'Vertical (Left)' },
    { id: 'vertical9x16_right', label: 'Vertical (Right)' },
  ];

  const canDuck = tracks.length >= 2;

  const isVerticalClip = clip.height > clip.width && clip.width > 0;
  const displayResP = isVerticalClip ? clip.width : clip.height;
  const clipAspect = clip.width > 0 && clip.height > 0 ? clip.width / clip.height : 16 / 9;
  const stageStyle: React.CSSProperties = {
    position: 'relative',
    background: 'var(--surface-stage)',
    width: `min(100%, calc(100cqh * ${clipAspect.toFixed(6)}))`,
    height: `min(100%, calc(100cqw / ${clipAspect.toFixed(6)}))`,
    aspectRatio: clipAspect.toFixed(6),
    display: 'flex',
    alignItems: 'center',
    justifyContent: 'center',
    overflow: 'hidden',
  };
  const stageOverlays = (
    <>
      {playbackError && (
        <div
          className="empty-state"
          role="alert"
          style={{
            position: 'absolute',
            inset: 0,
            zIndex: 3,
            border: 'none',
            display: 'flex',
            flexDirection: 'column',
            justifyContent: 'center',
            background: 'var(--surface-stage)',
          }}
        >
          <Film size={26} />
          <div className="empty-state-title">Can&apos;t play this clip</div>
          <div className="empty-state-description">{playbackError}</div>
          <button
            type="button"
            className="button"
            style={{ marginTop: 12 }}
            onClick={() => {
              autoRetryCountRef.current = 0;
              pendingResumeSecRef.current = currentMs / 1000;
              setPlaybackError(null);
              setMediaVersion((v) => v + 1);
            }}
          >
            <RotateCcw size={13} /> Retry Playback
          </button>
        </div>
      )}
      {edit.crop.preset === 'zoom16x9' &&
        edit.crop.zoom > 1 &&
        (() => {
          const zoom = Math.min(4, Math.max(1, edit.crop.zoom));
          const baseW = Math.min(1, Math.max(0.05, edit.crop.width || 1));
          const baseH = Math.min(1, Math.max(0.05, edit.crop.height || 1));
          const baseX = Math.min(1 - baseW, Math.max(0, edit.crop.x || 0));
          const baseY = Math.min(1 - baseH, Math.max(0, edit.crop.y || 0));
          const w = baseW / zoom;
          const h = baseH / zoom;
          const left = baseX + (baseW - w) * 0.5;
          const top = baseY + (baseH - h) * 0.5;
          return (
            <div
              style={{
                position: 'absolute',
                zIndex: 2,
                left: `${(left * 100).toFixed(2)}%`,
                top: `${(top * 100).toFixed(2)}%`,
                width: `${(w * 100).toFixed(2)}%`,
                height: `${(h * 100).toFixed(2)}%`,
                border: '2px dashed #ededed',
                boxShadow: '0 0 0 9999px rgba(0, 0, 0, 0.38)',
                pointerEvents: 'none',
              }}
            />
          );
        })()}
      {edit.crop.preset.startsWith('vertical9x16') && (
        <div
          style={{
            position: 'absolute',
            zIndex: 2,
            top: 0,
            bottom: 0,
            width: '31.6%',
            left:
              edit.crop.preset === 'vertical9x16_left'
                ? '0%'
                : edit.crop.preset === 'vertical9x16_right'
                  ? '68.4%'
                  : '34.2%',
            border: '2px dashed #ededed',
            boxShadow: '0 0 0 9999px rgba(0, 0, 0, 0.38)',
            pointerEvents: 'none',
          }}
        />
      )}
    </>
  );

  const selectedModelSpec = allCaptionModels.find((m) => m.id === selectedWhisperModel);
  const selectedEngineUnavailable =
    appInfo !== null &&
    (selectedEngine === 'parakeet'
      ? appInfo.parakeet_available === false
      : appInfo.whisper_available === false);

  const handleMasterToggleMute = () => {
    const nextMuted = !playerMuted;
    const nextVol = !nextMuted && playerVolume === 0 ? 0.5 : playerVolume;
    setPlayerMuted(nextMuted);
    setPlayerVolume(nextVol);
    savePreviewMuted(nextMuted);
    savePreviewVolume(nextVol);
    if (!multiTrackPreviewActive && videoRef.current) {
      videoRef.current.muted = nextMuted;
      videoRef.current.volume = nextVol;
    }
  };

  const handleMasterChangeVolume = (next: number) => {
    const clamped = Math.max(0, Math.min(1, next));
    const nextMuted = clamped === 0;
    setPlayerVolume(clamped);
    setPlayerMuted(nextMuted);
    savePreviewVolume(clamped);
    savePreviewMuted(nextMuted);
    if (!multiTrackPreviewActive && videoRef.current) {
      videoRef.current.volume = clamped;
      videoRef.current.muted = nextMuted;
    }
  };

  const exportPresetSummary: Record<ExportPreset, string> = {
    original_quality: 'MP4 · Full resolution and high quality with your audio mix.',
    discord10_mb: 'MP4 (H.264) · Auto-sized under 10 MB for free Discord uploads.',
    discord25_mb: 'MP4 (H.264) · Auto-sized under 25 MB for Discord Nitro Basic.',
    discord50_mb: 'MP4 (H.264) · Auto-sized under 50 MB for Discord Nitro.',
    gif: 'Animated GIF · 15 fps looping clip (no audio).',
    animated_webp: 'Animated WebP · 20 fps sharper loop with smaller file size (no audio).',
    audio_mp3: 'MP3 audio only · 192 kbps mixed track for soundboards or sharing.',
    audio_wav: 'WAV audio only · Uncompressed lossless PCM audio.',
    lossless_keyframe_copy: 'MP4 · Instant keyframe copy.',
    lossless_smart_cut: 'MP4 · Frame-accurate trim.',
  };

  const activeFontId = (edit.caption_font ?? 'sans') as CaptionFontId;
  const activeCaptionStyle = edit.caption_style ?? 'classic';
  const activeCustomFont = customFonts.find((f) => f.id === activeFontId) ?? null;
  const fontDropdownOptions: Array<readonly [CaptionFontId, string]> = [
    ...CAPTION_FONTS.map((f) => [f.id as CaptionFontId, f.label] as const),
    ...customFonts.map((f) => [f.id as CaptionFontId, `${f.family} (Imported)`] as const),
  ];

  return (
    <div className="editor-studio-shell">
      <div className="editor-topbar">
        <div className="editor-topbar-left">
          <button
            type="button"
            className="button button-quiet"
            onClick={() => setActiveView('library')}
          >
            <ArrowLeft size={14} /> Clips
          </button>
          <div className="editor-topbar-meta">
            <div className="editor-title-row">
              {(() => {
                const displayTitle = clip.title?.trim() || clip.game_name;
                const isRenamed = Boolean(
                  clip.title?.trim() && clip.title.trim() !== clip.game_name,
                );
                const commitTitle = () => {
                  const trimmed = clipTitleDraft.trim();
                  const next = trimmed.length === 0 || trimmed === clip.game_name ? null : trimmed;
                  setEditingClipTitle(false);
                  if ((clip.title ?? null) !== next) {
                    void renameClip(clip.id, next);
                  }
                };
                return editingClipTitle ? (
                  <input
                    autoFocus
                    type="text"
                    className="clip-rename-input"
                    aria-label="Clip name"
                    maxLength={120}
                    style={{ maxWidth: 260, fontSize: 15 }}
                    placeholder={clip.game_name}
                    value={clipTitleDraft}
                    onChange={(e) => setClipTitleDraft(e.target.value)}
                    onBlur={commitTitle}
                    onKeyDown={(e) => {
                      e.stopPropagation();
                      if (e.key === 'Enter') {
                        e.preventDefault();
                        commitTitle();
                      } else if (e.key === 'Escape') {
                        e.preventDefault();
                        setEditingClipTitle(false);
                      }
                    }}
                  />
                ) : (
                  <>
                    <button
                      type="button"
                      className="clip-title-btn"
                      title="Click to rename clip"
                      aria-label={`Rename ${displayTitle}`}
                      onClick={() => {
                        setClipTitleDraft(displayTitle);
                        setEditingClipTitle(true);
                      }}
                    >
                      <h2 className="editor-title">{displayTitle}</h2>
                      <Pencil size={12} className="clip-rename-hint" />
                    </button>
                    {isRenamed && (
                      <span className="badge" title={`Recorded from ${clip.game_name}`}>
                        {clip.game_name}
                      </span>
                    )}
                  </>
                );
              })()}
              <span className="badge tabular">
                {displayResP}p · {Math.round(clip.fps)} fps
              </span>
              {isVerticalClip && <span className="badge">Vertical</span>}
              {clip.is_hdr && <span className="badge badge-info">HDR</span>}
            </div>
            <div className="editor-file-row">
              <span className="editor-filename mono muted" title={clip.file_path}>
                {fileBasename(clip.file_path)}
              </span>
              {api.isTauriRuntime() && (
                <button
                  type="button"
                  className="button button-quiet timeline-mini-btn editor-open-loc-btn"
                  title="Show clip in folder"
                  onClick={() => void handleRevealFile()}
                >
                  <FolderOpen size={12} /> Open Location
                </button>
              )}
              {api.isTauriRuntime() && (
                <div ref={collectionsPopoverRef} style={{ position: 'relative' }}>
                  <button
                    type="button"
                    className={`button button-quiet timeline-mini-btn editor-open-loc-btn ${clipCollectionIds.length > 0 ? 'is-active' : ''}`}
                    aria-expanded={collectionsPopoverOpen}
                    title="Add or remove this clip from collections"
                    onClick={() => setCollectionsPopoverOpen((v) => !v)}
                  >
                    <FolderPlus size={12} />{' '}
                    {clipCollectionIds.length > 0
                      ? `Collections (${clipCollectionIds.length})`
                      : 'Collection'}
                  </button>
                  {collectionsPopoverOpen && (
                    <div className="editor-collection-popover" role="menu">
                      {collections.length === 0 ? (
                        <div className="muted" style={{ fontSize: 11.5, padding: '4px 6px' }}>
                          No collections yet.
                        </div>
                      ) : (
                        <div
                          className="stack"
                          style={{ gap: 2, maxHeight: 170, overflowY: 'auto' }}
                        >
                          {collections.map((col) => {
                            const checked = clipCollectionIds.includes(col.id);
                            return (
                              <label key={col.id} className="editor-collection-option">
                                <input
                                  type="checkbox"
                                  checked={checked}
                                  onChange={() => void handleToggleClipCollection(col.id)}
                                />
                                <span
                                  style={{
                                    overflow: 'hidden',
                                    textOverflow: 'ellipsis',
                                    whiteSpace: 'nowrap',
                                  }}
                                >
                                  {col.name}
                                </span>
                              </label>
                            );
                          })}
                        </div>
                      )}
                      <form
                        className="row"
                        style={{
                          gap: 4,
                          marginTop: 6,
                          paddingTop: 6,
                          borderTop: '1px solid var(--border)',
                        }}
                        onSubmit={(e) => {
                          e.preventDefault();
                          void handleCreateAndAssignCollection();
                        }}
                      >
                        <input
                          type="text"
                          className="text-input"
                          style={{ minHeight: 26, fontSize: 11.5, padding: '2px 7px' }}
                          placeholder="New collection…"
                          maxLength={80}
                          value={newCollectionDraft}
                          onChange={(e) => setNewCollectionDraft(e.target.value)}
                        />
                        <button
                          type="submit"
                          className="button timeline-mini-btn"
                          disabled={!newCollectionDraft.trim()}
                        >
                          Add
                        </button>
                      </form>
                    </div>
                  )}
                </div>
              )}
            </div>
          </div>
        </div>
        <div className="editor-header-actions">
          <button
            type="button"
            className="button"
            disabled={busyAction !== null}
            onClick={() => void handleGrabFrame()}
          >
            <Camera size={14} /> Save Frame
          </button>
          <button type="button" className="button" onClick={() => void handleSetCoverFrame()}>
            <ImageIcon size={14} /> Thumbnail
          </button>
          <button
            type="button"
            className="button"
            disabled={busyAction !== null}
            onClick={() => setConfirmReplace(true)}
          >
            <Scissors size={14} /> Trim File
          </button>
          {saveStatus === 'error' ? (
            <button
              type="button"
              className="button button-danger"
              onClick={() => void handleRetrySave()}
            >
              <RotateCcw size={13} /> Retry Save
            </button>
          ) : (
            <span
              className={`editor-autosave-pill ${saveStatus === 'saving' ? 'is-saving' : ''}`}
              role="status"
              aria-live="polite"
              title="Trim, audio mix, crop, and caption edits save automatically"
            >
              {saveStatus === 'saving' ? (
                'Saving…'
              ) : (
                <>
                  <Check size={12} /> Saved
                </>
              )}
            </span>
          )}
        </div>
      </div>

      {/* Viewport-Locked Studio Split: Always-Visible Video + Timeline on Left, Scrollable Tools + Export on Right */}
      <div className="editor-studio-split">
        <div className="editor-preview-pane">
          <div className="card editor-monitor-card">
            <div className="editor-monitor-stage-wrap">
              {!videoSuspended ? (
                <VideoPlayer
                  key={videoMountKey}
                  videoRef={videoRef}
                  fullscreenControlRef={fullscreenControlRef}
                  hideInlineControls
                  showCaptions={showCaptions}
                  onToggleCaptions={() => setShowCaptions((v) => !v)}
                  externalMuted={playerMuted}
                  externalVolume={playerVolume}
                  onExternalToggleMute={handleMasterToggleMute}
                  onExternalChangeVolume={handleMasterChangeVolume}
                  src={`${api.toAssetUrl(clip.file_path)}?v=${clip.file_size_bytes}-${clip.duration_ms}-${mediaVersion}`}
                  poster={clipThumb ? api.toAssetUrl(clipThumb) : undefined}
                  preload="auto"
                  captions={captions}
                  captionFont={activeFontId}
                  captionStyle={activeCaptionStyle}
                  customCaptionFonts={customFonts}
                  onPlay={() => setIsPlaying(true)}
                  onPause={() => setIsPlaying(false)}
                  onLoadedData={() => setPlaybackError(null)}
                  onCanPlay={() => setPlaybackError(null)}
                  onLoadedMetadata={(e) => {
                    const dur = e.currentTarget.duration;
                    if (Number.isFinite(dur) && dur > 0) {
                      setMediaDurationMs(Math.round(dur * 1000));
                    }
                    if (pendingResumeSecRef.current !== null) {
                      const resume = pendingResumeSecRef.current;
                      pendingResumeSecRef.current = null;
                      if (Number.isFinite(dur) && dur > 0 && resume > 0 && resume < dur) {
                        e.currentTarget.currentTime = resume;
                      }
                    }
                  }}
                  onTimeUpdate={handleTimeUpdate}
                  onEnded={() => {
                    setIsPlaying(false);
                    handleEnded();
                  }}
                  onError={(e) => {
                    const code = e.currentTarget.error?.code;
                    if (code === 1) return;
                    if ((code === 2 || code === 3) && autoRetryCountRef.current < 1) {
                      autoRetryCountRef.current += 1;
                      pendingResumeSecRef.current = e.currentTarget.currentTime || currentMs / 1000;
                      setMediaVersion((v) => v + 1);
                      return;
                    }
                    setPlaybackError(
                      code === 4
                        ? clip.codec.toLowerCase() === 'hevc'
                          ? "This clip is H.265, which can't play here. Export still works, and new clips use H.264."
                          : `${clip.codec.toUpperCase()} can't play here. Export still works.`
                        : code === 3
                          ? 'The video player hit a decoding snag. Click Retry Playback to reload it.'
                          : "Can't open this file. It may have been moved or deleted.",
                    );
                  }}
                  stageStyle={{ ...stageStyle, borderRadius: 6 }}
                  overlay={stageOverlays}
                />
              ) : (
                <div style={{ ...stageStyle, borderRadius: 6 }}>{stageOverlays}</div>
              )}
            </div>
          </div>

          <div className="card editor-timeline-card">
            <div className="card-body" style={{ padding: '10px 14px' }}>
              <TimelineEditor
                durationMs={maxDurationMs}
                currentMs={currentMs}
                trimStartMs={trimStart}
                trimEndMs={trimEnd}
                trimEndUnbounded={trimEndUnbounded}
                middleCuts={edit.middle_cuts}
                bookmarks={bookmarks}
                waveform={waveform}
                abLoop={abLoop}
                isPlaying={isPlaying}
                muted={playerMuted}
                volume={playerVolume}
                hasCaptions={captions.length > 0}
                showCaptions={showCaptions}
                onTogglePlay={() => {
                  const v = videoRef.current;
                  if (!v) return;
                  if (v.paused) void v.play().catch(() => {});
                  else v.pause();
                }}
                onStepSeconds={(deltaSec) => seekTo(currentMs + deltaSec * 1000)}
                onToggleMute={handleMasterToggleMute}
                onChangeVolume={handleMasterChangeVolume}
                onToggleCaptions={() => setShowCaptions((v) => !v)}
                onToggleFullscreen={() => fullscreenControlRef.current?.()}
                onToggleAbLoop={() => setAbLoop((v) => !v)}
                onSeek={seekTo}
                onChangeTrimStart={(val) => setEdit((prev) => ({ ...prev, trim_start_ms: val }))}
                onChangeTrimEnd={(val) => setEdit((prev) => ({ ...prev, trim_end_ms: val }))}
                onResetTrim={() =>
                  setEdit((prev) => ({
                    ...prev,
                    trim_start_ms: 0,
                    trim_end_ms: knownDurationMs > 0 ? knownDurationMs : null,
                    middle_cuts: [],
                  }))
                }
                onAddCut={handleAddMiddleCutRange}
                onUpdateCut={handleUpdateMiddleCut}
                onRemoveCut={handleRemoveMiddleCut}
              />
            </div>
          </div>
        </div>

        {/* Independently Scrollable Inspector Pane: Edit While Watching Preview Live */}
        <div className="editor-inspector-pane">
          {/* Audio Mix Card */}
          <div className="card">
            <div
              className={`editor-card-header is-collapsible ${collapsedSections.audio ? 'is-collapsed' : ''}`}
              onClick={() => toggleSection('audio')}
            >
              <button
                type="button"
                className="editor-card-toggle"
                aria-expanded={!collapsedSections.audio}
                aria-controls="inspector-section-audio"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleSection('audio');
                }}
              >
                {collapsedSections.audio ? (
                  <ChevronRight size={14} className="editor-card-chevron" />
                ) : (
                  <ChevronDown size={14} className="editor-card-chevron" />
                )}
                <Volume2 size={14} />
                <strong>Audio Mix</strong>
              </button>
              {collapsedSections.audio && (
                <span className="editor-card-summary">
                  {tracks.length === 0
                    ? 'No sound'
                    : `${Math.max(1, tracks.filter((t) => t.role !== 'mix').length || tracks.length)} track${(tracks.filter((t) => t.role !== 'mix').length || tracks.length) === 1 ? '' : 's'}`}
                </span>
              )}
            </div>
            {!collapsedSections.audio && (
              <div id="inspector-section-audio" className="card-body stack-md">
                {tracks.length === 0 && (
                  <div className="audio-track-card muted" style={{ fontSize: 12 }}>
                    No sound in this clip.
                  </div>
                )}

                {(() => {
                  // Recordings store Track 1 (`mix`) only for basic players and keep individual
                  // source tracks on subsequent streams for clean mixing; hide the muted
                  // compatibility mix track when separate source tracks exist.
                  const hasSeparateSources = tracks.some((t) => t.role !== 'mix');
                  const visibleTracks = edit.tracks.filter((trk) => {
                    const meta = tracks.find((t) => t.index === trk.track_index);
                    if (meta?.role === 'mix' && hasSeparateSources && trk.muted) {
                      return false;
                    }
                    return true;
                  });
                  const hasDedicatedVoiceTrack = tracks.some((t) => t.role === 'voice');
                  const hasDedicatedSystemTrack = tracks.some((t) => t.role === 'system_other');
                  const trackHint = (role: ClipTrackMeta['role'] | undefined): string => {
                    switch (role) {
                      case 'game':
                        return hasDedicatedVoiceTrack && hasDedicatedSystemTrack
                          ? 'Game audio'
                          : 'Game & desktop';
                      case 'voice':
                        return 'Discord & voice apps';
                      case 'system_other':
                        return 'Desktop & browser';
                      case 'mic':
                        return 'Your mic';
                      case 'music':
                        return 'Music';
                      case 'mix':
                        return 'Combined mix';
                      default:
                        return 'Audio track';
                    }
                  };
                  const trackIcon = (role: ClipTrackMeta['role'] | undefined) => {
                    switch (role) {
                      case 'game':
                        return <Gamepad2 size={13} />;
                      case 'voice':
                        return <Headphones size={13} />;
                      case 'system_other':
                        return <Monitor size={13} />;
                      case 'mic':
                        return <Mic size={13} />;
                      default:
                        return <Volume2 size={13} />;
                    }
                  };
                  return visibleTracks.map((trk) => {
                    const meta = tracks.find((t) => t.index === trk.track_index);
                    const trackLabel = meta?.label ?? `Track ${trk.track_index + 1}`;
                    const isModified = Math.abs(trk.volume - 1) > 0.01 || trk.sync_offset_ms !== 0;
                    return (
                      <div
                        key={trk.track_index}
                        className={`audio-track-card ${trk.muted ? 'is-muted' : ''}`}
                      >
                        <div className="row-between" style={{ marginBottom: 10 }}>
                          <div className="row" style={{ gap: 9, minWidth: 0 }}>
                            <span className="audio-track-icon" aria-hidden="true">
                              {trackIcon(meta?.role)}
                            </span>
                            <div style={{ minWidth: 0 }}>
                              <div style={{ fontWeight: 500, lineHeight: 1.25 }}>{trackLabel}</div>
                              <div className="muted" style={{ fontSize: 11 }}>
                                {trackHint(meta?.role)}
                              </div>
                            </div>
                          </div>
                          <div className="row" style={{ gap: 6, flexShrink: 0 }}>
                            <span className="badge tabular">
                              {trk.muted ? 'Muted' : `${Math.round(trk.volume * 100)}%`}
                            </span>
                            {isModified && (
                              <button
                                type="button"
                                className="icon-button"
                                style={{ width: 24, height: 24 }}
                                title="Reset track volume and sync offset"
                                aria-label={`Reset ${trackLabel}`}
                                onClick={() => {
                                  updateTrack(trk.track_index, { volume: 1.0, sync_offset_ms: 0 });
                                  setSyncDrafts((prev) => {
                                    const next = { ...prev };
                                    delete next[trk.track_index];
                                    return next;
                                  });
                                }}
                              >
                                <RotateCcw size={11} />
                              </button>
                            )}
                            <button
                              type="button"
                              className={`button timeline-mini-btn ${trk.muted ? 'button-danger' : ''}`}
                              onClick={() => updateTrack(trk.track_index, { muted: !trk.muted })}
                              aria-label={`Mute ${trackLabel}`}
                              aria-pressed={trk.muted}
                            >
                              {trk.muted ? <VolumeX size={12} /> : <Volume2 size={12} />}
                              {trk.muted ? 'Muted' : 'Mute'}
                            </button>
                          </div>
                        </div>

                        <div className="audio-slider-wrap">
                          <input
                            type="range"
                            className="studio-range"
                            aria-label={`${trackLabel} volume`}
                            min={0}
                            max={2}
                            step={0.05}
                            disabled={trk.muted}
                            value={trk.volume}
                            onChange={(e) =>
                              updateTrack(trk.track_index, { volume: Number(e.target.value) })
                            }
                          />
                          <div className="audio-slider-scale muted tabular" aria-hidden="true">
                            <span>0%</span>
                            <span>100%</span>
                            <span>200%</span>
                          </div>
                        </div>

                        <div className="audio-track-footer">
                          <button
                            type="button"
                            className="button button-quiet timeline-mini-btn"
                            title="Silence 1.5 seconds of this track starting at the current playhead"
                            onClick={() =>
                              updateTrack(trk.track_index, {
                                spot_mutes: [
                                  ...trk.spot_mutes,
                                  { start_ms: currentMs, end_ms: currentMs + 1500 },
                                ],
                              })
                            }
                          >
                            <VolumeX size={11} /> Bleep 1.5s Here
                          </button>
                          <label
                            className="row muted"
                            style={{ gap: 5, fontSize: 11 }}
                            title="Shift this track earlier (negative) or later (positive) if audio is out of sync"
                          >
                            Sync (ms)
                            <input
                              type="number"
                              step={1}
                              min={-5000}
                              max={5000}
                              className="text-input"
                              style={{ width: 66, minHeight: 24, padding: '2px 6px', fontSize: 11 }}
                              value={syncDrafts[trk.track_index] ?? String(trk.sync_offset_ms)}
                              onChange={(e) => {
                                const raw = e.target.value;
                                setSyncDrafts((prev) => ({ ...prev, [trk.track_index]: raw }));
                                if (/^-?\d+$/.test(raw.trim())) {
                                  const clamped = Math.max(
                                    -5000,
                                    Math.min(5000, Math.trunc(Number(raw))),
                                  );
                                  updateTrack(trk.track_index, { sync_offset_ms: clamped });
                                }
                              }}
                              onBlur={(e) => {
                                const raw = e.target.value.trim();
                                const n = Math.trunc(Number(raw));
                                const clamped =
                                  raw === '' || !Number.isFinite(n)
                                    ? 0
                                    : Math.max(-5000, Math.min(5000, n));
                                updateTrack(trk.track_index, { sync_offset_ms: clamped });
                                setSyncDrafts((prev) => {
                                  const next = { ...prev };
                                  delete next[trk.track_index];
                                  return next;
                                });
                              }}
                            />
                          </label>
                        </div>
                        {trk.spot_mutes.length > 0 && (
                          <div className="row-wrap" style={{ marginTop: 8, gap: 4 }}>
                            {trk.spot_mutes.map((sm, smIdx) => (
                              <span key={`${sm.start_ms}-${smIdx}`} className="badge tabular">
                                Bleeped {formatMs(sm.start_ms)}–{formatMs(sm.end_ms)}
                                <button
                                  type="button"
                                  className="icon-button"
                                  style={{ width: 14, height: 14 }}
                                  aria-label={`Remove spot-mute ${smIdx + 1}`}
                                  onClick={() =>
                                    updateTrack(trk.track_index, {
                                      spot_mutes: trk.spot_mutes.filter((_, idx) => idx !== smIdx),
                                    })
                                  }
                                >
                                  <X size={9} />
                                </button>
                              </span>
                            ))}
                          </div>
                        )}
                      </div>
                    );
                  });
                })()}

                <div className="editor-audio-toggles">
                  <label className="toggle-row" style={{ marginBottom: 0 }}>
                    <div>
                      <div>Lower game volume when speaking</div>
                      {!canDuck && (
                        <div className="toggle-description">
                          Needs separate game &amp; mic tracks
                        </div>
                      )}
                    </div>
                    <input
                      type="checkbox"
                      className="toggle-switch"
                      disabled={!canDuck}
                      checked={canDuck && edit.ducking.enabled}
                      onChange={(e) =>
                        setEdit((prev) => ({
                          ...prev,
                          ducking: { ...prev.ducking, enabled: e.target.checked },
                        }))
                      }
                    />
                  </label>

                  <label
                    className="toggle-row"
                    style={{
                      marginBottom: 0,
                      cursor: tracks.length > 0 ? 'pointer' : 'not-allowed',
                    }}
                  >
                    <div>
                      <div>Normalize audio</div>
                    </div>
                    <input
                      type="checkbox"
                      className="toggle-switch"
                      disabled={tracks.length === 0}
                      checked={tracks.length > 0 && edit.auto_normalize_lufs !== null}
                      onChange={(e) =>
                        setEdit((prev) => ({
                          ...prev,
                          auto_normalize_lufs: e.target.checked ? -14.0 : null,
                        }))
                      }
                    />
                  </label>
                </div>
              </div>
            )}
          </div>

          {/* Crop & Framing Card */}
          <div className="card">
            <div
              className={`editor-card-header is-collapsible ${collapsedSections.crop ? 'is-collapsed' : ''}`}
              onClick={() => toggleSection('crop')}
            >
              <button
                type="button"
                className="editor-card-toggle"
                aria-expanded={!collapsedSections.crop}
                aria-controls="inspector-section-crop"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleSection('crop');
                }}
              >
                {collapsedSections.crop ? (
                  <ChevronRight size={14} className="editor-card-chevron" />
                ) : (
                  <ChevronDown size={14} className="editor-card-chevron" />
                )}
                <Crop size={14} />
                <strong>Crop &amp; Framing</strong>
              </button>
              {collapsedSections.crop && (
                <span className="editor-card-summary">
                  {cropPresets.find((p) => p.id === edit.crop.preset)?.label ?? 'Full Frame'}
                </span>
              )}
            </div>
            {!collapsedSections.crop && (
              <div id="inspector-section-crop" className="card-body stack-md">
                <div className="segmented-control">
                  {cropPresets.map((p) => (
                    <button
                      key={p.id}
                      type="button"
                      className="button"
                      aria-pressed={edit.crop.preset === p.id}
                      onClick={() =>
                        setEdit((prev) => ({
                          ...prev,
                          crop: {
                            ...prev.crop,
                            preset: p.id,
                            zoom: p.id === 'zoom16x9' ? Math.max(prev.crop.zoom, 1.35) : 1,
                          },
                        }))
                      }
                    >
                      {p.label}
                    </button>
                  ))}
                </div>

                {edit.crop.preset === 'zoom16x9' && (
                  <label className="settings-field" style={{ marginBottom: 0 }}>
                    <span>Zoom Level ({edit.crop.zoom.toFixed(2)}×)</span>
                    <input
                      type="range"
                      className="studio-range"
                      min={1.1}
                      max={3.0}
                      step={0.05}
                      value={edit.crop.zoom}
                      onChange={(e) =>
                        setEdit((prev) => ({
                          ...prev,
                          crop: { ...prev.crop, zoom: Number(e.target.value) },
                        }))
                      }
                    />
                  </label>
                )}

                <div className="muted" style={{ fontSize: 11.5 }}>
                  9:16 presets frame for TikTok, Reels &amp; Shorts.
                </div>
              </div>
            )}
          </div>
          {/* Captions Card */}
          <div className="card">
            <div
              className={`editor-card-header is-collapsible ${collapsedSections.captions ? 'is-collapsed' : ''}`}
              onClick={() => toggleSection('captions')}
            >
              <button
                type="button"
                className="editor-card-toggle"
                aria-expanded={!collapsedSections.captions}
                aria-controls="inspector-section-captions"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleSection('captions');
                }}
              >
                {collapsedSections.captions ? (
                  <ChevronRight size={14} className="editor-card-chevron" />
                ) : (
                  <ChevronDown size={14} className="editor-card-chevron" />
                )}
                <Subtitles size={14} />
                <strong>Captions</strong>
                {captions.length > 0 && <span className="editor-tab-count">{captions.length}</span>}
              </button>
              {collapsedSections.captions && (
                <span className="editor-card-summary">
                  {CAPTION_STYLES.find(([id]) => id === activeCaptionStyle)?.[1] ?? 'Classic'} ·{' '}
                  {getCaptionFontOption(activeFontId, customFonts).label}
                </span>
              )}
            </div>
            {!collapsedSections.captions && (
              <div id="inspector-section-captions" className="card-body stack-md">
                <div className="row-wrap" style={{ gap: 6, alignItems: 'center' }}>
                  <Dropdown
                    label="Caption style"
                    className="dropdown-compact"
                    value={activeCaptionStyle}
                    options={CAPTION_STYLES}
                    onChange={(style) => {
                      saveCaptionStyle(style);
                      setEdit((prev) => ({ ...prev, caption_style: style }));
                    }}
                  />
                  <Dropdown
                    label="Caption font"
                    className="dropdown-compact"
                    value={activeFontId}
                    options={fontDropdownOptions}
                    onChange={(fontId) => {
                      saveCaptionFont(fontId);
                      setEdit((prev) => ({ ...prev, caption_font: fontId }));
                    }}
                  />
                  {activeCustomFont && api.isTauriRuntime() && (
                    <button
                      type="button"
                      className="icon-button"
                      style={{ width: 28, height: 28, flexShrink: 0 }}
                      title={`Remove imported font "${activeCustomFont.family}"`}
                      aria-label="Remove imported font"
                      onClick={() => void handleDeleteCustomFont(activeCustomFont.id)}
                    >
                      <Trash2 size={12} />
                    </button>
                  )}
                  <button
                    type="button"
                    className="button timeline-mini-btn"
                    style={{ height: 28, whiteSpace: 'nowrap', flexShrink: 0 }}
                    disabled={!api.isTauriRuntime() || busyAction !== null}
                    title="Import a .ttf or .otf font file for captions"
                    onClick={() => void handleImportCaptionFont()}
                  >
                    <Upload size={11} /> Import Font
                  </button>
                </div>
                <div className="stack" style={{ gap: 8 }}>
                  <div className="row-wrap" style={{ gap: 8 }}>
                    {tracks.length > 1 && (
                      <Dropdown
                        label="Audio track for captions"
                        className="dropdown-compact"
                        value={whisperTrackIdx}
                        options={tracks.map((t) => [t.index, t.label] as const)}
                        onChange={setWhisperTrackIdx}
                      />
                    )}
                    <Dropdown
                      label="Caption engine"
                      className="dropdown-compact"
                      disabled={busyAction === 'whisper-dl' || busyAction === 'whisper'}
                      value={selectedEngine}
                      options={[
                        ['whisper', 'Whisper'] as const,
                        ['parakeet', 'NVIDIA Parakeet'] as const,
                      ]}
                      onChange={handleSelectCaptionEngine}
                    />
                    <Dropdown
                      label="Caption accuracy tier"
                      className="dropdown-compact"
                      disabled={busyAction === 'whisper-dl' || busyAction === 'whisper'}
                      value={selectedWhisperModel}
                      options={engineModels.map((m) => [m.id, friendlyWhisperTitle(m)] as const)}
                      onChange={handleSelectWhisperModel}
                    />
                    {!selectedModelSpec?.installed && (
                      <button
                        type="button"
                        className="button"
                        disabled={busyAction !== null}
                        onClick={() => void handleDownloadWhisperModel()}
                      >
                        <Download size={13} />{' '}
                        {whisperDlText
                          ? `Downloading ${whisperDlText}`
                          : `Download${selectedModelSpec ? ` (${selectedModelSpec.size_mb} MB)` : ''}`}
                      </button>
                    )}
                    <button
                      type="button"
                      className="button button-primary"
                      disabled={busyAction !== null || tracks.length === 0}
                      title={tracks.length === 0 ? 'No sound to caption' : undefined}
                      onClick={() => void handleGenerateCaptions()}
                    >
                      <Sparkles size={13} />{' '}
                      {busyAction === 'whisper' ? 'Transcribing…' : 'Generate'}
                    </button>
                  </div>
                  {(() => {
                    const details = whisperModelDetails(selectedWhisperModel, selectedModelSpec);
                    return (
                      <div className="caption-model-detail">
                        <div className="row-wrap" style={{ gap: 6 }}>
                          <strong style={{ fontSize: 12 }}>{details.title}</strong>
                          <span className="muted" style={{ fontSize: 11 }}>
                            {details.meta}
                          </span>
                        </div>
                        <div className="muted" style={{ fontSize: 11.5 }}>
                          {details.description}
                        </div>
                      </div>
                    );
                  })()}
                  {busyAction === 'whisper-dl' && (
                    <div className="caption-progress-box" role="status" aria-live="polite">
                      <div className="row-between" style={{ fontSize: 12 }}>
                        <span>Downloading captions model…</span>
                        <span className="muted tabular">{whisperDlText ?? 'Starting…'}</span>
                      </div>
                      <div className="caption-progress-track">
                        <div
                          className={`caption-progress-fill ${whisperDlPct === null ? 'is-indeterminate' : ''}`}
                          style={whisperDlPct !== null ? { width: `${whisperDlPct}%` } : undefined}
                        />
                      </div>
                    </div>
                  )}
                  {busyAction === 'whisper' && transcribeProgress && (
                    <div className="caption-progress-box" role="status" aria-live="polite">
                      <div className="row-between" style={{ fontSize: 12 }}>
                        <span>{transcribeProgress.detail}</span>
                        <span className="muted tabular">
                          {transcribeProgress.pct}% · {transcribeProgress.elapsedSec}s
                        </span>
                      </div>
                      <div
                        className="caption-progress-track"
                        role="progressbar"
                        aria-valuemin={0}
                        aria-valuemax={100}
                        aria-valuenow={transcribeProgress.pct}
                      >
                        <div
                          className="caption-progress-fill is-active"
                          style={{ width: `${Math.max(4, transcribeProgress.pct)}%` }}
                        />
                      </div>
                    </div>
                  )}
                </div>

                {tracks.length === 0 && (
                  <div className="muted" style={{ fontSize: 11 }}>
                    Captions need a clip with sound.
                  </div>
                )}

                {selectedEngineUnavailable && (
                  <div className="muted" style={{ fontSize: 11 }}>
                    {selectedEngine === 'parakeet'
                      ? "NVIDIA Parakeet runtime isn't available. Reinstall TruongClips or switch to Whisper."
                      : "Whisper runtime isn't available. Reinstall TruongClips to fix this."}
                  </div>
                )}

                {captions.length === 0 ? (
                  <div className="muted" style={{ fontSize: 12 }}>
                    Click Generate to transcribe speech offline.
                  </div>
                ) : (
                  <div className="stack" style={{ gap: 6 }}>
                    <div className="row-between muted" style={{ fontSize: 11.5 }}>
                      <span>Click a time to jump · auto-saves</span>
                      <span className="tabular">{captions.length} lines</span>
                    </div>
                    <div className="editor-captions-list">
                      {captions.map((seg, i) => (
                        <div key={`${seg.id}-${i}`} className="row" style={{ gap: 6 }}>
                          <button
                            type="button"
                            className="badge tabular"
                            style={{ cursor: 'pointer', flexShrink: 0 }}
                            title="Jump video to this caption"
                            onClick={() => seekTo(seg.start_ms)}
                          >
                            {formatMs(seg.start_ms)}
                          </button>
                          <input
                            type="text"
                            aria-label={`Caption at ${formatMs(seg.start_ms)}`}
                            className="text-input"
                            value={seg.text}
                            onChange={(e) => {
                              const text = e.target.value;
                              setCaptions((prev) =>
                                prev.map((item, idx) =>
                                  idx === i ? { ...item, text, words: undefined } : item,
                                ),
                              );
                            }}
                          />
                          <button
                            type="button"
                            className="icon-button"
                            style={{ width: 26, height: 26, flexShrink: 0 }}
                            title="Remove caption line"
                            aria-label={`Remove caption ${i + 1}`}
                            onClick={() =>
                              setCaptions((prev) => prev.filter((_, idx) => idx !== i))
                            }
                          >
                            <Trash2 size={12} />
                          </button>
                        </div>
                      ))}
                    </div>
                  </div>
                )}
              </div>
            )}
          </div>

          {/* Bookmarks Card */}
          <div className="card">
            <div
              className={`editor-card-header is-collapsible ${collapsedSections.bookmarks ? 'is-collapsed' : ''}`}
              onClick={() => toggleSection('bookmarks')}
            >
              <button
                type="button"
                className="editor-card-toggle"
                aria-expanded={!collapsedSections.bookmarks}
                aria-controls="inspector-section-bookmarks"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleSection('bookmarks');
                }}
              >
                {collapsedSections.bookmarks ? (
                  <ChevronRight size={14} className="editor-card-chevron" />
                ) : (
                  <ChevronDown size={14} className="editor-card-chevron" />
                )}
                <Bookmark size={14} />
                <strong>Bookmarks</strong>
                {bookmarks.length > 0 && (
                  <span className="editor-tab-count">{bookmarks.length}</span>
                )}
              </button>
              {collapsedSections.bookmarks && (
                <span className="editor-card-summary">
                  {bookmarks.length > 0 ? `${bookmarks.length} saved` : 'None'}
                </span>
              )}
            </div>
            {!collapsedSections.bookmarks && (
              <div id="inspector-section-bookmarks" className="card-body stack-md">
                <div className="row" style={{ gap: 6 }}>
                  <input
                    type="text"
                    aria-label="Bookmark note"
                    className="text-input"
                    placeholder={`Add note at ${formatMs(currentMs)}…`}
                    value={bookmarkNote}
                    onChange={(e) => setBookmarkNote(e.target.value)}
                    onKeyDown={(e) => {
                      if (e.key === 'Enter') {
                        e.preventDefault();
                        void handleAddBookmark();
                      }
                    }}
                  />
                  <button type="button" className="button" onClick={() => void handleAddBookmark()}>
                    Add
                  </button>
                </div>
                {bookmarks.length === 0 ? (
                  <div className="muted" style={{ fontSize: 12 }}>
                    No bookmarks yet.
                  </div>
                ) : (
                  <div className="editor-bookmarks-list">
                    {bookmarks.map((bm) => (
                      <div key={bm.id} className="row-between" style={{ padding: '2px 0' }}>
                        <button
                          type="button"
                          className="button button-quiet"
                          onClick={() => seekTo(bm.timestamp_ms)}
                        >
                          <span className="badge tabular">{formatMs(bm.timestamp_ms)}</span>
                          <span>{bm.note}</span>
                        </button>
                        <button
                          type="button"
                          className="icon-button"
                          title="Delete bookmark"
                          aria-label={`Delete bookmark ${bm.note}`}
                          onClick={() => void handleDeleteBookmark(bm.id)}
                        >
                          <Trash2 size={12} />
                        </button>
                      </div>
                    ))}
                  </div>
                )}
              </div>
            )}
          </div>
          {/* Export Card at the Bottom of the Inspector */}
          <div className="card editor-export-card">
            <div
              className={`editor-card-header is-collapsible ${collapsedSections.export ? 'is-collapsed' : ''}`}
              onClick={() => toggleSection('export')}
            >
              <button
                type="button"
                className="editor-card-toggle"
                aria-expanded={!collapsedSections.export}
                aria-controls="inspector-section-export"
                onClick={(e) => {
                  e.stopPropagation();
                  toggleSection('export');
                }}
              >
                {collapsedSections.export ? (
                  <ChevronRight size={14} className="editor-card-chevron" />
                ) : (
                  <ChevronDown size={14} className="editor-card-chevron" />
                )}
                <Download size={14} />
                <strong>Export</strong>
              </button>
              {!trimEndUnbounded && (
                <span className="badge tabular" title="Length of exported clip">
                  Final {formatMs(keptDurationMs)}
                </span>
              )}
            </div>
            {!collapsedSections.export && (
              <div id="inspector-section-export" className="card-body stack-md">
                <div className="export-preset-section">
                  <div className="export-preset-group-label">Video</div>
                  <div className="export-preset-grid is-video">
                    {(
                      [
                        ['original_quality', 'Full Quality', 'MP4'],
                        ['discord10_mb', 'Discord 10 MB', 'Free'],
                        ['discord25_mb', 'Discord 25 MB', 'Nitro Basic'],
                        ['discord50_mb', 'Discord 50 MB', 'Nitro'],
                      ] as Array<[ExportPreset, string, string]>
                    ).map(([id, label, sub]) => (
                      <button
                        key={id}
                        type="button"
                        className={`export-preset-btn ${exportPreset === id ? 'is-selected' : ''}`}
                        aria-pressed={exportPreset === id}
                        onClick={() => setExportPreset(id)}
                      >
                        <span className="export-preset-title">{label}</span>
                        <span className="export-preset-sub">{sub}</span>
                      </button>
                    ))}
                  </div>
                </div>

                <div className="export-preset-section">
                  <div className="export-preset-group-label">Loop &amp; Audio Only</div>
                  <div className="export-preset-grid is-compact">
                    {(
                      [
                        ['gif', 'GIF'],
                        ['animated_webp', 'WebP'],
                        ['audio_mp3', 'MP3'],
                        ['audio_wav', 'WAV'],
                      ] as Array<[ExportPreset, string]>
                    ).map(([id, label]) => {
                      const audioOnly = id === 'audio_mp3' || id === 'audio_wav';
                      const presetDisabled = audioOnly && tracks.length === 0;
                      return (
                        <button
                          key={id}
                          type="button"
                          className={`export-preset-btn is-compact ${exportPreset === id ? 'is-selected' : ''}`}
                          disabled={presetDisabled}
                          title={presetDisabled ? 'Needs sound' : undefined}
                          aria-pressed={exportPreset === id}
                          onClick={() => setExportPreset(id)}
                        >
                          <span className="export-preset-title">{label}</span>
                        </button>
                      );
                    })}
                  </div>
                </div>

                <div className="export-preset-note muted">{exportPresetSummary[exportPreset]}</div>

                <div className="export-options-divider" />

                {(clip.is_hdr || edit.hdr_to_sdr) && (
                  <label className="toggle-row" style={{ marginBottom: 0 }}>
                    <div>
                      <div>Convert HDR to standard color</div>
                      <div className="toggle-description">Looks right on Discord and phones</div>
                    </div>
                    <input
                      type="checkbox"
                      className="toggle-switch"
                      disabled={exportPreset.startsWith('discord')}
                      checked={exportPreset.startsWith('discord') ? clip.is_hdr : edit.hdr_to_sdr}
                      onChange={(e) =>
                        setEdit((prev) => ({ ...prev, hdr_to_sdr: e.target.checked }))
                      }
                    />
                  </label>
                )}

                <label className="toggle-row" style={{ marginBottom: 0 }}>
                  <div>
                    <div>Burn captions into export</div>
                    <div className="toggle-description">
                      {captions.length > 0
                        ? `Draws captions onto the video using ${getCaptionFontOption(activeFontId, customFonts).label}`
                        : 'Generate captions first'}
                    </div>
                  </div>
                  <input
                    type="checkbox"
                    className="toggle-switch"
                    checked={edit.burn_captions}
                    onChange={(e) =>
                      setEdit((prev) => ({ ...prev, burn_captions: e.target.checked }))
                    }
                  />
                </label>

                <div className="stack" style={{ gap: 8 }}>
                  <button
                    type="button"
                    className="button button-primary"
                    disabled={busyAction !== null}
                    onClick={() => void handleExport()}
                  >
                    <Download size={14} /> {busyAction === 'export' ? 'Exporting…' : 'Export Clip'}
                  </button>
                  <button
                    type="button"
                    className="button"
                    disabled={busyAction !== null || !api.isTauriRuntime()}
                    title="Makes a Discord-size copy and puts it on your clipboard"
                    onClick={() => void handleCopyForDiscord()}
                  >
                    <Copy size={14} /> {busyAction === 'discord' ? 'Copying…' : 'Copy for Discord'}
                  </button>
                  {retryCopy?.id === clip.id && (
                    <button
                      type="button"
                      className="button"
                      disabled={busyAction !== null}
                      title={retryCopy.file}
                      onClick={() => {
                        setBusyAction('clipboard');
                        void copyDiscordFile(clip.id, retryCopy.file).finally(() =>
                          setBusyAction(null),
                        );
                      }}
                    >
                      <Copy size={14} /> Retry clipboard copy
                    </button>
                  )}
                  {clipExport.running && (
                    <button
                      type="button"
                      className="button"
                      disabled={clipExport.stopping}
                      onClick={() => void clipExport.cancel()}
                    >
                      <X size={14} /> {clipExport.stopping ? 'Canceling…' : 'Cancel export'}
                    </button>
                  )}
                </div>
              </div>
            )}
          </div>
        </div>
      </div>

      {/* Confirmation dialog for atomic in-place original replacement */}
      {confirmReplace && (
        <div
          className="modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-labelledby="replace-modal-title"
        >
          <div className="panel confirm-dialog">
            <h3 id="replace-modal-title">Trim the original file?</h3>
            <p>
              Trims the file to {formatMs(trimStart)} through{' '}
              {trimEndUnbounded ? 'the end' : formatMs(trimEnd)}.
              {(config?.export.smart_cut_default ?? true)
                ? ' Smart Cut re-encodes the video as H.264.'
                : ' The start may move to a nearby keyframe.'}
              {normalizedEdit.middle_cuts.length > 0 &&
                ' The marked sections inside this range will also be deleted.'}{' '}
              You can&apos;t undo this. Use Export to keep the full clip.
            </p>
            <div className="confirm-actions">
              <button
                type="button"
                className="button"
                autoFocus
                onClick={() => setConfirmReplace(false)}
              >
                Cancel
              </button>
              <button
                type="button"
                className="button button-danger"
                onClick={() => void handleReplaceOriginal()}
              >
                Trim Original File
              </button>
            </div>
          </div>
        </div>
      )}
    </div>
  );
};
