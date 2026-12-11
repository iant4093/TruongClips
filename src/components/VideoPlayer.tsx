import React, { useCallback, useEffect, useRef, useState } from 'react';
import { Maximize, Minimize, Pause, Play, Volume1, Volume2, VolumeX } from 'lucide-react';

function formatClock(totalSecs: number): string {
  if (!Number.isFinite(totalSecs) || totalSecs < 0) return '0:00';
  const s = Math.floor(totalSecs);
  const h = Math.floor(s / 3600);
  const m = Math.floor((s % 3600) / 60);
  const sec = String(s % 60).padStart(2, '0');
  return h > 0 ? `${h}:${String(m).padStart(2, '0')}:${sec}` : `${m}:${sec}`;
}

type VideoProps = Omit<React.VideoHTMLAttributes<HTMLVideoElement>, 'controls'>;

interface VideoPlayerProps extends VideoProps {
  videoRef?: React.RefObject<HTMLVideoElement | null>;
  /** Drawn over the picture, under the controls (crop guides, error messages). */
  overlay?: React.ReactNode;
  className?: string;
  stageStyle?: React.CSSProperties;
}

/**
 * The app's own video player: the browser's built-in controls replaced with ones in the app's
 * style. Progress is drawn straight to the DOM on each frame while playing, so playback never
 * re-renders the screen around it.
 */
export const VideoPlayer: React.FC<VideoPlayerProps> = ({
  videoRef: externalRef,
  overlay,
  className,
  stageStyle,
  style,
  onLoadedMetadata,
  ...videoProps
}) => {
  const innerRef = useRef<HTMLVideoElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const fillRef = useRef<HTMLDivElement | null>(null);
  const timeRef = useRef<HTMLSpanElement | null>(null);
  const scrubbingRef = useRef(false);
  const [paused, setPaused] = useState(true);
  const [duration, setDuration] = useState(0);
  const [muted, setMuted] = useState(false);
  const [volume, setVolume] = useState(1);
  const [fullscreen, setFullscreen] = useState(false);
  const [filled, setFilled] = useState(false);
  const [idle, setIdle] = useState(false);
  const idleTimer = useRef(0);

  const setRefs = useCallback(
    (el: HTMLVideoElement | null) => {
      innerRef.current = el;
      if (externalRef) (externalRef as React.MutableRefObject<HTMLVideoElement | null>).current = el;
    },
    [externalRef],
  );

  const drawProgress = useCallback(() => {
    const v = innerRef.current;
    if (!v) return;
    const dur = Number.isFinite(v.duration) && v.duration > 0 ? v.duration : 0;
    const pct = dur > 0 ? Math.min(100, (v.currentTime / dur) * 100) : 0;
    if (fillRef.current) fillRef.current.style.width = `${pct}%`;
    if (timeRef.current) {
      timeRef.current.textContent = `${formatClock(v.currentTime)} / ${formatClock(dur)}`;
    }
  }, []);

  // Smooth progress only while playing; paused players cost nothing.
  useEffect(() => {
    if (paused) {
      drawProgress();
      return;
    }
    let raf = 0;
    const tick = () => {
      drawProgress();
      raf = window.requestAnimationFrame(tick);
    };
    raf = window.requestAnimationFrame(tick);
    return () => window.cancelAnimationFrame(raf);
  }, [paused, drawProgress]);

  useEffect(() => {
    const onChange = () => setFullscreen(document.fullscreenElement === stageRef.current);
    document.addEventListener('fullscreenchange', onChange);
    return () => document.removeEventListener('fullscreenchange', onChange);
  }, []);

  useEffect(() => () => window.clearTimeout(idleTimer.current), []);

  const togglePlay = () => {
    const v = innerRef.current;
    if (!v) return;
    if (v.paused) void v.play().catch(() => {});
    else v.pause();
  };

  const seekToClientX = (clientX: number, bar: HTMLElement) => {
    const v = innerRef.current;
    if (!v || !Number.isFinite(v.duration) || v.duration <= 0) return;
    const rect = bar.getBoundingClientRect();
    const frac = Math.min(1, Math.max(0, (clientX - rect.left) / rect.width));
    v.currentTime = frac * v.duration;
    drawProgress();
  };

  const onScrubDown = (e: React.PointerEvent<HTMLDivElement>) => {
    scrubbingRef.current = true;
    e.currentTarget.setPointerCapture(e.pointerId);
    seekToClientX(e.clientX, e.currentTarget);
  };
  const onScrubMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (scrubbingRef.current) seekToClientX(e.clientX, e.currentTarget);
  };
  const onScrubUp = (e: React.PointerEvent<HTMLDivElement>) => {
    scrubbingRef.current = false;
    e.currentTarget.releasePointerCapture(e.pointerId);
  };

  const toggleMute = () => {
    const v = innerRef.current;
    if (!v) return;
    v.muted = !v.muted;
    if (!v.muted && v.volume === 0) v.volume = 0.5;
  };

  // Real full screen where the web view allows it; otherwise fill the app window instead.
  const toggleFullscreen = () => {
    const stage = stageRef.current;
    if (!stage) return;
    if (filled) {
      setFilled(false);
      return;
    }
    if (document.fullscreenElement) {
      void document.exitFullscreen().catch(() => {});
      return;
    }
    if (typeof stage.requestFullscreen !== 'function') {
      setFilled(true);
      return;
    }
    stage.requestFullscreen().catch(() => setFilled(true));
  };

  useEffect(() => {
    if (!filled) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') setFilled(false);
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [filled]);

  const wake = () => {
    setIdle(false);
    window.clearTimeout(idleTimer.current);
    idleTimer.current = window.setTimeout(() => setIdle(true), 2500);
  };

  const VolumeIcon = muted || volume === 0 ? VolumeX : volume < 0.5 ? Volume1 : Volume2;
  const hideControls = idle && !paused;
  const isFull = fullscreen || filled;

  return (
    <div
      ref={stageRef}
      className={`player-stage ${hideControls ? 'is-idle' : ''} ${filled ? 'is-filled' : ''} ${className ?? ''}`}
      style={stageStyle}
      onPointerMove={wake}
      onPointerLeave={() => !paused && setIdle(true)}
    >
      <video
        {...videoProps}
        ref={setRefs}
        playsInline
        style={{ width: '100%', height: '100%', objectFit: 'contain', display: 'block', ...style }}
        onClick={togglePlay}
        onDoubleClick={toggleFullscreen}
        onPlay={(e) => {
          setPaused(false);
          videoProps.onPlay?.(e);
        }}
        onPause={(e) => {
          setPaused(true);
          videoProps.onPause?.(e);
        }}
        onVolumeChange={(e) => {
          setMuted(e.currentTarget.muted);
          setVolume(e.currentTarget.volume);
          videoProps.onVolumeChange?.(e);
        }}
        onDurationChange={(e) => {
          const d = e.currentTarget.duration;
          setDuration(Number.isFinite(d) ? d : 0);
          drawProgress();
          videoProps.onDurationChange?.(e);
        }}
        onLoadedMetadata={(e) => {
          drawProgress();
          onLoadedMetadata?.(e);
        }}
        onSeeked={(e) => {
          drawProgress();
          videoProps.onSeeked?.(e);
        }}
      />
      {overlay}
      <div className="player-controls" onClick={(e) => e.stopPropagation()}>
        <div
          className="player-scrub"
          role="slider"
          aria-label="Seek"
          aria-valuemin={0}
          aria-valuemax={Math.round(duration)}
          tabIndex={-1}
          onPointerDown={onScrubDown}
          onPointerMove={onScrubMove}
          onPointerUp={onScrubUp}
          onPointerCancel={onScrubUp}
        >
          <div className="player-scrub-track">
            <div ref={fillRef} className="player-scrub-fill" />
          </div>
        </div>
        <div className="player-row">
          <button
            type="button"
            className="player-button"
            onMouseDown={(e) => e.preventDefault()}
            aria-label={paused ? 'Play' : 'Pause'}
            title={paused ? 'Play' : 'Pause'}
            onClick={togglePlay}
          >
            {paused ? <Play size={15} /> : <Pause size={15} />}
          </button>
          <button
            type="button"
            className="player-button"
            onMouseDown={(e) => e.preventDefault()}
            aria-label={muted ? 'Unmute' : 'Mute'}
            title={muted ? 'Unmute' : 'Mute'}
            onClick={toggleMute}
          >
            <VolumeIcon size={15} />
          </button>
          <input
            type="range"
            className="player-volume"
            aria-label="Volume"
            min={0}
            max={1}
            step={0.05}
            value={muted ? 0 : volume}
            onChange={(e) => {
              const v = innerRef.current;
              if (!v) return;
              const next = Number(e.target.value);
              v.volume = next;
              v.muted = next === 0;
            }}
          />
          <span ref={timeRef} className="player-time">
            0:00 / 0:00
          </span>
          <span style={{ flex: 1 }} />
          <button
            type="button"
            className="player-button"
            onMouseDown={(e) => e.preventDefault()}
            aria-label={isFull ? 'Exit full screen' : 'Full screen'}
            title={isFull ? 'Exit full screen' : 'Full screen'}
            onClick={toggleFullscreen}
          >
            {isFull ? <Minimize size={15} /> : <Maximize size={15} />}
          </button>
        </div>
      </div>
    </div>
  );
};
