import React, { useEffect, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { Check, Copy, Film, Pencil, Scissors, Star, X } from 'lucide-react';
import * as api from '../lib/tauri';
import {
  copyPreparedFile,
  preparedFileChanged,
  type PreparedFile,
  useClipExport,
} from '../lib/useClipExport';
import type { ClipRecord } from '../types/ipc';
import { cameraTrack } from '../lib/framing';
import { discordPreset, discordSize, hasExcludedSpeech } from '../lib/shareOptions';
import { parseClipTracks, shareEdit } from '../lib/clipEdit';

interface ToastPayload {
  clip: ClipRecord | null;
  notice?: string | null;
  duration_secs: number;
  discord_mb?: number;
}

function formatDuration(ms: number): string {
  const s = Math.max(0, Math.floor(ms / 1000));
  const m = Math.floor(s / 60);
  return `${m}:${String(s % 60).padStart(2, '0')}`;
}

export const ClipToastApp: React.FC = () => {
  const [limit, setLimit] = useState(10);
  const [clip, setClip] = useState<ClipRecord | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [durationMs, setDurationMs] = useState(6000);
  const [thumb, setThumb] = useState<string | null>(null);
  const [hovered, setHovered] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const [renameDraft, setRenameDraft] = useState('');
  const clipExport = useClipExport();
  const [discordState, setDiscordState] = useState<
    'idle' | 'copying' | 'copied' | 'ready' | 'error'
  >('idle');
  const [progress, setProgress] = useState(100);
  const remainingRef = useRef(6000);
  const retryFile = useRef<PreparedFile | null>(null);
  const payloadSeq = useRef(0);

  const loadPayload = (payload: ToastPayload) => {
    retryFile.current = null;
    const seq = ++payloadSeq.current;
    setLimit(discordSize(payload.discord_mb));
    const next = payload.clip;
    const ms = Math.max(2000, Math.min(30000, (payload.duration_secs || 6) * 1000));
    setClip(next);
    setNotice(payload.notice ?? null);
    setDurationMs(ms);
    setThumb(null);
    setHovered(false);
    setRenaming(false);
    setRenameDraft(next?.title?.trim() || next?.game_name || '');
    setDiscordState('idle');
    remainingRef.current = ms;
    setProgress(100);
    if (!next) return;
    void api
      .clipThumbnail(next.id)
      .then((path) => {
        if (payloadSeq.current === seq) setThumb(path);
      })
      .catch(() => {});
  };

  useEffect(() => {
    let active = true;
    let unlisten: (() => void) | undefined;
    // Subscribe first so a fast completion cannot get lost while this
    // window starts up or be replaced by an earlier "Saving" response.
    const initialSeq = payloadSeq.current;
    void listen<ToastPayload>('clip-toast-payload', (ev) => {
      if (active && ev.payload) loadPayload(ev.payload);
    }).then((fn) => {
      if (!active) fn();
      else {
        unlisten = fn;
        void invoke<ToastPayload | null>('get_latest_toast_clip')
          .then((initial) => {
            if (active && initial && payloadSeq.current === initialSeq) loadPayload(initial);
          })
          .catch(() => {});
      }
    });
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  const dismiss = () => {
    setClip(null);
    setNotice(null);
    setHovered(false);
    setRenaming(false);
    void invoke('dismiss_clip_toast').catch(() => {});
  };

  // Keep Rust's auto-dismiss watchdog paused while hovering, renaming, or copying for Discord.
  const isPaused = hovered || renaming || discordState === 'copying';
  useEffect(() => {
    if (!clip) return;
    void invoke('set_toast_paused', { paused: isPaused }).catch(() => {});
  }, [clip, isPaused]);

  // Smooth JS countdown bar synced with the configured duration.
  useEffect(() => {
    if (!clip || isPaused) return;
    let last = performance.now();
    const timer = window.setInterval(() => {
      const now = performance.now();
      remainingRef.current = Math.max(0, remainingRef.current - (now - last));
      last = now;
      setProgress((remainingRef.current / Math.max(1000, durationMs)) * 100);
      if (remainingRef.current <= 0) {
        window.clearInterval(timer);
        dismiss();
      }
    }, 60);
    return () => window.clearInterval(timer);
  }, [clip, isPaused, durationMs]);

  const handleOpenEditor = () => {
    if (!clip) return;
    const id = clip.id;
    setClip(null);
    setNotice(null);
    void invoke('open_clip_from_toast', { clipId: id }).catch(() => {});
  };

  const handleStartRename = () => {
    if (!clip) return;
    setRenameDraft(clip.title?.trim() || clip.game_name);
    setRenaming(true);
    void invoke('focus_clip_toast').catch(() => {});
  };

  const handleCommitRename = async () => {
    if (!clip) return;
    const trimmed = renameDraft.trim();
    const next = trimmed.length === 0 || trimmed === clip.game_name ? null : trimmed.slice(0, 120);
    setRenaming(false);
    try {
      await api.renameClip(clip.id, next);
      setClip((prev) => (prev ? { ...prev, title: next } : prev));
    } catch {
      // ignore
    }
  };

  const handleToggleFavorite = async () => {
    if (!clip) return;
    try {
      const nextFav = await api.toggleFavorite(clip.id);
      setClip((prev) => (prev ? { ...prev, is_favorite: nextFav } : prev));
    } catch {
      // ignore
    }
  };

  const handleCopyDiscord = async () => {
    if (!clip || discordState === 'copying' || clipExport.running) return;
    const seq = payloadSeq.current;
    setDiscordState('copying');
    try {
      let file = retryFile.current;
      let revision: number | null | undefined;
      if (!file) {
        revision = await api.clipboardRevision().catch(() => null);
        const tracks = parseClipTracks(clip.tracks_json);
        const saved = await api.getClipEdit(clip.id);
        const edit = shareEdit(clip, tracks, saved);
        // The corner shortcut has no camera preview or inclusion control.
        // Facecam sharing is explicit in the editor and Quick Share.
        delete edit.facecam;
        if (hasExcludedSpeech(edit, tracks)) edit.burn_captions = false;
        const out = await api.discordCopyPath(clip.game_name);
        if (seq !== payloadSeq.current) return;
        file = await clipExport.run(clip.id, discordPreset(limit), out, edit);
      }
      if (seq !== payloadSeq.current) return;
      retryFile.current = file;
      if (!(await copyPreparedFile(file, revision))) {
        if (seq === payloadSeq.current) {
          setDiscordState('ready');
          remainingRef.current = 10000;
        }
        return;
      }
      if (seq !== payloadSeq.current) return;
      retryFile.current = null;
      setDiscordState('copied');
      remainingRef.current = 3000;
    } catch (err) {
      if (seq !== payloadSeq.current) return;
      remainingRef.current = 10000;
      if (preparedFileChanged(err)) retryFile.current = null;
      setDiscordState(String(err) === 'Canceled.' ? 'idle' : 'error');
    }
  };

  if (!clip) {
    return notice ? (
      <div
        className="clip-toast-shell"
        style={{ alignItems: 'center', justifyContent: 'center' }}
        role="status"
      >
        {notice}
      </div>
    ) : null;
  }

  const displayTitle = clip.title?.trim() || clip.game_name;

  return (
    <div
      className="clip-toast-shell"
      onMouseEnter={() => setHovered(true)}
      onMouseLeave={() => setHovered(false)}
    >
      <div className="clip-toast-top">
        <div className="clip-toast-thumb">
          {thumb ? (
            <img src={api.toAssetUrl(thumb)} alt="" />
          ) : (
            <Film size={16} className="muted" />
          )}
          <span className="clip-toast-dur tabular">{formatDuration(clip.duration_ms)}</span>
        </div>
        <div className="clip-toast-meta">
          <div className="clip-toast-eyebrow">{notice ?? 'Clip saved'}</div>
          {renaming ? (
            <form
              onSubmit={(e) => {
                e.preventDefault();
                void handleCommitRename();
              }}
            >
              <input
                autoFocus
                type="text"
                className="clip-rename-input"
                maxLength={120}
                value={renameDraft}
                onChange={(e) => setRenameDraft(e.target.value)}
                onBlur={() => void handleCommitRename()}
                onKeyDown={(e) => {
                  if (e.key === 'Escape') setRenaming(false);
                }}
              />
            </form>
          ) : (
            <div className="clip-toast-title" title={displayTitle}>
              {displayTitle}
            </div>
          )}
          <div className="clip-toast-sub tabular">
            {cameraTrack(clip.health_json) ? 'Discord · No facecam' : clip.game_name}
            {clip.height > 0
              ? ` · ${clip.height > clip.width ? `${clip.width}p` : `${clip.height}p`}`
              : ''}
          </div>
        </div>
        <button
          type="button"
          className="icon-button"
          style={{ width: 22, height: 22, flexShrink: 0 }}
          aria-label="Dismiss"
          onClick={dismiss}
        >
          <X size={13} />
        </button>
      </div>

      <div className="clip-toast-actions">
        <button
          type="button"
          className="button button-primary clip-toast-btn"
          onClick={handleOpenEditor}
        >
          <Scissors size={12} /> Edit
        </button>
        <button type="button" className="button clip-toast-btn" onClick={handleStartRename}>
          <Pencil size={12} /> Rename
        </button>
        <button
          type="button"
          className={`button clip-toast-btn ${clip.is_favorite ? 'is-fav' : ''}`}
          aria-pressed={clip.is_favorite}
          onClick={() => void handleToggleFavorite()}
        >
          <Star
            size={12}
            fill={clip.is_favorite ? '#ffe14d' : 'none'}
            color={clip.is_favorite ? '#ffe14d' : 'currentColor'}
          />
          {clip.is_favorite ? 'Saved' : 'Fav'}
        </button>
        <button
          type="button"
          className="button clip-toast-btn"
          title={
            'Copy for Discord · ' +
            limit +
            ' MB' +
            (cameraTrack(clip.health_json) ? ' · Without facecam' : '')
          }
          disabled={clipExport.running ? clipExport.stopping : discordState === 'copying'}
          onClick={() => void (clipExport.running ? clipExport.cancel() : handleCopyDiscord())}
        >
          {clipExport.running ? (
            <X size={12} />
          ) : discordState === 'copied' ? (
            <Check size={12} />
          ) : (
            <Copy size={12} />
          )}
          {clipExport.running
            ? clipExport.stopping
              ? 'Stopping…'
              : 'Cancel'
            : discordState === 'copying'
              ? 'Copying…'
              : discordState === 'copied'
                ? 'Copied!'
                : discordState === 'ready'
                  ? 'Copy'
                  : discordState === 'error'
                    ? 'Retry'
                    : 'Discord'}
        </button>
      </div>

      <div className="clip-toast-progress" aria-hidden="true">
        <div className="clip-toast-progress-fill" style={{ width: `${progress.toFixed(1)}%` }} />
      </div>
    </div>
  );
};
