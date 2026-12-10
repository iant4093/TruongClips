import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  CircleDot,
  Film,
  FolderPlus,
  Layers,
  Play,
  Plus,
  RotateCcw,
  Search,
  Star,
  Trash2,
} from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { ClipRecord, LibrarySearchHit } from '../types/ipc';

function formatDuration(ms: number): string {
  const totalSec = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(totalSec / 60);
  const s = totalSec % 60;
  return `${m}:${s.toString().padStart(2, '0')}`;
}

// Mounts the card's <video> only while the card is on (or near) screen, so a library with
// hundreds of clips doesn't keep hundreds of decoders and metadata loads alive.
const ClipThumb: React.FC<{ clip: ClipRecord }> = ({ clip }) => {
  const boxRef = useRef<HTMLDivElement | null>(null);
  const [nearViewport, setNearViewport] = useState(
    () => typeof IntersectionObserver === 'undefined',
  );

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

  return (
    <div ref={boxRef} style={{ width: '100%', height: '100%' }}>
      {nearViewport && (
        <video
          src={`${api.toAssetUrl(clip.file_path)}?v=${clip.file_size_bytes}-${clip.duration_ms}`}
          muted
          preload="metadata"
          onLoadedMetadata={(e) => {
            if (
              clip.cover_frame_ms &&
              clip.cover_frame_ms > 0 &&
              Number.isFinite(e.currentTarget.duration)
            ) {
              e.currentTarget.currentTime = Math.min(
                e.currentTarget.duration,
                clip.cover_frame_ms / 1000,
              );
            }
          }}
          style={{ width: '100%', height: '100%', objectFit: 'cover' }}
        />
      )}
    </div>
  );
};

function formatBytes(bytes: number): string {
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(0)} KB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
  return `${(bytes / 1024 ** 3).toFixed(2)} GB`;
}

function parseHealthBadge(healthJson: string, fps: number): string {
  try {
    const parsed = JSON.parse(healthJson) as { dropped_frames?: number; avg_fps?: number };
    const dropped = parsed.dropped_frames ?? 0;
    const avg = parsed.avg_fps ?? fps;
    return `${dropped} dropped · ${avg.toFixed(0)} fps`;
  } catch {
    return `${fps.toFixed(0)} fps`;
  }
}

export const LibraryView: React.FC = () => {
  const {
    clips,
    collections,
    daemonConnected,
    daemonStatus,
    competingRecorders,
    openClipInEditor,
    refreshLibrary,
    startDaemon,
    pingDaemon,
    triggerSaveReplay,
    toggleRecording,
    stopCompetingRecorder,
    pushToast,
  } = useStudioStore();

  const [query, setQuery] = useState('');
  const [ftsHits, setFtsHits] = useState<LibrarySearchHit[] | null>(null);
  const [selectedGame, setSelectedGame] = useState<string>('ALL');
  const [favoritesOnly, setFavoritesOnly] = useState(false);
  const [groupBySession, setGroupBySession] = useState(false);
  const [selectedIds, setSelectedIds] = useState<string[]>([]);
  const [stitching, setStitching] = useState(false);
  const [newCollectionName, setNewCollectionName] = useState('');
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
        .searchLibrary(trimmed, 50)
        .then((hits) => {
          if (searchSeqRef.current === seq) setFtsHits(hits);
        })
        .catch(() => {
          if (searchSeqRef.current === seq) setFtsHits(null);
        });
    }, 150);
    return () => window.clearTimeout(timer);
  }, [query]);

  const toggleSelectClip = (clipId: string) => {
    setSelectedIds((prev) =>
      prev.includes(clipId) ? prev.filter((id) => id !== clipId) : [...prev, clipId],
    );
  };

  const handleStitchMontage = async () => {
    if (stitching || selectedIds.length < 2) return;
    setStitching(true);
    try {
      const out = await api.pickSavePath('Save Stitched Montage', 'TruongClips_Montage.mp4', [
        { name: 'Video Clip', extensions: ['mp4', 'mkv', 'mov'] },
      ]);
      if (!out) return;
      await api.stitchMontage(selectedIds, out);
      setSelectedIds([]);
      pushToast('success', `Montage stitched and added to Library: ${out}`);
      await refreshLibrary();
    } catch (err) {
      pushToast('error', `Montage stitch failed: ${String(err)}`);
    } finally {
      setStitching(false);
    }
  };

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
      if (!q) return true;
      if (clip.game_name.toLowerCase().includes(q)) return true;
      if (clip.file_path.toLowerCase().includes(q)) return true;
      if (ftsIds?.has(clip.id)) return true;
      return false;
    });
  }, [clips, activeGame, favoritesOnly, query, ftsHits]);

  const grouped = useMemo(() => {
    if (!groupBySession) {
      return [['All Clips', filteredClips] as const];
    }
    const map = new Map<string, ClipRecord[]>();
    for (const clip of filteredClips) {
      const key = clip.session_id ?? 'Ungrouped Session';
      const arr = map.get(key) ?? [];
      arr.push(clip);
      map.set(key, arr);
    }
    return Array.from(map.entries());
  }, [filteredClips, groupBySession]);

  const handleImportFolder = async () => {
    if (importing) return;
    setImporting(true);
    try {
      const dir = await api.pickFolder('Import Existing NVIDIA / Video Clips Folder');
      if (!dir) return;
      const res = await api.importFolder(dir);
      pushToast(
        'success',
        `Imported ${res.imported} clips in place (${res.skipped_existing} already indexed).`,
      );
      await refreshLibrary();
    } catch (err) {
      pushToast('error', `Folder import failed: ${String(err)}`);
    } finally {
      setImporting(false);
    }
  };

  const handleCreateCollection = async () => {
    if (!newCollectionName.trim()) return;
    try {
      await api.createCollection(newCollectionName.trim());
      setNewCollectionName('');
      pushToast('success', 'Collection created.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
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
      setSelectedIds((prev) => prev.filter((id) => id !== clipId));
      pushToast('info', 'Moved clip to Recently Deleted.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  return (
    <div className="view-content">
      <div className="view-header">
        <div>
          <h2>Clip Library</h2>
          <div className="view-subtitle tabular">
            {clips.length} indexed clips · SQLite WAL + FTS5 subtitles &amp; bookmarks search
          </div>
        </div>
        <div className="view-actions">
          <button
            type="button"
            className="button"
            disabled={importing}
            onClick={() => void handleImportFolder()}
          >
            <FolderPlus size={14} /> {importing ? 'Scanning…' : 'Import NVIDIA Folder'}
          </button>
          <button
            type="button"
            className="button"
            disabled={!daemonConnected}
            onClick={() => void toggleRecording()}
          >
            <CircleDot size={14} />
            {daemonStatus?.state === 'recording_session' ? 'Stop Recording' : 'Record Session'}
          </button>
          <button
            type="button"
            className="button button-primary"
            disabled={!daemonConnected}
            onClick={() => void triggerSaveReplay()}
          >
            <RotateCcw size={14} /> Save Replay
          </button>
        </div>
      </div>

      {!daemonConnected && (
        <div className="warn-banner">
          <span>
            Background daemon is offline. Start <code className="mono">truongclips-daemon</code>{' '}
            for live instant-replay buffering and global hotkeys.
          </span>
          <div className="row" style={{ gap: 6 }}>
            <button type="button" className="button button-primary" onClick={() => void startDaemon()}>
              Start Daemon
            </button>
            <button type="button" className="button" onClick={() => void pingDaemon()}>
              Retry IPC
            </button>
          </div>
        </div>
      )}

      {selectedIds.length >= 2 && (
        <div className="ok-banner row-between">
          <span>{selectedIds.length} clips selected for Quick Montage Stitcher</span>
          <div className="row" style={{ gap: 6 }}>
            <button
              type="button"
              className="button button-primary"
              disabled={stitching}
              onClick={() => void handleStitchMontage()}
            >
              {stitching ? 'Stitching…' : `Stitch ${selectedIds.length} Clips`}
            </button>
            <button type="button" className="button" onClick={() => setSelectedIds([])}>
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
              Competing recorder detected:{' '}
              <strong>{competingRecorders.map((r) => r.name).join(', ')}</strong> (may double-encode
              on your GPU).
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
              placeholder="Search games, filenames, bookmark notes, or Whisper captions (FTS5)…"
              value={query}
              onChange={(e) => setQuery(e.target.value)}
            />
          </div>
        </div>

        <div className="row-wrap">
          <button
            type="button"
            className={`button ${favoritesOnly ? 'button-primary' : ''}`}
            aria-pressed={favoritesOnly}
            onClick={() => setFavoritesOnly((v) => !v)}
          >
            <Star size={13} /> Favorites
          </button>
          <button
            type="button"
            className={`button ${groupBySession ? 'button-primary' : ''}`}
            aria-pressed={groupBySession}
            onClick={() => setGroupBySession((v) => !v)}
          >
            <Layers size={13} /> Group by Session
          </button>
        </div>
      </div>

      <div className="row-between" style={{ marginBottom: 16, gap: 10 }}>
        <div className="segmented-control">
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

        <div className="row" style={{ gap: 6 }}>
          <input
            type="text"
            aria-label="New collection name"
            className="text-input"
            style={{ width: 170 }}
            placeholder="New collection…"
            value={newCollectionName}
            onChange={(e) => setNewCollectionName(e.target.value)}
          />
          <button type="button" className="button" onClick={() => void handleCreateCollection()}>
            <Plus size={13} /> Add ({collections.length})
          </button>
        </div>
      </div>

      {filteredClips.length === 0 ? (
        <div className="empty-state">
          <Film size={28} />
          <div className="empty-state-title">
            {clips.length === 0 ? 'No clips recorded yet' : 'No matching clips'}
          </div>
          <div className="empty-state-description">
            {clips.length === 0
              ? 'Save an instant replay via your hotkey or import an existing NVIDIA ShadowPlay folder in place — zero files are copied or modified.'
              : 'Try clearing your search query or adjusting the active game/favorites filter.'}
          </div>
        </div>
      ) : (
        <div className="stack-md">
          {grouped.map(([sectionTitle, list]) => (
            <div key={sectionTitle}>
              {groupBySession && <div className="section-title">{sectionTitle}</div>}
              <div className="grid-3">
                {list.map((clip) => (
                  <div
                    key={clip.id}
                    className={`selectable-card ${selectedIds.includes(clip.id) ? 'is-selected' : ''}`}
                    role="button"
                    tabIndex={0}
                    onClick={() => openClipInEditor(clip.id)}
                    onKeyDown={(e) => {
                      if (e.target !== e.currentTarget) return;
                      if (e.key === 'Enter' || e.key === ' ') {
                        e.preventDefault();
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
                      onMouseMove={(e) => {
                        const video = e.currentTarget.querySelector('video');
                        const rect = e.currentTarget.getBoundingClientRect();
                        if (
                          rect.width > 0 &&
                          video &&
                          video.duration &&
                          Number.isFinite(video.duration)
                        ) {
                          const ratio = Math.min(
                            1,
                            Math.max(0, (e.clientX - rect.left) / rect.width),
                          );
                          video.currentTime = ratio * video.duration;
                        }
                      }}
                    >
                      <ClipThumb clip={clip} />
                      <span
                        className="badge tabular"
                        style={{ position: 'absolute', right: 6, bottom: 6 }}
                      >
                        {formatDuration(clip.duration_ms)}
                      </span>
                      {clip.is_hdr && (
                        <span
                          className="badge badge-info"
                          style={{ position: 'absolute', left: 6, top: 6 }}
                        >
                          HDR
                        </span>
                      )}
                    </div>

                    <div className="row-between" style={{ gap: 6 }}>
                      <div className="row" style={{ gap: 6 }}>
                        <input
                          type="checkbox"
                          aria-label={`Select ${clip.game_name} for montage`}
                          checked={selectedIds.includes(clip.id)}
                          onClick={(e) => e.stopPropagation()}
                          onChange={() => toggleSelectClip(clip.id)}
                        />
                        <strong style={{ fontSize: 13 }}>{clip.game_name}</strong>
                      </div>
                      <div className="row" style={{ gap: 2 }}>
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
                          aria-label="Move to Trash"
                          onClick={(e) => void handleDelete(e, clip.id)}
                        >
                          <Trash2 size={13} />
                        </button>
                      </div>
                    </div>

                    <div className="row-between muted tabular" style={{ fontSize: 11 }}>
                      <span>
                        {clip.width}×{clip.height} · {clip.codec.toUpperCase()} ·{' '}
                        {formatBytes(clip.file_size_bytes)}
                      </span>
                      <span className="row" style={{ gap: 4 }}>
                        <Play size={11} /> Edit
                      </span>
                    </div>

                    <div className="row-wrap" style={{ gap: 4 }}>
                      <span className="badge badge-ok">
                        {parseHealthBadge(clip.health_json, clip.fps)}
                      </span>
                    </div>
                  </div>
                ))}
              </div>
            </div>
          ))}
        </div>
      )}
    </div>
  );
};
