import React, { useEffect, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import { AlertTriangle, Download, ExternalLink, FolderOpen, Save, Shield, Upload } from 'lucide-react';
import { displayHotkey } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { AppConfig } from '../types/ipc';

const INPUT_MONITORING_SETTINGS_URL =
  'x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent';

const RESOLUTIONS: Array<{ id: string; label: string; size?: [number, number] }> = [
  { id: 'native', label: 'Match my screen (up to 4K)' },
  { id: '2160', label: '4K (2160p)', size: [3840, 2160] },
  { id: '1440', label: '1440p', size: [2560, 1440] },
  { id: '1080', label: '1080p', size: [1920, 1080] },
  { id: '720', label: '720p', size: [1280, 720] },
];

const QUALITIES: Array<{ cqp: number; label: string }> = [
  { cqp: 16, label: 'Best' },
  { cqp: 20, label: 'High (recommended)' },
  { cqp: 24, label: 'Medium' },
  { cqp: 28, label: 'Low' },
];

function resolutionId(cfg: AppConfig): string {
  if (!cfg.recording.gpu_downscale) return 'native';
  const match = RESOLUTIONS.find(
    (r) => r.size && r.size[0] === cfg.recording.width && r.size[1] === cfg.recording.height,
  );
  return match ? match.id : 'custom';
}
import { UpdateCard } from './UpdateCard';

export const SettingsView: React.FC = () => {
  const { appInfo, config, audioDevices, macPermissions, saveConfig, importConfig, pushToast } =
    useStudioStore();
  const hasBluetoothHfp = audioDevices.some((d) => d.is_bluetooth_hfp);
  const [draft, setDraft] = useState<AppConfig | null>(config);
  const [numDrafts, setNumDrafts] = useState({
    duration_secs: String(config?.buffer.duration_secs ?? 120),
    ram_cap_mb: String(config?.buffer.ram_cap_mb ?? 2048),
  });
  const [portableJson, setPortableJson] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    setDraft(config);
    if (config) {
      setNumDrafts({
        duration_secs: String(config.buffer.duration_secs),
        ram_cap_mb: String(config.buffer.ram_cap_mb),
      });
    }
  }, [config]);

  const clampInt = (raw: string, min: number, max: number, fallback: number): number => {
    const trimmed = raw.trim();
    if (trimmed === '') return fallback;
    const n = Math.trunc(Number(trimmed));
    if (!Number.isFinite(n)) return fallback;
    return Math.max(min, Math.min(max, n));
  };

  const handleSave = async () => {
    if (!draft || saving) return;
    const duration_secs = clampInt(numDrafts.duration_secs, 5, 3600, draft.buffer.duration_secs);
    const ram_cap_mb = clampInt(numDrafts.ram_cap_mb, 64, 32768, draft.buffer.ram_cap_mb);
    const normalized: AppConfig = {
      ...draft,
      buffer: { ...draft.buffer, duration_secs, ram_cap_mb },
    };
    setDraft(normalized);
    setNumDrafts({
      duration_secs: String(duration_secs),
      ram_cap_mb: String(ram_cap_mb),
    });
    setSaving(true);
    try {
      await saveConfig(normalized);
    } finally {
      setSaving(false);
    }
  };

  const handlePickOutputDir = async () => {
    if (!draft || !api.isTauriRuntime()) return;
    try {
      const chosen = await api.pickFolder('Choose clips folder');
      if (chosen) {
        setDraft((prev) => (prev ? { ...prev, output_dir: chosen } : prev));
      }
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleExportPortable = async () => {
    if (!api.isTauriRuntime()) return;
    try {
      const json = await api.exportPortableConfig();
      setPortableJson(json);
      pushToast('success', 'Backup text is below. Copy it somewhere safe.');
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleImportPortable = async () => {
    if (!portableJson.trim() || !api.isTauriRuntime() || saving) return;
    setSaving(true);
    try {
      await importConfig(portableJson);
      pushToast(
        'success',
        'Settings restored.',
      );
    } catch (err) {
      pushToast('error', `Couldn't restore: ${String(err)}`);
    } finally {
      setSaving(false);
    }
  };

  const isMac = appInfo?.platform === 'mac_os';
  const unsaved =
    !!draft &&
    !!config &&
    (JSON.stringify(draft) !== JSON.stringify(config) ||
      numDrafts.duration_secs !== String(config.buffer.duration_secs));
  const resId = draft ? resolutionId(draft) : 'native';
  const fpsOptions = Array.from(new Set([30, 60, 120, 144, draft?.recording.fps ?? 60])).sort(
    (a, b) => a - b,
  );

  const openMacSetting = (url: string) => {
    if (!api.isTauriRuntime()) return;
    void openShellUrl(url).catch((err) => pushToast('error', String(err)));
  };

  return (
    <div className="settings-view">
      <div className="view-header">
        <div>
          <h2>Settings</h2>
          <div className="view-subtitle">
            {unsaved ? 'Unsaved changes' : 'All changes saved'}
          </div>
        </div>
        {draft && (
          <div className="view-actions">
            <button
              type="button"
              className="button button-primary"
              disabled={saving || !unsaved}
              onClick={() => void handleSave()}
            >
              <Save size={14} /> {saving ? 'Saving…' : unsaved ? 'Save Changes' : 'Saved'}
            </button>
          </div>
        )}
      </div>

      {/* Only shown when a bundled tool is missing */}
      {appInfo && (!appInfo.ffmpeg_available || !appInfo.ffprobe_available) && (
      <div className="card" style={{ marginBottom: 14 }}>
        <div className="card-body row-between">
          <div className="stack" style={{ gap: 2 }}>
            <strong>Video tools are missing</strong>
            <span className="muted">
              Reinstall TruongClips to fix exports and trimming.
            </span>
          </div>
          <div className="row" style={{ gap: 6 }}>
            <span className={`badge ${appInfo?.ffmpeg_available ? 'badge-ok' : 'badge-warn'}`}>
              ffmpeg: {appInfo?.ffmpeg_available ? 'OK' : 'Missing'}
            </span>
            <span className={`badge ${appInfo?.ffprobe_available ? 'badge-ok' : 'badge-warn'}`}>
              ffprobe: {appInfo?.ffprobe_available ? 'OK' : 'Missing'}
            </span>
          </div>
        </div>
      </div>
      )}

      {/* macOS Ad-Hoc TCC Permissions Health */}
      {macPermissions && macPermissions.screen_recording !== 'not_applicable' && (
        <>
          <div className="section-title">Mac Permissions</div>
          <div className="card">
            <div className="folder-row">
              <div className="stack">
                <strong>Screen Recording</strong>
                <span className="muted">For video</span>
              </div>
              <button
                type="button"
                className="button"
                onClick={() => openMacSetting(macPermissions.screen_settings_url)}
              >
                <ExternalLink size={13} /> Open Settings
              </button>
            </div>
            <div className="folder-row">
              <div className="stack">
                <strong>System Audio Recording</strong>
                <span className="muted">For game sound</span>
              </div>
              <button
                type="button"
                className="button"
                onClick={() => openMacSetting(macPermissions.audio_settings_url)}
              >
                <ExternalLink size={13} /> Open Settings
              </button>
            </div>
            <div className="folder-row">
              <div className="stack">
                <strong>Microphone</strong>
                <span className="muted">For your voice</span>
              </div>
              <button
                type="button"
                className="button"
                onClick={() => openMacSetting(macPermissions.mic_settings_url)}
              >
                <ExternalLink size={13} /> Open Settings
              </button>
            </div>
            <div className="folder-row">
              <div className="stack">
                <strong>Input Monitoring</strong>
                <span className="muted">For hotkeys</span>
              </div>
              <button
                type="button"
                className="button"
                onClick={() => openMacSetting(INPUT_MONITORING_SETTINGS_URL)}
              >
                <ExternalLink size={13} /> Open Settings
              </button>
            </div>
          </div>
        </>
      )}

      <div className="section-title">Recording</div>
      <div className="card">
        <div className="card-body stack-md">
          <div className="grid-2">
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Size</span>
              <select
                className="text-input"
                disabled={!draft}
                value={resId}
                onChange={(e) => {
                  if (!draft) return;
                  const pick = RESOLUTIONS.find((r) => r.id === e.target.value);
                  if (!pick) return;
                  setDraft({
                    ...draft,
                    recording: pick.size
                      ? {
                          ...draft.recording,
                          gpu_downscale: true,
                          width: pick.size[0],
                          height: pick.size[1],
                        }
                      : { ...draft.recording, gpu_downscale: false },
                  });
                }}
              >
                {RESOLUTIONS.map((r) => (
                  <option key={r.id} value={r.id}>
                    {r.label}
                  </option>
                ))}
                {resId === 'custom' && draft && (
                  <option value="custom">
                    {draft.recording.width}×{draft.recording.height}
                  </option>
                )}
              </select>
            </label>
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Frame rate</span>
              <select
                className="text-input"
                disabled={!draft}
                value={draft?.recording.fps ?? 60}
                onChange={(e) =>
                  draft &&
                  setDraft({
                    ...draft,
                    recording: { ...draft.recording, fps: Number(e.target.value) },
                  })
                }
              >
                {fpsOptions.map((f) => (
                  <option key={f} value={f}>
                    {f} fps
                  </option>
                ))}
              </select>
            </label>
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Quality</span>
              <select
                className="text-input"
                disabled={!draft}
                value={draft?.recording.cqp ?? 20}
                onChange={(e) =>
                  draft &&
                  setDraft({
                    ...draft,
                    recording: { ...draft.recording, cqp: Number(e.target.value) },
                  })
                }
              >
                {QUALITIES.map((q) => (
                  <option key={q.cqp} value={q.cqp}>
                    {q.label}
                  </option>
                ))}
                {draft && !QUALITIES.some((q) => q.cqp === draft.recording.cqp) && (
                  <option value={draft.recording.cqp}>Custom ({draft.recording.cqp})</option>
                )}
              </select>
            </label>
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Replay length (sec)</span>
              <input
                type="number"
                step={1}
                min={5}
                max={3600}
                disabled={!draft}
                className="text-input"
                value={numDrafts.duration_secs}
                onChange={(e) => {
                  const raw = e.target.value;
                  setNumDrafts((prev) => ({ ...prev, duration_secs: raw }));
                  if (/^\d+$/.test(raw.trim())) {
                    const n = Math.trunc(Number(raw));
                    if (draft && n >= 5 && n <= 3600) {
                      setDraft({ ...draft, buffer: { ...draft.buffer, duration_secs: n } });
                    }
                  }
                }}
                onBlur={(e) => {
                  if (!draft) return;
                  const val = clampInt(e.target.value, 5, 3600, draft.buffer.duration_secs);
                  setNumDrafts((prev) => ({ ...prev, duration_secs: String(val) }));
                  setDraft({ ...draft, buffer: { ...draft.buffer, duration_secs: val } });
                }}
              />
            </label>
          </div>
          <div className="muted" style={{ fontSize: 12 }}>
            Higher quality and size make bigger files. Changing them restarts the replay.
          </div>
          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Start when I log in</div>
              <div className="toggle-description">
                Runs in the background, {draft?.daemon.startup_delay_secs ?? 20}s after login
              </div>
            </div>
            <input
              type="checkbox"
              className="toggle-switch"
              disabled={!draft}
              checked={draft?.daemon.autostart ?? false}
              onChange={(e) =>
                draft &&
                setDraft({
                  ...draft,
                  daemon: { ...draft.daemon, autostart: e.target.checked },
                })
              }
            />
          </label>

          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Limit mic volume</div>
              <div className="toggle-description">
                Stops shouts from distorting
              </div>
            </div>
            <input
              type="checkbox"
              className="toggle-switch"
              disabled={!draft}
              checked={draft?.audio.mic_soft_limiter ?? true}
              onChange={(e) =>
                draft &&
                setDraft({
                  ...draft,
                  audio: { ...draft.audio, mic_soft_limiter: e.target.checked },
                })
              }
            />
          </label>

          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Pause on private windows</div>
              <div className="toggle-description">
                Pauses on the lock screen and password managers
              </div>
            </div>
            <input
              type="checkbox"
              className="toggle-switch"
              disabled={!draft}
              checked={draft?.daemon.sensitive_window_auto_pause ?? true}
              onChange={(e) =>
                draft &&
                setDraft({
                  ...draft,
                  daemon: { ...draft.daemon, sensitive_window_auto_pause: e.target.checked },
                })
              }
            />
          </label>
        </div>
      </div>

      <div className="section-title">Saving</div>
      <div className="card">
        <div className="folder-row">
          <div className="stack">
            <strong>Clips folder</strong>
            <span className="mono muted">
              {draft?.output_dir ?? 'Videos/TruongClips'}
            </span>
          </div>
          <button
            type="button"
            className="button"
            disabled={!draft}
            onClick={() => void handlePickOutputDir()}
          >
            <FolderOpen size={13} /> Choose Folder
          </button>
        </div>
        <div className="card-body stack-md">
          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Folder per game</div>
              <div className="toggle-description">
                Like Valorant or Desktop
              </div>
            </div>
            <input
              type="checkbox"
              className="toggle-switch"
              disabled={!draft}
              checked={draft?.nvidia_folder_structure ?? true}
              onChange={(e) =>
                draft && setDraft({ ...draft, nvidia_folder_structure: e.target.checked })
              }
            />
          </label>
          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span>File name ({`{game} {date} {time} {ms} {tag}`})</span>
            <input
              type="text"
              className="text-input mono"
              disabled={!draft}
              value={draft?.naming_template ?? '{game} {date} - {time}.{ms}.DVR.mp4'}
              onChange={(e) =>
                draft && setDraft({ ...draft, naming_template: e.target.value })
              }
            />
          </label>
        </div>
      </div>

      <VoiceSettings draft={draft} setDraft={setDraft} saved={config} />

      <div className="section-title">Hotkeys</div>
      <div className="card">
        <div className="folder-row">
          <span>Save replay</span>
          <span className="badge mono">{displayHotkey(draft?.hotkeys.save_replay ?? 'Alt+F10', isMac)}</span>
        </div>
        <div className="folder-row">
          <span>Start or stop recording</span>
          <span className="badge mono">{displayHotkey(draft?.hotkeys.toggle_recording ?? 'Alt+F9', isMac)}</span>
        </div>
        <div className="folder-row">
          <span>Bookmark this moment</span>
          <span className="badge mono">{displayHotkey(draft?.hotkeys.drop_bookmark ?? 'Alt+F8', isMac)}</span>
        </div>
        <div className="folder-row">
          <span>Mute or unmute mic</span>
          <span className="badge mono">{displayHotkey(draft?.hotkeys.toggle_privacy_mode ?? 'Alt+Shift+M', isMac)}</span>
        </div>
        {appInfo?.platform === 'mac_os' && (
          <div className="card-body muted" style={{ fontSize: 12 }}>
            Allow Input Monitoring when macOS asks. On a laptop, hold Fn for F-keys.
          </div>
        )}
      </div>

      {hasBluetoothHfp && (
        <div className="warn-banner" style={{ marginTop: 14 }}>
          <span className="row" style={{ gap: 6 }}>
            <AlertTriangle size={14} /> Recording a Bluetooth headset mic makes game sound worse.
            A wired or USB mic avoids this.
          </span>
        </div>
      )}

      <div className="section-title">Back Up and Restore</div>
      <details className="card">
        <summary className="card-body" style={{ cursor: 'pointer' }}>
          Copy settings to another computer
        </summary>
        <div className="card-body stack-md">
          <div className="row" style={{ gap: 8 }}>
            <button type="button" className="button" onClick={() => void handleExportPortable()}>
              <Download size={13} /> Show Backup Text
            </button>
            <button
              type="button"
              className="button"
              disabled={!portableJson.trim() || saving}
              onClick={() => void handleImportPortable()}
            >
              <Upload size={13} /> Restore from Text
            </button>
          </div>
          <textarea
            aria-label="Portable configuration JSON"
            className="text-input mono"
            rows={4}
            placeholder="Paste a backup here to restore it"
            value={portableJson}
            onChange={(e) => setPortableJson(e.target.value)}
          />
          <div className="muted" style={{ fontSize: 12 }}>
            Keeps this computer&apos;s clips folder and login setting.
          </div>
        </div>
      </details>

      <div className="section-title">About</div>
      <div className="card" style={{ marginBottom: 10 }}>
        <div className="card-body row" style={{ gap: 10 }}>
          <Shield size={16} />
          <span className="muted">
            Safe with anti-cheat. TruongClips records the screen and never touches the game.
          </span>
        </div>
      </div>
      <UpdateCard
        appName={appInfo?.name ?? 'TruongClips'}
        currentVersion={appInfo?.version ?? '0.1.0'}
        releasesUrl={appInfo?.releases_url ?? 'https://github.com/iant4093/TruongClips/releases'}
        onError={(err, ctx) => pushToast('error', `${ctx}: ${String(err)}`)}
      />
    </div>
  );
};

const VOICE_MODEL_IDS = ['tiny.en', 'base.en', 'tiny', 'base'];

const VoiceSettings: React.FC<{
  draft: AppConfig | null;
  setDraft: React.Dispatch<React.SetStateAction<AppConfig | null>>;
  saved: AppConfig | null;
}> = ({ draft, setDraft, saved }) => {
  const { whisperModels, daemonStatus, daemonConnected, refreshWhisperModels, refreshDaemon, pushToast } =
    useStudioStore();
  const [downloading, setDownloading] = useState<string | null>(null);

  const installed = VOICE_MODEL_IDS.some(
    (id) => whisperModels.find((m) => m.id === id)?.installed,
  );
  const tiny = whisperModels.find((m) => m.id === 'tiny.en');

  useEffect(() => {
    if (!api.isTauriRuntime()) return;
    let active = true;
    let unlisten: (() => void) | undefined;
    void listen<{ model_id: string; downloaded: number; total: number | null }>(
      'whisper-download-progress',
      (ev) => {
        if (!active || ev.payload.model_id !== 'tiny.en') return;
        if (ev.payload.total && ev.payload.total > 0) {
          setDownloading(
            `${Math.min(100, Math.round((ev.payload.downloaded / ev.payload.total) * 100))}%`,
          );
        }
      },
    )
      .then((fn) => {
        if (!active) fn();
        else unlisten = fn;
      })
      .catch(() => {});
    return () => {
      active = false;
      unlisten?.();
    };
  }, []);

  const handleDownload = async () => {
    if (downloading !== null) return;
    setDownloading('0%');
    try {
      await api.downloadWhisperModel('tiny.en');
      await refreshWhisperModels();
      await refreshDaemon();
      pushToast('success', 'Voice model downloaded.');
    } catch (err) {
      pushToast('error', `Download failed: ${String(err)}`);
    } finally {
      setDownloading(null);
    }
  };

  const enabled = draft?.ai.wake_word_enabled ?? false;
  const changedNotSaved =
    !!draft &&
    !!saved &&
    (draft.ai.wake_word_enabled !== saved.ai.wake_word_enabled ||
      draft.ai.wake_word_phrase !== saved.ai.wake_word_phrase);

  let status: string | null = null;
  if (enabled) {
    if (changedNotSaved) status = 'Save to turn this on.';
    else if (!daemonConnected) status = 'Not listening: the recorder is off.';
    else status = daemonStatus?.voice_trigger ?? null;
  }

  return (
    <>
      <div className="section-title">Voice</div>
      <div className="card">
        <div className="card-body stack-md">
          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Save a replay when I say</div>
              <div className="toggle-description">
                Only while recording and unmuted. Stays on this computer.
              </div>
            </div>
            <input
              type="checkbox"
              className="toggle-switch"
              disabled={!draft}
              checked={enabled}
              onChange={(e) =>
                draft &&
                setDraft({ ...draft, ai: { ...draft.ai, wake_word_enabled: e.target.checked } })
              }
            />
          </label>
          <label className="settings-field" style={{ marginBottom: 0 }}>
            <span>Phrase</span>
            <input
              type="text"
              className="text-input"
              disabled={!draft || !enabled}
              maxLength={64}
              placeholder="Clip that"
              value={draft?.ai.wake_word_phrase ?? 'Clip that'}
              onChange={(e) =>
                draft && setDraft({ ...draft, ai: { ...draft.ai, wake_word_phrase: e.target.value } })
              }
            />
          </label>
          {!installed && (
            <div className="row-between" style={{ gap: 10 }}>
              <span className="muted" style={{ fontSize: 12 }}>
                Needs a voice model{tiny ? ` (${tiny.size_mb} MB)` : ''}
              </span>
              <button
                type="button"
                className="button"
                disabled={downloading !== null || !api.isTauriRuntime()}
                onClick={() => void handleDownload()}
              >
                <Download size={13} /> {downloading ? `Downloading ${downloading}` : 'Download'}
              </button>
            </div>
          )}
          {status && (
            <div className="muted" style={{ fontSize: 12 }}>
              {status}
            </div>
          )}
        </div>
      </div>
    </>
  );
};
