import React, { useEffect, useState } from 'react';
import { Download, HardDrive, Trash2 } from 'lucide-react';
import { formatBytes } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { ClipRecord } from '../types/ipc';

const PRESET_NAMES: Record<string, string> = {
  original_quality: 'Full quality',
  discord10_mb: 'Discord 10 MB',
  discord25_mb: 'Discord 25 MB',
  discord50_mb: 'Discord 50 MB',
  gif: 'GIF',
  animated_webp: 'WebP',
  audio_mp3: 'MP3 audio',
  audio_wav: 'WAV audio',
  lossless_smart_cut: 'Trim original',
  lossless_keyframe_copy: 'Trim original',
};

const STATUS_NAMES: Record<string, string> = {
  queued: 'Waiting',
  running: 'Exporting',
  paused: 'Paused while gaming',
  completed: 'Done',
  failed: 'Failed',
  cancelled: 'Cancelled',
};

function fileName(path: string): string {
  const parts = path.split(/[\\/]/);
  return parts[parts.length - 1] || path;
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
      pushToast('info', 'Moved to Recently Deleted.');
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
          <div className="view-subtitle">Your exports and how much space your clips use</div>
        </div>
      </div>

      <div className="section-title">Exports</div>
      {exportJobs.length === 0 ? (
        <div className="empty-state">
          <Download size={26} />
          <div className="empty-state-title">No exports yet</div>
          <div className="empty-state-description">
            Open a clip and press Export to make a full-quality copy, a Discord-sized video, a GIF
            or an audio file.
          </div>
        </div>
      ) : (
        <div className="data-table-wrap">
          <table className="data-table">
            <thead>
              <tr>
                <th>Type</th>
                <th>Status</th>
                <th>Progress</th>
                <th>File</th>
              </tr>
            </thead>
            <tbody>
              {exportJobs.map((job) => (
                <tr key={job.id}>
                  <td>{PRESET_NAMES[job.preset] ?? job.preset}</td>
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
                      {STATUS_NAMES[job.status] ?? job.status}
                    </span>
                    {job.error_message && (
                      <div className="muted" style={{ fontSize: 11, marginTop: 3 }}>
                        {job.error_message}
                      </div>
                    )}
                  </td>
                  <td className="tabular">{Math.round(job.progress_pct)}%</td>
                  <td className="muted" title={job.output_path}>
                    {fileName(job.output_path)}
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        </div>
      )}

      <div className="section-title">
        Space Used ({formatBytes(totalBytes)} total)
      </div>
      <div className="card">
        {storage.length === 0 ? (
          <div className="card-body muted row" style={{ gap: 8 }}>
            <HardDrive size={15} /> No clips yet.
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
          Old clips you never opened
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
            No unopened clips older than {cleanupDays} days.
          </div>
        ) : (
          candidates.map((clip) => (
            <div key={clip.id} className="folder-row">
              <div className="stack">
                <strong>{clip.game_name}</strong>
                <span className="muted" title={clip.file_path}>
                  {fileName(clip.file_path)}
                </span>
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
