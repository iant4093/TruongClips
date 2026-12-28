import React, { useCallback, useRef, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { Circle, Pause, Play, Save, Square } from 'lucide-react';
import { MiniActions, MiniRow, MiniView, useMiniViewVisibility, type MiniTone } from './MiniView';
import {
  getDaemonStatus,
  setReplayEnabled,
  toggleRecording,
  triggerSaveReplay,
} from '../lib/tauri';
import { formatClock } from '../lib/format';
import type { DaemonConnectionResult } from '../types/ipc';

const message = (err: unknown) => (err instanceof Error ? err.message : String(err));

/** How often the mini view re-reads the recorder while it is open. Nothing runs while it is hidden. */
const REFRESH_MS = 2000;

function stateText(state: string): string {
  switch (state) {
    case 'buffering':
      return 'Ready';
    case 'recording_session':
      return 'Recording';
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

export const TrayApp: React.FC = () => {
  const [result, setResult] = useState<DaemonConnectionResult | null>(null);
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);
  const timer = useRef<number | null>(null);

  const refresh = useCallback(async () => {
    try {
      setResult(await getDaemonStatus());
    } catch (err) {
      setError(message(err));
    }
  }, []);

  useMiniViewVisibility(
    () => {
      void refresh();
      if (timer.current === null)
        timer.current = window.setInterval(() => void refresh(), REFRESH_MS);
    },
    () => {
      if (timer.current !== null) window.clearInterval(timer.current);
      timer.current = null;
      setNotice(null);
    },
  );

  const status = result?.connected ? result.status : null;
  const replayOn = status?.replay_enabled ?? status?.state !== 'idle';
  const recording = status?.state === 'recording_session';
  const permBlocked = status?.screen_permission_missing === true;

  let badge: { label: string; tone: MiniTone } = { label: 'Not running', tone: 'muted' };
  if (status) {
    if (permBlocked) badge = { label: 'Needs permission', tone: 'warn' };
    else if (recording) badge = { label: 'Recording', tone: 'danger' };
    else if (status.state.startsWith('paused')) badge = { label: 'Paused', tone: 'warn' };
    else if (replayOn) badge = { label: 'Replay on', tone: 'ok' };
    else badge = { label: 'Replay off', tone: 'muted' };
  }

  const run = async (action: () => Promise<string>) => {
    setBusy(true);
    try {
      const text = await action();
      setNotice(text || null);
      setError(null);
      await refresh();
    } catch (err) {
      setError(message(err));
    } finally {
      setBusy(false);
    }
  };

  const buffer = status?.buffer;

  return (
    <MiniView
      name="TruongClips"
      icon="/app-icon.png"
      status={badge}
      error={error ?? (result && !result.connected ? result.error : null)}
      onOpen={() => invoke('show_main_window_cmd')}
      onQuit={() => invoke('quit_app_cmd')}
      actions={
        <>
          <MiniActions>
            <button
              type="button"
              className="button"
              disabled={
                busy ||
                !status ||
                !replayOn ||
                !!status.replay_pause ||
                status.saving_replay === true
              }
              onClick={() => void run(() => triggerSaveReplay())}
            >
              <Save size={13} />
              <span>{status?.saving_replay ? 'Saving…' : 'Save Replay'}</span>
            </button>
            <button
              type="button"
              className="button"
              disabled={busy || !status}
              onClick={() => void run(() => setReplayEnabled(!replayOn))}
            >
              {replayOn ? <Pause size={13} /> : <Play size={13} />}
              <span>{replayOn ? 'Replay Off' : 'Replay On'}</span>
            </button>
          </MiniActions>
          <MiniActions>
            <button
              type="button"
              className="button"
              disabled={
                busy ||
                !status ||
                status.recording_transition ||
                (!recording && (permBlocked || !!status.replay_pause))
              }
              onClick={() => void run(() => toggleRecording(!recording))}
            >
              {recording ? <Square size={13} /> : <Circle size={13} />}
              <span>
                {recording
                  ? 'Stop & Save · ' + formatClock((status?.recording_secs ?? 0) * 1000)
                  : status?.recording_transition
                    ? 'Please wait…'
                    : 'Start recording'}
              </span>
            </button>
          </MiniActions>
        </>
      }
    >
      <MiniRow label="Recorder">
        {!status
          ? 'Not running'
          : permBlocked
            ? 'Needs permission'
            : status.health?.capture_retrying
              ? 'Retrying capture'
              : status.state === 'buffering' && buffer && buffer.buffered_secs < buffer.target_secs
                ? 'Filling'
                : status.health?.display_missing
                  ? 'Waiting for display'
                  : stateText(status.state)}
      </MiniRow>
      <MiniRow label="Replay buffer">
        {!status
          ? '—'
          : permBlocked
            ? 'Needs Screen Recording'
            : replayOn && buffer
              ? `${formatClock(1000 * Math.floor(buffer.buffered_secs))} of ${formatClock(1000 * buffer.target_secs)}`
              : 'Off'}
      </MiniRow>
      {status?.facecam && status.facecam.state !== 'off' && (
        <MiniRow label="Facecam">
          {status.facecam.state === 'live'
            ? 'Camera on'
            : status.facecam.state === 'starting'
              ? 'Starting…'
              : status.facecam.state === 'stopping'
                ? 'Stopping…'
                : 'Unavailable'}
        </MiniRow>
      )}
      <MiniRow label="Game">{status?.active_game || 'None'}</MiniRow>
      <MiniRow label="Saved this session">{(status?.clips_saved ?? 0).toLocaleString()}</MiniRow>
      {notice && <div className="mini-view-row">{notice}</div>}
    </MiniView>
  );
};
