import { useEffect, useState } from 'react';
import type { ClipRecord } from '../types/ipc';
import * as api from './tauri';

interface Loaded {
  key: string;
  ticket?: api.PlaybackTicket;
  error?: string;
  fallback?: boolean;
}

// Handle release also covers a slow open resolving after a tab switch. The
// opaque URL is never cached on a clip, persisted, or carried to a new file.
export function useClipMedia(
  clip: ClipRecord | null,
  kind: 'editor' | 'preview' | 'camera' = 'preview',
  version: string | number = 0,
) {
  const id = clip?.id;
  const path = clip?.file_path;
  const key = JSON.stringify([id, path, clip?.file_size_bytes, clip?.duration_ms, kind, version]);
  const [loaded, setLoaded] = useState<Loaded>();
  useEffect(() => {
    if (!id || !path || !api.isTauriRuntime()) {
      setLoaded(undefined);
      return;
    }
    let canceled = false;
    let token: string | undefined;
    void (
      kind === 'camera' ? api.facecamSource(id) : api.openClipMedia(id, path, kind === 'editor')
    )
      .then((ticket) => {
        if (!ticket?.token)
          throw new Error(
            kind === 'camera'
              ? 'Camera file missing. Hide facecam to export clean gameplay.'
              : 'Cannot open this clip.',
          );
        token = ticket.token;
        if (canceled) api.releaseMedia(token);
        else setLoaded({ key, ticket });
      })
      .catch((err) => {
        if (!canceled) setLoaded({ key, error: String(err) });
      });
    return () => {
      canceled = true;
      if (token) api.releaseMedia(token);
    };
  }, [id, path, key, kind]);

  const state = loaded?.key === key ? loaded : undefined;
  const ticket = state?.ticket;
  const streamed = !!ticket?.stream && !state?.fallback;
  const url = ticket
    ? streamed
      ? ticket.stream!
      : api.mediaUrl(ticket.token)
    : !api.isTauriRuntime() && kind !== 'camera'
      ? path
      : undefined;
  const fallback = () => {
    if (!streamed) return false;
    setLoaded({ key, ticket, fallback: true });
    return true;
  };
  return { ticket, url, error: state?.error, fallback, streamed };
}

// Wait only for scans that would read the original interleaved recording.
// A packed audio sidecar, cached waveform or explicit mix takes priority.
export function afterPlaybackSettles(
  video: HTMLVideoElement,
  start: () => void,
  mode: 'direct' | 'stream' | 'shared' = 'direct',
) {
  // Only a reader that tracks completed player reads may start this early.
  // After the first jump, give a paused editor its full seek window.
  let opening = mode === 'shared';
  let timer = 0;
  const stop = () => window.clearTimeout(timer);
  const block = (event: Event) => {
    if (event.type !== 'waiting') opening = false;
    stop();
  };
  const schedule = () => {
    stop();
    if (video.seeking || video.dataset.scrubbing || (!video.paused && video.readyState < 3)) return;
    timer = window.setTimeout(
      () => {
        if (video.seeking || video.dataset.scrubbing || (!video.paused && video.readyState < 3))
          return;
        dispose();
        start();
      },
      opening && video.readyState >= 2
        ? 100
        : mode !== 'direct' && !video.paused && video.readyState >= 3
          ? 450
          : 1200,
    );
  };
  const events = ['loadeddata', 'canplay', 'playing', 'pause', 'seeked', 'scrubend', 'error'];
  const blocks = ['waiting', 'seeking', 'scrubstart'];
  const dispose = () => {
    stop();
    for (const name of events) video.removeEventListener(name, schedule);
    for (const name of blocks) video.removeEventListener(name, block);
  };
  for (const name of events) video.addEventListener(name, schedule);
  for (const name of blocks) video.addEventListener(name, block);
  schedule();
  return dispose;
}
