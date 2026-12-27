import { cameraLabel } from './CameraSettings';
import React, { useState } from 'react';
import {
  Activity,
  Bookmark,
  CircleDot,
  Mic,
  MicOff,
  Monitor,
  Play,
  RotateCcw,
  Square,
  Settings2,
  RefreshCw,
  Video,
  Volume2,
  X,
} from 'lucide-react';
import { formatDuration, formatClock, displayHotkey, formatBytes } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { CaptureTarget } from '../types/ipc';
import { Dropdown } from './Dropdown';
import { VideoPlayer } from './VideoPlayer';

let nextSnapshotNonce = 0;

export const LiveBufferView: React.FC = () => {
  const {
    config,
    daemonConnected,
    daemonStatus,
    cameraUnconfirmed,
    daemonError,
    macPermissions,
    monitors,
    audioDevices,
    setActiveView,
    pingDaemon,
    startDaemon,
    toggleRecording,
    recordingBusy,
    triggerSaveReplay,
    appInfo,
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
  const activeMic = daemonStatus?.health?.active_mic_id;
  const automaticMic = activeMic
    ? micDevices.find((d) => d.id === activeMic)
    : micDevices.find((d) => d.is_default);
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
        ? 'Automatic'
        : (micDevices.find((d) => d.id === nextId)?.name ?? 'Selected microphone');
    const ok = await saveConfig(
      { ...config, audio: { ...config.audio, mic_device_id: nextId } },
      { silent: true, preserveFacecam: true },
    );
    if (ok) pushToast('success', `Microphone set to ${chosenName}.`);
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

  const recording = daemonStatus?.state === 'recording_session';
  const available = Math.min(
    daemonStatus?.buffer.buffered_secs ?? 0,
    daemonStatus?.buffer.target_secs ?? 0,
  );
  const length = daemonStatus?.buffer.target_secs ?? config?.buffer.duration_secs ?? 120;
  const blocked = !daemonConnected || screenPermissionMissing;
  const pause = daemonStatus?.replay_pause;
  const busy = recordingBusy || daemonStatus?.recording_transition;
  const mac = appInfo?.platform === 'mac_os';
  const settings = (settingsTarget: string) => {
    useStudioStore.setState({ settingsTarget });
    setActiveView('settings');
  };
  const destination =
    config?.output_dir && config.separate_recordings
      ? config.output_dir.replace(/[\\/]+$/, '') + (mac ? '/Recordings' : '\\Recordings')
      : config?.output_dir;
  const shortcut = (k: string | undefined) => (k ? <kbd>{displayHotkey(k, mac)}</kbd> : null);
  const duration = formatClock(1000 * (daemonStatus?.recording_secs ?? 0));
  const quality = config?.recording.gpu_downscale ? config.recording.height + 'p' : 'Native';

  const cam = daemonStatus?.facecam;
  const [stopping, setStopping] = useState(false);
  const wanted = !!(config?.facecam?.replay || config?.facecam?.recording);
  const cameraUnknown = !cam && (wanted || cameraUnconfirmed);
  const showStop = stopping || wanted || cameraUnknown || (cam && cam.state !== 'off');
  async function stopCamera() {
    if (stopping) return;
    setStopping(true);
    try {
      await useStudioStore.getState().stopCamera();
    } finally {
      setStopping(false);
    }
  }
  function modeStatus(mode: 'replay' | 'recording') {
    const active = mode === 'replay' ? replayEnabled && !pause && !blocked : recording;
    const health = daemonStatus?.health;
    const fps =
      mode === 'replay' ? (health?.fps_measured ? health.avg_fps : null) : health?.recording_fps;
    const stalled = mode === 'replay' ? health?.capture_stalled : health?.recording_stalled;
    const reconnecting = mode === 'replay' ? health?.reconnecting : health?.recording_reconnecting;
    const encoded = mode === 'replay' ? health?.encoded_fps : health?.recording_encoded_fps;
    const ended = mode === 'recording' && recording && cam?.recording_ended;
    const on = !ended && cam?.[mode] && cam.state === 'live';
    return (
      <div className="mode-status tabular">
        {active &&
          (reconnecting ? (
            <span className="camera-unavailable">Reconnecting display…</span>
          ) : stalled ? (
            <span className="camera-unavailable">Capture stalled</span>
          ) : (
            fps != null && (
              <span
                title={
                  encoded == null
                    ? undefined
                    : `New screen frames per second. Video output: ${encoded.toFixed(1)} fps including repeats.`
                }
              >
                {encoded != null && fps === 0 ? 'Still image' : `${fps.toFixed(1)} fps`}
              </span>
            )
          ))}
        {!stopping &&
          cam?.state !== 'stopping' &&
          !cameraUnknown &&
          (ended || on || config?.facecam?.[mode]) && (
            <span
              className={
                'camera-status camera-' +
                (ended ? 'unavailable' : on ? 'live' : cam?.state === 'live' ? 'off' : cam?.state)
              }
            >
              <Video size={13} />
              {ended
                ? 'Camera track ended'
                : on
                  ? 'Camera on'
                  : cam?.state === 'starting' || cam?.state === 'unavailable'
                    ? cameraLabel(cam)
                    : 'Camera enabled'}
            </span>
          )}
      </div>
    );
  }
  const showDisplays = monitors.length > 1 || daemonStatus?.capture_target.kind === 'monitor';
  return (
    <div className="view-content">
      <div className="view-header">
        <div>
          <h2>Recorder</h2>
          <div className="view-subtitle">
            {daemonStatus?.active_game ?? 'Desktop'} · {quality} · {config?.recording.fps ?? 60} fps
            ·{' '}
            {config?.recording.hdr_enabled
              ? 'HDR'
              : config?.recording.hdr_auto_tonemap
                ? 'HDR → SDR'
                : 'SDR'}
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
          <button className="button" onClick={() => settings('quality')}>
            <Settings2 size={14} /> Capture settings
          </button>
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
            disabled={blocked || !replayEnabled || Boolean(pause) || creatingSnapshot}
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

      {daemonStatus?.health?.recording_interrupted && !recording && (
        <div className="warn-banner" role="alert" style={{ marginBottom: 16 }}>
          Recording stopped early. Check the library for recovered footage, then start a new
          recording.
          <button
            type="button"
            className="button button-quiet"
            onClick={() => setActiveView('library')}
          >
            Open library
          </button>
        </div>
      )}

      {!blocked &&
        !pause &&
        (recording || replayEnabled) &&
        daemonStatus?.health?.recent_low_fps != null && (
          <div className="warn-banner" style={{ marginBottom: 16 }}>
            Capture dropped to {daemonStatus.health.recent_low_fps} of {config?.recording.fps ?? 60}{' '}
            fps during gameplay. The clip may look choppy.
          </div>
        )}

      <div className="capture-pair">
        <section className="card capture-pane">
          <div className="row-between">
            <h3>
              <RotateCcw size={17} /> Instant Replay
            </h3>
            <input
              type="checkbox"
              className="toggle-switch"
              aria-label="Toggle Instant Replay"
              disabled={!daemonConnected}
              checked={daemonConnected && replayEnabled}
              onChange={() => void toggleReplayEnabled()}
            />
          </div>
          <div className="capture-time">
            {!daemonConnected ? (
              'Offline'
            ) : !replayEnabled ? (
              'Off'
            ) : pause || screenPermissionMissing ? (
              'Paused'
            ) : (
              <>
                {formatClock(available * 1000)} <span>/ {formatClock(length * 1000)}</span>
              </>
            )}
          </div>
          <progress
            aria-label="Available replay"
            value={blocked || !replayEnabled || pause ? 0 : available}
            max={length}
          />
          <div className="capture-caption">
            {screenPermissionMissing
              ? 'Screen recording permission needed'
              : !replayEnabled
                ? 'Enable Instant Replay to save clips'
                : (pause ??
                  (available >= length
                    ? 'Replay ready'
                    : blocked
                      ? 'Start the capture service'
                      : 'Filling replay'))}
          </div>

          {modeStatus('replay')}
          <button
            className="button button-primary capture-action"
            disabled={blocked || !replayEnabled || !!pause || available < 1}
            onClick={() => void triggerSaveReplay()}
          >
            <RotateCcw size={15} />{' '}
            {available >= 1 && replayEnabled && !pause
              ? 'Save last ' + formatDuration(1000 * Math.floor(available))
              : 'Save Replay'}
          </button>
          <div className="row-between">
            <button className="capture-link" onClick={() => settings('replay')}>
              Replay settings
            </button>
            {shortcut(config?.hotkeys.save_replay)}
          </div>
        </section>
        <section className={'card capture-pane' + (recording ? ' is-recording' : '')}>
          <div className="row-between">
            <h3>
              <CircleDot size={17} /> Screen Recording
            </h3>
            {recording && (
              <button className="capture-link" onClick={() => void handleDropBookmark()}>
                <Bookmark size={13} /> Mark
              </button>
            )}
          </div>
          <div className="capture-time">
            {recording ? duration : busy ? 'Please wait' : '0:00'}
            {recording && !!daemonStatus?.recording_bytes && (
              <span> · {formatBytes(daemonStatus.recording_bytes)}</span>
            )}
          </div>
          <div className="capture-caption path-label" title={destination}>
            {' '}
            {destination || 'Recording folder'}
          </div>
          <div className="capture-caption">
            {mac && replayEnabled
              ? recording
                ? 'Replay paused until this file finishes'
                : 'Replay pauses during recording'
              : daemonStatus?.privacy_mode_active
                ? 'Microphone muted'
                : daemonStatus?.health?.silent_mic_warning
                  ? 'No microphone input'
                  : 'Microphone on'}
          </div>

          {modeStatus('recording')}
          <button
            className="button capture-action record-button"
            disabled={(blocked && !recording) || busy || (!recording && !!pause)}
            onClick={() => void toggleRecording()}
          >
            {recording ? <Square size={12} fill="currentColor" /> : <span className="record-dot" />}
            {busy
              ? recording
                ? 'Stopping…'
                : 'Working…'
              : recording
                ? 'Stop & Save'
                : 'Start recording'}
          </button>
          <div className="row-between">
            <button className="capture-link" onClick={() => settings('recording')}>
              Recording settings
            </button>
            {shortcut(config?.hotkeys.toggle_recording)}
          </div>
        </section>
      </div>
      <div className="capture-strip">
        <span>
          {daemonStatus?.gpu.adapter_name ?? 'No active encoder'} ·{' '}
          {daemonStatus?.health?.active_encoder?.toUpperCase() ?? 'Idle'}
          {daemonStatus?.health?.native_capture === true && ' · D3D11'}
          {daemonStatus?.health?.native_capture === false && (
            <span title="The native capture worker was unavailable. The recorder is using the backup capture method.">
              {' · Compatibility mode'}
            </span>
          )}
          {!showDisplays &&
            monitors.length === 1 &&
            ' · ' + monitors[0].width + '×' + monitors[0].height}
        </span>
        {showStop && (
          <div className="capture-camera">
            {(stopping ||
              cam?.state === 'stopping' ||
              cameraUnknown ||
              (!wanted && cam && cam.state !== 'off')) && (
              <span className="camera-status camera-unavailable" role="status">
                {stopping ? 'Stopping camera…' : cameraLabel(cam)}
              </span>
            )}
            <button
              type="button"
              className="capture-link"
              title="Switch off facecam for both modes"
              disabled={stopping}
              onClick={() => void stopCamera()}
            >
              {cameraUnknown || cam?.state === 'stopping' || (!wanted && cam?.state !== 'off')
                ? 'Retry camera stop'
                : 'Turn camera off'}
            </button>
          </div>
        )}
      </div>

      {daemonStatus?.facecam?.state === 'unavailable' && (
        <div className="warn-banner row-between" style={{ marginBottom: 14 }}>
          <span>
            {cam?.recording_ended && !cam.replay
              ? 'Camera disconnected. Start a new recording to capture facecam again.'
              : daemonStatus.facecam.message || 'Camera unavailable.'}
          </span>
          <button type="button" className="button" onClick={() => settings('facecam')}>
            Camera settings
          </button>
        </div>
      )}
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

      <div className="grid-2 recorder-inputs">
        {showDisplays && (
          <>
            {' '}
            <div className="card" style={{ gridColumn: '1 / -1' }}>
              <div className="card-body stack-md">
                <div className="row" style={{ gap: 6 }}>
                  <Monitor size={14} />
                  <strong>Display</strong>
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
          </>
        )}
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
                aria-label="Add bookmark"
                onClick={() => void handleDropBookmark()}
              >
                Add
              </button>
            </div>
            <span className="muted">Saved with the next clip.</span>
          </div>
        </div>
        <div className="card">
          <div className="card-body stack-md">
            <div className="row-between" style={{ marginTop: 6 }}>
              <div className="row" style={{ gap: 6 }}>
                <Mic size={14} />
                <strong>Microphone</strong>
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
              <Dropdown
                label="Microphone"
                disabled={!config}
                value={effectiveMicValue}
                options={[
                  [
                    '__default__',
                    automaticMic ? `Automatic · ${automaticMic.name}` : 'Automatic',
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
              {activeMic && selectedMicId !== '__default__' && activeMic !== selectedMicId && (
                <span className="muted">
                  Using {automaticMic?.name ?? 'a replacement mic'} after a disconnect.
                </span>
              )}
            </div>
            <div className="row" style={{ gap: 8, alignItems: 'flex-start' }}>
              <Volume2 size={14} style={{ marginTop: 2, flexShrink: 0 }} className="muted" />
              <div className="stack" style={{ gap: 2 }}>
                <div style={{ fontSize: 12.5 }}>
                  Output · <strong>{defaultOutput ? defaultOutput.name : 'Automatic'}</strong>
                </div>
              </div>
            </div>
          </div>
        </div>
      </div>
    </div>
  );
};
