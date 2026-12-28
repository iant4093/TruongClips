import { useEffect, useRef, useState } from 'react';
import * as api from './tauri';
import type { AudioPreviewStem, DuckingSettings, TrackEditSettings } from '../types/ipc';

interface StemNode {
  trackIndex: number;
  audio: HTMLAudioElement;
  gain: GainNode | null;
  analyser: AnalyserNode | null;
  analyserBuf: Float32Array<ArrayBuffer> | null;
  lastGain: number;
}

interface UseMultiTrackAudioPreviewOptions {
  videoRef: React.RefObject<HTMLVideoElement | null>;
  stems: AudioPreviewStem[];
  tracks: TrackEditSettings[];
  ducking: DuckingSettings;
  masterVolume: number;
  masterMuted: boolean;
  /** Increment when the underlying video element remounts (clip change, trim reload, resume). */
  mountKey: string;
  suspended: boolean;
}

/**
 * Plays extracted per-track audio stems in lockstep with the editor's `<video>` element using
 * Web Audio GainNodes so volume (0%–200%), mute, sync offset, spot-mutes (bleeps), and live
 * mic-triggered ducking are audible immediately in the preview without re-encoding.
 */
export function useMultiTrackAudioPreview({
  videoRef,
  stems,
  tracks,
  ducking,
  masterVolume,
  masterMuted,
  mountKey,
  suspended,
}: UseMultiTrackAudioPreviewOptions): { active: boolean } {
  const [active, setActive] = useState(false);

  // Latest reactive mix settings read inside the RAF / audio sync loop without tearing down elements.
  const mixRef = useRef({
    tracks,
    ducking,
    masterVolume,
    masterMuted,
  });
  mixRef.current = { tracks, ducking, masterVolume, masterMuted };

  const applyGainsRef = useRef<(() => void) | null>(null);

  useEffect(() => {
    const video = videoRef.current;
    if (suspended || !video || stems.length === 0) {
      setActive(false);
      applyGainsRef.current = null;
      return;
    }

    let disposed = false;
    let rafId = 0;
    let duckMult = 1.0;
    let lastDriftCheckMs = 0;

    // Mute the video element's baked track-0 mix while separated stems handle live preview playback.
    video.muted = true;

    let ctx: AudioContext | null = null;
    let masterGain: GainNode | null = null;
    try {
      const AudioCtx =
        window.AudioContext ||
        (window as unknown as { webkitAudioContext?: typeof AudioContext }).webkitAudioContext;
      if (AudioCtx) {
        ctx = new AudioCtx();
        masterGain = ctx.createGain();
        masterGain.gain.value = mixRef.current.masterMuted ? 0 : mixRef.current.masterVolume;
        masterGain.connect(ctx.destination);
      }
    } catch {
      ctx = null;
      masterGain = null;
    }

    const nodes: StemNode[] = stems.map((stem) => {
      const audio = new Audio();
      audio.crossOrigin = 'anonymous';
      audio.preload = 'auto';
      audio.src = api.toAssetUrl(stem.file_path);
      audio.playbackRate = video.playbackRate || 1;

      let gain: GainNode | null = null;
      let analyser: AnalyserNode | null = null;
      let analyserBuf: Float32Array<ArrayBuffer> | null = null;
      if (ctx && masterGain) {
        try {
          const src = ctx.createMediaElementSource(audio);
          analyser = ctx.createAnalyser();
          analyser.fftSize = 256;
          analyser.smoothingTimeConstant = 0.35;
          analyserBuf = new Float32Array(new ArrayBuffer(analyser.fftSize * 4));
          gain = ctx.createGain();
          src.connect(analyser);
          analyser.connect(gain);
          gain.connect(masterGain);
          audio.muted = false;
          audio.volume = 1;
        } catch {
          gain = null;
          analyser = null;
          analyserBuf = null;
        }
      }

      return {
        trackIndex: stem.track_index,
        audio,
        gain,
        analyser,
        analyserBuf,
        lastGain: -1,
      };
    });

    let lastMasterGain = -1;
    let pollTimerId = 0;

    const getTrackSetting = (trackIndex: number): TrackEditSettings | undefined =>
      mixRef.current.tracks.find((t) => t.track_index === trackIndex);

    const computeTargetTime = (videoTime: number, trk?: TrackEditSettings): number => {
      const offsetSec = (trk?.sync_offset_ms ?? 0) / 1000;
      return videoTime - offsetSec;
    };

    const applyGains = () => {
      if (disposed) return;
      const { ducking: dk, masterVolume: mVol, masterMuted: mMuted } = mixRef.current;
      const vTime = video.currentTime;
      const videoMs = vTime * 1000;
      const isPlaying = !video.paused && !video.ended;

      // Real-time sidechain ducking envelope driven by trigger track RMS level.
      let targetDuck = 1.0;
      if (dk.enabled && isPlaying && dk.trigger_track_index !== dk.target_track_index) {
        const trigNode = nodes.find((n) => n.trackIndex === dk.trigger_track_index);
        const trigCfg = getTrackSetting(dk.trigger_track_index);
        if (
          trigNode?.analyser &&
          trigNode.analyserBuf &&
          trigCfg &&
          !trigCfg.muted &&
          trigCfg.volume > 0.01
        ) {
          trigNode.analyser.getFloatTimeDomainData(trigNode.analyserBuf);
          let sumSq = 0;
          for (let i = 0; i < trigNode.analyserBuf.length; i += 1) {
            const s = trigNode.analyserBuf[i];
            sumSq += s * s;
          }
          const rms = Math.sqrt(sumSq / trigNode.analyserBuf.length);
          if (rms > 0.032) {
            const attenDb = Math.max(-24, Math.min(-1, dk.attenuation_db || -8));
            targetDuck = Math.pow(10, attenDb / 20);
          }
        }
      }
      // Fast attack when voice starts, smooth release when voice pauses.
      const alpha = targetDuck < duckMult ? 0.28 : 0.07;
      duckMult += (targetDuck - duckMult) * alpha;
      if (Math.abs(1 - duckMult) < 0.005 && targetDuck === 1) {
        duckMult = 1;
      }

      const effMaster = mMuted ? 0 : Math.max(0, Math.min(1, mVol));
      if (ctx && masterGain && Math.abs(effMaster - lastMasterGain) > 1e-4) {
        masterGain.gain.setTargetAtTime(effMaster, ctx.currentTime, 0.015);
        lastMasterGain = effMaster;
      }

      const vDur = video.duration;
      const videoAtEnd = video.ended || (Number.isFinite(vDur) && vDur > 0 && vTime >= vDur - 0.02);

      for (const node of nodes) {
        const trk = getTrackSetting(node.trackIndex);
        const targetTime = computeTargetTime(vTime, trk);
        const dur = node.audio.duration;
        const outOfRange =
          videoAtEnd ||
          node.audio.ended ||
          targetTime < -0.02 ||
          (Number.isFinite(dur) && dur > 0 && targetTime >= dur - 0.04);
        const inSpotMute =
          trk?.spot_mutes.some((m) => videoMs >= m.start_ms && videoMs <= m.end_ms) ?? false;
        const muted = !trk || trk.muted || inSpotMute || outOfRange;
        const rawVol = muted ? 0 : Math.max(0, Math.min(3, trk.volume));
        const isDuckTarget =
          dk.enabled &&
          dk.trigger_track_index !== dk.target_track_index &&
          node.trackIndex === dk.target_track_index;
        const finalGain = isDuckTarget ? rawVol * duckMult : rawVol;

        if (ctx && node.gain) {
          if (Math.abs(finalGain - node.lastGain) > 1e-4) {
            // A new GainNode starts at unity. Silence a muted track before
            // its first sample, including after a user seeks into a spot mute.
            if (node.lastGain < 0 || muted) {
              node.gain.gain.cancelScheduledValues(ctx.currentTime);
              node.gain.gain.setValueAtTime(finalGain, ctx.currentTime);
            } else {
              node.gain.gain.setTargetAtTime(finalGain, ctx.currentTime, 0.015);
            }
            node.lastGain = finalGain;
          }
        } else {
          const fallbackVol = Math.max(0, Math.min(1, finalGain * effMaster));
          if (Math.abs(fallbackVol - node.lastGain) > 1e-4) {
            node.audio.muted = fallbackVol <= 0.0001;
            node.audio.volume = fallbackVol;
            node.lastGain = fallbackVol;
          }
        }
      }
    };

    applyGainsRef.current = applyGains;

    // HTMLMediaElement.paused stays false while the decoder is waiting.
    // Follow the playback clock, including temporary gaps while seeking.
    let running = false;
    let blocked = false;
    const playable = () =>
      !video.paused &&
      !video.ended &&
      !video.seeking &&
      video.readyState >= HTMLMediaElement.HAVE_FUTURE_DATA;
    const syncAll = (forceSeek: boolean, only?: EventTarget | null) => {
      if (disposed || blocked || !running || !playable()) return;
      const vTime = video.currentTime;
      const vDur = video.duration;
      const videoAtEnd = video.ended || (Number.isFinite(vDur) && vDur > 0 && vTime >= vDur - 0.02);
      const rate = video.playbackRate || 1;
      const nowMs = performance.now();
      const checkDrift = forceSeek || nowMs - lastDriftCheckMs >= 350;
      if (checkDrift) {
        lastDriftCheckMs = nowMs;
      }
      for (const node of nodes) {
        if (only && node.audio !== only) continue;
        const trk = getTrackSetting(node.trackIndex);
        const target = computeTargetTime(vTime, trk);
        const dur = node.audio.duration;
        if (node.audio.playbackRate !== rate) {
          node.audio.playbackRate = rate;
        }
        const pastStemEnd = videoAtEnd || (Number.isFinite(dur) && dur > 0 && target >= dur - 0.04);
        if (target < 0 || pastStemEnd) {
          if (!node.audio.paused) node.audio.pause();
          if (
            target < 0 &&
            node.audio.readyState >= 1 &&
            !node.audio.seeking &&
            node.audio.currentTime !== 0
          ) {
            try {
              node.audio.currentTime = 0;
            } catch {
              // ignore seek errors before metadata loads
            }
          }
          continue;
        }
        // Never call `.play()` on an ended audio element without seeking first — in HTML5 media,
        // calling `.play()` when `ended === true` automatically rewinds to 0:00 and replays the
        // beginning of the clip for a split second at the tail of playback.
        if (node.audio.ended && !forceSeek) {
          continue;
        }
        if (
          (checkDrift || node.audio.ended || node.audio.paused) &&
          node.audio.readyState >= 1 &&
          !node.audio.seeking
        ) {
          const drift = Math.abs(node.audio.currentTime - target);
          const threshold = forceSeek ? 0.01 : 0.06;
          if (node.audio.ended || drift > threshold) {
            try {
              node.audio.currentTime = target;
            } catch {
              // ignore seek errors before metadata loads
            }
          }
        }
        if (!node.audio.ended && node.audio.readyState >= 1) {
          if (node.audio.paused) {
            void node.audio.play().catch((error) => {
              if (error?.name !== 'AbortError' && running) onFailure();
            });
          }
        } else if (!node.audio.paused) {
          node.audio.pause();
        }
      }
      applyGains();
    };

    const startLoop = () => {
      if (rafId || pollTimerId) return;
      const tick = () => {
        rafId = 0;
        pollTimerId = 0;
        if (disposed) return;
        if (!playable()) {
          pauseStems();
          return;
        }
        syncAll(false);
        // Only drive frame-rate RAF when live sidechain ducking or spot-mutes need sub-50ms
        // precision; otherwise check drift smoothly every 160 ms without pegging 144-240 Hz displays.
        const needsHighRate =
          mixRef.current.ducking.enabled ||
          mixRef.current.tracks.some((t) => t.spot_mutes.length > 0);
        if (needsHighRate) {
          rafId = window.requestAnimationFrame(tick);
        } else {
          pollTimerId = window.setTimeout(tick, 160);
        }
      };
      rafId = window.requestAnimationFrame(tick);
    };

    const stopLoop = () => {
      if (rafId) {
        window.cancelAnimationFrame(rafId);
        rafId = 0;
      }
      if (pollTimerId) {
        window.clearTimeout(pollTimerId);
        pollTimerId = 0;
      }
    };

    const pauseStems = () => {
      running = false;
      stopLoop();
      for (const { audio } of nodes) {
        if (!audio.paused) audio.pause();
      }
    };
    const onFailure = () => {
      if (disposed || blocked) return;
      blocked = true;
      pauseStems();
      setActive(false);
    };
    const resumeContext = () => {
      // Never substitute the unedited mix for a muted track.
      if (ctx?.state === 'suspended') void ctx.resume().catch(onFailure);
    };
    const onPlay = () => {
      // Retry a rejected play once on the next gesture, never every frame.
      if (blocked) {
        blocked = false;
        setActive(true);
      }
      resumeContext();
    };
    const onPlaying = () => {
      if (blocked || !playable() || running) return;
      running = true;
      resumeContext();
      syncAll(true);
      startLoop();
    };
    const onRateChange = () => syncAll(false);
    const onLoadedMeta = (event: Event) => syncAll(true, event.currentTarget);
    const events = {
      play: onPlay,
      playing: onPlaying,
      pause: pauseStems,
      ended: pauseStems,
      waiting: pauseStems,
      seeking: pauseStems,
      emptied: pauseStems,
      error: pauseStems,
      seeked: onPlaying,
      ratechange: onRateChange,
    };
    for (const [event, handler] of Object.entries(events)) {
      video.addEventListener(event, handler);
    }
    for (const node of nodes) {
      node.audio.addEventListener('loadedmetadata', onLoadedMeta);
      node.audio.addEventListener('error', onFailure);
    }

    setActive(true);
    applyGains();
    onPlaying();

    return () => {
      disposed = true;
      applyGainsRef.current = null;
      stopLoop();
      for (const [event, handler] of Object.entries(events)) {
        video.removeEventListener(event, handler);
      }
      for (const node of nodes) {
        node.audio.removeEventListener('loadedmetadata', onLoadedMeta);
        node.audio.removeEventListener('error', onFailure);
        node.audio.pause();
        node.audio.removeAttribute('src');
        node.audio.load();
      }
      if (ctx) {
        void ctx.close().catch(() => {});
      }
    };
  }, [stems, mountKey, suspended, videoRef]);

  // Apply slider/mute/offset/ducking changes immediately without restarting playback.
  useEffect(() => {
    applyGainsRef.current?.();
  }, [tracks, ducking, masterVolume, masterMuted]);

  return { active };
}
