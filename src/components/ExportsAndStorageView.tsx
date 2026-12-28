import { useClipExport, useExportJobs, jobPercent, cancelRun } from '../lib/useClipExport';
import { readDraft, waitForWrites } from '../lib/editDrafts';
import { clipStorageBytes } from '../lib/framing';
import React, { useEffect, useState } from 'react';
import { Download, HardDrive, Trash2 } from 'lucide-react';
import { formatBytes } from '../lib/format';
import * as api from '../lib/tauri';
import { useStudioStore } from '../store/useStudioStore';
import type { ClipRecord, ExportJobRecord } from '../types/ipc';

const PRESET_NAMES: Record<string, string> = {
  original_quality: 'Full quality',
  discord10_mb: 'Discord 10 MB',
  discord_10mb: 'Discord 10 MB',
  discord25_mb: 'Discord 25 MB',
  discord_25mb: 'Discord 25 MB',
  discord50_mb: 'Discord 50 MB',
  discord_50mb: 'Discord 50 MB',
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

function ShareCache() {
  const [usage, setUsage] = useState<{ bytes: number; unused: number }>();
  const [clearing, setClearing] = useState(false);
  const id = useStudioStore((s) => s.shareClipId);
  const working = useExportJobs((s) => Object.keys(s.active).length > 0);
  useEffect(() => {
    let canceled = false;
    if (!working && !clearing && api.isTauriRuntime())
      void api
        .sharePreviewUsage()
        .then((u) => {
          if (!canceled) setUsage(u);
        })
        .catch(() => {});
    return () => {
      canceled = true;
    };
  }, [id, working, clearing]);
  if (!usage?.bytes) return null;
  return (
    <div className="row-between" style={{ marginTop: 12 }}>
      <span className="muted">Quick Share previews · {formatBytes(usage.bytes)}</span>
      <button
        className="button"
        disabled={working || clearing || !usage.unused}
        title="Saved files and open previews are kept."
        onClick={() => {
          setClearing(true);
          void api
            .sharePreviewUsage(true)
            .then((result) => {
              setUsage(result);
              if (result.unused)
                useStudioStore.getState().pushToast('info', 'Some previews are still in use.');
            })
            .catch((e) => useStudioStore.getState().pushToast('error', String(e)))
            .finally(() => setClearing(false));
        }}
      >
        Clear unused{usage.unused ? ' · ' + formatBytes(usage.unused) : ''}
      </button>
    </div>
  );
}

export const ExportsAndStorageView: React.FC = () => {
  const { exportJobs, storage, refreshLibrary, refreshExports, pushToast } = useStudioStore();
  useEffect(() => {
    void refreshExports();
  }, [refreshExports]);
  const { active, retries } = useExportJobs();
  const exporter = useClipExport();
  const running = Object.values(active).filter((r) => r.job);
  const byId = new Map(running.map((run) => [run.job!.id, run]));
  const jobs = [...running.map((r) => r.job!), ...exportJobs.filter((j) => !byId.has(j.id))];
  const retry = async (job: ExportJobRecord) => {
    const request = retries[job.id];
    if (!request || !request.sourceRevision || request.edit.burn_captions) {
      useStudioStore.getState().openClipInEditor(job.clip_id);
      return;
    }
    const { clipId, preset, edit, durationMs, sourceRevision } = request;
    try {
      await waitForWrites(clipId);
      if (readDraft(clipId, sourceRevision))
        throw new Error('Recover the unsaved changes in the editor first.');
      const extension = fileName(job.output_path).split('.').pop() || 'mp4';
      const out = await api.pickSavePath('Retry export', fileName(job.output_path), [
        { name: extension.toUpperCase(), extensions: [extension] },
      ]);
      if (!out) return;
      await exporter.run(clipId, preset, out, edit, { sourceRevision, durationMs });
      pushToast('success', 'Export done.');
    } catch (e) {
      if (String(e) === 'Canceled.') pushToast('info', 'Export canceled.');
      else pushToast('error', String(e));
    } finally {
      void refreshExports();
    }
  };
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
      if (!(await api.softDeleteClip(clipId))) throw new Error('Clip no longer available.');
      pushToast('info', 'Moved to Recently Deleted.');
      await refreshLibrary();
    } catch (err) {
      pushToast('error', String(err));
    }
  };

  return (
    <div className="view-content">
      <div className="view-header">
        <h2>Exports</h2>
      </div>

      {jobs.length === 0 ? (
        <div className="empty-state">
          <Download size={26} />
          <div className="empty-state-title">No exports yet</div>
          <div className="empty-state-description">Open a clip and press Export.</div>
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
                <th aria-label="Actions" />
              </tr>
            </thead>
            <tbody>
              {jobs.map((job) => {
                const run = byId.get(job.id);
                const canRetry =
                  retries[job.id]?.sourceRevision && !retries[job.id]?.edit.burn_captions;
                return (
                  <tr key={job.id} className="row-enter">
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
                        {run ? STATUS_NAMES.running : (STATUS_NAMES[job.status] ?? job.status)}
                      </span>
                      {job.error_message && (
                        <div className="muted" style={{ fontSize: 11, marginTop: 3 }}>
                          {job.error_message}
                        </div>
                      )}
                    </td>
                    <td className="tabular">
                      {run ? (
                        <progress
                          max={100}
                          value={jobPercent(run)}
                          aria-label="Export progress"
                          style={{ width: 80 }}
                        />
                      ) : (
                        Math.round(job.progress_pct) + '%'
                      )}
                    </td>
                    <td className="muted" title={job.output_path}>
                      {fileName(job.output_path)}
                    </td>
                    <td>
                      {run ? (
                        <button
                          className="button"
                          disabled={run.stopping}
                          onClick={() => void cancelRun(run.id)}
                        >
                          {run.stopping ? 'Canceling…' : 'Cancel'}
                        </button>
                      ) : job.status === 'completed' ? (
                        <button
                          className="button"
                          onClick={() =>
                            void api
                              .revealInFolder(job.output_path)
                              .catch((e) => pushToast('error', String(e)))
                          }
                        >
                          Show file
                        </button>
                      ) : (
                        ['failed', 'cancelled'].includes(job.status) && (
                          <button
                            className="button"
                            disabled={exporter.running}
                            onClick={() => void retry(job)}
                          >
                            {canRetry ? 'Retry' : 'Open editor'}
                          </button>
                        )
                      )}
                    </td>
                  </tr>
                );
              })}
            </tbody>
          </table>
        </div>
      )}

      <div className="section-title">Disk Space ({formatBytes(totalBytes)})</div>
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

      <ShareCache />
      <div className="row-between" style={{ marginTop: 24, marginBottom: 10 }}>
        <div className="section-title" style={{ margin: 0 }}>
          Unwatched Old Clips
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
              {d}+ days
            </button>
          ))}
        </div>
      </div>

      <div className="card">
        {candidates.length === 0 ? (
          <div className="card-body muted">None older than {cleanupDays} days.</div>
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
                <span className="badge tabular">{formatBytes(clipStorageBytes(clip))}</span>
                <button
                  type="button"
                  className="button"
                  onClick={() => void handleTrashCandidate(clip.id)}
                >
                  <Trash2 size={13} /> Delete
                </button>
              </div>
            </div>
          ))
        )}
      </div>
    </div>
  );
};
