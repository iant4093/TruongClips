import React, { useEffect, useState } from 'react';
import { invoke } from '@tauri-apps/api/core';
import { listen } from '@tauri-apps/api/event';
import { open as openShellUrl } from '@tauri-apps/plugin-shell';
import { Download, ExternalLink, RefreshCw } from 'lucide-react';
import { isTauriRuntime } from '../lib/tauri';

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
  const [status, setStatus] = useState<UpdateFeedStatus | null>(null);
  const [progress, setProgress] = useState<UpdateProgressPayload | null>(null);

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
        notes: 'Update checks require the native desktop app.',
      });
      return;
    }
    setChecking(true);
    try {
      const res = await invoke<UpdateFeedStatus>('check_update_feed');
      setStatus(res);
    } catch (err) {
      onError?.(err, 'Could not check for updates');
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
      onError?.(err, 'Update installation failed');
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
              Checks signed releases from GitHub Releases and quiesces active buffers before installing.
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
                  onError?.(err, 'Could not open GitHub Releases'),
                );
              }}
            >
              <ExternalLink size={14} /> GitHub Releases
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

        {status && (
          <div style={{ marginTop: 12, paddingTop: 12, borderTop: '1px solid var(--border)' }}>
            {status.available && status.version ? (
              <div className="stack" style={{ gap: 10 }}>
                <div className="row-between" style={{ flexWrap: 'wrap', gap: 8 }}>
                  <div className="row" style={{ gap: 8 }}>
                    <span className="badge badge-ok">Update Available</span>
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
                        ? 'Installing & Restarting…'
                        : progress?.total
                          ? `Downloading ${Math.min(100, Math.round((progress.downloaded / progress.total) * 100))}%`
                          : `Downloading (${formatBytes(progress?.downloaded ?? 0)})…`
                      : 'Download & Install Update'}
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
                {status.notes ?? `You are running the latest version (v${currentVersion}).`}
              </div>
            )}
          </div>
        )}
      </div>
    </div>
  );
};
