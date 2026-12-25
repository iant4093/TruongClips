import React, { useState } from 'react';
import {
  Activity,
  Bookmark,
  CircleDot,
  Mic,
  MicOff,
  Monitor,
  Play,
  Power,
  RefreshCw,
  Volume2,
  X,
} from 'lucide-react';
import { formatSeconds, formatUptime } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { CaptureTarget } from '../types/ipc';
import { Dropdown } from './Dropdown';
import { VideoPlayer } from './VideoPlayer';

let nextSnapshotNonce = 0;

function stateText(state: string): string {
  switch (state) {
    case 'buffering':
      return 'Ready';
    case 'recording_session':
      return 'Recording full session';
    case 'paused_afk':
      return 'Paused (away)';
    case 'paused_sensitive_window':
      return 'Paused (private window)';
    case 'paused_low_disk':
      return 'Paused (disk full)';
    default:
      return 'Off';
  }
}

export const LiveBufferView: React.FC = () => {
  const {
    config,
    daemonConnected,
    daemonStatus,
    daemonError,
    macPermissions,
    monitors,
    audioDevices,
    setActiveView,
    pingDaemon,
    startDaemon,
    toggleRecording,
    toggleReplayEnabled,
    togglePrivacyMode,
    refreshDaemon,
    saveConfig,
    pushToast,
  } = useStudioStore();
  const replayEnabled = daemonStatus?.replay_enabled ?? true;
  const screenPermissionMissing =
    daemonStatus?.screen_permission_missing === true ||
    macPermissions?.screen_recording === 'denied_or_stale';
  const [refreshingDevices, setRefreshingDevices] = useState(false);

  const micDevices = audioDevices.filter((d) => d.is_input);
  const outputDevices = audioDevices.filter((d) => !d.is_input);
  const defaultMic = micDevices.find((d) => d.is_default);
  const defaultOutput = outputDevices.find((d) => d.is_default) ?? outputDevices[0];
  const selectedMicId = config?.audio.mic_device_id ?? '__default__';
  const effectiveMicValue =
    selectedMicId !== '__default__' && micDevices.some((d) => d.id === selectedMicId)
      ? selectedMicId
      : '__default__';

  const handleSelectMic = async (nextVal: string) => {
    if (!config) return;
    const nextId = nextVal === '__default__' ? null : nextVal;
    const chosenName =
      nextId === null
        ? 'System Default'
        : (micDevices.find((d) => d.id === nextId)?.name ?? 'Selected microphone');
    await saveConfig(
      { ...config, audio: { ...config.audio, mic_device_id: nextId } },
      { silent: true },
    );
    pushToast('success', `Microphone set to ${chosenName}.`);
  };

  const handleRefreshAudioDevices = async () => {
    if (refreshingDevices) return;
    setRefreshingDevices(true);
    try {
      const devices = await api.listAudioDevices();
      useStudioStore.setState({ audioDevices: devices });
    } catch {
      // ignore
    } finally {
      setRefreshingDevices(false);
    }
  };

  const [liveBookmarkNote, setLiveBookmarkNote] = useState('');
  const [snapshotUrl, setSnapshotUrl] = useState<string | null>(null);
  const [snapshotSecs, setSnapshotSecs] = useState<number>(0);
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
      if (snapshotUrl && videoRef.current) {
        const v = videoRef.current;
        v.pause();
        v.removeAttribute('src');
        v.load();
        setSnapshotUrl(null);
        await new Promise((resolve) => window.setTimeout(resolve, 40));
      }
      const info = await api.createLiveSnapshot();
      if (info.available && info.snapshot_path) {
        nextSnapshotNonce += 1;
        const nextNonce = `${Date.now()}-${nextSnapshotNonce}`;
        setSnapshotNonce(nextNonce);
        setSnapshotSecs(Math.round(info.buffered_secs));
        setSnapshotUrl(`${api.toAssetUrl(info.snapshot_path)}?v=${nextNonce}`);
      } else {
        pushToast(
          'info',
          `Only ${info.buffered_secs.toFixed(0)}s recorded so far. Try again in a moment.`,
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
            {replayEnabled
              ? `Keeps the last ${formatSeconds(daemonStatus?.buffer.target_secs ?? 120)} ready to save`
              : 'Instant Replay is off — turn it on when you want to clip moments'}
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
            <>
              <button
                type="button"
                className={`button ${replayEnabled ? 'button-primary' : ''}`}
                aria-pressed={replayEnabled}
                onClick={() => void toggleReplayEnabled()}
              >
                <Power size={14} />
                {replayEnabled ? 'Instant Replay: On' : 'Instant Replay: Off'}
              </button>
              <button type="button" className="button" onClick={() => void toggleRecording()}>
                <CircleDot size={14} />
                {daemonStatus?.state === 'recording_session' ? 'Stop Recording' : 'Record Session'}
              </button>
            </>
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
            <Play size={14} /> {creatingSnapshot ? 'Loading…' : 'Preview'}
          </button>
        </div>
      </div>

      {daemonError && !daemonConnected && <div className="error-banner">{daemonError}</div>}

      {screenPermissionMissing && (
        <div className="warn-banner row-between" style={{ marginBottom: 16, gap: 12 }}>
          <span>
            Screen Recording permission is needed before Instant Replay or session recording can
            capture video.
          </span>
          <button
            type="button"
            className="button button-primary"
            style={{ flexShrink: 0 }}
            onClick={() => setActiveView('settings')}
          >
            Fix Permissions
          </button>
        </div>
      )}

      <div className="grid-3" style={{ marginBottom: 16 }}>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">Recorder</span>
            <strong>
              {!daemonStatus
                ? 'Off'
                : screenPermissionMissing
                  ? 'Needs permission'
                  : stateText(daemonStatus.state)}
            </strong>
            <span className="muted tabular">
              {!daemonStatus
                ? 'Press Start Recorder'
                : screenPermissionMissing
                  ? 'Allow Screen Recording in Settings'
                  : `Recording ${daemonStatus.active_game ?? 'desktop'} · ${formatUptime(daemonStatus.uptime_secs)}`}
            </span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack">
            <div className="row-between">
              <span className="muted">Instant Replay</span>
              <input
                type="checkbox"
                className="toggle-switch"
                aria-label="Toggle Instant Replay"
                disabled={!daemonConnected}
                checked={daemonConnected && replayEnabled}
                onChange={() => void toggleReplayEnabled()}
              />
            </div>
            <strong className="tabular">
              {!daemonStatus
                ? '—'
                : screenPermissionMissing
                  ? 'Waiting'
                  : !replayEnabled
                    ? 'Off'
                    : `${Math.min(daemonStatus.buffer.buffered_secs, daemonStatus.buffer.target_secs).toFixed(0)}s of ${daemonStatus.buffer.target_secs}s`}
            </strong>
            <span className="muted">
              {!daemonStatus
                ? 'Recorder offline'
                : screenPermissionMissing
                  ? 'Needs Screen Recording permission'
                  : !replayEnabled
                    ? 'Not capturing in the background'
                    : daemonStatus.buffer.buffered_secs < daemonStatus.buffer.target_secs
                      ? 'Filling up'
                      : 'Ready to save'}
            </span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack">
            <span className="muted">
              {daemonStatus?.platform === 'mac_os' ? 'Encoder' : 'Graphics card'}
            </span>
            <strong>{daemonStatus?.gpu.adapter_name ?? '—'}</strong>
            <span className="muted">
              {daemonStatus?.health.active_encoder
                ? daemonStatus.health.active_encoder.toUpperCase()
                : 'Idle'}
              {daemonStatus?.health.capture_stalled
                ? ' · Capture stalled'
                : daemonStatus?.health.fps_measured
                  ? ' · ' + daemonStatus.health.avg_fps.toFixed(1) + ' fps'
                  : ''}
              {daemonStatus?.health.silent_mic_warning && ' · No mic input'}
            </span>
          </div>
        </div>
      </div>

      {snapshotUrl && (
        <div className="card" style={{ marginBottom: 16 }}>
          <div className="card-body stack">
            <div className="row-between">
              <strong>
                Preview (last {snapshotSecs > 0 ? `${snapshotSecs}s` : '20s'}, not saved)
              </strong>
              <button
                type="button"
                className="icon-button"
                aria-label="Close preview"
                title="Close preview"
                onClick={() => {
                  videoRef.current?.pause();
                  setSnapshotUrl(null);
                }}
              >
                <X size={14} />
              </button>
            </div>
            <VideoPlayer
              videoRef={videoRef}
              key={snapshotNonce}
              src={snapshotUrl}
              autoPlay
              preload="auto"
              stageStyle={{
                position: 'relative',
                width: '100%',
                aspectRatio: '16 / 9',
                background: 'var(--surface-stage)',
                borderRadius: 6,
                overflow: 'hidden',
              }}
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
                Main screen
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
              <strong>Bookmark</strong>
            </div>
            <div className="row" style={{ gap: 6 }}>
              <input
                type="text"
                aria-label="Live bookmark note"
                className="text-input"
                placeholder="Note (optional)"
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
              Saved with the next clip.
            </div>
            <div className="row-between" style={{ marginTop: 6 }}>
              <div className="row" style={{ gap: 6 }}>
                <Mic size={14} />
                <strong>Audio</strong>
              </div>
              <button
                type="button"
                className="button button-quiet timeline-mini-btn"
                disabled={refreshingDevices}
                title="Rescan connected microphones and speakers"
                onClick={() => void handleRefreshAudioDevices()}
              >
                <RefreshCw size={11} /> {refreshingDevices ? 'Scanning…' : 'Refresh'}
              </button>
            </div>
            <div className="settings-field" style={{ marginBottom: 0 }}>
              <span>Microphone</span>
              <Dropdown
                label="Microphone"
                disabled={!config}
                value={effectiveMicValue}
                options={[
                  [
                    '__default__',
                    defaultMic ? `System Default (${defaultMic.name})` : 'System Default',
                  ] as const,
                  ...micDevices.map(
                    (d) =>
                      [
                        d.id,
                        d.is_bluetooth_hfp ? `${d.name} (Bluetooth call mode)` : d.name,
                      ] as const,
                  ),
                ]}
                onChange={(val) => void handleSelectMic(val)}
              />
            </div>
            <div className="row" style={{ gap: 8, alignItems: 'flex-start' }}>
              <Volume2 size={14} style={{ marginTop: 2, flexShrink: 0 }} className="muted" />
              <div className="stack" style={{ gap: 2 }}>
                <div style={{ fontSize: 12.5 }}>
                  Game &amp; desktop audio:{' '}
                  <strong>{defaultOutput ? defaultOutput.name : 'Automatic'}</strong>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
