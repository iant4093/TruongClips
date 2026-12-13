import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  Film,
  FolderMinus,
  FolderOpen,
  FolderPlus,
  Layers,
  Pencil,
  Search,
  Star,
  Trash2,
} from 'lucide-react';
import { displayHotkey, formatBytes, formatSeconds } from '../lib/format';
import * as api from '../lib/tauri';
import { getCachedThumbnail, setCachedThumbnail, thumbCacheKey } from '../lib/thumbCache';
import { useStudioStore } from '../store/useStudioStore';
import type { ClipRecord, LibrarySearchHit } from '../types/ipc';
import { Dropdown } from './Dropdown';

function formatDuration(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${s.toString().padStart(2, '0')}`;
}

// Mounts the card's <video> only while the card is on (or near) screen, so a library with
// hundreds of clips doesn't keep hundreds of decoders and metadata loads alive.
// Each card shows a small saved still. The video itself loads only while the pointer is on the
// card, so a library of hundreds of clips never holds hundreds of video decoders.
const ClipThumb: React.FC<{ clip: ClipRecord }> = ({ clip }) => {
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
    if (!nearViewport || thumbDone) return;
    let cancelled = false;
    api
      .clipThumbnail(clip.id)
      .then((path) => {
        if (path) setCachedThumbnail(cacheKey, path);
        if (!cancelled) setThumb(path);
      })
      .catch(() => undefined)
      .finally(() => {
        if (!cancelled) setThumbDone(true);
      });
    return () => {
      cancelled = true;
    };
  }, [nearViewport, thumbDone, clip.id, cacheKey]);

  const showVideo = nearViewport && hovered && !videoFailed;
  const noPicture = thumbDone && !thumb && (videoFailed || !hovered);
  const totalMs =
    videoDurationSec !== null && Number.isFinite(videoDurationSec) && videoDurationSec > 0
      ? videoDurationSec * 1000
      : clip.duration_ms;
  const isScrubbing = hovered && scrubRatio !== null && !videoFailed && totalMs > 0;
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
        if (video && Number.isFinite(video.duration) && video.duration > 0) {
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
        <video
          src={`${api.toAssetUrl(clip.file_path)}?v=${clip.file_size_bytes}-${clip.duration_ms}`}
          muted
          preload="metadata"
          onError={() => setVideoFailed(true)}
          onLoadedData={() => setVideoReady(true)}
          onSeeked={() => setVideoReady(true)}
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
          <span
            className="thumb-scrub-pill tabular"
            style={{ left: `${tipLeftPct.toFixed(2)}%` }}
          >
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

function droppedFrames(healthJson: string): number {
  try {
    const parsed = JSON.parse(healthJson) as { dropped_frames?: number };
    return parsed.dropped_frames ?? 0;
  } catch {
    return 0;
  }
}

/** "session-20261210" -> "Dec 10, 2026"; other names pass through. */
function sessionTitle(key: string): string {
  const m = /^session-(\d{4})(\d{2})(\d{2})$/.exec(key);
  if (!m) return key;
  const d = new Date(Number(m[1]), Number(m[2]) - 1, Number(m[3]));
  return d.toLocaleDateString(undefined, { weekday: 'short', month: 'short', day: 'numeric', year: 'numeric' });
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

const CLIPS_PER_PAGE = 90;

export const LibraryView: React.FC = () => {
  const {
    clips,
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
    startDaemon,
    pingDaemon,
    stopCompetingRecorder,
    pushToast,
  } = useStudioStore();

  const activeCollection = libraryScope.startsWith('col:')
    ? (collections.find((c) => `col:${c.id}` === libraryScope) ?? null)
    : null;
  const favoritesOnly = libraryScope === 'favorites';
  // Clip ids in the open collection; null while loading or when no collection is open.
  const [collectionIds, setCollectionIds] = useState<Set<string> | null>(null);
  const [renaming, setRenaming] = useState<string | null>(null);
  const [confirmDeleteCollection, setConfirmDeleteCollection] = useState(false);
  const [newCollectionForSelection, setNewCollectionForSelection] = useState<string | null>(null);

  const [query, setQuery] = useState('');
  const [ftsHits, setFtsHits] = useState<LibrarySearchHit[] | null>(null);
  const [selectedGame, setSelectedGame] = useState<string>('ALL');
  const [groupBySession, setGroupBySession] = useState(false);
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const selectedSet = useMemo(() => new Set(selectedIds), [selectedIds]);
  const inSelectMode = selectedIds.length > 0;
  const lastSelectedIdRef = useRef<string | null>(null);
  // Cards are drawn a page at a time as you scroll, so a library of thousands stays quick.
  const [renderLimit, setRenderLimit] = useState(CLIPS_PER_PAGE);
  const moreRef = useRef<HTMLDivElement | null>(null);
  const [stitching, setStitching] = useState(false);
  const [importing, setImporting] = useState(false);
  const searchSeqRef = useRef(0);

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

  const handleStitchMontage = async () => {
    if (stitching || selectedIds.length < 2) return;
    setStitching(true);
    try {
      const out = await api.pickSavePath('Save joined video', 'TruongClips_Montage.mp4', [
        { name: 'Video Clip', extensions: ['mp4', 'mkv', 'mov'] },
      ]);
      if (!out) return;
      await api.stitchMontage(selectedIds, out);
      setSelectedIds([]);
      pushToast('success', 'Joined video saved and added to Clips.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', `Couldn't join the clips: ${String(err)}`);
    } finally {
      setStitching(false);
    }
  };

  const saveHint = config
    ? `Press ${displayHotkey(config.hotkeys.save_replay, appInfo?.platform === 'mac_os')} to save the last ${formatSeconds(config.buffer.duration_secs)}`
    : '';

  const games = useMemo(() => {
    const set = new Set<string>();
    clips.forEach((c) => set.add(c.game_name));
    return ['ALL', ...Array.from(set).sort()];
  }, [clips]);

  const activeGame = games.includes(selectedGame) ? selectedGame : 'ALL';

  const filteredClips = useMemo(() => {
    const q = query.trim().toLowerCase();
    const ftsIds = ftsHits ? new Set(ftsHits.map((h) => h.clip_id)) : null;

    return clips.filter((clip) => {
      if (activeGame !== 'ALL' && clip.game_name !== activeGame) return false;
      if (favoritesOnly && !clip.is_favorite) return false;
      if (activeCollection && !collectionIds?.has(clip.id)) return false;
      if (!q) return true;
      if (clip.game_name.toLowerCase().includes(q)) return true;
      if (clip.file_path.toLowerCase().includes(q)) return true;
      if (ftsIds?.has(clip.id)) return true;
      return false;
    });
  }, [clips, activeGame, favoritesOnly, activeCollection, collectionIds, query, ftsHits]);

  const shownCount = filteredClips.length;
  const filteredCountLabel = `${shownCount} ${shownCount === 1 ? 'clip' : 'clips'}`;

  useEffect(() => {
    setSelectedIds([]);
    setNewCollectionForSelection(null);
  }, [libraryScope]);

  useEffect(() => {
    setRenderLimit(CLIPS_PER_PAGE);
  }, [activeGame, favoritesOnly, libraryScope, query, groupBySession]);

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
    if (!groupBySession) {
      return [['All Clips', shown] as const];
    }
    const map = new Map<string, ClipRecord[]>();
    for (const clip of shown) {
      const key = clip.session_id ?? 'Other clips';
      const arr = map.get(key) ?? [];
      arr.push(clip);
      map.set(key, arr);
    }
    return Array.from(map.entries());
  }, [filteredClips, groupBySession, renderLimit]);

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
    try {
      await api.toggleFavorite(clipId);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleDelete = async (e: React.MouseEvent, clipId: string) => {
    e.stopPropagation();
    try {
      await api.softDeleteClip(clipId);
      // Remove from the visible list and selection in the same render frame so cards never flash.
      removeClipsLocally([clipId]);
      setSelectedIds((prev) => prev.filter((id) => id !== clipId));
      pushToast('info', 'Moved to Recently Deleted.');
      void refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleBulkDelete = async () => {
    if (selectedIds.length === 0) return;
    const idsToDelete = [...selectedIds];
    const count = idsToDelete.length;
    try {
      await Promise.all(idsToDelete.map((clipId) => api.softDeleteClip(clipId)));
      // Clear selection and remove all deleted cards atomically in one frame (zero flash).
      removeClipsLocally(idsToDelete);
      setSelectedIds([]);
      setNewCollectionForSelection(null);
      pushToast(
        'info',
        `Moved ${count} ${count === 1 ? 'clip' : 'clips'} to Recently Deleted.`,
      );
      void refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
      void refreshLibrary();
    }
  };

  const handleRevealFile = async (e: React.MouseEvent, filePath: string) => {
    e.stopPropagation();
    if (!api.isTauriRuntime()) return;
    try {
      await api.revealInFolder(filePath);
    } catch (err) {
      pushToast('error', String(err));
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
            <h2>{activeCollection ? activeCollection.name : favoritesOnly ? 'Favorites' : 'Clips'}</h2>
          )}
          <div className="view-subtitle tabular">
            {filteredCountLabel}
            {saveHint && !activeCollection && !favoritesOnly ? ` · ${saveHint}` : ''}
          </div>
        </div>
        <div className="view-actions">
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
            <button type="button" className="button" onClick={() => setConfirmDeleteCollection(false)}>
              Keep It
            </button>
          </div>
        </div>
      )}

      {!daemonConnected && (
        <div className="warn-banner">
          <span>The recorder is off. Replays and hotkeys won&apos;t work until it starts.</span>
          <div className="row" style={{ gap: 6 }}>
            <button type="button" className="button button-primary" onClick={() => void startDaemon()}>
              Start Recorder
            </button>
            <button type="button" className="button" onClick={() => void pingDaemon()}>
              Check Again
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
                disabled={stitching}
                onClick={() => void handleStitchMontage()}
              >
                {stitching ? 'Joining…' : 'Join into One Video'}
              </button>
            )}
            <button
              type="button"
              className="button button-danger"
              onClick={() => void handleBulkDelete()}
            >
              <Trash2 size={13} /> Delete ({selectedIds.length})
            </button>
            <button
              type="button"
              className="button"
              onClick={() => {
                setSelectedIds([]);
                setNewCollectionForSelection(null);
              }}
            >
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
              type="text"
              aria-label="Search clips, bookmarks, and captions"
              className="text-input"
              style={{ paddingLeft: 30 }}
              placeholder="Search clips"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </div>
        </div>

        <div className="row-wrap">
          <button
            type="button"
            className={`button ${groupBySession ? 'button-primary' : ''}`}
            aria-pressed={groupBySession}
            onClick={() => setGroupBySession((v) => !v)}
          >
            <Layers size={13} /> Group by Day
          </button>
        </div>
      </div>

      {games.length > 2 && (
        <div className="segmented-control" style={{ marginBottom: 16 }}>
          {games.map((g) => (
            <button
              key={g}
              type="button"
              className="button"
              aria-pressed={activeGame === g}
              onClick={() => setSelectedGame(g)}
            >
              {g === 'ALL' ? 'All Games' : g}
            </button>
          ))}
        </div>
      )}

      {filteredClips.length === 0 ? (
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
              ? (saveHint ? `${saveHint}.` : 'Press Save Replay to save what just happened.')
              : activeCollection && collectionIds?.size === 0
                ? 'Tick clips in Clips, then choose Add to collection.'
                : favoritesOnly && !clips.some((c) => c.is_favorite)
                  ? 'Star a clip to add it here.'
                  : 'Try another search.'}
          </div>
        </div>
      ) : (
        <div className="stack-md">
          {grouped.map(([sectionTitle, list]) => (
            <div key={sectionTitle}>
              {groupBySession && <div className="section-title">{sessionTitle(sectionTitle)}</div>}
              <div className="grid-3">
                {list.map((clip) => (
                  <div
                    key={clip.id}
                    className={`selectable-card ${selectedSet.has(clip.id) ? 'is-selected' : ''} ${inSelectMode ? 'is-select-mode' : ''}`}
                    role="button"
                    tabIndex={0}
                    onClick={(e) => {
                      if (inSelectMode || e.ctrlKey || e.metaKey || e.shiftKey) {
                        toggleSelectClip(clip.id, e.shiftKey);
                      } else {
                        openClipInEditor(clip.id);
                      }
                    }}
                    onKeyDown={(e) => {
                      if (e.target !== e.currentTarget) return;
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
                      <ClipThumb clip={clip} />
                      {clip.is_hdr && (
                        <span
                          className="badge badge-info"
                          style={{ position: 'absolute', left: 6, top: 6, pointerEvents: 'none' }}
                        >
                          HDR
                        </span>
                      )}
                    </div>

                    <div className="row-between" style={{ gap: 6 }}>
                      <div className="row" style={{ gap: 6 }}>
                        <input
                          type="checkbox"
                          aria-label={`Select ${clip.game_name}`}
                          title="Select"
                          checked={selectedSet.has(clip.id)}
                          onClick={(e) => e.stopPropagation()}
                          onChange={() => toggleSelectClip(clip.id)}
                        />
                        <strong style={{ fontSize: 13 }}>{clip.game_name}</strong>
                      </div>
                      <div className="row" style={{ gap: 2 }}>
                        {api.isTauriRuntime() && (
                          <button
                            type="button"
                            className="icon-button"
                            aria-label="Open file location"
                            title="Open file location"
                            onClick={(e) => void handleRevealFile(e, clip.file_path)}
                          >
                            <FolderOpen size={13} />
                          </button>
                        )}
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
                        {activeCollection && (
                          <button
                            type="button"
                            className="icon-button"
                            aria-label="Remove from collection"
                            title="Remove from collection"
                            onClick={(e) => {
                              e.stopPropagation();
                              void handleRemoveFromCollection([clip.id]);
                            }}
                          >
                            <FolderMinus size={13} />
                          </button>
                        )}
                        <button
                          type="button"
                          className="icon-button"
                          aria-label="Move to Recently Deleted"
                          title="Move to Recently Deleted"
                          onClick={(e) => void handleDelete(e, clip.id)}
                        >
                          <Trash2 size={13} />
                        </button>
                      </div>
                    </div>

                    <div className="row-between muted tabular" style={{ fontSize: 11 }}>
                      <span>{formatClipDate(clip.created_at)}</span>
                      <span>
                        {clip.height > clip.width && clip.width > 0
                          ? `${clip.width}p Vertical`
                          : `${clip.height}p`}{' '}
                        · {formatBytes(clip.file_size_bytes)}
                      </span>
                    </div>

                    {droppedFrames(clip.health_json) > 0 && (
                      <div className="row-wrap" style={{ gap: 4 }}>
                        <span className="badge badge-warn">
                          {droppedFrames(clip.health_json)} dropped frames
                        </span>
                      </div>
                    )}
                  </div>
                ))}
              </div>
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
    </div>
  );
};
