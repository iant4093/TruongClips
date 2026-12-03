import React, { useEffect, useState } from 'react';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import { AlertTriangle, Download, ExternalLink, FolderOpen, Save, Shield, Upload } from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { AppConfig, BufferMode } from '../types/ipc';
import { UpdateCard } from './UpdateCard';

export const SettingsView: React.FC = () => {
  const { appInfo, config, audioDevices, macPermissions, saveConfig, importConfig, pushToast } =
    useStudioStore();
  const hasBluetoothHfp = audioDevices.some((d) => d.is_bluetooth_hfp);
  const [draft, setDraft] = useState<AppConfig | null>(config);
  const [numDrafts, setNumDrafts] = useState({
    duration_secs: String(config?.buffer.duration_secs ?? 120),
    ram_cap_mb: String(config?.buffer.ram_cap_mb ?? 2048),
    cqp: String(config?.recording.cqp ?? 22),
  });
  const [portableJson, setPortableJson] = useState('');
  const [saving, setSaving] = useState(false);

  useEffect(() => {
    setDraft(config);
    if (config) {
      setNumDrafts({
        duration_secs: String(config.buffer.duration_secs),
        ram_cap_mb: String(config.buffer.ram_cap_mb),
        cqp: String(config.recording.cqp),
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
    const ram_cap_mb = clampInt(numDrafts.ram_cap_mb, 256, 32768, draft.buffer.ram_cap_mb);
    const cqp = clampInt(numDrafts.cqp, 0, 51, draft.recording.cqp);
    const normalized: AppConfig = {
      ...draft,
      buffer: { ...draft.buffer, duration_secs, ram_cap_mb },
      recording: { ...draft.recording, cqp },
    };
    setDraft(normalized);
    setNumDrafts({
      duration_secs: String(duration_secs),
      ram_cap_mb: String(ram_cap_mb),
      cqp: String(cqp),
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
    const chosen = await api.pickFolder('Select Clips Output Directory');
    if (chosen) {
      setDraft((prev) => (prev ? { ...prev, output_dir: chosen } : prev));
    }
  };

  const handleExportPortable = async () => {
    if (!api.isTauriRuntime()) return;
    try {
      const json = await api.exportPortableConfig();
      setPortableJson(json);
      pushToast('success', 'Exported portable configuration JSON below.');
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleImportPortable = async () => {
    if (!portableJson.trim() || !api.isTauriRuntime()) return;
    try {
      const imported = await importConfig(portableJson);
      setDraft(imported);
      setNumDrafts({
        duration_secs: String(imported.buffer.duration_secs),
        ram_cap_mb: String(imported.buffer.ram_cap_mb),
        cqp: String(imported.recording.cqp),
      });
      pushToast(
        'success',
        'Imported portable configuration (clips folder and login autostart preserved; monitor pinning reset to auto-follow).',
      );
    } catch (err) {
      pushToast('error', `Invalid config JSON: ${String(err)}`);
    }
  };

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
            Portable configuration, capture pipeline, hotkeys, offline AI, and signed updates
          </div>
        </div>
        {draft && (
          <div className="view-actions">
            <button
              type="button"
              className="button button-primary"
              disabled={saving}
              onClick={() => void handleSave()}
            >
              <Save size={14} /> {saving ? 'Saving…' : 'Save & Sync Daemon'}
            </button>
          </div>
        )}
      </div>

      {/* Sidecar Diagnostics */}
      <div className="card" style={{ marginBottom: 14 }}>
        <div className="card-body row-between">
          <div className="stack" style={{ gap: 2 }}>
            <strong>Bundled Media Runtime</strong>
            <span className="muted">
              FFmpeg / FFprobe sidecar status for exports, waveforms, and Smart Cut
            </span>
          </div>
          <div className="row" style={{ gap: 6 }}>
            <span className={`badge ${appInfo?.ffmpeg_available ? 'badge-ok' : 'badge-warn'}`}>
              ffmpeg: {appInfo?.ffmpeg_available ? 'Ready' : 'Not Staged'}
            </span>
            <span className={`badge ${appInfo?.ffprobe_available ? 'badge-ok' : 'badge-warn'}`}>
              ffprobe: {appInfo?.ffprobe_available ? 'Ready' : 'Not Staged'}
            </span>
            <span className={`badge ${appInfo?.whisper_available ? 'badge-ok' : 'badge-info'}`}>
              whisper-cli: {appInfo?.whisper_available ? 'Ready' : 'Optional'}
            </span>
          </div>
        </div>
      </div>

      {/* macOS Ad-Hoc TCC Permissions Health */}
      {macPermissions && macPermissions.screen_recording !== 'not_applicable' && (
        <>
          <div className="section-title">macOS Screen &amp; Audio Permissions (TCC)</div>
          <div className="card">
            <div className="folder-row">
              <div className="stack">
                <strong>Screen Recording (ScreenCaptureKit)</strong>
                <span className="muted">Required for zero-copy macOS video capture</span>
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
                <strong>System Audio Recording (Core Audio Process Taps)</strong>
                <span className="muted">Required for per-app audio splitting on macOS 14.2+</span>
              </div>
              <button
                type="button"
                className="button"
                onClick={() => openMacSetting(macPermissions.audio_settings_url)}
              >
                <ExternalLink size={13} /> Open Settings
              </button>
            </div>
          </div>
        </>
      )}

      <div className="section-title">Storage &amp; Naming</div>
      <div className="card">
        <div className="folder-row">
          <div className="stack">
            <strong>Clips Directory</strong>
            <span className="mono muted">
              {draft?.output_dir ?? 'Default Videos/TruongClips'}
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
              <div>NVIDIA ShadowPlay Subfolders</div>
              <div className="toggle-description">
                Organize saved clips into per-game subfolders (e.g. Valorant/, Desktop/)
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
            <span>Naming Template ({`{game}, {date}, {time}, {ms}, {tag}`})</span>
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

      <div className="section-title">Capture &amp; Ring Buffer</div>
      <div className="card">
        <div className="card-body stack-md">
          <div className="row-between">
            <div>
              <div style={{ fontWeight: 500 }}>Replay Buffer Mode</div>
              <div className="muted">
                RAM-Only avoids SSD wear; Crash-Safe Disk supports multi-hour lookbacks
              </div>
            </div>
            <div className="segmented-control">
              {(
                [
                  ['ram_only', 'RAM-Only'],
                  ['crash_safe_disk', 'Crash-Safe Disk'],
                ] as Array<[BufferMode, string]>
              ).map(([mode, label]) => (
                <button
                  key={mode}
                  type="button"
                  className="button"
                  disabled={!draft}
                  aria-pressed={(draft?.buffer.mode ?? 'ram_only') === mode}
                  onClick={() =>
                    draft && setDraft({ ...draft, buffer: { ...draft.buffer, mode } })
                  }
                >
                  {label}
                </button>
              ))}
            </div>
          </div>

          <div className="grid-3">
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>Replay Duration (sec)</span>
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
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>RAM Cap (MB)</span>
              <input
                type="number"
                step={1}
                min={256}
                max={32768}
                disabled={!draft}
                className="text-input"
                value={numDrafts.ram_cap_mb}
                onChange={(e) => {
                  const raw = e.target.value;
                  setNumDrafts((prev) => ({ ...prev, ram_cap_mb: raw }));
                  if (/^\d+$/.test(raw.trim())) {
                    const n = Math.trunc(Number(raw));
                    if (draft && n >= 256 && n <= 32768) {
                      setDraft({ ...draft, buffer: { ...draft.buffer, ram_cap_mb: n } });
                    }
                  }
                }}
                onBlur={(e) => {
                  if (!draft) return;
                  const val = clampInt(e.target.value, 256, 32768, draft.buffer.ram_cap_mb);
                  setNumDrafts((prev) => ({ ...prev, ram_cap_mb: String(val) }));
                  setDraft({ ...draft, buffer: { ...draft.buffer, ram_cap_mb: val } });
                }}
              />
            </label>
            <label className="settings-field" style={{ marginBottom: 0 }}>
              <span>CQP Quality (lower = sharper)</span>
              <input
                type="number"
                step={1}
                min={0}
                max={51}
                disabled={!draft}
                className="text-input"
                value={numDrafts.cqp}
                onChange={(e) => {
                  const raw = e.target.value;
                  setNumDrafts((prev) => ({ ...prev, cqp: raw }));
                  if (/^\d+$/.test(raw.trim())) {
                    const n = Math.trunc(Number(raw));
                    if (draft && n >= 0 && n <= 51) {
                      setDraft({ ...draft, recording: { ...draft.recording, cqp: n } });
                    }
                  }
                }}
                onBlur={(e) => {
                  if (!draft) return;
                  const val = clampInt(e.target.value, 0, 51, draft.recording.cqp);
                  setNumDrafts((prev) => ({ ...prev, cqp: String(val) }));
                  setDraft({ ...draft, recording: { ...draft.recording, cqp: val } });
                }}
              />
            </label>
          </div>

          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Start Headless Daemon on Login</div>
              <div className="toggle-description">
                Launches only the lightweight background recorder with a {draft?.daemon.startup_delay_secs ?? 20}s delay for USB/Bluetooth audio init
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
              <div>Built-In Mic Soft Limiter</div>
              <div className="toggle-description">
                Prevents loud voice spikes from clipping past -0.5 dBFS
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
              <div>Sensitive-Window Auto-Pause</div>
              <div className="toggle-description">
                Automatically pauses capture on lock screen, 1Password, Bitwarden, and KeePassXC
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

      <div className="section-title">Default Hotkeys</div>
      <div className="card">
        <div className="folder-row">
          <span>Save Instant Replay</span>
          <span className="badge mono">{draft?.hotkeys.save_replay ?? 'Alt+F10'}</span>
        </div>
        <div className="folder-row">
          <span>Toggle Full-Session Recording</span>
          <span className="badge mono">{draft?.hotkeys.toggle_recording ?? 'Alt+F9'}</span>
        </div>
        <div className="folder-row">
          <span>Drop Timestamp Bookmark</span>
          <span className="badge mono">{draft?.hotkeys.drop_bookmark ?? 'Alt+F8'}</span>
        </div>
        <div className="folder-row">
          <span>Audio-Only Privacy Mode</span>
          <span className="badge mono">{draft?.hotkeys.toggle_privacy_mode ?? 'Alt+Shift+M'}</span>
        </div>
        {appInfo?.platform === 'mac_os' && (
          <div className="card-body muted" style={{ fontSize: 12 }}>
            OS-wide global hotkeys are currently supported on Windows. On macOS, trigger Save
            Replay and Recording from the Studio UI.
          </div>
        )}
      </div>

      <div className="section-title">Offline AI &amp; Voice Trigger</div>
      <div className="card">
        <div className="card-body stack-md">
          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Offline Voice-Activated Clipping (&ldquo;Clip that&rdquo;) — Experimental</div>
              <div className="toggle-description">
                Opt-in preference saved for offline voice-trigger support. Note: keeping a Bluetooth
                headset mic open forces low-bitrate HFP call mode.
              </div>
            </div>
            <input
              type="checkbox"
              className="toggle-switch"
              disabled={!draft}
              checked={draft?.ai.wake_word_enabled ?? false}
              onChange={(e) =>
                draft &&
                setDraft({
                  ...draft,
                  ai: { ...draft.ai, wake_word_enabled: e.target.checked },
                })
              }
            />
          </label>
          {(draft?.ai.wake_word_enabled || hasBluetoothHfp) && (
            <div className="warn-banner" style={{ marginBottom: 0 }}>
              <span className="row" style={{ gap: 6 }}>
                <AlertTriangle size={14} />{' '}
                {hasBluetoothHfp
                  ? 'Bluetooth HFP microphone detected — avoid keeping it open continuously to preserve A2DP game audio quality.'
                  : 'Recommended only with wired/USB microphones (avoid Bluetooth HFP headsets).'}
              </span>
            </div>
          )}
        </div>
      </div>

      <div className="section-title">Portable Config Backup &amp; Restore</div>
      <div className="card">
        <div className="card-body stack-md">
          <div className="row" style={{ gap: 8 }}>
            <button type="button" className="button" onClick={() => void handleExportPortable()}>
              <Download size={13} /> Export Config JSON
            </button>
            <button
              type="button"
              className="button"
              disabled={!portableJson.trim()}
              onClick={() => void handleImportPortable()}
            >
              <Upload size={13} /> Import Config JSON
            </button>
          </div>
          <textarea
            aria-label="Portable configuration JSON"
            className="text-input mono"
            rows={4}
            placeholder="Exported portable JSON appears here, or paste a backup JSON to restore…"
            value={portableJson}
            onChange={(e) => setPortableJson(e.target.value)}
          />
          <div className="muted" style={{ fontSize: 12 }}>
            Machine-local clips folder and login autostart are preserved automatically when
            importing a portable config; monitor pinning resets to auto-follow.
          </div>
        </div>
      </div>

      <div className="section-title">Anti-Cheat &amp; Privacy</div>
      <div className="card">
        <div className="card-body row" style={{ gap: 10 }}>
          <Shield size={16} />
          <span className="muted">
            Strictly user-mode OS capture (WGC/DXGI &amp; ScreenCaptureKit) and process audio
            loopback. Zero DLL injection, zero hooking, zero overlays.
          </span>
        </div>
      </div>

      <div className="section-title">Updates</div>
      <UpdateCard
        appName={appInfo?.name ?? 'TruongClips'}
        currentVersion={appInfo?.version ?? '0.1.0'}
        releasesUrl={appInfo?.releases_url ?? 'https://github.com/iant4093/TruongClips/releases'}
        onError={(err, ctx) => pushToast('error', `${ctx}: ${String(err)}`)}
      />
    </div>
  );
};
