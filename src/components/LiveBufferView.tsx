import React, { useState } from 'react';
import {
  Activity,
  Bookmark,
  MicOff,
  Monitor,
  Play,
  RotateCcw,
} from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { CaptureTarget } from '../types/ipc';

export const LiveBufferView: React.FC = () => {
  const {
    appInfo,
    daemonConnected,
    daemonStatus,
    daemonError,
    monitors,
    audioDevices,
    pingDaemon,
    togglePrivacyMode,
    triggerSaveReplay,
    refreshDaemon,
    pushToast,
  } = useStudioStore();

  const [liveBookmarkNote, setLiveBookmarkNote] = useState('');
  const [snapshotUrl, setSnapshotUrl] = useState<string | null>(null);
  const [snapshotNonce, setSnapshotNonce] = useState(0);
  const [creatingSnapshot, setCreatingSnapshot] = useState(false);
  const snapshotNonceRef = React.useRef(0);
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
        snapshotNonceRef.current += 1;
        const nextNonce = snapshotNonceRef.current;
        setSnapshotNonce(nextNonce);
        setSnapshotUrl(`${api.toAssetUrl(info.snapshot_path)}?v=${nextNonce}`);
        pushToast('success', `Live buffer snapshot ready (${info.buffered_secs.toFixed(1)}s).`);
      } else {
        pushToast(
          'info',
          `Live ring buffer currently holds ${info.buffered_secs.toFixed(1)}s (${info.packet_count} packets).`,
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
          <h2>Live Buffer &amp; Daemon Control</h2>
          <div className="view-subtitle mono">IPC Endpoint: {appInfo?.ipc_endpoint ?? '—'}</div>
        </div>
        <div className="view-actions">
          <button type="button" className="button" onClick={() => void pingDaemon()}>
            <Activity size={14} /> Ping Daemon
          </button>
          <button
            type="button"
            className="button"
            disabled={!daemonConnected}
            onClick={() => void togglePrivacyMode()}
          >
            <MicOff size={14} />
            {daemonStatus?.privacy_mode_active ? 'Disable Privacy Mode' : 'Audio Privacy Mode'}
          </button>
          <button
            type="button"
            className="button"
            disabled={!daemonConnected || creatingSnapshot}
            onClick={() => void handleLiveSnapshot()}
          >
            <Play size={14} /> {creatingSnapshot ? 'Creating Snapshot…' : 'Scrub Live Buffer'}
          </button>
          <button
            type="button"
            className="button button-primary"
            disabled={!daemonConnected}
            onClick={() => void triggerSaveReplay()}
          >
            <RotateCcw size={14} /> Save Replay
          </button>
        </div>
      </div>

      {daemonError && !daemonConnected && <div className="error-banner">{daemonError}</div>}

      <div className="grid-3" style={{ marginBottom: 16 }}>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">Daemon Process</span>
            <strong>{daemonStatus ? `PID ${daemonStatus.pid}` : 'Disconnected'}</strong>
            <span className="muted tabular">
              {daemonStatus
                ? `v${daemonStatus.daemon_version} · Uptime ${daemonStatus.uptime_secs}s · Active: ${daemonStatus.active_game ?? 'Desktop'}`
                : 'Start truongclips-daemon'}
            </span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">Ring Buffer</span>
            <strong>
              {daemonStatus
                ? daemonStatus.buffer.mode === 'ram_only'
                  ? 'RAM-Only (Zero SSD Wear)'
                  : 'Crash-Safe Disk Segments'
                : '—'}
            </strong>
            <span className="muted tabular">
              {daemonStatus
                ? `${daemonStatus.buffer.buffered_secs.toFixed(1)}s / ${daemonStatus.buffer.target_secs}s`
                : 'No active buffer'}
            </span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">GPU / Hardware Encoder</span>
            <strong>{daemonStatus?.gpu.adapter_name ?? '—'}</strong>
            <span className="muted">
              {daemonStatus
                ? `Codecs: ${daemonStatus.gpu.supported_codecs.map((c) => c.toUpperCase()).join(', ')} · SleepGuard: ${daemonStatus.health.sleep_guard_active ? 'On' : 'Idle'}`
                : 'Waiting for probe'}
            </span>
          </div>
        </div>
      </div>

      {snapshotUrl && (
        <div className="card" style={{ marginBottom: 16 }}>
          <div className="card-body stack">
            <strong>Live Buffer Scrub Preview</strong>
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
              <strong>One-Click Monitor Pinning</strong>
            </div>
            <div className="stack">
              <button
                type="button"
                className={`button ${daemonStatus?.capture_target.kind === 'active_game_or_display' ? 'button-primary' : ''}`}
                disabled={!daemonConnected}
                onClick={() => void handlePinMonitor({ kind: 'active_game_or_display' })}
              >
                Auto-Follow Active Game / Display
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
              <strong>Live Session Bookmark &amp; Audio Devices</strong>
            </div>
            <div className="row" style={{ gap: 6 }}>
              <input
                type="text"
                aria-label="Live bookmark note"
                className="text-input"
                placeholder="Drop live bookmark note…"
                value={liveBookmarkNote}
                onChange={(e) => setLiveBookmarkNote(e.target.value)}
              />
              <button
                type="button"
                className="button"
                disabled={!daemonConnected}
                onClick={() => void handleDropBookmark()}
              >
                Drop
              </button>
            </div>
            <div className="stack">
              {audioDevices.map((d) => (
                <div key={d.id} className="row-between muted">
                  <span>{d.name}</span>
                  <div className="row" style={{ gap: 4 }}>
                    {d.is_bluetooth_hfp && <span className="badge badge-warn">BT HFP</span>}
                    <span className="badge">{d.is_input ? 'Input' : 'Loopback'}</span>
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
