import { useEffect, useRef, useState } from 'react';
import type { KeyboardEvent, PointerEvent, RefObject } from 'react';
import {
  ArrowDownLeft,
  ArrowDownRight,
  ArrowUpLeft,
  ArrowUpRight,
  FlipHorizontal2,
  RotateCcw,
  Video,
} from 'lucide-react';
import { PixelField } from './PixelField';
import {
  cameraBox,
  defaultCamera,
  frameStyle,
  dragCamera,
  placeCamera,
  sizeCamera,
} from '../lib/framing';
import type { Size, CameraHandle } from '../lib/framing';
import type { CameraTrack, FacecamEdit } from '../types/ipc';
import * as api from '../lib/tauri';

export function useCameraSource(
  clipId: string | null,
  track: CameraTrack | null,
  visible: boolean,
) {
  const id = visible && track ? clipId : null;
  const key = id && track ? id + '/' + track.id : null;
  const [loaded, setLoaded] = useState<{ id: string; url: string; error: string } | null>(null);
  useEffect(() => {
    if (!id || !key) return;
    let canceled = false;
    void api
      .facecamSource(id)
      .then((path) => {
        if (!path) throw new Error('Camera file missing. Hide facecam to export clean gameplay.');
        if (!canceled) setLoaded({ id: key, url: api.toAssetUrl(path), error: '' });
      })
      .catch((err) => {
        if (!canceled) setLoaded({ id: key, url: '', error: String(err) });
      });
    return () => {
      canceled = true;
    };
  }, [id, key]);
  return {
    url: loaded?.id === key ? loaded.url : '',
    error: loaded?.id === key ? loaded.error : '',
    onError: () =>
      key &&
      setLoaded({
        id: key,
        url: '',
        error: 'Cannot play this camera file. Hide facecam to export clean gameplay.',
      }),
  };
}

// Use the native video clocks. Seek only on scrubs, cuts or an actual drift.
// The editor does not repaint on every frame. The camera owns no audio track.
export function syncCamera(
  main: HTMLVideoElement,
  cam: HTMLVideoElement,
  offsetMs: number,
  durationMs: number,
) {
  let pausedForBuffer = main.readyState < 3;
  let pending = 0;
  const sync = (force = false) => {
    window.clearTimeout(pending);
    const t = main.currentTime - offsetMs / 1000;
    const end = Math.min(
      durationMs / 1000,
      Number.isFinite(cam.duration) && cam.duration > 0 ? cam.duration : Infinity,
    );
    const inside = t >= 0 && t < end;
    cam.style.visibility = inside ? 'visible' : 'hidden';
    cam.parentElement?.classList.toggle('camera-gap', !inside && main.paused);
    cam.parentElement?.classList.toggle('outside-layer', !inside && !main.paused);
    if (!inside || main.paused || main.ended || main.seeking || pausedForBuffer) {
      if (!cam.paused) cam.pause();
    }
    if (
      cam.readyState >= 1 &&
      inside &&
      (force || Math.abs(cam.currentTime - t) > (main.paused ? 0.02 : 0.075))
    )
      cam.currentTime = t;
    if (main.paused || main.ended || pausedForBuffer || main.seeking) return;
    const rate = main.playbackRate || 1;
    if (!inside) {
      if (t < 0 && -t < 1)
        pending = window.setTimeout(() => sync(), Math.max(15, (-t * 1000) / rate));
      return;
    }
    if (cam.playbackRate !== rate) cam.playbackRate = rate;
    if (cam.paused && cam.readyState >= 1) void cam.play().catch(() => {});
    if (end - t < 1)
      pending = window.setTimeout(() => sync(), Math.max(15, ((end - t) * 1000) / rate));
  };
  const hard = () => sync(true);
  const normal = () => sync();
  const playing = () => {
    pausedForBuffer = false;
    hard();
  };
  const waiting = () => {
    pausedForBuffer = true;
    normal();
  };
  const events: Record<string, () => void> = {
    playing,
    waiting,
    seeked: hard,
    seeking: hard,
    pause: hard,
    timeupdate: normal,
    ratechange: normal,
    ended: normal,
    loadedmetadata: hard,
  };
  for (const [e, handler] of Object.entries(events)) main.addEventListener(e, handler);
  cam.addEventListener('loadedmetadata', hard);
  hard();
  return () => {
    window.clearTimeout(pending);
    for (const [e, handler] of Object.entries(events)) main.removeEventListener(e, handler);
    cam.removeEventListener('loadedmetadata', hard);
    if (!cam.paused) cam.pause();
  };
}

type PlacementProps = {
  editing: boolean;
  onEdit: (value: boolean) => void;
  size: Size;
  value: FacecamEdit;
  onChange: (p: FacecamEdit) => void;
  disabled?: boolean;
};
interface LayerProps extends PlacementProps {
  source: RefObject<HTMLVideoElement | null>;
  track: CameraTrack;
  url: string;
  onError: () => void;
}
export function FacecamLayer({
  source,
  url,
  value,
  onChange,
  track,
  size,
  editing,
  onEdit,
  disabled,
  onError,
}: LayerProps) {
  const video = useRef<HTMLVideoElement>(null);
  const [draft, setDraft] = useState<FacecamEdit | null>(null);
  const drag = useRef<{
    x: number;
    y: number;
    pointer: number;
    handle: CameraHandle;
    w: number;
    h: number;
    value: FacecamEdit;
  } | null>(null);
  useEffect(() => {
    const main = source.current;
    const cam = video.current;
    if (main && cam)
      return syncCamera(main, cam, track.offset_ms + value.sync_ms, track.duration_ms);
  }, [source, url, value.sync_ms, track.offset_ms, track.duration_ms]);
  const active = draft ?? value;
  const mover = useRef<HTMLButtonElement>(null);
  useEffect(() => {
    if (editing && !drag.current) mover.current?.focus({ preventScroll: true });
  }, [editing]);
  const release = () => {
    drag.current = null;
    setDraft(null);
  };
  const coords = (e: PointerEvent) => {
    const d = drag.current;
    if (!d || e.pointerId !== d.pointer) return null;
    return dragCamera(
      d.value,
      size,
      d.handle,
      ((e.clientX - d.x) * size.width) / d.w,
      ((e.clientY - d.y) * size.height) / d.h,
    );
  };
  const handleEvents = (handle: CameraHandle) => ({
    disabled,
    onPointerDown: (e: PointerEvent<HTMLButtonElement>) => {
      if (disabled || e.button !== 0 || drag.current) return;
      const rect = e.currentTarget.parentElement?.parentElement?.getBoundingClientRect();
      if (!rect?.height || !rect.width) return;
      e.preventDefault();
      e.stopPropagation();
      e.currentTarget.focus({ preventScroll: true });
      e.currentTarget.setPointerCapture(e.pointerId);
      drag.current = {
        pointer: e.pointerId,
        handle,
        x: e.clientX,
        y: e.clientY,
        w: rect.width,
        h: rect.height,
        value,
      };
    },
    onPointerMove: (e: PointerEvent) => {
      const next = coords(e);
      if (next) setDraft(next);
    },
    onPointerUp: (e: PointerEvent) => {
      const next = coords(e);
      if (!next) return;
      if (!disabled) {
        if (next.x !== value.x || next.y !== value.y || next.width !== value.width) onChange(next);
        else if (!editing) onEdit(true);
      }
      release();
    },
    onPointerCancel: release,
    onLostPointerCapture: release,
    onKeyDown: (e: KeyboardEvent) => {
      if (e.key === 'Escape' || e.key === 'Enter') {
        if (!editing && !drag.current && e.key === 'Escape') return;
        e.stopPropagation();
        e.preventDefault();
        if (drag.current) release();
        else onEdit(!editing);
        return;
      }
      if (!e.key.startsWith('Arrow')) return;
      e.stopPropagation();
      e.preventDefault();
      if (!editing) onEdit(true);
      const step = e.shiftKey ? 20 : 2;
      onChange(
        dragCamera(
          value,
          size,
          handle,
          e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : 0,
          e.key === 'ArrowUp' ? -step : e.key === 'ArrowDown' ? step : 0,
        ),
      );
    },
  });
  return (
    <div
      className="camera-layer"
      data-editing={(editing && !disabled) || undefined}
      data-moving={!!draft || undefined}
      data-framing="camera"
      style={frameStyle(cameraBox(active, size), size)}
      role="group"
      aria-label="Facecam position"
      title="Drag to move facecam"
    >
      <video
        key={url}
        src={url}
        ref={video}
        muted
        playsInline
        preload="auto"
        disablePictureInPicture
        aria-hidden="true"
        style={{ transform: value.mirror ? 'scaleX(-1)' : undefined }}
        onError={onError}
      />
      <Video className="gap-icon" size={16} />
      <button
        type="button"
        ref={mover}
        aria-label="Move facecam"
        className="camera-drag"
        {...handleEvents('move')}
      />
      {editing &&
        corners.map(([, , label, , corner]) => (
          <button
            key={corner}
            type="button"
            aria-label={'Resize facecam ' + label}
            className={'camera-grip camera-grip-' + corner}
            {...handleEvents(corner)}
          />
        ))}
    </div>
  );
}

const corners = [
  [0.03, 0.04, 'top left', ArrowUpLeft, 'nw'],
  [0.97, 0.04, 'top right', ArrowUpRight, 'ne'],
  [0.03, 0.96, 'bottom left', ArrowDownLeft, 'sw'],
  [0.97, 0.96, 'bottom right', ArrowDownRight, 'se'],
] as const;

export function FacecamControls({
  size,
  editing,
  onEdit,
  value,
  onChange,
  error,
  compact = false,
  hdr = false,
  disabled,
}: PlacementProps & { error: string; compact?: boolean; hdr?: boolean }) {
  const box = cameraBox(value, size);
  const resize = (px: number) =>
    onChange(placeCamera(sizeCamera(value, size, px), size, box.x, box.y));
  const preset = corners.find(
    ([x, y]) => Math.abs(value.x - x) < 0.001 && Math.abs(value.y - y) < 0.001,
  );
  const patch = (diff: Partial<FacecamEdit>) => onChange({ ...value, ...diff });
  return (
    <div className="camera-controls stack-sm" data-framing="tools">
      <div className="row-between">
        <label className="camera-visible">
          <input
            type="checkbox"
            disabled={disabled}
            checked={value.visible}
            onChange={(e) => {
              onEdit(false);
              patch({ visible: e.target.checked });
            }}
          />{' '}
          {compact ? 'Include facecam' : 'Show facecam'}
        </label>
        {value.visible && (
          <button
            className="capture-link"
            type="button"
            disabled={disabled}
            onClick={() => {
              onEdit(false);
              onChange({ ...defaultCamera });
            }}
          >
            <RotateCcw size={12} /> Reset
          </button>
        )}
      </div>
      {value.visible && error && (
        <div className="camera-error" role="alert">
          {error}
        </div>
      )}
      {value.visible && !error && (
        <>
          <div className="row-between">
            <div className="corner-options" aria-label="Camera position">
              {corners.map(([x, y, label, Icon]) => (
                <button
                  type="button"
                  key={label}
                  aria-label={'Facecam ' + label}
                  title={label}
                  disabled={disabled}
                  className="button"
                  aria-pressed={!editing && preset?.[2] === label}
                  onClick={() => {
                    onEdit(false);
                    patch({ x, y });
                  }}
                >
                  <Icon size={15} />
                </button>
              ))}
              <button
                type="button"
                className="button"
                aria-label={editing ? 'Done positioning facecam' : 'Custom facecam position'}
                aria-pressed={editing || !preset}
                disabled={disabled}
                onClick={() => onEdit(!editing)}
              >
                {editing ? 'Done' : 'Custom'}
              </button>
            </div>
            <button
              type="button"
              className="button"
              disabled={disabled}
              aria-pressed={value.mirror}
              onClick={() => patch({ mirror: !value.mirror })}
            >
              <FlipHorizontal2 size={14} />
              Mirror
            </button>
          </div>
          <label className="cam-range">
            <span>Size</span>
            <input
              className="studio-range"
              type="range"
              min={10}
              max={60}
              disabled={disabled}
              aria-label="Facecam size"
              value={Math.round(value.width * 100)}
              onChange={(e) => patch({ width: Number(e.target.value) / 100 })}
            />
            <span>{Math.round(value.width * 100)}%</span>
          </label>
          <details className="inspector-more">
            <summary>Fine tune</summary>
            <div className="stack-md">
              <div className="crop-numbers">
                <PixelField
                  group="Facecam"
                  name="Width"
                  value={box.width}
                  onChange={(v) => resize(v)}
                />
                <PixelField
                  group="Facecam"
                  name="Height"
                  value={box.height}
                  onChange={(v) => resize((v * 16) / 9)}
                />
                <PixelField
                  group="Facecam"
                  name="Left"
                  value={box.x}
                  onChange={(v) => onChange(placeCamera(value, size, v, box.y))}
                />
                <PixelField
                  group="Facecam"
                  name="Top"
                  value={box.y}
                  onChange={(v) => onChange(placeCamera(value, size, box.x, v))}
                />
              </div>
              {!compact && (
                <label className="cam-range" title="Positive values delay the camera">
                  <span>Sync</span>
                  <input
                    className="studio-range"
                    type="range"
                    min={-2000}
                    max={2000}
                    step={10}
                    aria-label="Facecam sync"
                    value={value.sync_ms}
                    onChange={(e) => patch({ sync_ms: Number(e.target.value) })}
                  />
                  <span>
                    {value.sync_ms > 0 ? '+' : ''}
                    {value.sync_ms} ms
                  </span>
                </label>
              )}
            </div>
          </details>{' '}
          {hdr && <div className="muted">Exports with facecam use SDR.</div>}
        </>
      )}
    </div>
  );
}
