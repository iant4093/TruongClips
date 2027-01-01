import { ClipVideo } from './ClipVideo';
import { ClipPages, CARD_PAGE } from './ClipPages';
import { missingFiles, queueThumbnail } from '../lib/libraryQueue';
import { useClipMedia } from '../lib/playback';
import { cameraTrack, clipStorageBytes } from '../lib/framing';
import { SaveCards, UndoVoiceSave, pending } from './SaveCards';
import { CheckSquare, Ellipsis, Share2 } from 'lucide-react';
import { openActionMenu, type ContextMenuItem } from './ContextMenu';
import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Bookmark,
  Film,
  FolderMinus,
  FolderOpen,
  FolderPlus,
  Pencil,
  RotateCcw,
  Search,
  SlidersHorizontal,
  Star,
  Trash2,
  X,
} from 'lucide-react';
import { displayHotkey, formatBytes, formatSeconds } from '../lib/format';
import {
  loadSmartFilters,
  saveSmartFilters,
  type LibraryDateFilter,
  type LibraryFormatFilter,
  type LibraryGroupBy,
  type LibraryLengthFilter,
  type LibrarySortBy,
  type SmartFilterPreset,
} from '../lib/smartFilters';
import * as api from '../lib/tauri';
import { getCachedThumbnail, setCachedThumbnail, thumbCacheKey } from '../lib/thumbCache';
import { useShallow } from 'zustand/react/shallow';
import { useStudioStore } from '../store/useStudioStore';
import type { ClipRecord, LibrarySearchHit, MissingClipsReport } from '../types/ipc';
import { Dropdown } from './Dropdown';
import { RelinkModal } from './RelinkModal';
import { StitchModal } from './StitchModal';

function formatDuration(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${s.toString().padStart(2, '0')}`;
}

// Each card shows a small saved still. The video itself loads only while the pointer is on the
// card, so a library of hundreds of clips never holds hundreds of video decoders.
const ClipThumb: React.FC<{ clip: ClipRecord; paused: boolean }> = ({ clip, paused }) => {
  const boxRef = useRef<HTMLDivElement | null>(null);
  const lastSeekRef = useRef(0);
  const scrubRatioRef = useRef<number | null>(null);
  const [nearViewport, setNearViewport] = useState(
    () => typeof IntersectionObserver === 'undefined',
  );
  const cacheKey = thumbCacheKey(clip.id, clip.file_size_bytes, clip.cover_frame_ms);
  const [thumb, setThumb] = useState<string | null>(() => getCachedThumbnail(cacheKey));
  const [thumbDone, setThumbDone] = useState<boolean>(() => getCachedThumbnail(cacheKey) !== null);
  const [hovered, setHovered] = useState(false);
  const [scrubRatio, setScrubRatio] = useState<number | null>(null);
  const [videoDurationSec, setVideoDurationSec] = useState<number | null>(null);
  const [videoReady, setVideoReady] = useState(false);
  const [videoFailed, setVideoFailed] = useState(false);

  useEffect(() => {
    const el = boxRef.current;
    if (!el || typeof IntersectionObserver === 'undefined') return;
    const observer = new IntersectionObserver(
      (entries) => setNearViewport(entries.some((entry) => entry.isIntersecting)),
      { root: el.closest('.content-viewport'), rootMargin: '300px 0px' },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, []);

  useEffect(() => {
    const cached = getCachedThumbnail(cacheKey);
    setThumb(cached);
    setThumbDone(cached !== null);
    setVideoReady(false);
    setVideoFailed(false);
    setVideoDurationSec(null);
  }, [cacheKey]);

  useEffect(() => {
    if (paused || !nearViewport || thumbDone) return;
    return queueThumbnail(clip.id, (path) => {
      if (path) setCachedThumbnail(cacheKey, path);
      setThumb(path);
      setThumbDone(true);
    });
  }, [nearViewport, thumbDone, clip.id, cacheKey, paused]);

  const [previewing, setPreviewing] = useState(false);
  const canPreview = !paused && nearViewport && hovered && !videoFailed;
  useEffect(() => {
    if (!canPreview) {
      setPreviewing(false);
      return;
    }
    const timer = window.setTimeout(() => setPreviewing(true), 220);
    return () => window.clearTimeout(timer);
  }, [canPreview]);
  const media = useClipMedia(canPreview && previewing ? clip : null);
  const showVideo = !!media.url && canPreview && previewing;
  const noPicture = thumbDone && !thumb && (videoFailed || !!media.error || !hovered);
  const totalMs =
    videoDurationSec !== null && Number.isFinite(videoDurationSec) && videoDurationSec > 0
      ? videoDurationSec * 1000
      : clip.duration_ms;
  const isScrubbing = hovered && scrubRatio !== null && !videoFailed && !media.error && totalMs > 0;
  const scrubPct = scrubRatio !== null ? scrubRatio * 100 : 0;
  const scrubMs = scrubRatio !== null ? scrubRatio * totalMs : 0;
  // Clamp the floating timestamp pill inside the thumbnail bounds so it never clips on the sides.
  const tipLeftPct = Math.min(84, Math.max(16, scrubPct));
  const isVertical = clip.height > clip.width && clip.width > 0;
  const mediaFit: React.CSSProperties['objectFit'] = isVertical ? 'contain' : 'cover';

  return (
    <div
      ref={boxRef}
      style={{ position: 'absolute', inset: 0 }}
      onMouseEnter={(e) => {
        setHovered(true);
        const rect = e.currentTarget.getBoundingClientRect();
        if (rect.width > 0) {
          const ratio = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
          scrubRatioRef.current = ratio;
          setScrubRatio(ratio);
        }
      }}
      onMouseLeave={() => {
        setHovered(false);
        setVideoReady(false);
        scrubRatioRef.current = null;
        setScrubRatio(null);
      }}
      onMouseMove={(e) => {
        const rect = e.currentTarget.getBoundingClientRect();
        if (rect.width <= 0) return;
        const ratio = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
        scrubRatioRef.current = ratio;
        setScrubRatio(ratio);

        // Seek video at most ~14 times a second while scrubbing so the decoder keeps up smoothly,
        // while the scrub bar and timestamp HUD glide at full 60fps.
        const now = performance.now();
        if (now - lastSeekRef.current < 70) return;
        const video = e.currentTarget.querySelector('video');
        if (video && !video.seeking && Number.isFinite(video.duration) && video.duration > 0) {
          lastSeekRef.current = now;
          video.currentTime = ratio * video.duration;
        }
      }}
    >
      {thumb && (
        <img
          src={`${api.toAssetUrl(thumb)}`}
          alt=""
          loading="lazy"
          decoding="async"
          onError={() => setThumb(null)}
          style={{ width: '100%', height: '100%', objectFit: mediaFit, display: 'block' }}
        />
      )}
      {noPicture && (
        <div
          className="muted"
          style={{
            position: 'absolute',
            inset: 0,
            display: 'flex',
            flexDirection: 'column',
            alignItems: 'center',
            justifyContent: 'center',
            gap: 6,
            fontSize: 11,
          }}
        >
          <Film size={20} />
          No preview
        </div>
      )}
      {showVideo && (
        <ClipVideo
          crossOrigin="anonymous"
          src={media.url}
          muted
          playsInline
          preload="metadata"
          onError={() => {
            if (!media.fallback()) setVideoFailed(true);
          }}
          onLoadedData={() => setVideoReady(true)}
          onSeeked={(e) => {
            setVideoReady(true);
            const video = e.currentTarget;
            if (
              scrubRatioRef.current !== null &&
              !video.seeking &&
              Number.isFinite(video.duration)
            ) {
              const target = scrubRatioRef.current * video.duration;
              if (Math.abs(video.currentTime - target) > 0.05) video.currentTime = target;
            }
          }}
          onLoadedMetadata={(e) => {
            const dur = e.currentTarget.duration;
            if (Number.isFinite(dur) && dur > 0) {
              setVideoDurationSec(dur);
              if (scrubRatioRef.current !== null) {
                e.currentTarget.currentTime = scrubRatioRef.current * dur;
              } else if (clip.cover_frame_ms && clip.cover_frame_ms > 0) {
                e.currentTarget.currentTime = Math.min(dur, clip.cover_frame_ms / 1000);
              }
            }
          }}
          style={{
            position: 'absolute',
            inset: 0,
            width: '100%',
            height: '100%',
            objectFit: mediaFit,
            opacity: videoReady ? 1 : 0,
            transition: 'opacity 100ms ease-out',
          }}
        />
      )}

      {isScrubbing ? (
        <div className="thumb-scrub-hud" aria-hidden="true">
          <div className="thumb-scrub-line" style={{ left: `${scrubPct.toFixed(2)}%` }} />
          <span className="thumb-scrub-pill tabular" style={{ left: `${tipLeftPct.toFixed(2)}%` }}>
            {formatDuration(scrubMs)} / {formatDuration(totalMs)}
          </span>
          <div className="thumb-scrub-track">
            <div className="thumb-scrub-fill" style={{ width: `${scrubPct.toFixed(2)}%` }} />
            <span className="thumb-scrub-dot" style={{ left: `${scrubPct.toFixed(2)}%` }} />
          </div>
        </div>
      ) : (
        <span
          className="badge tabular"
          style={{ position: 'absolute', right: 6, bottom: 6, pointerEvents: 'none' }}
        >
          {formatDuration(clip.duration_ms)}
        </span>
      )}
    </div>
  );
};

function captureWarning(healthJson: string): string | null {
  try {
    const parsed = JSON.parse(healthJson) as {
      dropped_frames?: number;
      duplicated_frames?: number;
      stalled?: boolean;
      facecam_missing?: boolean;
      facecam_partial?: boolean;
      recording_interrupted?: boolean;
      save_warning?: { reason?: string; ms?: number };
    };
    const drops = parsed.dropped_frames ?? 0;
    const repeats = parsed.duplicated_frames ?? 0;
    const warning = parsed.save_warning;
    switch (warning?.reason) {
      case 'low_disk':
        return 'Stopped · low disk space';
      case 'privacy':
        return 'Stopped for privacy';
      case 'display_changed':
        return 'Stopped · display changed';
      case 'worker_exited':
        return 'Recording ended early';
      case 'missing_end':
        if (typeof warning.ms === 'number' && warning.ms > 0) {
          return 'Last ' + (warning.ms / 1000).toFixed(1) + 's missing';
        }
        break;
      case 'timing_unknown':
        return 'Check the end of this clip';
    }
    if (parsed.recording_interrupted) return 'Recording ended early';
    if (parsed.facecam_missing) return 'Camera track unavailable';
    if (parsed.facecam_partial) return 'Facecam covers part of this clip';
    if (parsed.stalled) return 'Capture stalled';
    if (drops > 0) return drops + ' dropped frames';
    if (repeats > 0) return repeats + ' repeated frames';
  } catch {
    return null;
  }
  return null;
}

/** "session-20261210" -> "Dec 10, 2026"; other names pass through. */
function sessionTitle(key: string): string {
  const m = /^session-(\d{4})(\d{2})(\d{2})$/.exec(key);
  if (!m) return key;
  const d = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
  return d.toLocaleDateString(undefined, {
    weekday: 'short',
    month: 'short',
    day: 'numeric',
    year: 'numeric',
  });
}

function formatClipDate(unixSecs: number): string {
  const d = new Date(unixSecs * 1000);
  const sameYear = d.getFullYear() === new Date().getFullYear();
  return d.toLocaleString(undefined, {
    month: 'short',
    day: 'numeric',
    ...(sameYear ? {} : { year: 'numeric' }),
    hour: 'numeric',
    minute: '2-digit',
  });
}

const CLIPS_PER_PAGE = CARD_PAGE;

/**
 * Observes a newly captured clip card and marks it seen once it actually appears in the viewport
 * while the window is visible (so background/closed-window saves stay marked New until seen).
 */
const NewClipSeenSentinel: React.FC<{
  clipId: string;
  enabled: boolean;
  onSeen: (clipId: string) => void;
}> = ({ clipId, enabled, onSeen }) => {
  const ref = useRef<HTMLSpanElement | null>(null);

  useEffect(() => {
    if (!enabled || document.hidden) return;
    if (typeof IntersectionObserver === 'undefined') {
      onSeen(clipId);
      return;
    }
    const el = ref.current;
    if (!el) return;
    const card = el.closest('.selectable-card') ?? el;
    const observer = new IntersectionObserver(
      (entries) => {
        if (!document.hidden && entries.some((entry) => entry.isIntersecting)) {
          onSeen(clipId);
          observer.disconnect();
        }
      },
      { root: el.closest('.content-viewport'), threshold: 0.35 },
    );
    observer.observe(card);
    return () => observer.disconnect();
  }, [clipId, enabled, onSeen]);

  return (
    <span
      ref={ref}
      style={{ position: 'absolute', inset: 0, pointerEvents: 'none' }}
      aria-hidden="true"
    />
  );
};

export const LibraryView: React.FC = React.memo(function LibraryView() {
  const {
    clips,
    unseenClipIds,
    highlightedNewClipIds,
    markClipsSeen,
    config,
    appInfo,
    daemonConnected,
    competingRecorders,
    collections,
    libraryScope,
    showLibrary,
    openClipInEditor,
    refreshLibrary,
    removeClipsLocally,
    renameClip,
    startDaemon,
    pingDaemon,
    stopCompetingRecorder,
    pushToast,
  } = useStudioStore(
    useShallow((s) => ({
      clips: s.clips,
      unseenClipIds: s.unseenClipIds,
      highlightedNewClipIds: s.highlightedNewClipIds,
      markClipsSeen: s.markClipsSeen,
      config: s.config,
      appInfo: s.appInfo,
      daemonConnected: s.daemonConnected,
      competingRecorders: s.competingRecorders,
      collections: s.collections,
      libraryScope: s.libraryScope,
      showLibrary: s.showLibrary,
      openClipInEditor: s.openClipInEditor,
      refreshLibrary: s.refreshLibrary,
      removeClipsLocally: s.removeClipsLocally,
      renameClip: s.renameClip,
      startDaemon: s.startDaemon,
      pingDaemon: s.pingDaemon,
      stopCompetingRecorder: s.stopCompetingRecorder,
      pushToast: s.pushToast,
    })),
  );

  const inGame = useStudioStore((s) => s.daemonStatus?.game_in_foreground === true);
  const hasPending = useStudioStore(
    (s) => s.pendingReplayRequests > 0 || s.daemonStatus?.saves?.some(pending) === true,
  );
  // Only one voice save may be armed. A single subscription keeps every
  // other library card out of the status refresh loop.
  const undoTarget = useStudioStore(
    useShallow((s) => {
      const job = s.daemonStatus?.saves?.find((j) => j.phase === 'ready' && j.can_undo);
      return job?.clip_id ? { id: job.id, clipId: job.clip_id } : null;
    }),
  );
  const share = (id: string) => {
    const studio = useStudioStore.getState();
    if (studio.shareClipId && studio.shareClipId !== id) {
      studio.pushToast('info', 'Finish or cancel the current share first.');
      return;
    }
    if (studio.shareClipId === id) {
      useStudioStore.setState({ shareMinimized: false });
      return;
    }
    if (studio.daemonConnected && studio.config?.ai.wake_word_enabled)
      void api.captureControl('protect', id).catch(() => {});
    useStudioStore.setState({ shareClipId: id, shareMinimized: false });
  };
  const unseenSet = useMemo(() => new Set(unseenClipIds), [unseenClipIds]);
  const highlightedNewSet = useMemo(() => new Set(highlightedNewClipIds), [highlightedNewClipIds]);
  const windowVisible = useStudioStore((s) => !s.windowHidden) && !document.hidden;
  const handleMarkClipSeen = React.useCallback(
    (id: string) => {
      markClipsSeen([id]);
    },
    [markClipsSeen],
  );

  const activeCollection = libraryScope.startsWith('col:')
    ? (collections.find((c) => `col:${c.id}` === libraryScope) ?? null)
    : null;
  const favoritesOnly = libraryScope === 'favorites';
  // Clip ids in the open collection; null while loading or when no collection is open.
  const [collectionIds, setCollectionIds] = useState<Set<string> | null>(null);
  const [renaming, setRenaming] = useState<string | null>(null);
  const [renamingClipId, setRenamingClipId] = useState<string | null>(null);
  const [renameClipDraft, setRenameClipDraft] = useState('');
  const [confirmDeleteCollection, setConfirmDeleteCollection] = useState(false);
  const [newCollectionForSelection, setNewCollectionForSelection] = useState<string | null>(null);

  const [query, setQuery] = useState('');
  const [ftsHits, setFtsHits] = useState<LibrarySearchHit[] | null>(null);
  const [filtersOpen, setFiltersOpen] = useState(false);
  const [selectedGame, setSelectedGame] = useState<string>('ALL');
  const [filterCollectionId, setFilterCollectionId] = useState<string>('ALL');
  const [filterCollectionClipIds, setFilterCollectionClipIds] = useState<Set<string> | null>(null);
  const [groupBy, setGroupBy] = useState<LibraryGroupBy>('none');
  const [sortBy, setSortBy] = useState<LibrarySortBy>('newest');
  const [dateFilter, setDateFilter] = useState<LibraryDateFilter>('any');
  const [lengthFilter, setLengthFilter] = useState<LibraryLengthFilter>('any');
  const [formatFilter, setFormatFilter] = useState<LibraryFormatFilter>('any');
  const [filterFavorites, setFilterFavorites] = useState(false);
  const [filterUnwatched, setFilterUnwatched] = useState(false);
  const [smartFilters, setSmartFilters] = useState<SmartFilterPreset[]>(() => loadSmartFilters());
  const [savingSmartFilterName, setSavingSmartFilterName] = useState<string | null>(null);
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const selectedSet = useMemo(() => new Set(selectedIds), [selectedIds]);

  const [deleting, setDeleting] = useState(false);
  const [failedIds, setFailedIds] = useState<string[]>([]);
  const toggling = useRef(new Set<string>());
  const [selecting, setSelecting] = useState(false);
  const inSelectMode = selecting || selectedIds.length > 0;
  const clearSelection = React.useCallback(() => {
    setSelecting(false);
    setSelectedIds([]);
    setFailedIds([]);
    setNewCollectionForSelection(null);
    lastSelectedIdRef.current = null;
  }, []);
  useEffect(() => {
    if (!inSelectMode) return;
    const escape = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !e.defaultPrevented && !(e.target instanceof HTMLInputElement))
        clearSelection();
    };
    document.addEventListener('keydown', escape);
    return () => document.removeEventListener('keydown', escape);
  }, [inSelectMode, clearSelection]);
  const lastSelectedIdRef = useRef<string | null>(null);
  // Cards are drawn a page at a time as you scroll, so a library of thousands stays quick.
  const [renderLimit, setRenderLimit] = useState(CLIPS_PER_PAGE);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const [stitchModalOpen, setStitchModalOpen] = useState(false);
  const [missingReport, setMissingReport] = useState<MissingClipsReport | null>(null);
  const [missingBannerDismissed, setMissingBannerDismissed] = useState(false);
  const [relinkModalOpen, setRelinkModalOpen] = useState(false);
  const [importing, setImporting] = useState(false);
  const searchSeqRef = useRef(0);

  // Only membership or a path change invalidates a recent disk check.
  const fileKey = useMemo(() => clips.map((c) => c.id + '\0' + c.file_path).join('\n'), [clips]);
  useEffect(() => {
    if (!api.isTauriRuntime() || !fileKey) {
      setMissingReport(null);
      return;
    }
    if (!windowVisible || inGame) return;
    let canceled = false;
    const timer = window.setTimeout(() => {
      void missingFiles(fileKey)
        .then((report) => {
          if (!canceled) setMissingReport(report.missing_count > 0 ? report : null);
        })
        .catch(() => {});
    }, 1600);
    return () => {
      canceled = true;
      window.clearTimeout(timer);
    };
  }, [fileKey, windowVisible, inGame]);

  // Debounced, race-free FTS5 library search
  useEffect(() => {
    const trimmed = query.trim();
    if (trimmed.length < 2 || !api.isTauriRuntime()) {
      searchSeqRef.current += 1;
      setFtsHits(null);
      return;
    }
    const seq = ++searchSeqRef.current;
    const timer = window.setTimeout(() => {
      void api
        .searchLibrary(trimmed, 500)
        .then((hits) => {
          if (searchSeqRef.current === seq) setFtsHits(hits);
        })
        .catch(() => {
          if (searchSeqRef.current === seq) setFtsHits(null);
        });
    }, 150);
    return () => window.clearTimeout(timer);
  }, [query]);

  // Load which clips are in the open collection. `collections` changes after every add or
  // remove (its counts move), which reloads the list too.
  const activeCollectionId = activeCollection?.id ?? null;
  useEffect(() => {
    setRenaming(null);
    setConfirmDeleteCollection(false);
  }, [activeCollectionId]);
  useEffect(() => {
    if (!activeCollectionId || !api.isTauriRuntime()) {
      setCollectionIds(activeCollectionId ? new Set() : null);
      return;
    }
    let cancelled = false;
    api
      .listCollectionClipIds(activeCollectionId)
      .then((ids) => {
        if (!cancelled) setCollectionIds(new Set(ids));
      })
      .catch(() => {
        if (!cancelled) setCollectionIds(new Set());
      });
    return () => {
      cancelled = true;
    };
  }, [activeCollectionId, collections]);

  const activeFilterCollectionId =
    !activeCollection &&
    filterCollectionId !== 'ALL' &&
    collections.some((c) => c.id === filterCollectionId)
      ? filterCollectionId
      : 'ALL';

  useEffect(() => {
    if (activeFilterCollectionId === 'ALL' || !api.isTauriRuntime()) {
      setFilterCollectionClipIds(null);
      return;
    }
    let cancelled = false;
    api
      .listCollectionClipIds(activeFilterCollectionId)
      .then((ids) => {
        if (!cancelled) setFilterCollectionClipIds(new Set(ids));
      })
      .catch(() => {
        if (!cancelled) setFilterCollectionClipIds(new Set());
      });
    return () => {
      cancelled = true;
    };
  }, [activeFilterCollectionId, collections]);

  const handleAddToCollection = async (target: string) => {
    if (selectedIds.length === 0) return;
    try {
      let collectionId = target;
      let collectionName = collections.find((c) => c.id === target)?.name ?? '';
      if (target === '__new__') {
        const name = (newCollectionForSelection ?? '').trim();
        if (!name) return;
        const created = await api.createCollection(name);
        collectionId = created.id;
        collectionName = created.name;
        setNewCollectionForSelection(null);
      }
      for (const clipId of selectedIds) {
        await api.addClipToCollection(collectionId, clipId);
      }
      pushToast(
        'success',
        `Added ${selectedIds.length} ${selectedIds.length === 1 ? 'clip' : 'clips'} to ${collectionName}.`,
      );
      setSelectedIds([]);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleRemoveFromCollection = async (clipIds: string[]) => {
    if (!activeCollection || clipIds.length === 0) return;
    try {
      for (const clipId of clipIds) {
        await api.removeClipFromCollection(activeCollection.id, clipId);
      }
      setSelectedIds((prev) => prev.filter((id) => !clipIds.includes(id)));
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleRenameCollection = async () => {
    if (!activeCollection || renaming === null) return;
    const name = renaming.trim();
    if (!name || name === activeCollection.name) {
      setRenaming(null);
      return;
    }
    try {
      await api.renameCollection(activeCollection.id, name);
      setRenaming(null);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleDeleteCollection = async () => {
    if (!activeCollection) return;
    try {
      await api.deleteCollection(activeCollection.id);
      setConfirmDeleteCollection(false);
      pushToast('info', `Deleted ${activeCollection.name}. Its clips are still in Clips.`);
      showLibrary('all');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const toggleSelectClip = (clipId: string, shiftKey = false) => {
    if (shiftKey && lastSelectedIdRef.current) {
      const ids = filteredClips.map((c) => c.id);
      const a = ids.indexOf(lastSelectedIdRef.current);
      const b = ids.indexOf(clipId);
      if (a >= 0 && b >= 0) {
        const [lo, hi] = a < b ? [a, b] : [b, a];
        const range = ids.slice(lo, hi + 1);
        setSelectedIds((prev) => {
          const next = new Set(prev);
          range.forEach((id) => next.add(id));
          return Array.from(next);
        });
        lastSelectedIdRef.current = clipId;
        return;
      }
    }
    lastSelectedIdRef.current = clipId;
    setSelectedIds((prev) =>
      prev.includes(clipId) ? prev.filter((id) => id !== clipId) : [...prev, clipId],
    );
  };

  const selectedClipsOrdered = useMemo(() => {
    const byId = new Map(clips.map((c) => [c.id, c]));
    return selectedIds.map((id) => byId.get(id)).filter((c): c is ClipRecord => Boolean(c));
  }, [clips, selectedIds]);

  const saveHint = config
    ? `Press ${displayHotkey(config.hotkeys.save_replay, appInfo?.platform === 'mac_os')} to save the last ${formatSeconds(config.buffer.duration_secs)}`
    : '';

  const gameCounts = useMemo(() => {
    const counts = new Map<string, number>();
    for (const c of clips) {
      counts.set(c.game_name, (counts.get(c.game_name) ?? 0) + 1);
    }
    return counts;
  }, [clips]);

  const games = useMemo(() => {
    return ['ALL', ...Array.from(gameCounts.keys()).sort((a, b) => a.localeCompare(b))];
  }, [gameCounts]);

  const activeGame = games.includes(selectedGame) ? selectedGame : 'ALL';

  const activeFilterChips = useMemo(() => {
    const chips: Array<{ id: string; label: string; clear: () => void }> = [];
    if (activeGame !== 'ALL') {
      chips.push({ id: 'game', label: `Game: ${activeGame}`, clear: () => setSelectedGame('ALL') });
    }
    if (activeFilterCollectionId !== 'ALL') {
      const colName =
        collections.find((c) => c.id === activeFilterCollectionId)?.name ?? 'Collection';
      chips.push({
        id: 'collection',
        label: `Collection: ${colName}`,
        clear: () => setFilterCollectionId('ALL'),
      });
    }
    if (groupBy !== 'none') {
      chips.push({
        id: 'group',
        label: groupBy === 'day' ? 'Grouped by Day' : 'Grouped by Game',
        clear: () => setGroupBy('none'),
      });
    }
    if (sortBy !== 'newest') {
      const sortLabels: Record<LibrarySortBy, string> = {
        newest: 'Newest',
        oldest: 'Oldest',
        longest: 'Longest',
        shortest: 'Shortest',
        largest: 'Largest',
        smallest: 'Smallest',
      };
      chips.push({
        id: 'sort',
        label: `Sort: ${sortLabels[sortBy]}`,
        clear: () => setSortBy('newest'),
      });
    }
    if (dateFilter !== 'any') {
      const dateLabels: Record<LibraryDateFilter, string> = {
        any: 'Any time',
        today: 'Today',
        '7d': 'Last 7 days',
        '30d': 'Last 30 days',
      };
      chips.push({
        id: 'date',
        label: dateLabels[dateFilter],
        clear: () => setDateFilter('any'),
      });
    }
    if (lengthFilter !== 'any') {
      const lenLabels: Record<LibraryLengthFilter, string> = {
        any: 'Any length',
        short: 'Under 30s',
        medium: '30s – 2 min',
        long: 'Over 2 min',
      };
      chips.push({
        id: 'length',
        label: lenLabels[lengthFilter],
        clear: () => setLengthFilter('any'),
      });
    }
    if (formatFilter !== 'any') {
      const fmtLabels: Record<LibraryFormatFilter, string> = {
        any: 'All formats',
        landscape: 'Landscape',
        vertical: 'Vertical',
        hdr: 'HDR',
      };
      chips.push({
        id: 'format',
        label: fmtLabels[formatFilter],
        clear: () => setFormatFilter('any'),
      });
    }
    if (!favoritesOnly && filterFavorites) {
      chips.push({
        id: 'fav',
        label: 'Favorites',
        clear: () => setFilterFavorites(false),
      });
    }
    if (filterUnwatched) {
      chips.push({
        id: 'unwatched',
        label: 'Unwatched',
        clear: () => setFilterUnwatched(false),
      });
    }
    return chips;
  }, [
    activeGame,
    activeFilterCollectionId,
    collections,
    groupBy,
    sortBy,
    dateFilter,
    lengthFilter,
    formatFilter,
    favoritesOnly,
    filterFavorites,
    filterUnwatched,
  ]);

  const clearAllFilters = () => {
    setSelectedGame('ALL');
    setFilterCollectionId('ALL');
    setGroupBy('none');
    setSortBy('newest');
    setDateFilter('any');
    setLengthFilter('any');
    setFormatFilter('any');
    setFilterFavorites(false);
    setFilterUnwatched(false);
  };

  const applySmartFilter = (preset: SmartFilterPreset) => {
    setSelectedGame(preset.game);
    setFilterCollectionId(preset.collectionId);
    setGroupBy(preset.groupBy);
    setSortBy(preset.sortBy);
    setDateFilter(preset.dateFilter);
    setLengthFilter(preset.lengthFilter);
    setFormatFilter(preset.formatFilter);
    setFilterFavorites(preset.favoritesOnly);
    setFilterUnwatched(preset.unwatchedOnly);
    setQuery(preset.query);
  };

  const handleSaveSmartFilter = () => {
    const clean = (savingSmartFilterName ?? '').trim();
    if (!clean) {
      setSavingSmartFilterName(null);
      return;
    }
    const nextPreset: SmartFilterPreset = {
      id: `sf_${Date.now()}_${Math.random().toString(36).slice(2, 6)}`,
      name: clean.slice(0, 60),
      game: activeGame,
      collectionId: activeFilterCollectionId,
      groupBy,
      sortBy,
      dateFilter,
      lengthFilter,
      formatFilter,
      favoritesOnly: filterFavorites,
      unwatchedOnly: filterUnwatched,
      query: query.trim(),
    };
    const next = [
      nextPreset,
      ...smartFilters.filter((p) => p.name.toLowerCase() !== clean.toLowerCase()),
    ].slice(0, 20);
    setSmartFilters(next);
    saveSmartFilters(next);
    setSavingSmartFilterName(null);
    pushToast('success', `Saved filter "${nextPreset.name}".`);
  };

  const handleDeleteSmartFilter = (id: string) => {
    const next = smartFilters.filter((p) => p.id !== id);
    setSmartFilters(next);
    saveSmartFilters(next);
  };

  const filteredClips = useMemo(() => {
    const q = query.trim().toLowerCase();
    const ftsIds = ftsHits ? new Set(ftsHits.map((h) => h.clip_id)) : null;
    const nowSec = Math.floor(Date.now() / 1000);
    const startOfToday = new Date();
    startOfToday.setHours(0, 0, 0, 0);
    const todaySec = Math.floor(startOfToday.getTime() / 1000);

    const matched = clips.filter((clip) => {
      if (activeGame !== 'ALL' && clip.game_name !== activeGame) return false;
      if ((favoritesOnly || filterFavorites) && !clip.is_favorite) return false;
      if (filterUnwatched && clip.watched_at !== null) return false;
      if (activeCollection && !collectionIds?.has(clip.id)) return false;
      if (activeFilterCollectionId !== 'ALL' && !filterCollectionClipIds?.has(clip.id))
        return false;

      if (dateFilter === 'today' && clip.created_at < todaySec) return false;
      if (dateFilter === '7d' && clip.created_at < nowSec - 7 * 86400) return false;
      if (dateFilter === '30d' && clip.created_at < nowSec - 30 * 86400) return false;

      if (lengthFilter === 'short' && clip.duration_ms >= 30_000) return false;
      if (lengthFilter === 'medium' && (clip.duration_ms < 30_000 || clip.duration_ms > 120_000)) {
        return false;
      }
      if (lengthFilter === 'long' && clip.duration_ms <= 120_000) return false;

      const isVert = clip.height > clip.width && clip.width > 0;
      if (formatFilter === 'vertical' && !isVert) return false;
      if (formatFilter === 'landscape' && isVert) return false;
      if (formatFilter === 'hdr' && !clip.is_hdr) return false;

      if (!q) return true;
      if (clip.title && clip.title.toLowerCase().includes(q)) return true;
      if (clip.game_name.toLowerCase().includes(q)) return true;
      if (clip.file_path.toLowerCase().includes(q)) return true;
      if (ftsIds?.has(clip.id)) return true;
      return false;
    });

    if (sortBy === 'newest') return matched;
    const sorted = [...matched];
    sorted.sort((a, b) => {
      switch (sortBy) {
        case 'oldest':
          return a.created_at - b.created_at;
        case 'longest':
          return b.duration_ms - a.duration_ms;
        case 'shortest':
          return a.duration_ms - b.duration_ms;
        case 'largest':
          return clipStorageBytes(b) - clipStorageBytes(a);
        case 'smallest':
          return clipStorageBytes(a) - clipStorageBytes(b);
        default:
          return b.created_at - a.created_at;
      }
    });
    return sorted;
  }, [
    clips,
    activeGame,
    favoritesOnly,
    filterFavorites,
    filterUnwatched,
    activeCollection,
    collectionIds,
    activeFilterCollectionId,
    filterCollectionClipIds,
    dateFilter,
    lengthFilter,
    formatFilter,
    sortBy,
    query,
    ftsHits,
  ]);

  const shownCount = filteredClips.length;
  const filteredCountLabel = `${shownCount} ${shownCount === 1 ? 'clip' : 'clips'}`;

  useEffect(() => {
    clearSelection();
  }, [libraryScope, clearSelection]);

  useEffect(() => {
    setRenderLimit(CLIPS_PER_PAGE);
  }, [
    activeGame,
    favoritesOnly,
    filterFavorites,
    filterUnwatched,
    libraryScope,
    query,
    groupBy,
    sortBy,
    dateFilter,
    lengthFilter,
    formatFilter,
  ]);

  const hasMore = filteredClips.length > renderLimit;
  useEffect(() => {
    const el = moreRef.current;
    if (!el || !hasMore || typeof IntersectionObserver === 'undefined') return;
    const observer = new IntersectionObserver(
      (entries) => {
        if (entries.some((entry) => entry.isIntersecting)) {
          setRenderLimit((n) => n + CLIPS_PER_PAGE);
        }
      },
      { root: el.closest('.content-viewport'), rootMargin: '800px 0px' },
    );
    observer.observe(el);
    return () => observer.disconnect();
  }, [hasMore, renderLimit]);

  const grouped = useMemo(() => {
    const shown = filteredClips.slice(0, renderLimit);
    if (groupBy === 'none') {
      return [['All Clips', shown] as const];
    }
    const map = new Map<string, ClipRecord[]>();
    for (const clip of shown) {
      const key =
        groupBy === 'game' ? clip.game_name || 'Desktop' : (clip.session_id ?? 'Other clips');
      const arr = map.get(key) ?? [];
      arr.push(clip);
      map.set(key, arr);
    }
    return Array.from(map.entries());
  }, [filteredClips, groupBy, renderLimit]);

  const handleImportFolder = async () => {
    if (importing) return;
    setImporting(true);
    try {
      const dir = await api.pickFolder('Add a folder of clips');
      if (!dir) return;
      const res = await api.importFolder(dir);
      pushToast(
        'success',
        res.imported === 0
          ? 'No new clips in that folder.'
          : `Added ${res.imported} ${res.imported === 1 ? 'clip' : 'clips'}.`,
      );
      await refreshLibrary();
    } catch (err) {
      pushToast('error', `Couldn't add the folder: ${String(err)}`);
    } finally {
      setImporting(false);
    }
  };

  const handleToggleFav = async (e: React.MouseEvent, clipId: string) => {
    e.stopPropagation();
    if (toggling.current.has(clipId)) return;
    toggling.current.add(clipId);
    try {
      const favorite = await api.toggleFavorite(clipId);
      useStudioStore.setState((s) => ({
        clips: s.clips.map((c) => (c.id === clipId ? { ...c, is_favorite: favorite } : c)),
      }));
    } catch (err) {
      pushToast('error', String(err));
      void refreshLibrary();
    } finally {
      toggling.current.delete(clipId);
    }
  };

  const handleDelete = async (clipId: string) => {
    try {
      if (!(await api.softDeleteClip(clipId))) throw new Error('This clip is no longer available.');
      removeClipsLocally([clipId]);
      setSelectedIds((prev) => prev.filter((id) => id !== clipId));
      pushToast('info', 'Moved to Recently Deleted.');
    } catch (err) {
      pushToast('error', String(err));
      void refreshLibrary();
    }
  };

  const handleBulkDelete = async () => {
    if (selectedIds.length === 0 || deleting) return;
    const requested = [...selectedIds];
    setDeleting(true);
    try {
      const moved = new Set(await api.trashClips(requested));
      const remaining = requested.filter((id) => !moved.has(id));
      const count = requested.length - remaining.length;
      removeClipsLocally(requested.filter((id) => moved.has(id)));
      setFailedIds(remaining);
      if (remaining.length) {
        setSelectedIds(remaining);
        pushToast(
          'error',
          `Moved ${count} of ${requested.length} clips. ${remaining.length} still selected.`,
        );
      } else {
        clearSelection();
        pushToast('info', `Moved ${count} ${count === 1 ? 'clip' : 'clips'} to Recently Deleted.`);
      }
    } catch (err) {
      setFailedIds(requested);
      pushToast('error', String(err));
    } finally {
      setDeleting(false);
    }
  };

  const handleRevealFile = async (filePath: string) => {
    if (!api.isTauriRuntime()) return;
    try {
      await api.revealInFolder(filePath);
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  function rename(clip: ClipRecord) {
    setRenamingClipId(clip.id);
    setRenameClipDraft(clip.title?.trim() || clip.game_name);
  }
  function clipMenu(clip: ClipRecord, trigger: HTMLElement, point?: { x: number; y: number }) {
    const items: ContextMenuItem[] = [
      { label: 'Quick Share', icon: <Share2 size={14} />, run: () => share(clip.id) },
      { label: 'Rename', icon: <Pencil size={14} />, run: () => rename(clip) },
      { label: 'Select', icon: <CheckSquare size={14} />, run: () => toggleSelectClip(clip.id) },
    ];
    if (api.isTauriRuntime())
      items.push({
        label: 'Open file location',
        icon: <FolderOpen size={14} />,
        run: () => handleRevealFile(clip.file_path),
      });
    if (activeCollection)
      items.push({
        label: 'Remove from collection',
        icon: <FolderMinus size={14} />,
        run: () => handleRemoveFromCollection([clip.id]),
      });
    items.push({
      label: 'Move to Recently Deleted',
      icon: <Trash2 size={14} />,
      run: () => handleDelete(clip.id),
    });
    openActionMenu(trigger, items, point);
  }
  const commitClipRename = async (clip: ClipRecord) => {
    const trimmed = renameClipDraft.trim();
    const next = trimmed.length === 0 || trimmed === clip.game_name ? null : trimmed;
    setRenamingClipId(null);
    if ((clip.title ?? null) !== next) {
      await renameClip(clip.id, next);
    }
  };

  return (
    <div className="view-content">
      <div className="view-header">
        <div>
          {renaming !== null && activeCollection ? (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                void handleRenameCollection();
              }}
            >
              <input
                autoFocus
                className="text-input"
                aria-label="Collection name"
                maxLength={80}
                value={renaming}
                onChange={(e) => setRenaming(e.target.value)}
                onBlur={() => void handleRenameCollection()}
                onKeyDown={(e) => {
                  if (e.key === 'Escape') setRenaming(null);
                }}
              />
            </form>
          ) : (
            <h2>
              {activeCollection ? activeCollection.name : favoritesOnly ? 'Favorites' : 'Clips'}
            </h2>
          )}
          <div className="view-subtitle tabular">
            {filteredCountLabel}
            {saveHint && !activeCollection && !favoritesOnly ? ` · ${saveHint}` : ''}
          </div>
        </div>
        <div className="view-actions">
          {(shownCount > 0 || inSelectMode) && (
            <button
              type="button"
              className="button"
              aria-pressed={inSelectMode}
              onClick={() => (inSelectMode ? clearSelection() : setSelecting(true))}
            >
              <CheckSquare size={14} /> {inSelectMode ? 'Done' : 'Select'}
            </button>
          )}
          {activeCollection ? (
            <>
              <button
                type="button"
                className="button"
                onClick={() => setRenaming(activeCollection.name)}
              >
                <Pencil size={13} /> Rename
              </button>
              <button
                type="button"
                className="button"
                onClick={() => setConfirmDeleteCollection(true)}
              >
                <Trash2 size={13} /> Delete
              </button>
            </>
          ) : (
            <button
              type="button"
              className="button"
              disabled={importing}
              onClick={() => void handleImportFolder()}
            >
              <FolderPlus size={14} /> {importing ? 'Adding…' : 'Add Folder'}
            </button>
          )}
        </div>
      </div>

      {confirmDeleteCollection && activeCollection && (
        <div className="warn-banner">
          <span>
            Delete {activeCollection.name}? Only the collection goes away. Its clips stay in Clips.
          </span>
          <div className="row" style={{ gap: 6 }}>
            <button
              type="button"
              className="button button-primary"
              onClick={() => void handleDeleteCollection()}
            >
              Delete Collection
            </button>
            <button
              type="button"
              className="button"
              onClick={() => setConfirmDeleteCollection(false)}
            >
              Keep It
            </button>
          </div>
        </div>
      )}

      {!daemonConnected && (
        <div className="warn-banner">
          <span>The recorder is off. Replays and hotkeys won&apos;t work until it starts.</span>
          <div className="row" style={{ gap: 6 }}>
            <button
              type="button"
              className="button button-primary"
              onClick={() => void startDaemon()}
            >
              Start Recorder
            </button>
            <button type="button" className="button" onClick={() => void pingDaemon()}>
              Check Again
            </button>
          </div>
        </div>
      )}

      {missingReport && missingReport.missing_count > 0 && !missingBannerDismissed && (
        <div className="warn-banner">
          <span>
            <strong>
              {missingReport.missing_count} {missingReport.missing_count === 1 ? 'clip' : 'clips'}
            </strong>{' '}
            {missingReport.missing_count === 1 ? 'has' : 'have'} missing files.
            {!!missingReport.missing_cameras &&
              ' Missing facecam files · ' + missingReport.missing_cameras}
          </span>
          <div className="row" style={{ gap: 6 }}>
            <button
              type="button"
              className="button button-primary"
              onClick={() => setRelinkModalOpen(true)}
            >
              Locate Folder…
            </button>
            <button
              type="button"
              className="icon-button"
              aria-label="Dismiss missing clips notice"
              onClick={() => setMissingBannerDismissed(true)}
            >
              <X size={13} />
            </button>
          </div>
        </div>
      )}

      {selectedIds.length >= 1 && (
        <div className="ok-banner row-between">
          <span>
            {selectedIds.length === 1 ? '1 selected' : `${selectedIds.length} selected`}
            <span className="muted" style={{ marginLeft: 8, color: 'inherit', opacity: 0.8 }}>
              · Click any clip to select more
            </span>
          </span>
          <div className="row-wrap" style={{ gap: 6 }}>
            {newCollectionForSelection !== null ? (
              <form
                className="row"
                style={{ gap: 6 }}
                onSubmit={(e) => {
                  e.preventDefault();
                  void handleAddToCollection('__new__');
                }}
              >
                <input
                  autoFocus
                  className="text-input"
                  aria-label="New collection name"
                  placeholder="Collection name"
                  maxLength={80}
                  value={newCollectionForSelection}
                  onChange={(e) => setNewCollectionForSelection(e.target.value)}
                  onKeyDown={(e) => {
                    if (e.key === 'Escape') setNewCollectionForSelection(null);
                  }}
                />
                <button type="submit" className="button">
                  Create
                </button>
              </form>
            ) : (
              <Dropdown
                label="Add selected clips to a collection"
                value=""
                placeholder="Add to collection…"
                options={[
                  ...collections
                    .filter((c) => c.id !== activeCollection?.id)
                    .map((c) => [c.id, c.name] as const),
                  ['__new__', 'New collection…'] as const,
                ]}
                onChange={(v) => {
                  if (v === '__new__') setNewCollectionForSelection('');
                  else if (v) void handleAddToCollection(v);
                }}
              />
            )}
            {activeCollection && (
              <button
                type="button"
                className="button"
                onClick={() => void handleRemoveFromCollection(selectedIds)}
              >
                <FolderMinus size={13} /> Remove
              </button>
            )}
            {selectedIds.length >= 2 && (
              <button
                type="button"
                className="button button-primary"
                onClick={() => setStitchModalOpen(true)}
              >
                Join into One Video
              </button>
            )}
            <button
              type="button"
              className="button button-danger"
              disabled={deleting}
              onClick={() => void handleBulkDelete()}
            >
              <Trash2 size={13} />{' '}
              {deleting
                ? 'Moving…'
                : failedIds.length === selectedIds.length &&
                    failedIds.every((id) => selectedSet.has(id))
                  ? 'Retry failed'
                  : `Delete (${selectedIds.length})`}
            </button>
            <button type="button" className="button" onClick={clearSelection}>
              Clear
            </button>
          </div>
        </div>
      )}

      {competingRecorders.length > 0 && (
        <div className="warn-banner">
          <div className="row" style={{ gap: 8 }}>
            <AlertTriangle size={15} />
            <span>
              <strong>{competingRecorders.map((r) => r.name).join(', ')}</strong> is also recording.
              Running both can slow your game.
            </span>
          </div>
          <div className="row" style={{ gap: 6 }}>
            {competingRecorders.map((rec) => (
              <button
                key={rec.pid}
                type="button"
                className="button"
                onClick={() => void stopCompetingRecorder(rec.pid)}
              >
                Stop {rec.name}
              </button>
            ))}
          </div>
        </div>
      )}

      <div className="row-between" style={{ marginBottom: 14, gap: 10 }}>
        <div className="row" style={{ flex: 1, minWidth: 240 }}>
          <div style={{ position: 'relative', flex: 1 }}>
            <Search
              size={14}
              style={{
                position: 'absolute',
                left: 10,
                top: '50%',
                transform: 'translateY(-50%)',
                color: 'var(--text-muted)',
              }}
            />
            <input
              type="search"
              aria-label="Search clips, bookmarks, and captions"
              className="text-input"
              style={{ paddingLeft: 30, paddingRight: query ? 34 : undefined }}
              placeholder="Search clips"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
              onKeyDown={(e) => {
                if (e.key === 'Escape' && query) {
                  e.stopPropagation();
                  setQuery('');
                }
              }}
            />
            {query && (
              <button
                type="button"
                className="icon-button"
                aria-label="Clear search"
                style={{
                  position: 'absolute',
                  right: 4,
                  top: 0,
                  bottom: 0,
                  margin: 'auto 0',
                  width: 24,
                  height: 24,
                }}
                onClick={(e) => {
                  setQuery('');
                  (e.currentTarget.previousElementSibling as HTMLInputElement | null)?.focus();
                }}
              >
                <X size={13} />
              </button>
            )}
          </div>
        </div>

        <div className="row-wrap">
          <button
            type="button"
            className={`button ${filtersOpen || activeFilterChips.length > 0 ? 'button-primary' : ''}`}
            aria-expanded={filtersOpen}
            aria-controls="library-filter-panel"
            onClick={() => setFiltersOpen((v) => !v)}
          >
            <SlidersHorizontal size={13} /> Filters
            {activeFilterChips.length > 0 && (
              <span className="filter-count-pill tabular">{activeFilterChips.length}</span>
            )}
          </button>
        </div>
      </div>

      {filtersOpen && (
        <div id="library-filter-panel" className="card library-filter-panel">
          <div className="card-body stack-md">
            <div className="library-filter-grid">
              <div className="library-filter-field">
                <span>Game / App</span>
                <Dropdown
                  label="Filter by game"
                  className="dropdown-compact"
                  value={activeGame}
                  options={games.map(
                    (g) =>
                      [
                        g,
                        g === 'ALL'
                          ? `All Games (${clips.length})`
                          : `${g} (${gameCounts.get(g) ?? 0})`,
                      ] as const,
                  )}
                  onChange={setSelectedGame}
                />
              </div>

              <div className="library-filter-field">
                <span>Group by</span>
                <Dropdown
                  label="Group clips by"
                  className="dropdown-compact"
                  value={groupBy}
                  options={[
                    ['none', 'No grouping'] as const,
                    ['day', 'Day'] as const,
                    ['game', 'Game / App'] as const,
                  ]}
                  onChange={setGroupBy}
                />
              </div>

              <div className="library-filter-field">
                <span>Sort by</span>
                <Dropdown
                  label="Sort clips by"
                  className="dropdown-compact"
                  value={sortBy}
                  options={[
                    ['newest', 'Newest first'] as const,
                    ['oldest', 'Oldest first'] as const,
                    ['longest', 'Longest first'] as const,
                    ['shortest', 'Shortest first'] as const,
                    ['largest', 'Largest file'] as const,
                    ['smallest', 'Smallest file'] as const,
                  ]}
                  onChange={setSortBy}
                />
              </div>

              <div className="library-filter-field">
                <span>Date</span>
                <Dropdown
                  label="Filter by date"
                  className="dropdown-compact"
                  value={dateFilter}
                  options={[
                    ['any', 'Any time'] as const,
                    ['today', 'Today'] as const,
                    ['7d', 'Last 7 days'] as const,
                    ['30d', 'Last 30 days'] as const,
                  ]}
                  onChange={setDateFilter}
                />
              </div>

              <div className="library-filter-field">
                <span>Length</span>
                <Dropdown
                  label="Filter by length"
                  className="dropdown-compact"
                  value={lengthFilter}
                  options={[
                    ['any', 'Any length'] as const,
                    ['short', 'Under 30s'] as const,
                    ['medium', '30s – 2 min'] as const,
                    ['long', 'Over 2 min'] as const,
                  ]}
                  onChange={setLengthFilter}
                />
              </div>

              {!activeCollection && collections.length > 0 && (
                <div className="library-filter-field">
                  <span>Collection</span>
                  <Dropdown
                    label="Filter by collection"
                    className="dropdown-compact"
                    value={activeFilterCollectionId}
                    options={[
                      ['ALL', 'All Collections'] as const,
                      ...collections.map(
                        (c) => [c.id, `${c.name} (${c.clip_count ?? 0})`] as const,
                      ),
                    ]}
                    onChange={setFilterCollectionId}
                  />
                </div>
              )}

              <div className="library-filter-field">
                <span>Format</span>
                <Dropdown
                  label="Filter by format"
                  className="dropdown-compact"
                  value={formatFilter}
                  options={[
                    ['any', 'All formats'] as const,
                    ['landscape', 'Landscape'] as const,
                    ['vertical', 'Vertical'] as const,
                    ['hdr', 'HDR only'] as const,
                  ]}
                  onChange={setFormatFilter}
                />
              </div>
            </div>

            <div className="row-between" style={{ gap: 8, flexWrap: 'wrap' }}>
              <div className="row-wrap" style={{ gap: 6 }}>
                {!favoritesOnly && (
                  <button
                    type="button"
                    className={`button timeline-mini-btn ${filterFavorites ? 'button-primary' : ''}`}
                    aria-pressed={filterFavorites}
                    onClick={() => setFilterFavorites((v) => !v)}
                  >
                    <Star size={11} /> Favorites only
                  </button>
                )}
                <button
                  type="button"
                  className={`button timeline-mini-btn ${filterUnwatched ? 'button-primary' : ''}`}
                  aria-pressed={filterUnwatched}
                  onClick={() => setFilterUnwatched((v) => !v)}
                >
                  Unwatched only
                </button>
              </div>
              <div className="row-wrap" style={{ gap: 6 }}>
                {(activeFilterChips.length > 0 || query.trim().length > 0) &&
                  (savingSmartFilterName !== null ? (
                    <form
                      className="row"
                      style={{ gap: 4 }}
                      onSubmit={(e) => {
                        e.preventDefault();
                        handleSaveSmartFilter();
                      }}
                    >
                      <input
                        autoFocus
                        type="text"
                        className="text-input"
                        style={{ minHeight: 26, width: 150, fontSize: 12, padding: '2px 8px' }}
                        placeholder="Filter name…"
                        maxLength={60}
                        value={savingSmartFilterName}
                        onChange={(e) => setSavingSmartFilterName(e.target.value)}
                        onKeyDown={(e) => {
                          if (e.key === 'Escape') setSavingSmartFilterName(null);
                        }}
                      />
                      <button type="submit" className="button button-primary timeline-mini-btn">
                        Save
                      </button>
                    </form>
                  ) : (
                    <button
                      type="button"
                      className="button timeline-mini-btn"
                      onClick={() => setSavingSmartFilterName('')}
                    >
                      <Bookmark size={11} /> Save Filter…
                    </button>
                  ))}
                {activeFilterChips.length > 0 && (
                  <button
                    type="button"
                    className="button button-quiet timeline-mini-btn"
                    onClick={clearAllFilters}
                  >
                    <RotateCcw size={11} /> Reset filters
                  </button>
                )}
              </div>
            </div>
          </div>
        </div>
      )}

      {smartFilters.length > 0 && (
        <div className="library-smart-filters" aria-label="Saved smart filters">
          <span className="muted" style={{ fontSize: 11.5 }}>
            Saved:
          </span>
          {smartFilters.map((preset) => (
            <span key={preset.id} className="smart-filter-pill">
              <button
                type="button"
                className="smart-filter-apply"
                onClick={() => applySmartFilter(preset)}
              >
                <Bookmark size={11} /> {preset.name}
              </button>
              <button
                type="button"
                className="icon-button"
                style={{ width: 16, height: 16 }}
                aria-label={`Delete saved filter ${preset.name}`}
                onClick={() => handleDeleteSmartFilter(preset.id)}
              >
                <X size={10} />
              </button>
            </span>
          ))}
        </div>
      )}

      {activeFilterChips.length > 0 && (
        <div className="library-active-chips">
          {activeFilterChips.map((chip) => (
            <span key={chip.id} className="badge library-filter-chip">
              {chip.label}
              <button
                type="button"
                className="icon-button"
                style={{ width: 14, height: 14 }}
                aria-label={`Clear ${chip.label}`}
                onClick={chip.clear}
              >
                <X size={10} />
              </button>
            </span>
          ))}
          <button
            type="button"
            className="button button-quiet timeline-mini-btn"
            onClick={clearAllFilters}
          >
            Clear all
          </button>
        </div>
      )}

      {(filteredClips.length === 0 || groupBy !== 'none') && (
        <div className="grid-3 clip-grid saving-grid">
          <SaveCards />
        </div>
      )}
      {filteredClips.length === 0 ? (
        hasPending ? null : (
          <div className="empty-state">
            <Film size={28} />
            <div className="empty-state-title">
              {clips.length === 0
                ? 'No clips yet'
                : activeCollection && collectionIds?.size === 0
                  ? 'This collection is empty'
                  : favoritesOnly && !clips.some((c) => c.is_favorite)
                    ? 'No favorites yet'
                    : 'No clips match'}
            </div>
            <div className="empty-state-description">
              {clips.length === 0
                ? saveHint
                  ? `${saveHint}.`
                  : 'Press Save Replay to save what just happened.'
                : activeCollection && collectionIds?.size === 0
                  ? 'Tick clips in Clips, then choose Add to collection.'
                  : favoritesOnly && !clips.some((c) => c.is_favorite)
                    ? 'Star a clip to add it here.'
                    : 'Try another search or adjust your filters.'}
            </div>
            {activeFilterChips.length > 0 && (
              <button
                type="button"
                className="button"
                style={{ marginTop: 12 }}
                onClick={clearAllFilters}
              >
                <RotateCcw size={12} /> Reset filters
              </button>
            )}
          </div>
        )
      ) : (
        <div className="stack-md">
          {grouped.map(([sectionTitle, list], sectionIndex) => (
            <div key={sectionTitle}>
              {groupBy !== 'none' && (
                <div className="section-title">
                  {groupBy === 'day' ? sessionTitle(sectionTitle) : sectionTitle}
                </div>
              )}
              <ClipPages
                first={sectionIndex === 0}
                leading={groupBy === 'none' ? <SaveCards /> : null}
                clips={list}
              >
                {(clip) => {
                  const displayTitle = clip.title?.trim() || clip.game_name;
                  const isRenamed = Boolean(
                    clip.title?.trim() && clip.title.trim() !== clip.game_name,
                  );
                  const isVertical = clip.height > clip.width && clip.width > 0;
                  const resLabel = isVertical
                    ? `${clip.width}p Vertical`
                    : clip.height > 0
                      ? `${clip.height}p`
                      : '';
                  const facecam = cameraTrack(clip.health_json);
                  const fpsLabel = clip.fps > 0 ? `${Math.round(clip.fps)}fps` : '';
                  const isRenamingThis = renamingClipId === clip.id;
                  return (
                    <div
                      key={clip.id}
                      className={`selectable-card ${selectedSet.has(clip.id) ? 'is-selected' : ''} ${inSelectMode ? 'is-select-mode' : ''}`}
                      role="group"
                      aria-label={displayTitle}
                      tabIndex={-1}
                      onContextMenu={(e) => {
                        if (isRenamingThis || inSelectMode) return;
                        e.preventDefault();
                        clipMenu(clip, e.currentTarget, { x: e.clientX, y: e.clientY });
                      }}
                      onClick={(e) => {
                        if (isRenamingThis) return;
                        if (inSelectMode || e.ctrlKey || e.metaKey || e.shiftKey) {
                          toggleSelectClip(clip.id, e.shiftKey);
                        } else {
                          openClipInEditor(clip.id);
                        }
                      }}
                    >
                      <div
                        style={{
                          position: 'relative',
                          aspectRatio: '16 / 9',
                          background: 'var(--surface-stage)',
                          borderRadius: 6,
                          overflow: 'hidden',
                          display: 'flex',
                          alignItems: 'center',
                          justifyContent: 'center',
                        }}
                      >
                        <div
                          className="clip-thumb-open"
                          role="button"
                          tabIndex={0}
                          aria-label={
                            (inSelectMode ? 'Toggle selection for ' : 'Open ') + displayTitle
                          }
                          aria-pressed={inSelectMode ? selectedSet.has(clip.id) : undefined}
                          onKeyDown={(e) => {
                            if (isRenamingThis || e.target !== e.currentTarget) return;

                            if (
                              !inSelectMode &&
                              (e.key === 'ContextMenu' || (e.shiftKey && e.key === 'F10'))
                            ) {
                              e.preventDefault();
                              clipMenu(clip, e.currentTarget);
                              return;
                            }
                            if (!inSelectMode && e.key === 'F2') {
                              e.preventDefault();
                              rename(clip);
                              return;
                            }
                            if (e.key === 'Enter' || e.key === ' ') {
                              e.preventDefault();
                              if (inSelectMode) {
                                toggleSelectClip(clip.id, e.shiftKey);
                              } else {
                                openClipInEditor(clip.id);
                              }
                            }
                          }}
                        >
                          {windowVisible && <ClipThumb clip={clip} paused={inGame} />}
                        </div>
                        {!inSelectMode && !isRenamingThis && undoTarget?.clipId === clip.id && (
                          <UndoVoiceSave id={undoTarget.id} />
                        )}
                        {unseenSet.has(clip.id) && (
                          <NewClipSeenSentinel
                            clipId={clip.id}
                            enabled={windowVisible && !inGame}
                            onSeen={handleMarkClipSeen}
                          />
                        )}
                        {(highlightedNewSet.has(clip.id) || clip.is_hdr || facecam) && (
                          <div className="clip-thumb-badges">
                            {highlightedNewSet.has(clip.id) && (
                              <span className="badge clip-new-badge">New</span>
                            )}
                            {clip.is_hdr && <span className="badge badge-info">HDR</span>}
                            {facecam && (
                              <span
                                title={`Separate camera track · ${formatBytes(facecam.bytes)}`}
                                className="badge badge-info"
                              >
                                Facecam
                              </span>
                            )}
                          </div>
                        )}
                      </div>

                      <div className="row-between" style={{ gap: 6 }}>
                        <div className="row clip-card-title">
                          {inSelectMode && (
                            <input
                              type="checkbox"
                              aria-label={`Select ${displayTitle}`}
                              title="Select"
                              checked={selectedSet.has(clip.id)}
                              onClick={(e) => e.stopPropagation()}
                              onChange={() => toggleSelectClip(clip.id)}
                            />
                          )}{' '}
                          {isRenamingThis ? (
                            <input
                              autoFocus
                              type="text"
                              className="clip-rename-input"
                              aria-label="Clip name"
                              maxLength={120}
                              placeholder={clip.game_name}
                              value={renameClipDraft}
                              onClick={(e) => e.stopPropagation()}
                              onChange={(e) => setRenameClipDraft(e.target.value)}
                              onBlur={() => void commitClipRename(clip)}
                              onKeyDown={(e) => {
                                e.stopPropagation();
                                if (e.key === 'Enter') {
                                  e.preventDefault();
                                  void commitClipRename(clip);
                                } else if (e.key === 'Escape') {
                                  e.preventDefault();
                                  setRenamingClipId(null);
                                }
                              }}
                            />
                          ) : (
                            <strong
                              style={{
                                fontSize: 13,
                                overflow: 'hidden',
                                textOverflow: 'ellipsis',
                                whiteSpace: 'nowrap',
                              }}
                              title={displayTitle}
                            >
                              {displayTitle}
                            </strong>
                          )}
                        </div>
                        <div className="row clip-card-actions">
                          {!inSelectMode && !isRenamingThis && (
                            <>
                              {' '}
                              <button
                                type="button"
                                className="icon-button"
                                aria-label={`Quick Share ${displayTitle}`}
                                aria-haspopup="dialog"
                                title="Quick Share"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  share(clip.id);
                                }}
                              >
                                <Share2 size={13} />
                              </button>
                              <button
                                type="button"
                                className="icon-button"
                                aria-label={'Edit ' + displayTitle}
                                title="Edit clip"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  openClipInEditor(clip.id);
                                }}
                              >
                                <Pencil size={13} />
                              </button>
                              <button
                                type="button"
                                className="icon-button"
                                aria-label="Favorite clip"
                                aria-pressed={clip.is_favorite}
                                onClick={(e) => void handleToggleFav(e, clip.id)}
                              >
                                <Star
                                  size={13}
                                  fill={clip.is_favorite ? '#ededed' : 'none'}
                                  color={clip.is_favorite ? '#ededed' : 'currentColor'}
                                />
                              </button>
                              <button
                                type="button"
                                className="icon-button"
                                aria-label={'More options for ' + displayTitle}
                                title="More options"
                                aria-haspopup="menu"
                                onClick={(e) => {
                                  e.stopPropagation();
                                  clipMenu(clip, e.currentTarget);
                                }}
                              >
                                <Ellipsis size={15} />
                              </button>
                            </>
                          )}
                        </div>
                      </div>

                      <div className="clip-card-meta-row tabular">
                        {isRenamed && (
                          <span
                            className="clip-card-app-pill"
                            title={`Recorded from ${clip.game_name}`}
                          >
                            {clip.game_name}
                          </span>
                        )}
                        <span>
                          {[resLabel, fpsLabel, formatBytes(clipStorageBytes(clip))]
                            .filter(Boolean)
                            .join(' · ')}
                        </span>
                        <span style={{ marginLeft: 'auto' }}>
                          {formatClipDate(clip.created_at)}
                        </span>
                      </div>

                      {(() => {
                        const warning = captureWarning(clip.health_json);
                        return warning ? (
                          <div className="row-wrap" style={{ gap: 4 }}>
                            <span className="badge badge-warn" style={{ whiteSpace: 'normal' }}>
                              {warning}
                            </span>
                          </div>
                        ) : null;
                      })()}
                    </div>
                  );
                }}
              </ClipPages>
            </div>
          ))}
          {hasMore && (
            <div ref={moreRef} className="row" style={{ justifyContent: 'center' }}>
              <button
                type="button"
                className="button button-quiet"
                onClick={() => setRenderLimit((n) => n + CLIPS_PER_PAGE)}
              >
                Show more ({filteredClips.length - renderLimit} left)
              </button>
            </div>
          )}
        </div>
      )}

      {stitchModalOpen && selectedClipsOrdered.length >= 2 && (
        <StitchModal
          clips={selectedClipsOrdered}
          onClose={() => setStitchModalOpen(false)}
          onSuccess={(msg) => {
            setSelectedIds([]);
            pushToast('success', msg);
            void refreshLibrary();
          }}
          onError={(msg) => pushToast('error', msg)}
        />
      )}

      {relinkModalOpen && (
        <RelinkModal
          initialReport={missingReport}
          onClose={() => setRelinkModalOpen(false)}
          onRelinked={(relinked, stillMissing) => {
            pushToast(
              'success',
              stillMissing > 0
                ? `Relinked ${relinked} ${relinked === 1 ? 'clip' : 'clips'} (${stillMissing} still missing).`
                : `Relinked ${relinked} ${relinked === 1 ? 'clip' : 'clips'}.`,
            );
            setMissingBannerDismissed(false);
            void refreshLibrary();
          }}
          onError={(msg) => pushToast('error', msg)}
        />
      )}
    </div>
  );
});
