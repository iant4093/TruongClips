import React, { useEffect } from 'react';
import {
  Activity,
  CircleDot,
  Download,
  Film,
  MicOff,
  Radio,
  RefreshCw,
  RotateCcw,
  Settings,
  Shield,
  Trash2,
} from 'lucide-react';
import { UpdateCard } from './components/UpdateCard';
import {
  ensureWindowStateWatcher,
  isWindowsPlatform,
  WindowsCaptionButtons,
} from './components/WindowControls';
import { useStudioStore, type StudioView } from './store/useStudioStore';

const NAV_ITEMS: Array<{ id: StudioView; label: string; icon: React.ComponentType<{ size?: number }> }> = [
  { id: 'library', label: 'Clips', icon: Film },
  { id: 'live', label: 'Live Buffer', icon: Radio },
  { id: 'exports', label: 'Export Queue', icon: Download },
  { id: 'trash', label: 'Recently Deleted', icon: Trash2 },
  { id: 'settings', label: 'Settings', icon: Settings },
];

function formatStateLabel(state: string | undefined): string {
  switch (state) {
    case 'buffering':
      return 'Replay Ready';
    case 'recording_session':
      return 'Recording';
    case 'paused_afk':
      return 'Paused (AFK)';
    case 'paused_sensitive_window':
      return 'Paused (Privacy)';
    case 'paused_low_disk':
      return 'Paused (Low Disk)';
    default:
      return 'Idle';
  }
}

export const App: React.FC = () => {
  const {
    activeView,
    appInfo,
    daemonConnected,
    daemonStatus,
    daemonError,
    config,
    clips,
    toasts,
    setActiveView,
    hydrate,
    refreshDaemon,
    pingDaemon,
    triggerSaveReplay,
    toggleRecording,
    togglePrivacyMode,
    pushToast,
  } = useStudioStore();

  const isWin = isWindowsPlatform();

  useEffect(() => {
    ensureWindowStateWatcher();
    document.documentElement.classList.toggle('tauri-frameless', isWin);
    void hydrate();
  }, [hydrate, isWin]);

  const frameClass = `app-window-frame studio-shell ${isWin ? 'windows-caption' : 'native-titlebar'}`;
  const currentTitle = NAV_ITEMS.find((n) => n.id === activeView)?.label ?? 'Clips';

  return (
    <div className={frameClass}>
      <aside className="app-sidebar">
        {!isWin && <div className="sidebar-titlebar" data-tauri-drag-region />}
        <div className="app-brand" data-tauri-drag-region>
          <img
            src="/app-icon.png"
            alt=""
            width={22}
            height={22}
            style={{ borderRadius: 5 }}
            onError={(e) => {
              e.currentTarget.style.display = 'none';
            }}
          />
          <span>TruongClips</span>
        </div>

        <nav className="sidebar-nav" aria-label="Primary">
          {NAV_ITEMS.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              className={`nav-item ${activeView === id ? 'is-active' : ''}`}
              onClick={() => setActiveView(id)}
            >
              <Icon size={15} />
              <span>{label}</span>
            </button>
          ))}

          <div className="sidebar-spacer" />

          <button
            type="button"
            className={`sidebar-resources ${activeView === 'live' ? 'is-active' : ''}`}
            onClick={() => setActiveView('live')}
          >
            <div className="resource-row">
              <span className="row" style={{ gap: 6 }}>
                <span className={`ws-dot ${daemonConnected ? 'is-connected' : 'is-warn'}`} />
                Daemon
              </span>
              <span>{daemonConnected ? formatStateLabel(daemonStatus?.state) : 'Offline'}</span>
            </div>
            <div className="resource-row">
              <span>Buffer</span>
              <span>
                {daemonStatus
                  ? `${daemonStatus.buffer.mode === 'ram_only' ? 'RAM' : 'Disk'} · ${daemonStatus.buffer.target_secs}s`
                  : '—'}
              </span>
            </div>
            <div className="resource-row">
              <span>Encoder</span>
              <span>{daemonStatus?.health.active_encoder?.toUpperCase() ?? '—'}</span>
            </div>
          </button>
        </nav>
      </aside>

      <div className="workspace">
        <header className="workspace-header" data-tauri-drag-region>
          <div className="workspace-title" data-tauri-drag-region>
            {currentTitle}
          </div>
          <div className="workspace-controls">
            <span className={`badge ${daemonConnected ? 'badge-ok' : 'badge-warn'}`}>
              {daemonConnected ? 'Daemon Connected' : 'Daemon Offline'}
            </span>
            <button
              type="button"
              className="button button-quiet"
              onClick={() => void refreshDaemon()}
              title="Refresh daemon status"
            >
              <RefreshCw size={13} />
            </button>
          </div>
          {isWin && <WindowsCaptionButtons />}
        </header>

        <div className="workspace-body">
          <main className="content-viewport">
            {activeView === 'library' && (
              <div className="view-content">
                <div className="view-header">
                  <div>
                    <h2>Clip Library</h2>
                    <div className="view-subtitle">
                      Local SQLite WAL + FTS5 clip index · {clips.length} clips
                    </div>
                  </div>
                  <div className="view-actions">
                    <button
                      type="button"
                      className="button"
                      disabled={!daemonConnected}
                      onClick={() => void toggleRecording()}
                    >
                      <CircleDot size={14} />
                      {daemonStatus?.state === 'recording_session'
                        ? 'Stop Recording'
                        : 'Record Session'}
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

                {!daemonConnected && (
                  <div className="warn-banner">
                    <span>
                      Background daemon is not running yet. Start{' '}
                      <code className="mono">truongclips-daemon</code> to enable live buffering and
                      IPC controls.
                    </span>
                    <button type="button" className="button" onClick={() => void pingDaemon()}>
                      Retry IPC
                    </button>
                  </div>
                )}

                <div className="empty-state">
                  <Film size={28} />
                  <div className="empty-state-title">No clips recorded yet</div>
                  <div className="empty-state-description">
                    Phase 1 shell and SQLite WAL/FTS5 library are active. Capture, multi-GPU
                    encoding, and embedded libmpv playback arrive in Phases 2–4.
                  </div>
                </div>
              </div>
            )}

            {activeView === 'live' && (
              <div className="view-content">
                <div className="view-header">
                  <div>
                    <h2>Live Buffer &amp; Daemon IPC</h2>
                    <div className="view-subtitle mono">
                      Endpoint: {appInfo?.ipc_endpoint ?? '—'}
                    </div>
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
                      {daemonStatus?.privacy_mode_active
                        ? 'Disable Privacy Mode'
                        : 'Audio Privacy Mode'}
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

                {daemonError && !daemonConnected && (
                  <div className="error-banner">{daemonError}</div>
                )}

                <div className="grid-3">
                  <div className="card">
                    <div className="card-body stack">
                      <span className="muted">Daemon Process</span>
                      <strong>
                        {daemonStatus ? `PID ${daemonStatus.pid}` : 'Disconnected'}
                      </strong>
                      <span className="muted tabular">
                        {daemonStatus
                          ? `v${daemonStatus.daemon_version} · Uptime ${daemonStatus.uptime_secs}s`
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
                            ? 'RAM-Only'
                            : 'Crash-Safe Disk'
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
                      <span className="muted">GPU / Encoder</span>
                      <strong>{daemonStatus?.gpu.adapter_name ?? '—'}</strong>
                      <span className="muted">
                        {daemonStatus
                          ? `SleepGuard: ${daemonStatus.health.sleep_guard_active ? 'Active' : 'Idle'} · Battery: ${daemonStatus.health.on_battery ? 'Yes' : 'AC'}`
                          : 'Waiting for probe'}
                      </span>
                    </div>
                  </div>
                </div>
              </div>
            )}

            {activeView === 'exports' && (
              <div className="view-content">
                <div className="view-header">
                  <div>
                    <h2>Background Export Queue</h2>
                    <div className="view-subtitle">
                      Discord 10/25/50 MB presets, HDR-to-SDR tonemapping, and Smart Cut
                    </div>
                  </div>
                </div>
                <div className="empty-state">
                  <Download size={28} />
                  <div className="empty-state-title">Export queue is empty</div>
                  <div className="empty-state-description">
                    Queued exports persist in SQLite and automatically pause when a game launches.
                  </div>
                </div>
              </div>
            )}

            {activeView === 'trash' && (
              <div className="view-content">
                <div className="view-header">
                  <div>
                    <h2>Recently Deleted</h2>
                    <div className="view-subtitle">
                      Clips stay recoverable for {config?.trash_retention_days ?? 30} days before
                      auto-purge
                    </div>
                  </div>
                </div>
                <div className="empty-state">
                  <Trash2 size={28} />
                  <div className="empty-state-title">Trash is empty</div>
                  <div className="empty-state-description">
                    Deleted clips can be restored in place or permanently removed here.
                  </div>
                </div>
              </div>
            )}

            {activeView === 'settings' && (
              <div className="settings-view">
                <div className="view-header">
                  <div>
                    <h2>Settings</h2>
                    <div className="view-subtitle">
                      Portable configuration, hotkeys, capture defaults, and signed updates
                    </div>
                  </div>
                </div>

                <div className="section-title">Storage &amp; Naming</div>
                <div className="card">
                  <div className="folder-row">
                    <div className="stack">
                      <strong>Clips Directory</strong>
                      <span className="mono muted">{config?.output_dir ?? 'Default Videos/TruongClips'}</span>
                    </div>
                    <span className="badge">NVIDIA Subfolders</span>
                  </div>
                  <div className="folder-row">
                    <div className="stack">
                      <strong>Naming Template</strong>
                      <span className="mono muted">
                        {config?.naming_template ?? '{game} {date} - {time}.{ms}.DVR.mp4'}
                      </span>
                    </div>
                  </div>
                </div>

                <div className="section-title">Default Hotkeys</div>
                <div className="card">
                  <div className="folder-row">
                    <span>Save Instant Replay</span>
                    <span className="badge mono">{config?.hotkeys.save_replay ?? 'Alt+F10'}</span>
                  </div>
                  <div className="folder-row">
                    <span>Toggle Full-Session Recording</span>
                    <span className="badge mono">{config?.hotkeys.toggle_recording ?? 'Alt+F9'}</span>
                  </div>
                  <div className="folder-row">
                    <span>Drop Timestamp Bookmark</span>
                    <span className="badge mono">{config?.hotkeys.drop_bookmark ?? 'Alt+F8'}</span>
                  </div>
                  <div className="folder-row">
                    <span>Audio-Only Privacy Mode</span>
                    <span className="badge mono">
                      {config?.hotkeys.toggle_privacy_mode ?? 'Alt+Shift+M'}
                    </span>
                  </div>
                </div>

                <div className="section-title">Anti-Cheat &amp; Privacy</div>
                <div className="card">
                  <div className="card-body row" style={{ gap: 10 }}>
                    <Shield size={16} />
                    <span className="muted">
                      Strictly user-mode OS capture (WGC/DXGI &amp; ScreenCaptureKit) and process
                      audio loopback. Zero DLL injection, zero hooking, zero overlays.
                    </span>
                  </div>
                </div>

                <div className="section-title">Updates</div>
                <UpdateCard
                  appName={appInfo?.name ?? 'TruongClips'}
                  currentVersion={appInfo?.version ?? '0.1.0'}
                  releasesUrl={
                    appInfo?.releases_url ?? 'https://github.com/iant4093/TruongClips/releases'
                  }
                  onError={(err, ctx) => pushToast('error', `${ctx}: ${String(err)}`)}
                />
              </div>
            )}
          </main>
        </div>
      </div>

      {toasts.length > 0 && (
        <div className="toast-stack" role="status" aria-live="polite">
          {toasts.map((t) => (
            <div
              key={t.id}
              className={`toast ${
                t.kind === 'success'
                  ? 'toast-success'
                  : t.kind === 'error'
                    ? 'toast-error'
                    : ''
              }`}
            >
              <span>{t.message}</span>
            </div>
          ))}
        </div>
      )}
    </div>
  );
};

export default App;
