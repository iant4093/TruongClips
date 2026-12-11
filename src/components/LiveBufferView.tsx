import React, { useState } from 'react';
import {
  Activity,
  Bookmark,
  CircleDot,
  MicOff,
  Monitor,
  Play,
} from 'lucide-react';
import { formatSeconds, formatUptime } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { CaptureTarget } from '../types/ipc';

let nextSnapshotNonce = 0;

function stateText(state: string): string {
  switch (state) {
    case 'buffering':
      return 'Ready to save replays';
    case 'recording_session':
      return 'Recording a full session';
    case 'paused_afk':
      return 'Paused while you are away';
    case 'paused_sensitive_window':
      return 'Paused for a private window';
    case 'paused_low_disk':
      return 'Paused: disk almost full';
    default:
      return 'Not recording';
  }
}

export const LiveBufferView: React.FC = () => {
  const {
    daemonConnected,
    daemonStatus,
    daemonError,
    monitors,
    audioDevices,
    pingDaemon,
    startDaemon,
    toggleRecording,
    togglePrivacyMode,
    refreshDaemon,
    pushToast,
  } = useStudioStore();

  const [liveBookmarkNote, setLiveBookmarkNote] = useState('');
  const [snapshotUrl, setSnapshotUrl] = useState<string | null>(null);
  const [snapshotNonce, setSnapshotNonce] = useState('');
  const [creatingSnapshot, setCreatingSnapshot] = useState(false);
  const videoRef = React.useRef<HTMLVideoElement | null>(null);

  const handleDropBookmark = async () => {
    try {
      const msg = await api.dropBookmarkLive(liveBookmarkNote.trim() || 'Highlight');
      setLiveBookmarkNote('');
      pushToast('success', msg);
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handlePinMonitor = async (target: CaptureTarget) => {
    try {
      const msg = await api.setCaptureTarget(target);
      pushToast('success', msg);
      await refreshDaemon();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleLiveSnapshot = async () => {
    if (creatingSnapshot) return;
    setCreatingSnapshot(true);
    try {
      // Release any open WebView2 file handle on live_buffer_latest.mp4 before daemon overwrites it
      if (snapshotUrl || videoRef.current) {
        const v = videoRef.current;
        if (v) {
          v.pause();
          v.removeAttribute('src');
          v.load();
        }
        setSnapshotUrl(null);
        await new Promise((resolve) => window.setTimeout(resolve, 60));
      }
      const info = await api.createLiveSnapshot();
      if (info.available && info.snapshot_path) {
        nextSnapshotNonce += 1;
        const nextNonce = `${Date.now()}-${nextSnapshotNonce}`;
        setSnapshotNonce(nextNonce);
        setSnapshotUrl(`${api.toAssetUrl(info.snapshot_path)}?v=${nextNonce}`);
        pushToast('success', `Showing the last ${info.buffered_secs.toFixed(0)}s below.`);
      } else {
        pushToast(
          'info',
          `Nothing to show yet: only ${info.buffered_secs.toFixed(0)}s has been recorded so far.`,
        );
      }
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      setCreatingSnapshot(false);
    }
  };

  return (
    <div className="view-content">
      <div className="view-header">
        <div>
          <h2>Recorder</h2>
          <div className="view-subtitle">
            Always keeps the last {formatSeconds(daemonStatus?.buffer.target_secs ?? 120)} so you
            can save it after something happens
          </div>
        </div>
        <div className="view-actions">
          {!daemonConnected && (
            <>
              <button
                type="button"
                className="button button-primary"
                onClick={() => void startDaemon()}
              >
                Start Recorder
              </button>
              <button type="button" className="button" onClick={() => void pingDaemon()}>
                <Activity size={14} /> Check Again
              </button>
            </>
          )}
          {daemonConnected && (
            <button type="button" className="button" onClick={() => void toggleRecording()}>
              <CircleDot size={14} />
              {daemonStatus?.state === 'recording_session' ? 'Stop Recording' : 'Record Full Session'}
            </button>
          )}
          <button
            type="button"
            className="button"
            disabled={!daemonConnected}
            onClick={() => void togglePrivacyMode()}
          >
            <MicOff size={14} />
            {daemonStatus?.privacy_mode_active ? 'Unmute Mic' : 'Mute Mic'}
          </button>
          <button
            type="button"
            className="button"
            disabled={!daemonConnected || creatingSnapshot}
            onClick={() => void handleLiveSnapshot()}
          >
            <Play size={14} /> {creatingSnapshot ? 'Loading…' : 'Watch Without Saving'}
          </button>
        </div>
      </div>

      {daemonError && !daemonConnected && <div className="error-banner">{daemonError}</div>}

      <div className="grid-3" style={{ marginBottom: 16 }}>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">Recorder</span>
            <strong>{daemonStatus ? stateText(daemonStatus.state) : 'Not running'}</strong>
            <span className="muted tabular">
              {daemonStatus
                ? `Recording ${daemonStatus.active_game ?? 'the desktop'} · on for ${formatUptime(daemonStatus.uptime_secs)}`
                : 'Start it from the Clips page'}
            </span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">Replay ready to save</span>
            <strong className="tabular">
              {daemonStatus
                ? `${Math.min(daemonStatus.buffer.buffered_secs, daemonStatus.buffer.target_secs).toFixed(0)}s of ${daemonStatus.buffer.target_secs}s`
                : '—'}
            </strong>
            <span className="muted">
              {daemonStatus && daemonStatus.buffer.buffered_secs < daemonStatus.buffer.target_secs
                ? 'Fills up over the first few minutes'
                : 'Full'}
            </span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">Graphics card</span>
            <strong>{daemonStatus?.gpu.adapter_name ?? '—'}</strong>
            <span className="muted">
              {daemonStatus?.health.active_encoder
                ? `Encoding with ${daemonStatus.health.active_encoder.toUpperCase()}`
                : 'Not encoding yet'}
            </span>
          </div>
        </div>
      </div>

      {snapshotUrl && (
        <div className="card" style={{ marginBottom: 16 }}>
          <div className="card-body stack">
            <strong>Last {formatSeconds(daemonStatus?.buffer.target_secs ?? 120)} (not saved)</strong>
            <video
              ref={videoRef}
              key={snapshotNonce}
              src={snapshotUrl}
              controls
              style={{ width: '100%', borderRadius: 6 }}
            />
          </div>
        </div>
      )}

      <div className="grid-2">
        <div className="card">
          <div className="card-body stack-md">
            <div className="row" style={{ gap: 6 }}>
              <Monitor size={14} />
              <strong>What to record</strong>
            </div>
            <div className="stack">
              <button
                type="button"
                className={`button ${daemonStatus?.capture_target.kind === 'active_game_or_display' ? 'button-primary' : ''}`}
                disabled={!daemonConnected}
                onClick={() => void handlePinMonitor({ kind: 'active_game_or_display' })}
              >
                The screen I&apos;m playing on
              </button>
              {monitors.map((m) => {
                const isPinned =
                  daemonStatus?.capture_target.kind === 'monitor' &&
                  daemonStatus.capture_target.id === m.id;
                return (
                  <button
                    key={m.id}
                    type="button"
                    className={`button ${isPinned ? 'button-primary' : ''}`}
                    aria-pressed={isPinned}
                    disabled={!daemonConnected}
                    onClick={() =>
                      void handlePinMonitor({ kind: 'monitor', id: m.id, name: m.name })
                    }
                  >
                    {m.name} ({m.width}×{m.height} · {m.refresh_hz}Hz)
                  </button>
                );
              })}
            </div>
          </div>
        </div>

        <div className="card">
          <div className="card-body stack-md">
            <div className="row" style={{ gap: 6 }}>
              <Bookmark size={14} />
              <strong>Bookmark this moment</strong>
            </div>
            <div className="row" style={{ gap: 6 }}>
              <input
                type="text"
                aria-label="Live bookmark note"
                className="text-input"
                placeholder="Note (optional)…"
                value={liveBookmarkNote}
                onChange={(e) => setLiveBookmarkNote(e.target.value)}
              />
              <button
                type="button"
                className="button"
                disabled={!daemonConnected}
                onClick={() => void handleDropBookmark()}
              >
                Add Bookmark
              </button>
            </div>
            <div className="muted" style={{ fontSize: 12 }}>
              Bookmarks are saved with the next clip so you can jump straight to them.
            </div>
            <div className="section-title" style={{ margin: '6px 0 0' }}>
              Sound sources
            </div>
            <div className="stack">
              {audioDevices.map((d) => (
                <div key={d.id} className="row-between muted">
                  <span>{d.name}</span>
                  <div className="row" style={{ gap: 4 }}>
                    {d.is_bluetooth_hfp && <span className="badge badge-warn">BT HFP</span>}
                    <span className="badge">{d.is_input ? 'Microphone' : 'Game / system'}</span>
                  </div>
                </div>
              ))}
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
