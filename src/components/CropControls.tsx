import { useRef, useState } from 'react';
import type { KeyboardEvent, PointerEvent } from 'react';
import { Check, Crop, Maximize2, RotateCcw } from 'lucide-react';
import {
  drawCrop,
  constrain,
  cropBox,
  cropPresets,
  customCrop,
  dragCrop,
  frameStyle,
  ratioBox,
  whole,
} from '../lib/framing';
import type { Box, Handle, Size } from '../lib/framing';
import type { CropSettings } from '../types/ipc';

const handles: Array<[Handle, string]> = [
  ['nw', 'top left'],
  ['n', 'top'],
  ['ne', 'top right'],
  ['e', 'right'],
  ['se', 'bottom right'],
  ['s', 'bottom'],
  ['sw', 'bottom left'],
  ['w', 'left'],
];
interface Drag {
  pointer: number;
  kind: Handle | 'draw';
  box: Box;
  rect: DOMRect;
  x: number;
  y: number;
}

export function CropOverlay({
  source,
  box,
  ratio,
  onCommit,
  onDone,
}: {
  source: Size;
  box: Box;
  ratio: number;
  onCommit: (b: Box) => void;
  onDone: () => void;
}) {
  const drag = useRef<Drag | null>(null);
  const [live, setLive] = useState<Box | null>(null);
  const active = live ?? box;
  function cancel() {
    drag.current = null;
    setLive(null);
  }
  function position(e: PointerEvent, d: Drag) {
    const { rect, kind } = d;
    const dx = ((e.clientX - d.x) * source.width) / rect.width;
    const dy = ((e.clientY - d.y) * source.height) / rect.height;
    if (kind === 'draw') {
      const fromX = ((d.x - rect.left) * source.width) / rect.width;
      const fromY = ((d.y - rect.top) * source.height) / rect.height;
      return drawCrop(source, fromX, fromY, dx, dy, ratio || (e.shiftKey ? 1 : 0));
    }
    return dragCrop(
      d.box,
      source,
      kind,
      dx,
      dy,
      ratio || (e.shiftKey ? d.box.width / d.box.height : 0),
    );
  }
  function keyMove(e: KeyboardEvent, kind: Handle) {
    if (e.key === 'Escape' || e.key === 'Enter') {
      e.preventDefault();
      e.stopPropagation();
      if (drag.current) cancel();
      else onDone();
      return;
    }
    if (!['ArrowDown', 'ArrowUp', 'ArrowLeft', 'ArrowRight'].includes(e.key)) return;
    e.preventDefault();
    e.stopPropagation();
    const step = e.shiftKey ? 20 : 2;
    onCommit(
      dragCrop(
        box,
        source,
        kind,
        e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : 0,
        e.key === 'ArrowUp' ? -step : e.key === 'ArrowDown' ? step : 0,
        ratio,
      ),
    );
  }
  return (
    <div
      className="crop-surface"
      data-framing="crop"
      aria-label="Adjust crop"
      tabIndex={-1}
      onKeyDown={(e) => {
        if (e.target === e.currentTarget) keyMove(e, 'move');
      }}
      onPointerDown={(e) => {
        if (e.button !== 0 || drag.current) return;
        const target = (e.target as HTMLElement).closest<HTMLElement>('[data-handle]');
        const rect = e.currentTarget.getBoundingClientRect();
        if (!rect.width || !rect.height) return;
        const kind = (target?.dataset.handle ?? 'draw') as Drag['kind'];
        e.preventDefault();
        e.stopPropagation();
        (target ?? e.currentTarget).focus({ preventScroll: true });
        drag.current = { pointer: e.pointerId, kind, rect, box, x: e.clientX, y: e.clientY };
        e.currentTarget.setPointerCapture(e.pointerId);
      }}
      onPointerMove={(e) => {
        const d = drag.current;
        if (
          d?.pointer === e.pointerId &&
          (Math.abs(e.clientX - d.x) + Math.abs(e.clientY - d.y) > 1 || live)
        )
          setLive(position(e, d));
      }}
      onPointerUp={(e) => {
        const d = drag.current;
        if (d?.pointer !== e.pointerId) return;
        if (Math.abs(e.clientX - d.x) + Math.abs(e.clientY - d.y) > (d.kind === 'draw' ? 4 : 1))
          onCommit(position(e, d));
        cancel();
      }}
      onPointerCancel={cancel}
      onLostPointerCapture={cancel}
      onDoubleClick={(e) => {
        if ((e.target as HTMLElement).closest('[data-handle="move"]')) onDone();
      }}
    >
      <div
        className={'crop-selection' + (live ? ' is-dragging' : '')}
        style={frameStyle(active, source)}
      >
        <button
          type="button"
          className="crop-move"
          data-handle="move"
          aria-label="Move crop"
          title="Drag to move · Arrow keys to nudge · Double-click to finish"
          onKeyDown={(e) => keyMove(e, 'move')}
        />
        {handles.map(([dir, label]) => (
          <button
            type="button"
            key={dir}
            data-handle={dir}
            className={'crop-grip grip-' + dir}
            aria-label={'Resize crop from ' + label}
            onKeyDown={(e) => keyMove(e, dir)}
          />
        ))}
      </div>
      {live && (
        <span className="crop-readout">
          {active.width} × {active.height}
        </span>
      )}
    </div>
  );
}

function PixelField({
  name,
  value,
  onChange,
}: {
  name: string;
  value: number;
  onChange: (v: number) => void;
}) {
  const [draft, setDraft] = useState<string | null>(null);
  return (
    <label>
      {name}
      <input
        type="number"
        aria-label={'Crop ' + name.toLowerCase()}
        min={0}
        step={2}
        value={draft ?? value}
        onChange={(e) => setDraft(e.target.value)}
        onKeyDown={(e) => {
          if (e.key === 'Enter') e.currentTarget.blur();
          if (e.key === 'Escape') {
            e.stopPropagation();
            setDraft(null);
          }
        }}
        onBlur={() => {
          if (draft !== null && draft.trim() !== '' && Number.isFinite(+draft)) onChange(+draft);
          setDraft(null);
        }}
      />
    </label>
  );
}

interface Props {
  crop: CropSettings;
  source: Size;
  editing: boolean;
  ratio: number;
  setRatio: (v: number) => void;
  onEdit: (editing: boolean) => void;
  onChange: (c: CropSettings) => void;
}

export function CropControls({ crop, source, editing, ratio, setRatio, onEdit, onChange }: Props) {
  const box = cropBox(crop, source);
  const set = (b: Box) => onChange(customCrop(b, source));
  const ratios = [
    ['Free', 0],
    ['16:9', 16 / 9],
    ['9:16', 9 / 16],
    ['1:1', 1],
    ['4:5', 4 / 5],
    ['4:3', 4 / 3],
  ] as const;
  const update = (k: keyof Box, v: number) => {
    if (k === 'width' || k === 'height') {
      const w = k === 'width' ? v : ratio ? v * ratio : box.width;
      const h = k === 'height' ? v : ratio ? v / ratio : box.height;
      const bound = ratio
        ? Math.min(1, source.width / Math.max(1, w), source.height / Math.max(1, h))
        : 1;
      const next = constrain({ ...box, width: w * bound, height: h * bound }, source);
      // Keep the top-left anchor while typing exact dimensions. When an
      // edge hits the source, move the box just enough to fit.
      set(ratio ? { ...ratioBox(next, source, ratio), x: box.x, y: box.y } : next);
    } else set({ ...box, [k]: v });
  };
  return (
    <div className="framing-controls stack-sm" data-framing="tools">
      <div className="crop-presets">
        {cropPresets.map((p) => (
          <button
            key={p.id}
            type="button"
            className="button"
            aria-pressed={crop.preset === p.id}
            onClick={() => {
              if (p.id === 'custom') {
                const start =
                  crop.preset === 'none'
                    ? {
                        x: source.width * 0.1,
                        y: source.height * 0.1,
                        width: source.width * 0.8,
                        height: source.height * 0.8,
                      }
                    : box;
                set(start);
                onEdit(true);
              } else {
                onChange({
                  ...whole,
                  preset: p.id,
                  zoom: p.id === 'zoom16x9' ? Math.max(crop.zoom, 1.35) : 1,
                });
                onEdit(false);
              }
              if (crop.preset !== p.id) setRatio(0);
            }}
          >
            {p.label}
          </button>
        ))}
      </div>
      {crop.preset === 'zoom16x9' && (
        <label className="settings-field">
          <span>Zoom Level ({crop.zoom.toFixed(2)}×)</span>
          <input
            type="range"
            className="studio-range"
            min={1.1}
            max={3}
            step={0.05}
            value={crop.zoom}
            onChange={(e) => onChange({ ...crop, zoom: Number(e.target.value) })}
          />
        </label>
      )}
      {crop.preset === 'custom' && (
        <>
          <div className="row-between">
            <strong>Aspect ratio</strong>
            <button
              className="capture-link"
              type="button"
              onClick={() => {
                setRatio(0);
                set({ ...source, x: 0, y: 0 });
                onEdit(true);
              }}
            >
              <RotateCcw size={12} /> Reset
            </button>
          </div>
          <div className="ratio-choices">
            {ratios.map(([label, value]) => (
              <button
                type="button"
                key={label}
                className="button"
                aria-pressed={ratio === value}
                onClick={() => {
                  setRatio(value);
                  if (value) set(ratioBox(box, source, value));
                  onEdit(true);
                }}
              >
                {label}
              </button>
            ))}
          </div>
          <div className="crop-numbers">
            <PixelField name="Width" value={box.width} onChange={(v) => update('width', v)} />
            <PixelField name="Height" value={box.height} onChange={(v) => update('height', v)} />
            <PixelField name="Left" value={box.x} onChange={(v) => update('x', v)} />
            <PixelField name="Top" value={box.y} onChange={(v) => update('y', v)} />
          </div>
          <div className="v2-wrap">
            <button className="button" type="button" onClick={() => onEdit(!editing)}>
              {editing ? <Check size={13} /> : <Crop size={13} />}
              {editing ? 'Done cropping' : 'Edit crop'}
            </button>
            <button
              className="button"
              type="button"
              onClick={() =>
                set({
                  ...box,
                  x: (source.width - box.width) / 2,
                  y: (source.height - box.height) / 2,
                })
              }
            >
              <Maximize2 size={13} /> Center
            </button>
          </div>
          {editing && (
            <div className="muted">
              Drag inside to move or outside to draw. Resize from any edge. Arrow keys nudge by 2
              px.
            </div>
          )}
        </>
      )}
      {crop.preset !== 'none' && !editing && (
        <div className="muted tabular">
          Output frame · {box.width} × {box.height} px
        </div>
      )}
    </div>
  );
}
