import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  AlertTriangle,
  CircleDot,
  Film,
  FolderPlus,
  Layers,
  Search,
  Star,
  Trash2,
} from 'lucide-react';
import { displayHotkey, formatBytes, formatSeconds } from '../lib/format';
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
// Each card shows a small saved still. The video itself loads only while the pointer is on the
// card, so a library of hundreds of clips never holds hundreds of video decoders.
const ClipThumb: React.FC<{ clip: ClipRecord }> = ({ clip }) => {
  const boxRef = useRef<HTMLDivElement | null>(null);
  const lastSeekRef = useRef(0);
  const [nearViewport, setNearViewport] = useState(
    () => typeof IntersectionObserver === 'undefined',
  );
  const [thumb, setThumb] = useState<string | null>(null);
  const [thumbDone, setThumbDone] = useState(false);
  const [hovered, setHovered] = useState(false);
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
    setThumb(null);
    setThumbDone(false);
    setVideoFailed(false);
  }, [clip.id, clip.file_size_bytes, clip.cover_frame_ms]);

  useEffect(() => {
    if (!nearViewport || thumbDone) return;
    let cancelled = false;
    api
      .clipThumbnail(clip.id)
      .then((path) => {
        if (!cancelled) setThumb(path);
      })
      .catch(() => undefined)
      .finally(() => {
        if (!cancelled) setThumbDone(true);
      });
    return () => {
      cancelled = true;
    };
  }, [nearViewport, thumbDone, clip.id, clip.file_size_bytes, clip.cover_frame_ms]);

  const showVideo = nearViewport && hovered && !videoFailed;
  const noPicture = thumbDone && !thumb && (videoFailed || !hovered);

  return (
    <div
      ref={boxRef}
      style={{ position: 'absolute', inset: 0 }}
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => setHovered(false)}
      onMouseMove={(e) => {
        // Seek at most about 12 times a second while scrubbing, so the decoder can keep up.
        const now = performance.now();
        if (now - lastSeekRef.current < 80) return;
        const video = e.currentTarget.querySelector('video');
        const rect = e.currentTarget.getBoundingClientRect();
        if (rect.width > 0 && video && Number.isFinite(video.duration) && video.duration > 0) {
          lastSeekRef.current = now;
          const ratio = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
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
          style={{ width: '100%', height: '100%', objectFit: 'cover', display: 'block' }}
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
          style={{
            position: 'absolute',
            inset: 0,
            width: '100%',
            height: '100%',
            objectFit: 'cover',
          }}
        />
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

export const LibraryView: React.FC = () => {
  const {
    clips,
    config,
    appInfo,
    daemonConnected,
    daemonStatus,
    competingRecorders,
    openClipInEditor,
    refreshLibrary,
    startDaemon,
    pingDaemon,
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
      const key = clip.session_id ?? 'Other clips';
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
      const dir = await api.pickFolder('Choose a folder of clips to add');
      if (!dir) return;
      const res = await api.importFolder(dir);
      pushToast(
        'success',
        res.imported === 0
          ? `No new clips found (${res.skipped_existing} already in your library).`
          : `Added ${res.imported} clips. The files stay where they are.`,
      );
      await refreshLibrary();
    } catch (err) {
      pushToast('error', `Folder import failed: ${String(err)}`);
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
          <h2>Clips</h2>
          <div className="view-subtitle tabular">
            {clips.length} {clips.length === 1 ? 'clip' : 'clips'}
            {saveHint ? ` · ${saveHint}` : ''}
          </div>
        </div>
        <div className="view-actions">
          <button
            type="button"
            className="button"
            disabled={importing}
            onClick={() => void handleImportFolder()}
          >
            <FolderPlus size={14} /> {importing ? 'Adding…' : 'Add Folder'}
          </button>
          <button
            type="button"
            className="button"
            disabled={!daemonConnected}
            onClick={() => void toggleRecording()}
          >
            <CircleDot size={14} />
            {daemonStatus?.state === 'recording_session' ? 'Stop Recording' : 'Start Recording'}
          </button>
        </div>
      </div>

      {!daemonConnected && (
        <div className="warn-banner">
          <span>The recorder isn&apos;t running, so replays and hotkeys won&apos;t work.</span>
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

      {selectedIds.length >= 2 && (
        <div className="ok-banner row-between">
          <span>{selectedIds.length} clips selected. They play in the order you picked them.</span>
          <div className="row" style={{ gap: 6 }}>
            <button
              type="button"
              className="button button-primary"
              disabled={stitching}
              onClick={() => void handleStitchMontage()}
            >
              {stitching ? 'Joining…' : `Join into One Video`}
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
              Another recorder is running:{' '}
              <strong>{competingRecorders.map((r) => r.name).join(', ')}</strong>. Running both can
              slow your game down.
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
              placeholder="Search by game, file name, bookmark or caption…"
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
            {clips.length === 0 ? 'No clips yet' : 'No clips match'}
          </div>
          <div className="empty-state-description">
            {clips.length === 0
              ? `${saveHint ? `${saveHint}, or press Save Replay at the top.` : 'Press Save Replay at the top to save what just happened.'} You can also add a folder of clips you already have; the files stay where they are.`
              : 'Try a different search, or turn off the game or Favorites filter.'}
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
                          aria-label={`Select ${clip.game_name} to join with other clips`}
                          title="Select to join with other clips"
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
                      <span>{formatClipDate(clip.created_at)}</span>
                      <span>
                        {clip.height}p · {formatBytes(clip.file_size_bytes)}
                      </span>
                    </div>

                    {droppedFrames(clip.health_json) > 0 && (
                      <div className="row-wrap" style={{ gap: 4 }}>
                        <span className="badge badge-warn">
                          {droppedFrames(clip.health_json)} frames skipped while recording
                        </span>
                      </div>
                    )}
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
