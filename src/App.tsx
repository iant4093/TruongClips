import React, { useEffect } from 'react';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import {
  Download,
  ExternalLink,
  Film,
  Radio,
  RefreshCw,
  Scissors,
  Settings,
  Trash2,
} from 'lucide-react';
import { EditorView } from './components/EditorView';
import { ExportsAndStorageView } from './components/ExportsAndStorageView';
import { LibraryView } from './components/LibraryView';
import { LiveBufferView } from './components/LiveBufferView';
import { SettingsView } from './components/SettingsView';
import { TrashView } from './components/TrashView';
import {
  ensureWindowStateWatcher,
  isWindowsPlatform,
  WindowsCaptionButtons,
} from './components/WindowControls';
import { isTauriRuntime } from './lib/tauri';
import { useStudioStore, type StudioView } from './store/useStudioStore';

const NAV_ITEMS: Array<{
  id: StudioView;
  label: string;
  icon: React.ComponentType<{ size?: number }>;
}> = [
  { id: 'library', label: 'Clips', icon: Film },
  { id: 'editor', label: 'Editor', icon: Scissors },
  { id: 'live', label: 'Live Buffer', icon: Radio },
  { id: 'exports', label: 'Exports & Storage', icon: Download },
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
    daemonConnected,
    daemonStatus,
    macPermissions,
    toasts,
    setActiveView,
    hydrate,
    refreshDaemon,
    dismissMacPostUpdateModal,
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
            {activeView === 'library' && <LibraryView />}
            {activeView === 'editor' && <EditorView />}
            {activeView === 'live' && <LiveBufferView />}
            {activeView === 'exports' && <ExportsAndStorageView />}
            {activeView === 'trash' && <TrashView />}
            {activeView === 'settings' && <SettingsView />}
          </main>
        </div>
      </div>

      {/* macOS Post-Update Ad-Hoc TCC Re-Grant Modal */}
      {macPermissions?.post_update_regrant_recommended && (
        <div className="modal-backdrop" role="dialog" aria-modal="true">
          <div className="panel confirm-dialog">
            <h3>Re-enable macOS Capture Permissions</h3>
            <p>
              TruongClips just updated. Because macOS release builds are ad-hoc signed, toggle{' '}
              <strong>Screen Recording</strong> and <strong>System Audio Recording</strong> off and
              back on in System Settings so instant replay keeps capturing smoothly.
            </p>
            <div className="stack" style={{ gap: 8 }}>
              <button
                type="button"
                className="button"
                onClick={() => {
                  if (isTauriRuntime()) void openShellUrl(macPermissions.screen_settings_url);
                }}
              >
                <ExternalLink size={13} /> Open Screen Recording Settings
              </button>
              <button
                type="button"
                className="button"
                onClick={() => {
                  if (isTauriRuntime()) void openShellUrl(macPermissions.audio_settings_url);
                }}
              >
                <ExternalLink size={13} /> Open System Audio Recording Settings
              </button>
            </div>
            <div className="confirm-actions">
              <button
                type="button"
                className="button button-primary"
                onClick={() => void dismissMacPostUpdateModal()}
              >
                Done
              </button>
            </div>
          </div>
        </div>
      )}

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
