import { SaveActivity } from './components/SaveCards';
import { QuickShareHost } from './components/QuickShare';
import React, { useEffect } from 'react';
import { listen } from '@tauri-apps/api/event';
import { getCurrentWindow } from '@tauri-apps/api/window';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import {
  Download,
  ExternalLink,
  Film,
  FolderOpen,
  Plus,
  Radio,
  RotateCcw,
  Settings,
  Star,
  Trash2,
} from 'lucide-react';
import { EditorView } from './components/EditorView';
import { ExportsAndStorageView } from './components/ExportsAndStorageView';
import { LibraryView } from './components/LibraryView';
import { LiveBufferView } from './components/LiveBufferView';
import { SettingsView } from './components/SettingsView';
import { TrashView } from './components/TrashView';
import type { UpdateFeedStatus } from './components/UpdateSettingsCard';
import { invoke } from '@tauri-apps/api/core';
import { UpdateNotice } from './components/UpdateNotice';
import {
  ensureWindowStateWatcher,
  isWindowsPlatform,
  WindowsCaptionButtons,
} from './components/WindowControls';
import { displayHotkey, formatSeconds, formatClock } from './lib/format';
import * as api from './lib/tauri';
import { isTauriRuntime } from './lib/tauri';
import { useStudioStore, type StudioView } from './store/useStudioStore';
import { WhatsNewNotice } from './components/WhatsNewNotice';
import { FeedbackHost } from './components/Feedback';
import { ContextMenuHost } from './components/ContextMenu';
import { pageKey, pageTarget } from './lib/lastPage';

const OTHER_NAV: Array<{
  id: StudioView;
  label: string;
  icon: React.ComponentType<{ size?: number }>;
}> = [
  { id: 'live', label: 'Recorder', icon: Radio },
  { id: 'exports', label: 'Exports', icon: Download },
];

const SETTINGS_NAV = { id: 'settings' as const, label: 'Settings', icon: Settings };

function formatStateLabel(state: string | undefined, filling: boolean): string {
  switch (state) {
    case 'buffering':
      return filling ? 'Filling' : 'Ready';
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

/** Background check for the update notice; returns the newer version or null. */
async function checkUpdateInBackground(): Promise<string | null> {
  const res = await invoke<UpdateFeedStatus>('check_update_feed');
  return res.available && res.version ? res.version : null;
}

let lastPageRestored = false;

/** Opens the screen the window was on last time, then keeps track of where it is. */
function restoreLastPage() {
  if (lastPageRestored || !isTauriRuntime()) return;
  lastPageRestored = true;
  const s = useStudioStore.getState();
  // Only if nothing has moved the window yet (a clip notice can open the editor first).
  if (s.config && s.activeView === 'library' && s.libraryScope === 'all') {
    const target = pageTarget(s.config.last_page, {
      clip: (id) => s.clips.some((c) => c.id === id),
      collection: (id) => s.collections.some((c) => c.id === id),
    });
    if (target?.kind === 'library') s.showLibrary(target.scope);
    else if (target?.kind === 'editor') s.openClipInEditor(target.clipId);
    else if (target?.kind === 'view') s.setActiveView(target.view);
  }
  let saved = pageKey(useStudioStore.getState());
  let timer: number | undefined;
  useStudioStore.subscribe((state) => {
    const key = pageKey(state);
    if (key === saved) return;
    saved = key;
    window.clearTimeout(timer);
    timer = window.setTimeout(() => void api.setLastPage(key).catch(() => {}), 500);
  });
}

export const App: React.FC = () => {
  const {
    activeView,
    libraryScope,
    showLibrary,
    clips,
    unseenClipIds,
    syncHighlightedNewClips,
    trashedClips,
    collections,
    refreshLibrary: reloadLibrary,
    appInfo,
    daemonConnected,
    cameraUnconfirmed,
    daemonStatus,
    macPermissions,
    setActiveView,
    hydrate,
    refreshDaemon,
    refreshLibrary,
    openClipInEditor,
    refreshMacPermissions,
    requestMacPermission,
    resetMacPermissions,
    restartApp,
    dismissMacPostUpdateModal,
    pushToast,
    triggerSaveReplay,
    toggleRecording,
    recordingBusy,
    config,
  } = useStudioStore();

  const isWin =
    isTauriRuntime() && (appInfo ? appInfo.platform === 'windows' : isWindowsPlatform());

  useEffect(() => {
    ensureWindowStateWatcher();
    void hydrate().then(restoreLastPage);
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

  // Non-overlapping chained daemon polling (1s while visible so voice/hotkey clips pop into
  // the Clips grid immediately; paused whenever the window is hidden) + bounded auto-recovery if
  // the headless daemon exited or failed to come up after an update.
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let cancelled = false;
    let timerId = 0;
    let offlinePolls = 0;
    let autoRecoverAttempts = 0;
    const scheduleNext = () => {
      // Reuse the non-overlapping poll for the input meter. Never increase
      // the background rate when the window is hidden or the test ends.
      const { activeView, daemonStatus, windowHidden } = useStudioStore.getState();
      const measuring = activeView === 'settings' && (daemonStatus?.voice_test?.[0] ?? 0) > 0;
      const intervalMs = measuring && !windowHidden && !document.hidden ? 250 : 1000;
      timerId = window.setTimeout(() => {
        if (cancelled) return;
        if (document.hidden || useStudioStore.getState().windowHidden) {
          scheduleNext();
          return;
        }
        void refreshDaemon()
          .then(() => {
            if (cancelled) return;
            if (useStudioStore.getState().daemonConnected) {
              offlinePolls = 0;
              autoRecoverAttempts = 0;
            } else {
              offlinePolls += 1;
              const backoffPolls = 4 * Math.pow(2, autoRecoverAttempts);
              if (autoRecoverAttempts < 3 && offlinePolls >= backoffPolls) {
                offlinePolls = 0;
                autoRecoverAttempts += 1;
                void useStudioStore.getState().startDaemon();
              }
            }
          })
          .finally(() => {
            if (!cancelled) scheduleNext();
          });
      }, intervalMs);
    };
    scheduleNext();

    return () => {
      cancelled = true;
      window.clearTimeout(timerId);
    };
  }, [refreshDaemon]);

  // Pick up clips saved while the window was closed/hidden to tray immediately on reopen,
  // refresh macOS permission badges when returning from System Settings,
  // and clear visit-only New badges once hidden if all new clips were already seen.
  useEffect(() => {
    let lastFocusRefresh = Date.now();
    let nativeHidden = false;
    let observed = false;
    let active = true;
    let unlisten: (() => void) | undefined;

    const onFocus = () => {
      if (document.hidden) return;
      observed = true;
      nativeHidden = false;
      if (useStudioStore.getState().windowHidden) {
        onVisibilityChange();
        return;
      }
      if (useStudioStore.getState().appInfo?.platform === 'mac_os') {
        void refreshMacPermissions();
      }
      if (Date.now() - lastFocusRefresh < 5000) return;
      lastFocusRefresh = Date.now();
      void refreshLibrary();
    };
    const onVisibilityChange = () => {
      const windowHidden = nativeHidden || document.hidden;
      if (useStudioStore.getState().windowHidden === windowHidden) return;
      useStudioStore.setState({ windowHidden });
      if (windowHidden) {
        // Minimized or hidden to tray. Losing focus on a second monitor
        // keeps playback running. The player also pauses its synced stems.
        document.querySelectorAll<HTMLMediaElement>('video,audio').forEach((media) => {
          if (!media.paused) media.pause();
        });
        syncHighlightedNewClips();
      } else {
        lastFocusRefresh = Date.now();
        void refreshDaemon();
        void refreshLibrary();
        if (useStudioStore.getState().appInfo?.platform === 'mac_os') {
          void refreshMacPermissions();
        }
      }
    };
    window.addEventListener('focus', onFocus);
    document.addEventListener('visibilitychange', onVisibilityChange);
    onVisibilityChange();
    if (isWin) {
      // A tray start can precede the listener. Read the native state once
      // after subscribing and ignore the snapshot if a newer event won.
      void listen<boolean>('studio-window-hidden', ({ payload }) => {
        if (!active) return;
        observed = true;
        nativeHidden = payload;
        onVisibilityChange();
      })
        .then(async (off) => {
          if (!active) return off();
          unlisten = off;
          const win = getCurrentWindow();
          const [visible, minimized] = await Promise.all([win.isVisible(), win.isMinimized()]);
          if (!active || observed) return;
          nativeHidden = visible === false || minimized === true;
          onVisibilityChange();
        })
        .catch(() => {}); // Browser visibility and focus events remain available.
    }
    return () => {
      active = false;
      unlisten?.();
      window.removeEventListener('focus', onFocus);
      document.removeEventListener('visibilitychange', onVisibilityChange);
    };
  }, [isWin, refreshDaemon, refreshLibrary, refreshMacPermissions, syncHighlightedNewClips]);

  // React immediately when the corner post-clip toast requests opening a clip or when background
  // saves finish while the main window is open.
  useEffect(() => {
    if (!isTauriRuntime()) return;
    let active = true;
    const unlisteners: Array<() => void> = [];
    void listen<string>('open-clip-in-editor', (ev) => {
      const clipId = ev.payload;
      if (!active || !clipId) return;
      void refreshLibrary().then(() => {
        if (active) openClipInEditor(clipId);
      });
    }).then((fn) => {
      if (!active) fn();
      else unlisteners.push(fn);
    });
    void listen<[number, number] | null>('clips-updated', ({ payload }) => {
      if (!active || document.hidden || useStudioStore.getState().windowHidden) return;
      const status = useStudioStore.getState().daemonStatus;
      if (!payload || !status) {
        // Edits from other windows carry no save counter.
        void refreshLibrary();
        return;
      }
      const [pid, saved] = payload;
      if (status.pid !== pid || saved > (status.clips_saved ?? 0) || status.game_in_foreground) {
        void refreshDaemon();
      }
    }).then((fn) => {
      if (!active) fn();
      else unlisteners.push(fn);
    });
    return () => {
      active = false;
      unlisteners.forEach((u) => u());
    };
  }, [refreshLibrary, refreshDaemon, openClipInEditor]);

  // Escape dismisses macOS TCC modal
  useEffect(() => {
    if (!macPermissions?.post_update_regrant_recommended) return;
    const onKey = (e: KeyboardEvent) => {
      if (e.key === 'Escape') void dismissMacPostUpdateModal();
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [macPermissions?.post_update_regrant_recommended, dismissMacPostUpdateModal]);

  // Command+comma on a Mac, Ctrl+comma on Windows: opens Settings, like other desktop apps.
  useEffect(() => {
    const onKey = (e: KeyboardEvent) => {
      if (e.key !== ',' || e.repeat || e.altKey || e.shiftKey || !(e.metaKey || e.ctrlKey)) return;
      e.preventDefault();
      setActiveView('settings');
    };
    window.addEventListener('keydown', onKey);
    return () => window.removeEventListener('keydown', onKey);
  }, [setActiveView]);

  const [newCollectionName, setNewCollectionName] = React.useState<string | null>(null);

  const creatingRef = React.useRef(false);
  const createCollection = async () => {
    if (creatingRef.current) return;
    const name = (newCollectionName ?? '').trim();
    if (!name) {
      setNewCollectionName(null);
      return;
    }
    creatingRef.current = true;
    try {
      const created = await api.createCollection(name);
      setNewCollectionName(null);
      await reloadLibrary();
      showLibrary(`col:${created.id}`);
    } catch (err) {
      pushToast('error', String(err));
    } finally {
      creatingRef.current = false;
    }
  };

  const frameClass = `app-window-frame studio-shell ${isWin ? 'windows-caption' : 'native-titlebar'}`;
  const favoriteCount = React.useMemo(
    () => clips.reduce((acc, c) => acc + (c.is_favorite ? 1 : 0), 0),
    [clips],
  );
  const libraryItem = (
    key: string,
    label: string,
    icon: React.ReactNode,
    active: boolean,
    onClick: () => void,
    count?: number,
  ) => (
    <button
      key={key}
      type="button"
      className={`nav-item nav-sub ${active ? 'is-active' : ''}`}
      aria-current={active ? 'page' : undefined}
      onClick={onClick}
    >
      {icon}
      <span className="nav-label">{label}</span>
      {count !== undefined && count > 0 && (
        <span className="nav-count tabular" aria-hidden="true">
          {count}
        </span>
      )}
    </button>
  );

  const navButton = ({ id, label, icon: Icon }: (typeof OTHER_NAV)[number]) => (
    <button
      key={id}
      type="button"
      className={`nav-item ${activeView === id ? 'is-active' : ''}`}
      aria-current={activeView === id ? 'page' : undefined}
      onClick={() => setActiveView(id)}
    >
      <Icon size={15} />
      <span className="nav-label">{label}</span>
    </button>
  );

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
          <button
            type="button"
            className={`nav-item ${activeView === 'library' && libraryScope === 'all' ? 'is-active' : ''}`}
            aria-current={activeView === 'library' && libraryScope === 'all' ? 'page' : undefined}
            onClick={() => showLibrary('all')}
          >
            <Film size={15} />
            <span className="nav-label">Clips</span>
            {unseenClipIds.length > 0 ? (
              <span
                className="nav-new-pill"
                aria-label={`${unseenClipIds.length} new ${unseenClipIds.length === 1 ? 'clip' : 'clips'}`}
              >
                {unseenClipIds.length === 1 ? 'New' : `${unseenClipIds.length} new`}
              </span>
            ) : (
              clips.length > 0 && (
                <span className="nav-count tabular" aria-hidden="true">
                  {clips.length}
                </span>
              )
            )}
          </button>
          {libraryItem(
            'fav',
            'Favorites',
            <Star size={13} />,
            activeView === 'library' && libraryScope === 'favorites',
            () => showLibrary('favorites'),
            favoriteCount,
          )}
          {collections.map((col) =>
            libraryItem(
              col.id,
              col.name,
              <FolderOpen size={13} />,
              activeView === 'library' && libraryScope === `col:${col.id}`,
              () => showLibrary(`col:${col.id}`),
              col.clip_count,
            ),
          )}
          {newCollectionName === null ? (
            <button
              type="button"
              className="nav-item nav-sub nav-quiet"
              onClick={() => setNewCollectionName('')}
            >
              <Plus size={13} />
              <span className="nav-label">New Collection</span>
            </button>
          ) : (
            <form
              className="nav-sub-form"
              onSubmit={(e) => {
                e.preventDefault();
                void createCollection();
              }}
            >
              <input
                autoFocus
                className="text-input"
                aria-label="New collection name"
                placeholder="Collection name"
                maxLength={80}
                value={newCollectionName}
                onChange={(e) => setNewCollectionName(e.target.value)}
                onBlur={() => void createCollection()}
                onKeyDown={(e) => {
                  if (e.key === 'Escape') setNewCollectionName(null);
                }}
              />
            </form>
          )}
          {libraryItem(
            'trash',
            'Recently Deleted',
            <Trash2 size={13} />,
            activeView === 'trash',
            () => setActiveView('trash'),
            trashedClips.length,
          )}

          <div className="nav-divider" />

          {OTHER_NAV.map(navButton)}

          <div className="sidebar-spacer" />

          <button
            type="button"
            className={`sidebar-resources ${activeView === 'live' ? 'is-active' : ''}`}
            onClick={() => {
              setActiveView('live');
              void refreshDaemon();
            }}
          >
            {(() => {
              const st = daemonStatus?.state;
              const replayOn = daemonStatus?.replay_enabled !== false;
              const permBlocked = daemonStatus?.screen_permission_missing === true;
              const dotClass = !daemonConnected
                ? 'is-off'
                : permBlocked
                  ? 'is-warn'
                  : st === 'recording_session'
                    ? 'is-recording'
                    : st === 'buffering' && replayOn
                      ? 'is-connected'
                      : st === 'idle' || !replayOn
                        ? 'is-off'
                        : 'is-warn';
              const micMuted = daemonStatus?.privacy_mode_active ?? false;
              return (
                <>
                  <div className="resource-row">
                    <span>Recorder</span>
                    <span className="resource-status">
                      <span className={`ws-dot ${dotClass}`} />
                      {!daemonConnected
                        ? 'Off'
                        : permBlocked
                          ? 'Needs permission'
                          : daemonStatus?.health?.display_missing
                            ? 'Waiting for display'
                            : daemonStatus?.health?.capture_retrying
                              ? 'Retrying capture'
                              : formatStateLabel(
                                  st,
                                  !!daemonStatus &&
                                    daemonStatus.buffer.buffered_secs <
                                      daemonStatus.buffer.target_secs,
                                )}
                    </span>
                  </div>
                  <div className="resource-row">
                    <span>Replay</span>
                    <span className="resource-status">
                      {!daemonConnected || !daemonStatus
                        ? 'Off'
                        : permBlocked
                          ? 'Waiting'
                          : daemonStatus.replay_pause
                            ? 'Paused'
                            : !replayOn
                              ? 'Off'
                              : formatClock(
                                  1000 *
                                    Math.min(
                                      daemonStatus.buffer.target_secs,
                                      Math.floor(daemonStatus.buffer.buffered_secs),
                                    ),
                                ) +
                                ' / ' +
                                formatClock(1000 * daemonStatus.buffer.target_secs)}
                    </span>
                  </div>
                  <div className="resource-row">
                    <span>Mic</span>
                    <span className="resource-status">
                      <span
                        className={`ws-dot ${!daemonConnected ? 'is-off' : micMuted ? 'is-warn' : 'is-connected'}`}
                      />
                      {!daemonConnected ? 'Off' : micMuted ? 'Muted' : 'On'}
                    </span>
                  </div>
                  {((daemonStatus?.facecam && daemonStatus?.facecam?.state !== 'off') ||
                    (!daemonStatus?.facecam &&
                      (cameraUnconfirmed ||
                        config?.facecam?.replay ||
                        config?.facecam?.recording))) && (
                    <div className="resource-row">
                      <span>Camera</span>
                      <span className="resource-status">
                        <span
                          className={
                            'ws-dot ' +
                            (daemonStatus?.facecam?.state === 'live' ? 'is-connected' : 'is-warn')
                          }
                        />
                        {daemonStatus?.facecam?.state === 'live'
                          ? 'On'
                          : daemonStatus?.facecam?.state === 'starting'
                            ? 'Starting'
                            : daemonStatus?.facecam?.state === 'stopping'
                              ? 'Stopping'
                              : !daemonStatus?.facecam
                                ? 'Unknown'
                                : 'Unavailable'}
                      </span>
                    </div>
                  )}
                </>
              );
            })()}
          </button>
          {navButton(SETTINGS_NAV)}
        </nav>
      </aside>

      <div className="workspace">
        <header className="workspace-header" data-tauri-drag-region>
          {activeView === 'editor' && (
            <div className="workspace-title" data-tauri-drag-region>
              Edit Clip
            </div>
          )}
          <div className="workspace-controls">
            {!daemonConnected && (
              <button
                type="button"
                className="badge badge-warn"
                style={{ cursor: 'pointer', border: 'none' }}
                title="Open Recorder and check status"
                onClick={() => {
                  setActiveView('live');
                  void refreshDaemon();
                }}
              >
                Recorder off
              </button>
            )}
            {daemonStatus?.state === 'recording_session' && (
              <button
                className="button stop-mini"
                disabled={recordingBusy}
                onClick={() => void toggleRecording()}
              >
                <span className="record-dot" />
                {formatClock((daemonStatus.recording_secs ?? 0) * 1000)} · Stop &amp; Save
              </button>
            )}
            <SaveActivity />
            <button
              type="button"
              className="button button-primary"
              disabled={
                !daemonConnected ||
                !!daemonStatus?.replay_pause ||
                daemonStatus?.replay_enabled === false
              }
              title={
                daemonStatus?.replay_enabled === false
                  ? 'Turn Instant Replay on in the Recorder tab first'
                  : config?.hotkeys.save_replay
                    ? `Save the last ${formatSeconds(config.buffer.duration_secs)} (${displayHotkey(config.hotkeys.save_replay, !isWin)})`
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
          <main
            className={`content-viewport ${activeView === 'editor' ? 'is-editor-viewport' : ''}`}
          >
            {activeView === 'library' && <LibraryView />}
            {activeView === 'editor' && <EditorView />}
            {activeView === 'live' && <LiveBufferView />}
            {activeView === 'exports' && <ExportsAndStorageView />}
            {activeView === 'trash' && <TrashView />}
            {activeView === 'settings' && <SettingsView />}
          </main>
        </div>
      </div>

      <QuickShareHost />
      {/* macOS Post-Update / Fresh-Install Ad-Hoc TCC Re-Grant Modal */}
      {macPermissions?.post_update_regrant_recommended && (
        <div
          className="modal-backdrop"
          role="dialog"
          aria-modal="true"
          aria-labelledby="tcc-modal-title"
        >
          <div className="panel confirm-dialog">
            <h3 id="tcc-modal-title">macOS Permissions Needed</h3>
            <p>
              Allow TruongClips in System Settings so screen, audio, mic, and global hotkeys work.
              Clicking an item resets any stale entry from an older update first. After turning
              Screen Recording or Input Monitoring on, click Restart TruongClips.
            </p>
            <div className="stack" style={{ gap: 8 }}>
              {(
                [
                  [
                    'screen',
                    'Screen Recording',
                    macPermissions.screen_recording,
                    macPermissions.screen_settings_url,
                  ],
                  [
                    'audio',
                    'System Audio',
                    macPermissions.system_audio,
                    macPermissions.audio_settings_url,
                  ],
                  [
                    'microphone',
                    'Microphone',
                    macPermissions.microphone,
                    macPermissions.mic_settings_url,
                  ],
                  [
                    'input_monitoring',
                    'Input Monitoring (Hotkeys)',
                    macPermissions.input_monitoring ?? 'granted',
                    macPermissions.input_monitoring_settings_url ||
                      'x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent',
                  ],
                ] as const
              ).map(([kind, label, state, url]) => (
                <button
                  key={label}
                  type="button"
                  className="button row-between"
                  onClick={() => {
                    if (!isTauriRuntime()) return;
                    void (async () => {
                      const updated =
                        state !== 'granted' ? await requestMacPermission(kind) : macPermissions;
                      const nextState =
                        kind === 'screen'
                          ? updated?.screen_recording
                          : kind === 'audio'
                            ? updated?.system_audio
                            : kind === 'microphone'
                              ? updated?.microphone
                              : updated?.input_monitoring;
                      if (nextState !== 'granted') {
                        await openShellUrl(url).catch((err) => pushToast('error', String(err)));
                      }
                    })();
                  }}
                >
                  <span className="row" style={{ gap: 6 }}>
                    <ExternalLink size={13} /> {label}
                  </span>
                  <span className={`badge ${state === 'granted' ? 'badge-ok' : 'badge-warn'}`}>
                    {state === 'granted' ? 'On' : 'Needed'}
                  </span>
                </button>
              ))}
            </div>
            <div className="confirm-actions">
              <button
                type="button"
                className="button button-quiet"
                onClick={() => void resetMacPermissions()}
              >
                Reset All
              </button>
              <button type="button" className="button" onClick={() => void restartApp()}>
                Restart TruongClips
              </button>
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

      <FeedbackHost />
      <ContextMenuHost onError={(err, title) => pushToast('error', `${title}: ${String(err)}`)} />
      <WhatsNewNotice appName="TruongClips" />
      <UpdateNotice
        appName="TruongClips"
        enabled={isTauriRuntime()}
        hidden={activeView === 'settings'}
        check={checkUpdateInBackground}
        onView={() => setActiveView('settings')}
      />
    </div>
  );
};

export default App;
