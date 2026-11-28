import React, { useEffect, useState } from 'react';
import { Download, HardDrive, Trash2 } from 'lucide-react';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { ClipRecord } from '../types/ipc';

function formatBytes(bytes: number): string {
  if (bytes < 1024 ** 2) return `${(bytes / 1024).toFixed(0)} KB`;
  if (bytes < 1024 ** 3) return `${(bytes / 1024 ** 2).toFixed(1)} MB`;
  return `${(bytes / 1024 ** 3).toFixed(2)} GB`;
}

export const ExportsAndStorageView: React.FC = () => {
  const { exportJobs, storage, refreshLibrary, pushToast } = useStudioStore();
  const [cleanupDays, setCleanupDays] = useState(30);
  const [candidates, setCandidates] = useState<ClipRecord[]>([]);

  useEffect(() => {
    if (!api.isTauriRuntime()) return;
    let cancelled = false;
    void api
      .listCleanupCandidates(cleanupDays)
      .then((list) => {
        if (!cancelled) setCandidates(list);
      })
      .catch(() => {
        if (!cancelled) setCandidates([]);
      });
    return () => {
      cancelled = true;
    };
  }, [cleanupDays, storage]);

  const totalBytes = storage.reduce((acc, s) => acc + s.total_bytes, 0);

  const handleTrashCandidate = async (clipId: string) => {
    try {
      await api.softDeleteClip(clipId);
      pushToast('info', 'Moved unwatched clip to Recently Deleted.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  return (
    <div className="view-content">
      <div className="view-header">
        <div>
          <h2>Exports &amp; Storage</h2>
          <div className="view-subtitle">
            Persistent SQLite background export queue, per-game storage breakdown, and unwatched
            cleanup
          </div>
        </div>
      </div>

      <div className="section-title">Background Export Queue</div>
      {exportJobs.length === 0 ? (
        <div className="empty-state">
          <Download size={26} />
          <div className="empty-state-title">Export queue is empty</div>
          <div className="empty-state-description">
            Open any clip in the Editor to queue Discord 10/25/50 MB AV1 exports, HDR-to-SDR
            tonemapped videos, GIFs, or soundboard audio.
          </div>
        </div>
      ) : (
        <div className="data-table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>Preset</th>
                <th>Status</th>
                <th>Progress</th>
                <th>Output</th>
              </tr>
            </thead>
            <tbody>
              {exportJobs.map((job) => (
                <tr key={job.id}>
                  <td className="mono">{job.preset}</td>
                  <td>
                    <span
                      className={`badge ${
                        job.status === 'completed'
                          ? 'badge-ok'
                          : job.status === 'failed'
                            ? 'badge-danger'
                            : job.status === 'paused'
                              ? 'badge-warn'
                              : 'badge-info'
                      }`}
                    >
                      {job.status}
                    </span>
                    {job.error_message && (
                      <div className="muted" style={{ fontSize: 11, marginTop: 3 }}>
                        {job.error_message}
                      </div>
                    )}
                  </td>
                  <td className="tabular">{Math.round(job.progress_pct)}%</td>
                  <td className="mono muted">{job.output_path}</td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      <div className="section-title">
        Per-Game Storage Breakdown ({formatBytes(totalBytes)} total)
      </div>
      <div className="card">
        {storage.length === 0 ? (
          <div className="card-body muted row" style={{ gap: 8 }}>
            <HardDrive size={15} /> No clips indexed yet.
          </div>
        ) : (
          storage.map((entry) => {
            const pct = totalBytes > 0 ? (entry.total_bytes / totalBytes) * 100 : 0;
            return (
              <div key={entry.game_name} className="folder-row">
                <div className="stack" style={{ gap: 6 }}>
                  <div className="row-between">
                    <strong>{entry.game_name}</strong>
                    <span className="muted tabular">
                      {entry.clip_count} clips · {formatBytes(entry.total_bytes)}
                    </span>
                  </div>
                  <div className="progress-bar">
                    <div style={{ width: `${Math.max(2, pct)}%` }} />
                  </div>
                </div>
              </div>
            );
          })
        )}
      </div>

      <div className="row-between" style={{ marginTop: 24, marginBottom: 10 }}>
        <div className="section-title" style={{ margin: 0 }}>
          Unwatched &amp; Unedited Cleanup Filter
        </div>
        <div className="segmented-control">
          {[30, 60].map((d) => (
            <button
              key={d}
              type="button"
              className="button"
              aria-pressed={cleanupDays === d}
              onClick={() => setCleanupDays(d)}
            >
              Older than {d} days
            </button>
          ))}
        </div>
      </div>

      <div className="card">
        {candidates.length === 0 ? (
          <div className="card-body muted">
            No unwatched, unedited clips older than {cleanupDays} days.
          </div>
        ) : (
          candidates.map((clip) => (
            <div key={clip.id} className="folder-row">
              <div className="stack">
                <strong>{clip.game_name}</strong>
                <span className="mono muted">{clip.file_path}</span>
              </div>
              <div className="row" style={{ gap: 8 }}>
                <span className="badge tabular">{formatBytes(clip.file_size_bytes)}</span>
                <button
                  type="button"
                  className="button"
                  onClick={() => void handleTrashCandidate(clip.id)}
                >
                  <Trash2 size={13} /> Move to Trash
                </button>
              </div>
            </div>
          ))
        )}
      </div>
    </div>
  );
};
