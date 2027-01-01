import { PlaybackStats } from '../lib/playbackStats';
import { PlaybackDetails } from './PlaybackDetails';
import { useClipMedia, afterPlaybackSettles } from '../lib/playback';
import { openActionMenu, type ContextMenuItem } from './ContextMenu';
import { Ellipsis } from 'lucide-react';
import { CropControls, CropOverlay } from './CropControls';
import { FacecamControls, FacecamLayer, useCameraSource } from './Facecam';
import {
  cameraTrack,
  canvasSize,
  cropBox,
  cropPresets,
  customCrop,
  defaultCamera,
  fitPicture,
  pictureStyle,
} from '../lib/framing';
import {
  parseClipTracks,
  defaultEdit,
  restoreEdit,
  editRangeIssue,
  MAX_RANGES,
} from '../lib/clipEdit';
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
  Volume2,
  VolumeX,
  X,
} from 'lucide-react';
import * as api from '../lib/tauri';
import { discardDraft, readDraft, waitForWrites } from '../lib/editDrafts';
import { useEditAutosave } from '../lib/useEditAutosave';
import { discordPreset, discordSize, hasExcludedSpeech, sourceAudio } from '../lib/shareOptions';
import {
  copyPreparedFile,
  preparedFileChanged,
  type PreparedFile,
  useClipExport,
} from '../lib/useClipExport';
import { useMultiTrackAudioPreview } from '../lib/audioPreview';
import {
  CAPTION_FONTS,
  CAPTION_STYLES,
  ensureCustomCaptionFontLoaded,
  forgetCustomCaptionFont,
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
  const family = engineForModelId(m.id) === 'parakeet' ? 'Parakeet' : 'Whisper';
  return family + ' · ' + (friendly[m.id] ?? m.label);
}

const captionTrackPref = 'truongclips.captionTrack';
function captionTrack(tracks: ClipTrackMeta[]) {
  let role: string | null = null;
  try {
    role = localStorage.getItem(captionTrackPref);
  } catch {
    /* optional */
  }
  return (
    (
      tracks.find((t) => t.role === role) ??
      tracks.find((t) => t.role === 'mic') ??
      tracks.find((t) => t.role === 'voice') ??
      tracks[0]
    )?.index ?? 0
  );
}

function fileBasename(filePath: string): string {
  const parts = filePath.split(/[\\/]/);
  return parts[parts.length - 1] || filePath;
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

type InspectorSectionKey = 'audio' | 'crop' | 'facecam' | 'captions' | 'bookmarks' | 'export';

const INSPECTOR_COLLAPSED_STORAGE_KEY = 'truongclips.editor.collapsed.v1';
const DEFAULT_COLLAPSED_SECTIONS: Record<InspectorSectionKey, boolean> = {
  audio: false,
  crop: false,
  facecam: false,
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
      facecam: Boolean(parsed.facecam),
      captions: Boolean(parsed.captions),
      bookmarks: Boolean(parsed.bookmarks),
      export: Boolean(parsed.export),
    };
  } catch {
    return { ...DEFAULT_COLLAPSED_SECTIONS };
  }
}

const NO_STEMS: AudioPreviewStem[] = [];
const NO_PEAKS: number[] = [];

export const EditorView: React.FC = React.memo(function EditorView() {
  const key = useStudioStore((s) => {
    const clip = s.clips.find((c) => c.id === s.selectedClipId);
    return JSON.stringify([s.selectedClipId, clip?.file_path, clip?.file_size_bytes]);
  });
  return <SelectedEditor key={key} />;
});

const SelectedEditor: React.FC = React.memo(function SelectedEditor() {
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
      pushToast: s.pushToast,
    })),
  );

  const clip = useMemo(
    () => clips.find((c) => c.id === selectedClipId && c.deleted_at == null) ?? null,
    [clips, selectedClipId],
  );
  const clipId = clip?.id ?? null;
  const clipDurationMs = clip?.duration_ms ?? 0;
  const clipTracksJson = clip?.tracks_json;
  const clipSizeBytes = clip?.file_size_bytes ?? 0;

  const tracks = useMemo<ClipTrackMeta[]>(() => parseClipTracks(clipTracksJson), [clipTracksJson]);

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const stats = useMemo(() => new PlaybackStats(clip?.fps ?? 0), [clip?.fps]);
  const progressRef = useRef<((ms: number) => void) | null>(null);
  const fullscreenControlRef = useRef<(() => void) | null>(null);
  const [isPlaying, setIsPlaying] = useState(false);
  const [playerMuted, setPlayerMuted] = useState(() => loadPreviewMuted());
  const [playerVolume, setPlayerVolume] = useState(() => loadPreviewVolume());
  const [showCaptions, setShowCaptions] = useState(true);
  const activeClipIdRef = useRef<string | null>(clipId);
  activeClipIdRef.current = clipId;
  const [currentMs, setCurrentMs] = useState(0);
  const [mediaDurationMs, setMediaDurationMs] = useState(0);
  const [playbackRetry, setPlaybackRetry] = useState(0);
  const [mediaVersion, setMediaVersion] = useState(0);
  const [videoSuspended, setVideoSuspended] = useState(false);
  const media = useClipMedia(videoSuspended ? null : clip, 'editor', mediaVersion);
  const [playbackError, setPlaybackError] = useState<string | null>(null);
  const autoRetryCountRef = useRef(0);
  const pendingResumeRef = useRef<{ clipId: string; seconds: number; play: boolean } | null>(null);
  const [abLoop, setAbLoop] = useState(false);
  const [confirmReplace, setConfirmReplace] = useState(false);
  const [edit, setEdit] = useState<ClipEditPayload>(() => defaultEdit(clipDurationMs, tracks));
  const [adjusting, setAdjusting] = useState(false);
  const [positioning, setPositioning] = useState(false);
  const editCamera = (enabled: boolean) => {
    if (enabled) {
      setAdjusting(false);
      focusFraming('facecam');
    }
    setPositioning(enabled);
  };
  const [ratio, setRatio] = useState(0);
  const track = useMemo(() => cameraTrack(clip?.health_json), [clip?.health_json]);
  const [bookmarks, setBookmarks] = useState<BookmarkRecord[]>([]);
  const [bookmarkNote, setBookmarkNote] = useState('');
  const [captions, setCaptions] = useState<CaptionSegment[]>([]);
  const [replacement, setReplacement] = useState<CaptionSegment[] | null>(null);
  const [previousCaptions, setPreviousCaptions] = useState<CaptionSegment[] | null>(null);
  const [captionNotice, setCaptionNotice] = useState('');
  const [captionReadError, setCaptionReadError] = useState(false);
  const captionRequest = useRef<{ id: string; canceled: boolean } | null>(null);
  const [cancelingCaptions, setCancelingCaptions] = useState(false);
  const modelWrites = useRef(Promise.resolve());

  useEffect(
    () => () => {
      const job = captionRequest.current;
      if (job) {
        job.canceled = true;
        void api.cancelCaptions(job.id).catch(() => {});
      }
    },
    [clipId],
  );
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
  const [audioPreview, setAudioPreview] = useState<{
    key: string;
    peaks: number[];
    stems: AudioPreviewStem[] | null;
  } | null>(null);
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

  function focusFraming(section: 'crop' | 'facecam') {
    setCollapsedSections((prev) => (prev[section] ? { ...prev, [section]: false } : prev));
    window.requestAnimationFrame(() => {
      document
        .getElementById(section === 'crop' ? 'inspector-section-crop' : 'inspector-facecam')
        ?.parentElement?.scrollIntoView?.({ block: 'nearest' });
    });
  }
  const toggleSection = (section: InspectorSectionKey) => {
    if (section === 'crop') setAdjusting(false);
    if (section === 'facecam') setPositioning(false);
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
  const [retryCopy, setRetryCopy] = useState<{
    id: string;
    file: PreparedFile;
    edit: ClipEditPayload;
    captions: CaptionSegment[];
  } | null>(null);
  const copyDiscordFile = async (id: string, file: PreparedFile, revision?: number | null) => {
    try {
      if (!(await copyPreparedFile(file, revision))) {
        setRetryCopy({ id, file, edit, captions });
        pushToast(
          'info',
          'Clipboard changed while exporting. Click Retry clipboard copy to replace it.',
        );
        return;
      }
      setRetryCopy(null);
      pushToast('success', 'Copied. Paste it into Discord.');
    } catch (error) {
      if (preparedFileChanged(error)) {
        setRetryCopy(null);
        pushToast(
          'error',
          'The export has changed or is missing. Copy for Discord again to prepare a new file.',
        );
        return;
      }
      setRetryCopy({ id, file, edit, captions });
      pushToast(
        'info',
        'Clipboard unavailable. Retry copying without exporting again. File saved to ' + file.path,
      );
    }
  };
  const [busyAction, setBusyAction] = useState<string | null>(null);
  const [syncDrafts, setSyncDrafts] = useState<Record<number, string>>({});
  // Tracks which clipId has finished loading from SQLite and committed to React state,
  // so auto-save / unmount flush can never overwrite DB rows with pre-hydration empty defaults.
  const [hydratedKey, setHydratedKey] = useState<string | null>(null);
  const [unreadableEdit, setUnreadableEdit] = useState<string | null>(null);
  const [badDraft, setBadDraft] = useState(false);
  const revision = media.ticket?.revision;
  const editKey = JSON.stringify([clipId, revision, mediaVersion]);
  const ready = !!clipId && hydratedKey === editKey && (!api.isTauriRuntime() || !!media.ticket);
  const layer = useCameraSource(clip, track, ready && !!edit.facecam?.visible);
  // JSON of the edit/captions as last loaded or saved, used to detect unsaved changes
  const savedEditJsonRef = useRef('');
  const savedCaptionsJsonRef = useRef('[]');

  // Reset auto-retry budget when switching to a different clip
  useEffect(() => {
    autoRetryCountRef.current = 0;
    pendingResumeRef.current = null;
    setIsPlaying(false);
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

  // A retry replaces only the video element. It must not reload the user's
  // draft, lose pending edits or start another scan of a large file.
  const mediaKey = JSON.stringify([
    clipId,
    clip?.file_path,
    clipSizeBytes,
    clipDurationMs,
    mediaVersion,
  ]);
  const videoMountKey = mediaKey + '-' + playbackRetry;
  const single = tracks.length === 1 ? edit.tracks[0] : undefined;
  // Plain single-track clips use the video clock. Only build their mixer
  // input when native volume and mute cannot represent the requested edit.
  const mixSingle =
    !!single && (single.volume > 1 || !!single.sync_offset_ms || single.spot_mutes.length > 0);
  const previewKey = mediaKey + '-' + (media.ticket?.token ?? '') + (mixSingle ? '-single' : '');
  const preview = audioPreview?.key === previewKey ? audioPreview : null;
  const waitForEdit = tracks.length === 1 && !ready;
  const unknownAudio =
    !tracks.length && (!clipDurationMs || !/^\s*\[\s*\]\s*$/.test(clipTracksJson ?? ''));
  const sound = sourceAudio(edit, tracks);
  const needsMixer = ready && (tracks.length > 1 || mixSingle) && sound === null;
  const audioTicket =
    !videoSuspended && !waitForEdit && (tracks.length > 0 || unknownAudio)
      ? media.ticket
      : undefined;
  const startAudio = useRef<(() => void) | null>(null);
  useEffect(() => {
    if (!clipId || !audioTicket) return;
    const requestId = crypto.getRandomValues(new Uint32Array(4)).join('-');
    let cancelled = false;
    let pending = false;
    const run = () => {
      if (cancelled || startAudio.current !== run) return;
      startAudio.current = null;
      pending = true;
      void api
        .prepareAudioPreviewTracks(
          clipId,
          (peaks) => {
            if (!cancelled) {
              setAudioPreview((prev) => ({
                key: previewKey,
                peaks,
                stems: prev?.key === previewKey ? prev.stems : null,
              }));
            }
          },
          requestId,
          mixSingle,
          audioTicket.token,
        )
        .catch(() => [])
        .then((stems) => {
          pending = false;
          if (!cancelled) {
            setAudioPreview((prev) => ({
              key: previewKey,
              peaks: prev?.key === previewKey ? prev.peaks : (audioTicket.peaks ?? []),
              stems,
            }));
          }
        });
    };
    startAudio.current = run;
    return () => {
      cancelled = true;
      startAudio.current = null;
      if (pending) void api.cancelAudioPreview(requestId).catch(() => {});
    };
  }, [clipId, previewKey, audioTicket, mixSingle]);

  // A pending scan follows the current decoder. A running scan belongs to
  // the clip and must survive a decoder retry without a second disk pass.
  useEffect(() => {
    const run = startAudio.current;
    if (!audioTicket || !run || (!needsMixer && audioTicket.peaks)) return;
    const video = videoRef.current;
    if (needsMixer || audioTicket.compact_audio || !video) queueMicrotask(run);
    else
      return afterPlaybackSettles(
        video,
        run,
        !media.streamed ? 'direct' : audioTicket.shared_audio_reads ? 'shared' : 'stream',
      );
  }, [audioTicket, needsMixer, previewKey, videoMountKey, media.streamed]);
  const { active: mixerReady } = useMultiTrackAudioPreview({
    videoRef,
    stems: preview?.stems ?? NO_STEMS,
    tracks: edit.tracks,
    ducking: edit.ducking,
    masterVolume: playerVolume,
    masterMuted: playerMuted,
    mountKey: videoMountKey,
    suspended: !needsMixer || videoSuspended,
  });

  // Never play an unedited microphone or voice chat while the saved mix is
  // loading. The embedded mix has its own synchronized playback clock.
  const silent = !ready || needsMixer || (sound === 'silent' && !unknownAudio) || playerMuted;
  const gain = Math.min(1, Math.max(0, (single?.volume ?? 1) * playerVolume));
  React.useLayoutEffect(() => {
    const video = videoRef.current;
    if (!video) return;
    video.muted = silent;
    video.volume = gain;
  }, [videoMountKey, videoSuspended, silent, gain]);

  // Hydrate only after the source revision is known. Reloading a decoder
  // must never overwrite an in-progress edit with database defaults.
  useEffect(() => {
    if (!clipId || (api.isTauriRuntime() && !revision)) return;
    let cancelled = false;
    const parsedTracks = parseClipTracks(clipTracksJson);
    const base = defaultEdit(clipDurationMs, parsedTracks);
    if (track) base.facecam = { ...defaultCamera };
    setPositioning(false);
    setAdjusting(false);
    setRatio(0);
    setHydratedKey(null);
    setUnreadableEdit(null);
    setBadDraft(false);
    setEdit(base);
    savedEditJsonRef.current = JSON.stringify(base);
    savedCaptionsJsonRef.current = '[]';
    setSyncDrafts({});
    setCurrentMs(0);
    setMediaDurationMs(0);
    setBookmarks([]);
    setCaptions([]);
    setReplacement(null);
    setPreviousCaptions(null);
    setCaptionReadError(false);
    setCaptionNotice('');
    setWhisperTrackIdx(captionTrack(parsedTracks));

    if (!api.isTauriRuntime()) {
      setHydratedKey(editKey);
      return;
    }

    void Promise.resolve(waitForWrites(clipId))
      .then(() =>
        Promise.all([
          api.getClipEdit(clipId).catch(() => undefined),
          api.listBookmarks(clipId).catch(() => []),
          api.getTranscript(clipId).catch(() => undefined),
        ]),
      )
      .then(([savedEdit, bms, tr]) => {
        if (cancelled) return;
        // A missing or malformed edit can hide mutes, cuts or the camera's
        // visibility. Keep the draft unhydrated until it can be read safely.
        if (savedEdit === undefined) {
          setUnreadableEdit(clipId);
          return;
        }
        if (savedEdit) {
          try {
            const loadedEdit = restoreEdit(savedEdit, parsedTracks, base, true);
            savedEditJsonRef.current = JSON.stringify(loadedEdit);
            setEdit(loadedEdit);
          } catch {
            setUnreadableEdit(clipId);
            return;
          }
        }
        setBookmarks(Array.isArray(bms) ? bms : []);
        let captionReadOk = tr !== undefined;
        if (!captionReadOk) setCaptionReadError(true);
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
            if (!Array.isArray(parsedCaps) || parsedCaps.length !== loadedCaps.length)
              throw new Error('Invalid transcript');
            savedCaptionsJsonRef.current = JSON.stringify(loadedCaps);
            setCaptions(loadedCaps);
          } catch {
            captionReadOk = false;
            setCaptionReadError(true);
            setCaptions([]);
          }
        } else {
          savedCaptionsJsonRef.current = '[]';
          setCaptions([]);
        }
        try {
          const draft = revision ? readDraft(clipId, revision) : undefined;
          if (draft?.edit) {
            const value = draft.edit;
            setEdit(
              restoreEdit(
                {
                  clip_id: clipId,
                  trim_start_ms: value.trim_start_ms,
                  trim_end_ms: value.trim_end_ms,
                  middle_cuts_json: JSON.stringify(value.middle_cuts),
                  track_settings_json: JSON.stringify(value),
                  crop_json: JSON.stringify(value.crop),
                  updated_at: 0,
                },
                parsedTracks,
                base,
                true,
              ),
            );
          }
          if (draft?.captions) {
            if (!captionReadOk) throw new Error('Cannot merge a draft without saved captions.');
            setCaptions(draft.captions);
          }
          if (draft) pushToast('info', 'Recovered your unsaved changes.');
        } catch {
          setBadDraft(true);
          return;
        }
        setHydratedKey(editKey);
      });

    return () => {
      cancelled = true;
    };
    // Track metadata and the camera description are immutable within a revision.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [clipId, mediaVersion, revision, editKey]);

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
  const trimEnd = Math.min(clipDurationMs || knownDurationMs || maxDurationMs, rawTrimEnd);
  const trimStart = Math.max(0, edit.trim_start_ms);
  const trimEndUnbounded = knownDurationMs === 0 && edit.trim_end_ms === null;

  const autosave = useEditAutosave({
    clipId,
    revision: ready ? revision : undefined,
    edit,
    trimStart,
    trimEnd: trimEndUnbounded ? null : trimEnd,
    captions,
    captionReadError,
    savedEdit: savedEditJsonRef,
    savedCaptions: savedCaptionsJsonRef,
  });
  const { status: saveStatus, blocked, stay } = autosave;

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
      if (blocked) {
        if (e.key === 'Escape') stay();
        return;
      }
      if (!ready) return;
      if (confirmReplace) {
        if (e.key === 'Escape') {
          e.preventDefault();
          setConfirmReplace(false);
        }
        return;
      }
      const target = e.target instanceof HTMLElement ? e.target : null;
      if (
        target?.closest('[data-framing],dialog,[role="slider"]') ||
        isTextEntryTarget(target) ||
        (target?.matches('input[type="range"]') && e.key.startsWith('Arrow'))
      ) {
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
  }, [clipId, knownDurationMs, maxDurationMs, confirmReplace, blocked, stay, ready]);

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

  if (!clip || media.error) {
    return (
      <div className="view-content">
        <div className="empty-state" role={selectedClipId ? 'alert' : undefined}>
          <Scissors size={28} />
          <div className="empty-state-title">
            {selectedClipId ? 'Clip unavailable' : 'Select a clip to edit'}
          </div>
          <div className="empty-state-description">
            {media.error ??
              (selectedClipId
                ? 'Check the drive or look in Trash.'
                : 'Pick a clip in Clips to trim it, crop it or export it.')}
          </div>
          <div className="row" style={{ marginTop: 14, gap: 8 }}>
            <button type="button" className="button" onClick={() => setActiveView('library')}>
              Back to Clips
            </button>
            {selectedClipId && (
              <button
                type="button"
                className="button button-primary"
                onClick={async () => {
                  await refreshLibrary();
                  setMediaVersion((v) => v + 1);
                }}
              >
                Retry
              </button>
            )}
          </div>
        </div>
      </div>
    );
  }

  if (badDraft && revision) {
    return (
      <div className="empty-state" role="alert">
        <div className="empty-state-title">Couldn’t recover this draft</div>
        <p>Your last saved changes are still in place.</p>
        <div className="row" style={{ gap: 8 }}>
          <button className="button" onClick={() => setActiveView('library')}>
            Back to Clips
          </button>
          <button className="button" onClick={() => setMediaVersion((v) => v + 1)}>
            Retry
          </button>
          <button
            className="button button-danger"
            onClick={() => {
              discardDraft(clip.id, revision);
              setMediaVersion((v) => v + 1);
            }}
          >
            Discard draft
          </button>
        </div>
      </div>
    );
  }

  if (unreadableEdit === clip.id) {
    return (
      <div className="empty-state" role="alert">
        <div className="empty-state-title">Couldn’t load your edits</div>
        <div className="empty-state-description">Your saved changes are still in place.</div>
        <div className="row" style={{ marginTop: 14, gap: 8 }}>
          <button type="button" className="button" onClick={() => setActiveView('library')}>
            Back to Clips
          </button>
          <button
            type="button"
            className="button button-primary"
            onClick={() => setMediaVersion((v) => v + 1)}
          >
            Retry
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

  const handleTimeUpdate = (frameMs?: number) => {
    const v = videoRef.current;
    if (!v || v.seeking || v.dataset.scrubbing) return;
    const ms = frameMs ?? Math.round(v.currentTime * 1000);
    progressRef.current?.(ms);
    if (frameMs === undefined) setCurrentMs(ms);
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
    burn_captions: edit.burn_captions && captions.some((s) => !!s.text.trim()),
    trim_start_ms: trimStart,
    trim_end_ms: trimEndUnbounded ? null : trimEnd,
  };

  const outputIssue =
    editRangeIssue(normalizedEdit) ??
    (!trimEndUnbounded && keptDurationMs < 200
      ? 'Leave at least 0.2 seconds after trimming and cutting.'
      : null);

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
    if (edit.middle_cuts.length >= MAX_RANGES) {
      pushToast('info', 'A clip can have up to 64 cuts. Remove one to add another.');
      return;
    }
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
    setCaptionNotice('');
    if (!api.isTauriRuntime()) return;
    // Save just the editor preference. Never reconfigure voice or hotkeys here.
    useStudioStore.setState((s) =>
      s.config ? { config: { ...s.config, ai: { ...s.config.ai, whisper_model: modelId } } } : {},
    );
    modelWrites.current = modelWrites.current
      .then(async () => {
        await api.setCaptionModel(modelId);
      })
      .catch((e) => pushToast('error', String(e)));
  };

  const allCaptionModels = whisperModels.length > 0 ? whisperModels : FALLBACK_CAPTION_MODELS;
  const selectedEngine = engineForModelId(selectedWhisperModel);
  const captionBusy = busyAction === 'whisper' || busyAction === 'whisper-dl';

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
      await api.grabFrame(clip.id, currentMs, out, revision);
      pushToast('success', 'Frame saved.');
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setBusyAction(null);
    }
  };

  const handleSetCoverFrame = async () => {
    try {
      if (!(await api.setCoverFrame(clip.id, currentMs, revision)))
        throw new Error('Clip unavailable.');
      pushToast('success', 'Thumbnail updated.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleReplaceOriginal = async () => {
    setConfirmReplace(false);
    if (!ready || outputIssue || busyAction !== null) return;
    if (!(await autosave.flush())) return;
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
        revision,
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
    if (!ready || outputIssue || busyAction !== null) return;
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
      const revision = exportPreset.startsWith('discord')
        ? await api.clipboardRevision().catch(() => null)
        : null;
      startedExport = true;
      if (!(await autosave.flush())) throw new Error('Save your changes before exporting.');
      const file = await clipExport.run(clip.id, exportPreset, out, normalizedEdit, {
        durationMs: keptDurationMs,
        sourceRevision: media.ticket?.revision,
      });
      if (exportPreset.startsWith('discord')) {
        await copyDiscordFile(clip.id, file, revision);
      } else {
        pushToast('success', 'Export done.');
      }
    } catch (err) {
      if (String(err) === 'Canceled.') pushToast('info', 'Export canceled.');
      else pushToast('error', `Export failed. ${String(err)}`);
    } finally {
      setBusyAction(null);
      if (startedExport) void useStudioStore.getState().refreshExports();
    }
  };

  // Exports at Discord's size and puts the file on the clipboard, ready to paste into a chat.
  const handleCopyForDiscord = async () => {
    if (!ready || outputIssue || busyAction !== null) return;
    const preset: ExportPreset = exportPreset.startsWith('discord')
      ? exportPreset
      : discordPreset(discordSize(config?.export.discord_default_target_mb));
    setBusyAction('discord');
    let startedExport = false;
    try {
      const revision = await api.clipboardRevision().catch(() => null);
      const out = await api.discordCopyPath(clip.game_name);
      startedExport = true;
      if (!(await autosave.flush())) throw new Error('Save your changes before exporting.');
      const file = await clipExport.run(clip.id, preset, out, normalizedEdit, {
        durationMs: keptDurationMs,
        sourceRevision: media.ticket?.revision,
      });
      await copyDiscordFile(clip.id, file, revision);
    } catch (err) {
      if (String(err) === 'Canceled.') pushToast('info', 'Discord copy canceled.');
      else pushToast('error', `Couldn't copy for Discord. ${String(err)}`);
    } finally {
      setBusyAction(null);
      if (startedExport) void useStudioStore.getState().refreshExports();
    }
  };

  const cancelCaptions = () => {
    const request = captionRequest.current;
    if (!request) return;
    request.canceled = true;
    setCancelingCaptions(true);
    void api.cancelCaptions(request.id).catch(() => {});
  };

  const handleGenerateCaptions = async () => {
    if (
      busyAction ||
      captionRequest.current ||
      !ready ||
      !selectedModelSpec ||
      captionReadError ||
      selectedEngineUnavailable
    )
      return;
    const target = clip.id;
    const request = { id: crypto.getRandomValues(new Uint32Array(4)).join('-'), canceled: false };
    captionRequest.current = request;
    setCancelingCaptions(false);
    setCaptionNotice('');
    const stale = () => request.canceled || activeClipIdRef.current !== target;
    try {
      if (!selectedModelSpec.installed) {
        setBusyAction('whisper-dl');
        setWhisperDlText('0%');
        setWhisperDlPct(0);
        await api.downloadWhisperModel(selectedWhisperModel, request.id);
        await refreshWhisperModels();
        if (stale()) return;
      }
      setBusyAction('whisper');
      setTranscribeProgress({
        stage: 'extracting',
        pct: 4,
        detail: 'Preparing audio…',
        startedAt: Date.now(),
        elapsedSec: 0,
      });
      const lines = await api.generateCaptions(
        target,
        whisperTrackIdx,
        selectedWhisperModel,
        request.id,
        revision,
      );
      if (stale()) return;
      if (!lines.some((s) => s.text.trim())) {
        setCaptionNotice(
          tracks.length > 1 ? 'No speech found. Try another track.' : 'No speech found.',
        );
      } else if (captions.length) {
        setReplacement(lines);
      } else {
        setCaptions(lines);
        setShowCaptions(true);
      }
    } catch (err) {
      if (!stale()) pushToast('error', String(err));
    } finally {
      if (captionRequest.current === request) {
        captionRequest.current = null;
        setBusyAction(null);
        setCancelingCaptions(false);
        setTranscribeProgress(null);
        setWhisperDlText(null);
        setWhisperDlPct(null);
      }
    }
  };

  const updateTrack = (idx: number, patch: Partial<TrackEditSettings>) => {
    const before = edit.tracks.find((t) => t.track_index === idx);
    if (
      patch.spot_mutes &&
      patch.spot_mutes.length > MAX_RANGES &&
      patch.spot_mutes.length > (before?.spot_mutes.length ?? 0)
    ) {
      pushToast('info', 'A track can have up to 64 muted sections. Remove one to add another.');
      return;
    }
    const excludesAudio =
      patch.muted ||
      patch.volume === 0 ||
      (patch.spot_mutes?.length ?? 0) > (before?.spot_mutes.length ?? 0);
    // Captions may be from this source. Keep the transcript editable,
    // but require a fresh opt-in before sharing its text with muted audio.
    if (excludesAudio && edit.burn_captions && captions.length) {
      pushToast('info', 'Captions excluded from export after muting audio.');
    }
    setEdit((prev) => ({
      ...prev,
      burn_captions: excludesAudio ? false : prev.burn_captions,
      tracks: prev.tracks.map((t) => (t.track_index === idx ? { ...t, ...patch } : t)),
    }));
  };

  const canDuck =
    edit.ducking.enabled ||
    (tracks.some((t) => t.role === 'game') &&
      tracks.some((t) => t.role === 'mic' || t.role === 'voice'));
  function clipActions(button: HTMLElement) {
    const items: ContextMenuItem[] = [
      {
        label: 'Save Frame',
        icon: <Camera size={14} />,
        disabled: !ready || busyAction !== null,
        run: handleGrabFrame,
      },
      {
        label: 'Set thumbnail',
        icon: <ImageIcon size={14} />,
        disabled: !ready || busyAction !== null,
        run: handleSetCoverFrame,
      },
    ];
    if (api.isTauriRuntime())
      items.push({
        label: 'Open file location',
        icon: <FolderOpen size={14} />,
        run: handleRevealFile,
      });
    if (!track)
      items.push({
        label: 'Trim File',
        icon: <Scissors size={14} />,
        disabled: !ready || !!outputIssue || busyAction !== null,
        run: () => setConfirmReplace(true),
      });
    openActionMenu(button, items);
  }

  const isVerticalClip = clip.height > clip.width && clip.width > 0;
  const displayResP = isVerticalClip ? clip.width : clip.height;
  const sourceSize = canvasSize(clip.width, clip.height);
  const box = cropBox(edit.crop, sourceSize);
  const cropping = edit.crop.preset === 'custom' && adjusting;
  const picture = fitPicture(cropping ? sourceSize : box);
  const stageStyle: React.CSSProperties = {
    position: 'relative',
    background: 'var(--surface-stage)',
    ...picture,
    overflow: 'hidden',
  };
  const cameraOn = !!(ready && track && edit.facecam?.visible);
  const usesSdr = exportPreset.startsWith('discord') || cameraOn;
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
              pendingResumeRef.current = {
                clipId: clip.id,
                seconds: currentMs / 1000,
                play: false,
              };
              setPlaybackError(null);
              setPlaybackRetry((v) => v + 1);
            }}
          >
            <RotateCcw size={13} /> Retry Playback
          </button>
        </div>
      )}
      {!videoSuspended && !playbackError && cropping && (
        <CropOverlay
          source={sourceSize}
          box={box}
          ratio={ratio}
          onCommit={(b) => setEdit((prev) => ({ ...prev, crop: customCrop(b, sourceSize) }))}
          onDone={() => setAdjusting(false)}
        />
      )}
      {!videoSuspended &&
        !playbackError &&
        !cropping &&
        track &&
        edit.facecam?.visible &&
        layer.url && (
          <FacecamLayer
            key={track.id}
            size={box}
            editing={positioning}
            onEdit={editCamera}
            source={videoRef}
            track={track}
            url={layer.url}
            value={edit.facecam}
            onError={layer.onError}

            onChange={(facecam) => {
              if (!positioning) editCamera(true);
              setEdit((prev) => ({ ...prev, facecam }));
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
  };

  const handleMasterChangeVolume = (next: number) => {
    const clamped = Math.max(0, Math.min(1, next));
    const nextMuted = clamped === 0;
    setPlayerVolume(clamped);
    setPlayerMuted(nextMuted);
    savePreviewVolume(clamped);
    savePreviewMuted(nextMuted);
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
  const fontDropdownOptions: Array<readonly [CaptionFontId | 'import', string]> = [
    ...CAPTION_FONTS.map((f) => [f.id as CaptionFontId, f.label] as const),
    ...customFonts.map((f) => [f.id as CaptionFontId, f.family] as const),
    ['import', 'Import font…'],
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
              <PlaybackDetails
                video={videoRef}
                stats={stats}
                label={`${displayResP}p · ${Math.round(clip.fps)} fps`}
              />
              {isVerticalClip && <span className="badge">Vertical</span>}
              {clip.is_hdr && <span className="badge badge-info">HDR</span>}
            </div>
            <div className="editor-file-row">
              <span className="editor-filename mono muted" title={clip.file_path}>
                {fileBasename(clip.file_path)}
              </span>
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
            aria-haspopup="menu"
            onClick={(e) => clipActions(e.currentTarget)}
          >
            <Ellipsis size={15} /> Clip options
          </button>
          {saveStatus === 'error' ? (
            <button type="button" className="button button-danger" onClick={autosave.retry}>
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
      <div
        className="editor-studio-split"
        inert={!ready || !!blocked || confirmReplace}
        aria-busy={!ready}
      >
        <div className="editor-preview-pane">
          <div className="card editor-monitor-card">
            {cropping && (
              <div className="frame-toolbar" data-framing="tools">
                <span>
                  <Crop size={14} /> Crop{' '}
                  <b className="tabular">
                    {box.width} × {box.height}
                  </b>
                </span>
                <button type="button" className="button" onClick={() => setAdjusting(false)}>
                  Done
                </button>
              </div>
            )}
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
                  crossOrigin="anonymous"
                  src={media.url}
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
                    const resume = pendingResumeRef.current;
                    pendingResumeRef.current = null;
                    if (resume?.clipId === clip.id && !e.currentTarget.dataset.scrubbing) {
                      if (
                        Number.isFinite(dur) &&
                        dur > 0 &&
                        resume.seconds > 0 &&
                        resume.seconds < dur
                      ) {
                        e.currentTarget.currentTime = resume.seconds;
                      }
                      if (resume.play) {
                        const video = e.currentTarget;
                        void video.play().catch(() => {
                          if (videoRef.current === video) setIsPlaying(false);
                        });
                      }
                    }
                  }}
                  onTimeUpdate={() => handleTimeUpdate()}
                  onSeeked={() => handleTimeUpdate()}
                  onFrameTime={handleTimeUpdate}
                  diagnostics={stats}
                  onEnded={() => {
                    setIsPlaying(false);
                    handleEnded();
                  }}
                  onError={(e) => {
                    const code = e.currentTarget.error?.code;
                    if (code === 1) return;
                    setIsPlaying(false);
                    const fallback = media.fallback();
                    if (fallback || ((code === 2 || code === 3) && autoRetryCountRef.current < 1)) {
                      autoRetryCountRef.current += 1;
                      pendingResumeRef.current = {
                        clipId: clip.id,
                        seconds: e.currentTarget.currentTime || currentMs / 1000,
                        play: isPlaying || !e.currentTarget.paused,
                      };
                      setPlaybackRetry((v) => v + 1);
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
                  stageStyle={stageStyle}
                  pictureStyle={picture}
                  style={
                    cropping || edit.crop.preset === 'none'
                      ? undefined
                      : pictureStyle(box, sourceSize)
                  }
                  overlay={stageOverlays}
                />
              ) : (
                <div style={stageStyle}>{stageOverlays}</div>
              )}
            </div>
          </div>

          <div className="card editor-timeline-card">
            <div className="card-body" style={{ padding: '10px 14px' }}>
              <TimelineEditor
                key={mediaKey}
                videoRef={videoRef}
                progressRef={progressRef}
                fps={clip.fps}
                onScrubComplete={(ms) => {
                  // A release before loadedmetadata supersedes the retry position.
                  pendingResumeRef.current = null;
                  setCurrentMs(ms);
                }}
                durationMs={maxDurationMs}
                currentMs={currentMs}
                trimStartMs={trimStart}
                trimEndMs={trimEnd}
                trimEndUnbounded={trimEndUnbounded}
                middleCuts={edit.middle_cuts}
                bookmarks={bookmarks}
                waveform={preview?.peaks ?? media.ticket?.peaks ?? NO_PEAKS}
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
        <div className="editor-inspector">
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
                  {needsMixer && !mixerReady && (
                    <div className="muted" role="status">
                      {preview?.stems
                        ? 'Audio tracks unavailable. Reopen the clip to retry.'
                        : 'Preparing audio tracks…'}
                    </div>
                  )}
                  {tracks.length === 0 && (
                    <div className="audio-track-card muted" style={{ fontSize: 12 }}>
                      {unknownAudio ? 'Audio track details unavailable.' : 'No sound in this clip.'}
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
                      const isModified =
                        Math.abs(trk.volume - 1) > 0.01 || trk.sync_offset_ms !== 0;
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
                              <div
                                className="path-label"
                                title={trackLabel}
                                style={{ fontWeight: 500 }}
                              >
                                {trackLabel}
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
                                    updateTrack(trk.track_index, {
                                      volume: 1.0,
                                      sync_offset_ms: 0,
                                    });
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
                              <VolumeX size={11} /> Mute 1.5s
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
                                style={{
                                  width: 66,
                                  minHeight: 24,
                                  padding: '2px 6px',
                                  fontSize: 11,
                                }}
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
                                        spot_mutes: trk.spot_mutes.filter(
                                          (_, idx) => idx !== smIdx,
                                        ),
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

                  {tracks.length > 0 && (
                    <div className="editor-audio-toggles">
                      {canDuck && (
                        <label className="toggle-row" style={{ marginBottom: 0 }}>
                          <div>
                            <div>Lower game volume when speaking</div>
                          </div>
                          <input
                            type="checkbox"
                            className="toggle-switch"
                            checked={canDuck && edit.ducking.enabled}
                            onChange={(e) =>
                              setEdit((prev) => ({
                                ...prev,
                                ducking: { ...prev.ducking, enabled: e.target.checked },
                              }))
                            }
                          />
                        </label>
                      )}
                      <label className="toggle-row" style={{ marginBottom: 0 }}>
                        <div>
                          <div>Normalize audio</div>
                        </div>
                        <input
                          type="checkbox"
                          className="toggle-switch"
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
                  )}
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
                  <CropControls
                    crop={edit.crop}
                    source={sourceSize}
                    editing={cropping}
                    ratio={ratio}
                    setRatio={setRatio}
                    onEdit={(enabled) => {
                      if (enabled) focusFraming('crop');
                      setPositioning(false);
                      setAdjusting(enabled);
                    }}
                    onChange={(crop) => setEdit((prev) => ({ ...prev, crop }))}
                  />
                </div>
              )}
            </div>
            {track && edit.facecam && (
              <div className="card">
                <div
                  className={
                    'editor-card-header is-collapsible' +
                    (collapsedSections.facecam ? ' is-collapsed' : '')
                  }
                  onClick={() => toggleSection('facecam')}
                >
                  <button
                    className="editor-card-toggle"
                    type="button"
                    aria-expanded={!collapsedSections.facecam}
                    aria-controls="inspector-facecam"
                    onClick={(e) => {
                      e.stopPropagation();
                      toggleSection('facecam');
                    }}
                  >
                    {collapsedSections.facecam ? (
                      <ChevronRight size={14} />
                    ) : (
                      <ChevronDown size={14} />
                    )}
                    <Camera size={14} />
                    <strong>Facecam</strong>
                  </button>
                  {collapsedSections.facecam && (
                    <span className="editor-card-summary">{cameraOn ? 'Visible' : 'Hidden'}</span>
                  )}
                </div>
                {!collapsedSections.facecam && (
                  <div className="card-body" id="inspector-facecam">
                    <FacecamControls
                      size={box}
                      editing={positioning}
                      onEdit={editCamera}
                      value={edit.facecam}
                      hdr={clip.is_hdr}
                      error={layer.error}
                      onChange={(facecam) => {
                        setAdjusting(false);
                        setEdit((prev) => ({ ...prev, facecam }));
                      }}
                    />
                  </div>
                )}
              </div>
            )}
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
                  {captions.length > 0 && (
                    <span className="editor-tab-count">{captions.length}</span>
                  )}
                </button>
                {collapsedSections.captions && captions.length > 0 && edit.burn_captions && (
                  <span className="editor-card-summary">Included in export</span>
                )}
              </div>
              {!collapsedSections.captions && (
                <div id="inspector-section-captions" className="card-body caption-panel">
                  {captions.length > 0 && (
                    <>
                      <div className="row-between">
                        <label className="caption-switch">
                          <input
                            type="checkbox"
                            checked={edit.burn_captions}
                            onChange={(e) =>
                              setEdit((prev) => ({ ...prev, burn_captions: e.target.checked }))
                            }
                          />
                          Include in export
                        </label>
                        <button
                          type="button"
                          className="capture-link"
                          aria-pressed={showCaptions}
                          onClick={() => setShowCaptions((v) => !v)}
                        >
                          {showCaptions ? 'Hide preview' : 'Show preview'}
                        </button>
                      </div>
                      {edit.burn_captions && hasExcludedSpeech(edit, tracks) && (
                        <span className="muted">Captions may show words from muted audio.</span>
                      )}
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
                              disabled={captionBusy || !!replacement}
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
                              disabled={captionBusy || !!replacement}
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

                      {previousCaptions && !replacement && !captionBusy && (
                        <button
                          type="button"
                          className="capture-link"
                          onClick={() => {
                            setCaptions(previousCaptions);
                            setPreviousCaptions(null);
                          }}
                        >
                          Undo replacement
                        </button>
                      )}
                      <details className="inspector-more">
                        <summary>Style</summary>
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
                              if (fontId === 'import') {
                                void handleImportCaptionFont();
                                return;
                              }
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
                        </div>
                      </details>
                    </>
                  )}
                  {captionReadError ? (
                    <span role="alert">
                      Couldn't load your saved captions. Reopen this clip to try again.
                    </span>
                  ) : replacement ? (
                    <div className="caption-replacement">
                      <strong>Replace the current captions?</strong>
                      <span className="muted">
                        {replacement.length} new lines · {replacement[0].text.slice(0, 90)}
                      </span>
                      <div className="row-wrap">
                        <button
                          type="button"
                          className="button"
                          onClick={() => setReplacement(null)}
                        >
                          Keep current
                        </button>
                        <button
                          type="button"
                          className="button button-primary"
                          onClick={() => {
                            setPreviousCaptions(captions);
                            setCaptions(replacement);
                            setReplacement(null);
                            setShowCaptions(true);
                          }}
                        >
                          Replace
                        </button>
                      </div>
                    </div>
                  ) : tracks.length === 0 ? (
                    <span className="muted">This clip has no audio.</span>
                  ) : (
                    <>
                      {tracks.length > 1 && (
                        <div className="row-between">
                          <span>Audio</span>
                          <Dropdown
                            label="Audio track for captions"
                            className="dropdown-compact"
                            disabled={captionBusy}
                            value={whisperTrackIdx}
                            options={tracks.map(
                              (t) => [t.index, t.role === 'mic' ? 'My mic' : t.label] as const,
                            )}
                            onChange={(idx) => {
                              setWhisperTrackIdx(idx);
                              setCaptionNotice('');
                              const track = tracks.find((t) => t.index === idx);
                              try {
                                if (track) localStorage.setItem(captionTrackPref, track.role);
                              } catch {
                                /* optional */
                              }
                            }}
                          />
                        </div>
                      )}
                      {captionBusy ? (
                        <>
                          {busyAction === 'whisper-dl' && (
                            <div className="caption-progress-box" role="status" aria-live="polite">
                              <div className="row-between" style={{ fontSize: 12 }}>
                                <span>Downloading captions model…</span>
                                <span className="muted tabular">
                                  {whisperDlText ?? 'Starting…'}
                                </span>
                              </div>
                              <div className="caption-progress-track">
                                <div
                                  className={`caption-progress-fill ${whisperDlPct === null ? 'is-indeterminate' : ''}`}
                                  style={
                                    whisperDlPct !== null
                                      ? { width: `${whisperDlPct}%` }
                                      : undefined
                                  }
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

                          <button
                            type="button"
                            className="button"
                            disabled={cancelingCaptions}
                            onClick={cancelCaptions}
                          >
                            {cancelingCaptions ? 'Canceling…' : 'Cancel'}
                          </button>
                        </>
                      ) : (
                        <button
                          type="button"
                          className={captions.length ? 'button' : 'button button-primary'}
                          disabled={
                            !ready ||
                            busyAction !== null ||
                            selectedEngineUnavailable ||
                            !selectedModelSpec
                          }
                          onClick={() => void handleGenerateCaptions()}
                        >
                          {selectedModelSpec?.installed ? (
                            <Sparkles size={13} />
                          ) : (
                            <Download size={13} />
                          )}
                          {selectedModelSpec?.installed
                            ? captions.length
                              ? 'Regenerate…'
                              : 'Generate captions'
                            : selectedModelSpec
                              ? 'Download & generate · ' + selectedModelSpec.size_mb + ' MB'
                              : 'Choose a model'}
                        </button>
                      )}
                      {captionNotice && (
                        <span role="status" className="muted">
                          {captionNotice}
                        </span>
                      )}
                      {(selectedEngineUnavailable || !selectedModelSpec) && (
                        <span role="alert">
                          Choose another available model or reinstall TruongClips.
                        </span>
                      )}
                      <details
                        className="inspector-more"
                        key={String(selectedEngineUnavailable || !selectedModelSpec)}
                        open={selectedEngineUnavailable || !selectedModelSpec || undefined}
                      >
                        <summary>Advanced</summary>
                        <div className="stack">
                          <Dropdown
                            label="Caption model"
                            value={selectedWhisperModel}
                            options={allCaptionModels.map(
                              (m) => [m.id, friendlyWhisperTitle(m)] as const,
                            )}
                            disabled={captionBusy}
                            onChange={handleSelectWhisperModel}
                          />
                          {selectedModelSpec && (
                            <span className="muted">
                              {selectedWhisperModel === 'parakeet-tdt-0.6b-v3'
                                ? '25 languages'
                                : selectedModelSpec.multilingual
                                  ? 'Multilingual'
                                  : 'English'}
                              {selectedModelSpec.installed ? ' · Installed' : ''}
                            </span>
                          )}
                        </div>
                      </details>
                    </>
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
                    <button
                      type="button"
                      className="button"
                      onClick={() => void handleAddBookmark()}
                    >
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

                  <div className="export-preset-note muted">
                    {exportPresetSummary[exportPreset]}
                  </div>

                  <div className="export-options-divider" />

                  {(clip.is_hdr || edit.hdr_to_sdr) && (
                    <label className="toggle-row" style={{ marginBottom: 0 }}>
                      <div>
                        <div>Convert HDR to standard color</div>
                        <div className="toggle-description">
                          {cameraOn && clip.is_hdr
                            ? 'Convert gameplay before adding the SDR camera. Hide facecam to keep HDR in a full-quality export.'
                            : 'Looks right on Discord and phones'}
                        </div>
                      </div>
                      <input
                        type="checkbox"
                        className="toggle-switch"
                        disabled={usesSdr}
                        checked={usesSdr ? clip.is_hdr : edit.hdr_to_sdr}
                        onChange={(e) =>
                          setEdit((prev) => ({ ...prev, hdr_to_sdr: e.target.checked }))
                        }
                      />
                    </label>
                  )}
                </div>
              )}
            </div>
          </div>
          <div className="editor-export-footer">
            {outputIssue && (
              <div role="alert" className="muted">
                {outputIssue}
              </div>
            )}
            <button
              type="button"
              className="button button-primary"
              disabled={!ready || !!outputIssue || busyAction !== null}
              onClick={() => void handleExport()}
            >
              <Download size={14} /> {busyAction === 'export' ? 'Exporting…' : 'Export Clip'}
            </button>
            <button
              type="button"
              className="button"
              disabled={!ready || !!outputIssue || busyAction !== null || !api.isTauriRuntime()}
              title="Makes a Discord-size copy and puts it on your clipboard"
              onClick={() => void handleCopyForDiscord()}
            >
              <Copy size={14} /> {busyAction === 'discord' ? 'Copying…' : 'Copy for Discord'}
            </button>
            {retryCopy?.id === clip.id &&
              retryCopy.edit === edit &&
              (!edit.burn_captions || retryCopy.captions === captions) && (
                <button
                  type="button"
                  className="button"
                  disabled={busyAction !== null}
                  title={retryCopy.file.path}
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
              <>
                <progress aria-label="Export progress" value={clipExport.percent} max={100} />
                <button
                  type="button"
                  className="button"
                  disabled={clipExport.stopping}
                  onClick={() => void clipExport.cancel()}
                >
                  <X size={14} /> {clipExport.stopping ? 'Canceling…' : 'Cancel export'}
                </button>
              </>
            )}
          </div>
        </div>
      </div>

      {autosave.blocked && (
        <div
          className="modal-backdrop"
          role="alertdialog"
          aria-modal="true"
          aria-labelledby="save-error-title"
        >
          <div className="panel confirm-dialog">
            <h3 id="save-error-title">Couldn’t save your edits</h3>
            <p>Check the drive and try again. Discarding leaves your last saved edit in place.</p>
            <div className="confirm-actions">
              <button className="button" type="button" autoFocus onClick={autosave.stay}>
                Stay
              </button>
              <button
                className="button button-danger"
                type="button"
                disabled={saveStatus === 'saving'}
                onClick={autosave.discard}
              >
                Discard
              </button>
              <button
                className="button button-primary"
                type="button"
                disabled={saveStatus === 'saving'}
                onClick={autosave.retry}
              >
                Retry
              </button>
            </div>
          </div>
        </div>
      )}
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
});
