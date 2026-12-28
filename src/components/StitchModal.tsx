import { ClipVideo } from './ClipVideo';
import { useClipMedia } from '../lib/playback';
import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  ArrowDown,
  ArrowUp,
  Film,
  GripVertical,
  ListVideo,
  Pause,
  Play,
  RotateCcw,
  Trash2,
  Volume2,
  VolumeX,
  X,
} from 'lucide-react';
import * as api from '../lib/tauri';
import { getCachedThumbnail, thumbCacheKey } from '../lib/thumbCache';
import type { ClipRecord, MontageTransition } from '../types/ipc';

interface StitchRow {
  clip: ClipRecord;
  startSec: number;
  endSec: number;
  maxSec: number;
}

interface StitchModalProps {
  clips: ClipRecord[];
  onClose: () => void;
  onSuccess: (message: string) => void;
  onError: (message: string) => void;
}

function fmtClock(secs: number): string {
  const clamped = Math.max(0, secs);
  const m = Math.floor(clamped / 60);
  const s = clamped % 60;
  return `${m}:${s < 10 ? '0' : ''}${s.toFixed(1)}`;
}

function fmtShort(secs: number): string {
  const s = Math.max(0, Math.round(secs));
  const m = Math.floor(s / 60);
  return `${m}:${String(s % 60).padStart(2, '0')}`;
}

function defaultMontageTitle(clips: ClipRecord[]): string {
  const games = Array.from(new Set(clips.map((c) => c.game_name).filter(Boolean)));
  if (games.length === 1) return `${games[0]} Highlights`;
  return 'Highlights';
}

export const StitchModal: React.FC<StitchModalProps> = ({ clips, onClose, onSuccess, onError }) => {
  const [rows, setRows] = useState<StitchRow[]>(() =>
    clips.map((clip) => {
      const maxSec = Math.max(0.2, Math.round((clip.duration_ms / 1000) * 10) / 10);
      return { clip, startSec: 0, endSec: maxSec, maxSec };
    }),
  );
  const [activeClipId, setActiveClipId] = useState<string>(clips[0]?.id ?? '');
  const [transition, setTransition] = useState<MontageTransition>('cut');
  const [title, setTitle] = useState(() => defaultMontageTitle(clips));
  const [busy, setBusy] = useState(false);

  // Pointer-based drag-to-reorder (reliable across Tauri WebView2 & WKWebView).
  const [draggingRowId, setDraggingRowId] = useState<string | null>(null);
  const rowRefs = useRef<Map<string, HTMLDivElement>>(new Map());
  const rowsRef = useRef(rows);
  rowsRef.current = rows;

  const videoRef = useRef<HTMLVideoElement | null>(null);
  const trimTrackRef = useRef<HTMLDivElement | null>(null);
  const autoPlayNextRef = useRef(false);
  const advancingRef = useRef(false);
  const [playing, setPlaying] = useState(false);
  const [playAllMode, setPlayAllMode] = useState(false);
  const playAllModeRef = useRef(false);
  playAllModeRef.current = playAllMode;
  const [muted, setMuted] = useState(false);
  const [playheadSec, setPlayheadSec] = useState(0);
  const [fadeOpacity, setFadeOpacity] = useState(1);
  const [draggingHandle, setDraggingHandle] = useState<'start' | 'end' | 'playhead' | null>(null);

  const activeIdx = useMemo(() => {
    const idx = rows.findIndex((r) => r.clip.id === activeClipId);
    return idx >= 0 ? idx : 0;
  }, [rows, activeClipId]);
  const activeRow = rows[activeIdx] ?? null;
  const media = useClipMedia(activeRow?.clip ?? null);

  // Pre-load each clip's saved trim points (if any) so existing trims carry into the stitch cleanly.
  useEffect(() => {
    if (!api.isTauriRuntime()) return;
    let cancelled = false;
    void Promise.all(
      clips.map(async (c) => {
        try {
          const saved = await api.getClipEdit(c.id);
          return [c.id, saved] as const;
        } catch {
          return [c.id, null] as const;
        }
      }),
    ).then((entries) => {
      if (cancelled) return;
      const map = new Map(entries);
      setRows((prev) =>
        prev.map((row) => {
          const saved = map.get(row.clip.id);
          if (!saved) return row;
          const start = Math.max(0, Math.min(row.maxSec - 0.2, saved.trim_start_ms / 1000));
          const end =
            saved.trim_end_ms !== null
              ? Math.max(start + 0.2, Math.min(row.maxSec, saved.trim_end_ms / 1000))
              : row.maxSec;
          return {
            ...row,
            startSec: Math.round(start * 10) / 10,
            endSec: Math.round(end * 10) / 10,
          };
        }),
      );
    });
    return () => {
      cancelled = true;
    };
  }, [clips]);

  const lastActive = useRef<string | null>(null);
  // Reset preview playhead when switching clips (auto-playing seamlessly when in Play All mode).
  useEffect(() => {
    if (!activeRow || lastActive.current === activeRow.clip.id) return;
    lastActive.current = activeRow.clip.id;
    advancingRef.current = false;
    setPlayheadSec(activeRow.startSec);
    setFadeOpacity(1);
    if (!autoPlayNextRef.current) {
      setPlaying(false);
      const v = videoRef.current;
      if (v) {
        v.pause();
        if (Number.isFinite(v.duration) && v.duration > 0) {
          v.currentTime = Math.min(v.duration, activeRow.startSec);
        }
      }
    }
  }, [activeRow]);

  // Escape closes modal unless a stitch is actively running.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !busy) onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  // Pointer-based drag-to-reorder listener.
  useEffect(() => {
    if (!draggingRowId) return;
    const onMove = (e: PointerEvent) => {
      const currentRows = rowsRef.current;
      const fromIdx = currentRows.findIndex((r) => r.clip.id === draggingRowId);
      if (fromIdx < 0) return;
      for (let i = 0; i < currentRows.length; i += 1) {
        if (i === fromIdx) continue;
        const el = rowRefs.current.get(currentRows[i].clip.id);
        if (!el) continue;
        const rect = el.getBoundingClientRect();
        const midY = rect.top + rect.height / 2;
        if ((i < fromIdx && e.clientY < midY) || (i > fromIdx && e.clientY > midY)) {
          setRows((prev) => {
            const curFrom = prev.findIndex((r) => r.clip.id === draggingRowId);
            if (curFrom < 0 || curFrom === i) return prev;
            const next = [...prev];
            const [moved] = next.splice(curFrom, 1);
            next.splice(i, 0, moved);
            return next;
          });
          break;
        }
      }
    };
    const onUp = () => setDraggingRowId(null);
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
    return () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
    };
  }, [draggingRowId]);

  const totalSec = useMemo(() => {
    const raw = rows.reduce((sum, r) => sum + Math.max(0.2, r.endSec - r.startSec), 0);
    if (transition === 'crossfade' && rows.length > 1) {
      return Math.max(0.2, raw - 0.4 * (rows.length - 1));
    }
    return raw;
  }, [rows, transition]);

  const joinedElapsedSec = useMemo(() => {
    let prior = 0;
    for (let i = 0; i < activeIdx && i < rows.length; i += 1) {
      prior += Math.max(0.2, rows[i].endSec - rows[i].startSec);
      if (transition === 'crossfade') prior = Math.max(0, prior - 0.4);
    }
    if (!activeRow) return prior;
    const within = Math.max(
      0,
      Math.min(activeRow.endSec - activeRow.startSec, playheadSec - activeRow.startSec),
    );
    return Math.min(totalSec, prior + within);
  }, [rows, activeIdx, activeRow, playheadSec, transition, totalSec]);

  const moveRow = (from: number, to: number) => {
    if (to < 0 || to >= rows.length || from === to) return;
    setRows((prev) => {
      const next = [...prev];
      const [moved] = next.splice(from, 1);
      next.splice(to, 0, moved);
      return next;
    });
  };

  const updateTrim = (clipId: string, patch: { startSec?: number; endSec?: number }) => {
    setRows((prev) =>
      prev.map((r) => {
        if (r.clip.id !== clipId) return r;
        let nextStart = patch.startSec !== undefined ? patch.startSec : r.startSec;
        let nextEnd = patch.endSec !== undefined ? patch.endSec : r.endSec;
        if (!Number.isFinite(nextStart)) nextStart = 0;
        if (!Number.isFinite(nextEnd)) nextEnd = r.maxSec;
        nextStart = Math.max(0, Math.min(r.maxSec - 0.2, nextStart));
        nextEnd = Math.max(nextStart + 0.2, Math.min(r.maxSec, nextEnd));
        return {
          ...r,
          startSec: Math.round(nextStart * 10) / 10,
          endSec: Math.round(nextEnd * 10) / 10,
        };
      }),
    );
  };

  const seekPreview = React.useCallback(
    (sec: number) => {
      if (!activeRow) return;
      const clamped = Math.max(0, Math.min(activeRow.maxSec, sec));
      setPlayheadSec(clamped);
      const v = videoRef.current;
      if (v && Number.isFinite(v.duration) && v.duration > 0) {
        v.currentTime = Math.min(v.duration, clamped);
      }
    },
    [activeRow],
  );

  const togglePlayClip = () => {
    const v = videoRef.current;
    if (!v || !activeRow) return;
    if (!v.paused && !playAllMode) {
      v.pause();
      return;
    }
    setPlayAllMode(false);
    autoPlayNextRef.current = false;
    if (v.currentTime < activeRow.startSec || v.currentTime >= activeRow.endSec - 0.08) {
      v.currentTime = activeRow.startSec;
    }
    void v.play().catch(() => {});
  };

  const togglePlayAll = () => {
    const v = videoRef.current;
    if (rows.length === 0) return;
    if (playing && playAllMode) {
      setPlayAllMode(false);
      autoPlayNextRef.current = false;
      v?.pause();
      return;
    }
    setPlayAllMode(true);
    const first = rows[0];
    if (activeRow?.clip.id === first.clip.id && v) {
      autoPlayNextRef.current = false;
      v.currentTime = first.startSec;
      setPlayheadSec(first.startSec);
      void v.play().catch(() => {});
    } else {
      autoPlayNextRef.current = true;
      setActiveClipId(first.clip.id);
    }
  };

  const advanceToNextJoinedClip = () => {
    if (advancingRef.current) return;
    advancingRef.current = true;
    const nextIdx = activeIdx + 1;
    if (nextIdx < rows.length) {
      autoPlayNextRef.current = true;
      setActiveClipId(rows[nextIdx].clip.id);
    } else {
      setPlayAllMode(false);
      autoPlayNextRef.current = false;
      setPlaying(false);
      setFadeOpacity(1);
      videoRef.current?.pause();
      if (rows[0]) {
        setActiveClipId(rows[0].clip.id);
      }
    }
  };

  // Dragging handles on the visual trim track scrubs the video live.
  useEffect(() => {
    if (!draggingHandle || !activeRow) return;
    const applyPointer = (clientX: number) => {
      const track = trimTrackRef.current;
      if (!track) return;
      const rect = track.getBoundingClientRect();
      if (rect.width <= 0) return;
      const ratio = Math.max(0, Math.min(1, (clientX - rect.left) / rect.width));
      const sec = Math.round(ratio * activeRow.maxSec * 10) / 10;
      if (draggingHandle === 'start') {
        const clamped = Math.min(sec, activeRow.endSec - 0.2);
        updateTrim(activeRow.clip.id, { startSec: clamped });
        seekPreview(clamped);
      } else if (draggingHandle === 'end') {
        const clamped = Math.max(sec, activeRow.startSec + 0.2);
        updateTrim(activeRow.clip.id, { endSec: clamped });
        seekPreview(clamped);
      } else {
        seekPreview(sec);
      }
    };
    const onMove = (e: PointerEvent) => applyPointer(e.clientX);
    const onUp = () => setDraggingHandle(null);
    window.addEventListener('pointermove', onMove);
    window.addEventListener('pointerup', onUp);
    window.addEventListener('pointercancel', onUp);
    return () => {
      window.removeEventListener('pointermove', onMove);
      window.removeEventListener('pointerup', onUp);
      window.removeEventListener('pointercancel', onUp);
    };
  }, [draggingHandle, activeRow, seekPreview]);

  const handleJoin = async () => {
    if (busy || rows.length < 2) return;
    setBusy(true);
    try {
      const safeFile =
        (title.trim() || 'TruongClips_Highlights').replace(/[^a-zA-Z0-9 _-]+/g, '').trim() ||
        'TruongClips_Highlights';
      const out = await api.pickSavePath('Save joined video', `${safeFile}.mp4`, [
        { name: 'Video Clip', extensions: ['mp4', 'mkv', 'mov'] },
      ]);
      if (!out) return;

      const items = rows.map((r) => {
        const isTrimmed = r.startSec > 0.05 || r.endSec < r.maxSec - 0.05;
        return {
          clip_id: r.clip.id,
          trim_start_ms: isTrimmed ? Math.round(r.startSec * 1000) : null,
          trim_end_ms: isTrimmed ? Math.round(r.endSec * 1000) : null,
        };
      });
      await api.stitchMontage(
        rows.map((r) => r.clip.id),
        out,
        {
          items,
          transition,
          transitionMs: transition === 'crossfade' ? 400 : 0,
          title: title.trim() || null,
        },
      );
      onSuccess('Joined video saved and added to Clips.');
      onClose();
    } catch (err) {
      onError(`Couldn't join the clips: ${String(err)}`);
    } finally {
      setBusy(false);
    }
  };

  const activeStartPct = activeRow ? (activeRow.startSec / activeRow.maxSec) * 100 : 0;
  const activeEndPct = activeRow ? (activeRow.endSec / activeRow.maxSec) * 100 : 100;
  const activePlayheadPct = activeRow
    ? Math.max(0, Math.min(100, (playheadSec / activeRow.maxSec) * 100))
    : 0;
  const activeIsTrimmed = Boolean(
    activeRow && (activeRow.startSec > 0.05 || activeRow.endSec < activeRow.maxSec - 0.05),
  );

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Join Clips"
      onClick={() => !busy && onClose()}
    >
      <div className="modal-card stitch-modal-wide" onClick={(e) => e.stopPropagation()}>
        <div className="row-between" style={{ marginBottom: 10 }}>
          <div>
            <h3 style={{ margin: 0, fontSize: 16 }}>Join {rows.length} Clips</h3>
            <div className="muted tabular" style={{ fontSize: 12, marginTop: 2 }}>
              Click a clip to trim · Drag handle to reorder · Total {fmtShort(totalSec)}
            </div>
          </div>
          <button
            type="button"
            className="icon-button"
            disabled={busy}
            aria-label="Close"
            onClick={onClose}
          >
            <X size={15} />
          </button>
        </div>

        {/* Live Preview + Visual Trim Bar */}
        {activeRow && (
          <div className="stitch-preview-card">
            <div className="stitch-preview-stage">
              <ClipVideo
                ref={videoRef}
                key={activeRow.clip.id}
                crossOrigin="anonymous"
                src={media.url}
                onError={() => {
                  if (!media.fallback()) onError('Couldn’t play this clip.');
                }}
                muted={muted}
                playsInline
                preload="auto"
                style={{ opacity: fadeOpacity, transition: 'opacity 140ms linear' }}
                onClick={playAllMode ? togglePlayAll : togglePlayClip}
                onPlay={() => setPlaying(true)}
                onPause={() => {
                  if (!advancingRef.current) setPlaying(false);
                }}
                onLoadedMetadata={(e) => {
                  const v = e.currentTarget;
                  const dur = v.duration;
                  if (Number.isFinite(dur) && dur > 0) {
                    const rounded = Math.round(dur * 10) / 10;
                    setRows((prev) =>
                      prev.map((r) =>
                        r.clip.id === activeRow.clip.id && Math.abs(r.maxSec - rounded) > 0.3
                          ? {
                              ...r,
                              maxSec: rounded,
                              endSec: Math.min(r.endSec, rounded),
                            }
                          : r,
                      ),
                    );
                    v.currentTime = Math.min(dur, activeRow.startSec);
                  }
                  if (autoPlayNextRef.current) {
                    autoPlayNextRef.current = false;
                    void v.play().catch(() => {
                      setPlaying(false);
                      setPlayAllMode(false);
                    });
                  }
                }}
                onEnded={() => {
                  if (playAllModeRef.current) {
                    advanceToNextJoinedClip();
                  } else {
                    setPlaying(false);
                  }
                }}
                onTimeUpdate={(e) => {
                  const v = e.currentTarget;
                  const t = v.currentTime;
                  setPlayheadSec(t);
                  if (playAllModeRef.current && transition === 'crossfade' && !v.paused) {
                    const nearEnd = activeIdx + 1 < rows.length && activeRow.endSec - t <= 0.22;
                    const nearStart = activeIdx > 0 && t - activeRow.startSec <= 0.22;
                    setFadeOpacity(nearEnd || nearStart ? 0.35 : 1);
                  } else if (fadeOpacity !== 1) {
                    setFadeOpacity(1);
                  }
                  if (!v.paused && t >= activeRow.endSec - 0.04) {
                    if (playAllModeRef.current) {
                      advanceToNextJoinedClip();
                    } else {
                      v.pause();
                      v.currentTime = activeRow.startSec;
                      setPlayheadSec(activeRow.startSec);
                    }
                  }
                }}
              />
            </div>

            <div className="stitch-trim-controls">
              <div className="row-between" style={{ gap: 8, marginBottom: 8 }}>
                <div className="row" style={{ gap: 6, minWidth: 0 }}>
                  <button
                    type="button"
                    className={`button timeline-mini-btn ${playing && playAllMode ? 'button-primary' : ''}`}
                    style={{ height: 26, whiteSpace: 'nowrap' }}
                    title="Preview all joined clips back-to-back"
                    onClick={togglePlayAll}
                  >
                    {playing && playAllMode ? <Pause size={12} /> : <ListVideo size={12} />}
                    {playing && playAllMode ? 'Pause All' : 'Play All'}
                  </button>
                  <button
                    type="button"
                    className="button timeline-mini-btn"
                    style={{ height: 26, whiteSpace: 'nowrap' }}
                    title="Preview only this clip"
                    onClick={togglePlayClip}
                  >
                    {playing && !playAllMode ? <Pause size={12} /> : <Play size={12} />}
                    {playing && !playAllMode ? 'Pause' : 'This Clip'}
                  </button>
                  <button
                    type="button"
                    className="icon-button"
                    style={{ width: 26, height: 26 }}
                    aria-label={muted ? 'Unmute preview' : 'Mute preview'}
                    onClick={() => setMuted((m) => !m)}
                  >
                    {muted ? <VolumeX size={13} /> : <Volume2 size={13} />}
                  </button>
                  <strong
                    style={{
                      fontSize: 12.5,
                      overflow: 'hidden',
                      textOverflow: 'ellipsis',
                      whiteSpace: 'nowrap',
                    }}
                  >
                    {playAllMode
                      ? `Clip ${activeIdx + 1}/${rows.length}: ${activeRow.clip.title?.trim() || activeRow.clip.game_name}`
                      : activeRow.clip.title?.trim() || activeRow.clip.game_name}
                  </strong>
                </div>
                <div className="row" style={{ gap: 6, flexShrink: 0 }}>
                  <span className="badge tabular">
                    {playAllMode
                      ? `${fmtShort(joinedElapsedSec)} / ${fmtShort(totalSec)}`
                      : `${fmtClock(activeRow.startSec)} – ${fmtClock(activeRow.endSec)} (${fmtShort(activeRow.endSec - activeRow.startSec)})`}
                  </span>
                  {activeIsTrimmed && !playAllMode && (
                    <button
                      type="button"
                      className="button button-quiet timeline-mini-btn"
                      style={{ height: 24 }}
                      onClick={() => {
                        updateTrim(activeRow.clip.id, { startSec: 0, endSec: activeRow.maxSec });
                        seekPreview(0);
                      }}
                    >
                      <RotateCcw size={11} /> Reset
                    </button>
                  )}
                </div>
              </div>

              {/* Visual Dual-Handle Trim Bar */}
              <div
                ref={trimTrackRef}
                className="stitch-trim-track"
                onPointerDown={(e) => {
                  if (e.target !== e.currentTarget) return;
                  setPlayAllMode(false);
                  const rect = e.currentTarget.getBoundingClientRect();
                  const ratio = Math.max(0, Math.min(1, (e.clientX - rect.left) / rect.width));
                  seekPreview(ratio * activeRow.maxSec);
                  setDraggingHandle('playhead');
                }}
              >
                <div className="stitch-trim-dim" style={{ left: 0, width: `${activeStartPct}%` }} />
                <div
                  className="stitch-trim-keep"
                  style={{
                    left: `${activeStartPct}%`,
                    width: `${Math.max(1, activeEndPct - activeStartPct)}%`,
                  }}
                />
                <div className="stitch-trim-dim" style={{ left: `${activeEndPct}%`, right: 0 }} />
                <div className="stitch-trim-playhead" style={{ left: `${activePlayheadPct}%` }} />
                <button
                  type="button"
                  className="stitch-trim-handle is-start"
                  style={{ left: `${activeStartPct}%` }}
                  aria-label="Trim start"
                  title="Drag to set start"
                  onPointerDown={(e) => {
                    e.stopPropagation();
                    setPlayAllMode(false);
                    setDraggingHandle('start');
                  }}
                />
                <button
                  type="button"
                  className="stitch-trim-handle is-end"
                  style={{ left: `${activeEndPct}%` }}
                  aria-label="Trim end"
                  title="Drag to set end"
                  onPointerDown={(e) => {
                    e.stopPropagation();
                    setPlayAllMode(false);
                    setDraggingHandle('end');
                  }}
                />
              </div>

              <div className="row-between" style={{ marginTop: 6 }}>
                <div className="row" style={{ gap: 6 }}>
                  <button
                    type="button"
                    className="button button-quiet timeline-mini-btn"
                    style={{ height: 24 }}
                    onClick={() =>
                      updateTrim(activeRow.clip.id, {
                        startSec: Math.min(playheadSec, activeRow.endSec - 0.2),
                      })
                    }
                  >
                    Set Start Here
                  </button>
                  <button
                    type="button"
                    className="button button-quiet timeline-mini-btn"
                    style={{ height: 24 }}
                    onClick={() =>
                      updateTrim(activeRow.clip.id, {
                        endSec: Math.max(playheadSec, activeRow.startSec + 0.2),
                      })
                    }
                  >
                    Set End Here
                  </button>
                </div>
                <span className="muted tabular" style={{ fontSize: 11 }}>
                  Playhead {fmtClock(playheadSec)} / {fmtClock(activeRow.maxSec)}
                </span>
              </div>
            </div>
          </div>
        )}

        {/* Proportional Joined Sequence Bar */}
        <div className="stitch-sequence-strip" aria-label="Joined clip order">
          {rows.map((row, idx) => {
            const dur = Math.max(0.2, row.endSec - row.startSec);
            const label = row.clip.title?.trim() || row.clip.game_name;
            const isActive = activeRow?.clip.id === row.clip.id;
            const fillPct =
              isActive && playAllMode
                ? Math.max(0, Math.min(100, ((playheadSec - row.startSec) / dur) * 100))
                : idx < activeIdx && playAllMode
                  ? 100
                  : 0;
            return (
              <button
                key={row.clip.id}
                type="button"
                className={`stitch-seq-block ${isActive ? 'is-active' : ''}`}
                style={{ flexGrow: dur }}
                title={`${idx + 1}. ${label} (${fmtShort(dur)})`}
                onClick={() => {
                  setPlayAllMode(false);
                  autoPlayNextRef.current = false;
                  setActiveClipId(row.clip.id);
                }}
              >
                {fillPct > 0 && (
                  <span
                    className="stitch-seq-progress"
                    style={{ width: `${fillPct.toFixed(1)}%` }}
                    aria-hidden="true"
                  />
                )}
                <span className="stitch-seq-num">{idx + 1}</span>
                <span className="stitch-seq-label">{label}</span>
                <span className="stitch-seq-dur tabular">{fmtShort(dur)}</span>
              </button>
            );
          })}
        </div>

        {/* Compact Reorderable Clip List (Pointer Drag + Up/Down) */}
        <div className="stitch-list">
          {rows.map((row, idx) => {
            const thumb = getCachedThumbnail(
              thumbCacheKey(row.clip.id, row.clip.file_size_bytes, row.clip.cover_frame_ms),
            );
            const displayTitle = row.clip.title?.trim() || row.clip.game_name;
            const trimmed = row.startSec > 0.05 || row.endSec < row.maxSec - 0.05;
            const isActive = activeRow?.clip.id === row.clip.id;
            const isDragging = draggingRowId === row.clip.id;
            return (
              <div
                key={row.clip.id}
                ref={(el) => {
                  if (el) rowRefs.current.set(row.clip.id, el);
                  else rowRefs.current.delete(row.clip.id);
                }}
                className={`stitch-row ${isActive ? 'is-active' : ''} ${isDragging ? 'is-dragging' : ''}`}
                onClick={() => {
                  if (draggingRowId) return;
                  setPlayAllMode(false);
                  autoPlayNextRef.current = false;
                  setActiveClipId(row.clip.id);
                }}
              >
                <div className="stitch-row-main">
                  <button
                    type="button"
                    className="stitch-drag-handle"
                    disabled={busy}
                    aria-label={`Drag to reorder ${displayTitle}`}
                    title="Drag to reorder"
                    onClick={(e) => e.stopPropagation()}
                    onPointerDown={(e) => {
                      if (busy) return;
                      e.preventDefault();
                      e.stopPropagation();
                      setDraggingRowId(row.clip.id);
                    }}
                  >
                    <GripVertical size={14} />
                  </button>
                  <span
                    className="badge tabular"
                    style={{ minWidth: 22, justifyContent: 'center' }}
                  >
                    {idx + 1}
                  </span>
                  <div className="stitch-thumb">
                    {thumb ? (
                      <img src={api.toAssetUrl(thumb)} alt="" />
                    ) : (
                      <Film size={14} className="muted" />
                    )}
                  </div>
                  <div style={{ minWidth: 0, flex: 1 }}>
                    <div
                      style={{
                        fontSize: 13,
                        fontWeight: 600,
                        overflow: 'hidden',
                        textOverflow: 'ellipsis',
                        whiteSpace: 'nowrap',
                      }}
                      title={displayTitle}
                    >
                      {displayTitle}
                    </div>
                    <div className="muted tabular" style={{ fontSize: 11.5 }}>
                      {fmtShort(row.endSec - row.startSec)}
                      {trimmed
                        ? ` · Trimmed ${fmtClock(row.startSec)}–${fmtClock(row.endSec)}`
                        : ''}
                    </div>
                  </div>
                  <div
                    className="row"
                    style={{ gap: 2, flexShrink: 0 }}
                    onClick={(e) => e.stopPropagation()}
                  >
                    <button
                      type="button"
                      className="icon-button"
                      disabled={busy || idx === 0}
                      aria-label="Move up"
                      onClick={() => moveRow(idx, idx - 1)}
                    >
                      <ArrowUp size={12} />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      disabled={busy || idx === rows.length - 1}
                      aria-label="Move down"
                      onClick={() => moveRow(idx, idx + 1)}
                    >
                      <ArrowDown size={12} />
                    </button>
                    <button
                      type="button"
                      className="icon-button"
                      disabled={busy || rows.length <= 2}
                      aria-label="Remove clip"
                      title={rows.length <= 2 ? 'Need at least 2 clips' : 'Remove from list'}
                      onClick={() => {
                        setRows((prev) => {
                          const next = prev.filter((r) => r.clip.id !== row.clip.id);
                          if (activeClipId === row.clip.id && next[0]) {
                            setActiveClipId(next[0].clip.id);
                          }
                          return next;
                        });
                      }}
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
              </div>
            );
          })}
        </div>

        <div className="stitch-options">
          <label className="settings-field" style={{ flex: 1, marginBottom: 0 }}>
            <span>Title</span>
            <input
              type="text"
              className="text-input"
              maxLength={120}
              disabled={busy}
              placeholder="Highlights"
              value={title}
              onChange={(e) => setTitle(e.target.value)}
            />
          </label>
          <div className="settings-field" style={{ marginBottom: 0 }}>
            <span>Transition</span>
            <div className="segmented-control">
              <button
                type="button"
                className="button"
                disabled={busy}
                aria-pressed={transition === 'cut'}
                onClick={() => setTransition('cut')}
              >
                Hard Cut
              </button>
              <button
                type="button"
                className="button"
                disabled={busy}
                aria-pressed={transition === 'crossfade'}
                onClick={() => setTransition('crossfade')}
              >
                Crossfade
              </button>
            </div>
          </div>
        </div>

        <div className="row-between" style={{ marginTop: 14 }}>
          <span className="muted" style={{ fontSize: 11.5 }}>
            {transition === 'cut' &&
            rows.every((r) => r.startSec <= 0.05 && r.endSec >= r.maxSec - 0.05)
              ? 'Fast lossless join when clip formats match.'
              : 'Uses GPU acceleration when available.'}
          </span>
          <div className="row" style={{ gap: 8 }}>
            <button type="button" className="button" disabled={busy} onClick={onClose}>
              Cancel
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={busy || rows.length < 2}
              onClick={() => void handleJoin()}
            >
              {busy ? 'Joining…' : 'Join & Save'}
            </button>
          </div>
        </div>
      </div>
    </div>
  );
};
