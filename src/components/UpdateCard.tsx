import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import { Download, ExternalLink, RefreshCw } from 'lucide-react';
import {
  AUTO_UPDATE_LABEL,
  autoUpdateDescription,
  describeAutoUpdate,
  useAutoUpdate,
} from '../lib/autoUpdate';
import { isTauriRuntime } from '../lib/tauri';

/** The update the background check found, so Settings opens with its Install button ready. */
let backgroundUpdate: UpdateFeedStatus | null = null;

/** Background check for the update notice; returns the newer version or null. */
export async function checkUpdateInBackground(): Promise<string | null> {
  const res = await invoke<UpdateFeedStatus>('check_update_feed');
  if (!res.available || !res.version) return null;
  backgroundUpdate = res;
  return res.version;
}

export interface UpdateFeedStatus {
  available: boolean;
  version: string | null;
  notes: string | null;
}

interface UpdateProgressPayload {
  downloaded: number;
  total: number | null;
  finished: boolean;
}

interface UpdateCardProps {
  appName: string;
  currentVersion: string;
  releasesUrl: string;
  onError?: (err: unknown, context: string) => void;
}

function formatBytes(bytes: number): string {
  if (bytes < 1024) return `${bytes} B`;
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(1)} KB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
  return `${(bytes / 1024 ** 3).toFixed(2)} GB`;
}

export const UpdateCard: React.FC<UpdateCardProps> = ({
  appName,
  currentVersion,
  releasesUrl,
  onError,
}) => {
  const [checking, setChecking] = useState(false);
  const [installing, setInstalling] = useState(false);
  const [status, setStatus] = useState<UpdateFeedStatus | null>(backgroundUpdate);
  const [progress, setProgress] = useState<UpdateProgressPayload | null>(null);
  const autoUpdate = useAutoUpdate(onError);
  const autoUpdateLine = describeAutoUpdate(autoUpdate.status);

  useEffect(() => {
    if (!isTauriRuntime()) return;
    let active = true;
    let unlisten: (() => void) | undefined;
    void listen<UpdateProgressPayload>('desktop-update-progress', (ev) => {
      if (active) setProgress(ev.payload);
    })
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

  const checkForUpdates = async () => {
    if (!isTauriRuntime()) {
      setStatus({
        available: false,
        version: null,
        notes: 'Updates work in the desktop app.',
      });
      return;
    }
    setChecking(true);
    try {
      const res = await invoke<UpdateFeedStatus>('check_update_feed');
      setStatus(res);
    } catch (err) {
      onError?.(err, "Couldn't check for updates");
    } finally {
      setChecking(false);
    }
  };

  const installingRef = React.useRef(false);

  const installUpdate = async () => {
    if (installingRef.current) return;
    installingRef.current = true;
    setInstalling(true);
    setProgress(null);
    try {
      await invoke<void>('install_native_update');
    } catch (err) {
      onError?.(err, 'Update failed');
      installingRef.current = false;
      setInstalling(false);
      setProgress(null);
    }
  };

  return (
    <div className="card">
      <div className="card-body">
        <div className="row-between" style={{ flexWrap: 'wrap', gap: 12 }}>
          <div>
            <div style={{ fontWeight: 500, fontSize: 13 }}>
              {appName} v{currentVersion}
            </div>
            <div className="muted" style={{ fontSize: 12, marginTop: 2 }}>
              Updates download from GitHub and install safely.
            </div>
          </div>
          <div className="row" style={{ gap: 8 }}>
            <button
              type="button"
              className="button"
              onClick={() => {
                if (!isTauriRuntime()) {
                  window.open(releasesUrl, '_blank', 'noopener,noreferrer');
                  return;
                }
                void openShellUrl(releasesUrl).catch((err) =>
                  onError?.(err, "Couldn't open GitHub"),
                );
              }}
            >
              <ExternalLink size={14} /> Release Notes
            </button>
            <button
              type="button"
              className="button button-primary"
              disabled={checking || installing}
              onClick={() => void checkForUpdates()}
            >
              <RefreshCw size={14} /> {checking ? 'Checking…' : 'Check for Updates'}
            </button>
          </div>
        </div>

        {isTauriRuntime() && (
          <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
            <label className="toggle-row" style={{ marginBottom: 0 }}>
              <div>
                <div>{AUTO_UPDATE_LABEL}</div>
                <div className="toggle-description">{autoUpdateDescription(appName)}</div>
              </div>
              <input
                type="checkbox"
                className="toggle-switch"
                disabled={!autoUpdate.status}
                checked={autoUpdate.status?.enabled ?? false}
                onChange={(e) => void autoUpdate.setEnabled(e.target.checked)}
              />
            </label>
            {autoUpdateLine && (
              <div className="muted" style={{ fontSize: 12, marginTop: 4 }} role="status">
                {autoUpdateLine}
              </div>
            )}
          </div>
        )}

        {status && (
          <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
            {status.available && status.version ? (
              <div className="stack" style={{ gap: 10 }}>
                <div className="row-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <div className="row" style={{ gap: 8 }}>
                    <span className="badge badge-ok">Update ready</span>
                    <strong style={{ fontSize: 13 }}>v{status.version}</strong>
                  </div>
                  <button
                    type="button"
                    className="button button-primary"
                    disabled={installing}
                    onClick={() => void installUpdate()}
                  >
                    <Download size={14} />{' '}
                    {installing
                      ? progress?.finished
                        ? 'Restarting…'
                        : progress?.total
                          ? `Downloading ${Math.min(100, Math.round((progress.downloaded / progress.total) * 100))}%`
                          : `Downloading (${formatBytes(progress?.downloaded ?? 0)})…`
                      : 'Install Update'}
                  </button>
                </div>
                {status.notes && (
                  <pre
                    className="mono muted"
                    style={{
                      fontSize: 12,
                      whiteSpace: 'pre-wrap',
                      margin: 0,
                      padding: 10,
                      borderRadius: 8,
                      background: 'rgba(255,255,255,0.03)',
                    }}
                  >
                    {status.notes}
                  </pre>
                )}
              </div>
            ) : (
              <div className="muted" style={{ fontSize: 12 }}>
                {status.notes ?? "You're up to date."}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
