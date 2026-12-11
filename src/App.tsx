import React, { useEffect } from 'react';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import {
  Download,
  ExternalLink,
  Film,
  Radio,
  RefreshCw,
  RotateCcw,
  Scissors,
  Settings,
  Trash2,
  X,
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
import { formatSeconds } from './lib/format';
import { isTauriRuntime } from './lib/tauri';
import { useStudioStore, type StudioView } from './store/useStudioStore';

const NAV_ITEMS: Array<{
  id: StudioView;
  label: string;
  icon: React.ComponentType<{ size?: number }>;
}> = [
  { id: 'library', label: 'Clips', icon: Film },
  { id: 'editor', label: 'Editor', icon: Scissors },
  { id: 'live', label: 'Recorder', icon: Radio },
  { id: 'exports', label: 'Exports & Storage', icon: Download },
  { id: 'trash', label: 'Recently Deleted', icon: Trash2 },
  { id: 'settings', label: 'Settings', icon: Settings },
];

function formatStateLabel(state: string | undefined): string {
  switch (state) {
    case 'buffering':
      return 'Ready';
    case 'recording_session':
      return 'Recording';
    case 'paused_afk':
      return 'Paused (AFK)';
    case 'paused_sensitive_window':
      return 'Paused (Private Window)';
    case 'paused_low_disk':
      return 'Paused (Low Disk)';
    default:
      return 'Not Recording';
  }
}

export const App: React.FC = () => {
  const {
    activeView,
    appInfo,
    daemonConnected,
    daemonStatus,
    macPermissions,
    toasts,
    setActiveView,
    hydrate,
    refreshDaemon,
    refreshLibrary,
    dismissToast,
    dismissMacPostUpdateModal,
    pushToast,
    triggerSaveReplay,
    config,
  } = useStudioStore();

  const isWin = isTauriRuntime() && (appInfo ? appInfo.platform === 'windows' : isWindowsPlatform());

  useEffect(() => {
    ensureWindowStateWatcher();
    void hydrate();
  }, [hydrate]);

  useEffect(() => {
    document.documentElement.classList.toggle('tauri-frameless', isWin);
  }, [isWin]);

  // One-shot cold-start retry after auto-spawning the headless daemon
  useEffect(() => {
    if (!isTauriRuntime()) return;
    const retryTimer = window.setTimeout(() => {
      if (!useStudioStore.getState().daemonConnected) {
        void refreshDaemon();
      }
    }, 900);
    return () => window.clearTimeout(retryTimer);
  }, [refreshDaemon]);

  // Non-overlapping chained daemon polling (faster on Live Buffer view, paused when hidden)
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let cancelled = false;
    let timerId = 0;
    const intervalMs = activeView === 'live' ? 2000 : 6000;

    const scheduleNext = () => {
      timerId = window.setTimeout(() => {
        if (cancelled) return;
        if (document.hidden) {
          scheduleNext();
          return;
        }
        void refreshDaemon().finally(() => {
          if (!cancelled) scheduleNext();
        });
      }, intervalMs);
    };
    scheduleNext();

    return () => {
      cancelled = true;
      window.clearTimeout(timerId);
    };
  }, [activeView, refreshDaemon]);

  // Pick up clips saved while the window was in the background (throttled)
  useEffect(() => {
    let lastRefresh = Date.now();
    const onFocus = () => {
      if (document.hidden || Date.now() - lastRefresh < 5000) return;
      lastRefresh = Date.now();
      void refreshLibrary();
    };
    window.addEventListener('focus', onFocus);
    document.addEventListener('visibilitychange', onFocus);
    return () => {
      window.removeEventListener('focus', onFocus);
      document.removeEventListener('visibilitychange', onFocus);
    };
  }, [refreshLibrary]);

  // Escape dismisses macOS TCC modal
  useEffect(() => {
    if (!macPermissions?.post_update_regrant_recommended) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') void dismissMacPostUpdateModal();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [macPermissions?.post_update_regrant_recommended, dismissMacPostUpdateModal]);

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
            style={{ borderRadius: 5, pointerEvents: 'none' }}
            onError={(e) => {
              e.currentTarget.style.display = 'none';
            }}
          />
          <span style={{ pointerEvents: 'none' }}>TruongClips</span>
        </div>

        <nav className="sidebar-nav" aria-label="Primary">
          {NAV_ITEMS.map(({ id, label, icon: Icon }) => (
            <button
              key={id}
              type="button"
              className={`nav-item ${activeView === id ? 'is-active' : ''}`}
              aria-current={activeView === id ? 'page' : undefined}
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
                Recorder
              </span>
              <span>{daemonConnected ? formatStateLabel(daemonStatus?.state) : 'Off'}</span>
            </div>
            <div className="resource-row">
              <span>Replay</span>
              <span>{daemonStatus ? `Last ${formatSeconds(daemonStatus.buffer.target_secs)}` : '—'}</span>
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
            {!daemonConnected && <span className="badge badge-warn">Recorder off</span>}
            <button
              type="button"
              className="button button-quiet"
              onClick={() => void refreshDaemon()}
              title="Check recorder status"
              aria-label="Check recorder status"
            >
              <RefreshCw size={13} />
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={!daemonConnected}
              title={
                config?.hotkeys.save_replay
                  ? `Saves the last ${formatSeconds(config.buffer.duration_secs)} (${config.hotkeys.save_replay})`
                  : undefined
              }
              onClick={() => void triggerSaveReplay()}
            >
              <RotateCcw size={13} /> Save Replay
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

      {/* macOS Post-Update / Fresh-Install Ad-Hoc TCC Re-Grant Modal */}
      {macPermissions?.post_update_regrant_recommended && (
        <div
          className="modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-labelledby="tcc-modal-title"
        >
          <div className="panel confirm-dialog">
            <h3 id="tcc-modal-title">Re-enable macOS Capture Permissions</h3>
            <p>
              Because macOS release builds are ad-hoc signed, ensure{' '}
              <strong>Screen Recording</strong> and <strong>System Audio Recording</strong> are
              enabled (or toggled off and back on after updating) in System Settings.
            </p>
            <div className="stack" style={{ gap: 8 }}>
              <button
                type="button"
                className="button"
                onClick={() => {
                  if (isTauriRuntime()) {
                    void openShellUrl(macPermissions.screen_settings_url).catch((err) =>
                      pushToast('error', String(err)),
                    );
                  }
                }}
              >
                <ExternalLink size={13} /> Open Screen Recording Settings
              </button>
              <button
                type="button"
                className="button"
                onClick={() => {
                  if (isTauriRuntime()) {
                    void openShellUrl(macPermissions.audio_settings_url).catch((err) =>
                      pushToast('error', String(err)),
                    );
                  }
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
              <span style={{ flex: 1 }}>{t.message}</span>
              <button
                type="button"
                className="icon-button"
                aria-label="Dismiss notification"
                onClick={() => dismissToast(t.id)}
              >
                <X size={12} />
              </button>
            </div>
          ))}
        </div>
      )}
    </div>
  );
};

export default App;
