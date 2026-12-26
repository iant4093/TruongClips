import { useState } from 'react';
import { FolderOpen, AlertTriangle, Film, Undo2, X } from 'lucide-react';
import { captureControl, revealInFolder } from '../lib/tauri';
import { formatSeconds } from '../lib/format';
import { useStudioStore } from '../store/useStudioStore';
import type { SaveStatus } from '../types/ipc';

export const pending = (s: SaveStatus) => !['failed', 'ready', 'canceled'].includes(s.phase);
async function undo(id: string) {
  const { refreshDaemon, pushToast } = useStudioStore.getState();
  try {
    await captureControl('undo', id);
    await refreshDaemon();
  } catch (e) {
    pushToast('error', String(e));
  }
}

export const UndoVoiceSave = ({ id }: { id: string }) => {
  return (
    <button
      className="thumb-action undo-voice"
      title="Move this voice replay to Recently Deleted"
      onClick={(e) => {
        e.stopPropagation();
        void undo(id);
      }}
    >
      <Undo2 size={13} /> Undo
    </button>
  );
};

const stages: Record<SaveStatus['phase'], string> = {
  collecting: 'Capturing reactions',
  preparing: 'Preparing replay',
  queued: 'Queued',
  saving: 'Saving replay',
  finishing: 'Finalizing',
  finishing_facecam: 'Finishing facecam',
  indexing: 'Saved · Adding to library',
  ready: 'Saved',
  failed: 'Save failed',
  canceled: 'Canceled',
};

function stageLabel(job: SaveStatus) {
  if (job.phase === 'finishing' && job.session) return 'Finishing recording';
  if (job.phase === 'collecting')
    return stages.collecting + ' · ' + Math.ceil(job.remaining_ms / 1000) + 's';
  if (job.phase === 'saving' && job.progress_pct)
    return stages.saving + ' · ' + job.progress_pct + '%';
  return stages[job.phase];
}

export function SaveActivity() {
  const status = useStudioStore((s) => s.daemonStatus);
  const requested = useStudioStore((s) => s.pendingReplayRequests);
  const jobs = status?.saves?.filter((job) => pending(job) && job.phase !== 'indexing') ?? [];
  if (!jobs.length && !status?.saving_replay && !requested) return null;
  const count = Math.max(jobs.length, requested);
  const label =
    count > 1
      ? 'Saving ' + count + (jobs.some((job) => job.session) ? ' files' : ' replays')
      : jobs.length
        ? stageLabel(jobs[0])
        : 'Saving replay';
  return (
    <span className="badge badge-info" role="status" aria-live="polite">
      {label}…
    </span>
  );
}

export function SaveCards() {
  const status = useStudioStore((s) => s.daemonStatus);
  const count = useStudioStore((s) => s.pendingReplayRequests);
  const [hidden, setHidden] = useState<string[]>([]);
  const jobs = (status?.saves ?? []).filter((s) => pending(s) || s.phase === 'failed');
  const waiting = Math.max(0, count - jobs.filter((s) => !s.session && pending(s)).length);
  return (
    <>
      {Array.from({ length: waiting }, (_, i) => (
        <article className="selectable-card saving-card" key={'request' + i}>
          <div className="save-stage">
            <Film size={20} /> Requesting replay…
            <progress aria-label="Requesting replay" />
          </div>
          <strong>{status?.active_game ?? 'Desktop'}</strong>
        </article>
      ))}
      {jobs
        .filter((s) => !hidden.includes(s.id))
        .map((job) => {
          const failed = job.phase === 'failed';
          const index = job.phase === 'indexing';
          return (
            <article key={job.id} className="selectable-card saving-card">
              <div className="save-stage" role="status">
                {failed ? <AlertTriangle size={20} /> : <Film size={20} />}
                <strong>{stageLabel(job)}</strong>
                {!failed && !index && (
                  <progress
                    aria-label={stages[job.phase]}
                    max={job.phase === 'collecting' ? job.wait_ms || 1 : 100}
                    value={
                      job.phase === 'collecting'
                        ? job.wait_ms - job.remaining_ms
                        : (job.progress_pct ?? undefined)
                    }
                  />
                )}
                {job.detail && <span className="muted selectable">{job.detail}</span>}
              </div>
              <div className="row-between">
                <strong className="path-label">{job.game}</strong>
                {job.can_undo && (
                  <button className="capture-link" onClick={() => void undo(job.id)}>
                    Cancel
                  </button>
                )}
                {index && job.file_path && (
                  <button
                    className="capture-link"
                    onClick={() =>
                      void revealInFolder(job.file_path!).catch((e) =>
                        useStudioStore.getState().pushToast('error', String(e)),
                      )
                    }
                  >
                    <FolderOpen size={13} /> Show file
                  </button>
                )}
                {(failed || index) && (
                  <button
                    aria-label="Dismiss"
                    className="icon-button"
                    onClick={() => setHidden((prev) => [...prev, job.id])}
                  >
                    <X size={14} />
                  </button>
                )}
              </div>
              <span className="muted">
                {job.session
                  ? 'Recording'
                  : job.requested_secs
                    ? formatSeconds(job.requested_secs) + ' requested'
                    : 'Replay'}{' '}
                · {new Date(job.created_ms).toLocaleTimeString()}
              </span>
            </article>
          );
        })}
    </>
  );
}
