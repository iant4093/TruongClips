import React, { useMemo, useRef, useState } from 'react';
import { Repeat, RotateCcw, Scissors, X } from 'lucide-react';
import type { BookmarkRecord, TimeRangeMs } from '../types/ipc';

interface TimelineEditorProps {
  durationMs: number;
  currentMs: number;
  trimStartMs: number;
  trimEndMs: number;
  trimEndUnbounded: boolean;
  middleCuts: TimeRangeMs[];
  bookmarks: BookmarkRecord[];
  waveform: number[];
  abLoop: boolean;
  onToggleAbLoop: () => void;
  onSeek: (ms: number) => void;
  onChangeTrimStart: (ms: number) => void;
  onChangeTrimEnd: (ms: number) => void;
  onResetTrim: () => void;
  onAddCut: (startMs: number, endMs: number) => void;
  onUpdateCut: (index: number, next: TimeRangeMs) => void;
  onRemoveCut: (index: number) => void;
}

type DragMode =
  | { kind: 'playhead' }
  | { kind: 'trim_start' }
  | { kind: 'trim_end' }
  | { kind: 'cut_start'; index: number }
  | { kind: 'cut_end'; index: number };

function formatTimecode(ms: number): string {
  const s = Math.max(0, ms / 1000);
  const mins = Math.floor(s / 60);
  const rem = (s % 60).toFixed(1).padStart(4, '0');
  return `${mins}:${rem}`;
}

function formatRulerTick(ms: number): string {
  const totalSec = Math.max(0, Math.round(ms / 1000));
  const mins = Math.floor(totalSec / 60);
  const secs = totalSec % 60;
  return `${mins}:${secs.toString().padStart(2, '0')}`;
}

function computeKeptDurationMs(
  trimStart: number,
  trimEnd: number,
  cuts: TimeRangeMs[],
): number {
  if (trimEnd <= trimStart) return 0;
  const clamped = cuts
    .map((c) => ({
      start_ms: Math.max(trimStart, Math.min(trimEnd, c.start_ms)),
      end_ms: Math.max(trimStart, Math.min(trimEnd, c.end_ms)),
    }))
    .filter((c) => c.end_ms > c.start_ms)
    .sort((a, b) => a.start_ms - b.start_ms);

  let cutTotal = 0;
  let curStart = -1;
  let curEnd = -1;
  for (const c of clamped) {
    if (curStart < 0) {
      curStart = c.start_ms;
      curEnd = c.end_ms;
    } else if (c.start_ms <= curEnd) {
      curEnd = Math.max(curEnd, c.end_ms);
    } else {
      cutTotal += curEnd - curStart;
      curStart = c.start_ms;
      curEnd = c.end_ms;
    }
  }
  if (curStart >= 0) cutTotal += curEnd - curStart;
  return Math.max(0, trimEnd - trimStart - cutTotal);
}

export const TimelineEditor: React.FC<TimelineEditorProps> = ({
  durationMs,
  currentMs,
  trimStartMs,
  trimEndMs,
  trimEndUnbounded,
  middleCuts,
  bookmarks,
  waveform,
  abLoop,
  onToggleAbLoop,
  onSeek,
  onChangeTrimStart,
  onChangeTrimEnd,
  onResetTrim,
  onAddCut,
  onUpdateCut,
  onRemoveCut,
}) => {
  const trackRef = useRef<HTMLDivElement | null>(null);
  const [drag, setDrag] = useState<DragMode | null>(null);
  const [pendingCutStart, setPendingCutStart] = useState<number | null>(null);

  const safeDur = Math.max(1000, durationMs);
  const toPct = (ms: number) => `${Math.min(100, Math.max(0, (ms / safeDur) * 100)).toFixed(3)}%`;

  const clientXToMs = (clientX: number): number => {
    const el = trackRef.current;
    if (!el) return 0;
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0) return 0;
    const ratio = Math.min(1, Math.max(0, (clientX - rect.left) / rect.width));
    return Math.round((ratio * safeDur) / 50) * 50;
  };

  const applyDrag = (mode: DragMode, ms: number) => {
    if (mode.kind === 'playhead') {
      onSeek(ms);
    } else if (mode.kind === 'trim_start') {
      const clamped = Math.min(ms, Math.max(0, trimEndMs - 250));
      onChangeTrimStart(clamped);
      onSeek(clamped);
    } else if (mode.kind === 'trim_end') {
      const clamped = Math.max(ms, Math.min(safeDur, trimStartMs + 250));
      onChangeTrimEnd(clamped);
      onSeek(clamped);
    } else if (mode.kind === 'cut_start') {
      const cut = middleCuts[mode.index];
      if (!cut) return;
      const nextStart = Math.max(trimStartMs, Math.min(ms, cut.end_ms - 100));
      onUpdateCut(mode.index, { start_ms: nextStart, end_ms: cut.end_ms });
      onSeek(nextStart);
    } else if (mode.kind === 'cut_end') {
      const cut = middleCuts[mode.index];
      if (!cut) return;
      const nextEnd = Math.min(trimEndMs, Math.max(ms, cut.start_ms + 100));
      onUpdateCut(mode.index, { start_ms: cut.start_ms, end_ms: nextEnd });
      onSeek(nextEnd);
    }
  };

  const startDrag = (e: React.PointerEvent, mode: DragMode) => {
    e.stopPropagation();
    e.preventDefault();
    (e.currentTarget as HTMLElement).setPointerCapture(e.pointerId);
    setDrag(mode);
    applyDrag(mode, clientXToMs(e.clientX));
  };

  const onPointerMove = (e: React.PointerEvent) => {
    if (!drag) return;
    applyDrag(drag, clientXToMs(e.clientX));
  };

  const endDrag = (e: React.PointerEvent) => {
    if (!drag) return;
    try {
      (e.currentTarget as HTMLElement).releasePointerCapture(e.pointerId);
    } catch {
      // ignore if already released
    }
    setDrag(null);
  };

  // Visually normalize waveform peaks so quieter mic/desktop clips still show readable speech bumps.
  const normalizedBars = useMemo(() => {
    const raw = waveform.length > 0 ? waveform : Array.from({ length: 120 }, () => 0);
    const peak = raw.reduce((m, v) => (v > m ? v : m), 0);
    const scale = peak > 0.015 ? 1 / peak : 1;
    return raw.map((v) => {
      const boosted = Math.min(1, v * scale);
      return peak > 0.015 ? Math.max(8, Math.round(boosted * 92)) : 12;
    });
  }, [waveform]);

  const ticks = useMemo(() => {
    const totalSecs = safeDur / 1000;
    const stepSec =
      totalSecs <= 15
        ? 2
        : totalSecs <= 45
          ? 5
          : totalSecs <= 120
            ? 15
            : totalSecs <= 300
              ? 30
              : totalSecs <= 900
                ? 60
                : 120;
    const out: number[] = [];
    for (let s = 0; s <= totalSecs; s += stepSec) {
      out.push(s * 1000);
    }
    if (out.length === 0 || safeDur - out[out.length - 1] > stepSec * 400) {
      out.push(safeDur);
    }
    return out;
  }, [safeDur]);

  const keptDurationMs = computeKeptDurationMs(trimStartMs, trimEndMs, middleCuts);
  const isTrimmed = trimStartMs > 0 || (!trimEndUnbounded && trimEndMs < safeDur);

  const handleMarkCutToggle = () => {
    if (pendingCutStart === null) {
      setPendingCutStart(Math.max(trimStartMs, Math.min(trimEndMs, currentMs)));
      return;
    }
    const a = Math.max(trimStartMs, Math.min(trimEndMs, pendingCutStart));
    const b = Math.max(trimStartMs, Math.min(trimEndMs, currentMs));
    const start = Math.min(a, b);
    const end = Math.max(a, b);
    setPendingCutStart(null);
    if (end - start >= 100) {
      onAddCut(start, end);
    }
  };

  const handleQuickCut = () => {
    setPendingCutStart(null);
    const start = Math.max(trimStartMs, currentMs);
    const end = trimEndUnbounded ? start + 2500 : Math.min(trimEndMs, start + 2500);
    if (end > start) {
      onAddCut(start, end);
    }
  };

  return (
    <div className="timeline-editor">
      {/* Transport & Trim Toolbar */}
      <div className="timeline-toolbar">
        <div className="row-wrap" style={{ gap: 6 }}>
          <span className="badge tabular" title="Playhead position">
            {formatTimecode(currentMs)}
          </span>
          <span className="badge tabular" title="Kept clip range">
            {formatTimecode(trimStartMs)} – {trimEndUnbounded ? 'End' : formatTimecode(trimEndMs)}
          </span>
          {!trimEndUnbounded && (
            <span className="muted tabular" style={{ fontSize: 11 }}>
              Final {formatTimecode(keptDurationMs)}
            </span>
          )}
          <button
            type="button"
            className="button button-quiet timeline-mini-btn"
            title="Set clip start here (I)"
            onClick={() => {
              const next = Math.min(currentMs, Math.max(0, trimEndMs - 250));
              onChangeTrimStart(next);
            }}
          >
            Set In
          </button>
          <button
            type="button"
            className="button button-quiet timeline-mini-btn"
            title="Set clip end here (O)"
            onClick={() => {
              const next = Math.max(currentMs, Math.min(safeDur, trimStartMs + 250));
              onChangeTrimEnd(next);
            }}
          >
            Set Out
          </button>
          {isTrimmed && (
            <button
              type="button"
              className="button button-quiet timeline-mini-btn"
              title="Reset trim to full clip"
              onClick={onResetTrim}
            >
              <RotateCcw size={11} /> Reset
            </button>
          )}
        </div>
        <div className="row-wrap" style={{ gap: 6 }}>
          <button
            type="button"
            className={`button timeline-mini-btn ${abLoop ? 'button-primary' : ''}`}
            aria-pressed={abLoop}
            title="Loop between In and Out handles"
            onClick={onToggleAbLoop}
          >
            <Repeat size={12} /> Loop
          </button>
          <button
            type="button"
            className={`button timeline-mini-btn ${pendingCutStart !== null ? 'button-primary' : ''}`}
            title={
              pendingCutStart === null
                ? 'Mark the start of a section to cut out, scrub to its end, then click again'
                : 'Finish cutting from the marked point to the playhead'
            }
            onClick={handleMarkCutToggle}
          >
            <Scissors size={12} />{' '}
            {pendingCutStart === null
              ? 'Cut Range'
              : `Finish Cut (${formatTimecode(pendingCutStart)} → ${formatTimecode(currentMs)})`}
          </button>
          {pendingCutStart !== null ? (
            <button
              type="button"
              className="button button-quiet timeline-mini-btn"
              onClick={() => setPendingCutStart(null)}
            >
              Cancel
            </button>
          ) : (
            <button
              type="button"
              className="button button-quiet timeline-mini-btn"
              title="Cut out 2.5 seconds starting at the playhead"
              onClick={handleQuickCut}
            >
              Cut 2.5s
            </button>
          )}
        </div>
      </div>

      {/* Interactive Ruler + Waveform + Handles */}
      <div
        ref={trackRef}
        className={`timeline-canvas ${drag ? 'is-dragging' : ''}`}
        onPointerMove={onPointerMove}
        onPointerUp={endDrag}
        onPointerCancel={endDrag}
      >
        {/* Time Ruler */}
        <div
          className="timeline-ruler"
          onPointerDown={(e) => startDrag(e, { kind: 'playhead' })}
        >
          {ticks.map((t) => (
            <div
              key={t}
              className="timeline-tick"
              style={{ left: toPct(t) }}
            >
              <span className="timeline-tick-line" />
              <span className="timeline-tick-label tabular">{formatRulerTick(t)}</span>
            </div>
          ))}
          {bookmarks.map((bm) => (
            <button
              key={bm.id}
              type="button"
              className="timeline-bookmark-pin"
              style={{ left: toPct(bm.timestamp_ms) }}
              title={`${formatTimecode(bm.timestamp_ms)} · ${bm.note}`}
              aria-label={`Jump to bookmark ${bm.note}`}
              onPointerDown={(e) => e.stopPropagation()}
              onClick={(e) => {
                e.stopPropagation();
                onSeek(bm.timestamp_ms);
              }}
            />
          ))}
        </div>

        {/* Waveform & Selection Track */}
        <div
          className="timeline-track"
          onPointerDown={(e) => startDrag(e, { kind: 'playhead' })}
        >
          {/* Waveform Bars */}
          <div className="timeline-waveform" aria-hidden="true">
            {normalizedBars.map((heightPct, idx) => {
              const barMs = ((idx + 0.5) / normalizedBars.length) * safeDur;
              const inTrim = barMs >= trimStartMs && barMs <= trimEndMs;
              const inCut = middleCuts.some((c) => barMs >= c.start_ms && barMs <= c.end_ms);
              return (
                <div
                  key={idx}
                  className={`timeline-wave-bar ${inTrim && !inCut ? 'is-kept' : 'is-dim'}`}
                  style={{ height: `${heightPct}%` }}
                />
              );
            })}
          </div>

          {/* Shaded Trimmed-Out Regions */}
          {trimStartMs > 0 && (
            <div
              className="timeline-shade"
              style={{ left: 0, width: toPct(trimStartMs) }}
            />
          )}
          {trimEndMs < safeDur && (
            <div
              className="timeline-shade"
              style={{ left: toPct(trimEndMs), right: 0 }}
            />
          )}

          {/* Active Kept Window Border */}
          <div
            className="timeline-selection-frame"
            style={{
              left: toPct(trimStartMs),
              width: toPct(Math.max(0, trimEndMs - trimStartMs)),
            }}
          />

          {/* Live Pending Cut Preview */}
          {pendingCutStart !== null && (
            <div
              className="timeline-cut-preview"
              style={{
                left: toPct(Math.min(pendingCutStart, currentMs)),
                width: toPct(Math.max(50, Math.abs(currentMs - pendingCutStart))),
              }}
            />
          )}

          {/* Middle Cut Blocks (resizable + removable directly on timeline) */}
          {middleCuts.map((cut, idx) => (
            <div
              key={`${cut.start_ms}-${cut.end_ms}-${idx}`}
              className="timeline-cut-block"
              style={{
                left: toPct(cut.start_ms),
                width: toPct(Math.max(0, cut.end_ms - cut.start_ms)),
              }}
              title={`Cut ${formatTimecode(cut.start_ms)} – ${formatTimecode(cut.end_ms)}`}
              onPointerDown={(e) => e.stopPropagation()}
            >
              <div
                className="timeline-cut-edge is-left"
                role="slider"
                aria-label={`Adjust cut ${idx + 1} start`}
                aria-valuemin={trimStartMs}
                aria-valuemax={cut.end_ms}
                aria-valuenow={cut.start_ms}
                onPointerDown={(e) => startDrag(e, { kind: 'cut_start', index: idx })}
              />
              <button
                type="button"
                className="timeline-cut-remove"
                aria-label={`Remove cut ${idx + 1}`}
                title="Remove cut"
                onClick={(e) => {
                  e.stopPropagation();
                  onRemoveCut(idx);
                }}
              >
                <X size={10} />
              </button>
              <div
                className="timeline-cut-edge is-right"
                role="slider"
                aria-label={`Adjust cut ${idx + 1} end`}
                aria-valuemin={cut.start_ms}
                aria-valuemax={trimEndMs}
                aria-valuenow={cut.end_ms}
                onPointerDown={(e) => startDrag(e, { kind: 'cut_end', index: idx })}
              />
            </div>
          ))}

          {/* Left Trim Handle (In) */}
          <div
            className={`timeline-trim-handle is-start ${drag?.kind === 'trim_start' ? 'is-active' : ''}`}
            style={{ left: toPct(trimStartMs) }}
            role="slider"
            tabIndex={0}
            aria-label="Trim start"
            aria-valuemin={0}
            aria-valuemax={Math.max(0, trimEndMs - 250)}
            aria-valuenow={trimStartMs}
            title={`Trim start (${formatTimecode(trimStartMs)}) — drag to adjust`}
            onPointerDown={(e) => startDrag(e, { kind: 'trim_start' })}
            onKeyDown={(e) => {
              if (e.key === 'ArrowLeft') {
                e.preventDefault();
                const v = Math.max(0, trimStartMs - 250);
                onChangeTrimStart(v);
                onSeek(v);
              } else if (e.key === 'ArrowRight') {
                e.preventDefault();
                const v = Math.min(Math.max(0, trimEndMs - 250), trimStartMs + 250);
                onChangeTrimStart(v);
                onSeek(v);
              }
            }}
          >
            <span className="timeline-handle-grip" />
            {drag?.kind === 'trim_start' && (
              <span className="timeline-drag-tip tabular">{formatTimecode(trimStartMs)}</span>
            )}
          </div>

          {/* Right Trim Handle (Out) */}
          <div
            className={`timeline-trim-handle is-end ${drag?.kind === 'trim_end' ? 'is-active' : ''}`}
            style={{ left: toPct(trimEndMs) }}
            role="slider"
            tabIndex={0}
            aria-label="Trim end"
            aria-valuemin={Math.min(safeDur, trimStartMs + 250)}
            aria-valuemax={safeDur}
            aria-valuenow={trimEndMs}
            title={`Trim end (${trimEndUnbounded ? 'End' : formatTimecode(trimEndMs)}) — drag to adjust`}
            onPointerDown={(e) => startDrag(e, { kind: 'trim_end' })}
            onKeyDown={(e) => {
              if (e.key === 'ArrowLeft') {
                e.preventDefault();
                const v = Math.max(Math.min(safeDur, trimStartMs + 250), trimEndMs - 250);
                onChangeTrimEnd(v);
                onSeek(v);
              } else if (e.key === 'ArrowRight') {
                e.preventDefault();
                const v = Math.min(safeDur, trimEndMs + 250);
                onChangeTrimEnd(v);
                onSeek(v);
              }
            }}
          >
            <span className="timeline-handle-grip" />
            {drag?.kind === 'trim_end' && (
              <span className="timeline-drag-tip tabular">{formatTimecode(trimEndMs)}</span>
            )}
          </div>

          {/* Playhead Needle */}
          <div
            className="timeline-playhead"
            style={{ left: toPct(currentMs) }}
            onPointerDown={(e) => startDrag(e, { kind: 'playhead' })}
          >
            <span className="timeline-playhead-head" />
          </div>
        </div>
      </div>

      <div className="row-between muted" style={{ fontSize: 11 }}>
        <span>Drag the white handles to trim · Click anywhere to seek · Space play · J/L skip · I/O set in/out</span>
        {middleCuts.length > 0 && (
          <span className="tabular">
            {middleCuts.length} {middleCuts.length === 1 ? 'cut' : 'cuts'} removed
          </span>
        )}
      </div>
    </div>
  );
};
