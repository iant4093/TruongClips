import React, { useEffect, useMemo, useRef, useState } from 'react';
import {
  Maximize,
  Pause,
  Play,
  Repeat,
  RotateCcw,
  Scissors,
  SkipBack,
  SkipForward,
  Subtitles,
  Volume1,
  Volume2,
  VolumeX,
  X,
  ZoomIn,
  ZoomOut,
} from 'lucide-react';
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
  isPlaying: boolean;
  muted: boolean;
  volume: number;
  hasCaptions: boolean;
  showCaptions: boolean;
  onTogglePlay: () => void;
  onStepSeconds: (deltaSec: number) => void;
  onToggleMute: () => void;
  onChangeVolume: (vol: number) => void;
  onToggleCaptions: () => void;
  onToggleFullscreen: () => void;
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

const ZOOM_LEVELS = [1, 2, 4, 8] as const;

function formatTimecode(ms: number): string {
  const s = Math.max(0, ms / 1000);
  const mins = Math.floor(s / 60);
  const rem = (s % 60).toFixed(1).padStart(4, '0');
  return `${mins}:${rem}`;
}

function formatRulerTick(ms: number, subSecond: boolean): string {
  const totalSec = Math.max(0, ms / 1000);
  const mins = Math.floor(totalSec / 60);
  if (subSecond) {
    const rem = (totalSec % 60).toFixed(1).padStart(4, '0');
    return `${mins}:${rem}`;
  }
  const secs = Math.round(totalSec) % 60;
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
  isPlaying,
  muted,
  volume,
  hasCaptions,
  showCaptions,
  onTogglePlay,
  onStepSeconds,
  onToggleMute,
  onChangeVolume,
  onToggleCaptions,
  onToggleFullscreen,
  onToggleAbLoop,
  onSeek,
  onChangeTrimStart,
  onChangeTrimEnd,
  onResetTrim,
  onAddCut,
  onUpdateCut,
  onRemoveCut,
}) => {
  const scrollRef = useRef<HTMLDivElement | null>(null);
  const trackRef = useRef<HTMLDivElement | null>(null);
  const waveCanvasRef = useRef<HTMLCanvasElement | null>(null);
  const [drag, setDrag] = useState<DragMode | null>(null);
  const [pendingCutStart, setPendingCutStart] = useState<number | null>(null);
  const [zoom, setZoom] = useState<number>(1);
  const [hoverMs, setHoverMs] = useState<number | null>(null);
  const [canvasWidth, setCanvasWidth] = useState<number>(600);

  const safeDur = Math.max(1000, durationMs);
  const toPct = (ms: number) => `${Math.min(100, Math.max(0, (ms / safeDur) * 100)).toFixed(3)}%`;

  // Track inner timeline pixel width so the HiDPI waveform canvas stays razor-sharp at any zoom.
  useEffect(() => {
    const el = trackRef.current;
    if (!el) return;
    const sync = () => {
      const w = el.clientWidth;
      if (w > 0) setCanvasWidth(w);
    };
    sync();
    if (typeof ResizeObserver === 'undefined') return;
    const ro = new ResizeObserver(sync);
    ro.observe(el);
    return () => ro.disconnect();
  }, [zoom]);

  const applyZoom = (nextZoom: number, anchorRatio?: number) => {
    const clamped = Math.max(1, Math.min(8, nextZoom));
    const scroller = scrollRef.current;
    const ratio = anchorRatio ?? currentMs / safeDur;
    setZoom(clamped);
    if (scroller && clamped > 1) {
      window.requestAnimationFrame(() => {
        const inner = trackRef.current;
        if (!inner) return;
        const targetX = ratio * inner.clientWidth - scroller.clientWidth * 0.5;
        scroller.scrollLeft = Math.max(0, targetX);
      });
    } else if (scroller) {
      scroller.scrollLeft = 0;
    }
  };

  const clientXToMs = (clientX: number): number => {
    const el = trackRef.current;
    if (!el) return 0;
    const rect = el.getBoundingClientRect();
    if (rect.width <= 0) return 0;
    const ratio = Math.min(1, Math.max(0, (clientX - rect.left) / rect.width));
    const snapMs = zoom >= 4 ? 20 : 50;
    return Math.round((ratio * safeDur) / snapMs) * snapMs;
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
    const ms = clientXToMs(e.clientX);
    setHoverMs(ms);
    if (!drag) return;
    applyDrag(drag, ms);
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

  // Visually normalize waveform peaks with gentle perceptual lift so quiet voices stay detailed.
  const normalizedPeaks = useMemo(() => {
    if (waveform.length === 0) return [];
    const peak = waveform.reduce((m, v) => (v > m ? v : m), 0);
    if (peak <= 0.005) return waveform.map(() => 0.06);
    const inv = 1 / peak;
    return waveform.map((v) => {
      const linear = Math.min(1, Math.max(0, v * inv));
      return Math.max(0.05, Math.pow(linear, 0.78));
    });
  }, [waveform]);

  const ticks = useMemo(() => {
    const visibleSecs = safeDur / 1000 / zoom;
    const stepSec =
      visibleSecs <= 4
        ? 0.5
        : visibleSecs <= 10
          ? 1
          : visibleSecs <= 24
            ? 2
            : visibleSecs <= 60
              ? 5
              : visibleSecs <= 150
                ? 15
                : visibleSecs <= 360
                  ? 30
                  : visibleSecs <= 900
                    ? 60
                    : 120;
    const totalSecs = safeDur / 1000;
    const out: number[] = [];
    for (let s = 0; s <= totalSecs + 0.001; s += stepSec) {
      out.push(Math.min(safeDur, Math.round(s * 1000)));
    }
    if (out.length === 0 || safeDur - out[out.length - 1] > stepSec * 400) {
      out.push(safeDur);
    }
    return { values: out, subSecond: stepSec < 1 };
  }, [safeDur, zoom]);

  // Draw crisp HiDPI vertical audio waveform bars onto the canvas.
  useEffect(() => {
    const canvas = waveCanvasRef.current;
    if (!canvas) return;
    let ctx: CanvasRenderingContext2D | null = null;
    try {
      ctx = canvas.getContext('2d');
    } catch {
      ctx = null;
    }
    if (!ctx) return;

    const cssW = Math.max(120, canvasWidth);
    const cssH = 74;
    const dpr = Math.min(window.devicePixelRatio || 1, 2);
    const targetW = Math.round(cssW * dpr);
    const targetH = Math.round(cssH * dpr);
    if (canvas.width !== targetW || canvas.height !== targetH) {
      canvas.width = targetW;
      canvas.height = targetH;
    }

    ctx.setTransform(dpr, 0, 0, dpr, 0, 0);
    ctx.clearRect(0, 0, cssW, cssH);

    // Subtle vertical grid lines aligned with ruler ticks
    ctx.strokeStyle = 'rgba(255, 255, 255, 0.045)';
    ctx.lineWidth = 1;
    for (const t of ticks.values) {
      const x = Math.round((t / safeDur) * cssW) + 0.5;
      ctx.beginPath();
      ctx.moveTo(x, 0);
      ctx.lineTo(x, cssH);
      ctx.stroke();
    }

    // Center zero-axis line
    const midY = cssH / 2;
    ctx.strokeStyle = 'rgba(255, 255, 255, 0.09)';
    ctx.beginPath();
    ctx.moveTo(0, midY + 0.5);
    ctx.lineTo(cssW, midY + 0.5);
    ctx.stroke();

    if (normalizedPeaks.length === 0) return;

    const pitch = 2.5;
    const barW = 1.5;
    const barCount = Math.max(40, Math.floor(cssW / pitch));
    const maxHalfH = midY - 7;

    const keptGrad = ctx.createLinearGradient(0, 6, 0, cssH - 6);
    keptGrad.addColorStop(0, '#adc3eb');
    keptGrad.addColorStop(0.5, '#7f98c7');
    keptGrad.addColorStop(1, '#adc3eb');

    for (let i = 0; i < barCount; i++) {
      const startRatio = i / barCount;
      const endRatio = (i + 1) / barCount;
      const midRatio = (startRatio + endRatio) * 0.5;
      const barMs = midRatio * safeDur;

      const pStart = Math.floor(startRatio * normalizedPeaks.length);
      const pEnd = Math.max(pStart + 1, Math.ceil(endRatio * normalizedPeaks.length));
      let amp = 0;
      for (let k = pStart; k < Math.min(pEnd, normalizedPeaks.length); k++) {
        if (normalizedPeaks[k] > amp) amp = normalizedPeaks[k];
      }

      const inTrim = barMs >= trimStartMs && barMs <= trimEndMs;
      const inCut = middleCuts.some((c) => barMs >= c.start_ms && barMs <= c.end_ms);

      const halfH = Math.max(1.5, amp * maxHalfH);
      const x = i * pitch + 0.5;

      if (inCut) {
        ctx.fillStyle = 'rgba(214, 92, 92, 0.45)';
      } else if (inTrim) {
        ctx.fillStyle = keptGrad;
      } else {
        ctx.fillStyle = '#3a3e47';
      }

      ctx.fillRect(x, midY - halfH, barW, halfH * 2);
    }
  }, [canvasWidth, normalizedPeaks, safeDur, trimStartMs, trimEndMs, middleCuts, ticks]);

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

  const handleWheelZoom = (e: React.WheelEvent) => {
    if (!e.ctrlKey && !e.altKey) return;
    e.preventDefault();
    const curIdx = ZOOM_LEVELS.indexOf(zoom as (typeof ZOOM_LEVELS)[number]);
    const nextIdx =
      e.deltaY < 0
        ? Math.min(ZOOM_LEVELS.length - 1, (curIdx < 0 ? 0 : curIdx) + 1)
        : Math.max(0, (curIdx < 0 ? 0 : curIdx) - 1);
    const ratio = hoverMs !== null ? hoverMs / safeDur : currentMs / safeDur;
    applyZoom(ZOOM_LEVELS[nextIdx], ratio);
  };

  const stepZoom = (delta: -1 | 1) => {
    const curIdx = ZOOM_LEVELS.indexOf(zoom as (typeof ZOOM_LEVELS)[number]);
    const nextIdx = Math.max(0, Math.min(ZOOM_LEVELS.length - 1, (curIdx < 0 ? 0 : curIdx) + delta));
    applyZoom(ZOOM_LEVELS[nextIdx]);
  };

  const VolumeIcon = muted || volume === 0 ? VolumeX : volume < 0.5 ? Volume1 : Volume2;

  return (
    <div className="timeline-editor">
      {/* Row 1: Unified Editor Transport Deck (replaces redundant floating player overlay) */}
      <div className="editor-transport-deck">
        <div className="row" style={{ gap: 4 }}>
          <button
            type="button"
            className="button button-primary timeline-play-btn"
            aria-label={isPlaying ? 'Pause' : 'Play'}
            title={isPlaying ? 'Pause (Space)' : 'Play (Space)'}
            onClick={onTogglePlay}
          >
            {isPlaying ? <Pause size={13} /> : <Play size={13} />}
          </button>
          <button
            type="button"
            className="icon-button"
            aria-label="Step back 5 seconds"
            title="Back 5s (J)"
            onClick={() => onStepSeconds(-5)}
          >
            <SkipBack size={14} />
          </button>
          <button
            type="button"
            className="icon-button"
            aria-label="Step forward 5 seconds"
            title="Forward 5s (L)"
            onClick={() => onStepSeconds(5)}
          >
            <SkipForward size={14} />
          </button>

          <span className="editor-transport-sep" aria-hidden="true" />

          <button
            type="button"
            className="icon-button"
            aria-label={muted ? 'Unmute' : 'Mute'}
            title={muted ? 'Unmute' : 'Mute'}
            onClick={onToggleMute}
          >
            <VolumeIcon size={14} />
          </button>
          <input
            type="range"
            className="player-volume"
            aria-label="Volume"
            min={0}
            max={1}
            step={0.05}
            value={muted ? 0 : volume}
            onChange={(e) => onChangeVolume(Number(e.target.value))}
          />

          <span className="editor-transport-sep" aria-hidden="true" />

          <span className="editor-timecode tabular" title="Playhead / Total duration">
            <strong>{formatTimecode(currentMs)}</strong>
            <span className="muted"> / {trimEndUnbounded ? '—' : formatTimecode(safeDur)}</span>
          </span>
        </div>

        <div className="row" style={{ gap: 6 }}>
          {hasCaptions && (
            <button
              type="button"
              className={`icon-button ${showCaptions ? 'is-active' : ''}`}
              aria-label={showCaptions ? 'Hide captions' : 'Show captions'}
              aria-pressed={showCaptions}
              title={showCaptions ? 'Hide captions' : 'Show captions'}
              onClick={onToggleCaptions}
            >
              <Subtitles size={14} />
            </button>
          )}
          <div className="timeline-zoom-group" role="group" aria-label="Timeline zoom">
            <button
              type="button"
              className="button button-quiet timeline-mini-btn"
              disabled={zoom <= ZOOM_LEVELS[0]}
              title="Zoom out timeline"
              aria-label="Zoom out timeline"
              onClick={() => stepZoom(-1)}
            >
              <ZoomOut size={12} />
            </button>
            <button
              type="button"
              className="button button-quiet timeline-mini-btn tabular"
              title="Click to reset zoom (or Ctrl+scroll over waveform)"
              onClick={() => applyZoom(1)}
            >
              {zoom}×
            </button>
            <button
              type="button"
              className="button button-quiet timeline-mini-btn"
              disabled={zoom >= ZOOM_LEVELS[ZOOM_LEVELS.length - 1]}
              title="Zoom in timeline for finer audio scrubbing"
              aria-label="Zoom in timeline"
              onClick={() => stepZoom(1)}
            >
              <ZoomIn size={12} />
            </button>
          </div>
          <button
            type="button"
            className="icon-button"
            aria-label="Full screen"
            title="Full screen preview"
            onClick={onToggleFullscreen}
          >
            <Maximize size={14} />
          </button>
        </div>
      </div>

      {/* Row 2: Trim & Cut Actions */}
      <div className="timeline-toolbar">
        <div className="row-wrap" style={{ gap: 6 }}>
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

      {/* Row 3: Scrollbar-Free Waveform & Trim Track (horizontal scroll appears ONLY when zoomed > 1x) */}
      <div
        ref={scrollRef}
        className={`timeline-shell ${zoom > 1 ? 'is-zoomed' : ''}`}
        onWheel={handleWheelZoom}
      >
        <div
          className="timeline-viewport"
          style={{ width: zoom > 1 ? `${zoom * 100}%` : '100%' }}
        >
          <div
            ref={trackRef}
            className={`timeline-canvas ${drag ? 'is-dragging' : ''}`}
            onPointerMove={onPointerMove}
            onPointerUp={endDrag}
            onPointerCancel={endDrag}
            onPointerLeave={() => setHoverMs(null)}
          >
            {/* Time Ruler */}
            <div
              className="timeline-ruler"
              onPointerDown={(e) => startDrag(e, { kind: 'playhead' })}
            >
              {ticks.values.map((t) => {
                const px = (t / safeDur) * canvasWidth;
                const distRight = canvasWidth - px;
                const isRightEdge = distRight < 40;
                // Avoid colliding intermediate tick labels with the right-edge end tick.
                if (t > 0 && t < safeDur && distRight < 46) {
                  return (
                    <div
                      key={t}
                      className="timeline-tick"
                      style={{ left: toPct(t) }}
                    >
                      <span className="timeline-tick-line" />
                    </div>
                  );
                }
                return (
                  <div
                    key={t}
                    className={`timeline-tick ${isRightEdge ? 'is-edge-right' : ''}`}
                    style={{ left: toPct(t) }}
                  >
                    <span className="timeline-tick-line" />
                    <span className="timeline-tick-label tabular">
                      {formatRulerTick(t, ticks.subSecond)}
                    </span>
                  </div>
                );
              })}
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
              <canvas
                ref={waveCanvasRef}
                className="timeline-wave-canvas"
                aria-hidden="true"
              />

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

              <div
                className="timeline-selection-frame"
                style={{
                  left: toPct(trimStartMs),
                  width: toPct(Math.max(0, trimEndMs - trimStartMs)),
                }}
              />

              {pendingCutStart !== null && (
                <div
                  className="timeline-cut-preview"
                  style={{
                    left: toPct(Math.min(pendingCutStart, currentMs)),
                    width: toPct(Math.max(50, Math.abs(currentMs - pendingCutStart))),
                  }}
                />
              )}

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
              </div>
            </div>

            {/* Hover / Drag Scrub Time Readout (flips left near right edge so it never clips off-screen) */}
            {(() => {
              const activeMs =
                drag !== null
                  ? drag.kind === 'trim_start'
                    ? trimStartMs
                    : drag.kind === 'trim_end'
                      ? trimEndMs
                      : drag.kind === 'cut_start'
                        ? (middleCuts[drag.index]?.start_ms ?? currentMs)
                        : drag.kind === 'cut_end'
                          ? (middleCuts[drag.index]?.end_ms ?? currentMs)
                          : currentMs
                  : hoverMs;
              if (activeMs === null) return null;
              const px = (activeMs / safeDur) * canvasWidth;
              const flipLeft = canvasWidth - px < 58;
              return (
                <div
                  className={`timeline-hover-line ${drag ? 'is-dragging' : ''}`}
                  style={{ left: toPct(activeMs) }}
                  aria-hidden="true"
                >
                  <span className={`timeline-hover-tip tabular ${flipLeft ? 'is-flip-left' : ''}`}>
                    {formatTimecode(activeMs)}
                  </span>
                </div>
              );
            })()}

            {/* Playhead Needle (spans full ruler + track inside timeline-canvas bounds) */}
            <div
              className="timeline-playhead"
              style={{ left: toPct(currentMs) }}
              onPointerDown={(e) => startDrag(e, { kind: 'playhead' })}
            >
              <span className="timeline-playhead-head" />
            </div>
          </div>
        </div>
      </div>

      <div className="row-between muted" style={{ fontSize: 11 }}>
        <span>
          Drag handles to trim · Click waveform to scrub · Ctrl+scroll to zoom · Space play · J/L skip · I/O set in/out
        </span>
        {middleCuts.length > 0 && (
          <span className="tabular">
            {middleCuts.length} {middleCuts.length === 1 ? 'cut' : 'cuts'} removed
          </span>
        )}
      </div>
    </div>
  );
};
