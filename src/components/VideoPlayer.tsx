import { ClipVideo } from './ClipVideo';
import type { PlaybackStats } from '../lib/playbackStats';
import { startScrub } from '../lib/scrub';
import { indexCaptions } from '../lib/captionIndex';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { getCurrentWindow } from '@tauri-apps/api/window';
import {
  Maximize,
  Minimize,
  Pause,
  Play,
  Subtitles,
  Volume1,
  Volume2,
  VolumeX,
} from 'lucide-react';
import { isTauriRuntime } from '../lib/tauri';
import {
  getCaptionFontOption,
  loadPreviewMuted,
  loadPreviewVolume,
  savePreviewMuted,
  savePreviewVolume,
} from '../lib/playerPrefs';
import type {
  CaptionFontId,
  CaptionSegment,
  CaptionStyle,
  CaptionWord,
  CustomCaptionFont,
} from '../types/ipc';

function resolveCaptionWords(seg: CaptionSegment): CaptionWord[] {
  if (Array.isArray(seg.words) && seg.words.length > 0) {
    const valid = seg.words.filter((w) => w.text.trim().length > 0 && w.end_ms > w.start_ms);
    if (valid.length > 0) return valid;
  }
  const tokens = seg.text.trim().split(/\s+/).filter(Boolean);
  if (tokens.length === 0 || seg.end_ms <= seg.start_ms) return [];
  const totalChars = tokens.reduce((sum, t) => sum + Math.max(1, t.length), 0);
  const dur = Math.max(1, seg.end_ms - seg.start_ms);
  const out: CaptionWord[] = [];
  let acc = 0;
  for (let i = 0; i < tokens.length; i += 1) {
    const w = tokens[i];
    const start_ms = seg.start_ms + Math.round((dur * acc) / totalChars);
    acc += Math.max(1, w.length);
    const end_ms =
      i + 1 === tokens.length
        ? seg.end_ms
        : Math.max(start_ms + 10, seg.start_ms + Math.round((dur * acc) / totalChars));
    out.push({ text: w, start_ms, end_ms });
  }
  return out;
}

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
  onFrameTime?: (ms: number) => void;
  diagnostics?: PlaybackStats;
  videoRef?: React.RefObject<HTMLVideoElement | null>;
  /** Drawn over the picture, under the controls (crop guides, error messages). */
  overlay?: React.ReactNode;
  /** Optional caption segments rendered live inside the player stage (normal + fullscreen). */
  captions?: CaptionSegment[];
  /** Selected caption font style applied to live captions (normal + fullscreen). */
  captionFont?: CaptionFontId;
  /** Word-by-word animation style (`classic`, `highlight`, `pop`, `pill`). */
  captionStyle?: CaptionStyle;
  /** Imported custom `.ttf`/`.otf` caption fonts available for live preview. */
  customCaptionFonts?: CustomCaptionFont[];
  /** Hides the floating player scrub/control overlay while inline (e.g. inside the NLE Editor), showing controls only when fullscreen. */
  hideInlineControls?: boolean;
  /** Controlled captions visibility when the host renders its own CC toggle. */
  showCaptions?: boolean;
  onToggleCaptions?: () => void;
  /** Optional external master volume controls (used when multi-track Web Audio owns preview sound). */
  externalMuted?: boolean;
  externalVolume?: number;
  onExternalToggleMute?: () => void;
  onExternalChangeVolume?: (volume: number) => void;
  /** Optional ref populated with a callback that toggles fullscreen on this player stage. */
  fullscreenControlRef?: React.MutableRefObject<(() => void) | null>;
  className?: string;
  stageStyle?: React.CSSProperties;
  pictureStyle?: React.CSSProperties;
}

/**
 * The app's own video player: the browser's built-in controls replaced with ones in the app's
 * style. Progress and active captions are drawn straight to the DOM on each frame while playing,
 * so playback never re-renders the screen around it.
 */
export const VideoPlayer: React.FC<VideoPlayerProps> = ({
  videoRef: externalRef,
  onFrameTime,
  diagnostics,
  overlay,
  captions,
  captionFont,
  captionStyle = 'classic',
  customCaptionFonts,
  hideInlineControls = false,
  showCaptions: controlledShowCaptions,
  onToggleCaptions,
  externalMuted,
  externalVolume,
  onExternalToggleMute,
  onExternalChangeVolume,
  fullscreenControlRef,
  className,
  stageStyle,
  pictureStyle,
  style,
  onLoadedMetadata,
  onLoadedData,
  onCanPlay,
  ...videoProps
}) => {
  const innerRef = useRef<HTMLVideoElement | null>(null);
  const stageRef = useRef<HTMLDivElement | null>(null);
  const fillRef = useRef<HTMLDivElement | null>(null);
  const timeRef = useRef<HTMLSpanElement | null>(null);
  const captionRef = useRef<HTMLDivElement | null>(null);
  const captionsAt = React.useMemo(() => indexCaptions(captions ?? []), [captions]);
  const captionsDataRef = useRef(captionsAt);
  captionsDataRef.current = captionsAt;
  const wordsRef = useRef(new WeakMap<CaptionSegment, CaptionWord[]>());
  const onFrame = useRef(onFrameTime);
  onFrame.current = onFrameTime;
  const captionStyleRef = useRef<CaptionStyle>(captionStyle);
  captionStyleRef.current = captionStyle;
  const lastCaptionRenderKeyRef = useRef<string>('');
  const scrubbingRef = useRef<ReturnType<typeof startScrub> | null>(null);
  const enteredNativeFsRef = useRef(false);
  const [paused, setPaused] = useState(true);
  const [duration, setDuration] = useState(0);
  const [muted, setMuted] = useState(() => loadPreviewMuted());
  const [volume, setVolume] = useState(() => loadPreviewVolume());
  const [fullscreen, setFullscreen] = useState(false);
  const [filled, setFilled] = useState(false);
  const [internalShowCaptions, setInternalShowCaptions] = useState(true);
  const showCaptions = controlledShowCaptions ?? internalShowCaptions;
  const showCaptionsRef = useRef(showCaptions);
  showCaptionsRef.current = showCaptions;
  const handleToggleCaptions = () => {
    if (onToggleCaptions) onToggleCaptions();
    else setInternalShowCaptions((v) => !v);
  };
  const [idle, setIdle] = useState(false);
  const idleTimer = useRef(0);
  // Clear captions when the media changes, before the new frame is displayed.
  useEffect(() => {
    if (captionRef.current) {
      captionRef.current.textContent = '';
      captionRef.current.style.display = 'none';
      lastCaptionRenderKeyRef.current = '';
    }
  }, [videoProps.src]);

  const setRefs = useCallback(
    (el: HTMLVideoElement | null) => {
      innerRef.current = el;
      if (externalRef)
        (externalRef as React.MutableRefObject<HTMLVideoElement | null>).current = el;
    },
    [externalRef],
  );

  const drawProgress = useCallback((presentedTime?: number) => {
    const v = innerRef.current;
    if (!v || v.seeking) return;
    const time = presentedTime ?? v.currentTime;
    const ms = Math.round(time * 1000);
    if (!v.dataset.scrubbing) onFrame.current?.(ms);
    const dur = Number.isFinite(v.duration) && v.duration > 0 ? v.duration : 0;
    const pct = dur > 0 ? Math.min(100, (time / dur) * 100) : 0;
    if (!scrubbingRef.current && fillRef.current) fillRef.current.style.width = `${pct}%`;
    if (timeRef.current) {
      const label = `${formatClock(time)} / ${formatClock(dur)}`;
      if (timeRef.current.textContent !== label) timeRef.current.textContent = label;
    }
    if (captionRef.current) {
      const styleMode = captionStyleRef.current;
      if (!showCaptionsRef.current) {
        if (lastCaptionRenderKeyRef.current !== '') {
          captionRef.current.textContent = '';
          captionRef.current.style.display = 'none';
          lastCaptionRenderKeyRef.current = '';
        }
      } else {
        const activeSegs = captionsDataRef.current(ms);
        if (activeSegs.length === 0) {
          if (lastCaptionRenderKeyRef.current !== '') {
            captionRef.current.textContent = '';
            captionRef.current.style.display = 'none';
            lastCaptionRenderKeyRef.current = '';
          }
        } else if (styleMode === 'classic') {
          const activeText = activeSegs
            .map((s) => s.text.trim())
            .filter(Boolean)
            .join('\n');
          const key = `classic:${activeText}`;
          if (lastCaptionRenderKeyRef.current !== key) {
            captionRef.current.textContent = activeText;
            captionRef.current.style.display = activeText ? 'block' : 'none';
            lastCaptionRenderKeyRef.current = activeText ? key : '';
          }
        } else {
          const renderedLines = activeSegs.map((seg) => {
            let words = wordsRef.current.get(seg);
            if (!words) {
              words = resolveCaptionWords(seg);
              wordsRef.current.set(seg, words);
            }
            let activeIdx = -1;
            for (let i = 0; i < words.length; i += 1) {
              const w = words[i];
              const nextStart = i + 1 < words.length ? words[i + 1].start_ms : seg.end_ms;
              const effectiveEnd = Math.max(w.end_ms, nextStart);
              if (ms >= w.start_ms && ms < effectiveEnd) {
                activeIdx = i;
                break;
              }
            }
            if (activeIdx === -1 && words.length > 0) {
              activeIdx = ms < words[0].start_ms ? 0 : words.length - 1;
            }
            return { segId: seg.id, words, activeIdx };
          });
          const key = `${styleMode}:${renderedLines
            .map((l) => `${l.segId}:${l.activeIdx}:${l.words.map((w) => w.text).join(' ')}`)
            .join('|')}`;
          if (lastCaptionRenderKeyRef.current !== key) {
            const frag = document.createDocumentFragment();
            renderedLines.forEach((line, lineIdx) => {
              if (lineIdx > 0) {
                frag.appendChild(document.createElement('br'));
              }
              line.words.forEach((word, wIdx) => {
                if (wIdx > 0) {
                  frag.appendChild(document.createTextNode(' '));
                }
                const span = document.createElement('span');
                span.className =
                  wIdx === line.activeIdx
                    ? 'caption-word is-active'
                    : wIdx < line.activeIdx
                      ? 'caption-word is-spoken'
                      : 'caption-word';
                span.textContent = word.text;
                frag.appendChild(span);
              });
            });
            captionRef.current.replaceChildren(frag);
            captionRef.current.style.display = renderedLines.some((l) => l.words.length > 0)
              ? 'block'
              : 'none';
            lastCaptionRenderKeyRef.current = key;
          }
        }
      }
    }
  }, []);

  useEffect(() => {
    drawProgress();
  }, [captions, showCaptions, captionStyle, drawProgress]);

  useEffect(() => {
    const video = innerRef.current;
    if (video && diagnostics) return diagnostics.attach(video);
  }, [videoProps.src, diagnostics]);

  // Match presentation (including 120 fps clips) rather than waking at the
  // display refresh rate. Paused players use seek/load events only.
  useEffect(() => {
    const video = innerRef.current;
    if (!video || paused) {
      drawProgress();
      return;
    }
    let stopped = false;
    let handle = 0;
    if (typeof video.requestVideoFrameCallback === 'function') {
      const tick: VideoFrameRequestCallback = (_, frame) => {
        if (stopped) return;
        if (!video.seeking && !video.paused) {
          diagnostics?.frame(frame, video);
          drawProgress(frame.mediaTime);
        }
        handle = video.requestVideoFrameCallback(tick);
      };
      handle = video.requestVideoFrameCallback(tick);
      return () => {
        stopped = true;
        video.cancelVideoFrameCallback(handle);
      };
    }
    const tick = () => {
      if (!video.seeking && !video.paused) drawProgress();
      handle = requestAnimationFrame(tick);
    };
    handle = requestAnimationFrame(tick);
    return () => cancelAnimationFrame(handle);
  }, [paused, drawProgress, videoProps.src, diagnostics]);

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

  const scrubTime = (e: React.PointerEvent<HTMLDivElement>) => {
    const v = innerRef.current;
    if (!v || !Number.isFinite(v.duration) || v.duration <= 0) return;
    const rect = e.currentTarget.getBoundingClientRect();
    if (rect.width <= 0) return;
    const frac = Math.min(1, Math.max(0, (e.clientX - rect.left) / rect.width));
    if (fillRef.current) fillRef.current.style.width = frac * 100 + '%';
    return frac * v.duration;
  };
  const onScrubDown = (e: React.PointerEvent<HTMLDivElement>) => {
    const time = scrubTime(e);
    if (!innerRef.current || time === undefined || scrubbingRef.current || e.button !== 0) return;
    e.currentTarget.setPointerCapture(e.pointerId);
    scrubbingRef.current = startScrub(innerRef.current, time);
  };
  const onScrubMove = (e: React.PointerEvent<HTMLDivElement>) => {
    if (!scrubbingRef.current) return;
    const time = scrubTime(e);
    if (time !== undefined) scrubbingRef.current.move(time);
  };
  const onScrubUp = (e: React.PointerEvent<HTMLDivElement>) => {
    scrubbingRef.current?.finish(e.type === 'pointerup' ? scrubTime(e) : undefined);
    scrubbingRef.current = null;
  };
  useEffect(
    () => () => {
      scrubbingRef.current?.dispose();
      scrubbingRef.current = null;
    },
    [videoProps.src],
  );

  const toggleMute = () => {
    if (onExternalToggleMute) {
      onExternalToggleMute();
      return;
    }
    const v = innerRef.current;
    if (!v) return;
    v.muted = !v.muted;
    if (!v.muted && v.volume === 0) v.volume = 0.5;
    savePreviewMuted(v.muted);
    savePreviewVolume(v.volume);
  };

  const exitNativeFilled = useCallback(() => {
    setFilled(false);
    if (enteredNativeFsRef.current && isTauriRuntime()) {
      enteredNativeFsRef.current = false;
      try {
        void getCurrentWindow()
          .setFullscreen(false)
          .catch(() => {});
      } catch {
        // ignore
      }
    }
  }, []);

  // Clean, flash-free full screen: inside Tauri, fill the black player stage immediately and
  // toggle native window fullscreen (avoiding WebView2's white-flash HTML5 fullscreen swapchain
  // reset); outside Tauri, use the standard Fullscreen API with filled-viewport fallback.
  const toggleFullscreen = () => {
    const stage = stageRef.current;
    if (!stage) return;
    if (filled) {
      exitNativeFilled();
      return;
    }
    if (document.fullscreenElement) {
      void document.exitFullscreen().catch(() => {});
      return;
    }
    if (isTauriRuntime()) {
      setFilled(true);
      try {
        const win = getCurrentWindow();
        void win
          .isFullscreen()
          .then((already) => {
            if (!already) {
              enteredNativeFsRef.current = true;
              return win.setFullscreen(true);
            }
          })
          .catch(() => {
            enteredNativeFsRef.current = false;
          });
      } catch {
        // filled viewport still works cleanly
      }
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
      if (e.key === 'Escape') {
        e.preventDefault();
        e.stopPropagation();
        exitNativeFilled();
      }
    };
    window.addEventListener('keydown', onKey, true);
    let unlistenResize: (() => void) | undefined;
    if (enteredNativeFsRef.current && isTauriRuntime()) {
      const win = getCurrentWindow();
      void win
        .onResized(() => {
          void win
            .isFullscreen()
            .then((fs) => {
              if (!fs && enteredNativeFsRef.current) {
                enteredNativeFsRef.current = false;
                setFilled(false);
              }
            })
            .catch(() => {});
        })
        .then((fn) => {
          unlistenResize = fn;
        })
        .catch(() => {});
    }
    return () => {
      window.removeEventListener('keydown', onKey, true);
      unlistenResize?.();
    };
  }, [filled, exitNativeFilled]);

  useEffect(
    () => () => {
      if (enteredNativeFsRef.current && isTauriRuntime()) {
        enteredNativeFsRef.current = false;
        try {
          void getCurrentWindow()
            .setFullscreen(false)
            .catch(() => {});
        } catch {
          // ignore
        }
      }
    },
    [],
  );

  const toggleFullscreenRef = useRef<() => void>(() => {});
  toggleFullscreenRef.current = toggleFullscreen;
  useEffect(() => {
    if (!fullscreenControlRef) return;
    fullscreenControlRef.current = () => toggleFullscreenRef.current();
    return () => {
      fullscreenControlRef.current = null;
    };
  }, [fullscreenControlRef]);

  const wake = () => {
    setIdle(false);
    window.clearTimeout(idleTimer.current);
    idleTimer.current = window.setTimeout(() => setIdle(true), 2500);
  };

  // Apply saved volume/mute to standalone (non-externally-controlled) players on mount.
  useEffect(() => {
    if (externalMuted !== undefined || externalVolume !== undefined) return;
    const v = innerRef.current;
    if (!v) return;
    v.volume = volume;
    v.muted = muted;
  }, [externalMuted, externalVolume, muted, volume]);

  const effectiveMuted = externalMuted ?? muted;
  const effectiveVolume = externalVolume ?? volume;
  const VolumeIcon =
    effectiveMuted || effectiveVolume === 0 ? VolumeX : effectiveVolume < 0.5 ? Volume1 : Volume2;
  const isFull = fullscreen || filled;
  const showOverlayControls = !hideInlineControls || isFull;
  const hideControls = showOverlayControls && idle && !paused;

  return (
    <div
      ref={stageRef}
      className={`player-stage ${pictureStyle ? 'is-framed' : ''} ${hideControls ? 'is-idle' : ''} ${!showOverlayControls ? 'is-editor-monitor' : ''} ${filled ? 'is-filled' : ''} ${className ?? ''}`}
      style={stageStyle}
      onPointerMove={showOverlayControls ? wake : undefined}
      onPointerLeave={showOverlayControls ? () => !paused && setIdle(true) : undefined}
    >
      <div
        className={pictureStyle ? 'player-picture' : undefined}
        style={pictureStyle ?? { display: 'contents' }}
      >
        <ClipVideo
          {...videoProps}
          ref={setRefs}
          playsInline
          style={{
            width: '100%',
            height: '100%',
            objectFit: 'contain',
            display: 'block',
            ...style,
          }}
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
          onLoadedData={(e) => {
            drawProgress();
            onLoadedData?.(e);
          }}
          onCanPlay={(e) => {
            onCanPlay?.(e);
          }}
          onSeeked={(e) => {
            drawProgress();
            videoProps.onSeeked?.(e);
          }}
        />
        {overlay}
        <div
          ref={captionRef}
          className={`player-caption-overlay style-${captionStyle}`}
          aria-live="off"
          style={{
            display: 'none',
            fontFamily: getCaptionFontOption(captionFont, customCaptionFonts).fontFamily,
            fontWeight: getCaptionFontOption(captionFont, customCaptionFonts).fontWeight,
            letterSpacing: getCaptionFontOption(captionFont, customCaptionFonts).letterSpacing,
          }}
        />
      </div>
      {showOverlayControls && (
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
            onLostPointerCapture={onScrubUp}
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
              aria-label={effectiveMuted ? 'Unmute' : 'Mute'}
              title={effectiveMuted ? 'Unmute' : 'Mute'}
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
              value={effectiveMuted ? 0 : effectiveVolume}
              onChange={(e) => {
                const next = Number(e.target.value);
                if (onExternalChangeVolume) {
                  onExternalChangeVolume(next);
                  return;
                }
                const v = innerRef.current;
                if (!v) return;
                v.volume = next;
                v.muted = next === 0;
                savePreviewVolume(next);
                savePreviewMuted(next === 0);
              }}
            />
            <span ref={timeRef} className="player-time">
              0:00 / 0:00
            </span>
            <span style={{ flex: 1 }} />
            {captions && captions.length > 0 && (
              <button
                type="button"
                className={`player-button ${showCaptions ? 'is-active' : ''}`}
                onMouseDown={(e) => e.preventDefault()}
                aria-label={showCaptions ? 'Hide captions' : 'Show captions'}
                aria-pressed={showCaptions}
                title={showCaptions ? 'Hide captions' : 'Show captions'}
                onClick={handleToggleCaptions}
              >
                <Subtitles size={15} />
              </button>
            )}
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
      )}
    </div>
  );
};
