import { useEffect, useRef, useState } from 'react';
import type { PointerEvent, RefObject } from 'react';
import {
  ArrowDownLeft,
  ArrowDownRight,
  ArrowUpLeft,
  ArrowUpRight,
  FlipHorizontal2,
  RotateCcw,
  Video,
} from 'lucide-react';
import { cameraBox, defaultCamera, frameStyle, moveCamera } from '../lib/framing';
import type { Size } from '../lib/framing';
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
  value: FacecamEdit;
  onChange: (p: FacecamEdit) => void;
  disabled?: boolean;
};
interface LayerProps extends PlacementProps {
  source: RefObject<HTMLVideoElement | null>;
  size: Size;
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
  disabled,
  onError,
}: LayerProps) {
  const video = useRef<HTMLVideoElement>(null);
  const [draft, setDraft] = useState<FacecamEdit | null>(null);
  const drag = useRef<{
    x: number;
    y: number;
    pointer: number;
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
  const coords = (e: PointerEvent) => {
    const d = drag.current;
    if (!d || e.pointerId !== d.pointer) return null;
    return moveCamera(
      d.value,
      size,
      ((e.clientX - d.x) * size.width) / d.w,
      ((e.clientY - d.y) * size.height) / d.h,
    );
  };
  const release = () => {
    drag.current = null;
    setDraft(null);
  };
  return (
    <div
      className={'camera-layer' + (draft ? ' moving' : '')}
      data-framing="camera"
      style={frameStyle(cameraBox(active, size), size)}
      role="group"
      aria-label="Facecam position"
      title="Drag to move facecam. A camera icon marks a point outside its recorded time."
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
        aria-label="Move facecam"
        disabled={disabled}
        className="camera-drag"
        onPointerDown={(e) => {
          if (e.button !== 0 || drag.current) return;
          const rect = e.currentTarget.parentElement?.parentElement?.getBoundingClientRect();
          if (!rect?.height || !rect.width) return;
          e.stopPropagation();
          e.currentTarget.setPointerCapture(e.pointerId);
          drag.current = {
            pointer: e.pointerId,
            x: e.clientX,
            y: e.clientY,
            w: rect.width,
            h: rect.height,
            value,
          };
        }}
        onPointerMove={(e) => {
          const p = coords(e);
          if (p) setDraft(p);
        }}
        onPointerUp={(e) => {
          const p = coords(e);
          if (p) onChange(p);
          release();
        }}
        onPointerCancel={release}
        onLostPointerCapture={release}
        onKeyDown={(e) => {
          if (e.key === 'Escape') {
            release();
            return;
          }
          if (!e.key.startsWith('Arrow')) return;
          e.stopPropagation();
          e.preventDefault();
          const step = e.shiftKey ? 20 : 2;
          onChange(
            moveCamera(
              value,
              size,
              e.key === 'ArrowLeft' ? -step : e.key === 'ArrowRight' ? step : 0,
              e.key === 'ArrowUp' ? -step : e.key === 'ArrowDown' ? step : 0,
            ),
          );
        }}
      />
    </div>
  );
}

const corners = [
  [0.03, 0.04, 'top left', ArrowUpLeft],
  [0.97, 0.04, 'top right', ArrowUpRight],
  [0.03, 0.96, 'bottom left', ArrowDownLeft],
  [0.97, 0.96, 'bottom right', ArrowDownRight],
] as const;

export function FacecamControls({
  value,
  onChange,
  error,
  compact = false,
  hdr = false,
  disabled,
}: PlacementProps & { error: string; compact?: boolean; hdr?: boolean }) {
  const patch = (diff: Partial<FacecamEdit>) => onChange({ ...value, ...diff });
  return (
    <div className="camera-controls stack-sm" data-framing="tools">
      <div className="row-between">
        <label className="camera-visible">
          <input
            type="checkbox"
            disabled={disabled}
            checked={value.visible}
            onChange={(e) => patch({ visible: e.target.checked })}
          />{' '}
          {compact ? 'Include facecam' : 'Show facecam'}
        </label>
        {value.visible && (
          <button
            className="capture-link"
            type="button"
            disabled={disabled}
            onClick={() => onChange({ ...defaultCamera })}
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
                  aria-pressed={Math.abs(value.x - x) < 0.001 && Math.abs(value.y - y) < 0.001}
                  onClick={() => patch({ x, y })}
                >
                  <Icon size={15} />
                </button>
              ))}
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
          {!compact && (
            <label className="cam-range">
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
          <div className="muted">
            Drag the camera on the picture to position it.
            {!compact ? ' Positive sync delays facecam.' : ''}
            {hdr ? ' Facecam exports use SDR.' : ''}
          </div>
        </>
      )}
      {!value.visible && (
        <div className="muted">
          The camera stays out of this export. Its original track is kept.
        </div>
      )}
    </div>
  );
}
