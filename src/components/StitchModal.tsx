import React, { useEffect, useMemo, useState } from 'react';
import { ArrowDown, ArrowUp, Film, GripVertical, Scissors, Trash2, X } from 'lucide-react';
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

function fmtDur(secs: number): string {
  const s = Math.max(0, Math.round(secs));
  const m = Math.floor(s / 60);
  const r = s % 60;
  return `${m}:${String(r).padStart(2, '0')}`;
}

function defaultMontageTitle(clips: ClipRecord[]): string {
  const games = Array.from(new Set(clips.map((c) => c.game_name).filter(Boolean)));
  if (games.length === 1) return `${games[0]} Highlights`;
  return 'Highlights';
}

export const StitchModal: React.FC<StitchModalProps> = ({
  clips,
  onClose,
  onSuccess,
  onError,
}) => {
  const [rows, setRows] = useState<StitchRow[]>(() =>
    clips.map((clip) => {
      const maxSec = Math.max(0.2, Math.round((clip.duration_ms / 1000) * 10) / 10);
      return { clip, startSec: 0, endSec: maxSec, maxSec };
    }),
  );
  const [transition, setTransition] = useState<MontageTransition>('cut');
  const [title, setTitle] = useState(() => defaultMontageTitle(clips));
  const [expandedTrimId, setExpandedTrimId] = useState<string | null>(null);
  const [dragIdx, setDragIdx] = useState<number | null>(null);
  const [busy, setBusy] = useState(false);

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

  // Escape closes modal unless a stitch is actively running.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape' && !busy) onClose();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [busy, onClose]);

  const totalSec = useMemo(() => {
    const raw = rows.reduce((sum, r) => sum + Math.max(0.2, r.endSec - r.startSec), 0);
    if (transition === 'crossfade' && rows.length > 1) {
      return Math.max(0.2, raw - 0.4 * (rows.length - 1));
    }
    return raw;
  }, [rows, transition]);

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

  return (
    <div
      className="modal-backdrop"
      role="dialog"
      aria-modal="true"
      aria-label="Join Clips"
      onClick={() => !busy && onClose()}
    >
      <div className="modal-card stitch-modal" onClick={(e) => e.stopPropagation()}>
        <div className="row-between" style={{ marginBottom: 12 }}>
          <div>
            <h3 style={{ margin: 0, fontSize: 16 }}>Join {rows.length} Clips</h3>
            <div className="muted tabular" style={{ fontSize: 12, marginTop: 2 }}>
              Drag to reorder · Total {fmtDur(totalSec)}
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

        <div className="stitch-list">
          {rows.map((row, idx) => {
            const thumb = getCachedThumbnail(
              thumbCacheKey(row.clip.id, row.clip.file_size_bytes, row.clip.cover_frame_ms),
            );
            const displayTitle = row.clip.title?.trim() || row.clip.game_name;
            const trimmed = row.startSec > 0.05 || row.endSec < row.maxSec - 0.05;
            const trimOpen = expandedTrimId === row.clip.id;
            return (
              <div
                key={row.clip.id}
                className={`stitch-row ${dragIdx === idx ? 'is-dragging' : ''}`}
                draggable={!busy}
                onDragStart={() => setDragIdx(idx)}
                onDragOver={(e) => {
                  e.preventDefault();
                  if (dragIdx !== null && dragIdx !== idx) {
                    moveRow(dragIdx, idx);
                    setDragIdx(idx);
                  }
                }}
                onDragEnd={() => setDragIdx(null)}
              >
                <div className="stitch-row-main">
                  <span className="stitch-drag-handle" aria-hidden="true" title="Drag to reorder">
                    <GripVertical size={14} />
                  </span>
                  <span className="badge tabular" style={{ minWidth: 22, justifyContent: 'center' }}>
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
                      {fmtDur(row.endSec - row.startSec)}
                      {trimmed ? ` (trimmed ${row.startSec.toFixed(1)}s–${row.endSec.toFixed(1)}s)` : ''}
                    </div>
                  </div>
                  <div className="row" style={{ gap: 2, flexShrink: 0 }}>
                    <button
                      type="button"
                      className={`button button-quiet timeline-mini-btn ${trimOpen || trimmed ? 'is-active' : ''}`}
                      disabled={busy}
                      title="Light trim start and end"
                      onClick={() => setExpandedTrimId(trimOpen ? null : row.clip.id)}
                    >
                      <Scissors size={11} /> Trim
                    </button>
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
                      onClick={() => setRows((prev) => prev.filter((r) => r.clip.id !== row.clip.id))}
                    >
                      <Trash2 size={12} />
                    </button>
                  </div>
                </div>
                {trimOpen && (
                  <div className="stitch-trim-bar">
                    <label className="row" style={{ gap: 6, fontSize: 11.5 }}>
                      <span className="muted">Start (s)</span>
                      <input
                        type="number"
                        className="text-input tabular"
                        style={{ width: 72, minHeight: 26, padding: '2px 6px', fontSize: 12 }}
                        min={0}
                        max={Math.max(0, row.endSec - 0.2)}
                        step={0.5}
                        value={row.startSec}
                        onChange={(e) =>
                          updateTrim(row.clip.id, { startSec: Number(e.target.value) })
                        }
                      />
                    </label>
                    <label className="row" style={{ gap: 6, fontSize: 11.5 }}>
                      <span className="muted">End (s)</span>
                      <input
                        type="number"
                        className="text-input tabular"
                        style={{ width: 72, minHeight: 26, padding: '2px 6px', fontSize: 12 }}
                        min={Math.min(row.maxSec, row.startSec + 0.2)}
                        max={row.maxSec}
                        step={0.5}
                        value={row.endSec}
                        onChange={(e) =>
                          updateTrim(row.clip.id, { endSec: Number(e.target.value) })
                        }
                      />
                    </label>
                    {trimmed && (
                      <button
                        type="button"
                        className="button button-quiet timeline-mini-btn"
                        onClick={() => updateTrim(row.clip.id, { startSec: 0, endSec: row.maxSec })}
                      >
                        Reset
                      </button>
                    )}
                  </div>
                )}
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
