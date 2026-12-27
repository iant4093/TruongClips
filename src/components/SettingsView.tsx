import { CameraSettings } from './CameraSettings';
import { CommandSettings, bindings, commandConflict } from './CommandSettings';
import React, { useEffect, useRef, useState } from 'react';
import { listen } from '@tauri-apps/api/event';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import {
  AlertTriangle,
  Download,
  ExternalLink,
  FolderOpen,
  RotateCcw,
  Save,
  Shield,
  Upload,
} from 'lucide-react';
import { displayHotkey, formatBytes } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { AppConfig } from '../types/ipc';
import { UpdateSettingsCard } from './UpdateSettingsCard';
import { Dropdown } from './Dropdown';
import { RelinkModal } from './RelinkModal';
import { ThemePicker } from '../theme/ThemePicker';
import { AboutCard } from './AboutCard';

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

type HdrMode = 'auto_sdr' | 'hdr' | 'off';

const HDR_MODES: Array<[HdrMode, string]> = [
  ['off', 'Off (fastest)'],
  ['auto_sdr', 'Convert HDR to SDR'],
  ['hdr', 'Record in HDR (10-bit)'],
];

const REPLAY_PRESETS: Array<[number, string]> = [
  [30, '30 seconds'],
  [60, '1 minute'],
  [120, '2 minutes'],
  [180, '3 minutes'],
  [300, '5 minutes'],
  [600, '10 minutes'],
  [900, '15 minutes'],
  [1800, '30 minutes'],
];

const CACHE_SIZE_PRESETS: Array<[number, string]> = [
  [1024, '1 GB'],
  [2048, '2 GB'],
  [4096, '4 GB (default)'],
  [8192, '8 GB'],
  [16384, '16 GB'],
  [32768, '32 GB'],
  [0, 'Unlimited (by replay length)'],
];

type HotkeyField = Exclude<keyof AppConfig['hotkeys'], 'commands' | 'undo_seconds'>;

const HOTKEY_ROWS: Array<{ field: HotkeyField; label: string }> = [
  { field: 'save_replay', label: 'Save replay' },
  { field: 'toggle_recording', label: 'Start or stop recording' },
  { field: 'drop_bookmark', label: 'Bookmark this moment' },
  { field: 'toggle_privacy_mode', label: 'Mute or unmute mic' },
];

function defaultHotkeys(isMac: boolean): AppConfig['hotkeys'] {
  return isMac
    ? {
        save_replay: 'Cmd+Shift+F10',
        toggle_recording: 'Cmd+Shift+F9',
        drop_bookmark: 'Cmd+Shift+F8',
        toggle_privacy_mode: 'Cmd+Shift+M',
      }
    : {
        save_replay: 'Alt+F10',
        toggle_recording: 'Alt+F9',
        drop_bookmark: 'Alt+F8',
        toggle_privacy_mode: 'Alt+Shift+M',
      };
}

function hdrModeOf(cfg: AppConfig): HdrMode {
  if (cfg.recording.hdr_enabled) return 'hdr';
  if (cfg.recording.hdr_auto_tonemap === true) return 'auto_sdr';
  return 'off';
}

function resolutionId(cfg: AppConfig): string {
  if (!cfg.recording.gpu_downscale) return 'native';
  const match = RESOLUTIONS.find(
    (r) => r.size && r.size[0] === cfg.recording.width && r.size[1] === cfg.recording.height,
  );
  return match ? match.id : 'custom';
}

function keyboardEventToHotkey(
  e: KeyboardEvent,
  isMac: boolean,
): { combo?: string; error?: string } | null {
  const code = e.code;
  if (
    code === 'ControlLeft' ||
    code === 'ControlRight' ||
    code === 'AltLeft' ||
    code === 'AltRight' ||
    code === 'ShiftLeft' ||
    code === 'ShiftRight' ||
    code === 'MetaLeft' ||
    code === 'MetaRight'
  ) {
    return null;
  }

  let primaryKey: string | null = null;
  let standaloneAllowed = false;

  if (/^F([1-9]|1[0-9]|2[0-4])$/.test(code)) {
    primaryKey = code;
    standaloneAllowed = true;
  } else if (code === 'PrintScreen') {
    primaryKey = 'PrintScreen';
    standaloneAllowed = true;
  } else if (code === 'AudioVolumeMute' || code === 'VolumeMute') {
    primaryKey = 'VolumeMute';
    standaloneAllowed = true;
  } else if (code === 'AudioVolumeDown' || code === 'VolumeDown') {
    primaryKey = 'VolumeDown';
    standaloneAllowed = true;
  } else if (code === 'AudioVolumeUp' || code === 'VolumeUp') {
    primaryKey = 'VolumeUp';
    standaloneAllowed = true;
  } else if (code === 'MediaTrackNext') {
    primaryKey = 'MediaNextTrack';
    standaloneAllowed = true;
  } else if (code === 'MediaTrackPrevious') {
    primaryKey = 'MediaPrevTrack';
    standaloneAllowed = true;
  } else if (code === 'MediaStop' || code === 'MediaPlayPause') {
    primaryKey = code;
    standaloneAllowed = true;
  } else if (/^Key([A-Z])$/.test(code)) {
    primaryKey = code.slice(3);
  } else if (/^Digit([0-9])$/.test(code)) {
    primaryKey = code.slice(5);
  } else if (
    /^Numpad[0-9]$/.test(code) ||
    [
      'NumpadMultiply',
      'NumpadAdd',
      'NumpadSubtract',
      'NumpadDecimal',
      'NumpadDivide',
      'Insert',
      'Delete',
      'Home',
      'End',
      'PageUp',
      'PageDown',
      'Space',
      'Tab',
      'Backspace',
      'ArrowLeft',
      'ArrowUp',
      'ArrowRight',
      'ArrowDown',
      'Equal',
      'Minus',
      'BracketLeft',
      'BracketRight',
      'Backslash',
      'Semicolon',
      'Quote',
      'Comma',
      'Period',
      'Slash',
      'Backquote',
    ].includes(code)
  ) {
    primaryKey = code;
  }

  if (!primaryKey) {
    return { error: `Key "${e.key}" isn't supported as a global hotkey.` };
  }

  const mods: string[] = [];
  if (e.ctrlKey) mods.push('Ctrl');
  if (e.altKey) mods.push('Alt');
  if (e.shiftKey) mods.push('Shift');
  if (e.metaKey) mods.push(isMac ? 'Cmd' : 'Win');

  if (mods.length === 0 && !standaloneAllowed) {
    return {
      error: isMac
        ? 'Hold Command, Option, Control, or Shift with letters or numbers.'
        : 'Hold Ctrl, Alt, or Shift with letters or numbers.',
    };
  }

  return { combo: [...mods, primaryKey].join('+') };
}

const SECTIONS = ['Capture', 'Audio & camera', 'Commands', 'Storage', 'App'] as const;
type SettingsSection = (typeof SECTIONS)[number];
const targetSections: Record<string, SettingsSection> = {
  facecam: 'Audio & camera',
  commands: 'Commands',
  files: 'Storage',
  recording: 'Storage',
  shortcuts: 'Commands',
};
const registrationLabels = {
  registered: 'Registered',
  fallback: 'Fallback only',
  conflict: 'Conflict',
  unavailable: 'Unavailable',
};
export const SettingsView: React.FC = () => {
  const {
    appInfo,
    config,
    daemonStatus,
    audioDevices,
    macPermissions,
    requestMacPermission,
    resetMacPermissions,
    restartApp,
    saveConfig,
    importConfigFromFile,
    refreshLibrary,
    pushToast,
  } = useStudioStore();

  const [section, setSection] = useState<SettingsSection>(
    () => targetSections[useStudioStore.getState().settingsTarget ?? ''] ?? 'Capture',
  );
  const [jump, setJump] = useState(useStudioStore.getState().settingsTarget);
  const header = useRef<HTMLDivElement>(null);
  React.useLayoutEffect(() => {
    if (!jump) return;
    if (jump === 'top') header.current?.scrollIntoView?.({ block: 'start' });
    else document.getElementById('settings-' + jump)?.scrollIntoView?.({ block: 'start' });
    if (useStudioStore.getState().settingsTarget)
      useStudioStore.setState({ settingsTarget: undefined });
    setJump(undefined);
  }, [section, jump]);
  const hasBluetoothHfp = audioDevices.some((d) => d.is_bluetooth_hfp);
  const [draft, setDraft] = useState<AppConfig | null>(config);
  const [numDrafts, setNumDrafts] = useState({
    duration_secs: String(config?.buffer.duration_secs ?? 120),
    low_disk_threshold_gb: String(config?.buffer.low_disk_threshold_gb ?? 5),
  });
  const [voiceAppsText, setVoiceAppsText] = useState((config?.audio.voice_apps ?? []).join(', '));
  const [recordingHotkey, setRecordingHotkey] = useState<HotkeyField | null>(null);
  const [hotkeyError, setHotkeyError] = useState<string | null>(null);
  const [saving, setSaving] = useState(false);
  const [relinkOpen, setRelinkOpen] = useState(false);

  const isMac = appInfo?.platform === 'mac_os';

  const revert = React.useCallback(() => {
    setRecordingHotkey(null);
    setHotkeyError(null);
    setDraft(config);
    if (config) {
      setNumDrafts({
        duration_secs: String(config.buffer.duration_secs),
        low_disk_threshold_gb: String(config.buffer.low_disk_threshold_gb),
      });
      setVoiceAppsText((config.audio.voice_apps ?? []).join(', '));
    }
  }, [config]);

  useEffect(revert, [revert]);

  const testing = daemonStatus?.shortcut_test;
  const testStarted = useRef(false);
  const [testPending, setTestPending] = useState(false);
  const [retrying, setRetrying] = useState(false);
  const stopTest = React.useCallback(() => {
    if (!testStarted.current) return;
    testStarted.current = false;
    void api
      .captureControl('end_test_keys')
      .catch(() => {})
      .finally(() => useStudioStore.getState().refreshDaemon());
  }, []);
  useEffect(() => {
    const stopWhenHidden = () => {
      if (document.hidden) stopTest();
    };
    document.addEventListener('visibilitychange', stopWhenHidden);
    return () => {
      document.removeEventListener('visibilitychange', stopWhenHidden);
      stopTest();
    };
  }, [stopTest]);
  async function toggleTest() {
    if (testing) {
      testStarted.current = true;
      stopTest();
      return;
    }
    setRecordingHotkey(null);
    setTestPending(true);
    testStarted.current = true;
    try {
      await api.captureControl('test_keys');
      if (!testStarted.current) await api.captureControl('end_test_keys');
      await useStudioStore.getState().refreshDaemon();
    } catch (e) {
      pushToast('error', String(e));
    } finally {
      setTestPending(false);
    }
  }
  function navigate(to: SettingsSection, anchor = 'top') {
    if (section === 'Commands') stopTest();
    setRecordingHotkey(null);
    setHotkeyError(null);
    setSection(to);
    setJump(anchor);
  }
  const draftRef = useRef<AppConfig | null>(draft);
  draftRef.current = draft;
  useEffect(() => {
    if (!recordingHotkey) return;
    const onKeyDown = (e: KeyboardEvent) => {
      e.preventDefault();
      e.stopPropagation();
      if (e.key === 'Escape') {
        setRecordingHotkey(null);
        setHotkeyError(null);
        return;
      }
      const res = keyboardEventToHotkey(e, isMac);
      if (!res) return;
      if (res.error) {
        setHotkeyError(res.error);
        return;
      }
      if (res.combo) {
        const current = draftRef.current ?? config;
        if (current) {
          const nextHotkeys = { ...current.hotkeys, [recordingHotkey]: res.combo };
          setDraft({ ...current, hotkeys: nextHotkeys });
        }
        setRecordingHotkey(null);
        setHotkeyError(null);
      }
    };
    window.addEventListener('keydown', onKeyDown, true);
    return () => window.removeEventListener('keydown', onKeyDown, true);
  }, [recordingHotkey, isMac, config]);

  const clampInt = (raw: string, min: number, max: number, fallback: number): number => {
    const trimmed = raw.trim();
    if (trimmed === '') return fallback;
    const n = Math.trunc(Number(trimmed));
    if (!Number.isFinite(n)) return fallback;
    return Math.max(min, Math.min(max, n));
  };

  const handleSave = async () => {
    if (!draft || saving) return;
    const conflict = commandConflict(draft);
    if (conflict) {
      pushToast('error', conflict);
      return;
    }
    const duration_secs = clampInt(numDrafts.duration_secs, 5, 3600, draft.buffer.duration_secs);
    const low_disk_threshold_gb = clampInt(
      numDrafts.low_disk_threshold_gb,
      1,
      1024,
      draft.buffer.low_disk_threshold_gb,
    );
    const normalized: AppConfig = {
      ...draft,
      hotkeys: {
        ...draft.hotkeys,
        commands: draft.hotkeys.commands?.map((c) => ({
          ...c,
          name: c.name.trim(),
          phrases: c.phrases.map((p) => p.trim()).filter(Boolean),
        })),
      },
      buffer: {
        ...draft.buffer,
        duration_secs,
        low_disk_threshold_gb,
      },
    };
    setDraft(normalized);
    setNumDrafts({
      duration_secs: String(duration_secs),
      low_disk_threshold_gb: String(low_disk_threshold_gb),
    });
    setSaving(true);
    try {
      await saveConfig(normalized, {
        preserveFacecam: JSON.stringify(config?.facecam) === JSON.stringify(normalized.facecam),
      });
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

  const handlePickCacheDir = async () => {
    if (!draft || !api.isTauriRuntime()) return;
    try {
      const chosen = await api.pickFolder('Choose replay buffer cache folder');
      if (chosen) {
        setDraft((prev) =>
          prev ? { ...prev, buffer: { ...prev.buffer, cache_dir: chosen } } : prev,
        );
      }
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleRevealFolder = async (folderPath: string | undefined | null) => {
    if (!folderPath || !api.isTauriRuntime()) return;
    try {
      await api.revealInFolder(folderPath);
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  const handleSaveBackupFile = async () => {
    if (!api.isTauriRuntime() || saving) return;
    try {
      const out = await api.pickSavePath('Save settings backup', 'TruongClips-backup.json', [
        { name: 'JSON Backup', extensions: ['json'] },
      ]);
      if (!out) return;
      await api.savePortableConfigFile(out);
      pushToast('success', 'Backup saved.');
    } catch (err) {
      pushToast('error', `Couldn't save backup: ${String(err)}`);
    }
  };

  const handleRestoreBackupFile = async () => {
    if (!api.isTauriRuntime() || saving) return;
    setSaving(true);
    try {
      const chosen = await api.pickOpenFile('Restore settings backup', [
        { name: 'JSON Backup', extensions: ['json'] },
      ]);
      if (!chosen) return;
      await importConfigFromFile(chosen);
      pushToast('success', 'Settings restored from backup.');
    } catch (err) {
      pushToast('error', `Couldn't restore backup: ${String(err)}`);
    } finally {
      setSaving(false);
    }
  };

  const unsaved =
    !!draft &&
    !!config &&
    (JSON.stringify(draft) !== JSON.stringify(config) ||
      numDrafts.duration_secs !== String(config.buffer.duration_secs) ||
      numDrafts.low_disk_threshold_gb !== String(config.buffer.low_disk_threshold_gb));
  const resId = draft ? resolutionId(draft) : 'native';
  const hdrMode = draft ? hdrModeOf(draft) : 'off';
  const fpsOptions = Array.from(new Set([30, 60, 120, 144, draft?.recording.fps ?? 60])).sort(
    (a, b) => a - b,
  );
  const currentDuration = draft?.buffer.duration_secs ?? 120;
  const replayPresetValue = REPLAY_PRESETS.some(([s]) => s === currentDuration)
    ? String(currentDuration)
    : 'custom';
  const currentCacheMb = draft?.buffer.max_disk_cache_mb ?? 4096;
  const effectiveCacheDir =
    draft?.buffer.cache_dir || appInfo?.default_cache_dir || 'Default cache folder';

  const openMacSetting = (url: string) => {
    if (!api.isTauriRuntime()) return;
    void openShellUrl(url).catch((err) => pushToast('error', String(err)));
  };

  // Detect duplicate hotkey assignments before save
  const duplicateHotkeys = (() => {
    if (!draft) return false;
    const vals = bindings(draft.hotkeys);
    return new Set(vals).size !== vals.length;
  })();

  const shortcutsChanged = JSON.stringify(draft?.hotkeys) !== JSON.stringify(config?.hotkeys);
  const cameraChanged = JSON.stringify(draft?.facecam) !== JSON.stringify(config?.facecam);
  return (
    <div className="settings-view" ref={header}>
      <div className="view-header">
        <h2>Settings</h2>
      </div>
      <nav className="settings-sections" aria-label="Settings sections">
        {SECTIONS.map((name) => (
          <button
            type="button"
            key={name}
            aria-current={section === name ? 'page' : undefined}
            onClick={() => navigate(name)}
          >
            {name}
          </button>
        ))}
      </nav>
      {/* Only shown when a bundled tool is missing */}
      {appInfo && (!appInfo.ffmpeg_available || !appInfo.ffprobe_available) && (
        <div className="card" style={{ marginBottom: 14 }}>
          <div className="card-body row-between">
            <div className="stack" style={{ gap: 2 }}>
              <strong>Video tools are missing</strong>
              <span className="muted">Reinstall TruongClips to fix exports and trimming.</span>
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

      {section === 'Capture' && (
        <>
          {' '}
          <div className="section-title" id="settings-quality">
            Video
          </div>
          <div className="card">
            <div className="card-body stack-md">
              <div className="grid-2">
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Size</span>
                  <Dropdown
                    label="Size"
                    disabled={!draft}
                    value={resId}
                    options={[
                      ...RESOLUTIONS.map((r) => [r.id, r.label] as const),
                      ...(resId === 'custom' && draft
                        ? [
                            [
                              'custom',
                              `${draft.recording.width}×${draft.recording.height}`,
                            ] as const,
                          ]
                        : []),
                    ]}
                    onChange={(id) => {
                      if (!draft) return;
                      const pick = RESOLUTIONS.find((r) => r.id === id);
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
                  />
                </div>
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Frame rate</span>
                  <Dropdown
                    label="Frame rate"
                    disabled={!draft}
                    value={draft?.recording.fps ?? 60}
                    options={fpsOptions.map((f) => [f, `${f} fps`] as const)}
                    onChange={(fps) =>
                      draft && setDraft({ ...draft, recording: { ...draft.recording, fps } })
                    }
                  />
                </div>
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Quality</span>
                  <Dropdown
                    label="Quality"
                    disabled={!draft}
                    value={draft?.recording.cqp ?? 20}
                    options={[
                      ...QUALITIES.map((q) => [q.cqp, q.label] as const),
                      ...(draft && !QUALITIES.some((q) => q.cqp === draft.recording.cqp)
                        ? [[draft.recording.cqp, `Custom (${draft.recording.cqp})`] as const]
                        : []),
                    ]}
                    onChange={(cqp) =>
                      draft && setDraft({ ...draft, recording: { ...draft.recording, cqp } })
                    }
                  />
                </div>
                {!isMac && (
                  <div className="settings-field" style={{ marginBottom: 0 }}>
                    <span>HDR display color</span>
                    <Dropdown
                      label="HDR display color"
                      disabled={!draft}
                      value={hdrMode}
                      options={HDR_MODES}
                      onChange={(mode) =>
                        draft &&
                        setDraft({
                          ...draft,
                          recording: {
                            ...draft.recording,
                            hdr_enabled: mode === 'hdr',
                            hdr_auto_tonemap: mode === 'auto_sdr',
                          },
                        })
                      }
                    />
                  </div>
                )}
              </div>
              {!isMac && hdrMode !== 'off' && (
                <div className="muted" style={{ fontSize: 12 }}>
                  {hdrMode === 'auto_sdr'
                    ? 'Color conversion uses more GPU power.'
                    : '10-bit recording uses more memory.'}
                </div>
              )}

              <label className="toggle-row" style={{ marginBottom: 0 }}>
                <div>
                  <div>Pause on the lock screen and in password managers</div>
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
          <div className="section-title" id="settings-replay">
            Instant Replay
          </div>
          <div className="card">
            <div className="card-body stack-md">
              <div className="grid-2">
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Replay length</span>
                  <Dropdown
                    label="Replay length"
                    disabled={!draft}
                    value={replayPresetValue}
                    options={[
                      ...REPLAY_PRESETS.map(([s, label]) => [String(s), label] as const),
                      ['custom', 'Custom seconds…'] as const,
                    ]}
                    onChange={(val) => {
                      if (!draft || val === 'custom') return;
                      const secs = Number(val);
                      setNumDrafts((prev) => ({ ...prev, duration_secs: String(secs) }));
                      setDraft({ ...draft, buffer: { ...draft.buffer, duration_secs: secs } });
                    }}
                  />
                </div>
                <label className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Exact length (5–3600 sec)</span>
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
            </div>
          </div>
        </>
      )}
      {section === 'Audio & camera' && (
        <>
          <div className="section-title">Audio</div>
          <div className="card">
            <div className="card-body stack-md">
              {' '}
              <div className="settings-field" style={{ marginBottom: 0 }}>
                <span>Microphone</span>
                {(() => {
                  const mics = audioDevices.filter((d) => d.is_input);
                  const active = daemonStatus?.health?.active_mic_id;
                  const defMic =
                    active && !config?.audio.mic_device_id
                      ? mics.find((d) => d.id === active)
                      : mics.find((d) => d.is_default);
                  const curId = draft?.audio.mic_device_id ?? '__default__';
                  const val =
                    curId !== '__default__' && mics.some((m) => m.id === curId)
                      ? curId
                      : '__default__';
                  return (
                    <Dropdown
                      label="Microphone"
                      disabled={!draft}
                      value={val}
                      options={[
                        [
                          '__default__',
                          defMic ? `Automatic · ${defMic.name}` : 'Automatic',
                        ] as const,
                        ...mics.map((m) => [m.id, m.name] as const),
                      ]}
                      onChange={(next) =>
                        draft &&
                        setDraft({
                          ...draft,
                          audio: {
                            ...draft.audio,
                            mic_device_id: next === '__default__' ? null : next,
                          },
                        })
                      }
                    />
                  );
                })()}
                <span className="muted">
                  Keeps the same mic until you change it or disconnect it.
                </span>
              </div>
              <label className="toggle-row" style={{ marginBottom: 0 }}>
                <div>
                  <div>Limit loud mic peaks</div>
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
              <label className="settings-field" style={{ marginBottom: 0 }}>
                <span>Voice chat apps (separate track)</span>
                <input
                  type="text"
                  aria-label="Voice chat apps (separate track)"
                  className="text-input"
                  disabled={!draft}
                  placeholder="Discord, TeamSpeak, Mumble, Vesktop"
                  value={voiceAppsText}
                  onChange={(e) => {
                    const raw = e.target.value;
                    setVoiceAppsText(raw);
                    if (!draft) return;
                    const parsed = raw
                      .split(',')
                      .map((s) => s.trim())
                      .filter(Boolean);
                    setDraft({
                      ...draft,
                      audio: { ...draft.audio, voice_apps: parsed },
                    });
                  }}
                  onBlur={() => {
                    if (!draft) return;
                    setVoiceAppsText((draft.audio.voice_apps ?? []).join(', '));
                  }}
                />
              </label>
            </div>
          </div>
          {hasBluetoothHfp && (
            <div className="warn-banner" style={{ marginTop: 14 }}>
              <span className="row" style={{ gap: 6 }}>
                <AlertTriangle size={14} /> Recording a Bluetooth headset mic makes game sound
                worse. A wired or USB mic avoids this.
              </span>
            </div>
          )}

          {draft && (
            <CameraSettings
              status={daemonStatus?.facecam}
              inSession={daemonStatus?.state === 'recording_session'}
              value={draft.facecam}
              blocked={saving || retrying}
              retryBlocked={cameraChanged}

              retry={() => {
                setRetrying(true);
                void api
                  .retryCamera()
                  .then(() => useStudioStore.getState().refreshDaemon())
                  .catch((e) => pushToast('error', String(e)))
                  .finally(() => setRetrying(false));
              }}
              onChange={(facecam) => setDraft({ ...draft, facecam })}
            />
          )}
        </>
      )}
      {section === 'Commands' && (
        <>
          {' '}
          <VoiceSettings draft={draft} setDraft={setDraft} saved={config} />
          {draft && (
            <CommandSettings
              draft={draft}
              change={setDraft}
              readKeys={keyboardEventToHotkey}
              isMac={isMac}
              unsaved={unsaved}
            />
          )}
          <div
            id="settings-shortcuts"
            className="row-between"
            style={{ marginTop: 20, marginBottom: 8 }}
          >
            <div className="section-title" style={{ margin: 0 }}>
              Keyboard shortcuts
            </div>
            <div className="row" style={{ gap: 6 }}>
              <button
                className="button"
                disabled={
                  testPending || (!testing && (shortcutsChanged || !daemonStatus || saving))
                }
                title={
                  shortcutsChanged
                    ? 'Save shortcut changes to test them'
                    : 'Press a saved shortcut without running its action'
                }
                onClick={() => void toggleTest()}
              >
                {testing ? 'End test' : 'Test shortcuts'}
              </button>
              {draft && (
                <button
                  type="button"
                  disabled={!!testing}
                  className="button button-quiet timeline-mini-btn"
                  onClick={() => {
                    setRecordingHotkey(null);
                    setHotkeyError(null);
                    const nextHotkeys = { ...draft.hotkeys, ...defaultHotkeys(isMac) };
                    setDraft({ ...draft, hotkeys: nextHotkeys });
                  }}
                >
                  <RotateCcw size={11} /> Reset defaults
                </button>
              )}
            </div>
          </div>
          {testing && (
            <div className="shortcut-test" role="status">
              <strong>
                {testing[1]
                  ? displayHotkey(testing[1], isMac) + ' detected'
                  : 'Press a saved shortcut'}
              </strong>
              <span>Keyboard actions paused · {Math.ceil(testing[0] / 1000)}s left</span>
            </div>
          )}
          <div className="card">
            {HOTKEY_ROWS.map(({ field, label }) => {
              const armed = recordingHotkey === field;
              const combo = draft?.hotkeys[field] ?? defaultHotkeys(isMac)[field];

              const status =
                combo === config?.hotkeys[field]
                  ? daemonStatus?.shortcut_states?.[combo]
                  : undefined;
              return (
                <div key={field} className="folder-row">
                  <span>{label}</span>

                  {status && (
                    <span className={'shortcut-state ' + status}>{registrationLabels[status]}</span>
                  )}
                  <button
                    type="button"
                    disabled={!draft || !!testing || testPending}
                    id={field === 'toggle_recording' ? 'recording-shortcut' : undefined}
                    className={`hotkey-capture-btn mono ${armed ? 'is-recording' : ''}`}
                    title="Click and press your desired shortcut (Esc to cancel)"
                    onClick={() => {
                      setHotkeyError(null);
                      setRecordingHotkey(armed ? null : field);
                    }}
                  >
                    {armed ? 'Press keys… (Esc to cancel)' : displayHotkey(combo, isMac)}
                  </button>
                </div>
              );
            })}
            {hotkeyError && (
              <div className="card-body" style={{ color: '#f3b778', fontSize: 12 }}>
                {hotkeyError}
              </div>
            )}
            {duplicateHotkeys && (
              <div className="card-body" style={{ color: '#f3b778', fontSize: 12 }}>
                Each hotkey action needs a different shortcut before you can save.
              </div>
            )}

            {isMac && <div className="card-body muted">Hold Fn for F-keys on laptops.</div>}
          </div>
        </>
      )}
      {section === 'Storage' && (
        <>
          {' '}
          <div className="section-title" id="settings-files">
            Files
          </div>
          <div className="card">
            <div className="folder-row">
              <div className="stack" style={{ minWidth: 0, flex: 1 }}>
                <strong>Clips folder</strong>
                <span className="mono muted" style={{ overflowWrap: 'anywhere' }}>
                  {draft?.output_dir ?? (isMac ? 'Movies/TruongClips' : 'Videos/TruongClips')}
                </span>
              </div>
              <div className="row" style={{ gap: 6, flexShrink: 0 }}>
                {api.isTauriRuntime() && draft?.output_dir && (
                  <button
                    type="button"
                    className="button button-quiet"
                    title="Open clips folder"
                    onClick={() => void handleRevealFolder(draft.output_dir)}
                  >
                    <FolderOpen size={13} /> Open
                  </button>
                )}
                <button
                  type="button"
                  className="button"
                  disabled={!draft}
                  onClick={() => void handlePickOutputDir()}
                >
                  Choose Folder
                </button>
              </div>
            </div>
            {api.isTauriRuntime() && (
              <div className="folder-row">
                <div className="stack" style={{ minWidth: 0, flex: 1 }}>
                  <strong>Missing files</strong>
                </div>
                <button type="button" className="button" onClick={() => setRelinkOpen(true)}>
                  Locate Moved Clips…
                </button>
              </div>
            )}
            <div className="card-body stack-md">
              <label className="toggle-row" style={{ marginBottom: 0 }}>
                <div>
                  <div>Use a folder for each app</div>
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
                  onChange={(e) => draft && setDraft({ ...draft, naming_template: e.target.value })}
                />
              </label>
            </div>
          </div>
          {draft && (
            <>
              <div className="section-title" id="settings-recording">
                Screen Recording
              </div>
              <div className="card">
                <div className="card-body stack-md">
                  <label className="toggle-row">
                    <div>
                      <div>Separate recordings folder</div>
                      <div className="toggle-description">
                        Save to a Recordings subfolder inside your clips folder.
                      </div>
                    </div>
                    <input
                      type="checkbox"
                      className="toggle-switch"
                      checked={draft.separate_recordings ?? false}
                      onChange={(e) =>
                        setDraft({ ...draft, separate_recordings: e.target.checked })
                      }
                    />
                  </label>
                  <label className="settings-field">
                    <span>Recording file name</span>
                    <input
                      type="text"
                      className="text-input mono"
                      maxLength={160}
                      value={draft.recording_name ?? ''}
                      placeholder={draft.naming_template}
                      onChange={(e) => setDraft({ ...draft, recording_name: e.target.value })}
                    />
                  </label>
                  <button
                    type="button"
                    className="capture-link"
                    onClick={() => navigate('Commands', 'shortcuts')}
                  >
                    Shortcut · {displayHotkey(draft.hotkeys.toggle_recording, isMac)}
                  </button>
                </div>
              </div>
            </>
          )}
          <div className="section-title">Replay cache</div>
          <div className="card">
            <div className="card-body stack-md">
              <div className="grid-2">
                <div className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Maximum cache size</span>
                  <Dropdown
                    label="Maximum cache size"
                    disabled={!draft}
                    value={currentCacheMb}
                    options={[
                      ...CACHE_SIZE_PRESETS,
                      ...(CACHE_SIZE_PRESETS.some(([mb]) => mb === currentCacheMb)
                        ? []
                        : [
                            [
                              currentCacheMb,
                              `${(currentCacheMb / 1024).toFixed(1)} GB (custom)`,
                            ] as const,
                          ]),
                    ]}
                    onChange={(mb) =>
                      draft &&
                      setDraft({ ...draft, buffer: { ...draft.buffer, max_disk_cache_mb: mb } })
                    }
                  />
                </div>
                <label className="settings-field" style={{ marginBottom: 0 }}>
                  <span>Minimum free space (GB)</span>
                  <input
                    type="number"
                    step={1}
                    min={1}
                    max={1024}
                    disabled={!draft}
                    className="text-input"
                    value={numDrafts.low_disk_threshold_gb}
                    onChange={(e) => {
                      const raw = e.target.value;
                      setNumDrafts((prev) => ({ ...prev, low_disk_threshold_gb: raw }));
                      if (/^\d+$/.test(raw.trim())) {
                        const n = Math.trunc(Number(raw));
                        if (draft && n >= 1 && n <= 1024) {
                          setDraft({
                            ...draft,
                            buffer: { ...draft.buffer, low_disk_threshold_gb: n },
                          });
                        }
                      }
                    }}
                    onBlur={(e) => {
                      if (!draft) return;
                      const val = clampInt(
                        e.target.value,
                        1,
                        1024,
                        draft.buffer.low_disk_threshold_gb,
                      );
                      setNumDrafts((prev) => ({ ...prev, low_disk_threshold_gb: String(val) }));
                      setDraft({
                        ...draft,
                        buffer: { ...draft.buffer, low_disk_threshold_gb: val },
                      });
                    }}
                  />
                </label>
              </div>
            </div>
            <div className="folder-row">
              <div className="stack" style={{ minWidth: 0, flex: 1 }}>
                <div className="row-wrap" style={{ gap: 8 }}>
                  <strong>Cache folder</strong>
                  {daemonStatus && (
                    <span className="badge tabular">
                      Replay · {formatBytes(daemonStatus.buffer.disk_bytes)}
                    </span>
                  )}

                  {!!daemonStatus?.facecam?.spool_bytes && (
                    <span className="badge tabular">
                      Facecam · {formatBytes(daemonStatus.facecam.spool_bytes)}
                    </span>
                  )}
                </div>
                <span className="mono muted" style={{ overflowWrap: 'anywhere' }}>
                  {effectiveCacheDir}
                </span>
              </div>
              <div className="row" style={{ gap: 6, flexShrink: 0 }}>
                {api.isTauriRuntime() && (
                  <button
                    type="button"
                    className="button button-quiet"
                    title="Open cache folder"
                    onClick={() => void handleRevealFolder(effectiveCacheDir)}
                  >
                    <FolderOpen size={13} /> Open
                  </button>
                )}
                <button
                  type="button"
                  className="button"
                  disabled={!draft}
                  onClick={() => void handlePickCacheDir()}
                >
                  Change…
                </button>
                {draft?.buffer.cache_dir && (
                  <button
                    type="button"
                    className="button button-quiet"
                    title="Use default cache location"
                    onClick={() =>
                      setDraft((prev) =>
                        prev ? { ...prev, buffer: { ...prev.buffer, cache_dir: null } } : prev,
                      )
                    }
                  >
                    Reset
                  </button>
                )}
              </div>
            </div>
          </div>
        </>
      )}
      {section === 'App' && (
        <>
          {' '}
          {/* macOS Ad-Hoc TCC Permissions Health */}
          {macPermissions && macPermissions.screen_recording !== 'not_applicable' && (
            <>
              <div className="row-between" style={{ marginTop: 20, marginBottom: 8 }}>
                <div className="section-title" style={{ margin: 0 }}>
                  Mac Permissions
                </div>
                <div className="row" style={{ gap: 6 }}>
                  <button
                    type="button"
                    className="button button-quiet timeline-mini-btn"
                    title="Clear stale macOS permission entries from previous updates so they can be re-granted cleanly"
                    onClick={() => void resetMacPermissions()}
                  >
                    <RotateCcw size={11} /> Reset Permissions
                  </button>
                  {(macPermissions.screen_recording !== 'granted' ||
                    macPermissions.input_monitoring === 'denied_or_stale' ||
                    daemonStatus?.screen_permission_missing) && (
                    <button
                      type="button"
                      className="button timeline-mini-btn"
                      onClick={() => void restartApp()}
                    >
                      Restart TruongClips
                    </button>
                  )}
                </div>
              </div>
              <div className="card">
                {(
                  [
                    [
                      'screen',
                      'Screen Recording',
                      'Video',
                      macPermissions.screen_recording,
                      macPermissions.screen_settings_url,
                    ],
                    [
                      'audio',
                      'System Audio',
                      'Game & voice apps',
                      macPermissions.system_audio,
                      macPermissions.audio_settings_url,
                    ],
                    [
                      'microphone',
                      'Microphone',
                      'Your voice',
                      macPermissions.microphone,
                      macPermissions.mic_settings_url,
                    ],
                    [
                      'input_monitoring',
                      'Input Monitoring',
                      'Global hotkeys',
                      macPermissions.input_monitoring ?? 'granted',
                      macPermissions.input_monitoring_settings_url || INPUT_MONITORING_SETTINGS_URL,
                    ],
                  ] as const
                ).map(([kind, title, sub, state, url]) => (
                  <div key={title} className="folder-row">
                    <div className="stack">
                      <div className="row" style={{ gap: 8 }}>
                        <strong>{title}</strong>
                        <span
                          className={`badge ${state === 'granted' ? 'badge-ok' : 'badge-warn'}`}
                        >
                          {state === 'granted' ? 'On' : 'Needed'}
                        </span>
                      </div>
                      <span className="muted">{sub}</span>
                    </div>
                    <button
                      type="button"
                      className="button"
                      onClick={() => {
                        if (state === 'granted') {
                          openMacSetting(url);
                          return;
                        }
                        void (async () => {
                          const updated = await requestMacPermission(kind);
                          const nextState =
                            kind === 'screen'
                              ? updated?.screen_recording
                              : kind === 'audio'
                                ? updated?.system_audio
                                : kind === 'microphone'
                                  ? updated?.microphone
                                  : updated?.input_monitoring;
                          if (nextState !== 'granted') {
                            openMacSetting(url);
                          }
                        })();
                      }}
                    >
                      <ExternalLink size={13} /> {state === 'granted' ? 'Open Settings' : 'Allow'}
                    </button>
                  </div>
                ))}
                {(macPermissions.screen_recording !== 'granted' ||
                  macPermissions.system_audio !== 'granted' ||
                  macPermissions.microphone !== 'granted' ||
                  macPermissions.input_monitoring === 'denied_or_stale') && (
                  <div className="card-body muted" style={{ fontSize: 12 }}>
                    Clicking Allow clears any stale entry left from a previous update. After turning
                    Screen Recording or Input Monitoring on in System Settings, click Restart
                    TruongClips so macOS applies it immediately.
                  </div>
                )}
              </div>
            </>
          )}
          <div className="section-title">General</div>
          <div className="card">
            <div className="card-body stack-md">
              {' '}
              <label className="toggle-row" style={{ marginBottom: 0 }}>
                <div>
                  <div>
                    {isMac
                      ? 'Keep running in menu bar when closed'
                      : 'Keep running in system tray when closed'}
                  </div>
                </div>
                <input
                  type="checkbox"
                  className="toggle-switch"
                  disabled={!draft}
                  checked={draft?.daemon.close_to_tray ?? true}
                  onChange={(e) =>
                    draft &&
                    setDraft({
                      ...draft,
                      daemon: { ...draft.daemon, close_to_tray: e.target.checked },
                    })
                  }
                />
              </label>
              <label className="toggle-row" style={{ marginBottom: 0 }}>
                <div>
                  <div>Show a popup when saving clips</div>
                  {!isMac && draft?.daemon.borderless_toast_enabled !== false && (
                    <div className="toggle-description">
                      Exclusive fullscreen games may hide it.
                    </div>
                  )}
                </div>
                <input
                  type="checkbox"
                  className="toggle-switch"
                  disabled={!draft}
                  checked={draft?.daemon.borderless_toast_enabled ?? true}
                  onChange={(e) =>
                    draft &&
                    setDraft({
                      ...draft,
                      daemon: { ...draft.daemon, borderless_toast_enabled: e.target.checked },
                    })
                  }
                />
              </label>
              {draft?.daemon.borderless_toast_enabled !== false && (
                <div className="row-between" style={{ gap: 10 }}>
                  <div>
                    <div style={{ fontSize: 13 }}>Popup duration</div>
                    <div className="muted" style={{ fontSize: 11.5 }}>
                      Hover to keep it open.
                    </div>
                  </div>
                  <Dropdown
                    label="Popup duration"
                    className="dropdown-compact"
                    disabled={!draft}
                    value={draft?.daemon.borderless_toast_secs ?? 6}
                    options={[
                      [3, '3 seconds'] as const,
                      [5, '5 seconds'] as const,
                      [6, '6 seconds (default)'] as const,
                      [8, '8 seconds'] as const,
                      [10, '10 seconds'] as const,
                      [15, '15 seconds'] as const,
                      [20, '20 seconds'] as const,
                    ]}
                    onChange={(secs) =>
                      draft &&
                      setDraft({
                        ...draft,
                        daemon: { ...draft.daemon, borderless_toast_secs: secs },
                      })
                    }
                  />
                </div>
              )}
              <label className="toggle-row" style={{ marginBottom: 0 }}>
                <div>
                  <div>Start when I log in</div>
                  <div className="toggle-description">
                    Recording starts after {draft?.daemon.startup_delay_secs ?? 20} seconds.
                  </div>
                </div>
                <input
                  type="checkbox"
                  className="toggle-switch"
                  disabled={!draft}
                  checked={draft?.daemon.autostart ?? true}
                  onChange={(e) =>
                    draft &&
                    setDraft({
                      ...draft,
                      daemon: { ...draft.daemon, autostart: e.target.checked },
                    })
                  }
                />
              </label>
            </div>
          </div>
          <div className="section-title">Theme</div>
          <div className="card">
            <div className="card-body">
              <ThemePicker />
            </div>
          </div>
          <div className="section-title">Backup &amp; restore</div>
          <div className="card">
            <div className="card-body stack-md">
              <span className="muted" style={{ fontSize: 13 }}>
                Settings and hotkeys in one file. Clips aren't included.
              </span>
              <div className="row-wrap" style={{ gap: 8 }}>
                <button
                  type="button"
                  className="button"
                  disabled={!api.isTauriRuntime() || saving}
                  onClick={() => void handleSaveBackupFile()}
                >
                  <Download size={13} /> Save backup…
                </button>
                <button
                  type="button"
                  className="button"
                  disabled={!api.isTauriRuntime() || saving}
                  onClick={() => void handleRestoreBackupFile()}
                >
                  <Upload size={13} /> Restore from backup…
                </button>
              </div>
            </div>
          </div>
          <div className="section-title">Updates</div>
          <div style={{ marginBottom: 10 }}>
            <UpdateSettingsCard
              appName={appInfo?.name ?? 'TruongClips'}
              currentVersion={appInfo?.version ?? '0.1.0'}
              releasesUrl={
                appInfo?.releases_url ?? 'https://github.com/iant4093/TruongClips/releases'
              }
              onError={(err, ctx) => pushToast('error', `${ctx}: ${String(err)}`)}
            />
          </div>
          <div className="section-title">About</div>
          <div className="card" style={{ marginBottom: 10 }}>
            <div className="card-body row" style={{ gap: 10 }}>
              <Shield size={16} />
              <span className="muted">
                TruongClips captures your screen without hooking into the game.
              </span>
            </div>
          </div>
          <div style={{ marginTop: 10 }}>
            <AboutCard onError={(err, ctx) => pushToast('error', `${ctx}: ${String(err)}`)} />
          </div>
        </>
      )}
      {unsaved && draft && (
        <div className="settings-sticky-save" role="region" aria-label="Unsaved settings">
          <span>Unsaved changes</span>

          <div className="row" style={{ gap: 6 }}>
            <button
              type="button"
              className="button button-quiet"
              disabled={saving}
              onClick={revert}
            >
              Revert
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={saving || duplicateHotkeys || !!testing}
              onClick={() => void handleSave()}
            >
              <Save size={14} /> {saving ? 'Saving…' : 'Save Changes'}
            </button>
          </div>
        </div>
      )}
      {relinkOpen && (
        <RelinkModal
          onClose={() => setRelinkOpen(false)}
          onRelinked={(relinked, stillMissing) => {
            pushToast(
              'success',
              stillMissing > 0
                ? `Relinked ${relinked} ${relinked === 1 ? 'clip' : 'clips'} (${stillMissing} still missing).`
                : `Relinked ${relinked} ${relinked === 1 ? 'clip' : 'clips'}.`,
            );
            void refreshLibrary();
          }}
          onError={(msg) => pushToast('error', msg)}
        />
      )}
    </div>
  );
};

const VOICE_MODEL_IDS = ['tiny.en', 'base.en', 'tiny', 'base', 'small.en'];

const VoiceSettings: React.FC<{
  draft: AppConfig | null;
  setDraft: React.Dispatch<React.SetStateAction<AppConfig | null>>;
  saved: AppConfig | null;
}> = ({ draft, setDraft, saved }) => {
  const {
    whisperModels,
    daemonStatus,
    daemonConnected,
    refreshWhisperModels,
    refreshDaemon,
    pushToast,
  } = useStudioStore();
  const [downloading, setDownloading] = useState<string | null>(null);

  const installed = VOICE_MODEL_IDS.some((id) => whisperModels.find((m) => m.id === id)?.installed);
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
  const postSecs = draft?.ai.wake_word_post_secs ?? 0;
  const changedNotSaved =
    !!draft &&
    !!saved &&
    (draft.ai.wake_word_enabled !== saved.ai.wake_word_enabled ||
      draft.ai.wake_word_phrase !== saved.ai.wake_word_phrase ||
      (draft.ai.wake_word_post_secs ?? 0) !== (saved.ai.wake_word_post_secs ?? 0));

  let status: string | null = null;
  if (enabled) {
    if (changedNotSaved) status = 'Save to turn this on.';
    else if (!daemonConnected) status = 'Recorder off';
    else status = daemonStatus?.voice_trigger ?? null;
  }

  return (
    <>
      <div className="section-title" id="settings-commands">
        Commands
      </div>
      <div className="card">
        <div className="card-body stack-md">
          <label className="toggle-row" style={{ marginBottom: 0 }}>
            <div>
              <div>Voice activation</div>
              <div className="toggle-description">
                Listens locally while the recorder is running and your mic is on.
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
            <span>Default replay phrase</span>
            <input
              type="text"
              className="text-input"
              disabled={!draft || !enabled}
              maxLength={64}
              placeholder="Clip that"
              value={draft?.ai.wake_word_phrase ?? 'Clip that'}
              onChange={(e) =>
                draft &&
                setDraft({ ...draft, ai: { ...draft.ai, wake_word_phrase: e.target.value } })
              }
            />
          </label>
          <div className="settings-field" style={{ marginBottom: 0 }}>
            <div className="row-between" style={{ gap: 8 }}>
              <span>Extra time after the command</span>
              <span className="badge tabular">
                {postSecs === 0 ? 'Right after phrase' : `+${postSecs}s`}
              </span>
            </div>
            <input
              type="range"
              aria-label="Extra time after the command"
              min={0}
              max={30}
              step={1}
              disabled={!draft || !enabled}
              value={postSecs}
              onChange={(e) =>
                draft &&
                setDraft({
                  ...draft,
                  ai: { ...draft.ai, wake_word_post_secs: Number(e.target.value) },
                })
              }
            />
          </div>
          {!installed && (
            <div className="row-between" style={{ gap: 10 }}>
              <span className="muted" style={{ fontSize: 12 }}>
                Voice model required{tiny ? ` (${tiny.size_mb} MB)` : ''}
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
